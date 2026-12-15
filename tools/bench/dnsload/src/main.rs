//! Open-loop DNS load generator and mock upstream for home-scale benchmarks.
//!
//!   dnsload mock --listen 0.0.0.0:5300 [--delay-ms 15] [--ttl 60] [--loss 0.05]
//!                [--down-from S --down-to S]
//!   dnsload run --server 127.0.0.1:5353 --rate 10000 --secs 300 --workload mixed
//!               [--hot 10000] [--zipf 1.0] [--new-frac 0.2] [--pid N]
//!               [--flush-at S --flush-url http://127.0.0.1:9099/plugins/cache_all/flush,...]
//!
//! Workloads: `unique` (every query a new name, A), `mixed` (Zipf hot set plus
//! `--new-frac` new names; A 70% / AAAA 20% / HTTPS 10%), `hot` (uniform hot set, A).
//! `run` prints one line per second and a summary; `--pid` adds VmRSS and CPU.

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

struct Shared {
    slots: Vec<Vec<AtomicU64>>,
    hist: Hist,
    answered: AtomicU64,
    servfail: AtomicU64,
    late: AtomicU64,
    timeouts: AtomicU64,
    sec_max: AtomicU64,
    max: AtomicU64,
    done: AtomicBool,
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
        hist: Hist::new(),
        answered: AtomicU64::new(0),
        servfail: AtomicU64::new(0),
        late: AtomicU64::new(0),
        timeouts: AtomicU64::new(0),
        sec_max: AtomicU64::new(0),
        max: AtomicU64::new(0),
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
                let us = (now - sent) / 1000;
                sh.hist.add(us);
                sh.answered.fetch_add(1, Relaxed);
                sh.sec_max.fetch_max(us, Relaxed);
                sh.max.fetch_max(us, Relaxed);
                if buf[3] & 0x0f == 2 {
                    sh.servfail.fetch_add(1, Relaxed);
                }
            }
        }));
    }
    // reporter
    let reporter = {
        let sh = sh.clone();
        std::thread::spawn(move || {
            let mut last_ans = 0;
            let mut last_cpu = if pid > 0 { read_proc(pid).1 } else { 0.0 };
            let (mut peak_rss, mut cpu_total, mut secs_n) = (0f64, 0f64, 0u64);
            let mut t = 1u64;
            let mut flushed = flush_at < 0.0;
            while !sh.done.load(Relaxed) {
                let target = start + Duration::from_secs(t);
                let now = Instant::now();
                if target > now {
                    std::thread::sleep(target - now);
                }
                if !flushed && t as f64 >= flush_at {
                    for u in flush_url.split(',').filter(|u| !u.is_empty()) {
                        println!("flush {u}: {}", http_get(u));
                    }
                    flushed = true;
                }
                let ans = sh.answered.load(Relaxed);
                let (rss, cpu) = if pid > 0 { read_proc(pid) } else { (0.0, 0.0) };
                peak_rss = peak_rss.max(rss);
                cpu_total += cpu - last_cpu;
                secs_n += 1;
                println!(
                    "t={t} ans={} max_ms={:.2} timeouts={} servfail={} rss_mb={rss:.1} cpu={:.3}",
                    ans - last_ans,
                    sh.sec_max.swap(0, Relaxed) as f64 / 1000.0,
                    sh.timeouts.load(Relaxed),
                    sh.servfail.load(Relaxed),
                    cpu - last_cpu
                );
                last_ans = ans;
                last_cpu = cpu;
                t += 1;
            }
            (peak_rss, cpu_total / secs_n.max(1) as f64)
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
            if sh.slots[si][id].swap(stamp, Relaxed) != 0 {
                sh.timeouts.fetch_add(1, Relaxed);
            }
            let _ = socks[si].send(&query(id as u16, &name, qtype));
            n += 1;
        }
    }
    std::thread::sleep(Duration::from_millis(2500));
    let pending: u64 = sh.slots.iter().flatten().filter(|s| s.load(Relaxed) != 0).count() as u64;
    sh.timeouts.fetch_add(pending, Relaxed);
    if tail > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(tail));
    }
    sh.done.store(true, Relaxed);
    let (peak_rss, avg_cpu) = reporter.join().unwrap();
    for h in handles {
        let _ = h.join();
    }
    let end_rss = if pid > 0 { read_proc(pid).0 } else { 0.0 };
    println!(
        "SUMMARY sent={n} answered={} timeouts={} servfail={} late={} p50_ms={:.3} p99_ms={:.3} p999_ms={:.3} max_ms={:.2} peak_rss_mb={peak_rss:.1} end_rss_mb={end_rss:.1} avg_cpu={avg_cpu:.3}",
        sh.answered.load(Relaxed),
        sh.timeouts.load(Relaxed),
        sh.servfail.load(Relaxed),
        sh.late.load(Relaxed),
        sh.hist.pct(0.50) as f64 / 1000.0,
        sh.hist.pct(0.99) as f64 / 1000.0,
        sh.hist.pct(0.999) as f64 / 1000.0,
        sh.max.load(Relaxed) as f64 / 1000.0,
    );
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("mock") => mock(),
        Some("run") => run(),
        _ => eprintln!("usage: dnsload mock|run [--key value]..."),
    }
}
