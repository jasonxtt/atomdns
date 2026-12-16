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
        // A sweep (every 200 ms) has counted the fourth expiry by now, and
        // the first back-off (500 ms) is still running.
        assert!(upstream.is_down());
        assert!(!upstream.available());
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(upstream.available(), "due for a probe after the back-off");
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
    leaf_params.subject_alt_names = vec![SanType::IpAddress([127, 0, 0, 1].into())];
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
