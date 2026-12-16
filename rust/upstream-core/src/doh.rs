//! DNS over HTTPS (RFC 8484, GET with `?dns=`): one multiplexed HTTP/2
//! connection when the server negotiates `h2`, otherwise a few keep-alive
//! HTTP/1.1 connections used one request at a time.

use std::cell::{Cell, RefCell};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use tokio::sync::Mutex;

use crate::{
    ExchangeResponse, SideEffectState, Transport, TransportCancellation, UpstreamConfig,
    UpstreamError, bounded, socks5, tls,
};

const MAX_IDLE_HTTP1: usize = 4;
const MAX_BODY: usize = 65_535;

type Body = Empty<Bytes>;

enum Sender {
    H2(http2::SendRequest<Body>),
    H1(http1::SendRequest<Body>),
}

pub(crate) struct Client {
    peer: SocketAddr,
    route: Option<socks5::Route>,
    tls: Arc<rustls::ClientConfig>,
    name: ServerName<'static>,
    authority: String,
    path: String,
    h2: RefCell<Option<http2::SendRequest<Body>>>,
    h1: RefCell<Vec<http1::SendRequest<Body>>>,
    connect: Mutex<()>,
    closed: Cell<bool>,
}

impl Client {
    pub(crate) fn new(
        peer: SocketAddr,
        route: Option<socks5::Route>,
        config: &UpstreamConfig,
    ) -> Result<Self, String> {
        let host = if config.host.contains(':') && !config.host.starts_with('[') {
            format!("[{}]", config.host)
        } else {
            config.host.clone()
        };
        let authority = if config.port == 443 {
            host
        } else {
            format!("{host}:{}", config.port)
        };
        Ok(Self {
            peer,
            route,
            tls: tls::client(config, &[b"h2", b"http/1.1"])?,
            name: tls::server_name(&config.host)?,
            authority,
            path: config.path.clone(),
            h2: RefCell::new(None),
            h1: RefCell::new(Vec::new()),
            connect: Mutex::new(()),
            closed: Cell::new(false),
        })
    }

    pub(crate) fn close(&self) {
        self.closed.set(true);
        self.h2.borrow_mut().take();
        self.h1.borrow_mut().clear();
    }

    fn reusable(&self) -> Option<Sender> {
        if let Some(h2) = self.h2.borrow().as_ref().filter(|s| !s.is_closed()) {
            return Some(Sender::H2(h2.clone()));
        }
        let mut idle = self.h1.borrow_mut();
        while let Some(h1) = idle.pop() {
            if !h1.is_closed() {
                return Some(Sender::H1(h1));
            }
        }
        None
    }

    async fn sender(&self) -> Result<(Sender, bool), UpstreamError> {
        if let Some(sender) = self.reusable() {
            return Ok((sender, true));
        }
        let _guard = self.connect.lock().await;
        if let Some(sender) = self.reusable() {
            return Ok((sender, true));
        }
        if self.closed.get() {
            return Err(UpstreamError::Closed(SideEffectState::NotSent));
        }
        let tcp = socks5::dial(self.peer, self.route.as_ref())
            .await
            .map_err(|_| UpstreamError::Connect)?;
        let _ = tcp.set_nodelay(true);
        let stream = tokio_rustls::TlsConnector::from(Arc::clone(&self.tls))
            .connect(self.name.clone(), tcp)
            .await
            .map_err(|_| UpstreamError::Connect)?;
        let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
        let io = TokioIo::new(stream);
        if h2 {
            let (sender, conn) = http2::handshake(TokioExecutor::new(), io)
                .await
                .map_err(|_| UpstreamError::Connect)?;
            tokio::spawn(conn);
            *self.h2.borrow_mut() = Some(sender.clone());
            Ok((Sender::H2(sender), false))
        } else {
            let (sender, conn) = http1::handshake(io)
                .await
                .map_err(|_| UpstreamError::Connect)?;
            tokio::spawn(conn);
            Ok((Sender::H1(sender), false))
        }
    }

    pub(crate) async fn exchange(
        &self,
        query: &[u8],
        deadline: Instant,
        cancel: &TransportCancellation,
    ) -> Result<ExchangeResponse, UpstreamError> {
        let mut wire = query.to_vec();
        wire[..2].copy_from_slice(&[0, 0]);
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&wire);
        let separator = if self.path.contains('?') { '&' } else { '?' };
        let target = format!("{}{separator}dns={encoded}", self.path);
        for attempt in 0..2 {
            let (sender, reused) =
                bounded(deadline, cancel, SideEffectState::NotSent, self.sender()).await?;
            let result = bounded(
                deadline,
                cancel,
                SideEffectState::MaybeSent,
                self.send(sender, &target),
            )
            .await;
            match result {
                Ok(body) => return ExchangeResponse::restore(body, query, Transport::Tcp),
                Err(UpstreamError::Closed(_)) if attempt == 0 && reused => continue,
                Err(error) => return Err(error),
            }
        }
        Err(UpstreamError::Closed(SideEffectState::MaybeSent))
    }

    async fn send(&self, sender: Sender, target: &str) -> Result<Vec<u8>, UpstreamError> {
        let builder = hyper::Request::get(match &sender {
            Sender::H2(_) => format!("https://{}{target}", self.authority),
            Sender::H1(_) => target.to_owned(),
        })
        .header(hyper::header::ACCEPT, "application/dns-message");
        let builder = match &sender {
            Sender::H1(_) => builder.header(hyper::header::HOST, &self.authority),
            Sender::H2(_) => builder,
        };
        let request = builder
            .body(Empty::new())
            .map_err(|_| UpstreamError::InvalidRequest(crate::RequestError::Malformed))?;
        let closed = |error: hyper::Error| {
            if error.is_canceled() || error.is_closed() || error.is_incomplete_message() {
                UpstreamError::Closed(SideEffectState::MaybeSent)
            } else {
                UpstreamError::Io(SideEffectState::MaybeSent)
            }
        };
        let (response, h1) = match sender {
            Sender::H2(mut s) => {
                s.ready().await.map_err(closed)?;
                (s.send_request(request).await.map_err(closed)?, None)
            }
            Sender::H1(mut s) => {
                s.ready().await.map_err(closed)?;
                let response = s.send_request(request).await.map_err(closed)?;
                (response, Some(s))
            }
        };
        if response.status() != hyper::StatusCode::OK || !dns_message(response.headers()) {
            return Err(UpstreamError::MalformedResponse);
        }
        let body = Limited::new(response.into_body(), MAX_BODY)
            .collect()
            .await
            .map_err(|_| UpstreamError::MalformedResponse)?
            .to_bytes();
        if let Some(h1) = h1
            && !h1.is_closed()
            && !self.closed.get()
        {
            let mut idle = self.h1.borrow_mut();
            if idle.len() < MAX_IDLE_HTTP1 {
                idle.push(h1);
            }
        }
        Ok(body.to_vec())
    }
}

/// An RFC 8484 answer: media type `application/dns-message` (any case, with
/// or without parameters) and no content coding other than `identity`.
pub(crate) fn dns_message(headers: &hyper::HeaderMap) -> bool {
    let media = headers
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/dns-message"));
    let identity = headers
        .get_all(hyper::header::CONTENT_ENCODING)
        .iter()
        .all(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("identity"))
        });
    media && identity
}
