use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::cache::{CacheAdapterError, CacheCatalog, CacheClock};
use atomdns_dns_core::parse_query;
use atomdns_upstream_core::quic::DoqEndpoint;
use atomdns_upstream_core::secure::{DotUpstream, SecureResponse, SecureTransport};
use atomdns_upstream_core::{
    AddressFamily, BootstrapEndpoint, BootstrapResolver, Doh3ReuseUpstream, DohEndpoint,
    DohReuseOwner, DoqReuseUpstream, DotEndpoint, Endpoint, ExchangeContext, ExchangeRequest,
    ExchangeResponse, ResolutionMode, ResolutionPolicy, ResolutionTarget, ReuseOwner,
    SecureReuseOwner, ServerIdentity, SideEffectState, SystemClock, TlsPolicy, Transport,
    TransportCancellation, UdpTcpPolicy, Upstream, UpstreamError,
};
use tokio::task::JoinSet;

use crate::api::{ApiServer, ApiServerError, AuditPersistenceFaults};
use crate::config::{
    CompiledConfig, ConfigError, ForwardScheme, ForwardTargetConfig, compile_yaml,
};
use crate::execution::{ExchangeError, ExchangeExecutor, InvocationExchange};
use crate::observer::{
    AuditClock, AuditSnapshot, MetricsSnapshot, QueryObserver, UpstreamAttemptLedger,
    UpstreamAttemptLedgerHandle, UpstreamAttemptOutcome, UpstreamAttemptTracker, UpstreamTransport,
};
use crate::tcp::{TcpServer, TcpServerError};
use crate::udp::{UdpServer, UdpServerError};

pub(crate) const DEFAULT_AUDIT_CAPACITY: usize = 100_000;
const AUTO_WORKERS_MAX: usize = 8;
const EXPLICIT_WORKERS_MAX: usize = 64;

/// Resolves the number of thread-per-core DNS workers for this host.
///
/// On Linux:
/// - Default (unset, `"auto"`, or `"0"`): `available_parallelism().clamp(1, 8)`
///   (respects `taskset` and cgroup CPU quotas, so 1–2 core soft-routers
///   automatically stay at 1–2 workers while 4–8 core hosts scale out of the box).
/// - Explicit `ATOMDNS_WORKERS=N`: `N.clamp(1, 64)`.
///
/// On non-Linux platforms, always returns `1`.
#[must_use]
pub fn resolve_worker_count() -> usize {
    resolve_worker_count_with(None)
}

pub(crate) fn resolve_worker_count_with(explicit: Option<usize>) -> usize {
    let env_value = std::env::var("ATOMDNS_WORKERS").ok();
    let available = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    resolve_worker_count_from(
        explicit,
        env_value.as_deref(),
        available,
        cfg!(target_os = "linux"),
    )
}

fn resolve_worker_count_from(
    explicit: Option<usize>,
    env_value: Option<&str>,
    available_cores: usize,
    is_linux: bool,
) -> usize {
    if !is_linux {
        let requested_multi = explicit.is_some_and(|n| n > 1)
            || env_value
                .and_then(|raw| raw.trim().parse::<usize>().ok())
                .is_some_and(|n| n > 1);
        if requested_multi {
            crate::diag::warn_line!(
                "ATOMDNS_WORKERS > 1 requires Linux SO_REUSEPORT; falling back to 1 worker"
            );
        }
        return 1;
    }
    if let Some(n) = explicit {
        return n.clamp(1, EXPLICIT_WORKERS_MAX);
    }
    if let Some(raw) = env_value {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") && trimmed != "0" {
            match trimmed.parse::<usize>() {
                Ok(n) if n >= 1 => return n.clamp(1, EXPLICIT_WORKERS_MAX),
                _ => {
                    crate::diag::warn_line!(
                        "ignoring invalid ATOMDNS_WORKERS={raw:?}; using auto worker count"
                    );
                }
            }
        }
    }
    available_cores.clamp(1, AUTO_WORKERS_MAX)
}

/// Host-side options reserved for tests and the later request runner.
/// Configuration files cannot override these values in this task.
#[derive(Clone)]
pub struct HostOptions {
    pub(crate) refresh_environment: Option<Arc<crate::execution::RefreshEnvironment>>,
    pub request_deadline: Duration,
    pub(crate) entry_sequence: Option<atomdns_sequence_core::SequenceId>,
    pub cancellation: Option<TransportCancellation>,
    pub cache_clock: Arc<dyn CacheClock>,
    pub(crate) audit_clock: Arc<dyn AuditClock>,
    pub(crate) admission_deadline: Option<std::time::Instant>,
    pub(crate) audit_capacity: usize,
    pub(crate) tls_roots: Option<Arc<rustls::RootCertStore>>,
    pub(crate) rule_timing: crate::rule_sources::RuleTiming,
    pub(crate) workers: Option<usize>,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            refresh_environment: None,
            entry_sequence: None,
            request_deadline: Duration::from_secs(5),
            cancellation: None,
            cache_clock: Arc::new(crate::cache::MonotonicCacheClock::new()),
            audit_clock: crate::observer::default_audit_clock(),
            admission_deadline: None,
            audit_capacity: DEFAULT_AUDIT_CAPACITY,
            tls_roots: None,
            rule_timing: crate::rule_sources::RuleTiming::default(),
            workers: None,
        }
    }
}

impl HostOptions {
    /// Sets a short deadline for a focused request test without adding a YAML
    /// timeout field to the accepted product configuration.
    #[must_use]
    pub fn with_deadline(request_deadline: Duration) -> Self {
        Self {
            refresh_environment: None,
            entry_sequence: None,
            request_deadline,
            cancellation: None,
            cache_clock: Arc::new(crate::cache::MonotonicCacheClock::new()),
            audit_clock: crate::observer::default_audit_clock(),
            admission_deadline: None,
            audit_capacity: DEFAULT_AUDIT_CAPACITY,
            tls_roots: None,
            rule_timing: crate::rule_sources::RuleTiming::default(),
            workers: None,
        }
    }

    /// Injects a caller-owned cancellation scope for a focused request test.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: TransportCancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    #[must_use]
    pub fn with_cache_clock(mut self, cache_clock: Arc<dyn CacheClock>) -> Self {
        self.cache_clock = cache_clock;
        self
    }

    /// Overrides the worker count for multi-core tests without touching env vars.
    #[doc(hidden)]
    #[must_use]
    pub fn with_workers(mut self, workers: usize) -> Self {
        self.workers = Some(workers.max(1));
        self
    }

    /// Injects the wall-clock source used by audit admission and windows.
    #[must_use]
    pub fn with_audit_clock(mut self, audit_clock: Arc<dyn AuditClock>) -> Self {
        self.audit_clock = audit_clock;
        self
    }

    /// Sets a focused-test audit retention capacity without changing YAML.
    #[must_use]
    pub fn with_audit_capacity(mut self, audit_capacity: usize) -> Self {
        self.audit_capacity = audit_capacity;
        self
    }

    /// Injects a caller-owned trust store for offline secure-transport tests
    /// and embedders. Production construction leaves this unset and loads the
    /// host system trust store instead.
    #[doc(hidden)]
    #[must_use]
    pub fn with_tls_roots(mut self, roots: rustls::RootCertStore) -> Self {
        self.tls_roots = Some(Arc::new(roots));
        self
    }

    /// Replaces the rule-source download and auto-update timings (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn with_rule_timing(mut self, timing: crate::rule_sources::RuleTiming) -> Self {
        self.rule_timing = timing;
        self
    }
}

/// The one runtime owner used by the native host.
pub struct HostRuntime {
    runtime: tokio::runtime::Runtime,
}

impl HostRuntime {
    /// Builds the current-thread runtime owned by the host. No listener or
    /// socket is opened by this constructor.
    pub fn new() -> Result<Self, AssemblyError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|runtime| Self { runtime })
            .map_err(|error| AssemblyError::Runtime(error.to_string()))
    }

    #[must_use]
    pub fn as_runtime(&self) -> &tokio::runtime::Runtime {
        &self.runtime
    }

    /// Runs a future with a local task set on the host-owned runtime.
    pub fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future,
    {
        tokio::task::LocalSet::new().block_on(&self.runtime, future)
    }
}

/// Pre-I/O native host graph. It owns the single runtime and immutable
/// executable-to-upstream catalog, but deliberately does not bind the
/// configured listener.
pub struct HostAssembly {
    control: crate::runtime_snapshot::RuntimeControl,
    config: Arc<CompiledConfig>,
    forwards: Arc<ForwardCatalog>,
    cache: Arc<CacheCatalog>,
    observer: Arc<QueryObserver>,
    /// Shared so `run` can keep the runtime while it drops the assembly.
    runtime: Rc<HostRuntime>,
    options: HostOptions,
    state_root: Option<PathBuf>,
    audit_persistence_faults: AuditPersistenceFaults,
}

impl HostAssembly {
    /// Compiles YAML and constructs only resources that are safe before I/O.
    pub fn from_yaml(yaml: &str) -> Result<Self, AssemblyError> {
        let config = compile_yaml(yaml).map_err(AssemblyError::Config)?;
        Self::from_config(config)
    }

    /// Reads and compiles one configuration file, resolving relative include
    /// and plugin-argument paths against that file's directory.
    pub fn from_config_file(path: &std::path::Path) -> Result<Self, AssemblyError> {
        Self::from_config_file_in(path, None)
    }

    /// [`Self::from_config_file`] with the `-d` configuration root for relative
    /// plugin-argument paths (rule, state, dump and log files). `include`
    /// paths and the runtime state root stay with the configuration file.
    pub fn from_config_file_in(
        path: &std::path::Path,
        root: Option<&std::path::Path>,
    ) -> Result<Self, AssemblyError> {
        let yaml = crate::config::load_yaml(path).map_err(AssemblyError::Config)?;
        let state_root = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let root_dir = root.unwrap_or(state_root);
        // Installed first so every later startup failure reaches `log.file` as well as stderr.
        let log = crate::config::log_settings(&yaml, root_dir).map_err(AssemblyError::Config)?;
        crate::diag::install(&log)
            .map_err(|error| AssemblyError::Runtime(format!("cannot open log file: {error}")))?;
        // File-backed startup always has a base, including a bare basename.
        // An empty in-memory base intentionally does not mount external UI.
        let mut config = crate::config::compile_file_with_roots(&yaml, path, state_root, root_dir)
            .map_err(AssemblyError::Config)?;
        crate::config::flags::persist_migration(&mut config);
        crate::policy::persist_ip_seeds(&mut config);
        Self::with_options_and_state_root(config, HostOptions::default(), state_root)
    }

    /// Constructs a pre-I/O graph from an already compiled configuration.
    pub fn from_config(config: CompiledConfig) -> Result<Self, AssemblyError> {
        Self::with_options(config, HostOptions::default())
    }

    /// Constructs a graph with test-only request options. The options do not
    /// alter YAML acceptance and are used by the later request runner.
    pub fn with_options(
        config: CompiledConfig,
        options: HostOptions,
    ) -> Result<Self, AssemblyError> {
        Self::with_options_and_optional_state_root(config, options, None)
    }

    /// Constructs an in-memory graph with an explicit directory for managed
    /// runtime state. This is the test and embedding seam for persistent API
    /// settings; it never changes YAML path resolution.
    pub fn with_options_and_state_root(
        config: CompiledConfig,
        options: HostOptions,
        state_root: impl AsRef<Path>,
    ) -> Result<Self, AssemblyError> {
        Self::with_options_and_optional_state_root(
            config,
            options,
            Some(state_root.as_ref().to_path_buf()),
        )
    }

    fn with_options_and_optional_state_root(
        config: CompiledConfig,
        mut options: HostOptions,
        state_root: Option<PathBuf>,
    ) -> Result<Self, AssemblyError> {
        config
            .rule_sources
            .configure(options.tls_roots.clone(), options.rule_timing.clone());
        let config = Arc::new(config);
        let forwards = Arc::new(
            ForwardCatalog::from_compiled_config(&config, options.tls_roots.clone())
                .map_err(AssemblyError::Catalog)?,
        );
        // One store per compiled cache. Named caches and inline callsites alike
        // get a private instance, so nothing is shared between dispatches.
        let cache = build_cache_catalog(&config, &options)?;
        let upstream_identities = config
            .forwards
            .iter()
            .map(|forward| {
                forward
                    .upstream_tag
                    .as_deref()
                    .unwrap_or(&forward.tag)
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let metric_registry = config
            .forward_invocations
            .iter()
            .flat_map(|invocation| {
                config
                    .forward_definitions
                    .get(invocation.definition)
                    .into_iter()
                    .flat_map(move |definition| {
                        invocation.entries.iter().filter_map(move |&entry_index| {
                            definition.entries.get(entry_index).map(|entry| {
                                (invocation.executable, entry_index, entry.identity.clone())
                            })
                        })
                    })
            })
            .collect::<Vec<_>>();
        let audit_capacity = state_root
            .as_deref()
            .map(|root| crate::api::load_audit_capacity(root, options.audit_capacity))
            .unwrap_or(options.audit_capacity);
        let observer = Arc::new(
            QueryObserver::try_with_clock_and_registry(
                config
                    .listeners
                    .iter()
                    .any(|listener| listener.enable_audit),
                upstream_identities,
                metric_registry,
                audit_capacity,
                options.audit_clock.clone(),
            )
            .map_err(|error| AssemblyError::Runtime(error.to_string()))?,
        );
        options.refresh_environment = Some(Arc::new(crate::execution::RefreshEnvironment {
            config: config.clone(),
            cache: Arc::downgrade(&cache),
            forwards: forwards.clone(),
            observer: observer.clone(),
        }));
        let control = crate::runtime_snapshot::RuntimeControl::new(
            config.clone(),
            forwards.clone(),
            cache.clone(),
            options.clone(),
            observer.clone(),
        )?;
        Ok(Self {
            control,
            config,
            forwards,
            cache,
            observer,
            runtime: Rc::new(HostRuntime::new()?),
            options,
            state_root,
            audit_persistence_faults: AuditPersistenceFaults::default(),
        })
    }

    #[must_use]
    pub fn control(&self) -> crate::runtime_snapshot::RuntimeControl {
        self.control.clone()
    }

    pub fn config(&self) -> &CompiledConfig {
        &self.config
    }

    #[must_use]
    pub fn forward(&self) -> Option<&ForwardAdapter> {
        let executable = self.config.forward.as_ref()?.executable;
        self.forwards.forward(executable)
    }

    #[must_use]
    pub fn cache(&self) -> &CacheCatalog {
        &self.cache
    }

    /// Copies the host's fixed-cardinality metrics at one consistent snapshot boundary.
    #[must_use]
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.observer.metrics_snapshot()
    }

    /// Copies the bounded audit ring in oldest-to-newest order.
    #[must_use]
    pub fn audit_snapshot(&self) -> AuditSnapshot {
        self.observer.audit_snapshot()
    }

    /// Starts terminal-time audit capture when the listener's static audit
    /// gate is enabled. The return value reports whether capture is active.
    pub fn start_audit(&self) -> bool {
        self.observer.start_capture()
    }

    /// Stops terminal-time audit capture without resetting lifetime metrics.
    pub fn stop_audit(&self) -> bool {
        self.observer.stop_capture()
    }

    /// Removes retained audit records without resetting lifetime metrics.
    pub fn clear_audit(&self) {
        self.observer.clear_audit();
    }

    /// Changes the bounded audit retention capacity, evicting oldest records
    /// immediately when the new capacity is smaller than the current ring.
    pub fn set_audit_capacity(&self, capacity: usize) {
        self.observer.set_audit_capacity(capacity);
    }

    #[must_use]
    pub fn audit_capacity(&self) -> usize {
        self.observer.audit_capacity()
    }

    #[must_use]
    pub fn audit_capturing(&self) -> bool {
        self.observer.is_capturing()
    }

    /// Arms a one-shot persistence failure before writing the temporary file.
    #[doc(hidden)]
    pub fn inject_audit_temp_write_failure(&self) {
        self.audit_persistence_faults.fail_next_temp_write();
    }

    /// Arms a one-shot persistence failure before replacing the canonical file.
    #[doc(hidden)]
    pub fn inject_audit_final_replace_failure(&self) {
        self.audit_persistence_faults.fail_next_final_replace();
    }

    #[must_use]
    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime.as_runtime()
    }

    /// Runs a future on the host's current-thread runtime and local task set.
    pub fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future,
    {
        self.runtime.block_on(future)
    }

    #[must_use]
    pub const fn options(&self) -> &HostOptions {
        &self.options
    }

    /// The configured upstream endpoint, exposed without exposing the owner
    /// internals or creating a second transport adapter.
    #[must_use]
    pub fn endpoint(&self) -> Option<Endpoint> {
        self.forward().map(ForwardAdapter::endpoint)
    }

    pub(crate) fn config_handle(&self) -> Arc<CompiledConfig> {
        Arc::clone(&self.config)
    }

    pub(crate) fn forwards_handle(&self) -> Arc<ForwardCatalog> {
        Arc::clone(&self.forwards)
    }

    pub(crate) fn cache_handle(&self) -> Arc<CacheCatalog> {
        Arc::clone(&self.cache)
    }

    pub(crate) fn observer_handle(&self) -> Arc<QueryObserver> {
        Arc::clone(&self.observer)
    }

    /// Binds every configured listener without serving any of them. A failed
    /// bind drops the listeners that already succeeded, so no socket survives a
    /// failed startup.
    pub async fn bind_host(&self) -> Result<BoundHost, HostRunError> {
        self.cache.load_startup().await;
        let worker_count = resolve_worker_count_with(self.options.workers);
        let primary_mode = if worker_count > 1 {
            crate::bind::BindMode::PrimaryShared
        } else {
            crate::bind::BindMode::Exclusive
        };
        self.control.set_worker_count(worker_count);
        let mut dns = Vec::new();
        let mut worker_sockets: Vec<Vec<BoundDnsSocket>> =
            (1..worker_count).map(|_| Vec::new()).collect();
        for listener in &self.config.listeners {
            let server = match listener.kind {
                crate::config::ListenerKind::Udp => DnsServer::Udp(
                    UdpServer::bind_listener_with_mode(
                        self,
                        listener,
                        listener.listen,
                        true,
                        primary_mode,
                    )
                    .await
                    .map_err(HostRunError::Udp)?,
                ),
                crate::config::ListenerKind::Tcp => DnsServer::Tcp(
                    TcpServer::bind_listener_with_mode(
                        self,
                        listener,
                        listener.listen,
                        true,
                        primary_mode,
                    )
                    .await
                    .map_err(HostRunError::Tcp)?,
                ),
            };
            if worker_count > 1 {
                let actual_addr = server.local_addr()?;
                for slot in &mut worker_sockets {
                    let sibling = BoundDnsSocket::bind_sibling(
                        listener,
                        actual_addr,
                        self.control(),
                        self.observer_handle(),
                    )?;
                    slot.push(sibling);
                }
            }
            dns.push(server);
        }
        let dns_addr = dns
            .first()
            .ok_or_else(|| HostRunError::Task("no DNS listeners".into()))?
            .local_addr()?;
        let api = match &self.config.api {
            Some(config) => {
                let server = ApiServer::bind(
                    self.config_handle(),
                    self.cache_handle(),
                    self.observer_handle(),
                    self.state_root.clone(),
                    self.audit_persistence_faults.clone(),
                    self.options.audit_clock.clone(),
                    config.http,
                )
                .await
                .map_err(HostRunError::Api)?
                .with_control(self.control());
                let address = server.local_addr().map_err(HostRunError::Api)?;
                Some((server, address))
            }
            None => None,
        };
        let (api, api_addr) = match api {
            Some((server, address)) => (Some(server), Some(address)),
            None => (None, None),
        };
        if let Some(profile) = &self.config.standard_groups {
            // Orphan artifacts that cannot be removed do not stop the host;
            // they stay visible in health and the next save retries them.
            let pending = profile
                .recover()
                .map_err(|error| HostRunError::Task(error.to_string()))?;
            self.control().set_pending_cleanup(pending);
        }
        crate::diag::info_line!("native host data plane: {worker_count} worker(s)");
        Ok(BoundHost {
            control: self.control(),
            dns,
            worker_sockets,
            dns_addr,
            api,
            api_addr,
        })
    }

    /// The top-level supervisor entrypoint: binds DNS and the optional
    /// management listener, then serves both under one shutdown scope. A
    /// failure on either side cancels and joins the other before returning.
    pub async fn serve_host(&self) -> Result<(), HostRunError> {
        let bound = self.bind_host().await?;
        serve_until(bound, self.control(), shutdown_signal()).await
    }

    /// Binds and serves the configured UDP listener without opening any
    /// listener socket during assembly.
    pub fn run_udp(&self) -> Result<(), UdpServerError> {
        let server = self.block_on(UdpServer::bind_configured(self))?;
        self.block_on(server.serve(TransportCancellation::new()))
    }

    /// Binds and serves the configured TCP listener.
    pub fn run_tcp(&self) -> Result<(), TcpServerError> {
        let server = self.block_on(TcpServer::bind_configured(self))?;
        self.block_on(server.serve(TransportCancellation::new()))
    }

    /// Runs the configured host: one DNS listener plus the optional scoped
    /// management listener, owned by one shutdown scope. Once everything is
    /// bound the assembly is dropped: from then on the supervisor's committed
    /// view is the only owner of the startup generation, so the first hot
    /// apply's retirement frees it. The runtime ends before this returns.
    pub fn run(self) -> Result<(), HostRunError> {
        self.run_until(shutdown_signal())
    }

    /// [`Self::run`] with the termination signal replaced by `stop` (tests).
    pub(crate) fn run_until(
        self,
        stop: impl Future<Output = std::io::Result<()>>,
    ) -> Result<(), HostRunError> {
        let runtime = Rc::clone(&self.runtime);
        runtime.block_on(async move {
            let bound = self.bind_host().await?;
            let control = self.control();
            drop(self);
            serve_until(bound, control, stop).await
        })
    }
}

/// Serves `bound` until it stops by itself or `stop` (the termination signal)
/// completes, which cancels it and waits for it to drain.
async fn serve_until(
    bound: BoundHost,
    control: crate::runtime_snapshot::RuntimeControl,
    stop: impl Future<Output = std::io::Result<()>>,
) -> Result<(), HostRunError> {
    let shutdown = TransportCancellation::new();
    let serving = bound.serve(shutdown.clone());
    tokio::pin!(serving);
    tokio::select! {
        result = &mut serving => result,
        signal = stop => {
            control.note_signal_stop();
            shutdown.cancel();
            let drained = serving.await;
            drained?;
            signal.map_err(|error| HostRunError::Task(format!("shutdown signal: {error}")))
        },
    }
}

pub(crate) fn build_cache_catalog(
    config: &CompiledConfig,
    options: &HostOptions,
) -> Result<Arc<CacheCatalog>, AssemblyError> {
    let cache = Arc::new(CacheCatalog::from_adapters(
        config
            .caches
            .iter()
            .map(|compiled| {
                crate::cache::NativeCacheAdapter::with_options_and_clock(
                    compiled.capacity,
                    compiled.lazy_cache_ttl_secs,
                    options.cache_clock.clone(),
                )
                .map(|adapter| {
                    adapter
                        .with_ecs(compiled.enable_ecs)
                        .with_exclusions(&compiled.exclude_ip)
                        .with_persistence(compiled.dump_file.clone(), compiled.dump_interval_secs)
                })
            })
            .collect::<Result<Vec<_>, CacheAdapterError>>()
            .map_err(AssemblyError::Cache)?,
    ));
    Ok(cache)
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

/// One bound DNS listener, before any request is served.
pub enum DnsServer {
    Udp(UdpServer),
    Tcp(TcpServer),
}

impl DnsServer {
    pub(crate) fn local_addr(&self) -> Result<std::net::SocketAddr, HostRunError> {
        match self {
            Self::Udp(server) => server.local_addr().map_err(HostRunError::Udp),
            Self::Tcp(server) => server.local_addr().map_err(HostRunError::Tcp),
        }
    }

    fn binding_key(&self) -> crate::runtime_snapshot::BindingKey {
        match self {
            Self::Udp(server) => server.binding_key(),
            Self::Tcp(server) => server.binding_key(),
        }
    }

    async fn serve(self, shutdown: TransportCancellation) -> Result<(), HostRunError> {
        match self {
            Self::Udp(server) => server.serve(shutdown).await.map_err(HostRunError::Udp),
            Self::Tcp(server) => server.serve(shutdown).await.map_err(HostRunError::Tcp),
        }
    }
}

/// A pre-bound `std::net` listener socket for a sibling `SO_REUSEPORT` worker.
///
/// Kept as a plain `std::net` socket until moved onto its owning worker thread
/// so `from_std(...)` registers the file descriptor on that worker's own
/// `current_thread` Tokio epoll reactor rather than Worker 0's reactor.
pub(crate) enum BoundDnsSocket {
    Udp {
        socket: std::net::UdpSocket,
        control: crate::runtime_snapshot::RuntimeControl,
        observer: Arc<QueryObserver>,
        listener_addr: std::net::SocketAddr,
    },
    Tcp {
        listener: std::net::TcpListener,
        idle_timeout: Duration,
        control: crate::runtime_snapshot::RuntimeControl,
        observer: Arc<QueryObserver>,
        listener_addr: std::net::SocketAddr,
    },
}

impl BoundDnsSocket {
    pub(crate) fn bind_sibling(
        declared: &crate::config::ListenerConfig,
        bind_addr: std::net::SocketAddr,
        control: crate::runtime_snapshot::RuntimeControl,
        observer: Arc<QueryObserver>,
    ) -> Result<Self, HostRunError> {
        match declared.kind {
            crate::config::ListenerKind::Udp => {
                let socket =
                    crate::bind::udp_std(bind_addr, crate::bind::BindMode::Sibling, false)
                        .map_err(|error| HostRunError::Udp(UdpServerError::Bind(error)))?;
                Ok(Self::Udp {
                    socket,
                    control,
                    observer,
                    listener_addr: declared.listen,
                })
            }
            crate::config::ListenerKind::Tcp => {
                let idle_timeout = declared
                    .idle_timeout
                    .ok_or(HostRunError::Tcp(TcpServerError::MissingIdleTimeout))?;
                let listener = crate::bind::tcp_std(bind_addr, crate::bind::BindMode::Sibling)
                    .map_err(|error| HostRunError::Tcp(TcpServerError::Bind(error)))?;
                Ok(Self::Tcp {
                    listener,
                    idle_timeout,
                    control,
                    observer,
                    listener_addr: declared.listen,
                })
            }
        }
    }

    fn into_server(self) -> Result<DnsServer, HostRunError> {
        match self {
            Self::Udp {
                socket,
                control,
                observer,
                listener_addr,
            } => UdpServer::from_std_socket(socket, control, observer, listener_addr)
                .map(DnsServer::Udp)
                .map_err(HostRunError::Udp),
            Self::Tcp {
                listener,
                idle_timeout,
                control,
                observer,
                listener_addr,
            } => TcpServer::from_std_listener(
                listener,
                idle_timeout,
                control,
                observer,
                listener_addr,
            )
            .map(DnsServer::Tcp)
            .map_err(HostRunError::Tcp),
        }
    }
}

struct WorkerListenerUpdate {
    add: Vec<(crate::runtime_snapshot::BindingKey, BoundDnsSocket)>,
    remove: Vec<crate::runtime_snapshot::BindingKey>,
}

async fn run_sibling_worker(
    sockets: Vec<BoundDnsSocket>,
    control: crate::runtime_snapshot::RuntimeControl,
    shutdown: TransportCancellation,
    mut updates: tokio::sync::mpsc::UnboundedReceiver<WorkerListenerUpdate>,
) -> Result<(), HostRunError> {
    let mut scopes = BTreeMap::new();
    let mut task_keys = std::collections::HashMap::new();
    let mut tasks: JoinSet<(
        crate::runtime_snapshot::BindingKey,
        Result<(), HostRunError>,
    )> = JoinSet::new();
    for bound in sockets {
        let server = bound.into_server()?;
        let key = server.binding_key();
        let scope = shutdown.child_token();
        scopes.insert(key, scope.clone());
        let task = tasks.spawn_local(async move { (key, server.serve(scope).await) });
        task_keys.insert(task.id(), key);
    }
    let mut failure: Option<HostRunError> = None;
    let mut updates_open = true;
    while !tasks.is_empty() {
        tokio::select! {
            update = updates.recv(), if updates_open => {
                match update {
                    Some(update) => {
                        for key in update.remove {
                            if let Some(scope) = scopes.get(&key) {
                                scope.cancel();
                            } else {
                                control.listener_finished(&key);
                            }
                        }
                        for (key, bound) in update.add {
                            match bound.into_server() {
                                Ok(server) => {
                                    let scope = shutdown.child_token();
                                    scopes.insert(key, scope.clone());
                                    let task = tasks.spawn_local(async move {
                                        (key, server.serve(scope).await)
                                    });
                                    task_keys.insert(task.id(), key);
                                }
                                Err(error) => {
                                    if failure.is_none() {
                                        failure = Some(error);
                                    }
                                    shutdown.cancel();
                                }
                            }
                        }
                    }
                    None => {
                        updates_open = false;
                    }
                }
            }
            joined = tasks.join_next_with_id() => {
                let Some(joined) = joined else { break; };
                let (key, result) = match joined {
                    Ok((id, (key, result))) => {
                        task_keys.remove(&id);
                        (Some(key), result)
                    }
                    Err(error) => (
                        task_keys.remove(&error.id()),
                        Err(HostRunError::Task(error.to_string())),
                    ),
                };
                if let Some(key) = key {
                    scopes.remove(&key);
                    control.listener_finished(&key);
                }
                if let Err(error) = result {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                    shutdown.cancel();
                }
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Every listener the supervisor bound, before any of them started serving.
/// The sockets are released when this value is dropped or its `serve` returns.
pub struct BoundHost {
    control: crate::runtime_snapshot::RuntimeControl,
    dns: Vec<DnsServer>,
    worker_sockets: Vec<Vec<BoundDnsSocket>>,
    dns_addr: std::net::SocketAddr,
    api: Option<ApiServer>,
    api_addr: Option<std::net::SocketAddr>,
}

impl BoundHost {
    #[must_use]
    pub const fn dns_addr(&self) -> std::net::SocketAddr {
        self.dns_addr
    }

    #[must_use]
    pub const fn api_addr(&self) -> Option<std::net::SocketAddr> {
        self.api_addr
    }

    /// Arms one narrow running-side failure on the management listener. Only
    /// tests call this.
    #[doc(hidden)]
    pub fn inject_api_accept_fault_after(&self, connections: usize) {
        if let Some(api) = &self.api {
            api.inject_accept_fault_after(connections);
        }
    }

    /// Drives both listeners under one shared shutdown scope. Whichever side
    /// fails first cancels the other; every listener task is joined and both
    /// sockets are closed before this returns. The DNS side owns the one
    /// upstream-catalog close, so the management side never closes it.
    pub async fn serve(self, shutdown: TransportCancellation) -> Result<(), HostRunError> {
        let Self {
            control,
            dns,
            worker_sockets,
            dns_addr: _,
            api,
            api_addr: _,
        } = self;
        let mut updates = control.start(&shutdown);
        {
            // `domain_output` statistics load before any query is served.
            let view = control.view();
            view.config.local.start(&crate::local_url::LocalApi {
                control: crate::runtime_snapshot::RuntimeControlWeak::from_control(&control),
                api: view.config.api.as_ref().map(|api| api.http),
                roots: view.config.rule_sources.roots(),
            });
        }
        let finish_local_tasks = TransportCancellation::new();
        let (worker_err_tx, mut worker_err_rx) =
            tokio::sync::mpsc::unbounded_channel::<HostRunError>();
        let (drained_tx, mut drained_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
        let mut worker_txs: Vec<tokio::sync::mpsc::UnboundedSender<WorkerListenerUpdate>> =
            Vec::with_capacity(worker_sockets.len());
        let mut worker_handles: Vec<std::thread::JoinHandle<()>> =
            Vec::with_capacity(worker_sockets.len());
        let mut failure: Option<HostRunError> = None;

        for (offset, sockets) in worker_sockets.into_iter().enumerate() {
            let worker_idx = offset + 1;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            worker_txs.push(tx);
            let worker_control = control.clone();
            let parent_shutdown = shutdown.clone();
            let worker_shutdown = shutdown.child_token();
            let finish_signal = finish_local_tasks.clone();
            let err_tx = worker_err_tx.clone();
            let done_tx = drained_tx.clone();
            match std::thread::Builder::new()
                .name(format!("atomdns-w{worker_idx}"))
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(error) => {
                            let _ = err_tx.send(HostRunError::Task(format!(
                                "worker {worker_idx} runtime init failed: {error}"
                            )));
                            parent_shutdown.cancel();
                            let _ = done_tx.send(worker_idx);
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    local.block_on(&runtime, async move {
                        let result =
                            run_sibling_worker(sockets, worker_control, worker_shutdown, rx).await;
                        if let Err(error) = result {
                            let _ = err_tx.send(error);
                            parent_shutdown.cancel();
                        }
                        let _ = done_tx.send(worker_idx);
                        // Keep pumping this worker's LocalSet until Worker 0
                        // completes `control.close().await` so any lazy cache
                        // refreshes spawned on this worker finish cleanly.
                        finish_signal.cancelled().await;
                    });
                }) {
                Ok(handle) => worker_handles.push(handle),
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(HostRunError::Task(format!(
                            "failed to spawn worker thread {worker_idx}: {error}"
                        )));
                    }
                    shutdown.cancel();
                    break;
                }
            }
        }
        drop(worker_err_tx);
        drop(drained_tx);
        let spawned_workers = worker_handles.len();

        let mut scopes = BTreeMap::new();
        let mut task_keys = std::collections::HashMap::new();
        let mut tasks: JoinSet<(
            Option<crate::runtime_snapshot::BindingKey>,
            Result<(), HostRunError>,
        )> = JoinSet::new();
        for dns in dns {
            let key = dns.binding_key();
            let scope = shutdown.child_token();
            scopes.insert(key, scope.clone());
            let task = tasks.spawn_local(async move { (Some(key), dns.serve(scope).await) });
            task_keys.insert(task.id(), Some(key));
        }
        if let Some(api) = api {
            let scope = shutdown.child_token();
            let task = tasks.spawn_local(async move {
                (None, api.serve(scope).await.map_err(HostRunError::Api))
            });
            task_keys.insert(task.id(), None);
        }
        {
            // Rule-source auto-update; its jobs are joined by `control.close()`.
            let scope = shutdown.child_token();
            let control = control.clone();
            let task = tasks.spawn_local(async move {
                crate::rule_sources::supervise(control, scope).await;
                (None, Ok(()))
            });
            task_keys.insert(task.id(), None);
        }
        let mut worker_err_open = spawned_workers > 0;
        while !tasks.is_empty() {
            tokio::select! {
                update = updates.recv() => {
                    if let Some(update) = update {
                        let remove = update.remove;
                        let mut worker_adds = update.worker_adds.into_iter();
                        for tx in &worker_txs {
                            let add = worker_adds.next().unwrap_or_default();
                            if tx
                                .send(WorkerListenerUpdate {
                                    add,
                                    remove: remove.clone(),
                                })
                                .is_err()
                            {
                                for key in &remove {
                                    control.listener_finished(key);
                                }
                            }
                        }
                        for key in remove {
                            if let Some(scope) = scopes.get(&key) { scope.cancel(); }
                            else { control.listener_finished(&key); }
                        }
                        for (key, server) in update.add {
                            let scope = shutdown.child_token();
                            scopes.insert(key, scope.clone());
                            let task = tasks.spawn_local(async move { (Some(key), server.serve(scope).await) });
                            task_keys.insert(task.id(), Some(key));
                        }
                    }
                }
                worker_err = worker_err_rx.recv(), if worker_err_open => {
                    match worker_err {
                        Some(error) => {
                            if failure.is_none() { failure = Some(error); }
                            shutdown.cancel();
                        }
                        None => {
                            worker_err_open = false;
                        }
                    }
                }
                joined = tasks.join_next_with_id() => {
                    let Some(joined) = joined else { break; };
                    let (key, result) = match joined {
                        Ok((id, (key, result))) => { task_keys.remove(&id); (key, result) },
                        Err(error) => (task_keys.remove(&error.id()).flatten(), Err(HostRunError::Task(error.to_string()))),
                    };
                    if let Some(key) = key { scopes.remove(&key); control.listener_finished(&key); }
                    if let Err(error) = result {
                        if failure.is_none() { failure = Some(error); }
                        shutdown.cancel();
                    }
                }
            }
        }
        drop(updates);
        drop(worker_txs);
        shutdown.cancel();
        let mut drained_count = 0_usize;
        while drained_count < spawned_workers {
            match drained_rx.recv().await {
                Some(_) => drained_count += 1,
                None => break,
            }
        }
        while let Ok(error) = worker_err_rx.try_recv() {
            if failure.is_none() {
                failure = Some(error);
            }
        }
        if let Err(error) = control.close().await {
            failure.get_or_insert(HostRunError::Task(error.to_string()));
        }
        finish_local_tasks.cancel();
        for handle in worker_handles {
            if handle.join().is_err() && failure.is_none() {
                failure = Some(HostRunError::Task("worker thread panicked".into()));
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// Listener failures returned by the native host's small runtime entrypoint.
#[derive(Debug)]
pub enum HostRunError {
    Udp(UdpServerError),
    Tcp(TcpServerError),
    Api(ApiServerError),
    Task(String),
}

impl std::fmt::Display for HostRunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Udp(error) => error.fmt(formatter),
            Self::Tcp(error) => error.fmt(formatter),
            Self::Api(error) => error.fmt(formatter),
            Self::Task(error) => write!(formatter, "listener task failed: {error}"),
        }
    }
}

impl std::error::Error for HostRunError {}

/// One forward adapter owned by the native host catalog. It delegates request
/// validation and exchange execution to `upstream-core`; callers supply the
/// runtime, deadline, and cancellation scope.
pub struct ForwardAdapter {
    executable: atomdns_sequence_core::ExecutableId,
    entry_index: usize,
    target: ForwardTargetConfig,
    resolver: Option<Arc<BootstrapResolver>>,
    owner: crate::sharded::ShardedArc<Option<ForwardOwner>>,
    owner_update_mu: Mutex<()>,
    active_peer: Mutex<Option<std::net::SocketAddr>>,
    tls_roots: Option<Arc<rustls::RootCertStore>>,
    /// Compatibility handle for existing host tests/introspection. The
    /// transport owner above remains the runtime source of truth.
    legacy_upstream: Option<Upstream>,
}

enum ForwardOwner {
    Udp {
        policy: UdpTcpPolicy,
        legacy: Upstream,
    },
    Tcp {
        reuse: ReuseOwner,
        fallback: Upstream,
    },
    Dot {
        reuse: SecureReuseOwner,
        fallback: DotUpstream,
    },
    Doh {
        reuse: DohReuseOwner,
    },
    H3(Doh3ReuseUpstream),
    Doq(DoqReuseUpstream),
}

impl ForwardOwner {
    async fn exchange(
        &self,
        query: &[u8],
        deadline: std::time::Instant,
        cancellation: TransportCancellation,
        tracker: &mut UpstreamAttemptTracker,
    ) -> Result<ExchangeResponse, UpstreamError> {
        let request = ExchangeRequest::new(query)?;
        let context = ExchangeContext::new(deadline, cancellation);
        match self {
            Self::Udp { policy, .. } => {
                policy
                    .exchange_with_phase_hook(request, context, |transport| {
                        tracker.set_transport(match transport {
                            Transport::Udp => UpstreamTransport::Udp,
                            Transport::Tcp => UpstreamTransport::Tcp,
                            Transport::Quic => UpstreamTransport::Tcp,
                        });
                    })
                    .await
            }
            // Box non-UDP transports so every inline UDP exchange and dual-leg
            // race stays compact (~2 KiB instead of embedding TLS/H2/QUIC
            // future state machines in every in-flight cache-miss task).
            Self::Tcp { reuse, fallback } => {
                Box::pin(async move {
                    match reuse.exchange(request, context.clone()).await {
                        Err(UpstreamError::Backpressure(SideEffectState::NotSent)) => {
                            fallback.exchange(request, context).await
                        }
                        result => result,
                    }
                })
                .await
            }
            Self::Dot { reuse, fallback } => {
                Box::pin(async move {
                    // A serial secure lease reports typed pre-send busy admission;
                    // only that case may use the owner-managed fresh connection.
                    let result = reuse
                        .exchange(request, context.clone())
                        .await
                        .map(secure_response)
                        .map_err(secure_error);
                    match result {
                        Err(UpstreamError::Backpressure(SideEffectState::NotSent)) => fallback
                            .exchange(request, context)
                            .await
                            .map(secure_response)
                            .map_err(secure_error),
                        result => result,
                    }
                })
                .await
            }
            Self::Doh { reuse } => {
                Box::pin(async move {
                    // DoH owns bounded stream/pool admission, including waits.
                    // Busy must not escape into TLS-per-request fallback.
                    reuse
                        .exchange(request, context)
                        .await
                        .map(secure_response)
                        .map_err(secure_error)
                })
                .await
            }
            Self::H3(reuse) => {
                Box::pin(async move {
                    reuse
                        .exchange(request, context)
                        .await
                        .map(secure_response)
                        .map_err(secure_error)
                })
                .await
            }
            Self::Doq(reuse) => {
                Box::pin(async move {
                    reuse
                        .exchange(request, context)
                        .await
                        .map(secure_response)
                        .map_err(secure_error)
                })
                .await
            }
        }
    }

    async fn close(&self) {
        match self {
            Self::Udp { policy, legacy } => {
                let _ = tokio::join!(policy.close(), legacy.close());
            }
            Self::Tcp { reuse, fallback } => {
                let _ = tokio::join!(reuse.close(), fallback.close());
            }
            Self::Dot { reuse, fallback } => {
                let _ = tokio::join!(reuse.close(), fallback.close());
            }
            Self::Doh { reuse } => {
                let _ = reuse.close().await;
            }
            Self::H3(reuse) => {
                let _ = reuse.close().await;
            }
            Self::Doq(reuse) => {
                let _ = reuse.close().await;
            }
        }
    }
}

fn secure_response(response: SecureResponse) -> ExchangeResponse {
    let request_id = response.request_id();
    let response_id = response.response_id();
    let truncated = response.truncated();
    let transport = match response.transport() {
        SecureTransport::Dot | SecureTransport::Doh => Transport::Tcp,
        SecureTransport::Doq | SecureTransport::Doh3 => Transport::Quic,
    };
    ExchangeResponse::new(
        response.into_wire(),
        request_id,
        response_id,
        transport,
        truncated,
    )
}

fn secure_error(error: atomdns_upstream_core::SecureError) -> UpstreamError {
    match error {
        atomdns_upstream_core::SecureError::Transport(error) => error,
        atomdns_upstream_core::SecureError::DohProtocol(_)
        | atomdns_upstream_core::SecureError::DohRequest(_) => UpstreamError::MalformedResponse,
        atomdns_upstream_core::SecureError::Tls(_)
        | atomdns_upstream_core::SecureError::TlsConfig(_)
        | atomdns_upstream_core::SecureError::InvalidIdentity(_)
        | atomdns_upstream_core::SecureError::InvalidServiceUrl(_)
        | atomdns_upstream_core::SecureError::ZeroDialPort => UpstreamError::Connect,
        atomdns_upstream_core::SecureError::DoqProtocolTrailingResponse
        | atomdns_upstream_core::SecureError::DoqProtocolMissingResponseFin
        | atomdns_upstream_core::SecureError::DoqProtocolNonzeroResponseId => {
            UpstreamError::MalformedResponse
        }
    }
}

fn attempt_outcome(error: &UpstreamError) -> UpstreamAttemptOutcome {
    match error {
        UpstreamError::DeadlineExceeded(_) => UpstreamAttemptOutcome::TimedOut,
        UpstreamError::Cancelled(_) | UpstreamError::Closed(_) => UpstreamAttemptOutcome::Canceled,
        _ => UpstreamAttemptOutcome::Failed,
    }
}

/// While a diagnostic capture runs, a traced query adds one debug line per
/// upstream attempt with the rcode and address presence of its response (or
/// the failed outcome), under the query's `trace_id`, so a final SERVFAIL can
/// be traced to the leg that supplied it. `domain` is the name sent upstream
/// (the redirect target when a redirect applies).
fn capture_attempt(
    trace_id: Option<&str>,
    target: &ForwardTargetConfig,
    entry_index: usize,
    question: &atomdns_dns_core::QuestionInfo,
    result: Result<&[u8], UpstreamAttemptOutcome>,
) {
    if let Some(trace_id) = trace_id.filter(|_| crate::capture::hint()) {
        crate::capture::push_line(attempt_line(
            trace_id,
            target,
            entry_index,
            question,
            result,
        ));
    }
}

fn attempt_line(
    trace_id: &str,
    target: &ForwardTargetConfig,
    entry_index: usize,
    question: &atomdns_dns_core::QuestionInfo,
    result: Result<&[u8], UpstreamAttemptOutcome>,
) -> String {
    use crate::capture::Field;
    let domain = crate::observer::render_qname(&question.qname_wire);
    let upstream = format!("{}:{}", target.host, target.port);
    let mut fields = vec![
        ("trace_id", Field::Str(trace_id)),
        ("domain", Field::Str(domain.trim_end_matches('.'))),
        ("qtype", Field::Uint(u64::from(question.qtype))),
        ("entry_index", Field::Uint(entry_index as u64)),
        ("upstream", Field::Str(&upstream)),
    ];
    let outcome;
    match result {
        Ok(wire) => {
            // The full rcode, including the OPT extension (BADVERS and up).
            let rcode = atomdns_dns_core::observe_response_metadata(wire).map_or_else(
                |_| u16::from(wire.get(3).map_or(0, |flags| flags & 0x0f)),
                |m| m.rcode,
            );
            fields.push(("outcome", Field::Str("response")));
            fields.push(("rcode", Field::Uint(u64::from(rcode))));
            fields.push((
                "has_address",
                Field::Bool(crate::execution::response_priority(wire) == 0),
            ));
        }
        Err(failed) => {
            outcome = format!("{failed:?}").to_lowercase();
            fields.push(("outcome", Field::Str(&outcome)));
        }
    }
    crate::capture::render(
        std::time::SystemTime::now(),
        "debug",
        "upstream",
        "dns upstream attempt",
        &fields,
    )
}

fn tls_policy(
    insecure: bool,
    custom_roots: Option<&rustls::RootCertStore>,
) -> Result<TlsPolicy, String> {
    if insecure {
        return Ok(TlsPolicy::insecure_skip_verify());
    }
    let mut roots = custom_roots
        .cloned()
        .unwrap_or_else(rustls::RootCertStore::empty);
    if custom_roots.is_none() {
        let loaded = rustls_native_certs::load_native_certs();
        for certificate in loaded.certs {
            roots
                .add(certificate)
                .map_err(|_| "system trust contains an unusable certificate".to_owned())?;
        }
        if !loaded.errors.is_empty() && roots.is_empty() {
            return Err("system trust store could not provide usable roots".to_owned());
        }
    }
    TlsPolicy::verified(roots).map_err(|error| error.to_string())
}

struct ForwardInvocationSlot {
    entry_indexes: Vec<usize>,
    owners: Vec<Arc<ForwardAdapter>>,
    concurrent: usize,
}

#[repr(align(64))]
struct RotationSlot(AtomicU64);

/// Immutable executable-ID to upstream-owner catalog. W1/W2 populate one
/// entry; W3 populates one entry per validated route without introducing a
/// fallback-to-first-upstream path.
pub struct ForwardCatalog {
    /// Dense O(1) lookup table indexed by `ExecutableId::index()`.
    slots: Vec<Option<ForwardInvocationSlot>>,
    /// Cache-line-padded per-shard LCG rotation state so multi-core forward
    /// dispatches never bounce a shared atomic cache line.
    rotation: Box<[RotationSlot; crate::sharded::SHARD_COUNT]>,
}

struct ForwardLegQuery<'a> {
    query: &'a [u8],
    request_id: u16,
    question: &'a atomdns_dns_core::QuestionInfo,
    deadline: std::time::Instant,
    trace_id: Option<&'a str>,
}

type ForwardLegResult = (
    usize,
    Option<std::net::SocketAddr>,
    Result<(ExchangeResponse, u8), UpstreamError>,
);

async fn run_forward_leg(
    entry_index: usize,
    owner: Arc<ForwardAdapter>,
    req: &ForwardLegQuery<'_>,
    cancellation: TransportCancellation,
    shared: UpstreamAttemptLedgerHandle,
    slot: usize,
) -> ForwardLegResult {
    let mut tracker = UpstreamAttemptTracker::new(shared, slot, cancellation.clone());
    let result = owner
        .exchange_tracked(req.query, req.deadline, cancellation, &mut tracker)
        .await;
    let peer = tracker.peer();
    let transport = tracker.transport();
    let outcome = match result {
        Ok(response) => {
            let resp_request_id = response.request_id();
            let resp_response_id = response.response_id();
            let resp_transport = response.transport();
            let resp_truncated = response.truncated();
            let Some((wire, priority)) = crate::execution::qualify_response_owned(
                response.into_wire(),
                req.request_id,
                req.question,
            ) else {
                capture_attempt(
                    req.trace_id,
                    &owner.target,
                    entry_index,
                    req.question,
                    Err(UpstreamAttemptOutcome::Failed),
                );
                tracker.finish(peer, transport, UpstreamAttemptOutcome::Failed);
                return (entry_index, peer, Err(UpstreamError::MalformedResponse));
            };
            capture_attempt(
                req.trace_id,
                &owner.target,
                entry_index,
                req.question,
                Ok(&wire),
            );
            tracker.finish(peer, transport, UpstreamAttemptOutcome::Response);
            Ok((
                ExchangeResponse::new(
                    wire,
                    resp_request_id,
                    resp_response_id,
                    resp_transport,
                    resp_truncated,
                ),
                priority,
            ))
        }
        Err(error) => {
            capture_attempt(
                req.trace_id,
                &owner.target,
                entry_index,
                req.question,
                Err(attempt_outcome(&error)),
            );
            tracker.finish(peer, transport, attempt_outcome(&error));
            Err(error)
        }
    };
    (entry_index, peer, outcome)
}

impl ForwardCatalog {
    fn slot(
        &self,
        executable: atomdns_sequence_core::ExecutableId,
    ) -> Option<&ForwardInvocationSlot> {
        self.slots.get(executable.index()).and_then(Option::as_ref)
    }

    fn insert_slot(
        slots: &mut Vec<Option<ForwardInvocationSlot>>,
        executable: atomdns_sequence_core::ExecutableId,
        slot: ForwardInvocationSlot,
    ) -> Result<(), String> {
        let index = executable.index();
        if slots.len() <= index {
            slots.resize_with(index + 1, || None);
        }
        if slots[index].is_some() {
            return Err(format!("duplicate forward executable {executable:?}"));
        }
        slots[index] = Some(slot);
        Ok(())
    }

    #[cfg(test)]
    fn from_configs(configs: &[crate::config::ForwardConfig]) -> Result<Self, String> {
        Self::from_configs_with_seed(configs, 1)
    }

    #[cfg(test)]
    fn from_configs_with_seed(
        configs: &[crate::config::ForwardConfig],
        seed: u64,
    ) -> Result<Self, String> {
        let mut slots = Vec::new();
        for config in configs {
            Self::insert_slot(
                &mut slots,
                config.executable,
                ForwardInvocationSlot {
                    entry_indexes: vec![0],
                    owners: vec![Arc::new(ForwardAdapter::new(
                        config.executable,
                        config.endpoint,
                    ))],
                    concurrent: 1,
                },
            )?;
        }
        Ok(Self {
            slots,
            rotation: Box::new(std::array::from_fn(|_| RotationSlot(AtomicU64::new(seed)))),
        })
    }

    pub(crate) fn from_compiled_config(
        config: &CompiledConfig,
        tls_roots: Option<Arc<rustls::RootCertStore>>,
    ) -> Result<Self, String> {
        Self::from_compiled_reusing(config, tls_roots, None)
    }

    pub(crate) fn from_compiled_reusing(
        config: &CompiledConfig,
        tls_roots: Option<Arc<rustls::RootCertStore>>,
        previous: Option<(&CompiledConfig, &ForwardCatalog)>,
    ) -> Result<Self, String> {
        let mut previous_owners = Vec::new();
        if let Some((old, catalog)) = previous {
            for invocation in &old.forward_invocations {
                let definition = &old.forward_definitions[invocation.definition];
                if let Some(slot) = catalog.slot(invocation.executable) {
                    for (&entry_index, owner) in invocation.entries.iter().zip(&slot.owners) {
                        let entry = &definition.entries[entry_index];
                        previous_owners.push((
                            definition.tag.clone(),
                            entry.identity.clone(),
                            entry.target.clone(),
                            owner.clone(),
                        ));
                    }
                }
            }
        }
        let mut slots = Vec::new();
        let mut shared: BTreeMap<(usize, usize), Arc<ForwardAdapter>> = BTreeMap::new();
        for invocation in &config.forward_invocations {
            let definition = config
                .forward_definitions
                .get(invocation.definition)
                .ok_or_else(|| {
                    format!("forward definition {} is missing", invocation.definition)
                })?;
            let mut invocation_owners = Vec::with_capacity(invocation.entries.len());
            for &entry_index in &invocation.entries {
                let entry = definition.entries.get(entry_index).ok_or_else(|| {
                    format!(
                        "forward invocation {:?} references missing entry {}",
                        invocation.executable, entry_index
                    )
                })?;
                let owner = if let Some(owner) = shared.get(&(invocation.definition, entry_index)) {
                    Arc::clone(owner)
                } else {
                    let owner = if let Some((_, _, _, owner)) =
                        previous_owners.iter().find(|(tag, identity, target, _)| {
                            tag == &definition.tag
                                && identity == &entry.identity
                                && target == &entry.target
                        }) {
                        owner.clone()
                    } else {
                        Arc::new(ForwardAdapter::new_entry(
                            invocation.executable,
                            entry_index,
                            entry.target.clone(),
                            tls_roots.clone(),
                        )?)
                    };
                    shared.insert((invocation.definition, entry_index), Arc::clone(&owner));
                    owner
                };
                invocation_owners.push(owner);
            }
            Self::insert_slot(
                &mut slots,
                invocation.executable,
                ForwardInvocationSlot {
                    entry_indexes: invocation.entries.clone(),
                    owners: invocation_owners,
                    concurrent: definition.concurrent,
                },
            )?;
        }
        let mut seed_bytes = [0_u8; 8];
        let seed = if getrandom::fill(&mut seed_bytes).is_ok() {
            u64::from_ne_bytes(seed_bytes)
        } else {
            0x9e37_79b9_7f4a_7c15
        };
        Ok(Self {
            slots,
            rotation: Box::new(std::array::from_fn(|i| {
                RotationSlot(AtomicU64::new(
                    seed.wrapping_add((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                ))
            })),
        })
    }

    fn rotation_start(&self, len: usize) -> usize {
        if len <= 1 {
            return 0;
        }
        let slot = &self.rotation[crate::sharded::current_shard_index()].0;
        let value = slot.load(Ordering::Relaxed);
        slot.store(
            value
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407),
            Ordering::Relaxed,
        );
        usize::try_from(value % u64::try_from(len).unwrap_or(1)).unwrap_or(0)
    }

    fn selected_owner_slots(
        len: usize,
        concurrent: usize,
        start: usize,
    ) -> ([usize; crate::config::aliapi::MAX_CONCURRENT], usize) {
        let limit = concurrent
            .min(crate::config::aliapi::MAX_CONCURRENT)
            .min(len);
        let mut out = [0usize; crate::config::aliapi::MAX_CONCURRENT];
        for (offset, slot) in out.iter_mut().take(limit).enumerate() {
            *slot = (start + offset) % len;
        }
        (out, limit)
    }

    #[cfg(test)]
    fn selected_owner_indices(len: usize, concurrent: usize, start: usize) -> Vec<usize> {
        let (out, limit) = Self::selected_owner_slots(len, concurrent, start);
        out[..limit].to_vec()
    }

    #[must_use]
    pub fn forward(
        &self,
        executable: atomdns_sequence_core::ExecutableId,
    ) -> Option<&ForwardAdapter> {
        self.slot(executable)
            .and_then(|slot| (slot.owners.len() == 1).then(|| slot.owners[0].as_ref()))
    }

    pub(crate) fn runtime_targets(
        &self,
        executable: atomdns_sequence_core::ExecutableId,
    ) -> Vec<String> {
        self.slot(executable)
            .into_iter()
            .flat_map(|slot| slot.owners.iter())
            .filter_map(|owner| owner.runtime_target())
            .collect()
    }

    pub(crate) async fn close_exclusive_to(&self, live: &ForwardCatalog) {
        let preserved = live
            .slots
            .iter()
            .flatten()
            .flat_map(|slot| slot.owners.iter())
            .map(|owner| Arc::as_ptr(owner) as usize)
            .collect::<BTreeSet<_>>();
        let mut closed = BTreeSet::new();
        for owner in self
            .slots
            .iter()
            .flatten()
            .flat_map(|slot| slot.owners.iter())
        {
            let key = Arc::as_ptr(owner) as usize;
            if !preserved.contains(&key) && closed.insert(key) {
                owner.close().await;
            }
        }
    }

    pub async fn close_all(&self) {
        let mut closed = BTreeSet::new();
        for owner in self
            .slots
            .iter()
            .flatten()
            .flat_map(|slot| slot.owners.iter())
        {
            let key = Arc::as_ptr(owner) as usize;
            if closed.insert(key) {
                owner.close().await;
            }
        }
    }
}

impl ExchangeExecutor for ForwardCatalog {
    fn exchange<'a>(
        &'a self,
        executable: atomdns_sequence_core::ExecutableId,
        query: &'a [u8],
        deadline: std::time::Instant,
        cancellation: TransportCancellation,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ExchangeResponse, ExchangeError>> + 'a>,
    > {
        let Some(owner) = self.slot(executable).and_then(|slot| slot.owners.first()) else {
            return Box::pin(async move { Err(ExchangeError::UnknownExecutable(executable)) });
        };
        Box::pin(async move {
            owner
                .exchange(query, deadline, cancellation)
                .await
                .map_err(ExchangeError::Upstream)
        })
    }

    #[allow(clippy::too_many_lines)]
    fn exchange_invocation<'a>(
        &'a self,
        executable: atomdns_sequence_core::ExecutableId,
        query: &'a [u8],
        deadline: std::time::Instant,
        cancellation: TransportCancellation,
        ledger: UpstreamAttemptLedgerHandle,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<InvocationExchange, ExchangeError>> + 'a>,
    > {
        let Some(inv) = self.slot(executable) else {
            return Box::pin(async move { Err(ExchangeError::UnknownExecutable(executable)) });
        };
        let (header, question) = match parse_query(query) {
            Ok(parsed) => parsed,
            Err(_) => {
                return Box::pin(async move {
                    Err(ExchangeError::Upstream(UpstreamError::InvalidRequest(
                        atomdns_upstream_core::RequestError::Malformed,
                    )))
                });
            }
        };
        if inv.owners.is_empty() {
            return Box::pin(async move { Err(ExchangeError::Upstream(UpstreamError::Connect)) });
        }
        let start = self.rotation_start(inv.owners.len());
        let (selected, selected_len) =
            Self::selected_owner_slots(inv.owners.len(), inv.concurrent, start);
        if selected_len <= 1 {
            let idx = selected[0];
            let entry_index = inv.entry_indexes[idx];
            let owner = Arc::clone(&inv.owners[idx]);
            let shared = Rc::clone(&ledger);
            let trace_id = shared.borrow().capture_trace_id();
            let slot = shared.borrow_mut().start(entry_index);
            return Box::pin(async move {
                let req = ForwardLegQuery {
                    query,
                    request_id: header.id,
                    question: &question,
                    deadline,
                    trace_id: trace_id.as_deref(),
                };
                let (selected_entry, selected_peer, result) =
                    run_forward_leg(entry_index, owner, &req, cancellation, shared, slot).await;
                match result {
                    Ok((response, _priority)) => Ok(InvocationExchange {
                        selected_entry: Some(selected_entry),
                        selected_peer,
                        response,
                        qualified: true,
                    }),
                    Err(error) => Err(ExchangeError::Upstream(error)),
                }
            });
        }

        // Zero-spawn stack-pinned fast path for the common dual-upstream race
        // (`concurrent: 2`): eliminates JoinSet, two spawn_local tasks,
        // BTreeMap, and query/question clones on every cache miss.
        if selected_len == 2 {
            let idx0 = selected[0];
            let idx1 = selected[1];
            let entry0 = inv.entry_indexes[idx0];
            let entry1 = inv.entry_indexes[idx1];
            let owner0 = Arc::clone(&inv.owners[idx0]);
            let owner1 = Arc::clone(&inv.owners[idx1]);
            let scope = cancellation.child_token();
            let shared = Rc::clone(&ledger);
            let trace_id = shared.borrow().capture_trace_id();
            let (slot0, slot1) = {
                let mut guard = shared.borrow_mut();
                (guard.start(entry0), guard.start(entry1))
            };
            return Box::pin(async move {
                let req = ForwardLegQuery {
                    query,
                    request_id: header.id,
                    question: &question,
                    deadline,
                    trace_id: trace_id.as_deref(),
                };
                let leg0 = run_forward_leg(
                    entry0,
                    owner0,
                    &req,
                    scope.clone(),
                    Rc::clone(&shared),
                    slot0,
                );
                let leg1 = run_forward_leg(entry1, owner1, &req, scope.clone(), shared, slot1);
                tokio::pin!(leg0);
                tokio::pin!(leg1);

                let (first, second) = tokio::select! {
                    res0 = &mut leg0 => {
                        if matches!(res0, (_, _, Ok((_, 0)))) {
                            scope.cancel();
                        }
                        let res1 = leg1.await;
                        (res0, res1)
                    }
                    res1 = &mut leg1 => {
                        if matches!(res1, (_, _, Ok((_, 0)))) {
                            scope.cancel();
                        }
                        let res0 = leg0.await;
                        (res1, res0)
                    }
                };

                let mut winner: Option<(
                    usize,
                    Option<std::net::SocketAddr>,
                    ExchangeResponse,
                    u8,
                )> = None;
                let mut last_error = None;
                for (entry_index, peer, res) in [first, second] {
                    match res {
                        Ok((response, priority)) => {
                            let replace = winner
                                .as_ref()
                                .is_none_or(|(_, _, _, current)| priority < *current);
                            if replace {
                                winner = Some((entry_index, peer, response, priority));
                            }
                        }
                        Err(error) => {
                            last_error.get_or_insert(error);
                        }
                    }
                }
                let Some((selected_entry, selected_peer, response, _)) = winner else {
                    return Err(ExchangeError::Upstream(
                        last_error.unwrap_or(UpstreamError::MalformedResponse),
                    ));
                };
                Ok(InvocationExchange {
                    response,
                    selected_entry: Some(selected_entry),
                    selected_peer,
                    qualified: true,
                })
            });
        }

        // General N >= 3 concurrent fan-out path.
        let query = query.to_vec();
        let scope = cancellation.child_token();
        let owners = selected[..selected_len]
            .iter()
            .map(|&index| (inv.entry_indexes[index], Arc::clone(&inv.owners[index])))
            .collect::<Vec<_>>();
        let shared = Rc::clone(&ledger);
        let trace_id = shared.borrow().capture_trace_id();
        let slots = owners
            .iter()
            .map(|(entry_index, _)| (*entry_index, shared.borrow_mut().start(*entry_index)))
            .collect::<BTreeMap<_, _>>();
        Box::pin(async move {
            let mut tasks = JoinSet::new();
            for (entry_index, owner) in owners {
                let slot = slots[&entry_index];
                let leg_cancellation = scope.child_token();
                let leg_query = query.clone();
                let shared = Rc::clone(&shared);
                let leg_question = question.clone();
                let request_id = header.id;
                let trace_id = trace_id.clone();
                tasks.spawn_local(async move {
                    let req = ForwardLegQuery {
                        query: &leg_query,
                        request_id,
                        question: &leg_question,
                        deadline,
                        trace_id: trace_id.as_deref(),
                    };
                    run_forward_leg(entry_index, owner, &req, leg_cancellation, shared, slot).await
                });
            }

            let mut winner: Option<(usize, Option<std::net::SocketAddr>, ExchangeResponse, u8)> =
                None;
            let mut last_error = None;
            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok((entry_index, peer, Ok((response, priority)))) => {
                        let replace = winner
                            .as_ref()
                            .is_none_or(|(_, _, _, current_priority)| priority < *current_priority);
                        if replace {
                            winner = Some((entry_index, peer, response, priority));
                        }
                        if priority == 0 {
                            scope.cancel();
                        }
                    }
                    Ok((_entry_index, _peer, Err(error))) => {
                        last_error.get_or_insert(error);
                    }
                    Err(_) => {
                        last_error.get_or_insert(UpstreamError::Runtime(
                            atomdns_upstream_core::SideEffectState::NotSent,
                        ));
                    }
                }
            }

            for slot in slots.values() {
                if shared.borrow().slots()[*slot].outcome.is_none() {
                    shared.borrow_mut().finish(
                        *slot,
                        None,
                        None,
                        UpstreamAttemptOutcome::Interrupted,
                    );
                    last_error.get_or_insert(UpstreamError::Runtime(
                        atomdns_upstream_core::SideEffectState::NotSent,
                    ));
                }
            }

            let Some((selected_entry, selected_peer, response, _)) = winner else {
                return Err(ExchangeError::Upstream(
                    last_error.unwrap_or(UpstreamError::MalformedResponse),
                ));
            };
            Ok(InvocationExchange {
                response,
                selected_entry: Some(selected_entry),
                selected_peer,
                qualified: true,
            })
        })
    }
}

impl ForwardAdapter {
    #[cfg(test)]
    pub(crate) fn new(executable: atomdns_sequence_core::ExecutableId, endpoint: Endpoint) -> Self {
        let scheme = match endpoint.transport() {
            Transport::Udp => ForwardScheme::Udp,
            Transport::Tcp | Transport::Quic => ForwardScheme::Tcp,
        };
        Self::new_entry(
            executable,
            0,
            ForwardTargetConfig {
                scheme,
                service: endpoint.address().to_string(),
                host: endpoint.address().ip().to_string(),
                port: endpoint.address().port(),
                dial_addr: Some(endpoint.address()),
                bootstrap: None,
                bootstrap_version: None,
                query_timeout: Duration::from_secs(5),
                insecure_skip_verify: false,
                socks5: None,
            },
            None,
        )
        .expect("legacy numeric endpoint must build")
    }

    pub(crate) fn new_entry(
        executable: atomdns_sequence_core::ExecutableId,
        entry_index: usize,
        target: ForwardTargetConfig,
        tls_roots: Option<Arc<rustls::RootCertStore>>,
    ) -> Result<Self, String> {
        let legacy_upstream = target.dial_addr.map(|dial| {
            Upstream::new(
                Endpoint::new(dial, target.scheme.endpoint_transport())
                    .expect("validated numeric dial"),
            )
        });
        // A proxied hostname target is resolved by the SOCKS5 proxy; the
        // placeholder only carries the port into the endpoint.
        let owner = target
            .dial_addr
            .or_else(|| {
                target
                    .proxied()
                    .then(|| std::net::SocketAddr::from(([0, 0, 0, 0], target.port)))
            })
            .map(|dial| build_owner(&target, dial, tls_roots.as_deref()))
            .transpose()?;
        let resolver = if target.dial_addr.is_none() && !target.proxied() {
            let bootstrap = target
                .bootstrap
                .ok_or_else(|| "hostname forward is missing numeric bootstrap".to_owned())?;
            let version = target.bootstrap_version.unwrap_or(0);
            let mode = match version {
                0 => ResolutionMode::PreferIpv4Dual,
                4 => ResolutionMode::Ipv4,
                6 => ResolutionMode::Ipv6,
                _ => return Err("unsupported bootstrap_version".to_owned()),
            };
            let family = if mode == ResolutionMode::Ipv6 {
                AddressFamily::Ipv6
            } else {
                AddressFamily::Ipv4
            };
            let target_input = ResolutionTarget::new(&target.host, target.port, family)
                .map_err(|error| format!("invalid resolver target: {error}"))?;
            let bootstrap_input =
                BootstrapEndpoint::new(&bootstrap.ip().to_string(), bootstrap.port())
                    .map_err(|error| format!("invalid resolver bootstrap: {error}"))?;
            Some(Arc::new(
                BootstrapResolver::with_mode(
                    target_input,
                    bootstrap_input,
                    ResolutionPolicy::default(),
                    Arc::new(SystemClock),
                    mode,
                )
                .map_err(|error| format!("resolver setup failed: {error}"))?,
            ))
        } else {
            None
        };
        let initial_peer = target.dial_addr;
        Ok(Self {
            executable,
            entry_index,
            target,
            resolver,
            owner: crate::sharded::ShardedArc::new(owner),
            owner_update_mu: Mutex::new(()),
            active_peer: Mutex::new(initial_peer),
            tls_roots,
            legacy_upstream,
        })
    }

    #[must_use]
    pub const fn executable(&self) -> atomdns_sequence_core::ExecutableId {
        self.executable
    }

    #[must_use]
    pub const fn entry_index(&self) -> usize {
        self.entry_index
    }

    pub(crate) fn runtime_target(&self) -> Option<String> {
        self.active_peer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|address| address.to_string())
    }

    #[must_use]
    pub fn endpoint(&self) -> Endpoint {
        let dial = self
            .target
            .dial_addr
            .expect("resolver-backed forwards have no legacy endpoint");
        Endpoint::new(dial, self.target.scheme.endpoint_transport()).expect("validated endpoint")
    }

    #[must_use]
    pub fn upstream(&self) -> &Upstream {
        self.legacy_upstream
            .as_ref()
            .expect("resolver-backed forwards have no legacy upstream")
    }

    /// Performs one caller-owned exchange on the caller's Tokio runtime.
    /// Assembly remains pre-I/O; the request driver invokes this through the
    /// executable catalog after a listener admits a request.
    pub async fn exchange(
        &self,
        query: &[u8],
        deadline: std::time::Instant,
        cancellation: TransportCancellation,
    ) -> Result<ExchangeResponse, UpstreamError> {
        let shared = UpstreamAttemptLedger::default().into_shared();
        let slot = shared.borrow_mut().start(self.entry_index);
        let mut tracker = UpstreamAttemptTracker::new(shared, slot, cancellation.clone());
        let result = self
            .exchange_tracked(query, deadline, cancellation, &mut tracker)
            .await;
        let peer = tracker.peer();
        let transport = tracker.transport();
        let outcome = result
            .as_ref()
            .map(|_| UpstreamAttemptOutcome::Response)
            .unwrap_or_else(attempt_outcome);
        tracker.finish(peer, transport, outcome);
        result
    }

    async fn exchange_tracked(
        &self,
        query: &[u8],
        deadline: std::time::Instant,
        cancellation: TransportCancellation,
        tracker: &mut UpstreamAttemptTracker,
    ) -> Result<ExchangeResponse, UpstreamError> {
        let deadline = deadline.min(std::time::Instant::now() + self.target.query_timeout);
        let (owner_slot, peer) = if let Some(resolver) = &self.resolver {
            let context = ExchangeContext::new(deadline, cancellation.clone());
            let published = Box::pin(resolver.resolve(context))
                .await
                .map_err(|_| UpstreamError::Connect)?;
            let peer = published.dial();
            let current = self.owner.get();
            let matches_active = *self
                .active_peer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                == Some(peer);
            let slot = if !matches_active || current.is_none() {
                let _update_guard = self
                    .owner_update_mu
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let recheck = self.owner.get();
                let mut active = self
                    .active_peer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if *active != Some(peer) || recheck.is_none() {
                    let next = Arc::new(Some(
                        build_owner(&self.target, peer, self.tls_roots.as_deref())
                            .map_err(|_| UpstreamError::Connect)?,
                    ));
                    let _previous = self.owner.replace(Arc::clone(&next));
                    *active = Some(peer);
                    next
                } else {
                    recheck
                }
            } else {
                current
            };
            (slot, Some(peer))
        } else {
            (self.owner.get(), self.target.dial_addr)
        };
        let owner = owner_slot.as_ref().as_ref().ok_or(UpstreamError::Connect)?;
        let transport = match self.target.scheme {
            ForwardScheme::Udp => UpstreamTransport::Udp,
            ForwardScheme::Tcp => UpstreamTransport::Tcp,
            ForwardScheme::Tls => UpstreamTransport::Tls,
            ForwardScheme::Https => UpstreamTransport::Https,
            ForwardScheme::H3 => UpstreamTransport::H3,
            ForwardScheme::Quic => UpstreamTransport::Quic,
        };
        tracker.phase(peer, Some(transport));
        owner.exchange(query, deadline, cancellation, tracker).await
    }

    async fn close(&self) {
        let previous = self.owner.replace(Arc::new(None));
        if let Some(owner) = previous.as_ref() {
            owner.close().await;
        }
        if let Some(legacy) = &self.legacy_upstream {
            let _ = legacy.close().await;
        }
        if let Some(resolver) = &self.resolver {
            let _ = resolver.close().await;
        }
    }
}

/// The SOCKS5 route of a proxied target: the proxy resolves a host name when
/// the target has no numeric address.
fn socks5_route(target: &ForwardTargetConfig) -> Option<atomdns_upstream_core::socks5::Route> {
    let proxy = target.socks5.as_deref().filter(|_| target.proxied())?;
    let domain = target.dial_addr.is_none().then_some(target.host.as_str());
    Some(atomdns_upstream_core::socks5::Route::new(proxy, domain))
}

fn build_owner(
    target: &ForwardTargetConfig,
    dial: std::net::SocketAddr,
    tls_roots: Option<&rustls::RootCertStore>,
) -> Result<ForwardOwner, String> {
    let route = socks5_route(target);
    match target.scheme {
        ForwardScheme::Udp => {
            let endpoint =
                Endpoint::new(dial, Transport::Udp).map_err(|error| error.to_string())?;
            Ok(ForwardOwner::Udp {
                policy: UdpTcpPolicy::new(endpoint),
                legacy: Upstream::new(endpoint),
            })
        }
        ForwardScheme::Tcp => {
            let endpoint =
                Endpoint::new(dial, Transport::Tcp).map_err(|error| error.to_string())?;
            let (mut reuse, mut fallback) = (ReuseOwner::new(endpoint), Upstream::new(endpoint));
            if let Some(route) = route {
                reuse = reuse.with_socks5(route.clone());
                fallback = fallback.with_socks5(route);
            }
            Ok(ForwardOwner::Tcp { reuse, fallback })
        }
        ForwardScheme::Tls => {
            let identity = ServerIdentity::new(&target.host).map_err(|error| error.to_string())?;
            let mut endpoint =
                DotEndpoint::new(dial, identity).map_err(|error| error.to_string())?;
            if let Some(route) = route {
                endpoint = endpoint.with_socks5(route);
            }
            let policy = tls_policy(target.insecure_skip_verify, tls_roots)?;
            let fallback = DotUpstream::new(endpoint.clone(), policy.clone())
                .map_err(|error| error.to_string())?;
            let reuse =
                SecureReuseOwner::new(endpoint, policy).map_err(|error| error.to_string())?;
            Ok(ForwardOwner::Dot { reuse, fallback })
        }
        ForwardScheme::Https | ForwardScheme::H3 => {
            let mut endpoint =
                DohEndpoint::new(&target.service, dial).map_err(|error| error.to_string())?;
            if let Some(route) = route {
                endpoint = endpoint.with_socks5(route);
            }
            let policy = tls_policy(target.insecure_skip_verify, tls_roots)?;
            if target.scheme == ForwardScheme::H3 {
                Doh3ReuseUpstream::new(endpoint, policy)
                    .map(ForwardOwner::H3)
                    .map_err(|error| error.to_string())
            } else {
                let reuse =
                    DohReuseOwner::new(endpoint, policy).map_err(|error| error.to_string())?;
                Ok(ForwardOwner::Doh { reuse })
            }
        }
        ForwardScheme::Quic => {
            let identity = ServerIdentity::new(&target.host).map_err(|error| error.to_string())?;
            let endpoint = DoqEndpoint::new(dial, identity).map_err(|error| error.to_string())?;
            let policy = tls_policy(target.insecure_skip_verify, tls_roots)?;
            DoqReuseUpstream::new(endpoint, policy)
                .map(ForwardOwner::Doq)
                .map_err(|error| error.to_string())
        }
    }
}

/// Failures that can occur before the native host owns a listener.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssemblyError {
    Config(ConfigError),
    Cache(CacheAdapterError),
    Catalog(String),
    ListenerConflict(String),
    Runtime(String),
}

impl std::fmt::Display for AssemblyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => error.fmt(formatter),
            Self::Cache(error) => write!(formatter, "cache setup failed: {error}"),
            Self::Catalog(message) => write!(formatter, "forward catalog setup failed: {message}"),
            Self::ListenerConflict(message) => {
                write!(formatter, "listener resource conflict: {message}")
            }
            Self::Runtime(message) => write!(formatter, "runtime setup failed: {message}"),
        }
    }
}

impl std::error::Error for AssemblyError {}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use atomdns_sequence_core::ExecutableId;
    use atomdns_upstream_core::{
        Endpoint, LifecycleState, Transport, TransportCancellation, UpstreamError,
    };

    use super::{AssemblyError, ForwardCatalog, HostAssembly, HostOptions, HostRuntime};
    use crate::config::{ConfigError, ForwardConfig};

    const UDP: &str = include_str!("../../../tests/phase5a-baseline/configs/forward-udp.yaml");

    #[test]
    fn valid_graph_is_pre_io_and_invalid_graph_never_reaches_assembly() {
        let host = HostAssembly::from_yaml(UDP).expect("valid graph must assemble");
        assert_eq!(host.config().listener.listen.port(), 15353);
        assert_eq!(
            host.endpoint().expect("primary endpoint").address().port(),
            15453
        );
        assert_eq!(
            host.forward()
                .expect("primary forward")
                .upstream()
                .lifecycle_state(),
            LifecycleState::Open
        );

        let options = HostOptions::with_deadline(Duration::from_millis(1))
            .with_cancellation(TransportCancellation::new());
        assert_eq!(options.request_deadline, Duration::from_millis(1));
        assert!(options.cancellation.is_some());

        let error = host
            .runtime()
            .block_on(host.forward().expect("primary forward").exchange(
                &[],
                Instant::now() + Duration::from_secs(1),
                TransportCancellation::new(),
            ));
        assert!(matches!(error, Err(UpstreamError::InvalidRequest(_))));

        let invalid = UDP.replace("level: error", "level: 7");
        assert!(matches!(
            HostAssembly::from_yaml(&invalid),
            Err(AssemblyError::Config(ConfigError { .. }))
        ));
    }

    #[test]
    fn capture_records_each_attempt_rcode_and_address_presence() {
        use crate::config::{ForwardScheme, ForwardTargetConfig};
        use crate::observer::UpstreamAttemptOutcome;

        let target = ForwardTargetConfig {
            scheme: ForwardScheme::Udp,
            service: "192.0.2.53:53".to_owned(),
            host: "192.0.2.53".to_owned(),
            port: 53,
            dial_addr: Some("192.0.2.53:53".parse().expect("address")),
            bootstrap: None,
            bootstrap_version: None,
            query_timeout: Duration::from_secs(5),
            insecure_skip_verify: false,
            socks5: None,
        };
        let (_, question) = atomdns_dns_core::parse_query(&[
            0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0, 5, b'c', b'a', b'p', b't', b'u', 0, 0,
            28, 0, 1,
        ])
        .expect("query");
        let servfail = [
            0x12, 0x34, 0x81, 0x82, 0, 1, 0, 0, 0, 0, 0, 0, 5, b'c', b'a', b'p', b't', b'u', 0, 0,
            28, 0, 1,
        ];
        let mut with_address = servfail;
        with_address[3] = 0x80;
        let mut with_address = with_address.to_vec();
        with_address[7] = 1;
        with_address.extend_from_slice(&[0xc0, 0x0c, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        with_address
            .extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

        // NOERROR in the header, extended rcode 1 in the OPT TTL: BADVERS (16).
        let mut badvers = servfail.to_vec();
        badvers[3] = 0x80;
        badvers[11] = 1;
        badvers.extend_from_slice(&[0, 0, 41, 16, 0, 1, 0, 0, 0, 0, 0]);
        let lines: Vec<serde_json::Value> = [
            super::attempt_line("t-1", &target, 1, &question, Ok(&servfail)),
            super::attempt_line("t-1", &target, 0, &question, Ok(&with_address)),
            super::attempt_line(
                "t-1",
                &target,
                2,
                &question,
                Err(UpstreamAttemptOutcome::TimedOut),
            ),
            super::attempt_line("t-1", &target, 3, &question, Ok(&badvers)),
        ]
        .iter()
        .map(|line| serde_json::from_str(line).expect("capture JSON"))
        .collect();
        let lines: Vec<_> = lines.iter().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["msg"], "dns upstream attempt");
        assert_eq!(lines[0]["logger_name"], "upstream");
        assert_eq!(lines[0]["trace_id"], "t-1");
        assert_eq!(lines[0]["domain"], "captu");
        assert_eq!(lines[0]["qtype"], 28);
        assert_eq!(lines[0]["upstream"], "192.0.2.53:53");
        assert_eq!(lines[0]["entry_index"], 1);
        assert_eq!(lines[0]["outcome"], "response");
        assert_eq!(lines[0]["rcode"], 2);
        assert_eq!(lines[0]["has_address"], false);
        assert_eq!(lines[1]["rcode"], 0);
        assert_eq!(lines[1]["has_address"], true);
        assert_eq!(lines[2]["outcome"], "timedout");
        assert!(lines[2].get("rcode").is_none());
        assert_eq!(lines[3]["rcode"], 16, "extended rcode from the OPT record");
    }

    #[test]
    fn audit_retention_defaults_to_the_frozen_hundred_thousand_record_limit() {
        assert_eq!(HostOptions::default().audit_capacity, 100_000);
    }

    #[test]
    fn catalog_closes_all_distinct_forward_owners_and_rejects_duplicates() {
        let endpoint_a = Endpoint::new("127.0.0.1:1".parse().expect("endpoint"), Transport::Udp)
            .expect("endpoint");
        let endpoint_b = Endpoint::new("127.0.0.1:2".parse().expect("endpoint"), Transport::Udp)
            .expect("endpoint");
        let configs = vec![
            ForwardConfig {
                tag: "a".to_owned(),
                upstream_tag: None,
                endpoint: endpoint_a,
                executable: ExecutableId(1),
            },
            ForwardConfig {
                tag: "b".to_owned(),
                upstream_tag: None,
                endpoint: endpoint_b,
                executable: ExecutableId(2),
            },
        ];
        let catalog = ForwardCatalog::from_configs(&configs).expect("distinct catalog");
        assert_eq!(
            catalog.forward(ExecutableId(1)).expect("a").endpoint(),
            endpoint_a
        );
        assert_eq!(
            catalog.forward(ExecutableId(2)).expect("b").endpoint(),
            endpoint_b
        );
        let duplicate = vec![configs[0].clone(), configs[0].clone()];
        assert!(ForwardCatalog::from_configs(&duplicate).is_err());

        let runtime = HostRuntime::new().expect("runtime");
        runtime.block_on(catalog.close_all());
        assert_eq!(
            catalog
                .forward(ExecutableId(1))
                .expect("a")
                .upstream()
                .lifecycle_state(),
            LifecycleState::Closed
        );
        assert_eq!(
            catalog
                .forward(ExecutableId(2))
                .expect("b")
                .upstream()
                .lifecycle_state(),
            LifecycleState::Closed
        );
    }

    #[test]
    fn seeded_rotation_also_selects_the_single_leg_start() {
        let endpoint = Endpoint::new("127.0.0.1:1".parse().expect("endpoint"), Transport::Udp)
            .expect("endpoint");
        let config = ForwardConfig {
            tag: "rotating".to_owned(),
            upstream_tag: None,
            endpoint,
            executable: ExecutableId(3),
        };
        let catalog = ForwardCatalog::from_configs_with_seed(&[config], 5).expect("catalog");
        let first = catalog.rotation_start(4);
        let second = catalog.rotation_start(4);
        assert_eq!(first, 1);
        assert_ne!(first, second);
        assert_eq!(
            ForwardCatalog::selected_owner_indices(4, 1, first),
            vec![first]
        );
        assert_eq!(
            ForwardCatalog::selected_owner_indices(4, 3, first),
            vec![first, (first + 1) % 4, (first + 2) % 4]
        );
    }

    #[test]
    fn forward_catalog_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ForwardCatalog>();
        assert_send_sync::<super::ForwardAdapter>();
        assert_send_sync::<HostOptions>();
    }

    #[test]
    fn worker_count_policy_defaults_auto_on_linux_and_respects_overrides() {
        use super::resolve_worker_count_from;
        // Linux auto scaling: 1–2 core routers stay at 1–2, 4–8 core scale out, >8 caps at 8.
        assert_eq!(resolve_worker_count_from(None, None, 1, true), 1);
        assert_eq!(resolve_worker_count_from(None, None, 2, true), 2);
        assert_eq!(resolve_worker_count_from(None, None, 4, true), 4);
        assert_eq!(resolve_worker_count_from(None, None, 8, true), 8);
        assert_eq!(resolve_worker_count_from(None, None, 32, true), 8);
        // Env var auto / 0 / invalid fall back to auto.
        assert_eq!(resolve_worker_count_from(None, Some("auto"), 4, true), 4);
        assert_eq!(resolve_worker_count_from(None, Some("AUTO"), 4, true), 4);
        assert_eq!(resolve_worker_count_from(None, Some("0"), 4, true), 4);
        assert_eq!(resolve_worker_count_from(None, Some("bogus"), 4, true), 4);
        // Explicit env var override clamps to 1..=64.
        assert_eq!(resolve_worker_count_from(None, Some("1"), 8, true), 1);
        assert_eq!(resolve_worker_count_from(None, Some("12"), 4, true), 12);
        assert_eq!(resolve_worker_count_from(None, Some("999"), 4, true), 64);
        // Explicit HostOptions override wins over env var on Linux.
        assert_eq!(resolve_worker_count_from(Some(3), Some("1"), 8, true), 3);
        // Non-Linux always runs 1 worker.
        assert_eq!(resolve_worker_count_from(None, None, 8, false), 1);
        assert_eq!(resolve_worker_count_from(None, Some("4"), 8, false), 1);
        assert_eq!(resolve_worker_count_from(Some(4), None, 8, false), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn multi_worker_reuseport_serves_udp_tcp_and_shuts_down_cleanly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let udp_probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp_port = udp_probe.local_addr().unwrap().port();
        drop(udp_probe);
        let tcp_probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp_probe.local_addr().unwrap().port();
        drop(tcp_probe);

        let yaml = format!(
            r#"log: {{level: error}}
plugins:
  - tag: unused_fwd
    type: forward
    args:
      upstreams:
        - addr: "udp://127.0.0.1:15999"
  - tag: local_hosts
    type: hosts
    args:
      entries:
        - "multi.example 192.0.2.42"
  - tag: main_cache
    type: cache
    args: {{size: 64}}
  - tag: main
    type: sequence
    args:
      - exec: $main_cache
      - exec: $local_hosts
      - exec: accept
  - tag: udp_in
    type: udp_server
    args: {{entry: main, listen: "127.0.0.1:{udp_port}", enable_audit: true}}
  - tag: tcp_in
    type: tcp_server
    args: {{entry: main, listen: "127.0.0.1:{tcp_port}", idle_timeout: 5, enable_audit: true}}
"#
        );
        let config = crate::compile_yaml(&yaml).unwrap();
        let host = HostAssembly::with_options(config, HostOptions::default().with_workers(4))
            .expect("4-worker assembly");
        host.block_on(async {
            let bound = host.bind_host().await.expect("bind 4 workers");
            let shutdown = atomdns_upstream_core::TransportCancellation::new();
            let serve_task = tokio::task::spawn_local(bound.serve(shutdown.clone()));

            // Send 32 UDP queries from distinct ephemeral client sockets so the
            // kernel's SO_REUSEPORT 4-tuple hash spreads traffic across workers.
            let query = |id: u16| -> Vec<u8> {
                let mut q = Vec::from(id.to_be_bytes());
                q.extend_from_slice(&[
                    1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 5, b'm', b'u', b'l', b't', b'i', 7, b'e', b'x',
                    b'a', b'm', b'p', b'l', b'e', 0, 0, 1, 0, 1,
                ]);
                q
            };
            let udp_target: std::net::SocketAddr = format!("127.0.0.1:{udp_port}").parse().unwrap();
            for i in 0..32_u16 {
                let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let req = query(0x5000 + i);
                sock.send_to(&req, udp_target).await.unwrap();
                let mut buf = [0_u8; 512];
                let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut buf))
                    .await
                    .expect("udp reply timeout")
                    .expect("udp recv");
                assert_eq!(&buf[..2], &(0x5000 + i).to_be_bytes());
                assert!(n >= 12);
            }

            // Send 16 pipelined TCP queries on 4 separate connections (4 each).
            let tcp_target: std::net::SocketAddr = format!("127.0.0.1:{tcp_port}").parse().unwrap();
            for conn in 0..4_u16 {
                let mut stream = tokio::net::TcpStream::connect(tcp_target).await.unwrap();
                let mut batch = Vec::new();
                for j in 0..4_u16 {
                    let q = query(0x6000 + conn * 16 + j);
                    batch.extend_from_slice(&(q.len() as u16).to_be_bytes());
                    batch.extend_from_slice(&q);
                }
                stream.write_all(&batch).await.unwrap();
                for j in 0..4_u16 {
                    let mut len_buf = [0_u8; 2];
                    tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut len_buf))
                        .await
                        .expect("tcp len timeout")
                        .expect("tcp len");
                    let len = usize::from(u16::from_be_bytes(len_buf));
                    let mut body = vec![0_u8; len];
                    stream.read_exact(&mut body).await.unwrap();
                    assert_eq!(&body[..2], &(0x6000 + conn * 16 + j).to_be_bytes());
                }
            }

            tokio::time::timeout(Duration::from_secs(2), async {
                while host.metrics_snapshot().completed_total < 48 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("all 48 queries recorded");
            assert_eq!(host.metrics_snapshot().completed_total, 48);
            assert_eq!(host.metrics_snapshot().send_succeeded_total, 48);

            shutdown.cancel();
            serve_task
                .await
                .expect("serve join")
                .expect("clean 4-worker shutdown");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn multi_worker_enforces_cross_instance_exclusivity_port_zero_wildcard_and_clean_rebind() {
        use super::{HostRunError, TcpServerError, UdpServerError};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let make_yaml = |udp_listen: &str, tcp_listen: &str| {
            format!(
                r#"log: {{level: error}}
plugins:
  - tag: unused_fwd
    type: forward
    args: {{upstreams: [{{addr: "udp://127.0.0.1:15999"}}]}}
  - tag: local_hosts
    type: hosts
    args: {{entries: ["excl.example 192.0.2.88"]}}
  - tag: main
    type: sequence
    args:
      - exec: $local_hosts
      - exec: accept
  - tag: udp_in
    type: udp_server
    args: {{entry: main, listen: "{udp_listen}", enable_audit: false}}
  - tag: tcp_in
    type: tcp_server
    args: {{entry: main, listen: "{tcp_listen}", idle_timeout: 5, enable_audit: false}}
"#
            )
        };
        let query = |id: u16| -> Vec<u8> {
            let mut q = Vec::from(id.to_be_bytes());
            q.extend_from_slice(&[
                1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 4, b'e', b'x', b'c', b'l', 7, b'e', b'x', b'a',
                b'm', b'p', b'l', b'e', 0, 0, 1, 0, 1,
            ]);
            q
        };

        // 1. Port 0 + IPv6 dual-stack wildcard (`[::]:0`) across 4 workers AND 1 worker.
        // YAML rejects port 0 at parse time, so mutate the compiled listeners to port 0
        // to exercise `bind_host()`'s ephemeral-port primary + sibling resolution path.
        for workers in [1_usize, 4_usize] {
            let mut config = crate::compile_yaml(&make_yaml("[::]:15353", "[::]:15354")).unwrap();
            for listener in &mut config.listeners {
                listener.listen.set_port(0);
            }
            config.listener.listen.set_port(0);
            let host = HostAssembly::with_options(
                config,
                HostOptions::default().with_workers(workers),
            )
            .unwrap();
            let ports = host.block_on(async {
                let bound = host.bind_host().await.unwrap();
                let udp_addr = bound.dns[0].local_addr().unwrap();
                let tcp_addr = bound.dns[1].local_addr().unwrap();
                assert_ne!(udp_addr.port(), 0);
                assert_ne!(tcp_addr.port(), 0);

                // Second 4-worker AND 1-worker instances on the same resolved ports must fail AddrInUse.
                // Run the competing `HostAssembly` on its own OS thread because each `HostAssembly`
                // owns a Tokio runtime that must not be dropped inside another async runtime.
                for second_workers in [1_usize, 4_usize] {
                    let udp_yaml =
                        make_yaml(&format!("[::]:{}", udp_addr.port()), "127.0.0.1:15355");
                    let dup_udp_err = std::thread::spawn(move || {
                        let mut cfg = crate::compile_yaml(&udp_yaml).unwrap();
                        cfg.listeners[1].listen.set_port(0);
                        let dup = HostAssembly::with_options(
                            cfg,
                            HostOptions::default().with_workers(second_workers),
                        )
                        .unwrap();
                        dup.block_on(dup.bind_host()).err().expect("UDP dup must fail")
                    })
                    .join()
                    .unwrap();
                    assert!(
                        matches!(
                            dup_udp_err,
                            HostRunError::Udp(UdpServerError::Bind(ref io))
                                if io.kind() == std::io::ErrorKind::AddrInUse
                        ),
                        "expected UDP AddrInUse (workers={workers}/{second_workers}), got {dup_udp_err:?}"
                    );

                    let tcp_yaml =
                        make_yaml("127.0.0.1:15356", &format!("[::]:{}", tcp_addr.port()));
                    let dup_tcp_err = std::thread::spawn(move || {
                        let mut cfg = crate::compile_yaml(&tcp_yaml).unwrap();
                        cfg.listeners[0].listen.set_port(0);
                        cfg.listener.listen.set_port(0);
                        let dup = HostAssembly::with_options(
                            cfg,
                            HostOptions::default().with_workers(second_workers),
                        )
                        .unwrap();
                        dup.block_on(dup.bind_host()).err().expect("TCP dup must fail")
                    })
                    .join()
                    .unwrap();
                    assert!(
                        matches!(
                            dup_tcp_err,
                            HostRunError::Tcp(TcpServerError::Bind(ref io))
                                if io.kind() == std::io::ErrorKind::AddrInUse
                        ),
                        "expected TCP AddrInUse (workers={workers}/{second_workers}), got {dup_tcp_err:?}"
                    );
                }

                // Serve and answer IPv4 queries on the dual-stack wildcard listeners.
                let shutdown = atomdns_upstream_core::TransportCancellation::new();
                let serving = tokio::task::spawn_local(bound.serve(shutdown.clone()));

                for i in 0..16_u16 {
                    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                    sock.send_to(&query(0x7000 + i), ("127.0.0.1", udp_addr.port()))
                        .await
                        .unwrap();
                    let mut buf = [0_u8; 512];
                    let (n, _) =
                        tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut buf))
                            .await
                            .unwrap()
                            .unwrap();
                    assert_eq!(&buf[n - 4..n], &[192, 0, 2, 88]);
                }
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", tcp_addr.port()))
                    .await
                    .unwrap();
                let q = query(0x7100);
                stream
                    .write_all(&u16::try_from(q.len()).unwrap().to_be_bytes())
                    .await
                    .unwrap();
                stream.write_all(&q).await.unwrap();
                let mut len_buf = [0_u8; 2];
                tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut len_buf))
                    .await
                    .unwrap()
                    .unwrap();
                let mut body = vec![0_u8; usize::from(u16::from_be_bytes(len_buf))];
                stream.read_exact(&mut body).await.unwrap();
                assert_eq!(&body[body.len() - 4..], &[192, 0, 2, 88]);

                shutdown.cancel();
                serving.await.unwrap().unwrap();
                (udp_addr.port(), tcp_addr.port())
            });
            // Rebind exact same UDP & TCP ports immediately after shutdown.
            let rebound = HostAssembly::with_options(
                crate::compile_yaml(&make_yaml(
                    &format!("[::]:{}", ports.0),
                    &format!("[::]:{}", ports.1),
                ))
                .unwrap(),
                HostOptions::default().with_workers(workers),
            )
            .unwrap();
            rebound.block_on(async {
                let bound2 = rebound.bind_host().await.expect("rebind after shutdown");
                drop(bound2);
            });
        }

        // 2. Overlapping addresses within a single config (`[::]:P` + `127.0.0.1:P`) fail bind cleanly.
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let overlap_yaml = format!(
            r#"log: {{level: error}}
plugins:
  - tag: unused_fwd
    type: forward
    args: {{upstreams: [{{addr: "udp://127.0.0.1:15999"}}]}}
  - tag: main
    type: sequence
    args: [{{exec: reject 3}}]
  - tag: wild
    type: udp_server
    args: {{entry: main, listen: "[::]:{port}", enable_audit: false}}
  - tag: v4
    type: udp_server
    args: {{entry: main, listen: "127.0.0.1:{port}", enable_audit: false}}
"#
        );
        let overlap = HostAssembly::with_options(
            crate::compile_yaml(&overlap_yaml).unwrap(),
            HostOptions::default().with_workers(4),
        )
        .unwrap();
        overlap.block_on(async {
            let err = overlap
                .bind_host()
                .await
                .err()
                .expect("overlapping listeners must fail");
            assert!(
                matches!(
                    err,
                    HostRunError::Udp(UdpServerError::Bind(ref io))
                        if io.kind() == std::io::ErrorKind::AddrInUse
                ),
                "expected AddrInUse for overlapping config listeners, got {err:?}"
            );
        });
    }

    #[test]
    fn udp_exchange_future_stays_compact() {
        let adapter = super::ForwardAdapter::new(
            ExecutableId(0),
            Endpoint::new("127.0.0.1:5353".parse().unwrap(), Transport::Udp).unwrap(),
        );
        let fut = adapter.exchange(
            &[0_u8; 12],
            Instant::now() + Duration::from_secs(1),
            TransportCancellation::new(),
        );
        let size = std::mem::size_of_val(&fut);
        // Boxing cold TCP/DoT/DoH/H3/DoQ and hostname-resolver futures keeps
        // every inline UDP exchange leg compact (~1-3 KiB instead of >15 KiB).
        assert!(
            size <= 4_096,
            "ForwardAdapter::exchange future regressed to {size} bytes (limit 4096)"
        );
    }
}
