//! Resolving an upstream's host name through its numeric bootstrap server
//! (plain UDP, one query per family, answer kept for its TTL clamped to five
//! minutes .. one day). A failed refresh keeps using the previous address.

use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use atomdns_dns_core::{
    AddressFamily, CnameChainPolicy, QueryIdSource, build_resolver_query, parse_query,
    parse_resolver_response,
};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;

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

const ATTEMPT: Duration = Duration::from_millis(1500);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(10);
const MIN_TTL: Duration = Duration::from_secs(300);
const MAX_TTL: Duration = Duration::from_secs(86_400);

struct Kernel;
impl QueryIdSource for Kernel {
    fn next_id(&mut self) -> u16 {
        random_u16()
    }
}

pub(crate) struct Resolver {
    host: String,
    port: u16,
    server: SocketAddr,
    family: BootstrapFamily,
    policy: CnameChainPolicy,
    cached: RefCell<Option<(SocketAddr, Instant)>>,
    refresh: Mutex<()>,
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
        Ok(Self {
            host,
            port,
            server,
            family,
            policy: CnameChainPolicy::default(),
            cached: RefCell::new(None),
            refresh: Mutex::new(()),
        })
    }

    fn fresh(&self) -> Option<SocketAddr> {
        self.cached
            .borrow()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(peer, _)| peer)
    }

    pub(crate) async fn resolve(&self) -> Result<SocketAddr, UpstreamError> {
        if let Some(peer) = self.fresh() {
            return Ok(peer);
        }
        let _guard = self.refresh.lock().await;
        if let Some(peer) = self.fresh() {
            return Ok(peer);
        }
        let found = match self.family {
            BootstrapFamily::Ipv4 => self.lookup(AddressFamily::Ipv4).await,
            BootstrapFamily::Ipv6 => self.lookup(AddressFamily::Ipv6).await,
            // Both at once, so a missing A record costs no extra round trip.
            BootstrapFamily::PreferIpv4 => {
                let (v4, v6) = tokio::join!(
                    self.lookup(AddressFamily::Ipv4),
                    self.lookup(AddressFamily::Ipv6)
                );
                v4.or(v6)
            }
        };
        if let Ok((ip, ttl)) = found {
            let peer = SocketAddr::new(ip, self.port);
            let keep = Duration::from_secs(u64::from(ttl)).clamp(MIN_TTL, MAX_TTL);
            *self.cached.borrow_mut() = Some((peer, Instant::now() + keep));
            return Ok(peer);
        }
        let stale = self.cached.borrow().map(|(peer, _)| peer);
        match stale {
            Some(peer) => {
                *self.cached.borrow_mut() = Some((peer, Instant::now() + RETRY_AFTER_FAILURE));
                Ok(peer)
            }
            None => Err(UpstreamError::Connect),
        }
    }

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
        loop {
            let n = tokio::time::timeout_at(deadline, socket.recv(&mut buf))
                .await
                .map_err(drop)?
                .map_err(drop)?;
            if let Ok(selected) =
                parse_resolver_response(&buf[..n], family, &qname, id, &self.policy)
            {
                return Ok((selected.address, selected.ttl));
            }
        }
    }
}
