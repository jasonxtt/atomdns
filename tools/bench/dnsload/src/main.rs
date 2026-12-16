//! Open-loop DNS load generator and mock upstream for home-scale benchmarks.
//!
//!   dnsload mock --listen 0.0.0.0:5300 [--delay-ms 15] [--ttl 60] [--loss 0.05]
//!                [--down-from S --down-to S]
//!   dnsload run --server 127.0.0.1:5353 --rate 10000 --secs 300 --workload mixed
//!               [--hot 10000] [--zipf 1.0] [--new-frac 0.2] [--pid N] [--run-id N]
//!               [--timeout-ms 5000] [--phases 20,50] [--recover-at 50]
//!               [--flush-at S --flush-url http://127.0.0.1:9099/plugins/cache_all/flush,...]
//!
//! Workloads: `unique` (every query a new name, A), `mixed` (Zipf hot set plus
//! `--new-frac` new names; A 70% / AAAA 20% / HTTPS 10%), `hot` (uniform hot set, A).
//! `run` prints one line per second and a summary; `--pid` adds VmRSS and CPU.
//!
//! Every query ends as exactly one of: `ok` (NOERROR or NXDOMAIN within the
//! timeout), `servfail`, `other_rcode`, or `timeout` (no answer within
//! `--timeout-ms`; a later answer is also counted as `late`). Latency
//! percentiles are over `ok` answers only. `--phases` splits the counts by the
//! second each query was sent (`PHASE` lines); `--recover-at` reports when the
//! first query sent at or after that second was answered `ok`. A flush that
//! does not return 200 makes the run fail (exit status 1).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn args() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut it = std::env::args().skip(2);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_default();
        map.insert(k.trim_start_matches('-').to_string(), v);
    }
    map
}

fn get<T: std::str::FromStr>(a: &HashMap<String, String>, k: &str, d: T) -> T {
    a.get(k).and_then(|v| v.parse().ok()).unwrap_or(d)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn encode_name(out: &mut Vec<u8>, name: &str) {
    for label in name.split('.').filter(|l| !l.is_empty()) {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
}

fn query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut q = Vec::with_capacity(64);
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 1]);
    encode_name(&mut q, name);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&[0, 1]);
    // OPT: root, type 41, udp 1232, no flags, no options
    q.extend_from_slice(&[0, 0, 41, 0x04, 0xd0, 0, 0, 0, 0, 0, 0]);
    q
}

// ---------------------------------------------------------------- mock upstream

fn mock() {
    let a = args();
    let listen: SocketAddr = get(&a, "listen", "0.0.0.0:5300".parse().unwrap());
    let delay = Duration::from_micros((get(&a, "delay-ms", 0.0f64) * 1000.0) as u64);
    let ttl: u32 = get(&a, "ttl", 60);
    let loss: f64 = get(&a, "loss", 0.0);
    let down_from: f64 = get(&a, "down-from", -1.0);
    let down_to: f64 = get(&a, "down-to", -1.0);
    let sock = UdpSocket::bind(listen).expect("bind");
    let start = Instant::now();
    let received = Arc::new(AtomicU64::new(0));
    let dropped = Arc::new(AtomicU64::new(0));
    {
        let (r, d) = (received.clone(), dropped.clone());
        std::thread::spawn(move || {
            let mut last = (0, 0);
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let now = (r.load(Relaxed), d.load(Relaxed));
                println!("mock t={:.0} recv={} dropped={}", start.elapsed().as_secs_f64(), now.0 - last.0, now.1 - last.1);
                last = now;
            }
        });
    }
    let (tx, rx) = mpsc::channel::<(Instant, SocketAddr, Vec<u8>)>();
    let out = sock.try_clone().unwrap();
    std::thread::spawn(move || {
        for (due, to, msg) in rx {
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
            let _ = out.send_to(&msg, to);
        }
    });
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut buf = [0u8; 2048];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        received.fetch_add(1, Relaxed);
        let t = start.elapsed().as_secs_f64();
        if (t >= down_from && t < down_to) || (loss > 0.0 && rng.unit() < loss) {
            dropped.fetch_add(1, Relaxed);
            continue;
        }
        let Some(resp) = answer(&buf[..n], ttl) else { continue };
        if delay.is_zero() {
            let _ = sock.send_to(&resp, from);
        } else {
            let _ = tx.send((Instant::now() + delay, from, resp));
        }
    }
}

fn answer(q: &[u8], ttl: u32) -> Option<Vec<u8>> {
    if q.len() < 17 {
        return None;
    }
    let mut i = 12;
    while i < q.len() && q[i] != 0 {
        i += 1 + q[i] as usize;
    }
    if i + 5 > q.len() {
        return None;
    }
    let qend = i + 5;
    let qtype = u16::from_be_bytes([q[i + 1], q[i + 2]]);
    let name_hash = q[12..i].iter().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(*b as u32));
    let rdata: Option<Vec<u8>> = match qtype {
        1 => Some(vec![198, 51, 100, (name_hash % 250) as u8 + 1]),
        28 => {
            let mut v = vec![0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            v[15] = (name_hash % 250) as u8 + 1;
            Some(v)
        }
        _ => None,
    };
    let mut r = Vec::with_capacity(qend + 40);
    r.extend_from_slice(&q[0..2]);
    r.extend_from_slice(&[0x81, 0x80, 0, 1, 0, rdata.is_some() as u8, 0, 0, 0, 0]);
    r.extend_from_slice(&q[12..qend]);
    if let Some(d) = rdata {
        r.extend_from_slice(&[0xc0, 0x0c]);
        r.extend_from_slice(&qtype.to_be_bytes());
        r.extend_from_slice(&[0, 1]);
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&(d.len() as u16).to_be_bytes());
        r.extend_from_slice(&d);
    }
    Some(r)
}

// ---------------------------------------------------------------- load generator

const SUB: u64 = 16;
fn bucket(us: u64) -> usize {
    if us < SUB {
        return us as usize;
    }
    let e = 63 - us.leading_zeros() as u64;
    ((e - 3) * SUB + ((us >> (e - 4)) & (SUB - 1))) as usize
}
fn bucket_low(i: usize) -> u64 {
    let i = i as u64;
    if i < SUB {
        return i;
    }
    let e = i / SUB + 3;
    (1 << e) | ((i % SUB) << (e - 4))
}

struct Hist(Vec<AtomicU64>);
impl Hist {
    fn new() -> Self {
        Hist((0..64 * SUB).map(|_| AtomicU64::new(0)).collect())
    }
    fn add(&self, us: u64) {
        self.0[bucket(us)].fetch_add(1, Relaxed);
    }
    fn pct(&self, p: f64) -> u64 {
        let total: u64 = self.0.iter().map(|c| c.load(Relaxed)).sum();
        let want = ((total as f64) * p).ceil() as u64;
        let mut acc = 0;
        for (i, c) in self.0.iter().enumerate() {
            acc += c.load(Relaxed);
            if acc >= want && total > 0 {
                return bucket_low(i);
            }
        }
        0
    }
}

/// Counts for the queries sent in one phase.
struct Phase {
    hist: Hist,
    ok: AtomicU64,
    servfail: AtomicU64,
    other: AtomicU64,
    timeouts: AtomicU64,
}

impl Phase {
    fn new() -> Self {
        Phase {
            hist: Hist::new(),
            ok: AtomicU64::new(0),
            servfail: AtomicU64::new(0),
            other: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
        }
    }
}

struct Shared {
    slots: Vec<Vec<AtomicU64>>,
    /// Phase boundaries in nanoseconds since the start; phase `i` holds the
    /// queries sent before `bounds[i]` (the last one: after every bound).
    bounds: Vec<u64>,
    phases: Vec<Phase>,
    sent: Vec<AtomicU64>,
    late: AtomicU64,
    answered_sec: AtomicU64,
    servfail_sec: AtomicU64,
    timeout_sec: AtomicU64,
    sec_max: AtomicU64,
    max: AtomicU64,
    timeout_ns: u64,
    recover_ns: u64,
    /// When the first `ok` answer to a query sent at or after `recover_ns`
    /// arrived (nanoseconds since the start, 0: not yet).
    recovered_ns: AtomicU64,
    done: AtomicBool,
}

impl Shared {
    fn phase(&self, sent_ns: u64) -> &Phase {
        &self.phases[self.bounds.partition_point(|bound| *bound <= sent_ns)]
    }

    fn timed_out(&self, sent_ns: u64) {
        self.phase(sent_ns).timeouts.fetch_add(1, Relaxed);
        self.timeout_sec.fetch_add(1, Relaxed);
    }

    fn total(&self, pick: impl Fn(&Phase) -> &AtomicU64) -> u64 {
        self.phases.iter().map(|phase| pick(phase).load(Relaxed)).sum()
    }
}

fn read_proc(pid: u32) -> (f64, f64) {
    let rss = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).map(|l| l.split_whitespace().nth(1).unwrap_or("0").parse::<f64>().unwrap_or(0.0)))
        .unwrap_or(0.0)
        / 1024.0;
    let cpu = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .map(|s| {
            let rest = &s[s.rfind(')').unwrap_or(0) + 2..];
            let f: Vec<&str> = rest.split_whitespace().collect();
            (f[11].parse::<f64>().unwrap_or(0.0) + f[12].parse::<f64>().unwrap_or(0.0)) / 100.0
        })
        .unwrap_or(0.0);
    (rss, cpu)
}

fn http_get(url: &str) -> String {
    let rest = url.trim_start_matches("http://");
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match TcpStream::connect(host) {
        Ok(mut s) => {
            let _ = write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out.lines().next().unwrap_or("").to_string()
        }
        Err(e) => e.to_string(),
    }
}

fn run() {
    let a = args();
    let server: SocketAddr = get(&a, "server", "127.0.0.1:53".parse().unwrap());
    let rate: f64 = get(&a, "rate", 1000.0);
    let secs: f64 = get(&a, "secs", 10.0);
    let workload: String = get(&a, "workload", "mixed".to_string());
    let hot: usize = get(&a, "hot", 10000);
    let zipf_s: f64 = get(&a, "zipf", 1.0);
    let new_frac: f64 = get(&a, "new-frac", 0.2);
    let pid: u32 = get(&a, "pid", 0);
    let flush_at: f64 = get(&a, "flush-at", -1.0);
    let flush_url: String = get(&a, "flush-url", String::new());
    let tail: f64 = get(&a, "tail", 0.0);
    let nsock: usize = get(&a, "sockets", 16);
    let run_id: u64 = get(&a, "run-id", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let timeout_ms: u64 = get(&a, "timeout-ms", 5000);
    let bounds: Vec<u64> = get(&a, "phases", String::new())
        .split(',')
        .filter_map(|bound| bound.trim().parse::<f64>().ok())
        .map(|secs| (secs * 1e9) as u64)
        .collect();
    let recover_at: f64 = get(&a, "recover-at", -1.0);

    let mut cdf = Vec::with_capacity(hot);
    let mut acc = 0.0;
    for k in 1..=hot {
        acc += 1.0 / (k as f64).powf(zipf_s);
        cdf.push(acc);
    }
    for c in &mut cdf {
        *c /= acc;
    }

    let socks: Vec<Arc<UdpSocket>> = (0..nsock)
        .map(|_| {
            let s = UdpSocket::bind("0.0.0.0:0").unwrap();
            s.connect(server).unwrap();
            s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            Arc::new(s)
        })
        .collect();
    let sh = Arc::new(Shared {
        slots: (0..nsock).map(|_| (0..65536).map(|_| AtomicU64::new(0)).collect()).collect(),
        phases: (0..=bounds.len()).map(|_| Phase::new()).collect(),
        sent: (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect(),
        bounds,
        late: AtomicU64::new(0),
        answered_sec: AtomicU64::new(0),
        servfail_sec: AtomicU64::new(0),
        timeout_sec: AtomicU64::new(0),
        sec_max: AtomicU64::new(0),
        max: AtomicU64::new(0),
        timeout_ns: timeout_ms * 1_000_000,
        recover_ns: if recover_at < 0.0 { u64::MAX } else { (recover_at * 1e9) as u64 },
        recovered_ns: AtomicU64::new(0),
        done: AtomicBool::new(false),
    });
    let start = Instant::now();
    let mut handles = Vec::new();
    for (si, s) in socks.iter().enumerate() {
        let (s, sh) = (s.clone(), sh.clone());
        handles.push(std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !sh.done.load(Relaxed) {
                let Ok(n) = s.recv(&mut buf) else { continue };
                if n < 12 {
                    continue;
                }
                let now = start.elapsed().as_nanos() as u64 + 1;
                let id = u16::from_be_bytes([buf[0], buf[1]]) as usize;
                let sent = sh.slots[si][id].swap(0, Relaxed);
                if sent == 0 {
                    sh.late.fetch_add(1, Relaxed);
                    continue;
                }
                // Stamps are send time + 1 ns, so 0 means "free".
                let sent_ns = sent - 1;
                if now - sent > sh.timeout_ns {
                    // Already past its timeout: a timeout, answered late.
                    sh.late.fetch_add(1, Relaxed);
                    sh.timed_out(sent_ns);
                    continue;
                }
                let phase = sh.phase(sent_ns);
                sh.answered_sec.fetch_add(1, Relaxed);
                match buf[3] & 0x0f {
                    0 | 3 => {
                        let us = (now - sent) / 1000;
                        phase.hist.add(us);
                        phase.ok.fetch_add(1, Relaxed);
                        sh.sec_max.fetch_max(us, Relaxed);
                        sh.max.fetch_max(us, Relaxed);
                        if sent_ns >= sh.recover_ns && sh.recovered_ns.load(Relaxed) == 0 {
                            sh.recovered_ns.store(now, Relaxed);
                        }
                    }
                    2 => {
                        phase.servfail.fetch_add(1, Relaxed);
                        sh.servfail_sec.fetch_add(1, Relaxed);
                    }
                    _ => {
                        phase.other.fetch_add(1, Relaxed);
                    }
                }
            }
        }));
    }
    // reporter: one line per second; also expires queries past their timeout.
    let reporter = {
        let sh = sh.clone();
        std::thread::spawn(move || {
            let mut last_cpu = if pid > 0 { read_proc(pid).1 } else { 0.0 };
            let (mut peak_rss, mut cpu_total, mut secs_n) = (0f64, 0f64, 0u64);
            let mut t = 1u64;
            let mut flushed = flush_at < 0.0;
            let mut flush_ok = true;
            while !sh.done.load(Relaxed) {
                let target = start + Duration::from_secs(t);
                let now = Instant::now();
                if target > now {
                    std::thread::sleep(target - now);
                }
                if !flushed && t as f64 >= flush_at {
                    for u in flush_url.split(',').filter(|u| !u.is_empty()) {
                        let status = http_get(u);
                        flush_ok &= status.split_whitespace().nth(1) == Some("200");
                        println!("flush {u}: {status}");
                    }
                    flushed = true;
                }
                expire(&sh, start.elapsed().as_nanos() as u64 + 1);
                let (rss, cpu) = if pid > 0 { read_proc(pid) } else { (0.0, 0.0) };
                peak_rss = peak_rss.max(rss);
                cpu_total += cpu - last_cpu;
                secs_n += 1;
                println!(
                    "t={t} ans={} max_ms={:.2} timeouts={} servfail={} rss_mb={rss:.1} cpu={:.3}",
                    sh.answered_sec.swap(0, Relaxed),
                    sh.sec_max.swap(0, Relaxed) as f64 / 1000.0,
                    sh.timeout_sec.swap(0, Relaxed),
                    sh.servfail_sec.swap(0, Relaxed),
                    cpu - last_cpu
                );
                last_cpu = cpu;
                t += 1;
            }
            (peak_rss, cpu_total / secs_n.max(1) as f64, flush_ok)
        })
    };

    let mut rng = Rng(run_id | 1);
    let mut n: u64 = 0;
    let mut new_n: u64 = 0;
    let total = (rate * secs) as u64;
    while n < total {
        let due = (start + Duration::from_secs_f64(n as f64 / rate)).saturating_duration_since(Instant::now());
        if due > Duration::from_micros(200) {
            std::thread::sleep(due);
        }
        let caught_up = ((start.elapsed().as_secs_f64() * rate) as u64 + 1).min(total);
        while n < caught_up {
            let (name, qtype) = match workload.as_str() {
                "unique" => (format!("u{n}.r{run_id}.benchzone.net"), 1),
                "hot" => (format!("h{}.hot.benchzone.net", rng.next() % hot as u64), 1),
                _ => {
                    let qt = match rng.next() % 10 {
                        0..=6 => 1,
                        7 | 8 => 28,
                        _ => 65,
                    };
                    if rng.unit() < new_frac {
                        new_n += 1;
                        (format!("n{new_n}.r{run_id}.new.benchzone.net"), qt)
                    } else {
                        let u = rng.unit();
                        let k = cdf.partition_point(|c| *c < u);
                        (format!("h{k}.hot.benchzone.net"), qt)
                    }
                }
            };
            let si = (n as usize) % nsock;
            let id = ((n / nsock as u64) & 0xffff) as usize;
            let stamp = start.elapsed().as_nanos() as u64 + 1;
            sh.sent[sh.bounds.partition_point(|bound| *bound < stamp)].fetch_add(1, Relaxed);
            let previous = sh.slots[si][id].swap(stamp, Relaxed);
            if previous != 0 {
                sh.timed_out(previous - 1);
            }
            let _ = socks[si].send(&query(id as u16, &name, qtype));
            n += 1;
        }
    }
    // Every query gets its full timeout, then whatever is left timed out.
    std::thread::sleep(Duration::from_millis(timeout_ms + 300));
    expire(&sh, u64::MAX);
    if tail > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(tail));
    }
    sh.done.store(true, Relaxed);
    let (peak_rss, avg_cpu, flush_ok) = reporter.join().unwrap();
    for h in handles {
        let _ = h.join();
    }
    let end_rss = if pid > 0 { read_proc(pid).0 } else { 0.0 };
    if !sh.bounds.is_empty() {
        for (index, phase) in sh.phases.iter().enumerate() {
            let from = if index == 0 { 0.0 } else { sh.bounds[index - 1] as f64 / 1e9 };
            let to = sh.bounds.get(index).map_or(secs, |bound| *bound as f64 / 1e9);
            println!(
                "PHASE {from:.0}-{to:.0}s sent={} ok={} servfail={} other_rcode={} timeouts={} ok_p50_ms={:.3} ok_p99_ms={:.3}",
                sh.sent[index].load(Relaxed),
                phase.ok.load(Relaxed),
                phase.servfail.load(Relaxed),
                phase.other.load(Relaxed),
                phase.timeouts.load(Relaxed),
                phase.hist.pct(0.50) as f64 / 1000.0,
                phase.hist.pct(0.99) as f64 / 1000.0,
            );
        }
    }
    let recovered = match (sh.recover_ns, sh.recovered_ns.load(Relaxed)) {
        (u64::MAX, _) => String::new(),
        (_, 0) => " recover_first_ok_ms=never".to_string(),
        (from, at) => format!(" recover_first_ok_ms={:.0}", at.saturating_sub(from) as f64 / 1e6),
    };
    let merged = Hist::new();
    for phase in &sh.phases {
        for (into, from) in merged.0.iter().zip(&phase.hist.0) {
            into.fetch_add(from.load(Relaxed), Relaxed);
        }
    }
    let ok = sh.total(|phase| &phase.ok);
    println!(
        "SUMMARY sent={n} ok={ok} servfail={} other_rcode={} timeouts={} late={} ok_rate={:.4} ok_p50_ms={:.3} ok_p99_ms={:.3} ok_p999_ms={:.3} ok_max_ms={:.2} peak_rss_mb={peak_rss:.1} end_rss_mb={end_rss:.1} avg_cpu={avg_cpu:.3} flush_ok={flush_ok}{recovered}",
        sh.total(|phase| &phase.servfail),
        sh.total(|phase| &phase.other),
        sh.total(|phase| &phase.timeouts),
        sh.late.load(Relaxed),
        ok as f64 / n.max(1) as f64,
        merged.pct(0.50) as f64 / 1000.0,
        merged.pct(0.99) as f64 / 1000.0,
        merged.pct(0.999) as f64 / 1000.0,
        sh.max.load(Relaxed) as f64 / 1000.0,
    );
    if !flush_ok {
        std::process::exit(1);
    }
}

/// Counts every query sent before `now - timeout` and still unanswered as a
/// timeout and frees its slot.
fn expire(sh: &Shared, now: u64) {
    let cutoff = now.saturating_sub(sh.timeout_ns);
    for slot in sh.slots.iter().flatten() {
        let sent = slot.load(Relaxed);
        if sent != 0 && sent <= cutoff && slot.compare_exchange(sent, 0, Relaxed, Relaxed).is_ok() {
            sh.timed_out(sent - 1);
        }
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("mock") => mock(),
        Some("run") => run(),
        _ => eprintln!("usage: dnsload mock|run [--key value]..."),
    }
}
