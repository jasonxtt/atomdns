use atomdns_matcher_core::IpPrefixList;
use atomdns_upstream_core::TransportCancellation;
use hickory_proto::op::Message;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use atomdns_cache_core::{CacheConfig, CacheError, NativeCache};
use atomdns_dns_core::{
    QueryError, ResponseError, ResponseQuestion, observe_response_metadata,
    patch_response_id_ra_in_place, validate_response,
};

use crate::config::CacheId;
use crate::sharded::{SHARD_COUNT, ShardedCounter, current_shard_index};

const CACHE_CAPACITY: u64 = 64;
const CACHE_LAZY_TTL_SECS: u32 = 0;
const CLASS_IN: u16 = 1;
const RCODE_NOERROR: u16 = 0;
const RCODE_SERVFAIL: u16 = 2;
const RCODE_NXDOMAIN: u16 = 3;
const RETENTION_FALLBACK_SECS: u32 = 5;
const RETENTION_NXDOMAIN_SECS: u32 = 30;
const RETENTION_MAX_NOERROR_SECS: u32 = 300;

/// A monotonic clock expressed in the same elapsed-second epoch for every
/// operation on one host-owned cache.
pub trait CacheClock: Send + Sync {
    /// Returns elapsed whole seconds since the clock's private epoch.
    fn now_seconds(&self) -> Result<i64, CacheAdapterError>;
    fn wall_seconds(&self) -> Result<i64, CacheAdapterError> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| CacheAdapterError::ClockOverflow)?;
        i64::try_from(elapsed.as_secs()).map_err(|_| CacheAdapterError::ClockOverflow)
    }
}

#[derive(Clone)]
pub(crate) struct MonotonicCacheClock {
    epoch: Instant,
}

impl MonotonicCacheClock {
    pub(crate) fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl CacheClock for MonotonicCacheClock {
    fn now_seconds(&self) -> Result<i64, CacheAdapterError> {
        i64::try_from(self.epoch.elapsed().as_secs()).map_err(|_| CacheAdapterError::ClockOverflow)
    }
}

/// A deterministic whole-second clock for adapter and request-driver tests.
#[derive(Clone)]
pub struct CacheTestClock {
    seconds: Arc<AtomicU64>,
    wall: Arc<AtomicU64>,
}

impl CacheTestClock {
    #[must_use]
    pub fn new(seconds: u64) -> Self {
        Self {
            seconds: Arc::new(AtomicU64::new(seconds)),
            wall: Arc::new(AtomicU64::new(seconds)),
        }
    }

    pub fn set_wall(&self, seconds: u64) {
        self.wall.store(seconds, Ordering::Relaxed);
    }

    pub fn set(&self, seconds: u64) {
        self.seconds.store(seconds, Ordering::Relaxed);
    }

    pub fn advance(&self, seconds: u64) {
        let _ = self
            .seconds
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_add(seconds))
            });
    }
}

impl CacheClock for CacheTestClock {
    fn wall_seconds(&self) -> Result<i64, CacheAdapterError> {
        i64::try_from(self.wall.load(Ordering::Relaxed))
            .map_err(|_| CacheAdapterError::ClockOverflow)
    }
    fn now_seconds(&self) -> Result<i64, CacheAdapterError> {
        i64::try_from(self.seconds.load(Ordering::Relaxed))
            .map_err(|_| CacheAdapterError::ClockOverflow)
    }
}

/// Errors from the native adapter boundary. A malformed query is a caller
/// error; malformed responses are admission misses rather than a reason to
/// alter the W1 forwarding result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheAdapterError {
    InvalidQuery,
    Cache(CacheError),
    ClockOverflow,
    ExpiryOverflow,
    Dump(String),
    Io(String),
    Closed,
}

impl std::fmt::Display for CacheAdapterError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dump(error) => write!(formatter, "invalid cache dump: {error}"),
            Self::Io(error) => write!(formatter, "cache persistence: {error}"),
            Self::Closed => formatter.write_str("cache owner is closed"),
            Self::InvalidQuery => formatter.write_str("invalid cache query"),
            Self::Cache(error) => error.fmt(formatter),
            Self::ClockOverflow => formatter.write_str("cache clock overflow"),
            Self::ExpiryOverflow => formatter.write_str("cache expiry overflow"),
        }
    }
}

impl std::error::Error for CacheAdapterError {}

impl From<CacheError> for CacheAdapterError {
    fn from(error: CacheError) -> Self {
        Self::Cache(error)
    }
}

/// One host-owned adapter around one owned cache-core store.
#[derive(Clone)]
pub struct NativeCacheAdapter {
    cache: Arc<NativeCache>,
    clock: Arc<dyn CacheClock>,
    lazy_ttl: u32,
    enable_ecs: bool,
    exclusions: Arc<IpPrefixList>,
    owner: Arc<CacheOwner>,
    dump_file: Option<std::path::PathBuf>,
    dump_interval: u64,
}

impl NativeCacheAdapter {
    /// Creates the native Phase 5A cache with the reviewed fixed W2 capacity.
    pub fn new() -> Result<Self, CacheAdapterError> {
        Self::with_clock(Arc::new(MonotonicCacheClock::new()))
    }

    /// Creates a cache with an injected clock. The clock is private to this
    /// cache instance, so stored and lookup timestamps cannot mix epochs.
    pub fn with_clock(clock: Arc<dyn CacheClock>) -> Result<Self, CacheAdapterError> {
        Self::with_capacity_and_clock(CACHE_CAPACITY, clock)
    }

    /// Creates a cache with the injected clock and the reviewed lazy window.
    pub fn with_options_and_clock(
        capacity: u64,
        lazy_cache_ttl_secs: u32,
        clock: Arc<dyn CacheClock>,
    ) -> Result<Self, CacheAdapterError> {
        let cache = NativeCache::new(CacheConfig {
            capacity,
            lazy_cache_ttl_secs,
            flags: 0,
        })?;
        Ok(Self {
            cache: Arc::new(cache),
            clock,
            lazy_ttl: lazy_cache_ttl_secs,
            enable_ecs: false,
            owner: Arc::new(CacheOwner::new()),
            dump_file: None,
            dump_interval: 600,
            exclusions: Arc::new({
                let mut list = IpPrefixList::new();
                list.rebuild();
                list
            }),
        })
    }

    /// Creates a cache with the configured positive size. Only the entry
    /// capacity is configurable here; the lazy TTL and eligibility model stay
    /// the reviewed W2 contract.
    pub fn with_capacity_and_clock(
        capacity: u64,
        clock: Arc<dyn CacheClock>,
    ) -> Result<Self, CacheAdapterError> {
        Self::with_options_and_clock(capacity, CACHE_LAZY_TTL_SECS, clock)
    }

    #[must_use]
    pub fn with_ecs(mut self, enabled: bool) -> Self {
        self.enable_ecs = enabled;
        self
    }
    pub fn with_exclusions(mut self, prefixes: &[String]) -> Self {
        let mut list = IpPrefixList::new();
        for prefix in prefixes {
            let valid = prefix.split_once('/').and_then(|(ip, bits)| {
                let ip = ip.parse::<std::net::IpAddr>().ok()?;
                let bits = bits.parse::<u8>().ok()?;
                (bits <= if ip.is_ipv4() { 32 } else { 128 }).then_some((ip, bits))
            });
            if let Some((ip, bits)) = valid {
                list.append(ip, bits);
            } else {
                crate::diag::warn_line!("cache: skipping invalid exclude_ip CIDR {prefix:?}");
            }
        }
        list.rebuild();
        self.exclusions = Arc::new(list);
        self
    }

    /// Wraps this store as a one-entry catalog at [`CacheId(0)`](CacheId).
    ///
    /// This is the single-cache seam used by the request driver unit tests and
    /// by embedders that compile exactly one cache. Production hosts build the
    /// catalog from the compiled configuration instead.
    #[must_use]
    pub fn catalog(&self) -> CacheCatalog {
        CacheCatalog::from_adapters(vec![self.clone()])
    }

    /// Test constructor using a deterministic clock and a fresh store.
    pub fn for_test(clock: CacheTestClock) -> Result<Self, CacheAdapterError> {
        Self::with_clock(Arc::new(clock))
    }

    /// Returns the key bytes used by the in-memory native cache.
    pub fn key_for_query(&self, query: &[u8]) -> Result<Option<Vec<u8>>, CacheAdapterError> {
        key_for_query(query, self.enable_ecs)
    }

    /// Looks up an eligible query and patches the response copy for its ID.
    pub fn lookup(&self, query: &[u8]) -> Result<Option<Vec<u8>>, CacheAdapterError> {
        Ok(self.lookup_entry(query)?.map(|entry| entry.response))
    }

    pub fn lookup_entry(&self, query: &[u8]) -> Result<Option<CacheHit>, CacheAdapterError> {
        self.lookup_entry_counted(query, true)
    }
    pub(crate) fn lookup_entry_counted(
        &self,
        query: &[u8],
        foreground: bool,
    ) -> Result<Option<CacheHit>, CacheAdapterError> {
        if foreground {
            self.owner.queries.inc();
        }

        if self.owner.failed.load(Ordering::Acquire) {
            return Err(CacheAdapterError::Closed);
        }
        let Some((key, request_id)) = query_key_and_id(query, self.enable_ecs)? else {
            return Ok(None);
        };
        let now = self.clock.now_seconds()?;
        let Some(lookup) = self.cache.lookup(&key, now)? else {
            return Ok(None);
        };
        if foreground {
            self.owner.hits.inc();
            if lookup.state == atomdns_cache_core::LookupState::Lazy {
                self.owner.lazy_hits.inc();
            }
        }
        // `lookup.response` is already this caller's private TTL-adjusted copy,
        // so the ID and RA bit are written in place.
        let mut response = lookup.response;
        patch_response_id_ra_in_place(&mut response, request_id)
            .map_err(|_| CacheAdapterError::InvalidQuery)?;
        Ok(Some(CacheHit {
            origin: lookup
                .attachment
                .as_ref()
                .and_then(|attachment| {
                    attachment.downcast_ref::<atomdns_sequence_core::ResponseOrigin>()
                })
                .cloned(),
            response,
            domain_set: String::from_utf8(lookup.domain_set)
                .map_err(|_| CacheAdapterError::InvalidQuery)?,
            state: lookup.state,
        }))
    }

    /// Arms one request-local publication token after an eligible query miss.
    pub fn begin_store(&self, query: &[u8]) -> Result<Option<PendingStore>, CacheAdapterError> {
        let generation = self.owner.generation.load(Ordering::Acquire);
        let Some((key, _, question)) = query_key_question(query, self.enable_ecs)? else {
            return Ok(None);
        };
        Ok(Some(PendingStore {
            adapter: self.clone(),
            key,
            question,
            generation,
            flight: None,
        }))
    }

    /// Single-pass cache lookup with optional miss singleflight admission.
    ///
    /// Computes the cache key at most once for both hit and miss paths. When
    /// `allow_singleflight` is true and another request is already resolving
    /// the same `(cache, key)`, returns [`CacheLookupOrFlight::Follower`] so
    /// concurrent misses coalesce into a single upstream resolution.
    pub(crate) fn lookup_or_begin_flight(
        &self,
        query: &[u8],
        foreground: bool,
        allow_lazy: bool,
        allow_singleflight: bool,
    ) -> Result<CacheLookupOrFlight, CacheAdapterError> {
        if foreground {
            self.owner.queries.inc();
        }
        if self.owner.failed.load(Ordering::Acquire) {
            return Err(CacheAdapterError::Closed);
        }
        let Some((key, header, question)) = query_key_question(query, self.enable_ecs)? else {
            return Ok(CacheLookupOrFlight::Bypass);
        };
        // Capture generation before observing the lookup miss so any Flush or
        // Import committing after this lookup invalidates the pending store.
        let generation = self.owner.generation.load(Ordering::Acquire);
        let now = self.clock.now_seconds()?;
        if let Some(lookup) = self.cache.lookup(&key, now)? {
            if lookup.state == atomdns_cache_core::LookupState::Fresh || allow_lazy {
                if foreground {
                    self.owner.hits.inc();
                    if lookup.state == atomdns_cache_core::LookupState::Lazy {
                        self.owner.lazy_hits.inc();
                    }
                }
                let mut response = lookup.response;
                patch_response_id_ra_in_place(&mut response, header.id)
                    .map_err(|_| CacheAdapterError::InvalidQuery)?;
                return Ok(CacheLookupOrFlight::Hit(CacheHit {
                    origin: lookup
                        .attachment
                        .as_ref()
                        .and_then(|attachment| {
                            attachment.downcast_ref::<atomdns_sequence_core::ResponseOrigin>()
                        })
                        .cloned(),
                    response,
                    domain_set: String::from_utf8(lookup.domain_set)
                        .map_err(|_| CacheAdapterError::InvalidQuery)?,
                    state: lookup.state,
                }));
            }
        }
        let flight = if allow_singleflight
            && !self.owner.stopped.load(Ordering::Acquire)
            && !self.owner.failed.load(Ordering::Acquire)
            && !self.owner.blocked.load(Ordering::Acquire)
        {
            match self.owner.inflight.acquire(&key) {
                AcquireFlight::Leader(guard) => Some(guard),
                AcquireFlight::Follower(waiter) => {
                    return Ok(CacheLookupOrFlight::Follower(waiter));
                }
            }
        } else {
            None
        };
        Ok(CacheLookupOrFlight::Leader(PendingStore {
            adapter: self.clone(),
            key,
            question,
            generation,
            flight,
        }))
    }

    pub(crate) fn record_coalesced_hit(&self, lazy: bool) {
        self.owner.hits.inc();
        if lazy {
            self.owner.lazy_hits.inc();
        }
    }

    pub(crate) fn owner_id(&self) -> usize {
        Arc::as_ptr(&self.owner) as usize
    }

    #[cfg(test)]
    pub(crate) fn inflight_len(&self) -> usize {
        self.owner.inflight.len()
    }

    /// Admits an owner-owned refresh without waiting or queueing. A follower
    /// does not build an execution future or take another concurrency slot.
    pub fn start_refresh<F: Future<Output = ()> + 'static>(
        &self,
        query: &[u8],
        build: impl FnOnce(PendingStore, TransportCancellation, Instant) -> F,
    ) -> Result<bool, CacheAdapterError> {
        let Some(token) = self.begin_store(query)? else {
            return Ok(false);
        };
        if self.owner.stopped.load(Ordering::Acquire) || self.owner.failed.load(Ordering::Acquire) {
            return Ok(false);
        }
        let key = token.key.clone();
        {
            let mut active = self
                .owner
                .active
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if active.contains(&key) || active.len() >= 256 {
                return Ok(false);
            }
            active.insert(key.clone());
        }
        let guard = RefreshGuard {
            owner: self.owner.clone(),
            key,
        };
        let cancellation = self.owner.cancellation.child_token();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let work = build(token, cancellation.clone(), deadline);
        let mut tasks = self
            .owner
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while let Some(result) = tasks.try_join_next() {
            if result.is_err() {
                self.owner.failed.store(true, Ordering::Release);
            }
        }
        tasks.spawn_local(async move {
            let _guard = guard;
            tokio::select! {
                () = cancellation.cancelled() => {},
                () = tokio::time::sleep_until(deadline.into()) => {},
                () = work => {},
            }
        });
        Ok(true)
    }

    #[must_use]
    pub fn pending_refreshes(&self) -> usize {
        self.owner
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn stop_admission(&self) {
        self.owner.stopped.store(true, Ordering::Release);
        let _fence = self.owner.lock_management_commit();
        drop(_fence);
        self.owner.inflight.abandon_all();
    }

    pub async fn stop_refreshes(&self) -> Result<(), CacheAdapterError> {
        self.owner.stopped.store(true, Ordering::Release);
        self.owner.cancellation.cancel();
        self.join_refreshes().await
    }

    async fn join_refreshes(&self) -> Result<(), CacheAdapterError> {
        let mut drain = RefreshDrain::new(self.owner.clone());
        while let Some(tasks) = drain.tasks.last_mut() {
            while let Some(result) = tasks.join_next().await {
                if result.is_err() {
                    self.owner.failed.store(true, Ordering::Release);
                }
            }
            drain.tasks.pop();
        }
        if self.owner.failed.load(Ordering::Acquire) {
            return Err(CacheAdapterError::Cache(CacheError::Internal));
        }
        Ok(())
    }

    #[must_use]
    pub fn with_persistence(mut self, path: Option<std::path::PathBuf>, interval: u64) -> Self {
        self.dump_file = path;
        self.dump_interval = interval;
        self
    }

    #[cfg(test)]
    pub(crate) fn inject_refresh_join_failure(&self) {
        self.owner.failed.store(true, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn inject_persist_fault(&self, fault: crate::managed::PersistFault) {
        *self
            .owner
            .fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = fault;
    }
    #[doc(hidden)]
    pub fn inject_persist_gate(&self, gate: crate::managed::PersistGate) {
        *self
            .owner
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(gate);
    }
    #[doc(hidden)]
    pub fn inject_publish_gate(&self, gate: crate::managed::PersistGate) {
        *self
            .owner
            .publish_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(gate);
        self.owner.has_publish_gate.store(true, Ordering::Release);
    }
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.owner.revision.load(Ordering::Acquire)
            != self.owner.clean_revision.load(Ordering::Acquire)
    }
    fn check_version_headroom(&self) -> Result<(), CacheAdapterError> {
        if self.owner.generation.load(Ordering::Acquire) == u64::MAX
            || self.owner.revision.load(Ordering::Acquire) == u64::MAX
        {
            return Err(CacheAdapterError::ExpiryOverflow);
        }
        Ok(())
    }
    fn prepare_import(
        &self,
        bytes: &[u8],
    ) -> Result<Vec<atomdns_cache_core::PreparedNativeEntry>, CacheAdapterError> {
        let wall = self.clock.wall_seconds()?;
        let now = self.clock.now_seconds()?;
        if wall < 0 {
            return Err(CacheAdapterError::ClockOverflow);
        }
        let mut prepared = Vec::new();
        for mut entry in crate::cache_dump::decode(bytes)? {
            let [stored, msg, cache] = entry.wall_times.ok_or(CacheAdapterError::InvalidQuery)?;
            if stored < 0 || msg < stored || cache < stored || stored > wall {
                return Err(CacheAdapterError::Dump("invalid timestamps".into()));
            }
            let metadata = observe_response_metadata(&entry.response)
                .map_err(|_| CacheAdapterError::InvalidQuery)?;
            let question = metadata
                .question
                .as_ref()
                .ok_or(CacheAdapterError::InvalidQuery)?;
            let flags = *entry.key.first().ok_or(CacheAdapterError::InvalidQuery)?;
            let mut flags_wire = vec![0; 4];
            flags_wire[3] = ((flags & 1) << 5) | ((flags & 2) << 3);
            let base = encode_key(
                &flags_wire,
                &question.qname_wire,
                question.qtype,
                flags & 4 != 0,
            )
            .ok_or(CacheAdapterError::InvalidQuery)?;
            let normalized = normalize_dump_key(&entry.key, &base, self.enable_ecs);
            if flags & !7 != 0
                || question.qclass != CLASS_IN
                || metadata.opcode != 0
                || metadata.truncated
                || metadata.has_opt
                || normalized.is_none()
                || validate_response(&entry.response).is_err()
                || std::str::from_utf8(&entry.domain_set).is_err()
            {
                return Err(CacheAdapterError::Dump(
                    "ineligible key, response or domain_set".into(),
                ));
            }
            entry.key = normalized.ok_or(CacheAdapterError::InvalidQuery)?;
            // Validate even expired entries: malformed data never hides behind expiry.
            let convert = |at: i64| {
                now.checked_add(
                    at.checked_sub(wall)
                        .ok_or(CacheAdapterError::ExpiryOverflow)?,
                )
                .ok_or(CacheAdapterError::ExpiryOverflow)
            };
            entry.times = [convert(stored)?, convert(msg)?, convert(cache)?];
            let expired = cache <= wall || (msg <= wall && self.lazy_ttl == 0);
            let item = atomdns_cache_core::PreparedNativeEntry::new(entry)?;
            if !expired {
                prepared.push(item);
            }
        }
        Ok(prepared)
    }
    pub fn dump(&self) -> Result<Vec<u8>, CacheAdapterError> {
        let entries =
            self.cache
                .snapshot_bounded(self.clock.now_seconds()?, 100_000, 64 * 1024 * 1024)?;
        crate::cache_dump::encode(&entries)
    }

    async fn transaction(&self, operation: ManagementOperation) -> Result<(), CacheAdapterError> {
        if self.owner.stopped.load(Ordering::Acquire) || self.owner.failed.load(Ordering::Acquire) {
            return Err(CacheAdapterError::Closed);
        }
        let (send, receive) = tokio::sync::oneshot::channel();
        let adapter = self.clone();
        {
            let mut tasks = self
                .owner
                .management
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while let Some(result) = tasks.try_join_next() {
                if result.is_err() {
                    self.owner.failed.store(true, Ordering::Release);
                }
            }
            tasks.spawn_local(async move {
                let _guard = adapter.owner.management_gate.lock().await;
                let _fatal = CommitGuard {
                    owner: adapter.owner.clone(),
                };
                let result = adapter.commit_operation(operation).await;
                let _ = send.send(result);
            });
        }
        receive.await.map_err(|_| {
            self.owner.failed.store(true, Ordering::Release);
            self.owner.stopped.store(true, Ordering::Release);
            CacheAdapterError::Closed
        })?
    }
    pub async fn import_dump(&self, bytes: Vec<u8>) -> Result<(), CacheAdapterError> {
        self.transaction(ManagementOperation::Import(bytes)).await
    }
    pub async fn flush(&self) -> Result<(), CacheAdapterError> {
        self.transaction(ManagementOperation::Flush).await
    }
    pub async fn save(&self) -> Result<(), CacheAdapterError> {
        self.transaction(ManagementOperation::Save).await
    }
    async fn commit_operation(
        &self,
        operation: ManagementOperation,
    ) -> Result<(), CacheAdapterError> {
        if self.owner.failed.load(Ordering::Acquire) {
            return Err(CacheAdapterError::Closed);
        }
        match operation {
            ManagementOperation::Import(bytes) => {
                let entries = self.prepare_import(&bytes)?;
                self.check_version_headroom()?;
                let _guard = CommitGuard {
                    owner: self.owner.clone(),
                };
                {
                    let _commit_write = self.owner.lock_management_commit();
                    self.cache.merge_prepared(entries);
                    self.owner.generation.fetch_add(1, Ordering::AcqRel);
                    self.owner.revision.fetch_add(1, Ordering::AcqRel);
                }
                self.owner.inflight.abandon_all();
            }
            ManagementOperation::Flush => {
                self.check_version_headroom()?;
                let bytes = crate::cache_dump::encode(&[])?;
                self.owner.blocked.store(true, Ordering::Release);
                let _guard = CommitGuard {
                    owner: self.owner.clone(),
                };
                if let Some(path) = &self.dump_file {
                    self.persist(path.clone(), bytes).await?;
                }
                // All recoverable operations precede rename. No await/error follows this commit.
                {
                    let _commit_write = self.owner.lock_management_commit();
                    self.cache.flush();
                    self.owner.generation.fetch_add(1, Ordering::AcqRel);
                    let revision = self.owner.revision.fetch_add(1, Ordering::AcqRel) + 1;
                    if self.dump_file.is_some() {
                        self.owner.clean_revision.store(revision, Ordering::Release);
                    }
                }
                self.owner.inflight.abandon_all();
                crate::memory::release_free_memory();
            }
            ManagementOperation::Save => {
                let path = self
                    .dump_file
                    .clone()
                    .ok_or_else(|| CacheAdapterError::Dump("no dump_file configured".into()))?;
                let revision = self.owner.revision.load(Ordering::Acquire);
                let bytes = self.dump()?;
                self.persist(path, bytes).await?;
                // A publication during disk I/O remains dirty.
                self.owner.clean_revision.store(revision, Ordering::Release);
            }
        }
        Ok(())
    }
    async fn persist(
        &self,
        path: std::path::PathBuf,
        bytes: Vec<u8>,
    ) -> Result<(), CacheAdapterError> {
        let fault = std::mem::replace(
            &mut *self
                .owner
                .fault
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            crate::managed::PersistFault::None,
        );
        let gate = self
            .owner
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        tokio::task::spawn_blocking(move || {
            if let Some(gate) = gate {
                gate.wait();
            }
            persist_dump(&path, &bytes, fault)
        })
        .await
        .map_err(|e| CacheAdapterError::Io(e.to_string()))?
        .map_err(|e| CacheAdapterError::Io(e.to_string()))
    }
    async fn load_startup(&self) {
        if self.owner.loaded.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(path) = self.dump_file.clone() else {
            return;
        };
        let display = path.display().to_string();
        let read = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take((crate::cache_dump::MAX_COMPRESSED + 1) as u64)
                .read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        })
        .await;
        let result = match read {
            Ok(Ok(bytes)) => self.prepare_import(&bytes).map(|entries| {
                let _commit_write = self.owner.lock_management_commit();
                self.cache.merge_prepared(entries);
            }),
            Ok(Err(error)) => Err(CacheAdapterError::Io(error.to_string())),
            Err(error) => Err(CacheAdapterError::Io(error.to_string())),
        };
        if let Err(error) = result {
            crate::diag::warn_line!("cache startup {display}: {error}; starting empty");
        }
    }
    fn start_periodic(&self) {
        self.stage_periodic(None);
    }

    fn stage_periodic(
        &self,
        activation: Option<Arc<PeriodicActivation>>,
    ) -> Option<tokio::task::AbortHandle> {
        let mut periodic = self
            .owner
            .periodic
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.dump_file.is_none()
            || !periodic.is_empty()
            || self.owner.stopped.load(Ordering::Acquire)
        {
            return None;
        }
        let adapter = self.clone();
        let cancellation = self.owner.cancellation.clone();
        let task = periodic.spawn_local(async move {
            if let Some(activation) = activation {
                while !activation.active.load(Ordering::Acquire) {
                    tokio::select! {
                        () = cancellation.cancelled() => return,
                        () = activation.ready.notified() => {},
                    }
                }
            }
            loop {
                tokio::select! {
                    () = cancellation.cancelled() => break,
                    () = async {
                        if let Some(deadline) = Instant::now().checked_add(std::time::Duration::from_secs(adapter.dump_interval)) {
                            tokio::time::sleep_until(deadline.into()).await;
                        } else { std::future::pending::<()>().await; }
                    } => {},
                }
                let _guard = adapter.owner.management_gate.lock().await;
                if cancellation.is_cancelled() || adapter.owner.stopped.load(Ordering::Acquire) {
                    break;
                }
                if adapter.is_dirty() {
                    if let Err(error) = adapter.commit_operation(ManagementOperation::Save).await { crate::diag::error_line!("cache periodic save: {error}"); }
                }
            }
        });
        Some(task)
    }
    async fn finish_persistence(&self) -> Result<(), CacheAdapterError> {
        self.join_persistence(true).await
    }

    async fn join_persistence(&self, final_dump: bool) -> Result<(), CacheAdapterError> {
        self.stop_admission();
        self.owner.cancellation.cancel();
        let mut periodic = std::mem::take(
            &mut *self
                .owner
                .periodic
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut management = std::mem::take(
            &mut *self
                .owner
                .management
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut failed = self.owner.failed.load(Ordering::Acquire);
        while let Some(result) = periodic.join_next().await {
            failed |= result.is_err();
        }
        while let Some(result) = management.join_next().await {
            failed |= result.is_err();
        }
        if failed {
            self.owner.failed.store(true, Ordering::Release);
            return Err(CacheAdapterError::Closed);
        }
        if final_dump && self.dump_file.is_some() {
            self.commit_operation(ManagementOperation::Save).await?;
        }
        Ok(())
    }

    /// Returns an owned live snapshot with original wall and runtime timestamps.
    pub fn snapshot(
        &self,
    ) -> Result<Vec<atomdns_cache_core::NativeSnapshotEntry>, CacheAdapterError> {
        Ok(self.cache.snapshot(self.clock.now_seconds()?))
    }

    pub(crate) fn metrics(&self) -> Result<[u64; 4], CacheAdapterError> {
        Ok([
            self.owner.queries.sum(),
            self.owner.hits.sum(),
            self.owner.lazy_hits.sum(),
            self.cache.live_len(self.clock.now_seconds()?) as u64,
        ])
    }
    pub(crate) fn has_dump_file(&self) -> bool {
        self.dump_file.is_some()
    }

    /// Returns the underlying store count after cache-core maintenance.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.cache.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn normalize_dump_key(key: &[u8], base: &[u8], enable_ecs: bool) -> Option<Vec<u8>> {
    if key == base {
        return Some(base.to_vec());
    }
    if !enable_ecs {
        return None;
    }
    let suffix = key.strip_prefix(base)?;
    let (&length, text) = suffix.split_first()?;
    if length == 0 || usize::from(length) != text.len() {
        return None;
    }
    let subnet = crate::ecs::Subnet::dump_string(std::str::from_utf8(text).ok()?)?;
    let text = subnet.key_string();
    let mut normalized = base.to_vec();
    normalized.push(u8::try_from(text.len()).ok()?);
    normalized.extend_from_slice(text.as_bytes());
    Some(normalized)
}

/// One owner for native publication and refresh lifetime. No client token is
/// retained here; each task has an owner child cancellation and independent root.
struct PeriodicActivation {
    active: AtomicBool,
    ready: tokio::sync::Notify,
}
pub(crate) struct PreparedPeriodic {
    activation: Arc<PeriodicActivation>,
    tasks: Vec<tokio::task::AbortHandle>,
}
impl PreparedPeriodic {
    pub(crate) fn activate(&self) {
        self.activation.active.store(true, Ordering::Release);
        self.activation.ready.notify_waiters();
    }
}
impl Drop for PreparedPeriodic {
    fn drop(&mut self) {
        if !self.activation.active.load(Ordering::Acquire) {
            for task in &self.tasks {
                task.abort();
            }
        }
    }
}

const INFLIGHT_SHARDS: usize = 64;

fn inflight_shard_index(key: &[u8]) -> usize {
    let mut hash: usize = 2_166_136_261;
    for &byte in key {
        hash ^= usize::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash & (INFLIGHT_SHARDS - 1)
}

pub(crate) struct FlightHit {
    pub(crate) wire: Vec<u8>,
    pub(crate) domain_set: String,
    pub(crate) origin: Option<atomdns_sequence_core::ResponseOrigin>,
}

#[derive(Clone)]
pub(crate) enum FlightOutcome {
    Cached(Arc<FlightHit>),
    Uncacheable,
    Abandoned,
}

pub(crate) struct FlightWaiter {
    rx: tokio::sync::watch::Receiver<Option<FlightOutcome>>,
}

impl FlightWaiter {
    pub(crate) async fn wait(&mut self) -> FlightOutcome {
        if let Some(outcome) = self.rx.borrow().clone() {
            return outcome;
        }
        loop {
            if self.rx.changed().await.is_err() {
                return FlightOutcome::Abandoned;
            }
            if let Some(outcome) = self.rx.borrow_and_update().clone() {
                return outcome;
            }
        }
    }
}

pub(crate) enum CacheLookupOrFlight {
    Hit(CacheHit),
    Leader(PendingStore),
    Follower(FlightWaiter),
    Bypass,
}

struct InflightEntry {
    flight_id: u64,
    /// Lazily created only when the first follower joins so unique misses
    /// allocate zero channels and perform zero wakeups.
    tx: Option<tokio::sync::watch::Sender<Option<FlightOutcome>>>,
}

enum AcquireFlight {
    Leader(FlightLeaderGuard),
    Follower(FlightWaiter),
}

struct InflightTable {
    shards: [std::sync::Mutex<std::collections::HashMap<Vec<u8>, InflightEntry>>; INFLIGHT_SHARDS],
    next_id: std::sync::atomic::AtomicU64,
}

impl InflightTable {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(
                |_| std::sync::Mutex::new(std::collections::HashMap::new()),
            ),
            next_id: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn acquire(self: &Arc<Self>, key: &[u8]) -> AcquireFlight {
        let idx = inflight_shard_index(key);
        let mut shard = self.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = shard.get_mut(key) {
            let tx = entry
                .tx
                .get_or_insert_with(|| tokio::sync::watch::channel(None).0);
            return AcquireFlight::Follower(FlightWaiter { rx: tx.subscribe() });
        }
        let flight_id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let owned_key = key.to_vec();
        shard.insert(
            owned_key.clone(),
            InflightEntry {
                flight_id,
                tx: None,
            },
        );
        AcquireFlight::Leader(FlightLeaderGuard {
            table: Arc::clone(self),
            key: owned_key,
            flight_id,
            finished: false,
        })
    }

    fn remove_entry(
        &self,
        key: &[u8],
        flight_id: u64,
    ) -> Option<tokio::sync::watch::Sender<Option<FlightOutcome>>> {
        let idx = inflight_shard_index(key);
        let mut shard = self.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shard
            .get(key)
            .is_some_and(|entry| entry.flight_id == flight_id)
        {
            shard.remove(key).and_then(|entry| entry.tx)
        } else {
            None
        }
    }

    fn abandon_all(&self) {
        let mut senders = Vec::new();
        for shard in &self.shards {
            let mut guard = shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (_, entry) in guard.drain() {
                if let Some(tx) = entry.tx {
                    senders.push(tx);
                }
            }
        }
        for tx in senders {
            let _ = tx.send(Some(FlightOutcome::Abandoned));
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len()
            })
            .sum()
    }
}

struct FlightLeaderGuard {
    table: Arc<InflightTable>,
    key: Vec<u8>,
    flight_id: u64,
    finished: bool,
}

impl FlightLeaderGuard {
    fn finish_cached(
        mut self,
        wire: Vec<u8>,
        domain_set: &str,
        origin: Option<atomdns_sequence_core::ResponseOrigin>,
    ) {
        self.finished = true;
        if let Some(tx) = self.table.remove_entry(&self.key, self.flight_id) {
            let hit = Arc::new(FlightHit {
                wire,
                domain_set: domain_set.to_owned(),
                origin,
            });
            let _ = tx.send(Some(FlightOutcome::Cached(hit)));
        }
    }

    fn finish_with(mut self, outcome: FlightOutcome) {
        self.finished = true;
        if let Some(tx) = self.table.remove_entry(&self.key, self.flight_id) {
            let _ = tx.send(Some(outcome));
        }
    }
}

impl Drop for FlightLeaderGuard {
    fn drop(&mut self) {
        if !self.finished {
            if let Some(tx) = self.table.remove_entry(&self.key, self.flight_id) {
                let _ = tx.send(Some(FlightOutcome::Abandoned));
            }
        }
    }
}

#[repr(align(64))]
struct PaddedCommitSlot(RwLock<()>);

struct CacheOwner {
    // Hot read-only flags & versions stay away from the sharded counters below.
    generation: AtomicU64,
    revision: AtomicU64,
    clean_revision: AtomicU64,
    blocked: AtomicBool,
    loaded: AtomicBool,
    stopped: AtomicBool,
    failed: AtomicBool,
    has_publish_gate: AtomicBool,
    // 16-shard cache-line-padded commit fence shared between cache publications
    // (per-thread shard read lock) and management commits (Flush/Import take
    // all 16 write locks in fixed ascending order). Never touched on cache hits.
    commit_fence: Box<[PaddedCommitSlot; SHARD_COUNT]>,
    // Hot per-query counters use cache-line-padded sharded counters so
    // multi-core cache hits never bounce a shared atomic cache line.
    queries: ShardedCounter,
    hits: ShardedCounter,
    lazy_hits: ShardedCounter,
    fault: Mutex<crate::managed::PersistFault>,
    gate: Mutex<Option<crate::managed::PersistGate>>,
    publish_gate: Mutex<Option<crate::managed::PersistGate>>,
    management_gate: Arc<tokio::sync::Mutex<()>>,
    management: Mutex<tokio::task::JoinSet<()>>,
    periodic: Mutex<tokio::task::JoinSet<()>>,
    cancellation: TransportCancellation,
    host_shutdown: Mutex<Option<TransportCancellation>>,
    active: Mutex<BTreeSet<Vec<u8>>>,
    inflight: Arc<InflightTable>,
    tasks: Mutex<tokio::task::JoinSet<()>>,
    interrupted_refresh_joins: Mutex<Vec<tokio::task::JoinSet<()>>>,
}

impl CacheOwner {
    fn lock_publish_shard(&self) -> RwLockReadGuard<'_, ()> {
        self.commit_fence[current_shard_index()]
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_management_commit(&self) -> [RwLockWriteGuard<'_, ()>; SHARD_COUNT] {
        std::array::from_fn(|index| {
            self.commit_fence[index]
                .0
                .write()
                .unwrap_or_else(PoisonError::into_inner)
        })
    }

    fn wait_publish_gate_if_injected(&self) {
        if !self.has_publish_gate.load(Ordering::Acquire) {
            return;
        }
        let gate = {
            let mut slot = self
                .publish_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let gate = slot.take();
            if slot.is_none() {
                self.has_publish_gate.store(false, Ordering::Release);
            }
            gate
        };
        if let Some(gate) = gate {
            gate.wait();
        }
    }
}
// Cancellation must return pending joins to their supervisor rather than
// dropping JoinSet (which aborts the safe shared refreshes).
struct RefreshDrain {
    owner: Arc<CacheOwner>,
    tasks: Vec<tokio::task::JoinSet<()>>,
}
impl RefreshDrain {
    fn new(owner: Arc<CacheOwner>) -> Self {
        let mut tasks = std::mem::take(
            &mut *owner
                .interrupted_refresh_joins
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        tasks.push(std::mem::take(
            &mut *owner.tasks.lock().unwrap_or_else(PoisonError::into_inner),
        ));
        Self { owner, tasks }
    }
}
impl Drop for RefreshDrain {
    fn drop(&mut self) {
        self.owner
            .interrupted_refresh_joins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .append(&mut self.tasks);
    }
}

impl CacheOwner {
    fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            revision: AtomicU64::new(0),
            clean_revision: AtomicU64::new(0),
            blocked: AtomicBool::new(false),
            loaded: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            has_publish_gate: AtomicBool::new(false),
            commit_fence: Box::new(std::array::from_fn(|_| PaddedCommitSlot(RwLock::new(())))),
            queries: ShardedCounter::new(),
            hits: ShardedCounter::new(),
            lazy_hits: ShardedCounter::new(),
            fault: Mutex::new(crate::managed::PersistFault::None),
            gate: Mutex::new(None),
            publish_gate: Mutex::new(None),
            management_gate: Arc::new(tokio::sync::Mutex::new(())),
            management: Mutex::new(tokio::task::JoinSet::new()),
            periodic: Mutex::new(tokio::task::JoinSet::new()),
            cancellation: TransportCancellation::new(),
            host_shutdown: Mutex::new(None),
            active: Mutex::new(BTreeSet::new()),
            inflight: Arc::new(InflightTable::new()),
            tasks: Mutex::new(tokio::task::JoinSet::new()),
            interrupted_refresh_joins: Mutex::new(Vec::new()),
        }
    }
}
enum ManagementOperation {
    Import(Vec<u8>),
    Flush,
    Save,
}
struct CommitGuard {
    owner: Arc<CacheOwner>,
}
impl Drop for CommitGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.owner.failed.store(true, Ordering::Release);
            self.owner.stopped.store(true, Ordering::Release);
            self.owner.cancellation.cancel();
            if let Some(shutdown) = self
                .owner
                .host_shutdown
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                shutdown.cancel();
            }
        }
        self.owner.blocked.store(false, Ordering::Release);
    }
}
static DUMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn persist_dump(
    path: &std::path::Path,
    bytes: &[u8],
    fault: crate::managed::PersistFault,
) -> std::io::Result<()> {
    use crate::managed::PersistFault;
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("dump target has no parent"))?;
    let number = DUMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".atomdns-cache-{}-{number}.tmp",
        std::process::id()
    ));
    let mut created = false;
    let result = (|| {
        if fault == PersistFault::WriteTemp {
            return Err(std::io::Error::other("injected temporary write failure"));
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        created = true;
        file.write_all(bytes)?;
        file.sync_all()?;
        if fault == PersistFault::Rename {
            return Err(std::io::Error::other("injected rename failure"));
        }
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() && created {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}
struct RefreshGuard {
    owner: Arc<CacheOwner>,
    key: Vec<u8>,
}
impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.owner
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// Every host-owned cache store, indexed by the compile-time [`CacheId`].
///
/// One compiled cache owns exactly one store: several named caches never share
/// an instance, and every inline `exec: cache` callsite gets its own. The
/// catalog is immutable once assembly finishes, so a request can hold a shared
/// reference for its whole lifetime without any interior locking.
#[derive(Clone)]
pub struct CacheCatalog {
    entries: Arc<Vec<NativeCacheAdapter>>,
}

fn same_cache_options(
    old: &crate::config::CachePluginConfig,
    next: &crate::config::CachePluginConfig,
) -> bool {
    old.tag == next.tag
        && old.kind == next.kind
        && old.capacity == next.capacity
        && old.enable_ecs == next.enable_ecs
        && old.lazy_cache_ttl_secs == next.lazy_cache_ttl_secs
        && old.dump_file == next.dump_file
        && old.dump_interval_secs == next.dump_interval_secs
        && old.exclude_ip == next.exclude_ip
}

fn same_cache_dependencies(
    old_config: &crate::config::CompiledConfig,
    old: &crate::config::CachePluginConfig,
    next_config: &crate::config::CompiledConfig,
    next: &crate::config::CachePluginConfig,
) -> bool {
    old_config
        .cache_dependencies
        .get(old.id.0)
        .and_then(Option::as_ref)
        .zip(
            next_config
                .cache_dependencies
                .get(next.id.0)
                .and_then(Option::as_ref),
        )
        .is_some_and(|(previous, next)| previous == next)
}

/// Holds every current cache owner's persistence lock and rejects late cache
/// publications while a managed policy transaction crosses its durable point.
// S5 wires this S3 persistence gate to managed HTTP mutations.
#[allow(dead_code)]
pub(crate) struct PolicyTransactionGate {
    owners: Vec<Arc<CacheOwner>>,
    _guards: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for PolicyTransactionGate {
    fn drop(&mut self) {
        for owner in &self.owners {
            owner.blocked.store(false, Ordering::Release);
        }
    }
}

impl CacheCatalog {
    pub(crate) fn invalidated_dump_paths(
        old_config: &crate::config::CompiledConfig,
        new_config: &crate::config::CompiledConfig,
    ) -> Vec<std::path::PathBuf> {
        let mut paths = std::collections::BTreeSet::new();
        for old in &old_config.caches {
            let reusable = new_config
                .caches
                .iter()
                .find(|next| same_cache_options(old, next))
                .is_some_and(|next| same_cache_dependencies(old_config, old, new_config, next));
            if !reusable {
                if let Some(path) = &old.dump_file {
                    paths.insert(path.clone());
                }
            }
        }
        for next in &new_config.caches {
            let reusable = old_config
                .caches
                .iter()
                .find(|old| same_cache_options(old, next))
                .is_some_and(|old| same_cache_dependencies(old_config, old, new_config, next));
            if !reusable {
                if let Some(path) = &next.dump_file {
                    paths.insert(path.clone());
                }
            }
        }
        paths.into_iter().collect()
    }

    // S5 wires this S3 persistence gate to managed HTTP mutations.
    #[allow(dead_code)]
    pub(crate) async fn acquire_policy_transaction_gate(&self) -> PolicyTransactionGate {
        let mut seen = std::collections::BTreeSet::new();
        let owners: Vec<_> = self
            .entries
            .iter()
            .filter_map(|adapter| {
                let address = Arc::as_ptr(&adapter.owner) as usize;
                seen.insert(address).then(|| adapter.owner.clone())
            })
            .collect();
        let mut guards = Vec::with_capacity(owners.len());
        for owner in &owners {
            guards.push(owner.management_gate.clone().lock_owned().await);
        }
        for owner in &owners {
            owner.blocked.store(true, Ordering::Release);
            let _fence = owner.lock_management_commit();
        }
        PolicyTransactionGate {
            owners,
            _guards: guards,
        }
    }

    /// Stops exclusive old owners before the policy gate is released. In
    /// particular, a periodic writer already queued on its persistence lock
    /// must not recreate the old dump after the candidate runtime is visible.
    pub(crate) fn fence_exclusive_to(&self, live: &CacheCatalog) {
        for adapter in self.entries.iter() {
            if !live
                .entries
                .iter()
                .any(|next| Arc::ptr_eq(&adapter.owner, &next.owner))
            {
                adapter.stop_admission();
                adapter.owner.cancellation.cancel();
            }
        }
    }

    pub(crate) fn reuse_matching(
        &self,
        current: &CacheCatalog,
        old_config: &crate::config::CompiledConfig,
        new_config: &crate::config::CompiledConfig,
    ) -> Self {
        Self::from_adapters(
            new_config
                .caches
                .iter()
                .map(|next| {
                    old_config
                        .caches
                        .iter()
                        .find(|old| same_cache_options(old, next))
                        .and_then(|old| {
                            same_cache_dependencies(old_config, old, new_config, next)
                                .then(|| current.get(old.id).cloned())
                                .flatten()
                        })
                        .unwrap_or_else(|| self.get(next.id).expect("candidate cache IDs").clone())
                })
                .collect(),
        )
    }

    pub(crate) async fn retire_exclusive_to(
        &self,
        live: &CacheCatalog,
    ) -> Result<(), CacheAdapterError> {
        let mut failure = None;
        for owner in self.entries.iter() {
            if !live
                .entries
                .iter()
                .any(|next| Arc::ptr_eq(&owner.owner, &next.owner))
            {
                owner.stop_admission();
                if let Err(error) = owner.stop_refreshes().await {
                    failure.get_or_insert(error);
                }
                if let Err(error) = owner.join_persistence(false).await {
                    failure.get_or_insert(error);
                }
            } else {
                // Preserve safe background work, but join its old snapshot's
                // finite refresh leases before retiring that metric registry.
                if let Err(error) = owner.join_refreshes().await {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Builds a catalog whose index is the [`CacheId`] of each adapter.
    #[must_use]
    pub fn from_adapters(entries: Vec<NativeCacheAdapter>) -> Self {
        Self {
            entries: Arc::new(entries),
        }
    }

    /// Resolves one compiled cache identity to its store.
    #[must_use]
    pub fn get(&self, id: CacheId) -> Option<&NativeCacheAdapter> {
        self.entries.get(id.0)
    }

    pub fn stop_admission(&self) {
        for owner in self.entries.iter() {
            owner.stop_admission();
        }
    }

    pub async fn stop_refreshes(&self) -> Result<(), CacheAdapterError> {
        let mut error = None;
        for owner in self.entries.iter() {
            if let Err(failure) = owner.stop_refreshes().await {
                error = Some(failure);
            }
        }
        error.map_or(Ok(()), Err)
    }

    pub(crate) async fn load_startup(&self) {
        for owner in self.entries.iter() {
            owner.load_startup().await;
        }
    }
    pub(crate) fn prepare_periodic(&self, shutdown: &TransportCancellation) -> PreparedPeriodic {
        let activation = Arc::new(PeriodicActivation {
            active: AtomicBool::new(false),
            ready: tokio::sync::Notify::new(),
        });
        let mut tasks = Vec::new();
        for owner in self.entries.iter() {
            *owner
                .owner
                .host_shutdown
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(shutdown.clone());
            if let Some(task) = owner.stage_periodic(Some(activation.clone())) {
                tasks.push(task);
            }
        }
        PreparedPeriodic { activation, tasks }
    }

    pub(crate) fn start_periodic(&self, shutdown: &TransportCancellation) {
        for owner in self.entries.iter() {
            *owner
                .owner
                .host_shutdown
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(shutdown.clone());
            owner.start_periodic();
        }
    }
    pub(crate) async fn finish_persistence(&self) -> Result<(), CacheAdapterError> {
        let mut failures = Vec::new();
        for (id, owner) in self.entries.iter().enumerate() {
            if let Err(error) = owner.finish_persistence().await {
                failures.push(format!("cache {id}: {error}"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CacheAdapterError::Io(failures.join("; ")))
        }
    }
    /// The summed raw store length. This is a maintenance count, not the
    /// live-entry count that management surfaces must report.
    #[must_use]
    pub fn raw_entry_count(&self) -> u64 {
        self.entries.iter().map(NativeCacheAdapter::len).sum()
    }
}

/// Distinct response origins kept for sharing on one thread. Origins name
/// configured upstreams, so a few dozen cover every entry; a miss only costs
/// one separate allocation.
const SHARED_ORIGIN_SLOTS: usize = 64;

/// Returns an attachment equal to `origin`, reusing a live one already held by
/// another entry. Entries from one upstream carry equal origins, so sharing
/// saves one allocation (~100 bytes) per cache entry
/// (docs/rust/validation-records/11-24-memory-composition.md).
pub(crate) fn shared_origin_attachment(
    origin: atomdns_sequence_core::ResponseOrigin,
) -> atomdns_cache_core::NativeAttachment {
    thread_local! {
        static ORIGINS: RefCell<Vec<(
            atomdns_sequence_core::ResponseOrigin,
            atomdns_cache_core::WeakAttachment,
        )>> = const { RefCell::new(Vec::new()) };
    }
    ORIGINS.with(|slots| {
        let mut slots = slots.borrow_mut();
        if let Some(live) = slots
            .iter()
            .find(|(known, _)| *known == origin)
            .and_then(|(_, weak)| weak.upgrade())
        {
            return live;
        }
        slots.retain(|(_, weak)| weak.upgrade().is_some());
        if slots.len() >= SHARED_ORIGIN_SLOTS {
            slots.remove(0);
        }
        let attachment = atomdns_cache_core::NativeAttachment::new(origin.clone());
        slots.push((origin, attachment.downgrade()));
        attachment
    })
}

/// One request-owned cache publication token. Dropping it is the normal path
/// for cancellation, failed execution, malformed responses, and local errors.
pub struct CacheHit {
    pub origin: Option<atomdns_sequence_core::ResponseOrigin>,
    pub response: Vec<u8>,
    pub domain_set: String,
    pub state: atomdns_cache_core::LookupState,
}

pub struct PendingStore {
    adapter: NativeCacheAdapter,
    key: Vec<u8>,
    question: ResponseQuestion,
    generation: u64,
    flight: Option<FlightLeaderGuard>,
}

impl PendingStore {
    pub(crate) fn same_owner(&self, adapter: &NativeCacheAdapter) -> bool {
        Arc::ptr_eq(&self.adapter.owner, &adapter.owner)
    }

    pub(crate) fn owner_id(&self) -> usize {
        self.adapter.owner_id()
    }

    fn finish_uncacheable(&mut self) {
        if let Some(flight) = self.flight.take() {
            flight.finish_with(FlightOutcome::Uncacheable);
        }
    }

    /// Validates and publishes one successful upstream response. Consuming the
    /// token makes duplicate publication impossible at the API boundary.
    pub fn publish(self, response: &[u8]) -> Result<bool, CacheAdapterError> {
        self.publish_with_domain(response, "")
    }

    pub fn publish_with_domain(
        self,
        response: &[u8],
        domain_set: &str,
    ) -> Result<bool, CacheAdapterError> {
        self.publish_with_origin(response, domain_set, None)
    }

    pub(crate) fn publish_with_origin(
        mut self,
        response: &[u8],
        domain_set: &str,
        origin: Option<atomdns_sequence_core::ResponseOrigin>,
    ) -> Result<bool, CacheAdapterError> {
        if self.adapter.owner.blocked.load(Ordering::Acquire)
            || self.adapter.owner.failed.load(Ordering::Acquire)
            || self.adapter.owner.stopped.load(Ordering::Acquire)
            || self.generation != self.adapter.owner.generation.load(Ordering::Acquire)
        {
            return Ok(false);
        }
        if self.adapter.owner.revision.load(Ordering::Acquire) == u64::MAX {
            return Err(CacheAdapterError::ExpiryOverflow);
        }
        let Some(admission) = atomdns_dns_core::observe_cache_admission(
            response,
            &self.question.qname_wire,
            self.question.qtype,
            self.question.qclass,
        ) else {
            self.finish_uncacheable();
            return Ok(false);
        };
        if !self.adapter.exclusions.is_empty() {
            let addresses = atomdns_dns_core::observe_answer_addresses(response)?;
            if addresses
                .iter()
                .any(|ip| self.adapter.exclusions.contains(*ip))
            {
                self.finish_uncacheable();
                return Ok(false);
            }
        }
        // Decode/re-encode when removing OPT: names and known name-bearing RDATA
        // are rebuilt with new compression offsets, never sliced from a packet.
        let (clean, minimal_ttl, record_count) = if admission.has_opt {
            let mut message = match Message::from_vec(response) {
                Ok(msg) => msg,
                Err(_) => {
                    self.finish_uncacheable();
                    return Ok(false);
                }
            };
            if message
                .extensions()
                .as_ref()
                .is_some_and(|edns| edns.version() != 0 || edns.rcode_high() != 0)
            {
                self.finish_uncacheable();
                return Ok(false);
            }
            *message.extensions_mut() = None;
            let wire = match message.to_vec() {
                Ok(wire) => wire,
                Err(_) => {
                    self.finish_uncacheable();
                    return Ok(false);
                }
            };
            let ttl = atomdns_dns_core::observe_response_ttl(&wire)?;
            (wire, ttl.minimal_ttl, ttl.record_count)
        } else {
            (
                response.to_vec(),
                admission.minimal_ttl,
                admission.record_count,
            )
        };
        let retention = retention_seconds(
            admission.rcode,
            admission.answer_count,
            minimal_ttl,
            record_count,
        );
        let stored_at = self.adapter.clock.now_seconds()?;
        let wall = self.adapter.clock.wall_seconds()?;
        if wall < 0 {
            return Err(CacheAdapterError::ClockOverflow);
        }
        let cache_ttl = if admission.rcode == RCODE_NOERROR && self.adapter.lazy_ttl > 0 {
            self.adapter.lazy_ttl
        } else {
            retention
        };
        let add = |at: i64, ttl: u32| {
            at.checked_add(i64::from(ttl))
                .ok_or(CacheAdapterError::ExpiryOverflow)
        };
        let times = [
            stored_at,
            add(stored_at, retention)?,
            add(stored_at, cache_ttl)?,
        ];
        let wall_times = [wall, add(wall, retention)?, add(wall, cache_ttl)?];
        let attachment = origin.clone().map(shared_origin_attachment);

        // Deterministic concurrency test seam (never triggers in production).
        self.adapter.owner.wait_publish_gate_if_injected();

        // Final eligibility check, cache write, and revision bump share one
        // short sharded commit fence with Flush/Import so an older generation
        // cannot land in a newly flushed or imported table. Singleflight
        // notifications happen strictly outside the commit fence.
        let committed = {
            let _commit_read = self.adapter.owner.lock_publish_shard();
            if self.adapter.owner.blocked.load(Ordering::Acquire)
                || self.adapter.owner.failed.load(Ordering::Acquire)
                || self.adapter.owner.stopped.load(Ordering::Acquire)
                || self.generation != self.adapter.owner.generation.load(Ordering::Acquire)
            {
                Ok(false)
            } else if self.adapter.owner.revision.load(Ordering::Acquire) == u64::MAX {
                Err(CacheAdapterError::ExpiryOverflow)
            } else {
                self.adapter.cache.store_timed_with_attachment(
                    &self.key,
                    &clean,
                    domain_set.as_bytes(),
                    times,
                    Some(wall_times),
                    attachment,
                )?;
                self.adapter.owner.revision.fetch_add(1, Ordering::AcqRel);
                Ok(true)
            }
        }?;
        if !committed {
            return Ok(false);
        }
        if let Some(flight) = self.flight.take() {
            flight.finish_cached(clean, domain_set, origin);
        }
        Ok(true)
    }
}

fn query_key_and_id(
    query: &[u8],
    enabled: bool,
) -> Result<Option<(Vec<u8>, u16)>, CacheAdapterError> {
    let Some((key, header, _)) = query_key_question(query, enabled)? else {
        return Ok(None);
    };
    Ok(Some((key, header.id)))
}

fn query_key_question(
    query: &[u8],
    enabled: bool,
) -> Result<Option<(Vec<u8>, atomdns_dns_core::QueryHeader, ResponseQuestion)>, CacheAdapterError> {
    let (header, question) = atomdns_dns_core::parse_query(query).map_err(|error| match error {
        QueryError::Parse(_) | QueryError::Unsupported(_) => CacheAdapterError::InvalidQuery,
    })?;
    if question.qclass != CLASS_IN {
        return Ok(None);
    }
    let opt = match crate::ecs::query_opt(query) {
        Ok(opt) => opt,
        Err(_) => return Ok(None),
    };
    if !enabled && opt.as_ref().is_some_and(|opt| opt.ecs.is_some()) {
        return Ok(None);
    }
    let do_bit = opt.as_ref().is_some_and(|opt| opt.fixed[7] & 0x80 != 0);
    let Some(mut key) = encode_key(query, &question.qname_wire, question.qtype, do_bit) else {
        return Ok(None);
    };
    if let Some(ecs) = opt.and_then(|opt| opt.ecs) {
        let suffix = ecs.key_string();
        key.push(u8::try_from(suffix.len()).map_err(|_| CacheAdapterError::InvalidQuery)?);
        key.extend_from_slice(suffix.as_bytes());
    }
    Ok(Some((
        key,
        header,
        ResponseQuestion {
            qname_wire: question.qname_wire,
            qtype: question.qtype,
            qclass: question.qclass,
        },
    )))
}

fn key_for_query(query: &[u8], enabled: bool) -> Result<Option<Vec<u8>>, CacheAdapterError> {
    Ok(query_key_question(query, enabled)?.map(|(key, _, _)| key))
}

/// Product text form follows miekg/dns label escaping, retaining case and root dot.
fn write_product_name(wire: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let start = out.len();
    let mut pos = 0;
    loop {
        let length = usize::from(*wire.get(pos)?);
        pos += 1;
        if length == 0 {
            if out.len() == start {
                out.push(b'.');
            }
            return Some(());
        }
        for &byte in wire.get(pos..pos + length)? {
            if b". '@;()\"\\".contains(&byte) {
                out.push(b'\\');
                out.push(byte);
            } else if !(b' '..=b'~').contains(&byte) {
                out.push(b'\\');
                out.push(b'0' + (byte / 100));
                out.push(b'0' + ((byte / 10) % 10));
                out.push(b'0' + (byte % 10));
            } else {
                out.push(byte);
            }
        }
        out.push(b'.');
        pos += length;
    }
}

fn encode_key(query: &[u8], qname_wire: &[u8], qtype: u16, do_bit: bool) -> Option<Vec<u8>> {
    let flags = u8::from(query[3] & 0x20 != 0)
        | (u8::from(query[3] & 0x10 != 0) << 1)
        | (u8::from(do_bit) << 2);
    let mut key = Vec::with_capacity(4 + qname_wire.len() + 2);
    key.push(flags);
    key.extend_from_slice(&qtype.to_be_bytes());
    key.push(0); // length placeholder
    let name_start = key.len();
    write_product_name(qname_wire, &mut key)?;
    key[3] = u8::try_from(key.len() - name_start).ok()?;
    Some(key)
}

fn retention_seconds(rcode: u16, answer_count: u16, minimal_ttl: u32, record_count: u32) -> u32 {
    match rcode {
        RCODE_NXDOMAIN => RETENTION_NXDOMAIN_SECS,
        RCODE_SERVFAIL => RETENTION_FALLBACK_SECS,
        RCODE_NOERROR if record_count > 0 && minimal_ttl > 0 => {
            if answer_count == 0 {
                minimal_ttl.min(RETENTION_MAX_NOERROR_SECS)
            } else {
                minimal_ttl
            }
        }
        _ => RETENTION_FALLBACK_SECS,
    }
}

impl From<ResponseError> for CacheAdapterError {
    fn from(_: ResponseError) -> Self {
        Self::InvalidQuery
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[test]
    fn equal_origins_share_one_attachment_until_released() {
        let origin = |peer: u16| atomdns_sequence_core::ResponseOrigin {
            identity: Arc::from("forward_a"),
            peer: Some(([192, 0, 2, 1], peer).into()),
            transport: Some("udp"),
        };
        let first = shared_origin_attachment(origin(53));
        let second = shared_origin_attachment(origin(53));
        let other = shared_origin_attachment(origin(5353));
        assert_eq!(first, second, "equal origins share one allocation");
        assert_ne!(first, other);
        assert_eq!(
            second.downcast_ref::<atomdns_sequence_core::ResponseOrigin>(),
            Some(&origin(53))
        );
        let weak = first.downgrade();
        drop((first, second));
        assert!(weak.upgrade().is_none(), "the table keeps no entry alive");
    }

    #[test]
    fn stopped_owner_keeps_reads_for_an_already_captured_generation() {
        let adapter = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
        let (query, response) = query_response();
        adapter
            .begin_store(&query)
            .unwrap()
            .unwrap()
            .publish(&response)
            .unwrap();

        adapter.stop_admission();

        assert!(adapter.lookup(&query).unwrap().is_some());
        let late = adapter.begin_store(&query).unwrap().unwrap();
        assert!(!late.publish(&response).unwrap());
    }

    #[test]
    fn policy_transaction_gate_blocks_late_store_and_fences_retired_owner() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let adapter = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let old = CacheCatalog::from_adapters(vec![adapter.clone()]);
            let live = CacheCatalog::from_adapters(Vec::new());
            let (query, response) = query_response();
            let admitted_before_commit = adapter.begin_store(&query).unwrap().unwrap();
            let gate = old.acquire_policy_transaction_gate().await;
            let admitted_while_gated = adapter.begin_store(&query).unwrap().unwrap();
            assert!(!admitted_while_gated.publish(&response).unwrap());

            old.fence_exclusive_to(&live);
            drop(gate);
            assert!(adapter.owner.stopped.load(Ordering::Acquire));
            assert!(
                !admitted_before_commit.publish(&response).unwrap(),
                "a pre-commit miss cannot publish into an owner retired at swap"
            );
        });
    }

    #[test]
    fn retired_cache_owner_cancels_lazy_refresh_before_publication() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let clock = CacheTestClock::new(1000);
            let cache =
                NativeCacheAdapter::with_options_and_clock(8, 3600, Arc::new(clock.clone()))
                    .unwrap();
            let (query, response) = query_response();
            let entry = atomdns_cache_core::NativeSnapshotEntry {
                attachment: None,
                key: cache.key_for_query(&query).unwrap().unwrap(),
                response: response.clone(),
                domain_set: Vec::new(),
                times: [0; 3],
                wall_times: Some([900, 999, 2000]),
            };
            cache
                .import_dump(crate::cache_dump::encode(&[entry]).unwrap())
                .await
                .unwrap();
            assert_eq!(
                cache.lookup_entry(&query).unwrap().unwrap().state,
                atomdns_cache_core::LookupState::Lazy
            );

            let old = CacheCatalog::from_adapters(vec![cache.clone()]);
            let replacement =
                NativeCacheAdapter::with_options_and_clock(8, 3600, Arc::new(clock)).unwrap();
            let live = CacheCatalog::from_adapters(vec![replacement.clone()]);
            let (started, started_rx) = tokio::sync::oneshot::channel();
            let (release, release_rx) = tokio::sync::oneshot::channel();
            let published = Arc::new(AtomicBool::new(false));
            let publish_result = published.clone();
            let fresh_response = response.clone();
            assert!(
                cache
                    .start_refresh(&query, move |pending, _, _| async move {
                        let _ = started.send(());
                        let _ = release_rx.await;
                        publish_result
                            .store(pending.publish(&fresh_response).unwrap(), Ordering::SeqCst);
                    })
                    .unwrap()
            );
            started_rx.await.unwrap();

            let gate = old.acquire_policy_transaction_gate().await;
            old.fence_exclusive_to(&live);
            drop(gate);
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                old.retire_exclusive_to(&live),
            )
            .await
            .expect("retirement cancels and joins the stale refresh")
            .unwrap();

            assert_eq!(cache.pending_refreshes(), 0);
            assert_eq!(
                cache.lookup_entry(&query).unwrap().unwrap().state,
                atomdns_cache_core::LookupState::Lazy,
                "the retired response remains unchanged"
            );
            assert!(!published.load(Ordering::SeqCst));
            assert!(
                release.send(()).is_err(),
                "the old refresh future was dropped"
            );
            assert!(replacement.lookup_entry(&query).unwrap().is_none());
        });
    }

    #[test]
    fn canceled_shared_retirement_keeps_pending_work_owned() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let adapter = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let old = CacheCatalog::from_adapters(vec![adapter.clone()]);
            let live = CacheCatalog::from_adapters(vec![adapter.clone()]);
            let (release, waiting) = tokio::sync::oneshot::channel();
            let completed = Arc::new(AtomicBool::new(false));
            let result = completed.clone();
            adapter
                .owner
                .tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .spawn_local(async move {
                    waiting.await.unwrap();
                    result.store(true, Ordering::SeqCst);
                });
            assert!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(10),
                    old.retire_exclusive_to(&live)
                )
                .await
                .is_err()
            );
            release
                .send(())
                .expect("shared work must survive canceled retirement");
            old.retire_exclusive_to(&live).await.unwrap();
            assert!(completed.load(Ordering::SeqCst));
            assert!(!adapter.owner.stopped.load(Ordering::Acquire));
        });
    }

    #[test]
    fn staged_periodic_writer_stays_inactive_until_publication() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let path = std::env::temp_dir()
                .join(format!("native-staged-periodic-{}.gz", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let adapter = NativeCacheAdapter::for_test(CacheTestClock::new(1000))
                .unwrap()
                .with_persistence(Some(path.clone()), 1);
            let (query, response) = query_response();
            adapter
                .begin_store(&query)
                .unwrap()
                .unwrap()
                .publish_with_domain(&response, "staged")
                .unwrap();
            let catalog = CacheCatalog::from_adapters(vec![adapter]);
            let prepared = catalog.prepare_periodic(&TransportCancellation::new());
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            assert!(
                !path.exists(),
                "prepared writer must not act before publication"
            );
            prepared.activate();
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while !path.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            catalog.stop_refreshes().await.unwrap();
            catalog.finish_persistence().await.unwrap();
            std::fs::remove_file(path).unwrap();
        });
    }

    fn query_response() -> (Vec<u8>, Vec<u8>) {
        let query = vec![0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 1, 0, 1];
        let mut response = query.clone();
        response[2] = 0x81;
        response[3] = 0x80;
        response[7] = 1;
        response.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 1]);
        (query, response)
    }
    #[test]
    fn dump_export_import_round_trip_keeps_every_entry_field() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            // Runtime and wall clocks deliberately far apart.
            let clock = CacheTestClock::new(7);
            clock.set_wall(1000);
            let source =
                NativeCacheAdapter::with_options_and_clock(8, 3600, Arc::new(clock.clone()))
                    .unwrap();
            let (query, response) = query_response();
            assert!(
                source
                    .begin_store(&query)
                    .unwrap()
                    .unwrap()
                    .publish_with_domain(&response, "kept")
                    .unwrap()
            );
            // Imported entries keep the dump's wall times, including old ones.
            let mut other_query = query.clone();
            other_query[13] = b'b';
            let mut other_response = response.clone();
            other_response[13] = b'b';
            let imported = atomdns_cache_core::NativeSnapshotEntry {
                attachment: None,
                key: source.key_for_query(&other_query).unwrap().unwrap(),
                response: other_response,
                domain_set: Vec::new(),
                times: [0; 3],
                wall_times: Some([900, 999, 2000]),
            };
            source
                .import_dump(crate::cache_dump::encode(&[imported]).unwrap())
                .await
                .unwrap();
            let sorted = |bytes: &[u8]| {
                let mut entries = crate::cache_dump::decode(bytes).unwrap();
                entries.sort_by(|a, b| a.key.cmp(&b.key));
                entries
                    .into_iter()
                    .map(|entry| {
                        (
                            entry.key,
                            entry.response,
                            entry.domain_set,
                            entry.wall_times,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let first = source.dump().unwrap();
            let entries = sorted(&first);
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].3, Some([1000, 1060, 3600 + 1000]));
            assert_eq!(entries[1].3, Some([900, 999, 2000]));
            let restart =
                NativeCacheAdapter::with_options_and_clock(8, 3600, Arc::new(clock.clone()))
                    .unwrap();
            restart.import_dump(first.clone()).await.unwrap();
            assert_eq!(sorted(&restart.dump().unwrap()), entries);
            let hits = |cache: &NativeCacheAdapter| {
                [&query, &other_query].map(|q| {
                    let hit = cache.lookup_entry(q).unwrap().unwrap();
                    (hit.response, hit.domain_set, hit.state)
                })
            };
            assert_eq!(hits(&restart), hits(&source));
        });
    }

    #[test]
    fn ecs_suffix_validation_is_atomic_even_for_expired_last_entries() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let clock = CacheTestClock::new(1000);
            let cache = NativeCacheAdapter::for_test(clock).unwrap().with_ecs(true);
            let (query, response) = query_response();
            cache
                .begin_store(&query)
                .unwrap()
                .unwrap()
                .publish_with_domain(&response, "unchanged")
                .unwrap();
            let original = cache.snapshot().unwrap().pop().unwrap();
            for text in [
                "192.0.2.1/33/0",
                "192.0.2.1/24/1",
                "[::1]/129/0",
                "::1/64/0",
                "192.0.2.1/24/0/junk",
                "192.0.2.1/+24/0",
                "[invalid]/64/0",
                "",
                "192.0.2.1/95/0",
            ] {
                let mut bad = original.clone();
                bad.wall_times = Some([1, 2, 3]);
                bad.key.push(u8::try_from(text.len()).unwrap());
                bad.key.extend_from_slice(text.as_bytes());
                let bytes = crate::cache_dump::encode(&[original.clone(), bad]).unwrap();
                assert!(cache.import_dump(bytes).await.is_err(), "{text}");
                assert_eq!(cache.snapshot().unwrap()[0].domain_set, b"unchanged");
            }
            for length in [0, 1, 255] {
                let mut bad = original.clone();
                bad.key.push(length);
                bad.key.extend_from_slice(b"192.0.2.1/24/0");
                assert!(
                    cache
                        .import_dump(crate::cache_dump::encode(&[original.clone(), bad]).unwrap())
                        .await
                        .is_err()
                );
            }
            let old = cache.begin_store(&query).unwrap().unwrap();
            cache.flush().await.unwrap();
            assert!(!old.publish(&response).unwrap());
            assert!(cache.snapshot().unwrap().is_empty());
        });
    }
    #[test]
    fn all_entry_validation_precedes_merge_including_expired_and_ecs_keys() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let clock = CacheTestClock::new(1000);
            let cache = NativeCacheAdapter::for_test(clock).unwrap();
            let (query, response) = query_response();
            cache
                .begin_store(&query)
                .unwrap()
                .unwrap()
                .publish_with_domain(&response, "unchanged")
                .unwrap();
            let original = cache.snapshot().unwrap().pop().unwrap();
            for variant in 0..7 {
                let mut bad = original.clone();
                match variant {
                    0 => bad.key.push(0),                           // ECS suffix/extra key bytes
                    1 => bad.key[0] = 128,                          // reserved flags
                    2 => bad.key[4] = b'b',                         // mismatched question
                    3 => bad.wall_times = Some([1001, 1060, 1060]), // future stored
                    4 => bad.wall_times = Some([1000, 999, 1060]),  // inverted expiry
                    5 => {
                        bad.wall_times = Some([1, 2, 3]);
                        bad.response.clear();
                    } // expired malformed wire
                    _ => bad.domain_set = vec![255],
                }
                let old = cache.begin_store(&query).unwrap().unwrap();
                let bytes = crate::cache_dump::encode(&[original.clone(), bad]).unwrap();
                assert!(cache.import_dump(bytes).await.is_err());
                assert_eq!(
                    cache.lookup_entry(&query).unwrap().unwrap().domain_set,
                    "unchanged"
                );
                assert!(old.publish_with_domain(&response, "unchanged").unwrap());
            }
        });
    }
    #[test]
    fn post_commit_invariant_failure_stops_host_and_never_saves_old_memory() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let path =
                std::env::temp_dir().join(format!("native-owner-fatal-{}.gz", std::process::id()));
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000))
                .unwrap()
                .with_persistence(Some(path.clone()), 600);
            let (query, response) = query_response();
            cache
                .begin_store(&query)
                .unwrap()
                .unwrap()
                .publish(&response)
                .unwrap();
            cache.save().await.unwrap();
            let shutdown = TransportCancellation::new();
            let catalog = cache.catalog();
            catalog.start_periodic(&shutdown);
            let owner = cache.clone();
            cache
                .owner
                .management
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .spawn_local(async move {
                    let _fatal = CommitGuard {
                        owner: owner.owner.clone(),
                    };
                    owner
                        .persist(
                            owner.dump_file.clone().unwrap(),
                            crate::cache_dump::encode(&[]).unwrap(),
                        )
                        .await
                        .unwrap();
                    panic!("injected post-commit invariant failure");
                });
            tokio::time::timeout(std::time::Duration::from_secs(2), shutdown.cancelled())
                .await
                .unwrap();
            assert!(cache.lookup(&query).is_err());
            assert!(catalog.finish_persistence().await.is_err());
            assert!(
                crate::cache_dump::decode(&std::fs::read(&path).unwrap())
                    .unwrap()
                    .is_empty()
            );
            std::fs::remove_file(path).unwrap();
        });
    }
    #[test]
    fn startup_periodic_shutdown_snapshot_and_all_owner_errors_are_observable() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let path = std::env::temp_dir()
                .join(format!("native-owner-persist-{}.gz", std::process::id()));
            let owner = NativeCacheAdapter::for_test(CacheTestClock::new(1000))
                .unwrap()
                .with_persistence(Some(path.clone()), 1);
            let (query, response) = query_response();
            let catalog = owner.catalog();
            catalog.load_startup().await;
            catalog.start_periodic(&TransportCancellation::new());
            owner
                .begin_store(&query)
                .unwrap()
                .unwrap()
                .publish_with_domain(&response, "persisted-domain")
                .unwrap();
            for _ in 0..1500 {
                if path.exists() && !owner.is_dirty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            assert!(path.exists());
            assert!(!owner.is_dirty());
            let pending = owner.begin_store(&query).unwrap().unwrap();
            catalog.stop_admission();
            catalog.stop_refreshes().await.unwrap();
            catalog.finish_persistence().await.unwrap();
            assert!(!pending.publish(&response).unwrap());
            let restart = NativeCacheAdapter::for_test(CacheTestClock::new(1010))
                .unwrap()
                .with_persistence(Some(path.clone()), 600);
            restart.catalog().load_startup().await;
            assert_eq!(
                restart.lookup_entry(&query).unwrap().unwrap().domain_set,
                "persisted-domain"
            );
            assert_eq!(
                restart.snapshot().unwrap()[0].wall_times,
                Some([1000, 1060, 1060])
            );
            std::fs::write(&path, b"corrupt").unwrap();
            let bad = NativeCacheAdapter::for_test(CacheTestClock::new(1000))
                .unwrap()
                .with_persistence(Some(path.clone()), 600);
            bad.catalog().load_startup().await;
            assert!(bad.snapshot().unwrap().is_empty());
            let first = owner
                .clone()
                .with_persistence(Some(path.with_extension("missing").join("one.gz")), 600);
            let second = restart
                .clone()
                .with_persistence(Some(path.with_extension("missing").join("two.gz")), 600);
            let failures = CacheCatalog::from_adapters(vec![first, second])
                .finish_persistence()
                .await
                .unwrap_err()
                .to_string();
            assert!(failures.contains("cache 0:"));
            assert!(failures.contains("cache 1:"));
            std::fs::remove_file(path).unwrap();
        });
    }

    #[test]
    fn singleflight_coalesces_concurrent_misses_and_cleans_up_inflight() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let (query, response) = query_response();

            let leader = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Leader(token) => token,
                _ => panic!("first cold miss must become leader"),
            };
            assert_eq!(cache.inflight_len(), 1);

            let mut waiters = Vec::new();
            for _ in 0..31 {
                match cache
                    .lookup_or_begin_flight(&query, true, false, true)
                    .unwrap()
                {
                    CacheLookupOrFlight::Follower(waiter) => waiters.push(waiter),
                    _ => panic!("concurrent miss must coalesce as follower"),
                }
            }
            assert_eq!(cache.inflight_len(), 1);
            assert!(leader.publish_with_domain(&response, "cn-direct").unwrap());
            assert_eq!(cache.inflight_len(), 0);

            for mut waiter in waiters {
                match waiter.wait().await {
                    FlightOutcome::Cached(hit) => {
                        assert_eq!(hit.wire, response);
                        assert_eq!(hit.domain_set, "cn-direct");
                    }
                    _ => panic!("follower must receive published cached hit"),
                }
            }
        });
    }

    #[test]
    fn singleflight_leader_drop_wakes_followers_with_abandoned_and_releases_slot() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let (query, _) = query_response();

            let leader = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Leader(token) => token,
                _ => panic!("first miss must become leader"),
            };
            let mut waiters = Vec::new();
            for _ in 0..4 {
                match cache
                    .lookup_or_begin_flight(&query, true, false, true)
                    .unwrap()
                {
                    CacheLookupOrFlight::Follower(waiter) => waiters.push(waiter),
                    _ => panic!("follower expected"),
                }
            }
            drop(leader);
            assert_eq!(cache.inflight_len(), 0);

            for mut waiter in waiters {
                assert!(matches!(waiter.wait().await, FlightOutcome::Abandoned));
            }
            assert!(matches!(
                cache
                    .lookup_or_begin_flight(&query, true, false, true)
                    .unwrap(),
                CacheLookupOrFlight::Leader(_)
            ));
            assert_eq!(cache.inflight_len(), 0);
        });
    }

    #[test]
    fn singleflight_exclude_ip_uncacheable_wakes_followers_as_uncacheable() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000))
                .unwrap()
                .with_exclusions(&["192.0.2.0/24".to_owned()]);
            let (query, response) = query_response();

            let leader = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Leader(token) => token,
                _ => panic!("leader expected"),
            };
            let mut follower = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Follower(waiter) => waiter,
                _ => panic!("follower expected"),
            };
            assert!(!leader.publish(&response).unwrap());
            assert_eq!(cache.inflight_len(), 0);
            assert!(matches!(follower.wait().await, FlightOutcome::Uncacheable));
        });
    }

    #[test]
    fn singleflight_flush_abandons_inflight_waiters() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let (query, response) = query_response();

            let leader = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Leader(token) => token,
                _ => panic!("leader expected"),
            };
            let mut follower = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Follower(waiter) => waiter,
                _ => panic!("follower expected"),
            };
            cache.flush().await.unwrap();
            assert_eq!(cache.inflight_len(), 0);
            assert!(matches!(follower.wait().await, FlightOutcome::Abandoned));
            // Old-generation leader can no longer publish after flush.
            assert!(!leader.publish(&response).unwrap());
            assert_eq!(cache.inflight_len(), 0);
        });
    }

    #[test]
    fn flush_commit_fence_rejects_paused_publish_and_abandons_follower() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let (query, response) = query_response();

            let leader = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Leader(token) => token,
                _ => panic!("leader expected"),
            };
            let mut follower = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Follower(waiter) => waiter,
                _ => panic!("follower expected"),
            };

            let gate = crate::managed::PersistGate::new();
            cache.inject_publish_gate(gate.clone());
            let writer_response = response.clone();
            let writer = std::thread::spawn(move || leader.publish(&writer_response));

            // Wait deterministically until the worker has passed the entry
            // eligibility check, validation, and clock reads, right before the
            // commit fence.
            gate.wait_arrived();

            // Commit Flush while the stale writer is parked before the fence.
            cache.flush().await.unwrap();
            assert_eq!(cache.inflight_len(), 0);
            assert!(matches!(follower.wait().await, FlightOutcome::Abandoned));

            // Release the stale writer: the commit fence must reject it without
            // mutating the flushed cache table.
            gate.release();
            assert!(
                !writer.join().expect("writer thread joined").unwrap(),
                "stale writer must be rejected after flush commit"
            );
            assert!(
                cache.lookup(&query).unwrap().is_none(),
                "flushed table must remain empty"
            );

            // A fresh post-flush publication succeeds cleanly.
            assert!(
                cache
                    .begin_store(&query)
                    .unwrap()
                    .unwrap()
                    .publish(&response)
                    .unwrap()
            );
            assert!(cache.lookup(&query).unwrap().is_some());
        });
    }

    #[test]
    fn import_commit_fence_prevents_stale_publish_overwriting_same_key_and_abandons_follower() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cache = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            let (query, stale_response) = query_response();

            let source = NativeCacheAdapter::for_test(CacheTestClock::new(1000)).unwrap();
            source
                .begin_store(&query)
                .unwrap()
                .unwrap()
                .publish_with_domain(&stale_response, "imported-authoritative")
                .unwrap();
            let dump = source.dump().unwrap();

            let leader = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Leader(token) => token,
                _ => panic!("leader expected"),
            };
            let mut follower = match cache
                .lookup_or_begin_flight(&query, true, false, true)
                .unwrap()
            {
                CacheLookupOrFlight::Follower(waiter) => waiter,
                _ => panic!("follower expected"),
            };

            let gate = crate::managed::PersistGate::new();
            cache.inject_publish_gate(gate.clone());
            let writer_response = stale_response.clone();
            let writer = std::thread::spawn(move || {
                leader.publish_with_domain(&writer_response, "stale-worker")
            });

            gate.wait_arrived();
            cache.import_dump(dump).await.unwrap();
            assert_eq!(cache.inflight_len(), 0);
            assert!(matches!(follower.wait().await, FlightOutcome::Abandoned));

            gate.release();
            assert!(
                !writer.join().expect("writer thread joined").unwrap(),
                "stale writer must not overwrite freshly imported key"
            );
            assert_eq!(
                cache.lookup_entry(&query).unwrap().unwrap().domain_set,
                "imported-authoritative"
            );

            // A post-import publication for the same key succeeds.
            assert!(
                cache
                    .begin_store(&query)
                    .unwrap()
                    .unwrap()
                    .publish_with_domain(&stale_response, "post-import-fresh")
                    .unwrap()
            );
            assert_eq!(
                cache.lookup_entry(&query).unwrap().unwrap().domain_set,
                "post-import-fresh"
            );
        });
    }

    #[test]
    fn cache_catalog_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CacheCatalog>();
        assert_send_sync::<NativeCacheAdapter>();
    }
}
