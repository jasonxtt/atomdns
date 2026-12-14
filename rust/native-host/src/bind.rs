//! Listener socket creation. The IPv6 wildcard (`:port`, `[::]:port`) is
//! bound dual-stack with `IPV6_V6ONLY` cleared explicitly, so IPv4 clients
//! reach it too; every other address binds exactly as written.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, UdpSocket};

/// Effective (`getsockopt`) receive buffer wanted on every UDP DNS listener.
///
/// A configuration save compiles the candidate on the single DNS thread and
/// blocks it for about 0.5-0.65 s; datagrams that arrive meanwhile wait in the
/// kernel buffer. The 5D-2b measurement showed the default (208 KiB effective,
/// about 170 small packets at roughly 1.2 KiB of kernel memory each) overflow
/// at 500 qps. 4 MiB holds about 3 400 packets: ten times that burst. Linux
/// stores twice the requested value, so 2 MiB requested (the production
/// `rmem_max`) already gives 4 MiB without privileges.
pub(crate) const UDP_RECEIVE_BUFFER_TARGET: usize = 4 * 1024 * 1024;

/// How a listener socket participates in port ownership and Linux multi-worker
/// `SO_REUSEPORT` sharing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BindMode {
    /// Single-worker (or non-Linux): never enables `SO_REUSEPORT`.
    Exclusive,
    /// Primary socket of an intra-process Linux `SO_REUSEPORT` worker group.
    ///
    /// Binds with `SO_REUSEPORT` cleared so the kernel enforces cross-instance
    /// port exclusivity (including against same-UID processes already holding
    /// `SO_REUSEPORT`), then enables `SO_REUSEPORT` after `bind()` (and before
    /// `listen()` on TCP) so intra-process [`BindMode::Sibling`] sockets can
    /// join the load-balancing group.
    PrimaryShared,
    /// Sibling socket of an intra-process Linux `SO_REUSEPORT` worker group:
    /// enables `SO_REUSEPORT` before `bind()` to join the already-claimed
    /// primary socket's group.
    Sibling,
}

pub(crate) fn udp_std(
    address: SocketAddr,
    mode: BindMode,
    log_buffer: bool,
) -> io::Result<std::net::UdpSocket> {
    let socket = match wildcard(Type::DGRAM, Protocol::UDP, address, mode)? {
        Wildcard::Bound(socket) => socket,
        Wildcard::Other => plain_udp(address, mode)?,
        Wildcard::NoIpv6(reason) => plain_udp(fallback(address, &reason), mode)?,
    };
    tune_receive_buffer(&socket, address, log_buffer);
    Ok(socket.into())
}

#[cfg(test)]
pub(crate) async fn udp(address: SocketAddr) -> io::Result<UdpSocket> {
    UdpSocket::from_std(udp_std(address, BindMode::Exclusive, true)?)
}

pub(crate) async fn udp_with_mode(address: SocketAddr, mode: BindMode) -> io::Result<UdpSocket> {
    UdpSocket::from_std(udp_std(address, mode, true)?)
}

/// The receive buffer the kernel actually granted (`None` when unreadable).
pub(crate) fn receive_buffer(socket: &UdpSocket) -> Option<usize> {
    socket2::SockRef::from(socket).recv_buffer_size().ok()
}

#[cfg(target_os = "linux")]
fn enable_reuse_port(socket: &Socket) -> io::Result<()> {
    socket.set_reuse_port(true)
}

#[cfg(not(target_os = "linux"))]
fn enable_reuse_port(_socket: &Socket) -> io::Result<()> {
    Ok(())
}

/// A bound, non-blocking UDP socket for exactly `address`.
fn plain_udp(address: SocketAddr, mode: BindMode) -> io::Result<Socket> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    if mode == BindMode::Sibling {
        enable_reuse_port(&socket)?;
    }
    socket.bind(&address.into())?;
    if mode == BindMode::PrimaryShared {
        enable_reuse_port(&socket)?;
    }
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// A bound, listening, non-blocking TCP socket for exactly `address`.
fn plain_tcp(address: SocketAddr, mode: BindMode) -> io::Result<Socket> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    socket.set_reuse_address(true)?;
    if mode == BindMode::Sibling {
        enable_reuse_port(&socket)?;
    }
    socket.bind(&address.into())?;
    if mode == BindMode::PrimaryShared {
        enable_reuse_port(&socket)?;
    }
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// The socket operations the receive-buffer policy needs, so the policy can be
/// tested against a kernel with a small `rmem_max` and without privileges.
trait BufferOps {
    fn request(&mut self, bytes: usize) -> io::Result<()>;
    fn force(&mut self, bytes: usize) -> io::Result<()>;
    fn effective(&mut self) -> io::Result<usize>;
}

struct SocketBuffer<'a>(&'a Socket);

impl BufferOps for SocketBuffer<'_> {
    fn request(&mut self, bytes: usize) -> io::Result<()> {
        self.0.set_recv_buffer_size(bytes)
    }

    #[cfg(target_os = "linux")]
    fn force(&mut self, bytes: usize) -> io::Result<()> {
        rustix::net::sockopt::set_socket_recv_buffer_size_force(self.0, bytes)
            .map_err(io::Error::from)
    }

    #[cfg(not(target_os = "linux"))]
    fn force(&mut self, _bytes: usize) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn effective(&mut self) -> io::Result<usize> {
        self.0.recv_buffer_size()
    }
}

/// How the policy ended; `effective` is `None` when the kernel's value could not be read.
#[derive(Debug, PartialEq, Eq)]
struct BufferOutcome {
    effective: Option<usize>,
    /// The target was not reached; carries the reason for the warning.
    shortfall: Option<String>,
}

/// Requests half the target (Linux doubles it), then, if `rmem_max` capped it,
/// tries to force it past the cap. Nothing here can fail a listener: whatever
/// the kernel granted is kept.
fn apply_receive_buffer(ops: &mut impl BufferOps, target: usize) -> BufferOutcome {
    let mut notes = Vec::new();
    if let Err(error) = ops.request(target / 2) {
        notes.push(format!("SO_RCVBUF: {error}"));
    }
    let mut effective = ops.effective();
    if effective.as_ref().is_ok_and(|bytes| *bytes < target) {
        match ops.force(target / 2) {
            Ok(()) => effective = ops.effective(),
            Err(error) => notes.push(format!("SO_RCVBUFFORCE: {error}")),
        }
    }
    let effective = match effective {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            notes.push(format!("reading the buffer: {error}"));
            None
        }
    };
    let shortfall = (effective.is_none_or(|bytes| bytes < target)).then(|| notes.join("; "));
    BufferOutcome {
        effective,
        shortfall,
    }
}

fn tune_receive_buffer(socket: &Socket, address: SocketAddr, log_buffer: bool) {
    let outcome = apply_receive_buffer(&mut SocketBuffer(socket), UDP_RECEIVE_BUFFER_TARGET);
    if !log_buffer {
        return;
    }
    match outcome {
        BufferOutcome {
            effective: Some(bytes),
            shortfall: None,
        } => crate::diag::info_line!("UDP listener {address}: receive buffer {bytes} bytes"),
        BufferOutcome {
            effective,
            shortfall,
        } => crate::diag::warn_line!(
            "UDP listener {address}: receive buffer is {} bytes, wanted {UDP_RECEIVE_BUFFER_TARGET}; queries that arrive while a \
             configuration save stalls the DNS thread may be dropped (raise net.core.rmem_max) {}",
            effective.map_or_else(|| "unknown".to_owned(), |bytes| bytes.to_string()),
            shortfall.unwrap_or_default()
        ),
    }
}

pub(crate) fn tcp_std(address: SocketAddr, mode: BindMode) -> io::Result<std::net::TcpListener> {
    let socket = match wildcard(Type::STREAM, Protocol::TCP, address, mode)? {
        Wildcard::Bound(socket) => {
            socket.listen(1024)?;
            socket
        }
        Wildcard::Other => plain_tcp(address, mode)?,
        Wildcard::NoIpv6(reason) => plain_tcp(fallback(address, &reason), mode)?,
    };
    Ok(socket.into())
}

pub(crate) async fn tcp_with_mode(address: SocketAddr, mode: BindMode) -> io::Result<TcpListener> {
    TcpListener::from_std(tcp_std(address, mode)?)
}

/// The peer address with an IPv4-mapped IPv6 address unmapped.
pub(crate) fn canonical_peer(peer: SocketAddr) -> SocketAddr {
    SocketAddr::new(peer.ip().to_canonical(), peer.port())
}

/// The IPv4 wildcard on the same port, used when the system cannot create an
/// IPv6 socket; `reason` is reported so a different failure is not mistaken
/// for a missing IPv6 stack.
fn fallback(address: SocketAddr, reason: &io::Error) -> SocketAddr {
    crate::diag::warn_line!(
        "listener {address}: cannot create an IPv6 socket ({reason}), binding 0.0.0.0:{} instead",
        address.port()
    );
    SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), address.port())
}

enum Wildcard {
    /// A bound, non-blocking dual-stack socket.
    Bound(Socket),
    /// Not the IPv6 wildcard: bind exactly as written.
    Other,
    /// The IPv6 wildcard, but the socket could not be created.
    NoIpv6(io::Error),
}

fn wildcard(
    ty: Type,
    protocol: Protocol,
    address: SocketAddr,
    mode: BindMode,
) -> io::Result<Wildcard> {
    let SocketAddr::V6(v6) = address else {
        return Ok(Wildcard::Other);
    };
    if !v6.ip().is_unspecified() {
        return Ok(Wildcard::Other);
    }
    let socket = match Socket::new(Domain::IPV6, ty, Some(protocol)) {
        Ok(socket) => socket,
        Err(error) => return Ok(Wildcard::NoIpv6(error)),
    };
    socket.set_only_v6(false)?;
    if ty == Type::STREAM {
        socket.set_reuse_address(true)?;
    }
    if mode == BindMode::Sibling {
        enable_reuse_port(&socket)?;
    }
    socket.bind(&address.into())?;
    if mode == BindMode::PrimaryShared {
        enable_reuse_port(&socket)?;
    }
    socket.set_nonblocking(true)?;
    Ok(Wildcard::Bound(socket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ipv4_fallback_keeps_the_port() {
        let reason = io::Error::from(io::ErrorKind::Unsupported);
        assert_eq!(
            fallback("[::]:53".parse().unwrap(), &reason),
            "0.0.0.0:53".parse().unwrap()
        );
    }

    #[test]
    fn the_ipv6_wildcard_is_bound_dual_stack_and_other_addresses_are_not_touched() {
        // `NoIpv6` (a system without IPv6) is the only other acceptable outcome.
        if let Wildcard::Bound(socket) = wildcard(
            Type::DGRAM,
            Protocol::UDP,
            "[::]:0".parse().unwrap(),
            BindMode::Exclusive,
        )
        .unwrap()
        {
            assert!(!socket.only_v6().unwrap(), "IPV6_V6ONLY must be cleared");
        }
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let address: SocketAddr = address.parse().unwrap();
            assert!(matches!(
                wildcard(Type::STREAM, Protocol::TCP, address, BindMode::Exclusive).unwrap(),
                Wildcard::Other
            ));
        }
    }

    /// A kernel with a given `rmem_max` (Linux stores twice the capped request).
    struct FakeKernel {
        max: usize,
        effective: Option<usize>,
        may_force: bool,
        fail_request: bool,
        forced: bool,
    }

    impl FakeKernel {
        fn new(max: usize, may_force: bool) -> Self {
            Self {
                max,
                effective: Some(212_992),
                may_force,
                fail_request: false,
                forced: false,
            }
        }
    }

    impl BufferOps for FakeKernel {
        fn request(&mut self, bytes: usize) -> io::Result<()> {
            if self.fail_request {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            self.effective = Some(2 * bytes.min(self.max));
            Ok(())
        }

        fn force(&mut self, bytes: usize) -> io::Result<()> {
            self.forced = true;
            if !self.may_force {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            self.effective = Some(2 * bytes);
            Ok(())
        }

        fn effective(&mut self) -> io::Result<usize> {
            self.effective
                .ok_or_else(|| io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    #[test]
    fn a_large_enough_rmem_max_reaches_the_target_without_forcing() {
        let mut kernel = FakeKernel::new(2 * 1024 * 1024, false);
        let outcome = apply_receive_buffer(&mut kernel, UDP_RECEIVE_BUFFER_TARGET);
        assert_eq!(outcome.effective, Some(UDP_RECEIVE_BUFFER_TARGET));
        assert_eq!(outcome.shortfall, None);
        assert!(!kernel.forced, "SO_RCVBUFFORCE is only a fallback");
    }

    #[test]
    fn a_low_rmem_max_is_forced_past_when_the_process_may() {
        let mut kernel = FakeKernel::new(128 * 1024, true);
        let outcome = apply_receive_buffer(&mut kernel, UDP_RECEIVE_BUFFER_TARGET);
        assert_eq!(outcome.effective, Some(UDP_RECEIVE_BUFFER_TARGET));
        assert_eq!(outcome.shortfall, None);
        assert!(kernel.forced);
    }

    #[test]
    fn a_low_rmem_max_without_privilege_keeps_the_capped_value_and_only_warns() {
        let mut kernel = FakeKernel::new(128 * 1024, false);
        let outcome = apply_receive_buffer(&mut kernel, UDP_RECEIVE_BUFFER_TARGET);
        assert_eq!(outcome.effective, Some(256 * 1024));
        assert!(outcome.shortfall.unwrap().contains("SO_RCVBUFFORCE"));
    }

    #[test]
    fn failing_socket_options_never_fail_the_listener() {
        let mut kernel = FakeKernel::new(2 * 1024 * 1024, false);
        kernel.fail_request = true;
        let outcome = apply_receive_buffer(&mut kernel, UDP_RECEIVE_BUFFER_TARGET);
        // The system default stays; forcing is tried and refused.
        assert_eq!(outcome.effective, Some(212_992));
        let reason = outcome.shortfall.unwrap();
        assert!(
            reason.contains("SO_RCVBUF:") && reason.contains("SO_RCVBUFFORCE"),
            "{reason}"
        );
        let mut unreadable = FakeKernel::new(2 * 1024 * 1024, false);
        unreadable.effective = None;
        unreadable.fail_request = true;
        let outcome = apply_receive_buffer(&mut unreadable, UDP_RECEIVE_BUFFER_TARGET);
        assert_eq!(outcome.effective, None);
        assert!(outcome.shortfall.is_some());
    }

    /// The most a plain `SO_RCVBUF` request can reach on this machine.
    #[cfg(target_os = "linux")]
    fn reachable() -> usize {
        let max = std::fs::read_to_string("/proc/sys/net/core/rmem_max")
            .ok()
            .and_then(|text| text.trim().parse::<usize>().ok())
            .unwrap_or(0);
        UDP_RECEIVE_BUFFER_TARGET.min(2 * max).max(1)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_udp_binding_path_enlarges_the_receive_buffer() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // The IPv6 wildcard (dual-stack path, or the plain IPv4 fallback on a host without IPv6).
            let wildcard = udp("[::]:0".parse().unwrap()).await.unwrap();
            // Any other address (the plain path).
            let loopback = udp("127.0.0.1:0".parse().unwrap()).await.unwrap();
            for socket in [&wildcard, &loopback] {
                assert!(receive_buffer(socket).unwrap() >= reachable());
            }
            // The fallback path itself: the plain creation the NoIpv6 case uses.
            let fallback = plain_udp("0.0.0.0:0".parse().unwrap(), BindMode::Exclusive).unwrap();
            tune_receive_buffer(&fallback, "0.0.0.0:0".parse().unwrap(), true);
            assert!(fallback.recv_buffer_size().unwrap() >= reachable());
            // Unchanged behaviour: a second bind of a bound UDP address is still refused.
            let taken = loopback.local_addr().unwrap();
            assert_eq!(
                udp(taken).await.unwrap_err().kind(),
                io::ErrorKind::AddrInUse
            );
        });
    }

    #[test]
    fn exclusive_mode_rejects_duplicate_and_allows_rebind_after_drop() {
        for raw in ["127.0.0.1:0", "0.0.0.0:0", "[::]:0"] {
            let addr: SocketAddr = raw.parse().unwrap();
            let udp_primary = udp_std(addr, BindMode::Exclusive, false).unwrap();
            let udp_bound = udp_primary.local_addr().unwrap();
            assert_eq!(
                udp_std(udp_bound, BindMode::Exclusive, false)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AddrInUse,
                "UDP exclusive duplicate must fail for {raw}"
            );
            drop(udp_primary);
            let udp_rebound = udp_std(udp_bound, BindMode::Exclusive, false).unwrap();
            assert_eq!(udp_rebound.local_addr().unwrap(), udp_bound);
            drop(udp_rebound);

            let tcp_primary = tcp_std(addr, BindMode::Exclusive).unwrap();
            let tcp_bound = tcp_primary.local_addr().unwrap();
            assert_eq!(
                tcp_std(tcp_bound, BindMode::Exclusive).unwrap_err().kind(),
                io::ErrorKind::AddrInUse,
                "TCP exclusive duplicate must fail for {raw}"
            );
            drop(tcp_primary);
            let tcp_rebound = tcp_std(tcp_bound, BindMode::Exclusive).unwrap();
            assert_eq!(tcp_rebound.local_addr().unwrap(), tcp_bound);
            drop(tcp_rebound);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn primary_shared_and_sibling_enforce_port_exclusivity_across_udp_tcp_and_wildcards() {
        for raw in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
            let addr: SocketAddr = raw.parse().unwrap();

            // UDP: PrimaryShared claims exclusive ownership, siblings join, second primary fails.
            let udp_primary = udp_std(addr, BindMode::PrimaryShared, false).unwrap();
            let udp_actual = udp_primary.local_addr().unwrap();
            let udp_siblings: Vec<_> = (0..3)
                .map(|_| udp_std(udp_actual, BindMode::Sibling, false).unwrap())
                .collect();
            for conflict_mode in [BindMode::PrimaryShared, BindMode::Exclusive] {
                assert_eq!(
                    udp_std(udp_actual, conflict_mode, false)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::AddrInUse,
                    "UDP {raw} must reject second instance ({conflict_mode:?})"
                );
            }
            if raw == "[::]:0" {
                let port = udp_actual.port();
                for overlapping in [
                    SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port),
                    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
                ] {
                    assert_eq!(
                        udp_std(overlapping, BindMode::PrimaryShared, false)
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::AddrInUse,
                        "UDP [::]:{port} must block overlapping {overlapping}"
                    );
                }
            }
            drop(udp_siblings);
            drop(udp_primary);
            let udp_rebound = udp_std(udp_actual, BindMode::PrimaryShared, false).unwrap();
            assert_eq!(udp_rebound.local_addr().unwrap(), udp_actual);
            drop(udp_rebound);

            // TCP: PrimaryShared claims exclusive ownership, siblings join, second primary fails.
            let tcp_primary = tcp_std(addr, BindMode::PrimaryShared).unwrap();
            let tcp_actual = tcp_primary.local_addr().unwrap();
            let tcp_siblings: Vec<_> = (0..3)
                .map(|_| tcp_std(tcp_actual, BindMode::Sibling).unwrap())
                .collect();
            for conflict_mode in [BindMode::PrimaryShared, BindMode::Exclusive] {
                assert_eq!(
                    tcp_std(tcp_actual, conflict_mode).unwrap_err().kind(),
                    io::ErrorKind::AddrInUse,
                    "TCP {raw} must reject second instance ({conflict_mode:?})"
                );
            }
            if raw == "[::]:0" {
                let port = tcp_actual.port();
                for overlapping in [
                    SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port),
                    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
                ] {
                    assert_eq!(
                        tcp_std(overlapping, BindMode::PrimaryShared)
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::AddrInUse,
                        "TCP [::]:{port} must block overlapping {overlapping}"
                    );
                }
            }
            drop(tcp_siblings);
            drop(tcp_primary);
            let tcp_rebound = tcp_std(tcp_actual, BindMode::PrimaryShared).unwrap();
            assert_eq!(tcp_rebound.local_addr().unwrap(), tcp_actual);
            drop(tcp_rebound);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn primary_shared_rejects_preexisting_reuseport_socket_of_same_uid() {
        // Simulate an already-running process of the same UID holding SO_REUSEPORT.
        let ext_udp = udp_std("127.0.0.1:0".parse().unwrap(), BindMode::Sibling, false).unwrap();
        let udp_addr = ext_udp.local_addr().unwrap();
        assert_eq!(
            udp_std(udp_addr, BindMode::PrimaryShared, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        drop(ext_udp);

        let ext_tcp = tcp_std("127.0.0.1:0".parse().unwrap(), BindMode::Sibling).unwrap();
        let tcp_addr = ext_tcp.local_addr().unwrap();
        assert_eq!(
            tcp_std(tcp_addr, BindMode::PrimaryShared)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        drop(ext_tcp);
    }

    #[test]
    fn mapped_peers_are_unmapped_and_real_ipv6_peers_are_kept() {
        assert_eq!(
            canonical_peer("[::ffff:192.0.2.7]:4000".parse().unwrap()),
            "192.0.2.7:4000".parse().unwrap()
        );
        let v6: SocketAddr = "[2001:db8::7]:4000".parse().unwrap();
        assert_eq!(canonical_peer(v6), v6);
    }
}
