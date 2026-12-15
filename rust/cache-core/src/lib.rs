//! `AtomDNS` Rust cache core: the bounded [`NativeCache`] used by the native host.
//!
//! The host runs on one thread, so the store is a plain `RefCell` around a slab
//! of slots, a `hashbrown` index of slot numbers and a CLOCK hand: no locks, no
//! shards, no per-entry `Arc`. Each entry is one slot (at most 80 bytes) plus
//! one heap block holding key, response and domain set together.

#![allow(clippy::missing_errors_doc)]

use std::cell::RefCell;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Weak};

use hashbrown::HashTable;

mod wire;

#[derive(Clone, Copy, Debug)]
pub struct CacheConfig {
    pub capacity: u64,
    pub lazy_cache_ttl_secs: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupState {
    Miss = 0,
    Fresh = 1,
    Lazy = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheError {
    InvalidConfig,
    InvalidKey,
    InvalidResponse,
    InvalidExpiry,
    Internal,
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidConfig => "invalid cache configuration",
            Self::InvalidKey => "invalid cache key",
            Self::InvalidResponse => "invalid cache response",
            Self::InvalidExpiry => "invalid cache expiry",
            Self::Internal => "cache operation failed",
        })
    }
}

impl std::error::Error for CacheError {}

/// An optional immutable value stored with an entry (the host keeps the
/// answer's origin here). Callers share one attachment between many entries.
#[derive(Clone)]
pub struct NativeAttachment(Arc<dyn std::any::Any + Send + Sync>);
impl NativeAttachment {
    pub fn new<T: std::any::Any + Send + Sync>(value: T) -> Self {
        Self(Arc::new(value))
    }
    #[must_use]
    pub fn downcast_ref<T: std::any::Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
    /// A non-owning handle, so a caller can intern attachments without
    /// keeping them alive after the last entry is gone.
    #[must_use]
    pub fn downgrade(&self) -> WeakAttachment {
        WeakAttachment(Arc::downgrade(&self.0))
    }
}

/// A non-owning [`NativeAttachment`] handle.
#[derive(Clone)]
pub struct WeakAttachment(Weak<dyn std::any::Any + Send + Sync>);
impl WeakAttachment {
    #[must_use]
    pub fn upgrade(&self) -> Option<NativeAttachment> {
        self.0.upgrade().map(NativeAttachment)
    }
}
impl std::fmt::Debug for NativeAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeAttachment")
    }
}
impl PartialEq for NativeAttachment {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for NativeAttachment {}

/// The wall-clock copy of an entry's three times, kept for the dump file.
/// Stores and imports set them with the runtime times' offsets, so one wall
/// time plus the runtime deltas reproduces all three; anything else is kept
/// exactly in a boxed copy.
#[derive(Debug)]
enum WallTimes {
    None,
    Derived(i64),
    Exact(Box<[i64; 3]>),
}

impl WallTimes {
    fn new(wall_times: Option<[i64; 3]>, times: [i64; 3]) -> Self {
        let Some(wall) = wall_times else {
            return Self::None;
        };
        if derive_wall_times(wall[0], times) == wall {
            Self::Derived(wall[0])
        } else {
            Self::Exact(Box::new(wall))
        }
    }

    fn get(&self, times: [i64; 3]) -> Option<[i64; 3]> {
        match self {
            Self::None => None,
            Self::Derived(stored) => Some(derive_wall_times(*stored, times)),
            Self::Exact(wall) => Some(**wall),
        }
    }
}

/// Wrapping on purpose: [`WallTimes::new`] keeps the compact form only when
/// this exact computation reproduces the input, and `get` repeats it.
fn derive_wall_times(stored: i64, times: [i64; 3]) -> [i64; 3] {
    [
        stored,
        stored.wrapping_add(times[1].wrapping_sub(times[0])),
        stored.wrapping_add(times[2].wrapping_sub(times[0])),
    ]
}

/// One stored answer: `data` is key, then response, then domain set.
struct Slot {
    data: Box<[u8]>,
    attachment: Option<NativeAttachment>,
    wall: WallTimes,
    /// Stored at, message expiry, cache expiry (caller's monotonic seconds).
    times: [i64; 3],
    key_len: u16,
    response_len: u16,
    referenced: bool,
}

impl Slot {
    fn new(
        key: &[u8],
        response: &[u8],
        domain_set: &[u8],
        times: [i64; 3],
        wall_times: Option<[i64; 3]>,
        attachment: Option<NativeAttachment>,
    ) -> Result<Self, CacheError> {
        let key_len = u16::try_from(key.len()).map_err(|_| CacheError::InvalidKey)?;
        if key.is_empty() {
            return Err(CacheError::InvalidKey);
        }
        let response_len =
            u16::try_from(response.len()).map_err(|_| CacheError::InvalidResponse)?;
        if response.is_empty() || wire::validate_response(response).is_err() {
            return Err(CacheError::InvalidResponse);
        }
        if times[1] < times[0] || times[2] < times[0] {
            return Err(CacheError::InvalidExpiry);
        }
        let mut data = Vec::with_capacity(key.len() + response.len() + domain_set.len());
        data.extend_from_slice(key);
        data.extend_from_slice(response);
        data.extend_from_slice(domain_set);
        Ok(Self {
            data: data.into_boxed_slice(),
            attachment,
            wall: WallTimes::new(wall_times, times),
            times,
            key_len,
            response_len,
            referenced: false,
        })
    }

    fn key(&self) -> &[u8] {
        &self.data[..usize::from(self.key_len)]
    }

    fn response(&self) -> &[u8] {
        let start = usize::from(self.key_len);
        &self.data[start..start + usize::from(self.response_len)]
    }

    fn domain_set(&self) -> &[u8] {
        &self.data[usize::from(self.key_len) + usize::from(self.response_len)..]
    }

    fn snapshot(&self) -> NativeSnapshotEntry {
        NativeSnapshotEntry {
            attachment: self.attachment.clone(),
            key: self.key().to_vec(),
            response: self.response().to_vec(),
            domain_set: self.domain_set().to_vec(),
            times: self.times,
            wall_times: self.wall.get(self.times),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct NativeLookup {
    pub attachment: Option<NativeAttachment>,
    pub state: LookupState,
    pub stored_at_unix: i64,
    pub message_expires_at_unix: i64,
    pub response: Vec<u8>,
    pub domain_set: Vec<u8>,
}

/// An owned snapshot entry; runtime times use the caller's monotonic epoch.
#[derive(Clone, Debug)]
pub struct NativeSnapshotEntry {
    pub attachment: Option<NativeAttachment>,
    pub key: Vec<u8>,
    pub response: Vec<u8>,
    pub domain_set: Vec<u8>,
    pub times: [i64; 3],
    pub wall_times: Option<[i64; 3]>,
}

/// A validated entry ready to be merged (dump import).
pub struct PreparedNativeEntry(Slot);
impl PreparedNativeEntry {
    pub fn new(item: NativeSnapshotEntry) -> Result<Self, CacheError> {
        Slot::new(
            &item.key,
            &item.response,
            &item.domain_set,
            item.times,
            item.wall_times,
            item.attachment,
        )
        .map(Self)
    }
}

#[derive(Default)]
struct Store {
    slots: Vec<Option<Slot>>,
    free: Vec<u32>,
    index: HashTable<u32>,
    hand: usize,
    live: usize,
}

/// A bounded single-threaded answer cache with CLOCK eviction. Expiry is the
/// caller's: lookups drop dead entries, and the hand evicts dead entries
/// before unreferenced live ones.
pub struct NativeCache {
    config: CacheConfig,
    capacity: usize,
    hasher: RandomState,
    store: RefCell<Store>,
}

impl NativeCache {
    pub fn new(config: CacheConfig) -> Result<Self, CacheError> {
        if config.capacity == 0 {
            return Err(CacheError::InvalidConfig);
        }
        let capacity = usize::try_from(config.capacity)
            .unwrap_or(usize::MAX)
            .min(u32::MAX as usize);
        Ok(Self {
            config,
            capacity,
            hasher: RandomState::new(),
            store: RefCell::new(Store::default()),
        })
    }

    fn find(&self, store: &Store, key: &[u8]) -> Option<usize> {
        let slots = &store.slots;
        store
            .index
            .find(self.hasher.hash_one(key), |&i| {
                slots[i as usize]
                    .as_ref()
                    .is_some_and(|slot| slot.key() == key)
            })
            .map(|&i| i as usize)
    }

    fn remove(&self, store: &mut Store, at: usize) {
        let Some(slot) = store.slots[at].take() else {
            return;
        };
        let index = u32::try_from(at).unwrap_or(u32::MAX);
        if let Ok(entry) = store
            .index
            .find_entry(self.hasher.hash_one(slot.key()), |&i| i == index)
        {
            entry.remove();
        }
        store.free.push(index);
        store.live -= 1;
    }

    /// Advances the CLOCK hand to a victim: a dead entry, or a live one not
    /// used since the hand last passed it.
    fn evict(&self, store: &mut Store, now: i64) {
        let len = store.slots.len();
        for _ in 0..=(2 * len) {
            if store.hand >= len {
                store.hand = 0;
            }
            let at = store.hand;
            store.hand += 1;
            let Some(slot) = store.slots[at].as_mut() else {
                continue;
            };
            if slot.referenced && slot.times[2] > now {
                slot.referenced = false;
                continue;
            }
            self.remove(store, at);
            return;
        }
    }

    fn insert(&self, mut slot: Slot) {
        let now = slot.times[0];
        let mut guard = self.store.borrow_mut();
        let store = &mut *guard;
        if let Some(at) = self.find(store, slot.key()) {
            slot.referenced = true;
            store.slots[at] = Some(slot);
            return;
        }
        if store.live >= self.capacity {
            self.evict(store, now);
        }
        let at = if let Some(at) = store.free.pop() {
            at as usize
        } else {
            let len = store.slots.len();
            if len == store.slots.capacity() {
                // Double up to the capacity, never past it.
                let room = self.capacity.saturating_sub(len);
                store.slots.reserve_exact(len.max(16).min(room).max(1));
            }
            store.slots.push(None);
            len
        };
        let hash = self.hasher.hash_one(slot.key());
        store.slots[at] = Some(slot);
        let Store { slots, index, .. } = store;
        index.insert_unique(hash, u32::try_from(at).unwrap_or(u32::MAX), |&i| {
            slots[i as usize]
                .as_ref()
                .map_or(0, |slot| self.hasher.hash_one(slot.key()))
        });
        store.live += 1;
    }

    pub fn store(
        &self,
        key: &[u8],
        response: &[u8],
        domain_set: &[u8],
        stored_at_unix: i64,
        message_expires_at_unix: i64,
        cache_expires_at_unix: i64,
    ) -> Result<(), CacheError> {
        self.store_timed(
            key,
            response,
            domain_set,
            [
                stored_at_unix,
                message_expires_at_unix,
                cache_expires_at_unix,
            ],
            None,
        )
    }

    /// Dual-clock insertion.
    pub fn store_timed(
        &self,
        key: &[u8],
        response: &[u8],
        domain_set: &[u8],
        times: [i64; 3],
        wall_times: Option<[i64; 3]>,
    ) -> Result<(), CacheError> {
        self.store_timed_with_attachment(key, response, domain_set, times, wall_times, None)
    }

    pub fn store_timed_with_attachment(
        &self,
        key: &[u8],
        response: &[u8],
        domain_set: &[u8],
        times: [i64; 3],
        wall_times: Option<[i64; 3]>,
        attachment: Option<NativeAttachment>,
    ) -> Result<(), CacheError> {
        self.insert(Slot::new(
            key, response, domain_set, times, wall_times, attachment,
        )?);
        Ok(())
    }

    /// Commits prevalidated entries.
    pub fn merge_prepared(&self, entries: Vec<PreparedNativeEntry>) {
        for PreparedNativeEntry(slot) in entries {
            self.insert(slot);
        }
    }

    /// Captures only entries whose retention window is still live.
    #[must_use]
    pub fn snapshot(&self, now: i64) -> Vec<NativeSnapshotEntry> {
        self.store
            .borrow()
            .slots
            .iter()
            .flatten()
            .filter(|slot| slot.times[2] > now)
            .map(Slot::snapshot)
            .collect()
    }

    /// Rejects oversized snapshots before duplicating live entry payloads.
    pub fn snapshot_bounded(
        &self,
        now: i64,
        max_entries: usize,
        max_bytes: usize,
    ) -> Result<Vec<NativeSnapshotEntry>, CacheError> {
        let store = self.store.borrow();
        let mut snapshot = Vec::new();
        let mut bytes = 0_usize;
        for slot in store
            .slots
            .iter()
            .flatten()
            .filter(|slot| slot.times[2] > now)
        {
            bytes = bytes.saturating_add(slot.data.len());
            if snapshot.len() >= max_entries || bytes > max_bytes {
                return Err(CacheError::InvalidConfig);
            }
            snapshot.push(slot.snapshot());
        }
        Ok(snapshot)
    }

    pub fn lookup(&self, key: &[u8], now_unix: i64) -> Result<Option<NativeLookup>, CacheError> {
        if key.is_empty() {
            return Err(CacheError::InvalidKey);
        }
        let mut guard = self.store.borrow_mut();
        let store = &mut *guard;
        let Some(at) = self.find(store, key) else {
            return Ok(None);
        };
        let Some(slot) = store.slots[at].as_ref() else {
            return Ok(None);
        };
        if now_unix >= slot.times[2] {
            self.remove(store, at);
            return Ok(None);
        }
        let (state, response) = if now_unix < slot.times[1] {
            let elapsed = now_unix
                .saturating_sub(slot.times[0])
                .clamp(0, i64::from(u32::MAX));
            let elapsed = u32::try_from(elapsed).unwrap_or(u32::MAX);
            (LookupState::Fresh, wire::age_ttls(slot.response(), elapsed))
        } else if self.config.lazy_cache_ttl_secs > 0 {
            (LookupState::Lazy, wire::set_ttls(slot.response(), 5))
        } else {
            return Ok(None);
        };
        let Ok(response) = response else {
            self.remove(store, at);
            return Err(CacheError::Internal);
        };
        let Some(slot) = store.slots[at].as_mut() else {
            return Ok(None);
        };
        slot.referenced = true;
        Ok(Some(NativeLookup {
            attachment: slot.attachment.clone(),
            state,
            stored_at_unix: slot.times[0],
            message_expires_at_unix: slot.times[1],
            response,
            domain_set: slot.domain_set().to_vec(),
        }))
    }

    #[must_use]
    pub fn len(&self) -> u64 {
        self.store.borrow().live as u64
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Counts entries whose retention window is still live, dropping the
    /// dead ones on the way.
    #[must_use]
    pub fn live_len(&self, now: i64) -> usize {
        let mut store = self.store.borrow_mut();
        let dead: Vec<usize> = store
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.as_ref().is_some_and(|slot| slot.times[2] <= now))
            .map(|(at, _)| at)
            .collect();
        for at in dead {
            self.remove(&mut store, at);
        }
        store.live
    }

    /// Drops every entry and returns the table's memory to the allocator.
    pub fn flush(&self) {
        *self.store.borrow_mut() = Store::default();
    }

    #[cfg(test)]
    fn wall_form(&self, key: &[u8]) -> Option<bool> {
        let store = self.store.borrow();
        let at = self.find(&store, key)?;
        match store.slots[at].as_ref()?.wall {
            WallTimes::None => None,
            WallTimes::Derived(_) => Some(true),
            WallTimes::Exact(_) => Some(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CacheConfig, LookupState, NativeCache};

    const CONFIG: CacheConfig = CacheConfig {
        capacity: 4,
        lazy_cache_ttl_secs: 0,
        flags: 0,
    };

    fn response(ttl: u32, address: [u8; 4]) -> Vec<u8> {
        let mut packet = vec![
            0x12, 0x34, 0x81, 0x80, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x07, b'e',
            b'x', b'a', b'm', b'p', b'l', b'e', 0x03, b'o', b'r', b'g', 0x00, 0x00, 0x01, 0x00,
            0x01, 0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0x00, 0x04,
        ];
        packet.extend_from_slice(&address);
        packet[35..39].copy_from_slice(&ttl.to_be_bytes());
        packet
    }

    fn answer_ttl(packet: &[u8]) -> u32 {
        u32::from_be_bytes(packet[35..39].try_into().expect("answer TTL"))
    }

    #[test]
    fn native_attachment_tracks_entry_replacement_flush_and_import() {
        let cache = NativeCache::new(CONFIG).unwrap();
        let wire = response(60, [192, 0, 2, 1]);
        cache
            .store_timed_with_attachment(
                b"key",
                &wire,
                b"rules",
                [100, 160, 200],
                None,
                Some(super::NativeAttachment::new(7_u64)),
            )
            .unwrap();
        assert_eq!(
            cache
                .lookup(b"key", 101)
                .unwrap()
                .unwrap()
                .attachment
                .unwrap()
                .downcast_ref::<u64>(),
            Some(&7)
        );
        let snapshot = cache.snapshot(101);
        cache.merge_prepared(
            snapshot
                .into_iter()
                .map(|item| super::PreparedNativeEntry::new(item).unwrap())
                .collect(),
        );
        assert_eq!(
            cache
                .lookup(b"key", 101)
                .unwrap()
                .unwrap()
                .attachment
                .unwrap()
                .downcast_ref::<u64>(),
            Some(&7),
            "native snapshots preserve attachment"
        );
        cache
            .store_timed_with_attachment(
                b"key",
                &wire,
                b"rules",
                [100, 160, 200],
                None,
                Some(super::NativeAttachment::new(8_u64)),
            )
            .unwrap();
        cache.store(b"key", &wire, b"", 100, 160, 200).unwrap();
        assert!(
            cache
                .lookup(b"key", 101)
                .unwrap()
                .unwrap()
                .attachment
                .is_none()
        );
        cache.flush();
        assert!(cache.lookup(b"key", 101).unwrap().is_none());
    }

    #[test]
    fn native_cache_objects_are_isolated_and_return_owned_payloads() {
        let first = NativeCache::new(CONFIG).expect("first cache");
        let second = NativeCache::new(CONFIG).expect("second cache");
        let packet = response(60, [192, 0, 2, 1]);

        first
            .store(b"key", &packet, b"domain-a", 100, 160, 200)
            .expect("store");
        assert!(
            second
                .lookup(b"key", 101)
                .expect("isolated lookup")
                .is_none()
        );

        let mut hit = first.lookup(b"key", 101).expect("lookup").expect("hit");
        assert_eq!(hit.state, LookupState::Fresh);
        assert_eq!(hit.domain_set, b"domain-a");
        hit.response[0] = 0;
        hit.domain_set[0] = b'X';

        let fresh = first
            .lookup(b"key", 102)
            .expect("second lookup")
            .expect("hit");
        assert_eq!(answer_ttl(&fresh.response), 58);
        assert_eq!(fresh.response[41..45], packet[41..45]);
        assert_eq!(answer_ttl(&packet), 60);
        assert_eq!(fresh.domain_set, b"domain-a");
    }

    #[test]
    fn native_cache_overwrite_and_expiry_are_exact_without_cumulative_ttl_age() {
        let cache = NativeCache::new(CONFIG).expect("cache");
        let first = response(60, [192, 0, 2, 1]);
        let replacement = response(30, [192, 0, 2, 2]);

        cache
            .store(b"key", &first, &[], 100, 160, 200)
            .expect("first store");
        let first_hit = cache
            .lookup(b"key", 110)
            .expect("first lookup")
            .expect("hit");
        assert_eq!(answer_ttl(&first_hit.response), 50);
        let second_hit = cache
            .lookup(b"key", 111)
            .expect("second lookup")
            .expect("hit");
        assert_eq!(answer_ttl(&second_hit.response), 49);

        cache
            .store(b"key", &replacement, &[], 120, 150, 200)
            .expect("overwrite");
        let overwritten = cache
            .lookup(b"key", 121)
            .expect("overwrite lookup")
            .expect("hit");
        assert_eq!(overwritten.response[41..45], [192, 0, 2, 2]);
        assert_eq!(answer_ttl(&overwritten.response), 29);
        assert!(
            cache
                .lookup(b"key", 149)
                .expect("message expiry boundary predecessor")
                .is_some()
        );
        assert!(
            cache
                .lookup(b"key", 150)
                .expect("message expiry boundary")
                .is_none()
        );

        cache
            .store(b"cache-expiry", &replacement, &[], 200, 260, 205)
            .expect("cache expiry store");
        assert!(
            cache
                .lookup(b"cache-expiry", 204)
                .expect("cache expiry boundary predecessor")
                .is_some()
        );
        assert!(
            cache
                .lookup(b"cache-expiry", 205)
                .expect("cache expiry boundary")
                .is_none()
        );
    }

    #[test]
    fn slots_stay_compact() {
        assert!(std::mem::size_of::<Option<super::Slot>>() <= 80);
        assert_eq!(std::mem::size_of::<super::WallTimes>(), 16);
    }

    #[test]
    fn clock_eviction_keeps_referenced_and_drops_expired_first() {
        let cache = NativeCache::new(CONFIG).expect("cache");
        let packet = response(60, [192, 0, 2, 1]);
        for key in [b"a", b"b", b"c", b"d"] {
            cache.store(key, &packet, &[], 100, 160, 200).unwrap();
        }
        // "a" is used; "b" is rewritten (so referenced) but dead at the next store.
        assert!(cache.lookup(b"a", 101).unwrap().is_some());
        cache.store(b"b", &packet, &[], 50, 60, 101).unwrap();
        cache.store(b"e", &packet, &[], 102, 160, 200).unwrap();
        assert_eq!(cache.len(), 4);
        assert!(
            cache.lookup(b"c", 102).unwrap().is_some(),
            "the dead entry went first"
        );
        assert!(cache.lookup(b"b", 100).unwrap().is_none());
        assert!(cache.lookup(b"a", 102).unwrap().is_some());
        cache.store(b"f", &packet, &[], 103, 160, 200).unwrap();
        cache.store(b"g", &packet, &[], 104, 160, 200).unwrap();
        assert!(
            cache.lookup(b"a", 105).unwrap().is_some(),
            "the used entry survives a scan"
        );
        assert_eq!(cache.len(), 4);
    }

    #[test]
    fn wall_times_round_trip_in_compact_and_fallback_form() {
        const MAX: i64 = i64::MAX;
        const MIN: i64 = i64::MIN;
        type Case = ([i64; 3], Option<[i64; 3]>, Option<bool>);
        let wrapped = MAX.wrapping_add(MAX.wrapping_sub(-1));
        // Each case: runtime times, wall times, compact form expected.
        let cases: [Case; 13] = [
            ([100, 160, 200], Some([1000, 1060, 1100]), Some(true)),
            ([7, 37, 37], Some([1000, 1030, 1030]), Some(true)),
            ([0, 0, 0], Some([0, 0, 0]), Some(true)),
            ([1, 2, 3], Some([1, 2, 3]), Some(true)),
            ([0, MAX, MAX], Some([0, MAX, MAX]), Some(true)),
            ([MIN, MIN, 0], Some([MIN, MIN, 0]), Some(true)),
            // The derivation wraps here and still reproduces the input exactly.
            ([-1, MAX, MAX], Some([MAX, wrapped, wrapped]), Some(true)),
            ([0, 0, 0], Some([900, 999, 2000]), Some(false)),
            ([0, 0, 0], Some([1, 2, 3]), Some(false)),
            ([100, 160, 200], Some([1000, 999, 1060]), Some(false)),
            ([100, 160, 200], Some([1001, 1060, 1060]), Some(false)),
            ([-1, MAX, MAX], Some([MAX, MAX, MAX]), Some(false)),
            ([100, 160, 200], None, None),
        ];
        let config = CacheConfig {
            capacity: 10_000,
            ..CONFIG
        };
        let first = NativeCache::new(config).unwrap();
        let wire = response(60, [192, 0, 2, 1]);
        for (index, (times, wall, compact)) in cases.iter().enumerate() {
            let key = format!("key-{index}");
            first
                .store_timed(key.as_bytes(), &wire, b"rules", *times, *wall)
                .unwrap();
            let form = first.wall_form(key.as_bytes());
            assert_eq!(form, *compact, "case {index}");
        }
        let check = |cache: &NativeCache, label: &str| {
            let mut snapshot = cache.snapshot(MIN);
            snapshot.sort_by(|a, b| a.key.cmp(&b.key));
            assert_eq!(snapshot.len(), cases.len(), "{label}");
            let mut expected: Vec<_> = cases
                .iter()
                .enumerate()
                .map(|(index, case)| (format!("key-{index}").into_bytes(), case))
                .collect();
            expected.sort_by(|a, b| a.0.cmp(&b.0));
            for (item, (key, (times, wall, _))) in snapshot.iter().zip(&expected) {
                assert_eq!(&item.key, key, "{label}");
                assert_eq!(item.times, *times, "{label}");
                assert_eq!(item.wall_times, *wall, "{label}");
                assert_eq!(item.response, wire, "{label}");
                assert_eq!(item.domain_set, b"rules", "{label}");
            }
            snapshot
        };
        let snapshot = check(&first, "stored");
        let second = NativeCache::new(config).unwrap();
        second.merge_prepared(
            snapshot
                .into_iter()
                .map(|item| super::PreparedNativeEntry::new(item).unwrap())
                .collect(),
        );
        check(&second, "imported");
        let hit = second.lookup(b"key-0", 110).unwrap().unwrap();
        assert_eq!(
            (hit.state, hit.stored_at_unix, hit.message_expires_at_unix),
            (LookupState::Fresh, 100, 160)
        );
        assert_eq!(answer_ttl(&hit.response), 50);
    }

    #[test]
    fn live_len_counts_live_entries_and_drops_dead_ones() {
        let cache = NativeCache::new(CONFIG).expect("cache");
        let packet = response(60, [192, 0, 2, 1]);
        cache.store(b"dead", &packet, &[], 100, 160, 200).unwrap();
        cache.store(b"live", &packet, &[], 100, 160, 300).unwrap();
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.live_len(199), 2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.live_len(200), 1);
        assert_eq!(cache.len(), 1, "the expired entry is gone");
        assert!(cache.lookup(b"live", 150).unwrap().is_some());
    }

    #[test]
    fn native_cache_rejects_malformed_wire_and_keeps_capacity_bounded() {
        let cache = NativeCache::new(CONFIG).expect("cache");
        let packet = response(60, [192, 0, 2, 3]);
        let mut malformed = packet.clone();
        malformed.truncate(20);
        assert_eq!(
            cache.store(b"bad", &malformed, &[], 100, 160, 200),
            Err(super::CacheError::InvalidResponse)
        );

        for (key, address) in [
            (b"key-0", [192, 0, 2, 4]),
            (b"key-1", [192, 0, 2, 5]),
            (b"key-2", [192, 0, 2, 6]),
            (b"key-3", [192, 0, 2, 7]),
            (b"key-4", [192, 0, 2, 8]),
        ] {
            cache
                .store(key, &response(60, address), &[], 100, 160, 200)
                .expect("store");
        }
        assert!(cache.len() <= CONFIG.capacity);
    }

    #[test]
    fn flush_atomically_replaces_store_and_drops_entries() {
        let cache = NativeCache::new(CONFIG).expect("cache");
        let packet = response(60, [192, 0, 2, 9]);
        let attachment = super::NativeAttachment::new("owned");
        let weak = attachment.downgrade();
        cache
            .store_timed_with_attachment(
                b"k1",
                &packet,
                b"cn",
                [100, 160, 200],
                None,
                Some(attachment),
            )
            .unwrap();
        assert_eq!(cache.len(), 1);
        cache.flush();
        assert_eq!(
            cache.store.borrow().slots.capacity(),
            0,
            "flush frees the table"
        );
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.live_len(150), 0);
        assert!(weak.upgrade().is_none(), "old entries must drop on flush");
    }
}
