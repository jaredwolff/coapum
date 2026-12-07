mod client_mgmt;
mod connection;
mod handle;
mod handlers;
mod helpers;
pub(crate) mod router_handle;

pub use client_mgmt::create_client_manager;
pub use handle::{ServerHandle, SessionHandle, SessionId};
#[allow(unused_imports)]
pub(crate) use helpers::extract_identity;
use helpers::{extract_cid, generate_cid};
pub use router_handle::RouterHandle;

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use dimpl::{
    CookieStatus, DTLS12_HELLO_VERIFY_REQUEST_LEN, Dtls12CipherSuite, verify_dtls12_cookie,
};

use tokio::{
    net::UdpSocket,
    sync::{
        Mutex, Notify,
        mpsc::{self, Sender},
        watch,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    Error,
    config::Config,
    credential::{CredentialStore, memory::MemoryCredentialStore},
    router::ClientManager,
};

/// How a connection should be torn down.
///
/// `Hard` drops the session immediately. `Graceful` queues a DTLS
/// `close_notify` Alert before the task exits so the peer learns the
/// session is intentionally ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisconnectMode {
    /// Stop the connection task without notifying the peer.
    Hard,
    /// Send a DTLS `close_notify` Alert before exiting.
    Graceful,
}

/// Connection information for security tracking and rate limiting
#[derive(Debug, Clone)]
struct ConnectionInfo {
    sender: Sender<DisconnectMode>,
    established_at: Instant,
    #[allow(dead_code)] // Reserved for future security features
    source_addr: SocketAddr,
    reconnect_count: u32,
}

/// Per-connection RFC 7641 observe state.
pub(super) struct ObserveState {
    pub(super) sequence: u32,
    pub(super) next_msg_id: u16,
    /// Maps message IDs to observer paths for RST-based deregistration.
    pub(super) notification_msg_ids: HashMap<u16, String>,
    /// RFC 7252 §5.3.1: Maps observer paths to the token from the original
    /// OBSERVE GET so notifications echo the correct token.
    pub(super) observer_tokens: HashMap<String, Vec<u8>>,
}

impl ObserveState {
    pub(super) fn new() -> Self {
        Self {
            sequence: 0,
            next_msg_id: 1,
            notification_msg_ids: HashMap::new(),
            observer_tokens: HashMap::new(),
        }
    }
}

/// State threaded into the accept loop. Bundled to keep the spawn
/// signature small; not part of the public API.
struct AcceptLoopState<H, C>
where
    H: RouterHandle,
    C: CredentialStore,
{
    socket: Arc<UdpSocket>,
    config: Config,
    router: H,
    credential_store: C,
    psk_identity_hint: Option<Vec<u8>>,
    disconnect_rx: Option<mpsc::Receiver<String>>,
    connections: Arc<Mutex<HashMap<String, ConnectionInfo>>>,
    active_connections: Arc<AtomicUsize>,
    cancel_token: CancellationToken,
    accept_done: CancellationToken,
    cleanup_notify: Arc<Notify>,
}

/// Start basic CoAP server with quinn-style dispatch + per-connection tasks.
///
/// Back-compat wrapper around [`bind_and_spawn_internal`]: binds, spawns the
/// accept loop, and awaits it inline. New code should prefer
/// [`bind_and_spawn`] so it can drive shutdown explicitly.
///
/// Each connection gets its own `CapturingResolver` wrapping the shared
/// `credential_store`, so PSK identity capture is race-free under concurrency.
pub async fn serve_basic<H, C>(
    addr: String,
    config: Config,
    router: H,
    credential_store: C,
    psk_identity_hint: Option<Vec<u8>>,
    disconnect_rx: Option<mpsc::Receiver<String>>,
) -> Result<(), Error>
where
    H: RouterHandle,
    C: CredentialStore,
{
    let handle = bind_and_spawn_internal(
        addr,
        config,
        router,
        credential_store,
        psk_identity_hint,
        disconnect_rx,
    )
    .await?;
    handle.join().await
}

/// Bind the UDP socket and spawn the accept loop, returning a
/// [`ServerHandle`] for shutdown coordination.
///
/// The handle's cancellation token only stops new handshakes from being
/// accepted; existing sessions continue serving traffic. To drain them, use
/// [`SessionHandle::close_graceful`] or [`ServerHandle::close_all_graceful`].
///
/// If `config.shutdown` is set, the watch channel is relayed into the
/// handle's [`CancellationToken`](tokio_util::sync::CancellationToken) for
/// back-compat with callers that haven't migrated yet.
pub async fn bind_and_spawn<H, C>(
    addr: String,
    config: Config,
    router: H,
    credential_store: C,
) -> Result<ServerHandle, Error>
where
    H: RouterHandle,
    C: CredentialStore,
{
    let hint = config.psk_identity_hint.clone();
    bind_and_spawn_internal(addr, config, router, credential_store, hint, None).await
}

/// Internal entry point that all the public `serve_*` shims funnel through.
///
/// Distinct from the public [`bind_and_spawn`] only in that it threads the
/// optional `disconnect_rx` (used by the client-management variants).
async fn bind_and_spawn_internal<H, C>(
    addr: String,
    config: Config,
    router: H,
    credential_store: C,
    psk_identity_hint: Option<Vec<u8>>,
    disconnect_rx: Option<mpsc::Receiver<String>>,
) -> Result<ServerHandle, Error>
where
    H: RouterHandle,
    C: CredentialStore,
{
    let socket = Arc::new(UdpSocket::bind(&addr).await?);
    let bound_addr = socket.local_addr().map_err(Error::Bind)?;
    tracing::info!(addr = %bound_addr, "server.started");

    let connections: Arc<Mutex<HashMap<String, ConnectionInfo>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_connections = Arc::new(AtomicUsize::new(0));
    let cancel_token = CancellationToken::new();
    let accept_done = CancellationToken::new();
    let cleanup_notify = Arc::new(Notify::new());

    // Back-compat: relay legacy watch-based shutdown into the new token.
    // Both `Ok(())` (sender called .send) and `Err(_)` (all senders dropped)
    // are treated as a shutdown signal, matching the legacy semantics.
    if let Some(mut watch_rx) = config.shutdown.clone() {
        let token = cancel_token.clone();
        tokio::spawn(async move {
            let _ = watch_rx.changed().await;
            token.cancel();
        });
    }

    let state = AcceptLoopState {
        socket: socket.clone(),
        config,
        router,
        credential_store,
        psk_identity_hint,
        disconnect_rx,
        connections: connections.clone(),
        active_connections: active_connections.clone(),
        cancel_token: cancel_token.clone(),
        accept_done: accept_done.clone(),
        cleanup_notify: cleanup_notify.clone(),
    };

    let join = tokio::spawn(run_accept_loop(state));

    Ok(ServerHandle {
        shutdown: cancel_token,
        accept_done,
        cleanup_notify,
        connections,
        active_count: active_connections,
        bound_addr,
        join: std::sync::Mutex::new(Some(join)),
    })
}

/// Rotation interval for the listener's `[current, previous]` DTLS cookie secrets.
///
/// Cookies signed with `previous` remain valid for one additional interval so
/// handshakes in flight across a rotation boundary succeed seamlessly, while any
/// cookie older than `2 * COOKIE_SECRET_ROTATION` is strictly expired.
const COOKIE_SECRET_ROTATION: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct CookieGatePskResolver;

impl dimpl::PskResolver for CookieGatePskResolver {
    fn resolve(&self, _identity: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

fn encode_peer_addr(addr: SocketAddr, buf: &mut [u8; 19]) -> &[u8] {
    match addr {
        SocketAddr::V4(v4) => {
            buf[0] = 4;
            buf[1..5].copy_from_slice(&v4.ip().octets());
            buf[5..7].copy_from_slice(&v4.port().to_be_bytes());
            &buf[..7]
        }
        SocketAddr::V6(v6) => {
            buf[0] = 6;
            buf[1..17].copy_from_slice(&v6.ip().octets());
            buf[17..19].copy_from_slice(&v6.port().to_be_bytes());
            &buf[..19]
        }
    }
}

fn drain_released_handshakes(
    rx: &mut mpsc::UnboundedReceiver<IpAddr>,
    pending_by_ip: &mut HashMap<IpAddr, usize>,
) {
    while let Ok(ip) = rx.try_recv() {
        if let Some(count) = pending_by_ip.get_mut(&ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pending_by_ip.remove(&ip);
            }
        }
    }
}

fn cleanup_dispatch_entry(
    addr: SocketAddr,
    maybe_cid: Option<Vec<u8>>,
    addr_dispatch: &mut HashMap<SocketAddr, mpsc::Sender<Vec<u8>>>,
    cid_dispatch: &mut HashMap<Vec<u8>, mpsc::Sender<Vec<u8>>>,
    cid_to_addr: &mut HashMap<Vec<u8>, SocketAddr>,
    cid_addr_tx: &mut HashMap<Vec<u8>, watch::Sender<SocketAddr>>,
) {
    if addr_dispatch.get(&addr).is_some_and(|tx| tx.is_closed()) {
        addr_dispatch.remove(&addr);
    }
    if let Some(cid) = maybe_cid
        && cid_dispatch.get(&cid).is_some_and(|tx| tx.is_closed())
    {
        cid_dispatch.remove(&cid);
        cid_to_addr.remove(&cid);
        cid_addr_tx.remove(&cid);
    }
}

async fn run_accept_loop<H, C>(mut state: AcceptLoopState<H, C>) -> Result<(), Error>
where
    H: RouterHandle,
    C: CredentialStore,
{
    let max_connections = state.config.max_connections;
    let cid_length = state.config.cid_length;
    let buffer_size = state.config.buffer_size();
    let cancel_token = state.cancel_token.clone();
    let accept_done = state.accept_done.clone();

    // Loop body runs to completion or until cancellation; either way we
    // signal accept_done so ServerHandle::drained can proceed.
    let result = run_accept_loop_inner(
        &mut state,
        max_connections,
        cid_length,
        buffer_size,
        cancel_token,
    )
    .await;
    accept_done.cancel();
    result
}

async fn run_accept_loop_inner<H, C>(
    state: &mut AcceptLoopState<H, C>,
    max_connections: usize,
    cid_length: Option<usize>,
    buffer_size: usize,
    cancel_token: CancellationToken,
) -> Result<(), Error>
where
    H: RouterHandle,
    C: CredentialStore,
{
    // Dispatch table: SocketAddr → per-connection packet sender
    let mut addr_dispatch: HashMap<SocketAddr, mpsc::Sender<Vec<u8>>> = HashMap::new();

    // CID dispatch tables (RFC 9146): route packets by Connection ID when
    // the client's address changes. Only populated when cid_length is set.
    let mut cid_dispatch: HashMap<Vec<u8>, mpsc::Sender<Vec<u8>>> = HashMap::new();
    let mut cid_to_addr: HashMap<Vec<u8>, SocketAddr> = HashMap::new();
    let mut cid_addr_tx: HashMap<Vec<u8>, watch::Sender<SocketAddr>> = HashMap::new();

    // Cleanup channel: connection tasks notify dispatch when they exit.
    // Unbounded (bounded 1:1 by spawned tasks) so tasks never block on exit
    // even when >64 sessions time out while UDP ingress is quiet.
    let (cleanup_tx, mut cleanup_rx) = mpsc::unbounded_channel::<(SocketAddr, Option<Vec<u8>>)>();

    // Pending-handshake budget (tracked separately from established sessions)
    let pending_handshakes = Arc::new(AtomicUsize::new(0));
    let mut pending_by_ip: HashMap<IpAddr, usize> = HashMap::new();
    let (handshake_release_tx, mut handshake_release_rx) = mpsc::unbounded_channel::<IpAddr>();
    let max_pending_handshakes = state.config.max_pending_handshakes;
    let max_pending_per_ip = state.config.max_pending_handshakes_per_ip;

    // Stateless DTLS 1.2 cookie gate configuration & rotating HMAC secrets
    let cookie_dimpl_cfg = Arc::new(
        dimpl::Config::builder()
            .with_psk_server(None, Arc::new(CookieGatePskResolver))
            .dtls12_cipher_suites(&[Dtls12CipherSuite::PSK_AES128_CCM_8])
            .build()
            .expect("valid DTLS cookie gate config"),
    );
    let mut cookie_secrets: [[u8; 32]; 2] = [rand::random(), rand::random()];
    let mut last_secret_rotation = Instant::now();
    let mut cookie_out_buf = [0u8; DTLS12_HELLO_VERIFY_REQUEST_LEN];
    let mut peer_ctx_buf = [0u8; 19];

    let mut recv_buf = vec![0u8; buffer_size];
    let cleanup_notify = state.cleanup_notify.clone();
    let mut cancelled = false;

    loop {
        drain_released_handshakes(&mut handshake_release_rx, &mut pending_by_ip);

        // Drain completed connections
        while let Ok((addr, maybe_cid)) = cleanup_rx.try_recv() {
            cleanup_dispatch_entry(
                addr,
                maybe_cid,
                &mut addr_dispatch,
                &mut cid_dispatch,
                &mut cid_to_addr,
                &mut cid_addr_tx,
            );
        }

        // Drain disconnect commands. try_send keeps this non-blocking while
        // the connections lock is held: if the capacity-1 channel is full, a
        // disconnect is already pending for that session.
        if let Some(ref mut rx) = state.disconnect_rx {
            while let Ok(identity) = rx.try_recv() {
                let cons = state.connections.lock().await;
                if let Some(info) = cons.get(&identity) {
                    let _ = info.sender.try_send(DisconnectMode::Hard);
                    tracing::info!(identity = %identity, "client.disconnected");
                }
            }
        }

        // Once cancelled, exit only after every connection task has cleaned
        // up. This keeps the dispatch loop alive so existing sessions
        // continue to receive UDP packets after the accept-stop signal.
        if cancelled && state.active_connections.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }

        // Register interest in cleanup notifications BEFORE the select so we
        // don't miss a wakeup that fires between the check above and the await.
        let cleanup_notified = cleanup_notify.notified();
        tokio::pin!(cleanup_notified);

        tokio::select! {
            // Cancellation: stop accepting new handshakes (but keep
            // dispatching packets to in-flight sessions).
            _ = cancel_token.cancelled(), if !cancelled => {
                tracing::info!("server.cancel_received");
                cancelled = true;
                continue;
            }

            // Wake on connection cleanup so we can re-check the exit
            // condition once we're in drain mode.
            _ = &mut cleanup_notified, if cancelled => {
                continue;
            }

            // Reclaim dispatch-map entries immediately when tasks exit while
            // UDP ingress is idle.
            Some((addr, maybe_cid)) = cleanup_rx.recv() => {
                cleanup_dispatch_entry(
                    addr,
                    maybe_cid,
                    &mut addr_dispatch,
                    &mut cid_dispatch,
                    &mut cid_to_addr,
                    &mut cid_addr_tx,
                );
                continue;
            }

            // Incoming UDP packet
            result = state.socket.recv_from(&mut recv_buf) => {
                let (n, remote) = match result {
                    Ok(v) => v,
                    // On Linux a UDP socket surfaces ICMP errors (e.g. port
                    // unreachable after sending to a dead peer) as recv
                    // errors. These concern one peer, not the socket — a
                    // fatal exit here would let any vanished client take
                    // down the whole accept loop.
                    Err(e) if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::HostUnreachable
                            | std::io::ErrorKind::NetworkUnreachable
                    ) => {
                        tracing::debug!(error = %e, "udp.recv_transient_error");
                        continue;
                    }
                    Err(e) => return Err(Error::Recv(e)),
                };
                let raw = &recv_buf[..n];

                // CID dispatch: route by Connection ID when available (RFC 9146)
                if let Some(cid_len) = cid_length
                    && let Some(cid) = extract_cid(raw, cid_len)
                {
                    if let Some(tx) = cid_dispatch.get(cid) {
                        match tx.try_send(raw.to_vec()) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::trace!(addr = %remote, "dispatch.cid.backpressure");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                let dead_cid = cid.to_vec();
                                if let Some(old_addr) = cid_to_addr.remove(&dead_cid)
                                    && addr_dispatch.get(&old_addr).is_some_and(|t| t.is_closed())
                                {
                                    addr_dispatch.remove(&old_addr);
                                }
                                cid_dispatch.remove(&dead_cid);
                                cid_addr_tx.remove(&dead_cid);
                                continue;
                            }
                        }

                        // Address migration: update mappings if source changed
                        if cid_to_addr.get(cid) != Some(&remote) {
                            if let Some(old_addr) = cid_to_addr.insert(cid.to_vec(), remote) {
                                addr_dispatch.remove(&old_addr);
                            }
                            addr_dispatch.insert(remote, tx.clone());
                            if let Some(addr_tx) = cid_addr_tx.get(cid) {
                                let _ = addr_tx.send(remote);
                            }
                        }

                        continue;
                    }
                    // Unknown CID — drop (stale or spoofed)
                    tracing::trace!(addr = %remote, "cid.unknown_dropped");
                    continue;
                }

                // Address dispatch: standard path for non-CID packets and handshakes
                let dispatched_existing = if let Some(tx) = addr_dispatch.get(&remote) {
                    match tx.try_send(raw.to_vec()) {
                        Ok(()) => true,
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            tracing::trace!(addr = %remote, "dispatch.addr.backpressure");
                            true
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            // Task already exited before cleanup_rx was polled;
                            // purge stale entry and fall through to cookie gate.
                            addr_dispatch.remove(&remote);
                            false
                        }
                    }
                } else {
                    false
                };

                if dispatched_existing {
                    continue;
                } else if cancelled {
                    // Drain mode: refuse new handshakes but keep serving
                    // already-established sessions.
                    tracing::trace!(addr = %remote, "connection.rejected.cancelled");
                } else {
                    // Unknown peer address: require a valid stateless DTLS 1.2
                    // cookie before allocating any task, channel, or CID.
                    let elapsed = last_secret_rotation.elapsed();
                    if elapsed >= 2 * COOKIE_SECRET_ROTATION {
                        cookie_secrets = [rand::random(), rand::random()];
                        last_secret_rotation = Instant::now();
                    } else if elapsed >= COOKIE_SECRET_ROTATION {
                        cookie_secrets[1] = cookie_secrets[0];
                        cookie_secrets[0] = rand::random();
                        last_secret_rotation = Instant::now();
                    }

                    let peer_ctx = encode_peer_addr(remote, &mut peer_ctx_buf);
                    let verified = match verify_dtls12_cookie(
                        raw,
                        peer_ctx,
                        &cookie_secrets,
                        &cookie_dimpl_cfg,
                        &mut cookie_out_buf,
                    ) {
                        CookieStatus::Discard => {
                            tracing::trace!(addr = %remote, "dtls.cookie.discarded");
                            continue;
                        }
                        CookieStatus::SendHelloVerifyRequest(len) => {
                            if let Err(e) = state.socket.try_send_to(&cookie_out_buf[..len], remote)
                            {
                                tracing::trace!(
                                    addr = %remote,
                                    error = %e,
                                    "dtls.cookie.hvr_send_skipped"
                                );
                            }
                            continue;
                        }
                        CookieStatus::Verified(verified) => verified,
                    };

                    if max_connections == 0 {
                        tracing::warn!(
                            addr = %remote,
                            limit = max_connections,
                            "connection.rejected.limit"
                        );
                        continue;
                    }

                    drain_released_handshakes(&mut handshake_release_rx, &mut pending_by_ip);

                    if pending_handshakes.load(Ordering::Relaxed) >= max_pending_handshakes {
                        tracing::warn!(
                            addr = %remote,
                            limit = max_pending_handshakes,
                            "handshake.rejected.limit"
                        );
                        continue;
                    }

                    let canonical_ip = remote.ip().to_canonical();
                    let ip_pending = pending_by_ip.get(&canonical_ip).copied().unwrap_or(0);
                    if ip_pending >= max_pending_per_ip {
                        tracing::warn!(
                            addr = %remote,
                            ip = %canonical_ip,
                            limit = max_pending_per_ip,
                            "handshake.rejected.per_ip_limit"
                        );
                        continue;
                    }

                    // Generate a unique CID before allocating state so an
                    // unauthenticated cookie-verified handshake can never
                    // overwrite an active session's CID entry.
                    let cid = match cid_length {
                        Some(len) => {
                            let mut chosen = None;
                            for _ in 0..16 {
                                let candidate = generate_cid(len);
                                if !cid_dispatch.contains_key(&candidate) {
                                    chosen = Some(candidate);
                                    break;
                                }
                            }
                            let Some(cid) = chosen else {
                                tracing::warn!(addr = %remote, "handshake.rejected.cid_exhausted");
                                continue;
                            };
                            Some(cid)
                        }
                        None => None,
                    };

                    tracing::debug!(addr = %remote, "connection.incoming");

                    pending_handshakes.fetch_add(1, Ordering::Relaxed);
                    *pending_by_ip.entry(canonical_ip).or_insert(0) += 1;
                    let permit = connection::HandshakePermit::new(
                        canonical_ip,
                        pending_handshakes.clone(),
                        handshake_release_tx.clone(),
                    );

                    let (tx, rx) = mpsc::channel(256);
                    let _ = tx.try_send(raw.to_vec());
                    addr_dispatch.insert(remote, tx.clone());

                    let (addr_tx, addr_rx) = watch::channel(remote);
                    if let Some(ref cid) = cid {
                        cid_dispatch.insert(cid.clone(), tx);
                        cid_to_addr.insert(cid.clone(), remote);
                        cid_addr_tx.insert(cid.clone(), addr_tx);
                    }

                    state.active_connections.fetch_add(1, Ordering::Relaxed);

                    let socket = state.socket.clone();
                    let store = state.credential_store.clone();
                    let hint = state.psk_identity_hint.clone();
                    let router = state.router.clone();
                    let config = state.config.clone();
                    let connections = state.connections.clone();
                    let conn_count = state.active_connections.clone();
                    let cleanup_tx = cleanup_tx.clone();
                    let cleanup_notify = state.cleanup_notify.clone();

                    tokio::spawn(async move {
                        connection::connection_task(
                            remote, verified, Some(permit), rx, socket, store,
                            hint, cid, addr_rx,
                            router, config, connections,
                            conn_count, cleanup_tx, cleanup_notify,
                        ).await;
                    });
                }
            }
        }
    }
}

/// Start a basic CoAP server without client management.
///
/// Requires `config.dimpl_cfg` to be set with a valid dimpl configuration
/// including a PSK resolver.
///
/// # Example
///
/// ```rust,no_run
/// # use coapum::{RouterBuilder, observer::memory::MemObserver, config::Config};
/// # use coapum::serve::serve;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// # #[derive(Clone, Debug)]
/// # struct AppState {}
/// # let state = AppState {};
/// # let observer = MemObserver::new();
/// # let router = RouterBuilder::new(state, observer).build();
///
/// let config = Config::default();
/// serve("0.0.0.0:5683".to_string(), config, router).await?;
/// # Ok(())
/// # }
/// ```
pub async fn serve<H>(addr: String, config: Config, router: H) -> Result<(), Error>
where
    H: RouterHandle,
{
    if config.dimpl_cfg.is_none() {
        return Err(Error::MissingDtlsConfig);
    }

    // Create a no-op store for the basic serve case (identity captured by user's resolver)
    let store = MemoryCredentialStore::new();
    let hint = config.psk_identity_hint.clone();

    serve_basic(addr, config, router, store, hint, None).await
}

/// Start a CoAP server with a custom credential store for PSK authentication.
///
/// This is the primary API for plugging in custom credential backends (e.g.,
/// PostgreSQL, Redis). The credential store handles PSK lookup during DTLS
/// handshakes and can be managed directly by the caller.
///
/// # Example
///
/// ```rust,no_run
/// # use coapum::{RouterBuilder, observer::memory::MemObserver, config::Config};
/// # use coapum::credential::memory::MemoryCredentialStore;
/// # use coapum::serve::serve_with_credential_store;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// # #[derive(Clone, Debug)]
/// # struct AppState {}
/// # let state = AppState {};
/// # let observer = MemObserver::new();
/// # let router = RouterBuilder::new(state, observer).build();
/// let config = Config::default();
/// let credentials = MemoryCredentialStore::new();
///
/// serve_with_credential_store("0.0.0.0:5683".to_string(), config, router, credentials).await?;
/// # Ok(())
/// # }
/// ```
pub async fn serve_with_credential_store<H, C>(
    addr: String,
    config: Config,
    router: H,
    credential_store: C,
) -> Result<(), Error>
where
    H: RouterHandle,
    C: CredentialStore,
{
    let hint = config.psk_identity_hint.clone();
    serve_basic(addr, config, router, credential_store, hint, None).await
}

/// Start a CoAP server with dynamic client management capability.
///
/// # Example
///
/// ```rust,no_run
/// # use coapum::{RouterBuilder, observer::memory::MemObserver, config::Config};
/// # use coapum::serve::serve_with_client_management;
/// # use std::collections::HashMap;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// # #[derive(Clone, Debug)]
/// # struct AppState {}
/// # let state = AppState {};
/// # let observer = MemObserver::new();
/// # let router = RouterBuilder::new(state, observer).build();
///
/// let mut initial_clients = HashMap::new();
/// initial_clients.insert("device_001".to_string(), b"secret_key_123".to_vec());
///
/// let config = Config::default().with_client_management(initial_clients);
///
/// let (client_manager, server_future) = serve_with_client_management(
///     "0.0.0.0:5683".to_string(),
///     config,
///     router
/// ).await?;
///
/// client_manager.add_client("device_002", b"new_secret").await?;
///
/// tokio::spawn(async move {
///     if let Err(e) = server_future.await {
///         tracing::error!("Server error: {}", e);
///     }
/// });
///
/// client_manager.update_key("device_001", b"rotated_key").await?;
/// # Ok(())
/// # }
/// ```
pub async fn serve_with_client_management<H>(
    addr: String,
    config: Config,
    router: H,
) -> Result<
    (
        ClientManager,
        impl std::future::Future<Output = Result<(), Error>>,
    ),
    Error,
>
where
    H: RouterHandle,
{
    let initial_clients = config
        .initial_clients
        .as_ref()
        .ok_or(Error::ClientManagementDisabled)?;

    let credential_store = MemoryCredentialStore::from_clients(initial_clients);

    let (cmd_sender, mut cmd_receiver) = mpsc::channel(config.client_command_buffer);
    let client_manager = ClientManager::new(cmd_sender);

    let (disconnect_tx, disconnect_rx) = mpsc::channel::<String>(32);

    let store_for_processor = credential_store.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_receiver.recv().await {
            client_mgmt::process_client_command(cmd, &store_for_processor, &disconnect_tx).await;
        }
    });

    let hint = config.psk_identity_hint.clone();
    let server_future = serve_basic(
        addr,
        config,
        router,
        credential_store,
        hint,
        Some(disconnect_rx),
    );

    Ok((client_manager, server_future))
}

/// Start a CoAP server with a custom credential store and client management.
///
/// # Example
///
/// ```rust,no_run
/// # use coapum::{RouterBuilder, observer::memory::MemObserver, config::Config};
/// # use coapum::credential::memory::MemoryCredentialStore;
/// # use coapum::serve::serve_with_credential_store_and_management;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// # #[derive(Clone, Debug)]
/// # struct AppState {}
/// # let state = AppState {};
/// # let observer = MemObserver::new();
/// # let router = RouterBuilder::new(state, observer).build();
/// let config = Config::default();
/// let credentials = MemoryCredentialStore::new();
///
/// let (client_manager, server_future) =
///     serve_with_credential_store_and_management(
///         "0.0.0.0:5683".to_string(), config, router, credentials,
///     ).await?;
///
/// tokio::spawn(async move {
///     if let Err(e) = server_future.await {
///         tracing::error!("Server error: {}", e);
///     }
/// });
///
/// client_manager.disconnect_client("revoked_device").await?;
/// # Ok(())
/// # }
/// ```
pub async fn serve_with_credential_store_and_management<H, C>(
    addr: String,
    config: Config,
    router: H,
    credential_store: C,
) -> Result<
    (
        ClientManager,
        impl std::future::Future<Output = Result<(), Error>>,
    ),
    Error,
>
where
    H: RouterHandle,
    C: CredentialStore,
{
    let (cmd_sender, mut cmd_receiver) = mpsc::channel(config.client_command_buffer);
    let client_manager = ClientManager::new(cmd_sender);

    let (disconnect_tx, disconnect_rx) = mpsc::channel::<String>(32);

    let store_for_processor = credential_store.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_receiver.recv().await {
            client_mgmt::process_client_command(cmd, &store_for_processor, &disconnect_tx).await;
        }
    });

    let hint = config.psk_identity_hint.clone();
    let server_future = serve_basic(
        addr,
        config,
        router,
        credential_store,
        hint,
        Some(disconnect_rx),
    );

    Ok((client_manager, server_future))
}
