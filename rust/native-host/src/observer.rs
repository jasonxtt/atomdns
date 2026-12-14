use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::ops::Index;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use atomdns_sequence_core::{ExecutableId, SharedStr};
use atomdns_upstream_core::TransportCancellation;

mod retention;
#[cfg(test)]
pub(crate) use retention::AuditRetention;
#[cfg(not(test))]
use retention::AuditRetention;
#[allow(unused_imports)]
pub(crate) use retention::{
    AuditResponse, CompactPayload, CompactResponse, DecodeErrorCode, FLAG_AA, FLAG_RA, FLAG_TC,
    RetainedAuditRecord, RetainedResponse, encode_flags_and_status, for_each_packed_record,
    format_packed_answer_data_into, push_packed_record,
};

/// One final-wire Answer record retained for diagnostics.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AuditAnswer {
    pub rrtype: u16,
    pub ttl: u32,
    pub data: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum AnswerDetailsStatus {
    Complete,
    RawRdata,
    DecodeError,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct ResponseFlags {
    pub aa: bool,
    pub tc: bool,
    pub ra: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ResponseDetails {
    pub rcode: u16,
    pub flags: ResponseFlags,
    pub answers: Vec<AuditAnswer>,
    pub answer_details_status: AnswerDetailsStatus,
    pub answer_decode_error: Option<String>,
}

impl ResponseDetails {
    pub fn no_response() -> Self {
        Self {
            rcode: 0,
            flags: ResponseFlags::default(),
            answers: Vec::new(),
            answer_details_status: AnswerDetailsStatus::Complete,
            answer_decode_error: None,
        }
    }
}

const DURATION_BUCKET_UPPER_BOUNDS_MICROS: [u64; 15] = [
    50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000,
    1_000_000, 2_500_000,
];
const DURATION_HISTOGRAM_BUCKET_COUNT: usize = DURATION_BUCKET_UPPER_BOUNDS_MICROS.len() + 1;
const INITIAL_AUDIT_RECORD_CAPACITY: usize = 1_024;
/// Rows kept in the slowest-queries list (`/api/v2/audit/rank/slowest`).
const SLOWEST_RECORDS: usize = 300;
const MAX_NATIVE_REQUEST_ID: u64 = u64::MAX;
const TRACE_ID_BATCH_SIZE: u64 = 256;
const METRIC_SHARD_COUNT: usize = 16;
const RCODE_INLINE_SLOTS: usize = 16;
const UPSTREAM_BATCH_FLUSH_THRESHOLD: usize = 64;
const MAX_PENDING_AUDIT_PER_SHARD: usize = 16_384;
const MAX_RETAINED_SCRATCH_CAP: usize = 1_024;
const AUDIT_WAKE_BATCH: usize = 256;
const AUDIT_COALESCE_WAIT: Duration = Duration::from_millis(2);
const WORKER_RUNNING: u8 = 0;
const WORKER_TIMED_WAIT: u8 = 1;
const WORKER_DEEP_SLEEP: u8 = 2;
const INLINE_QNAME_WIRE_CAP: usize = 64;

static NEXT_ALLOCATOR_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SHARD_ID: AtomicUsize = AtomicUsize::new(0);

fn current_shard_index() -> usize {
    thread_local! {
        static SHARD_INDEX: usize =
            NEXT_SHARD_ID.fetch_add(1, Ordering::Relaxed) & (METRIC_SHARD_COUNT - 1);
    }
    SHARD_INDEX.with(|&index| index)
}

struct NativeRequestIdAllocator {
    id: u64,
    nonce_u128: u128,
    next: AtomicU64,
}

impl NativeRequestIdAllocator {
    fn from_nonce(nonce: [u8; 16]) -> Self {
        Self {
            id: NEXT_ALLOCATOR_ID.fetch_add(1, Ordering::Relaxed),
            nonce_u128: u128::from_be_bytes(nonce),
            next: AtomicU64::new(1),
        }
    }

    fn random() -> Result<Self, AdmissionError> {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| AdmissionError::RequestIdExhausted)?;
        Ok(Self::from_nonce(nonce))
    }

    #[cfg(test)]
    fn allocate(&self) -> Result<TraceId, AdmissionError> {
        let counter = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                if current == 0 {
                    None
                } else if current == MAX_NATIVE_REQUEST_ID {
                    Some(0)
                } else {
                    Some(current + 1)
                }
            })
            .map_err(|_| AdmissionError::RequestIdExhausted)?;
        Ok(TraceId::Native {
            nonce: self.nonce_u128,
            counter,
        })
    }

    /// Reserves blocks of `TRACE_ID_BATCH_SIZE` counters per thread so audited
    /// queries do not bounce a single global atomic across cores.
    fn allocate_fast(&self) -> Result<TraceId, AdmissionError> {
        thread_local! {
            static BATCH: Cell<(u64, u64, u64)> = const { Cell::new((0, 0, 0)) };
        }
        let counter = BATCH.with(|cell| {
            let (id, next, end) = cell.get();
            if id == self.id && next <= end {
                let allocated = next;
                if next == end {
                    cell.set((0, 0, 0));
                } else {
                    cell.set((id, next + 1, end));
                }
                return Ok(allocated);
            }
            let (start, batch_end) = self.reserve_batch()?;
            if start < batch_end {
                cell.set((self.id, start + 1, batch_end));
            } else {
                cell.set((0, 0, 0));
            }
            Ok(start)
        })?;
        Ok(TraceId::Native {
            nonce: self.nonce_u128,
            counter,
        })
    }

    fn reserve_batch(&self) -> Result<(u64, u64), AdmissionError> {
        let mut range = (0_u64, 0_u64);
        self.next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                if current == 0 {
                    return None;
                }
                let remaining = MAX_NATIVE_REQUEST_ID - current;
                if remaining < TRACE_ID_BATCH_SIZE {
                    range = (current, MAX_NATIVE_REQUEST_ID);
                    Some(0)
                } else {
                    range = (current, current + TRACE_ID_BATCH_SIZE - 1);
                    Some(current + TRACE_ID_BATCH_SIZE)
                }
            })
            .map_err(|_| AdmissionError::RequestIdExhausted)?;
        Ok(range)
    }
}

/// Native admission identifier, independent of the DNS transaction ID.
///
/// Its text form is `n-<nonce>-<counter>` (32 and 16 lowercase hex digits).
/// Admission keeps the two numbers and spells the text only where it is shown
/// (API rows, diagnostic capture): formatting it on every query was a measurable
/// share of the cache-hit path (docs/rust/validation-records/11-24-profile-query-cpu.md).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum TraceId {
    /// `n-<nonce>-<counter>`.
    Native { nonce: u128, counter: u64 },
    /// Any other spelling, kept verbatim.
    Text(String),
}

impl TraceId {
    /// Reads the text form; a native spelling becomes [`TraceId::Native`], so
    /// equal texts give equal ids.
    #[must_use]
    pub fn parse(value: String) -> Self {
        let parsed = value.strip_prefix("n-").and_then(|text| {
            let (nonce, counter) = text.split_once('-')?;
            if nonce.len() != 32
                || counter.len() != 16
                || !nonce
                    .bytes()
                    .chain(counter.bytes())
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return None;
            }
            Some((
                u128::from_str_radix(nonce, 16).ok()?,
                u64::from_str_radix(counter, 16).ok()?,
            ))
        });
        match parsed {
            Some((nonce, counter)) => Self::Native { nonce, counter },
            None => Self::Text(value),
        }
    }
}

impl Default for TraceId {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl From<String> for TraceId {
    fn from(value: String) -> Self {
        Self::parse(value)
    }
}

impl From<&str> for TraceId {
    fn from(value: &str) -> Self {
        Self::parse(value.to_owned())
    }
}

impl std::fmt::Display for TraceId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native { nonce, counter } => write!(formatter, "n-{nonce:032x}-{counter:016x}"),
            Self::Text(value) => formatter.write_str(value),
        }
    }
}

/// The order of the text forms: fixed-width lowercase hex sorts like the numbers.
impl Ord for TraceId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (
                Self::Native { nonce, counter },
                Self::Native {
                    nonce: other_nonce,
                    counter: other_counter,
                },
            ) => (nonce, counter).cmp(&(other_nonce, other_counter)),
            // Equal texts of different variants (a hand-built `Text` holding a
            // native spelling) are unequal, so they get a fixed order too.
            _ => self
                .to_string()
                .cmp(&other.to_string())
                .then_with(|| matches!(self, Self::Text(_)).cmp(&matches!(other, Self::Text(_)))),
        }
    }
}

impl PartialOrd for TraceId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Wall-clock source shared by audit admission and window projections.
pub trait AuditClock: Send + Sync {
    /// Returns the current wall-clock instant.
    fn now(&self) -> SystemTime;
}

#[derive(Default)]
struct SystemAuditClock;

impl AuditClock for SystemAuditClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

pub(crate) fn default_audit_clock() -> Arc<dyn AuditClock> {
    Arc::new(SystemAuditClock)
}

/// Deterministic wall clock for native audit API tests.
#[derive(Clone)]
pub struct AuditTestClock {
    now: Arc<Mutex<SystemTime>>,
}

impl AuditTestClock {
    /// Creates a test clock at one fixed instant.
    #[must_use]
    pub fn new(now: SystemTime) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    /// Sets the current test instant.
    pub fn set(&self, now: SystemTime) {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = now;
    }

    /// Advances the current test instant.
    pub fn advance(&self, duration: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *now = now.checked_add(duration).expect("test clock overflow");
    }
}

impl AuditClock for AuditTestClock {
    fn now(&self) -> SystemTime {
        *self
            .now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The lifecycle result of an admitted query at the existing transport boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum QueryTerminalOutcome {
    /// The transport operation completed successfully; client delivery is not implied.
    SendSucceeded,
    /// A non-cancellation transport error prevented successful send completion.
    SendFailed,
    /// Cancellation won before successful send completion.
    Canceled,
    /// Execution ended without a DNS response and without cancellation.
    NoResponse,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdmissionError {
    RequestIdExhausted,
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestIdExhausted => formatter.write_str("native request ID counter exhausted"),
        }
    }
}

impl std::error::Error for AdmissionError {}

/// The listener transport that admitted a query.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum QueryTransport {
    /// A UDP datagram listener.
    Udp,
    /// A TCP stream listener.
    Tcp,
}

/// Cache disposition for one admitted query.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CacheStatus {
    /// Execution ended before cache disposition was established.
    Undetermined,
    /// The graph does not contain a cache dispatch.
    NotApplicable,
    /// The cache supplied the final response.
    Hit,
    /// The cache was consulted and execution continued to a forward.
    Miss,
}

/// Origin of a formed DNS response.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ResponseSource {
    /// The final response was supplied by the cache.
    Cache,
    /// The native host formed the response locally.
    Local,
    /// The named configured upstream supplied the final response.
    Upstream(SharedStr),
}

/// Whether execution formed a DNS response, with its code and source when present.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ResponseState {
    /// A response was formed; this does not imply that the client received it.
    Dns { rcode: u16, source: ResponseSource },
    /// Execution ended without forming a DNS response.
    NoResponse,
}

/// Result of one upstream network attempt, in execution order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum UpstreamAttemptOutcome {
    /// The upstream supplied a DNS response.
    Response,
    /// The attempt expired at its upstream deadline.
    TimedOut,
    /// The attempt failed without a DNS response.
    Failed,
    /// The request was canceled while the attempt was still in progress.
    Canceled,
    /// The request was dropped while the attempt was still in progress.
    Interrupted,
}

/// The destination transport used by a configured upstream leg.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum UpstreamTransport {
    Udp,
    Tcp,
    Tls,
    Https,
    H3,
    Quic,
}

impl UpstreamTransport {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "udp" => Some(Self::Udp),
            "tcp" => Some(Self::Tcp),
            "tls" => Some(Self::Tls),
            "https" => Some(Self::Https),
            "h3" => Some(Self::H3),
            "quic" => Some(Self::Quic),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
            Self::Tls => "tls",
            Self::Https => "https",
            Self::H3 => "h3",
            Self::Quic => "quic",
        }
    }
}

/// The selected network leg in the optional schema-versioned diagnostics.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct UpstreamDiagnosticSelected {
    pub branch_id: Option<usize>,
    pub entry: SharedStr,
    pub peer: SocketAddr,
    pub transport: UpstreamTransport,
}

/// One started configured entry in the optional schema-versioned diagnostics.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct UpstreamDiagnosticAttempt {
    pub ordinal: usize,
    pub branch_id: Option<usize>,
    pub qtype: Option<u16>,
    pub entry: SharedStr,
    pub peer: Option<SocketAddr>,
    pub transport: Option<UpstreamTransport>,
    pub outcome: UpstreamAttemptOutcome,
}

/// One query-local branch in schema-2 diagnostics. The root branch is id 0;
/// child policy branches point to their creating branch through parent_id.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct UpstreamDiagnosticBranch {
    pub id: usize,
    pub parent_id: Option<usize>,
    pub role: SharedStr,
    pub policy: Option<SharedStr>,
    pub qtype: u16,
    pub decision: SharedStr,
}

/// Native-only schema 1 supplier diagnostics. Old supplier fields remain the
/// compatibility surface; this object is emitted only for new detailed native
/// records with actual structured instrumentation.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct UpstreamDiagnostics {
    pub schema_version: u8,
    pub branches: Vec<UpstreamDiagnosticBranch>,
    pub selected: Option<UpstreamDiagnosticSelected>,
    pub attempts: Vec<UpstreamDiagnosticAttempt>,
}

/// Copyable host-side attempt state shared by the async invocation and the
/// terminal checkpoint. It deliberately carries entry IDs and enums rather
/// than display strings so cancellation/drop paths do not need an audit-only
/// allocation.
#[derive(Clone, Default)]
pub(crate) struct UpstreamAttemptLedger {
    slots: Vec<UpstreamAttemptSlot>,
    registration_hook: Option<AttemptRegistrationHook>,
    /// Trace id of the running diagnostic capture for this query, if traced.
    capture_trace_id: Option<Rc<str>>,
}

impl std::fmt::Debug for UpstreamAttemptLedger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UpstreamAttemptLedger")
            .field("slots", &self.slots)
            .finish()
    }
}

impl PartialEq for UpstreamAttemptLedger {
    fn eq(&self, other: &Self) -> bool {
        self.slots == other.slots
    }
}

impl Eq for UpstreamAttemptLedger {}

pub(crate) type UpstreamAttemptLedgerHandle = Rc<RefCell<UpstreamAttemptLedger>>;

/// Hook invoked synchronously when a forward invocation registers an entry.
/// The returned trace slot is retained on the ledger slot so completion can
/// fill the already-ordered diagnostic placeholder rather than append by
/// completion order.
pub(crate) type AttemptRegistrationHook = Rc<RefCell<dyn FnMut(usize) -> u64>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpstreamAttemptSlot {
    pub entry_index: usize,
    pub peer: Option<SocketAddr>,
    pub transport: Option<UpstreamTransport>,
    pub outcome: Option<UpstreamAttemptOutcome>,
    pub trace_slot: Option<u64>,
    started: Instant,
    /// Set when the attempt finishes; the response latency when it succeeded.
    pub elapsed: Option<Duration>,
}

impl UpstreamAttemptLedger {
    pub(crate) fn clear(&mut self) {
        self.slots.clear();
    }

    pub(crate) fn start(&mut self, entry_index: usize) -> usize {
        let slot = self.slots.len();
        let trace_slot = self
            .registration_hook
            .as_ref()
            .map(|hook| (hook.borrow_mut())(entry_index));
        self.slots.push(UpstreamAttemptSlot {
            entry_index,
            peer: None,
            transport: None,
            outcome: None,
            trace_slot,
            started: Instant::now(),
            elapsed: None,
        });
        slot
    }

    pub(crate) fn set_registration_hook(&mut self, hook: AttemptRegistrationHook) {
        self.registration_hook = Some(hook);
    }

    pub(crate) fn set_capture_trace_id(&mut self, trace_id: Option<Rc<str>>) {
        self.capture_trace_id = trace_id;
    }

    pub(crate) fn capture_trace_id(&self) -> Option<Rc<str>> {
        self.capture_trace_id.clone()
    }

    pub(crate) fn finish(
        &mut self,
        slot: usize,
        peer: Option<SocketAddr>,
        transport: Option<UpstreamTransport>,
        outcome: UpstreamAttemptOutcome,
    ) {
        if let Some(entry) = self.slots.get_mut(slot) {
            if entry.outcome.is_some() {
                return;
            }
            entry.peer = peer;
            entry.transport = transport;
            entry.outcome = Some(outcome);
            entry.elapsed = Some(entry.started.elapsed());
        }
    }

    pub(crate) fn slots(&self) -> &[UpstreamAttemptSlot] {
        &self.slots
    }

    pub(crate) fn into_shared(self) -> UpstreamAttemptLedgerHandle {
        Rc::new(RefCell::new(self))
    }
}

/// RAII handle for one started entry. It is the live phase source for both
/// normal completion and an invocation future dropped while target I/O is
/// active; no terminal fact is reconstructed from an owner after the await.
pub(crate) struct UpstreamAttemptTracker {
    ledger: UpstreamAttemptLedgerHandle,
    slot: usize,
    peer: Option<SocketAddr>,
    transport: Option<UpstreamTransport>,
    cancellation: TransportCancellation,
    finished: bool,
}

impl UpstreamAttemptTracker {
    pub(crate) fn new(
        ledger: UpstreamAttemptLedgerHandle,
        slot: usize,
        cancellation: TransportCancellation,
    ) -> Self {
        Self {
            ledger,
            slot,
            peer: None,
            transport: None,
            cancellation,
            finished: false,
        }
    }

    /// Publishes the currently started target phase before its I/O is polled.
    pub(crate) fn phase(&mut self, peer: Option<SocketAddr>, transport: Option<UpstreamTransport>) {
        if self.finished {
            return;
        }
        self.peer = peer;
        self.transport = transport;
        if let Some(slot) = self.ledger.borrow_mut().slots.get_mut(self.slot) {
            slot.peer = peer;
            slot.transport = transport;
        }
    }

    pub(crate) fn set_transport(&mut self, transport: UpstreamTransport) {
        self.phase(self.peer, Some(transport));
    }

    pub(crate) const fn peer(&self) -> Option<SocketAddr> {
        self.peer
    }

    pub(crate) const fn transport(&self) -> Option<UpstreamTransport> {
        self.transport
    }

    pub(crate) fn finish(
        &mut self,
        peer: Option<SocketAddr>,
        transport: Option<UpstreamTransport>,
        outcome: UpstreamAttemptOutcome,
    ) {
        if self.finished {
            return;
        }
        self.phase(peer, transport);
        self.ledger
            .borrow_mut()
            .finish(self.slot, peer, transport, outcome);
        self.finished = true;
    }
}

impl Drop for UpstreamAttemptTracker {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let outcome = if self.cancellation.is_cancelled() {
            UpstreamAttemptOutcome::Canceled
        } else {
            UpstreamAttemptOutcome::Interrupted
        };
        self.ledger
            .borrow_mut()
            .finish(self.slot, self.peer, self.transport, outcome);
        self.finished = true;
    }
}

/// One actual upstream attempt made by the request execution path.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct UpstreamAttemptRecord {
    /// Configured upstream identity; never a query or client value.
    pub upstream: SharedStr,
    /// Outcome observed for this attempt.
    pub outcome: UpstreamAttemptOutcome,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum UpstreamAttemptStorage {
    #[default]
    Empty,
    One(UpstreamAttemptRecord),
    Many(Vec<UpstreamAttemptRecord>),
}

/// Keeps the common zero-or-one upstream attempt inline and allocates only
/// when execution records a second leg.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct UpstreamAttemptList {
    storage: UpstreamAttemptStorage,
    capacity_hint: usize,
    metric_attempts: Vec<UpstreamMetricAttempt>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UpstreamMetricAttempt {
    pub generation: u64,
    pub executable: ExecutableId,
    pub entry_index: usize,
    pub outcome: UpstreamAttemptOutcome,
    /// Time the attempt took; set for a response only.
    pub elapsed: Option<Duration>,
    /// The attempt's response became the final one of its upstream group.
    pub winner: bool,
}

impl UpstreamAttemptList {
    pub(crate) fn with_capacity_hint(capacity_hint: usize) -> Self {
        Self {
            storage: UpstreamAttemptStorage::Empty,
            capacity_hint,
            metric_attempts: Vec::new(),
        }
    }

    pub(crate) fn push_metric(&mut self, attempt: UpstreamMetricAttempt) {
        self.metric_attempts.push(attempt);
    }

    pub(crate) fn metric_attempts(&self) -> &[UpstreamMetricAttempt] {
        &self.metric_attempts
    }

    pub(crate) fn push(&mut self, attempt: UpstreamAttemptRecord) {
        self.storage = match std::mem::take(&mut self.storage) {
            UpstreamAttemptStorage::Empty => UpstreamAttemptStorage::One(attempt),
            UpstreamAttemptStorage::One(first) => {
                let mut attempts = Vec::with_capacity(self.capacity_hint.max(2));
                attempts.push(first);
                attempts.push(attempt);
                UpstreamAttemptStorage::Many(attempts)
            }
            UpstreamAttemptStorage::Many(mut attempts) => {
                attempts.push(attempt);
                UpstreamAttemptStorage::Many(attempts)
            }
        };
    }

    pub(crate) fn as_slice(&self) -> &[UpstreamAttemptRecord] {
        match &self.storage {
            UpstreamAttemptStorage::Empty => &[],
            UpstreamAttemptStorage::One(attempt) => std::slice::from_ref(attempt),
            UpstreamAttemptStorage::Many(attempts) => attempts,
        }
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> std::slice::Iter<'_, UpstreamAttemptRecord> {
        self.as_slice().iter()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    pub(crate) fn into_vec(self) -> Vec<UpstreamAttemptRecord> {
        match self.storage {
            UpstreamAttemptStorage::Empty => Vec::new(),
            UpstreamAttemptStorage::One(attempt) => vec![attempt],
            UpstreamAttemptStorage::Many(attempts) => attempts,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_inline(&self) -> bool {
        !matches!(self.storage, UpstreamAttemptStorage::Many(_))
    }
}

impl From<Vec<UpstreamAttemptRecord>> for UpstreamAttemptList {
    fn from(mut attempts: Vec<UpstreamAttemptRecord>) -> Self {
        match attempts.len() {
            0 => Self::default(),
            1 => Self {
                storage: UpstreamAttemptStorage::One(attempts.remove(0)),
                capacity_hint: 0,
                metric_attempts: Vec::new(),
            },
            _ => Self {
                storage: UpstreamAttemptStorage::Many(attempts),
                capacity_hint: 0,
                metric_attempts: Vec::new(),
            },
        }
    }
}

impl From<UpstreamAttemptRecord> for UpstreamAttemptList {
    fn from(attempt: UpstreamAttemptRecord) -> Self {
        Self {
            storage: UpstreamAttemptStorage::One(attempt),
            capacity_hint: 0,
            metric_attempts: Vec::new(),
        }
    }
}

impl Index<usize> for UpstreamAttemptList {
    type Output = UpstreamAttemptRecord;

    fn index(&self, index: usize) -> &Self::Output {
        &self.as_slice()[index]
    }
}

/// Classification for a local failure that produced or prevented a response.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalFailureKind {
    /// The live request exhausted its execution deadline or shared fuel.
    RequestBudgetExceeded,
    /// No upstream leg produced a usable response.
    NoUsableUpstreamResponse,
    /// The native host could not form a response from execution results.
    ResponseConstruction,
    /// Execution stopped because of an internal host error.
    InternalExecution,
}

/// Request-level provenance for a final upstream or local failure.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum FailureProvenance {
    /// An upstream leg timed out.
    UpstreamTimeout { upstream: SharedStr },
    /// An upstream leg failed without timing out.
    UpstreamFailure { upstream: SharedStr },
    /// The native host failed locally.
    LocalFailure(LocalFailureKind),
}

/// One bounded typed record retained when detailed audit capture is enabled.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AuditRecord {
    /// Wall-clock time at query admission.
    pub timestamp: SystemTime,
    /// Client socket address observed by the listener.
    pub client_addr: SocketAddr,
    /// UDP or TCP listener that admitted the query.
    pub transport: QueryTransport,
    /// Parsed question name.
    pub qname: String,
    /// Parsed question type.
    pub qtype: u16,
    /// Parsed question class.
    pub qclass: u16,
    /// Native admission identifier, independent of the DNS transaction ID.
    pub trace_id: TraceId,
    /// Monotonic elapsed time from admission through terminalization.
    pub elapsed: Duration,
    /// Mutually exclusive lifecycle terminal outcome.
    pub terminal_outcome: QueryTerminalOutcome,
    /// Final response state and source, independent from transport outcome.
    pub response: ResponseState,
    /// Safe flags and all-or-none final Answer projection.
    pub response_details: ResponseDetails,
    /// Cache result for this query.
    pub cache_status: CacheStatus,
    /// Final executed sequence tag, if established.
    pub final_sequence: Option<SharedStr>,
    /// Configured matched group, when the sequence set one.
    pub matched_group: Option<SharedStr>,
    /// Provider or inline rule identity that established the route.
    pub domain_set: Option<SharedStr>,
    /// Effective product routing label, when provenance is known.
    pub effective_tag: Option<SharedStr>,
    /// Configuration-owned source descriptor, when established.
    pub matched_rule_source: Option<SharedStr>,
    /// Upstream that supplied the final response, if any.
    pub final_upstream: Option<SharedStr>,
    /// Configured targets belonging to the final supplying leg.
    pub upstream_targets: Option<SharedStr>,
    /// Actual numeric endpoint that supplied the final wire.
    pub selected_upstream: Option<SharedStr>,
    /// Actual upstream attempts in execution order.
    pub upstream_attempts: Vec<UpstreamAttemptRecord>,
    /// Optional native schema-versioned supplier facts.
    pub upstream_diagnostics: Option<UpstreamDiagnostics>,
    /// Distinct failure provenance when execution establishes one.
    pub failure_provenance: Option<FailureProvenance>,
}

/// Cumulative histogram bucket; `None` is the positive-infinity bucket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DurationHistogramBucket {
    /// Inclusive upper bound in microseconds, or `None` for positive infinity.
    pub upper_bound_micros: Option<u64>,
    /// Number of observations less than or equal to this bucket's bound.
    pub cumulative_count: u64,
}

/// Fixed-bucket cumulative latency distribution for completed admitted queries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DurationHistogramSnapshot {
    /// Finite bounds followed by a positive-infinity bucket.
    pub buckets: Vec<DurationHistogramBucket>,
    /// Number of recorded admitted-query observations.
    pub count: u64,
    /// Sum of observed microseconds, retained for later 5C snapshot consumers.
    pub sum_micros: u128,
}

impl Default for DurationHistogramSnapshot {
    fn default() -> Self {
        let mut buckets = DURATION_BUCKET_UPPER_BOUNDS_MICROS
            .iter()
            .map(|upper_bound_micros| DurationHistogramBucket {
                upper_bound_micros: Some(*upper_bound_micros),
                cumulative_count: 0,
            })
            .collect::<Vec<_>>();
        buckets.push(DurationHistogramBucket {
            upper_bound_micros: None,
            cumulative_count: 0,
        });
        Self {
            buckets,
            count: 0,
            sum_micros: 0,
        }
    }
}

fn build_duration_histogram_snapshot(
    bucket_counts: &[u64; DURATION_HISTOGRAM_BUCKET_COUNT],
    count: u64,
    sum_micros: u128,
) -> DurationHistogramSnapshot {
    let mut cumulative_count = 0_u64;
    let mut buckets = Vec::with_capacity(DURATION_HISTOGRAM_BUCKET_COUNT);
    for (index, upper_bound_micros) in DURATION_BUCKET_UPPER_BOUNDS_MICROS.iter().enumerate() {
        cumulative_count = cumulative_count.saturating_add(bucket_counts[index]);
        buckets.push(DurationHistogramBucket {
            upper_bound_micros: Some(*upper_bound_micros),
            cumulative_count,
        });
    }
    cumulative_count =
        cumulative_count.saturating_add(bucket_counts[DURATION_HISTOGRAM_BUCKET_COUNT - 1]);
    buckets.push(DurationHistogramBucket {
        upper_bound_micros: None,
        cumulative_count,
    });
    DurationHistogramSnapshot {
        buckets,
        count,
        sum_micros,
    }
}

/// Per-configured-upstream network attempt outcomes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpstreamAttemptMetricsSnapshot {
    /// Actual network attempts made for this upstream.
    pub attempts_total: u64,
    /// Attempts that produced a DNS response.
    pub responses_total: u64,
    /// Attempts that failed without timing out.
    pub failures_total: u64,
    /// Attempts that reached their deadline.
    pub timeouts_total: u64,
    /// Attempts interrupted by request cancellation.
    pub canceled_total: u64,
    /// Attempts interrupted by a non-cancellation drop or unwind.
    pub interrupted_total: u64,
    /// Attempts whose response became the final one of its upstream group.
    pub winners_total: u64,
    /// Response latency of successful attempts, truncated to whole
    /// milliseconds, per bucket of `UPSTREAM_LATENCY_BOUNDS_MS` (not
    /// cumulative); the last slot is the overflow bucket.
    pub latency_buckets: [u64; UPSTREAM_LATENCY_BOUNDS_MS.len() + 1],
    /// Sum of the observed whole milliseconds.
    pub latency_sum_ms: u64,
    /// Number of observations.
    pub latency_count: u64,
}

/// Upper bounds (milliseconds) of the per-upstream response latency histogram;
/// the same buckets the reference registers for `response_latency_millisecond`.
pub(crate) const UPSTREAM_LATENCY_BOUNDS_MS: [u64; 11] =
    [1, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000];

impl UpstreamAttemptMetricsSnapshot {
    fn record(&mut self, outcome: UpstreamAttemptOutcome, elapsed: Option<Duration>, winner: bool) {
        self.attempts_total = self.attempts_total.saturating_add(1);
        let counter = match outcome {
            UpstreamAttemptOutcome::Response => &mut self.responses_total,
            UpstreamAttemptOutcome::Failed => &mut self.failures_total,
            UpstreamAttemptOutcome::TimedOut => &mut self.timeouts_total,
            UpstreamAttemptOutcome::Canceled => &mut self.canceled_total,
            UpstreamAttemptOutcome::Interrupted => &mut self.interrupted_total,
        };
        *counter = counter.saturating_add(1);
        if winner {
            self.winners_total = self.winners_total.saturating_add(1);
        }
        if outcome == UpstreamAttemptOutcome::Response
            && let Some(elapsed) = elapsed
        {
            let millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            let bucket = UPSTREAM_LATENCY_BOUNDS_MS.partition_point(|bound| millis > *bound);
            self.latency_buckets[bucket] = self.latency_buckets[bucket].saturating_add(1);
            self.latency_sum_ms = self.latency_sum_ms.saturating_add(millis);
            self.latency_count = self.latency_count.saturating_add(1);
        }
    }
}

/// Read-only point-in-time copy of the host's basic metrics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetricsSnapshot {
    /// Queries parsed and admitted by a listener.
    pub admitted_total: u64,
    /// Admitted queries that reached one lifecycle terminal outcome.
    pub completed_total: u64,
    /// Admitted queries that have not yet reached a terminal outcome.
    pub in_flight: u64,
    /// Malformed listener input excluded from admitted and completed totals.
    pub malformed_total: u64,
    /// Queries whose transport send completed successfully.
    pub send_succeeded_total: u64,
    /// Queries whose non-cancellation transport send failed.
    pub send_failed_total: u64,
    /// Queries where cancellation won before successful send completion.
    pub canceled_total: u64,
    /// Queries that ended without a response and without cancellation.
    pub no_response_total: u64,
    /// Formed DNS response totals by response code.
    pub response_code_totals: BTreeMap<u16, u64>,
    /// Cache hit queries.
    pub cache_hits_total: u64,
    /// Cache miss queries.
    pub cache_misses_total: u64,
    /// Queries whose graph has no cache dispatch.
    pub cache_not_applicable_total: u64,
    /// Queries terminalized before execution established cache disposition.
    pub cache_undetermined_total: u64,
    /// Forward-attempt outcomes keyed only by configured upstream identity.
    pub forward_attempts_by_upstream: BTreeMap<String, UpstreamAttemptMetricsSnapshot>,
    /// Forward attempts whose identity was absent from the compiled catalog.
    pub unknown_forward_attempts_total: u64,
    /// Detailed audit records dropped at ingest because the bounded async queue
    /// was full. Distinct from retention-ring eviction (`AuditSnapshot::evicted_total`)
    /// and monotonic across capture stop/start and clear (resets on restart).
    pub audit_dropped_total: u64,
    /// Fixed cumulative end-to-end latency distribution.
    pub duration: DurationHistogramSnapshot,
}

/// Read-only snapshot of bounded detailed audit retention.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuditSnapshot {
    /// Retained records in oldest-to-newest order.
    pub records: Vec<AuditRecord>,
    /// Records evicted from the front of the configured retention ring.
    pub evicted_total: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct AuditTimingSnapshot {
    pub timestamp: SystemTime,
    pub elapsed: Duration,
}

pub(crate) struct AuditStatsSnapshot {
    pub total_queries: usize,
    pub elapsed_micros: u128,
}

pub(crate) struct AuditReadSnapshot {
    pub records: Vec<Arc<RetainedAuditRecord>>,
    pub slowest: Vec<Arc<RetainedAuditRecord>>,
}

#[derive(Clone, Debug)]
#[cfg_attr(not(test), allow(dead_code))] // Listener terminalization is wired in Slice 2.
pub(crate) struct TerminalObservation {
    pub outcome: QueryTerminalOutcome,
    pub response: ResponseState,
    pub response_details: AuditResponse,
    pub cache_status: CacheStatus,
    pub final_sequence: Option<SharedStr>,
    pub matched_group: Option<SharedStr>,
    pub domain_set: Option<SharedStr>,
    pub effective_tag: Option<SharedStr>,
    pub matched_rule_source: Option<SharedStr>,
    pub final_upstream: Option<SharedStr>,
    pub upstream_targets: Option<SharedStr>,
    pub selected_upstream: Option<SharedStr>,
    pub upstream_attempts: UpstreamAttemptList,
    pub upstream_diagnostics: Option<UpstreamDiagnostics>,
    pub failure_provenance: Option<FailureProvenance>,
    pub elapsed: Duration,
}

impl Default for TerminalObservation {
    fn default() -> Self {
        Self {
            outcome: QueryTerminalOutcome::NoResponse,
            response: ResponseState::NoResponse,
            response_details: AuditResponse::no_response(),
            cache_status: CacheStatus::Undetermined,
            final_sequence: None,
            matched_group: None,
            domain_set: None,
            effective_tag: None,
            matched_rule_source: None,
            final_upstream: None,
            upstream_targets: None,
            selected_upstream: None,
            upstream_attempts: UpstreamAttemptList::default(),
            upstream_diagnostics: None,
            failure_provenance: None,
            elapsed: Duration::ZERO,
        }
    }
}

#[derive(Debug)]
struct PartialCheckpoint {
    response: ResponseState,
    response_details: AuditResponse,
    cache_status: CacheStatus,
    final_sequence: Option<SharedStr>,
    matched_group: Option<SharedStr>,
    domain_set: Option<SharedStr>,
    effective_tag: Option<SharedStr>,
    matched_rule_source: Option<SharedStr>,
    final_upstream: Option<SharedStr>,
    upstream_targets: Option<SharedStr>,
    selected_upstream: Option<SharedStr>,
    upstream_attempts: UpstreamAttemptList,
    upstream_diagnostics: Option<UpstreamDiagnostics>,
    failure_provenance: Option<FailureProvenance>,
    in_flight_upstream: Option<SharedStr>,
}

impl PartialCheckpoint {
    fn from_partial(
        observation: &TerminalObservation,
        in_flight_upstream: Option<SharedStr>,
    ) -> Self {
        Self {
            response: observation.response.clone(),
            response_details: observation.response_details.clone(),
            cache_status: observation.cache_status,
            final_sequence: observation.final_sequence.clone(),
            matched_group: observation.matched_group.clone(),
            domain_set: observation.domain_set.clone(),
            effective_tag: observation.effective_tag.clone(),
            matched_rule_source: observation.matched_rule_source.clone(),
            final_upstream: observation.final_upstream.clone(),
            upstream_targets: observation.upstream_targets.clone(),
            selected_upstream: observation.selected_upstream.clone(),
            upstream_attempts: observation.upstream_attempts.clone(),
            upstream_diagnostics: observation.upstream_diagnostics.clone(),
            failure_provenance: observation.failure_provenance.clone(),
            in_flight_upstream,
        }
    }

    fn update(&mut self, observation: &TerminalObservation, in_flight_upstream: Option<SharedStr>) {
        self.response = observation.response.clone();
        self.response_details = observation.response_details.clone();
        self.cache_status = observation.cache_status;
        self.final_sequence.clone_from(&observation.final_sequence);
        self.matched_group.clone_from(&observation.matched_group);
        self.domain_set.clone_from(&observation.domain_set);
        self.effective_tag.clone_from(&observation.effective_tag);
        self.matched_rule_source
            .clone_from(&observation.matched_rule_source);
        self.final_upstream.clone_from(&observation.final_upstream);
        self.upstream_targets
            .clone_from(&observation.upstream_targets);
        self.selected_upstream
            .clone_from(&observation.selected_upstream);
        self.upstream_attempts
            .clone_from(&observation.upstream_attempts);
        self.upstream_diagnostics
            .clone_from(&observation.upstream_diagnostics);
        self.failure_provenance
            .clone_from(&observation.failure_provenance);
        self.in_flight_upstream = in_flight_upstream;
    }

    fn terminal_observation(
        &self,
        outcome: QueryTerminalOutcome,
        canceled: bool,
        elapsed: Duration,
    ) -> TerminalObservation {
        let mut upstream_attempts = self.upstream_attempts.clone();
        if let Some(upstream) = &self.in_flight_upstream {
            upstream_attempts.push(UpstreamAttemptRecord {
                upstream: upstream.clone(),
                outcome: if canceled {
                    UpstreamAttemptOutcome::Canceled
                } else {
                    UpstreamAttemptOutcome::Interrupted
                },
            });
        }
        TerminalObservation {
            outcome,
            response: self.response.clone(),
            response_details: self.response_details.clone(),
            cache_status: self.cache_status,
            final_sequence: self.final_sequence.clone(),
            matched_group: self.matched_group.clone(),
            domain_set: self.domain_set.clone(),
            effective_tag: self.effective_tag.clone(),
            matched_rule_source: self.matched_rule_source.clone(),
            final_upstream: self.final_upstream.clone(),
            upstream_targets: self.upstream_targets.clone(),
            selected_upstream: self.selected_upstream.clone(),
            upstream_attempts,
            upstream_diagnostics: self.upstream_diagnostics.clone(),
            failure_provenance: self.failure_provenance.clone(),
            elapsed,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ExecutionCheckpoint {
    capture_audit_details: bool,
    partial: Option<Box<PartialCheckpoint>>,
    attempt_ledger: Option<UpstreamAttemptLedgerHandle>,
    /// The step trace of a running diagnostic capture, set at admission.
    step_trace: Option<Rc<dyn atomdns_sequence_core::StepTrace>>,
    /// The trace id behind `step_trace`, for per-attempt capture lines.
    capture_trace_id: Option<Rc<str>>,
}

impl ExecutionCheckpoint {
    pub(crate) fn capture_trace_id(&self) -> Option<Rc<str>> {
        self.capture_trace_id.clone()
    }

    pub(crate) fn step_trace(&self) -> Option<Rc<dyn atomdns_sequence_core::StepTrace>> {
        self.step_trace.clone()
    }

    pub(crate) fn new(capture_audit_details: bool) -> Self {
        Self {
            capture_audit_details,
            partial: None,
            attempt_ledger: None,
            step_trace: None,
            capture_trace_id: None,
        }
    }

    pub(crate) fn capture_audit_details(&self) -> bool {
        self.capture_audit_details
    }

    pub(crate) fn begin_attempt_ledger(&mut self) {
        let handle = self
            .attempt_ledger
            .get_or_insert_with(|| UpstreamAttemptLedger::default().into_shared());
        let mut ledger = handle.borrow_mut();
        ledger.clear();
        ledger.set_capture_trace_id(self.capture_trace_id.clone());
    }

    pub(crate) fn attempt_ledger_handle(&mut self) -> UpstreamAttemptLedgerHandle {
        let handle = self
            .attempt_ledger
            .get_or_insert_with(|| UpstreamAttemptLedger::default().into_shared());
        Rc::clone(handle)
    }

    pub(crate) fn take_attempt_ledger(&mut self) -> UpstreamAttemptLedger {
        self.attempt_ledger
            .as_ref()
            .map(|handle| std::mem::take(&mut *handle.borrow_mut()))
            .unwrap_or_default()
    }

    pub(crate) fn attempt_ledger_snapshot(&self) -> UpstreamAttemptLedger {
        self.attempt_ledger
            .as_ref()
            .map(|handle| handle.borrow().clone())
            .unwrap_or_default()
    }

    pub(crate) fn capture_partial(
        &mut self,
        observation: &TerminalObservation,
        in_flight_upstream: Option<SharedStr>,
    ) {
        if let Some(partial) = self.partial.as_mut() {
            partial.update(observation, in_flight_upstream);
        } else {
            self.partial = Some(Box::new(PartialCheckpoint::from_partial(
                observation,
                in_flight_upstream,
            )));
        }
    }

    fn terminal_observation(
        &self,
        outcome: QueryTerminalOutcome,
        canceled: bool,
        elapsed: Duration,
    ) -> TerminalObservation {
        match self.partial.as_deref() {
            Some(partial) => partial.terminal_observation(outcome, canceled, elapsed),
            None => TerminalObservation {
                outcome,
                elapsed,
                ..TerminalObservation::default()
            },
        }
    }
}

enum PendingUpstreamMetric {
    ByKey(UpstreamMetricAttempt),
    ByName {
        upstream: SharedStr,
        outcome: UpstreamAttemptOutcome,
    },
    OverflowRcode(u16),
}

/// Cache-line-padded per-thread metric shard updated completely lock-free on
/// cache hits and local answers, and batched into [`MetricsState`] on upstream
/// misses.
#[repr(align(64))]
struct MetricShard {
    admitted_total: AtomicU64,
    completed_total: AtomicU64,
    malformed_total: AtomicU64,
    send_succeeded_total: AtomicU64,
    send_failed_total: AtomicU64,
    canceled_total: AtomicU64,
    no_response_total: AtomicU64,
    cache_hits_total: AtomicU64,
    cache_misses_total: AtomicU64,
    cache_not_applicable_total: AtomicU64,
    cache_undetermined_total: AtomicU64,
    /// Number of queries currently in the microsecond synchronous window
    /// between starting a non-blocking socket send (`sendto`/`sendmmsg`/`try_write`)
    /// and committing `admitted.finish(...)`. Read only on audit/metric sync so
    /// multi-worker read-your-own-writes is strictly linearizable without any
    /// cross-core hot-path contention.
    sending: AtomicUsize,
    rcode_totals: [AtomicU64; RCODE_INLINE_SLOTS],
    duration_buckets: [AtomicU64; DURATION_HISTOGRAM_BUCKET_COUNT],
    duration_count: AtomicU64,
    duration_sum_micros_lo: AtomicU64,
    duration_sum_micros_hi: AtomicU64,
    pending_upstreams: Mutex<Vec<PendingUpstreamMetric>>,
}

impl Default for MetricShard {
    fn default() -> Self {
        Self {
            admitted_total: AtomicU64::new(0),
            completed_total: AtomicU64::new(0),
            malformed_total: AtomicU64::new(0),
            send_succeeded_total: AtomicU64::new(0),
            send_failed_total: AtomicU64::new(0),
            canceled_total: AtomicU64::new(0),
            no_response_total: AtomicU64::new(0),
            cache_hits_total: AtomicU64::new(0),
            cache_misses_total: AtomicU64::new(0),
            cache_not_applicable_total: AtomicU64::new(0),
            cache_undetermined_total: AtomicU64::new(0),
            sending: AtomicUsize::new(0),
            rcode_totals: std::array::from_fn(|_| AtomicU64::new(0)),
            duration_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            duration_count: AtomicU64::new(0),
            duration_sum_micros_lo: AtomicU64::new(0),
            duration_sum_micros_hi: AtomicU64::new(0),
            pending_upstreams: Mutex::new(Vec::new()),
        }
    }
}

/// Scoped guard bracketing a non-blocking reply send and its immediate
/// `admitted.finish(...)` commit on the calling worker's cache-line-padded shard.
pub(crate) struct SendCommitGuard<'a> {
    observer: &'a QueryObserver,
    shard: usize,
}

impl Drop for SendCommitGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.observer.shards[self.shard]
            .sending
            .fetch_sub(1, Ordering::Release);
    }
}

impl MetricShard {
    fn observe_duration(&self, elapsed: Duration) {
        let micros = elapsed.as_micros();
        let bucket_index = DURATION_BUCKET_UPPER_BOUNDS_MICROS
            .partition_point(|upper_bound| micros > u128::from(*upper_bound));
        self.duration_buckets[bucket_index].fetch_add(1, Ordering::Relaxed);
        self.duration_count.fetch_add(1, Ordering::Relaxed);
        let bytes = micros.to_le_bytes();
        let lo = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let hi = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let prev = self.duration_sum_micros_lo.fetch_add(lo, Ordering::Relaxed);
        let carry = u64::from(prev.checked_add(lo).is_none());
        let hi_add = hi.saturating_add(carry);
        if hi_add != 0 {
            self.duration_sum_micros_hi
                .fetch_add(hi_add, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct MetricsState {
    metric_identities: BTreeMap<(u64, ExecutableId, usize), Arc<str>>,
    response_code_overflow: BTreeMap<u16, u64>,
    forward_attempts_by_upstream: BTreeMap<String, UpstreamAttemptMetricsSnapshot>,
    unknown_forward_attempts_total: u64,
}

impl MetricsState {
    fn record_metric(&mut self, identity: &str, outcome: UpstreamAttemptOutcome) {
        self.record_attempt(identity, outcome, None, false);
    }

    fn record_attempt(
        &mut self,
        identity: &str,
        outcome: UpstreamAttemptOutcome,
        elapsed: Option<Duration>,
        winner: bool,
    ) {
        if let Some(counters) = self.forward_attempts_by_upstream.get_mut(identity) {
            counters.record(outcome, elapsed, winner);
        } else {
            self.unknown_forward_attempts_total =
                self.unknown_forward_attempts_total.saturating_add(1);
        }
    }

    fn record_metric_key(&mut self, attempt: &UpstreamMetricAttempt) {
        let key = (attempt.generation, attempt.executable, attempt.entry_index);
        let Some(identity) = self.metric_identities.get(&key).cloned() else {
            self.unknown_forward_attempts_total =
                self.unknown_forward_attempts_total.saturating_add(1);
            return;
        };
        self.record_attempt(
            identity.as_ref(),
            attempt.outcome,
            attempt.elapsed,
            attempt.winner,
        );
    }

    fn apply_pending(&mut self, batch: Vec<PendingUpstreamMetric>) {
        for item in batch {
            match item {
                PendingUpstreamMetric::ByKey(attempt) => self.record_metric_key(&attempt),
                PendingUpstreamMetric::ByName { upstream, outcome } => {
                    self.record_metric(&upstream, outcome);
                }
                PendingUpstreamMetric::OverflowRcode(rcode) => {
                    let total = self.response_code_overflow.entry(rcode).or_default();
                    *total = total.saturating_add(1);
                }
            }
        }
    }
}

enum PendingQname {
    InlineWire {
        buf: [u8; INLINE_QNAME_WIRE_CAP],
        len: u8,
    },
    HeapWire(Box<[u8]>),
    Rendered(String),
}

impl PendingQname {
    fn from_wire(wire: &[u8]) -> Self {
        if wire.len() <= INLINE_QNAME_WIRE_CAP {
            let mut buf = [0_u8; INLINE_QNAME_WIRE_CAP];
            buf[..wire.len()].copy_from_slice(wire);
            Self::InlineWire {
                buf,
                len: u8::try_from(wire.len()).expect("inline wire fits u8"),
            }
        } else {
            Self::HeapWire(wire.into())
        }
    }

    fn render_string(&self) -> String {
        match self {
            Self::InlineWire { buf, len } => render_qname(&buf[..usize::from(*len)]),
            Self::HeapWire(wire) => render_qname(wire),
            Self::Rendered(text) => text.clone(),
        }
    }

    /// Allocates the final retained `Box<str>` on the calling (audit worker)
    /// thread's mimalloc heap so DNS worker heaps stay isolated from audit.
    fn into_worker_boxed_str(self) -> Box<str> {
        match self {
            Self::InlineWire { buf, len } => {
                render_qname(&buf[..usize::from(len)]).into_boxed_str()
            }
            Self::HeapWire(wire) => render_qname(&wire).into_boxed_str(),
            Self::Rendered(text) => Box::<str>::from(text.as_str()),
        }
    }
}

struct PendingAuditEvent {
    order_at: Instant,
    record: AuditRecord,
    qname: PendingQname,
    response: AuditResponse,
}

#[repr(align(64))]
struct AuditIngestShard {
    has_data: AtomicBool,
    dropped_total: AtomicU64,
    queue: Mutex<Vec<PendingAuditEvent>>,
}

impl Default for AuditIngestShard {
    fn default() -> Self {
        Self {
            has_data: AtomicBool::new(false),
            dropped_total: AtomicU64::new(0),
            queue: Mutex::new(Vec::new()),
        }
    }
}

#[repr(align(64))]
struct PaddedAtomicU8(AtomicU8);

impl PaddedAtomicU8 {
    const fn new(value: u8) -> Self {
        Self(AtomicU8::new(value))
    }
}

#[derive(Default)]
struct AuditStore {
    audit_records: VecDeque<Arc<RetainedAuditRecord>>,
    slowest_records: Vec<Arc<RetainedAuditRecord>>,
    retention: AuditRetention,
    audit_elapsed_micros: u128,
    audit_capacity: usize,
    evicted_total: u64,
}

enum AuditOp {
    Clear,
    SetCapacity(usize),
}

#[derive(Default)]
struct AuditControlState {
    shutdown: bool,
    sync_requested: u64,
    sync_completed: u64,
    ops_requested: u64,
    ops_completed: u64,
    pending_ops: VecDeque<AuditOp>,
}

struct AuditPipeline {
    worker_started: AtomicBool,
    control_pending: AtomicBool,
    max_pending_per_shard: AtomicUsize,
    #[cfg(test)]
    drain_paused: AtomicBool,
    worker_state: PaddedAtomicU8,
    shards: Box<[AuditIngestShard; METRIC_SHARD_COUNT]>,
    notify_mu: Mutex<AuditControlState>,
    worker_cv: Condvar,
    caller_cv: Condvar,
    store: Mutex<AuditStore>,
}

impl AuditPipeline {
    fn new(audit_enabled: bool, audit_capacity: usize) -> Self {
        let audit_records = VecDeque::with_capacity(if audit_enabled {
            audit_capacity.min(INITIAL_AUDIT_RECORD_CAPACITY)
        } else {
            0
        });
        Self {
            worker_started: AtomicBool::new(false),
            control_pending: AtomicBool::new(false),
            max_pending_per_shard: AtomicUsize::new(MAX_PENDING_AUDIT_PER_SHARD),
            #[cfg(test)]
            drain_paused: AtomicBool::new(false),
            worker_state: PaddedAtomicU8::new(WORKER_RUNNING),
            shards: Box::new(std::array::from_fn(|_| AuditIngestShard::default())),
            notify_mu: Mutex::new(AuditControlState::default()),
            worker_cv: Condvar::new(),
            caller_cv: Condvar::new(),
            store: Mutex::new(AuditStore {
                audit_records,
                slowest_records: Vec::new(),
                retention: AuditRetention::default(),
                audit_elapsed_micros: 0,
                audit_capacity,
                evicted_total: 0,
            }),
        }
    }

    fn dropped_total(&self) -> u64 {
        let mut total = 0_u64;
        for shard in self.shards.iter() {
            total = total.saturating_add(shard.dropped_total.load(Ordering::Relaxed));
        }
        total
    }

    fn lock_store(&self) -> std::sync::MutexGuard<'_, AuditStore> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_notify(&self) -> std::sync::MutexGuard<'_, AuditControlState> {
        self.notify_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn enqueue(&self, event: PendingAuditEvent) {
        let shard = &self.shards[current_shard_index()];
        let limit = self.max_pending_per_shard.load(Ordering::Relaxed);
        let len = {
            let mut queue = shard.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.len() >= limit {
                shard.dropped_total.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let was_empty = queue.is_empty();
            queue.push(event);
            if was_empty {
                shard.has_data.store(true, Ordering::Release);
            }
            queue.len()
        };
        if len == 1 || len == AUDIT_WAKE_BATCH {
            std::sync::atomic::fence(Ordering::SeqCst);
            let state = self.worker_state.0.load(Ordering::Relaxed);
            if state == WORKER_DEEP_SLEEP || (len == AUDIT_WAKE_BATCH && state == WORKER_TIMED_WAIT)
            {
                let _guard = self.lock_notify();
                self.worker_state.0.store(WORKER_RUNNING, Ordering::Relaxed);
                self.worker_cv.notify_one();
            }
        }
    }

    fn sync(&self) {
        if !self.worker_started.load(Ordering::Acquire) {
            return;
        }
        let mut ctrl = self.lock_notify();
        if ctrl.shutdown {
            return;
        }
        ctrl.sync_requested = ctrl.sync_requested.saturating_add(1);
        let target = ctrl.sync_requested;
        self.control_pending.store(true, Ordering::Release);
        self.worker_state.0.store(WORKER_RUNNING, Ordering::Relaxed);
        self.worker_cv.notify_one();
        while ctrl.sync_completed < target && !ctrl.shutdown {
            ctrl = self
                .caller_cv
                .wait(ctrl)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn run_op(&self, op: AuditOp) {
        let mut ctrl = self.lock_notify();
        if ctrl.shutdown {
            return;
        }
        ctrl.pending_ops.push_back(op);
        ctrl.ops_requested = ctrl.ops_requested.saturating_add(1);
        let target = ctrl.ops_requested;
        self.control_pending.store(true, Ordering::Release);
        self.worker_state.0.store(WORKER_RUNNING, Ordering::Relaxed);
        self.worker_cv.notify_one();
        while ctrl.ops_completed < target && !ctrl.shutdown {
            ctrl = self
                .caller_cv
                .wait(ctrl)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn discard_all_shards(&self) {
        for shard in self.shards.iter() {
            let mut queue = shard.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.capacity() > MAX_RETAINED_SCRATCH_CAP {
                *queue = Vec::new();
            } else {
                queue.clear();
            }
            shard.has_data.store(false, Ordering::Relaxed);
        }
    }

    fn execute_op_on_worker(&self, op: AuditOp) {
        self.discard_all_shards();
        let dropped = {
            let mut store = self.lock_store();
            if let AuditOp::SetCapacity(capacity) = op {
                store.audit_capacity = capacity;
            }
            store.audit_elapsed_micros = 0;
            store.evicted_total = 0;
            (
                std::mem::take(&mut store.audit_records),
                std::mem::take(&mut store.slowest_records),
                std::mem::take(&mut store.retention),
            )
        };
        drop(dropped);
        crate::memory::release_free_memory();
    }

    fn retain_batch_on_worker(&self, batch: &mut Vec<PendingAuditEvent>) {
        if batch.is_empty() {
            return;
        }
        let mut store = self.lock_store();
        let slowest_first = |left: &RetainedAuditRecord, right: &RetainedAuditRecord| {
            right
                .elapsed()
                .cmp(&left.elapsed())
                .then_with(|| right.trace_id.cmp(&left.trace_id))
        };
        for event in batch.drain(..) {
            if store.audit_capacity == 0 {
                continue;
            }
            let ring_ready = store.audit_records.len() == store.audit_capacity
                || store.audit_records.try_reserve(1).is_ok();
            if !ring_ready || store.slowest_records.try_reserve(1).is_err() {
                continue;
            }
            let qname = event.qname.into_worker_boxed_str();
            let record = Arc::new(store.retention.retain_with_response_and_qname(
                event.record,
                qname,
                event.response,
            ));
            let enters_slowest = store.slowest_records.len() < SLOWEST_RECORDS
                || store
                    .slowest_records
                    .last()
                    .is_none_or(|tail| slowest_first(tail, &record).is_gt());
            if enters_slowest {
                let position = store
                    .slowest_records
                    .partition_point(|row| slowest_first(row, &record).is_le());
                if position < SLOWEST_RECORDS {
                    store.slowest_records.insert(position, Arc::clone(&record));
                    store.slowest_records.truncate(SLOWEST_RECORDS);
                }
            }
            if store.audit_records.len() == store.audit_capacity {
                if let Some(evicted) = store.audit_records.pop_front() {
                    store.audit_elapsed_micros = store
                        .audit_elapsed_micros
                        .saturating_sub(evicted.elapsed().as_micros());
                }
                store.evicted_total = store.evicted_total.saturating_add(1);
            }
            store.audit_elapsed_micros = store
                .audit_elapsed_micros
                .saturating_add(record.elapsed().as_micros());
            store.audit_records.push_back(record);
        }
    }

    fn drain_shards_on_worker(
        &self,
        batch: &mut Vec<PendingAuditEvent>,
        scratch: &mut Vec<PendingAuditEvent>,
    ) -> bool {
        #[cfg(test)]
        if self.drain_paused.load(Ordering::Acquire) {
            return false;
        }
        let mut non_empty_shards = 0_usize;
        for shard in self.shards.iter() {
            if !shard.has_data.load(Ordering::Acquire) {
                continue;
            }
            let target_is_batch = batch.is_empty();
            {
                let mut queue = shard.queue.lock().unwrap_or_else(PoisonError::into_inner);
                if target_is_batch {
                    std::mem::swap(&mut *queue, batch);
                } else {
                    std::mem::swap(&mut *queue, scratch);
                }
                shard.has_data.store(false, Ordering::Relaxed);
            }
            if target_is_batch {
                if !batch.is_empty() {
                    non_empty_shards += 1;
                }
            } else if !scratch.is_empty() {
                non_empty_shards += 1;
                batch.append(scratch);
                if scratch.capacity() > MAX_RETAINED_SCRATCH_CAP {
                    *scratch = Vec::new();
                }
            }
        }
        if non_empty_shards == 0 {
            return false;
        }
        if non_empty_shards >= 2 {
            // Across multi-core SO_REUSEPORT workers, sequential requests can
            // land on different shards within one coalescing window. Sort by
            // monotonic admission time so the retained ring preserves real
            // chronological order regardless of shard index.
            batch.sort_by_key(|event| event.order_at);
        }
        self.retain_batch_on_worker(batch);
        if batch.capacity() > MAX_RETAINED_SCRATCH_CAP {
            *batch = Vec::new();
        }
        true
    }

    fn run_worker_loop(&self) {
        let mut batch = Vec::new();
        let mut scratch = Vec::new();
        let mut saw_work = false;
        loop {
            let (shutdown, target_sync, op) = {
                let mut ctrl = self.lock_notify();
                (
                    ctrl.shutdown,
                    ctrl.sync_requested,
                    ctrl.pending_ops.pop_front(),
                )
            };
            if shutdown {
                break;
            }
            if let Some(op) = op {
                self.execute_op_on_worker(op);
                let mut ctrl = self.lock_notify();
                ctrl.ops_completed = ctrl.ops_completed.saturating_add(1);
                if ctrl.pending_ops.is_empty()
                    && ctrl.sync_completed >= ctrl.sync_requested
                    && !ctrl.shutdown
                {
                    self.control_pending.store(false, Ordering::Release);
                }
                self.caller_cv.notify_all();
                continue;
            }
            if self.drain_shards_on_worker(&mut batch, &mut scratch) {
                saw_work = true;
            }
            if target_sync > 0 {
                let mut ctrl = self.lock_notify();
                if ctrl.sync_completed < target_sync {
                    ctrl.sync_completed = target_sync;
                }
                if ctrl.pending_ops.is_empty()
                    && ctrl.sync_completed >= ctrl.sync_requested
                    && !ctrl.shutdown
                {
                    self.control_pending.store(false, Ordering::Release);
                }
                self.caller_cv.notify_all();
            }

            let sleep_state = if saw_work {
                WORKER_TIMED_WAIT
            } else {
                WORKER_DEEP_SLEEP
            };
            self.worker_state.0.store(sleep_state, Ordering::SeqCst);
            let must_continue = self.control_pending.load(Ordering::Acquire)
                || (sleep_state == WORKER_DEEP_SLEEP
                    && self
                        .shards
                        .iter()
                        .any(|shard| shard.has_data.load(Ordering::Acquire)));
            if must_continue {
                self.worker_state.0.store(WORKER_RUNNING, Ordering::Relaxed);
                continue;
            }
            let mut ctrl = self.lock_notify();
            if ctrl.shutdown {
                break;
            }
            if !ctrl.pending_ops.is_empty() || ctrl.sync_completed < ctrl.sync_requested {
                self.worker_state.0.store(WORKER_RUNNING, Ordering::Relaxed);
                continue;
            }
            if self.worker_state.0.load(Ordering::Acquire) == WORKER_RUNNING {
                continue;
            }
            if sleep_state == WORKER_TIMED_WAIT {
                let (guard, _) = self
                    .worker_cv
                    .wait_timeout(ctrl, AUDIT_COALESCE_WAIT)
                    .unwrap_or_else(PoisonError::into_inner);
                ctrl = guard;
                saw_work = false;
            } else {
                ctrl = self
                    .worker_cv
                    .wait(ctrl)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            self.worker_state.0.store(WORKER_RUNNING, Ordering::Relaxed);
            if ctrl.shutdown {
                break;
            }
        }
    }
}

/// Thread-safe observer state owned by one host assembly.
#[cfg_attr(not(test), allow(dead_code))] // Listener terminalization is wired in Slice 2.
pub(crate) struct QueryObserver {
    audit_enabled: AtomicBool,
    capturing: AtomicBool,
    audit_capacity: AtomicUsize,
    capture_lock: Mutex<()>,
    audit_clock: Arc<dyn AuditClock>,
    request_ids: NativeRequestIdAllocator,
    shards: Box<[MetricShard; METRIC_SHARD_COUNT]>,
    metrics_state: Mutex<MetricsState>,
    audit: Arc<AuditPipeline>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for QueryObserver {
    fn drop(&mut self) {
        let handle = self
            .worker_handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            {
                let mut ctrl = self.audit.lock_notify();
                ctrl.shutdown = true;
                self.audit.control_pending.store(true, Ordering::Release);
                self.audit
                    .worker_state
                    .0
                    .store(WORKER_RUNNING, Ordering::Relaxed);
                self.audit.worker_cv.notify_one();
                self.audit.caller_cv.notify_all();
            }
            let _ = handle.join();
        }
    }
}

impl QueryObserver {
    #[cfg(test)]
    pub(crate) fn new(
        audit_enabled: bool,
        upstream_identities: impl IntoIterator<Item = String>,
        audit_capacity: usize,
    ) -> Self {
        Self::with_clock(
            audit_enabled,
            upstream_identities,
            audit_capacity,
            Arc::new(SystemAuditClock),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_clock(
        audit_enabled: bool,
        upstream_identities: impl IntoIterator<Item = String>,
        audit_capacity: usize,
        audit_clock: Arc<dyn AuditClock>,
    ) -> Self {
        Self::with_parts(
            audit_enabled,
            upstream_identities,
            audit_capacity,
            audit_clock,
            NativeRequestIdAllocator::from_nonce([0x11; 16]),
        )
    }

    pub(crate) fn try_with_clock_and_registry(
        audit_enabled: bool,
        upstream_identities: impl IntoIterator<Item = String>,
        metric_registry: impl IntoIterator<Item = (ExecutableId, usize, String)>,
        audit_capacity: usize,
        audit_clock: Arc<dyn AuditClock>,
    ) -> Result<Self, AdmissionError> {
        let request_ids = NativeRequestIdAllocator::random()?;
        let observer = Self::with_parts_and_registry(
            audit_enabled,
            upstream_identities,
            metric_registry,
            audit_capacity,
            audit_clock,
            request_ids,
        );
        Ok(observer)
    }

    #[cfg(test)]
    fn with_parts(
        audit_enabled: bool,
        upstream_identities: impl IntoIterator<Item = String>,
        audit_capacity: usize,
        audit_clock: Arc<dyn AuditClock>,
        request_ids: NativeRequestIdAllocator,
    ) -> Self {
        Self::with_parts_and_registry(
            audit_enabled,
            upstream_identities,
            std::iter::empty(),
            audit_capacity,
            audit_clock,
            request_ids,
        )
    }

    fn with_parts_and_registry(
        audit_enabled: bool,
        upstream_identities: impl IntoIterator<Item = String>,
        metric_registry: impl IntoIterator<Item = (ExecutableId, usize, String)>,
        audit_capacity: usize,
        audit_clock: Arc<dyn AuditClock>,
        request_ids: NativeRequestIdAllocator,
    ) -> Self {
        let mut forward_attempts_by_upstream = upstream_identities
            .into_iter()
            .map(|identity| (identity, UpstreamAttemptMetricsSnapshot::default()))
            .collect::<BTreeMap<_, _>>();
        let metric_identities = metric_registry
            .into_iter()
            .map(|(executable, entry_index, identity)| {
                ((0, executable, entry_index), Arc::<str>::from(identity))
            })
            .collect::<BTreeMap<_, _>>();
        for identity in metric_identities.values() {
            forward_attempts_by_upstream
                .entry(identity.to_string())
                .or_default();
        }
        Self {
            audit_enabled: AtomicBool::new(audit_enabled),
            capturing: AtomicBool::new(audit_enabled),
            audit_capacity: AtomicUsize::new(audit_capacity),
            capture_lock: Mutex::new(()),
            audit_clock,
            request_ids,
            shards: Box::new(std::array::from_fn(|_| MetricShard::default())),
            metrics_state: Mutex::new(MetricsState {
                forward_attempts_by_upstream,
                metric_identities,
                ..MetricsState::default()
            }),
            audit: Arc::new(AuditPipeline::new(audit_enabled, audit_capacity)),
            worker_handle: Mutex::new(None),
        }
    }

    fn ensure_audit_worker_started(&self) {
        if self.audit.worker_started.load(Ordering::Acquire) {
            return;
        }
        let mut slot = self
            .worker_handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let pipeline = Arc::clone(&self.audit);
        let handle = std::thread::Builder::new()
            .name("atomdns-audit".to_owned())
            .spawn(move || pipeline.run_worker_loop())
            .expect("spawn audit worker thread");
        *slot = Some(handle);
        self.audit.worker_started.store(true, Ordering::Release);
    }

    #[cfg_attr(not(test), allow(dead_code))] // Listener admission is wired in Slice 2.
    pub(crate) fn admit_query(&self) {
        self.shards[current_shard_index()]
            .admitted_total
            .fetch_add(1, Ordering::Release);
    }

    #[cfg_attr(not(test), allow(dead_code))] // Malformed-input accounting is wired in Slice 2.
    pub(crate) fn record_malformed(&self) {
        self.shards[current_shard_index()]
            .malformed_total
            .fetch_add(1, Ordering::Relaxed);
    }

    fn push_pending_upstreams(&self, shard: &MetricShard, items: &[PendingUpstreamMetric]) {
        let mut batch_to_flush = None;
        {
            let mut pending = shard
                .pending_upstreams
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.reserve(items.len());
            for item in items {
                match item {
                    PendingUpstreamMetric::ByKey(attempt) => {
                        pending.push(PendingUpstreamMetric::ByKey(*attempt));
                    }
                    PendingUpstreamMetric::ByName { upstream, outcome } => {
                        pending.push(PendingUpstreamMetric::ByName {
                            upstream: upstream.clone(),
                            outcome: *outcome,
                        });
                    }
                    PendingUpstreamMetric::OverflowRcode(rcode) => {
                        pending.push(PendingUpstreamMetric::OverflowRcode(*rcode));
                    }
                }
            }
            if pending.len() >= UPSTREAM_BATCH_FLUSH_THRESHOLD {
                batch_to_flush = Some(std::mem::take(&mut *pending));
            }
        }
        if let Some(batch) = batch_to_flush {
            self.lock_metrics().apply_pending(batch);
        }
    }

    fn flush_pending_upstreams(&self) {
        let mut drained = Vec::new();
        for shard in self.shards.iter() {
            let mut pending = shard
                .pending_upstreams
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !pending.is_empty() {
                drained.append(&mut *pending);
            }
        }
        if !drained.is_empty() {
            self.lock_metrics().apply_pending(drained);
        }
    }

    fn record_metrics_lockfree(&self, observation: &TerminalObservation) {
        let shard = &self.shards[current_shard_index()];
        match observation.outcome {
            QueryTerminalOutcome::SendSucceeded => {
                shard.send_succeeded_total.fetch_add(1, Ordering::Relaxed);
            }
            QueryTerminalOutcome::SendFailed => {
                shard.send_failed_total.fetch_add(1, Ordering::Relaxed);
            }
            QueryTerminalOutcome::Canceled => {
                shard.canceled_total.fetch_add(1, Ordering::Relaxed);
            }
            QueryTerminalOutcome::NoResponse => {
                shard.no_response_total.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut overflow_rcode = None;
        if let ResponseState::Dns { rcode, .. } = &observation.response {
            let slot = usize::from(*rcode);
            if slot < RCODE_INLINE_SLOTS {
                shard.rcode_totals[slot].fetch_add(1, Ordering::Relaxed);
            } else {
                overflow_rcode = Some(*rcode);
            }
        }
        match observation.cache_status {
            CacheStatus::Undetermined => {
                shard
                    .cache_undetermined_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            CacheStatus::NotApplicable => {
                shard
                    .cache_not_applicable_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            CacheStatus::Hit => {
                shard.cache_hits_total.fetch_add(1, Ordering::Relaxed);
            }
            CacheStatus::Miss => {
                shard.cache_misses_total.fetch_add(1, Ordering::Relaxed);
            }
        }
        shard.observe_duration(observation.elapsed);

        let metric_attempts = observation.upstream_attempts.metric_attempts();
        let upstream_attempts = observation.upstream_attempts.as_slice();
        if overflow_rcode.is_some() || !metric_attempts.is_empty() || !upstream_attempts.is_empty()
        {
            let mut batch_to_flush = None;
            {
                let mut pending = shard
                    .pending_upstreams
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(rcode) = overflow_rcode {
                    pending.push(PendingUpstreamMetric::OverflowRcode(rcode));
                }
                if metric_attempts.is_empty() {
                    for attempt in upstream_attempts {
                        pending.push(PendingUpstreamMetric::ByName {
                            upstream: attempt.upstream.clone(),
                            outcome: attempt.outcome,
                        });
                    }
                } else {
                    for attempt in metric_attempts {
                        pending.push(PendingUpstreamMetric::ByKey(*attempt));
                    }
                }
                if pending.len() >= UPSTREAM_BATCH_FLUSH_THRESHOLD {
                    batch_to_flush = Some(std::mem::take(&mut *pending));
                }
            }
            if let Some(batch) = batch_to_flush {
                self.lock_metrics().apply_pending(batch);
            }
        }

        shard.completed_total.fetch_add(1, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn record_terminal_compact(
        &self,
        observation: TerminalObservation,
        make_audit_record: impl FnOnce(TerminalObservation) -> (AuditRecord, AuditResponse),
    ) {
        self.record_terminal_on_listener(observation, true, make_audit_record);
    }

    #[cfg_attr(not(test), allow(dead_code))] // Listener terminalization is wired in Slice 2.
    pub(crate) fn record_terminal(
        &self,
        observation: TerminalObservation,
        make_audit_record: impl FnOnce(TerminalObservation) -> AuditRecord,
    ) {
        self.record_terminal_on_listener(observation, true, |observation| {
            let mut record = make_audit_record(observation);
            let response = AuditResponse::from_details(std::mem::replace(
                &mut record.response_details,
                ResponseDetails::no_response(),
            ));
            (record, response)
        });
    }

    fn record_terminal_on_listener(
        &self,
        observation: TerminalObservation,
        listener_audit: bool,
        make_audit_record: impl FnOnce(TerminalObservation) -> (AuditRecord, AuditResponse),
    ) {
        self.record_terminal_pending(observation, listener_audit, |observation| {
            let (mut record, response) = make_audit_record(observation);
            let qname = PendingQname::Rendered(std::mem::take(&mut record.qname));
            PendingAuditEvent {
                order_at: Instant::now(),
                record,
                qname,
                response,
            }
        });
    }

    fn record_terminal_pending(
        &self,
        observation: TerminalObservation,
        listener_audit: bool,
        make_event: impl FnOnce(TerminalObservation) -> PendingAuditEvent,
    ) {
        self.record_metrics_lockfree(&observation);
        if listener_audit
            && self.capturing.load(Ordering::Acquire)
            && self.audit_capacity.load(Ordering::Relaxed) > 0
        {
            self.ensure_audit_worker_started();
            self.audit.enqueue(make_event(observation));
        }
    }

    pub(crate) fn start_capture(&self) -> bool {
        let _guard = self
            .capture_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.audit_enabled.load(Ordering::Acquire) {
            return false;
        }
        self.capturing.store(true, Ordering::Release);
        true
    }

    pub(crate) fn stop_capture(&self) -> bool {
        let _guard = self
            .capture_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.audit_enabled.load(Ordering::Acquire) {
            return false;
        }
        self.capturing.store(false, Ordering::Release);
        true
    }

    pub(crate) fn clear_audit(&self) {
        {
            let worker = self
                .worker_handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if worker.is_none() {
                let dropped = {
                    let mut store = self.audit.lock_store();
                    store.audit_elapsed_micros = 0;
                    store.evicted_total = 0;
                    (
                        std::mem::take(&mut store.audit_records),
                        std::mem::take(&mut store.slowest_records),
                        std::mem::take(&mut store.retention),
                    )
                };
                drop(dropped);
                crate::memory::release_free_memory();
                return;
            }
        }
        self.audit.run_op(AuditOp::Clear);
    }

    pub(crate) fn set_audit_capacity(&self, capacity: usize) {
        self.audit_capacity.store(capacity, Ordering::Release);
        {
            let worker = self
                .worker_handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if worker.is_none() {
                let dropped = {
                    let mut store = self.audit.lock_store();
                    store.audit_capacity = capacity;
                    store.audit_elapsed_micros = 0;
                    store.evicted_total = 0;
                    (
                        std::mem::take(&mut store.audit_records),
                        std::mem::take(&mut store.slowest_records),
                        std::mem::take(&mut store.retention),
                    )
                };
                drop(dropped);
                crate::memory::release_free_memory();
                return;
            }
        }
        self.audit.run_op(AuditOp::SetCapacity(capacity));
    }

    pub(crate) fn audit_capacity(&self) -> usize {
        self.audit_capacity.load(Ordering::Acquire)
    }

    pub(crate) fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn audit_capturing(&self) -> bool {
        self.capturing.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn audit_ring_capacity(&self) -> usize {
        self.audit.sync();
        self.audit.lock_store().audit_records.capacity()
    }

    #[cfg(test)]
    pub(crate) fn try_admit(
        self: &std::sync::Arc<Self>,
        client_addr: SocketAddr,
        transport: QueryTransport,
        question: &atomdns_dns_core::QuestionInfo,
        cancellation: TransportCancellation,
    ) -> Result<AdmittedQueryGuard, AdmissionError> {
        self.try_admit_on_listener(true, client_addr, transport, question, cancellation)
    }

    pub(crate) fn try_admit_on_listener(
        self: &std::sync::Arc<Self>,
        listener_audit: bool,
        client_addr: SocketAddr,
        transport: QueryTransport,
        question: &atomdns_dns_core::QuestionInfo,
        cancellation: TransportCancellation,
    ) -> Result<AdmittedQueryGuard, AdmissionError> {
        let enabled = listener_audit && self.audit_enabled.load(Ordering::Relaxed);
        let admitted_at = Instant::now();
        // A running diagnostic capture traces the queries of audit listeners even while
        // the audit collection itself is off, as the reference's trace mark does.
        let traced = listener_audit && crate::capture::hint();
        let need_context = enabled || traced;
        let audit_context = if need_context {
            let trace_id = self.request_ids.allocate_fast()?;
            Some(AuditContext {
                timestamp: self.audit_clock.now(),
                client_addr,
                transport,
                qname: PendingQname::from_wire(&question.qname_wire),
                qtype: question.qtype,
                qclass: question.qclass,
                trace_id,
            })
        } else {
            None
        };
        let mut execution_checkpoint = ExecutionCheckpoint::new(need_context);
        if let Some(context) = audit_context.as_ref().filter(|_| traced) {
            let trace_id = context.trace_id.to_string();
            execution_checkpoint.capture_trace_id = Some(Rc::from(trace_id.as_str()));
            execution_checkpoint.step_trace = Some(Rc::new(QueryTrace { trace_id }));
        }
        self.admit_query();
        Ok(AdmittedQueryGuard {
            observer: std::sync::Arc::clone(self),
            admitted_at,
            audit_context,
            audit: enabled,
            cancellation,
            execution_checkpoint,
            completed_observation: None,
            finalized: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn admit(
        self: &std::sync::Arc<Self>,
        client_addr: SocketAddr,
        transport: QueryTransport,
        question: &atomdns_dns_core::QuestionInfo,
        cancellation: TransportCancellation,
    ) -> AdmittedQueryGuard {
        self.try_admit(client_addr, transport, question, cancellation)
            .expect("test request ID allocation")
    }

    pub(crate) fn enable_snapshot_audit(&self, config: &crate::config::CompiledConfig) {
        if config
            .listeners
            .iter()
            .any(|listener| listener.enable_audit)
        {
            let _guard = self
                .capture_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !self.audit_enabled.swap(true, Ordering::AcqRel) {
                self.capturing.store(true, Ordering::Release);
            }
        }
    }

    pub(crate) fn register_generation(
        &self,
        config: &crate::config::CompiledConfig,
    ) -> Vec<String> {
        let mut metrics = self.lock_metrics();
        let mut added = Vec::new();
        for invocation in &config.forward_invocations {
            let definition = &config.forward_definitions[invocation.definition];
            for &entry in &invocation.entries {
                let identity = &definition.entries[entry].identity;
                if !metrics.forward_attempts_by_upstream.contains_key(identity) {
                    added.push(identity.clone());
                    metrics
                        .forward_attempts_by_upstream
                        .insert(identity.clone(), UpstreamAttemptMetricsSnapshot::default());
                }
                metrics.metric_identities.insert(
                    (config.generation, invocation.executable, entry),
                    Arc::from(identity.as_str()),
                );
            }
        }
        added
    }

    pub(crate) fn discard_generation(&self, generation: u64, added: &[String]) {
        self.retire_generation(generation);
        let mut metrics = self.lock_metrics();
        for identity in added {
            if !metrics
                .metric_identities
                .values()
                .any(|value| value.as_ref() == identity)
                && metrics.forward_attempts_by_upstream.get(identity)
                    == Some(&UpstreamAttemptMetricsSnapshot::default())
            {
                metrics.forward_attempts_by_upstream.remove(identity);
            }
        }
    }

    pub(crate) fn retire_generation(&self, generation: u64) {
        self.flush_pending_upstreams();
        self.lock_metrics()
            .metric_identities
            .retain(|(owner, _, _), _| *owner != generation);
    }

    pub(crate) fn record_background_attempts(&self, attempts: &UpstreamAttemptList) {
        let metric_attempts = attempts.metric_attempts();
        if metric_attempts.is_empty() {
            return;
        }
        let shard = &self.shards[current_shard_index()];
        let items: Vec<PendingUpstreamMetric> = metric_attempts
            .iter()
            .copied()
            .map(PendingUpstreamMetric::ByKey)
            .collect();
        self.push_pending_upstreams(shard, &items);
    }

    #[inline]
    pub(crate) fn begin_send_commit(&self) -> SendCommitGuard<'_> {
        let shard = current_shard_index();
        self.shards[shard].sending.fetch_add(1, Ordering::AcqRel);
        SendCommitGuard {
            observer: self,
            shard,
        }
    }

    fn wait_send_commits(&self) {
        let mut spins = 0_u32;
        let mut deadline: Option<Instant> = None;
        loop {
            let mut active = 0_usize;
            for shard in self.shards.iter() {
                active += shard.sending.load(Ordering::Acquire);
            }
            if active == 0 {
                return;
            }
            spins += 1;
            if spins < 32 {
                std::hint::spin_loop();
            } else {
                let limit =
                    *deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(5));
                if Instant::now() >= limit {
                    return;
                }
                std::thread::yield_now();
            }
        }
    }

    pub(crate) fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.wait_send_commits();
        // Read completed_total (Acquire) before admitted_total (Acquire) so
        // cross-shard admission -> completion never underflows in_flight, and
        // detail counters + pending upstream batches written before Release
        // completed_total are guaranteed visible below.
        let mut completed_total = 0_u64;
        for shard in self.shards.iter() {
            completed_total =
                completed_total.saturating_add(shard.completed_total.load(Ordering::Acquire));
        }
        let mut admitted_sum = 0_u64;
        for shard in self.shards.iter() {
            admitted_sum =
                admitted_sum.saturating_add(shard.admitted_total.load(Ordering::Acquire));
        }
        let in_flight = admitted_sum.saturating_sub(completed_total);

        let mut malformed_total = 0_u64;
        let mut send_succeeded_total = 0_u64;
        let mut send_failed_total = 0_u64;
        let mut canceled_total = 0_u64;
        let mut no_response_total = 0_u64;
        let mut cache_hits_total = 0_u64;
        let mut cache_misses_total = 0_u64;
        let mut cache_not_applicable_total = 0_u64;
        let mut cache_undetermined_total = 0_u64;
        let mut inline_rcodes = [0_u64; RCODE_INLINE_SLOTS];
        let mut duration_buckets = [0_u64; DURATION_HISTOGRAM_BUCKET_COUNT];
        let mut duration_count = 0_u64;
        let mut duration_sum_micros = 0_u128;

        for shard in self.shards.iter() {
            malformed_total =
                malformed_total.saturating_add(shard.malformed_total.load(Ordering::Relaxed));
            send_succeeded_total = send_succeeded_total
                .saturating_add(shard.send_succeeded_total.load(Ordering::Relaxed));
            send_failed_total =
                send_failed_total.saturating_add(shard.send_failed_total.load(Ordering::Relaxed));
            canceled_total =
                canceled_total.saturating_add(shard.canceled_total.load(Ordering::Relaxed));
            no_response_total =
                no_response_total.saturating_add(shard.no_response_total.load(Ordering::Relaxed));
            cache_hits_total =
                cache_hits_total.saturating_add(shard.cache_hits_total.load(Ordering::Relaxed));
            cache_misses_total =
                cache_misses_total.saturating_add(shard.cache_misses_total.load(Ordering::Relaxed));
            cache_not_applicable_total = cache_not_applicable_total
                .saturating_add(shard.cache_not_applicable_total.load(Ordering::Relaxed));
            cache_undetermined_total = cache_undetermined_total
                .saturating_add(shard.cache_undetermined_total.load(Ordering::Relaxed));
            for (slot, counter) in inline_rcodes.iter_mut().zip(shard.rcode_totals.iter()) {
                *slot = slot.saturating_add(counter.load(Ordering::Relaxed));
            }
            for (slot, counter) in duration_buckets
                .iter_mut()
                .zip(shard.duration_buckets.iter())
            {
                *slot = slot.saturating_add(counter.load(Ordering::Relaxed));
            }
            duration_count =
                duration_count.saturating_add(shard.duration_count.load(Ordering::Relaxed));
            let lo = u128::from(shard.duration_sum_micros_lo.load(Ordering::Relaxed));
            let hi = u128::from(shard.duration_sum_micros_hi.load(Ordering::Relaxed));
            duration_sum_micros = duration_sum_micros
                .saturating_add(lo)
                .saturating_add(hi << 64);
        }

        self.flush_pending_upstreams();
        let metrics = self.lock_metrics();
        let mut response_code_totals = metrics.response_code_overflow.clone();
        for (rcode, count) in inline_rcodes.into_iter().enumerate() {
            if count > 0 {
                let code = u16::try_from(rcode).expect("inline rcode fits u16");
                response_code_totals.insert(code, count);
            }
        }
        MetricsSnapshot {
            admitted_total: completed_total.saturating_add(in_flight),
            completed_total,
            in_flight,
            malformed_total,
            send_succeeded_total,
            send_failed_total,
            canceled_total,
            no_response_total,
            response_code_totals,
            cache_hits_total,
            cache_misses_total,
            cache_not_applicable_total,
            cache_undetermined_total,
            forward_attempts_by_upstream: metrics.forward_attempts_by_upstream.clone(),
            unknown_forward_attempts_total: metrics.unknown_forward_attempts_total,
            audit_dropped_total: self.audit.dropped_total(),
            duration: build_duration_histogram_snapshot(
                &duration_buckets,
                duration_count,
                duration_sum_micros,
            ),
        }
    }

    pub(crate) fn audit_snapshot(&self) -> AuditSnapshot {
        self.wait_send_commits();
        self.audit.sync();
        let store = self.audit.lock_store();
        AuditSnapshot {
            records: store
                .audit_records
                .iter()
                .map(|record| record.expand())
                .collect(),
            evicted_total: store.evicted_total,
        }
    }

    pub(crate) fn audit_read_snapshot(&self) -> Result<AuditReadSnapshot, ()> {
        self.wait_send_commits();
        self.audit.sync();
        let store = self.audit.lock_store();
        let mut records = Vec::new();
        records
            .try_reserve(store.audit_records.len())
            .map_err(|_| ())?;
        records.extend(store.audit_records.iter().cloned());
        let mut slowest = Vec::new();
        slowest
            .try_reserve(store.slowest_records.len())
            .map_err(|_| ())?;
        slowest.extend(store.slowest_records.iter().cloned());
        Ok(AuditReadSnapshot { records, slowest })
    }

    pub(crate) fn audit_stats_snapshot(&self) -> AuditStatsSnapshot {
        self.wait_send_commits();
        self.audit.sync();
        let store = self.audit.lock_store();
        AuditStatsSnapshot {
            total_queries: store.audit_records.len(),
            elapsed_micros: store.audit_elapsed_micros,
        }
    }

    pub(crate) fn audit_timing_snapshot(&self) -> Vec<AuditTimingSnapshot> {
        self.wait_send_commits();
        self.audit.sync();
        // One coherent ring generation. Timings are a read-side projection,
        // rather than a second permanently retained copy of every row.
        self.audit
            .lock_store()
            .audit_records
            .iter()
            .map(|record| AuditTimingSnapshot {
                timestamp: record.timestamp(),
                elapsed: record.elapsed(),
            })
            .collect()
    }

    fn lock_metrics(&self) -> std::sync::MutexGuard<'_, MetricsState> {
        self.metrics_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

struct AuditContext {
    timestamp: SystemTime,
    client_addr: SocketAddr,
    transport: QueryTransport,
    qname: PendingQname,
    qtype: u16,
    qclass: u16,
    trace_id: TraceId,
}

/// Finalizes one admitted request. Dropping an unfinished request records one
/// canceled terminal event if its cancellation scope fired, or a no-response
/// event for another unwind path.
pub(crate) struct AdmittedQueryGuard {
    observer: std::sync::Arc<QueryObserver>,
    admitted_at: Instant,
    audit_context: Option<AuditContext>,
    /// Whether the audit collection takes this query (the context may exist
    /// only for a diagnostic capture).
    audit: bool,
    cancellation: TransportCancellation,
    execution_checkpoint: ExecutionCheckpoint,
    completed_observation: Option<TerminalObservation>,
    finalized: bool,
}

impl AdmittedQueryGuard {
    pub(crate) fn execution_checkpoint(&mut self) -> &mut ExecutionCheckpoint {
        &mut self.execution_checkpoint
    }

    /// Makes `cancellation` the token that decides whether this query ended
    /// canceled, for a query that moves on with a token of its own.
    pub(crate) fn replace_cancellation(&mut self, cancellation: TransportCancellation) {
        self.cancellation = cancellation;
    }

    pub(crate) fn capture_execution(&mut self, observation: TerminalObservation) {
        self.completed_observation = Some(observation);
    }

    pub(crate) fn finish(mut self, outcome: QueryTerminalOutcome) {
        let mut observation = self
            .completed_observation
            .take()
            .expect("terminal query must carry completed execution facts");
        observation.outcome = outcome;
        observation.elapsed = self.admitted_at.elapsed();
        self.record(observation);
    }

    fn record(&mut self, observation: TerminalObservation) {
        self.finalized = true;
        let audit_context = self.audit_context.take();
        if crate::capture::hint()
            && let Some(context) = &audit_context
        {
            capture_query_line(context, &observation);
        }
        let enabled = self.audit;
        let order_at = self.admitted_at;
        self.observer
            .record_terminal_pending(observation, enabled, |observation| {
                let context = audit_context.expect("audit context exists when capture is enabled");
                let derived_final_upstream = match &observation.response {
                    ResponseState::Dns {
                        source: ResponseSource::Upstream(upstream),
                        ..
                    } => Some(upstream.clone()),
                    ResponseState::Dns { .. } | ResponseState::NoResponse => None,
                };
                let final_upstream = observation.final_upstream.or(derived_final_upstream);
                let response = observation.response_details;
                PendingAuditEvent {
                    order_at,
                    record: AuditRecord {
                        timestamp: context.timestamp,
                        client_addr: context.client_addr,
                        transport: context.transport,
                        qname: String::new(),
                        qtype: context.qtype,
                        qclass: context.qclass,
                        trace_id: context.trace_id,
                        elapsed: observation.elapsed,
                        terminal_outcome: observation.outcome,
                        response: observation.response,
                        response_details: ResponseDetails::no_response(),
                        cache_status: observation.cache_status,
                        final_sequence: observation.final_sequence,
                        matched_group: observation.matched_group,
                        domain_set: observation.domain_set,
                        effective_tag: observation.effective_tag,
                        matched_rule_source: observation.matched_rule_source,
                        final_upstream,
                        upstream_targets: observation.upstream_targets,
                        selected_upstream: observation.selected_upstream,
                        upstream_attempts: observation.upstream_attempts.into_vec(),
                        upstream_diagnostics: observation.upstream_diagnostics,
                        failure_provenance: observation.failure_provenance,
                    },
                    qname: context.qname,
                    response,
                }
            });
    }
}

impl Drop for AdmittedQueryGuard {
    fn drop(&mut self) {
        if !self.finalized {
            let canceled = self.cancellation.is_cancelled();
            let outcome = if canceled {
                QueryTerminalOutcome::Canceled
            } else {
                QueryTerminalOutcome::NoResponse
            };
            let mut observation = self.completed_observation.take().unwrap_or_else(|| {
                self.execution_checkpoint.terminal_observation(
                    outcome,
                    canceled,
                    self.admitted_at.elapsed(),
                )
            });
            observation.outcome = outcome;
            observation.elapsed = self.admitted_at.elapsed();
            self.record(observation);
        }
    }
}

/// The step trace of one audited query during a diagnostic capture: a debug line per named
/// matcher evaluation and per rule action, with the reference's messages and field names
/// (`dns query flows through matcher` / `... plugin`), under the same `trace_id` as the
/// query's summary line. Like the summary line they go to the capture buffer only.
#[derive(Debug)]
struct QueryTrace {
    trace_id: String,
}

impl atomdns_sequence_core::StepTrace for QueryTrace {
    fn matcher(
        &self,
        sequence: &str,
        name: &str,
        matched: bool,
        state: &atomdns_sequence_core::ExecutionState,
    ) {
        use crate::capture::Field;
        let qname = render_qname(&state.query.question.qname_wire);
        crate::capture::record(
            sequence,
            "dns query flows through matcher",
            &[
                ("trace_id", Field::Str(&self.trace_id)),
                ("domain", Field::Str(qname.trim_end_matches('.'))),
                ("matcher_name", Field::Str(name)),
                ("match_result", Field::Bool(matched)),
            ],
        );
    }

    fn plugin(&self, sequence: &str, name: &str, state: &atomdns_sequence_core::ExecutionState) {
        use crate::capture::Field;
        let qname = render_qname(&state.query.question.qname_wire);
        crate::capture::record(
            sequence,
            "dns query flows through plugin",
            &[
                ("trace_id", Field::Str(&self.trace_id)),
                ("query_id", Field::Uint(u64::from(state.query.header.id))),
                ("domain", Field::Str(qname.trim_end_matches('.'))),
                ("plugin_name", Field::Str(name)),
            ],
        );
    }
}

/// While a diagnostic capture runs, one debug line per audited query: the
/// counterpart of the reference's per-query trace, at query granularity. It goes to
/// the capture buffer only, so the DNS thread does no file I/O for it.
fn capture_query_line(context: &AuditContext, observation: &TerminalObservation) {
    use crate::capture::Field;
    let trace_id = context.trace_id.to_string();
    let client = context.client_addr.to_string();
    let qname = context.qname.render_string();
    let transport = format!("{:?}", context.transport).to_lowercase();
    let outcome = format!("{:?}", observation.outcome);
    let cache = format!("{:?}", observation.cache_status).to_lowercase();
    let failure = observation
        .failure_provenance
        .as_ref()
        .map(|failure| format!("{failure:?}"));
    let upstream = observation
        .final_upstream
        .as_deref()
        .or(observation.selected_upstream.as_deref());
    let mut fields = vec![
        ("trace_id", Field::Str(&trace_id)),
        ("domain", Field::Str(qname.trim_end_matches('.'))),
        ("qtype", Field::Uint(u64::from(context.qtype))),
        ("client", Field::Str(&client)),
        ("transport", Field::Str(&transport)),
        ("outcome", Field::Str(&outcome)),
        ("cache", Field::Str(&cache)),
        (
            "elapsed_ms",
            Field::Uint(u64::try_from(observation.elapsed.as_millis()).unwrap_or(u64::MAX)),
        ),
    ];
    if let ResponseState::Dns { rcode, .. } = &observation.response {
        fields.push(("rcode", Field::Uint(u64::from(*rcode))));
    }
    for (key, value) in [
        ("route", observation.final_sequence.as_deref()),
        ("matched_group", observation.matched_group.as_deref()),
        ("domain_set", observation.domain_set.as_deref()),
        ("upstream", upstream),
        ("failure", failure.as_deref()),
    ] {
        if let Some(value) = value {
            fields.push((key, Field::Str(value)));
        }
    }
    crate::capture::record("query", "dns query completed", &fields);
}

pub(crate) fn render_qname(wire: &[u8]) -> String {
    fn labels(mut wire: &[u8]) -> impl Iterator<Item = &[u8]> {
        std::iter::from_fn(move || {
            let (&length, rest) = wire.split_first()?;
            if length == 0 {
                return None;
            }
            let label = rest.get(..usize::from(length))?;
            wire = &rest[usize::from(length)..];
            Some(label)
        })
    }

    // Two bounded passes over an already parsed DNS name avoid allocating a
    // string per label, a label vector, join output and formatted escapes.
    let length = labels(wire)
        .map(|label| {
            1 + label
                .iter()
                .map(|byte| match *byte {
                    b'.' | b'\\' => 2,
                    0x21..=0x7e => 1,
                    _ => 4,
                })
                .sum::<usize>()
        })
        .sum::<usize>()
        .max(1);
    let mut rendered = String::with_capacity(length);
    for label in labels(wire) {
        for byte in label {
            match *byte {
                b'.' => rendered.push_str("\\."),
                b'\\' => rendered.push_str("\\\\"),
                0x21..=0x7e => rendered.push(char::from(*byte)),
                _ => {
                    rendered.push('\\');
                    rendered.push(char::from(b'0' + byte / 100));
                    rendered.push(char::from(b'0' + (byte / 10) % 10));
                    rendered.push(char::from(b'0' + byte % 10));
                }
            }
        }
        rendered.push('.');
    }
    if rendered.is_empty() {
        rendered.push('.');
    }
    rendered
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::net::SocketAddr;
    use std::rc::Rc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, SystemTime};

    use atomdns_upstream_core::TransportCancellation;

    use super::{
        AuditRecord, CacheStatus, FailureProvenance, INITIAL_AUDIT_RECORD_CAPACITY,
        LocalFailureKind, MAX_NATIVE_REQUEST_ID, NativeRequestIdAllocator, QueryObserver,
        QueryTerminalOutcome, QueryTransport, ResponseDetails, ResponseSource, ResponseState,
        TerminalObservation, TraceId, UpstreamAttemptList, UpstreamAttemptOutcome,
        UpstreamAttemptRecord, UpstreamAttemptTracker, UpstreamTransport,
    };

    fn observer(audit_enabled: bool, capacity: usize) -> QueryObserver {
        QueryObserver::new(
            audit_enabled,
            ["route-a".to_owned(), "route-b".to_owned()],
            capacity,
        )
    }

    #[test]
    fn compact_retention_round_trips_complete_records_without_losing_optional_values() {
        let mut original = audit_record(observation(Duration::from_micros(123)), "a.example.");
        original.domain_set = Some("".into());
        original.matched_rule_source = Some("provider:名单".into());
        original.failure_provenance = Some(FailureProvenance::UpstreamTimeout {
            upstream: "route-b".into(),
        });
        original.response_details.answers = vec![super::AuditAnswer {
            rrtype: 65000,
            ttl: 42,
            data: "arbitrary \\000 raw data".to_owned(),
        }];
        original.response_details.answer_decode_error = Some("decode detail".to_owned());
        let mut retention = super::retention::AuditRetention::default();
        let retained = retention.retain(original.clone());
        assert_eq!(retained.expand(), original);
        assert!(std::mem::size_of_val(&retained) <= 160);
    }

    #[test]
    fn compact_ring_keeps_concurrent_canceled_records_and_releases_cleared_snapshots() {
        let observer = std::sync::Arc::new(observer(true, 4));
        let threads: Vec<_> = (0..4)
            .map(|worker| {
                let observer = std::sync::Arc::clone(&observer);
                std::thread::spawn(move || {
                    for index in 0..128 {
                        observer.admit_query();
                        let mut event = observation(Duration::from_micros(index));
                        event.outcome = QueryTerminalOutcome::Canceled;
                        observer.record_terminal(event, |event| {
                            let mut record =
                                audit_record(event, &format!("{worker}-{index}.example."));
                            record.final_sequence =
                                Some(format!("generation-{}", index / 8).into());
                            record
                        });
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.completed_total, 512);
        assert_eq!(metrics.in_flight, 0);
        let snapshot = observer.audit_read_snapshot().unwrap();
        assert_eq!(snapshot.records.len(), 4);
        assert_eq!(observer.audit_snapshot().evicted_total, 508);
        assert!(
            snapshot
                .records
                .iter()
                .all(|record| record.common().terminal_outcome == QueryTerminalOutcome::Canceled)
        );
        let template = std::sync::Arc::downgrade(snapshot.records[0].template_arc());
        observer.set_audit_capacity(0);
        assert!(observer.audit_snapshot().records.is_empty());
        assert!(template.upgrade().is_some());
        drop(snapshot);
        assert!(template.upgrade().is_none());
    }

    #[test]
    fn shared_compact_response_drops_after_clear_and_snapshot_release() {
        let observer = observer(true, 4);
        let compact = super::AuditResponse::Compact(super::CompactResponse {
            rcode: 0,
            flags_and_status: super::FLAG_RA,
            payload: super::CompactPayload::SingleAaaa {
                ttl: 60,
                ip: [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7],
            },
        });
        for index in 0..2 {
            observer.admit_query();
            let mut event = observation(Duration::from_micros(50));
            event.response_details = compact.clone();
            let response = event.response_details.clone();
            observer.record_terminal_on_listener(event, true, |event| {
                (
                    audit_record(event, &format!("aaaa-{index}.example.")),
                    response,
                )
            });
        }
        let snapshot = observer.audit_read_snapshot().unwrap();
        assert_eq!(snapshot.records.len(), 2);
        let super::RetainedResponse::Shared(first) = snapshot.records[0].response() else {
            panic!("expected shared compact response for AAAA");
        };
        let super::RetainedResponse::Shared(second) = snapshot.records[1].response() else {
            panic!("expected shared compact response for AAAA");
        };
        assert!(std::sync::Arc::ptr_eq(first, second));
        let weak = std::sync::Arc::downgrade(first);
        observer.clear_audit();
        assert!(weak.upgrade().is_some());
        drop(snapshot);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn timing_projection_tracks_eviction_and_survives_clear_as_a_snapshot() {
        let observer = observer(true, 2);
        for (stamp, micros) in [(30, 11), (10, 22), (20, 33)] {
            observer.admit_query();
            observer.record_terminal(observation(Duration::from_micros(micros)), |event| {
                let mut record = audit_record(event, "time.example.");
                record.timestamp = SystemTime::UNIX_EPOCH + Duration::from_secs(stamp);
                record
            });
        }
        let snapshot = observer.audit_timing_snapshot();
        assert_eq!(snapshot.len(), 2);
        for (row, (stamp, micros)) in snapshot.iter().zip([(10, 22), (20, 33)]) {
            assert_eq!(
                row.timestamp,
                SystemTime::UNIX_EPOCH + Duration::from_secs(stamp)
            );
            assert_eq!(row.elapsed, Duration::from_micros(micros));
        }
        assert_eq!(observer.audit_stats_snapshot().elapsed_micros, 55);
        observer.clear_audit();
        assert!(observer.audit_timing_snapshot().is_empty());
        assert_eq!(observer.audit_stats_snapshot().elapsed_micros, 0);
        assert_eq!(snapshot[0].elapsed, Duration::from_micros(22));
        observer.set_audit_capacity(0);
        observer.admit_query();
        observer.record_terminal(observation(Duration::from_micros(44)), |event| {
            audit_record(event, "ignored.example.")
        });
        assert!(observer.audit_timing_snapshot().is_empty());
        assert_eq!(observer.metrics_snapshot().completed_total, 4);
    }

    #[test]
    fn native_request_ids_are_fixed_width_and_fail_closed_at_counter_exhaustion() {
        let allocator = NativeRequestIdAllocator::from_nonce([0xab; 16]);
        assert_eq!(
            allocator.allocate().expect("first request id").to_string(),
            "n-abababababababababababababababab-0000000000000001"
        );
        allocator
            .next
            .store(MAX_NATIVE_REQUEST_ID, Ordering::SeqCst);
        assert!(allocator.allocate().is_ok());
        assert!(allocator.allocate().is_err());
    }

    #[test]
    fn trace_ids_keep_their_text_and_text_order() {
        let native = "n-00ab0000000000000000000000000001-00000000000000ff";
        let parsed = TraceId::from(native);
        assert_eq!(
            parsed,
            TraceId::Native {
                nonce: 0x00ab_0000_0000_0000_0000_0000_0000_0001,
                counter: 0xff
            }
        );
        assert_eq!(parsed.to_string(), native);
        for text in [
            "",
            "t-1",
            "n-00ab0000000000000000000000000001-ff",
            "n-00AB0000000000000000000000000001-00000000000000ff",
        ] {
            assert_eq!(TraceId::from(text), TraceId::Text(text.to_owned()));
            assert_eq!(TraceId::from(text).to_string(), text);
        }

        let mut ids: Vec<TraceId> = [
            "n-00000000000000000000000000000002-0000000000000000",
            "t-1",
            "n-00000000000000000000000000000001-0000000000000010",
            "a",
            "n-00000000000000000000000000000001-000000000000000f",
            "n-",
        ]
        .into_iter()
        .map(TraceId::from)
        .collect();
        let mut texts: Vec<String> = ids.iter().map(ToString::to_string).collect();
        ids.sort();
        texts.sort();
        assert_eq!(
            ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
            texts
        );
        let native = TraceId::Native {
            nonce: 0,
            counter: 1,
        };
        let text = TraceId::Text(native.to_string());
        assert_ne!(native, text);
        assert_ne!(native.cmp(&text), std::cmp::Ordering::Equal);
    }

    #[test]
    fn runtime_capture_defaults_on_and_static_gate_cannot_be_overridden() {
        let enabled = observer(true, 2);
        assert!(enabled.audit_capturing());
        assert!(enabled.stop_capture());
        assert!(!enabled.audit_capturing());
        assert!(enabled.start_capture());
        assert!(enabled.audit_capturing());

        let disabled = observer(false, 2);
        assert!(!disabled.audit_capturing());
        assert!(!disabled.start_capture());
        assert!(!disabled.stop_capture());
        assert!(!disabled.audit_capturing());
    }

    #[test]
    fn checkpoint_shared_ledger_survives_dropped_active_multi_leg() {
        let mut checkpoint = super::ExecutionCheckpoint::new(true);
        checkpoint.begin_attempt_ledger();
        let shared = checkpoint.attempt_ledger_handle();
        let slots = (0..3)
            .map(|entry_index| shared.borrow_mut().start(entry_index))
            .collect::<Vec<_>>();
        let entered = Rc::new(Cell::new(0_usize));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let mut tasks = Vec::new();
            for (offset, slot) in slots.iter().copied().enumerate() {
                let shared = Rc::clone(&shared);
                let entered = Rc::clone(&entered);
                tasks.push(tokio::task::spawn_local(async move {
                    let mut tracker =
                        UpstreamAttemptTracker::new(shared, slot, TransportCancellation::new());
                    tracker.phase(
                        Some(
                            format!("127.0.0.{}:15453", offset + 1)
                                .parse()
                                .expect("peer"),
                        ),
                        Some(UpstreamTransport::Udp),
                    );
                    entered.set(entered.get() + 1);
                    std::future::pending::<()>().await;
                }));
            }
            while entered.get() != slots.len() {
                tokio::task::yield_now().await;
            }
            for task in tasks {
                task.abort();
                let _ = task.await;
            }
        }));

        let snapshot = checkpoint.attempt_ledger_snapshot();
        assert_eq!(snapshot.slots().len(), 3);
        for (offset, slot) in snapshot.slots().iter().enumerate() {
            assert_eq!(slot.entry_index, offset);
            assert_eq!(slot.transport, Some(UpstreamTransport::Udp));
            assert_eq!(slot.outcome, Some(UpstreamAttemptOutcome::Interrupted));
            assert_eq!(
                slot.peer,
                Some(
                    format!("127.0.0.{}:15453", offset + 1)
                        .parse()
                        .expect("peer")
                )
            );
        }

        shared.borrow_mut().finish(
            slots[0],
            None,
            Some(UpstreamTransport::Tcp),
            UpstreamAttemptOutcome::Response,
        );
        assert_eq!(
            checkpoint.attempt_ledger_snapshot().slots()[0].outcome,
            Some(UpstreamAttemptOutcome::Interrupted)
        );
    }

    #[test]
    fn terminal_capture_uses_the_runtime_state_at_terminalization() {
        let observer = std::sync::Arc::new(observer(true, 4));
        let question = atomdns_dns_core::QuestionInfo {
            qname_wire: vec![3, b'o', b'l', b'd', 0],
            qtype: 1,
            qclass: 1,
        };
        let first = observer.admit(
            "192.0.2.10:53000".parse().expect("client"),
            QueryTransport::Udp,
            &question,
            TransportCancellation::new(),
        );
        observer.stop_capture();
        drop(first);
        assert!(observer.audit_snapshot().records.is_empty());

        let second = observer.admit(
            "192.0.2.11:53000".parse().expect("client"),
            QueryTransport::Udp,
            &question,
            TransportCancellation::new(),
        );
        observer.start_capture();
        drop(second);
        assert_eq!(observer.audit_snapshot().records.len(), 1);
        assert_eq!(observer.metrics_snapshot().completed_total, 2);
    }

    #[test]
    fn zero_capacity_keeps_lifetime_metrics_without_retaining_records() {
        let observer = observer(true, 0);
        for _ in 0..3 {
            observer.admit_query();
            observer.record_terminal(observation(Duration::from_micros(1)), |observation| {
                audit_record(observation, "zero.example")
            });
        }

        assert!(observer.audit_snapshot().records.is_empty());
        assert_eq!(observer.metrics_snapshot().completed_total, 3);
        assert_eq!(observer.metrics_snapshot().duration.count, 3);
        assert_eq!(observer.audit_snapshot().evicted_total, 0);
    }

    #[test]
    fn clear_and_resize_linearize_against_the_retained_ring() {
        let observer = observer(true, 3);
        for name in ["one.example", "two.example", "three.example"] {
            observer.admit_query();
            observer.record_terminal(observation(Duration::from_micros(1)), |observation| {
                audit_record(observation, name)
            });
        }
        observer.set_audit_capacity(1);
        assert!(observer.audit_snapshot().records.is_empty());
        assert_eq!(observer.audit_snapshot().evicted_total, 0);
        observer.clear_audit();
        assert!(observer.audit_snapshot().records.is_empty());
        assert_eq!(observer.metrics_snapshot().completed_total, 3);
    }

    #[test]
    fn audit_admission_renders_escaped_question_in_exact_sized_buffer() {
        let observer = std::sync::Arc::new(observer(true, 2));
        for (wire, expected) in [
            (vec![0], "."),
            (vec![1, b'a', 1, b'b', 0], "a.b."),
            (vec![4, b'.', b'\\', 0, 255, 0], "\\.\\\\\\000\\255."),
        ] {
            let rendered = super::render_qname(&wire);
            assert_eq!(rendered, expected);
            assert_eq!(
                rendered.capacity(),
                expected.len(),
                "reserve only final output"
            );
            let question = atomdns_dns_core::QuestionInfo {
                qname_wire: wire,
                qtype: 1,
                qclass: 1,
            };
            let guard = observer.admit(
                "127.0.0.1:1234".parse().expect("client"),
                QueryTransport::Tcp,
                &question,
                TransportCancellation::new(),
            );
            let name = guard
                .audit_context
                .as_ref()
                .expect("audit enabled")
                .qname
                .render_string();
            assert_eq!(name, expected);
            drop(guard);
        }
        assert_eq!(observer.metrics_snapshot().completed_total, 3);
        let audit = observer.audit_snapshot();
        assert_eq!(audit.records.len(), 2);
        assert_eq!(audit.evicted_total, 1);
        assert_eq!(audit.records[1].qname, "\\.\\\\\\000\\255.");
    }

    #[test]
    fn upstream_attempt_list_keeps_one_attempt_inline_and_promotes_in_order() {
        let mut attempts = UpstreamAttemptList::with_capacity_hint(3);
        assert!(attempts.is_inline());
        attempts.push(UpstreamAttemptRecord {
            upstream: "route-a".into(),
            outcome: UpstreamAttemptOutcome::Response,
        });
        assert!(attempts.is_inline());
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].upstream, "route-a");

        attempts.push(UpstreamAttemptRecord {
            upstream: "route-b".into(),
            outcome: UpstreamAttemptOutcome::Failed,
        });
        assert!(!attempts.is_inline());
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].upstream, "route-a");
        assert_eq!(attempts[1].upstream, "route-b");
        assert_eq!(attempts[1].outcome, UpstreamAttemptOutcome::Failed);
    }

    #[test]
    fn audit_ring_reserves_a_bounded_initial_capacity_only_when_enabled() {
        let enabled = observer(true, 100_000);
        assert_eq!(enabled.audit_ring_capacity(), INITIAL_AUDIT_RECORD_CAPACITY);

        let small = observer(true, 2);
        assert_eq!(small.audit_ring_capacity(), 2);

        let disabled = observer(false, 100_000);
        assert_eq!(disabled.audit_ring_capacity(), 0);
    }

    #[test]
    fn dropped_send_preserves_completed_facts_from_boxed_observation() {
        let observer = std::sync::Arc::new(observer(true, 4));
        let cancellation = TransportCancellation::new();
        let question = atomdns_dns_core::QuestionInfo {
            qname_wire: vec![3, b'w', b'1', 0],
            qtype: 1,
            qclass: 1,
        };
        let mut guard = observer.admit(
            "192.0.2.54:53000".parse().expect("client address"),
            QueryTransport::Udp,
            &question,
            cancellation.clone(),
        );
        guard.capture_execution(TerminalObservation {
            outcome: QueryTerminalOutcome::SendSucceeded,
            response: ResponseState::Dns {
                rcode: 0,
                source: ResponseSource::Upstream("route-a".into()),
            },
            cache_status: CacheStatus::Miss,
            final_sequence: Some("w1".into()),
            matched_group: None,
            final_upstream: None,
            upstream_attempts: UpstreamAttemptList::from(vec![UpstreamAttemptRecord {
                upstream: "route-a".into(),
                outcome: UpstreamAttemptOutcome::Response,
            }]),
            failure_provenance: None,
            elapsed: Duration::ZERO,
            ..Default::default()
        });

        cancellation.cancel();
        drop(guard);

        let audit = observer.audit_snapshot();
        assert_eq!(audit.records.len(), 1);
        assert_eq!(
            audit.records[0].terminal_outcome,
            QueryTerminalOutcome::Canceled
        );
        assert_eq!(
            audit.records[0].response,
            ResponseState::Dns {
                rcode: 0,
                source: ResponseSource::Upstream("route-a".into()),
            }
        );
        assert_eq!(audit.records[0].cache_status, CacheStatus::Miss);
        assert_eq!(audit.records[0].final_sequence.as_deref(), Some("w1"));
        assert_eq!(audit.records[0].upstream_attempts.len(), 1);
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 1);
        assert_eq!(metrics.completed_total, 1);
        assert_eq!(metrics.canceled_total, 1);
        assert_eq!(metrics.send_succeeded_total, 0);
        assert_eq!(metrics.cache_misses_total, 1);
    }

    #[test]
    fn unfinished_admission_is_finalized_once_using_its_cancellation_scope() {
        let observer = std::sync::Arc::new(observer(true, 2));
        let question = atomdns_dns_core::QuestionInfo {
            qname_wire: vec![3, b'a', b'.', b'\\', 0],
            qtype: 1,
            qclass: 1,
        };
        let guard = observer.admit(
            "192.0.2.50:53000".parse().expect("client address"),
            QueryTransport::Udp,
            &question,
            TransportCancellation::new(),
        );
        let in_flight = observer.metrics_snapshot();
        assert_eq!(in_flight.admitted_total, 1);
        assert_eq!(in_flight.completed_total, 0);
        assert_eq!(in_flight.in_flight, 1);
        drop(guard);

        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 1);
        assert_eq!(metrics.completed_total, 1);
        assert_eq!(metrics.in_flight, 0);
        assert_eq!(metrics.no_response_total, 1);
        assert_eq!(metrics.canceled_total, 0);
        assert_eq!(metrics.duration.count, 1);
        let audit = observer.audit_snapshot();
        assert_eq!(audit.records.len(), 1);
        assert_eq!(audit.records[0].qname, "a\\.\\\\.");
        assert_eq!(audit.records[0].response, ResponseState::NoResponse);
        assert_eq!(
            audit.records[0].terminal_outcome,
            QueryTerminalOutcome::NoResponse
        );

        let cancellation = TransportCancellation::new();
        let guard = observer.admit(
            "192.0.2.51:53000".parse().expect("client address"),
            QueryTransport::Tcp,
            &question,
            cancellation.clone(),
        );
        cancellation.cancel();
        drop(guard);
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 2);
        assert_eq!(metrics.completed_total, 2);
        assert_eq!(metrics.no_response_total, 1);
        assert_eq!(metrics.canceled_total, 1);
        assert_eq!(
            observer.audit_snapshot().records[1].terminal_outcome,
            QueryTerminalOutcome::Canceled
        );
    }

    #[test]
    fn unfinished_execution_preserves_known_facts_and_marks_unresolved_facts() {
        let observer = std::sync::Arc::new(observer(true, 4));
        let question = atomdns_dns_core::QuestionInfo {
            qname_wire: vec![3, b'w', b'2', 0],
            qtype: 1,
            qclass: 1,
        };
        let mut guard = observer.admit(
            "192.0.2.52:53000".parse().expect("client address"),
            QueryTransport::Udp,
            &question,
            TransportCancellation::new(),
        );
        guard.execution_checkpoint().capture_partial(
            &TerminalObservation {
                outcome: QueryTerminalOutcome::NoResponse,
                response: ResponseState::NoResponse,
                cache_status: CacheStatus::Miss,
                final_sequence: Some("entry".into()),
                matched_group: None,
                final_upstream: None,
                upstream_attempts: UpstreamAttemptList::from(vec![UpstreamAttemptRecord {
                    upstream: "route-a".into(),
                    outcome: UpstreamAttemptOutcome::Response,
                }]),
                failure_provenance: Some(FailureProvenance::UpstreamFailure {
                    upstream: "route-a".into(),
                }),
                elapsed: Duration::ZERO,
                ..Default::default()
            },
            Some("route-b".into()),
        );
        drop(guard);

        let audit = observer.audit_snapshot();
        let record = &audit.records[0];
        assert_eq!(record.cache_status, CacheStatus::Miss);
        assert_eq!(record.final_sequence.as_deref(), Some("entry"));
        assert_eq!(record.final_upstream, None);
        assert_eq!(record.upstream_attempts.len(), 2);
        assert_eq!(
            record.upstream_attempts[1],
            UpstreamAttemptRecord {
                upstream: "route-b".into(),
                outcome: UpstreamAttemptOutcome::Interrupted,
            }
        );
        assert_eq!(
            record.failure_provenance,
            Some(FailureProvenance::UpstreamFailure {
                upstream: "route-a".into(),
            })
        );

        let cancellation = TransportCancellation::new();
        let mut guard = observer.admit(
            "192.0.2.53:53000".parse().expect("client address"),
            QueryTransport::Tcp,
            &question,
            cancellation.clone(),
        );
        guard.execution_checkpoint().capture_partial(
            &TerminalObservation {
                outcome: QueryTerminalOutcome::NoResponse,
                response: ResponseState::NoResponse,
                cache_status: CacheStatus::Undetermined,
                final_sequence: Some("entry".into()),
                matched_group: None,
                final_upstream: None,
                upstream_attempts: UpstreamAttemptList::default(),
                failure_provenance: None,
                elapsed: Duration::ZERO,
                ..Default::default()
            },
            Some("route-a".into()),
        );
        cancellation.cancel();
        drop(guard);

        let audit = observer.audit_snapshot();
        assert_eq!(audit.records[1].cache_status, CacheStatus::Undetermined);
        assert_eq!(
            audit.records[1].upstream_attempts,
            [UpstreamAttemptRecord {
                upstream: "route-a".into(),
                outcome: UpstreamAttemptOutcome::Canceled,
            }]
        );
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.cache_misses_total, 1);
        assert_eq!(metrics.cache_not_applicable_total, 0);
        assert_eq!(metrics.cache_undetermined_total, 1);
        assert_eq!(
            metrics
                .forward_attempts_by_upstream
                .get("route-b")
                .expect("route-b metrics")
                .interrupted_total,
            1
        );
        assert_eq!(
            metrics
                .forward_attempts_by_upstream
                .get("route-a")
                .expect("route-a metrics")
                .canceled_total,
            1
        );
    }

    fn observation(elapsed: Duration) -> TerminalObservation {
        TerminalObservation {
            outcome: QueryTerminalOutcome::SendSucceeded,
            response: ResponseState::Dns {
                rcode: 0,
                source: ResponseSource::Upstream("route-a".into()),
            },
            cache_status: CacheStatus::Miss,
            final_sequence: Some("entry".into()),
            matched_group: None,
            final_upstream: None,
            upstream_attempts: UpstreamAttemptList::from(vec![UpstreamAttemptRecord {
                upstream: "route-a".into(),
                outcome: UpstreamAttemptOutcome::Response,
            }]),
            failure_provenance: None,
            elapsed,
            ..Default::default()
        }
    }

    fn audit_record(observation: TerminalObservation, qname: &str) -> AuditRecord {
        AuditRecord {
            timestamp: SystemTime::UNIX_EPOCH,
            client_addr: "192.0.2.99:53000"
                .parse::<SocketAddr>()
                .expect("client address"),
            transport: QueryTransport::Udp,
            qname: qname.to_owned(),
            qtype: 1,
            qclass: 1,
            elapsed: observation.elapsed,
            terminal_outcome: observation.outcome,
            response: observation.response,
            cache_status: observation.cache_status,
            final_sequence: Some("entry".into()),
            matched_group: None,
            final_upstream: Some("route-a".into()),
            upstream_attempts: observation.upstream_attempts.into_vec(),
            upstream_diagnostics: observation.upstream_diagnostics,
            failure_provenance: None,
            trace_id: "n-11111111111111111111111111111111-0000000000000001".into(),
            response_details: ResponseDetails::no_response(),
            domain_set: None,
            effective_tag: None,
            matched_rule_source: None,
            upstream_targets: None,
            selected_upstream: None,
        }
    }

    #[test]
    fn disabled_audit_keeps_basic_metrics_without_building_query_details() {
        let observer = observer(false, 2);
        observer.admit_query();
        let materialized = Cell::new(false);
        let observation = observation(Duration::from_micros(100));
        observer.record_terminal(observation, |observation| {
            materialized.set(true);
            audit_record(observation, "private.example")
        });

        assert!(
            !materialized.get(),
            "audit details are skipped before construction"
        );
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 1);
        assert_eq!(metrics.completed_total, 1);
        assert_eq!(metrics.in_flight, 0);
        assert_eq!(metrics.send_succeeded_total, 1);
        assert_eq!(metrics.cache_misses_total, 1);
        assert_eq!(metrics.response_code_totals.get(&0), Some(&1));
        let upstream = metrics
            .forward_attempts_by_upstream
            .get("route-a")
            .expect("configured upstream counter");
        assert_eq!(upstream.attempts_total, 1);
        assert_eq!(upstream.responses_total, 1);
        assert_eq!(metrics.duration.count, 1);
        assert!(observer.audit_snapshot().records.is_empty());
    }

    #[test]
    fn enabled_audit_retains_the_newest_records_and_counts_evictions() {
        let observer = observer(true, 2);
        for index in 0..3 {
            observer.admit_query();
            let observation = observation(Duration::from_micros(50));
            let qname = format!("query-{index}.example");
            observer.record_terminal(observation, |observation| audit_record(observation, &qname));
        }

        let audit = observer.audit_snapshot();
        assert_eq!(audit.evicted_total, 1);
        assert_eq!(
            audit
                .records
                .iter()
                .map(|record| record.qname.as_str())
                .collect::<Vec<_>>(),
            ["query-1.example", "query-2.example"]
        );
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 3);
        assert_eq!(metrics.completed_total, 3);
        assert_eq!(metrics.in_flight, 0);
        assert_eq!(metrics.duration.count, metrics.completed_total);
    }

    #[test]
    fn duration_histogram_uses_inclusive_frozen_bounds_and_positive_infinity() {
        let observer = observer(false, 1);
        let bounds = [
            50_u64, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000,
            500_000, 1_000_000, 2_500_000,
        ];
        for micros in bounds {
            observer.admit_query();
            observer.record_terminal(observation(Duration::from_micros(micros)), |_| {
                unreachable!("disabled audit must not construct a record")
            });
        }
        observer.admit_query();
        observer.record_terminal(observation(Duration::from_micros(2_500_001)), |_| {
            unreachable!("disabled audit must not construct a record")
        });

        let histogram = observer.metrics_snapshot().duration;
        assert_eq!(histogram.count, 16);
        assert_eq!(histogram.buckets.len(), 16);
        for (index, bucket) in histogram.buckets[..15].iter().enumerate() {
            assert_eq!(bucket.upper_bound_micros, Some(bounds[index]));
            assert_eq!(bucket.cumulative_count, u64::try_from(index + 1).unwrap());
        }
        assert_eq!(histogram.buckets[15].upper_bound_micros, None);
        assert_eq!(histogram.buckets[15].cumulative_count, 16);
    }

    #[test]
    fn failure_provenance_has_typed_upstream_and_local_cases() {
        assert_ne!(
            FailureProvenance::UpstreamTimeout {
                upstream: "route-a".into()
            },
            FailureProvenance::LocalFailure(LocalFailureKind::NoUsableUpstreamResponse)
        );
    }

    #[test]
    fn terminal_counters_partition_completion_and_keep_metric_dimensions_bounded() {
        let observer = observer(false, 2);
        let cases = [
            (
                QueryTerminalOutcome::SendSucceeded,
                ResponseState::Dns {
                    rcode: 0,
                    source: ResponseSource::Upstream("route-a".into()),
                },
                CacheStatus::Hit,
                vec![],
            ),
            (
                QueryTerminalOutcome::SendFailed,
                ResponseState::Dns {
                    rcode: 2,
                    source: ResponseSource::Local,
                },
                CacheStatus::Miss,
                vec![UpstreamAttemptRecord {
                    upstream: "route-b".into(),
                    outcome: UpstreamAttemptOutcome::Failed,
                }],
            ),
            (
                QueryTerminalOutcome::Canceled,
                ResponseState::NoResponse,
                CacheStatus::NotApplicable,
                vec![UpstreamAttemptRecord {
                    upstream: "route-b".into(),
                    outcome: UpstreamAttemptOutcome::TimedOut,
                }],
            ),
            (
                QueryTerminalOutcome::NoResponse,
                ResponseState::NoResponse,
                CacheStatus::Miss,
                vec![UpstreamAttemptRecord {
                    upstream: "unconfigured-route".into(),
                    outcome: UpstreamAttemptOutcome::Response,
                }],
            ),
        ];
        for (outcome, response, cache_status, upstream_attempts) in cases {
            observer.admit_query();
            observer.record_terminal(
                TerminalObservation {
                    outcome,
                    response,
                    cache_status,
                    final_sequence: None,
                    matched_group: None,
                    final_upstream: None,
                    upstream_attempts: upstream_attempts.into(),
                    failure_provenance: None,
                    elapsed: Duration::from_micros(250),
                    ..Default::default()
                },
                |_| unreachable!("disabled audit must not construct a record"),
            );
        }
        observer.record_malformed();
        observer.admit_query();

        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 5);
        assert_eq!(metrics.completed_total, 4);
        assert_eq!(metrics.in_flight, 1);
        assert_eq!(metrics.malformed_total, 1);
        assert_eq!(
            metrics.send_succeeded_total
                + metrics.send_failed_total
                + metrics.canceled_total
                + metrics.no_response_total,
            metrics.completed_total
        );
        assert_eq!(metrics.response_code_totals.get(&0), Some(&1));
        assert_eq!(metrics.response_code_totals.get(&2), Some(&1));
        assert_eq!(metrics.cache_hits_total, 1);
        assert_eq!(metrics.cache_misses_total, 2);
        assert_eq!(metrics.cache_not_applicable_total, 1);
        assert_eq!(metrics.forward_attempts_by_upstream.len(), 2);
        assert_eq!(metrics.unknown_forward_attempts_total, 1);
        assert_eq!(metrics.duration.count, metrics.completed_total);
    }

    #[test]
    fn upstream_counters_track_winners_and_whole_millisecond_latency_of_responses_only() {
        use super::{UPSTREAM_LATENCY_BOUNDS_MS, UpstreamAttemptMetricsSnapshot};
        let mut counters = UpstreamAttemptMetricsSnapshot::default();
        let ms = |millis: u64| Some(Duration::from_millis(millis) + Duration::from_micros(999));
        counters.record(UpstreamAttemptOutcome::Response, ms(0), true); // 0 ms (truncated)
        counters.record(UpstreamAttemptOutcome::Response, ms(1), false); // 1 ms
        counters.record(UpstreamAttemptOutcome::Response, ms(5), true); // 5 ms: le=5
        counters.record(UpstreamAttemptOutcome::Response, ms(6), false); // le=10
        counters.record(UpstreamAttemptOutcome::Response, ms(5000), false); // le=5000
        counters.record(UpstreamAttemptOutcome::Response, ms(5001), false); // overflow
        counters.record(UpstreamAttemptOutcome::TimedOut, ms(900), false);
        counters.record(UpstreamAttemptOutcome::Failed, None, false);
        counters.record(UpstreamAttemptOutcome::Canceled, ms(3), false);
        assert_eq!(counters.attempts_total, 9);
        assert_eq!(
            (
                counters.responses_total,
                counters.timeouts_total,
                counters.failures_total
            ),
            (6, 1, 1)
        );
        assert_eq!((counters.canceled_total, counters.winners_total), (1, 2));
        // Only the six responses are observed, in whole milliseconds.
        assert_eq!(counters.latency_count, 6);
        assert_eq!(counters.latency_sum_ms, 1 + 5 + 6 + 5000 + 5001);
        let mut expected = [0_u64; UPSTREAM_LATENCY_BOUNDS_MS.len() + 1];
        expected[0] = 2; // 0 and 1 ms are both <= 1
        expected[1] = 1; // 5 ms
        expected[2] = 1; // 6 ms
        expected[10] = 1; // 5000 ms
        expected[11] = 1; // 5001 ms
        assert_eq!(counters.latency_buckets, expected);
    }

    #[test]
    fn observer_is_send_and_sync_for_a_future_multicore_host() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<QueryObserver>();
    }

    #[test]
    fn sharded_metrics_aggregate_concurrent_threads_and_overflow_rcodes() {
        let observer = std::sync::Arc::new(observer(false, 8));
        let threads: Vec<_> = (0..6)
            .map(|worker| {
                let observer = std::sync::Arc::clone(&observer);
                std::thread::spawn(move || {
                    for index in 0..200_u64 {
                        observer.admit_query();
                        let rcode = if index % 50 == 0 {
                            23
                        } else {
                            (index % 4) as u16
                        };
                        let mut event = observation(Duration::from_micros(100 + index));
                        event.response = ResponseState::Dns {
                            rcode,
                            source: ResponseSource::Upstream("route-a".into()),
                        };
                        if worker % 2 == 0 {
                            event.cache_status = CacheStatus::Hit;
                            event.upstream_attempts = UpstreamAttemptList::default();
                        }
                        observer.record_terminal(event, |_| {
                            unreachable!("disabled audit must not build record")
                        });
                    }
                    observer.record_malformed();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.admitted_total, 1_200);
        assert_eq!(metrics.completed_total, 1_200);
        assert_eq!(metrics.in_flight, 0);
        assert_eq!(metrics.malformed_total, 6);
        assert_eq!(metrics.cache_hits_total, 600);
        assert_eq!(metrics.cache_misses_total, 600);
        assert_eq!(metrics.response_code_totals.get(&23), Some(&24));
        assert_eq!(
            metrics
                .forward_attempts_by_upstream
                .get("route-a")
                .expect("route-a")
                .attempts_total,
            600
        );
        assert_eq!(metrics.duration.count, 1_200);
        assert!(observer.worker_handle.lock().unwrap().is_none());
    }

    #[test]
    fn fast_trace_id_batches_isolate_observers_and_respect_exhaustion() {
        let first = NativeRequestIdAllocator::from_nonce([0xaa; 16]);
        let second = NativeRequestIdAllocator::from_nonce([0xbb; 16]);
        let a1 = first.allocate_fast().expect("first #1");
        let b1 = second.allocate_fast().expect("second #1");
        let a2 = first.allocate_fast().expect("first #2");
        assert_eq!(
            a1.to_string(),
            "n-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-0000000000000001"
        );
        assert_eq!(
            b1.to_string(),
            "n-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-0000000000000001"
        );
        // Switching observers refilled cleanly without colliding with `second`.
        assert_ne!(a1, a2);

        let exhausted = NativeRequestIdAllocator::from_nonce([0xcc; 16]);
        exhausted
            .next
            .store(MAX_NATIVE_REQUEST_ID - 1, Ordering::Relaxed);
        assert_eq!(
            exhausted.allocate_fast().expect("max - 1"),
            TraceId::Native {
                nonce: u128::from_be_bytes([0xcc; 16]),
                counter: MAX_NATIVE_REQUEST_ID - 1,
            }
        );
        assert_eq!(
            exhausted.allocate_fast().expect("max"),
            TraceId::Native {
                nonce: u128::from_be_bytes([0xcc; 16]),
                counter: MAX_NATIVE_REQUEST_ID,
            }
        );
        assert!(exhausted.allocate_fast().is_err());
    }

    #[test]
    fn async_audit_worker_handles_long_wire_qnames_and_linearizes_clear() {
        let observer = std::sync::Arc::new(observer(true, 16));
        let mut long_wire = Vec::new();
        for _ in 0..6 {
            long_wire.push(12);
            long_wire.extend_from_slice(b"abcdefghijkl");
        }
        long_wire.push(0);
        assert!(long_wire.len() > super::INLINE_QNAME_WIRE_CAP);

        let question = atomdns_dns_core::QuestionInfo {
            qname_wire: long_wire.clone(),
            qtype: 1,
            qclass: 1,
        };
        let guard = observer.admit(
            "192.0.2.77:53000".parse().expect("client"),
            QueryTransport::Udp,
            &question,
            TransportCancellation::new(),
        );
        drop(guard);

        let snapshot = observer.audit_snapshot();
        assert_eq!(snapshot.records.len(), 1);
        assert_eq!(snapshot.records[0].qname, super::render_qname(&long_wire));
        assert!(observer.worker_handle.lock().unwrap().is_some());

        observer.clear_audit();
        assert!(observer.audit_snapshot().records.is_empty());
        assert_eq!(observer.audit_stats_snapshot().total_queries, 0);
    }

    #[test]
    fn bounded_audit_ingest_queue_accounts_drops_separately_from_ring_eviction_and_clear() {
        let observer = std::sync::Arc::new(observer(true, 2));
        observer
            .audit
            .max_pending_per_shard
            .store(2, Ordering::Release);
        observer.audit.drain_paused.store(true, Ordering::Release);

        let record_one = |label: &[u8]| {
            let mut qname_wire = Vec::with_capacity(label.len() + 2);
            qname_wire.push(u8::try_from(label.len()).expect("label len"));
            qname_wire.extend_from_slice(label);
            qname_wire.push(0);
            let question = atomdns_dns_core::QuestionInfo {
                qname_wire,
                qtype: 1,
                qclass: 1,
            };
            let mut guard = observer.admit(
                "192.0.2.88:53000".parse().expect("client"),
                QueryTransport::Udp,
                &question,
                TransportCancellation::new(),
            );
            guard.capture_execution(observation(Duration::from_micros(50)));
            guard.finish(QueryTerminalOutcome::SendSucceeded);
        };

        // While drain is paused with shard ingest limit = 2, the first 2 enter
        // the queue and the next 2 are rejected at ingest without affecting
        // lifetime DNS completion metrics.
        record_one(b"q1");
        record_one(b"q2");
        record_one(b"q3");
        record_one(b"q4");

        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.completed_total, 4);
        assert_eq!(metrics.send_succeeded_total, 4);
        assert_eq!(metrics.audit_dropped_total, 2);

        // Resume drain: 2 queued records commit to the ring with 0 evictions.
        observer.audit.drain_paused.store(false, Ordering::Release);
        let snap = observer.audit_snapshot();
        assert_eq!(snap.records.len(), 2);
        assert_eq!(snap.evicted_total, 0);
        assert_eq!(observer.metrics_snapshot().audit_dropped_total, 2);

        // One more record overflows the ring (capacity 2) -> ring eviction = 1,
        // ingest drop stays 2.
        record_one(b"q5");
        let snap = observer.audit_snapshot();
        assert_eq!(snap.records.len(), 2);
        assert_eq!(snap.evicted_total, 1);
        assert_eq!(observer.metrics_snapshot().audit_dropped_total, 2);

        // Stopping capture omits detailed retention and MUST NOT count as dropped.
        assert!(observer.stop_capture());
        record_one(b"q6");
        record_one(b"q7");
        let metrics = observer.metrics_snapshot();
        assert_eq!(metrics.completed_total, 7);
        assert_eq!(metrics.audit_dropped_total, 2);
        let snap = observer.audit_snapshot();
        assert_eq!(snap.records.len(), 2);
        assert_eq!(snap.evicted_total, 1);

        // Clear resets retained records and ring eviction count, while the
        // lifetime ingest-drop counter stays monotonic.
        observer.clear_audit();
        let snap = observer.audit_snapshot();
        assert!(snap.records.is_empty());
        assert_eq!(snap.evicted_total, 0);
        assert_eq!(observer.metrics_snapshot().audit_dropped_total, 2);

        // Re-enabling capture records new queries without altering drop count.
        assert!(observer.start_capture());
        record_one(b"q8");
        let snap = observer.audit_snapshot();
        assert_eq!(snap.records.len(), 1);
        assert_eq!(snap.records[0].qname, "q8.");
        assert_eq!(observer.metrics_snapshot().audit_dropped_total, 2);
    }
}
