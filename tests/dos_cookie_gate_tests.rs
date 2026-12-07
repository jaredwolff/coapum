//! Integration tests for stateless DTLS 1.2 cookie gating and pending-handshake
//! isolation from established sessions.

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use coapum::{
    CoapRequest, MemoryCredentialStore, MessageClass, Packet, RequestType, ResponseType,
    ServerHandle, StatusCode, bind_and_spawn, client::DtlsClient, config::Config as ServerConfig,
    credential::resolver::MapResolver, observer::memory::MemObserver, router::RouterBuilder,
};
use dimpl::{Dtls, Output};
use tokio::net::UdpSocket;

const PSK: &[u8] = b"test_psk_key_1234567890abcdef";

#[derive(Clone, Debug)]
struct AppState;

impl AsRef<AppState> for AppState {
    fn as_ref(&self) -> &AppState {
        self
    }
}

async fn ping_handler() -> StatusCode {
    StatusCode::Content
}

fn build_store(ids: &[&str]) -> MemoryCredentialStore {
    let mut map = HashMap::new();
    for id in ids {
        map.insert((*id).to_string(), PSK.to_vec());
    }
    MemoryCredentialStore::from_clients(&map)
}

async fn connect_psk_client(
    server_addr: SocketAddr,
    identity: &str,
) -> Result<DtlsClient, Box<dyn std::error::Error>> {
    let mut keys = HashMap::new();
    keys.insert(identity.to_string(), PSK.to_vec());
    let resolver = Arc::new(MapResolver::new(keys));
    let cfg = dimpl::Config::builder()
        .with_psk_client(
            identity.as_bytes().to_vec(),
            resolver as Arc<dyn dimpl::PskResolver>,
        )
        .build()
        .expect("valid DTLS client config");
    DtlsClient::connect(&server_addr.to_string(), Arc::new(cfg)).await
}

fn build_raw_client_hello(identity: &str) -> (Dtls, Vec<u8>) {
    let mut keys = HashMap::new();
    keys.insert(identity.to_string(), PSK.to_vec());
    let resolver = Arc::new(MapResolver::new(keys));
    let cfg = Arc::new(
        dimpl::Config::builder()
            .with_psk_client(
                identity.as_bytes().to_vec(),
                resolver as Arc<dyn dimpl::PskResolver>,
            )
            .build()
            .unwrap(),
    );
    let now = std::time::Instant::now();
    let mut dtls = Dtls::new_12_psk(cfg, now);
    dtls.set_active(true);
    dtls.handle_timeout(now).unwrap();
    let mut buf = vec![0u8; 2048];
    let ch1 = match dtls.poll_output(&mut buf) {
        Output::Packet(p) => p.to_vec(),
        other => panic!("expected initial ClientHello, got {other:?}"),
    };
    (dtls, ch1)
}

async fn send_ping(client: &mut DtlsClient) -> MessageClass {
    let mut req: CoapRequest<SocketAddr> = CoapRequest::new();
    req.set_method(RequestType::Get);
    req.set_path("ping");
    client.send(&req.message.to_bytes().unwrap()).await.unwrap();
    let resp_bytes = client.recv(Duration::from_secs(3)).await.unwrap();
    let pkt = Packet::from_bytes(&resp_bytes).unwrap();
    pkt.header.code
}

#[tokio::test]
async fn unauthenticated_flood_allocates_zero_sessions_and_real_client_connects() {
    let cfg = ServerConfig {
        psk_identity_hint: Some(b"lion".to_vec()),
        timeout: 30,
        max_connections: 4,
        max_pending_handshakes: 4,
        max_pending_handshakes_per_ip: 4,
        handshake_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let router = RouterBuilder::new(AppState, MemObserver::new())
        .get("ping", ping_handler)
        .build();
    let handle: ServerHandle = bind_and_spawn(
        "127.0.0.1:0".to_string(),
        cfg,
        router,
        build_store(&["device_legit"]),
    )
    .await
    .expect("bind_and_spawn");
    let server_addr = handle.local_addr();

    let (_, raw_ch1) = build_raw_client_hello("spoofed");

    // Flood 2,000 unverified ClientHellos + garbage packets from distinct UDP ports
    // (500x larger than max_connections = 4).
    for i in 0..2_000usize {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        if i % 4 == 0 {
            sock.send_to(&[0xde, 0xad, 0xbe, 0xef, i as u8], server_addr)
                .await
                .unwrap();
        } else {
            sock.send_to(&raw_ch1, server_addr).await.unwrap();
        }
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        handle.active_session_count(),
        0,
        "unverified ClientHellos and garbage must allocate zero connection tasks"
    );

    // Legitimate DTLS-PSK client completes cookie exchange + handshake + CoAP GET immediately.
    let mut legit = connect_psk_client(server_addr, "device_legit")
        .await
        .expect("legit client should connect despite prior flood");
    assert_eq!(
        send_ping(&mut legit).await,
        MessageClass::Response(ResponseType::Content)
    );

    handle.shutdown_token().cancel();
    handle.close_all_graceful(Duration::ZERO).await;
    handle.drained().await;
}

#[tokio::test]
async fn pending_handshake_cap_and_timeout_preserve_established_and_reconnecting_devices() {
    let cfg = ServerConfig {
        psk_identity_hint: Some(b"lion".to_vec()),
        timeout: 30,
        max_connections: 2,
        max_pending_handshakes: 2,
        max_pending_handshakes_per_ip: 2,
        handshake_timeout: Duration::from_millis(350),
        min_reconnect_interval: Duration::ZERO,
        cid_length: Some(8),
        ..Default::default()
    };
    let router = RouterBuilder::new(AppState, MemObserver::new())
        .get("ping", ping_handler)
        .build();
    let handle = bind_and_spawn(
        "127.0.0.1:0".to_string(),
        cfg,
        router,
        build_store(&["dev_a", "dev_b", "dev_c"]),
    )
    .await
    .expect("bind_and_spawn");
    let server_addr = handle.local_addr();

    // Fill max_connections = 2 with two authenticated sessions.
    let mut dev_a = connect_psk_client(server_addr, "dev_a")
        .await
        .expect("dev_a connect");
    let mut dev_b = connect_psk_client(server_addr, "dev_b")
        .await
        .expect("dev_b connect");
    assert_eq!(
        send_ping(&mut dev_a).await,
        MessageClass::Response(ResponseType::Content)
    );
    assert_eq!(
        send_ping(&mut dev_b).await,
        MessageClass::Response(ResponseType::Content)
    );

    // A 3rd distinct identity must be rejected at Output::Connected because
    // max_connections = 2 is full.
    let dev_c_res = tokio::time::timeout(
        Duration::from_millis(700),
        connect_psk_client(server_addr, "dev_c"),
    )
    .await;
    if let Ok(Ok(mut dev_c)) = dev_c_res {
        // DtlsClient::connect returns once client sees Server Finished, or if server
        // drops at Output::Connected, subsequent CoAP request will fail / time out.
        let mut req: CoapRequest<SocketAddr> = CoapRequest::new();
        req.set_method(RequestType::Get);
        req.set_path("ping");
        let _ = dev_c.send(&req.message.to_bytes().unwrap()).await;
        assert!(
            dev_c.recv(Duration::from_millis(400)).await.is_err(),
            "3rd distinct identity must not be served past max_connections=2"
        );
    }

    // Wait briefly for rejected dev_c task cleanup.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Meanwhile, an ALREADY-connected identity (`dev_a`) re-handshaking from a new
    // port (e.g. after device reboot) MUST succeed even at 100% capacity!
    let mut dev_a_reconnected = connect_psk_client(server_addr, "dev_a")
        .await
        .expect("existing device re-handshaking at max_connections must succeed");
    assert_eq!(
        send_ping(&mut dev_a_reconnected).await,
        MessageClass::Response(ResponseType::Content)
    );
    drop(dev_a);

    // Open two half-open cookie-verified handshakes (CH1 -> HVR -> CH2, then stall).
    let mut stalled_socks = Vec::new();
    for _ in 0..2 {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut dtls, ch1) = build_raw_client_hello("dev_c");
        sock.send_to(&ch1, server_addr).await.unwrap();
        let mut hvr = [0u8; 256];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut hvr))
            .await
            .unwrap()
            .unwrap();
        dtls.handle_packet(&hvr[..n]).unwrap();
        let mut buf = vec![0u8; 2048];
        let ch2 = match dtls.poll_output(&mut buf) {
            Output::Packet(p) => p.to_vec(),
            other => panic!("expected CH2, got {other:?}"),
        };
        sock.send_to(&ch2, server_addr).await.unwrap();
        stalled_socks.push(sock);
    }

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        handle.active_session_count(),
        4,
        "2 established + 2 half-open handshakes"
    );

    // Established session continues serving traffic without interruption while
    // pending-handshake slots are completely full!
    assert_eq!(
        send_ping(&mut dev_b).await,
        MessageClass::Response(ResponseType::Content)
    );

    // After handshake_timeout (350ms), both stalled handshakes are evicted automatically.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(
        handle.active_session_count(),
        2,
        "stalled handshakes must be evicted at handshake_timeout, leaving the 2 established sessions"
    );
    drop(stalled_socks);

    handle.shutdown_token().cancel();
    handle.close_all_graceful(Duration::ZERO).await;
    handle.drained().await;
}

#[tokio::test]
async fn over_64_silent_stalled_handshakes_and_cid_churn_do_not_clobber_active_cid() {
    // Use cid_length = Some(1) (256-value CID space) so 100 half-open handshakes
    // are guaranteed to exercise CID collision avoidance while >64 silent timeouts
    // verify cleanup_rx drains without UDP ingress.
    let cfg = ServerConfig {
        psk_identity_hint: Some(b"lion".to_vec()),
        timeout: 30,
        max_connections: 8,
        max_pending_handshakes: 128,
        max_pending_handshakes_per_ip: 128,
        handshake_timeout: Duration::from_millis(200),
        cid_length: Some(1),
        ..Default::default()
    };
    let router = RouterBuilder::new(AppState, MemObserver::new())
        .get("ping", ping_handler)
        .build();
    let handle = bind_and_spawn(
        "127.0.0.1:0".to_string(),
        cfg,
        router,
        build_store(&["dev_cid"]),
    )
    .await
    .unwrap();
    let server_addr = handle.local_addr();

    // Connect a CID-capable client so its encrypted records route via cid_dispatch!
    let mut keys = HashMap::new();
    keys.insert("dev_cid".to_string(), PSK.to_vec());
    let resolver = Arc::new(MapResolver::new(keys));
    let client_cfg = dimpl::Config::builder()
        .with_psk_client(b"dev_cid".to_vec(), resolver as Arc<dyn dimpl::PskResolver>)
        .with_connection_id(vec![0x7A])
        .build()
        .unwrap();
    let mut dev_cid = DtlsClient::connect(&server_addr.to_string(), Arc::new(client_cfg))
        .await
        .unwrap();
    assert_eq!(
        send_ping(&mut dev_cid).await,
        MessageClass::Response(ResponseType::Content)
    );

    // Open 100 (> 64!) cookie-verified half-open handshakes and let them all time out silently.
    let mut stalled_socks = Vec::with_capacity(100);
    for _ in 0..100 {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut dtls, ch1) = build_raw_client_hello("unknown");
        sock.send_to(&ch1, server_addr).await.unwrap();
        let mut hvr = [0u8; 256];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut hvr))
            .await
            .unwrap()
            .unwrap();
        dtls.handle_packet(&hvr[..n]).unwrap();
        let mut buf = vec![0u8; 2048];
        let ch2 = match dtls.poll_output(&mut buf) {
            Output::Packet(p) => p.to_vec(),
            other => panic!("expected CH2, got {other:?}"),
        };
        sock.send_to(&ch2, server_addr).await.unwrap();
        stalled_socks.push(sock);
    }

    // Wait for all 100 stalled handshakes to time out with zero incoming UDP packets.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(handle.active_session_count(), 1);

    // Verify the 100th socket (past the old 64-slot cleanup_tx capacity) was cleaned
    // out of addr_dispatch and receives an immediate HVR on a fresh CH1!
    let last_sock = stalled_socks.pop().unwrap();
    let mut hvr = [0u8; 256];
    while last_sock.try_recv(&mut hvr).is_ok() {}
    let (_, fresh_ch1) = build_raw_client_hello("dev_cid");
    last_sock.send_to(&fresh_ch1, server_addr).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_millis(150), last_sock.recv_from(&mut hvr))
        .await
        .expect("timed-out task beyond 64 must not hang on cleanup_tx or blackhole same port")
        .unwrap();
    assert_eq!(n, 60);
    drop(stalled_socks);

    // Verify `dev_cid`'s 1-byte CID entry was NEVER overwritten or deleted by the 100 churned handshakes!
    assert_eq!(
        send_ping(&mut dev_cid).await,
        MessageClass::Response(ResponseType::Content)
    );

    handle.shutdown_token().cancel();
    handle.close_all_graceful(Duration::ZERO).await;
    handle.drained().await;
}

#[tokio::test]
async fn immediate_same_port_reconnect_after_close_graceful_gets_first_hvr() {
    let cfg = ServerConfig {
        psk_identity_hint: Some(b"lion".to_vec()),
        timeout: 30,
        min_reconnect_interval: Duration::ZERO,
        ..Default::default()
    };
    let router = RouterBuilder::new(AppState, MemObserver::new())
        .get("ping", ping_handler)
        .build();
    let handle = bind_and_spawn(
        "127.0.0.1:0".to_string(),
        cfg,
        router,
        build_store(&["dev_sameport"]),
    )
    .await
    .unwrap();
    let server_addr = handle.local_addr();

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Complete a full DTLS-PSK handshake manually over `sock` so we retain the exact local port.
    let (mut dtls1, ch1) = build_raw_client_hello("dev_sameport");
    sock.send_to(&ch1, server_addr).await.unwrap();
    let mut rx_buf = [0u8; 2048];
    let mut out_buf = [0u8; 2048];
    loop {
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut rx_buf))
            .await
            .unwrap()
            .unwrap();
        dtls1.handle_packet(&rx_buf[..n]).unwrap();
        let mut connected = false;
        loop {
            match dtls1.poll_output(&mut out_buf) {
                Output::Packet(p) => {
                    sock.send_to(p, server_addr).await.unwrap();
                }
                Output::Connected => connected = true,
                Output::Timeout(_) => break,
                _ => {}
            }
        }
        if connected {
            break;
        }
    }

    let sessions = handle.sessions().await;
    assert_eq!(sessions.len(), 1);
    sessions.into_iter().next().unwrap().close_graceful().await;

    // Drain any server close_notify packet already queued in `sock`'s kernel buffer.
    while sock.try_recv(&mut rx_buf).is_ok() {}

    // IMMEDIATELY (<1ms, well before DTLS 1s RTO) send a fresh CH1 from the SAME `sock`!
    let (_, ch1_reconnect) = build_raw_client_hello("dev_sameport");
    sock.send_to(&ch1_reconnect, server_addr).await.unwrap();

    let (n, _) = tokio::time::timeout(Duration::from_millis(150), sock.recv_from(&mut rx_buf))
        .await
        .expect("same-port CH1 immediately after close_graceful must receive HVR without RTO wait")
        .unwrap();
    assert_eq!(n, 60);

    handle.shutdown_token().cancel();
    handle.drained().await;
}
