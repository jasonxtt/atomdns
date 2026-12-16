//! DNS upstream transports for the single-threaded host: plain UDP (with TCP
//! fallback on truncation), pipelined TCP and DNS-over-TLS, DNS-over-HTTPS
//! (HTTP/2 or HTTP/1.1), DNS-over-QUIC and DNS-over-HTTP/3, optionally through a
//! SOCKS5 proxy, with hostname bootstrap and per-upstream health.
//!
//! Everything runs on the caller's current-thread runtime inside a `LocalSet`:
//! state is `Rc`/`Cell`, background readers are `spawn_local` tasks that end
//! with their connection. Nothing is spawned before the first exchange.
//!
//! Health: an upstream that has sent queries for a while without receiving a
//! single answer is marked down for a back-off period; callers that race or
//! rotate upstreams skip it (see [`Upstream::available`]), and when all of a
//! group's upstreams are down its queries fail at once
//! ([`UpstreamError::Unavailable`]) instead of each waiting for its deadline.
//! After the back-off (0.5 s doubling to 4 s) one probe exchange is let
//! through; an answer brings the upstream back at once.
//! Answers that arrive after the caller gave up (a lost race) still count, so a
//! slower but healthy upstream is never mistaken for a dead one.

#![forbid(unsafe_code)]
#![allow(clippy::pedantic)]

mod bootstrap;
mod doh;
mod quic;
pub mod socks5;
mod stream;
mod tls;
mod udp;

use std::cell::{Cell, RefCell};
use std::fmt;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

pub use bootstrap::BootstrapFamily;

/// The wire transport an answer arrived on, as audit and metrics report it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Transport {
    Udp,
    Tcp,
    Quic,
}

/// The configured protocol of an upstream.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Protocol {
    Udp,
    Tcp,
    Tls,
    Https,
    H3,
    Quic,
}

impl Protocol {
    const fn secure(self) -> bool {
        matches!(self, Self::Tls | Self::Https | Self::H3 | Self::Quic)
    }
}

/// Everything needed to reach one upstream. `host` is the TLS server name (or
/// the name to bootstrap); `dial` the numeric address when configured.
#[derive(Clone, Debug)]
pub struct UpstreamConfig {
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    /// Request target of DoH/DoH3 (`/dns-query`, may carry a query string).
    pub path: String,
    pub dial: Option<SocketAddr>,
    pub bootstrap: Option<SocketAddr>,
    pub bootstrap_family: BootstrapFamily,
    /// `host:port` of a SOCKS5 proxy for the TCP-based protocols.
    pub socks5: Option<String>,
    pub insecure_skip_verify: bool,
    pub roots: Option<Arc<rustls::RootCertStore>>,
}

/// Whether a query may have reached the upstream before an exchange failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SideEffectState {
    NotSent,
    MaybeSent,
    Sent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestError {
    Malformed,
    TooLarge,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpstreamError {
    InvalidRequest(RequestError),
    Connect,
    Cancelled(SideEffectState),
    DeadlineExceeded(SideEffectState),
    Closed(SideEffectState),
    Backpressure(SideEffectState),
    Io(SideEffectState),
    MalformedResponse,
    /// Every candidate upstream is marked down and none is due for a probe:
    /// the query fails at once instead of waiting for its deadline.
    Unavailable,
}

impl UpstreamError {
    #[must_use]
    pub const fn side_effect(&self) -> SideEffectState {
        match self {
            Self::InvalidRequest(_) | Self::Connect | Self::Unavailable => SideEffectState::NotSent,
            Self::Cancelled(s)
            | Self::DeadlineExceeded(s)
            | Self::Closed(s)
            | Self::Backpressure(s)
            | Self::Io(s) => *s,
            Self::MalformedResponse => SideEffectState::Sent,
        }
    }

    #[must_use]
    pub const fn is_timeout(&self) -> bool {
        matches!(self, Self::DeadlineExceeded(_))
    }
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRequest(_) => "invalid request",
            Self::Connect => "connect failure",
            Self::Cancelled(_) => "cancelled",
            Self::DeadlineExceeded(_) => "deadline exceeded",
            Self::Closed(_) => "closed",
            Self::Backpressure(_) => "local backpressure",
            Self::Io(_) => "i/o failure",
            Self::MalformedResponse => "malformed response",
            Self::Unavailable => "all upstreams down",
        })
    }
}

impl std::error::Error for UpstreamError {}

/// An accepted answer: the upstream's message with the caller's query ID.
#[derive(Debug)]
pub struct ExchangeResponse {
    wire: Vec<u8>,
    request_id: u16,
    response_id: u16,
    transport: Transport,
    truncated: bool,
}

impl ExchangeResponse {
    #[must_use]
    pub fn new(
        wire: Vec<u8>,
        request_id: u16,
        response_id: u16,
        transport: Transport,
        truncated: bool,
    ) -> Self {
        Self {
            wire,
            request_id,
            response_id,
            transport,
            truncated,
        }
    }
    #[must_use]
    pub fn wire(&self) -> &[u8] {
        &self.wire
    }
    #[must_use]
    pub fn into_wire(self) -> Vec<u8> {
        self.wire
    }
    #[must_use]
    pub const fn request_id(&self) -> u16 {
        self.request_id
    }
    #[must_use]
    pub const fn response_id(&self) -> u16 {
        self.response_id
    }
    #[must_use]
    pub const fn transport(&self) -> Transport {
        self.transport
    }
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }

    /// Builds the response for a query from an upstream message whose ID may
    /// differ (rewritten or zero on the wire): restores the caller's ID.
    pub(crate) fn restore(
        mut wire: Vec<u8>,
        query: &[u8],
        transport: Transport,
    ) -> Result<Self, UpstreamError> {
        if wire.len() < 12 || wire[2] & 0x80 == 0 {
            return Err(UpstreamError::MalformedResponse);
        }
        let response_id = u16::from_be_bytes([wire[0], wire[1]]);
        wire[..2].copy_from_slice(&query[..2]);
        let truncated = wire[2] & 0x02 != 0;
        Ok(Self {
            wire,
            request_id: query_id(query),
            response_id,
            transport,
            truncated,
        })
    }
}

pub(crate) fn query_id(query: &[u8]) -> u16 {
    u16::from_be_bytes([query[0], query[1]])
}

/// Caller-side cancellation. Children are cancelled with their parent.
#[derive(Clone, Default)]
pub struct TransportCancellation(CancellationToken);

impl TransportCancellation {
    #[must_use]
    pub fn new() -> Self {
        Self(CancellationToken::new())
    }
    #[must_use]
    pub fn child_token(&self) -> Self {
        Self(self.0.child_token())
    }
    pub fn cancel(&self) {
        self.0.cancel();
    }
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    pub async fn cancelled(&self) {
        self.0.cancelled().await;
    }
}

/// Runs `work` until the deadline or cancellation, mapping both to errors that
/// carry `state` (whether the query may already be on the wire).
pub(crate) async fn bounded<T>(
    deadline: Instant,
    cancel: &TransportCancellation,
    state: SideEffectState,
    work: impl std::future::Future<Output = Result<T, UpstreamError>>,
) -> Result<T, UpstreamError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(UpstreamError::Cancelled(state)),
        result = work => result,
        () = tokio::time::sleep_until(deadline.into()) => Err(UpstreamError::DeadlineExceeded(state)),
    }
}

// ------------------------------------------------------------------ health

/// Queries without any answer before an upstream counts as down.
const DOWN_AFTER_UNANSWERED: u32 = 4;
/// ... and the first of them must be at least this old.
const DOWN_AFTER_SILENCE: Duration = Duration::from_millis(1500);
const BACKOFF_MIN: Duration = Duration::from_millis(500);
/// Short: while every upstream of a group is down its queries fail at once,
/// so a recovered upstream must be probed again soon.
const BACKOFF_MAX: Duration = Duration::from_secs(4);

#[derive(Default)]
pub(crate) struct Health {
    unanswered: Cell<u32>,
    first_unanswered: Cell<Option<Instant>>,
    down_until: Cell<Option<Instant>>,
    backoff: Cell<Duration>,
    /// The recovery probe in flight (0: none). Only the exchange holding the
    /// matching [`Probe`] settles it; any answer ends it.
    probe: Cell<u64>,
    probes: Cell<u64>,
}

/// Ownership of the one recovery probe of a down upstream. Dropped unsettled
/// (cancelled, lost a race, closed, a non-transport error) it releases the
/// probe without a penalty, so the upstream is due for another one at once.
pub(crate) struct Probe {
    health: Rc<Health>,
    id: u64,
}

impl Probe {
    /// The probe got no answer or could not be sent: back off longer.
    fn failed(self) {
        let health = &self.health;
        if health.probe.get() == self.id {
            health.probe.set(0);
            let backoff = (health.backoff.get() * 2).clamp(BACKOFF_MIN, BACKOFF_MAX);
            health.backoff.set(backoff);
            health.down_until.set(Some(Instant::now() + backoff));
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.health.probe.get() == self.id {
            self.health.probe.set(0);
        }
    }
}

impl Health {
    /// An answer (even one nobody waits for any more) arrived.
    pub(crate) fn answered(&self) {
        self.unanswered.set(0);
        self.first_unanswered.set(None);
        self.down_until.set(None);
        self.backoff.set(Duration::ZERO);
        self.probe.set(0);
    }

    /// A query got no answer (timed out) or could not be sent (connect/io).
    /// Once the upstream is down only its probe's outcome counts.
    pub(crate) fn failed(&self) {
        if self.down_until.get().is_some() {
            return;
        }
        let now = Instant::now();
        let n = self.unanswered.get() + 1;
        self.unanswered.set(n);
        let first = *self.first_unanswered.get().get_or_insert(now);
        self.first_unanswered.set(Some(first));
        if n >= DOWN_AFTER_UNANSWERED && now.duration_since(first) >= DOWN_AFTER_SILENCE {
            self.backoff.set(BACKOFF_MIN);
            self.down_until.set(Some(now + BACKOFF_MIN));
        }
    }

    fn available(&self, now: Instant) -> bool {
        match self.down_until.get() {
            None => true,
            Some(until) => now >= until && self.probe.get() == 0,
        }
    }

    /// Claims the probe when the upstream is down, due and not being probed.
    fn begin(self: &Rc<Self>, now: Instant) -> Option<Probe> {
        if self.down_until.get().is_none_or(|until| now < until) || self.probe.get() != 0 {
            return None;
        }
        let id = self.probes.get() + 1;
        self.probes.set(id);
        self.probe.set(id);
        Some(Probe {
            health: Rc::clone(self),
            id,
        })
    }

    fn is_down(&self) -> bool {
        self.down_until.get().is_some()
    }

    /// Settles a finished exchange: transport failures count against the
    /// upstream (through the probe while it is down); anything else that is
    /// not an answer leaves health alone.
    fn settle(&self, probe: Option<Probe>, failed: bool) {
        if !failed {
            return;
        }
        match probe {
            Some(probe) => probe.failed(),
            None => self.failed(),
        }
    }
}

// ------------------------------------------------------------------ upstream

enum Engine {
    Udp(udp::Pool, stream::Pool),
    Stream(stream::Pool),
    Doh(doh::Client),
    Quic(quic::Client),
}

struct Inner {
    config: UpstreamConfig,
    health: Rc<Health>,
    resolver: Option<bootstrap::Resolver>,
    engine: RefCell<Option<(SocketAddr, Rc<Engine>)>>,
    closed: Cell<bool>,
}

/// One configured upstream. Cheap to clone (shared state).
#[derive(Clone)]
pub struct Upstream(Rc<Inner>);

/// Largest query accepted for forwarding (TCP framing limit).
const MAX_QUERY: usize = 65_535;

impl Upstream {
    /// Validates the configuration; performs no I/O and spawns nothing.
    ///
    /// # Errors
    /// A message for an unusable configuration.
    pub fn new(config: UpstreamConfig) -> Result<Self, String> {
        if config.protocol.secure() {
            tls::server_name(&config.host)?;
        }
        if matches!(config.protocol, Protocol::Https | Protocol::H3)
            && !config.path.starts_with('/')
        {
            return Err(format!("invalid https path {:?}", config.path));
        }
        let proxied = config.socks5.is_some()
            && !matches!(
                config.protocol,
                Protocol::Udp | Protocol::H3 | Protocol::Quic
            );
        let resolver = match (config.dial, proxied) {
            (Some(_), _) | (None, true) => None,
            (None, false) => {
                let server = config
                    .bootstrap
                    .ok_or("hostname upstream needs a numeric bootstrap")?;
                Some(bootstrap::Resolver::new(
                    &config.host,
                    config.port,
                    server,
                    config.bootstrap_family,
                )?)
            }
        };
        Ok(Self(Rc::new(Inner {
            config,
            health: Rc::new(Health::default()),
            resolver,
            engine: RefCell::new(None),
            closed: Cell::new(false),
        })))
    }

    /// A plain UDP upstream at a numeric address.
    #[must_use]
    pub fn udp(address: SocketAddr) -> Self {
        Self::new(UpstreamConfig {
            protocol: Protocol::Udp,
            host: address.ip().to_string(),
            port: address.port(),
            path: String::new(),
            dial: Some(address),
            bootstrap: None,
            bootstrap_family: BootstrapFamily::default(),
            socks5: None,
            insecure_skip_verify: false,
            roots: None,
        })
        .expect("a numeric UDP upstream is always valid")
    }

    #[must_use]
    pub fn config(&self) -> &UpstreamConfig {
        &self.0.config
    }

    /// The numeric address currently used, when known.
    #[must_use]
    pub fn peer(&self) -> Option<SocketAddr> {
        self.0
            .engine
            .borrow()
            .as_ref()
            .map(|(peer, _)| *peer)
            .or(self.0.config.dial)
    }

    /// Whether callers choosing among several upstreams should use this one now.
    #[must_use]
    pub fn available(&self) -> bool {
        self.0.health.available(Instant::now())
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.0.closed.get()
    }

    /// Whether the upstream is currently marked down (for diagnostics).
    #[must_use]
    pub fn is_down(&self) -> bool {
        self.0.health.is_down()
    }

    /// Sends `query` and waits for its answer until `deadline`.
    ///
    /// # Errors
    /// The failure; [`UpstreamError::side_effect`] says whether it was sent.
    pub async fn exchange(
        &self,
        query: &[u8],
        deadline: Instant,
        cancel: &TransportCancellation,
    ) -> Result<ExchangeResponse, UpstreamError> {
        if query.len() < 12 {
            return Err(UpstreamError::InvalidRequest(RequestError::Malformed));
        }
        if query.len() > MAX_QUERY {
            return Err(UpstreamError::InvalidRequest(RequestError::TooLarge));
        }
        if self.0.closed.get() {
            return Err(UpstreamError::Closed(SideEffectState::NotSent));
        }
        let probe = self.0.health.begin(Instant::now());
        let engine = match self.engine(deadline, cancel).await {
            Ok(engine) => engine,
            Err(error) => {
                let failed = matches!(
                    error,
                    UpstreamError::Connect | UpstreamError::DeadlineExceeded(_)
                );
                self.0.health.settle(probe, failed);
                return Err(error);
            }
        };
        let result = match &*engine {
            Engine::Udp(udp, tcp) => match udp.exchange(query, deadline, cancel).await {
                Ok(response) if response.truncated() => tcp.exchange(query, deadline, cancel).await,
                other => other,
            },
            Engine::Stream(pool) => pool.exchange(query, deadline, cancel).await,
            Engine::Doh(client) => client.exchange(query, deadline, cancel).await,
            Engine::Quic(client) => client.exchange(query, deadline, cancel).await,
        };
        let failed = matches!(
            result,
            Err(UpstreamError::Connect | UpstreamError::DeadlineExceeded(_) | UpstreamError::Io(_))
        );
        match (&*engine, &result) {
            (_, Ok(_)) => self.0.health.answered(),
            // UDP counts its own unanswered queries (it also sees answers to
            // abandoned ones); only its probe's outcome is settled here.
            (Engine::Udp(..), Err(_)) => {
                if failed && let Some(probe) = probe {
                    probe.failed();
                }
            }
            (_, Err(_)) => self.0.health.settle(probe, failed),
        }
        result
    }

    async fn engine(
        &self,
        deadline: Instant,
        cancel: &TransportCancellation,
    ) -> Result<Rc<Engine>, UpstreamError> {
        let peer = match &self.0.resolver {
            Some(resolver) => {
                bounded(
                    deadline,
                    cancel,
                    SideEffectState::NotSent,
                    resolver.resolve(),
                )
                .await?
            }
            None => self
                .0
                .config
                .dial
                .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], self.0.config.port))),
        };
        if let Some((current, engine)) = &*self.0.engine.borrow()
            && *current == peer
        {
            return Ok(Rc::clone(engine));
        }
        let engine = Rc::new(self.build(peer).map_err(|_| UpstreamError::Connect)?);
        let previous = self
            .0
            .engine
            .borrow_mut()
            .replace((peer, Rc::clone(&engine)));
        if let Some((_, previous)) = previous {
            close_engine(&previous);
        }
        Ok(engine)
    }

    fn build(&self, peer: SocketAddr) -> Result<Engine, String> {
        let c = &self.0.config;
        let route = c
            .socks5
            .as_deref()
            .map(|proxy| socks5::Route::new(proxy, c.dial.is_none().then_some(c.host.as_str())));
        let health = Rc::clone(&self.0.health);
        Ok(match c.protocol {
            Protocol::Udp => {
                Engine::Udp(udp::Pool::new(peer, health), stream::Pool::tcp(peer, None))
            }
            Protocol::Tcp => Engine::Stream(stream::Pool::tcp(peer, route)),
            Protocol::Tls => Engine::Stream(stream::Pool::tls(
                peer,
                route,
                tls::client(c, &[b"dot"])?,
                tls::server_name(&c.host)?,
            )),
            Protocol::Https => Engine::Doh(doh::Client::new(peer, route, c)?),
            Protocol::H3 | Protocol::Quic => Engine::Quic(quic::Client::new(peer, c)?),
        })
    }

    /// Closes every connection and refuses further exchanges.
    pub async fn close(&self) {
        self.0.closed.set(true);
        if let Some((_, engine)) = self.0.engine.borrow_mut().take() {
            close_engine(&engine);
        }
    }
}

fn close_engine(engine: &Engine) {
    match engine {
        Engine::Udp(udp, tcp) => {
            udp.close();
            tcp.close();
        }
        Engine::Stream(pool) => pool.close(),
        Engine::Doh(client) => client.close(),
        Engine::Quic(client) => client.close(),
    }
}

/// Validates a TLS server name (host name or IP literal).
///
/// # Errors
/// A message when `host` is not usable as a TLS server name.
pub fn validate_server_name(host: &str) -> Result<(), String> {
    tls::server_name(host).map(drop)
}

/// A numeric address with the transport family it is reached over.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Endpoint {
    address: SocketAddr,
    transport: Transport,
}

impl Endpoint {
    /// # Errors
    /// `Connect` for an unspecified address or port zero.
    pub fn new(address: SocketAddr, transport: Transport) -> Result<Self, UpstreamError> {
        if address.port() == 0 || address.ip().is_unspecified() {
            return Err(UpstreamError::Connect);
        }
        Ok(Self { address, transport })
    }
    #[must_use]
    pub const fn address(self) -> SocketAddr {
        self.address
    }
    #[must_use]
    pub const fn transport(self) -> Transport {
        self.transport
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;

    /// A health record that went down `ago` with the minimum back-off, now due.
    fn due() -> Rc<Health> {
        let health = Rc::new(Health::default());
        health.backoff.set(BACKOFF_MIN);
        health
            .down_until
            .set(Some(Instant::now() - Duration::from_millis(1)));
        health
    }

    #[test]
    fn an_unsettled_probe_is_released_without_a_penalty() {
        let health = due();
        let probe = health.begin(Instant::now()).expect("due for a probe");
        assert!(!health.available(Instant::now()), "one probe at a time");
        assert!(health.begin(Instant::now()).is_none());
        drop(probe);
        assert!(health.available(Instant::now()));
        assert!(health.is_down());
        assert_eq!(health.backoff.get(), BACKOFF_MIN);
    }

    #[test]
    fn a_failed_probe_backs_off_longer_and_an_answer_restores() {
        let health = due();
        health.begin(Instant::now()).unwrap().failed();
        assert_eq!(health.backoff.get(), BACKOFF_MIN * 2);
        assert!(!health.available(Instant::now()));
        health.answered();
        assert!(!health.is_down());
        assert!(health.available(Instant::now()));
    }

    #[test]
    fn other_failures_and_stale_probes_do_not_settle_the_current_probe() {
        let health = due();
        let old = health.begin(Instant::now()).unwrap();
        health.answered();
        // Down again, and a new probe starts while the old guard still lives.
        health.backoff.set(BACKOFF_MIN);
        health
            .down_until
            .set(Some(Instant::now() - Duration::from_millis(1)));
        let current = health.begin(Instant::now()).unwrap();
        health.failed();
        old.failed();
        assert_eq!(health.probe.get(), current.id, "still probing");
        assert_eq!(health.backoff.get(), BACKOFF_MIN);
        current.failed();
        assert_eq!(health.backoff.get(), BACKOFF_MIN * 2);
    }
}
