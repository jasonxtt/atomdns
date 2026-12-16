//! Plain UDP over a small pool of short-lived sockets.
//!
//! Up to [`ACTIVE_SOCKETS`] connected sockets per upstream, each on a fresh
//! kernel-chosen ephemeral port, retired after [`EXCHANGES_PER_SOCKET`]
//! queries or [`SOCKET_LIFETIME`] (port churn is part of the off-path spoofing
//! defence, together with unpredictable IDs never reused on one socket). One
//! receive task per socket hands each datagram (the kernel only delivers the
//! upstream's own) to the query with that ID; it ends once the socket is
//! retired and its last query is settled. A connected socket also reports the
//! upstream's ICMP refusals, which fail its pending queries at once instead of
//! at their deadline.
//!
//! A query stays registered until its deadline even if the caller gives up, so
//! a late answer still proves the upstream alive. A query that waited longer
//! than [`silence`] counts as unanswered for [`crate::Health`].

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket as StdSocket};
use std::rc::Rc;
use std::time::{Duration, Instant};

use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::sync::{Notify, oneshot};

use crate::{
    ExchangeResponse, Health, SideEffectState, Transport, TransportCancellation, UpstreamError,
};

const ACTIVE_SOCKETS: usize = 4;
const EXCHANGES_PER_SOCKET: usize = 64;
const SOCKET_LIFETIME: Duration = Duration::from_secs(2);
const RETRANSMITS: u32 = 3;
const RETRANSMIT_DEFAULT: Duration = Duration::from_millis(250);
const RETRANSMIT_MIN: Duration = Duration::from_millis(100);
const RETRANSMIT_MAX_FIRST: Duration = Duration::from_millis(600);
const RETRANSMIT_MAX_STEP: Duration = Duration::from_millis(800);

thread_local! {
    static RECV_BUF: RefCell<Box<[u8]>> = RefCell::new(vec![0; 65_535].into_boxed_slice());
    static RANDOM: RefCell<(Vec<u8>, usize)> = const { RefCell::new((Vec::new(), 0)) };
}

/// Unpredictable 16-bit values from the kernel CSPRNG, drawn 512 bytes at a time.
pub(crate) fn random_u16() -> u16 {
    RANDOM.with(|cell| {
        let (buf, pos) = &mut *cell.borrow_mut();
        if *pos + 2 > buf.len() {
            buf.resize(512, 0);
            getrandom::fill(buf).expect("kernel random source");
            *pos = 0;
        }
        let value = u16::from_ne_bytes([buf[*pos], buf[*pos + 1]]);
        *pos += 2;
        value
    })
}

struct Slot {
    tx: Option<oneshot::Sender<Vec<u8>>>,
    sent: Instant,
    expires: Instant,
    retransmitted: bool,
    counted: bool,
}

struct Sock {
    socket: UdpSocket,
    slots: RefCell<HashMap<u16, Slot>>,
    issued: RefCell<Vec<u16>>,
    born: Instant,
    retired: Cell<bool>,
    changed: Notify,
}

impl Sock {
    fn usable(&self, now: Instant) -> bool {
        !self.retired.get()
            && self.issued.borrow().len() < EXCHANGES_PER_SOCKET
            && now.duration_since(self.born) < SOCKET_LIFETIME
    }

    fn new_id(&self) -> u16 {
        let mut issued = self.issued.borrow_mut();
        loop {
            let id = random_u16();
            if !issued.contains(&id) {
                issued.push(id);
                return id;
            }
        }
    }
}

struct PoolInner {
    peer: SocketAddr,
    health: Rc<Health>,
    sockets: RefCell<Vec<Rc<Sock>>>,
    rtt_us: Cell<u64>,
    closed: Cell<bool>,
}

pub(crate) struct Pool(Rc<PoolInner>);

/// How long an unanswered query may wait before it counts against health.
fn silence(rtt_us: u64) -> Duration {
    Duration::from_micros(rtt_us.saturating_mul(5)).max(Duration::from_millis(1000))
}

impl Pool {
    pub(crate) fn new(peer: SocketAddr, health: Rc<Health>) -> Self {
        Self(Rc::new(PoolInner {
            peer,
            health,
            sockets: RefCell::new(Vec::new()),
            rtt_us: Cell::new(0),
            closed: Cell::new(false),
        }))
    }

    pub(crate) fn close(&self) {
        self.0.closed.set(true);
        for sock in self.0.sockets.borrow_mut().drain(..) {
            sock.retired.set(true);
            sock.slots.borrow_mut().clear();
            sock.changed.notify_one();
        }
    }

    fn socket(&self) -> Result<Rc<Sock>, UpstreamError> {
        let now = Instant::now();
        let mut sockets = self.0.sockets.borrow_mut();
        sockets.retain(|sock| {
            let keep = sock.usable(now);
            if !keep {
                sock.retired.set(true);
                sock.changed.notify_one();
            }
            keep
        });
        if sockets.len() < ACTIVE_SOCKETS {
            let local: SocketAddr = if self.0.peer.is_ipv4() {
                ([0, 0, 0, 0], 0).into()
            } else {
                ([0u16; 8], 0).into()
            };
            let std = StdSocket::bind(local).map_err(|_| UpstreamError::Connect)?;
            std.connect(self.0.peer)
                .map_err(|_| UpstreamError::Connect)?;
            std.set_nonblocking(true)
                .map_err(|_| UpstreamError::Connect)?;
            let socket = UdpSocket::from_std(std).map_err(|_| UpstreamError::Connect)?;
            let sock = Rc::new(Sock {
                socket,
                slots: RefCell::new(HashMap::new()),
                issued: RefCell::new(Vec::with_capacity(EXCHANGES_PER_SOCKET)),
                born: now,
                retired: Cell::new(false),
                changed: Notify::new(),
            });
            tokio::task::spawn_local(receive(Rc::clone(&sock), Rc::clone(&self.0)));
            sockets.push(Rc::clone(&sock));
            return Ok(sock);
        }
        Ok(Rc::clone(
            &sockets[usize::from(random_u16()) % sockets.len()],
        ))
    }

    pub(crate) async fn exchange(
        &self,
        query: &[u8],
        deadline: Instant,
        cancel: &TransportCancellation,
    ) -> Result<ExchangeResponse, UpstreamError> {
        if self.0.closed.get() {
            return Err(UpstreamError::Closed(SideEffectState::NotSent));
        }
        let sock = self.socket()?;
        let id = sock.new_id();
        let mut wire = query.to_vec();
        wire[..2].copy_from_slice(&id.to_be_bytes());
        let (tx, mut rx) = oneshot::channel();
        let now = Instant::now();
        sock.slots.borrow_mut().insert(
            id,
            Slot {
                tx: Some(tx),
                sent: now,
                expires: deadline,
                retransmitted: false,
                counted: false,
            },
        );
        if sock.socket.send(&wire).await.is_err() {
            sock.slots.borrow_mut().remove(&id);
            self.0.health.failed();
            return Err(UpstreamError::Io(SideEffectState::MaybeSent));
        }
        let rtt = self.0.rtt_us.get();
        let mut delay = if rtt == 0 {
            RETRANSMIT_DEFAULT
        } else {
            (Duration::from_micros(rtt * 3) + Duration::from_millis(50))
                .clamp(RETRANSMIT_MIN, RETRANSMIT_MAX_FIRST)
        };
        let mut retransmits = 0;
        loop {
            let resend = tokio::time::sleep(delay);
            tokio::select! {
                biased;
                answer = &mut rx => {
                    return match answer {
                        Ok(wire) => ExchangeResponse::restore(wire, query, Transport::Udp),
                        Err(_) if self.0.closed.get() => Err(UpstreamError::Closed(SideEffectState::Sent)),
                        Err(_) => Err(UpstreamError::Io(SideEffectState::Sent)),
                    };
                }
                () = cancel.cancelled() => return Err(UpstreamError::Cancelled(SideEffectState::Sent)),
                () = tokio::time::sleep_until(deadline.into()) => return Err(UpstreamError::DeadlineExceeded(SideEffectState::Sent)),
                () = resend, if retransmits < RETRANSMITS => {
                    retransmits += 1;
                    if let Some(slot) = sock.slots.borrow_mut().get_mut(&id) {
                        slot.retransmitted = true;
                    }
                    if sock.socket.send(&wire).await.is_err() {
                        refuse(&sock, &self.0);
                        return Err(UpstreamError::Io(SideEffectState::Sent));
                    }
                    delay = (delay * 2).min(RETRANSMIT_MAX_STEP);
                }
            }
        }
    }
}

/// How often a socket's receive task settles expired and silent queries.
const SWEEP: Duration = Duration::from_millis(200);

async fn receive(sock: Rc<Sock>, pool: Rc<PoolInner>) {
    let mut sweep_at = tokio::time::Instant::now() + SWEEP;
    loop {
        if sock.retired.get() && sock.slots.borrow().is_empty() {
            return;
        }
        tokio::select! {
            ready = sock.socket.ready(Interest::READABLE | Interest::ERROR) => match ready {
                Ok(ready) if !ready.is_error() => drain(&sock, &pool),
                _ => {
                    let _ = sock.socket.take_error();
                    refuse(&sock, &pool);
                }
            },
            () = tokio::time::sleep_until(sweep_at) => {
                sweep(&sock, &pool, silence(pool.rtt_us.get()));
                sweep_at += SWEEP;
            }
            () = sock.changed.notified() => {}
        }
    }
}

fn drain(sock: &Sock, pool: &PoolInner) {
    loop {
        let received = RECV_BUF.with(|buf| {
            let mut buf = buf.borrow_mut();
            match sock.socket.try_recv(&mut buf) {
                Ok(n) => Ok(Some(buf[..n].to_vec())),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                Err(error) => Err(error),
            }
        });
        let wire = match received {
            Ok(Some(datagram)) => datagram,
            Ok(None) => return,
            Err(_) => {
                refuse(sock, pool);
                return;
            }
        };
        // A datagram carrying a waiting ID settles that query, even a short or
        // QR-clear one, which then fails as malformed.
        if wire.len() < 2 {
            continue;
        }
        let id = u16::from_be_bytes([wire[0], wire[1]]);
        let Some(slot) = sock.slots.borrow_mut().remove(&id) else {
            continue;
        };
        pool.health.answered();
        if !slot.retransmitted {
            let sample = u64::try_from(slot.sent.elapsed().as_micros())
                .unwrap_or(u64::MAX)
                .min(2_000_000);
            let old = pool.rtt_us.get();
            pool.rtt_us.set(if old == 0 {
                sample
            } else {
                (old * 7 + sample) / 8
            });
        }
        if let Some(tx) = slot.tx {
            let _ = tx.send(wire);
        }
    }
}

/// The upstream refused (ICMP) or the socket failed: every query waiting on
/// this socket fails now instead of at its deadline.
fn refuse(sock: &Sock, pool: &PoolInner) {
    sock.retired.set(true);
    for (_, slot) in sock.slots.borrow_mut().drain() {
        if !slot.counted {
            pool.health.failed();
        }
    }
}

fn sweep(sock: &Sock, pool: &PoolInner, silence: Duration) {
    let now = Instant::now();
    let mut failures = 0;
    sock.slots.borrow_mut().retain(|_, slot| {
        if !slot.counted && now >= slot.sent + silence {
            slot.counted = true;
            failures += 1;
        }
        if now >= slot.expires {
            if !slot.counted {
                failures += 1;
            }
            return false;
        }
        true
    });
    for _ in 0..failures {
        pool.health.failed();
    }
    // Silent queries still waiting keep the silence going even without new
    // failures (a burst counted at once, then no more traffic).
    if sock.slots.borrow().values().any(|slot| slot.counted) {
        pool.health.still_silent(now);
    }
    // Once the upstream counts as down, a query that has been silent this long
    // (a probe included) fails now instead of at its deadline.
    if pool.health.is_down() {
        sock.slots.borrow_mut().retain(|_, slot| !slot.counted);
    }
}
