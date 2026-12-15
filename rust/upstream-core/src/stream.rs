//! DNS over TCP and DNS over TLS on one pipelined connection per upstream
//! (RFC 7766 §6.2.1): queries are written back to back with locally unique
//! IDs and answers are matched by ID in whatever order they arrive. The
//! connection closes after [`IDLE`] without queries; a query lost when the
//! server closes a connection that had answered is retried once on a new one.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

use crate::udp::random_u16;
use crate::{
    ExchangeResponse, SideEffectState, Transport, TransportCancellation, UpstreamError, bounded,
    socks5,
};

const IDLE: Duration = Duration::from_secs(30);
const MAX_IN_FLIGHT: usize = 512;

struct Conn {
    tx: RefCell<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    pending: RefCell<HashMap<u16, oneshot::Sender<Vec<u8>>>>,
    dead: Cell<bool>,
    answered: Cell<bool>,
    activity: Cell<Instant>,
    stop: Notify,
}

impl Conn {
    /// Fails every waiting query and ends both tasks (the writer sees its
    /// channel closed, the reader is woken).
    fn shut(&self) {
        self.dead.set(true);
        self.pending.borrow_mut().clear();
        self.tx.borrow_mut().take();
        self.stop.notify_one();
    }

    fn send(&self, frame: Vec<u8>) -> bool {
        self.tx
            .borrow()
            .as_ref()
            .is_some_and(|tx| tx.send(frame).is_ok())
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
            if conn.pending.borrow().len() >= MAX_IN_FLIGHT {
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
            let mut frame = Vec::with_capacity(query.len() + 2);
            frame.extend_from_slice(&u16::try_from(query.len()).unwrap_or(u16::MAX).to_be_bytes());
            frame.extend_from_slice(query);
            frame[2..4].copy_from_slice(&id.to_be_bytes());
            conn.activity.set(Instant::now());
            if !conn.send(frame) {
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
            match result {
                Ok(wire) => return ExchangeResponse::restore(wire, query, Transport::Tcp),
                // The server closed a connection that had already answered
                // (servers may close after any answer, RFC 7766 §6.2.1):
                // one retry on a fresh connection.
                Err(UpstreamError::Closed(_)) if attempt == 0 && conn.answered.get() => continue,
                Err(error) => {
                    conn.pending.borrow_mut().remove(&id);
                    return Err(error);
                }
            }
        }
        Err(UpstreamError::Closed(SideEffectState::MaybeSent))
    }
}

fn start<S: AsyncRead + AsyncWrite + 'static>(stream: S) -> Rc<Conn> {
    let (reader, writer) = tokio::io::split(stream);
    let (tx, rx) = mpsc::unbounded_channel();
    let conn = Rc::new(Conn {
        tx: RefCell::new(Some(tx)),
        pending: RefCell::new(HashMap::new()),
        dead: Cell::new(false),
        answered: Cell::new(false),
        activity: Cell::new(Instant::now()),
        stop: Notify::new(),
    });
    tokio::task::spawn_local(write_loop(writer, rx, Rc::downgrade(&conn)));
    tokio::task::spawn_local(read_loop(reader, Rc::downgrade(&conn)));
    conn
}

async fn write_loop<W: AsyncWrite>(
    writer: W,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    conn: Weak<Conn>,
) {
    let mut writer = std::pin::pin!(writer);
    while let Some(frame) = rx.recv().await {
        if writer.write_all(&frame).await.is_err() || writer.flush().await.is_err() {
            if let Some(conn) = conn.upgrade() {
                conn.shut();
            }
            break;
        }
    }
    let _ = writer.shutdown().await;
}

/// Reads length-prefixed answers into a buffer (cancel-safe: a partial frame
/// stays buffered) and hands each to the query with its ID.
async fn read_loop<R: AsyncRead>(reader: R, conn: Weak<Conn>) {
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
            () = c.stop.notified() => return,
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
