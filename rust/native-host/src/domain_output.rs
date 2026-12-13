//! The `domain_output` plugin: counts the query names that pass through a
//! sequence, persists them (`file_stat`, `file_rule`, `gen_rule`) and
//! publishes the generated rule list to a `domain_set_light`. (Learned routes
//! moved to `route_learner`; see `route_learner.rs`.)
//!
//! Recording is a hash-map update on the DNS thread; every write works on a
//! snapshot and runs on the blocking pool through a same-directory temporary
//! file, so a failed write keeps the previous file. See
//! `docs/rust/contracts/native-domain-output.md`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use atomdns_dns_core::QuestionInfo;
use atomdns_upstream_core::TransportCancellation;

use crate::config::providers::presentation_name_with;
use crate::local_url::{self, LocalApi, Target};
use crate::rule_sources::Reply;

/// Distinct keys held at once. The reference grows without bound; new keys
/// beyond this are not recorded (existing keys keep counting).
pub(crate) const MAX_KEYS: usize = 262_144;
/// How long a cached calendar date may be stale.
const DATE_REFRESH: Duration = Duration::from_secs(60);
/// Deadline of one `domain_set_url` push.
const PUSH_TIMEOUT: Duration = Duration::from_secs(5);
const TEXT: &str = "text/plain; charset=utf-8";

/// The validated arguments of one plugin.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) file_stat: Option<PathBuf>,
    pub(crate) file_rule: Option<PathBuf>,
    pub(crate) gen_rule: Option<PathBuf>,
    pub(crate) pattern: String,
    pub(crate) appended_string: String,
    /// Records since the last write that trigger an early write; `<= 0` never.
    pub(crate) max_entries: i64,
    pub(crate) dump_interval: Duration,
    pub(crate) domain_set_url: String,
    pub(crate) enable_flags: bool,
    /// The effective generation switch (YAML, plugin and master settings).
    pub(crate) enabled: bool,
    /// Most distinct keys held at once ([`MAX_KEYS`] unless a test lowers it).
    pub(crate) max_keys: usize,
}

impl Settings {
    /// The files this plugin writes.
    pub(crate) fn files(&self) -> Vec<PathBuf> {
        [&self.file_stat, &self.file_rule, &self.gen_rule]
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Periodic,
    Flush,
    Save,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum Phase {
    Running = 0,
    /// A newer view owns the files: nothing is recorded or written any more.
    Fenced = 1,
    Closed = 2,
}

impl Phase {
    const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Running,
            1 => Self::Fenced,
            _ => Self::Closed,
        }
    }
}

const EMPTY_BUCKET: u32 = u32::MAX;
const STACK_KEY_MAX: usize = 288;

#[derive(Clone, Copy)]
struct StatSlot {
    offset: u32,
    len: u16,
    date_idx: u16,
    count: u64,
}

enum RecordOutcome {
    Updated,
    Inserted,
    AtCap,
}

/// Contiguous arena storing all recorded domain keys in three large buffers
/// (`bytes`, `slots`, `buckets`) rather than up to 262,144 individual small
/// `Box<str>` heap allocations. Keeps `domain_output` out of mimalloc's
/// 48B/64B pages so DNS caches and audit records can actually return freed
/// pages to the OS, cuts RAM per key by ~2x, and makes periodic snapshots
/// fast contiguous `Vec` clones instead of hundreds of thousands of `String`
/// allocations on the DNS thread.
#[derive(Default)]
struct StatArena {
    bytes: Vec<u8>,
    slots: Vec<StatSlot>,
    buckets: Vec<u32>,
    dates: Vec<Arc<str>>,
}

#[derive(Clone, Default)]
struct ArenaSnapshot {
    bytes: Vec<u8>,
    slots: Vec<StatSlot>,
    dates: Vec<Arc<str>>,
}

impl ArenaSnapshot {
    fn key(&self, slot: StatSlot) -> &str {
        let start = slot.offset as usize;
        let end = start + usize::from(slot.len);
        std::str::from_utf8(&self.bytes[start..end]).expect("UTF-8 stat key")
    }

    fn date(&self, slot: StatSlot) -> &str {
        self.dates
            .get(usize::from(slot.date_idx))
            .map_or("", AsRef::as_ref)
    }
}

fn hash_stat_key(bytes: &[u8]) -> usize {
    let mut hash: usize = 2_166_136_261;
    for &byte in bytes {
        hash ^= usize::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

impl StatArena {
    fn len(&self) -> usize {
        self.slots.len()
    }

    fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    fn key(&self, slot: StatSlot) -> &str {
        let start = slot.offset as usize;
        let end = start + usize::from(slot.len);
        std::str::from_utf8(&self.bytes[start..end]).expect("UTF-8 stat key")
    }

    fn date(&self, slot: StatSlot) -> &Arc<str> {
        &self.dates[usize::from(slot.date_idx)]
    }

    fn intern_date(&mut self, date: &Arc<str>) -> u16 {
        if let Some((idx, last)) = self.dates.iter().enumerate().next_back()
            && last.as_ref() == date.as_ref()
        {
            return u16::try_from(idx).unwrap_or(u16::MAX);
        }
        if let Some(idx) = self.dates.iter().position(|d| d.as_ref() == date.as_ref()) {
            return u16::try_from(idx).unwrap_or(u16::MAX);
        }
        if self.dates.len() < usize::from(u16::MAX) {
            let idx = self.dates.len();
            self.dates.push(Arc::clone(date));
            u16::try_from(idx).unwrap_or(u16::MAX)
        } else {
            u16::MAX.saturating_sub(1)
        }
    }

    fn grow_buckets(&mut self) {
        let new_cap = (self.buckets.len().saturating_mul(2)).max(64);
        let mask = new_cap - 1;
        let mut next = vec![EMPTY_BUCKET; new_cap];
        for (slot_idx, slot) in self.slots.iter().enumerate() {
            let start = slot.offset as usize;
            let end = start + usize::from(slot.len);
            let mut pos = hash_stat_key(&self.bytes[start..end]) & mask;
            while next[pos] != EMPTY_BUCKET {
                pos = (pos + 1) & mask;
            }
            next[pos] = u32::try_from(slot_idx).expect("slot fits u32");
        }
        self.buckets = next;
    }

    fn find_slot(&self, key: &[u8]) -> Option<usize> {
        if self.buckets.is_empty() {
            return None;
        }
        let mask = self.buckets.len() - 1;
        let mut pos = hash_stat_key(key) & mask;
        loop {
            let entry = self.buckets[pos];
            if entry == EMPTY_BUCKET {
                return None;
            }
            let idx = entry as usize;
            let slot = self.slots[idx];
            let start = slot.offset as usize;
            let end = start + usize::from(slot.len);
            if &self.bytes[start..end] == key {
                return Some(idx);
            }
            pos = (pos + 1) & mask;
        }
    }

    fn record_key(&mut self, key: &str, date_idx: u16, max_keys: usize) -> RecordOutcome {
        let key_bytes = key.as_bytes();
        if let Some(idx) = self.find_slot(key_bytes) {
            let slot = &mut self.slots[idx];
            slot.count = slot.count.saturating_add(1);
            slot.date_idx = date_idx;
            return RecordOutcome::Updated;
        }
        if self.slots.len() >= max_keys {
            return RecordOutcome::AtCap;
        }
        let Ok(offset) = u32::try_from(self.bytes.len()) else {
            return RecordOutcome::AtCap;
        };
        let Ok(len) = u16::try_from(key_bytes.len()) else {
            return RecordOutcome::AtCap;
        };
        if self.buckets.is_empty() || (self.slots.len() + 1) * 10 >= self.buckets.len() * 7 {
            self.grow_buckets();
        }
        let slot_idx = self.slots.len();
        self.bytes.extend_from_slice(key_bytes);
        self.slots.push(StatSlot {
            offset,
            len,
            date_idx,
            count: 1,
        });
        let mask = self.buckets.len() - 1;
        let mut pos = hash_stat_key(key_bytes) & mask;
        while self.buckets[pos] != EMPTY_BUCKET {
            pos = (pos + 1) & mask;
        }
        self.buckets[pos] = u32::try_from(slot_idx).expect("slot fits u32");
        RecordOutcome::Inserted
    }

    fn insert_loaded(&mut self, key: &str, count: u64, date_idx: u16) {
        let key_bytes = key.as_bytes();
        if let Some(idx) = self.find_slot(key_bytes) {
            let slot = &mut self.slots[idx];
            slot.count = count;
            slot.date_idx = date_idx;
            return;
        }
        let Ok(offset) = u32::try_from(self.bytes.len()) else {
            return;
        };
        let Ok(len) = u16::try_from(key_bytes.len()) else {
            return;
        };
        if self.buckets.is_empty() || (self.slots.len() + 1) * 10 >= self.buckets.len() * 7 {
            self.grow_buckets();
        }
        let slot_idx = self.slots.len();
        self.bytes.extend_from_slice(key_bytes);
        self.slots.push(StatSlot {
            offset,
            len,
            date_idx,
            count,
        });
        let mask = self.buckets.len() - 1;
        let mut pos = hash_stat_key(key_bytes) & mask;
        while self.buckets[pos] != EMPTY_BUCKET {
            pos = (pos + 1) & mask;
        }
        self.buckets[pos] = u32::try_from(slot_idx).expect("slot fits u32");
    }

    fn snapshot(&self) -> ArenaSnapshot {
        ArenaSnapshot {
            bytes: self.bytes.clone(),
            slots: self.slots.clone(),
            dates: self.dates.clone(),
        }
    }
}

struct State {
    stats: StatArena,
    /// Records since the last write (the early-write trigger).
    since_write: i64,
    today: Arc<str>,
    today_at: std::time::Instant,
    warned_cap: bool,
}

impl State {
    fn today_index(&mut self) -> u16 {
        if self.today_at.elapsed() >= DATE_REFRESH {
            self.refresh_date();
        }
        let today = Arc::clone(&self.today);
        self.stats.intern_date(&today)
    }

    fn refresh_date(&mut self) {
        let date = crate::local_time::local_date();
        if *self.today != *date {
            self.today = Arc::from(date);
        }
        self.today_at = std::time::Instant::now();
    }
}

#[cfg(test)]
#[derive(Clone)]
struct Row {
    key: String,
    count: u64,
    date: Arc<str>,
}

struct Env {
    api: LocalApi,
    /// Where the generated list goes; `None` without `domain_set_url`.
    target: Option<Target>,
}

/// The runtime owner of one `domain_output` plugin.
pub struct DomainOutput {
    pub tag: String,
    settings: Arc<Settings>,
    /// Always on until the settings layer (M1-f) drives it.
    enabled: AtomicBool,
    state: Mutex<State>,
    seq: AtomicU64,
    last_written: Arc<Mutex<u64>>,
    wake: tokio::sync::Notify,
    phase: AtomicU8,
    started: AtomicBool,
    cancel: TransportCancellation,
    jobs: Mutex<tokio::task::JoinSet<()>>,
    env: Mutex<Option<Env>>,
    pending_push: Mutex<Option<Vec<String>>>,
    pushing: AtomicBool,
}

/// The compiled plugin: the external it is dispatched as, and its owner.
pub struct DomainOutputConfig {
    pub tag: String,
    pub executable: atomdns_sequence_core::ExecutableId,
    pub runtime: Arc<DomainOutput>,
}

impl DomainOutput {
    fn load_phase(&self) -> Phase {
        Phase::from_u8(self.phase.load(Ordering::Acquire))
    }

    pub(crate) fn new(tag: &str, settings: Settings) -> Self {
        let enabled = settings.enabled;
        Self {
            tag: tag.to_owned(),
            settings: Arc::new(settings),
            enabled: AtomicBool::new(enabled),
            state: Mutex::new(State {
                stats: StatArena::default(),
                since_write: 0,
                today: Arc::from(crate::local_time::local_date()),
                today_at: std::time::Instant::now(),
                warned_cap: false,
            }),
            seq: AtomicU64::new(0),
            last_written: Arc::new(Mutex::new(0)),
            wake: tokio::sync::Notify::new(),
            phase: AtomicU8::new(Phase::Running as u8),
            started: AtomicBool::new(false),
            cancel: TransportCancellation::new(),
            jobs: Mutex::new(tokio::task::JoinSet::new()),
            env: Mutex::new(None),
            pending_push: Mutex::new(None),
            pushing: AtomicBool::new(false),
        }
    }

    // ----- recording ---------------------------------------------------------

    /// Counts the question of one query. `raw` is the query as it is now.
    pub(crate) fn record(&self, raw: &[u8], question: &QuestionInfo) {
        if !self.enabled.load(Ordering::Relaxed) || self.load_phase() != Phase::Running {
            return;
        }
        let trigger = presentation_name_with(&question.qname_wire, |presentation| {
            let Some(presentation) = presentation else {
                return false;
            };
            let name = presentation.strip_suffix('.').unwrap_or(presentation);
            if name.is_empty() {
                return false;
            }
            let (ad, cd) = if self.settings.enable_flags {
                query_flags(raw)
            } else {
                (false, false)
            };
            let suffix_len = usize::from(ad) * 3 + usize::from(cd) * 3;
            let mut stack_buf = [0u8; STACK_KEY_MAX];
            let heap_key;
            let key: &str = if name.len() + suffix_len <= STACK_KEY_MAX {
                let mut pos = 0usize;
                for &byte in name.as_bytes() {
                    stack_buf[pos] = byte.to_ascii_lowercase();
                    pos += 1;
                }
                if ad {
                    stack_buf[pos..pos + 3].copy_from_slice(b"|AD");
                    pos += 3;
                }
                if cd {
                    stack_buf[pos..pos + 3].copy_from_slice(b"|CD");
                    pos += 3;
                }
                std::str::from_utf8(&stack_buf[..pos]).expect("ASCII domain key")
            } else {
                let mut owned = name.to_ascii_lowercase();
                if ad {
                    owned.push_str("|AD");
                }
                if cd {
                    owned.push_str("|CD");
                }
                heap_key = owned;
                heap_key.as_str()
            };
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let date_idx = state.today_index();
            match state
                .stats
                .record_key(key, date_idx, self.settings.max_keys)
            {
                RecordOutcome::Updated | RecordOutcome::Inserted => {
                    state.since_write += 1;
                    self.settings.max_entries > 0 && state.since_write >= self.settings.max_entries
                }
                RecordOutcome::AtCap => {
                    if !state.warned_cap {
                        state.warned_cap = true;
                        crate::diag::warn_line!(
                            "{}: {} distinct names recorded; new names are not recorded",
                            self.tag,
                            self.settings.max_keys
                        );
                    }
                    false
                }
            }
        });
        if trigger {
            self.wake.notify_one();
        }
    }

    // ----- lifecycle ---------------------------------------------------------

    /// Loads the statistics file and starts the periodic writer. Called when
    /// the host (or a newly installed view) starts serving.
    pub(crate) fn start(self: &Arc<Self>, api: &LocalApi) {
        if self.started.swap(true, Ordering::AcqRel) || self.load_phase() != Phase::Running {
            return;
        }
        self.load();
        let url = &self.settings.domain_set_url;
        *self.env.lock().unwrap_or_else(PoisonError::into_inner) = Some(Env {
            api: api.clone(),
            target: (!url.is_empty()).then(|| local_url::exact(url, api.api)),
        });
        let this = Arc::clone(self);
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .spawn_local(async move {
                this.run().await;
            });
    }

    /// A newer view takes over: save what this one holds, synchronously, and
    /// never write again. Called before the new view starts, so the new view
    /// loads the saved file.
    pub(crate) fn fence(&self) {
        if self.load_phase() != Phase::Running {
            return;
        }
        self.phase.store(Phase::Fenced as u8, Ordering::Release);
        self.cancel.cancel();
        if self.started.load(Ordering::Acquire) {
            let snapshot = self.snapshot();
            let seq = self.next_seq();
            // A publication still in flight writes the provider's file (usually
            // `file_rule` too) after this save; leave the rule files to it.
            let rules = !self.pushing.load(Ordering::Acquire)
                && self
                    .pending_push
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_none();
            if let Err(error) =
                persist_snapshot(&self.settings, &self.last_written, seq, &snapshot, rules)
            {
                crate::diag::error_line!("{}: final save failed: {error}", self.tag);
            }
        }
    }

    /// Stops the writer and, unless a newer view took over, saves once more.
    pub(crate) async fn close(&self) {
        let was = Phase::from_u8(self.phase.swap(Phase::Closed as u8, Ordering::AcqRel));
        self.cancel.cancel();
        let mut jobs =
            std::mem::take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner));
        while jobs.join_next().await.is_some() {}
        if was == Phase::Running && self.started.load(Ordering::Acquire) {
            let snapshot = self.snapshot();
            let seq = self.next_seq();
            let settings = Arc::clone(&self.settings);
            let last = Arc::clone(&self.last_written);
            let tag = self.tag.clone();
            match tokio::task::spawn_blocking(move || {
                persist_snapshot(&settings, &last, seq, &snapshot, true)
            })
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => crate::diag::error_line!("{tag}: final save failed: {error}"),
                Err(error) => crate::diag::error_line!("{tag}: final save failed: {error}"),
            }
        }
    }

    async fn run(self: Arc<Self>) {
        let period = self.settings.dump_interval;
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return,
                _ = ticker.tick() => {}
                () = self.wake.notified() => {}
            }
            if let Err(error) = self.write(Mode::Periodic).await {
                crate::diag::error_line!("{}: periodic write failed: {error}", self.tag);
            }
        }
    }

    // ----- persistence -------------------------------------------------------

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn snapshot(&self) -> ArenaSnapshot {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.since_write = 0;
        state.stats.snapshot()
    }

    /// One write in `mode`: snapshot on this thread, files on the blocking
    /// pool, then (except at shutdown) publish the name list.
    async fn write(self: &Arc<Self>, mode: Mode) -> Result<(), String> {
        let mut flushed = false;
        let snapshot = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.refresh_date();
            match mode {
                Mode::Periodic => {
                    if !self.enabled.load(Ordering::Relaxed) || state.stats.is_empty() {
                        return Ok(());
                    }
                }
                Mode::Flush => {
                    state.stats = StatArena::default();
                    state.warned_cap = false;
                    flushed = true;
                }
                Mode::Save | Mode::Shutdown => {}
            }
            state.since_write = 0;
            state.stats.snapshot()
        };
        if flushed {
            crate::memory::release_free_memory();
        }
        let seq = self.next_seq();
        let settings = Arc::clone(&self.settings);
        let last = Arc::clone(&self.last_written);
        let names = tokio::task::spawn_blocking(move || {
            persist_snapshot(&settings, &last, seq, &snapshot, true)
        })
        .await
        .map_err(|error| error.to_string())??;
        if mode != Mode::Shutdown
            && let Some(names) = names
        {
            self.schedule_push(names);
        }
        Ok(())
    }

    fn load(&self) {
        let Some(path) = &self.settings.file_stat else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let today_idx = state.today_index();
        let mut dates: HashMap<&str, u16> = HashMap::new();
        for line in text.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (count, date, key) = match fields.as_slice() {
                [count, key] => (*count, None, *key),
                [count, date, key, ..] => (*count, Some(*date), *key),
                _ => continue,
            };
            let date_idx = if let Some(date) = date {
                if let Some(&idx) = dates.get(date) {
                    idx
                } else {
                    let shared: Arc<str> = Arc::from(date);
                    let idx = state.stats.intern_date(&shared);
                    dates.insert(date, idx);
                    idx
                }
            } else {
                today_idx
            };
            state
                .stats
                .insert_loaded(key, count.parse().unwrap_or(0), date_idx);
        }
    }

    // ----- rule publication --------------------------------------------------

    /// Queues `names` for publication; a newer list replaces one still waiting.
    fn schedule_push(self: &Arc<Self>, names: Vec<String>) {
        if self.load_phase() != Phase::Running {
            return;
        }
        {
            let env = self.env.lock().unwrap_or_else(PoisonError::into_inner);
            if env.as_ref().is_none_or(|env| env.target.is_none()) {
                return;
            }
        }
        *self
            .pending_push
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(names);
        if self.pushing.swap(true, Ordering::AcqRel) {
            return;
        }
        let this = Arc::clone(self);
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        while jobs.try_join_next().is_some() {}
        jobs.spawn_local(async move {
            loop {
                let next = this
                    .pending_push
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let Some(names) = next else { break };
                if this.cancel.is_cancelled() {
                    break;
                }
                this.push(&names).await;
            }
            this.pushing.store(false, Ordering::Release);
        });
    }

    async fn push(&self, names: &[String]) {
        let values: Vec<String> = names.iter().map(|name| format!("full:{name}")).collect();
        let body = serde_json::to_vec(&serde_json::json!({ "values": values })).unwrap_or_default();
        let (api, target) = {
            let env = self.env.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(Env {
                api,
                target: Some(target),
            }) = env.as_ref()
            else {
                return;
            };
            (api.clone(), target.clone())
        };
        // An in-process call is never dropped half way (its file write runs on
        // the blocking pool and the provider lock is held across it); an HTTP
        // one is bounded by `PUSH_TIMEOUT` inside `call`.
        match api
            .call("POST", &target, Some(&body), PUSH_TIMEOUT, &self.cancel)
            .await
        {
            Ok((status, _)) if status < 400 => {}
            Ok((status, reply)) => crate::diag::error_line!(
                "{}: publishing the rules answered {status}: {}",
                self.tag,
                String::from_utf8_lossy(&reply).trim()
            ),
            Err(error) => {
                crate::diag::error_line!("{}: publishing the rules failed: {error}", self.tag);
            }
        }
    }

    // ----- HTTP ----------------------------------------------------------------

    /// `GET /flush`, `/save`, `/show`, `/restartall` on `/plugins/<tag>/`.
    pub(crate) async fn handle(self: &Arc<Self>, method: &str, action: &str, query: &str) -> Reply {
        match (action, method) {
            ("flush" | "save" | "show" | "restartall", "GET") => {}
            ("flush" | "save" | "show" | "restartall", _) => return reply(405, None, Vec::new()),
            _ => return text(404, "404 page not found\n"),
        }
        match action {
            "show" => self.show(query),
            "restartall" => text(
                501,
                "restart is not supported by this host; restart the service instead\n",
            ),
            _ if self.load_phase() != Phase::Running || !self.started.load(Ordering::Acquire) => {
                text(503, "host is applying configuration\n")
            }
            "flush" => match self.write(Mode::Flush).await {
                Ok(()) => reply(200, Some(TEXT), b"domain_output flushed".to_vec()),
                Err(error) => text(500, &format!("{error}\n")),
            },
            _ => match self.write(Mode::Save).await {
                Ok(()) => reply(200, Some(TEXT), b"domain_output saved".to_vec()),
                Err(error) => text(500, &format!("{error}\n")),
            },
        }
    }

    fn show(&self, query: &str) -> Reply {
        let (mut search, mut limit, mut offset) = (None, None, None);
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let slot = match name {
                "q" => &mut search,
                "limit" => &mut limit,
                "offset" => &mut offset,
                _ => continue,
            };
            if slot.is_none() {
                *slot = Some(decode(value));
            }
        }
        let search = search.unwrap_or_default().to_lowercase();
        let limit = match limit.and_then(|value| value.parse::<i64>().ok()) {
            Some(limit) if limit > 0 => limit,
            _ => 100,
        };
        let offset = offset
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let window = usize::try_from(offset.saturating_add(limit)).unwrap_or(usize::MAX);
        let mut rows: Vec<(u64, Arc<str>, String)> = Vec::new();
        let mut total = 0_usize;
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            for &slot in &state.stats.slots {
                let key = state.stats.key(slot);
                if !search.is_empty() && !key.to_lowercase().contains(&search) {
                    continue;
                }
                total += 1;
                rows.push((
                    slot.count,
                    Arc::clone(state.stats.date(slot)),
                    key.to_owned(),
                ));
            }
        }
        let order = |a: &(u64, Arc<str>, String), b: &(u64, Arc<str>, String)| {
            b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2))
        };
        if rows.len() > window {
            rows.select_nth_unstable_by(window, order);
            rows.truncate(window);
        }
        rows.sort_by(order);
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        let mut body = String::new();
        for (count, date, key) in rows.iter().skip(skip) {
            body.push_str(&format!("{count:010} {date} {key}\n"));
        }
        let mut response = reply(200, Some(TEXT), body.into_bytes());
        response.headers = vec![
            ("X-Total-Count", total.to_string()),
            ("Access-Control-Expose-Headers", "X-Total-Count".to_owned()),
        ];
        response
    }

    /// Test access: the number of distinct keys held.
    #[doc(hidden)]
    #[must_use]
    pub fn key_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats
            .len()
    }

    /// Test access: waits until no publication job is left.
    #[doc(hidden)]
    pub async fn settle(&self) {
        loop {
            if !self.pushing.load(Ordering::Acquire)
                && self
                    .pending_push
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn reply(status: u16, content_type: Option<&'static str>, body: Vec<u8>) -> Reply {
    Reply {
        status,
        content_type,
        body,
        headers: Vec::new(),
    }
}

fn text(status: u16, body: &str) -> Reply {
    reply(status, Some(TEXT), body.as_bytes().to_vec())
}

fn decode(value: &str) -> String {
    let value = value.replace('+', " ");
    crate::api::decode_plugin_tag(&value).map_or(value.clone(), std::borrow::Cow::into_owned)
}

/// AD and CD of a query wire. The reference also tests EDNS DO, but it does so
/// on a query whose OPT the server has already replaced by a fresh one without
/// DO, so DO never appears in a key; neither does it here.
fn query_flags(raw: &[u8]) -> (bool, bool) {
    raw.get(3).map_or((false, false), |flags| {
        (flags & 0x20 != 0, flags & 0x10 != 0)
    })
}

/// Sorts a compact arena snapshot and writes the three files off the DNS
/// thread. Returns the distinct names in file order, or `None` when a newer
/// snapshot was already written.
fn persist_snapshot(
    settings: &Settings,
    last_written: &Mutex<u64>,
    seq: u64,
    snapshot: &ArenaSnapshot,
    rules: bool,
) -> Result<Option<Vec<String>>, String> {
    let mut sorted: Vec<usize> = (0..snapshot.slots.len()).collect();
    sorted.sort_by(|&a, &b| {
        let sa = snapshot.slots[a];
        let sb = snapshot.slots[b];
        sb.count
            .cmp(&sa.count)
            .then_with(|| snapshot.key(sa).cmp(snapshot.key(sb)))
    });
    let mut names: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &idx in &sorted {
        let key = snapshot.key(snapshot.slots[idx]);
        let name = key.split('|').next().unwrap_or_default();
        if seen.insert(name) {
            names.push(name.to_owned());
        }
    }
    let mut guard = last_written
        .lock()
        .map_err(|_| "write lock poisoned".to_owned())?;
    if seq <= *guard {
        return Ok(None);
    }
    let mut failure = None;
    let mut write = |path: Option<&Path>, render: &dyn Fn() -> Vec<u8>| {
        if let Some(path) = path
            && let Err(error) = write_file(path, &render())
        {
            failure.get_or_insert(format!("{}: {error}", path.display()));
        }
    };
    write(settings.file_stat.as_deref(), &|| {
        let mut out = String::with_capacity(snapshot.bytes.len() + sorted.len() * 24);
        for &idx in &sorted {
            let slot = snapshot.slots[idx];
            let _ = writeln!(
                out,
                "{:010} {} {}",
                slot.count,
                snapshot.date(slot),
                snapshot.key(slot)
            );
        }
        out.into_bytes()
    });
    write(settings.file_rule.as_deref().filter(|_| rules), &|| {
        let mut out = String::new();
        for name in &names {
            out.push_str("full:");
            out.push_str(name);
            out.push('\n');
        }
        out.into_bytes()
    });
    write(settings.gen_rule.as_deref().filter(|_| rules), &|| {
        let mut out = String::new();
        if !settings.pattern.is_empty() {
            if !settings.appended_string.is_empty() {
                out.push_str(&settings.appended_string);
                out.push('\n');
            }
            for name in &names {
                out.push_str(&settings.pattern.replace("DOMAIN", name));
                out.push('\n');
            }
        }
        out.into_bytes()
    });
    *guard = seq;
    drop(guard);
    failure.map_or(Ok(Some(names)), Err)
}

#[cfg(test)]
fn persist(
    settings: &Settings,
    last_written: &Mutex<u64>,
    seq: u64,
    rows: &[Row],
    rules: bool,
) -> Result<Option<Vec<String>>, String> {
    let mut arena = StatArena::default();
    for row in rows {
        let date_idx = arena.intern_date(&row.date);
        arena.insert_loaded(&row.key, row.count, date_idx);
    }
    persist_snapshot(settings, last_written, seq, &arena.snapshot(), rules)
}

fn write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::rule_sources::write_atomically(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(name: &str, flags: u8) -> Vec<u8> {
        let mut out = vec![0, 1, 0, flags, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            out.push(u8::try_from(label.len()).unwrap());
            out.extend(label.as_bytes());
        }
        out.push(0);
        out.extend([0, 1, 0, 1]);
        out
    }

    #[test]
    fn flags_come_from_the_header() {
        assert_eq!(query_flags(&wire("a.example", 0x20)), (true, false));
        assert_eq!(query_flags(&wire("a.example", 0x10)), (false, true));
        assert_eq!(query_flags(&wire("a.example", 0)), (false, false));
        assert_eq!(query_flags(&[0, 1]), (false, false));
    }

    #[test]
    fn a_stale_snapshot_never_overwrites_a_newer_one() {
        let dir = std::env::temp_dir().join(format!("domain-output-seq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let settings = Settings {
            file_stat: Some(dir.join("stat.txt")),
            file_rule: Some(dir.join("rule.txt")),
            gen_rule: None,
            pattern: String::new(),
            appended_string: String::new(),
            max_entries: 0,
            dump_interval: Duration::from_secs(60),
            domain_set_url: String::new(),
            enable_flags: false,
            enabled: true,
            max_keys: MAX_KEYS,
        };
        let last = Mutex::new(0);
        let row = |key: &str, count| Row {
            key: key.to_owned(),
            count,
            date: Arc::from("2026-10-08"),
        };
        persist(&settings, &last, 2, &[row("new.example", 9)], true).unwrap();
        assert!(
            persist(&settings, &last, 1, &[row("old.example", 1)], true)
                .unwrap()
                .is_none()
        );
        let stat = std::fs::read_to_string(dir.join("stat.txt")).unwrap();
        assert_eq!(stat, "0000000009 2026-10-08 new.example\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_are_sorted_deduplicated_and_formatted_like_the_reference() {
        let dir = std::env::temp_dir().join(format!("domain-output-fmt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let settings = Settings {
            file_stat: Some(dir.join("stat.txt")),
            file_rule: Some(dir.join("rule.txt")),
            gen_rule: Some(dir.join("gen.txt")),
            pattern: "[/DOMAIN/]127.0.0.1".to_owned(),
            appended_string: "udp://1".to_owned(),
            max_entries: 0,
            dump_interval: Duration::from_secs(60),
            domain_set_url: String::new(),
            enable_flags: true,
            enabled: true,
            max_keys: MAX_KEYS,
        };
        let row = |key: &str, count| Row {
            key: key.to_owned(),
            count,
            date: Arc::from("2026-10-08"),
        };
        let names = persist(
            &settings,
            &Mutex::new(0),
            1,
            &[
                row("b.example", 2),
                row("a.example|AD|CD", 7),
                row("a.example", 1),
            ],
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(names, ["a.example", "b.example"]);
        assert_eq!(
            std::fs::read_to_string(dir.join("stat.txt")).unwrap(),
            "0000000007 2026-10-08 a.example|AD|CD\n0000000002 2026-10-08 b.example\n0000000001 2026-10-08 a.example\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("rule.txt")).unwrap(),
            "full:a.example\nfull:b.example\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("gen.txt")).unwrap(),
            "udp://1\n[/a.example/]127.0.0.1\n[/b.example/]127.0.0.1\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn question(name: &str) -> QuestionInfo {
        let packet = wire(name, 0);
        atomdns_dns_core::parse_query(&packet).unwrap().1
    }

    fn quiet(max_keys: usize) -> Settings {
        Settings {
            file_stat: None,
            file_rule: None,
            gen_rule: None,
            pattern: String::new(),
            appended_string: String::new(),
            max_entries: 0,
            dump_interval: Duration::from_secs(60),
            domain_set_url: String::new(),
            enable_flags: true,
            enabled: true,
            max_keys,
        }
    }

    fn rows(output: &DomainOutput) -> Vec<(String, u64)> {
        let state = output.state.lock().unwrap();
        let mut rows: Vec<(String, u64)> = state
            .stats
            .slots
            .iter()
            .map(|&slot| (state.stats.key(slot).to_owned(), slot.count))
            .collect();
        rows.sort();
        rows
    }

    #[test]
    fn names_are_lowercased_flagged_counted_and_the_root_is_skipped() {
        let output = DomainOutput::new("t", quiet(MAX_KEYS));
        for packet in [
            wire("Mixed.Example", 0x20),
            wire("mixed.example", 0x20),
            wire("mixed.example", 0x30),
            wire("mixed.example", 0),
        ] {
            let question = atomdns_dns_core::parse_query(&packet).unwrap().1;
            output.record(&packet, &question);
        }
        let root = wire("a", 0);
        let root_question = QuestionInfo {
            qname_wire: vec![0],
            qtype: 1,
            qclass: 1,
        };
        output.record(&root, &root_question);
        assert_eq!(
            rows(&output),
            [
                ("mixed.example".to_owned(), 1),
                ("mixed.example|AD".to_owned(), 2),
                ("mixed.example|AD|CD".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn the_key_cap_stops_new_names_but_not_counting() {
        let output = DomainOutput::new("t", quiet(2));
        for name in ["a.example", "b.example", "c.example", "a.example"] {
            let packet = wire(name, 0);
            output.record(&packet, &question(name));
        }
        assert_eq!(
            rows(&output),
            [("a.example".to_owned(), 2), ("b.example".to_owned(), 1)]
        );
    }

    #[test]
    fn stat_arena_handles_resizing_thousands_of_keys_and_reload() {
        let output = DomainOutput::new("t", quiet(MAX_KEYS));
        for index in 0..2048u32 {
            let name = format!("dom-{index:04}.bench.example");
            let packet = wire(&name, 0);
            output.record(&packet, &question(&name));
        }
        for index in 0..512u32 {
            let name = format!("DOM-{index:04}.BENCH.EXAMPLE");
            let packet = wire(&name, 0);
            output.record(&packet, &question(&name));
        }
        assert_eq!(output.key_count(), 2048);
        let state = output.state.lock().unwrap();
        for index in 0..2048u32 {
            let expected = if index < 512 { 2 } else { 1 };
            let key = format!("dom-{index:04}.bench.example");
            let slot_idx = state.stats.find_slot(key.as_bytes()).expect("key present");
            assert_eq!(state.stats.slots[slot_idx].count, expected);
        }
    }
}
