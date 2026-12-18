//! [`ConnectionManager`] implementation.
//!
//! Split across focused child modules (still one type / one `run_inner` loop):
//! - [`routing`] — outbound path pick, fan-out, relay wrap
//! - [`inbound`] — signed inbound dispatch + file transfer hooks
//! - [`room_session`] — rooms, SFU, group keys, cluster failover
//! - [`peer_session`] — direct QUIC, aliases, reconnect, direct audio
//! - [`invite`] — peer + room invite URLs and handshake

mod blocking;
mod device_calls;
mod device_session;
mod file_work;
mod handover;
mod inbound;
mod invite;
mod peer_session;
mod room_cert;
mod room_scope;
mod room_session;
mod routing;
mod trust_invite;
mod video_session;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use doubleslash_features::{
    channel_frame::{self, FrameClass},
    wellknown, CapabilityDescriptor, FeatureRegistry, ReplayGuard,
};
use parking_lot::RwLock;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, error, info, warn};

use crate::feature_trust::FeatureTrustStore;
use crate::file_transfer::{FileTransferManager, InboundStall, MAX_AUTO_RESUME};
use crate::group_key::SenderKeysGroup;
use crate::identity::Identity;
use crate::peer_store::PeerStore;
use crate::protocol::{MessageType, SignalingMessage};
use crate::quic_relay_client::{
    QuicRelayClient, RelayContentAudioInbound, RelayGameInbound, RelaySignalingInbound,
    RelayVideoInbound, TimedDatagram, VoiceUplinkHold,
};
use crate::web_app_client::{self, WebAppResponse};

use super::events::{ConnectionCommand, ConnectionEvent};
#[cfg(test)]
use super::internal::PeerOutbound;
use super::internal::{
    InternalEvent, OfferTarget, PeerConnection, PeerConnectionState, PeerTransportStats,
    PendingInvite, SupernodePingTracker, SupernodeSession, INVITE_TTL,
};
use super::ws::supernode_ws_task;

use crate::connection_fallback::{build_ws_candidates_from_hints, DirectFallbackCoordinator};

use peer_session::load_direct_p2p_settings;
use room_session::RoomCreateRequest;

// ---- shared constants -----------------------------------------------------

pub(super) const PING_INTERVAL_S: u64 = 30;
/// How often we announce ourselves to trusted peers over the relay.
///
/// Presence is the only liveness signal that survives a relay-only path: a
/// direct QUIC session proves a peer is up, but two peers behind CGNAT never
/// get one, and chat still flows through the supernode. Without this the peer
/// dot reports "do I have a direct session" rather than "is this peer up".
pub(super) const PRESENCE_INTERVAL_S: u64 = 30;
/// Drop a peer back to offline after this long without an announce.
///
/// Three missed beats plus slack. A peer that closes its laptop sends no
/// farewell, so the only thing that can retire its dot is a timeout.
pub(super) const PRESENCE_TTL_S: u64 = 95;
/// How often the elected keyer re-sends un-acked `SfuGroupKey` envelopes.
pub(super) const GROUP_KEY_RETRY_INTERVAL_MS: u64 = 750;
/// Stop resealing to a member after this many send attempts (incl. first).
pub(super) const GROUP_KEY_MAX_ATTEMPTS: u8 = 16;
/// First gap between `SfuGroupKeyRequest`s for one room.
///
/// A member notices it is unkeyed once per `SfuMembers`, and under clustering
/// that is one per node — so a single join produces a burst. This collapses the
/// burst to one request.
pub(super) const GROUP_KEY_REQUEST_BASE_MS: u64 = 3_000;
/// Ceiling on the `SfuGroupKeyRequest` backoff.
///
/// The request is unbounded in attempts on purpose: capping it would restore
/// exactly the failure it exists to fix, a member that gives up and stays
/// stranded for the life of the room. Backing off to a slow beat instead keeps
/// recovery quick in the normal case (the keyer is simply busy or restarting)
/// while costing nothing measurable when no keyer ever answers.
pub(super) const GROUP_KEY_REQUEST_MAX_MS: u64 = 60_000;
/// How often we scan for due direct-QUIC peer reconnects.
pub(super) const PEER_RECONNECT_TICK_S: u64 = 1;
/// Cap on exponential backoff between direct-QUIC peer reconnect attempts.
pub(super) const PEER_RECONNECT_MAX_BACKOFF_S: u64 = 60;
/// How often we scan for due `room_absent` join retries.
pub(super) const ROOM_JOIN_RETRY_TICK_MS: u64 = 250;
/// How often outbound room file streams emit their next slice of chunks.
///
/// 20 ms × `ROOM_FILE_CHUNK_BUDGET` (8) × 64 KiB ≈ 25 MB/s of headroom, well
/// above the 8 MB/s `room.file.v1` quota — so the quota paces the transfer and
/// this tick just keeps the relay queue fed without bursting. While voice
/// frames are going out the pump uses budget 0; see [`VoiceUplinkHold`].
pub(super) const ROOM_FILE_PUMP_TICK_MS: u64 = 20;
/// Base delay before the first `room_absent` join retry.
pub(super) const ROOM_JOIN_RETRY_BASE_MS: u64 = 500;
/// Cap on exponential backoff between `room_absent` join retries.
pub(super) const ROOM_JOIN_RETRY_MAX_MS: u64 = 8_000;
/// Give up retrying a `room_absent` join after this many attempts.
pub(super) const ROOM_JOIN_MAX_ATTEMPTS: u8 = 8;
/// After a callee accepts, how long the caller waits for a direct QUIC session
/// before falling back to a temporary private SFU room.
pub(super) const DIRECT_CALL_FALLBACK_GRACE_S: u64 = 5;
pub(super) const AUDIO_CHANNEL_TAG: u8 = channel_frame::AUDIO_TAG;
pub(super) const VIDEO_CHANNEL_TAG: u8 = channel_frame::VIDEO_TAG;
pub(super) const CONTENT_AUDIO_CHANNEL_TAG: u8 = channel_frame::CONTENT_AUDIO_TAG;
/// Minimum gap between keyframe requests to the same peer.
///
/// One second is the standard choice: long enough that a burst of undecodable
/// frames produces one request rather than thirty, short enough that genuine
/// recovery is not noticeably delayed.
pub(super) const VIDEO_KEYFRAME_REQUEST_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(1);
pub(super) const DEFAULT_QUIC_LISTENER_PORT: u16 = 61_045;
pub(super) const QUIC_PORT_SEARCH_LIMIT: u16 = 128;
pub(super) const QUIC_PORT_FILE: &str = "quic_listener_port";

pub(super) fn unix_now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(super) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---- re-exports (tests import via `connection_manager::manager::…`) --------

pub use invite::{build_room_invite_url, parse_room_invite, RoomInvitePayload, ROOM_INVITE_SCHEMA};
pub use peer_session::{parse_quic_lan_hint, peer_quic_endpoint, peer_reconnect_backoff};
pub use room_session::{
    accept_group_key_epoch, elected_keyer_for, group_key_request_backoff, is_elected_keyer,
    may_send_room_e2e_content, normalize_room_type, plan_cluster_failover, room_scope_key,
    should_auto_join_on_room_created, should_mint_first_room_key, should_reseal_to_lagging_member,
    should_track_pending_materialize, should_use_private_room_invite, union_members_for_room,
    FailoverPlan, MAX_EPOCH_ADVANCE,
};
pub use routing::should_fanout_peer_relay;

pub use invite::ROOM_INVITE_TTL_SECS;

struct RelayDial {
    task: tokio::task::AbortHandle,
    generation: u64,
    portal_only: bool,
    upgrade: Option<(String, u16)>,
}

pub struct ConnectionManager {
    transport_generation: u64,
    identity: Arc<Identity>,
    device_id: Option<doubleslash_features::DeviceId>,
    room_device_rosters: HashMap<String, Vec<device_session::RoomEndpoint>>,
    /// Own-device room-key handoff rounds, keyed by key slot.
    own_room_key_rounds: HashMap<String, device_session::OwnKeyRound>,
    /// Rooms already warned about an own-identity device without device
    /// routing (`ConnectionEvent::OwnDeviceOutdated`); cleared on recovery.
    outdated_own_device_rooms: HashSet<String>,
    /// The own-device room snapshot waiting to go out, and when one last did.
    own_room_sync: device_session::OwnRoomSync,
    device_calls: HashMap<String, device_calls::DeviceCall>,
    peer_store: Arc<RwLock<PeerStore>>,

    event_tx: mpsc::Sender<ConnectionEvent>,
    cmd_rx: mpsc::Receiver<ConnectionCommand>,

    peers: HashMap<String, PeerConnection>,
    quic_peer_aliases: HashMap<String, String>,
    supernodes: HashMap<String, SupernodeSession>,
    /// Verified cluster siblings of each connected supernode (supernode id →
    /// sibling members), learned from the signed roster in `SUPERNODE_INFO`.
    /// Used as failover attach points when a supernode becomes unreachable.
    cluster_members: HashMap<String, Vec<crate::cluster::ClusterMember>>,
    /// Sibling sessions we opened for failover, awaiting connect to replay a
    /// room join: sibling supernode id → room id.
    pending_failover_rejoin: HashMap<String, String>,
    /// Supernodes we've already initiated cluster failover away from, so the
    /// per-retry `WsDisconnected` storm doesn't spawn duplicate attempts.
    /// Cleared when that supernode reconnects.
    failover_in_progress: HashSet<String>,
    /// Room we are resuming via a live-sibling fan-out and awaiting an
    /// authoritative `SfuMembers` ack for. The sibling that answers is the one
    /// that still holds the room, so it becomes `current_supernode_id`. Cleared
    /// on the first ack from a node in [`Self::failover_confirm_from`] (or when
    /// the resume otherwise completes).
    failover_pending_room: Option<String>,
    /// Nodes asked to take over [`Self::failover_pending_room`]. A roster for
    /// the same room id from any other node is an ordinary update: every
    /// cluster hosts `default` under that id.
    failover_confirm_from: HashSet<String>,

    /// Quinn QUIC endpoint (lazily created on first use).
    quic_endpoint: Option<quinn::Endpoint>,
    /// A second handle to `quic_endpoint`'s UDP socket, used to tell its
    /// connections the device changed networks without changing the port.
    /// Created and dropped with the endpoint: while it lives, the port stays
    /// bound.
    quic_socket: Option<std::net::UdpSocket>,
    /// A network move in progress: while it lasts, a dropped WebSocket keeps
    /// the voice room and relays. See [`handover`].
    network_handover: Option<handover::NetworkHandover>,
    /// Internal event channel (QUIC tasks + WS tasks → this manager task).
    internal_tx: mpsc::Sender<InternalEvent>,
    internal_rx: mpsc::Receiver<InternalEvent>,
    direct_media: super::quic::MediaSenders,
    direct_voice_rx: mpsc::Receiver<TimedDatagram<InternalEvent>>,
    direct_video_rx: mpsc::Receiver<TimedDatagram<InternalEvent>>,
    direct_content_audio_rx: mpsc::Receiver<TimedDatagram<InternalEvent>>,
    /// Pending invite initiations: invite_id → invite data awaiting
    /// `INVITE_HANDSHAKE_ACCEPT` from the other party.
    pending_invites: HashMap<String, PendingInvite>,
    /// Personal invites this client minted and nobody has redeemed yet:
    /// invite_id → expiry (unix secs). The inviter side of the handshake admits
    /// only these, or a re-run from a peer already trusted.
    issued_invites: HashMap<String, u64>,
    /// File-transfer state machine.
    file_mgr: FileTransferManager,
    room_file_mgr: FileTransferManager,
    /// Transfer ids of files the user sent that are still being hashed off
    /// the loop. Withdrawing one removes it, so it is never offered.
    offers_in_preparation: HashSet<String>,
    /// In-process registry of capabilities this client advertises and the
    /// modules bound to them. Seeded from `register_client_modules`.
    feature_registry: Arc<FeatureRegistry>,
    /// Capabilities each remote peer has announced. Used for the
    /// intersection check in the `CAPABILITY_INVOKE` gate.
    peer_capabilities: HashMap<String, Vec<CapabilityDescriptor>>,
    /// Members of the current SFU room, used by the `room-member` auth tier
    /// gate. Updated via [`ConnectionCommand::SetRoomMembers`].
    room_members: HashSet<String>,
    /// Per-(feature, peer) consent decisions for non-first-party invokes.
    feature_trust: FeatureTrustStore,
    /// Current SFU **voice** room identifier (empty when not in a voice room).
    /// Used for outbound room audio routing; independent of multi-room text chat.
    current_room_id: String,
    /// Supernode we joined the current voice room on (empty when not in a room).
    current_supernode_id: String,
    /// Rooms we want to keep receiving text chat for (`supernode_id:room_id`).
    /// Survives voice leave so private rooms (and any room we subscribed to)
    /// keep getting `SfuChat` while we voice elsewhere.
    chat_active_rooms: HashSet<String>,
    /// Live QUIC relay connections keyed by supernode identity pubkey.
    /// Populated lazily once a `RelayGranted` event arrives and the
    /// background connect succeeds. Used by [`ConnectionCommand::FetchWebApp`]
    /// to open `web.host.app.v1` streams.
    quic_relays: HashMap<String, Arc<QuicRelayClient>>,
    /// Supernodes with a relay connect already spawned and not yet resolved.
    ///
    /// `quic_relays` is only populated once a connect *completes*, so it cannot
    /// serve as the de-dupe guard: a burst of `RelayGranted` grants (one per
    /// room join / ticket refresh) all observe an empty map and each spawns its
    /// own dial. The supernode keeps only the newest of those connections and
    /// drops the rest, while the client keeps whichever finished last — so the
    /// two can settle on different connections and room-audio datagrams get
    /// written into a socket the server already closed. Signaling rides the
    /// WebSocket and keeps working, which makes it look like everyone is
    /// present but no one can be heard.
    relay_connects_in_flight: HashMap<String, RelayDial>,
    pending_portal_relays: HashMap<String, Vec<PortalRelayReply>>,
    /// Sliding-window replay guard for inbound signaling. Complements the
    /// timestamp freshness window by rejecting re-delivery of an already-seen
    /// signed message *within* that window.
    replay_guard: ReplayGuard,
    /// Latest QUIC transport stats keyed by peer id.
    transport_stats: HashMap<String, PeerTransportStats>,
    /// Last relayed presence announce per peer, keyed by canonical
    /// `PeerRecord::peer_id`. Entries older than `PRESENCE_TTL_S` are retired
    /// by `expire_stale_presence`.
    peer_presence_seen: HashMap<String, Instant>,
    /// Last presence announce from each of our other devices, retired after
    /// `PRESENCE_TTL_S` like `peer_presence_seen`.
    own_device_presence: HashMap<doubleslash_features::DeviceId, Instant>,
    /// The count last sent as `OwnDevicesOnline`, so only changes are emitted.
    own_devices_reported: usize,
    /// WS Ping/Pong RTT trackers keyed by supernode identity pubkey.
    supernode_ping: HashMap<String, SupernodePingTracker>,
    /// `supernode_id:room_id` → count of in-flight materialize-only creates.
    /// `SfuRoomCreated` must not auto-join these rooms. A count (not a bare
    /// set membership flag) because rematerialize can legitimately fire more
    /// than once for the same key before the first reply lands (connect +
    /// a cluster-roster update racing in) — a plain `HashSet` would have the
    /// second `SfuRoomCreated` find nothing pending and fall through to a
    /// real, unwanted voice join.
    pending_materialize: HashMap<String, u32>,
    /// `supernode_id:room_id` keys waiting for private-room invite validation
    /// before sending the count-producing `SfuJoin`.
    pending_private_room_joins: HashSet<String>,
    /// `supernode_id:room_id` keys waiting for the same validation before an
    /// `SfuSubscribe`: text chat only, no voice.
    pending_private_room_subscribes: HashSet<String>,
    /// Pasted room invites (`doubleslash://room#…`) whose host supernode is still
    /// connecting. Keyed by supernode identity_pub; drained on `WsConnected`
    /// to emit [`ConnectionEvent::RoomInviteReady`] once the link is up.
    pending_room_invite_entries: HashMap<String, invite::RoomInviteEntry>,
    /// Consecutive room-audio relay-datagram send failures. After a few in a
    /// row we stop trying the relay each frame and use WS for a cooldown.
    room_relay_fail_streak: u32,
    /// Remaining frames to send room audio over WS before re-trying the relay.
    /// Avoids per-frame relay/WS thrashing when the relay path is unhealthy.
    room_relay_cooldown_frames: u32,
    /// File chunks stay off the shared uplink while voice frames are going out.
    voice_hold: Arc<VoiceUplinkHold>,
    /// Sender handed to each [`QuicRelayClient`] so inbound `room.audio.sfu`
    /// datagrams (signed `SfuAudio` JSON) are re-injected on the normal
    /// inbound path. Cloned per relay connection.
    relay_voice_tx: mpsc::Sender<TimedDatagram<RelaySignalingInbound>>,
    relay_voice_rx: mpsc::Receiver<TimedDatagram<RelaySignalingInbound>>,
    relay_signaling_tx: mpsc::Sender<RelaySignalingInbound>,
    /// Receiver side of [`Self::relay_signaling_tx`], polled in the run loop.
    relay_signaling_rx: mpsc::Receiver<RelaySignalingInbound>,
    /// Sender for opaque portal `game.relay.v1` datagrams from the relay.
    relay_game_tx: mpsc::Sender<TimedDatagram<RelayGameInbound>>,
    /// Receiver side of [`Self::relay_game_tx`], polled in the run loop.
    relay_game_rx: mpsc::Receiver<TimedDatagram<RelayGameInbound>>,
    /// Sender for inbound `room.video.sfu` fragments from the relay.
    relay_video_tx: mpsc::Sender<TimedDatagram<RelayVideoInbound>>,
    /// Receiver side of [`Self::relay_video_tx`], polled in the run loop.
    relay_video_rx: mpsc::Receiver<TimedDatagram<RelayVideoInbound>>,
    /// Sender for inbound `room.audio.content.sfu` frames from the relay.
    relay_content_audio_tx: mpsc::Sender<TimedDatagram<RelayContentAudioInbound>>,
    /// Receiver side of [`Self::relay_content_audio_tx`].
    relay_content_audio_rx: mpsc::Receiver<TimedDatagram<RelayContentAudioInbound>>,
    /// Sender-keys group keying for E2E room audio + room chat. The room's
    /// elected keyer (see [`Self::sync_room_membership`]) generates/rotates
    /// epoch keys and seals them to members over `SfuGroupKey`; every member
    /// installs keys it receives. See [`crate::group_key`]. Keyed by key slot,
    /// which is the room id for every room but the public one; see
    /// [`room_scope`].
    group_keys: SenderKeysGroup,
    /// Last-seen member set per room we're in (`supernode_id:room_id` → member
    /// public_ids, excluding self), used to diff joins/leaves for rekeying.
    room_group_members: HashMap<String, HashSet<String>>,
    /// The voice half of each node's `SfuMembers`, keyed like
    /// [`Self::room_group_members`] and excluding self. Only there so a member
    /// who joins voice on *another* node — whose `SfuPeerJoined` never reaches
    /// us — still prompts [`Self::reannounce_video_state`]. See
    /// [`Self::apply_room_rosters`].
    room_voice_members: HashMap<String, HashSet<String>>,
    /// Monotonic per-send sequence for E2E room-audio frames, bound into the
    /// GCM AAD (`conv_id ‖ sender ‖ sequence`) and carried as the envelope
    /// `seq` field so the receiver can reconstruct the AAD.
    room_audio_seq: u64,
    /// Per-frame counter for outbound room video. Separate from
    /// `room_audio_seq` because the two streams are independent; the
    /// `MediaKind` domain separator in `group_key` is what stops the two
    /// counters colliding in the AEAD's associated data.
    room_video_seq: u32,
    /// Per-stream counter for outbound room content audio. Separate from the
    /// voice counter: they are different streams, and sharing a sequence space
    /// would let a captured frame of one be replayed as the other.
    room_content_audio_seq: u32,
    /// Per-frame counter for outbound direct video, keyed by peer id. Direct
    /// calls are 1:1 but several can be live at once, and each needs its own
    /// monotonic sequence for the receiver's reassembly ordering.
    direct_video_seq: HashMap<String, u32>,
    /// Per-stream counter for outbound direct content audio, keyed by peer id.
    /// Separate from `direct_video_seq`: the two streams are independent, and
    /// sharing a sequence space would let a captured frame of one be replayed
    /// as the other under a mismatched media kind.
    direct_content_audio_seq: HashMap<String, u32>,
    /// Reassembles inbound video fragments from every sender, direct and room
    /// alike. One instance covers both paths because the fragment format is
    /// identical and its own per-sender caps bound the memory.
    video_reassembler: crate::video::fragment::Reassembler,
    /// Last keyframe request sent per peer, for the rate limit in
    /// [`Self::send_video_keyframe_request`].
    video_keyframe_last: HashMap<String, std::time::Instant>,
    /// Senders whose room video the UI last asked the supernode to forward,
    /// sorted, with the room that announcement was for.
    ///
    /// `None` means the UI has never published a set. That is different from
    /// `Some((room, vec![]))`: the supernode forwards everything until told
    /// otherwise, so a join before the UI has spoken must not be replayed as
    /// "subscribe to nobody". An empty room id means the UI has spoken and we
    /// were not in a voice room yet; the next join announces that set. See
    /// [`Self::resend_video_subscriptions`].
    ///
    /// Suppression compares both the room and the set: the same set announced
    /// in a *different* room is news to that room's supernode, which starts
    /// out forwarding everything.
    video_subscriptions: Option<(String, Vec<String>)>,
    /// Whether our camera is on, as last announced by
    /// [`Self::send_video_state`].
    ///
    /// `SfuVideoState` is an edge — one message per toggle — so a member who
    /// joins afterwards never saw it and shows us as not streaming forever.
    /// Remembering the level here is what lets
    /// [`Self::reannounce_video_state`] replay it to newcomers.
    local_video_active: bool,
    /// Space proof-based admission creds carried by a pasted room invite, keyed
    /// by `room_id`, attached to the next `SfuJoin` for that room. JSON text
    /// `(space_root, space_proof, space_grant)`; `""` for any absent field.
    pending_join_space_creds: HashMap<String, (String, String, String)>,
    /// Room certificates by room id, with the secret each commits to when we
    /// know it. Attached to every create, join, subscribe and invite for the
    /// room, so any member can bring it back on a node that forgot it.
    room_creds: HashMap<String, room_cert::RoomCredential>,
    pending_room_rotations: HashMap<String, room_cert::PendingRoomRotation>,
    /// Rooms whose certificate we signed and the room store has not been told
    /// about yet; reported once the node confirms the room.
    unpersisted_room_certs: HashSet<String>,
    /// Outstanding group-key distributions awaiting `SfuGroupKeyAck` from the
    /// member. Keyed by `(slot, member_public_id)`. Cleared on ACK, leave,
    /// or max attempts. The elected keyer reseals on a short timer until ACK.
    pending_group_key_acks: HashMap<(String, String), PendingGroupKeyAck>,
    /// Rooms we are a member of but hold no key for, with the backoff state of
    /// our outstanding `SfuGroupKeyRequest`. Keyed by slot. Dropped once a
    /// key is installed or we stop being a member of the room.
    ///
    /// This is the member half of the strand recovery: see
    /// [`MessageType::SfuGroupKeyRequest`](crate::protocol::MessageType::SfuGroupKeyRequest).
    group_key_requests: HashMap<String, GroupKeyRequest>,
    /// Tags of the public-room key slots made this session, one per cluster.
    /// See [`room_scope`].
    default_room_slots: Vec<String>,
    /// When we last sent a trust invite to each room member, keyed by their
    /// unpadded public_id. Stops a repeated click from minting a fresh invite
    /// (and a fresh prompt on their side) every time.
    trust_invites_sent: HashMap<String, Instant>,
    /// When each sender last had a trust invite shown to us, keyed by unpadded
    /// public_id. Anyone sharing a room can send one, so both the per-sender
    /// rate and the number of distinct senders per window are bounded.
    trust_invites_received: HashMap<String, Instant>,
    /// Trusted peers we will re-dial over direct QUIC after a disconnect.
    /// Keyed by peer_id (or provisional transport id until relabel).
    pending_peer_reconnects: HashMap<String, peer_session::PendingPeerReconnect>,
    /// Direct-call → temporary private SFU room fallback state machine.
    direct_fallback: DirectFallbackCoordinator,

    /// Our own QUIC address as seen from outside this NAT, once something has
    /// told us: a supernode's `PUNCH_READY` (`your_endpoint`) or a UPnP
    /// gateway mapping. Advertised to peers alongside the LAN hint so they
    /// have something dialable from another network.
    ///
    /// Learned rather than configured because the two sources disagree about
    /// which is authoritative: UPnP knows the router's external address, while
    /// the supernode reports the mapping it actually observes — and only the
    /// latter is correct behind carrier-grade NAT, where the router's
    /// "external" address is itself private.
    public_quic_hint: Option<String>,
    /// Peers we have registered for a hole punch, with when. Registration is
    /// a rendezvous: the supernode holds it for 30s waiting for the other
    /// side, so re-sending on every reconnect tick would churn its table
    /// without making a punch any more likely.
    punch_registered: HashMap<String, Instant>,
    /// Command channel to the UPnP port-mapping task, once `run_inner` has
    /// started it. Owned here rather than by the entry points because the
    /// port worth mapping is the QUIC listener's, which this manager binds —
    /// and both the Qt and headless front ends would otherwise have to
    /// duplicate the wiring and keep it in step.
    upnp_cmd: Option<mpsc::Sender<crate::upnp::UpnpCommand>>,
    /// Callee accepted our call but no direct QUIC session exists yet: peer →
    /// deadline after which [`Self::start_direct_call_fallback`] fires. Checked
    /// on the 1 s reconnect tick; cleared on QUIC connect or call end.
    pending_call_fallback_checks: HashMap<String, Instant>,
    /// `SfuJoin`s denied with the transient `room_absent` reason, retried on
    /// the same supernode with backoff. Keyed by `(supernode_id, room_id)`.
    /// `room_absent` typically means that cluster member just restarted and
    /// hasn't received the room via `RoomRoster` gossip yet — see
    /// [`Self::retry_pending_room_joins`].
    pending_room_join_retries: HashMap<(String, String), PendingRoomJoinRetry>,
}

/// One in-flight seal of epoch key material to a room member.
#[derive(Debug, Clone)]
pub(super) struct PendingGroupKeyAck {
    pub(super) epoch: u8,
    pub(super) last_sent: std::time::Instant,
    pub(super) attempts: u8,
}

/// Backoff state for one room's outstanding `SfuGroupKeyRequest`.
#[derive(Debug, Clone)]
pub(super) struct GroupKeyRequest {
    pub(super) last_sent: std::time::Instant,
    pub(super) attempts: u32,
}

/// A `SfuJoin` awaiting retry after a transient `room_absent` denial.
#[derive(Debug, Clone)]
pub(super) struct PendingRoomJoinRetry {
    pub(super) last_sent: std::time::Instant,
    pub(super) attempts: u8,
}

type PortalRelayReply = tokio::sync::oneshot::Sender<Option<Arc<QuicRelayClient>>>;

impl ConnectionManager {
    /// Freshness window for post-handshake signaling (seconds).
    pub(super) const MAX_MESSAGE_AGE_SECS: f64 = 300.0;

    /// Create a manager and split it into channels + a runnable future.
    ///
    /// Returns `(cmd_tx, event_rx, task_future)`. Call `tokio::spawn(task_future)`.
    pub fn split(
        identity: Arc<Identity>,
        peer_store: Arc<RwLock<PeerStore>>,
    ) -> (
        mpsc::Sender<ConnectionCommand>,
        mpsc::Receiver<ConnectionEvent>,
        impl std::future::Future<Output = ()> + Send,
    ) {
        Self::split_with_device(identity, peer_store, None)
    }

    /// Root-authorized endpoint session. The device identifier must come from
    /// this profile's persistent DeviceKey, never from a copied backup.
    pub fn split_with_device(
        identity: Arc<Identity>,
        peer_store: Arc<RwLock<PeerStore>>,
        device_id: Option<doubleslash_features::DeviceId>,
    ) -> (
        mpsc::Sender<ConnectionCommand>,
        mpsc::Receiver<ConnectionEvent>,
        impl std::future::Future<Output = ()> + Send,
    ) {
        // Build the feature registry and bind the three first-party
        // client modules. `register_client_modules` registers them as
        // advertisement-only — message hooks are wired separately by
        // higher-level managers (chat, file). Failures here are
        // unrecoverable configuration bugs.
        let feature_registry = Arc::new(FeatureRegistry::new());
        if let Err(e) =
            doubleslash_features::client_modules::register_client_modules_with_video_codecs(
                &feature_registry,
                crate::video::codec::available_codecs(),
            )
        {
            error!("failed to seed feature registry: {e}");
        }
        let (cmd_tx, event_rx, fut) = Self::split_with_registry_and_device(
            identity,
            peer_store,
            Arc::clone(&feature_registry),
            device_id,
        );
        // Drop the registry handle here — the manager owns its own clone.
        drop(feature_registry);
        (cmd_tx, event_rx, fut)
    }

    /// Reuse an externally constructed feature registry with an explicit
    /// endpoint identity. The registry must already contain the first-party
    /// modules from [`register_client_modules`].
    pub fn split_with_registry_and_device(
        identity: Arc<Identity>,
        peer_store: Arc<RwLock<PeerStore>>,
        feature_registry: Arc<FeatureRegistry>,
        device_id: Option<doubleslash_features::DeviceId>,
    ) -> (
        mpsc::Sender<ConnectionCommand>,
        mpsc::Receiver<ConnectionEvent>,
        impl std::future::Future<Output = ()> + Send,
    ) {
        let (cmd_tx, event_rx, mut mgr) = Self::construct(identity, peer_store, feature_registry);
        mgr.device_id = device_id;
        (cmd_tx, event_rx, mgr.run_inner())
    }

    /// Build a manager plus its command/event channel endpoints. Shared by
    /// [`Self::split_with_registry_and_device`] (which returns `run_inner`) and the test
    /// harness (which drives the manager's methods directly).
    fn construct(
        identity: Arc<Identity>,
        peer_store: Arc<RwLock<PeerStore>>,
        feature_registry: Arc<FeatureRegistry>,
    ) -> (
        mpsc::Sender<ConnectionCommand>,
        mpsc::Receiver<ConnectionEvent>,
        Self,
    ) {
        let (event_tx, event_rx) = mpsc::channel::<ConnectionEvent>(1024);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ConnectionCommand>(64);
        let (voice, direct_voice_rx) = mpsc::channel(64);
        let (video, direct_video_rx) = mpsc::channel(256);
        let (content_audio, direct_content_audio_rx) = mpsc::channel(32);
        let (internal_tx, internal_rx) = mpsc::channel::<InternalEvent>(128);
        // 32 x 256 KiB caps queued reliable payloads at 8 MiB across nodes.
        let (relay_signaling_tx, relay_signaling_rx) = mpsc::channel(32);
        let (relay_voice_tx, relay_voice_rx) = mpsc::channel(64);
        let (relay_game_tx, relay_game_rx) = mpsc::channel(64);
        let (relay_video_tx, relay_video_rx) = mpsc::channel(256);
        let (relay_content_audio_tx, relay_content_audio_rx) = mpsc::channel(32);

        let mgr = Self {
            device_id: None,
            room_device_rosters: HashMap::new(),
            own_room_key_rounds: HashMap::new(),
            outdated_own_device_rooms: HashSet::new(),
            own_room_sync: device_session::OwnRoomSync::default(),
            device_calls: HashMap::new(),
            identity,
            peer_store,
            event_tx,
            cmd_rx,
            peers: HashMap::new(),
            quic_peer_aliases: HashMap::new(),
            supernodes: HashMap::new(),
            cluster_members: HashMap::new(),
            pending_failover_rejoin: HashMap::new(),
            failover_in_progress: HashSet::new(),
            failover_pending_room: None,
            failover_confirm_from: HashSet::new(),
            quic_endpoint: None,
            quic_socket: None,
            network_handover: None,
            internal_tx,
            internal_rx,
            direct_media: super::quic::MediaSenders {
                voice,
                video,
                content_audio,
            },
            direct_voice_rx,
            direct_video_rx,
            direct_content_audio_rx,
            pending_invites: HashMap::new(),
            issued_invites: HashMap::new(),
            file_mgr: FileTransferManager::new(),
            room_file_mgr: FileTransferManager::new(),
            offers_in_preparation: HashSet::new(),
            feature_registry,
            peer_capabilities: HashMap::new(),
            room_members: HashSet::new(),
            feature_trust: FeatureTrustStore::new(),
            current_room_id: String::new(),
            current_supernode_id: String::new(),
            chat_active_rooms: HashSet::new(),
            quic_relays: HashMap::new(),
            transport_generation: 0,
            relay_connects_in_flight: HashMap::new(),
            pending_portal_relays: HashMap::new(),
            replay_guard: ReplayGuard::new(Self::MAX_MESSAGE_AGE_SECS),
            transport_stats: HashMap::new(),
            peer_presence_seen: HashMap::new(),
            own_device_presence: HashMap::new(),
            own_devices_reported: 0,
            supernode_ping: HashMap::new(),
            pending_materialize: HashMap::new(),
            pending_private_room_joins: HashSet::new(),
            pending_private_room_subscribes: HashSet::new(),
            pending_room_invite_entries: HashMap::new(),
            relay_voice_tx,
            relay_voice_rx,
            relay_signaling_tx,
            relay_signaling_rx,
            relay_game_tx,
            relay_game_rx,
            relay_video_tx,
            relay_video_rx,
            relay_content_audio_tx,
            relay_content_audio_rx,
            room_relay_fail_streak: 0,
            room_relay_cooldown_frames: 0,
            voice_hold: VoiceUplinkHold::new(),
            group_keys: SenderKeysGroup::new(),
            room_group_members: HashMap::new(),
            room_voice_members: HashMap::new(),
            room_audio_seq: 0,
            room_video_seq: 0,
            room_content_audio_seq: 0,
            direct_content_audio_seq: HashMap::new(),
            direct_video_seq: HashMap::new(),
            video_reassembler: crate::video::fragment::Reassembler::new(),
            video_keyframe_last: HashMap::new(),
            video_subscriptions: None,
            local_video_active: false,
            pending_join_space_creds: HashMap::new(),
            room_creds: HashMap::new(),
            pending_room_rotations: HashMap::new(),
            unpersisted_room_certs: HashSet::new(),
            pending_group_key_acks: HashMap::new(),
            group_key_requests: HashMap::new(),
            default_room_slots: Vec::new(),
            trust_invites_sent: HashMap::new(),
            trust_invites_received: HashMap::new(),
            pending_peer_reconnects: HashMap::new(),
            direct_fallback: DirectFallbackCoordinator::new(),
            public_quic_hint: None,
            punch_registered: HashMap::new(),
            upnp_cmd: None,
            pending_call_fallback_checks: HashMap::new(),
            pending_room_join_retries: HashMap::new(),
        };
        (cmd_tx, event_rx, mgr)
    }

    /// Test-only constructor: returns the manager itself (no run loop) so
    /// tests can call its `pub(super)` methods directly, plus the app event
    /// receiver for asserting emissions. The command channel is dropped —
    /// tests drive the manager through method calls, not commands.
    #[cfg(test)]
    pub(super) fn new_for_test(
        identity: Arc<Identity>,
        peer_store: Arc<RwLock<PeerStore>>,
    ) -> (Self, mpsc::Receiver<ConnectionEvent>) {
        let feature_registry = Arc::new(FeatureRegistry::new());
        if let Err(e) =
            doubleslash_features::client_modules::register_client_modules_with_video_codecs(
                &feature_registry,
                crate::video::codec::available_codecs(),
            )
        {
            panic!("failed to seed feature registry for test: {e}");
        }
        let (_cmd_tx, event_rx, mgr) = Self::construct(identity, peer_store, feature_registry);
        (mgr, event_rx)
    }

    /// Test-only: backdate a peer's last presence announce so the TTL sweep
    /// can be exercised without waiting `PRESENCE_TTL_S` in real time.
    #[cfg(test)]
    pub(super) fn test_set_presence_age(&mut self, peer_id: &str, age: Duration) {
        self.peer_presence_seen
            .insert(peer_id.to_owned(), Instant::now() - age);
    }

    /// Test-only: what `ConnectionCommand::AcceptFile` runs.
    #[cfg(test)]
    pub(super) async fn test_accept_file(&mut self, transfer_id: &str) {
        self.accept_inbound_file(transfer_id).await;
    }

    /// Test-only: the room file manager, to seed inbound offers and pulls.
    #[cfg(test)]
    pub(super) fn test_room_file_mgr(&mut self) -> &mut FileTransferManager {
        &mut self.room_file_mgr
    }

    /// Test-only: the 1:1 file manager.
    #[cfg(test)]
    pub(super) fn test_file_mgr(&mut self) -> &mut FileTransferManager {
        &mut self.file_mgr
    }

    /// Test-only: one pump tick, including the voice-hold budget.
    #[cfg(test)]
    pub(super) async fn test_pump_files(&mut self) {
        self.pump_room_file_streams().await;
    }

    /// Test-only: hold file bytes off the uplink for `hold`.
    #[cfg(test)]
    pub(super) fn test_hold_voice(&self, hold: Duration) {
        self.voice_hold.extend(hold);
    }

    /// Test-only: clear the voice hold and the WebSocket cooldown flag.
    #[cfg(test)]
    pub(super) fn test_release_voice_hold(&self) {
        self.voice_hold.release();
    }

    /// Test-only: clear the wire deadline and leave the WebSocket cooldown flag.
    #[cfg(test)]
    pub(super) fn test_release_voice_wire(&self) {
        self.voice_hold.release_wire();
    }

    /// Test-only: room voice is on the WebSocket.
    #[cfg(test)]
    pub(super) fn test_set_voice_ws_cooldown(&self, active: bool) {
        self.voice_hold.set_ws_cooldown(active);
    }

    /// Test-only: what `ConnectionCommand::SendSfuFile` runs.
    #[cfg(test)]
    pub(super) fn test_send_room_file(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        path: &str,
        transfer_id: &str,
    ) {
        self.prepare_offer(
            OfferTarget::Room {
                supernode_id: supernode_id.to_owned(),
                room_id: room_id.to_owned(),
            },
            "a.bin".to_owned(),
            path.to_owned(),
            transfer_id.to_owned(),
            "room_file".to_owned(),
            crate::file_transfer::OFFER_TTL_SECS,
        );
    }

    /// Test-only: the check `ConnectionCommand::RevokeFile` makes first.
    #[cfg(test)]
    pub(super) fn test_withdraw_offer_in_preparation(&mut self, transfer_id: &str) -> bool {
        self.withdraw_offer_in_preparation(transfer_id)
    }

    /// Test-only: wait for the next internal event, such as a finished hash,
    /// and handle it as the run loop would.
    #[cfg(test)]
    pub(super) async fn test_handle_next_internal_event(&mut self) {
        let ev = tokio::time::timeout(Duration::from_secs(10), self.internal_rx.recv())
            .await
            .expect("an internal event within 10 s")
            .expect("internal channel open");
        self.handle_internal_event(ev).await;
    }

    /// Test-only: whether a peer currently counts as present via the relay.
    #[cfg(test)]
    pub(super) fn test_presence_is_fresh(&self, peer_id: &str) -> bool {
        self.peer_presence_seen.contains_key(peer_id)
    }

    /// Test-only: register a fake, already-connected supernode WS session and
    /// return the receiver side of its outbound queue, so tests can assert
    /// exactly which frames the manager routed to which supernode.
    #[cfg(test)]
    pub(super) fn test_add_supernode_session(
        &mut self,
        supernode_id: &str,
    ) -> mpsc::Receiver<WsMessage> {
        let (send_tx, send_rx) = mpsc::channel::<WsMessage>(64);
        self.supernodes.insert(
            supernode_id.to_owned(),
            SupernodeSession {
                generation: 0,
                peer_id: supernode_id.to_owned(),
                ws_url: "ws://test.invalid:34935".to_owned(),
                ws_candidates: Arc::new(std::sync::Mutex::new(vec![
                    "ws://test.invalid:34935".to_owned()
                ])),
                send_tx,
                connected: true,
                ws_task: tokio::spawn(async {}),
                reconnect_now: Arc::new(Notify::new()),
            },
        );
        send_rx
    }

    /// Test-only: inject a connected direct QUIC peer session.
    ///
    /// The counterpart to [`Self::test_add_supernode_session`] for the direct
    /// lane. Without it the peer-to-peer media paths cannot be exercised at
    /// all — every one of them requires `peers[id].quic_out_tx` to be live, so
    /// they silently no-op in tests and only the relay lane gets covered.
    #[cfg(test)]
    pub(super) fn test_add_peer_session(&mut self, peer_id: &str) -> mpsc::Receiver<PeerOutbound> {
        let (out_tx, out_rx) = mpsc::channel::<PeerOutbound>(64);
        let out_tx = super::internal::PeerSender::Capture(out_tx);
        self.peers.insert(
            peer_id.to_owned(),
            PeerConnection {
                peer_id: peer_id.to_owned(),
                state: PeerConnectionState::Connected,
                quic_out_tx: Some(out_tx.clone()),
                connected_at: Some(std::time::Instant::now()),
                endpoints: [(None, (0, out_tx))].into_iter().collect(),
            },
        );
        out_rx
    }

    /// Test-only: put the manager in SFU room mode for `room_id` on
    /// `supernode_id`, as a completed `SfuJoin` would.
    #[cfg(test)]
    pub(super) fn test_set_room(&mut self, supernode_id: &str, room_id: &str) {
        self.current_supernode_id = supernode_id.to_owned();
        self.current_room_id = room_id.to_owned();
    }

    /// Test-only: the voice room the manager is in, as `(node, room)`.
    #[cfg(test)]
    pub(super) fn test_current_room(&self) -> (String, String) {
        (
            self.current_supernode_id.clone(),
            self.current_room_id.clone(),
        )
    }

    /// Test-only: install a connected relay for `supernode_id`, as a finished
    /// `RelayClientReady` would.
    #[cfg(test)]
    pub(super) fn test_install_relay(&mut self, supernode_id: &str, relay: Arc<QuicRelayClient>) {
        self.quic_relays.insert(supernode_id.to_owned(), relay);
    }

    /// Test-only: whether a relay entry is held for `supernode_id`.
    #[cfg(test)]
    pub(super) fn test_has_relay(&self, supernode_id: &str) -> bool {
        self.quic_relays.contains_key(supernode_id)
    }

    /// Test-only: end the current network handover window now and run the
    /// expiry the reconnect tick would.
    #[cfg(test)]
    pub(super) async fn test_expire_network_handover(&mut self) {
        self.test_end_network_handover_window();
        self.expire_network_handover().await;
    }

    /// Test-only: the key slot `room_id` reached through `node` keys under,
    /// claimed as a real membership update would claim it. The other
    /// group-key helpers take a slot; for any room but `default` that is the
    /// room id itself.
    #[cfg(test)]
    pub(super) fn test_key_slot(&mut self, node: &str, room_id: &str) -> String {
        self.claim_key_slot(node, room_id)
    }

    /// Test-only: mint a real group key for `slot`, as being elected keyer
    /// would. Room chat deliberately fails closed without one, so any test
    /// exercising the room text path has to establish keying first.
    #[cfg(test)]
    pub(super) fn test_mint_group_key(&mut self, slot: &str) {
        self.group_keys.new_owner_epoch(slot);
    }

    /// Test-only: seal a room file chunk under `slot`'s current key, as a
    /// member holding the same key would.
    #[cfg(test)]
    pub(super) fn test_seal_room_chunk(
        &self,
        slot: &str,
        sender: &str,
        transfer_id: &str,
        chunk_index: u64,
        data: &[u8],
    ) -> Option<(u8, Vec<u8>)> {
        crate::group_key::seal_file_chunk(
            &self.slot_keys(slot),
            "default",
            sender,
            transfer_id,
            chunk_index,
            data,
        )
    }

    /// Test-only: rotate `slot`'s group key without distributing it — the
    /// state a rotation some member never heard about leaves behind.
    #[cfg(test)]
    pub(super) fn test_rotate_group_key(&mut self, slot: &str) -> u8 {
        self.group_keys.rotate(slot).0
    }

    /// Test-only: the epoch this manager seals `slot`'s traffic under.
    #[cfg(test)]
    pub(super) fn test_group_key_epoch(&self, slot: &str) -> u8 {
        crate::group_key::GroupKeySource::current_epoch(&self.group_keys, slot)
    }

    /// Test-only: pretend `slot`'s current epoch became current `by` ago.
    #[cfg(test)]
    pub(super) fn test_age_group_key(&mut self, slot: &str, by: Duration) {
        self.group_keys.backdate_current_epoch(slot, by);
    }

    /// Test-only: record `members` as `supernode_id`'s snapshot of `room_id`,
    /// without the keying a real `SfuMembers` would set off.
    #[cfg(test)]
    pub(super) fn test_set_room_members(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        members: &[String],
    ) {
        self.room_group_members.insert(
            format!("{supernode_id}:{room_id}"),
            members.iter().cloned().collect(),
        );
    }

    #[cfg(test)]
    pub(super) fn test_dial_generation(&self, node: &str) -> u64 {
        self.relay_connects_in_flight[node].generation
    }

    #[cfg(test)]
    pub(super) fn test_relay_connects_in_flight(&self) -> usize {
        self.relay_connects_in_flight.len()
    }

    /// Test-only forwarders for the media send paths, which live in the
    /// `peer_session` / `room_session` submodules.
    #[cfg(test)]
    pub(super) async fn test_send_audio_datagram(&self, peer_id: &str, opus: Vec<u8>) {
        self.send_audio_datagram(peer_id, opus).await;
    }

    #[cfg(test)]
    pub(super) async fn test_send_video_datagram(
        &mut self,
        peer_id: &str,
        encoded: Vec<u8>,
        keyframe: bool,
    ) {
        self.send_video_datagram(
            peer_id,
            encoded,
            keyframe,
            doubleslash_features::video_codec::VideoCodec::Stub,
            0,
        )
        .await;
    }

    /// Test-only forwarders for the room lane. These live in `room_session`
    /// as `pub(super)` to `manager`, one level narrower than `tests` needs.
    #[cfg(test)]
    pub(super) async fn test_send_room_audio(&mut self, opus_data: Vec<u8>) {
        self.send_room_audio(opus_data).await;
    }

    #[cfg(test)]
    pub(super) async fn test_send_room_content_audio(&mut self, opus: Vec<u8>, pts_us: u64) {
        self.send_room_content_audio(opus, pts_us).await;
    }

    #[cfg(test)]
    pub(super) async fn test_send_content_audio_datagram(
        &mut self,
        peer_id: &str,
        opus: Vec<u8>,
        pts_us: u64,
    ) {
        self.send_content_audio_datagram(peer_id, opus, pts_us)
            .await;
    }

    #[cfg(test)]
    pub(super) async fn test_send_room_video(&mut self, encoded: Vec<u8>, keyframe: bool) {
        self.send_room_video(
            encoded,
            keyframe,
            doubleslash_features::video_codec::VideoCodec::Stub,
            0,
        )
        .await;
    }

    #[cfg(test)]
    pub(super) async fn test_send_video_state(&mut self, active: bool, direct: Option<String>) {
        self.send_video_state(active, direct).await;
    }

    /// Test-only: drive the join-time replay directly, as an inbound
    /// `SfuPeerJoined` for `room_id` would.
    #[cfg(test)]
    pub(super) async fn test_reannounce_video_state(&mut self, room_id: &str) {
        self.reannounce_video_state(room_id).await;
    }

    /// Test-only: this manager's own `public_id`, as rosters spell it.
    #[cfg(test)]
    pub(super) fn test_public_id(&self) -> String {
        self.identity.public_id()
    }

    /// Test-only: one node's `SfuMembers` for `room_id`, past signature checks.
    #[cfg(test)]
    pub(super) async fn test_apply_room_rosters(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        members: &[String],
        chat_members: &[String],
    ) {
        self.apply_room_rosters(supernode_id, room_id, members, chat_members)
            .await;
    }

    /// Test-only: one node's `SfuPeerJoined` for `room_id`, past signature checks.
    #[cfg(test)]
    pub(super) async fn test_apply_room_peer_joined(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        peer_id: &str,
    ) {
        self.apply_room_peer_joined(supernode_id, room_id, peer_id)
            .await;
    }

    #[cfg(test)]
    pub(super) async fn test_set_video_subscriptions(&mut self, senders: Vec<String>) {
        self.send_video_subscriptions(senders, false).await;
    }

    /// Test-only: the failover replay, as a `SfuMembers` from a sibling would
    /// trigger it.
    #[cfg(test)]
    pub(super) async fn test_resend_video_subscriptions(&mut self) {
        self.resend_video_subscriptions().await;
    }

    #[cfg(test)]
    pub(super) async fn test_send_sfu_chat(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        body: &str,
        sender_handle: &str,
        message_id: &str,
    ) {
        self.send_sfu_chat(supernode_id, room_id, body, sender_handle, message_id)
            .await;
    }

    /// Test-only: arm a `room_absent` retry as if a denied `SfuJoin` had just
    /// been received, so tests can drive [`Self::retry_pending_room_joins`]
    /// without wiring up the full signed-inbound dispatch pipeline.
    #[cfg(test)]
    pub(super) fn test_arm_room_join_retry(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        attempts: u8,
        last_sent: std::time::Instant,
    ) {
        self.pending_room_join_retries.insert(
            (supernode_id.to_owned(), room_id.to_owned()),
            PendingRoomJoinRetry {
                last_sent,
                attempts,
            },
        );
    }

    /// Test-only: seed an in-flight materialize-only create count directly,
    /// so tests can reproduce N outstanding `CreateRoom(materialize_only)`
    /// requests for the same room without wiring up `send_room_create`.
    #[cfg(test)]
    pub(super) fn test_seed_pending_materialize(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        count: u32,
    ) {
        self.pending_materialize
            .insert(room_scope_key(supernode_id, room_id), count);
    }

    /// Test-only forwarder: [`Self::take_pending_materialize`] lives in the
    /// `inbound` submodule.
    #[cfg(test)]
    pub(super) fn test_take_pending_materialize(
        &mut self,
        supernode_id: &str,
        room_id: &str,
    ) -> bool {
        self.take_pending_materialize(supernode_id, room_id)
    }

    /// Test-only forwarder: [`Self::retry_pending_room_joins`] is
    /// `pub(super)` to `manager`, one level narrower than `tests` needs.
    #[cfg(test)]
    pub(super) async fn test_retry_pending_room_joins(&mut self) {
        self.retry_pending_room_joins().await;
    }

    pub(super) async fn run_inner(mut self) {
        info!("ConnectionManager started");

        // Started before the QUIC endpoint is bound so a gateway is usually
        // discovered by the time there is a port worth mapping. Discovery is
        // best effort in every sense: a router with UPnP disabled, or an ISP
        // running carrier-grade NAT, simply never produces a usable mapping,
        // and the hole-punch path carries those networks instead.
        {
            let (upnp_cmd, mut upnp_events, upnp_fut) = crate::upnp::UPnPManager::split();
            tokio::spawn(upnp_fut);
            let internal_tx = self.internal_tx.clone();
            tokio::spawn(async move {
                while let Some(ev) = upnp_events.recv().await {
                    match ev {
                        crate::upnp::UpnpEvent::GatewayDiscovered { external_ip } => {
                            let _ = internal_tx
                                .send(InternalEvent::UpnpGateway { external_ip })
                                .await;
                        }
                        crate::upnp::UpnpEvent::MappingAdded { external_port, .. } => {
                            info!("[upnp] mapped external port {external_port}");
                        }
                        crate::upnp::UpnpEvent::Unavailable => {
                            debug!("[upnp] no gateway on this network");
                        }
                        crate::upnp::UpnpEvent::Error(e) => debug!("[upnp] {e}"),
                        crate::upnp::UpnpEvent::MappingRemoved { .. } => {}
                    }
                }
            });
            self.upnp_cmd = Some(upnp_cmd);
        }

        // Every direct-P2P profile keeps a stable listener port when possible.
        // Multiple local profiles naturally occupy consecutive ports.
        let (direct_p2p_enabled, direct_p2p_port) = load_direct_p2p_settings();
        if direct_p2p_enabled {
            self.ensure_quic_endpoint(direct_p2p_port);
        } else {
            info!("Direct P2P listener disabled; using supernode connectivity");
        }

        // Reconnect trusted direct peers that were accepted with an endpoint.
        if direct_p2p_enabled {
            let direct_peers: Vec<(String, Vec<(String, u16)>)> = {
                let store = self.peer_store.read();
                store
                    .auto_connect_peers()
                    .into_iter()
                    .filter(|record| !record.is_supernode)
                    .map(|record| {
                        (
                            record.peer_id.clone(),
                            peer_session::peer_quic_endpoints(record),
                        )
                    })
                    .collect()
            };
            for (peer_id, candidates) in direct_peers {
                // A peer whose only known address is loopback is not reachable
                // from here at all: dialing it would fail on every reconnect
                // tick and never improve. That is exactly the case a hole
                // punch exists for, so spend the round trip instead.
                let reachable = candidates
                    .iter()
                    .any(|(host, _)| !peer_session::is_local_only_host(host));
                if !reachable {
                    self.request_hole_punch(&peer_id).await;
                }
                if let Some((host, port)) = candidates.into_iter().next() {
                    self.connect_direct_quic(&peer_id, &host, port).await;
                }
            }
        }

        // Connect to known supernodes from peer store.
        // Key by identity_pub (base64url Ed25519 pubkey) so that outbound
        // signaling messages addressed to the supernode (target=identity_pub)
        // match the supernode's own `our_id` check and are handled directly
        // rather than relayed to a non-existent peer.
        let supernode_hints: Vec<(String, Vec<String>)> = {
            let store = self.peer_store.read();
            store
                .supernodes()
                .iter()
                .map(|r| (r.identity_pub.clone(), r.relay_hints.clone()))
                .collect()
        };
        for (identity_pub, hints) in supernode_hints {
            // Ordered, de-duplicated WS candidates (rotate on failure).
            let candidates = build_ws_candidates_from_hints(None, &hints);
            if candidates.is_empty() {
                warn!(
                    "Supernode {} has no relay hints — skipping WS connect",
                    &identity_pub[..8.min(identity_pub.len())]
                );
                continue;
            }
            self.connect_supernode_ws(identity_pub, candidates).await;
        }

        // Main event loop
        let mut ping_interval = tokio::time::interval(Duration::from_secs(PING_INTERVAL_S));
        let mut stats_interval = tokio::time::interval(Duration::from_secs(2));
        let mut group_key_retry =
            tokio::time::interval(Duration::from_millis(GROUP_KEY_RETRY_INTERVAL_MS));
        // Don't immediately fire a full retry storm on startup.
        group_key_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut peer_reconnect_interval =
            tokio::time::interval(Duration::from_secs(PEER_RECONNECT_TICK_S));
        peer_reconnect_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut room_join_retry_interval =
            tokio::time::interval(Duration::from_millis(ROOM_JOIN_RETRY_TICK_MS));
        room_join_retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Drives outbound room file streaming. `Delay` (not `Burst`) so a slow
        // turn does not queue up catch-up ticks that would defeat the pacing.
        let mut file_pump_interval =
            tokio::time::interval(Duration::from_millis(ROOM_FILE_PUMP_TICK_MS));
        file_pump_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut transfer_gc_interval = tokio::time::interval(Duration::from_secs(60));
        transfer_gc_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut presence_interval = tokio::time::interval(Duration::from_secs(PRESENCE_INTERVAL_S));
        presence_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                // App-layer commands
                Some(cmd) = self.cmd_rx.recv() => {
                    match cmd {
                        ConnectionCommand::Shutdown => {
                            info!("ConnectionManager shutting down");
                            // Leaving a mapping behind would hold a hole open
                            // in the user's router until its lease expires.
                            if let Some(tx) = &self.upnp_cmd {
                                let _ = tx.try_send(crate::upnp::UpnpCommand::RemoveAll);
                            }
                            if let Some(ep) = &self.quic_endpoint {
                                ep.close(0u32.into(), b"shutdown");
                            }
                            break;
                        }
                        ConnectionCommand::SendMessage(msg) => {
                            self.dispatch_outbound(msg).await;
                        }
                        ConnectionCommand::ConnectDirect { peer_id, host, port } => {
                            // Manual dial resets automatic reconnect backoff.
                            self.cancel_peer_reconnect(&peer_id);
                            self.direct_fallback.cancel();
                            self.connect_direct_quic(&peer_id, &host, port).await;
                            self.emit_peer_session_state(&peer_id);
                        }
                        ConnectionCommand::StartDirectCallFallback { peer_id } => {
                            self.start_direct_call_fallback(&peer_id).await;
                        }
                        ConnectionCommand::RequestRelay { supernode_id } => {
                            self.request_relay(&supernode_id).await;
                        }
                        ConnectionCommand::StartQuicServer { port } => {
                            self.ensure_quic_endpoint(port);
                            info!("QUIC server listening on port {port}");
                        }
                        ConnectionCommand::ConfigureDirectP2p { enabled, port } => {
                            if let Some(endpoint) = self.quic_endpoint.take() {
                                endpoint.close(0u32.into(), b"listener reconfigured");
                            }
                            // Releases the port, so the listener can be
                            // re-created on it.
                            self.quic_socket = None;
                            if enabled {
                                self.ensure_quic_endpoint(port);
                            } else {
                                self.pending_peer_reconnects.clear();
                                info!("Direct P2P listener disabled by onboarding");
                            }
                        }
                        ConnectionCommand::JoinRoom { supernode_id, room_id } => {
                            // An explicit join replaces the voice selection, so a
                            // failover saved for the room we were in must not
                            // resume over this one when its node returns.
                            self.take_over_voice_selection();
                            self.current_supernode_id = supernode_id.clone();
                            self.current_room_id = room_id.clone();
                            // Nothing buffered or remembered from a previous
                            // room describes this one; see `Reassembler::clear`.
                            self.video_reassembler.clear();
                            if !self.send_room_join(&supernode_id, &room_id).await {
                                continue;
                            }
                            self.chat_active_rooms.insert(room_scope_key(&supernode_id, &room_id));
                            // The join is on the wire first. The subscribe that
                            // follows names this room, including an empty watch
                            // set the UI published before the room existed.
                            self.resend_video_subscriptions().await;
                            // Establish a QUIC relay session for low-latency room
                            // audio (datagrams instead of WS).
                            self.ensure_room_relay(&supernode_id).await;
                        }
                        ConnectionCommand::JoinRoomWithInvite { supernode_id, room_id, invite_token } => {
                            // Pending key must match the *live* host that will
                            // answer (B/C after A is down). UI still passes the
                            // invite supernode (A); live_room_route rewrites.
                            self.take_over_voice_selection();
                            let route = self.live_room_route(&supernode_id);
                            self.current_supernode_id = route.clone();
                            self.current_room_id = room_id.clone();
                            self.video_reassembler.clear();
                            if !self.send_room_invite(&route, &room_id, &invite_token).await {
                                self.local_join_failed(&route, &room_id);
                                continue;
                            }
                            self.chat_active_rooms.insert(room_scope_key(&route, &room_id));
                            for node in [&route, &supernode_id] {
                                self.pending_private_room_joins.insert(room_scope_key(node, &room_id));
                            }
                            self.ensure_room_relay(&route).await;
                        }
                        ConnectionCommand::LeaveRoom {
                            supernode_id,
                            room_id,
                        } => {
                            self.leave_room_voice(&supernode_id, &room_id).await;
                        }
                        ConnectionCommand::RemoveSupernode { supernode_id } => {
                            self.remove_supernode(&supernode_id).await;
                        }
                        ConnectionCommand::NetworkChanged => {
                            self.handle_network_changed();
                        }
                        ConnectionCommand::SubscribeRoomChat { supernode_id, room_id } => {
                            self.subscribe_room_chat(&supernode_id, &room_id, "").await;
                        }
                        ConnectionCommand::SubscribeRoomChatWithInvite {
                            supernode_id,
                            room_id,
                            invite_token,
                        } => {
                            self.subscribe_room_chat(&supernode_id, &room_id, &invite_token)
                                .await;
                        }
                        ConnectionCommand::UnsubscribeRoomChat { supernode_id, room_id } => {
                            let room_key = room_scope_key(&supernode_id, &room_id);
                            self.chat_active_rooms.remove(&room_key);
                            // Drop keys only when we are not still voicing this room.
                            let still_voice = self.current_room_id == room_id
                                && self.current_supernode_id == supernode_id;
                            if !still_voice {
                                self.forget_room_keys(&supernode_id, &room_id);
                                self.room_group_members.remove(&room_key);
                                self.room_voice_members.remove(&room_key);
                                self.forget_room_device_scope(&supernode_id, &room_id);
                            }
                            self.send_room_unsubscribe(&supernode_id, &room_id).await;
                        }
                        ConnectionCommand::SendAudioFrame { peer_id, opus_data } => {
                            self.send_audio_datagram(&peer_id, opus_data).await;
                        }
                        ConnectionCommand::SendRoomAudio { opus_data } => {
                            self.send_room_audio(opus_data).await;
                        }
                        ConnectionCommand::SendVideoFrame { peer_id, encoded, keyframe, codec, pts_us } => {
                            self.send_video_datagram(&peer_id, encoded, keyframe, codec, pts_us).await;
                        }
                        ConnectionCommand::SendRoomVideo { encoded, keyframe, codec, pts_us } => {
                            self.send_room_video(encoded, keyframe, codec, pts_us).await;
                        }
                        ConnectionCommand::SendContentAudio {
                            peer_id,
                            opus,
                            pts_us,
                        } => {
                            self.send_content_audio_datagram(&peer_id, opus, pts_us)
                                .await;
                        }
                        ConnectionCommand::SendRoomContentAudio { opus, pts_us } => {
                            self.send_room_content_audio(opus, pts_us).await;
                        }
                        ConnectionCommand::SendVideoState { active, direct_peer } => {
                            self.send_video_state(active, direct_peer).await;
                        }
                        ConnectionCommand::RequestVideoKeyframe { peer_id } => {
                            self.send_video_keyframe_request(&peer_id).await;
                        }
                        ConnectionCommand::SetVideoSubscriptions { senders } => {
                            self.send_video_subscriptions(senders, false).await;
                        }
                        ConnectionCommand::AnnounceSpaceRoot { supernode_id, root_json } => {
                            self.send_space_root_announce(&supernode_id, &root_json).await;
                        }
                        ConnectionCommand::SyncOwnRooms { snapshot, reply_wanted } => {
                            self.queue_own_room_sync(snapshot, reply_wanted).await;
                        }
                        ConnectionCommand::SendTyping { peer_id, is_typing } => {
                            self.send_typing(&peer_id, is_typing).await;
                        }
                        ConnectionCommand::SendSfuChat {
                            supernode_id,
                            room_id,
                            body,
                            sender_handle,
                            message_id,
                        } => {
                            self.send_sfu_chat(
                                &supernode_id,
                                &room_id,
                                &body,
                                &sender_handle,
                                &message_id,
                            )
                            .await;
                        }
                        ConnectionCommand::SendSfuFile { supernode_id, room_id, rel_path, path, transfer_id, purpose, offer_ttl_secs } => {
                            self.prepare_offer(
                                OfferTarget::Room { supernode_id, room_id },
                                rel_path,
                                path,
                                transfer_id,
                                purpose,
                                offer_ttl_secs,
                            );
                        }
                        ConnectionCommand::BlockPeer { peer_id, label, purge_messages } => {
                            self.apply_identity_block(&peer_id, &label, true, purge_messages).await;
                        }
                        ConnectionCommand::UnblockPeer { peer_id } => {
                            self.set_identity_blocked(&peer_id, "", false).await;
                        }
                        ConnectionCommand::SendCapabilityAnnounce { peer_id } => {
                            self.send_capability_announce(&peer_id).await;
                        }
                        ConnectionCommand::SendCapabilityInvoke { peer_id, feature_id, params, channel_hint } => {
                            self.send_capability_invoke(&peer_id, &feature_id, params, channel_hint).await;
                        }
                        ConnectionCommand::SetFeatureTrust { peer_id, feature_id, allow } => {
                            self.feature_trust.set(&feature_id, &peer_id, allow);
                            debug!(
                                "[feature_trust] decision recorded: feature='{}' peer={} allow={}",
                                feature_id,
                                &peer_id[..8.min(peer_id.len())],
                                allow
                            );
                        }
                        ConnectionCommand::SetRoomMembers { members } => {
                            self.room_members = members.into_iter().collect();
                            debug!("[capabilities] room member set updated ({} members)", self.room_members.len());
                        }
                        ConnectionCommand::RequestRoomList { supernode_id } => {
                            self.send_room_list_request(&supernode_id).await;
                        }
                        ConnectionCommand::AcceptInvite { invite_url } => {
                            self.handle_accept_invite(invite_url).await;
                        }
                        ConnectionCommand::SendTrustInvite {
                            room_id,
                            member_public_id,
                        } => {
                            self.send_trust_invite(&room_id, &member_public_id).await;
                        }
                        ConnectionCommand::GenerateInvite { reply_tx } => {
                            let _ = reply_tx.send(self.generate_invite_url());
                        }
                        ConnectionCommand::GenerateRoomInvite {
                            supernode_id,
                            room_id,
                            room_name,
                            room_type,
                            invite_token,
                            space_root,
                            space_proof,
                            space_grant,
                            reply_tx,
                        } => {
                            let _ = reply_tx.send(self.generate_room_invite_url(
                                &supernode_id,
                                &room_id,
                                &room_name,
                                &room_type,
                                &invite_token,
                                &space_root,
                                &space_proof,
                                &space_grant,
                            ));
                        }
                        ConnectionCommand::SendFile { peer_id, rel_path, path, transfer_id, purpose, offer_ttl_secs } => {
                            self.prepare_offer(
                                OfferTarget::Peer { peer_id },
                                rel_path,
                                path,
                                transfer_id,
                                purpose,
                                offer_ttl_secs,
                            );
                        }
                        ConnectionCommand::AcceptFile { transfer_id } => {
                            self.accept_inbound_file(&transfer_id).await;
                        }
                        ConnectionCommand::AcceptRoomFile { transfer_id } => {
                            self.accept_inbound_file(&transfer_id).await;
                        }
                        ConnectionCommand::RevokeFile { transfer_id } => {
                            // Room files are pulled from our own disk and the
                            // relay caches nothing, so dropping the offer really
                            // does revoke it: nobody can obtain the file after
                            // this. Peers who already downloaded keep their copy.
                            // One still being hashed has not been offered, so
                            // there is nobody to tell.
                            if self.withdraw_offer_in_preparation(&transfer_id) {
                                continue;
                            }
                            let route = self.room_file_mgr.outbound_route(&transfer_id);
                            let revoked = self.room_file_mgr.revoke_outbound(&transfer_id)
                                | self.file_mgr.revoke_outbound(&transfer_id);
                            if !revoked {
                                continue;
                            }
                            if let Some((room_id, host)) = route {
                                // The offer was advertised on `host`. The voice
                                // room may have moved since, or there may be none.
                                let sn = if host.is_empty() {
                                    self.current_supernode_id.clone()
                                } else {
                                    host
                                };
                                info!(
                                    "[room.file.v1] revoking transfer {} — sender deleted the message",
                                    &transfer_id[..8.min(transfer_id.len())]
                                );
                                self.send_file_revoke(&sn, &room_id, &transfer_id, None).await;
                            }
                        }
                        ConnectionCommand::DeclineRoomFile { transfer_id } => {
                            // Purely local: the originator never gets a request,
                            // so nothing is streamed and nothing is wasted.
                            self.room_file_mgr.discard_inbound(&transfer_id);
                            self.emit_event(ConnectionEvent::FileFailed {
                                transfer_id,
                                reason: "declined".to_owned(),
                                retryable: false,
                            });
                        }
                        ConnectionCommand::RejectFile { transfer_id } => {
                            let evs = self.file_mgr.reject_transfer(&transfer_id, "user_rejected");
                            self.dispatch_transfer_events(evs).await;
                        }
                        ConnectionCommand::CancelFile { transfer_id } => {
                            let evs = self.file_mgr.cancel_transfer(&transfer_id);
                            self.dispatch_transfer_events(evs).await;
                        }
                        ConnectionCommand::RetryFile { transfer_id } => {
                            self.retry_inbound_file(&transfer_id).await;
                        }
                        ConnectionCommand::FetchWebApp { supernode_id, path, query, reply_tx } => {
                            self.handle_fetch_web_app(supernode_id, path, query, reply_tx).await;
                        }
                        ConnectionCommand::PortalGameOpen { supernode_id, room, reply_tx } => {
                            let result = self.handle_portal_game_open(&supernode_id, &room).await;
                            let _ = reply_tx.send(result);
                        }
                        ConnectionCommand::PortalGameSend { supernode_id, payload, reply_tx } => {
                            let result = self.handle_portal_game_send(&supernode_id, &payload);
                            let _ = reply_tx.send(result);
                        }
                        ConnectionCommand::PortalGameClose { supernode_id } => {
                            self.handle_portal_game_close(&supernode_id).await;
                        }
                        ConnectionCommand::BroadcastAvatarConfig { peer_id, config_json } => {
                            self.send_avatar_config(&peer_id, &config_json).await;
                        }
                        ConnectionCommand::BroadcastAvatarConfigToAll { config_json } => {
                            let connected: Vec<String> = self.peers.iter()
                                .filter(|(_, p)| p.state == PeerConnectionState::Connected)
                                .map(|(id, _)| id.clone())
                                .collect();
                            for peer_id in connected {
                                self.send_avatar_config(&peer_id, &config_json).await;
                            }
                        }
                        ConnectionCommand::BroadcastHandleUpdate { peer_id, handle } => {
                            self.send_handle_update_with(&peer_id, &handle).await;
                        }
                        ConnectionCommand::BroadcastHandleUpdateToAll { handle } => {
                            let connected: Vec<String> = self
                                .peers
                                .iter()
                                .filter(|(_, p)| p.state == PeerConnectionState::Connected)
                                .map(|(id, _)| id.clone())
                                .collect();
                            for peer_id in connected {
                                self.send_handle_update_with(&peer_id, &handle).await;
                            }
                        }
                        ConnectionCommand::PublishRoomSecretRotation {
                            supernode_id, room_cert, invite_token, reply_tx
                        } => {
                            self.publish_room_secret_rotation(&supernode_id, room_cert, &invite_token, reply_tx).await;
                        }
                        ConnectionCommand::LearnRoomCredential {
                            room_cert,
                            invite_token,
                        } => {
                            self.learn_room_cert(room_cert, &invite_token);
                        }
                        ConnectionCommand::CreateRoom {
                            supernode_id,
                            room_name,
                            room_type,
                            room_id,
                            creator_id,
                            materialize_only,
                            invite_policy,
                            invite_token,
                            room_cert,
                        } => {
                            self.send_room_create(RoomCreateRequest {
                                supernode_id: &supernode_id,
                                room_name: &room_name,
                                room_type: &room_type,
                                room_id: room_id.as_deref(),
                                creator_id: creator_id.as_deref(),
                                materialize_only,
                                invite_policy: &invite_policy,
                                invite_token: &invite_token,
                                room_cert: &room_cert,
                            })
                            .await;
                        }
                    }
                }
                // Internal events from QUIC and WS tasks
                Some(ev) = self.internal_rx.recv() => {
                    self.handle_internal_event(ev).await;
                }
                Some((at, event)) = self.direct_voice_rx.recv() => {
                    if at.elapsed() <= Duration::from_millis(120) {
                        self.handle_internal_event(event).await;
                    }
                }
                Some((at, event)) = self.direct_video_rx.recv() => {
                    if at.elapsed() <= Duration::from_millis(250) {
                        self.handle_internal_event(event).await;
                    }
                }
                Some((at, event)) = self.direct_content_audio_rx.recv() => {
                    if at.elapsed() <= Duration::from_millis(250) {
                        self.handle_internal_event(event).await;
                    }
                }
                // Inbound signed signaling frames forwarded over a QUIC relay —
                // `SfuAudio` datagrams plus `room.chat.v1` / `room.file.v1`
                // frames from the reliable signaling stream. Re-inject each on
                // the normal inbound path so signature + freshness + quota +
                // dispatch run exactly as for the WebSocket route.
                Some(frame) = self.relay_signaling_rx.recv() => {
                    self.handle_relay_reinject(frame).await;
                }
                Some((at, frame)) = self.relay_voice_rx.recv() => {
                    if at.elapsed() <= Duration::from_millis(120) {
                        self.handle_relay_reinject(frame).await;
                    }
                }
                Some((at, game)) = self.relay_game_rx.recv() => {
                    if at.elapsed() > Duration::from_millis(250) { continue; }
                    self.emit_event(ConnectionEvent::PortalGameDatagram {
                        supernode_id: game.supernode_id,
                        payload: game.payload,
                    });
                }
                Some((at, video)) = self.relay_video_rx.recv() => {
                    if at.elapsed() > Duration::from_millis(250) { continue; }
                    // Charge inbound quota per fragment, against the relaying
                    // supernode: a flooding sender must be shed before we
                    // buffer its bytes. The real sender is not known until the
                    // fragment parses, and trusting a self-declared id for
                    // accounting would let one peer exhaust another's budget.
                    // Metered at the fan-out rate, not the per-sender one: this
                    // bucket is keyed on the supernode, so it holds every
                    // sender in the room at once.
                    let sn = video.supernode_id.clone();
                    if !self.check_inbound_fanout_quota(
                        "room.video.sfu",
                        &sn,
                        video.fragment.len(),
                    ) {
                        debug!(
                            "[room.video.sfu] inbound quota exceeded via {}; dropping fragment",
                            &sn[..8.min(sn.len())]
                        );
                    } else {
                        self.accept_video_fragment(&sn, &video.fragment, true).await;
                    }
                }
                Some((at, item)) = self.relay_content_audio_rx.recv() => {
                    if at.elapsed() > Duration::from_millis(250) { continue; }
                    // Charged against the relaying supernode for the same
                    // reason video is: the real sender is not known until the
                    // frame parses, and metering a self-declared id would let
                    // one peer spend another's budget.
                    let sn = item.supernode_id.clone();
                    if !self.check_inbound_feature_quota(
                        "room.audio.content.sfu",
                        &sn,
                        item.frame.len(),
                    ) {
                        debug!(
                            "[room.audio.content.sfu] inbound quota exceeded via {}; dropping",
                            &sn[..8.min(sn.len())]
                        );
                    } else {
                        self.accept_content_audio_frame(&sn, &item.frame, true).await;
                    }
                }
                // Accept incoming QUIC connections
                incoming = async {
                    match &mut self.quic_endpoint {
                        Some(ep) => ep.accept().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(inc) = incoming {
                        self.handle_incoming_quic(inc).await;
                    }
                }
                _ = ping_interval.tick() => {
                    self.send_pings().await;
                }
                _ = stats_interval.tick() => {
                    self.emit_connection_stats();
                }
                _ = group_key_retry.tick() => {
                    self.retry_pending_group_keys().await;
                    self.retry_group_key_requests().await;
                    self.retry_own_room_key_sync().await;
                    self.flush_own_room_sync().await;
                    self.expire_device_calls();
                    self.retry_device_call_selections().await;
                }
                _ = peer_reconnect_interval.tick() => {
                    self.expire_network_handover().await;
                    self.tick_peer_reconnects().await;
                    self.tick_call_fallback_checks().await;
                    self.resume_interrupted_transfers().await;
                    self.expire_rejected_invites();
                }
                _ = room_join_retry_interval.tick() => {
                    self.retry_pending_room_joins().await;
                }
                _ = file_pump_interval.tick() => {
                    self.pump_room_file_streams().await;
                }
                _ = presence_interval.tick() => {
                    self.broadcast_presence().await;
                    self.announce_to_own_devices(None).await;
                    self.expire_stale_presence();
                    self.expire_own_device_presence();
                }
                _ = transfer_gc_interval.tick() => {
                    // Neither map used to be pruned, so every payload ever sent
                    // or received stayed resident for the process lifetime.
                    let n = self.room_file_mgr.gc() + self.file_mgr.gc();
                    if n > 0 {
                        debug!("[file] evicted {n} finished/stale transfer record(s)");
                    }
                }
            }
        }
        info!("ConnectionManager stopped");
    }

    /// Emit the next slice of every in-flight outbound room file stream.
    ///
    /// Chunks are pulled from disk a few at a time rather than all at once, so
    /// a 250 MB file neither materializes as thousands of base64 frames nor
    /// swamps the relay's 512-slot signaling queue.
    fn file_pump_budget(&self) -> usize {
        if self.voice_hold.blocks_file_wire() {
            0
        } else {
            crate::file_transfer::ROOM_FILE_CHUNK_BUDGET
        }
    }

    async fn pump_room_file_streams(&mut self) {
        // While voice is on this uplink, generate nothing. A budget of one
        // chunk per tick is still megabytes per second and refills the socket.
        let budget = self.file_pump_budget();
        // 1:1 streams (core.file.v1) ride the same pacing.
        for tid in self.file_mgr.active_outbound_streams() {
            let (evs, _done) = self.file_mgr.pump_stream(&tid, budget);
            if !evs.is_empty() {
                self.dispatch_transfer_events(evs).await;
            }
        }
        for tid in self.room_file_mgr.active_outbound_streams() {
            if let Some(slices) = self.room_file_mgr.pump_room_pulls(&tid, budget) {
                // Each requester keeps the host that accepted their download.
                // An offer with no pulls still uses the single cursor below.
                for slice in slices {
                    if slice.events.is_empty() {
                        continue;
                    }
                    let sn = if slice.supernode_id.is_empty() {
                        self.current_supernode_id.clone()
                    } else {
                        slice.supernode_id
                    };
                    let room_id = if slice.room_id.is_empty() {
                        self.room_file_mgr
                            .outbound_route(&tid)
                            .map(|(room, _)| room)
                            .unwrap_or_default()
                    } else {
                        slice.room_id
                    };
                    self.dispatch_room_transfer_events(
                        slice.events,
                        &sn,
                        &room_id,
                        &slice.requester,
                    )
                    .await;
                }
                continue;
            }
            let (evs, _done) = self.room_file_mgr.pump_stream(&tid, budget);
            if evs.is_empty() {
                continue;
            }
            let (room_id, sn) = match self.room_file_mgr.outbound_route(&tid) {
                Some(v) => v,
                None => continue,
            };
            let sn = if sn.is_empty() {
                self.current_supernode_id.clone()
            } else {
                sn
            };
            self.dispatch_room_transfer_events(evs, &sn, &room_id, "")
                .await;
        }
    }

    /// Re-ask for inbound transfers that have gone quiet, then wait on Retry.
    ///
    /// Covers 1:1 and room pulls. The first [`MAX_AUTO_RESUME`] quiet windows
    /// send `resume_from` at the first missing chunk, or at `total_chunks`
    /// when every byte is stored and COMPLETE never arrived, and keep the
    /// partial. The next one surfaces a retryable failure. A hard failure
    /// still discards its partial on its own path.
    pub(super) async fn resume_interrupted_transfers(&mut self) {
        for room in [false, true] {
            let stalls = if room {
                self.room_file_mgr.take_stalled_inbound()
            } else {
                self.file_mgr.take_stalled_inbound()
            };
            for stall in stalls {
                match stall {
                    InboundStall::Resume(resume) => {
                        info!(
                            "[file] resuming {} from chunk {} (attempt {}/{MAX_AUTO_RESUME})",
                            &resume.transfer_id[..8.min(resume.transfer_id.len())],
                            resume.from_chunk,
                            resume.attempt,
                        );
                        self.send_file_resume(&resume).await;
                    }
                    InboundStall::GiveUp {
                        transfer_id,
                        reason,
                    } => {
                        info!(
                            "[file] {} stopped after {MAX_AUTO_RESUME} resumes; waiting for Retry",
                            &transfer_id[..8.min(transfer_id.len())]
                        );
                        self.emit_event(ConnectionEvent::FileFailed {
                            transfer_id,
                            reason,
                            retryable: true,
                        });
                    }
                }
            }
        }
    }

    /// Deliver an event to the app layer without blocking the manager loop.
    /// Drops (channel full) are counted in `drop_metrics::APP_EVENTS` and
    /// warn!-logged at power-of-two totals. Audio frames are best-effort by
    /// design and are counted but never logged.
    pub(super) fn emit_event(&self, event: ConnectionEvent) {
        if self.blocked_content_event(&event) {
            return;
        }
        use super::internal::drop_metrics;
        if let Err(mpsc::error::TrySendError::Full(dropped)) = self.event_tx.try_send(event) {
            let total = drop_metrics::note(&drop_metrics::APP_EVENTS);
            let is_audio = matches!(
                dropped,
                ConnectionEvent::SfuAudioReceived { .. }
                    | ConnectionEvent::DirectAudioReceived { .. }
            );
            if !is_audio && total.is_power_of_two() {
                warn!("[cm] app event channel full — {total} events dropped so far");
            }
        }
    }

    /// Count a failed `try_send` into a supernode WS outbound queue and log at
    /// power-of-two totals. Non-blocking by design: the manager must never
    /// await into its own WS tasks — they use awaited sends back into the
    /// manager, so a blocking send here would deadlock under mutual pressure.
    pub(super) fn note_ws_outbound_drop(&self, context: &str) {
        use super::internal::drop_metrics;
        let total = drop_metrics::note(&drop_metrics::WS_OUTBOUND);
        if total.is_power_of_two() {
            warn!(
                "[cm] supernode WS outbound queue full ({context}) — {total} frames dropped so far"
            );
        }
    }

    pub(super) fn emit_connection_stats(&self) {
        for (peer_id, peer) in &self.peers {
            if peer.state != PeerConnectionState::Connected {
                continue;
            }
            let Some(stats) = self.transport_stats.get(peer_id) else {
                continue;
            };
            // Per-peer transport stats are only collected for direct QUIC
            // sessions (see `transport_stats` insertion on QUIC connect);
            // relay-assisted peers are tracked separately in `quic_relays`
            // and never reach this loop, so a direct stats row is never relay.
            self.emit_connection_stats_row(peer_id, stats, false);
        }
        for (supernode_id, sn) in &self.supernodes {
            if !sn.connected {
                continue;
            }
            let Some(stats) = self.transport_stats.get(supernode_id) else {
                continue;
            };
            let relay = self
                .quic_relays
                .get(supernode_id)
                .is_some_and(|r| r.is_alive());
            self.emit_connection_stats_row(supernode_id, stats, relay);
        }
    }

    pub(super) fn emit_connection_stats_row(
        &self,
        peer_id: &str,
        stats: &PeerTransportStats,
        relay: bool,
    ) {
        let payload = serde_json::json!({
            "peer_id": peer_id,
            "rtt_ms": stats.rtt_ms,
            "packet_loss_pct": stats.packet_loss_pct,
            "jitter_ms": stats.jitter_ms,
            "relay": relay,
            "bandwidth_kbps": stats.bandwidth_kbps,
        });
        self.emit_event(ConnectionEvent::ConnectionStats {
            peer_id: peer_id.to_owned(),
            json: payload.to_string(),
        });
    }

    /// Open (or replace) a supernode WebSocket session. `candidates` is an
    /// ordered, de-duplicated URL list (see `build_ws_candidates`); the spawned
    /// task rotates through it on failure. The first entry is recorded as the
    /// session's primary `ws_url` (used for scheme/hints elsewhere).
    pub(super) async fn connect_supernode_ws(&mut self, peer_id: String, candidates: Vec<String>) {
        let Some(ws_url) = candidates.first().cloned() else {
            warn!(
                "Supernode {} has no WebSocket candidates — not connecting",
                &peer_id[..8.min(peer_id.len())]
            );
            return;
        };
        let identity = Arc::clone(&self.identity);
        let internal_tx = self.internal_tx.clone();
        let (send_tx, send_rx) = mpsc::channel::<WsMessage>(64);
        if let Some(old) = self.supernodes.remove(&peer_id) {
            old.ws_task.abort();
            self.invalidate_relay(&peer_id);
        }
        let generation = self.next_transport_generation();
        let reconnect_now = Arc::new(Notify::new());

        // Spawn a dedicated task for this supernode connection
        let ws_candidates = Arc::new(std::sync::Mutex::new(candidates));
        let ws_task = tokio::spawn(supernode_ws_task(
            identity,
            self.device_id,
            (peer_id.clone(), generation),
            Arc::clone(&ws_candidates),
            send_rx,
            internal_tx,
            Arc::clone(&reconnect_now),
        ));

        self.supernodes.insert(
            peer_id.clone(),
            SupernodeSession {
                generation,
                peer_id,
                ws_url,
                ws_candidates,
                send_tx,
                connected: false,
                ws_task,
                reconnect_now,
            },
        );
    }

    fn next_transport_generation(&mut self) -> u64 {
        self.transport_generation = self.transport_generation.wrapping_add(1);
        self.transport_generation
    }

    fn invalidate_relay(&mut self, node: &str) {
        if let Some(dial) = self.relay_connects_in_flight.remove(node) {
            dial.task.abort();
        }
        self.pending_portal_relays.remove(node);
        if let Some(old) = self.quic_relays.remove(node) {
            old.close();
        }
    }

    pub(super) async fn remove_supernode(&mut self, supernode_id: &str) {
        if self.current_supernode_id == supernode_id {
            let room_id = self.current_room_id.clone();
            self.current_room_id.clear();
            self.current_supernode_id.clear();
            if !room_id.is_empty() {
                self.send_room_leave(supernode_id, &room_id).await;
            }
        }
        let prefix = format!("{supernode_id}:");
        self.chat_active_rooms.retain(|k| !k.starts_with(&prefix));
        self.forget_host_device_rosters(supernode_id);
        if let Some(sn) = self.supernodes.remove(supernode_id) {
            sn.ws_task.abort();
            let _ = sn.send_tx.try_send(WsMessage::Close(None));
        }
        self.invalidate_relay(supernode_id);
        info!(
            "Supernode removed from trust store: {}",
            &supernode_id[..8.min(supernode_id.len())]
        );
    }

    /// The platform reported that the device's network changed — Wi-Fi to
    /// cellular, one Wi-Fi to another, a VPN coming up or going down.
    ///
    /// Every socket we hold was opened on a local address that has just gone
    /// away, and TCP will not say so: a WebSocket stranded that way neither
    /// errors nor delivers, so its task would otherwise wait out the full
    /// read-idle deadline before redialing. Nudging each session instead makes
    /// the recovery immediate.
    ///
    /// QUIC connections, unlike the WebSockets, can follow the move, so the
    /// redial must not take the voice room down with it: the handover keeps
    /// the room and the relays while the sessions come back (see
    /// [`handover`]).
    pub(super) fn handle_network_changed(&mut self) {
        info!(
            "Network changed — redialing {} supernode session(s), {} pending peer reconnect(s)",
            self.supernodes.len(),
            self.pending_peer_reconnects.len()
        );
        self.begin_network_handover();
        for sn in self.supernodes.values() {
            // `notify_one` leaves a permit when the task is mid-dial rather
            // than parked, so the signal is never lost to a race.
            sn.reconnect_now.notify_one();
        }
        // Backoff earned on the old network says nothing about the new one, so
        // trusted direct peers get their next attempt now rather than up to a
        // minute from now.
        let now = Instant::now();
        for pending in self.pending_peer_reconnects.values_mut() {
            pending.attempts = 0;
            pending.next_at = now;
        }
    }

    pub(super) async fn handle_internal_event(&mut self, event: InternalEvent) {
        // Aborting a replaced task cannot recall events already in the queue.
        match &event {
            InternalEvent::WsConnected {
                peer_id,
                generation,
            }
            | InternalEvent::WsDisconnected {
                peer_id,
                generation,
            }
            | InternalEvent::DeviceRoutingUnsupported {
                peer_id,
                generation,
            }
            | InternalEvent::WsSignalingMessage {
                supernode_id: peer_id,
                generation,
                ..
            } if self
                .supernodes
                .get(peer_id)
                .is_none_or(|sn| sn.generation != *generation) =>
            {
                return
            }
            _ => {}
        }
        match event {
            // ── QUIC events ──────────────────────────────────────────────────────────────
            InternalEvent::QuicConnected {
                peer_id,
                endpoint,
                out_tx,
            } => {
                if self.peer_store.read().is_blocked(&peer_id) {
                    return;
                }
                if endpoint.device.is_some() && self.device_id.is_none() {
                    return;
                }
                let entry = self
                    .peers
                    .entry(peer_id.clone())
                    .or_insert_with(|| PeerConnection::new(&peer_id));
                if !entry.register_endpoint(endpoint, out_tx) {
                    return;
                }
                entry.connected_at = Some(Instant::now());
                // Successful session clears reconnect backoff.
                self.cancel_peer_reconnect(&peer_id);
                info!("Peer {} QUIC connected", &peer_id[..8.min(peer_id.len())]);
                self.emit_event(ConnectionEvent::PeerConnected(peer_id.clone()));
                self.send_pending_invite_inits_for_peer(&peer_id).await;
                // Send capability announce to the newly-connected peer.
                self.send_capability_announce(&peer_id).await;
                // Also send build attestation so the peer knows our reproducible build ID.
                self.send_build_attestation(&peer_id).await;
                // Advertise our display handle so the peer list shows names even
                // when the original invite handshake stored an empty handle.
                self.send_handle_update(&peer_id).await;
                // Advertise our avatar config too, so the peer renders the
                // identicon we configured rather than the default fallback.
                self.send_local_avatar_config(&peer_id).await;
                // Direct path recovered — a pending private-room call fallback
                // (or an armed grace-period check) for this peer is moot.
                if self.device_id.is_none() || self.direct_media_sender(&peer_id).is_some() {
                    if self.direct_fallback.is_pending_for(&peer_id) {
                        self.direct_fallback.cancel();
                    }
                    self.pending_call_fallback_checks.remove(&peer_id);
                }
                self.emit_peer_session_state(&peer_id);
            }
            InternalEvent::QuicStats {
                peer_id,
                rtt_ms,
                packet_loss_pct,
                jitter_ms,
                bandwidth_kbps,
            } => {
                let peer_id = self.resolve_quic_peer_alias(&peer_id);
                self.transport_stats.insert(
                    peer_id.clone(),
                    PeerTransportStats {
                        rtt_ms,
                        packet_loss_pct,
                        jitter_ms,
                        bandwidth_kbps,
                    },
                );
                self.emit_peer_session_state(&peer_id);
            }
            InternalEvent::QuicDisconnected { peer_id, endpoint } => {
                let canonical_peer_id = self.resolve_quic_peer_alias(&peer_id);
                if let Some(conn) = self.peers.get_mut(&canonical_peer_id) {
                    if let Some(endpoint) = endpoint {
                        if !conn.remove_endpoint(endpoint) {
                            return;
                        }
                        let siblings_remain = !conn.endpoints.is_empty();
                        if self.device_id.is_some()
                            && self.device_call_accepts_media(&canonical_peer_id, endpoint.device)
                        {
                            self.pending_call_fallback_checks.insert(
                                canonical_peer_id.clone(),
                                Instant::now() + Duration::from_secs(DIRECT_CALL_FALLBACK_GRACE_S),
                            );
                        }
                        if siblings_remain {
                            return;
                        }
                    } else if !conn.endpoints.is_empty() {
                        return;
                    }
                } else {
                    return;
                }
                self.quic_peer_aliases.remove(&peer_id);
                self.transport_stats.remove(&canonical_peer_id);
                if let Some(conn) = self.peers.get_mut(&peer_id) {
                    conn.state = PeerConnectionState::Disconnected;
                    conn.quic_out_tx = None;
                }
                if canonical_peer_id != peer_id {
                    if let Some(conn) = self.peers.get_mut(&canonical_peer_id) {
                        conn.state = PeerConnectionState::Disconnected;
                        conn.quic_out_tx = None;
                    }
                }
                // Release inbound and outbound quota state so the next
                // connection starts with fresh token buckets.
                self.feature_registry.clear_peer_quotas(&canonical_peer_id);
                self.feature_registry
                    .clear_peer_outbound_quotas(&canonical_peer_id);
                // Release replay-window state for this peer.
                self.replay_guard.forget_peer(&canonical_peer_id);
                // Remove stale capability advertisement so a reconnecting
                // peer is forced to re-announce before invoking features.
                // Without this, entries accumulate for every connect/disconnect
                // cycle and the intersection check could honour capabilities
                // from a stale session.
                self.peer_capabilities.remove(&canonical_peer_id);
                info!(
                    "Peer {} QUIC disconnected",
                    &canonical_peer_id[..8.min(canonical_peer_id.len())]
                );
                self.emit_event(ConnectionEvent::PeerDisconnected(canonical_peer_id.clone()));
                // Re-dial trusted peers that still have a stored endpoint.
                self.schedule_peer_reconnect(&canonical_peer_id);
                if peer_id != canonical_peer_id {
                    self.pending_peer_reconnects.remove(&peer_id);
                }
                self.emit_peer_session_state(&canonical_peer_id);
            }
            InternalEvent::QuicSignalingData {
                peer_id,
                endpoint,
                data,
            } => {
                let canonical_peer_id = self.resolve_quic_peer_alias(&peer_id);
                if !self
                    .peers
                    .get(&canonical_peer_id)
                    .is_some_and(|peer| peer.has_endpoint(endpoint))
                {
                    return;
                }
                // The QUIC peer stream multiplexes channels via a 1-byte
                // leading tag. Untagged frames are rejected.
                let frame = channel_frame::classify(&data);
                if matches!(
                    &frame,
                    Some(FrameClass::Audio(_) | FrameClass::Video(_) | FrameClass::ContentAudio(_))
                ) && !self.device_call_accepts_media(&canonical_peer_id, endpoint.device)
                {
                    return;
                }
                match frame {
                    // Direct peer audio: `[AUDIO_TAG][id_len][peer_id][opus]`.
                    Some(FrameClass::Audio(rest)) if rest.len() > 1 => {
                        let id_len = rest[0] as usize;
                        if rest.len() > 1 + id_len {
                            let opus_data = rest[1 + id_len..].to_vec();
                            // Use the session-level peer_id (verified from
                            // the handshake) rather than the embedded id.
                            if !self.check_inbound_feature_quota(
                                "core.audio.opus",
                                &canonical_peer_id,
                                opus_data.len(),
                            ) {
                                debug!(
                                    "[core.audio.opus] inbound quota exceeded for {}; dropping frame",
                                    &canonical_peer_id[..8.min(canonical_peer_id.len())]
                                );
                            } else {
                                self.emit_event(ConnectionEvent::DirectAudioReceived {
                                    peer_id: canonical_peer_id,
                                    opus_data,
                                });
                            }
                        }
                    }
                    // Direct peer video: one fragment of an encoded frame.
                    // Quota is charged per fragment as it arrives (unlike the
                    // outbound side, which gates whole frames) because a
                    // flooding peer must be shed before we buffer its bytes.
                    Some(FrameClass::Video(fragment)) => {
                        if !self.check_inbound_feature_quota(
                            "core.video.v1",
                            &canonical_peer_id,
                            fragment.len(),
                        ) {
                            debug!(
                                "[core.video.v1] inbound quota exceeded for {}; dropping fragment",
                                &canonical_peer_id[..8.min(canonical_peer_id.len())]
                            );
                        } else {
                            self.accept_video_fragment(&canonical_peer_id, fragment, false)
                                .await;
                        }
                    }
                    // Direct peer content audio: one timestamped Opus frame
                    // under CONTENT_AUDIO_TAG. Same per-arrival quota posture
                    // as video — shed a flood before decoding or buffering.
                    Some(FrameClass::ContentAudio(frame)) => {
                        if !self.check_inbound_feature_quota(
                            "core.audio.content.v1",
                            &canonical_peer_id,
                            frame.len(),
                        ) {
                            debug!(
                                "[core.audio.content.v1] inbound quota exceeded for {}; dropping",
                                &canonical_peer_id[..8.min(canonical_peer_id.len())]
                            );
                        } else {
                            self.accept_content_audio_frame(&canonical_peer_id, frame, false)
                                .await;
                        }
                    }
                    // Chat / file / control all carry signed JSON; route
                    // through the common inbound path (signature + replay +
                    // freshness checks, then feature dispatch). The channel
                    // tag selects the transport lane, not the validation.
                    Some(
                        FrameClass::Chat(body) | FrameClass::File(body) | FrameClass::Control(body),
                    ) => {
                        if let Ok(text) = std::str::from_utf8(body) {
                            if let Ok(msg) = SignalingMessage::from_json(text) {
                                if msg.source_device != endpoint.device {
                                    return;
                                }
                                if endpoint.device.is_some()
                                    && crate::crypto::b64url_decode(&msg.sender)
                                        .ok()
                                        .map(|key| crate::quic_tls::peer_id_from_pub_bytes(&key))
                                        .as_deref()
                                        != Some(canonical_peer_id.as_str())
                                {
                                    return;
                                }
                                self.handle_inbound_from_quic(peer_id.clone(), msg).await;
                            } else {
                                debug!("Non-JSON QUIC signaling data from {peer_id}");
                            }
                        }
                    }
                    Some(FrameClass::Other(tag, _)) => {
                        debug!("Unhandled QUIC channel tag 0x{tag:02X} from {peer_id}");
                    }
                    // Empty frame, or an audio frame too short to carry a
                    // peer id + payload — nothing to dispatch.
                    _ => {}
                }
            }
            // ── WebSocket events ──────────────────────────────────────────────────────
            InternalEvent::WsConnected { peer_id, .. } => {
                if let Some(sn) = self.supernodes.get_mut(&peer_id) {
                    sn.connected = true;
                }
                info!(
                    "Supernode {} WebSocket connected",
                    &peer_id[..8.min(peer_id.len())]
                );
                // This node came back — allow a future failover away from it.
                self.failover_in_progress.remove(&peer_id);
                self.emit_event(ConnectionEvent::SupernodeConnected(peer_id.clone()));
                // Back from a network move: confirm the voice room it hosts.
                self.finish_network_handover_for(&peer_id).await;
                // First way out to the network: tell our other devices now
                // rather than at the next presence tick. Later cluster members
                // reach the same devices, so they add nothing.
                if self.supernodes.values().filter(|sn| sn.connected).count() == 1 {
                    self.announce_to_own_devices(None).await;
                }
                // Auto-request the SFU room list so the Rooms tab populates.
                self.send_room_list_request(&peer_id).await;
                // Request supernode info (portal URL, title) for the Nodes tab.
                self.send_supernode_info_request(&peer_id).await;
                // Tell the supernode our build attestation (reproducible build ID).
                self.send_build_attestation(&peer_id).await;
                // If we opened this session to fail over from a lost cluster
                // member, resume the room here now that it's connected. The
                // sibling already trusts us (client-auth was replicated) and has
                // the room ACL (room-grant replication).
                // A saved rejoin is adopted only when that room is still the
                // voice selection. Leave and an explicit join disarm it; a
                // selection that moved some other way is checked again here.
                self.resume_pending_failover(&peer_id).await;
                // A pasted room invite was waiting on this supernode to connect —
                // now enter the room via the normal (token-validated) join path.
                if let Some(entry) = self.pending_room_invite_entries.remove(&peer_id) {
                    self.emit_room_invite_ready(&peer_id, &entry);
                }
            }
            InternalEvent::DeviceRoutingUnsupported { peer_id, .. } => {
                self.emit_event(ConnectionEvent::DeviceRoutingUnsupported { peer_id });
            }
            InternalEvent::WsDisconnected { peer_id, .. } => {
                // Part of a network move: the voice room and a live relay stay,
                // because QUIC follows the device to the new network.
                let handing_over = self.hold_through_network_handover(&peer_id);
                self.forget_host_device_rosters(&peer_id);
                if let Some(sn) = self.supernodes.get_mut(&peer_id) {
                    sn.connected = false;
                }
                self.transport_stats.remove(&peer_id);
                self.supernode_ping.remove(&peer_id);
                // If this supernode was hosting our current SFU room, tear down
                // local room tracking immediately. We cannot usefully send
                // SfuLeave over a dead link; the room is supernode-ephemeral.
                // Clearing here ensures subsequent SendRoomAudio / SFU ops
                // do not keep targeting the lost host while other supernodes
                // or direct sessions remain usable.
                // Capture the room this supernode was hosting before we clear it,
                // so we can replay it on a cluster sibling below.
                let lost_room = if self.current_supernode_id == peer_id && !handing_over {
                    let room = self.current_room_id.clone();
                    self.current_room_id.clear();
                    self.current_supernode_id.clear();
                    room
                } else {
                    String::new()
                };
                // Quota / replay / capability cleanup for the supernode id
                // (room.* features key quotas and replay on the supernode id
                // as "peer"/sender, just like direct peers use their id).
                // Must happen on WS disconnect paths for symmetry with
                // QuicDisconnected + the documented contract.
                self.feature_registry.clear_peer_quotas(&peer_id);
                self.feature_registry.clear_peer_outbound_quotas(&peer_id);
                self.replay_guard.forget_peer(&peer_id);
                self.peer_capabilities.remove(&peer_id);
                // The associated QUIC relay (if any) is likely also dead when
                // signaling is lost; drop the entry so next use re-discovers.
                // Not during a network move: there it is the one path that
                // survives, and it is checked when the node is back.
                let keep_relay =
                    handing_over && self.quic_relays.get(&peer_id).is_some_and(|r| r.is_alive());
                if !keep_relay {
                    self.invalidate_relay(&peer_id);
                }
                self.emit_event(ConnectionEvent::SupernodeDisconnected(peer_id.clone()));
                // Clustered supernode lost while hosting our room → fail over to a
                // verified sibling and resume there. No-op if not clustered.
                if !lost_room.is_empty() {
                    self.maybe_failover_to_cluster(&peer_id, &lost_room).await;
                }
            }
            InternalEvent::WsSignalingMessage {
                supernode_id, msg, ..
            } => {
                self.handle_inbound_from_supernode(supernode_id, msg).await;
            }
            InternalEvent::RelayClientReady {
                generation,
                supernode_id,
                client,
            } => {
                if self
                    .relay_connects_in_flight
                    .get(&supernode_id)
                    .is_none_or(|dial| dial.generation != generation)
                {
                    if let Some(stale) = client {
                        stale.close();
                    }
                    return;
                }
                let upgrade = self
                    .relay_connects_in_flight
                    .remove(&supernode_id)
                    .and_then(|dial| dial.upgrade);
                if let Some((host, port)) = upgrade {
                    if let Some(guest) = client {
                        guest.close();
                    }
                    self.spawn_relay_client_connect(supernode_id, host, port, false);
                    return;
                }
                if let Some(waiters) = self.pending_portal_relays.remove(&supernode_id) {
                    for waiter in waiters {
                        let _ = waiter.send(client.clone());
                    }
                }
                match client {
                    Some(c) => {
                        info!(
                            "[relay] QUIC relay ready for supernode {}",
                            &supernode_id[..12.min(supernode_id.len())]
                        );
                        // Close whatever this replaces instead of dropping the
                        // handle on the floor. An overwritten-but-open
                        // connection leaves the supernode holding a relay peer
                        // we will never read from again.
                        if let Some(old) = self.quic_relays.insert(supernode_id, c) {
                            old.close();
                        }
                    }
                    None => {
                        // Connect failure already logged by the spawned task;
                        // make sure no stale entry survives a reconnect.
                        self.quic_relays.remove(&supernode_id);
                    }
                }
            }
            InternalEvent::OfferPrepared {
                target,
                rel_path,
                transfer_id,
                purpose,
                offer_ttl_secs,
                result,
            } => {
                self.offer_prepared(
                    target,
                    rel_path,
                    transfer_id,
                    purpose,
                    offer_ttl_secs,
                    result,
                )
                .await;
            }
            InternalEvent::FileHashed {
                transfer_id,
                room,
                result,
            } => {
                self.received_file_hashed(transfer_id, room, result).await;
            }
            InternalEvent::UpnpGateway { external_ip } => {
                // Never overwrites an address a supernode observed for us:
                // that one is measured from outside, while this is only what
                // the local router believes about itself.
                let Some(port) = self
                    .quic_endpoint
                    .as_ref()
                    .and_then(|ep| ep.local_addr().ok())
                    .map(|addr| addr.port())
                else {
                    return;
                };
                let hint = format!("quic://{external_ip}:{port}");
                if self.public_quic_hint.is_none() {
                    info!("[upnp] external address {hint}");
                    self.public_quic_hint = Some(hint);
                }
            }
            InternalEvent::PunchNow {
                peer_id,
                host,
                port,
            } => {
                // Both sides fire within a few tens of milliseconds of each
                // other, so whichever packet leaves first opens the local NAT
                // mapping that lets the other one in. Nothing here needs to
                // know which of the two connections wins: `connect_direct_quic`
                // already refuses to stack a second dial on a peer that is
                // connecting or connected, and an inbound QUIC session that
                // beats us to it takes that guard.
                info!(
                    "[punch] dialing {}:{} for peer {}",
                    host,
                    port,
                    &peer_id[..8.min(peer_id.len())]
                );
                self.connect_direct_quic(&peer_id, &host, port).await;
                self.emit_peer_session_state(&peer_id);
            }
        }
    }

    /// Kick off a background `QuicRelayClient::connect` for `supernode_id`.
    /// On success the resulting handle is delivered via
    /// [`InternalEvent::RelayClientReady`] and cached in `self.quic_relays`.
    ///
    /// Called from the `RelayGranted` inbound handler — by the time we get
    /// here the supernode has already added our peer_id to its `allowed`
    /// set, so a plain mTLS handshake using our existing client cert is
    /// all that's required.
    pub(super) fn spawn_relay_client_connect(
        &mut self,
        supernode_id: String,
        relay_host: String,
        relay_port: u16,
        portal_only: bool,
    ) {
        if relay_host.is_empty() || relay_port == 0 {
            warn!(
                "[relay] skipping connect for {}: empty host/port",
                &supernode_id[..12.min(supernode_id.len())]
            );
            return;
        }
        if let Some(existing) = self.quic_relays.get(&supernode_id) {
            if existing.is_alive() {
                // Full-access grant after portal-only: drop and reconnect so
                // we open the room chat/file signaling stream. Same-tier
                // grants reuse the live connection.
                let need_upgrade = existing.is_portal_only() && !portal_only;
                if !need_upgrade {
                    return;
                }
                info!(
                    "[relay] upgrading portal-only → full access for {}",
                    &supernode_id[..12.min(supernode_id.len())]
                );
            }
            // Dead or upgrading — remove so the new connect can install.
            if let Some(old) = self.quic_relays.remove(&supernode_id) {
                old.close();
            }
        }
        // One dial at a time per supernode. Without this, the grants that
        // arrive together on a room join each spawn their own connect, the
        // supernode keeps only the last one it accepted, and the client keeps
        // only the last one that finished — leaving media on a dead socket.
        // Checked before the endpoint setup below; the marker itself is only
        // taken once the dial is certain to be spawned, so a bailout here
        // cannot strand it.
        if let Some(dial) = self.relay_connects_in_flight.get_mut(&supernode_id) {
            if dial.portal_only && !portal_only {
                dial.upgrade = Some((relay_host, relay_port));
            }
            debug!(
                "[relay] connect already in flight for {} — reusing it",
                &supernode_id[..12.min(supernode_id.len())]
            );
            return;
        }
        if !self.ensure_quic_endpoint(0) {
            error!("[relay] no QUIC endpoint — cannot connect to supernode relay");
            return;
        }
        let Some(endpoint) = self.quic_endpoint.as_ref() else {
            error!("[relay] QUIC endpoint missing after ensure_quic_endpoint");
            return;
        };
        let endpoint = endpoint.clone();
        let generation = self.next_transport_generation();
        let internal_tx = self.internal_tx.clone();
        let relay_voice_tx = self.relay_voice_tx.clone();
        let relay_signaling_tx = self.relay_signaling_tx.clone();
        let relay_game_tx = self.relay_game_tx.clone();
        let relay_video_tx = self.relay_video_tx.clone();
        let relay_content_audio_tx = self.relay_content_audio_tx.clone();
        let voice_hold = Arc::clone(&self.voice_hold);
        let sn_id_for_task = supernode_id.clone();
        let task = tokio::spawn(async move {
            let client = match QuicRelayClient::connect(
                &endpoint,
                sn_id_for_task.clone(),
                &relay_host,
                relay_port,
                crate::quic_relay_client::RelayInboundSinks {
                    signaling: relay_signaling_tx,
                    voice: relay_voice_tx,
                    game: Some(relay_game_tx),
                    video: Some(relay_video_tx),
                    content_audio: Some(relay_content_audio_tx),
                },
                portal_only,
                voice_hold,
            )
            .await
            {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    error!(
                        "[relay] connect to {}:{} failed: {e:#}",
                        relay_host, relay_port
                    );
                    None
                }
            };
            let _ = internal_tx
                .send(InternalEvent::RelayClientReady {
                    generation,
                    supernode_id: sn_id_for_task,
                    client,
                })
                .await;
        });
        self.relay_connects_in_flight.insert(
            supernode_id,
            RelayDial {
                task: task.abort_handle(),
                generation,
                portal_only,
                upgrade: None,
            },
        );
    }

    /// Ensure relay + `GameRelayJoin` for a portal game lobby.
    pub(super) async fn handle_portal_game_open(
        &mut self,
        supernode_id: &str,
        room: &str,
    ) -> Result<(), String> {
        self.ensure_room_relay(supernode_id).await;
        // Wait briefly for the relay grant to land so the first datagrams
        // are not sent before game-session membership is useful.
        for _ in 0..20 {
            if self
                .quic_relays
                .get(supernode_id)
                .is_some_and(|r| r.is_alive())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::GameRelayJoin, sender);
        msg.target = Some(supernode_id.to_owned());
        msg.payload.insert(
            "room".to_owned(),
            Value::String(if room.is_empty() {
                "default".to_owned()
            } else {
                room.to_owned()
            }),
        );
        self.dispatch_outbound(msg).await;
        Ok(())
    }

    pub(super) fn handle_portal_game_send(
        &self,
        supernode_id: &str,
        payload: &[u8],
    ) -> Result<(), String> {
        let Some(relay) = self.quic_relays.get(supernode_id).filter(|r| r.is_alive()) else {
            return Err("no live QUIC relay to supernode".into());
        };
        if !self
            .feature_registry
            .gate_through_feature("game.relay.v1", supernode_id, payload.len())
        {
            return Err("game.relay.v1 outbound quota exceeded".into());
        }
        if relay.send_game_relay(payload) {
            Ok(())
        } else {
            Err("relay send_game_relay failed".into())
        }
    }

    pub(super) async fn handle_portal_game_close(&mut self, supernode_id: &str) {
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::GameRelayLeave, sender);
        msg.target = Some(supernode_id.to_owned());
        self.dispatch_outbound(msg).await;
    }

    /// Service a `FetchWebApp` command by opening a fresh QUIC bidi stream
    /// against the cached supernode relay and walking the `web.host.app.v1`
    /// wire protocol via [`web_app_client::fetch`].
    pub(super) async fn handle_fetch_web_app(
        &mut self,
        supernode_id: String,
        path: String,
        query: Option<String>,
        reply_tx: tokio::sync::oneshot::Sender<std::result::Result<WebAppResponse, String>>,
    ) {
        let relay = self
            .quic_relays
            .get(&supernode_id)
            .filter(|relay| relay.is_alive())
            .cloned();
        let pending = if relay.is_none() {
            self.quic_relays.remove(&supernode_id);
            self.pending_portal_relays.retain(|_, waiters| {
                waiters.retain(|waiter| !waiter.is_closed());
                !waiters.is_empty()
            });
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let waiters = self
                .pending_portal_relays
                .entry(supernode_id.clone())
                .or_default();
            let request_needed = waiters.is_empty();
            waiters.push(ready_tx);
            if request_needed {
                self.request_relay(&supernode_id).await;
            }
            Some(ready_rx)
        } else {
            None
        };
        tokio::spawn(async move {
            let relay = match (relay, pending) {
                (Some(relay), _) => relay,
                (_, Some(pending)) => {
                    match tokio::time::timeout(Duration::from_secs(2), pending).await {
                        Ok(Ok(Some(relay))) => relay,
                        Ok(_) => {
                            let _ = reply_tx.send(Err("relay connection failed".to_owned()));
                            return;
                        }
                        Err(_) => {
                            let _ =
                                reply_tx.send(Err("timed out waiting for QUIC relay".to_owned()));
                            return;
                        }
                    }
                }
                _ => return,
            };
            let result = web_app_client::fetch(relay.connection(), &path, query.as_deref())
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = reply_tx.send(result);
        });
    }

    /// Re-inject a signed signaling JSON received over the QUIC relay — either
    /// an `SfuAudio` datagram or a `room.chat.v1` / `room.file.v1` frame from
    /// the reliable signaling stream — on the normal inbound path (signature
    /// verification + replay/freshness + per-feature quota + dispatch all run
    /// exactly as for the WebSocket route).
    pub(super) async fn handle_relay_reinject(&mut self, frame: RelaySignalingInbound) {
        let text = match std::str::from_utf8(&frame.json) {
            Ok(s) => s,
            Err(_) => return,
        };
        match SignalingMessage::from_json(text) {
            Ok(msg) => {
                self.handle_inbound_from_supernode(frame.supernode_id, msg)
                    .await
            }
            Err(e) => debug!("[relay] dropping malformed relay signaling frame: {e}"),
        }
    }

    pub(super) async fn send_typing(&mut self, peer_id: &str, is_typing: bool) {
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::ChatTyping, sender);
        msg.target = Some(peer_id.to_owned());
        msg.payload
            .insert("typing".to_owned(), Value::Bool(is_typing));
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_capability_announce(&mut self, peer_id: &str) {
        let sender = self.identity.public_id();
        // Snapshot of every capability registered locally (includes the
        // first-party `core.*` modules from `register_client_modules` plus
        // anything the application layer registered later).
        let mut descriptors = self.feature_registry.snapshot();
        // Always advertise the standard transport-layer capabilities so the
        // remote knows we speak the same wire formats.
        for d in [
            wellknown::transport_quic_audio_v1(),
            wellknown::transport_quic_stream_v1(),
            wellknown::transport_quic_feature_datagram_v1(),
            wellknown::transport_quic_uni_stream_v1(),
        ] {
            if !descriptors.iter().any(|c| c.id == d.id) {
                descriptors.push(d);
            }
        }
        let caps_json = match serde_json::to_value(&descriptors) {
            Ok(v) => v,
            Err(e) => {
                // Serialisation of a CapabilityDescriptor failing is a
                // local bug, not a wire condition. Surface it instead of
                // silently advertising an empty capability set (which the
                // peer would interpret as "this client has no features").
                error!(
                    "CAPABILITY_ANNOUNCE: failed to serialise capability descriptors ({e}); aborting send to {}",
                    &peer_id[..8.min(peer_id.len())]
                );
                return;
            }
        };
        let mut msg = SignalingMessage::new(MessageType::CapabilityAnnounce, sender);
        msg.target = Some(peer_id.to_owned());
        msg.payload.insert("capabilities".to_owned(), caps_json);
        self.dispatch_outbound(msg).await;
        debug!(
            "CAPABILITY_ANNOUNCE sent to {} ({} caps)",
            &peer_id[..8.min(peer_id.len())],
            descriptors.len()
        );
    }

    /// Send our build attestation (reproducible build ID + version) to a peer.
    /// This lets the remote verify we are running a build from a known / trusted
    /// source commit (or official release) per the user's intent for build attestation.
    pub(super) async fn send_build_attestation(&mut self, peer_id: &str) {
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::BuildAttestation, sender);
        msg.target = Some(peer_id.to_owned());
        msg.payload.insert(
            "build_id".to_owned(),
            Value::String(env!("DOUBLESLASH_BUILD_ID").to_owned()),
        );
        msg.payload.insert(
            "version".to_owned(),
            Value::String(env!("DOUBLESLASH_VERSION").to_owned()),
        );
        msg.payload.insert(
            "source_hash".to_owned(),
            Value::String(env!("DOUBLESLASH_SOURCE_HASH").to_owned()),
        );
        if let Some(proof) = option_env!("DOUBLESLASH_RELEASE_PROOF") {
            if !proof.is_empty() {
                msg.payload
                    .insert("release_sig".to_owned(), Value::String(proof.to_owned()));
            }
        }
        self.dispatch_outbound(msg).await;
        debug!(
            "BUILD_ATTESTATION sent to {}",
            &peer_id[..8.min(peer_id.len())]
        );
    }

    /// Send our local display handle to a peer (`HandleUpdate`).
    pub(super) async fn send_handle_update(&mut self, peer_id: &str) {
        let handle = peer_session::read_local_display_handle();
        self.send_handle_update_with(peer_id, &handle).await;
    }

    /// Send our locally-configured avatar to a peer (`AvatarConfig`), reading
    /// the persisted `avatar_config_json`. Called on connect alongside
    /// `send_handle_update` so a peer that connects *after* we last edited our
    /// avatar still renders the identicon we configured — otherwise their
    /// record keeps `avatar_config = None` and falls back to the default.
    /// No-op when the user has not customised it (receiver defaults to the
    /// identical `AvatarConfig::default()`).
    pub(super) async fn send_local_avatar_config(&mut self, peer_id: &str) {
        let config_json = peer_session::read_local_avatar_config();
        if config_json.is_empty() {
            return;
        }
        self.send_avatar_config(peer_id, &config_json).await;
    }

    pub(super) async fn send_handle_update_with(&mut self, peer_id: &str, handle: &str) {
        if handle.is_empty() {
            return;
        }
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::HandleUpdate, sender);
        msg.target = Some(peer_id.to_owned());
        msg.payload
            .insert("handle".to_owned(), Value::String(handle.to_owned()));
        self.dispatch_outbound(msg).await;
    }

    // -----------------------------------------------------------------------
    // Presence
    // -----------------------------------------------------------------------

    /// Announce ourselves to every trusted peer, over whatever path exists.
    ///
    /// `dispatch_outbound` prefers a direct QUIC session and falls back to the
    /// supernode relay, which is the case that matters: two peers behind CGNAT
    /// never get a direct session, so the relay is the only place their
    /// liveness can be observed at all.
    pub(super) async fn broadcast_presence(&mut self) {
        if !self.has_any_outbound_path() {
            // Nothing can carry an announce. Without this the dispatcher logs
            // a dropped-relay warning per trusted peer per tick, so a client
            // sitting on a dead network fills the log with one line per
            // contact every 30 seconds.
            //
            // Nor can anything reach our other devices, so stop counting them
            // rather than show them for another full TTL.
            self.own_device_presence.clear();
            self.report_own_devices();
            return;
        }
        let targets = self.presence_targets();
        if !targets.is_empty() {
            debug!("[presence] announcing to {} peer(s)", targets.len());
        }
        for target in targets {
            self.send_presence_to(&target, false).await;
        }
    }

    /// Whether any transport could carry a peer-targeted message right now.
    pub(super) fn has_any_outbound_path(&self) -> bool {
        self.supernodes.values().any(|sn| sn.connected)
            || self
                .peers
                .values()
                .any(|p| p.state == PeerConnectionState::Connected)
    }

    /// Trusted, non-supernode peers to announce to, addressed the way the
    /// relay routes.
    ///
    /// Deliberately `identity_pub` and not `peer_id`: the supernode keys its
    /// peer sockets by identity, so a `peer_id` target (a hex SHA-256 of the
    /// key, not an encoding of it) resolves to nothing there and the announce
    /// is silently dropped.
    pub(super) fn presence_targets(&self) -> Vec<String> {
        let store = self.peer_store.read();
        store
            .list_non_supernode_peers()
            .into_iter()
            .filter(|r| !r.blocked && !r.revoked)
            .map(|r| {
                if r.identity_pub.is_empty() {
                    r.peer_id.clone()
                } else {
                    r.identity_pub.clone()
                }
            })
            .filter(|id| !id.is_empty())
            .collect()
    }

    /// Send a single presence announce.
    ///
    /// `reply` marks an answer to somebody else's announce, so a peer that has
    /// just arrived on a new network is seen at once instead of after a full
    /// interval. Replies are never themselves answered — that is what keeps
    /// two clients from trading announces forever.
    pub(super) async fn send_presence_to(&mut self, target: &str, reply: bool) {
        // Our own devices are announced sealed by `announce_to_own_devices`.
        if target.is_empty()
            || target.trim_end_matches('=') == self.identity.public_id().trim_end_matches('=')
        {
            return;
        }
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::PresenceUpdate, sender);
        msg.target = Some(target.to_owned());
        msg.payload
            .insert("status".to_owned(), Value::String("online".to_owned()));
        if reply {
            msg.payload.insert("reply".to_owned(), Value::Bool(true));
        }
        self.dispatch_outbound(msg).await;
    }

    /// Map a wire id onto the canonical `PeerRecord::peer_id` the UIs key on.
    ///
    /// `msg.sender` is an `identity_pub` (base64url of the public key) while
    /// peer lists are keyed by `peer_id` (hex SHA-256 *of* that key). They are
    /// different encodings rather than variants of one string, so a UI
    /// comparing a raw sender against its list matches nothing. The trailing
    /// `=` fallback covers the relay/signaling padding split, where the same
    /// key travels padded on one path and bare on the other.
    pub(super) fn resolve_presence_peer_id(&self, wire_id: &str) -> Option<String> {
        let store = self.peer_store.read();
        if let Some(record) = store.get(wire_id) {
            return Some(record.peer_id.clone());
        }
        if let Some(record) = store.get_by_identity(wire_id) {
            return Some(record.peer_id.clone());
        }
        let bare = wire_id.trim_end_matches('=');
        store
            .list_peers()
            .into_iter()
            .find(|r| r.identity_pub.trim_end_matches('=') == bare)
            .map(|r| r.peer_id.clone())
    }

    /// Record an inbound announce and emit the UI edge for it.
    pub(super) async fn note_peer_presence(&mut self, wire_id: &str, status: &str, is_reply: bool) {
        let Some(peer_id) = self.resolve_presence_peer_id(wire_id) else {
            debug!(
                "[presence] announce from unknown peer {} — ignored",
                &wire_id[..8.min(wire_id.len())]
            );
            return;
        };
        // Announces repeat every `PRESENCE_INTERVAL_S`, so only the edges are
        // worth a line — a peer coming or going is an event, the steady beat
        // that keeps it there is not.
        let was_present = self.peer_presence_seen.contains_key(&peer_id);
        let short = &peer_id[..8.min(peer_id.len())];
        if status == "offline" {
            if was_present {
                info!("[presence] {short} went offline");
            }
            self.peer_presence_seen.remove(&peer_id);
        } else {
            if !was_present {
                info!("[presence] {short} came online");
            }
            self.peer_presence_seen
                .insert(peer_id.clone(), Instant::now());
        }
        self.emit_event(ConnectionEvent::PresenceUpdated {
            peer_id,
            status: status.to_owned(),
        });
        if !is_reply && status != "offline" {
            self.send_presence_to(wire_id, true).await;
        }
    }

    /// Retire peers whose last announce aged out.
    ///
    /// A client that loses power or closes its laptop sends no farewell, so a
    /// timeout is the only thing that can ever turn its dot off.
    pub(super) fn expire_stale_presence(&mut self) {
        let ttl = Duration::from_secs(PRESENCE_TTL_S);
        let now = Instant::now();
        let stale: Vec<String> = self
            .peer_presence_seen
            .iter()
            .filter(|(_, seen)| now.duration_since(**seen) >= ttl)
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        for peer_id in stale {
            self.peer_presence_seen.remove(&peer_id);
            info!(
                "[presence] {} aged out after {PRESENCE_TTL_S}s — offline",
                &peer_id[..8.min(peer_id.len())]
            );
            self.emit_event(ConnectionEvent::PresenceUpdated {
                peer_id,
                status: "offline".to_owned(),
            });
        }
    }

    /// Broadcast our avatar config to a single trusted peer.
    ///
    /// Called after capability announce once the peer has a non-empty
    /// `transcript_hash` (meaning the Ed25519 handshake completed).
    /// The `config_json` string comes from `SettingsModel::avatar_config_json`.
    pub(super) async fn send_avatar_config(&mut self, peer_id: &str, config_json: &str) {
        if config_json.is_empty() {
            return;
        }
        let cfg_val: Value = match serde_json::from_str(config_json) {
            Ok(v) => v,
            Err(e) => {
                warn!("send_avatar_config: invalid JSON — {e}");
                return;
            }
        };
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::AvatarConfig, sender);
        msg.target = Some(peer_id.to_owned());
        msg.payload.insert("config".to_owned(), cfg_val);
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_capability_invoke(
        &mut self,
        peer_id: &str,
        feature_id: &str,
        params: Value,
        channel_hint: Option<String>,
    ) {
        let sender = self.identity.public_id();
        let mut payload = serde_json::Map::new();
        payload.insert("id".to_owned(), Value::String(feature_id.to_owned()));
        payload.insert("params".to_owned(), params);
        if let Some(hint) = channel_hint {
            payload.insert("channel_hint".to_owned(), Value::String(hint));
        }
        let mut msg = SignalingMessage::new(MessageType::CapabilityInvoke, sender);
        msg.target = Some(peer_id.to_owned());
        for (k, v) in payload {
            msg.payload.insert(k, v);
        }
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_pings(&mut self) {
        // Sweep expired pending invites (abandoned / timed-out handshakes).
        // This runs on every ping tick so the map stays bounded even when
        // the inviter never completes the handshake.
        let now = Instant::now();
        let before = self.pending_invites.len();
        self.pending_invites
            .retain(|_, v| now.duration_since(v.created_at) < INVITE_TTL);
        let pruned = before - self.pending_invites.len();
        if pruned > 0 {
            info!("[invites] pruned {pruned} expired pending invite(s)");
        }

        let sender = self.identity.public_id();
        let mut ping_msg = SignalingMessage::new(MessageType::Ping, sender.clone());
        ping_msg.source_device = self.device_id;
        // Sign the Ping — the supernode rejects unsigned messages.
        if let Ok(canonical) = ping_msg.canonical_bytes() {
            let sig = self.identity.sign(&canonical);
            use base64::Engine;
            ping_msg.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(&sig));
        }
        if let Ok(json) = ping_msg.to_json() {
            for sn in self.supernodes.values() {
                if sn.connected {
                    self.supernode_ping
                        .entry(sn.peer_id.clone())
                        .or_default()
                        .note_ping_sent();
                    let _ = sn.send_tx.try_send(WsMessage::Text(json.clone()));
                }
            }
        }
    }

    pub(super) fn record_supernode_pong(&mut self, supernode_id: &str) {
        if !self.supernodes.contains_key(supernode_id) {
            return;
        }
        let Some(stats) = self
            .supernode_ping
            .entry(supernode_id.to_owned())
            .or_default()
            .note_pong()
        else {
            return;
        };
        self.transport_stats.insert(supernode_id.to_owned(), stats);
    }
}
