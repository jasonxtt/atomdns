//! Lock-free / cache-line-padded sharded concurrency primitives used on the
//! multi-core DNS data plane (`SO_REUSEPORT` thread-per-core workers).
//!
//! Every hot read path touches ONLY the calling thread's own 64-byte-aligned
//! shard so multi-core workers never bounce `RwLock` reader counts, `Arc`
//! reference counts, or shared counters across CPU cores.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use tokio::sync::Notify;

pub(crate) const SHARD_COUNT: usize = 16;

static NEXT_SHARD_ID: AtomicUsize = AtomicUsize::new(0);

/// Assigns each OS thread a permanent deterministic shard index in `0..16`.
/// Round-robin assignment guarantees that `N <= 16` worker threads always
/// map to distinct cache lines with zero hash collisions.
#[inline]
pub(crate) fn current_shard_index() -> usize {
    thread_local! {
        static SHARD_INDEX: usize =
            NEXT_SHARD_ID.fetch_add(1, Ordering::Relaxed) & (SHARD_COUNT - 1);
    }
    SHARD_INDEX.with(|&index| index)
}

#[repr(align(64))]
struct PaddedRwLock<T>(RwLock<T>);

/// Read-mostly `Arc<T>` replicated across 16 cache-line-padded `RwLock` slots.
///
/// - `with(|val| ...)` locks ONLY the caller thread's own exclusive cache line
///   and borrows `&T` directly without touching `Arc`'s shared reference count.
/// - `replace(next)` updates all 16 slots under a serialized write mutex and
///   returns the replaced `Arc<T>` immediately so memory reclamation and
///   retirement drop checks remain deterministic even at 0 QPS.
pub(crate) struct ShardedArc<T> {
    write_mu: Mutex<()>,
    slots: Box<[PaddedRwLock<Arc<T>>; SHARD_COUNT]>,
}

impl<T> ShardedArc<T> {
    pub(crate) fn new(value: T) -> Self {
        Self::from_arc(Arc::new(value))
    }

    pub(crate) fn from_arc(value: Arc<T>) -> Self {
        let slots = Box::new(std::array::from_fn(|_| {
            PaddedRwLock(RwLock::new(Arc::clone(&value)))
        }));
        Self {
            write_mu: Mutex::new(()),
            slots,
        }
    }

    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        let guard = self.slots[current_shard_index()]
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        f(&guard)
    }

    #[inline]
    pub(crate) fn with_arc<R>(&self, f: impl FnOnce(&Arc<T>) -> R) -> R {
        let guard = self.slots[current_shard_index()]
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        f(&guard)
    }

    #[inline]
    pub(crate) fn get(&self) -> Arc<T> {
        Arc::clone(
            &self.slots[current_shard_index()]
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    pub(crate) fn replace(&self, next: Arc<T>) -> Arc<T> {
        let _write = self
            .write_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut previous = None;
        for slot in self.slots.iter() {
            let mut guard = slot.0.write().unwrap_or_else(PoisonError::into_inner);
            let old = std::mem::replace(&mut *guard, Arc::clone(&next));
            if previous.is_none() {
                previous = Some(old);
            }
        }
        previous.expect("SHARD_COUNT is non-zero")
    }
}

#[repr(align(64))]
struct PaddedAtomicU64(AtomicU64);

/// Cache-line-padded sharded monotonic counter for hot-path metrics (e.g.
/// per-cache query/hit/lazy-hit totals) with zero cross-core contention.
pub(crate) struct ShardedCounter {
    shards: Box<[PaddedAtomicU64; SHARD_COUNT]>,
}

impl Default for ShardedCounter {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedCounter {
    pub(crate) fn new() -> Self {
        Self {
            shards: Box::new(std::array::from_fn(|_| PaddedAtomicU64(AtomicU64::new(0)))),
        }
    }

    #[inline]
    pub(crate) fn inc(&self) {
        self.shards[current_shard_index()]
            .0
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn sum(&self) -> u64 {
        let mut total = 0_u64;
        for shard in self.shards.iter() {
            total = total.saturating_add(shard.0.load(Ordering::Relaxed));
        }
        total
    }
}

#[repr(align(64))]
struct PaddedAtomicIsize(AtomicIsize);

/// Sharded in-flight reference counter for [`crate::runtime_snapshot::RuntimeSnapshot`]
/// retirement draining. Normal traffic increments/decrements ONLY its own
/// cache-line-padded shard and checks a read-only `draining` flag (`false`).
pub(crate) struct ShardedActive {
    shards: Box<[PaddedAtomicIsize; SHARD_COUNT]>,
    draining: AtomicBool,
    drained: Notify,
}

impl Default for ShardedActive {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedActive {
    pub(crate) fn new() -> Self {
        Self {
            shards: Box::new(std::array::from_fn(|_| {
                PaddedAtomicIsize(AtomicIsize::new(0))
            })),
            draining: AtomicBool::new(false),
            drained: Notify::new(),
        }
    }

    #[inline]
    pub(crate) fn acquire(&self) -> usize {
        let shard = current_shard_index();
        self.shards[shard].0.fetch_add(1, Ordering::Relaxed);
        shard
    }

    #[inline]
    pub(crate) fn release(&self, shard: usize) {
        let prev = self.shards[shard].0.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(prev > 0, "sharded active count underflow");
        if self.draining.load(Ordering::SeqCst) && self.total() == 0 {
            self.drained.notify_waiters();
        }
    }

    pub(crate) fn total(&self) -> usize {
        let mut sum = 0_isize;
        for shard in self.shards.iter() {
            sum += shard.0.load(Ordering::Acquire);
        }
        usize::try_from(sum).unwrap_or(0)
    }

    pub(crate) async fn wait_drained(&self) {
        self.draining.store(true, Ordering::SeqCst);
        loop {
            let notified = self.drained.notified();
            if self.total() == 0 {
                return;
            }
            notified.await;
        }
    }
}
