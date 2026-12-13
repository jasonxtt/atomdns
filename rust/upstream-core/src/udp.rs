//! Plain-UDP exchange primitive over a small per-upstream socket pool.
//!
//! Every UDP [`crate::Upstream`] owns a lazily created [`Pool`] of at most
//! [`ACTIVE_SOCKETS`] unconnected sockets, each bound to a kernel-chosen
//! ephemeral port in the endpoint's address family. An exchange leases one
//! socket chosen at random, draws a fresh random DNS ID that has never been
//! issued on that socket before, sends a copy of the caller's query carrying
//! that ID, and waits for its datagram with bounded adaptive retransmission
//! over the same lease and wire ID before the caller's absolute deadline. The
//! caller's query bytes are never modified, and the accepted response is
//! returned with the caller's original ID restored, so the upstream-visible ID
//! never leaves this module.
//!
//! Each pooled socket has one small receive task, held by the pool, that reads
//! the socket and hands a datagram to the exchange whose ID it carries. A
//! socket stops taking new exchanges after [`EXCHANGES_PER_SOCKET`] exchanges
//! or [`SOCKET_LIFETIME`], and closes once its last exchange has ended. Owner
//! close ends every receive task and `Upstream::close` awaits them; dropping
//! the owner aborts them. No task outlives its owner.
//!
//! Acceptance is unchanged from the one-socket-per-exchange primitive: only a
//! datagram from the configured numeric peer address (including port) whose
//! ID matches the exchange is attributed to it. Header, TC and full DNS
//! validation then run exactly as before, and a valid truncated (TC=1) header
//! is returned as an owned observation for the composite policy; this module
//! never starts TCP. Question-section checks stay with the caller.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use atomdns_dns_core::{inspect_response_header, validate_response};
use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{
    ExchangeResponse, IgnoredDatagrams, PreparedExchange, ResponseCommit, SideEffectState,
    TerminalError, Transport, TransportCancellation, UpstreamError,
};

/// The largest possible DNS wire size. Responses are received with this full
/// legal datagram capacity and must never inherit Go's 4095-byte
/// implementation buffer, which silently truncated legal UDP responses.
const RECV_BUFFER_BYTES: usize = 65_535;

/// Sockets that take new exchanges at the same time, per upstream.
pub(crate) const ACTIVE_SOCKETS: usize = 8;

/// Exchanges one socket carries before it stops taking new ones. Every ID is
/// issued at most once per socket (tracked by a 65,536-bit O(1) bitmap), so
/// 8,192 exchanges keeps ID utilization at 12.5% while eliminating socket churn
/// under high cache-miss throughput.
pub(crate) const EXCHANGES_PER_SOCKET: usize = 8_192;

/// The longest time one socket takes new exchanges, so an idle upstream also
/// rotates to fresh ephemeral ports.
pub(crate) const SOCKET_LIFETIME: Duration = Duration::from_secs(30);

/// Maximum ready datagrams drained per receive-task wakeup before yielding back
/// to cancellation/expiry checks.
const RECV_BATCH_MAX: usize = 32;

/// Stack-allocated outbound query fast-path capacity (avoids per-exchange heap
/// allocation for standard DNS queries while keeping the future frame compact).
const INLINE_QUERY_BYTES: usize = 256;

/// Kernel CSPRNG buffer size per pool (amortizes `getrandom` syscalls).
const RANDOM_BUFFER_BYTES: usize = 512;

/// Random ID draws before a socket that keeps colliding is retired.
const ID_DRAWS: usize = 8;

/// Minimum delay before the first UDP retransmission once RTT is known.
const RETRANSMIT_MIN_DELAY: Duration = Duration::from_millis(100);

/// Initial delay before the first UDP retransmission when no healthy RTT
/// sample has been observed for this upstream yet.
const RETRANSMIT_DEFAULT_DELAY: Duration = Duration::from_millis(250);

/// Upper bound on the first UDP retransmission delay on high-RTT links.
const RETRANSMIT_MAX_INITIAL_DELAY: Duration = Duration::from_millis(600);

/// Upper bound on each exponential-backoff step between subsequent retries.
const RETRANSMIT_MAX_STEP: Duration = Duration::from_millis(800);

/// Maximum retransmissions after the initial UDP datagram send (up to 4 sends
/// total, bounded by the caller's absolute exchange deadline).
const MAX_RETRANSMITS: usize = 3;

/// Upper clamp for one RTT sample (in microseconds) so a single OS stall
/// cannot pin the EWMA indefinitely.
const RETRANSMIT_MAX_RTT_SAMPLE_US: u64 = 2_000_000;

/// Consecutive retransmitted replies needed to adapt EWMA upward when real
/// upstream RTT shifts above the current first-retry threshold (Karn's
/// algorithm backoff recovery).
const RETRANSMIT_STREAK_BUMP: u32 = 4;

fn initial_retransmit_delay(ewma_rtt_us: u64) -> Duration {
    if ewma_rtt_us == 0 {
        return RETRANSMIT_DEFAULT_DELAY;
    }
    // 3 * EWMA_RTT + 50ms safety margin, clamped to [100ms, 600ms].
    let delay_ms = ewma_rtt_us
        .saturating_mul(3)
        .saturating_div(1_000)
        .saturating_add(50);
    Duration::from_millis(delay_ms).clamp(RETRANSMIT_MIN_DELAY, RETRANSMIT_MAX_INITIAL_DELAY)
}

/// Classifies an ordinary local socket bind/setup failure.
///
/// Local setup has not sent a DNS payload, so it maps to the settled `NotSent`
/// [`UpstreamError::Connect`] category. This tiny seam keeps the mapping
/// unit-testable without injecting a socket factory.
fn bind_error(_error: &io::Error) -> UpstreamError {
    UpstreamError::Connect
}

/// Attaches retained ignored-datagram diagnostics to a terminal transport
/// error.
///
/// The primary cause is preserved verbatim and never relabelled; when nothing
/// was ignored the plain error is returned unchanged.
fn diagnosed(error: UpstreamError, ignored: IgnoredDatagrams) -> UpstreamError {
    if !ignored.any() {
        return error;
    }
    let cause = match error {
        UpstreamError::DeadlineExceeded(state) => TerminalError::DeadlineExceeded(state),
        UpstreamError::Cancelled(state) => TerminalError::Cancelled(state),
        UpstreamError::Closed(state) => TerminalError::Closed(state),
        UpstreamError::Receive(state) => TerminalError::Receive(state),
        other => return other,
    };
    UpstreamError::Diagnosed { cause, ignored }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Buffered kernel randomness for upstream IDs and socket choice.
struct RandomBytes {
    buffer: [u8; RANDOM_BUFFER_BYTES],
    used: usize,
}

impl RandomBytes {
    const fn new() -> Self {
        Self {
            buffer: [0; RANDOM_BUFFER_BYTES],
            used: RANDOM_BUFFER_BYTES,
        }
    }

    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        if self.used + N > self.buffer.len() {
            getrandom::fill(&mut self.buffer).map_err(io::Error::other)?;
            self.used = 0;
        }
        let mut out = [0; N];
        out.copy_from_slice(&self.buffer[self.used..self.used + N]);
        self.used += N;
        Ok(out)
    }

    fn id(&mut self) -> io::Result<u16> {
        self.take::<2>().map(u16::from_be_bytes)
    }

    /// A uniform-enough index below `count` (a handful of sockets).
    fn below(&mut self, count: usize) -> io::Result<usize> {
        let [byte] = self.take::<1>()?;
        Ok(usize::from(byte) % count)
    }
}

/// Number of dedicated per-worker Tokio runtime shards before falling back to
/// the shared overflow shard. Keeps every `SO_REUSEPORT` worker's upstream UDP
/// sockets, receive tasks, mutexes, and RTT estimator completely worker-local
/// (zero cross-core lock contention, zero cross-thread wakes, zero cross-heap
/// allocator churn).
const MAX_RUNTIME_SHARDS: usize = 16;

#[derive(Clone, Copy)]
struct PoolConfig {
    active: usize,
    lifetime: Duration,
    max_exchanges: usize,
    #[cfg(test)]
    retransmit_override: Option<(Duration, usize)>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            active: ACTIVE_SOCKETS,
            lifetime: SOCKET_LIFETIME,
            max_exchanges: EXCHANGES_PER_SOCKET,
            #[cfg(test)]
            retransmit_override: None,
        }
    }
}

/// One worker-local UDP socket pool shard bound to a single Tokio runtime.
#[repr(align(64))]
struct WorkerPool {
    inner: Mutex<PoolInner>,
    /// Exponential moving average of healthy first-attempt RTT in
    /// microseconds; `0` means no sample has been recorded yet.
    ewma_rtt_us: AtomicU64,
    /// Consecutive exchanges that required retransmission before receiving a
    /// valid answer. Resets on any healthy first-attempt reply.
    consecutive_retransmits: AtomicU32,
}

impl WorkerPool {
    fn new(cfg: PoolConfig) -> Self {
        Self {
            inner: Mutex::new(PoolInner {
                sockets: Vec::new(),
                random: RandomBytes::new(),
                active: cfg.active,
                lifetime: cfg.lifetime,
                max_exchanges: cfg.max_exchanges,
                #[cfg(test)]
                opened: 0,
                #[cfg(test)]
                retransmit_override: cfg.retransmit_override,
            }),
            ewma_rtt_us: AtomicU64::new(0),
            consecutive_retransmits: AtomicU32::new(0),
        }
    }

    fn lease(&self, peer: SocketAddr, owner: &TransportCancellation) -> io::Result<Lease> {
        let mut inner = lock(&self.inner);
        Pool::lease_in(&mut inner, peer, owner)
    }

    /// Returns `(initial_delay, max_retries)` for the next UDP exchange.
    #[cfg(not(test))]
    fn retransmit_policy(&self) -> (Duration, usize) {
        (
            initial_retransmit_delay(self.ewma_rtt_us.load(Ordering::Relaxed)),
            MAX_RETRANSMITS,
        )
    }

    /// Returns `(initial_delay, max_retries)` for the next UDP exchange,
    /// honouring any test-only override.
    #[cfg(test)]
    fn retransmit_policy(&self) -> (Duration, usize) {
        let override_policy = lock(&self.inner).retransmit_override;
        override_policy.unwrap_or_else(|| {
            (
                initial_retransmit_delay(self.ewma_rtt_us.load(Ordering::Relaxed)),
                MAX_RETRANSMITS,
            )
        })
    }

    /// Updates this shard's RTT estimator on a validated response.
    ///
    /// Follows Karn's algorithm: healthy first-attempt replies (`retransmits ==
    /// 0`) feed the 7/8 EWMA directly; isolated retransmitted replies are
    /// ignored so packet loss does not inflate RTT. If [`RETRANSMIT_STREAK_BUMP`]
    /// replies in a row all needed retransmission, EWMA is nudged upward so a
    /// genuine RTT shift cannot remain stuck below the true path delay.
    fn record_rtt(&self, elapsed: Duration, retransmits: usize) {
        let sample_us = u64::try_from(elapsed.as_micros())
            .unwrap_or(RETRANSMIT_MAX_RTT_SAMPLE_US)
            .clamp(1, RETRANSMIT_MAX_RTT_SAMPLE_US);
        if retransmits == 0 {
            if self.consecutive_retransmits.load(Ordering::Relaxed) != 0 {
                self.consecutive_retransmits.store(0, Ordering::Relaxed);
            }
            let prev = self.ewma_rtt_us.load(Ordering::Relaxed);
            let next = if prev == 0 {
                sample_us
            } else {
                let weighted = (u128::from(prev) * 7 + u128::from(sample_us)) / 8;
                u64::try_from(weighted)
                    .unwrap_or(RETRANSMIT_MAX_RTT_SAMPLE_US)
                    .max(1)
            };
            if next != prev {
                self.ewma_rtt_us.store(next, Ordering::Relaxed);
            }
        } else {
            let streak = self
                .consecutive_retransmits
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            if streak >= RETRANSMIT_STREAK_BUMP {
                self.consecutive_retransmits.store(0, Ordering::Relaxed);
                let prev = self.ewma_rtt_us.load(Ordering::Relaxed);
                let bumped = prev
                    .saturating_mul(2)
                    .max(sample_us)
                    .min(RETRANSMIT_MAX_RTT_SAMPLE_US);
                if bumped > prev {
                    self.ewma_rtt_us.store(bumped, Ordering::Relaxed);
                }
            }
        }
    }
}

struct ShardedPool {
    config: Mutex<PoolConfig>,
    shards: [OnceLock<(tokio::runtime::Id, WorkerPool)>; MAX_RUNTIME_SHARDS],
    overflow: OnceLock<WorkerPool>,
}

impl ShardedPool {
    fn new() -> Self {
        Self {
            config: Mutex::new(PoolConfig::default()),
            shards: std::array::from_fn(|_| OnceLock::new()),
            overflow: OnceLock::new(),
        }
    }

    fn for_each_worker(&self, mut f: impl FnMut(&WorkerPool)) {
        for slot in &self.shards {
            if let Some((_, worker)) = slot.get() {
                f(worker);
            } else {
                break;
            }
        }
        if let Some(worker) = self.overflow.get() {
            f(worker);
        }
    }
}

/// The per-upstream UDP socket pool. Its state is allocated on first use, so
/// an owner that never runs a UDP exchange (a TCP owner, for one) carries only
/// a pointer-sized empty slot. When multiple `SO_REUSEPORT` workers share one
/// upstream, each Tokio runtime gets its own isolated [`WorkerPool`] shard so
/// sockets and receive tasks never cross worker threads.
pub(crate) struct Pool {
    sharded: OnceLock<Box<ShardedPool>>,
}

struct PoolInner {
    sockets: Vec<PooledSocket>,
    random: RandomBytes,
    active: usize,
    lifetime: Duration,
    max_exchanges: usize,
    /// Sockets opened over the pool's life, for rotation tests.
    #[cfg(test)]
    opened: usize,
    /// Optional `(initial_delay, max_retries)` override for deterministic tests.
    #[cfg(test)]
    retransmit_override: Option<(Duration, usize)>,
}

/// The pool's view of one socket. Only the receive task and the leases of
/// in-flight exchanges hold the socket strongly, so it closes as soon as the
/// task has ended and the last exchange on it is gone.
struct PooledSocket {
    shared: Weak<Shared>,
    reader: JoinHandle<()>,
    /// Cancelled when the receive task ends, however it ends (aborted or
    /// dropped by a runtime shutdown included).
    done: CancellationToken,
}

impl PooledSocket {
    /// The socket, if it still takes new exchanges.
    fn accepting(&self) -> Option<Arc<Shared>> {
        self.shared.upgrade().filter(|shared| shared.accepting())
    }
}

impl Pool {
    pub(crate) const fn new() -> Self {
        Self {
            sharded: OnceLock::new(),
        }
    }

    fn sharded(&self) -> &ShardedPool {
        self.sharded
            .get_or_init(|| Box::new(ShardedPool::new()))
            .as_ref()
    }

    /// Returns the worker-local shard for the calling Tokio runtime, creating
    /// it once under `config` on the worker's first UDP exchange.
    fn current_shard(&self) -> &WorkerPool {
        let sharded = self.sharded();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let rt_id = handle.id();
            for slot in &sharded.shards {
                if let Some((id, worker)) = slot.get() {
                    if *id == rt_id {
                        return worker;
                    }
                } else {
                    break;
                }
            }
            let cfg = *lock(&sharded.config);
            for slot in &sharded.shards {
                if let Some((id, worker)) = slot.get() {
                    if *id == rt_id {
                        return worker;
                    }
                } else {
                    let (_, worker) = slot.get_or_init(|| (rt_id, WorkerPool::new(cfg)));
                    return worker;
                }
            }
        }
        sharded.overflow.get_or_init(|| {
            let cfg = *lock(&sharded.config);
            WorkerPool::new(cfg)
        })
    }

    fn lease_in(
        inner: &mut PoolInner,
        peer: SocketAddr,
        owner: &TransportCancellation,
    ) -> io::Result<Lease> {
        let PoolInner {
            sockets,
            random,
            active,
            lifetime,
            max_exchanges,
            #[cfg(test)]
            opened,
            #[cfg(test)]
                retransmit_override: _,
        } = inner;
        // Receive tasks that ended (retired and drained, owner closed, or a
        // runtime that shut down) leave the pool.
        sockets.retain(|socket| !socket.done.is_cancelled());
        let mut open_error = None;
        for _ in 0..=*active {
            let mut accepting = sockets
                .iter()
                .filter(|socket| socket.accepting().is_some())
                .count();
            if accepting < *active {
                match PooledSocket::open(peer, owner, *lifetime, *max_exchanges) {
                    Ok(socket) => {
                        sockets.push(socket);
                        accepting += 1;
                        #[cfg(test)]
                        {
                            *opened += 1;
                        }
                    }
                    Err(error) => open_error = Some(error),
                }
            }
            if accepting == 0 {
                break;
            }
            let pick = random.below(accepting)?;
            let shared = sockets.iter().filter_map(PooledSocket::accepting).nth(pick);
            // A pick can only vanish if its receive task retired it between
            // the count and the pick; try again.
            let Some(shared) = shared else { continue };
            if let Some((index, id)) = shared.allocate(random)? {
                return Ok(Lease { shared, index, id });
            }
        }
        Err(open_error.unwrap_or_else(|| io::Error::other("no usable upstream UDP socket")))
    }

    /// Waits for every receive task across all worker shards to end after owner
    /// close; with no exchange left, each socket closes with its task. The
    /// owner token is already cancelled, so each task ends at its next poll.
    ///
    /// Nothing is taken out of the pool, so concurrent close calls all wait
    /// for the same tasks, and a cancelled close loses nothing.
    pub(crate) async fn close(&self) {
        let mut done = Vec::new();
        if let Some(sharded) = self.sharded.get() {
            sharded.for_each_worker(|worker| {
                let inner = lock(&worker.inner);
                done.extend(inner.sockets.iter().map(|socket| socket.done.clone()));
            });
        }
        for done in done {
            done.cancelled().await;
        }
    }

    /// Sockets whose receive task is still running across all worker shards.
    #[cfg(test)]
    pub(crate) fn open_sockets(&self) -> usize {
        let mut total = 0;
        if let Some(sharded) = self.sharded.get() {
            sharded.for_each_worker(|worker| {
                total += lock(&worker.inner)
                    .sockets
                    .iter()
                    .filter(|socket| !socket.done.is_cancelled())
                    .count();
            });
        }
        total
    }

    /// Overrides the active socket count and lifetime for tests.
    #[cfg(test)]
    pub(crate) fn configure(&self, active: usize, lifetime: Duration) {
        let sharded = self.sharded();
        let mut cfg = lock(&sharded.config);
        cfg.active = active;
        cfg.lifetime = lifetime;
        sharded.for_each_worker(|worker| {
            let mut inner = lock(&worker.inner);
            inner.active = active;
            inner.lifetime = lifetime;
        });
    }

    /// Overrides the per-socket exchange retirement budget for tests.
    #[cfg(test)]
    pub(crate) fn configure_budget(&self, max_exchanges: usize) {
        let sharded = self.sharded();
        let mut cfg = lock(&sharded.config);
        cfg.max_exchanges = max_exchanges;
        sharded.for_each_worker(|worker| {
            lock(&worker.inner).max_exchanges = max_exchanges;
        });
    }

    /// Overrides the retransmission schedule for deterministic unit tests.
    #[cfg(test)]
    pub(crate) fn configure_retransmit(&self, initial_delay: Duration, max_retries: usize) {
        let sharded = self.sharded();
        let mut cfg = lock(&sharded.config);
        cfg.retransmit_override = Some((initial_delay, max_retries));
        sharded.for_each_worker(|worker| {
            lock(&worker.inner).retransmit_override = Some((initial_delay, max_retries));
        });
    }

    /// Current EWMA RTT estimate in microseconds (`0` if unmeasured).
    #[cfg(test)]
    pub(crate) fn ewma_rtt_us(&self) -> u64 {
        let Some(sharded) = self.sharded.get() else {
            return 0;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let rt_id = handle.id();
            for slot in &sharded.shards {
                if let Some((id, worker)) = slot.get() {
                    if *id == rt_id {
                        return worker.ewma_rtt_us.load(Ordering::Relaxed);
                    }
                } else {
                    break;
                }
            }
        }
        let mut max_rtt = 0;
        sharded.for_each_worker(|worker| {
            max_rtt = max_rtt.max(worker.ewma_rtt_us.load(Ordering::Relaxed));
        });
        max_rtt
    }

    /// Sockets opened over the pool's life across all worker shards.
    #[cfg(test)]
    pub(crate) fn opened(&self) -> usize {
        let mut total = 0;
        if let Some(sharded) = self.sharded.get() {
            sharded.for_each_worker(|worker| {
                total += lock(&worker.inner).opened;
            });
        }
        total
    }

    /// Leases not yet dropped, summed over all worker shards.
    #[cfg(test)]
    pub(crate) fn live_leases(&self) -> usize {
        let mut total = 0;
        if let Some(sharded) = self.sharded.get() {
            sharded.for_each_worker(|worker| {
                total += lock(&worker.inner)
                    .sockets
                    .iter()
                    .filter_map(|socket| socket.shared.upgrade())
                    .map(|shared| lock(&shared.state).live)
                    .sum::<usize>();
            });
        }
        total
    }

    /// A weak handle to every pooled socket, to observe its release.
    #[cfg(test)]
    pub(crate) fn weak_sockets(&self) -> Vec<std::sync::Weak<impl Sized + use<>>> {
        let mut out = Vec::new();
        if let Some(sharded) = self.sharded.get() {
            sharded.for_each_worker(|worker| {
                out.extend(
                    lock(&worker.inner)
                        .sockets
                        .iter()
                        .map(|socket| socket.shared.clone()),
                );
            });
        }
        out
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Some(sharded) = self.sharded.get_mut() {
            for slot in &mut sharded.shards {
                if let Some((_, worker)) = slot.get_mut() {
                    let inner = worker
                        .inner
                        .get_mut()
                        .unwrap_or_else(PoisonError::into_inner);
                    for socket in &inner.sockets {
                        socket.reader.abort();
                    }
                }
            }
            if let Some(worker) = sharded.overflow.get_mut() {
                let inner = worker
                    .inner
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner);
                for socket in &inner.sockets {
                    socket.reader.abort();
                }
            }
        }
    }
}

impl PooledSocket {
    fn open(
        peer: SocketAddr,
        owner: &TransportCancellation,
        lifetime: Duration,
        max_exchanges: usize,
    ) -> io::Result<Self> {
        let bind = match peer {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = std::net::UdpSocket::bind(bind)?;
        socket.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            socket: UdpSocket::from_std(socket)?,
            retired: AtomicBool::new(false),
            state: Mutex::new(SocketState {
                issued_bits: Box::new([0u64; 1024]),
                issued_count: 0,
                max_exchanges,
                waiting_by_id: HashMap::with_capacity(64),
                entries: Vec::with_capacity(64),
                free_indices: Vec::new(),
                live: 0,
                retired: false,
            }),
            idle: Notify::new(),
        });
        let done = CancellationToken::new();
        // The guard lives in the task's future from the start, so `done` is
        // cancelled even if the task is dropped before its first poll.
        let finished = done.clone().drop_guard();
        let reader = tokio::spawn({
            let shared = Arc::clone(&shared);
            let owner = owner.clone();
            async move {
                let _finished = finished;
                receive(shared, peer, owner, lifetime).await;
            }
        });
        Ok(Self {
            shared: Arc::downgrade(&shared),
            reader,
            done,
        })
    }
}

/// One pooled socket and the exchanges issued on it.
struct Shared {
    socket: UdpSocket,
    /// Lock-free fast-path mirror of `SocketState::retired`.
    retired: AtomicBool,
    state: Mutex<SocketState>,
    /// Signalled when a retired socket's last exchange ends.
    idle: Notify,
}

struct SocketState {
    /// 65,536-bit bitmap of every DNS transaction ID ever issued on this
    /// socket. Guarantees O(1) uniqueness checks and exact late-datagram
    /// recognition after an exchange ends.
    issued_bits: Box<[u64; 1024]>,
    /// Total IDs issued on this socket so far.
    issued_count: usize,
    /// Maximum IDs this socket will issue before retiring.
    max_exchanges: usize,
    /// Maps currently waiting transaction ID -> index in `entries`.
    waiting_by_id: HashMap<u16, usize>,
    /// Reusable slab of in-flight exchange slots.
    entries: Vec<Entry>,
    /// Recycled indices into `entries`.
    free_indices: Vec<usize>,
    /// Exchanges whose lease has not been dropped yet.
    live: usize,
    /// No new exchanges; the socket closes once `live` reaches zero.
    retired: bool,
}

impl SocketState {
    fn is_issued(&self, id: u16) -> bool {
        let word = usize::from(id >> 6);
        let bit = 1u64 << u32::from(id & 63);
        (self.issued_bits[word] & bit) != 0
    }

    fn mark_issued(&mut self, id: u16) {
        let word = usize::from(id >> 6);
        let bit = 1u64 << u32::from(id & 63);
        self.issued_bits[word] |= bit;
    }
}

struct Entry {
    slot: Slot,
    ignored: IgnoredDatagrams,
}

enum Slot {
    Waiting(Option<Waker>),
    Delivered(Vec<u8>),
    ReceiveFailed,
    /// Consumed, or the exchange ended: later datagrams are late.
    Gone,
}

enum Delivery {
    Datagram(Vec<u8>),
    ReceiveFailed,
}

impl Shared {
    fn accepting(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
    }

    /// Issues a fresh ID on this socket, or retires it when none is found.
    fn allocate(&self, random: &mut RandomBytes) -> io::Result<Option<(usize, u16)>> {
        let mut state = lock(&self.state);
        if state.retired {
            return Ok(None);
        }
        for _ in 0..ID_DRAWS {
            let id = random.id()?;
            if state.is_issued(id) {
                continue;
            }
            state.mark_issued(id);
            state.issued_count += 1;
            let index = if let Some(index) = state.free_indices.pop() {
                state.entries[index] = Entry {
                    slot: Slot::Waiting(None),
                    ignored: IgnoredDatagrams::NONE,
                };
                index
            } else {
                let index = state.entries.len();
                state.entries.push(Entry {
                    slot: Slot::Waiting(None),
                    ignored: IgnoredDatagrams::NONE,
                });
                index
            };
            state.waiting_by_id.insert(id, index);
            state.live += 1;
            if state.issued_count >= state.max_exchanges {
                state.retired = true;
                self.retired.store(true, Ordering::Release);
            }
            return Ok(Some((index, id)));
        }
        state.retired = true;
        self.retired.store(true, Ordering::Release);
        let drained = state.live == 0;
        drop(state);
        if drained {
            self.idle.notify_one();
        }
        Ok(None)
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        lock(&self.state).retired = true;
    }

    fn drained(&self) -> bool {
        if !self.retired.load(Ordering::Acquire) {
            return false;
        }
        let state = lock(&self.state);
        state.retired && state.live == 0
    }

    /// Hands one received datagram to the exchange whose ID it carries.
    ///
    /// | source | ID | effect |
    /// | --- | --- | --- |
    /// | peer | issued, waiting | delivered, exchange woken |
    /// | peer | issued, ended or already delivered | dropped (late) |
    /// | peer | never issued, or no ID | `response_id_mismatch` on every waiting exchange |
    /// | other | issued, waiting | `unexpected_peer` on that exchange |
    /// | other | issued, ended | dropped (late) |
    /// | other | never issued, or no ID | `unexpected_peer` on every waiting exchange |
    fn dispatch(&self, datagram: &[u8], from_peer: bool) {
        let mut state = lock(&self.state);
        let id = datagram
            .get(..2)
            .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
        if let Some(id) = id {
            if let Some(&index) = state.waiting_by_id.get(&id) {
                if !from_peer {
                    state.entries[index].ignored.record_unexpected_peer();
                    return;
                }
                state.waiting_by_id.remove(&id);
                let Slot::Waiting(waker) = &mut state.entries[index].slot else {
                    return;
                };
                let waker = waker.take();
                state.entries[index].slot = Slot::Delivered(datagram.to_vec());
                drop(state);
                if let Some(waker) = waker {
                    waker.wake();
                }
                return;
            }
            if state.is_issued(id) {
                // Issued previously, already delivered or ended: drop as late.
                return;
            }
        }
        let SocketState {
            waiting_by_id,
            entries,
            ..
        } = &mut *state;
        for &index in waiting_by_id.values() {
            if from_peer {
                entries[index].ignored.record_response_id_mismatch();
            } else {
                entries[index].ignored.record_unexpected_peer();
            }
        }
    }

    /// A receive failure ends every waiting exchange and retires the socket.
    fn fail_waiters(&self) {
        let mut wakers = Vec::new();
        self.retired.store(true, Ordering::Release);
        {
            let mut state = lock(&self.state);
            state.retired = true;
            let SocketState {
                waiting_by_id,
                entries,
                ..
            } = &mut *state;
            for (_, index) in waiting_by_id.drain() {
                if let Slot::Waiting(waker) = &mut entries[index].slot {
                    wakers.extend(waker.take());
                    entries[index].slot = Slot::ReceiveFailed;
                }
            }
        }
        for waker in wakers {
            waker.wake();
        }
    }
}

/// The receive task of one pooled socket.
async fn receive(
    shared: Arc<Shared>,
    peer: SocketAddr,
    owner: TransportCancellation,
    lifetime: Duration,
) {
    let owner_closed = owner.cancelled();
    tokio::pin!(owner_closed);
    let expiry = tokio::time::sleep(lifetime);
    tokio::pin!(expiry);
    let mut expired = false;
    let mut buffer = vec![0u8; RECV_BUFFER_BYTES];
    enum Wake {
        Datagram(io::Result<(usize, SocketAddr)>),
        Check,
        Stop,
    }
    loop {
        if shared.drained() {
            break;
        }
        let wake = tokio::select! {
            biased;
            () = &mut owner_closed => Wake::Stop,
            () = shared.idle.notified() => Wake::Check,
            () = &mut expiry, if !expired => {
                expired = true;
                shared.retire();
                Wake::Check
            }
            received = shared.socket.recv_from(&mut buffer) => Wake::Datagram(received),
        };
        match wake {
            Wake::Datagram(Ok((length, from))) => {
                shared.dispatch(&buffer[..length], from == peer);
                for _ in 1..RECV_BATCH_MAX {
                    if owner.is_cancelled() {
                        shared.retire();
                        return;
                    }
                    match shared.socket.try_recv_from(&mut buffer) {
                        Ok((length, from)) => shared.dispatch(&buffer[..length], from == peer),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            shared.fail_waiters();
                            shared.retire();
                            return;
                        }
                    }
                }
            }
            Wake::Datagram(Err(_)) => {
                shared.fail_waiters();
                break;
            }
            Wake::Check => {}
            Wake::Stop => break,
        }
    }
    shared.retire();
}

/// One exchange's registration on a pooled socket, released on drop.
struct Lease {
    shared: Arc<Shared>,
    index: usize,
    id: u16,
}

impl Lease {
    fn poll_delivery(&self, cx: &mut Context<'_>) -> Poll<Delivery> {
        let mut state = lock(&self.shared.state);
        let slot = &mut state.entries[self.index].slot;
        match slot {
            Slot::Waiting(registered) => {
                if !registered
                    .as_ref()
                    .is_some_and(|waker| waker.will_wake(cx.waker()))
                {
                    *registered = Some(cx.waker().clone());
                }
                Poll::Pending
            }
            Slot::Delivered(_) => match std::mem::replace(slot, Slot::Gone) {
                Slot::Delivered(datagram) => Poll::Ready(Delivery::Datagram(datagram)),
                _ => unreachable!("matched Delivered"),
            },
            Slot::ReceiveFailed => {
                *slot = Slot::Gone;
                Poll::Ready(Delivery::ReceiveFailed)
            }
            // A lease is consumed at most once; a second poll never happens.
            Slot::Gone => Poll::Pending,
        }
    }

    fn ignored(&self) -> IgnoredDatagrams {
        lock(&self.shared.state).entries[self.index].ignored
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let drained = {
            let mut state = lock(&self.shared.state);
            state.waiting_by_id.remove(&self.id);
            state.entries[self.index].slot = Slot::Gone;
            state.entries[self.index].ignored = IgnoredDatagrams::NONE;
            state.free_indices.push(self.index);
            state.live -= 1;
            state.retired && state.live == 0
        };
        if drained {
            self.shared.idle.notify_one();
        }
    }
}

/// Stack-allocated outbound query copy for normal DNS messages, avoiding
/// per-exchange heap allocation when rewriting the two-byte transaction ID.
// Almost every DNS query uses the Inline variant; Heap is a cold fallback for
// >256-byte queries (large EDNS/TSIG payloads).
#[allow(clippy::large_enum_variant)]
enum OutboundPacket {
    Inline {
        buf: [u8; INLINE_QUERY_BYTES],
        len: usize,
    },
    Heap(Vec<u8>),
}

impl OutboundPacket {
    fn from_query_with_id(query: &[u8], id: u16) -> Self {
        let id_bytes = id.to_be_bytes();
        if query.len() <= INLINE_QUERY_BYTES {
            let mut buf = [0u8; INLINE_QUERY_BYTES];
            buf[..query.len()].copy_from_slice(query);
            buf[..2].copy_from_slice(&id_bytes);
            Self::Inline {
                buf,
                len: query.len(),
            }
        } else {
            let mut vec = query.to_vec();
            vec[..2].copy_from_slice(&id_bytes);
            Self::Heap(vec)
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

#[derive(Clone, Copy)]
struct RetrySchedule {
    deadline_at: Instant,
    initial_sent_at: Instant,
    initial_delay: Duration,
    max_retries: usize,
}

enum RetryOutcome {
    Closed,
    Cancelled,
    Deadline,
    Delivery(Delivery),
    Sent(bool),
}

async fn send_initial_datagram<F1, F2>(
    socket: &UdpSocket,
    outbound: &[u8],
    endpoint: SocketAddr,
    deadline_at: Instant,
    mut owner_cancelled: Pin<&mut F1>,
    mut caller_cancelled: Pin<&mut F2>,
) -> Result<usize, UpstreamError>
where
    F1: Future<Output = ()>,
    F2: Future<Output = ()>,
{
    match socket.try_send_to(outbound, endpoint) {
        Ok(sent) => Ok(sent),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline_at));
            tokio::pin!(deadline);
            tokio::select! {
                biased;
                () = &mut owner_cancelled => Err(UpstreamError::Closed(SideEffectState::NotSent)),
                () = &mut caller_cancelled => Err(UpstreamError::Cancelled(SideEffectState::NotSent)),
                () = &mut deadline => Err(UpstreamError::DeadlineExceeded(SideEffectState::NotSent)),
                result = socket.send_to(outbound, endpoint) => {
                    result.map_err(|_| UpstreamError::Send(SideEffectState::MaybeSent))
                }
            }
        }
        Err(_) => Err(UpstreamError::Send(SideEffectState::MaybeSent)),
    }
}

async fn retransmit_datagram<F1, F2>(
    lease: &Lease,
    outbound: &[u8],
    endpoint: SocketAddr,
    deadline_tokio: tokio::time::Instant,
    mut timer: Pin<&mut tokio::time::Sleep>,
    mut owner_cancelled: Pin<&mut F1>,
    mut caller_cancelled: Pin<&mut F2>,
) -> RetryOutcome
where
    F1: Future<Output = ()>,
    F2: Future<Output = ()>,
{
    match lease.shared.socket.try_send_to(outbound, endpoint) {
        Ok(sent) => RetryOutcome::Sent(sent == outbound.len()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            timer.as_mut().reset(deadline_tokio);
            tokio::select! {
                biased;
                () = &mut owner_cancelled => RetryOutcome::Closed,
                () = &mut caller_cancelled => RetryOutcome::Cancelled,
                () = &mut timer => RetryOutcome::Deadline,
                delivery = poll_fn(|cx| lease.poll_delivery(cx)) => RetryOutcome::Delivery(delivery),
                result = lease.shared.socket.send_to(outbound, endpoint) => {
                    RetryOutcome::Sent(matches!(result, Ok(sent) if sent == outbound.len()))
                }
            }
        }
        Err(_) => RetryOutcome::Sent(false),
    }
}

async fn wait_for_delivery<F1, F2>(
    lease: &Lease,
    outbound: &[u8],
    endpoint: SocketAddr,
    schedule: RetrySchedule,
    mut owner_cancelled: Pin<&mut F1>,
    mut caller_cancelled: Pin<&mut F2>,
) -> Result<(Delivery, usize), UpstreamError>
where
    F1: Future<Output = ()>,
    F2: Future<Output = ()>,
{
    enum WaitEvent {
        Closed,
        Cancelled,
        Timer,
        Delivery(Delivery),
    }

    let deadline_tokio = tokio::time::Instant::from_std(schedule.deadline_at);
    let max_step = RETRANSMIT_MAX_STEP.max(schedule.initial_delay);
    let mut step = schedule.initial_delay;
    let mut retransmits: usize = 0;
    let mut next_retry_at = (schedule.max_retries > 0)
        .then(|| schedule.initial_sent_at.checked_add(step))
        .flatten()
        .filter(|&at| at < schedule.deadline_at);
    let timer = tokio::time::sleep_until(tokio::time::Instant::from_std(
        next_retry_at.unwrap_or(schedule.deadline_at),
    ));
    tokio::pin!(timer);

    loop {
        let event = tokio::select! {
            biased;
            () = &mut owner_cancelled => WaitEvent::Closed,
            () = &mut caller_cancelled => WaitEvent::Cancelled,
            () = &mut timer => WaitEvent::Timer,
            delivery = poll_fn(|cx| lease.poll_delivery(cx)) => WaitEvent::Delivery(delivery),
        };
        match event {
            WaitEvent::Closed => {
                return Err(diagnosed(
                    UpstreamError::Closed(SideEffectState::Sent),
                    lease.ignored(),
                ));
            }
            WaitEvent::Cancelled => {
                return Err(diagnosed(
                    UpstreamError::Cancelled(SideEffectState::Sent),
                    lease.ignored(),
                ));
            }
            WaitEvent::Delivery(delivery) => return Ok((delivery, retransmits)),
            WaitEvent::Timer => {
                if next_retry_at.is_none() || Instant::now() >= schedule.deadline_at {
                    return Err(diagnosed(
                        UpstreamError::DeadlineExceeded(SideEffectState::Sent),
                        lease.ignored(),
                    ));
                }
                match retransmit_datagram(
                    lease,
                    outbound,
                    endpoint,
                    deadline_tokio,
                    timer.as_mut(),
                    owner_cancelled.as_mut(),
                    caller_cancelled.as_mut(),
                )
                .await
                {
                    RetryOutcome::Closed => {
                        return Err(diagnosed(
                            UpstreamError::Closed(SideEffectState::Sent),
                            lease.ignored(),
                        ));
                    }
                    RetryOutcome::Cancelled => {
                        return Err(diagnosed(
                            UpstreamError::Cancelled(SideEffectState::Sent),
                            lease.ignored(),
                        ));
                    }
                    RetryOutcome::Deadline => {
                        return Err(diagnosed(
                            UpstreamError::DeadlineExceeded(SideEffectState::Sent),
                            lease.ignored(),
                        ));
                    }
                    RetryOutcome::Delivery(delivery) => return Ok((delivery, retransmits)),
                    RetryOutcome::Sent(true) => {
                        retransmits += 1;
                        step = step.saturating_mul(2).min(max_step);
                        let sent_at = Instant::now();
                        next_retry_at = (retransmits < schedule.max_retries)
                            .then(|| sent_at.checked_add(step))
                            .flatten()
                            .filter(|&at| at < schedule.deadline_at);
                    }
                    RetryOutcome::Sent(false) => {
                        // Never fail an already-`Sent` exchange on a retry
                        // send error; stop scheduling retries and wait out the
                        // remaining deadline for any in-flight reply.
                        next_retry_at = None;
                    }
                }
                timer.as_mut().reset(tokio::time::Instant::from_std(
                    next_retry_at.unwrap_or(schedule.deadline_at),
                ));
            }
        }
    }
}

/// Runs one UDP exchange for a prepared exchange over the upstream's pool.
///
/// The caller has already validated the request, transport, and owner
/// lifecycle through [`crate::Upstream::prepare_exchange`]. Every async wake
/// re-applies the owner-close, caller-cancellation, and absolute-deadline
/// precedence from [`crate::ExchangeControl::check_at`]: owner close is
/// `Closed`, caller cancellation is `Cancelled`, and the deadline is
/// `DeadlineExceeded`, with cancellation winning a tie.
pub(crate) async fn exchange(
    prepared: &PreparedExchange<'_>,
    commit: &ResponseCommit<'_>,
    pool: &Pool,
) -> Result<ExchangeResponse, UpstreamError> {
    debug_assert_eq!(prepared.endpoint().transport(), Transport::Udp);

    // Before the lease: owner close, caller cancellation, then deadline.
    prepared.check_at(Instant::now(), SideEffectState::NotSent)?;

    let endpoint = prepared.endpoint().address();
    let owner = prepared.owner_cancellation();
    let shard = pool.current_shard();
    // A local socket setup failure is a `Connect` runtime failure that has
    // sent nothing; `Connect.side_effect()` is already `NotSent`. The lease is
    // registered before the send, so an immediate answer is never missed, and
    // it is released on every return and drop path below.
    let lease = shard
        .lease(endpoint, &owner)
        .map_err(|error| bind_error(&error))?;

    let caller = prepared.context().cancellation();
    let owner_cancelled = owner.cancelled();
    let caller_cancelled = caller.cancelled();
    tokio::pin!(owner_cancelled);
    tokio::pin!(caller_cancelled);

    let deadline_at = prepared.context().deadline();
    let request_id = prepared.request().request_id();
    let query = prepared.request().query();
    // Only the owned outbound copy carries the upstream ID.
    let outbound = OutboundPacket::from_query_with_id(query, lease.id);
    let outbound_bytes = outbound.as_slice();

    // Before send: re-apply the control, then send the query, racing owner
    // close, caller cancellation, and the deadline if the socket blocks.
    prepared.check_at(Instant::now(), SideEffectState::NotSent)?;
    let sent = send_initial_datagram(
        &lease.shared.socket,
        outbound_bytes,
        endpoint,
        deadline_at,
        owner_cancelled.as_mut(),
        caller_cancelled.as_mut(),
    )
    .await?;
    // Only a complete datagram send is `Sent`; a short send is uncertain.
    if sent != outbound_bytes.len() {
        return Err(UpstreamError::Send(SideEffectState::MaybeSent));
    }
    let initial_sent_at = Instant::now();

    // Re-apply owner close, caller cancellation, and the shared absolute
    // deadline before waiting. Ignored datagrams never wake this exchange:
    // the receive task records them as diagnostics on the lease, and they are
    // attached only to the terminal error.
    prepared
        .check_at(initial_sent_at, SideEffectState::Sent)
        .map_err(|error| diagnosed(error, lease.ignored()))?;
    let (initial_delay, max_retries) = shard.retransmit_policy();
    let schedule = RetrySchedule {
        deadline_at,
        initial_sent_at,
        initial_delay,
        max_retries,
    };
    let (delivery, retransmits) = wait_for_delivery(
        &lease,
        outbound_bytes,
        endpoint,
        schedule,
        owner_cancelled,
        caller_cancelled,
    )
    .await?;
    let mut datagram = match delivery {
        Delivery::Datagram(datagram) => datagram,
        Delivery::ReceiveFailed => {
            return Err(diagnosed(
                UpstreamError::Receive(SideEffectState::Sent),
                lease.ignored(),
            ));
        }
    };

    // The datagram came from the configured peer and carries this exchange's
    // ID. A QR-clear or too-short one is terminally malformed.
    let header = match inspect_response_header(&datagram) {
        Ok(header) => header,
        Err(_) => return Err(UpstreamError::MalformedResponse),
    };
    debug_assert_eq!(header.id, lease.id);
    // The caller only ever sees its own ID.
    datagram[..2].copy_from_slice(&request_id.to_be_bytes());
    // A valid matching TC header is a successful UDP observation owned by the
    // response; the composite policy decides on TCP from it.
    if header.truncated {
        shard.record_rtt(initial_sent_at.elapsed(), retransmits);
        // The commit gate is the final decision before the owned observation.
        commit.before_commit().await;
        commit
            .commit()
            .map_err(|error| diagnosed(error, lease.ignored()))?;
        return Ok(ExchangeResponse::new(
            datagram,
            request_id,
            request_id,
            Transport::Udp,
            true,
        ));
    }
    // Only a complete non-TC wire that passes dns-core validation may be
    // returned as the accepted response.
    if validate_response(&datagram).is_err() {
        return Err(UpstreamError::MalformedResponse);
    }
    shard.record_rtt(initial_sent_at.elapsed(), retransmits);
    // Validation is complete; the commit gate is the single linearization
    // point against owner close, immediately before the owned response.
    commit.before_commit().await;
    commit
        .commit()
        .map_err(|error| diagnosed(error, lease.ignored()))?;
    Ok(ExchangeResponse::new(
        datagram,
        request_id,
        request_id,
        Transport::Udp,
        false,
    ))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tokio::task::{JoinHandle, spawn_blocking};
    use tokio::time::timeout;

    use super::bind_error;
    use crate::{
        CloseResult, CloseTransition, CommitPause, Endpoint, ExchangeContext, ExchangeRequest,
        LifecycleState, SideEffectState, TerminalError, Transport, TransportCancellation, Upstream,
        UpstreamError,
    };

    /// The largest legal IPv4 UDP payload, matching the production receive
    /// buffer and the Slice1 integration fixtures.
    const LEGAL_UDP_PAYLOAD: usize = 65_507;

    /// Bounds every exchange so a missing or broken socket path cannot hang CI.
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// Runs one bounded current-thread runtime for a single test.
    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread test runtime")
            .block_on(future)
    }

    /// A valid query with a caller-chosen ID.
    fn query_wire(id: u16) -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&[0x01, 0x00]); // RD=1, QR=0, opcode QUERY
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&[0x07, b'e', b'x', b'a', b'm', b'p', b'l', b'e']);
        wire.extend_from_slice(&[0x03, b'o', b'r', b'g', 0x00]);
        wire.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
        wire
    }

    /// A complete, dns-core-valid response with a one-byte answer marker.
    fn response_wire(id: u16, marker: u8) -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&[0x81, 0x80]); // QR=1, RD=1, RA=1
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&[0x07, b'e', b'x', b'a', b'm', b'p', b'l', b'e']);
        wire.extend_from_slice(&[0x03, b'o', b'r', b'g', 0x00]);
        wire.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
        wire.extend_from_slice(&[0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01]);
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&[0x00, 0x04, 192, 0, 2, marker]);
        wire
    }

    /// A truncated (TC=1) response header that the TC path accepts without a
    /// complete verified body and without any TCP fallback.
    fn truncated_response_wire(id: u16) -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend_from_slice(&id.to_be_bytes());
        wire.extend_from_slice(&[0x83, 0x80]); // QR=1, TC=1, RD=1, RA=1
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire
    }

    fn bind_ipv4() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ipv4 loopback");
        let address = socket.local_addr().expect("local address");
        (socket, address)
    }

    fn udp_endpoint(address: SocketAddr) -> Endpoint {
        Endpoint::new(address, Transport::Udp).expect("numeric udp endpoint")
    }

    fn open_context() -> ExchangeContext {
        ExchangeContext::new(
            Instant::now() + Duration::from_secs(30),
            TransportCancellation::new(),
        )
    }

    /// Receives one datagram and sends `reply` back to its source, carrying
    /// the received (upstream-visible) ID.
    fn reply_once(socket: UdpSocket, reply: Vec<u8>) -> JoinHandle<()> {
        spawn_blocking(move || {
            let mut buffer = vec![0u8; LEGAL_UDP_PAYLOAD];
            let (_, peer) = socket.recv_from(&mut buffer).expect("receive query");
            let reply = with_id(reply, wire_id(&buffer));
            socket.send_to(&reply, peer).expect("send reply");
        })
    }

    /// Installs the deterministic pre-commit pause seam and returns the test's
    /// handle to it.
    fn install_pause(upstream: &Upstream) -> Arc<CommitPause> {
        let pause = Arc::new(CommitPause::new());
        upstream.install_commit_pause(Arc::clone(&pause));
        pause
    }

    /// Spawns one exchange on the current-thread runtime.
    fn spawn_exchange(
        upstream: &Arc<Upstream>,
        query: Vec<u8>,
    ) -> tokio::task::JoinHandle<Result<crate::ExchangeResponse, UpstreamError>> {
        let upstream = Arc::clone(upstream);
        tokio::spawn(async move {
            let request = ExchangeRequest::new(&query).expect("valid query");
            upstream.exchange(request, open_context()).await
        })
    }

    #[test]
    fn owner_close_wins_when_it_reaches_the_commit_gate_first() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let id = 0xe001;
            let server_task = reply_once(server, response_wire(id, 40));

            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let pause = install_pause(&upstream);
            let exchange_task = spawn_exchange(&upstream, query_wire(id));

            // The datagram is received and validated, but the response commit
            // has not run yet: the exchange is parked on the test seam.
            timeout(TEST_TIMEOUT, pause.arrived())
                .await
                .expect("exchange reaches the pre-commit gate");
            assert_eq!(upstream.in_flight_exchanges(), 1);

            // Owner close reaches the shared gate first.
            assert_eq!(upstream.begin_close(), CloseTransition::BeganClosing);
            assert_eq!(upstream.lifecycle_state(), LifecycleState::Closing);

            // Releasing the seam lets the commit observe Closing and lose.
            pause.release();
            let outcome = timeout(TEST_TIMEOUT, exchange_task)
                .await
                .expect("exchange bounded")
                .expect("exchange joined");
            assert_eq!(
                outcome.err().expect("owner close wins the commit gate"),
                UpstreamError::Closed(SideEffectState::Sent)
            );

            // The already-begun async close drains and reaches Closed.
            assert_eq!(upstream.close().await, CloseResult::Closed);
            assert_eq!(upstream.lifecycle_state(), LifecycleState::Closed);
            assert_eq!(upstream.in_flight_exchanges(), 0);

            server_task.await.expect("server task joined");
        });
    }

    #[test]
    fn owner_close_wins_the_commit_gate_for_a_truncated_response() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let id = 0xe002;
            let server_task = reply_once(server, truncated_response_wire(id));

            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let pause = install_pause(&upstream);
            let exchange_task = spawn_exchange(&upstream, query_wire(id));

            timeout(TEST_TIMEOUT, pause.arrived())
                .await
                .expect("TC exchange reaches the pre-commit gate");
            assert_eq!(upstream.begin_close(), CloseTransition::BeganClosing);
            pause.release();

            let outcome = timeout(TEST_TIMEOUT, exchange_task)
                .await
                .expect("exchange bounded")
                .expect("exchange joined");
            assert_eq!(
                outcome
                    .err()
                    .expect("owner close wins the commit gate for a TC response"),
                UpstreamError::Closed(SideEffectState::Sent)
            );
            assert_eq!(upstream.close().await, CloseResult::Closed);

            server_task.await.expect("server task joined");
        });
    }

    #[test]
    fn response_commit_before_owner_close_is_not_reversed() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let id = 0xe003;
            let expected = response_wire(id, 41);
            let server_task = reply_once(server, expected.clone());

            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let pause = install_pause(&upstream);
            let exchange_task = spawn_exchange(&upstream, query_wire(id));

            timeout(TEST_TIMEOUT, pause.arrived())
                .await
                .expect("exchange reaches the pre-commit gate");
            assert_eq!(upstream.lifecycle_state(), LifecycleState::Open);

            // The commit reaches the gate while the owner is Open and wins.
            pause.release();
            let response = timeout(TEST_TIMEOUT, exchange_task)
                .await
                .expect("exchange bounded")
                .expect("exchange joined")
                .expect("the response commits while the owner is Open");
            assert_eq!(response.response_id(), id);
            assert_eq!(response.wire(), expected.as_slice());
            assert!(!response.truncated());

            // A close that starts afterwards cannot reverse the committed
            // response and still drains the released registration to Closed.
            assert_eq!(upstream.close().await, CloseResult::Closed);
            assert_eq!(upstream.lifecycle_state(), LifecycleState::Closed);
            assert_eq!(upstream.in_flight_exchanges(), 0);

            server_task.await.expect("server task joined");
        });
    }

    #[test]
    fn local_bind_failure_maps_to_connect_without_side_effects() {
        let error = bind_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "bind denied",
        ));
        assert_eq!(error, UpstreamError::Connect);
        assert_eq!(error.side_effect(), SideEffectState::NotSent);
    }

    /// The upstream-visible ID of a received query.
    fn wire_id(wire: &[u8]) -> u16 {
        u16::from_be_bytes([wire[0], wire[1]])
    }

    /// `reply` carrying `id`.
    fn with_id(mut reply: Vec<u8>, id: u16) -> Vec<u8> {
        reply[..2].copy_from_slice(&id.to_be_bytes());
        reply
    }

    /// A query whose QTYPE tags the exchange, so concurrent answers can be
    /// told apart after the upstream ID is rewritten.
    fn tagged_query(id: u16, tag: u8) -> Vec<u8> {
        let mut wire = query_wire(id);
        let qtype = wire.len() - 3;
        wire[qtype] = tag;
        wire
    }

    /// A valid answer to `query` (question copied) whose A record ends in
    /// `marker`.
    fn answer_to(query: &[u8], marker: u8) -> Vec<u8> {
        let mut wire = query.to_vec();
        wire[2] = 0x81;
        wire[3] = 0x80;
        wire[6..8].copy_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&[0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01]);
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&[0x00, 0x04, 192, 0, 2, marker]);
        wire
    }

    /// An ID different from every one in `taken`.
    fn unissued_id(taken: &[u16]) -> u16 {
        (0..=u16::MAX)
            .map(|offset| taken[0].wrapping_add(offset).wrapping_add(1))
            .find(|id| !taken.contains(id))
            .expect("a free id")
    }

    /// One upstream whose pool keeps a single socket, so every exchange
    /// shares it.
    fn single_socket_upstream(address: SocketAddr) -> Arc<Upstream> {
        let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
        upstream.udp_pool.configure(1, super::SOCKET_LIFETIME);
        upstream
    }

    fn short_context(millis: u64) -> ExchangeContext {
        ExchangeContext::new(
            Instant::now() + Duration::from_millis(millis),
            TransportCancellation::new(),
        )
    }

    fn spawn_with_context(
        upstream: &Arc<Upstream>,
        query: Vec<u8>,
        context: ExchangeContext,
    ) -> tokio::task::JoinHandle<Result<crate::ExchangeResponse, UpstreamError>> {
        let upstream = Arc::clone(upstream);
        tokio::spawn(async move {
            let request = ExchangeRequest::new(&query).expect("valid query");
            upstream.exchange(request, context).await
        })
    }

    /// Receives `count` queries on a blocking thread and returns them with
    /// their source addresses.
    fn receive_queries(
        socket: Arc<UdpSocket>,
        count: usize,
    ) -> JoinHandle<Vec<(Vec<u8>, SocketAddr)>> {
        spawn_blocking(move || {
            let mut buffer = vec![0u8; LEGAL_UDP_PAYLOAD];
            (0..count)
                .map(|_| {
                    let (read, peer) = socket.recv_from(&mut buffer).expect("receive query");
                    (buffer[..read].to_vec(), peer)
                })
                .collect()
        })
    }

    #[test]
    fn upstream_sees_a_fresh_id_and_the_caller_gets_its_own_back() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let client_id = 0x4d4d;
            let query = query_wire(client_id);
            let mut upstream_ids = Vec::new();
            for marker in 0..8 {
                let received = receive_queries(Arc::clone(&server), 1);
                let task = spawn_exchange(&upstream, query.clone());
                let (wire, peer) = received.await.expect("server joined").remove(0);
                // Everything but the ID reaches the upstream unchanged.
                assert_eq!(&wire[2..], &query[2..]);
                upstream_ids.push(wire_id(&wire));
                server
                    .send_to(&response_wire(wire_id(&wire), marker), peer)
                    .expect("send reply");
                let response = timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("exchange succeeds");
                assert_eq!(response.request_id(), client_id);
                assert_eq!(response.response_id(), client_id);
                assert_eq!(response.wire(), response_wire(client_id, marker).as_slice());
            }
            assert!(
                upstream_ids.iter().any(|id| *id != client_id),
                "the upstream must not simply see the client's ID"
            );
        });
    }

    #[test]
    fn concurrent_exchanges_on_one_socket_each_get_their_own_answer() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let count = 40u8;
            let received = receive_queries(Arc::clone(&server), usize::from(count));
            let tasks: Vec<_> = (1..=count)
                .map(|tag| spawn_exchange(&upstream, tagged_query(0x7000 + u16::from(tag), tag)))
                .collect();
            let queries = received.await.expect("server joined");
            let peer = queries[0].1;
            assert!(queries.iter().all(|(_, from)| *from == peer), "one socket");
            let ids: Vec<u16> = queries.iter().map(|(wire, _)| wire_id(wire)).collect();
            // A stray never-issued ID, then every answer in reverse order,
            // each followed by a duplicate that must be dropped as late.
            server
                .send_to(&response_wire(unissued_id(&ids), 0), peer)
                .expect("send stray");
            for (wire, _) in queries.iter().rev() {
                let tag = wire[wire.len() - 3];
                server
                    .send_to(&answer_to(wire, tag), peer)
                    .expect("send answer");
                server
                    .send_to(&answer_to(wire, 0xff), peer)
                    .expect("send duplicate");
            }
            for (tag, task) in (1..=count).zip(tasks) {
                let response = timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("exchange succeeds");
                let wire = response.wire();
                assert_eq!(wire_id(wire), 0x7000 + u16::from(tag));
                assert_eq!(wire[wire.len() - 3 - 16], tag, "own question");
                assert_eq!(wire[wire.len() - 1], tag, "own answer");
            }
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });
    }

    #[test]
    fn unknown_id_is_recorded_on_every_waiting_exchange_of_the_socket() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let received = receive_queries(Arc::clone(&server), 2);
            let first = spawn_with_context(&upstream, query_wire(0x0101), short_context(400));
            let second = spawn_with_context(&upstream, query_wire(0x0202), short_context(400));
            let queries = received.await.expect("server joined");
            let ids: Vec<u16> = queries.iter().map(|(wire, _)| wire_id(wire)).collect();
            server
                .send_to(&response_wire(unissued_id(&ids), 1), queries[0].1)
                .expect("send unknown id");
            for task in [first, second] {
                let error = timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .err()
                    .expect("deadline");
                assert_eq!(
                    error.terminal_cause(),
                    Some(TerminalError::DeadlineExceeded(SideEffectState::Sent))
                );
                let ignored = error.ignored_datagrams();
                assert!(ignored.response_id_mismatch());
                assert!(!ignored.unexpected_peer());
            }
        });
    }

    #[test]
    fn wrong_peer_with_a_live_id_marks_only_that_exchange() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let (spoof, _) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let received = receive_queries(Arc::clone(&server), 2);
            let first = spawn_with_context(&upstream, query_wire(0x0303), short_context(400));
            let second = spawn_with_context(&upstream, query_wire(0x0404), short_context(400));
            let queries = received.await.expect("server joined");
            // Spoof the live upstream ID of one of the two exchanges from the
            // wrong peer.
            let (wire, peer) = &queries[0];
            spoof
                .send_to(&response_wire(wire_id(wire), 1), *peer)
                .expect("send spoof");
            let mut marked = 0;
            for task in [first, second] {
                let error = timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .err()
                    .expect("a spoof is never accepted");
                assert_eq!(
                    error.terminal_cause(),
                    Some(TerminalError::DeadlineExceeded(SideEffectState::Sent))
                );
                let ignored = error.ignored_datagrams();
                assert!(!ignored.response_id_mismatch());
                if ignored.unexpected_peer() {
                    marked += 1;
                }
            }
            assert_eq!(marked, 1, "only the exchange owning the ID is marked");
        });
    }

    #[test]
    fn late_answer_for_an_ended_exchange_is_dropped_without_diagnostics() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let cancellation = TransportCancellation::new();
            let received = receive_queries(Arc::clone(&server), 1);
            let first = spawn_with_context(
                &upstream,
                query_wire(0x0505),
                ExchangeContext::new(
                    Instant::now() + Duration::from_secs(30),
                    cancellation.clone(),
                ),
            );
            let (first_wire, peer) = received.await.expect("server joined").remove(0);
            cancellation.cancel();
            assert!(
                timeout(TEST_TIMEOUT, first)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .is_err()
            );

            let received = receive_queries(Arc::clone(&server), 1);
            let second = spawn_with_context(&upstream, query_wire(0x0606), short_context(400));
            let (second_wire, second_peer) = received.await.expect("server joined").remove(0);
            assert_eq!(second_peer, peer, "same pooled socket");
            assert_ne!(wire_id(&second_wire), wire_id(&first_wire));
            // The first exchange's answer arrives late on the shared socket.
            server
                .send_to(&response_wire(wire_id(&first_wire), 2), peer)
                .expect("send late answer");
            let error = timeout(TEST_TIMEOUT, second)
                .await
                .expect("bounded")
                .expect("joined")
                .err()
                .expect("a late answer never completes another exchange");
            assert_eq!(
                error,
                UpstreamError::DeadlineExceeded(SideEffectState::Sent),
                "a late answer is not a diagnostic for others"
            );
        });
    }

    #[test]
    fn a_socket_retires_after_its_exchange_budget() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let budget = 64usize;
            upstream.udp_pool.configure_budget(budget);
            let mut peers = Vec::new();
            for index in 0..=budget {
                let received = receive_queries(Arc::clone(&server), 1);
                let task = spawn_exchange(&upstream, query_wire(0x0707));
                let (wire, peer) = received.await.expect("server joined").remove(0);
                server
                    .send_to(&response_wire(wire_id(&wire), 3), peer)
                    .expect("send reply");
                timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .unwrap_or_else(|error| panic!("exchange {index}: {error}"));
                peers.push(peer);
            }
            let first = &peers[..budget];
            assert!(first.iter().all(|peer| *peer == first[0]));
            assert_eq!(
                upstream.udp_pool.opened(),
                2,
                "the next exchange opens a new socket"
            );
        });
    }

    #[test]
    fn single_socket_reuses_slots_and_tracks_late_ids_across_many_exchanges() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let mut first_id = None;
            let mut socket_peer = None;
            for index in 0..256u16 {
                let received = receive_queries(Arc::clone(&server), 1);
                let task = spawn_exchange(&upstream, query_wire(0x2000 + index));
                let (wire, peer) = received.await.expect("server joined").remove(0);
                let id = wire_id(&wire);
                if first_id.is_none() {
                    first_id = Some(id);
                    socket_peer = Some(peer);
                } else {
                    assert_eq!(
                        socket_peer,
                        Some(peer),
                        "all 256 exchanges reuse one socket"
                    );
                }
                server
                    .send_to(
                        &response_wire(id, u8::try_from(index & 0xff).expect("byte")),
                        peer,
                    )
                    .expect("send reply");
                timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("exchange succeeds");
            }
            assert_eq!(upstream.udp_pool.opened(), 1);
            assert_eq!(upstream.udp_pool.live_leases(), 0);
            // Send a late datagram carrying the very first exchange's ID while
            // a new exchange is waiting: the 65,536-bit bitmap must recognize
            // it as late and NOT record response_id_mismatch on the waiter.
            let received = receive_queries(Arc::clone(&server), 1);
            let waiter = spawn_with_context(&upstream, query_wire(0x2999), short_context(200));
            let (_, peer) = received.await.expect("server joined").remove(0);
            server
                .send_to(&response_wire(first_id.expect("first id"), 9), peer)
                .expect("send very late reply");
            let error = timeout(TEST_TIMEOUT, waiter)
                .await
                .expect("bounded")
                .expect("joined")
                .err()
                .expect("deadline");
            assert_eq!(
                error,
                UpstreamError::DeadlineExceeded(SideEffectState::Sent),
                "late ID from 256 exchanges ago must not pollute waiter diagnostics"
            );
        });
    }

    #[test]
    fn an_idle_socket_closes_after_its_lifetime() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            upstream.udp_pool.configure(1, Duration::from_millis(100));
            let server = Arc::new(server);
            let received = receive_queries(Arc::clone(&server), 1);
            let task = spawn_exchange(&upstream, query_wire(0x0808));
            let (wire, peer) = received.await.expect("server joined").remove(0);
            server
                .send_to(&response_wire(wire_id(&wire), 4), peer)
                .expect("send reply");
            timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("exchange succeeds");
            assert_eq!(upstream.udp_pool.open_sockets(), 1);
            let sockets = upstream.udp_pool.weak_sockets();
            // Retired by age with no exchange left, the receive task ends and
            // the socket closes at once, without waiting for another lease.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(upstream.udp_pool.open_sockets(), 0);
            assert!(
                sockets.iter().all(|socket| socket.upgrade().is_none()),
                "a retired, drained socket is released"
            );
        });
    }

    #[test]
    fn a_retired_socket_still_finishes_its_exchange() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            upstream.udp_pool.configure(1, Duration::from_millis(50));
            let received = receive_queries(Arc::clone(&server), 1);
            let first = spawn_exchange(&upstream, query_wire(0x0909));
            let (first_wire, first_peer) = received.await.expect("server joined").remove(0);
            tokio::time::sleep(Duration::from_millis(150)).await;
            // The aged socket takes no new exchange.
            let received = receive_queries(Arc::clone(&server), 1);
            let second = spawn_exchange(&upstream, query_wire(0x0a0a));
            let (second_wire, second_peer) = received.await.expect("server joined").remove(0);
            assert_ne!(first_peer, second_peer);
            server
                .send_to(&response_wire(wire_id(&first_wire), 5), first_peer)
                .expect("send first reply");
            server
                .send_to(&response_wire(wire_id(&second_wire), 6), second_peer)
                .expect("send second reply");
            for (task, marker) in [(first, 5), (second, 6)] {
                let response = timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("exchange succeeds");
                assert_eq!(response.wire()[response.wire().len() - 1], marker);
            }
            assert_eq!(upstream.udp_pool.opened(), 2);
        });
    }

    #[test]
    fn close_waits_for_receive_tasks_and_releases_every_socket() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            for marker in 0..6 {
                let received = receive_queries(Arc::clone(&server), 1);
                let task = spawn_exchange(&upstream, query_wire(0x0b0b));
                let (wire, peer) = received.await.expect("server joined").remove(0);
                server
                    .send_to(&response_wire(wire_id(&wire), marker), peer)
                    .expect("send reply");
                timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("exchange succeeds");
            }
            let sockets = upstream.udp_pool.weak_sockets();
            assert!(!sockets.is_empty());
            assert_eq!(upstream.close().await, CloseResult::Closed);
            assert_eq!(upstream.udp_pool.open_sockets(), 0);
            assert!(
                sockets.iter().all(|socket| socket.upgrade().is_none()),
                "close releases every socket"
            );
        });
    }

    #[test]
    fn concurrent_close_calls_all_wait_for_the_sockets() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            for marker in 0..4 {
                let received = receive_queries(Arc::clone(&server), 1);
                let task = spawn_exchange(&upstream, query_wire(0x1010));
                let (wire, peer) = received.await.expect("server joined").remove(0);
                server
                    .send_to(&response_wire(wire_id(&wire), marker), peer)
                    .expect("send reply");
                timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("exchange succeeds");
            }
            let sockets = upstream.udp_pool.weak_sockets();
            assert!(!sockets.is_empty());
            let released = || sockets.iter().all(|socket| socket.upgrade().is_none());
            // Whichever call returns, every socket must already be closed.
            let (first, second) =
                tokio::join!(async { (upstream.close().await, released()) }, async {
                    (upstream.close().await, released())
                },);
            assert!(
                first.1 && second.1,
                "no close returns before the sockets close"
            );
            assert!(matches!(
                (first.0, second.0),
                (CloseResult::Closed, _) | (_, CloseResult::Closed)
            ));
        });
    }

    #[test]
    fn dropping_an_upstream_aborts_its_receive_tasks() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let received = receive_queries(Arc::clone(&server), 1);
            let task = spawn_exchange(&upstream, query_wire(0x0c0c));
            let (wire, peer) = received.await.expect("server joined").remove(0);
            server
                .send_to(&response_wire(wire_id(&wire), 7), peer)
                .expect("send reply");
            timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("exchange succeeds");
            let sockets = upstream.udp_pool.weak_sockets();
            drop(upstream);
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(
                sockets.iter().all(|socket| socket.upgrade().is_none()),
                "drop releases every socket"
            );
        });
    }

    #[test]
    fn an_aborted_exchange_releases_its_lease() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            let received = receive_queries(Arc::clone(&server), 1);
            let task = spawn_exchange(&upstream, query_wire(0x0d0d));
            let (wire, peer) = received.await.expect("server joined").remove(0);
            assert_eq!(upstream.udp_pool.live_leases(), 1);
            task.abort();
            match task.await {
                Err(error) => assert!(error.is_cancelled()),
                Ok(_) => panic!("the exchange was aborted"),
            }
            assert_eq!(upstream.udp_pool.live_leases(), 0);
            assert_eq!(upstream.in_flight_exchanges(), 0);
            // Its answer arriving now is late and harmless.
            server
                .send_to(&response_wire(wire_id(&wire), 8), peer)
                .expect("send late answer");
            tokio::task::yield_now().await;
        });
    }

    #[test]
    fn unreachable_upstream_waits_for_the_deadline() {
        block_on(async {
            // A bound-then-closed loopback port answers with ICMP port
            // unreachable, which an unconnected socket never reports.
            let address = {
                let (socket, address) = bind_ipv4();
                drop(socket);
                address
            };
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let task = spawn_with_context(&upstream, query_wire(0x0e0e), short_context(200));
            let error = timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .err()
                .expect("deadline");
            assert_eq!(
                error,
                UpstreamError::DeadlineExceeded(SideEffectState::Sent)
            );
        });
    }

    #[test]
    fn truncated_response_is_returned_with_the_caller_id() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            let received = receive_queries(Arc::clone(&server), 1);
            let task = spawn_exchange(&upstream, query_wire(0x0f0f));
            let (wire, peer) = received.await.expect("server joined").remove(0);
            server
                .send_to(&truncated_response_wire(wire_id(&wire)), peer)
                .expect("send tc");
            let response = timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("TC observation");
            assert!(response.truncated());
            assert_eq!(response.wire(), with_id(truncated_response_wire(0), 0x0f0f));
            assert_eq!(response.request_id(), 0x0f0f);
            assert_eq!(response.response_id(), 0x0f0f);
        });
    }

    #[test]
    fn initial_retransmit_delay_adapts_and_clamps() {
        assert_eq!(
            super::initial_retransmit_delay(0),
            super::RETRANSMIT_DEFAULT_DELAY
        );
        assert_eq!(
            super::initial_retransmit_delay(1_000),
            super::RETRANSMIT_MIN_DELAY
        );
        assert_eq!(
            super::initial_retransmit_delay(15_000),
            super::RETRANSMIT_MIN_DELAY
        );
        assert_eq!(
            super::initial_retransmit_delay(50_000),
            Duration::from_millis(200)
        );
        assert_eq!(
            super::initial_retransmit_delay(150_000),
            Duration::from_millis(500)
        );
        assert_eq!(
            super::initial_retransmit_delay(300_000),
            super::RETRANSMIT_MAX_INITIAL_DELAY
        );
    }

    #[test]
    fn dropped_first_datagram_recovers_on_same_lease_and_wire_id() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            upstream
                .udp_pool
                .configure_retransmit(Duration::from_millis(25), 3);

            let received = receive_queries(Arc::clone(&server), 2);
            let task = spawn_exchange(&upstream, query_wire(0x4141));
            let attempts = timeout(TEST_TIMEOUT, received)
                .await
                .expect("two attempts arrive")
                .expect("server joined");
            assert_eq!(attempts.len(), 2);
            assert_eq!(
                attempts[0].1, attempts[1].1,
                "retransmission stays on the same leased socket"
            );
            assert_eq!(
                attempts[0].0, attempts[1].0,
                "retransmission preserves the exact upstream wire ID and payload"
            );
            let (wire, peer) = &attempts[1];
            server
                .send_to(&response_wire(wire_id(wire), 42), *peer)
                .expect("send reply to retry");

            let response = timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("exchange recovers via retransmission");
            assert_eq!(response.request_id(), 0x4141);
            assert_eq!(response.response_id(), 0x4141);
            assert_eq!(response.wire(), response_wire(0x4141, 42).as_slice());
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });
    }

    #[test]
    fn multiple_drops_recover_with_backoff_and_ignore_late_duplicate() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            upstream
                .udp_pool
                .configure_retransmit(Duration::from_millis(25), 3);

            let server_task = spawn_blocking({
                let server = Arc::clone(&server);
                move || {
                    let mut buffer = vec![0u8; LEGAL_UDP_PAYLOAD];
                    let mut stamps = Vec::with_capacity(3);
                    let mut last_wire = Vec::new();
                    let mut last_peer = None;
                    for _ in 0..3 {
                        let (read, peer) = server.recv_from(&mut buffer).expect("receive attempt");
                        stamps.push(Instant::now());
                        last_wire = buffer[..read].to_vec();
                        last_peer = Some(peer);
                    }
                    let peer = last_peer.expect("peer present");
                    let upstream_id = wire_id(&last_wire);
                    server
                        .send_to(&response_wire(upstream_id, 77), peer)
                        .expect("send winning reply");
                    // Late duplicate from an earlier attempt must be ignored.
                    server
                        .send_to(&response_wire(upstream_id, 99), peer)
                        .expect("send late duplicate");
                    stamps
                }
            });

            let task = spawn_exchange(&upstream, query_wire(0x4242));
            let stamps = timeout(TEST_TIMEOUT, server_task)
                .await
                .expect("three attempts arrive")
                .expect("server joined");
            let gap1 = stamps[1].saturating_duration_since(stamps[0]);
            let gap2 = stamps[2].saturating_duration_since(stamps[1]);
            assert!(
                gap1 >= Duration::from_millis(15),
                "first retry waits initial delay (got {gap1:?})"
            );
            assert!(
                gap2 >= Duration::from_millis(35),
                "second retry backs off exponentially (got {gap2:?})"
            );

            let response = timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("exchange recovers on third send");
            assert_eq!(response.response_id(), 0x4242);
            assert_eq!(response.wire(), response_wire(0x4242, 77).as_slice());
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });
    }

    #[test]
    fn karn_algorithm_skips_retransmitted_rtt_and_adapts_on_sustained_shift() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            upstream
                .udp_pool
                .configure_retransmit(Duration::from_millis(25), 3);

            assert_eq!(upstream.udp_pool.ewma_rtt_us(), 0);
            // Warm up with a healthy first-attempt reply.
            let received = receive_queries(Arc::clone(&server), 1);
            let task = spawn_exchange(&upstream, query_wire(0x4301));
            let (wire, peer) = received.await.expect("server joined").remove(0);
            server
                .send_to(&response_wire(wire_id(&wire), 1), peer)
                .expect("send fast reply");
            timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("fast reply succeeds");
            let ewma_after_fast = upstream.udp_pool.ewma_rtt_us();
            assert!(ewma_after_fast > 0, "healthy reply initializes EWMA RTT");

            // One isolated packet loss (retransmits == 1) must NOT inflate EWMA.
            let received = receive_queries(Arc::clone(&server), 2);
            let task = spawn_exchange(&upstream, query_wire(0x4302));
            let attempts = timeout(TEST_TIMEOUT, received)
                .await
                .expect("retry arrives")
                .expect("server joined");
            let (wire, peer) = &attempts[1];
            server
                .send_to(&response_wire(wire_id(wire), 2), *peer)
                .expect("send reply after single drop");
            timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .expect("retry succeeds");
            assert_eq!(
                upstream.udp_pool.ewma_rtt_us(),
                ewma_after_fast,
                "Karn's algorithm ignores isolated retransmitted RTT"
            );

            // Sustained retransmitted replies reaching the streak threshold
            // bump EWMA upward so a real RTT shift cannot stay stuck.
            for index in 1..super::RETRANSMIT_STREAK_BUMP {
                let received = receive_queries(Arc::clone(&server), 2);
                let task = spawn_exchange(
                    &upstream,
                    query_wire(0x4310 + u16::try_from(index).expect("small index")),
                );
                let attempts = timeout(TEST_TIMEOUT, received)
                    .await
                    .expect("retry arrives")
                    .expect("server joined");
                let (wire, peer) = &attempts[1];
                server
                    .send_to(&response_wire(wire_id(wire), 3), *peer)
                    .expect("send reply after drop");
                timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .expect("retry succeeds");
            }
            assert!(
                upstream.udp_pool.ewma_rtt_us() > ewma_after_fast,
                "sustained retransmissions nudge EWMA upward"
            );
        });
    }

    #[test]
    fn packet_loss_burst_recovers_with_zero_failures_and_zero_leaks() {
        struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }

        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            server
                .set_read_timeout(Some(Duration::from_millis(50)))
                .expect("set read timeout");
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _stop_guard = StopOnDrop(Arc::clone(&stop));
            let server_task = spawn_blocking({
                let server = Arc::clone(&server);
                let stop = Arc::clone(&stop);
                move || {
                    let mut buffer = vec![0u8; LEGAL_UDP_PAYLOAD];
                    let mut attempts_by_tag = [0usize; 256];
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        match server.recv_from(&mut buffer) {
                            Ok((read, peer)) => {
                                let query = &buffer[..read];
                                let tag = query[query.len() - 3];
                                let seen = &mut attempts_by_tag[usize::from(tag)];
                                *seen += 1;
                                // Deterministically drop 1 attempt for ~1/3 of
                                // queries and 2 attempts for ~1/7 of queries.
                                let drops_needed = if tag.is_multiple_of(7) {
                                    2
                                } else if tag.is_multiple_of(3) {
                                    1
                                } else {
                                    0
                                };
                                if *seen <= drops_needed {
                                    continue;
                                }
                                server
                                    .send_to(&answer_to(query, tag), peer)
                                    .expect("send answer");
                            }
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(err) => panic!("mock server recv failed: {err}"),
                        }
                    }
                }
            });

            let upstream = Arc::new(Upstream::new(udp_endpoint(address)));
            upstream
                .udp_pool
                .configure_retransmit(Duration::from_millis(20), 3);

            let count = 80u8;
            let tasks: Vec<_> = (1..=count)
                .map(|tag| spawn_exchange(&upstream, tagged_query(0x6000 + u16::from(tag), tag)))
                .collect();
            for (tag, task) in (1..=count).zip(tasks) {
                let response = timeout(TEST_TIMEOUT, task)
                    .await
                    .expect("bounded")
                    .expect("joined")
                    .unwrap_or_else(|error| panic!("query {tag} failed under loss: {error}"));
                let wire = response.wire();
                assert_eq!(wire_id(wire), 0x6000 + u16::from(tag));
                assert_eq!(wire[wire.len() - 1], tag);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            server_task.await.expect("server joined");
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });
    }

    #[test]
    fn cancellation_during_retransmit_wait_preserves_sent_and_diagnostics() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            let upstream = single_socket_upstream(address);
            upstream
                .udp_pool
                .configure_retransmit(Duration::from_millis(25), 3);

            let cancellation = TransportCancellation::new();
            let context = ExchangeContext::new(
                Instant::now() + Duration::from_secs(30),
                cancellation.clone(),
            );
            let received = receive_queries(Arc::clone(&server), 2);
            let task = spawn_with_context(&upstream, query_wire(0x4545), context);
            let attempts = timeout(TEST_TIMEOUT, received)
                .await
                .expect("initial and retry arrive")
                .expect("server joined");
            let stray_id = unissued_id(&[wire_id(&attempts[0].0)]);
            server
                .send_to(&response_wire(stray_id, 1), attempts[0].1)
                .expect("send stray id");
            // Give the receive task a turn to record the mismatch before cancel.
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancellation.cancel();

            let error = timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .err()
                .expect("cancelled");
            assert_eq!(
                error.terminal_cause(),
                Some(TerminalError::Cancelled(SideEffectState::Sent))
            );
            assert!(error.ignored_datagrams().response_id_mismatch());
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });
    }

    #[test]
    fn deadline_bounds_retransmissions_without_overshooting() {
        block_on(async {
            let (server, address) = bind_ipv4();
            let server = Arc::new(server);
            server
                .set_read_timeout(Some(Duration::from_millis(200)))
                .expect("set read timeout");
            let upstream = single_socket_upstream(address);
            upstream
                .udp_pool
                .configure_retransmit(Duration::from_millis(25), 3);

            let counter_task = spawn_blocking({
                let server = Arc::clone(&server);
                move || {
                    let mut buffer = vec![0u8; LEGAL_UDP_PAYLOAD];
                    let mut count = 0usize;
                    while server.recv_from(&mut buffer).is_ok() {
                        count += 1;
                    }
                    count
                }
            });

            let started = Instant::now();
            let task = spawn_with_context(&upstream, query_wire(0x4646), short_context(90));
            let error = timeout(TEST_TIMEOUT, task)
                .await
                .expect("bounded")
                .expect("joined")
                .err()
                .expect("deadline exceeded");
            let elapsed = started.elapsed();
            assert_eq!(
                error,
                UpstreamError::DeadlineExceeded(SideEffectState::Sent)
            );
            assert!(
                elapsed < Duration::from_millis(300),
                "deadline did not overshoot (elapsed {elapsed:?})"
            );
            let received_count = timeout(TEST_TIMEOUT, counter_task)
                .await
                .expect("counter bounded")
                .expect("counter joined");
            assert!(
                (2..=4).contains(&received_count),
                "expected initial + bounded retries before deadline, got {received_count}"
            );
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });
    }

    #[test]
    fn multi_runtime_shards_isolate_sockets_and_close_cleanly() {
        let (server, address) = bind_ipv4();
        let server = Arc::new(server);
        server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set read timeout");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let responder = {
            let server = Arc::clone(&server);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut buffer = vec![0u8; LEGAL_UDP_PAYLOAD];
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok((len, peer)) = server.recv_from(&mut buffer)
                        && len >= 2
                    {
                        let _ = server.send_to(&response_wire(wire_id(&buffer[..len]), 7), peer);
                    }
                }
            })
        };

        let upstream = Arc::new(single_socket_upstream(address));
        let (tx_ready, rx_ready) = std::sync::mpsc::channel();
        let (tx_done, rx_done) = std::sync::mpsc::channel();
        let worker_upstream = Arc::clone(&upstream);
        let worker = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("sibling runtime");
            rt.block_on(async move {
                let query = query_wire(0x5501);
                let resp = worker_upstream
                    .exchange(
                        crate::ExchangeRequest::new(&query).unwrap(),
                        short_context(2_000),
                    )
                    .await
                    .expect("sibling exchange succeeds");
                assert_eq!(resp.response_id(), 0x5501);
                tx_ready.send(()).unwrap();
                // Keep sibling runtime alive while main thread runs close()
                // (mirrors BoundHost 3-phase graceful shutdown).
                while rx_done.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
        });

        block_on(async {
            let query = query_wire(0x5502);
            let resp = upstream
                .exchange(
                    crate::ExchangeRequest::new(&query).unwrap(),
                    short_context(2_000),
                )
                .await
                .expect("main exchange succeeds");
            assert_eq!(resp.response_id(), 0x5502);
            rx_ready.recv_timeout(TEST_TIMEOUT).expect("sibling ready");
            // Each current_thread runtime opened its own isolated shard socket
            // (1 socket on main + 1 socket on sibling = 2 total).
            assert_eq!(upstream.udp_pool.opened(), 2);
            assert_eq!(upstream.udp_pool.open_sockets(), 2);

            timeout(TEST_TIMEOUT, upstream.close())
                .await
                .expect("close completes across both runtime shards");
            assert_eq!(upstream.udp_pool.open_sockets(), 0);
            assert_eq!(upstream.udp_pool.live_leases(), 0);
        });

        let _ = tx_done.send(());
        worker.join().expect("sibling worker joined");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        responder.join().expect("responder joined");
    }
}
