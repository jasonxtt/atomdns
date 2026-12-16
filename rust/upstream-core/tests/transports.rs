//! End-to-end checks of each transport against local fixtures (loopback
//! only; documentation addresses in answers).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use atomdns_upstream_core::{
    BootstrapFamily, Protocol, Transport, TransportCancellation, Upstream, UpstreamConfig,
    UpstreamError,
};

fn query(id: u16, name: &str) -> Vec<u8> {
    let mut packet = id.to_be_bytes().to_vec();
    packet.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        packet.push(u8::try_from(label.len()).unwrap());
        packet.extend_from_slice(label.as_bytes());
    }
    packet.extend_from_slice(&[0, 0, 1, 0, 1]);
    packet
}

/// An answer to `query` with one A record 192.0.2.`last`.
fn answer(query: &[u8], last: u8, truncated: bool) -> Vec<u8> {
    let mut packet = query.to_vec();
    packet[2] = 0x81 | if truncated { 0x02 } else { 0 };
    packet[3] = 0x80;
    if truncated {
        return packet;
    }
    packet[7] = 1;
    packet.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, last]);
    packet
}

fn last_octet(wire: &[u8]) -> u8 {
    wire[wire.len() - 1]
}

fn run<F: std::future::Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, future)
}

fn config(protocol: Protocol, dial: SocketAddr) -> UpstreamConfig {
    UpstreamConfig {
        protocol,
        host: dial.ip().to_string(),
        port: dial.port(),
        path: "/dns-query".into(),
        dial: Some(dial),
        bootstrap: None,
        bootstrap_family: BootstrapFamily::default(),
        socks5: None,
        insecure_skip_verify: false,
        roots: None,
    }
}

/// A UDP server thread; `respond` maps (index, datagram) to an optional reply.
fn udp_server(
    respond: impl Fn(usize, &[u8]) -> Option<Vec<u8>> + Send + 'static,
) -> (SocketAddr, Arc<AtomicBool>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let address = socket.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut index = 0;
        while !flag.load(Ordering::SeqCst) {
            if let Ok((n, peer)) = socket.recv_from(&mut buf) {
                if let Some(reply) = respond(index, &buf[..n]) {
                    let _ = socket.send_to(&reply, peer);
                }
                index += 1;
            }
        }
    });
    (address, stop)
}

fn read_frame(stream: &mut impl Read) -> Option<Vec<u8>> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len).ok()?;
    let mut frame = vec![0; usize::from(u16::from_be_bytes(len))];
    stream.read_exact(&mut frame).ok()?;
    Some(frame)
}

fn write_frame(stream: &mut impl Write, frame: &[u8]) {
    let mut out = u16::try_from(frame.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(frame);
    stream.write_all(&out).unwrap();
}

fn deadline(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

#[test]
fn udp_answer_carries_the_callers_id() {
    let (address, stop) = udp_server(|_, q| Some(answer(q, 7, false)));
    run(async {
        let upstream = Upstream::udp(address);
        let response = upstream
            .exchange(
                &query(0x1234, "a.example"),
                deadline(2000),
                &TransportCancellation::new(),
            )
            .await
            .unwrap();
        assert_eq!(response.request_id(), 0x1234);
        assert_eq!(&response.wire()[..2], &[0x12, 0x34]);
        assert_eq!(response.transport(), Transport::Udp);
        assert_eq!(last_octet(response.wire()), 7);
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn udp_refusal_fails_at_once() {
    let closed = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    run(async {
        let upstream = Upstream::udp(closed);
        let started = Instant::now();
        let error = upstream
            .exchange(
                &query(1, "a.example"),
                deadline(3000),
                &TransportCancellation::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, UpstreamError::Io(_)), "{error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    });
}

#[test]
fn udp_retransmits_a_lost_query() {
    let (address, stop) = udp_server(|index, q| (index > 0).then(|| answer(q, 9, false)));
    run(async {
        let upstream = Upstream::udp(address);
        let started = Instant::now();
        let response = upstream
            .exchange(
                &query(2, "lost.example"),
                deadline(2000),
                &TransportCancellation::new(),
            )
            .await
            .unwrap();
        assert_eq!(last_octet(response.wire()), 9);
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "{:?}",
            started.elapsed()
        );
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn truncated_udp_answer_is_retried_over_tcp() {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind(address).unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        let (n, peer) = udp.recv_from(&mut buf).unwrap();
        udp.send_to(&answer(&buf[..n], 0, true), peer).unwrap();
    });
    std::thread::spawn(move || {
        let (mut stream, _) = tcp.accept().unwrap();
        let q = read_frame(&mut stream).unwrap();
        write_frame(&mut stream, &answer(&q, 11, false));
    });
    run(async {
        let upstream = Upstream::udp(address);
        let response = upstream
            .exchange(
                &query(3, "big.example"),
                deadline(2000),
                &TransportCancellation::new(),
            )
            .await
            .unwrap();
        assert_eq!(response.transport(), Transport::Tcp);
        assert!(!response.truncated());
        assert_eq!(last_octet(response.wire()), 11);
        assert_eq!(response.request_id(), 3);
    });
}

#[test]
fn silent_upstream_is_marked_down_and_an_answer_restores_it() {
    let answering = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&answering);
    let (address, stop) =
        udp_server(move |_, q| flag.load(Ordering::SeqCst).then(|| answer(q, 1, false)));
    run(async {
        let upstream = Upstream::udp(address);
        let cancel = TransportCancellation::new();
        for index in 0..4 {
            let error = upstream
                .exchange(&query(index, "silent.example"), deadline(200), &cancel)
                .await
                .unwrap_err();
            assert!(error.is_timeout());
            if index < 3 {
                assert!(
                    !upstream.is_down(),
                    "not down before 4 unanswered over 1.5 s"
                );
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        // A sweep (every 200 ms) has counted the fourth expiry by now.
        assert!(upstream.is_down());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(upstream.available(), "due for a probe");
        answering.store(true, Ordering::SeqCst);
        upstream
            .exchange(&query(9, "back.example"), deadline(2000), &cancel)
            .await
            .unwrap();
        assert!(!upstream.is_down());
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn queries_waiting_on_an_upstream_marked_down_fail_before_their_deadline() {
    let (address, stop) = udp_server(|_, _| None);
    run(async {
        let upstream = std::rc::Rc::new(Upstream::udp(address));
        let started = Instant::now();
        let mut waiting = Vec::new();
        for index in 0..4 {
            let upstream = std::rc::Rc::clone(&upstream);
            waiting.push(tokio::task::spawn_local(async move {
                let cancel = TransportCancellation::new();
                let result = upstream
                    .exchange(&query(index, "silent.example"), deadline(5000), &cancel)
                    .await;
                (result.unwrap_err(), started.elapsed())
            }));
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        for task in waiting {
            let (error, elapsed) = task.await.unwrap();
            assert!(!error.is_timeout(), "{error}");
            assert!(elapsed < Duration::from_millis(3600), "{elapsed:?}");
        }
        assert!(upstream.is_down());
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn a_burst_to_a_silent_upstream_that_gets_no_more_queries_fails_before_its_deadline() {
    let (address, stop) = udp_server(|_, _| None);
    run(async {
        let upstream = std::rc::Rc::new(Upstream::udp(address));
        for (error, elapsed) in burst(&upstream).await {
            assert!(!error.is_timeout(), "{error}");
            assert!(elapsed < Duration::from_millis(3600), "{elapsed:?}");
        }
        assert!(upstream.is_down());
    });
    stop.store(true, Ordering::SeqCst);
}

/// A TCP (or, with `tls`, TLS) server that accepts and reads but never answers.
fn silent_stream_server(tls: Option<Arc<rustls::ServerConfig>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let tls = tls.clone();
            std::thread::spawn(move || {
                let mut sink = [0u8; 4096];
                if let Some(server) = tls {
                    let connection = rustls::ServerConnection::new(server).unwrap();
                    let mut tls = rustls::StreamOwned::new(connection, stream);
                    while tls.read(&mut sink).is_ok_and(|n| n > 0) {}
                } else {
                    let mut stream = stream;
                    while stream.read(&mut sink).is_ok_and(|n| n > 0) {}
                }
            });
        }
    });
    address
}

/// Sends eight queries at once with a 5 s deadline and returns each outcome
/// with the time it took.
async fn burst(upstream: &std::rc::Rc<Upstream>) -> Vec<(UpstreamError, Duration)> {
    let started = Instant::now();
    let waiting: Vec<_> = (0..8)
        .map(|index| {
            let upstream = std::rc::Rc::clone(upstream);
            tokio::task::spawn_local(async move {
                let cancel = TransportCancellation::new();
                let result = upstream
                    .exchange(&query(index, "burst.example"), deadline(5000), &cancel)
                    .await;
                (result.unwrap_err(), started.elapsed())
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for task in waiting {
        outcomes.push(task.await.unwrap());
    }
    outcomes
}

#[test]
fn a_burst_to_a_silent_tcp_or_doh_upstream_fails_before_its_deadline() {
    let tcp = silent_stream_server(None);
    let (roots, server) = tls_fixture(b"http/1.1");
    let https = silent_stream_server(Some(server));
    run(async {
        for upstream in [
            Upstream::new(config(Protocol::Tcp, tcp)).unwrap(),
            doh(https, &roots),
        ] {
            let upstream = std::rc::Rc::new(upstream);
            for (error, elapsed) in burst(&upstream).await {
                assert!(!error.is_timeout(), "{error}");
                assert!(elapsed < Duration::from_millis(3600), "{elapsed:?}");
            }
            assert!(upstream.is_down());
        }
    });
}

#[test]
fn queries_their_callers_gave_up_on_do_not_count_against_a_tcp_upstream() {
    let address = silent_stream_server(None);
    run(async {
        let upstream = std::rc::Rc::new(Upstream::new(config(Protocol::Tcp, address)).unwrap());
        let cancel = TransportCancellation::new();
        let abandoned: Vec<_> = (0..8)
            .map(|index| {
                let (upstream, cancel) = (std::rc::Rc::clone(&upstream), cancel.clone());
                tokio::task::spawn_local(async move {
                    upstream
                        .exchange(&query(index, "race.example"), deadline(5000), &cancel)
                        .await
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        cancel.cancel();
        for task in abandoned {
            let result = task.await.unwrap();
            assert!(
                matches!(result, Err(UpstreamError::Cancelled(_))),
                "{result:?}"
            );
        }
        // One silent query alone never makes four.
        let error = upstream
            .exchange(
                &query(9, "alone.example"),
                deadline(3000),
                &TransportCancellation::new(),
            )
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error}");
        assert!(!upstream.is_down());
    });
}

/// Marks `upstream` down with timed-out queries (4 over more than 1.5 s) and
/// waits until it is due for a probe.
async fn mark_down(upstream: &Upstream, name: &str) {
    let cancel = TransportCancellation::new();
    for index in 0..4 {
        let error = upstream
            .exchange(&query(index, name), deadline(200), &cancel)
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error}");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert!(upstream.is_down());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(upstream.available(), "due for a probe");
}

#[test]
fn probes_continue_after_a_cancelled_dropped_or_failed_probe_and_an_answer_restores() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let answering = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&answering);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let flag = Arc::clone(&flag);
            std::thread::spawn(move || {
                while let Some(q) = read_frame(&mut stream) {
                    if flag.load(Ordering::SeqCst) {
                        write_frame(&mut stream, &answer(&q, 7, false));
                    }
                }
            });
        }
    });
    run(async {
        let upstream = Upstream::new(config(Protocol::Tcp, address)).unwrap();
        mark_down(&upstream, "silent.example").await;

        // The probe loses a race: its caller cancels it. Probes do not wait
        // for each other, so the next one goes through after the interval.
        let cancel = TransportCancellation::new();
        let race = query(10, "race.example");
        let probe = upstream.exchange(&race, deadline(2000), &cancel);
        let canceller = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(probe, canceller);
        assert!(
            matches!(result, Err(UpstreamError::Cancelled(_))),
            "{result:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(upstream.available(), "probed again after a cancelled probe");

        // The probe's future is dropped mid-flight.
        let cancel = TransportCancellation::new();
        let dropped = query(11, "drop.example");
        tokio::select! {
            _ = upstream.exchange(&dropped, deadline(2000), &cancel) => panic!("no answer expected"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(upstream.available(), "probed again after a dropped probe");

        // A probe that times out: still down, the next probe comes within a second.
        let error = upstream
            .exchange(&query(12, "probe.example"), deadline(200), &cancel)
            .await
            .unwrap_err();
        assert!(error.is_timeout());
        assert!(upstream.is_down());
        assert!(
            !upstream.available(),
            "the next probe waits for the interval"
        );

        // Once the upstream answers again, the next probe restores it.
        answering.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(upstream.available());
        upstream
            .exchange(&query(13, "back.example"), deadline(2000), &cancel)
            .await
            .unwrap();
        assert!(!upstream.is_down());
    });
}

#[test]
fn tcp_pipelines_queries_on_one_connection_and_matches_answers_by_id() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        count.fetch_add(1, Ordering::SeqCst);
        let first = read_frame(&mut stream).unwrap();
        let second = read_frame(&mut stream).unwrap();
        // Answers in reverse order.
        write_frame(&mut stream, &answer(&second, 2, false));
        write_frame(&mut stream, &answer(&first, 1, false));
        let _ = read_frame(&mut stream);
    });
    run(async {
        let upstream = Upstream::new(config(Protocol::Tcp, address)).unwrap();
        let cancel = TransportCancellation::new();
        let (a, b) = (query(0xa1, "one.example"), query(0xb2, "two.example"));
        let first = upstream.exchange(&a, deadline(2000), &cancel);
        let second = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            upstream.exchange(&b, deadline(2000), &cancel).await
        };
        let (first, second) = tokio::join!(first, second);
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!((first.request_id(), last_octet(first.wire())), (0xa1, 1));
        assert_eq!((second.request_id(), last_octet(second.wire())), (0xb2, 2));
        assert_eq!(first.transport(), Transport::Tcp);
    });
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn tcp_query_is_retried_when_the_server_closes_after_an_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            if let Some(q) = read_frame(&mut stream) {
                write_frame(&mut stream, &answer(&q, 5, false));
            }
        }
    });
    run(async {
        let upstream = Upstream::new(config(Protocol::Tcp, address)).unwrap();
        let cancel = TransportCancellation::new();
        for index in 0..3 {
            let response = upstream
                .exchange(&query(index, "close.example"), deadline(2000), &cancel)
                .await
                .unwrap();
            assert_eq!(response.request_id(), index);
        }
    });
}

fn tls_fixture(alpn: &[u8]) -> (rustls::RootCertStore, Arc<rustls::ServerConfig>) {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
        SanType, date_time_ymd,
    };
    let root_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut root_params = CertificateParams::default();
    root_params
        .distinguished_name
        .push(DnType::CommonName, "upstream-core-test-root");
    root_params.not_before = date_time_ymd(2024, 1, 1);
    root_params.not_after = date_time_ymd(2036, 1, 1);
    root_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let root = root_params.self_signed(&root_key).unwrap();
    let issuer = Issuer::from_params(&root_params, &root_key);
    let leaf_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut leaf_params = CertificateParams::default();
    leaf_params.subject_alt_names = vec![
        SanType::IpAddress([127, 0, 0, 1].into()),
        SanType::DnsName("dns.example".try_into().unwrap()),
    ];
    leaf_params.not_before = date_time_ymd(2024, 1, 1);
    leaf_params.not_after = date_time_ymd(2036, 1, 1);
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
    )
    .unwrap();
    config.alpn_protocols = vec![alpn.to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(root.der().clone()).unwrap();
    (roots, Arc::new(config))
}

#[test]
fn doq_reuses_one_connection_and_sends_id_zero() {
    let (roots, server) = tls_fixture(b"doq");
    run(async {
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(server).unwrap();
        let endpoint = quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(crypto)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let connections = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = std::rc::Rc::clone(&connections);
        tokio::task::spawn_local(async move {
            while let Some(incoming) = endpoint.accept().await {
                let connection = incoming.await.unwrap();
                seen.set(seen.get() + 1);
                tokio::task::spawn_local(async move {
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        let message = recv.read_to_end(65_537).await.unwrap();
                        assert_eq!(&message[2..4], &[0, 0], "DoQ queries carry ID 0");
                        let reply = answer(&message[2..], 4, false);
                        let mut out = u16::try_from(reply.len()).unwrap().to_be_bytes().to_vec();
                        out.extend_from_slice(&reply);
                        send.write_all(&out).await.unwrap();
                        send.finish().unwrap();
                    }
                });
            }
        });
        let mut settings = config(Protocol::Quic, address);
        settings.roots = Some(Arc::new(roots));
        let upstream = Upstream::new(settings).unwrap();
        let cancel = TransportCancellation::new();
        for id in [0x0102, 0x0304] {
            let response = upstream
                .exchange(&query(id, "quic.example"), deadline(3000), &cancel)
                .await
                .unwrap();
            assert_eq!(response.request_id(), id);
            assert_eq!(&response.wire()[..2], &id.to_be_bytes());
            assert_eq!(response.transport(), Transport::Quic);
            assert_eq!(last_octet(response.wire()), 4);
        }
        assert_eq!(connections.get(), 1);
        upstream.close().await;
        assert!(upstream.is_closed());
    });
}

// ------------------------------------------------------------------ bootstrap

/// How the fake bootstrap server treats one family.
#[derive(Clone, Copy)]
enum Leg {
    /// An address record (`127.0.0.1` or `::1`).
    Address,
    /// NOERROR without an answer.
    NoData,
    /// Never answers.
    Silent,
    /// Drops the first query, answers the resend.
    LoseFirst,
    /// Answers after this many milliseconds.
    Late(u64),
}

/// The bootstrap reply to `query` (question copied, OPT dropped).
fn bootstrap_reply(query: &[u8], qtype: u16, address: bool) -> Vec<u8> {
    let mut end = 12;
    while query[end] != 0 {
        end += usize::from(query[end]) + 1;
    }
    end += 5;
    let mut reply = query[..end].to_vec();
    reply[2] = 0x81;
    reply[3] = 0x80;
    reply[10] = 0;
    reply[11] = 0;
    if address {
        reply[7] = 1;
        reply.extend_from_slice(&[0xc0, 0x0c]);
        reply.extend_from_slice(&qtype.to_be_bytes());
        reply.extend_from_slice(&[0, 1, 0, 0, 0x0e, 0x10]);
        if qtype == 1 {
            reply.extend_from_slice(&[0, 4, 127, 0, 0, 1]);
        } else {
            reply.extend_from_slice(&[0, 16]);
            reply.extend_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
        }
    }
    reply
}

fn qtype(query: &[u8]) -> u16 {
    let mut end = 12;
    while query[end] != 0 {
        end += usize::from(query[end]) + 1;
    }
    u16::from_be_bytes([query[end + 1], query[end + 2]])
}

/// A bootstrap server; returns its address and the query types it received.
fn bootstrap_server(a: Leg, aaaa: Leg) -> (SocketAddr, Arc<std::sync::Mutex<Vec<u16>>>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok((n, peer)) = socket.recv_from(&mut buf) {
            let query = buf[..n].to_vec();
            let kind = qtype(&query);
            let earlier = {
                let mut log = log.lock().unwrap();
                let earlier = log.iter().filter(|seen| **seen == kind).count();
                log.push(kind);
                earlier
            };
            let leg = if kind == 1 { a } else { aaaa };
            let reply = match leg {
                Leg::Address => Some((bootstrap_reply(&query, kind, true), 0)),
                Leg::NoData => Some((bootstrap_reply(&query, kind, false), 0)),
                Leg::Silent => None,
                Leg::LoseFirst => (earlier > 0).then(|| (bootstrap_reply(&query, kind, true), 0)),
                Leg::Late(ms) => (earlier == 0).then(|| (bootstrap_reply(&query, kind, true), ms)),
            };
            if let Some((reply, delay)) = reply {
                let socket = socket.try_clone().unwrap();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(delay));
                    let _ = socket.send_to(&reply, peer);
                });
            }
        }
    });
    (address, seen)
}

fn bootstrapped(port: u16, server: SocketAddr, family: BootstrapFamily) -> Upstream {
    Upstream::new(UpstreamConfig {
        protocol: Protocol::Udp,
        host: "dns.example".into(),
        port,
        path: String::new(),
        dial: None,
        bootstrap: Some(server),
        bootstrap_family: family,
        socks5: None,
        insecure_skip_verify: false,
        roots: None,
    })
    .unwrap()
}

/// Resolves through `upstream` (the exchange itself may fail) and returns the
/// peer it chose and how long that took.
async fn resolve(upstream: &Upstream, ms: u64) -> (Option<SocketAddr>, Duration) {
    let started = Instant::now();
    let cancel = TransportCancellation::new();
    let _ = upstream
        .exchange(&query(1, "probe.example"), deadline(ms), &cancel)
        .await;
    (upstream.peer(), started.elapsed())
}

#[test]
fn dual_bootstrap_takes_a_lone_family_without_waiting_for_the_other() {
    let (target, stop) = udp_server(|_, q| Some(answer(q, 1, false)));
    run(async {
        // A only: the AAAA no-data reply ends that leg at once.
        let (server, _) = bootstrap_server(Leg::Address, Leg::NoData);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        let (peer, took) = resolve(&upstream, 2000).await;
        assert_eq!(peer, Some(target));
        assert!(took < Duration::from_millis(300), "{took:?}");

        // AAAA only: the A no-data reply does not hold up the IPv6 address.
        let (server, _) = bootstrap_server(Leg::NoData, Leg::Address);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        let (peer, took) = resolve(&upstream, 2000).await;
        assert_eq!(
            peer,
            Some(SocketAddr::from((
                std::net::Ipv6Addr::LOCALHOST,
                target.port()
            )))
        );
        assert!(took < Duration::from_millis(300), "{took:?}");

        // Both: IPv4 is preferred.
        let (server, _) = bootstrap_server(Leg::Address, Leg::Address);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        assert_eq!(resolve(&upstream, 2000).await.0, Some(target));
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn dual_bootstrap_uses_ipv6_when_ipv4_is_silent_and_resends_a_lost_query() {
    let (target, stop) = udp_server(|_, q| Some(answer(q, 1, false)));
    run(async {
        let (server, _) = bootstrap_server(Leg::Silent, Leg::Address);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        let (peer, took) = resolve(&upstream, 3000).await;
        assert!(peer.is_some_and(|peer| peer.is_ipv6()), "{peer:?}");
        assert!(took < Duration::from_millis(700), "{took:?}");

        let (server, seen) = bootstrap_server(Leg::LoseFirst, Leg::NoData);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        let (peer, took) = resolve(&upstream, 3000).await;
        assert_eq!(peer, Some(target));
        assert!(took < Duration::from_millis(1200), "{took:?}");
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|kind| **kind == 1)
                .count(),
            2
        );
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn a_late_ipv4_answer_replaces_the_ipv6_address_it_was_not_waited_for() {
    let (target, stop) = udp_server(|_, q| Some(answer(q, 1, false)));
    run(async {
        let (server, _) = bootstrap_server(Leg::Late(600), Leg::Address);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        let (peer, _) = resolve(&upstream, 3000).await;
        assert!(peer.is_some_and(|peer| peer.is_ipv6()), "{peer:?}");
        tokio::time::sleep(Duration::from_millis(700)).await;
        let (peer, took) = resolve(&upstream, 3000).await;
        assert_eq!(peer, Some(target));
        assert!(took < Duration::from_millis(100), "{took:?}");
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn an_address_found_after_the_callers_deadline_is_kept_for_the_next_query() {
    let (target, stop) = udp_server(|_, q| Some(answer(q, 1, false)));
    run(async {
        let (server, _) = bootstrap_server(Leg::Late(300), Leg::NoData);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::PreferIpv4);
        let cancel = TransportCancellation::new();
        let error = upstream
            .exchange(&query(1, "short.example"), deadline(100), &cancel)
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let started = Instant::now();
        upstream
            .exchange(&query(2, "again.example"), deadline(500), &cancel)
            .await
            .unwrap();
        assert_eq!(upstream.peer(), Some(target));
        assert!(started.elapsed() < Duration::from_millis(100));
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn single_family_bootstrap_asks_only_for_its_family() {
    let (target, stop) = udp_server(|_, q| Some(answer(q, 1, false)));
    run(async {
        let (server, seen) = bootstrap_server(Leg::Address, Leg::Address);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::Ipv4);
        assert_eq!(resolve(&upstream, 2000).await.0, Some(target));
        assert_eq!(*seen.lock().unwrap(), vec![1]);

        let (server, seen) = bootstrap_server(Leg::Address, Leg::NoData);
        let upstream = bootstrapped(target.port(), server, BootstrapFamily::Ipv6);
        let (peer, took) = resolve(&upstream, 2000).await;
        assert_eq!(
            peer, None,
            "an IPv6-only upstream with no AAAA has no address"
        );
        assert!(took < Duration::from_millis(300), "{took:?}");
        assert_eq!(*seen.lock().unwrap(), vec![28]);
    });
    stop.store(true, Ordering::SeqCst);
}

// ------------------------------------------------------------------ protocol edges

/// A UDP server that sends every datagram `respond` returns for a query.
fn udp_server_multi(
    respond: impl Fn(&[u8]) -> Vec<Vec<u8>> + Send + 'static,
) -> (SocketAddr, Arc<AtomicBool>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let address = socket.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !flag.load(Ordering::SeqCst) {
            if let Ok((n, peer)) = socket.recv_from(&mut buf) {
                for reply in respond(&buf[..n]) {
                    let _ = socket.send_to(&reply, peer);
                }
            }
        }
    });
    (address, stop)
}

#[test]
fn udp_ignores_a_datagram_with_another_id_until_its_own_arrives() {
    let (address, stop) = udp_server_multi(|q| {
        let mut other = answer(q, 9, false);
        other[1] ^= 1;
        vec![other, answer(q, 3, false)]
    });
    run(async {
        let upstream = Upstream::udp(address);
        let cancel = TransportCancellation::new();
        let response = upstream
            .exchange(&query(2, "id.example"), deadline(1000), &cancel)
            .await
            .unwrap();
        assert_eq!(last_octet(response.wire()), 3);
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn udp_datagram_with_its_id_that_is_not_a_response_is_malformed() {
    let (address, stop) = udp_server_multi(|q| vec![q.to_vec()]);
    run(async {
        let upstream = Upstream::udp(address);
        let cancel = TransportCancellation::new();
        let error = upstream
            .exchange(&query(3, "echo.example"), deadline(1000), &cancel)
            .await
            .unwrap_err();
        assert!(matches!(error, UpstreamError::MalformedResponse), "{error}");
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn udp_answer_larger_than_4_kib_is_not_truncated() {
    let (address, stop) = udp_server_multi(|q| {
        let mut reply = answer(q, 1, false);
        reply.resize(reply.len() + 9000, 0);
        vec![reply]
    });
    run(async {
        let upstream = Upstream::udp(address);
        let cancel = TransportCancellation::new();
        let response = upstream
            .exchange(&query(4, "large.example"), deadline(1000), &cancel)
            .await
            .unwrap();
        assert_eq!(
            response.wire().len(),
            query(4, "large.example").len() + 16 + 9000
        );
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn concurrent_udp_queries_each_get_their_own_answer() {
    // The answer's last octet is the number in the query name (qNN.example).
    let (address, stop) = udp_server_multi(|q| {
        let n = (q[14] - b'0') * 10 + (q[15] - b'0');
        vec![answer(q, n, false)]
    });
    run(async {
        let upstream = std::rc::Rc::new(Upstream::udp(address));
        let mut tasks = Vec::new();
        for n in 0..40u8 {
            let upstream = std::rc::Rc::clone(&upstream);
            tasks.push(tokio::task::spawn_local(async move {
                let cancel = TransportCancellation::new();
                let response = upstream
                    .exchange(
                        &query(7, &format!("q{n:02}.example")),
                        deadline(2000),
                        &cancel,
                    )
                    .await
                    .unwrap();
                assert_eq!(response.request_id(), 7);
                assert_eq!(last_octet(response.wire()), n);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn invalid_queries_fail_before_io_and_waits_report_that_the_query_was_sent() {
    let (address, stop) = udp_server_multi(|_| Vec::new());
    run(async {
        let upstream = Upstream::udp(address);
        let cancel = TransportCancellation::new();
        let short = upstream.exchange(&[0; 11], deadline(1000), &cancel).await;
        assert!(matches!(short, Err(UpstreamError::InvalidRequest(_))));
        let huge = upstream
            .exchange(&vec![0; 65_536], deadline(1000), &cancel)
            .await;
        assert!(matches!(huge, Err(UpstreamError::InvalidRequest(_))));

        let error = upstream
            .exchange(&query(1, "slow.example"), deadline(100), &cancel)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                UpstreamError::DeadlineExceeded(atomdns_upstream_core::SideEffectState::Sent)
            ),
            "{error:?}"
        );

        let cancel = TransportCancellation::new();
        let q = query(2, "slow.example");
        let (result, ()) = tokio::join!(upstream.exchange(&q, deadline(2000), &cancel), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        assert!(
            matches!(
                result,
                Err(UpstreamError::Cancelled(
                    atomdns_upstream_core::SideEffectState::Sent
                ))
            ),
            "{result:?}"
        );
    });
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn tcp_refused_connect_is_a_connect_error_and_a_fragmented_answer_is_reassembled() {
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_nodelay(true).unwrap();
        let q = read_frame(&mut stream).unwrap();
        let reply = answer(&q, 6, false);
        let mut out = u16::try_from(reply.len()).unwrap().to_be_bytes().to_vec();
        out.extend_from_slice(&reply);
        for byte in out {
            stream.write_all(&[byte]).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = read_frame(&mut stream);
    });
    run(async {
        let cancel = TransportCancellation::new();
        let refused = Upstream::new(config(Protocol::Tcp, closed)).unwrap();
        let error = refused
            .exchange(&query(1, "refused.example"), deadline(1000), &cancel)
            .await
            .unwrap_err();
        assert!(matches!(error, UpstreamError::Connect), "{error}");

        let upstream = Upstream::new(config(Protocol::Tcp, address)).unwrap();
        let response = upstream
            .exchange(&query(5, "slow.example"), deadline(2000), &cancel)
            .await
            .unwrap();
        assert_eq!(response.request_id(), 5);
        assert_eq!(last_octet(response.wire()), 6);
    });
}

/// A DNS-over-TLS server thread answering every query on every connection.
fn dot_server(server: Arc<rustls::ServerConfig>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let server = Arc::clone(&server);
            std::thread::spawn(move || {
                let connection = rustls::ServerConnection::new(server).unwrap();
                let mut tls = rustls::StreamOwned::new(connection, stream);
                while let Some(q) = read_frame(&mut tls) {
                    write_frame(&mut tls, &answer(&q, 8, false));
                }
            });
        }
    });
    address
}

#[test]
fn dot_verifies_the_certificate_against_the_service_name_unless_told_not_to() {
    let (roots, server) = tls_fixture(b"dot");
    let (other_roots, _) = tls_fixture(b"dot");
    let address = dot_server(server);
    run(async {
        let cancel = TransportCancellation::new();
        let exchange = |host: &str, roots: &rustls::RootCertStore, insecure: bool| {
            let mut settings = config(Protocol::Tls, address);
            settings.host = host.into();
            settings.roots = Some(Arc::new(roots.clone()));
            settings.insecure_skip_verify = insecure;
            Upstream::new(settings).unwrap()
        };
        for (host, roots, insecure, ok) in [
            ("dns.example", &roots, false, true),
            ("127.0.0.1", &roots, false, true),
            ("other.example", &roots, false, false),
            ("dns.example", &other_roots, false, false),
            ("dns.example", &other_roots, true, true),
        ] {
            let result = exchange(host, roots, insecure)
                .exchange(&query(1, "tls.example"), deadline(2000), &cancel)
                .await;
            match (ok, result) {
                (true, Ok(response)) => assert_eq!(last_octet(response.wire()), 8),
                (false, Err(UpstreamError::Connect)) => {}
                (ok, result) => {
                    panic!("{host} insecure={insecure}: expected ok={ok}, got {result:?}")
                }
            }
        }
    });
}

/// A `DoH` server over TLS speaking HTTP/1.1, one request per connection.
/// `respond` gets the request head and the decoded DNS query and returns the
/// raw HTTP response. Returns the address and the request heads it saw.
fn doh_server(
    server: Arc<rustls::ServerConfig>,
    respond: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
) -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    use base64::Engine as _;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    let respond = Arc::new(respond);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let (server, seen, respond) =
                (Arc::clone(&server), Arc::clone(&seen), Arc::clone(&respond));
            std::thread::spawn(move || {
                let connection = rustls::ServerConnection::new(server).unwrap();
                let mut tls = rustls::StreamOwned::new(connection, stream);
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if tls.read(&mut byte).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                let target = head.split_whitespace().nth(1).unwrap().to_owned();
                let encoded = target
                    .split("dns=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap();
                let dns = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(encoded)
                    .unwrap();
                seen.lock().unwrap().push(head);
                let _ = tls.write_all(&respond(&dns));
                let _ = tls.flush();
                tls.conn.send_close_notify();
                let _ = tls.flush();
            });
        }
    });
    (address, heads)
}

fn http(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn doh(address: SocketAddr, roots: &rustls::RootCertStore) -> Upstream {
    let mut settings = config(Protocol::Https, address);
    settings.host = "dns.example".into();
    settings.roots = Some(Arc::new(roots.clone()));
    Upstream::new(settings).unwrap()
}

#[test]
fn doh_sends_a_get_with_id_zero_to_the_service_authority_and_restores_the_id() {
    let (roots, server) = tls_fixture(b"http/1.1");
    let (address, heads) = doh_server(server, |dns| {
        assert_eq!(&dns[..2], &[0, 0], "DoH queries carry ID 0");
        http(
            "200 OK",
            "Content-Type: Application/DNS-Message; charset=binary\r\n",
            &answer(dns, 2, false),
        )
    });
    run(async {
        let cancel = TransportCancellation::new();
        let response = doh(address, &roots)
            .exchange(&query(0x4242, "doh.example"), deadline(3000), &cancel)
            .await
            .unwrap();
        assert_eq!(response.request_id(), 0x4242);
        assert_eq!(&response.wire()[..2], &[0x42, 0x42]);
        assert_eq!(last_octet(response.wire()), 2);
    });
    let heads = heads.lock().unwrap();
    let head = heads[0].to_ascii_lowercase();
    assert!(head.starts_with("get /dns-query?dns="), "{head}");
    assert!(
        head.contains(&format!("host: dns.example:{}\r\n", address.port())),
        "{head}"
    );
    assert!(head.contains("accept: application/dns-message"), "{head}");
    assert!(
        !head.contains("content-length"),
        "a GET has no body: {head}"
    );
}

#[test]
fn doh_rejects_non_200_redirects_wrong_media_types_codings_and_oversized_bodies() {
    let (roots, server) = tls_fixture(b"http/1.1");
    let case = Arc::new(AtomicUsize::new(0));
    let which = Arc::clone(&case);
    let (address, heads) = doh_server(server, move |dns| {
        let ok = answer(dns, 2, false);
        match which.load(Ordering::SeqCst) {
            0 => http(
                "503 Service Unavailable",
                "Content-Type: application/dns-message\r\n",
                &ok,
            ),
            1 => http(
                "301 Moved Permanently",
                "Location: https://dns.example/elsewhere\r\n",
                b"",
            ),
            2 => http("200 OK", "Content-Type: text/plain\r\n", &ok),
            3 => http("200 OK", "", &ok),
            4 => http(
                "200 OK",
                "Content-Type: application/dns-message\r\nContent-Encoding: gzip\r\n",
                &ok,
            ),
            _ => {
                let mut big = ok;
                big.resize(70_000, 0);
                http("200 OK", "Content-Type: application/dns-message\r\n", &big)
            }
        }
    });
    run(async {
        let cancel = TransportCancellation::new();
        for index in 0..6 {
            case.store(index, Ordering::SeqCst);
            let error = doh(address, &roots)
                .exchange(&query(1, "doh.example"), deadline(3000), &cancel)
                .await
                .unwrap_err();
            assert!(
                matches!(error, UpstreamError::MalformedResponse),
                "case {index}: {error:?}"
            );
        }
    });
    assert_eq!(
        heads.lock().unwrap().len(),
        6,
        "the redirect was not followed"
    );
}

#[test]
fn doq_reconnects_after_the_server_closes_the_connection() {
    let (roots, server) = tls_fixture(b"doq");
    run(async {
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(server).unwrap();
        let endpoint = quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(crypto)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let connections = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = std::rc::Rc::clone(&connections);
        tokio::task::spawn_local(async move {
            while let Some(incoming) = endpoint.accept().await {
                let connection = incoming.await.unwrap();
                seen.set(seen.get() + 1);
                tokio::task::spawn_local(async move {
                    // One answer per connection, then the server closes it.
                    if let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        let message = recv.read_to_end(65_537).await.unwrap();
                        let reply = answer(&message[2..], 5, false);
                        let mut out = u16::try_from(reply.len()).unwrap().to_be_bytes().to_vec();
                        out.extend_from_slice(&reply);
                        send.write_all(&out).await.unwrap();
                        send.finish().unwrap();
                        let _ = send.stopped().await;
                    }
                    connection.close(0u32.into(), b"done");
                });
            }
        });
        let mut settings = config(Protocol::Quic, address);
        settings.roots = Some(Arc::new(roots));
        let upstream = Upstream::new(settings).unwrap();
        let cancel = TransportCancellation::new();
        for id in 1..=3 {
            let response = upstream
                .exchange(&query(id, "again.example"), deadline(3000), &cancel)
                .await
                .unwrap();
            assert_eq!(response.request_id(), id);
            assert_eq!(last_octet(response.wire()), 5);
        }
        // Back to back: a query may go out on a connection the server is
        // closing; it is retried once on a new one.
        assert_eq!(connections.get(), 3);
        assert!(!upstream.is_down());
    });
}
