//! DNS over TCP and DNS over TLS on one pipelined connection per upstream
//! (RFC 7766 §6.2.1): queries are written back to back with locally unique
//! IDs and answers are matched by ID in whatever order they arrive. The
//! connection closes after [`IDLE`] without queries; a query lost when the
//! server closes a connection that had answered is retried once on a new one.
//!
//! At most [`MAX_IN_FLIGHT`] queries wait and as many frames are queued. The
//! writer skips a frame whose query is gone (answered elsewhere, cancelled,
//! past its deadline) and closes the connection when a frame cannot be written
//! by its query's deadline (a partly written frame would break the framing).
//! Closing ends both the reader and the writer, a blocked write included.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio_util::sync::CancellationToken;

use crate::udp::random_u16;
use crate::{
    ExchangeResponse, SideEffectState, Transport, TransportCancellation, UpstreamError, bounded,
    socks5,
};

const IDLE: Duration = Duration::from_secs(30);
const MAX_IN_FLIGHT: usize = 512;

struct Queued {
    id: u16,
    frame: Vec<u8>,
    deadline: Instant,
}

struct Conn {
    queue: RefCell<VecDeque<Queued>>,
    pending: RefCell<HashMap<u16, oneshot::Sender<Vec<u8>>>>,
    dead: Cell<bool>,
    answered: Cell<bool>,
    activity: Cell<Instant>,
    /// Wakes the writer when a frame is queued.
    queued: Rc<Notify>,
    /// Ends the reader and the writer.
    stop: CancellationToken,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Conn {
    /// Fails every waiting query, drops every queued frame and ends both tasks.
    fn shut(&self) {
        self.dead.set(true);
        self.pending.borrow_mut().clear();
        self.queue.borrow_mut().clear();
        self.stop.cancel();
    }

    /// Room for one more query; frames nobody waits for are dropped first.
    fn has_room(&self) -> bool {
        if self.pending.borrow().len() >= MAX_IN_FLIGHT {
            return false;
        }
        if self.queue.borrow().len() >= MAX_IN_FLIGHT {
            let now = Instant::now();
            let pending = self.pending.borrow();
            self.queue
                .borrow_mut()
                .retain(|queued| now < queued.deadline && pending.contains_key(&queued.id));
        }
        self.queue.borrow().len() < MAX_IN_FLIGHT
    }

    fn send(&self, id: u16, frame: Vec<u8>, deadline: Instant) -> bool {
        if self.dead.get() {
            return false;
        }
        self.queue.borrow_mut().push_back(Queued {
            id,
            frame,
            deadline,
        });
        self.queued.notify_one();
        true
    }

    /// The next frame whose query still waits, with that query's deadline.
    fn next(&self) -> Option<(Vec<u8>, Instant)> {
        let now = Instant::now();
        let mut queue = self.queue.borrow_mut();
        while let Some(queued) = queue.pop_front() {
            if now < queued.deadline && self.pending.borrow().contains_key(&queued.id) {
                return Some((queued.frame, queued.deadline));
            }
        }
        None
    }
}

/// A registered query; dropping it (answered, failed, cancelled or the
/// exchange future dropped) forgets the registration.
struct Waiting<'a> {
    conn: &'a Conn,
    id: u16,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.conn.pending.borrow_mut().remove(&self.id);
    }
}

struct Tls {
    config: Arc<rustls::ClientConfig>,
    name: ServerName<'static>,
}

struct PoolInner {
    peer: SocketAddr,
    route: Option<socks5::Route>,
    tls: Option<Tls>,
    conn: RefCell<Option<Rc<Conn>>>,
    connect: Mutex<()>,
    closed: Cell<bool>,
}

pub(crate) struct Pool(Rc<PoolInner>);

impl Pool {
    pub(crate) fn tcp(peer: SocketAddr, route: Option<socks5::Route>) -> Self {
        Self::new(peer, route, None)
    }

    pub(crate) fn tls(
        peer: SocketAddr,
        route: Option<socks5::Route>,
        config: Arc<rustls::ClientConfig>,
        name: ServerName<'static>,
    ) -> Self {
        Self::new(peer, route, Some(Tls { config, name }))
    }

    fn new(peer: SocketAddr, route: Option<socks5::Route>, tls: Option<Tls>) -> Self {
        Self(Rc::new(PoolInner {
            peer,
            route,
            tls,
            conn: RefCell::new(None),
            connect: Mutex::new(()),
            closed: Cell::new(false),
        }))
    }

    pub(crate) fn close(&self) {
        self.0.closed.set(true);
        if let Some(conn) = self.0.conn.borrow_mut().take() {
            conn.shut();
        }
    }

    /// The current connection, unless it is closed or idle long enough that
    /// the server may be closing it right now.
    fn live(&self) -> Option<Rc<Conn>> {
        let conn = self
            .0
            .conn
            .borrow()
            .as_ref()
            .filter(|conn| !conn.dead.get())
            .cloned()?;
        if conn.pending.borrow().is_empty()
            && conn.activity.get().elapsed() > IDLE - Duration::from_secs(2)
        {
            conn.shut();
            return None;
        }
        Some(conn)
    }

    async fn conn(&self) -> Result<Rc<Conn>, UpstreamError> {
        if let Some(conn) = self.live() {
            return Ok(conn);
        }
        let _guard = self.0.connect.lock().await;
        if let Some(conn) = self.live() {
            return Ok(conn);
        }
        if self.0.closed.get() {
            return Err(UpstreamError::Closed(SideEffectState::NotSent));
        }
        let tcp = socks5::dial(self.0.peer, self.0.route.as_ref())
            .await
            .map_err(|_| UpstreamError::Connect)?;
        let _ = tcp.set_nodelay(true);
        let conn = match &self.0.tls {
            None => start(tcp),
            Some(tls) => {
                let connector = tokio_rustls::TlsConnector::from(Arc::clone(&tls.config));
                start(
                    connector
                        .connect(tls.name.clone(), tcp)
                        .await
                        .map_err(|_| UpstreamError::Connect)?,
                )
            }
        };
        *self.0.conn.borrow_mut() = Some(Rc::clone(&conn));
        Ok(conn)
    }

    pub(crate) async fn exchange(
        &self,
        query: &[u8],
        deadline: Instant,
        cancel: &TransportCancellation,
    ) -> Result<ExchangeResponse, UpstreamError> {
        for attempt in 0..2 {
            let conn = bounded(deadline, cancel, SideEffectState::NotSent, self.conn()).await?;
            if !conn.has_room() {
                return Err(UpstreamError::Backpressure(SideEffectState::NotSent));
            }
            let id = loop {
                let id = random_u16();
                if !conn.pending.borrow().contains_key(&id) {
                    break id;
                }
            };
            let (tx, rx) = oneshot::channel();
            conn.pending.borrow_mut().insert(id, tx);
            let waiting = Waiting { conn: &conn, id };
            let mut frame = Vec::with_capacity(query.len() + 2);
            frame.extend_from_slice(&u16::try_from(query.len()).unwrap_or(u16::MAX).to_be_bytes());
            frame.extend_from_slice(query);
            frame[2..4].copy_from_slice(&id.to_be_bytes());
            conn.activity.set(Instant::now());
            if !conn.send(id, frame, deadline) {
                drop(waiting);
                conn.shut();
                if attempt == 0 {
                    continue;
                }
                return Err(UpstreamError::Closed(SideEffectState::NotSent));
            }
            let result = bounded(deadline, cancel, SideEffectState::Sent, async {
                rx.await
                    .map_err(|_| UpstreamError::Closed(SideEffectState::MaybeSent))
            })
            .await;
            drop(waiting);
            match result {
                Ok(wire) => return ExchangeResponse::restore(wire, query, Transport::Tcp),
                // The server closed a connection that had already answered
                // (servers may close after any answer, RFC 7766 §6.2.1):
                // one retry on a fresh connection.
                Err(UpstreamError::Closed(_)) if attempt == 0 && conn.answered.get() => continue,
                Err(error) => return Err(error),
            }
        }
        Err(UpstreamError::Closed(SideEffectState::MaybeSent))
    }
}

fn start<S: AsyncRead + AsyncWrite + 'static>(stream: S) -> Rc<Conn> {
    let (reader, writer) = tokio::io::split(stream);
    let conn = Rc::new(Conn {
        queue: RefCell::new(VecDeque::new()),
        pending: RefCell::new(HashMap::new()),
        dead: Cell::new(false),
        answered: Cell::new(false),
        activity: Cell::new(Instant::now()),
        queued: Rc::new(Notify::new()),
        stop: CancellationToken::new(),
    });
    tokio::task::spawn_local(write_loop(
        writer,
        Rc::downgrade(&conn),
        Rc::clone(&conn.queued),
        conn.stop.clone(),
    ));
    tokio::task::spawn_local(read_loop(reader, Rc::downgrade(&conn), conn.stop.clone()));
    conn
}

/// Writes queued frames in order. Holds the connection only weakly, so it
/// never keeps a dropped connection alive.
async fn write_loop<W: AsyncWrite>(
    writer: W,
    conn: Weak<Conn>,
    queued: Rc<Notify>,
    stop: CancellationToken,
) {
    let mut writer = std::pin::pin!(writer);
    loop {
        let next = match conn.upgrade() {
            Some(conn) => conn.next(),
            None => return,
        };
        let Some((frame, deadline)) = next else {
            tokio::select! {
                () = stop.cancelled() => return,
                () = queued.notified() => continue,
            }
        };
        let write = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        };
        let written = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            written = tokio::time::timeout_at(deadline.into(), write) => matches!(written, Ok(Ok(()))),
        };
        if !written {
            if let Some(conn) = conn.upgrade() {
                conn.shut();
            }
            return;
        }
    }
}

/// Reads length-prefixed answers into a buffer (cancel-safe: a partial frame
/// stays buffered) and hands each to the query with its ID.
async fn read_loop<R: AsyncRead>(reader: R, conn: Weak<Conn>, stop: CancellationToken) {
    let mut reader = std::pin::pin!(reader);
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 4096];
    loop {
        while buf.len() >= 2 {
            let len = usize::from(u16::from_be_bytes([buf[0], buf[1]]));
            if buf.len() < len + 2 {
                break;
            }
            let wire: Vec<u8> = buf.drain(..len + 2).skip(2).collect();
            let Some(c) = conn.upgrade() else { return };
            if wire.len() >= 2 {
                let waiter = c
                    .pending
                    .borrow_mut()
                    .remove(&u16::from_be_bytes([wire[0], wire[1]]));
                if let Some(waiter) = waiter {
                    c.answered.set(true);
                    c.activity.set(Instant::now());
                    let _ = waiter.send(wire);
                }
            }
        }
        let Some(c) = conn.upgrade() else { return };
        if c.dead.get() {
            return;
        }
        let idle_at = c.activity.get() + IDLE;
        let read = tokio::select! {
            read = reader.read(&mut chunk) => read,
            () = tokio::time::sleep_until(idle_at.into()) => {
                if c.pending.borrow().is_empty() && c.activity.get() + IDLE <= Instant::now() {
                    c.shut();
                    return;
                }
                continue;
            }
            () = stop.cancelled() => return,
        };
        match read {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => {
                c.shut();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    fn run<F: std::future::Future>(future: F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, future)
    }

    /// A connection whose peer has only `buffer` bytes of room until it reads.
    fn conn(buffer: usize) -> (Rc<Conn>, DuplexStream) {
        let (client, server) = tokio::io::duplex(buffer);
        (start(client), server)
    }

    fn queue(conn: &Conn, id: u16, len: usize, ms: u64) -> oneshot::Receiver<Vec<u8>> {
        let (tx, rx) = oneshot::channel();
        conn.pending.borrow_mut().insert(id, tx);
        let mut frame = vec![id.to_le_bytes()[0]; len];
        frame[..2].copy_from_slice(&u16::try_from(len - 2).unwrap().to_be_bytes());
        assert!(conn.send(id, frame, Instant::now() + Duration::from_millis(ms)));
        rx
    }

    /// Everything the peer can read within `ms`, and whether it saw EOF.
    async fn drain(server: &mut DuplexStream, ms: u64) -> (Vec<u8>, bool) {
        let mut got = Vec::new();
        let mut chunk = [0u8; 1024];
        let until = tokio::time::Instant::now() + Duration::from_millis(ms);
        loop {
            match tokio::time::timeout_at(until, server.read(&mut chunk)).await {
                Ok(Ok(0)) => return (got, true),
                Ok(Ok(n)) => got.extend_from_slice(&chunk[..n]),
                _ => return (got, false),
            }
        }
    }

    #[test]
    fn frames_of_queries_that_expired_or_left_are_never_written() {
        run(async {
            let (conn, mut server) = conn(64);
            let _first = queue(&conn, 1, 200, 5000);
            let _expiring = queue(&conn, 2, 10, 100);
            let gone = queue(&conn, 3, 10, 5000);
            conn.pending.borrow_mut().remove(&3);
            drop(gone);
            let _last = queue(&conn, 4, 10, 5000);
            tokio::time::sleep(Duration::from_millis(200)).await;
            let (got, _) = drain(&mut server, 300).await;
            assert_eq!(got.len(), 210, "frame 1 then frame 4 only");
            assert!(got[200..].iter().skip(2).all(|byte| *byte == 4));
            assert!(!conn.dead.get());
        });
    }

    #[test]
    fn a_frame_not_written_by_its_deadline_closes_the_connection() {
        run(async {
            let (conn, mut server) = conn(64);
            let waiter = queue(&conn, 1, 200, 100);
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(conn.dead.get());
            assert!(waiter.await.is_err(), "the waiting query fails");
            let (got, eof) = drain(&mut server, 300).await;
            assert!(got.len() <= 64);
            assert!(eof, "reader and writer ended, the stream is closed");
        });
    }

    #[test]
    fn closing_ends_a_writer_blocked_on_a_peer_that_stopped_reading() {
        run(async {
            let (conn, mut server) = conn(64);
            let _waiter = queue(&conn, 1, 200, 10_000);
            tokio::time::sleep(Duration::from_millis(50)).await;
            conn.shut();
            let (_, eof) = drain(&mut server, 300).await;
            assert!(eof);
        });
    }

    #[test]
    fn the_queue_is_bounded_and_frees_room_once_its_queries_are_gone() {
        run(async {
            let (conn, _server) = conn(64);
            let _first = queue(&conn, 0, 200, 10_000);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let max = u16::try_from(MAX_IN_FLIGHT).unwrap();
            // A blocked writer and queries that left: the queue fills up...
            for id in 1..=max {
                drop(queue(&conn, id, 10, 10_000));
                conn.pending.borrow_mut().remove(&id);
            }
            assert_eq!(conn.queue.borrow().len(), MAX_IN_FLIGHT);
            // ... and their frames are dropped to make room.
            assert!(conn.has_room());
            assert!(conn.queue.borrow().is_empty());
            // Queries still waiting are never dropped: no room past the limit.
            let mut waiting = Vec::new();
            for id in 1..max {
                waiting.push(queue(&conn, id, 10, 10_000));
            }
            assert!(!conn.has_room());
        });
    }

    #[test]
    fn a_dropped_waiter_forgets_its_registration() {
        run(async {
            let (conn, _server) = conn(64);
            conn.pending.borrow_mut().insert(7, oneshot::channel().0);
            drop(Waiting { conn: &conn, id: 7 });
            assert!(conn.pending.borrow().is_empty());
        });
    }
}
