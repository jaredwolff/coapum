use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use dimpl::{Dtls, Output, VerifiedClientHello};
use tokio::{
    net::UdpSocket,
    sync::{
        Mutex, Notify,
        mpsc::{self, Sender, channel},
        watch,
    },
};

use coap_lite::{BlockHandler, BlockHandlerConfig, Packet};

use super::handlers::{handle_notification, handle_request};
use super::helpers::{DtlsIo, drain_packets, extract_identity};
use super::router_handle::RouterHandle;
use super::{ConnectionInfo, DisconnectMode, ObserveState};
use crate::{
    config::Config,
    credential::{CredentialStore, resolver::CapturingResolver},
    observer::ObserverValue,
    reliability::{ReliabilityState, RetransmitAction, RetransmitParams},
    router::DeviceEvent,
};

/// Per-connection mutable state that evolves during the session lifetime.
pub(super) struct SessionState {
    pub connected: bool,
    pub identity: Option<String>,
    pub obs: ObserveState,
    pub obs_tx: Arc<Sender<ObserverValue>>,
    pub block_handler: BlockHandler<SocketAddr>,
    pub reliability: ReliabilityState,
}

/// RAII guard for a pending (pre-`Connected`) handshake slot.
///
/// Dropped as soon as `Output::Connected` succeeds or when `connection_task`
/// exits without completing the handshake, guaranteeing both the global atomic
/// counter and the accept loop's per-IP counter are released on every path.
pub(super) struct HandshakePermit {
    ip: IpAddr,
    pending_count: Arc<AtomicUsize>,
    release_tx: mpsc::UnboundedSender<IpAddr>,
}

impl HandshakePermit {
    pub(super) fn new(
        ip: IpAddr,
        pending_count: Arc<AtomicUsize>,
        release_tx: mpsc::UnboundedSender<IpAddr>,
    ) -> Self {
        Self {
            ip,
            pending_count,
            release_tx,
        }
    }
}

impl Drop for HandshakePermit {
    fn drop(&mut self) {
        self.pending_count.fetch_sub(1, Ordering::Relaxed);
        let _ = self.release_tx.send(self.ip);
    }
}

/// Validate connection and implement rate limiting for reconnections.
///
/// Returns `true` if the connection is allowed, `false` if rate-limited,
/// over capacity, or blocked.
pub(super) async fn manage_connection(
    identity: &str,
    socket_addr: SocketAddr,
    tx: Sender<DisconnectMode>,
    connections: &Mutex<HashMap<String, ConnectionInfo>>,
    max_connections: usize,
    min_reconnect_interval: Duration,
    max_reconnect_attempts: usize,
) -> bool {
    let mut guard = connections.lock().await;

    if max_connections == 0 || (!guard.contains_key(identity) && guard.len() >= max_connections) {
        tracing::warn!(
            identity = %identity,
            addr = %socket_addr,
            limit = max_connections,
            "connection.rejected.limit"
        );
        return false;
    }

    if let Some(old_conn) = guard.get(identity) {
        if old_conn.established_at.elapsed() < min_reconnect_interval {
            tracing::warn!(
                identity = %identity,
                addr = %socket_addr,
                interval_ms = old_conn.established_at.elapsed().as_millis() as u64,
                "connection.rejected.rate_limit"
            );
            return false;
        }

        if old_conn.reconnect_count as usize > max_reconnect_attempts {
            tracing::error!(
                identity = %identity,
                addr = %socket_addr,
                count = old_conn.reconnect_count,
                "connection.rejected.max_attempts"
            );
            return false;
        }

        // try_send keeps this non-blocking while the connections lock is
        // held (the old task's cleanup also takes this lock, so awaiting a
        // send into its full capacity-1 channel could deadlock). If the
        // channel is full, a disconnect is already pending.
        let _ = old_conn.sender.try_send(DisconnectMode::Hard);
    }

    let conn_info = ConnectionInfo {
        sender: tx,
        established_at: Instant::now(),
        source_addr: socket_addr,
        reconnect_count: guard
            .get(identity)
            .map(|c| c.reconnect_count + 1)
            .unwrap_or(0),
    };

    guard.insert(identity.to_string(), conn_info);
    tracing::info!(
        identity = %identity,
        addr = %socket_addr,
        "connection.established"
    );
    true
}

/// Process DTLS outputs after handle_packet(), handling Connected and ApplicationData events.
///
/// Returns `false` if the connection should be terminated.
pub(super) async fn process_outputs<H: RouterHandle>(
    io: &mut DtlsIo,
    session: &mut SessionState,
    resolver: &CapturingResolver<impl CredentialStore>,
    router: &mut H,
    connections: &Mutex<HashMap<String, ConnectionInfo>>,
    disconnect_tx: Sender<DisconnectMode>,
    config: &Config,
) -> bool {
    loop {
        match io.dtls.poll_output(&mut io.out_buf) {
            Output::Packet(p) => {
                if let Err(e) = io.socket.send_to(p, io.remote).await {
                    tracing::error!(addr = %io.remote, error = %e, "udp.send_failed");
                }
            }
            Output::Connected => {
                tracing::debug!(addr = %io.remote, "dtls.connected");

                let raw_identity = match resolver.take_last_identity() {
                    Some(id) => id,
                    None => {
                        tracing::error!(addr = %io.remote, "dtls.no_identity");
                        return false;
                    }
                };

                let validated = match extract_identity(raw_identity.as_bytes()) {
                    Some(id) => id,
                    None => return false,
                };

                if !manage_connection(
                    &validated,
                    io.remote,
                    disconnect_tx.clone(),
                    connections,
                    config.max_connections,
                    config.min_reconnect_interval,
                    config.max_reconnect_attempts,
                )
                .await
                {
                    return false;
                }

                tracing::info!(identity = %validated, addr = %io.remote, "connection.accepted");
                router.emit_device_event(DeviceEvent::Connected {
                    device_id: validated.clone(),
                    addr: io.remote,
                });
                session.identity = Some(validated);
                session.connected = true;
            }
            Output::ApplicationData(data) => {
                if session.identity.is_some() {
                    let packet = match Packet::from_bytes(data) {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::error!("Failed to parse packet: {}", e);
                            continue;
                        }
                    };
                    handle_request(packet, io, session, router, config).await;
                }
            }
            Output::ConnectionId(cid) => {
                tracing::debug!(
                    addr = %io.remote,
                    cid_len = cid.len(),
                    "dtls.connection_id_negotiated"
                );
            }
            Output::CloseNotify => {
                tracing::info!(
                    addr = %io.remote,
                    identity = ?session.identity,
                    "dtls.peer_close_notify"
                );
                return false;
            }
            Output::Timeout(_) => break,
            _ => {} // PeerCert, KeyingMaterial — not used for PSK
        }
    }
    true
}

/// Per-connection task. Each spawned task owns its own Dtls instance and
/// its own `CapturingResolver`, so identity capture is race-free.
#[allow(clippy::too_many_arguments)]
pub(super) async fn connection_task<H: RouterHandle, C: CredentialStore>(
    remote: SocketAddr,
    verified: VerifiedClientHello,
    mut handshake_permit: Option<HandshakePermit>,
    mut packet_rx: mpsc::Receiver<Vec<u8>>,
    socket: Arc<UdpSocket>,
    credential_store: C,
    psk_identity_hint: Option<Vec<u8>>,
    cid: Option<Vec<u8>>,
    mut addr_rx: watch::Receiver<SocketAddr>,
    mut router: H,
    config: Config,
    connections: Arc<Mutex<HashMap<String, ConnectionInfo>>>,
    conn_count: Arc<AtomicUsize>,
    cleanup_tx: mpsc::UnboundedSender<(SocketAddr, Option<Vec<u8>>)>,
    cleanup_notify: Arc<Notify>,
) {
    // Build per-connection resolver + dimpl config so identity capture is race-free
    let resolver = Arc::new(CapturingResolver::new(credential_store));
    let mut builder = dimpl::Config::builder()
        .handshake_timeout(config.handshake_timeout)
        .with_psk_server(
            psk_identity_hint.clone(),
            resolver.clone() as Arc<dyn dimpl::PskResolver>,
        );
    if let Some(ref cid) = cid {
        builder = builder.with_connection_id(cid.clone());
    }
    let dimpl_config = Arc::new(builder.build().expect("valid DTLS config"));

    let now = Instant::now();
    let mut io = DtlsIo {
        dtls: Dtls::new_12_psk_cookie_verified(dimpl_config, verified, now),
        out_buf: vec![0u8; 2048],
        socket,
        remote,
    };
    let _ = io.dtls.handle_timeout(now);

    let (obs_tx, mut obs_rx) = channel::<ObserverValue>(10);

    let mut session = SessionState {
        connected: false,
        identity: None,
        obs: ObserveState::new(),
        obs_tx: Arc::new(obs_tx),
        block_handler: BlockHandler::new(BlockHandlerConfig {
            max_total_message_size: config.max_message_size,
            cache_expiry_duration: config.block_cache_expiry,
        }),
        reliability: ReliabilityState::new(RetransmitParams::from_config(&config)),
    };

    let (disconnect_tx, mut disconnect_rx) = channel::<DisconnectMode>(1);
    let timeout_duration = Duration::from_secs(config.timeout);

    // One-shot wall-clock deadline for completing the DTLS handshake so a
    // peer sending trickle packets cannot hold a pending-handshake slot open.
    let handshake_deadline = tokio::time::sleep(config.handshake_timeout);
    tokio::pin!(handshake_deadline);

    // One-shot session lifetime timer (DTLS 1.2 key wear-out mitigation).
    // Created once before the loop so it is NOT reset on activity.
    let session_deadline = config.max_session_lifetime.map(tokio::time::sleep);
    tokio::pin!(session_deadline);

    loop {
        // Compute next DTLS retransmit deadline
        let dtls_timeout = tokio::time::sleep(timeout_duration);
        tokio::pin!(dtls_timeout);

        tokio::select! {
            biased;

            // Address migration via CID (RFC 9146).
            // Biased first so current_remote is up-to-date before any
            // send_to calls in the arms below.
            Ok(()) = addr_rx.changed() => {
                let new_addr = *addr_rx.borrow();
                tracing::info!(
                    old_addr = %io.remote,
                    new_addr = %new_addr,
                    identity = ?session.identity,
                    "connection.address_migrated"
                );
                io.remote = new_addr;
            }

            // Disconnect signal. Ahead of incoming packets: a peer that keeps
            // the packet queue full must not be able to hold its session open.
            mode = disconnect_rx.recv() => {
                let mode = mode.unwrap_or(DisconnectMode::Hard);
                tracing::info!(
                    addr = %io.remote,
                    identity = ?session.identity,
                    ?mode,
                    "connection.terminating"
                );
                if matches!(mode, DisconnectMode::Graceful) {
                    if let Err(e) = io.dtls.close() {
                        tracing::debug!(
                            addr = %io.remote,
                            error = %e,
                            "dtls.close_notify.queue_failed"
                        );
                    } else {
                        // Drain Alert record to the wire (best-effort).
                        drain_packets(&mut io).await;
                    }
                }
                break;
            }

            // Incoming DTLS packet from dispatch
            packet = packet_rx.recv() => {
                let Some(raw) = packet else {
                    // Channel closed — dispatch removed us
                    tracing::debug!(addr = %io.remote, "connection.channel_closed");
                    break;
                };

                if let Err(e) = io.dtls.handle_packet(&raw) {
                    tracing::error!(addr = %io.remote, error = %e, "dtls.packet_error");
                    break;
                }

                if !process_outputs(
                    &mut io, &mut session,
                    &resolver, &mut router,
                    &connections, disconnect_tx.clone(), &config,
                ).await {
                    break;
                }
                if session.connected {
                    // Handshake finished: release the pending-handshake slot
                    // immediately so established sessions only count toward
                    // `max_connections`.
                    handshake_permit.take();
                }
            }

            // Observer notification
            Some(value) = obs_rx.recv(), if session.connected => {
                handle_notification(
                    value, &mut router, &mut io, &mut session,
                ).await;
            }

            // Hard wall-clock timeout for pending handshakes
            () = &mut handshake_deadline, if !session.connected => {
                tracing::info!(addr = %io.remote, "connection.handshake_timeout");
                break;
            }

            // Idle timeout for established sessions
            () = &mut dtls_timeout, if session.connected => {
                tracing::info!(addr = %io.remote, "connection.timeout");
                break;
            }

            // Session lifetime limit (DTLS 1.2 key wear-out mitigation)
            Some(()) = async {
                match session_deadline.as_mut().as_pin_mut() {
                    Some(f) => { f.await; Some(()) }
                    None => std::future::pending().await,
                }
            } => {
                tracing::info!(
                    addr = %io.remote,
                    identity = ?session.identity,
                    "connection.session_lifetime_exceeded"
                );
                break;
            }

            // RFC 7252 §4.2: CON retransmission timer
            () = async {
                match session.reliability.next_retransmit_deadline() {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                for action in session.reliability.process_retransmits() {
                    match action {
                        RetransmitAction::Resend { msg_id, ref bytes } => {
                            tracing::debug!(msg_id, "reliability.retransmit");
                            if let Err(e) = io.dtls.send_application_data(bytes) {
                                tracing::error!(error = %e, "reliability.retransmit.send_failed");
                                continue;
                            }
                            drain_packets(&mut io).await;
                        }
                        RetransmitAction::GiveUp { msg_id } => {
                            tracing::warn!(msg_id, "reliability.give_up");
                            if let Some(path) = session.obs.notification_msg_ids.remove(&msg_id)
                                && let Some(ref id) = session.identity
                            {
                                session.obs.observer_tokens.remove(&path);
                                let _ = router.unregister_observer(id, &path).await;
                                tracing::info!(identity = %id, path = %path, "reliability.observer_deregistered");
                            }
                        }
                    }
                }
            }
        }

        // Drive DTLS retransmit timers after every event
        if let Err(e) = io.dtls.handle_timeout(Instant::now()) {
            tracing::error!(addr = %io.remote, error = %e, "dtls.timeout_error");
            break;
        }
        drain_packets(&mut io).await;
    }

    // Cleanup: `io.remote` is always the latest address (updated by
    // addr_rx on migration). The main loop's migration path already removed
    // the old addr_dispatch entry and inserted the new one, so sending
    // `io.remote` here correctly removes the active entry.
    conn_count.fetch_sub(1, Ordering::Relaxed);
    if let Some(ref id) = session.identity {
        router.emit_device_event(DeviceEvent::Disconnected {
            device_id: id.clone(),
            addr: io.remote,
        });
        // Only remove the connections entry if it still belongs to this
        // task. On reconnect, manage_connection has already replaced the
        // entry with the new connection's info; removing it here would make
        // the live session invisible to ServerHandle::sessions and
        // disconnect_client.
        {
            let mut guard = connections.lock().await;
            if guard
                .get(id)
                .is_some_and(|info| info.sender.same_channel(&disconnect_tx))
            {
                guard.remove(id);
            }
        }
        let _ = router.unregister_device_if_owned(id, &session.obs_tx).await;
        tracing::info!(identity = %id, addr = %io.remote, "connection.terminated");
    }
    // Close `packet_rx` and enqueue dispatch cleanup BEFORE dropping
    // `disconnect_rx` so `tx.is_closed()` is already true if a peer immediately
    // reconnects on the same `SocketAddr` right after `close_graceful` resolves.
    drop(packet_rx);
    let _ = cleanup_tx.send((io.remote, cid));
    drop(disconnect_rx);
    // Wake any ServerHandle::drained waiters.
    cleanup_notify.notify_waiters();
}
