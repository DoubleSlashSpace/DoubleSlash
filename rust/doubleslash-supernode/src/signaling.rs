// DoubleSlash supernode — signaling.rs
// WebSocket signaling server: accept connections, verify signatures, relay messages.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Semaphore};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
};
use tracing::{debug, error, info, warn};

use crate::crypto::{b64url_decode, derive_peer_id, normalize_public_id};
use crate::protocol::{MessageType, SignalingMessage};
use doubleslash_features::device::{DeviceId, DeviceRoutes};
use doubleslash_features::ReplayGuard;

const MAX_SIGNALING_BYTES: usize = 256 * 1024;
const MAX_WEBSOCKET_CONNECTIONS: usize = 512;
const WEBSOCKET_UPGRADE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const WEBSOCKET_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn short_id(id: &str) -> &str {
    &id[..id.floor_char_boundary(12)]
}

/// Bulk file-payload frames: the chunk stream and its terminating COMPLETE.
///
/// These are metered on a separate, much larger per-connection budget than
/// control traffic. A transfer is inherently thousands of frames, and no layer
/// retransmits a dropped chunk — losing one strands the receiver forever, so
/// they must not share the small control-message budget.
///
/// Offer / request / accept / reject / revoke frames are deliberately absent:
/// they are control traffic and stay on the control budget.
pub(crate) fn is_bulk_file_data(mt: MessageType) -> bool {
    matches!(
        mt,
        MessageType::FileTransferChunk
            | MessageType::FileTransferComplete
            | MessageType::SfuFileChunk
            | MessageType::SfuFileComplete
    )
}

/// Steady-state ceiling on bulk file frames from one connection, in frames
/// per second. At the client's 64 KiB chunk size this is ~12.8 MB/s.
const FILE_FRAMES_PER_SEC: f64 = 200.0;

/// Frames a connection may burst before pacing starts.
const FILE_FRAME_BURST: f64 = 400.0;

/// Paces bulk file frames without stranding them and without stalling the
/// connection they share.
///
/// Two properties pull against each other here. Nothing retransmits a file
/// chunk, so this must never *drop* — it has to push back on the sender, and
/// the only backpressure available is declining to read. But the read loop it
/// sits in also carries that peer's `SfuAudio`, `SfuChat`, call control and
/// room membership, so parking it until a rate window rolls over silently
/// breaks voice and chat for as long as the stall lasts.
///
/// A token bucket squares the two: over budget it waits out the deficit for
/// the single frame in hand — at most `1 / FILE_FRAMES_PER_SEC`, i.e. ~5 ms —
/// rather than sleeping off the remainder of a window. Bandwidth is capped
/// just the same; collateral delay on everything else stays in milliseconds.
pub(crate) struct FileFrameLimiter {
    tokens: f64,
    last_refill: std::time::Instant,
}

impl Default for FileFrameLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl FileFrameLimiter {
    pub(crate) fn new() -> Self {
        Self {
            tokens: FILE_FRAME_BURST,
            last_refill: std::time::Instant::now(),
        }
    }

    /// Account for one file frame, waiting out any deficit first.
    pub(crate) async fn admit(&mut self) {
        self.refill();
        if self.tokens < 1.0 {
            let wait =
                std::time::Duration::from_secs_f64((1.0 - self.tokens) / FILE_FRAMES_PER_SEC);
            tokio::time::sleep(wait).await;
            self.refill();
        }
        self.tokens = (self.tokens - 1.0).max(0.0);
    }

    fn refill(&mut self) {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * FILE_FRAMES_PER_SEC).min(FILE_FRAME_BURST);
    }
}

/// Hard ceiling on bytes queued across one identity's registered writers.
///
/// The queue stays unbounded — `send_to_peer` runs under a read lock in sync
/// context and cannot await — so this counter is what actually bounds memory.
/// It has to: file payload frames are deliberately never dropped by a quota
/// (see `file_payload_bypasses_quota` in `main.rs`), which leaves a receiver on
/// a slower link than the sender as the only thing between this process and
/// unbounded growth. A 250 MB transfer is ~340 MB of base64 JSON, per lagging
/// recipient, per room member.
///
/// Past this mark the peer's transport is closed rather than the frame
/// dropped: the peer reconnects and re-requests, which is recoverable, where a
/// silent drop strands the transfer forever with no NACK to recover it.
pub(crate) const PEER_QUEUE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// A connected peer's write channel, bounded by queued bytes.
#[derive(Clone)]
pub struct PeerTx {
    tx: mpsc::UnboundedSender<QueuedFrame>,
    budget: Arc<RwLock<Arc<AtomicUsize>>>,
    closed: Arc<AtomicBool>,
    overflow: Arc<tokio::sync::Notify>,
}

/// Receiving half of a [`PeerTx`]. Draining it releases the queued-byte
/// accounting, and it reports end-of-stream once the ceiling has been breached.
pub struct PeerRx {
    rx: mpsc::UnboundedReceiver<QueuedFrame>,
    closed: Arc<AtomicBool>,
    overflow: Arc<tokio::sync::Notify>,
}

/// The reservation follows the frame, including failed sends and receiver drop.
/// Rebinding a connection during registration cannot release another budget.
struct QueuedFrame {
    json: String,
    bytes: usize,
    budget: Arc<AtomicUsize>,
}

impl Drop for QueuedFrame {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Create a byte-bounded peer write channel.
pub(crate) fn peer_channel() -> (PeerTx, PeerRx) {
    let (tx, rx) = mpsc::unbounded_channel();
    let budget = Arc::new(RwLock::new(Arc::new(AtomicUsize::new(0))));
    let closed = Arc::new(AtomicBool::new(false));
    let overflow = Arc::new(tokio::sync::Notify::new());
    (
        PeerTx {
            tx,
            budget,
            closed: closed.clone(),
            overflow: overflow.clone(),
        },
        PeerRx {
            rx,
            closed,
            overflow,
        },
    )
}

impl PeerTx {
    /// Queue `json` for delivery.
    ///
    /// `false` means the peer is gone, or is too far behind to keep up and its
    /// transport is being torn down — never a silent drop of a frame the
    /// caller believed was delivered.
    pub fn send(&self, json: &str) -> bool {
        if self.closed.load(Ordering::Acquire) || self.tx.is_closed() {
            return false;
        }
        let len = json.len();
        let budget = self.budget.read().clone();
        if budget
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                queued
                    .checked_add(len)
                    .filter(|total| *total <= PEER_QUEUE_MAX_BYTES)
            })
            .is_err()
        {
            self.closed.store(true, Ordering::Release);
            // Wakes the writer task, which then closes the transport. A stored
            // permit covers the case where it is not parked yet.
            self.overflow.notify_one();
            return false;
        }
        self.tx
            .send(QueuedFrame {
                json: json.to_owned(),
                bytes: len,
                budget,
            })
            .is_ok()
    }

    /// True when both handles belong to the same underlying channel.
    pub fn same_channel(&self, other: &PeerTx) -> bool {
        self.tx.same_channel(&other.tx)
    }
}

impl PeerRx {
    /// Next queued frame, or `None` once the peer disconnected or overran
    /// [`PEER_QUEUE_MAX_BYTES`].
    pub async fn recv(&mut self) -> Option<String> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let PeerRx { rx, overflow, .. } = self;
        tokio::select! {
            biased;
            _ = overflow.notified() => None,
            msg = rx.recv() => {
                let mut frame = msg?;
                Some(std::mem::take(&mut frame.json))
            }
        }
    }

    #[cfg(test)]
    fn try_recv(&mut self) -> Option<String> {
        let mut frame = self.rx.try_recv().ok()?;
        Some(std::mem::take(&mut frame.json))
    }
}

/// Candidate map keys for an identity (exact, padded, bare) so pad variants
/// of the same Ed25519 public_id resolve to one live socket.
fn identity_key_variants(identity_pub: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(3);
    out.push(identity_pub.to_string());
    let canon = normalize_public_id(identity_pub);
    if canon != identity_pub {
        out.push(canon);
    }
    let bare = identity_pub.trim_end_matches('=');
    if bare != identity_pub {
        out.push(bare.to_string());
    }
    out
}

/// Shared signaling state.
pub struct SignalingState {
    /// Identity and optional device → WebSocket sender channel. Live
    /// registration currently uses the legacy slot until device auth is wired.
    pub peer_sockets: DeviceRoutes<PeerTx>,
    /// Hex `peer_id` → the `peer_sockets` key that identity is registered under.
    ///
    /// One identity has two spellings on the wire: the base64url `public_id`
    /// a peer signs as, and the hex SHA-256 `peer_id`. Clients address peers
    /// by either, but the socket table is keyed only by the first, so a
    /// hex-addressed message was dropped as "not connected" even though the
    /// peer was sitting right there. Derived from the signed sender, never
    /// read from the payload - a self-reported alias would let any peer claim
    /// another's traffic.
    pub peer_id_aliases: HashMap<String, String>,
    /// Identity and optional device → reliable QUIC signaling sender channel.
    /// Populated by the relay's signaling-stream hook; preferred over the
    /// WebSocket socket by [`SignalingServer::send_to_peer`] for lower-latency,
    /// head-of-line-blocking-free room broadcast delivery.
    pub quic_senders: DeviceRoutes<PeerTx>,
    /// Number of connected peers
    pub connected_count: usize,
    /// Weak entries retain reconnect accounting while old writers still drain,
    /// without retaining departed identities indefinitely.
    queue_budgets: HashMap<String, Weak<AtomicUsize>>,
    /// Switch only when relay indices and room delivery can use device routes.
    /// Production remains legacy-only until that coordinated integration lands.
    device_routing_ready: bool,
}

impl SignalingState {
    pub fn new() -> Self {
        Self {
            peer_sockets: DeviceRoutes::default(),
            peer_id_aliases: HashMap::new(),
            quic_senders: DeviceRoutes::default(),
            connected_count: 0,
            queue_budgets: HashMap::new(),
            device_routing_ready: doubleslash_features::device::DEVICE_ROUTING_READY,
        }
    }

    /// Call under the state write lock before publishing an authenticated route.
    /// All devices and both transports for an identity share the same ceiling.
    fn bind_queue_budget(&mut self, identity: &str, tx: &PeerTx) {
        self.queue_budgets
            .retain(|_, budget| budget.strong_count() > 0);
        let key = normalize_public_id(identity);
        let budget = self
            .queue_budgets
            .get(&key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
        self.queue_budgets.insert(key, Arc::downgrade(&budget));
        *tx.budget.write() = budget;
    }

    /// Resolve a routing target to a live WebSocket, whichever spelling of the
    /// identity the sender used.
    ///
    /// Exact-matching the target is what made this necessary: a peer is keyed
    /// by the `sender` of its first message, but callers address it by a
    /// padded or unpadded `public_id`, or by the hex `peer_id`. All three name
    /// the same key, so dropping the other two loses perfectly routable
    /// traffic - silently, since the sender is never told.
    pub fn socket_for_target(&self, target: &str) -> Option<&PeerTx> {
        for key in identity_key_variants(target) {
            if let Some(tx) = self.peer_sockets.get(&key) {
                return Some(tx);
            }
        }
        let canonical = self.peer_id_aliases.get(target)?;
        self.peer_sockets.get(canonical)
    }

    /// Drop a peer's socket and every alias that pointed at it.
    ///
    /// An alias outliving its socket would leave the resolver returning a key
    /// that resolves to nothing, so the two are removed together.
    pub fn remove_peer_socket(&mut self, key: &str) {
        self.peer_sockets.remove(key);
        if !self.peer_sockets.contains_key(key) && !self.quic_senders.contains_key(key) {
            let identity = normalize_public_id(key);
            self.peer_id_aliases
                .retain(|_, canonical| normalize_public_id(canonical) != identity);
        }
    }

    /// Deliver once per endpoint, preferring QUIC independently for each one.
    /// An exact device target never falls back to a sibling or the legacy slot.
    fn send_to_target(
        &self,
        target: &str,
        device: Option<DeviceId>,
        json: &str,
        prefer_ws: bool,
    ) -> bool {
        let mut keys = identity_key_variants(target);
        if let Some(alias) = self.peer_id_aliases.get(target) {
            keys.extend(identity_key_variants(alias));
        }
        let endpoints: HashSet<_> = match device {
            Some(device) => [Some(device)].into_iter().collect(),
            None => keys
                .iter()
                .flat_map(|key| {
                    self.peer_sockets
                        .endpoints(key)
                        .chain(self.quic_senders.endpoints(key))
                        .map(|(id, _)| id)
                })
                .collect(),
        };
        let mut delivered = false;
        for endpoint in endpoints {
            delivered |= self.send_to_endpoint(target, endpoint, json, prefer_ws);
        }
        delivered
    }

    /// `None` means the legacy endpoint here, never all devices.
    fn send_to_endpoint(
        &self,
        target: &str,
        device: Option<DeviceId>,
        json: &str,
        prefer_ws: bool,
    ) -> bool {
        let mut keys = identity_key_variants(target);
        if let Some(alias) = self.peer_id_aliases.get(target) {
            keys.extend(identity_key_variants(alias));
        }
        let paths = if prefer_ws {
            [&self.peer_sockets, &self.quic_senders]
        } else {
            [&self.quic_senders, &self.peer_sockets]
        };
        paths.iter().any(|routes| {
            keys.iter()
                .filter_map(|key| routes.get_endpoint(key, device))
                .any(|sender| sender.send(json))
        })
    }
}

/// The hex `peer_id` spelling of a base64url `public_id`, when it is one.
///
/// Derived from the sender the message was signed as, so a peer can only ever
/// register the alias belonging to its own key. `None` for anything that is
/// not a well-formed 32-byte public key.
fn peer_id_alias_for(sender: &str) -> Option<String> {
    let bytes = b64url_decode(sender).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Some(derive_peer_id(&bytes))
}

/// Callback trait for the supernode to handle messages.
pub trait SignalingHandler: Send + Sync + 'static {
    /// Called for every verified message targeting us or broadcast.
    fn on_message(&self, msg: SignalingMessage, raw: &str);

    /// Called when a peer first connects.
    fn on_peer_connected(&self, identity_pub: &str);

    /// Called when a peer disconnects.
    fn on_peer_disconnected(&self, identity_pub: &str);

    /// An endpoint left while sibling devices may still be present.
    fn on_endpoint_disconnected(&self, _identity_pub: &str, _device: Option<DeviceId>) {}
}

/// The WebSocket signaling server.
pub struct SignalingServer {
    state: Arc<RwLock<SignalingState>>,
    our_id: String,
    /// Sliding-window replay guard shared across all connections. Rejects
    /// re-delivery of an already-seen signed message within the freshness
    /// window, complementing the per-message `is_fresh` timestamp check.
    replay_guard: Arc<ReplayGuard>,
    /// Broadcast fired on graceful shutdown: every connection's writer task
    /// sends a proper WS Close frame (code 1001 "going away") so clients take
    /// their clean-close reconnect path instead of seeing a TCP reset.
    shutdown_tx: tokio::sync::broadcast::Sender<()>,
}

impl SignalingServer {
    pub fn new(our_id: String) -> Self {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        Self {
            state: Arc::new(RwLock::new(SignalingState::new())),
            our_id,
            replay_guard: Arc::new(ReplayGuard::new(300.0)),
            shutdown_tx,
        }
    }

    /// Graceful shutdown: ask every connected signaling client's writer task
    /// to send a WS Close frame. Call before process exit and give the writer
    /// tasks a brief moment to flush.
    pub fn close_all(&self) {
        let _ = self.shutdown_tx.send(());
    }

    pub(crate) fn state(&self) -> Arc<RwLock<SignalingState>> {
        self.state.clone()
    }

    /// Send a raw JSON message to a specific peer.
    ///
    /// Prefers the peer's reliable QUIC relay signaling stream when one is
    /// registered (room broadcasts avoid TCP head-of-line blocking that way),
    /// falling back to the WebSocket socket if no QUIC stream exists or its
    /// channel has closed.
    pub fn send_to_peer(&self, identity_pub: &str, json: &str) -> bool {
        self.state
            .read()
            .send_to_target(identity_pub, None, json, false)
    }

    pub fn send_bootstrap_to_peer(&self, identity_pub: &str, json: &str) -> bool {
        self.state
            .read()
            .send_to_target(identity_pub, None, json, true)
    }

    pub fn send_to_endpoint(
        &self,
        identity_pub: &str,
        device: Option<DeviceId>,
        json: &str,
    ) -> bool {
        self.state
            .read()
            .send_to_endpoint(identity_pub, device, json, false)
    }

    /// A request acknowledgement belongs only to the endpoint that requested it.
    /// In particular, room restoration on a sibling must not look like a local
    /// room creation and trigger an unsolicited voice join.
    pub fn send_signed_reply(
        &self,
        identity: &crate::identity::Identity,
        request: &SignalingMessage,
        msg_type: MessageType,
        payload: serde_json::Value,
    ) -> bool {
        self.send_signed_endpoint_reply(identity, request, msg_type, payload, false)
    }

    /// Answer a HELLO on the WebSocket it arrived on. A restarted client's
    /// previous QUIC signaling stream can still be registered for the same
    /// endpoint until it times out; preferring QUIC would hand the proof to
    /// that dead process and leave the new session waiting for it.
    pub fn send_hello_proof(
        &self,
        identity: &crate::identity::Identity,
        hello: &SignalingMessage,
        payload: serde_json::Value,
    ) -> bool {
        self.send_signed_endpoint_reply(identity, hello, MessageType::HelloProof, payload, true)
    }

    fn send_signed_endpoint_reply(
        &self,
        identity: &crate::identity::Identity,
        request: &SignalingMessage,
        msg_type: MessageType,
        payload: serde_json::Value,
        prefer_ws: bool,
    ) -> bool {
        let mut reply = SignalingMessage::new(msg_type, &identity.public_id(), payload)
            .with_target(&request.sender);
        reply.target_device = request.source_device;
        let reply = reply.sign(identity);
        self.state.read().send_to_endpoint(
            &request.sender,
            request.source_device,
            &reply.to_json(),
            prefer_ws,
        )
    }

    /// Register a peer's reliable QUIC relay signaling-stream sender. Called
    /// by the relay signaling hook when a peer opens its signaling stream.
    pub fn register_quic_sender(
        &self,
        identity_pub: &str,
        device: Option<DeviceId>,
        tx: PeerTx,
    ) -> bool {
        let mut state = self.state.write();
        if device.is_some() && !state.device_routing_ready {
            return false;
        }
        state.bind_queue_budget(identity_pub, &tx);
        let replaced = if let Some(device) = device {
            match state
                .quic_senders
                .register_device(identity_pub.to_owned(), device, tx)
            {
                Ok(replaced) => replaced,
                Err(_) => return false,
            }
        } else {
            state.quic_senders.insert(identity_pub.to_string(), tx)
        };
        if let Some(old) = replaced {
            old.closed.store(true, Ordering::Release);
            old.overflow.notify_one();
        }
        true
    }

    /// Remove a peer's QUIC signaling sender, but only if it is still the
    /// `tx` registered (guards against tearing down a newer stream after a
    /// reconnect replaced this one).
    pub fn unregister_quic_sender(
        &self,
        identity_pub: &str,
        device: Option<DeviceId>,
        tx: &PeerTx,
    ) -> bool {
        let mut st = self.state.write();
        let removed = st
            .quic_senders
            .remove_endpoint_if(identity_pub, device, |stored| stored.same_channel(tx));
        removed && st.peer_sockets.get_endpoint(identity_pub, device).is_none()
    }

    /// Parse, verify (Ed25519 signature + 5-minute freshness), and run the
    /// shared sliding-window replay guard over a raw signaling frame. Returns
    /// the parsed message when it should be routed; `None` (logging the
    /// reason) when it must be dropped. Used by the reliable QUIC relay
    /// signaling stream so it enforces exactly the same checks as the WS path
    /// (and shares the replay guard, so a frame replayed across transports is
    /// still caught). `SfuAudio` is never expected here (it rides datagrams).
    pub fn accept_signed(
        &self,
        raw: &str,
        endpoint: Option<(&str, Option<DeviceId>)>,
    ) -> Option<SignalingMessage> {
        if raw.len() > MAX_SIGNALING_BYTES {
            warn!(
                "Oversized relay signaling frame ({} bytes) — dropping",
                raw.len()
            );
            return None;
        }
        let parsed = SignalingMessage::from_json(raw).ok()?;
        if !parsed.verify() || !parsed.is_fresh(300.0) {
            warn!(
                "Rejected relay signaling {:?}: invalid signature or freshness ({} bytes)",
                parsed.msg_type,
                raw.len(),
            );
            return None;
        }
        // Device authentication, relay indices and room membership must switch
        // together. Until negotiated registration is wired, never interpret a
        // device-addressed frame as legacy identity-wide traffic.
        if endpoint.is_some_and(|(identity, device)| {
            normalize_public_id(identity) != normalize_public_id(&parsed.sender)
                || device != parsed.source_device
        }) {
            return None;
        }
        if (parsed.source_device.is_some() || parsed.target_device.is_some())
            && (!self.state.read().device_routing_ready
                || endpoint.is_none()
                || parsed.source_device.is_none())
        {
            warn!("Device-addressed signaling requires negotiated device routing");
            return None;
        }
        let fresh = parsed
            .signature
            .as_deref()
            .map(|sig| {
                self.replay_guard
                    .check_and_record(&parsed.sender, sig.as_bytes())
            })
            .unwrap_or(false);
        if !fresh {
            warn!(
                "Replayed or unsigned relay signaling {:?} from {} — dropping",
                parsed.msg_type,
                &parsed.sender[..12.min(parsed.sender.len())],
            );
            return None;
        }
        Some(parsed)
    }

    /// Check if a peer is currently connected (via WebSocket or QUIC relay
    /// signaling stream). Pad-tolerant so peer-store canonical ids match WS
    /// senders that may use a different base64url padding form.
    pub fn is_peer_connected(&self, identity_pub: &str) -> bool {
        let st = self.state.read();
        identity_key_variants(identity_pub)
            .into_iter()
            .any(|key| st.peer_sockets.contains_key(&key) || st.quic_senders.contains_key(&key))
    }

    /// Get all connected peer IDs.
    pub fn connected_peer_ids(&self) -> Vec<String> {
        self.state.read().peer_sockets.keys().cloned().collect()
    }

    /// Start the signaling server. Returns bound port.
    pub async fn start(
        &self,
        bind_addr: SocketAddr,
        handler: Arc<dyn SignalingHandler>,
    ) -> std::io::Result<u16> {
        let listener = crate::network_bind::tcp_listener(bind_addr)?;
        let port = listener.local_addr()?.port();
        info!("WebSocket signaling on {}", listener.local_addr()?);

        let state = self.state.clone();
        let our_id = self.our_id.clone();
        let replay_guard = self.replay_guard.clone();
        let shutdown_tx = self.shutdown_tx.clone();
        let connections = Arc::new(Semaphore::new(MAX_WEBSOCKET_CONNECTIONS));

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, addr)) => {
                        let Ok(permit) = connections.clone().try_acquire_owned() else {
                            continue;
                        };
                        let state = state.clone();
                        let handler = handler.clone();
                        let our_id = our_id.clone();
                        let replay_guard = replay_guard.clone();
                        let shutdown_rx = shutdown_tx.subscribe();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) = handle_ws_connection(
                                stream,
                                addr,
                                state,
                                handler,
                                &our_id,
                                replay_guard,
                                shutdown_rx,
                            )
                            .await
                            {
                                debug!("WS connection error from {}: {}", addr, e);
                            }
                        });
                    }
                    Err(e) => {
                        error!("WS accept error: {}", e);
                    }
                }
            }
        });

        Ok(port)
    }
}

/// Handle a single WebSocket connection.
struct DeviceProtocolNegotiation {
    ready: bool,
}

impl tokio_tungstenite::tungstenite::handshake::server::Callback for DeviceProtocolNegotiation {
    fn on_request(
        self,
        request: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        let protocol = doubleslash_features::device::DEVICE_WEBSOCKET_PROTOCOL;
        let requested = request
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(',').any(|entry| entry.trim() == protocol));
        if requested && self.ready {
            response.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                tokio_tungstenite::tungstenite::http::HeaderValue::from_static(protocol),
            );
        }
        Ok(response)
    }
}

async fn handle_ws_connection(
    stream: TcpStream,
    addr: SocketAddr,
    state: Arc<RwLock<SignalingState>>,
    handler: Arc<dyn SignalingHandler>,
    our_id: &str,
    replay_guard: Arc<ReplayGuard>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) -> anyhow::Result<()> {
    let negotiation = DeviceProtocolNegotiation {
        ready: state.read().device_routing_ready,
    };
    let config = WebSocketConfig {
        max_message_size: Some(MAX_SIGNALING_BYTES),
        max_frame_size: Some(MAX_SIGNALING_BYTES),
        ..WebSocketConfig::default()
    };
    let ws = tokio::time::timeout(
        WEBSOCKET_UPGRADE_TIMEOUT,
        accept_hdr_async_with_config(stream, negotiation, Some(config)),
    )
    .await??;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let (tx, mut rx) = peer_channel();

    // Writer task: forward queued messages to WebSocket. On graceful shutdown
    // send a proper Close frame (1001 "going away") so the client takes its
    // clean-close reconnect path instead of seeing a TCP reset.
    let mut write_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                // `None` is disconnect *or* an overrun of
                // PEER_QUEUE_MAX_BYTES; both mean close the socket.
                msg = rx.recv() => match msg {
                    Some(msg) => {
                        if ws_tx.send(Message::Text(msg)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = shutdown_rx.recv() => {
                    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
                    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
                    let _ = ws_tx
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "shutdown".into(),
                        })))
                        .await;
                    break;
                }
            }
        }
    });

    let mut peer_id: Option<String> = None;
    let mut peer_device: Option<DeviceId> = None;
    let authenticate_by = tokio::time::sleep(WEBSOCKET_AUTH_TIMEOUT);
    tokio::pin!(authenticate_by);

    // Per-connection rate limiter: max 60 signaling messages per 10 seconds.
    const RATE_MAX: u32 = 60;
    const RATE_WINDOW_SECS: u64 = 10;
    let mut rate_count: u32 = 0;
    let mut rate_window_start = std::time::Instant::now();

    // Bulk file data gets its own budget. A file transfer is a burst of
    // `size / CHUNK_SIZE` frames (a 250 MB file is ~4 000 at the client's
    // 64 KiB chunk size), so charging chunks to the 60/10 s control budget
    // dropped everything past the first ~60 — and nothing retransmits, so the
    // sender reached 100 % while the receiver stalled at ~1 %.
    //
    // Paced, never dropped, and in millisecond slices so the rest of this
    // connection's traffic is not held up behind it. See [`FileFrameLimiter`].
    let mut file_limiter = FileFrameLimiter::new();

    // Read loop
    loop {
        // The writer is gone: either the socket died or this peer overran
        // PEER_QUEUE_MAX_BYTES. Splitting the stream means dropping the write
        // half alone does not close the connection, so stop reading too —
        // otherwise the peer keeps talking into a socket that answers nothing.
        let msg = tokio::select! {
            biased;
            _ = &mut write_task => break,
            _ = &mut authenticate_by, if peer_id.is_none() => break,
            msg = ws_rx.next() => match msg {
                Some(msg) => msg,
                None => break,
            },
        };
        let msg = match msg {
            Ok(Message::Text(t)) => t.to_string(),
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(_) => break,
        };

        // Quick parse to extract message type before rate-limit decision.
        // Signature verification (expensive) happens below after the rate check.
        let Ok(parsed) = SignalingMessage::from_json(&msg) else {
            continue;
        };

        // Per-connection rate limit for control messages.
        // SFU audio frames arrive at up to 50 Hz and must not be counted
        // against the control-message budget — they get their own budget.
        // Bulk file data is likewise metered separately (see FILE_RATE_MAX):
        // a multi-thousand-frame transfer is normal traffic, not a flood.
        if is_bulk_file_data(parsed.msg_type) {
            file_limiter.admit().await;
        } else if parsed.msg_type != MessageType::SfuAudio {
            if rate_window_start.elapsed().as_secs() >= RATE_WINDOW_SECS {
                rate_window_start = std::time::Instant::now();
                rate_count = 0;
            }
            rate_count += 1;
            if rate_count > RATE_MAX {
                warn!(
                    "Signaling rate limit exceeded from {} — dropping message",
                    addr
                );
                continue;
            }
        }

        // Verify Ed25519 signature + basic timestamp freshness (P0 replay protection).
        if !parsed.verify() || !parsed.is_fresh(300.0) {
            warn!(
                "Rejected signaling from {}: invalid signature or freshness (type={:?}, {} bytes)",
                addr,
                parsed.msg_type,
                msg.len(),
            );
            continue;
        }

        // Bind the socket before recording replay state or routing anything.
        if peer_id
            .as_deref()
            .is_some_and(|bound| normalize_public_id(bound) != normalize_public_id(&parsed.sender))
        {
            warn!("WebSocket sender changed after authentication; closing connection");
            break;
        }
        if peer_id.is_some() {
            if parsed.source_device != peer_device {
                warn!("WebSocket device changed after authentication; closing connection");
                break;
            }
        } else if parsed.source_device.is_some() {
            // The root signature above authorizes this endpoint identifier for
            // this connection. A device-only companion still needs delegated
            // authentication; it cannot register by merely claiming a root id.
            if !state.read().device_routing_ready
                || parsed.msg_type != MessageType::Hello
                || parsed
                    .payload
                    .get("device_routing")
                    .and_then(serde_json::Value::as_u64)
                    != Some(1)
                || parsed.target_device.is_some()
            {
                warn!("Device-addressed signaling requires negotiated device routing");
                break;
            }
        }
        if parsed.target_device.is_some()
            && (parsed.source_device.is_none() || !state.read().device_routing_ready)
        {
            warn!("Device target requires a device-authenticated connection");
            break;
        }

        // Sliding-window replay guard: drop re-delivery of an already-seen
        // signed message within the freshness window.
        //
        // Two classes are exempt, for the same reason: they are high-rate and
        // idempotent, so deduplicating them buys nothing while filling the
        // per-sender window would cost everything. `ReplayGuard` caps a sender
        // at MAX_ENTRIES_PER_SENDER signatures and *fails closed* past that —
        // so a sender who fills it stops being able to send anything at all,
        // chat and call control included, until entries age out.
        //
        //  * Real-time SFU audio (~50 Hz), covered by the freshness window and
        //    the jitter buffer.
        //  * Bulk file payload. At the client's ~96 chunks/s pacing a sustained
        //    transfer fills 16 384 entries in under three minutes — roughly a
        //    gigabyte — and blacked the peer out for the ~2 minutes it took the
        //    oldest entries to expire. Chunks are idempotent by
        //    (transfer_id, chunk_index) and COMPLETE only acts on a transfer
        //    still `Transferring`, so a replay is a no-op at the receiver. Both
        //    still carry signature verification and the freshness window.
        if !is_bulk_file_data(parsed.msg_type) && parsed.msg_type != MessageType::SfuAudio {
            let fresh = parsed
                .signature
                .as_deref()
                .map(|sig| replay_guard.check_and_record(&parsed.sender, sig.as_bytes()))
                .unwrap_or(false);
            if !fresh {
                warn!(
                    "Replayed or unsigned {:?} from {} — dropping",
                    parsed.msg_type,
                    short_id(&parsed.sender),
                );
                continue;
            }
        }

        // Register peer socket on first message
        if peer_id.is_none() {
            let mut st = state.write();
            let already_present = st.peer_sockets.contains_key(&parsed.sender);
            st.bind_queue_budget(&parsed.sender, &tx);
            let replaced = if let Some(device) = parsed.source_device {
                match st
                    .peer_sockets
                    .register_device(parsed.sender.clone(), device, tx.clone())
                {
                    Ok(replaced) => replaced,
                    Err(_) => {
                        warn!("Identity reached its live signaling device limit");
                        break;
                    }
                }
            } else {
                st.peer_sockets.insert(parsed.sender.clone(), tx.clone())
            };
            peer_id = Some(parsed.sender.clone());
            peer_device = parsed.source_device;
            if let Some(alias) = peer_id_alias_for(&parsed.sender) {
                st.peer_id_aliases.insert(alias, parsed.sender.clone());
            }
            if !already_present {
                st.connected_count += 1;
            }
            if let Some(old) = replaced {
                // End the replaced writer now. Its cleanup must not remove the
                // replacement or any sibling endpoint.
                old.closed.store(true, Ordering::Release);
                old.overflow.notify_one();
                debug!(
                    "Peer {} reconnected from {} — replacing previous socket",
                    short_id(&parsed.sender),
                    addr,
                );
            }
            drop(st);
            handler.on_peer_connected(&parsed.sender);
            debug!(
                "Peer connected via WS: {} from {}",
                short_id(&parsed.sender),
                addr
            );
        }

        // Relay to target if not for us
        if let Some(ref target) = parsed.target {
            if target != our_id {
                let st = state.read();
                if st.device_routing_ready {
                    st.send_to_target(target, parsed.target_device, &msg, true);
                } else if let Some(target_tx) = st.socket_for_target(target) {
                    if target_tx.send(&msg) {
                        debug!(
                            "Relayed {:?} from {} → {}",
                            parsed.msg_type,
                            short_id(&parsed.sender),
                            short_id(target),
                        );
                    } else {
                        warn!(
                            "Relay target {} is closed or backed up past {} bytes — dropping {:?}",
                            short_id(target),
                            PEER_QUEUE_MAX_BYTES,
                            parsed.msg_type,
                        );
                    }
                } else {
                    debug!(
                        "Relay target {} not connected — dropping {:?} from {}",
                        short_id(target),
                        parsed.msg_type,
                        short_id(&parsed.sender),
                    );
                }
                // Also deliver to handler for bookkeeping (e.g. endpoint_update store)
            }
        }

        // Deliver to handler
        handler.on_message(parsed, &msg);
    }

    // Cleanup — only remove socket if it's still ours (not replaced by a newer connection)
    if let Some(ref pid) = peer_id {
        let mut st = state.write();
        let removed = st
            .peer_sockets
            .remove_endpoint_if(pid, peer_device, |stored| stored.same_channel(&tx));
        let endpoint_gone = removed && st.quic_senders.get_endpoint(pid, peer_device).is_none();
        let identity_gone =
            removed && !st.peer_sockets.contains_key(pid) && !st.quic_senders.contains_key(pid);
        if removed && !st.peer_sockets.contains_key(pid) {
            st.remove_peer_socket(pid);
            st.connected_count = st.connected_count.saturating_sub(1);
        }
        drop(st);
        if endpoint_gone {
            handler.on_endpoint_disconnected(pid, peer_device);
        }
        if identity_gone {
            replay_guard.forget_peer(pid);
            handler.on_peer_disconnected(pid);
        }
    }

    write_task.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct SenderBoundaryHandler(mpsc::UnboundedSender<String>);

    impl SignalingHandler for SenderBoundaryHandler {
        fn on_message(&self, message: SignalingMessage, _raw: &str) {
            let _ = self.0.send(format!("message:{}", message.sender));
        }
        fn on_peer_connected(&self, identity: &str) {
            let _ = self.0.send(format!("connected:{identity}"));
        }
        fn on_peer_disconnected(&self, identity: &str) {
            let _ = self.0.send(format!("disconnected:{identity}"));
        }
    }

    async fn connect_device(
        port: u16,
        identity: &crate::identity::Identity,
        device: DeviceId,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://127.0.0.1:{port}")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                doubleslash_features::device::DEVICE_WEBSOCKET_PROTOCOL,
            ),
        );
        let (mut socket, response) = tokio_tungstenite::connect_async(request)
            .await
            .expect("device websocket");
        assert_eq!(
            response.headers()["Sec-WebSocket-Protocol"],
            doubleslash_features::device::DEVICE_WEBSOCKET_PROTOCOL
        );
        let mut hello = SignalingMessage::new(
            MessageType::Hello,
            &identity.public_id(),
            serde_json::json!({"device_routing": 1}),
        );
        hello.source_device = Some(device);
        socket
            .send(Message::Text(hello.sign(identity).to_json()))
            .await
            .expect("device hello");
        socket
    }

    async fn next_boundary_event(events: &mut mpsc::UnboundedReceiver<String>) -> String {
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("boundary event timeout")
            .expect("boundary event")
    }

    #[tokio::test]
    async fn two_live_devices_share_identity_without_replacing_each_other() {
        let server = SignalingServer::new("supernode".into());
        server.state.write().device_routing_ready = true;
        let (events, mut received) = mpsc::unbounded_channel();
        let port = server
            .start(
                "127.0.0.1:0".parse().unwrap(),
                Arc::new(SenderBoundaryHandler(events)),
            )
            .await
            .unwrap();
        let owner = crate::identity::Identity::generate();
        let desktop_id = DeviceId([1; 32]);
        let phone_id = DeviceId([2; 32]);
        let mut desktop = connect_device(port, &owner, desktop_id).await;
        let mut phone = connect_device(port, &owner, phone_id).await;
        for _ in 0..4 {
            next_boundary_event(&mut received).await;
        }
        assert_eq!(server.state.read().connected_count, 1);
        assert_eq!(
            server
                .state
                .read()
                .peer_sockets
                .endpoints(&owner.public_id())
                .count(),
            2
        );
        assert!(server.send_to_peer(&owner.public_id(), "opaque identity-wide frame"));
        for socket in [&mut desktop, &mut phone] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                Message::Text("opaque identity-wide frame".into())
            );
        }
        assert!(server.state.read().send_to_target(
            &owner.public_id(),
            Some(phone_id),
            "phone only",
            true
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), phone.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Message::Text("phone only".into())
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), desktop.next())
                .await
                .is_err()
        );
        // Strip the endpoint from a freshly root-signed frame: it must close
        // only this socket, never downgrade it to the shared legacy route.
        let stripped =
            SignalingMessage::new(MessageType::Ping, &owner.public_id(), serde_json::json!({}))
                .sign(&owner);
        phone.send(Message::Text(stripped.to_json())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while server
                .state
                .read()
                .peer_sockets
                .endpoints(&owner.public_id())
                .count()
                != 1
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            received.try_recv().is_err(),
            "a sibling disconnect must not tear down identity presence"
        );
        assert!(server.is_peer_connected(&owner.public_id()));
        let mut ping =
            SignalingMessage::new(MessageType::Ping, &owner.public_id(), serde_json::json!({}));
        ping.source_device = Some(desktop_id);
        desktop
            .send(Message::Text(ping.sign(&owner).to_json()))
            .await
            .unwrap();
        assert_eq!(
            next_boundary_event(&mut received).await,
            format!("message:{}", owner.public_id())
        );
        desktop.close(None).await.unwrap();
        assert_eq!(
            next_boundary_event(&mut received).await,
            format!("disconnected:{}", owner.public_id())
        );
        assert_eq!(server.state.read().connected_count, 0);
        server.close_all();
    }

    #[tokio::test]
    async fn device_reconnect_replaces_only_its_own_socket() {
        let server = SignalingServer::new("supernode".into());
        server.state.write().device_routing_ready = true;
        let (events, mut received) = mpsc::unbounded_channel();
        let port = server
            .start(
                "127.0.0.1:0".parse().unwrap(),
                Arc::new(SenderBoundaryHandler(events)),
            )
            .await
            .unwrap();
        let owner = crate::identity::Identity::generate();
        let desktop_id = DeviceId([1; 32]);
        let phone_id = DeviceId([2; 32]);
        let mut old_desktop = connect_device(port, &owner, desktop_id).await;
        let mut phone = connect_device(port, &owner, phone_id).await;
        for _ in 0..4 {
            next_boundary_event(&mut received).await;
        }
        let mut desktop = connect_device(port, &owner, desktop_id).await;
        for _ in 0..2 {
            next_boundary_event(&mut received).await;
        }
        // The old half closes, and its completion cannot remove the replacement.
        let ended = tokio::time::timeout(Duration::from_secs(2), old_desktop.next())
            .await
            .unwrap();
        assert!(!matches!(ended, Some(Ok(Message::Text(_)))));
        assert!(server.send_to_peer(&owner.public_id(), "after reconnect"));
        for socket in [&mut desktop, &mut phone] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                Message::Text("after reconnect".into())
            );
        }
        assert_eq!(
            server
                .state
                .read()
                .peer_sockets
                .endpoints(&owner.public_id())
                .count(),
            2
        );
        assert_eq!(server.state.read().connected_count, 1);
        assert!(received.try_recv().is_err());
        server.close_all();
    }

    #[tokio::test]
    async fn authenticated_websocket_cannot_switch_identity_mid_connection() {
        let server = SignalingServer::new("supernode".into());
        let (events, mut received) = mpsc::unbounded_channel();
        let handler = Arc::new(SenderBoundaryHandler(events));
        let port = server
            .start("127.0.0.1:0".parse().unwrap(), handler)
            .await
            .unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        let first = crate::identity::Identity::generate();
        let other = crate::identity::Identity::generate();
        let hello = SignalingMessage::new(
            MessageType::Hello,
            &first.public_id(),
            serde_json::json!({}),
        )
        .sign(&first);
        ws.send(Message::Text(hello.to_json())).await.unwrap();
        for expected in [
            format!("connected:{}", first.public_id()),
            format!("message:{}", first.public_id()),
        ] {
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
        }
        let switched =
            SignalingMessage::new(MessageType::Ping, &other.public_id(), serde_json::json!({}))
                .sign(&other);
        ws.send(Message::Text(switched.to_json())).await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
                .await
                .unwrap()
                .unwrap(),
            format!("disconnected:{}", first.public_id())
        );
        assert!(received.try_recv().is_err());
        assert!(!server.is_peer_connected(&first.public_id()));
        server.close_all();
    }

    #[tokio::test]
    async fn writer_exit_removes_idle_websocket_without_another_inbound_frame() {
        let server = SignalingServer::new("supernode".into());
        let (events, mut received) = mpsc::unbounded_channel();
        let port = server
            .start(
                "127.0.0.1:0".parse().expect("loopback address"),
                Arc::new(SenderBoundaryHandler(events)),
            )
            .await
            .expect("start signaling");
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
            .await
            .expect("connect websocket");
        let identity = crate::identity::Identity::generate();
        let hello = SignalingMessage::new(
            MessageType::Hello,
            &identity.public_id(),
            serde_json::json!({}),
        )
        .sign(&identity);
        ws.send(Message::Text(hello.to_json()))
            .await
            .expect("hello");
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
                .await
                .expect("registration event timeout")
                .expect("registration event");
        }
        // One oversized queued frame deterministically closes the writer while
        // the client stays idle. Cleanup must not depend on another client send.
        assert!(!server.send_to_peer(&identity.public_id(), &"x".repeat(PEER_QUEUE_MAX_BYTES + 1)));
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
                .await
                .expect("disconnect timeout")
                .expect("disconnect event"),
            format!("disconnected:{}", identity.public_id()),
        );
        assert!(!server.is_peer_connected(&identity.public_id()));
        server.close_all();
    }

    #[test]
    fn quic_registration_and_verification_keep_device_bindings() {
        let server = SignalingServer::new("supernode".into());
        server.state.write().device_routing_ready = false;
        let owner = crate::identity::Identity::generate();
        let id = owner.public_id();
        let desktop = DeviceId([1; 32]);
        let phone = DeviceId([2; 32]);
        let (desktop_tx, mut desktop_rx) = peer_channel();
        assert!(!server.register_quic_sender(&id, Some(desktop), desktop_tx.clone()));
        server.state.write().device_routing_ready = true;
        assert!(server.register_quic_sender(&id, Some(desktop), desktop_tx.clone()));
        let (phone_tx, mut old_phone_rx) = peer_channel();
        assert!(server.register_quic_sender(&id, Some(phone), phone_tx.clone()));
        let (replacement_tx, mut phone_rx) = peer_channel();
        assert!(server.register_quic_sender(&id, Some(phone), replacement_tx));
        server.unregister_quic_sender(&id, Some(phone), &phone_tx);
        assert!(phone_tx.closed.load(Ordering::Acquire));
        assert!(old_phone_rx.try_recv().is_none());
        assert!(server.send_to_peer(&id, "both endpoints"));
        assert_eq!(desktop_rx.try_recv().as_deref(), Some("both endpoints"));
        assert_eq!(phone_rx.try_recv().as_deref(), Some("both endpoints"));

        let mut message = SignalingMessage::new(
            MessageType::SfuChat,
            &id,
            serde_json::json!({"room_id":"test"}),
        );
        message.source_device = Some(phone);
        let raw = message.sign(&owner).to_json();
        // Rejection on the wrong stream must not poison replay state for the
        // correctly authenticated stream receiving the same signed frame.
        assert!(server
            .accept_signed(&raw, Some((&id, Some(desktop))))
            .is_none());
        assert!(server
            .accept_signed(&raw, Some(("another identity", Some(phone))))
            .is_none());
        assert!(server
            .accept_signed(&raw, Some((&id, Some(phone))))
            .is_some());
        assert!(server
            .accept_signed(&raw, Some((&id, Some(phone))))
            .is_none());
        let unsigned_device =
            SignalingMessage::new(MessageType::SfuChat, &id, serde_json::json!({})).sign(&owner);
        assert!(server
            .accept_signed(&unsigned_device.to_json(), Some((&id, Some(phone))))
            .is_none());
        server.unregister_quic_sender(&id, Some(desktop), &desktop_tx);
        assert!(server.send_to_peer(&id, "phone survives"));
        assert_eq!(phone_rx.try_recv().as_deref(), Some("phone survives"));
        assert!(desktop_rx.try_recv().is_none());
    }

    #[test]
    fn device_delivery_prefers_quic_per_endpoint_and_falls_back_independently() {
        let mut state = SignalingState::new();
        let desktop = DeviceId([1; 32]);
        let phone = DeviceId([2; 32]);
        let (desktop_quic, mut desktop_rx) = peer_channel();
        let (desktop_ws, mut unused_rx) = peer_channel();
        let (phone_dead, dead_rx) = peer_channel();
        let (phone_ws, mut phone_rx) = peer_channel();
        drop(dead_rx);
        state
            .quic_senders
            .register_device("owner".into(), desktop, desktop_quic)
            .unwrap();
        state
            .peer_sockets
            .register_device("owner".into(), desktop, desktop_ws)
            .unwrap();
        state
            .quic_senders
            .register_device("owner".into(), phone, phone_dead)
            .unwrap();
        state
            .peer_sockets
            .register_device("owner".into(), phone, phone_ws)
            .unwrap();
        assert!(state.send_to_target("owner", None, "opaque frame", false));
        assert_eq!(desktop_rx.try_recv().as_deref(), Some("opaque frame"));
        assert_eq!(phone_rx.try_recv().as_deref(), Some("opaque frame"));
        assert!(unused_rx.try_recv().is_none());
        assert!(state.send_to_target("owner", Some(phone), "phone only", false));
        assert_eq!(phone_rx.try_recv().as_deref(), Some("phone only"));
        assert!(desktop_rx.try_recv().is_none());
        assert!(!state.send_to_target("owner", Some(DeviceId([9; 32])), "absent", false));
        assert!(phone_rx.try_recv().is_none());
    }

    #[test]
    fn exact_legacy_endpoint_does_not_fan_out_to_devices() {
        let mut state = SignalingState::new();
        let (legacy, mut legacy_rx) = peer_channel();
        let (phone, mut phone_rx) = peer_channel();
        state.peer_sockets.insert("owner".into(), legacy);
        state
            .peer_sockets
            .register_device("owner".into(), DeviceId([2; 32]), phone)
            .unwrap();
        assert!(state.send_to_endpoint("owner", None, "legacy only", false));
        assert_eq!(legacy_rx.try_recv().as_deref(), Some("legacy only"));
        assert!(phone_rx.try_recv().is_none());
    }

    #[test]
    fn room_created_reply_cannot_trigger_sibling_voice_join() {
        let node = crate::identity::Identity::generate();
        let owner = crate::identity::Identity::generate();
        let server = SignalingServer::new(node.public_id());
        let phone = DeviceId([2; 32]);
        let desktop = DeviceId([1; 32]);
        let (phone_tx, mut phone_rx) = peer_channel();
        let (desktop_tx, mut desktop_rx) = peer_channel();
        let (legacy_tx, mut legacy_rx) = peer_channel();
        {
            let mut state = server.state.write();
            state
                .peer_sockets
                .register_device(owner.public_id(), phone, phone_tx)
                .unwrap();
            state
                .peer_sockets
                .register_device(owner.public_id(), desktop, desktop_tx)
                .unwrap();
            state.peer_sockets.insert(owner.public_id(), legacy_tx);
        }
        for device in [Some(phone), Some(desktop), None] {
            for denied in [false, true] {
                let mut request = SignalingMessage::new(
                    MessageType::SfuRoomCreate,
                    &owner.public_id(),
                    serde_json::json!({"room_id": "saved-room"}),
                );
                request.source_device = device;
                let request = request.sign(&owner);
                assert!(server.send_signed_reply(
                    &node,
                    &request,
                    MessageType::SfuRoomCreated,
                    serde_json::json!({"room_id": "saved-room", "denied": denied})
                ));
                let received = [
                    phone_rx.try_recv(),
                    desktop_rx.try_recv(),
                    legacy_rx.try_recv(),
                ];
                for (endpoint, raw) in [Some(phone), Some(desktop), None].into_iter().zip(received)
                {
                    if endpoint != device {
                        assert!(
                            raw.is_none(),
                            "sibling received a room creation acknowledgement"
                        );
                        continue;
                    }
                    let reply = SignalingMessage::from_json(&raw.unwrap()).unwrap();
                    assert_eq!(reply.target_device, device);
                    assert_eq!(reply.target.as_deref(), Some(owner.public_id().as_str()));
                    assert!(reply.verify());
                }
            }
        }
    }

    #[test]
    fn device_routes_resolve_identity_aliases_without_cross_device_delivery() {
        let owner = crate::identity::Identity::generate().public_id();
        let bare = owner.trim_end_matches('=');
        let device = DeviceId([1; 32]);
        let mut state = SignalingState::new();
        let (ws, mut ws_rx) = peer_channel();
        let (quic, mut quic_rx) = peer_channel();
        state
            .peer_sockets
            .register_device(owner.clone(), device, ws)
            .unwrap();
        state
            .quic_senders
            .register_device(bare.into(), device, quic)
            .unwrap();
        let alias = peer_id_alias_for(&owner).unwrap();
        state.peer_id_aliases.insert(alias.clone(), owner.clone());
        assert!(state.send_to_target(&alias, Some(device), "bootstrap", true));
        assert_eq!(ws_rx.try_recv().as_deref(), Some("bootstrap"));
        assert!(quic_rx.try_recv().is_none());
        assert!(state.send_to_target(bare, Some(device), "normal", false));
        assert_eq!(quic_rx.try_recv().as_deref(), Some("normal"));
        assert!(ws_rx.try_recv().is_none());
        state.remove_peer_socket(&owner);
        assert!(
            state.peer_id_aliases.contains_key(&alias),
            "device route still needs alias"
        );
    }

    #[test]
    fn addressed_frames_are_not_accepted_before_device_registration_is_supported() {
        let server = SignalingServer::new("supernode".into());
        let identity = crate::identity::Identity::generate();
        let mut message = SignalingMessage::new(
            MessageType::Ping,
            &identity.public_id(),
            serde_json::json!({}),
        );
        message.source_device = Some(DeviceId([1; 32]));
        let message = message.sign(&identity);
        assert!(message.verify());
        assert!(server.accept_signed(&message.to_json(), None).is_none());
    }

    // ── SignalingState ──────────────────────────────────────────────────────

    #[test]
    fn signaling_state_new_is_empty() {
        let s = SignalingState::new();
        assert!(s.peer_sockets.is_empty());
        assert_eq!(s.connected_count, 0);
    }

    // ── SignalingServer synchronous methods ─────────────────────────────────

    #[test]
    fn new_server_has_no_connected_peers() {
        let srv = SignalingServer::new("supernode-id".into());
        assert!(srv.connected_peer_ids().is_empty());
    }

    #[test]
    fn is_peer_connected_returns_false_for_unknown_peer() {
        let srv = SignalingServer::new("supernode-id".into());
        assert!(!srv.is_peer_connected("peer-x"));
    }

    #[test]
    fn send_to_peer_returns_false_for_unknown_peer() {
        let srv = SignalingServer::new("supernode-id".into());
        assert!(!srv.send_to_peer("peer-x", r#"{"type":"ping"}"#));
    }

    #[test]
    fn connected_peer_ids_returns_empty_for_fresh_server() {
        let srv = SignalingServer::new("supernode-id".into());
        let ids = srv.connected_peer_ids();
        assert!(ids.is_empty());
    }

    #[test]
    fn is_peer_connected_returns_true_after_manual_register() {
        let srv = SignalingServer::new("supernode-id".into());
        let (tx, _rx) = peer_channel();
        {
            let mut st = srv.state.write();
            st.peer_sockets.insert("peer-a".into(), tx);
            st.connected_count += 1;
        }
        assert!(srv.is_peer_connected("peer-a"));
        assert!(!srv.is_peer_connected("peer-b"));
    }

    #[test]
    fn send_to_peer_returns_true_while_channel_is_open() {
        let srv = SignalingServer::new("supernode-id".into());
        let (tx, mut rx) = peer_channel();
        {
            let mut st = srv.state.write();
            st.peer_sockets.insert("peer-a".into(), tx);
        }
        let ok = srv.send_to_peer("peer-a", r#"{"type":"ping"}"#);
        assert!(ok);
        // verify the message actually arrived
        let msg = rx.try_recv().expect("message should be in channel");
        assert_eq!(msg, r#"{"type":"ping"}"#);
    }

    #[test]
    fn send_to_peer_returns_false_after_receiver_dropped() {
        let srv = SignalingServer::new("supernode-id".into());
        let (tx, rx) = peer_channel();
        {
            let mut st = srv.state.write();
            st.peer_sockets.insert("peer-a".into(), tx);
        }
        drop(rx); // close the receiving end
        assert!(!srv.send_to_peer("peer-a", r#"{"type":"ping"}"#));
    }

    #[test]
    fn connected_peer_ids_lists_all_registered_peers() {
        let srv = SignalingServer::new("supernode-id".into());
        let (tx1, _rx1) = peer_channel();
        let (tx2, _rx2) = peer_channel();
        {
            let mut st = srv.state.write();
            st.peer_sockets.insert("peer-a".into(), tx1);
            st.peer_sockets.insert("peer-b".into(), tx2);
        }
        let mut ids = srv.connected_peer_ids();
        ids.sort();
        assert_eq!(ids, vec!["peer-a".to_string(), "peer-b".to_string()]);
    }

    /// Architecture: room broadcasts prefer QUIC signaling stream over WS so
    /// control traffic avoids TCP head-of-line blocking when a relay session exists.
    #[test]
    fn send_to_peer_prefers_quic_sender_over_websocket() {
        let srv = SignalingServer::new("supernode-id".into());
        let (quic_tx, mut quic_rx) = peer_channel();
        let (ws_tx, mut ws_rx) = peer_channel();
        {
            let mut st = srv.state.write();
            st.quic_senders.insert("peer-a".into(), quic_tx);
            st.peer_sockets.insert("peer-a".into(), ws_tx);
        }
        assert!(srv.send_to_peer("peer-a", r#"{"type":"ping"}"#));
        assert_eq!(
            quic_rx.try_recv().expect("delivered on QUIC path"),
            r#"{"type":"ping"}"#
        );
        assert!(
            ws_rx.try_recv().is_none(),
            "must not also fan out to WebSocket when QUIC succeeds"
        );
    }

    /// If the preferred QUIC channel is closed, fall back to WebSocket.
    #[test]
    fn send_to_peer_falls_back_to_ws_when_quic_closed() {
        let srv = SignalingServer::new("supernode-id".into());
        let (quic_tx, quic_rx) = peer_channel();
        let (ws_tx, mut ws_rx) = peer_channel();
        drop(quic_rx);
        {
            let mut st = srv.state.write();
            st.quic_senders.insert("peer-a".into(), quic_tx);
            st.peer_sockets.insert("peer-a".into(), ws_tx);
        }
        assert!(srv.send_to_peer("peer-a", r#"{"type":"ping"}"#));
        assert_eq!(ws_rx.try_recv().expect("WS fallback"), r#"{"type":"ping"}"#);
    }

    #[test]
    fn bootstrap_bypasses_stale_quic_sender_after_client_restart() {
        let server = SignalingServer::new("supernode-id".into());
        let padded = crate::identity::Identity::generate().public_id();
        let unpadded = padded.trim_end_matches('=');
        let (quic_tx, mut quic_rx) = peer_channel();
        let (ws_tx, mut ws_rx) = peer_channel();
        {
            let mut state = server.state.write();
            state.quic_senders.insert(unpadded.into(), quic_tx);
            state.peer_sockets.insert(padded.clone(), ws_tx);
        }
        let grant = r#"{"type":"relay_granted"}"#;
        assert!(server.send_bootstrap_to_peer(unpadded, grant));
        assert_eq!(ws_rx.try_recv().as_deref(), Some(grant));
        assert!(quic_rx.try_recv().is_none());
    }

    #[test]
    fn hello_proof_bypasses_stale_quic_sender_and_keeps_device_target() {
        let node = crate::identity::Identity::generate();
        let owner = crate::identity::Identity::generate();
        let server = SignalingServer::new(node.public_id());
        let device = DeviceId([1; 32]);
        let sibling = DeviceId([2; 32]);
        let (quic_tx, mut quic_rx) = peer_channel();
        let (ws_tx, mut ws_rx) = peer_channel();
        let (sibling_tx, mut sibling_rx) = peer_channel();
        {
            let mut state = server.state.write();
            state.device_routing_ready = true;
            state
                .quic_senders
                .register_device(owner.public_id(), device, quic_tx)
                .unwrap();
            state
                .peer_sockets
                .register_device(owner.public_id(), device, ws_tx)
                .unwrap();
            state
                .peer_sockets
                .register_device(owner.public_id(), sibling, sibling_tx)
                .unwrap();
        }
        let mut hello = SignalingMessage::new(
            MessageType::Hello,
            &owner.public_id(),
            serde_json::json!({"challenge": "c"}),
        );
        hello.source_device = Some(device);
        let hello = hello.sign(&owner);
        assert!(server.send_hello_proof(&node, &hello, serde_json::json!({"challenge": "c"})));
        let proof = SignalingMessage::from_json(&ws_rx.try_recv().unwrap()).unwrap();
        assert_eq!(proof.msg_type, MessageType::HelloProof);
        assert_eq!(proof.target_device, Some(device));
        assert!(proof.verify());
        assert!(
            quic_rx.try_recv().is_none(),
            "stale QUIC stream took the proof"
        );
        assert!(
            sibling_rx.try_recv().is_none(),
            "sibling received the proof"
        );
    }

    #[test]
    fn bootstrap_falls_back_to_quic_without_live_websocket() {
        let server = SignalingServer::new("supernode-id".into());
        let (quic_tx, mut quic_rx) = peer_channel();
        let (ws_tx, ws_rx) = peer_channel();
        drop(ws_rx);
        {
            let mut state = server.state.write();
            state.quic_senders.insert("peer-a".into(), quic_tx);
            state.peer_sockets.insert("peer-a".into(), ws_tx);
        }
        let grant = r#"{"type":"relay_granted"}"#;
        assert!(server.send_bootstrap_to_peer("peer-a", grant));
        assert_eq!(quic_rx.try_recv().as_deref(), Some(grant));
        assert!(!server.send_bootstrap_to_peer("unknown", grant));
    }

    /// A peer that stops draining is cut off at the byte ceiling rather than
    /// being allowed to grow the queue without bound. File payload is never
    /// dropped by a quota, so this counter is the only thing bounding memory.
    #[test]
    fn peer_queue_is_bounded_by_bytes() {
        let (tx, _rx) = peer_channel();
        let frame = "x".repeat(64 * 1024);
        let mut queued = 0usize;
        while tx.send(&frame) {
            queued += frame.len();
            assert!(
                queued <= PEER_QUEUE_MAX_BYTES,
                "queue grew past the ceiling: {queued}"
            );
        }
        assert!(
            queued > PEER_QUEUE_MAX_BYTES - 2 * frame.len(),
            "cut off far too early at {queued}"
        );
    }

    /// Draining releases the accounting, so a peer that keeps up can send far
    /// more than the ceiling in total.
    #[test]
    fn draining_frees_queue_budget() {
        let (tx, mut rx) = peer_channel();
        let frame = "y".repeat(1024 * 1024);
        for _ in 0..64 {
            assert!(tx.send(&frame), "steady drain must never hit the ceiling");
            assert!(rx.try_recv().is_some());
        }
    }

    #[test]
    fn identity_queue_budget_survives_reconnect_and_transport_changes() {
        let owner = crate::identity::Identity::generate().public_id();
        let mut state = SignalingState::new();
        let (old, old_rx) = peer_channel();
        let (replacement, mut replacement_rx) = peer_channel();
        state.bind_queue_budget(&owner, &old);
        state.bind_queue_budget(owner.trim_end_matches('='), &replacement);
        let half = "x".repeat(PEER_QUEUE_MAX_BYTES / 2);
        assert!(old.send(&half));
        assert!(replacement.send(&half));
        assert_eq!(replacement_rx.try_recv().as_deref(), Some(half.as_str()));
        // The disconnected writer's queued frames keep their reservation until
        // they are drained or dropped; a new transport cannot reset the limit.
        let (third, _third_rx) = peer_channel();
        state.bind_queue_budget(&owner, &third);
        assert!(!third.send(&"x".repeat(PEER_QUEUE_MAX_BYTES)));
        drop(old_rx);
        assert!(replacement.send(&"x".repeat(PEER_QUEUE_MAX_BYTES)));
        // A failed send must not leave a reservation behind.
        assert!(!old.send("closed"));
        assert!(replacement_rx.try_recv().is_some());
        assert_eq!(replacement.budget.read().load(Ordering::Acquire), 0);
    }

    #[test]
    fn identity_queue_budgets_are_isolated_and_expire() {
        let mut state = SignalingState::new();
        let (first, first_rx) = peer_channel();
        let (second, mut second_rx) = peer_channel();
        state.bind_queue_budget("first", &first);
        state.bind_queue_budget("second", &second);
        let full = "x".repeat(PEER_QUEUE_MAX_BYTES);
        assert!(first.send(&full));
        assert!(second.send(&full));
        drop(first);
        drop(first_rx);
        state.bind_queue_budget("second", &second);
        assert_eq!(state.queue_budgets.len(), 1);
        assert!(second_rx.try_recv().is_some());
        assert!(second.send(&full));
    }

    #[test]
    fn concurrent_device_sends_share_one_atomic_ceiling() {
        let mut state = SignalingState::new();
        let channels: Vec<_> = (0..8).map(|_| peer_channel()).collect();
        for (tx, _) in &channels {
            state.bind_queue_budget("owner", tx);
        }
        let admitted: usize = std::thread::scope(|scope| {
            let workers: Vec<_> = channels
                .iter()
                .map(|(tx, _)| {
                    scope.spawn(move || {
                        let frame = "x".repeat(64 * 1024);
                        let mut admitted = 0;
                        while tx.send(&frame) {
                            admitted += frame.len();
                        }
                        admitted
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("sender thread"))
                .sum()
        });
        assert_eq!(admitted, PEER_QUEUE_MAX_BYTES);
        let budget = channels[0].0.budget.read().clone();
        drop(channels);
        assert_eq!(budget.load(Ordering::Acquire), 0);
    }

    /// Overrunning the ceiling closes the peer out: `recv` reports
    /// end-of-stream so the writer task tears the transport down, rather than
    /// silently dropping a chunk nothing would ever retransmit.
    #[tokio::test]
    async fn queue_overflow_closes_the_peer() {
        let (tx, mut rx) = peer_channel();
        let frame = "z".repeat(64 * 1024);
        while tx.send(&frame) {}
        assert!(rx.recv().await.is_none(), "overflow must close the stream");
    }

    /// A stale socket parked under one padding variant must not hide a live
    /// one under another.
    #[test]
    fn send_to_peer_tries_remaining_key_variants_after_a_dead_socket() {
        let srv = SignalingServer::new("supernode-id".into());
        let padded = "AAAA=";
        let bare = "AAAA";
        let (dead_tx, dead_rx) = peer_channel();
        let (live_tx, mut live_rx) = peer_channel();
        drop(dead_rx);
        {
            let mut st = srv.state.write();
            st.peer_sockets.insert(padded.into(), dead_tx);
            st.peer_sockets.insert(bare.into(), live_tx);
        }
        assert!(srv.send_to_peer(padded, r#"{"type":"ping"}"#));
        assert_eq!(
            live_rx
                .try_recv()
                .expect("delivered on the bare-key socket"),
            r#"{"type":"ping"}"#
        );
    }

    /// The file limiter caps throughput without ever parking the connection
    /// long enough to stall the voice and control traffic sharing it.
    #[tokio::test(start_paused = true)]
    async fn file_limiter_paces_without_long_stalls() {
        let mut lim = FileFrameLimiter::new();
        let start = tokio::time::Instant::now();
        // Drain the burst allowance, then keep going well past it.
        for _ in 0..(FILE_FRAME_BURST as usize + 400) {
            let before = tokio::time::Instant::now();
            lim.admit().await;
            assert!(
                before.elapsed() <= std::time::Duration::from_millis(10),
                "single-frame wait must stay in milliseconds, was {:?}",
                before.elapsed()
            );
        }
        // 800 frames with a 400 burst leaves 400 to pace at 200/s => ~2 s.
        let elapsed = start.elapsed();
        assert!(
            elapsed >= std::time::Duration::from_millis(1_800),
            "rate ceiling not enforced: {elapsed:?}"
        );
    }

    /// accept_signed: unsigned / malformed frames are dropped (security).
    #[test]
    fn accept_signed_rejects_unsigned_and_malformed() {
        let srv = SignalingServer::new("supernode-id".into());
        assert!(srv.accept_signed("not-json", None).is_none());
        assert!(srv
            .accept_signed(
                r#"{"type":"ping","sender":"x","timestamp":1.0,"v":2}"#,
                None
            )
            .is_none());
    }

    /// accept_signed: valid signed fresh message is accepted once; replay denied.
    #[test]
    fn accept_signed_accepts_fresh_and_rejects_replay() {
        use crate::identity::Identity;
        use crate::protocol::{MessageType, SignalingMessage};

        let srv = SignalingServer::new("supernode-id".into());
        let id = Identity::generate();
        let msg = SignalingMessage::new(MessageType::Ping, &id.public_id(), serde_json::json!({}))
            .sign(&id);
        let raw = msg.to_json();

        let first = srv
            .accept_signed(&raw, None)
            .expect("fresh signed frame must be accepted");
        assert_eq!(first.msg_type, MessageType::Ping);

        // Same signature within the freshness window is a replay.
        assert!(
            srv.accept_signed(&raw, None).is_none(),
            "replay of the same signed frame must be dropped"
        );
    }

    #[test]
    fn file_payload_frames_are_not_on_the_control_budget() {
        // The chunk stream and its COMPLETE ride the large file budget.
        assert!(is_bulk_file_data(MessageType::FileTransferChunk));
        assert!(is_bulk_file_data(MessageType::FileTransferComplete));
        assert!(is_bulk_file_data(MessageType::SfuFileChunk));
        assert!(is_bulk_file_data(MessageType::SfuFileComplete));

        // Control frames stay metered at 60 / 10 s.
        assert!(!is_bulk_file_data(MessageType::FileTransferOffer));
        assert!(!is_bulk_file_data(MessageType::FileTransferAccept));
        assert!(!is_bulk_file_data(MessageType::SfuFileOffer));
        assert!(!is_bulk_file_data(MessageType::SfuFileRequest));
        assert!(!is_bulk_file_data(MessageType::ChatMessage));
    }

    // ── Target resolution across identity spellings ─────────────────────────

    /// A 32-byte key and the two spellings a peer is addressed by.
    fn spellings(seed: u8) -> (String, String) {
        let key = [seed; 32];
        let public_id = normalize_public_id(&crate::crypto::b64url_encode(&key));
        (public_id, derive_peer_id(&key))
    }

    /// The regression this exists for. The phone and the desktop each addressed
    /// the other by hex `peer_id` on the relay path; the socket table is keyed
    /// by the base64url `public_id` the peer signed as, so the supernode logged
    /// "not connected" and dropped the envelope while the peer sat connected.
    /// Nothing told the sender, so it simply retried forever.
    #[test]
    fn a_hex_peer_id_target_reaches_a_peer_registered_by_public_id() {
        let (public_id, hex_peer_id) = spellings(7);
        assert_ne!(public_id, hex_peer_id);

        let mut st = SignalingState::new();
        let (tx, mut rx) = peer_channel();
        st.peer_sockets.insert(public_id.clone(), tx);
        st.peer_id_aliases
            .insert(hex_peer_id.clone(), public_id.clone());

        let found = st
            .socket_for_target(&hex_peer_id)
            .expect("the hex spelling must resolve to the same peer");
        assert!(found.send(r#"{"type":"ping"}"#));
        assert!(rx.try_recv().is_some());
    }

    /// The relay lookup used to bypass `identity_key_variants` entirely, so it
    /// was intolerant of padding as well as of the hex form.
    #[test]
    fn an_unpadded_target_reaches_a_padded_registration() {
        let (public_id, _) = spellings(9);
        let bare = public_id.trim_end_matches('=').to_owned();
        assert_ne!(bare, public_id);

        let mut st = SignalingState::new();
        let (tx, _rx) = peer_channel();
        st.peer_sockets.insert(public_id, tx);

        assert!(
            st.socket_for_target(&bare).is_some(),
            "padding must not decide whether a peer is reachable"
        );
    }

    /// An unknown target still resolves to nothing - the resolver widens which
    /// spellings match one identity, it does not make routing promiscuous.
    #[test]
    fn an_unknown_target_still_resolves_to_nothing() {
        let (public_id, _) = spellings(11);
        let (other_public_id, other_hex) = spellings(12);

        let mut st = SignalingState::new();
        let (tx, _rx) = peer_channel();
        st.peer_sockets.insert(public_id, tx);

        assert!(st.socket_for_target(&other_public_id).is_none());
        assert!(st.socket_for_target(&other_hex).is_none());
    }

    /// The alias is derived from the sender the message was signed as, never
    /// read from the payload. HELLO does carry a `peer_id` field, but trusting
    /// it would let any peer claim the alias of an identity it does not hold
    /// and be handed that peer's relayed traffic.
    #[test]
    fn the_alias_is_derived_from_the_signed_sender() {
        let (public_id, hex_peer_id) = spellings(13);
        assert_eq!(
            peer_id_alias_for(&public_id).as_deref(),
            Some(&*hex_peer_id)
        );

        // A different identity derives a different alias, so one peer
        // registering cannot shadow another.
        let (other_public_id, other_hex) = spellings(14);
        assert_eq!(
            peer_id_alias_for(&other_public_id).as_deref(),
            Some(&*other_hex)
        );
        assert_ne!(hex_peer_id, other_hex);
    }

    /// Anything that is not a 32-byte key has no alias, rather than a
    /// derivation over whatever bytes it happened to decode to.
    #[test]
    fn a_malformed_sender_has_no_alias() {
        assert!(peer_id_alias_for("").is_none());
        assert!(peer_id_alias_for("not-base64!!").is_none());
        assert!(
            peer_id_alias_for(&crate::crypto::b64url_encode(&[1u8; 16])).is_none(),
            "a short key must not produce an alias"
        );
    }

    /// An alias outliving its socket would leave the resolver handing back a
    /// key that resolves to nothing.
    #[test]
    fn dropping_a_peer_drops_its_alias() {
        let (public_id, hex_peer_id) = spellings(15);
        let mut st = SignalingState::new();
        let (tx, _rx) = peer_channel();
        st.peer_sockets.insert(public_id.clone(), tx);
        st.peer_id_aliases
            .insert(hex_peer_id.clone(), public_id.clone());

        st.remove_peer_socket(&public_id);

        assert!(st.peer_sockets.is_empty());
        assert!(
            st.peer_id_aliases.is_empty(),
            "the alias must not outlive the socket"
        );
        assert!(st.socket_for_target(&hex_peer_id).is_none());
    }

    /// One peer reconnecting must not strip the alias of another.
    #[test]
    fn dropping_one_peer_leaves_another_alias_intact() {
        let (a_pub, a_hex) = spellings(20);
        let (b_pub, b_hex) = spellings(21);
        let mut st = SignalingState::new();
        let (a_tx, _a_rx) = peer_channel();
        let (b_tx, _b_rx) = peer_channel();
        st.peer_sockets.insert(a_pub.clone(), a_tx);
        st.peer_sockets.insert(b_pub.clone(), b_tx);
        st.peer_id_aliases.insert(a_hex.clone(), a_pub.clone());
        st.peer_id_aliases.insert(b_hex.clone(), b_pub.clone());

        st.remove_peer_socket(&a_pub);

        assert!(st.socket_for_target(&a_hex).is_none());
        assert!(
            st.socket_for_target(&b_hex).is_some(),
            "one peer leaving must not unroute another"
        );
    }
}
