//! DNS over QUIC (RFC 9250) and DNS over HTTP/3: one QUIC connection per
//! upstream, reused while open; each query is its own stream.

use std::cell::{Cell, RefCell};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::{Buf, Bytes};
use quinn::crypto::rustls::QuicClientConfig;
use tokio::sync::Mutex;

use crate::{
    ExchangeResponse, Protocol, SideEffectState, Transport, TransportCancellation, UpstreamConfig,
    UpstreamError, bounded, tls,
};

const IDLE: Duration = Duration::from_secs(30);
const MAX_MESSAGE: usize = 65_537;

type H3Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

enum Session {
    Doq(quinn::Connection),
    H3(quinn::Connection, H3Sender),
}

impl Session {
    fn connection(&self) -> &quinn::Connection {
        match self {
            Self::Doq(c) | Self::H3(c, _) => c,
        }
    }
}

pub(crate) struct Client {
    peer: SocketAddr,
    h3: bool,
    server_name: String,
    authority: String,
    path: String,
    config: quinn::ClientConfig,
    endpoint: RefCell<Option<quinn::Endpoint>>,
    session: RefCell<Option<Rc<Session>>>,
    connect: Mutex<()>,
    closed: Cell<bool>,
}

use std::rc::Rc;

impl Client {
    pub(crate) fn new(peer: SocketAddr, config: &UpstreamConfig) -> Result<Self, String> {
        let h3 = config.protocol == Protocol::H3;
        let alpn: &[&[u8]] = if h3 { &[b"h3"] } else { &[b"doq"] };
        let rustls = tls::client(config, alpn)?;
        let crypto =
            QuicClientConfig::try_from(Arc::clone(&rustls)).map_err(|error| error.to_string())?;
        let mut client = quinn::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(IDLE.try_into().map_err(|_| "idle timeout")?));
        client.transport_config(Arc::new(transport));
        let host = if config.host.contains(':') && !config.host.starts_with('[') {
            format!("[{}]", config.host)
        } else {
            config.host.clone()
        };
        Ok(Self {
            peer,
            h3,
            server_name: config
                .host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            authority: if config.port == 443 {
                host
            } else {
                format!("{host}:{}", config.port)
            },
            path: config.path.clone(),
            config: client,
            endpoint: RefCell::new(None),
            session: RefCell::new(None),
            connect: Mutex::new(()),
            closed: Cell::new(false),
        })
    }

    pub(crate) fn close(&self) {
        self.closed.set(true);
        if let Some(session) = self.session.borrow_mut().take() {
            session.connection().close(0u32.into(), b"");
        }
        if let Some(endpoint) = self.endpoint.borrow_mut().take() {
            endpoint.close(0u32.into(), b"");
        }
    }

    fn live(&self) -> Option<Rc<Session>> {
        self.session
            .borrow()
            .as_ref()
            .filter(|s| s.connection().close_reason().is_none())
            .cloned()
    }

    async fn session(&self) -> Result<(Rc<Session>, bool), UpstreamError> {
        if let Some(session) = self.live() {
            return Ok((session, true));
        }
        let _guard = self.connect.lock().await;
        if let Some(session) = self.live() {
            return Ok((session, true));
        }
        if self.closed.get() {
            return Err(UpstreamError::Closed(SideEffectState::NotSent));
        }
        let endpoint = {
            let mut slot = self.endpoint.borrow_mut();
            if slot.is_none() {
                let local: SocketAddr = if self.peer.is_ipv4() {
                    ([0, 0, 0, 0], 0).into()
                } else {
                    ([0u16; 8], 0).into()
                };
                let mut endpoint =
                    quinn::Endpoint::client(local).map_err(|_| UpstreamError::Connect)?;
                endpoint.set_default_client_config(self.config.clone());
                *slot = Some(endpoint);
            }
            slot.clone().expect("endpoint set above")
        };
        let connection = endpoint
            .connect(self.peer, &self.server_name)
            .map_err(|_| UpstreamError::Connect)?
            .await
            .map_err(|_| UpstreamError::Connect)?;
        let session = if self.h3 {
            let (mut driver, sender) = h3::client::builder()
                .build::<_, _, Bytes>(h3_quinn::Connection::new(connection.clone()))
                .await
                .map_err(|_| UpstreamError::Connect)?;
            tokio::spawn(async move {
                let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
            });
            Session::H3(connection, sender)
        } else {
            Session::Doq(connection)
        };
        let session = Rc::new(session);
        *self.session.borrow_mut() = Some(Rc::clone(&session));
        Ok((session, false))
    }

    pub(crate) async fn exchange(
        &self,
        query: &[u8],
        deadline: Instant,
        cancel: &TransportCancellation,
    ) -> Result<ExchangeResponse, UpstreamError> {
        let mut wire = query.to_vec();
        wire[..2].copy_from_slice(&[0, 0]);
        for attempt in 0..2 {
            let (session, reused) =
                bounded(deadline, cancel, SideEffectState::NotSent, self.session()).await?;
            let result = bounded(deadline, cancel, SideEffectState::MaybeSent, async {
                match &*session {
                    Session::Doq(connection) => doq(connection, &wire).await,
                    Session::H3(connection, sender) => {
                        self.h3(connection, sender.clone(), &wire).await
                    }
                }
            })
            .await;
            match result {
                Ok(body) => return ExchangeResponse::restore(body, query, Transport::Quic),
                Err(UpstreamError::Closed(_)) if attempt == 0 && reused => {
                    self.session.borrow_mut().take();
                }
                Err(error) => return Err(error),
            }
        }
        Err(UpstreamError::Closed(SideEffectState::MaybeSent))
    }

    async fn h3(
        &self,
        connection: &quinn::Connection,
        mut sender: H3Sender,
        wire: &[u8],
    ) -> Result<Vec<u8>, UpstreamError> {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(wire);
        let separator = if self.path.contains('?') { '&' } else { '?' };
        let request = hyper::Request::get(format!(
            "https://{}{}{separator}dns={encoded}",
            self.authority, self.path
        ))
        .header(hyper::header::ACCEPT, "application/dns-message")
        .body(())
        .map_err(|_| UpstreamError::InvalidRequest(crate::RequestError::Malformed))?;
        let closed = |_| UpstreamError::Closed(SideEffectState::MaybeSent);
        // As for DoQ: a failure because the server closed the connection is
        // `Closed`, so a reused connection is retried.
        let failed = || {
            if connection.close_reason().is_some() {
                UpstreamError::Closed(SideEffectState::MaybeSent)
            } else {
                UpstreamError::Io(SideEffectState::Sent)
            }
        };
        let mut stream = sender.send_request(request).await.map_err(closed)?;
        stream.finish().await.map_err(closed)?;
        let response = stream.recv_response().await.map_err(|_| failed())?;
        if response.status() != hyper::StatusCode::OK
            || !crate::doh::dns_message(response.headers())
        {
            return Err(UpstreamError::MalformedResponse);
        }
        let mut body = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.map_err(|_| failed())? {
            if body.len() + chunk.remaining() > MAX_MESSAGE {
                return Err(UpstreamError::MalformedResponse);
            }
            while chunk.has_remaining() {
                let part = chunk.chunk();
                body.extend_from_slice(part);
                let n = part.len();
                chunk.advance(n);
            }
        }
        Ok(body)
    }
}

async fn doq(connection: &quinn::Connection, wire: &[u8]) -> Result<Vec<u8>, UpstreamError> {
    let closed = |_| UpstreamError::Closed(SideEffectState::MaybeSent);
    let (mut send, mut recv) = connection.open_bi().await.map_err(closed)?;
    let mut message = Vec::with_capacity(wire.len() + 2);
    message.extend_from_slice(&u16::try_from(wire.len()).unwrap_or(u16::MAX).to_be_bytes());
    message.extend_from_slice(wire);
    // A failure because the server closed the connection (it may close an
    // idle one at any time) is `Closed`, so a reused connection is retried.
    let failed = |state| {
        if connection.close_reason().is_some() {
            UpstreamError::Closed(SideEffectState::MaybeSent)
        } else {
            UpstreamError::Io(state)
        }
    };
    send.write_all(&message)
        .await
        .map_err(|_| failed(SideEffectState::MaybeSent))?;
    send.finish()
        .map_err(|_| failed(SideEffectState::MaybeSent))?;
    let answer = recv
        .read_to_end(MAX_MESSAGE)
        .await
        .map_err(|_| failed(SideEffectState::Sent))?;
    if answer.len() < 2
        || usize::from(u16::from_be_bytes([answer[0], answer[1]])) != answer.len() - 2
    {
        return Err(UpstreamError::MalformedResponse);
    }
    Ok(answer[2..].to_vec())
}
