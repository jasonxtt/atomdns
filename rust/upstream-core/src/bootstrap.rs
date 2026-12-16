//! Resolving an upstream's host name through its numeric bootstrap server
//! (plain UDP, one query per family resent within a short attempt, answer kept
//! for its TTL clamped to five minutes .. one day). A failed refresh keeps
//! using the previous address.

use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::time::{Duration, Instant};

use atomdns_dns_core::{
    AddressFamily, CnameChainPolicy, QueryIdSource, ResolverWireError, build_resolver_query,
    parse_query, parse_resolver_response,
};
use tokio::net::UdpSocket;
use tokio::sync::watch;

use crate::UpstreamError;
use crate::udp::random_u16;

/// `bootstrap_version`: `0` both families preferring IPv4, `4` A only, `6` AAAA only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BootstrapFamily {
    #[default]
    Ipv4,
    Ipv6,
    PreferIpv4,
}

/// One family's lookup: the query is sent at once and resent every [`RESEND`].
const ATTEMPT: Duration = Duration::from_millis(1500);
const RESEND: Duration = Duration::from_millis(500);
/// In dual mode an AAAA answer waits this long for the preferred A answer; the
/// A lookup then goes on and replaces the address if it succeeds.
const PREFER_IPV4_GRACE: Duration = Duration::from_millis(250);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(10);
const MIN_TTL: Duration = Duration::from_secs(300);
const MAX_TTL: Duration = Duration::from_secs(86_400);

struct Kernel;
impl QueryIdSource for Kernel {
    fn next_id(&mut self) -> u16 {
        random_u16()
    }
}

/// Cheap to share: a refresh runs in its own task, so a caller that gives up
/// (deadline, cancellation, a lost race) does not throw away an address that
/// arrives later, and concurrent callers wait for the same refresh.
pub(crate) struct Resolver(Rc<State>);

type Refresh = watch::Receiver<Option<Option<SocketAddr>>>;

struct State {
    host: String,
    port: u16,
    server: SocketAddr,
    family: BootstrapFamily,
    policy: CnameChainPolicy,
    cached: RefCell<Option<(SocketAddr, Instant)>>,
    refresh: RefCell<Option<Refresh>>,
}

impl Resolver {
    pub(crate) fn new(
        host: &str,
        port: u16,
        server: SocketAddr,
        family: BootstrapFamily,
    ) -> Result<Self, String> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        build_resolver_query(&host, AddressFamily::Ipv4, &mut Kernel)
            .map_err(|_| format!("invalid upstream host {host:?}"))?;
        Ok(Self(Rc::new(State {
            host,
            port,
            server,
            family,
            policy: CnameChainPolicy::default(),
            cached: RefCell::new(None),
            refresh: RefCell::new(None),
        })))
    }

    pub(crate) async fn resolve(&self) -> Result<SocketAddr, UpstreamError> {
        if let Some(peer) = self.0.fresh() {
            return Ok(peer);
        }
        let mut refresh = self.refresh();
        let done = refresh
            .wait_for(Option::is_some)
            .await
            .map_err(|_| UpstreamError::Connect)?;
        (*done).flatten().ok_or(UpstreamError::Connect)
    }

    /// The refresh in flight, or a new one.
    fn refresh(&self) -> Refresh {
        if let Some(refresh) = &*self.0.refresh.borrow() {
            return refresh.clone();
        }
        let (tx, rx) = watch::channel(None);
        *self.0.refresh.borrow_mut() = Some(rx.clone());
        let state = Rc::clone(&self.0);
        tokio::task::spawn_local(async move {
            let publish = |found: Result<(IpAddr, u32), ()>| {
                let peer = state.store(found);
                *state.refresh.borrow_mut() = None;
                let _ = tx.send(Some(peer));
            };
            match state.family {
                BootstrapFamily::Ipv4 => publish(state.lookup(AddressFamily::Ipv4).await),
                BootstrapFamily::Ipv6 => publish(state.lookup(AddressFamily::Ipv6).await),
                BootstrapFamily::PreferIpv4 => {
                    let v4 = state.lookup(AddressFamily::Ipv4);
                    let v6 = state.lookup(AddressFamily::Ipv6);
                    tokio::pin!(v4, v6);
                    tokio::select! {
                        biased;
                        found = &mut v4 => match found {
                            Ok(found) => publish(Ok(found)),
                            Err(()) => publish(v6.await),
                        },
                        found = &mut v6 => match found {
                            Err(()) => publish(v4.await),
                            Ok(v6_found) => match tokio::time::timeout(PREFER_IPV4_GRACE, &mut v4).await {
                                Ok(Ok(v4_found)) => publish(Ok(v4_found)),
                                Ok(Err(())) => publish(Ok(v6_found)),
                                Err(_) => {
                                    publish(Ok(v6_found));
                                    if let Ok(v4_found) = v4.await {
                                        state.store(Ok(v4_found));
                                    }
                                }
                            },
                        },
                    }
                }
            }
        });
        rx
    }
}

impl State {
    fn fresh(&self) -> Option<SocketAddr> {
        self.cached
            .borrow()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(peer, _)| peer)
    }

    /// Keeps a found address for its TTL; after a failure the previous
    /// address, if any, is used for a while longer.
    fn store(&self, found: Result<(IpAddr, u32), ()>) -> Option<SocketAddr> {
        let mut cached = self.cached.borrow_mut();
        match found {
            Ok((ip, ttl)) => {
                let peer = SocketAddr::new(ip, self.port);
                let keep = Duration::from_secs(u64::from(ttl)).clamp(MIN_TTL, MAX_TTL);
                *cached = Some((peer, Instant::now() + keep));
                Some(peer)
            }
            Err(()) => {
                let stale = cached.map(|(peer, _)| peer)?;
                *cached = Some((stale, Instant::now() + RETRY_AFTER_FAILURE));
                Some(stale)
            }
        }
    }

    /// One family. A correlated reply ends it, a negative one (no data, an
    /// error code, unusable) included; anything else from the peer is ignored.
    async fn lookup(&self, family: AddressFamily) -> Result<(IpAddr, u32), ()> {
        let query = build_resolver_query(&self.host, family, &mut Kernel).map_err(drop)?;
        let id = u16::from_be_bytes([query[0], query[1]]);
        let qname = parse_query(&query).map_err(drop)?.1.qname_wire;
        let local: SocketAddr = if self.server.is_ipv4() {
            ([0, 0, 0, 0], 0).into()
        } else {
            ([0u16; 8], 0).into()
        };
        let socket = UdpSocket::bind(local).await.map_err(drop)?;
        socket.connect(self.server).await.map_err(drop)?;
        socket.send(&query).await.map_err(drop)?;
        let mut buf = vec![0u8; 65_535];
        let deadline = tokio::time::Instant::now() + ATTEMPT;
        let mut resend = tokio::time::Instant::now() + RESEND;
        loop {
            let n = match tokio::time::timeout_at(resend.min(deadline), socket.recv(&mut buf)).await
            {
                Ok(received) => received.map_err(drop)?,
                Err(_) if tokio::time::Instant::now() >= deadline => return Err(()),
                Err(_) => {
                    socket.send(&query).await.map_err(drop)?;
                    resend += RESEND;
                    continue;
                }
            };
            match parse_resolver_response(&buf[..n], family, &qname, id, &self.policy) {
                Ok(selected) => return Ok((selected.address, selected.ttl)),
                Err(
                    ResolverWireError::MismatchedId
                    | ResolverWireError::QuestionMismatch
                    | ResolverWireError::NotAResponse
                    | ResolverWireError::UnexpectedOpcode(_),
                ) => {}
                Err(_) => return Err(()),
            }
        }
    }
}
