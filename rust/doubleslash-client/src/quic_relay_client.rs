//! Native Rust QUIC relay client (slim).
//!
//! Connects to a supernode's QUIC relay listener over mTLS using the
//! caller's Ed25519 identity. The relay grants access based on the
//! certificate CN (peer_id) — no explicit ticket payload is sent on the
//! wire; the ticket is validated client-side only (expiry / host / port).
//!
//! This client is used by:
//!   * [`crate::web_app_client`] — to open a bidirectional QUIC stream
//!     tagged `web.host.app.v1` and fetch in-app portal assets.
//!   * Room voice (`room.audio.sfu`) — to send/receive Opus frames as
//!     unreliable QUIC datagrams instead of base64/JSON over the WebSocket
//!     signaling channel. Datagrams avoid TCP head-of-line blocking, which
//!     is the dominant source of room-audio latency on the WS path. The
//!     frames stay **end-to-end signed** (the datagram carries the same
//!     signed `SfuAudio` JSON the WS path sends), so the receiver verifies
//!     the sender's Ed25519 signature exactly as before — the supernode
//!     remains a dumb forwarder that cannot forge a member's voice.
//!
//! Wire format reused for relay command stream draining (best-effort,
//! discarded): supernode pushes length-prefixed JSON frames via
//! `conn.open_uni()` (welcome, peer_joined, peer_left, relay_punch).
//! See `rust/doubleslash-supernode/src/wire.rs::encode_relay_cmd`.
//!
//! Room-audio datagram wire shape (sent by us → relay → fanned to members):
//!   * outbound: `[BROADCAST_INDEX][ROOM_AUDIO_TAG][signed SfuAudio JSON]`
//!   * inbound (forwarded by relay): `[sender_index][ROOM_AUDIO_TAG][signed
//!     SfuAudio JSON]`. We ignore `sender_index` — the signed JSON is
//!     self-describing (`msg.sender`) — and hand the JSON to the connection
//!     manager, which verifies + dispatches it on the normal inbound path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context};
use bytes::Bytes;
use doubleslash_features::channel_frame::{
    GAME_RELAY_TAG, RELAY_SIGNAL_STREAM_MAGIC, ROOM_AUDIO_TAG, ROOM_VIDEO_TAG,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use tokio::sync::mpsc;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

/// Max time we'll wait for the mTLS handshake to complete.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-relay-cmd frame size sanity cap (matches supernode wire).
const RELAY_CMD_MAX_FRAME: usize = 64 * 1024;

/// Per reliable-signaling-frame size cap (matches the supernode side).
const SIGNAL_MAX_FRAME: usize = 262_144;

/// Bound on queued outbound signaling frames before `send_signaling` reports
/// back-pressure (and the caller falls back to WebSocket).
const SIGNAL_OUT_CAPACITY: usize = 512;

/// How long file bytes stay off the shared uplink after a voice frame is sent.
///
/// Opus DTX sends nothing in a quiet stretch, so this is the whole tail. It
/// matches the voice-activity release (300 ms): a breath between words does
/// not refill the socket before the next word, and a real pause lets the
/// transfer continue.
pub const VOICE_FILE_HOLD: Duration = Duration::from_millis(300);

/// Wall-clock length of the room-voice WebSocket cooldown (150 frames × 20 ms).
pub const VOICE_WS_COOLDOWN: Duration = Duration::from_millis(3_000);

/// How often a parked file writer rechecks [`VoiceUplinkHold`].
const VOICE_HOLD_POLL: Duration = Duration::from_millis(20);

/// Shared "voice is using this uplink" flag for every QUIC writer this process owns.
///
/// File chunks are reliable stream bytes on the same congestion window and UDP
/// socket as voice datagrams. Quinn will not recall bytes it has already
/// handed to the kernel, and `send_datagram` does not fail when that window
/// is full. The writers stop pulling file frames while this is held, so those
/// frames stay in their channels instead of joining the socket.
pub struct VoiceUplinkHold {
    /// Monotonic millis until which file bytes stay off the wire. 0 is clear.
    until_ms: std::sync::atomic::AtomicU64,
    /// Room voice is on the WebSocket because relay datagrams failed.
    /// Ordered file payloads must not join that socket.
    ws_cooldown: AtomicBool,
}

impl VoiceUplinkHold {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            until_ms: std::sync::atomic::AtomicU64::new(0),
            ws_cooldown: AtomicBool::new(false),
        })
    }

    /// A voice frame is going out. Keep file bytes off the wire through the tail.
    pub fn note_voice(&self) {
        self.extend(VOICE_FILE_HOLD);
    }

    /// Room voice moved onto the WebSocket. Cover that window, and keep file
    /// payloads off the socket until [`Self::set_ws_cooldown`]`(false)`.
    pub fn set_ws_cooldown(&self, active: bool) {
        self.ws_cooldown.store(active, Ordering::Release);
        if active {
            self.extend(VOICE_WS_COOLDOWN);
        }
    }

    pub fn extend(&self, hold: Duration) {
        let until = mono_ms().saturating_add(u64::try_from(hold.as_millis()).unwrap_or(u64::MAX));
        self.until_ms.fetch_max(until, Ordering::Release);
    }

    /// Reliable writers and the file pump: do not put another file byte on the path.
    pub fn blocks_file_wire(&self) -> bool {
        let until = self.until_ms.load(Ordering::Acquire);
        until > mono_ms()
    }

    /// Ordered file payloads stay off the WebSocket while voice owns the
    /// uplink or while room voice is still on that socket.
    pub fn blocks_file_on_websocket(&self) -> bool {
        self.ws_cooldown.load(Ordering::Acquire) || self.blocks_file_wire()
    }

    /// Drop the wire deadline. The WebSocket cooldown flag is left as it is.
    #[cfg(test)]
    pub fn release_wire(&self) {
        self.until_ms.store(0, Ordering::Release);
    }

    /// Drop the wire deadline and the WebSocket cooldown flag.
    #[cfg(test)]
    pub fn release(&self) {
        self.release_wire();
        self.ws_cooldown.store(false, Ordering::Release);
    }
}

fn mono_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Chunk and COMPLETE frames. Offers and chat are small and stay writable.
///
/// The match is the JSON `"type"` token. A quote cannot appear inside the
/// base64 chunk body, so the token is the real type field.
pub(crate) fn is_bulk_file_frame(bytes: &[u8]) -> bool {
    const KEY: &[u8] = b"\"type\":\"";
    let mut rest = bytes;
    while let Some(pos) = find_bytes(rest, KEY) {
        let after = &rest[pos + KEY.len()..];
        if after.starts_with(b"file_transfer_chunk\"")
            || after.starts_with(b"file_transfer_complete\"")
            || after.starts_with(b"sfu_file_chunk\"")
            || after.starts_with(b"sfu_file_complete\"")
        {
            return true;
        }
        rest = &rest[pos + 1..];
    }
    false
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len())
        .position(|window| window == needle)
}

/// Next frame the reliable writer may put on the wire.
///
/// A bulk file frame is held back, and left as the only pulled frame, while
/// [`VoiceUplinkHold::blocks_file_wire`] is set. Everything still queued stays
/// in `rx`. Chat and control already at the head are returned so they are not
/// stuck behind a file frame that is waiting.
pub(crate) async fn next_uplink_frame(
    rx: &mut mpsc::Receiver<Vec<u8>>,
    deferred: &mut Option<Vec<u8>>,
    hold: &VoiceUplinkHold,
) -> Option<Vec<u8>> {
    loop {
        let frame = if let Some(frame) = deferred.take() {
            frame
        } else {
            rx.recv().await?
        };
        if hold.blocks_file_wire() && is_bulk_file_frame(&frame) {
            *deferred = Some(frame);
            tokio::time::sleep(VOICE_HOLD_POLL).await;
            continue;
        }
        return Some(frame);
    }
}

/// Signed signaling JSON received over a QUIC relay, tagged with the hosting
/// supernode's identity pubkey so the connection manager can attribute room
/// broadcasts correctly when multiple supernodes are connected.
#[derive(Debug)]
pub struct RelaySignalingInbound {
    pub supernode_id: String,
    pub json: Vec<u8>,
}

/// Opaque `game.relay.v1` payload received over a QUIC relay (portal games).
#[derive(Debug, Clone)]
pub struct RelayGameInbound {
    pub supernode_id: String,
    pub payload: Vec<u8>,
}

/// Arrival time stays local. The manager sheds stale datagrams after stalls.
pub type TimedDatagram<T> = (std::time::Instant, T);

/// Where a relay connection delivers each kind of inbound traffic.
///
/// Grouped rather than passed as loose parameters because they are one
/// cohesive thing — the caller's inbound routing table — and because each
/// optional channel independently enables a feature: leaving `video` as `None`
/// disables inbound room video without touching audio or chat.
pub struct RelayInboundSinks {
    /// Signed signaling frames (room chat/file broadcasts).
    pub signaling: mpsc::Sender<RelaySignalingInbound>,
    /// Voice must not consume reliable queue slots or wait for file frames.
    pub voice: mpsc::Sender<TimedDatagram<RelaySignalingInbound>>,
    /// Opaque `game.relay.v1` payloads for in-app portal games.
    pub game: Option<mpsc::Sender<TimedDatagram<RelayGameInbound>>>,
    /// `room.video.sfu` fragments, pre-reassembly.
    pub video: Option<mpsc::Sender<TimedDatagram<RelayVideoInbound>>>,
    /// `room.audio.content.sfu` frames — system/application audio that
    /// accompanies video, kept separate from the voice lane.
    pub content_audio: Option<mpsc::Sender<TimedDatagram<RelayContentAudioInbound>>>,
}

/// One `room.audio.content.sfu` frame received over a QUIC relay.
///
/// Whole frames rather than fragments: one Opus frame always fits a datagram,
/// so unlike video there is nothing to reassemble. Verification and unsealing
/// happen in the connection manager, which owns the keys.
#[derive(Debug, Clone)]
pub struct RelayContentAudioInbound {
    pub supernode_id: String,
    pub frame: Vec<u8>,
}

/// One `room.video.sfu` fragment received over a QUIC relay.
///
/// Carries a single fragment rather than a whole frame: reassembly, signature
/// verification, and unsealing all happen in the connection manager, which owns
/// the per-sender reassembly state.
#[derive(Debug, Clone)]
pub struct RelayVideoInbound {
    pub supernode_id: String,
    pub fragment: Vec<u8>,
}

/// Datagram target index meaning "broadcast to all room members"
/// (mirrors `doubleslash-supernode` `wire::BROADCAST_INDEX`).
const BROADCAST_INDEX: u8 = 0xFF;

/// A live QUIC connection to a supernode's relay listener.
///
/// Holds a [`quinn::Connection`] handle plus a `shutdown` notifier that
/// stops the background drain task on drop / explicit close.
pub struct QuicRelayClient {
    supernode_id: String,
    relay_host: String,
    relay_port: u16,
    connection: Connection,
    shutdown: Arc<Notify>,
    /// Outbound queue for the reliable signaling stream (`room.chat.v1` /
    /// `room.file.v1`). `None` if the stream could not be opened or this is a
    /// portal-only guest (signaling withheld server-side) — callers then fall
    /// back to the WebSocket path. Bounded so a stalled stream surfaces as
    /// back-pressure rather than unbounded growth.
    signal_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// Cleared when the signaling writer task exits so `send_signaling`
    /// returns false (WS fallback) instead of queueing into a dead channel.
    signal_live: Arc<AtomicBool>,
    /// Portal-only guest grant: no room chat/file/audio over this relay.
    portal_only: bool,
}

impl std::fmt::Debug for QuicRelayClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicRelayClient")
            .field("supernode_id", &self.supernode_id)
            .field("relay_host", &self.relay_host)
            .field("relay_port", &self.relay_port)
            .field("alive", &self.connection.close_reason().is_none())
            .field("portal_only", &self.portal_only)
            .field("signal_live", &self.signal_live.load(Ordering::Relaxed))
            .finish()
    }
}

impl QuicRelayClient {
    /// Connect to `host:port` over the supplied `endpoint`. The endpoint
    /// must already be configured with the caller's Ed25519 client cert
    /// (see [`crate::quic_tls::make_quic_endpoint`]) — that cert's CN is
    /// what the supernode authorises against its `allowed` set.
    ///
    /// `supernode_id` is the supernode's identity pubkey (peer_id); kept
    /// here so callers can identify the relay later without re-parsing
    /// the cert.
    /// `sinks` routes inbound traffic (see [`RelayInboundSinks`]). Signaling
    /// frames — `SfuAudio` extracted from inbound `room.audio.sfu` datagrams,
    /// plus `room.chat.v1` / `room.file.v1` broadcasts on the reliable stream —
    /// each carry the hosting supernode's identity pubkey. The connection
    /// manager owns the receivers and re-injects signaling frames on its normal
    /// inbound path (signature verification + freshness + replay + quota +
    /// dispatch).
    ///
    /// `portal_only`: guest grant — portal streams only. Do **not** open the
    /// reliable signaling stream (the supernode drops it server-side); room
    /// chat/file must use WebSocket until a full-access ticket arrives.
    ///
    /// `voice_hold` is the process-wide uplink yield. The signaling writer
    /// leaves file chunks in the queue while voice frames are going out.
    pub async fn connect(
        endpoint: &Endpoint,
        supernode_id: impl Into<String>,
        host: &str,
        port: u16,
        sinks: RelayInboundSinks,
        portal_only: bool,
        voice_hold: Arc<VoiceUplinkHold>,
    ) -> anyhow::Result<Self> {
        let reinject_tx = sinks.signaling.clone();
        let supernode_id = supernode_id.into();
        let addr = crate::quic_tls::quic_socket_addr(host, port)
            .with_context(|| format!("invalid relay address {host}:{port}"))?;

        // `server_name` is arbitrary for self-signed certs; the supernode
        // does not validate it. We use a fixed string for clarity.
        let connecting = endpoint
            .connect(addr, "doubleslash")
            .with_context(|| format!("relay endpoint.connect({addr}) failed"))?;

        let connection = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
            .await
            .map_err(|_| anyhow!("relay handshake to {addr} timed out"))?
            .with_context(|| format!("relay handshake to {addr} failed"))?;

        info!(
            "[relay] connected to {}:{} (supernode {}{})",
            host,
            port,
            &supernode_id[..12.min(supernode_id.len())],
            if portal_only { ", portal-only" } else { "" }
        );

        let shutdown = Arc::new(Notify::new());

        // Reliable signaling stream — carries `room.chat.v1` / `room.file.v1`
        // broadcasts both directions. Portal-only guests must not open it:
        // the supernode drops the stream without hooking it, while a live
        // `signal_tx` would make `send_signaling` report success and skip
        // WebSocket fallback — silent room-chat loss.
        let signal_live = Arc::new(AtomicBool::new(false));
        let signal_tx = if portal_only {
            drop(voice_hold);
            debug!(
                "[relay {}] portal-only — room chat/file via WS until full access",
                &supernode_id[..12.min(supernode_id.len())]
            );
            None
        } else {
            match tokio::time::timeout(
                crate::quic_tls::SIGNAL_PROGRESS_TIMEOUT,
                connection.open_bi(),
            )
            .await
            {
                Ok(Ok((send, recv))) => {
                    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(SIGNAL_OUT_CAPACITY);
                    let shutdown_sig = shutdown.clone();
                    let sn_id_sig = supernode_id.clone();
                    let live = signal_live.clone();
                    let hold = voice_hold.clone();
                    live.store(true, Ordering::Release);
                    tokio::spawn(async move {
                        run_signaling_stream(
                            send,
                            recv,
                            out_rx,
                            reinject_tx,
                            shutdown_sig,
                            sn_id_sig,
                            hold,
                        )
                        .await;
                        live.store(false, Ordering::Release);
                    });
                    Some(out_tx)
                }
                Ok(Err(_)) | Err(_) => {
                    warn!("[relay] could not open signaling stream; using WS for room chat/file");
                    None
                }
            }
        };

        // Spawn readers only after the final await so cancelling a dial
        // cannot leave detached tasks holding a live connection.
        // Background drain — keeps the recv side moving so quinn doesn't
        // stall and the supernode's bookkeeping (welcome, peer_joined,
        // ...) doesn't pile up. We don't act on the messages here; the
        // bookkeeping needed for `web.host.app.v1` fetches is none.
        let conn_drain = connection.clone();
        let shutdown_drain = shutdown.clone();
        let sn_short = supernode_id[..12.min(supernode_id.len())].to_owned();
        tokio::spawn(async move {
            drain_relay_commands(conn_drain, shutdown_drain, sn_short).await;
        });

        // Datagram receive loop — `room.audio.sfu` → signaling reinject;
        // `game.relay.v1` → portal game queue. Portal-only guests have
        // datagrams dropped server-side; the loop is cheap and still useful
        // after mid-connection promotion without reconnect.
        let conn_dgram = connection.clone();
        let shutdown_dgram = shutdown.clone();
        let sn_id_dgram = supernode_id.clone();
        let sn_short_dgram = supernode_id[..12.min(supernode_id.len())].to_owned();
        tokio::spawn(async move {
            recv_room_datagrams(
                conn_dgram,
                shutdown_dgram,
                sinks,
                sn_id_dgram,
                sn_short_dgram,
            )
            .await;
        });

        Ok(Self {
            supernode_id,
            relay_host: host.to_owned(),
            relay_port: port,
            connection,
            shutdown,
            signal_tx,
            signal_live,
            portal_only,
        })
    }

    /// Underlying connection handle (cheap clone). Used by feature
    /// clients (e.g. [`crate::web_app_client`]) to open new bidi
    /// streams.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Identity pubkey of the supernode this relay is hosted on.
    pub fn supernode_id(&self) -> &str {
        &self.supernode_id
    }

    pub fn relay_host(&self) -> &str {
        &self.relay_host
    }

    pub fn relay_port(&self) -> u16 {
        self.relay_port
    }

    /// True while quinn has not surfaced a close reason.
    pub fn is_alive(&self) -> bool {
        self.connection.close_reason().is_none()
    }

    /// UDP datagrams received on this connection so far, acknowledgements and
    /// keep-alives included.
    ///
    /// A connection that is still open may have been stranded by a network
    /// change, and quinn will not say so before its idle timeout. Comparing
    /// this count across the move shows whether the node answered on the new
    /// path.
    pub fn datagrams_received(&self) -> u64 {
        self.connection.stats().udp_rx.datagrams
    }

    /// Reliable room chat/file stream is open and accepting frames.
    ///
    /// Distinct from [`is_alive`]: the QUIC connection can still be up after
    /// the signaling writer has exited, and portal-only grants never open it.
    pub fn signaling_usable(&self) -> bool {
        !self.portal_only
            && self.is_alive()
            && self.signal_live.load(Ordering::Acquire)
            && self.signal_tx.is_some()
    }

    /// Portal-only guest grant (no room chat/file/audio over this relay).
    pub fn is_portal_only(&self) -> bool {
        self.portal_only
    }

    /// Send a signed `SfuAudio` JSON frame as a broadcast room-audio datagram.
    ///
    /// Builds `[BROADCAST_INDEX][ROOM_AUDIO_TAG][signed_json]` and hands it to
    /// quinn as an unreliable datagram. Returns `false` if the connection is
    /// gone or the frame exceeds the negotiated datagram size — the caller
    /// then falls back to the WebSocket SFU path so audio is never dropped
    /// solely because the relay datagram couldn't be sent.
    pub fn send_room_audio(&self, signed_json: &[u8]) -> bool {
        self.send_broadcast_tagged(ROOM_AUDIO_TAG, signed_json)
    }

    /// Send an opaque `game.relay.v1` payload as a broadcast relay datagram.
    ///
    /// Builds `[BROADCAST_INDEX][GAME_RELAY_TAG][payload]`. The supernode fans
    /// the frame to peers in the sender's active portal game session.
    pub fn send_game_relay(&self, payload: &[u8]) -> bool {
        self.send_broadcast_tagged(GAME_RELAY_TAG, payload)
    }

    /// Send one video fragment as a broadcast room-video datagram.
    ///
    /// Builds `[BROADCAST_INDEX][ROOM_VIDEO_TAG][fragment]`. Unlike
    /// [`send_room_audio`](Self::send_room_audio) the payload is the lean
    /// binary fragment from [`crate::video::fragment`], not signed JSON — the
    /// supernode forwards it opaquely without parsing.
    ///
    /// There is no WebSocket fallback for video. Returning `false` means this
    /// fragment is simply lost, which also loses the whole frame it belongs to;
    /// that is the intended trade, since a video frame that arrives late is
    /// worth less than the head-of-line blocking a reliable retry would cost.
    pub fn send_room_video(&self, fragment: &[u8]) -> bool {
        self.send_broadcast_tagged(ROOM_VIDEO_TAG, fragment)
    }

    /// Send one room content-audio frame for opaque SFU fan-out.
    ///
    /// Like room video and unlike room *voice*, there is no WebSocket
    /// fallback: this stream exists to be synchronised with video, and a frame
    /// that arrives late through a reliable retry is worse than one that never
    /// arrives — it would drag the whole timeline with it.
    pub fn send_room_content_audio(&self, frame: &[u8]) -> bool {
        self.send_broadcast_tagged(
            doubleslash_features::channel_frame::ROOM_CONTENT_AUDIO_TAG,
            frame,
        )
    }

    /// Usable fragment payload for room video, after the relay's index and tag
    /// bytes.
    ///
    /// Capped at [`PORTABLE_MAX_DATAGRAM`](crate::video::PORTABLE_MAX_DATAGRAM)
    /// even when this connection could carry more: the supernode forwards each
    /// fragment unchanged to every member, and a member whose path never grew
    /// past the QUIC floor cannot receive anything bigger.
    pub fn max_video_fragment_len(&self) -> usize {
        // `send_broadcast_tagged` prepends BROADCAST_INDEX + tag.
        self.connection
            .max_datagram_size()
            .unwrap_or(crate::video::PORTABLE_MAX_DATAGRAM)
            .min(crate::video::PORTABLE_MAX_DATAGRAM)
            .saturating_sub(2)
    }

    fn send_broadcast_tagged(&self, tag: u8, payload: &[u8]) -> bool {
        if self.connection.close_reason().is_some() {
            return false;
        }
        if let Some(max) = self.connection.max_datagram_size() {
            if payload.len() + 2 > max {
                debug!(
                    "[relay] frame {}B (tag={:#04x}) exceeds datagram max {}B",
                    payload.len() + 2,
                    tag,
                    max
                );
                return false;
            }
        }
        let mut buf = Vec::with_capacity(2 + payload.len());
        buf.push(BROADCAST_INDEX);
        buf.push(tag);
        buf.extend_from_slice(payload);
        self.connection.send_datagram(Bytes::from(buf)).is_ok()
    }

    /// Queue a signed signaling frame (`room.chat.v1` / `room.file.v1` JSON)
    /// for delivery over the reliable signaling stream. Returns `false` if the
    /// stream was never opened, is portal-only, the writer task has exited, the
    /// connection is gone, or the outbound queue is full — the caller then falls
    /// back to the WebSocket path so a frame is never dropped solely because the
    /// QUIC stream is unavailable/backed up.
    pub fn send_signaling(&self, json: &[u8]) -> bool {
        if self.portal_only {
            return false;
        }
        if self.connection.close_reason().is_some() {
            return false;
        }
        if !self.signal_live.load(Ordering::Acquire) {
            return false;
        }
        if json.len() > SIGNAL_MAX_FRAME {
            return false;
        }
        match &self.signal_tx {
            Some(tx) => tx.try_send(json.to_vec()).is_ok(),
            None => false,
        }
    }

    /// Gracefully close the relay connection and stop the drain task.
    pub fn close(&self) {
        self.connection.close(0u32.into(), b"client_shutdown");
        self.shutdown.notify_waiters();
    }
}

impl Drop for QuicRelayClient {
    fn drop(&mut self) {
        // close_reason is cheap and idempotent. Always notify the drain
        // task so the tokio::spawn handle becomes joinable.
        if self.connection.close_reason().is_none() {
            self.connection.close(0u32.into(), b"dropped");
        }
        self.shutdown.notify_waiters();
    }
}

/// Best-effort consumer of the supernode's relay command stream.
/// We don't currently route these events anywhere (no SFU in native
/// client yet); the loop's sole purpose is to keep the recv buffer
/// drained so quinn doesn't apply backpressure.
async fn drain_relay_commands(conn: Connection, shutdown: Arc<Notify>, sn_short: String) {
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            accept = conn.accept_uni() => {
                match accept {
                    Ok(mut recv) => {
                        // Length-prefixed: 4-byte BE length + JSON. We
                        // cap the frame size to avoid runaway allocations.
                        let mut len_buf = [0u8; 4];
                        if recv.read_exact(&mut len_buf).await.is_err() {
                            continue;
                        }
                        let len = u32::from_be_bytes(len_buf) as usize;
                        if len == 0 || len > RELAY_CMD_MAX_FRAME {
                            warn!(
                                "[relay {}] bad cmd frame len={} — dropping stream",
                                sn_short, len
                            );
                            continue;
                        }
                        let mut body = vec![0u8; len];
                        if recv.read_exact(&mut body).await.is_err() {
                            continue;
                        }
                        debug!(
                            "[relay {}] cmd ({} bytes) drained",
                            sn_short,
                            body.len()
                        );
                    }
                    Err(quinn::ConnectionError::ApplicationClosed(_))
                    | Err(quinn::ConnectionError::LocallyClosed) => break,
                    Err(e) => {
                        debug!("[relay {}] accept_uni ended: {}", sn_short, e);
                        break;
                    }
                }
            }
        }
    }
    debug!("[relay {}] drain task exiting", sn_short);
}

/// Receive forwarded relay datagrams: room-audio JSON → signaling reinject;
/// game-relay opaque payloads → portal queue.
async fn recv_room_datagrams(
    conn: Connection,
    shutdown: Arc<Notify>,
    sinks: RelayInboundSinks,
    supernode_id: String,
    sn_short: String,
) {
    let RelayInboundSinks {
        voice,
        game,
        video,
        content_audio,
        ..
    } = sinks;
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            dgram = conn.read_datagram() => {
                match dgram {
                    Ok(data) => {
                        // [sender_index:1][tag:1][payload…]
                        if data.len() < 2 {
                            continue;
                        }
                        let tag = data[1];
                        let body = &data[2..];
                        if body.is_empty() {
                            continue;
                        }
                        let now = std::time::Instant::now();
                        // A full datagram queue drops this packet only. Never stall
                        // the shared receive loop or tear down another media lane.
                        match tag {
                            ROOM_AUDIO_TAG => {
                                let _ = voice.try_send((now, RelaySignalingInbound {
                                    supernode_id: supernode_id.clone(), json: body.to_vec(),
                                }));
                            }
                            GAME_RELAY_TAG => {
                                if let Some(tx) = &game {
                                    let _ = tx.try_send((now, RelayGameInbound {
                                        supernode_id: supernode_id.clone(), payload: body.to_vec(),
                                    }));
                                }
                            }
                            ROOM_VIDEO_TAG => {
                                if let Some(tx) = &video {
                                    let _ = tx.try_send((now, RelayVideoInbound {
                                        supernode_id: supernode_id.clone(), fragment: body.to_vec(),
                                    }));
                                }
                            }
                            doubleslash_features::channel_frame::ROOM_CONTENT_AUDIO_TAG => {
                                if let Some(tx) = &content_audio {
                                    let _ = tx.try_send((now, RelayContentAudioInbound {
                                        supernode_id: supernode_id.clone(), frame: body.to_vec(),
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(quinn::ConnectionError::ApplicationClosed(_))
                    | Err(quinn::ConnectionError::LocallyClosed) => break,
                    Err(e) => {
                        debug!("[relay {}] read_datagram ended: {}", sn_short, e);
                        break;
                    }
                }
            }
        }
    }
    debug!("[relay {}] datagram task exiting", sn_short);
}

/// Drive the reliable signaling stream: write the [`RELAY_SIGNAL_STREAM_MAGIC`]
/// marker, then pump queued outbound frames (`[u32 BE len][json]`) while a
/// concurrent reader re-injects inbound broadcasts via `reinject_tx`.
async fn run_signaling_stream(
    mut send: SendStream,
    recv: RecvStream,
    mut out_rx: mpsc::Receiver<Vec<u8>>,
    reinject_tx: mpsc::Sender<RelaySignalingInbound>,
    shutdown: Arc<Notify>,
    supernode_id: String,
    voice_hold: Arc<VoiceUplinkHold>,
) {
    let sn_short = supernode_id[..12.min(supernode_id.len())].to_owned();
    // Mark this bidi stream as the signaling channel so the supernode routes
    // it to the signaling hook instead of the `web.host.app.v1` handler.
    use crate::quic_tls::{write_signaling, SIGNAL_PROGRESS_TIMEOUT};
    if let Err(e) = write_signaling(
        &mut send,
        &RELAY_SIGNAL_STREAM_MAGIC.to_be_bytes(),
        SIGNAL_PROGRESS_TIMEOUT,
    )
    .await
    {
        let _ = send.reset(0u32.into());
        warn!("[relay {sn_short}] signaling header failed: {e}");
        return;
    }

    // One lifetime for both directions. EOF must revoke this route even
    // while a write is waiting for credit. Dropping either future cancels it.
    let reader = read_signaling_frames(recv, reinject_tx, supernode_id, sn_short.clone());
    let stopped = send.stopped();
    let writer = async {
        // One deferred file frame, so a held write does not pull the rest of
        // the queue into this task. Shutdown of the outer select drops this
        // future, which cancels the park.
        let mut deferred = None;
        loop {
            let Some(frame) = next_uplink_frame(&mut out_rx, &mut deferred, &voice_hold).await
            else {
                break;
            };
            write_signaling(
                &mut send,
                &(frame.len() as u32).to_be_bytes(),
                SIGNAL_PROGRESS_TIMEOUT,
            )
            .await?;
            write_signaling(&mut send, &frame, SIGNAL_PROGRESS_TIMEOUT).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let result = tokio::select! {
        _ = shutdown.notified() => None,
        _ = stopped => None,
        _ = reader => None,
        result = writer => Some(result),
    };
    match result {
        Some(Ok(())) => {
            let _ = send.finish();
        }
        other => {
            if let Some(Err(error)) = other {
                warn!("[relay {sn_short}] signaling write failed: {error}");
            }
            let _ = send.reset(0u32.into());
        }
    }
    debug!("[relay {}] signaling stream task exiting", sn_short);
}

/// Read length-prefixed signed signaling frames from the supernode and hand
/// each to the connection manager for re-injection on the normal inbound path.
async fn read_signaling_frames(
    mut recv: RecvStream,
    reinject_tx: mpsc::Sender<RelaySignalingInbound>,
    supernode_id: String,
    sn_short: String,
) {
    loop {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > SIGNAL_MAX_FRAME {
            break;
        }
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
            break;
        }
        if reinject_tx
            .send(RelaySignalingInbound {
                supernode_id: supernode_id.clone(),
                json: buf,
            })
            .await
            .is_err()
        {
            break; // manager dropped the receiver
        }
    }
    debug!("[relay {}] signaling reader exiting", sn_short);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic_tls::make_quic_endpoint;
    use ed25519_dalek::SigningKey;

    /// Real QUIC sockets exercise the production relay dialer and framing,
    /// including bare IPv6 hosts returned by endpoint discovery.
    #[tokio::test]
    async fn relay_dialer_carries_signaling_and_datagrams_on_both_address_families() {
        let server = make_quic_endpoint(&SigningKey::from_bytes(&[65; 32]), 0).unwrap();
        let client = make_quic_endpoint(&SigningKey::from_bytes(&[66; 32]), 0).unwrap();
        let port = server.local_addr().unwrap().port();

        for host in ["127.0.0.1", "::1", "[::1]"] {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (signaling, mut received) = mpsc::channel(1);
                let (voice, mut audio) = mpsc::channel(1);
                let (game, mut games) = mpsc::channel(1);
                let sinks = RelayInboundSinks {
                    signaling,
                    voice,
                    game: Some(game),
                    video: None,
                    content_audio: None,
                };
                let connecting = QuicRelayClient::connect(
                    &client,
                    "test-node",
                    host,
                    port,
                    sinks,
                    false,
                    VoiceUplinkHold::new(),
                );
                let accepting = async { server.accept().await.unwrap().await.unwrap() };
                let (relay, connection) = tokio::join!(connecting, accepting);
                let relay = relay.unwrap();

                assert!(relay.send_room_audio(b"sealed audio"));
                let datagram = connection.read_datagram().await.unwrap();
                assert_eq!(&datagram[..2], &[BROADCAST_INDEX, ROOM_AUDIO_TAG]);
                assert_eq!(&datagram[2..], b"sealed audio");

                assert!(relay.send_signaling(b"sealed signal"));
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                let mut header = [0; 4];
                recv.read_exact(&mut header).await.unwrap();
                assert_eq!(u32::from_be_bytes(header), RELAY_SIGNAL_STREAM_MAGIC);
                recv.read_exact(&mut header).await.unwrap();
                let mut frame = vec![0; u32::from_be_bytes(header) as usize];
                recv.read_exact(&mut frame).await.unwrap();
                assert_eq!(&frame, b"sealed signal");

                send.write_all(&header).await.unwrap();
                send.write_all(&frame).await.unwrap();
                let inbound = received.recv().await.unwrap();
                assert_eq!(inbound.supernode_id, "test-node");
                assert_eq!(inbound.json, frame);
                // Overload voice, then verify a different lane still makes progress.
                for seq in 0..3 {
                    connection
                        .send_datagram(vec![0, ROOM_AUDIO_TAG, seq].into())
                        .unwrap();
                }
                connection
                    .send_datagram(vec![0, GAME_RELAY_TAG, 42].into())
                    .unwrap();
                assert_eq!(games.recv().await.unwrap().1.payload, [42]);
                assert_eq!(audio.recv().await.unwrap().1.json, [0]);
                send.write_all(&header).await.unwrap();
                send.write_all(&frame).await.unwrap();
                assert_eq!(received.recv().await.unwrap().json, frame);
                // Exercise both half-close directions while QUIC stays up.
                if host == "::1" {
                    recv.stop(0u32.into()).unwrap();
                } else {
                    send.finish().unwrap();
                }
                while relay.signaling_usable() {
                    tokio::task::yield_now().await;
                }
                assert!(relay.is_alive());
                assert!(!relay.send_signaling(b"fallback"));
                relay.close();
                connection.closed().await;
            })
            .await
            .unwrap();
        }
        server.close(0u32.into(), b"test complete");
        client.close(0u32.into(), b"test complete");
    }

    #[test]
    fn bulk_file_frames_are_chunks_and_completes() {
        assert!(is_bulk_file_frame(
            br#"{"type":"sfu_file_chunk","data":"qq"}"#
        ));
        assert!(is_bulk_file_frame(
            br#"{"type":"sfu_file_complete","transfer_id":"t"}"#
        ));
        assert!(is_bulk_file_frame(
            br#"{"type":"file_transfer_chunk","data":"qq"}"#
        ));
        assert!(is_bulk_file_frame(br#"{"type":"file_transfer_complete"}"#));
        // Direct sessions prefix the channel tag. The type token is still the marker.
        let mut tagged = vec![0x03];
        tagged.extend_from_slice(br#"{"type":"file_transfer_chunk"}"#);
        assert!(is_bulk_file_frame(&tagged));
        assert!(!is_bulk_file_frame(br#"{"type":"sfu_chat","body":"hi"}"#));
        assert!(!is_bulk_file_frame(br#"{"type":"sfu_file_offer"}"#));
        assert!(!is_bulk_file_frame(br#"{"type":"file_transfer_offer"}"#));
        // A quote is not in the base64 alphabet, so a chunk body cannot carry the token.
        assert!(!is_bulk_file_frame(
            br#"{"type":"sfu_chat","body":"type:sfu_file_chunk"}"#
        ));
    }

    #[test]
    fn voice_hold_expires_and_websocket_cooldown_outlasts_the_wire() {
        let hold = VoiceUplinkHold::new();
        assert!(!hold.blocks_file_wire());
        assert!(!hold.blocks_file_on_websocket());
        hold.note_voice();
        assert!(hold.blocks_file_wire());
        assert!(hold.blocks_file_on_websocket());
        hold.release_wire();
        assert!(!hold.blocks_file_wire());
        hold.set_ws_cooldown(true);
        assert!(hold.blocks_file_wire());
        assert!(hold.blocks_file_on_websocket());
        hold.release_wire();
        assert!(!hold.blocks_file_wire());
        assert!(hold.blocks_file_on_websocket());
        hold.set_ws_cooldown(false);
        assert!(!hold.blocks_file_on_websocket());
    }

    #[tokio::test]
    async fn voice_hold_keeps_a_queued_file_frame_and_still_writes_chat() {
        let hold = VoiceUplinkHold::new();
        hold.extend(Duration::from_secs(30));
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(br#"{"type":"sfu_chat","body":"hi"}"#.to_vec())
            .await
            .unwrap();
        let mut deferred = None;
        let chat = tokio::time::timeout(
            Duration::from_secs(1),
            next_uplink_frame(&mut rx, &mut deferred, &hold),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!is_bulk_file_frame(&chat));
        assert!(hold.blocks_file_wire());

        tx.send(br#"{"type":"sfu_file_chunk","n":1}"#.to_vec())
            .await
            .unwrap();
        tx.send(br#"{"type":"sfu_chat","body":"behind"}"#.to_vec())
            .await
            .unwrap();
        let parked = tokio::spawn({
            let hold = Arc::clone(&hold);
            async move { next_uplink_frame(&mut rx, &mut deferred, &hold).await }
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !parked.is_finished(),
            "a file frame must stay in the queue while voice holds the uplink"
        );
        hold.release();
        let frame = tokio::time::timeout(Duration::from_secs(1), parked)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(is_bulk_file_frame(&frame));
    }

    #[tokio::test]
    async fn voice_hold_relay_writer_keeps_file_bytes_off_the_stream() {
        let server = make_quic_endpoint(&SigningKey::from_bytes(&[67; 32]), 0).unwrap();
        let client = make_quic_endpoint(&SigningKey::from_bytes(&[68; 32]), 0).unwrap();
        let port = server.local_addr().unwrap().port();
        let (signaling, _received) = mpsc::channel(1);
        let (voice, _audio) = mpsc::channel(1);
        let sinks = RelayInboundSinks {
            signaling,
            voice,
            game: None,
            video: None,
            content_audio: None,
        };
        let hold = VoiceUplinkHold::new();
        hold.extend(Duration::from_secs(30));
        let (relay, connection) = tokio::time::timeout(Duration::from_secs(5), async {
            let connecting = QuicRelayClient::connect(
                &client,
                "test-node",
                "127.0.0.1",
                port,
                sinks,
                false,
                Arc::clone(&hold),
            );
            let accepting = async { server.accept().await.unwrap().await.unwrap() };
            tokio::join!(connecting, accepting)
        })
        .await
        .expect("relay handshake");
        let relay = relay.expect("connect");
        let file = br#"{"type":"sfu_file_chunk","n":1}"#;
        assert!(relay.send_signaling(file));
        assert!(
            relay.send_room_audio(b"voice"),
            "voice datagrams stay on their own path while file bytes wait"
        );
        let datagram = tokio::time::timeout(Duration::from_secs(1), connection.read_datagram())
            .await
            .expect("voice datagram")
            .unwrap();
        assert_eq!(&datagram[2..], b"voice");

        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let mut header = [0u8; 4];
        recv.read_exact(&mut header).await.unwrap();
        assert_eq!(u32::from_be_bytes(header), RELAY_SIGNAL_STREAM_MAGIC);
        let early =
            tokio::time::timeout(Duration::from_millis(150), recv.read_exact(&mut header)).await;
        assert!(
            early.is_err(),
            "the file chunk must not be written while voice holds the uplink"
        );
        hold.release();
        tokio::time::timeout(Duration::from_secs(1), recv.read_exact(&mut header))
            .await
            .expect("file frame after the hold")
            .unwrap();
        let mut frame = vec![0u8; u32::from_be_bytes(header) as usize];
        recv.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, file);
        let _ = send.finish();
        relay.close();
        server.close(0u32.into(), b"test complete");
        client.close(0u32.into(), b"test complete");
    }
}
