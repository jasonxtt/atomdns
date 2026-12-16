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
//! While down, one probe exchange is let through every 250 ms, then 500 ms,
//! then every second, whatever became of the earlier ones (answered, lost,
//! cancelled); an answer brings the upstream back at once, so a recovery is
//! noticed within about a second.
//! Answers that arrive after the caller gave up (a lost race) still count, so a
//! slower but healthy upstream is never mistaken for a dead one.
//! A query counts as unanswered once it has waited a second (UDP: five round
//! trips, at least a second); queries still waiting keep re-checking, so a
//! burst followed by no further traffic is noticed too, and once the upstream
//! is down they fail at once. A TCP, DoT, DoH or QUIC query whose caller gave
//! up stops counting, since its late answer could not be seen.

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
/// While down, probes are let through this often, doubling up to the max.
const PROBE_MIN: Duration = Duration::from_millis(250);
/// Short: while every upstream of a group is down its queries fail at once,
/// so a recovered upstream must be noticed soon.
const PROBE_MAX: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct Health {
    unanswered: Cell<u32>,
    first_unanswered: Cell<Option<Instant>>,
    /// Set while down: when the next probe may go through.
    next_probe: Cell<Option<Instant>>,
    interval: Cell<Duration>,
}

impl Health {
    /// An answer (even one nobody waits for any more) arrived.
    pub(crate) fn answered(&self) {
        self.unanswered.set(0);
        self.first_unanswered.set(None);
        self.next_probe.set(None);
        self.interval.set(Duration::ZERO);
    }

    /// A query got no answer (timed out) or could not be sent (connect/io).
    /// Once the upstream is down, failures change nothing: probes go on at
    /// their pace until an answer arrives.
    pub(crate) fn failed(&self) {
        if self.next_probe.get().is_some() {
            return;
        }
        let now = Instant::now();
        self.unanswered.set(self.unanswered.get() + 1);
        if self.first_unanswered.get().is_none() {
            self.first_unanswered.set(Some(now));
        }
        self.still_silent(now);
    }

    /// Unanswered queries are still waiting at `now` and nothing has been
    /// answered since they were counted: the upstream goes down once there are
    /// enough of them and the first is old enough. A burst counted all at once
    /// that is followed by no further traffic is thus still noticed.
    pub(crate) fn still_silent(&self, now: Instant) {
        if self.next_probe.get().is_some() || self.unanswered.get() < DOWN_AFTER_UNANSWERED {
            return;
        }
        if self
            .first_unanswered
            .get()
            .is_some_and(|first| now.duration_since(first) >= DOWN_AFTER_SILENCE)
        {
            self.interval.set(PROBE_MIN);
            self.next_probe.set(Some(now + PROBE_MIN));
        }
    }

    /// A query counted as unanswered was given up by its caller: it no longer
    /// counts (unless the upstream already went down).
    fn retract(&self) {
        if self.next_probe.get().is_some() {
            return;
        }
        let n = self.unanswered.get().saturating_sub(1);
        self.unanswered.set(n);
        if n == 0 {
            self.first_unanswered.set(None);
        }
    }

    fn available(&self, now: Instant) -> bool {
        self.next_probe.get().is_none_or(|at| now >= at)
    }

    /// An exchange starts: if it is a probe of a down upstream, the next one
    /// may go through only after the current interval, which then grows.
    fn begin(&self, now: Instant) {
        if self.next_probe.get().is_some_and(|at| now >= at) {
            let interval = self.interval.get();
            self.next_probe.set(Some(now + interval));
            self.interval.set((interval * 2).min(PROBE_MAX));
        }
    }

    fn is_down(&self) -> bool {
        self.next_probe.get().is_some()
    }
}

/// How long a TCP, DoT, DoH or QUIC exchange may wait before it counts as
/// unanswered (UDP's shortest silence).
const SILENCE: Duration = Duration::from_secs(1);
/// How often an exchange that counts as unanswered checks whether its
/// upstream went down meanwhile.
const SILENT_CHECK: Duration = Duration::from_millis(200);

/// Runs a TCP, DoT, DoH or QUIC exchange, which (unlike UDP) has no pool-wide
/// sweep: once it has waited [`SILENCE`] it counts as unanswered, and while it
/// keeps waiting it re-checks the silence, so a burst to an upstream that then
/// gets no more queries still marks it down. Once the upstream is down the
/// exchange fails at once instead of at its deadline. Returns whether it was
/// counted. `start` makes the exchange's future here, so it is not stored twice.
async fn watch<T, F: std::future::Future<Output = Result<T, UpstreamError>>>(
    health: &Health,
    start: impl FnOnce() -> F,
) -> (Result<T, UpstreamError>, bool) {
    let work = start();
    tokio::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => return (result, false),
        () = tokio::time::sleep(SILENCE) => {}
    }
    health.failed();
    loop {
        if health.is_down() {
            return (Err(UpstreamError::Io(SideEffectState::MaybeSent)), true);
        }
        tokio::select! {
            biased;
            result = &mut work => return (result, true),
            () = tokio::time::sleep(SILENT_CHECK) => health.still_silent(Instant::now()),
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
        self.0.health.begin(Instant::now());
        let engine = match self.engine(deadline, cancel).await {
            Ok(engine) => engine,
            Err(error) => {
                if matches!(
                    error,
                    UpstreamError::Connect | UpstreamError::DeadlineExceeded(_)
                ) {
                    self.0.health.failed();
                }
                return Err(error);
            }
        };
        let health = &self.0.health;
        let (result, counted) = match &*engine {
            Engine::Udp(udp, tcp) => (
                match udp.exchange(query, deadline, cancel).await {
                    Ok(response) if response.truncated() => {
                        tcp.exchange(query, deadline, cancel).await
                    }
                    other => other,
                },
                false,
            ),
            Engine::Stream(pool) => watch(health, || pool.exchange(query, deadline, cancel)).await,
            Engine::Doh(client) => watch(health, || client.exchange(query, deadline, cancel)).await,
            Engine::Quic(client) => {
                watch(health, || client.exchange(query, deadline, cancel)).await
            }
        };
        match &result {
            Ok(_) => health.answered(),
            // A caller that gave up (a lost race) says nothing about the
            // upstream: its silence no longer counts.
            Err(UpstreamError::Cancelled(_)) if counted => health.retract(),
            // UDP counts its own unanswered queries (it also sees answers to
            // abandoned ones); a watched exchange was counted once already.
            Err(_) if counted || matches!(&*engine, Engine::Udp(..)) => {}
            Err(
                UpstreamError::Connect | UpstreamError::DeadlineExceeded(_) | UpstreamError::Io(_),
            ) => health.failed(),
            Err(_) => {}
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

    /// A health record that went down a moment ago and is due for a probe.
    fn due() -> Health {
        let health = Health::default();
        health.interval.set(PROBE_MIN);
        health
            .next_probe
            .set(Some(Instant::now() - Duration::from_millis(1)));
        health
    }

    #[test]
    fn probes_go_through_one_per_growing_interval_whatever_became_of_them() {
        let health = due();
        let now = Instant::now();
        assert!(health.available(now));
        for interval in [PROBE_MIN, PROBE_MIN * 2, PROBE_MAX, PROBE_MAX] {
            let now = health.next_probe.get().unwrap();
            assert!(health.available(now));
            health.begin(now);
            assert!(!health.available(now), "one probe per interval");
            assert_eq!(health.next_probe.get(), Some(now + interval));
        }
        assert!(health.is_down());
    }

    #[test]
    fn failures_while_down_change_nothing_and_an_answer_restores() {
        let health = due();
        let before = health.next_probe.get();
        health.failed();
        health.failed();
        assert_eq!(health.next_probe.get(), before);
        health.answered();
        assert!(!health.is_down());
        assert!(health.available(Instant::now()));
        assert_eq!(health.unanswered.get(), 0);
    }

    #[test]
    fn four_unanswered_queries_over_a_short_time_are_not_enough() {
        let health = Health::default();
        for _ in 0..10 {
            health.failed();
        }
        assert!(!health.is_down(), "the first must be 1.5 s old");
        health
            .first_unanswered
            .set(Some(Instant::now() - DOWN_AFTER_SILENCE));
        health.failed();
        assert!(health.is_down());
        assert!(!health.available(Instant::now()));
    }
    #[test]
    fn a_burst_still_unanswered_later_marks_the_upstream_down_without_new_failures() {
        let health = Health::default();
        for _ in 0..3 {
            health.failed();
        }
        let later = Instant::now() + DOWN_AFTER_SILENCE;
        health.still_silent(later);
        assert!(!health.is_down(), "three are not enough");
        health.failed();
        health.still_silent(Instant::now());
        assert!(!health.is_down(), "the first must be 1.5 s old");
        health.still_silent(later);
        assert!(health.is_down());

        let health = Health::default();
        for _ in 0..4 {
            health.failed();
        }
        health.answered();
        health.still_silent(later);
        assert!(!health.is_down(), "an answer ends the silence");
    }

    #[test]
    fn a_retracted_query_no_longer_counts() {
        let health = Health::default();
        for _ in 0..4 {
            health.failed();
        }
        health.retract();
        health.still_silent(Instant::now() + DOWN_AFTER_SILENCE);
        assert!(!health.is_down(), "three are not enough");
        for _ in 0..3 {
            health.retract();
        }
        assert_eq!(health.unanswered.get(), 0);
        assert_eq!(health.first_unanswered.get(), None);
    }
}
