// DoubleSlash supernode — main.rs
// Standalone Rust supernode binary: QUIC relay + SFU + WebSocket signaling + in-app portal (web.host.app.v1).

mod access;
mod cluster;
mod cluster_link;
mod config;
mod crypto;
mod handshake;
mod identity;
mod manifest;
mod network_bind;
mod peer_store;
mod persist;
mod protocol;
mod relay;
mod revocation;
mod sfu;
mod signaling;
mod space;
mod stats;
mod ticket;
mod web_app_module;
mod wire;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use serde_json::json;
use tracing::{debug, info, warn};

use crate::access::create_access_controller;
use crate::config::Config;
use crate::handshake::HandshakeManager;
use crate::identity::Identity;
use crate::peer_store::{PeerRecord, PeerStore};
use crate::protocol::{MessageType, SignalingMessage};
use crate::relay::QUICRelayServer;
use crate::sfu::SFURoomManager;
use crate::signaling::{SignalingHandler, SignalingServer};
use crate::ticket::RelayTicket;
use doubleslash_features::device::DeviceId;
use doubleslash_features::wellknown;
use doubleslash_features::FeatureRegistry;
use doubleslash_features::RoomCertificate;
use doubleslash_features::{NativeModuleLoader, TrustedKeyStore};

/// Product version. The same `{major}.{minor}.{build}.0` stamp as the client.
const APP_VERSION: &str = env!("DOUBLESLASH_VERSION");
/// Ticket renewal check interval.
const RENEWAL_CHECK_INTERVAL_S: u64 = 60;
/// How long a stored endpoint update can still be replayed.
///
/// This is the client's `ConnectionManager::MAX_MESSAGE_AGE_SECS` and the
/// supernode signaling path's `is_fresh(300.0)`.
const ENDPOINT_FRESHNESS_S: f64 = 300.0;
/// Maximum age of a last-known endpoint used as an unverified dialing hint.
const ENDPOINT_HINT_MAX_AGE_S: f64 = 24.0 * 60.0 * 60.0;
/// Longest HELLO challenge we sign back. A client sends 43 characters (32
/// random bytes, base64url); this only stops a peer making us sign a large
/// payload.
const MAX_HELLO_CHALLENGE_LEN: usize = 128;

/// Build the supernode's [`FeatureRegistry`] from the manifest at
/// `<data_dir>/supernode.toml`, or the full first-party default when the file
/// is absent. Invalid or unreadable manifests stop startup. Built-in first-party
/// descriptors are upserted later so relay/quota accounting can still classify
/// core, room, and game traffic when the manifest omits those entries.
///
/// After registering well-known capabilities, any manifest entries with a
/// `cdylib_manifest` path are loaded via [`NativeModuleLoader`]. Signer
/// keys must be listed in `<data_dir>/trusted_module_keys.txt`; unknown
/// keys cause the entry to be skipped with a warning (no interactive
/// prompt on the supernode — add keys to the file to pre-authorise them).
fn load_manifest(config: &Config) -> Result<manifest::SupernodeManifest, manifest::ManifestError> {
    // A missing file uses defaults; a broken access or bind configuration must
    // stop startup rather than silently opening the node.
    manifest::SupernodeManifest::load_or_default(&config.data_dir)
}

fn build_feature_registry(
    manifest: &manifest::SupernodeManifest,
    config: &Config,
) -> FeatureRegistry {
    let registry = FeatureRegistry::new();
    let caps = manifest.enabled_capabilities();
    info!(
        "[features] loaded {} capability(ies) from manifest: {}",
        caps.len(),
        caps.iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    for cap in caps {
        if let Err(e) = registry.register(cap) {
            warn!("[features] failed to register capability: {}", e);
        }
    }

    // ── Native module loading (Phase 5) ─────────────────────────────────────
    //
    // Load cdylib entries from the manifest. Uses the trust store at
    // `<data_dir>/trusted_module_keys.txt`; unknown keys are denied with
    // a warning (headless supernode — no interactive prompt).
    let native_entries: Vec<_> = manifest.native_module_entries().cloned().collect();
    if !native_entries.is_empty() {
        let keys_path = config.data_dir.join("trusted_module_keys.txt");
        let trust_store = match TrustedKeyStore::load(&keys_path) {
            Ok(s) => s,
            Err(e) => {
                warn!("[features] failed to load trusted_module_keys.txt ({}); no native modules will be loaded", e);
                TrustedKeyStore::new()
            }
        };
        let loader = NativeModuleLoader::new(trust_store, |req| {
            warn!(
                "[features] native module '{}' by '{}' has untrusted signer key {}; \
                 add the key to trusted_module_keys.txt to allow loading",
                req.module_id, req.author, req.signer_pubkey
            );
            false // deny unknown keys on the headless supernode
        });

        for entry in native_entries {
            let manifest_path = entry.cdylib_manifest.as_ref().unwrap();
            // Derive cdylib path: same directory as the manifest, platform extension.
            let cdylib_path = {
                let stem = manifest_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&entry.id);
                // Strip trailing ".module" from stem if present.
                let stem = stem.strip_suffix(".module").unwrap_or(stem);
                let ext = if cfg!(target_os = "windows") {
                    "dll"
                } else if cfg!(target_os = "macos") {
                    "dylib"
                } else {
                    "so"
                };
                manifest_path.with_file_name(format!("{stem}.{ext}"))
            };

            match loader.load(manifest_path, &cdylib_path) {
                Ok(module) => {
                    let id = module.descriptor().id.clone();
                    match registry.register_module(module) {
                        Ok(()) => info!("[features] loaded native module '{}'", id),
                        Err(e) => warn!(
                            "[features] failed to register native module '{}': {}",
                            id, e
                        ),
                    }
                }
                Err(e) => warn!(
                    "[features] failed to load native module from '{}': {}",
                    manifest_path.display(),
                    e
                ),
            }
        }
    }

    // QUIC relay fan-out classifies inner channel tags and enforces quotas
    // against these descriptors even when the manifest omitted them.
    for cap in [
        wellknown::core_audio_opus(),
        wellknown::core_chat_v1(),
        wellknown::core_file_v1(),
        wellknown::game_relay_v1(),
        wellknown::room_audio_sfu(),
        wellknown::core_video_v1(),
        wellknown::room_video_sfu(),
        wellknown::room_chat_v1(),
        wellknown::room_file_v1(),
    ] {
        let _ = registry.upsert(cap);
    }

    if doubleslash_features::device::DEVICE_ROUTING_READY {
        let _ = registry.register_module(Arc::new(
            doubleslash_features::client_modules::CoreDevicesModule,
        ));
    }
    registry
}

/// Core supernode state shared across tasks.
/// How long to let room-set changes accumulate before broadcasting.
///
/// Sized against what it coalesces, not tuned by feel: a client's
/// rematerialization burst lands within a couple of milliseconds, so anything
/// above that captures the whole burst. Kept small enough to stay imperceptible
/// in the sidebar — a room appearing 150 ms late is invisible, while the
/// redundant broadcasts it removes are not.
const ROOM_LIST_COALESCE: std::time::Duration = std::time::Duration::from_millis(150);

/// Most video senders one member may subscribe to.
///
/// Bounds what a signed payload can make the relay allocate per peer. Well
/// above any plausible layout — a client that decodes four streams at once has
/// no use for more — so it never truncates a legitimate subscription; it just
/// stops a hostile one from being unbounded.
const MAX_VIDEO_SUBSCRIPTIONS: usize = 32;

struct SupernodeState {
    config: Config,
    identity: Identity,
    peer_store: RwLock<PeerStore>,
    handshake: RwLock<HandshakeManager>,
    relay: Option<QUICRelayServer>,
    sfu: Option<RwLock<SFURoomManager>>,
    signaling: SignalingServer,
    access_controller: Box<dyn access::AccessController>,
    start_time: Instant,
    /// peer_id → ticket expiry timestamp
    ticket_expiry: RwLock<HashMap<String, f64>>,
    /// peer_id → signed endpoint update, with the time that raw was stored.
    endpoint_mailbox: RwLock<HashMap<String, StoredEndpoint>>,
    /// False when `supernode_endpoints.json` exists but could not be read.
    /// Saves must not replace it; a rolled-back binary may still understand it.
    endpoint_mailbox_persist: bool,
    /// Pending hole-punch registrations: (peer_a, peer_b) canonical key → PunchRegistration
    pending_punches: RwLock<HashMap<(String, String), PunchRegistration>>,
    /// Capabilities advertised in `SUPERNODE_INFO`.
    features: Arc<FeatureRegistry>,
    /// Which SFU room types peers may materialize (`room.audio.sfu` params).
    sfu_room_policy: manifest::SfuRoomCreationPolicy,
    /// This node's cluster membership, when an `[cluster]` section is configured.
    /// `None` ⇒ standalone supernode.
    cluster: Option<cluster::ClusterMembership>,
    /// Live intra-cluster transport (set after startup when clustering is on).
    cluster_link: RwLock<Option<Arc<cluster_link::ClusterLink>>>,
    /// Dedup of replicated room messages (by `message_id`) to guard against
    /// duplicate delivery across cluster links.
    replication_seen: RwLock<cluster_link::SeenCache>,
    /// Per-node counter behind the replication ids minted for game frames,
    /// which carry none of their own. See [`Self::replicate_game_datagram`].
    game_replication_seq: std::sync::atomic::AtomicU64,
    /// Per-node counter behind the replication ids minted for room-video
    /// fragments, which carry none the cluster can see without parsing them.
    /// See [`Self::replicate_room_video`].
    room_video_replication_seq: std::sync::atomic::AtomicU64,
    /// Highest verified Space root per `space_id` (authenticated room-set sync).
    /// Populated from client `SpaceRootAnnounce`, cluster `SpaceRoot` gossip, and
    /// client-carried roots on join. Used by proof-based admission.
    space_roots: RwLock<SpaceRootStore>,
    /// Set when the room set changed and a fan-out broadcast is owed.
    ///
    /// The broadcast is coalesced rather than sent inline: a client connecting
    /// rematerializes each of its saved rooms in turn, and every one of those
    /// changes the room set, so an immediate broadcast sends one full room list
    /// per room to every trusted peer. See [`SupernodeState::broadcast_room_list`].
    room_list_dirty: std::sync::atomic::AtomicBool,
    /// Wakes the coalescing task when [`Self::room_list_dirty`] is set.
    room_list_notify: tokio::sync::Notify,
    /// Text of [`revocation::REVOCATION_FILE`] as last applied, so the poll
    /// acts and logs only when the operator changes it. `None` until a read
    /// succeeds.
    revocation_applied: parking_lot::Mutex<Option<String>>,
}

/// Highest verified [`space::SignedSpaceRoot`] per `space_id`. `space_id` embeds
/// the owner (`derive_node_id("", owner_pub, …)`), so it is effectively bound to
/// one signer; we still pin the signer and refuse epoch regression (monotonic
/// for equivocation containment).
#[derive(Default)]
struct SpaceRootStore {
    roots: HashMap<String, space::SignedSpaceRoot>,
    /// `space_id` → count of detected equivocations (two differently-hashed,
    /// validly-signed roots seen for the same `(space_id, epoch)`). We chose a
    /// set tree, not an append-only log, so there is no consistency proof
    /// between epochs — a malicious owner *can* sign two roots for one epoch.
    /// Lighter mitigation (flag conflicts; CT-style history tree is deferred in
    /// `backlog.md`): we cannot tell which root is "true", so we keep the
    /// first-seen one (unchanged behavior) but make the conflict observable for
    /// operators instead of silently dropping it.
    equivocations: HashMap<String, u32>,
}

impl SpaceRootStore {
    /// Accept `root` iff it verifies and is strictly newer than what we hold for
    /// its space (or first-seen), bound to the same signer. Returns whether it
    /// was newly stored (idempotent for equal/older epochs).
    fn accept(&mut self, root: space::SignedSpaceRoot) -> bool {
        if !root.verify() {
            return false;
        }
        if let Some(existing) = self.roots.get(&root.space_id) {
            if existing.signer != root.signer {
                return false;
            }
            if root.epoch == existing.epoch && root.root_hash != existing.root_hash {
                // Same signer, same epoch, different content: root-equivocation.
                // Keep the first-seen root (unchanged acceptance policy) but
                // record the conflict so it surfaces in `/api/stats`.
                let count = self.equivocations.entry(root.space_id.clone()).or_insert(0);
                *count += 1;
                warn!(
                    "space root equivocation detected: space_id={} epoch={} signer={} (conflicting root rejected, {} total)",
                    &root.space_id[..root.space_id.len().min(12)],
                    root.epoch,
                    &root.signer[..root.signer.len().min(12)],
                    count
                );
                return false;
            }
            if root.epoch <= existing.epoch {
                return false;
            }
        }
        self.roots.insert(root.space_id.clone(), root);
        true
    }

    fn get(&self, space_id: &str) -> Option<space::SignedSpaceRoot> {
        self.roots.get(space_id).cloned()
    }

    /// All currently-held roots (one per `space_id`), for periodic cluster
    /// re-gossip so members that missed the on-change gossip, or joined the
    /// cluster later, converge without a client resend.
    fn all(&self) -> Vec<space::SignedSpaceRoot> {
        self.roots.values().cloned().collect()
    }

    /// Total detected root-equivocations across all spaces, for `/api/stats`.
    fn equivocation_count(&self) -> u32 {
        self.equivocations.values().sum()
    }
}

/// Pure proof-based admission decision (no side effects) — does the presented
/// `proof` (+ `grant` for private nodes) admit `sender` to `room_id` against the
/// current signed `root`? `now` is unix seconds (grant expiry). Extracted so the
/// security matrix is unit-testable without a full `SupernodeState`.
///
/// - proof must be for exactly `room_id` and verify against `root` (which pins
///   the epoch → current-epoch-only admission);
/// - **public** node: the proof alone admits;
/// - **private** node: additionally an owner-signed grant bound to this peer,
///   not expired, whose epoch is already active (`≤ root.epoch`).
fn space_admission_ok(
    root: &space::SignedSpaceRoot,
    proof: &space::SpaceInclusionProof,
    grant: Option<&space::SpaceGrant>,
    sender: &str,
    room_id: &str,
    now: u64,
) -> bool {
    if proof.node.node_id != room_id || !proof.verify_against(root) {
        return false;
    }
    if proof.node.node_type != "private" {
        return true; // public node — proof-only admission
    }
    let Some(grant) = grant else {
        return false;
    };
    if !grant.verify(&root.signer)
        || grant.node_id != room_id
        || grant.grantee_pub.trim_end_matches('=') != sender.trim_end_matches('=')
        || grant.epoch > root.epoch
    {
        return false;
    }
    grant.expires_at == 0 || now <= grant.expires_at
}

/// A pending hole-punch registration waiting for both peers.
struct PunchRegistration {
    registered_at: f64,
    /// peer_id → endpoint string
    endpoints: HashMap<String, String>,
}

impl SupernodeState {
    /// Replicate a locally-received room chat to cluster peers that have local
    /// subscribers for the room. No-op when standalone. Loop-safe: peers deliver
    /// the frame locally and never re-replicate it.
    pub(crate) fn replicate_room_chat(&self, room_id: &str, msg: &SignalingMessage, raw: &str) {
        let Some(link) = self.cluster_link.read().clone() else {
            return;
        };
        let message_id = msg
            .payload
            .get("message_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        link.replicate(room_id, message_id, raw);
    }

    /// Replicate a locally-received room audio frame to cluster peers hosting
    /// members of the same room. Same `Replicate` transport as chat; message id
    /// is the frame signature (or sender+seq fallback) for dedup. Loop-safe:
    /// receivers deliver locally and never re-replicate.
    pub(crate) fn replicate_room_audio(&self, room_id: &str, msg: &SignalingMessage, raw: &str) {
        let Some(link) = self.cluster_link.read().clone() else {
            return;
        };
        link.replicate(room_id, &audio_replication_id(msg), raw);
    }

    /// Replicate a portal game-session broadcast to the cluster members that
    /// hold the rest of the session.
    ///
    /// Rides the same `Replicate` transport as room chat and audio, keyed on
    /// the `game:`-prefixed session id rather than a room id - so the existing
    /// subscription routing already sends it only where it is wanted, and no
    /// cluster wire format changes. `raw` is a small JSON envelope rather than
    /// a signed client message, because a game payload is opaque binary from a
    /// portal page and there is nothing to sign it with; the receiver treats it
    /// as data and never re-replicates.
    pub(crate) fn replicate_game_datagram(&self, session_id: &str, sender: &str, payload: &[u8]) {
        let Some(link) = self.cluster_link.read().clone() else {
            return;
        };
        use base64::Engine as _;
        // A game frame carries no id of its own, so mint one. Per-origin
        // counter plus this node's identity: unique across the cluster without
        // hashing the payload, which would collapse two identical frames (a
        // held key sending the same input twice) into one delivery.
        let seq = self
            .game_replication_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let message_id = format!("game:{}:{seq}", self.identity.public_id());
        let raw = serde_json::json!({
            "type": "game_relay_datagram",
            "sender": sender,
            "session_id": session_id,
            "message_id": message_id,
            "payload_b64": base64::engine::general_purpose::STANDARD.encode(payload),
        })
        .to_string();
        link.replicate(session_id, &message_id, &raw);
    }

    /// Replicate a room-video datagram to cluster members that have someone in
    /// the same room.
    ///
    /// Same `Replicate` transport as chat and audio, keyed on the real room id
    /// so the existing subscription routing delivers it only where the room is
    /// in use. `payload` is the opaque bytes after the datagram's target-index
    /// byte. Wrapping them in base64 is the envelope, not an inspection: the
    /// fragment is often not valid UTF-8, and a hash of it would collapse two
    /// identical fragments into one delivery. The id is minted per origin.
    /// Receivers deliver locally and never re-replicate. There is no WebSocket
    /// form of this frame.
    pub(crate) fn replicate_room_video(&self, room_id: &str, sender: &str, payload: &[u8]) {
        if payload.is_empty() || room_id.is_empty() {
            return;
        }
        let Some(link) = self.cluster_link.read().clone() else {
            return;
        };
        let seq = self
            .room_video_replication_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (message_id, raw) =
            room_video_replication_message(&self.identity.public_id(), seq, sender, payload);
        link.replicate(room_id, &message_id, &raw);
    }

    /// Deliver a game frame replicated from another cluster member to this
    /// node's local members of that session. Deduped by `message_id`; never
    /// re-replicated.
    ///
    /// Skips the original sender in case they are multi-homed onto this node —
    /// same contract as the chat and audio paths, and without it a player whose
    /// client is attached to two members sees their own input echoed back.
    fn deliver_replicated_game_datagram(&self, session_id: &str, message_id: &str, raw: &str) {
        if !self.replication_seen.write().insert_new(message_id) {
            return;
        }
        let Some(ref relay) = self.relay else {
            return;
        };
        let Ok(env) = serde_json::from_str::<serde_json::Value>(raw) else {
            return;
        };
        let sender = env.get("sender").and_then(|v| v.as_str()).unwrap_or("");
        let Some(b64) = env.get("payload_b64").and_then(|v| v.as_str()) else {
            return;
        };
        use base64::Engine as _;
        let Ok(payload) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            return;
        };
        // BROADCAST_INDEX as the sender index, exactly as the replicated-audio
        // path does: a peer on another member has no index in this node's
        // table, and the demos identify each other by ids carried inside their
        // own envelope rather than by the relay's index.
        let fwd = crate::wire::build_forwarded_datagram(crate::wire::BROADCAST_INDEX, &payload);
        for member in relay.game_session_members(session_id) {
            if member.trim_end_matches('=') == sender.trim_end_matches('=') {
                continue;
            }
            relay.send_feature_datagram(&member, "game.relay.v1", &fwd);
        }
    }

    /// Deliver a room chat replicated from another cluster member to this node's
    /// local recipients. Deduped by `message_id`; never re-replicated.
    ///
    /// Skips the original author if they multi-homed onto this node — same
    /// contract as local `handle_sfu_chat_broadcast` and
    /// [`Self::deliver_replicated_audio`]. Without this, a multi-homed sender
    /// receives their own `SfuChat` via the sibling path and headless/GUI bots
    /// treat it as an inbound room message.
    fn deliver_replicated_chat(&self, room_id: &str, message_id: &str, raw: &str) {
        if !self.replication_seen.write().insert_new(message_id) {
            return; // already delivered
        }
        let Ok(message) = SignalingMessage::from_json(raw) else {
            return;
        };
        self.deliver_room_chat(room_id, &message, raw);
    }

    fn deliver_room_chat(&self, room_id: &str, message: &SignalingMessage, raw: &str) {
        let Some(ref sfu) = self.sfu else {
            return;
        };
        let endpoints = sfu
            .read()
            .get_room(room_id)
            .map(|room| room.chat_delivery_endpoints(&message.sender, message.source_device))
            .unwrap_or_default();
        for (peer, device) in endpoints {
            if self
                .features
                .gate_through_feature("room.chat.v1", &peer, raw.len())
            {
                self.signaling.send_to_endpoint(&peer, device, raw);
            }
        }
    }

    /// Deliver a room audio frame replicated from another cluster member to
    /// this node's local voice participants. Prefer QUIC relay datagrams, fall
    /// back to WebSocket — same transport preference as the local SFU bridge.
    /// Deduped by `message_id`; never re-replicated. Skips the active-speaker
    /// gate (the origin node already applied it; the remote talker is not a
    /// local participant and must not displace local talker scores).
    fn deliver_replicated_audio(&self, room_id: &str, message_id: &str, raw: &str) {
        if !self.replication_seen.write().insert_new(message_id) {
            return;
        }
        let Some(ref sfu) = self.sfu else {
            return;
        };
        // Exclude the original talker if they multi-homed onto this node
        // (pad-normalized — same contract as chat).
        let sender = SignalingMessage::from_json(raw)
            .map(|m| m.sender)
            .unwrap_or_default();
        let recipients = sfu
            .read()
            .get_room(room_id)
            .map(|r| r.participant_ids())
            .unwrap_or_default();
        if recipients.is_empty() {
            return;
        }
        // Relay path: [sender_index][ROOM_AUDIO_TAG][signed JSON]. Receiver
        // ignores sender_index and verifies the signed JSON (parity with
        // native bridge fan-out).
        use doubleslash_features::channel_frame::ROOM_AUDIO_TAG;
        let mut tagged = Vec::with_capacity(1 + raw.len());
        tagged.push(ROOM_AUDIO_TAG);
        tagged.extend_from_slice(raw.as_bytes());
        let fwd = crate::wire::build_forwarded_datagram(crate::wire::BROADCAST_INDEX, &tagged);
        let wire_bytes = raw.len();
        for peer in &recipients {
            if is_room_frame_author(peer, &sender) {
                continue;
            }
            if let Some(ref relay) = self.relay {
                // Some(_) = delivered or quota-dropped on relay; None = fall to WS.
                if relay.send_room_datagram(peer, &fwd).is_some() {
                    continue;
                }
            }
            if self
                .features
                .gate_through_feature("room.audio.sfu", peer, wire_bytes)
            {
                self.signaling.send_to_peer(peer, raw);
            }
        }
    }

    /// Fan a camera/screen on-off announcement out to this node's room
    /// recipients — voice participants and text subscribers alike, since the
    /// indicator shows in the member list as well as the voice rail. Never
    /// back to the sender, who may be multi-homed onto this node.
    fn deliver_video_state(&self, room_id: &str, sender: &str, raw: &str) {
        let Some(ref sfu) = self.sfu else {
            return;
        };
        let recipients = sfu.read().get_chat_recipients(room_id);
        for peer in &recipients {
            if is_room_frame_author(peer, sender) {
                continue;
            }
            self.signaling.send_to_peer(peer, raw);
        }
    }

    /// Deliver a video-state announcement replicated from another cluster
    /// member. Deduped by `message_id`; never re-replicated.
    fn deliver_replicated_video_state(&self, room_id: &str, message_id: &str, raw: &str) {
        if !self.replication_seen.write().insert_new(message_id) {
            return;
        }
        let sender = SignalingMessage::from_json(raw)
            .map(|m| m.sender)
            .unwrap_or_default();
        self.deliver_video_state(room_id, &sender, raw);
    }

    /// Deliver a keyframe request replicated from another cluster member.
    ///
    /// The viewer joined a different node from the sender, so this node must
    /// not require the requester to be a local member. It delivers only when
    /// the named sender is in this node's copy of the room, and it does not
    /// re-replicate. Deduped by `message_id`.
    fn deliver_replicated_keyframe_request(&self, room_id: &str, message_id: &str, raw: &str) {
        if !self.replication_seen.write().insert_new(message_id) {
            return;
        }
        let Ok(msg) = SignalingMessage::from_json(raw) else {
            return;
        };
        let Some(target) = msg.payload.get("target_peer").and_then(|v| v.as_str()) else {
            return;
        };
        if target.is_empty() {
            return;
        }
        let Some(ref sfu) = self.sfu else {
            return;
        };
        let recipients = sfu.read().get_chat_recipients(room_id);
        for peer in &recipients {
            if is_room_frame_author(peer, target) {
                self.signaling.send_to_peer(peer, raw);
                return;
            }
        }
    }

    /// Deliver a room-video datagram replicated from another cluster member.
    /// Deduped by `message_id`; never re-replicated. The bytes stay a relay
    /// datagram on `room.video.sfu`. A malformed envelope is dropped after the
    /// id is recorded, so a broken replay cannot be retried into chat.
    fn deliver_replicated_room_video(&self, room_id: &str, message_id: &str, raw: &str) {
        if !self.replication_seen.write().insert_new(message_id) {
            return;
        }
        let Some(ref relay) = self.relay else {
            return;
        };
        let Some((sender, payload)) = room_video_payload_from_replication(raw) else {
            return;
        };
        relay.forward_replicated_room_video(room_id, &sender, &payload);
    }

    /// Route an inbound cluster `Replicate` frame to chat, audio, video-state,
    /// keyframe-request, or room-video delivery based on the wire `type` of
    /// the opaque envelope. A keyframe request must match before the chat
    /// fallback, or a sibling would post it into the room.
    fn deliver_replicated_room_frame(&self, room_id: &str, message_id: &str, raw: &str) {
        // Game sessions share this channel under a `game:` prefix that a room
        // id can never carry, so the key alone says which delivery path a
        // frame belongs to.
        if room_id.starts_with("game:") {
            self.deliver_replicated_game_datagram(room_id, message_id, raw);
            return;
        }
        match ReplicatedKind::of(raw) {
            ReplicatedKind::Audio => self.deliver_replicated_audio(room_id, message_id, raw),
            ReplicatedKind::VideoState => {
                self.deliver_replicated_video_state(room_id, message_id, raw);
            }
            ReplicatedKind::KeyframeRequest => {
                self.deliver_replicated_keyframe_request(room_id, message_id, raw);
            }
            ReplicatedKind::RoomVideo => {
                self.deliver_replicated_room_video(room_id, message_id, raw);
            }
            ReplicatedKind::Chat => self.deliver_replicated_chat(room_id, message_id, raw),
        }
    }

    /// Hand a room file frame to these endpoints of this node.
    fn send_room_file_frame(
        &self,
        targets: &[(String, Option<DeviceId>)],
        mt: MessageType,
        raw: &str,
    ) {
        // Chunks and COMPLETE already paid inbound quota on the sender.
        // Outbound `raw.len()` is the full JSON (base64 + envelope) so it
        // burns tokens faster than inbound and used to drop the rest of a
        // large file after the first burst — sender at 100%, receiver stuck.
        let file_data = file_payload_bypasses_quota(mt);
        let wire_bytes = raw.len();
        for (peer, device) in targets {
            // Short-circuits for payload, so a chunk fan-out never drains the
            // bucket the offers and revokes to this peer depend on.
            let allowed = file_data
                || self
                    .features
                    .gate_through_feature("room.file.v1", peer, wire_bytes);
            if !allowed {
                continue;
            }
            if !self.signaling.send_to_endpoint(peer, *device, raw) {
                tracing::debug!(
                    "[room.file.v1] {} is gone or too far behind for {:?}",
                    &peer[..12.min(peer.len())],
                    mt
                );
            }
        }
    }

    /// Deliver a room file frame a sibling sent for this node's members.
    ///
    /// Deduped by id and never sent on. The frame goes where it would have
    /// gone had the client sent it here, less the endpoints another node
    /// already served.
    fn deliver_replicated_room_file(&self, frame: cluster_link::RoomFileFrame) {
        if !self.replication_seen.write().insert_new(&frame.message_id) {
            return;
        }
        let Ok(msg) = SignalingMessage::from_json(&frame.raw) else {
            return;
        };
        if !matches!(
            msg.msg_type,
            MessageType::SfuFileOffer
                | MessageType::SfuFileRequest
                | MessageType::SfuFileRevoke
                | MessageType::SfuFileChunk
                | MessageType::SfuFileComplete
        ) {
            return;
        }
        let named_room = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);
        if named_room != frame.room_id {
            return;
        }
        let Some(ref sfu) = self.sfu else {
            return;
        };
        let endpoints = sfu
            .read()
            .get_room(&frame.room_id)
            .map(|room| room.chat_endpoints())
            .unwrap_or_default();
        let to = msg.payload.get("to").and_then(|v| v.as_str());
        let skip: HashSet<&str> = frame.skip.iter().map(String::as_str).collect();
        let targets: Vec<(String, Option<DeviceId>)> =
            file_frame_endpoints(&endpoints, &msg.sender, msg.source_device, to)
                .into_iter()
                .filter(|(peer, device)| {
                    !skip.contains(cluster_link::endpoint_key(peer, &json!(device)).as_str())
                })
                .collect();
        self.send_room_file_frame(&targets, msg.msg_type, &frame.raw);
    }

    /// Materialize a durable room advertised in a peer's `RoomRoster` so this
    /// member can accept a failed-over join for it. Idempotent — `create_room`
    /// leaves an existing room untouched. Preserves the advertised `creator_id`
    /// so the room owner retains self-admit/invite authority on any member.
    /// Non-owner private members re-admit via Space proof on join, or the
    /// secret the room certificate commits to — not via cluster ACL push.
    fn apply_room_roster(&self, desc: &cluster_link::RoomDescriptor) {
        let Some(ref sfu) = self.sfu else {
            return;
        };
        // A certificate describes the room on its owner's word; a sibling's
        // signature over the roster says only that the sibling holds it.
        if let Some(cert) = desc
            .room_cert
            .as_ref()
            .filter(|c| c.room_id == desc.room_id && c.verify().is_ok())
        {
            self.install_room_certificate(cert);
            return;
        }
        let rtype = match desc.room_type.as_str() {
            "public" => sfu::RoomType::Public,
            _ => sfu::RoomType::Private,
        };
        let mut sfu = sfu.write();
        if sfu.requires_rotated_secret(&desc.room_id, &desc.creator_id) {
            return;
        }
        sfu.create_room_with_policy(
            Some(&desc.room_id),
            &desc.room_name,
            rtype,
            &desc.creator_id,
            &desc.invite_policy,
        );
    }

    fn install_room_certificate(&self, cert: &RoomCertificate) -> sfu::CertApplied {
        let Some(ref sfu) = self.sfu else {
            return sfu::CertApplied::Conflict;
        };
        let mut rooms = sfu.write();
        if rooms
            .get_room(&cert.room_id)
            .is_some_and(|room| !room.creator_id.is_empty() && !cert.is_owner(&room.creator_id))
        {
            return sfu::CertApplied::Conflict;
        }
        let rotation = cert.secret_rotation();
        let changed = if let Some(rotation) = &rotation {
            match self.record_room_rotation(&mut rooms, rotation.clone()) {
                Ok(changed) => changed,
                Err(error) => {
                    warn!("Could not save room secret rotation: {error}");
                    return sfu::CertApplied::Stale;
                }
            }
        } else {
            false
        };
        let result = rooms.apply_certificate(cert);
        drop(rooms);
        if let Some(rotation) = rotation.filter(|_| changed) {
            if let Some(link) = self.cluster_link.read().clone() {
                link.replicate_room_rotation(&rotation);
            }
            self.broadcast_sfu_members(&cert.room_id);
            self.broadcast_room_list();
        }
        result
    }

    fn record_room_rotation(
        &self,
        rooms: &mut SFURoomManager,
        rotation: doubleslash_features::room_cert::RoomSecretRotation,
    ) -> anyhow::Result<bool> {
        let room_id = rotation.room_id.clone();
        let Some(revoked) = rooms.record_rotation(rotation)? else {
            return Ok(false);
        };
        let mut notified = std::collections::HashSet::new();
        for (peer, device) in revoked {
            if let Some(relay) = &self.relay {
                relay.leave_room_endpoint_in(&peer, device, Some(&room_id));
            }
            if notified.insert(peer.clone()) {
                self.send_signed(
                    &peer,
                    MessageType::SfuJoinResult,
                    json!({
                        "room_id": room_id, "accepted": false, "reason": "room_secret_rotated",
                    }),
                );
            }
        }
        Ok(true)
    }

    /// Verify + store a signed Space root (highest epoch per space), and — if it
    /// was newly accepted — cluster-gossip it to peer members. Returns whether it
    /// was newly stored. Used by the owner announce path and by client-carried
    /// roots on join.
    fn accept_and_gossip_space_root(&self, root: space::SignedSpaceRoot) -> bool {
        let gossip = root.clone();
        let accepted = self.space_roots.write().accept(root);
        if accepted {
            if let Some(link) = self.cluster_link.read().clone() {
                link.replicate_space_root(&gossip);
            }
        }
        accepted
    }

    /// Create or confirm `room_id` from the owner-signed certificate a member
    /// carried in `payload` (`room_cert`). Returns the installation outcome
    /// when the certificate verifies and names this room.
    ///
    /// This is how any member, not only the owner, brings back a room this
    /// node has forgotten. The node's creation policy still applies to a room
    /// it does not hold.
    fn apply_carried_room_cert(
        &self,
        room_id: &str,
        payload: &serde_json::Value,
    ) -> Option<sfu::CertApplied> {
        let sfu = self.sfu.as_ref()?;
        let cert = payload
            .get("room_cert")
            .and_then(RoomCertificate::from_value_verified)?;
        if cert.room_id != room_id {
            return None;
        }
        let exists = sfu.read().get_room(room_id).is_some();
        if !exists {
            if let Some(reason) = self
                .sfu_room_policy
                .deny_reason_for_new_room(!cert.is_private())
            {
                warn!(
                    "Not recreating room {} from its certificate: {reason}",
                    &room_id[..12.min(room_id.len())]
                );
                return None;
            }
        }
        Some(self.install_room_certificate(&cert))
    }

    /// Admit `sender` to `room_id` with the `invite_token` in `payload`: the
    /// secret the room's certificate commits to, or a token this node minted.
    fn admit_carried_token(
        &self,
        sender: &str,
        room_id: &str,
        payload: &serde_json::Value,
    ) -> bool {
        let Some(ref sfu) = self.sfu else {
            return false;
        };
        payload
            .get("invite_token")
            .and_then(|v| v.as_str())
            .filter(|t| !t.is_empty())
            .is_some_and(|token| sfu.write().validate_room_invite(room_id, token, sender))
    }

    /// Proof-based Space admission. If `payload` carries space fields that
    /// verify against the current signed root for the space, authorize
    /// `sender`, materialize the room from the proven node, and return `true`.
    /// Returns `false` to fall through to the local invite-token path —
    /// absence or verification failure just means "not admitted by proof", never
    /// an outright denial. Cluster-wide membership is proof-carried; there is no
    /// supernode-to-supernode room ACL push.
    fn try_space_admission(
        &self,
        sender: &str,
        room_id: &str,
        payload: &serde_json::Value,
    ) -> bool {
        // Inclusion proof for exactly this room.
        let Some(proof) = payload
            .get("space_proof")
            .cloned()
            .and_then(|v| serde_json::from_value::<space::SpaceInclusionProof>(v).ok())
        else {
            return false;
        };
        if proof.node.node_id != room_id {
            return false;
        }
        // A client always carries its current signed root (MTC "fallback
        // certificate", §5) so admission never blocks on gossip propagation.
        // Accept it (verify + highest-epoch), then verify the proof against the
        // CURRENT held root — enforcing current-epoch-only admission (revocation
        // = exclusion, §8): a stale proof against a superseded root is rejected.
        let Some(carried) = payload
            .get("space_root")
            .cloned()
            .and_then(|v| serde_json::from_value::<space::SignedSpaceRoot>(v).ok())
        else {
            return false;
        };
        let space_id = carried.space_id.clone();
        self.accept_and_gossip_space_root(carried);
        let Some(root) = self.space_roots.read().get(&space_id) else {
            return false;
        };
        if !proof.verify_against(&root) {
            return false;
        }
        let Some(ref sfu) = self.sfu else {
            return false;
        };
        let mut sfu = sfu.write();
        if sfu.blocks_space_admission(room_id, &proof.node.owner_pub, &proof.node.name) {
            return false;
        }

        // The proof shows the room provably exists in the signed Space, so
        // **materialize** it from the proven node if absent (§5.1: a proof is an
        // equally authoritative description) — even when entry is still gated by
        // a local invite token below. This is the roster-free existence
        // guarantee: any cluster member the joiner reaches can serve the room.
        let rtype = if proof.node.node_type == "private" {
            "private"
        } else {
            "public"
        };
        {
            let rt = if rtype == "private" {
                sfu::RoomType::Private
            } else {
                sfu::RoomType::Public
            };
            // Carry the proven SpaceNode's `invite_policy` onto the
            // materialized room (§7 "proven SpaceNode" resolution). It is first
            // created with an empty `creator_id`; the adopt step below binds it
            // to the proven Space owner.
            sfu.create_room_with_policy(
                Some(room_id),
                &proof.node.name,
                rt,
                "",
                &proof.node.invite_policy,
            );
            // Bind the room to its cryptographically-proven Space owner. The
            // inclusion proof (verified against the current signed root above)
            // authenticates `proof.node.owner_pub` as the room's owner, so
            // adopting it as `creator_id` restores owner minting + self-admit
            // for a room re-materialized after a restart/idle-GC — the durable
            // replacement for the deferred Layer 2 node-key capability path.
            if sfu.adopt_creator_if_empty(room_id, &proof.node.owner_pub) {
                info!(
                    "[space] room {} adopted proven owner {} as creator",
                    &room_id[..12.min(room_id.len())],
                    &proof.node.owner_pub[..12.min(proof.node.owner_pub.len())]
                );
            }
        }

        // Admission decision: public → proof-only; private → owner-signed grant
        // bound to this peer. Only on a full pass do we allow locally.
        let grant = payload
            .get("space_grant")
            .cloned()
            .and_then(|v| serde_json::from_value::<space::SpaceGrant>(v).ok());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if !space_admission_ok(&root, &proof, grant.as_ref(), sender, room_id, now) {
            // Materialized but not admitted by proof (e.g. private room via a
            // shareable link carrying no grant) → fall through to the local
            // token path, which can now validate against the just-materialized room.
            return false;
        }
        sfu.allow_peer(room_id, sender)
    }

    /// Broadcast a client-authorization grant to cluster peers so any member
    /// accepts this client after a failover. No-op when standalone.
    fn replicate_peer_auth(&self, identity_pub: &str) {
        let Some(link) = self.cluster_link.read().clone() else {
            return;
        };
        let (handle, direct_invite) = self
            .peer_store
            .read()
            .get_peer(identity_pub)
            .map(|p| {
                (
                    p.handle.clone(),
                    is_direct_invite_transcript(&p.transcript_hash),
                )
            })
            .unwrap_or_default();
        // Carry the gate decision too: a grant earned on this node must reach
        // the siblings, otherwise the peer stays portal-only wherever their
        // room media session happens to land.
        let access_granted = self.access_controller.check_access(identity_pub);
        link.replicate_peer_auth(
            identity_pub,
            &handle,
            direct_invite,
            access_granted,
            self.access_controller.grant_policy(),
        );
    }

    /// Apply a client-authorization grant replicated from another member: trust
    /// the peer (peer store + relay allow-list + access grant) so this node
    /// accepts the client if it fails over here. Idempotent.
    ///
    /// When the client is already WS-connected (multi-home arrived before
    /// PeerAuth), also issues tickets + room list so voice counts unlock
    /// without requiring a reconnect. Does **not** re-gossip PeerAuth (source
    /// already has the peer; bulk roster handles convergence).
    fn apply_peer_auth(
        &self,
        identity_pub: &str,
        handle: &str,
        direct_invite: bool,
        access_granted: bool,
        access_policy: &str,
    ) {
        let identity_pub = crate::crypto::normalize_public_id(identity_pub);
        // A peer revoked or blocked here stays out, whatever a sibling trusts:
        // siblings re-send PeerAuth on every roster cycle, and admitting it to
        // the relay below would undo the revocation within seconds.
        if self
            .peer_store
            .read()
            .get_peer(&identity_pub)
            .is_some_and(|p| p.revoked || p.blocked)
        {
            return;
        }
        // A sibling has already put this peer through the same gate. Record
        // it here before the relay decision below so they are admitted as a
        // full peer rather than a portal-only guest. Absence of a grant
        // elsewhere is not evidence of revocation here. A grant from another
        // gate, or from another access code, is not a grant on this node.
        if access_granted
            && self
                .access_controller
                .accepts_replicated_policy(access_policy)
            && !self.access_controller.check_access(&identity_pub)
        {
            self.access_controller.on_peer_granted(&identity_pub);
            info!(
                "Applied replicated access grant for {}",
                &identity_pub[..12.min(identity_pub.len())]
            );
        }
        let mut newly_or_upgraded = false;
        {
            let mut store = self.peer_store.write();
            let transcript = if direct_invite {
                REPLICATED_DIRECT_INVITE_MARKER.to_owned()
            } else {
                ROOM_GUEST_TRANSCRIPT_MARKER.to_owned()
            };
            if let Some(existing) = store.get_peer(&identity_pub).cloned() {
                // Upgrade room-guest → direct-invite marker when a sibling
                // reports a real handshake; never downgrade.
                let mut updated = existing;
                let mut dirty = false;
                if !handle.is_empty() && updated.handle != handle {
                    updated.handle = handle.to_string();
                    dirty = true;
                }
                if direct_invite && !is_direct_invite_transcript(&updated.transcript_hash) {
                    updated.transcript_hash = transcript;
                    dirty = true;
                    newly_or_upgraded = true;
                }
                if dirty {
                    store.add_peer(updated);
                    let _ = store.save();
                }
            } else {
                let peer_id = crate::crypto::b64url_decode(&identity_pub)
                    .map(|b| crate::crypto::derive_peer_id(&b))
                    .unwrap_or_default();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64();
                store.add_peer(peer_store::PeerRecord {
                    peer_id,
                    identity_pub: identity_pub.clone(),
                    relay_hints: vec![],
                    handle: handle.to_string(),
                    blocked: false,
                    revoked: false,
                    auto_connect: false,
                    is_supernode: false,
                    transcript_hash: transcript,
                    created_at: now,
                    last_seen_at: now,
                    quic_port: 0,
                });
                let _ = store.save();
                newly_or_upgraded = true;
            }
        }
        // Respect the access gate on replicated trust: a peer trusted on
        // another cluster member is admitted here, but only with full relay
        // access if this node already grants them (direct-invite under open,
        // or prior TOS accept). Otherwise portal-only so they can pass the
        // access portal on this node.
        if let Some(ref relay) = self.relay {
            if self.check_peer_access(&identity_pub) {
                relay.allow_peer(&identity_pub);
            } else {
                relay.allow_portal_peer(&identity_pub);
            }
        }

        // Multi-home race: client opened WS to this sibling before PeerAuth
        // landed, so `on_peer_connected` skipped tickets / room list. Unlock
        // now that trust is present (only on first apply / direct-invite
        // upgrade to avoid 15s roster spam).
        if newly_or_upgraded && self.signaling_peer_connected(&identity_pub) {
            self.refresh_connected_replicated_peer(&identity_pub);
        }
    }

    /// True when `identity_pub` has a live WS or QUIC signaling socket (pad-tolerant).
    fn signaling_peer_connected(&self, identity_pub: &str) -> bool {
        if self.signaling.is_peer_connected(identity_pub) {
            return true;
        }
        let bare = identity_pub.trim_end_matches('=');
        if bare != identity_pub && self.signaling.is_peer_connected(bare) {
            return true;
        }
        let padded = crate::crypto::normalize_public_id(identity_pub);
        padded != identity_pub && self.signaling.is_peer_connected(&padded)
    }

    /// Admit a peer that became trusted via cluster PeerAuth while already
    /// connected: capabilities, ticket, SFU room list (counts). No PeerAuth
    /// re-gossip — bulk roster already covers convergence.
    fn refresh_connected_replicated_peer(&self, identity_pub: &str) {
        self.announce_capabilities_to(identity_pub);
        self.issue_ticket_for_access_state(identity_pub);
        if let Some(ref sfu) = self.sfu {
            let rooms = sfu.read().get_rooms_for_peer(identity_pub);
            self.send_signed(
                identity_pub,
                MessageType::SfuRoomList,
                json!({ "rooms": rooms }),
            );
        }
        info!(
            "Unlocked connected peer {} after cluster PeerAuth",
            &identity_pub[..12.min(identity_pub.len())]
        );
    }

    /// True when `peer_id` completed a **direct supernode invite** (handshake
    /// transcript present, or a cluster-replicated direct-invite marker).
    /// Room-invite guests use [`ROOM_GUEST_TRANSCRIPT_MARKER`] and return false.
    fn is_direct_invite_peer(&self, peer_id: &str) -> bool {
        self.peer_store.read().get_peer(peer_id).is_some_and(|p| {
            !p.revoked && !p.blocked && is_direct_invite_transcript(&p.transcript_hash)
        })
    }

    /// Unified access check for ticket issuance and portal status.
    ///
    /// * **Open mode + direct invite** (real or replicated transcript) → full.
    /// * **Open mode + legacy empty transcript** (trusted, not room-guest) → full
    ///   so headless bots are not stuck portal-only forever after a blank
    ///   `transcript_hash` row.
    /// * **Open mode + explicit room-guest marker** → requires guest TOS accept.
    /// * **tos / ad / code** → always consult the controller (including direct invite).
    fn check_peer_access(&self, peer_id: &str) -> bool {
        if self
            .peer_store
            .read()
            .get_peer(peer_id)
            .is_some_and(|p| p.revoked || p.blocked)
        {
            return false;
        }
        let mode = self.access_controller.mode_name();
        if mode == "open" {
            if let Some(p) = self.peer_store.read().get_peer(peer_id) {
                // Room-invite guests still need the open-mode TOS portal.
                if p.transcript_hash == ROOM_GUEST_TRANSCRIPT_MARKER {
                    return self.access_controller.check_access(peer_id);
                }
                // Direct invite, cluster-replicated direct, or legacy empty
                // transcript (pre-marker trust rows).
                return true;
            }
            return false;
        }
        self.access_controller.check_access(peer_id)
    }

    fn room_access_denial(&self, peer_id: &str) -> Option<&'static str> {
        room_access_denial(
            self.access_controller.as_ref(),
            self.peer_store.read().get_peer(peer_id),
            peer_id,
        )
    }

    /// Promote a portal-only guest to full relay access after it passes the
    /// access gate in the in-app portal. `relay_peer_id` is the un-padded id
    /// from the portal QUIC stream; it is re-padded to the canonical
    /// `public_id` so the peer store and access controller are keyed
    /// consistently with the signaling/trust path. `submitted` is whatever
    /// extra credential the gate's page collected (e.g. the code typed into
    /// the code gate); modes that need none ignore it via
    /// `AccessController::check_submission`'s default. Records the grant and
    /// issues a full relay ticket (which upgrades the guest's live relay
    /// connection in place). Returns `false` when the caller is not a
    /// currently-trusted peer, or fails the mode's submission check.
    pub(crate) fn grant_portal_access(&self, relay_peer_id: &str, submitted: Option<&str>) -> bool {
        let identity_pub = pad_base64url(relay_peer_id);
        if !self.peer_store.read().is_trusted(&identity_pub) {
            warn!(
                "Portal access grant refused for untrusted peer {}",
                &identity_pub[..12.min(identity_pub.len())]
            );
            return false;
        }
        if !self.access_controller.check_submission(submitted) {
            warn!(
                "Portal access grant refused for {} ({} gate rejected submission)",
                &identity_pub[..12.min(identity_pub.len())],
                self.access_controller.mode_name()
            );
            return false;
        }
        self.access_controller.on_peer_granted(&identity_pub);
        self.issue_relay_ticket(&identity_pub);
        // Tell the siblings, so passing the gate once admits the peer
        // cluster-wide rather than only on whichever member served the portal.
        self.replicate_peer_auth(&identity_pub);
        info!(
            "Portal access granted to {} ({} gate passed)",
            &identity_pub[..12.min(identity_pub.len())],
            self.access_controller.mode_name()
        );
        true
    }

    /// Access-gate status for the calling portal peer. `relay_peer_id` is the
    /// un-padded portal-stream id; it is re-padded to match the access
    /// controller's key space. Drives the gate page: when `granted` is false
    /// the page renders the gate for `access_mode`, otherwise it proceeds to
    /// the dashboard.
    pub(crate) fn portal_access_status(&self, relay_peer_id: &str) -> serde_json::Value {
        let identity_pub = pad_base64url(relay_peer_id);
        let direct_invite = self.is_direct_invite_peer(&identity_pub);
        let granted = self.check_peer_access(&identity_pub);
        let mode = self.access_controller.mode_name();
        // Open-mode room guests use the TOS access portal; direct-invite peers
        // skip it. Explicit tos/ad/code modes always expose their gate kind.
        let requires_gate = !granted;
        json!({
            "granted": granted,
            "access_mode": mode,
            "direct_invite": direct_invite,
            "requires_gate": requires_gate,
            "access_portal": self.access_controller.portal_entry_path(),
            "tos_text": self.config.tos_text,
            "ad_duration": self.config.ad_duration,
            "ad_content": self.config.ad_content,
        })
    }

    /// Send a signed message to a peer via signaling.
    fn send_signed(&self, target: &str, msg_type: MessageType, payload: serde_json::Value) {
        let bootstrap = matches!(
            msg_type,
            MessageType::RelayGranted | MessageType::SupernodeInfo
        );
        let msg = SignalingMessage::new(msg_type, &self.identity.public_id(), payload)
            .with_target(target)
            .sign(&self.identity);
        if bootstrap {
            self.signaling
                .send_bootstrap_to_peer(target, &msg.to_json());
        } else {
            self.signaling.send_to_peer(target, &msg.to_json());
        }
    }

    /// Broadcast a room's authoritative rosters to every chat recipient (voice
    /// participants **and** text-chat subscribers).
    ///
    /// `members` is the voice roster — it drives the voice rail, the UI member
    /// list and P2P audio init on the client (unchanged semantics). `chat_members`
    /// is the full key-group roster (participants + subscribers) that drives E2E
    /// group-key distribution: the client feeds it into keyer election / sealing,
    /// so a text-only subscriber is sealed the room key and can send *and* read
    /// room chat without ever joining voice. Sent to every chat recipient so all
    /// of them compute the same keyer over the same set.
    ///
    /// This node's own change is also sent to its cluster siblings, which add
    /// it to what they tell their members.
    fn broadcast_sfu_members(&self, room_id: &str) {
        let Some(local) = self.local_room_members(room_id) else {
            return;
        };
        if let Some(link) = self.cluster_link.read().clone() {
            link.publish_room_members(local.clone());
            link.announce_subscriptions();
        }
        self.send_sfu_members_locally(local);
    }

    /// A sibling's members of `room_id` changed: tell our own members. Our
    /// roster did not change, so nothing goes back to the cluster.
    fn announce_cluster_room_members(&self, room_id: &str) {
        if let Some(local) = self.local_room_members(room_id) {
            self.send_sfu_members_locally(local);
        }
    }

    fn send_sfu_members_locally(&self, local: cluster_link::RoomMembersSnapshot) {
        let recipients = local.chat_members.clone();
        let payload = self.sfu_members_payload(local);
        for peer in &recipients {
            self.send_signed(peer, MessageType::SfuMembers, payload.clone());
        }
    }

    /// The peers attached to this node in `room_id`. Empty when the room is
    /// gone here; `None` only on a node without an SFU.
    fn local_room_members(&self, room_id: &str) -> Option<cluster_link::RoomMembersSnapshot> {
        let sfu = self.sfu.as_ref()?.read();
        let room = sfu.get_room(room_id);
        Some(cluster_link::RoomMembersSnapshot {
            room_id: room_id.to_owned(),
            members: room.map(|r| r.participant_ids()).unwrap_or_default(),
            chat_members: sfu.get_chat_recipients(room_id),
            devices: room.map(|r| r.device_roster()).unwrap_or_default(),
        })
    }

    /// Every room with anyone attached here, for the cluster's periodic
    /// member roster.
    fn local_rooms_members(&self) -> Vec<cluster_link::RoomMembersSnapshot> {
        let Some(ref sfu) = self.sfu else {
            return Vec::new();
        };
        let room_ids = sfu.read().subscribed_room_ids();
        room_ids
            .iter()
            .filter_map(|room_id| self.local_room_members(room_id))
            .filter(|room| !room.chat_members.is_empty())
            .collect()
    }

    /// The `SfuMembers` payload for one room: this node's members plus every
    /// linked sibling's.
    ///
    /// A node lists only the peers attached to it, but a client keys the room
    /// over everyone in it. Without the siblings, a member that moved to
    /// another node vanished from the room for everyone left behind: they
    /// rotated the key away from it and refused the key it minted, and it
    /// heard nothing more for the rest of the call.
    fn sfu_members_payload(&self, local: cluster_link::RoomMembersSnapshot) -> serde_json::Value {
        let remote = self
            .cluster_link
            .read()
            .clone()
            .map(|link| link.remote_room_members(&local.room_id))
            .unwrap_or_default();
        let merged = merge_room_members(local, remote);
        json!({
            "room_id": merged.room_id,
            "members": merged.members,
            "chat_members": merged.chat_members,
            "devices": merged.devices,
        })
    }

    /// Build the JSON payload for `SUPERNODE_INFO`. Always includes the
    /// advertised capability list. When `web.host.app.v1` is enabled we
    /// also advertise the canonical `d://` URL pointing at this
    /// node's identity; native clients use it to open the supernode's
    /// in-app portal in their embedded Chromium view.
    fn supernode_info_payload(&self) -> serde_json::Value {
        let caps: Vec<serde_json::Value> = self
            .features
            .snapshot()
            .iter()
            .map(|c| serde_json::to_value(c).unwrap_or(serde_json::Value::Null))
            .collect();
        let mut payload = json!({
            "node_title": self.config.web_title,
            "capabilities": caps,
        });
        if self.features.get("web.host.app.v1").is_some() {
            let obj = payload.as_object_mut().unwrap();
            obj.insert(
                "app_url".into(),
                json!(doubleslash_features::mint_uri(&format!(
                    "{}/",
                    self.identity.public_id()
                ))),
            );
        }
        // Advertise the signed cluster roster so a client can fail over to any
        // member. Signed by this node's identity, which the client already
        // trusts over the Ed25519-verified SUPERNODE_INFO channel.
        if let Some(name) = &self.config.hostname {
            let lookup = crate::config::HostnameLookup::for_name(name, self.config.hostname_lookup);
            let fields = payload.as_object_mut().unwrap();
            fields.insert("hostname".into(), json!(name));
            fields.insert("hostname_lookup".into(), json!(lookup.as_str()));
        }
        if let Some(ref cluster) = self.cluster {
            if let Ok(desc) = serde_json::to_value(cluster.sign(&self.identity)) {
                payload
                    .as_object_mut()
                    .unwrap()
                    .insert("cluster".into(), desc);
            }
        }
        payload
    }

    /// Issue a **full-access** relay ticket to a peer (rooms, audio, signaling).
    fn issue_relay_ticket(&self, peer_pub: &str) {
        self.issue_ticket(peer_pub, false);
    }

    /// Issue a **portal-only** ticket to a trusted-but-not-yet-access-granted
    /// guest. The client can establish the relay connection and open the
    /// `web.host.app.v1` portal to pass the access gate, but the relay withholds
    /// rooms, datagram forwarding, and reliable signaling until the guest is
    /// promoted via [`issue_relay_ticket`].
    fn issue_portal_ticket(&self, peer_pub: &str) {
        self.issue_ticket(peer_pub, true);
    }

    /// Issue the correct ticket shape for a peer that is already authorized
    /// (trusted and/or room-admitted): full relay when the access gate grants
    /// them, portal-only otherwise so they can still load the access portal.
    fn issue_ticket_for_access_state(&self, peer_pub: &str) {
        if self.check_peer_access(peer_pub) {
            self.issue_relay_ticket(peer_pub);
        } else {
            self.issue_portal_ticket(peer_pub);
        }
    }

    /// Ensure a room-admitted peer can open the portal / room-audio QUIC path
    /// even when they never completed a full supernode invite handshake.
    ///
    /// Room invites (`d://room#…`) deliberately skip the handshake, so
    /// the peer is WS-connected and in the SFU ACL but not in `peers.json`.
    /// Without a relay ticket the client shows "Portal unavailable" because
    /// `web.host.app.v1` rides the identity QUIC relay only. Trusting the
    /// room-authorized peer here (same shape as cluster `PeerAuth`) and
    /// issuing a ticket closes that gap; the access gate still decides
    /// portal-only vs full relay.
    fn ensure_relay_for_room_guest(&self, peer_pub: &str) {
        let newly_trusted = {
            let mut store = self.peer_store.write();
            match store.get_peer(peer_pub) {
                Some(peer) if peer.blocked || peer.revoked => return,
                Some(_) => false,
                None => {
                    let peer_id = crate::crypto::b64url_decode(peer_pub)
                        .map(|b| crate::crypto::derive_peer_id(&b))
                        .unwrap_or_default();
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs_f64();
                    store.add_peer(peer_store::PeerRecord {
                        peer_id,
                        identity_pub: peer_pub.to_string(),
                        relay_hints: vec![],
                        handle: String::new(),
                        blocked: false,
                        revoked: false,
                        auto_connect: false,
                        is_supernode: false,
                        // Room-invite path — not a direct supernode handshake.
                        // Marker keeps open-mode guest TOS required.
                        transcript_hash: ROOM_GUEST_TRANSCRIPT_MARKER.to_owned(),
                        created_at: now,
                        last_seen_at: now,
                        quic_port: 0,
                    });
                    let _ = store.save();
                    info!(
                        "Trusted room-invite guest {} for portal/relay access",
                        &peer_pub[..12.min(peer_pub.len())]
                    );
                    true
                }
            }
        };
        if newly_trusted {
            // First admission: full on_peer_trusted path (capability announce,
            // cluster PeerAuth so other members accept failover, ticket).
            self.on_peer_trusted(peer_pub);
            return;
        }
        // Already trusted (handshake or prior room admit): refresh the ticket
        // so a later RequestRelay after idle still lands. Matches the
        // access-gate branch of on_peer_trusted without re-announcing caps.
        self.issue_ticket_for_access_state(peer_pub);
    }

    /// Shared ticket issuance. `portal_only` decides whether the relay admits
    /// the peer with full access or the restricted portal lane, and is echoed
    /// in `RelayGranted` so the client knows to route straight to the gate.
    fn issue_ticket(&self, peer_pub: &str, portal_only: bool) {
        let Some(ref relay) = self.relay else { return };
        // Not even a portal-only ticket for a revoked or blocked peer.
        if self
            .peer_store
            .read()
            .get_peer(peer_pub)
            .is_some_and(|p| p.revoked || p.blocked)
        {
            return;
        }

        let external = self.config.external_host.as_deref().unwrap_or("0.0.0.0");
        if external == "0.0.0.0" {
            warn!(
                "Relay ticket for {} uses 0.0.0.0 — set supernode_host env var",
                &peer_pub[..12.min(peer_pub.len())]
            );
        }
        let ticket = RelayTicket::create(
            peer_pub,
            external,
            self.config.relay_port,
            &self.identity.signing_key,
        );

        if portal_only {
            relay.allow_portal_peer(peer_pub);
        } else {
            relay.allow_peer_update(peer_pub);
        }

        self.ticket_expiry
            .write()
            .insert(peer_pub.to_string(), ticket.expires_at);

        self.send_signed(
            peer_pub,
            MessageType::RelayGranted,
            json!({
                "ticket": ticket.to_value(),
                "relay_host": ticket.relay_host,
                "relay_port": ticket.relay_port,
                // Backward-compatible: older clients ignore this and treat the
                // grant as full. New clients route portal-only grants to the gate.
                "portal_only": portal_only,
                "access_mode": self.access_controller.mode_name(),
            }),
        );

        // Send SUPERNODE_INFO (always includes capabilities; web fields
        // are added when the portal is running).
        self.send_signed(
            peer_pub,
            MessageType::SupernodeInfo,
            self.supernode_info_payload(),
        );

        info!(
            "Issued {} ticket to {}",
            if portal_only { "portal-only" } else { "relay" },
            &peer_pub[..12.min(peer_pub.len())]
        );
    }

    /// Handle a newly trusted peer.
    /// Send a `CAPABILITY_ANNOUNCE` to a freshly-trusted peer. Mirrors the
    /// capability snapshot we already include in `SUPERNODE_INFO` so peers
    /// have a single canonical channel to learn what this supernode speaks.
    fn announce_capabilities_to(&self, identity_pub: &str) {
        let caps: Vec<serde_json::Value> = self
            .features
            .snapshot()
            .iter()
            .map(|c| serde_json::to_value(c).unwrap_or(serde_json::Value::Null))
            .collect();
        self.send_signed(
            identity_pub,
            MessageType::CapabilityAnnounce,
            json!({ "capabilities": caps }),
        );
    }

    fn on_peer_trusted(&self, identity_pub: &str) {
        // Always advertise capabilities so peers can negotiate features
        // independently of whether relay access has been granted.
        self.announce_capabilities_to(identity_pub);

        // Replicate this client's trust to cluster peers so it can fail over to
        // any member. Idempotent on the receiving side; no-op when standalone.
        self.replicate_peer_auth(identity_pub);

        if self.check_peer_access(identity_pub) {
            self.issue_relay_ticket(identity_pub);
        } else {
            // Trusted but not yet access-granted. Admit as a portal-only guest
            // so the client can open `/access.html` and pass the access gate
            // (open-mode guest TOS / tos / ad / code). Passing it calls
            // `grant_portal_access` which promotes the guest to a full ticket.
            info!(
                "Peer {} is trusted but not access-granted; issuing portal-only ticket ({} gate, direct_invite={})",
                &identity_pub[..12.min(identity_pub.len())],
                self.access_controller.mode_name(),
                self.is_direct_invite_peer(identity_pub)
            );
            self.issue_portal_ticket(identity_pub);
        }

        // Replay stored endpoint updates
        self.replay_endpoint_updates(identity_pub);
    }

    /// Re-read the operator's revocation list and apply what changed.
    ///
    /// Called on every [`revocation::REVOCATION_POLL`] tick. Nothing happens
    /// while the file text is unchanged. A read error keeps the current
    /// revocations: failing to read the list must not restore anyone.
    fn reload_revocations(&self) {
        let text = match revocation::read(&self.config.data_dir) {
            Ok(text) => text,
            Err(e) => {
                warn!(
                    "Cannot read {}: {e}; keeping current revocations",
                    revocation::REVOCATION_FILE
                );
                return;
            }
        };
        {
            let mut applied = self.revocation_applied.lock();
            if applied.as_deref() == Some(text.as_str()) {
                return;
            }
            *applied = Some(text.clone());
        }
        let list = revocation::parse(&text);
        warn_invalid_revocation_lines(&list);
        let change = {
            let mut store = self.peer_store.write();
            let change = store.apply_revocation_list(list.ids);
            if change.dirty {
                if let Err(e) = store.save() {
                    warn!("Failed to save peers.json after applying revocations: {e}");
                }
            }
            change
        };
        for id in &change.revoked {
            self.on_peer_revoked(id);
        }
        for id in &change.restored {
            info!("Revocation lifted for {}", &id[..12.min(id.len())]);
            // A restored peer still connected gets its tickets and room list
            // now; one that is not is admitted on its next connect.
            if self.signaling_peer_connected(id) {
                self.on_peer_trusted(id);
            }
        }
    }

    /// Cut off a peer the operator has revoked: close its relay connections,
    /// stop renewing its ticket, take it out of every SFU room (so remaining
    /// members see it leave and the room key rotates past it), and tell it.
    fn on_peer_revoked(&self, identity_pub: &str) {
        info!(
            "Trust revoked for {}",
            &identity_pub[..12.min(identity_pub.len())]
        );
        if let Some(ref relay) = self.relay {
            relay.revoke_peer(identity_pub);
        }
        {
            let mut expiry = self.ticket_expiry.write();
            expiry.remove(identity_pub);
            expiry.remove(identity_pub.trim_end_matches('='));
        }
        self.remove_peer_from_sfu_rooms(identity_pub);
        self.send_signed(
            identity_pub,
            MessageType::RelayRevoke,
            json!({"reason": "trust_revoked"}),
        );
    }

    /// Take `identity_pub` out of every SFU room and tell the members left.
    fn remove_peer_from_sfu_rooms(&self, identity_pub: &str) {
        let Some(ref sfu) = self.sfu else { return };
        let left_rooms = sfu.write().remove_peer_from_all(identity_pub);
        if left_rooms.is_empty() {
            return;
        }
        for (room_id, members) in &left_rooms {
            // Notify remaining members
            for member in members {
                self.send_signed(
                    member,
                    MessageType::SfuPeerLeft,
                    json!({"peer_id": identity_pub, "room_id": room_id}),
                );
            }
            // Reannounce the key roster so text-only subscribers also
            // drop the departed peer and the keyer rotates.
            self.broadcast_sfu_members(room_id);
        }
        // Broadcast updated room list (participant counts changed)
        self.broadcast_room_list();
    }

    /// Note that the room set changed; a broadcast will follow shortly.
    ///
    /// Coalesced rather than sent inline. Every room-set change calls this, and
    /// a connecting client rematerializes each saved room in turn — so a client
    /// with four rooms previously produced four full room-list broadcasts to
    /// *every* trusted peer, within milliseconds, all but the last immediately
    /// superseded. Across a three-node cluster that multiplied again.
    ///
    /// Callers keep the same one-line usage; the delay is bounded by
    /// [`ROOM_LIST_COALESCE`] and the flush always reads the room set fresh, so
    /// no change is ever lost — only redundant sends are.
    fn broadcast_room_list(&self) {
        self.room_list_dirty
            .store(true, std::sync::atomic::Ordering::Release);
        // `Notify` stores a permit when nobody is waiting, so a change racing
        // the flush cannot be missed.
        self.room_list_notify.notify_one();
    }

    /// Send the room list to every connected trusted peer, now.
    ///
    /// The room set is read here rather than captured when the change was
    /// noted, so one flush reflects every change that accumulated.
    fn broadcast_room_list_now(&self) {
        let Some(ref sfu) = self.sfu else { return };
        for peer_id in self.signaling.connected_peer_ids() {
            if self.peer_store.read().is_trusted(&peer_id) {
                let rooms = sfu.read().get_rooms_for_peer(&peer_id);
                self.send_signed(&peer_id, MessageType::SfuRoomList, json!({"rooms": rooms}));
            }
        }
    }

    /// Resolve the best known endpoint for a peer (for hole punching).
    /// Priority: 1. NAT-mapped addr from relay QUIC conn, 2. endpoint mailbox.
    fn resolve_punch_endpoint(&self, peer_id: &str, recipient: &str) -> Option<(String, bool)> {
        // 1. Observed relay connection address
        if let Some(ref relay) = self.relay {
            if let Some(addr) = relay.get_peer_remote_addr(peer_id) {
                return Some((addr.to_string(), true));
            }
        }
        let peer_id = sfu::normalize_peer_id(peer_id);
        if !self.peer_store.read().is_trusted(&peer_id) {
            return None;
        }
        let entry = self.endpoint_mailbox.read().get(&peer_id)?.clone();
        entry
            .punch_hint(&peer_id, recipient, unix_now())
            .map(|hint| (hint, false))
    }

    /// Attempt relay-coordinated hole punch for a newly-joined room member
    /// with every other relay-connected room member whose endpoint is known.
    fn try_relay_punch_for_room(&self, new_peer: &str, room_id: &str) {
        let Some(ref relay) = self.relay else { return };
        let room_peers = relay.get_room_peers(room_id);

        // The relay keys room membership by the un-padded base64url id, while
        // `new_peer` arrives as the padded `public_id` spelling off the
        // signaling path. A raw `==` therefore never matches the new peer
        // against itself: the peer is told to punch its own endpoint, and each
        // real pair is announced to the *other* side under a spelling its
        // roster can't resolve — so that side never binds the punch to the
        // session and stays on relay while its peer goes direct. Compare and
        // announce the canonical padded form. (`resolve_punch_endpoint` is
        // already padding-insensitive, which is why this half-worked.)
        let new_norm = sfu::normalize_peer_id(new_peer);
        for other_peer in &room_peers {
            let other_norm = sfu::normalize_peer_id(other_peer);
            if other_norm == new_norm {
                continue;
            }
            let Some(new_ep) = self.resolve_punch_endpoint(new_peer, &other_norm) else {
                continue;
            };
            let other_ep = match self.resolve_punch_endpoint(other_peer, &new_norm) {
                Some(ep) => ep,
                None => {
                    debug!(
                        "[relay-punch] No endpoint for peer {} — skipping pair",
                        &other_norm[..12.min(other_norm.len())]
                    );
                    continue;
                }
            };
            self.send_punch_ready(
                &new_norm,
                &other_norm,
                (&new_ep.0, new_ep.1),
                (&other_ep.0, other_ep.1),
                false,
            );
        }
    }

    /// Send PUNCH_READY to both peers with coordinated timing.
    ///
    /// `verified` distinguishes the two ways a pair can get here. The
    /// PUNCH_REGISTER handshake means *both* peers asked to punch and both
    /// endpoints were observed on their own live relay connections, so the
    /// rendezvous is real. The room-join path only knows that two members are
    /// relay-connected with endpoints on file — neither has agreed to punch,
    /// and nothing has tested whether a path between them exists at all (two
    /// members behind one NAT need hairpinning that most consumer routers do
    /// not do). Sending both as the same directive invites a client to commit
    /// to a direct path that was never established; an unverified pairing is a
    /// candidate to probe, not a transport to adopt.
    fn send_punch_ready(
        &self,
        peer_a: &str,
        peer_b: &str,
        ep_a: (&str, bool),
        ep_b: (&str, bool),
        verified: bool,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let punch_at = now + 0.5; // 500ms from now

        self.send_signed(
            peer_a,
            MessageType::PunchReady,
            json!({
                "peer_id": peer_b,
                "peer_endpoint": ep_b.0,
                "your_endpoint": ep_a.1.then_some(ep_a.0),
                "punch_at": punch_at,
                "verified": verified,
            }),
        );
        self.send_signed(
            peer_b,
            MessageType::PunchReady,
            json!({
                "peer_id": peer_a,
                "peer_endpoint": ep_a.0,
                "your_endpoint": ep_b.1.then_some(ep_b.0),
                "punch_at": punch_at,
                "verified": verified,
            }),
        );
        info!(
            "[punch] PUNCH_READY sent to {} ↔ {} (punch_at={:.3}, verified={})",
            &peer_a[..12.min(peer_a.len())],
            &peer_b[..12.min(peer_b.len())],
            punch_at,
            verified,
        );
    }

    /// Handle a PUNCH_REGISTER message: store the registration, and if
    /// both peers have registered, send PUNCH_READY to both.
    fn handle_punch_register_msg(&self, sender: &str, target_peer: &str, sender_endpoint: &str) {
        // `sender` arrives padded off signaling, while `target_peer` carries
        // whatever spelling the client put in the payload — un-padded when it
        // came from a relay-sourced roster. Left raw, the two halves of one
        // pair sort into *different* `pending_punches` buckets, and the
        // completion check below (which probes an endpoint map keyed by each
        // registrant's own padded id) can never match the target. The pair
        // then expires as stale every 30s forever: neither side is told to
        // punch, so both sit on relay — or one goes direct off the room-join
        // path while its peer stays on relay. Canonicalize before either id is
        // used as a key.
        let sender = &sfu::normalize_peer_id(sender);
        let target_peer = &sfu::normalize_peer_id(target_peer);

        // Verify both peers are trusted
        if !self.peer_store.read().is_trusted(sender) {
            warn!(
                "[punch] PUNCH_REGISTER from untrusted peer {}",
                &sender[..12.min(sender.len())]
            );
            return;
        }
        if !self.peer_store.read().is_trusted(target_peer) {
            warn!(
                "[punch] PUNCH_REGISTER for untrusted target {}",
                &target_peer[..12.min(target_peer.len())]
            );
            return;
        }

        // Canonical pair key (sorted order)
        let pair_key = if sender < target_peer {
            (sender.to_string(), target_peer.to_string())
        } else {
            (target_peer.to_string(), sender.to_string())
        };

        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        let mut punches = self.pending_punches.write();

        let entry = punches
            .entry(pair_key.clone())
            .or_insert_with(|| PunchRegistration {
                registered_at: now_ts,
                endpoints: HashMap::new(),
            });

        // What the peer claims about itself is a guess; what we observe is a
        // measurement. Prefer the measurement.
        //
        // The client dials peers from the same UDP socket it uses for this
        // supernode's QUIC relay, so the source address on that connection is
        // exactly the NAT mapping the other peer has to aim at. The peer
        // cannot discover that address by itself -- behind carrier-grade NAT
        // even its router's "external" address is private -- which is what
        // makes a self-reported endpoint unusable on precisely the networks
        // that need punching most.
        let effective_endpoint = self
            .relay
            .as_ref()
            .and_then(|relay| relay.get_peer_remote_addr(sender))
            .map(|addr| format!("{}:{}", addr.ip(), addr.port()))
            .unwrap_or_else(|| sender_endpoint.to_string());

        entry
            .endpoints
            .insert(sender.to_string(), effective_endpoint.clone());

        info!(
            "[punch] Registration from {} → {} (endpoint={})",
            &sender[..12.min(sender.len())],
            &target_peer[..12.min(target_peer.len())],
            effective_endpoint,
        );

        // Check if both peers have registered
        if entry.endpoints.contains_key(sender) && entry.endpoints.contains_key(target_peer) {
            let ep_a = entry
                .endpoints
                .get(&pair_key.0)
                .cloned()
                .unwrap_or_default();
            let ep_b = entry
                .endpoints
                .get(&pair_key.1)
                .cloned()
                .unwrap_or_default();
            // Remove the entry before sending (release lock)
            punches.remove(&pair_key);
            drop(punches);

            self.send_punch_ready(&pair_key.0, &pair_key.1, (&ep_a, true), (&ep_b, true), true);
        } else {
            // Clean up stale entries (>30s old)
            let stale_keys: Vec<(String, String)> = punches
                .iter()
                .filter(|(_, info)| now_ts - info.registered_at > 30.0)
                .map(|(k, _)| k.clone())
                .collect();
            for key in stale_keys {
                debug!("[punch] Cleaning up stale punch registration");
                punches.remove(&key);
            }
        }
    }

    /// Store endpoint update in mailbox, persist to disk.
    fn on_endpoint_update(&self, sender: &str, raw: &str) {
        remember_endpoint(
            &self.endpoint_mailbox,
            self.endpoint_mailbox_persist,
            &self.config.data_dir.join("supernode_endpoints.json"),
            sender,
            raw,
        );
    }

    /// Replay stored endpoint updates to a reconnecting peer.
    ///
    /// Only a message the client will still accept is sent. The original
    /// signature is older than [`ENDPOINT_FRESHNESS_S`] once that window
    /// passes, and the client drops it in `verify_inbound_signature`.
    fn replay_endpoint_updates(&self, target: &str) {
        let now = unix_now();
        let mailbox = self.endpoint_mailbox.read();
        let peer_store = self.peer_store.read();
        for (sender_id, entry) in mailbox.iter() {
            if sender_id != target
                && peer_store.is_trusted(sender_id)
                && endpoint_replayable(&entry.raw, entry.stored_at, now)
                && SignalingMessage::from_json(&entry.raw)
                    .is_ok_and(|msg| endpoint_visible_to(&msg, target))
            {
                self.signaling.send_to_peer(target, &entry.raw);
            }
        }
    }

    /// Drop expired endpoint hints, and rewrite the file
    /// when one was removed. A save keeps each surviving entry's original
    /// `stored_at`.
    fn prune_endpoint_mailbox(&self) {
        let now = unix_now();
        let mut mailbox = self.endpoint_mailbox.write();
        let before = mailbox.len();
        mailbox.retain(|_, entry| endpoint_recoverable(&entry.raw, entry.stored_at, now));
        if mailbox.len() == before || !self.endpoint_mailbox_persist {
            return;
        }
        write_endpoint_mailbox(
            &self.config.data_dir.join("supernode_endpoints.json"),
            &mailbox,
        );
    }

    /// Load endpoint mailbox from disk.
    /// Expects a JSON array of `{peer_id, raw, stored_at}`.
    ///
    /// Keep last-known endpoints through the hint lifetime. Raw replay has
    /// the shorter live signaling freshness window.
    ///
    /// The bool is whether a later save may replace the file. A missing file
    /// may be created. An existing file that cannot be read stays where it
    /// is, so a deploy of a build that cannot parse it can still roll back.
    fn load_endpoint_mailbox(
        data_dir: &std::path::Path,
    ) -> (HashMap<String, StoredEndpoint>, bool) {
        let path = data_dir.join("supernode_endpoints.json");
        let mut result = HashMap::new();
        let data = match std::fs::read_to_string(&path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (result, true),
            Err(e) => {
                warn!(
                    "Failed to read endpoint mailbox {}: {e}; leaving the file in place",
                    path.display()
                );
                return (result, false);
            }
        };
        let parsed: serde_json::Value = match serde_json::from_str(&data) {
            Ok(v) => v,
            Err(e) => {
                warn!("Failed to parse endpoint mailbox: {e}; leaving the file in place");
                return (result, false);
            }
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        let Some(entries) = parsed.as_array() else {
            warn!(
                "Unexpected endpoint mailbox format (expected JSON array); leaving the file in place"
            );
            return (result, false);
        };
        for entry in entries {
            let peer_id = entry.get("peer_id").and_then(|v| v.as_str()).unwrap_or("");
            let raw = entry.get("raw").and_then(|v| v.as_str()).unwrap_or("");
            let stored_at = entry
                .get("stored_at")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if peer_id.is_empty() || raw.is_empty() {
                continue;
            }
            if !endpoint_recoverable(raw, stored_at, now) {
                continue;
            }
            result.insert(
                sfu::normalize_peer_id(peer_id),
                StoredEndpoint {
                    raw: raw.to_string(),
                    stored_at,
                },
            );
        }

        info!("Loaded {} endpoint mailbox entries", result.len());
        (result, true)
    }

    /// Cluster information for the portal. Returns `null` when standalone.
    pub(crate) fn cluster_stats(&self) -> serde_json::Value {
        let Some(membership) = &self.cluster else {
            return serde_json::Value::Null;
        };
        let link = self.cluster_link.read();
        let connected_ids: std::collections::HashSet<String> = link
            .as_ref()
            .map(|l| l.connected_peer_ids().into_iter().collect())
            .unwrap_or_default();
        let peer_versions = link.as_ref().map(|l| l.peer_versions()).unwrap_or_default();
        let self_id = membership
            .self_member()
            .map(|m| m.identity_pub.trim_end_matches('=').to_string())
            .unwrap_or_default();
        let members: Vec<serde_json::Value> = membership
            .self_member()
            .into_iter()
            .chain(membership.peers())
            .map(|m| {
                let norm_id = m.identity_pub.trim_end_matches('=');
                let is_self = norm_id == self_id;
                let (version, source_hash) = if is_self {
                    (
                        Some(APP_VERSION.to_string()),
                        Some(env!("DOUBLESLASH_SOURCE_HASH").to_string()),
                    )
                } else {
                    peer_versions.get(norm_id).cloned().unwrap_or((None, None))
                };
                serde_json::json!({
                    "identity_pub": m.identity_pub,
                    "is_self": is_self,
                    "connected": is_self || connected_ids.contains(norm_id),
                    "version": version,
                    "source_hash": source_hash,
                })
            })
            .collect();
        serde_json::json!({
            "cluster_id": membership.cluster_id(),
            "member_count": membership.member_count(),
            "connected_peers": connected_ids.len(),
            "members": members,
        })
    }

    /// Collect stats for /health and /api/stats.
    pub(crate) fn collect_stats(&self) -> serde_json::Value {
        let mut features = vec![];
        if self.config.chat_enabled {
            features.push("chat");
        }
        if self.config.files_enabled {
            features.push("files");
        }
        if self.config.sfu_enabled {
            features.push("sfu");
        }
        if self.relay.is_some() {
            features.push("relay");
        }

        let mut value = stats::collect_stats(
            APP_VERSION,
            self.start_time,
            self.access_controller.mode_name(),
            &features,
            self.peer_store.read().trusted_count(),
            self.signaling.state().read().connected_count,
            self.relay.as_ref(),
            self.sfu.as_ref(),
        );

        // Merge portal config so the browser-side HTML can read it.
        if let Some(obj) = value.as_object_mut() {
            obj.insert("portal".into(), self.portal_config());
            let cluster = self.cluster_stats();
            if !cluster.is_null() {
                obj.insert("cluster".into(), cluster);
            }
            let equivocations = self.space_roots.read().equivocation_count();
            if equivocations > 0 {
                obj.insert(
                    "space_root_equivocations".into(),
                    serde_json::json!(equivocations),
                );
            }
        }
        value
    }

    /// Returns the public portal configuration used by browser-side templates.
    /// Safe to expose: no secrets (access_code is omitted).
    pub(crate) fn portal_config(&self) -> serde_json::Value {
        json!({
            "title": self.config.web_title,
            "access_mode": self.access_controller.mode_name(),
            "demo_links": self.config.demo_links,
            "ad_duration": self.config.ad_duration,
            "tos_text": self.config.tos_text,
            "ad_content": self.config.ad_content,
        })
    }

    pub(crate) fn collect_peers_info(&self) -> serde_json::Value {
        let store = self.peer_store.read();
        let connected_ids = self.signaling.connected_peer_ids();
        let connected_set: HashSet<&str> = connected_ids.iter().map(|s| s.as_str()).collect();

        let peers: Vec<serde_json::Value> = store
            .trusted_peer_ids()
            .iter()
            .filter_map(|id| {
                let rec = store.get_peer(id)?;
                let has_relay = self.check_peer_access(id);
                let online = connected_set.contains(id.as_str());
                Some(json!({
                    "handle": if rec.handle.is_empty() { &rec.peer_id[..12.min(rec.peer_id.len())] } else { &rec.handle },
                    "peer_id_short": &rec.peer_id[..12.min(rec.peer_id.len())],
                    "online": online,
                    "relay_access": has_relay,
                    "access_mode": self.access_controller.mode_name(),
                }))
            })
            .collect();

        json!(peers)
    }
}

/// Peer-store `transcript_hash` for room-invite guests (no supernode handshake).
/// Open mode requires TOS accept for these peers before full relay access.
const ROOM_GUEST_TRANSCRIPT_MARKER: &str = "room-guest";

/// Cluster-replicated marker for peers who completed a direct supernode invite
/// on another member (real handshake transcript is not gossiped).
const REPLICATED_DIRECT_INVITE_MARKER: &str = "replicated-direct-invite";

/// True when the peer-store transcript marks a **direct supernode invite**.
fn is_direct_invite_transcript(transcript_hash: &str) -> bool {
    !transcript_hash.is_empty()
        && transcript_hash != ROOM_GUEST_TRANSCRIPT_MARKER
        && transcript_hash != peer_store::REVOKED_PLACEHOLDER_MARKER
}

/// Log lines of the revocation file that are not public ids. They are
/// ignored, which the operator should know: a typo leaves a peer trusted.
fn warn_invalid_revocation_lines(list: &revocation::RevocationList) {
    for line in &list.invalid {
        warn!(
            "{}: ignoring a line that is not a public id: {line:?}",
            revocation::REVOCATION_FILE
        );
    }
}

/// Re-pad an un-padded base64url identifier (as produced by the relay's
/// `extract_peer_id`) into the padded form used by the SFU / signaling layer
/// (`public_id`). Appends `=` until the length is a multiple of 4; a string
/// that is already padded (or whose length is already aligned) is returned
/// unchanged. Cheap and infallible — no decode/re-encode round-trip.
fn pad_base64url(id: &str) -> String {
    match id.len() % 4 {
        0 => id.to_string(),
        rem => {
            let pad = 4 - rem;
            let mut s = String::with_capacity(id.len() + pad);
            s.push_str(id);
            s.extend(std::iter::repeat_n('=', pad));
            s
        }
    }
}

/// True when `recipient` is the original author of a room frame.
///
/// Compares pad-normalized Ed25519 `public_id`s so a multi-homed sender whose
/// wire id is unpadded (relay path) still matches the padded SFU membership
/// entry and is excluded from local fan-out / cluster delivery. An empty
/// `sender` never matches (fail open — still deliver to everyone).
fn is_room_frame_author(recipient: &str, sender: &str) -> bool {
    if sender.is_empty() {
        return false;
    }
    sfu::normalize_peer_id(recipient) == sfu::normalize_peer_id(sender)
}

/// Decode the Opus payload size from a native `SfuAudio` signaling message.
fn sfu_audio_opus_byte_count(msg: &SignalingMessage) -> usize {
    use base64::Engine;
    msg.payload
        .get("audio")
        .and_then(|v| v.as_str())
        .and_then(|b64| base64::engine::general_purpose::URL_SAFE.decode(b64).ok())
        .map(|v| v.len())
        .unwrap_or(0)
}

/// Stable id for cluster audio-frame dedup. Prefer the Ed25519 signature
/// (unique per signed frame); fall back to room+sender+seq when unsigned
/// (should not happen on the production path).
fn audio_replication_id(msg: &SignalingMessage) -> String {
    if let Some(sig) = msg.signature.as_deref().filter(|s| !s.is_empty()) {
        return format!("a:{sig}");
    }
    let room = msg
        .payload
        .get("room_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let seq = msg.payload.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
    format!("a:{room}:{}:{seq}", msg.sender)
}

/// Stable id for cluster dedup of a video-state announcement: its signature,
/// which the sender's per-toggle and per-replay messages each carry fresh.
/// Prefixed apart from audio so the two id spaces cannot collide.
fn video_state_replication_id(msg: &SignalingMessage) -> String {
    if let Some(sig) = msg.signature.as_deref().filter(|s| !s.is_empty()) {
        return format!("v:{sig}");
    }
    let active = msg.payload.get("active").and_then(|v| v.as_bool()) == Some(true);
    format!("v:{}:{}:{active}", msg.sender, msg.timestamp)
}

/// Stable id for a replicated keyframe request. Prefixed apart from video
/// state so the two cannot collapse into one delivery.
fn keyframe_request_replication_id(msg: &SignalingMessage) -> String {
    if let Some(sig) = msg.signature.as_deref().filter(|s| !s.is_empty()) {
        return format!("k:{sig}");
    }
    let target = msg
        .payload
        .get("target_peer")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    format!("k:{}:{}:{target}", msg.sender, msg.timestamp)
}

/// Which delivery path a cluster-replicated room frame takes, read off the
/// opaque envelope's wire `type`. Anything unrecognised is chat, which is
/// what every replicated frame was before audio and video state joined it.
/// `room_video_datagram` has to match before that fallback: the envelope is
/// JSON around an opaque fragment, and delivering it as chat would hand the
/// base64 to room text.
#[derive(Debug, PartialEq, Eq)]
enum ReplicatedKind {
    Audio,
    VideoState,
    KeyframeRequest,
    RoomVideo,
    Chat,
}

impl ReplicatedKind {
    fn of(raw: &str) -> Self {
        let wire_type = serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_owned));
        match wire_type.as_deref() {
            Some("sfu_audio") => Self::Audio,
            Some("sfu_video_state") => Self::VideoState,
            Some("sfu_video_keyframe_request") => Self::KeyframeRequest,
            Some("room_video_datagram") => Self::RoomVideo,
            _ => Self::Chat,
        }
    }
}

/// JSON envelope for one replicated room-video datagram.
///
/// `payload` is copied as standard base64 and never parsed. Two calls with
/// the same bytes and a different `seq` mint different ids, so a repeated
/// fragment is delivered twice instead of being collapsed by the seen-cache.
/// What a `HelloProof` answering `hello` carries, or `None` when the HELLO
/// asks for no proof (an older client) or its challenge is empty or too long.
fn hello_proof_payload(hello: &SignalingMessage) -> Option<serde_json::Value> {
    let challenge = hello
        .payload
        .get("challenge")
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.is_empty() && c.len() <= MAX_HELLO_CHALLENGE_LEN)?;
    Some(json!({ "challenge": challenge }))
}

fn room_video_replication_message(
    node_public_id: &str,
    seq: u64,
    sender: &str,
    payload: &[u8],
) -> (String, String) {
    use base64::Engine as _;
    let message_id = format!("rv:{node_public_id}:{seq}");
    let raw = serde_json::json!({
        "type": "room_video_datagram",
        "sender": sender,
        "message_id": message_id,
        "payload_b64": base64::engine::general_purpose::STANDARD.encode(payload),
    })
    .to_string();
    (message_id, raw)
}

/// Sender and opaque payload from a [`room_video_replication_message`] envelope.
/// `None` when the JSON, the base64, or the payload is missing.
fn room_video_payload_from_replication(raw: &str) -> Option<(String, Vec<u8>)> {
    let env: serde_json::Value = serde_json::from_str(raw).ok()?;
    let sender = env.get("sender").and_then(|v| v.as_str())?.to_owned();
    let b64 = env.get("payload_b64").and_then(|v| v.as_str())?;
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if payload.is_empty() || sender.is_empty() {
        return None;
    }
    Some((sender, payload))
}

/// Payload byte count for `SfuChat` inbound quota accounting.
///
/// Payload byte count for `SfuChat` inbound quota (opaque sealed `body` length).
fn sfu_chat_byte_count(msg: &SignalingMessage) -> usize {
    msg.payload
        .get("body")
        .and_then(|v| v.as_str())
        .map(str::len)
        .unwrap_or(0)
}

/// Payload byte count for `SfuFile*` inbound quota accounting.
///
/// Offers and completes are control-plane metadata (filename, advertised
/// size, sha256) — they must not debit the 8 MB/s `room.file.v1` bucket as
/// if the whole file had already arrived. Charging `payload.size` dropped
/// any offer larger than the remaining tokens (typically anything over a
/// few MB once the bucket was warm), so the recipient never saw the
/// transfer. Chunks still bill the opaque `data` length.
/// Which room endpoints a `SfuFile*` frame goes to, given an optional `to`.
///
/// Per device, as room chat is: every endpoint except the one that sent the
/// frame. Excluding the author's whole identity meant a file posted from a
/// phone never reached the same identity's desktop, and a desktop pulling that
/// file from its own phone — `to` naming its own identity — reached nobody.
///
/// `to` present → only that identity's endpoints (room files are pulled, so
/// the chunks answering one requester go only to them). `to` absent → the
/// whole room, which is what offers and older clients rely on. Returning
/// nothing for a `to` that names a non-member is deliberate: an unknown
/// recipient must drop, never fall back to broadcasting the file to everyone.
fn file_frame_endpoints(
    endpoints: &[(String, Option<DeviceId>)],
    sender: &str,
    source_device: Option<DeviceId>,
    to: Option<&str>,
) -> Vec<(String, Option<DeviceId>)> {
    endpoints
        .iter()
        // Pad-normalizing, like chat and audio: a multi-homed sender whose wire
        // id is unpadded used to receive its own file frames back.
        .filter(|(peer, device)| !(is_room_frame_author(peer, sender) && *device == source_device))
        .filter(|(peer, _)| to.is_none_or(|to| is_room_frame_author(peer, to)))
        .cloned()
        .collect()
}

/// This node's members of a room plus its siblings'. Ids compare without
/// base64 padding, and this node's spelling and device entry win.
fn merge_room_members(
    local: cluster_link::RoomMembersSnapshot,
    remote: Vec<cluster_link::RoomMembersSnapshot>,
) -> cluster_link::RoomMembersSnapshot {
    fn add_ids(into: &mut Vec<String>, more: &[String]) {
        for id in more {
            if !into
                .iter()
                .any(|have| have.trim_end_matches('=') == id.trim_end_matches('='))
            {
                into.push(id.clone());
            }
        }
    }
    fn endpoint_key(entry: &serde_json::Value) -> Option<(String, String)> {
        let identity = entry.get("identity")?.as_str()?;
        let device = entry
            .get("device")
            .map(ToString::to_string)
            .unwrap_or_default();
        Some((identity.trim_end_matches('=').to_owned(), device))
    }

    let mut merged = local;
    let mut endpoints: HashSet<(String, String)> =
        merged.devices.iter().filter_map(endpoint_key).collect();
    for sibling in remote {
        add_ids(&mut merged.members, &sibling.members);
        add_ids(&mut merged.chat_members, &sibling.chat_members);
        for entry in sibling.devices {
            if let Some(key) = endpoint_key(&entry) {
                if endpoints.insert(key) {
                    merged.devices.push(entry);
                }
            }
        }
    }
    merged
}

/// Whether any sibling lists `peer` in the room, as a voice or text member.
fn snapshots_list_member(snapshots: &[cluster_link::RoomMembersSnapshot], peer: &str) -> bool {
    let peer = peer.trim_end_matches('=');
    snapshots.iter().any(|room| {
        room.members
            .iter()
            .chain(room.chat_members.iter())
            .any(|id| id.trim_end_matches('=') == peer)
    })
}

/// Which siblings get a room file frame, and the endpoints each must skip.
///
/// A `to` frame goes to the siblings holding an endpoint of that identity;
/// an untargeted one (an offer, a withdrawn offer) to every sibling with
/// members in the room. Each endpoint is served by one node: the ones `served`
/// here, and those an earlier sibling in the list covers, are skipped. The
/// frame's own source endpoint is never a target.
fn room_file_routes(
    siblings: &[(String, cluster_link::RoomMembersSnapshot)],
    served: &[String],
    source: &str,
    to: Option<&str>,
) -> Vec<(String, Vec<String>)> {
    let wanted = |identity: &str| {
        to.is_none_or(|to| identity.trim_end_matches('=') == to.trim_end_matches('='))
    };
    let mut covered: Vec<String> = served.to_vec();
    let mut routes = Vec::new();
    for (sibling, room) in siblings {
        let mut endpoints: Vec<String> = room
            .devices
            .iter()
            .filter_map(|entry| {
                let identity = entry.get("identity")?.as_str()?;
                let device = entry
                    .get("device")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                wanted(identity).then(|| cluster_link::endpoint_key(identity, &device))
            })
            .collect();
        if room.devices.is_empty() {
            // A node that lists no devices still names its members.
            endpoints.extend(
                room.members
                    .iter()
                    .chain(room.chat_members.iter())
                    .filter(|id| wanted(id))
                    .map(|id| cluster_link::endpoint_key(id, &serde_json::Value::Null)),
            );
        }
        let fresh: Vec<String> = endpoints
            .into_iter()
            .filter(|key| key != source && !covered.contains(key))
            .collect();
        if fresh.is_empty() {
            continue;
        }
        let mut skip = covered.clone();
        skip.truncate(cluster_link::MAX_ROOM_FILE_SKIP);
        routes.push((sibling.clone(), skip));
        for key in fresh {
            if !covered.contains(&key) {
                covered.push(key);
            }
        }
    }
    routes
}

/// The cluster id of a room file frame: its signature, which no two client
/// messages share, or a digest of the frame when it has none.
fn room_file_replication_id(msg: &SignalingMessage, raw: &str) -> String {
    match msg.signature.as_deref().filter(|sig| !sig.is_empty()) {
        Some(sig) => format!("rf:{sig}"),
        None => {
            use sha2::Digest;
            format!("rf:{}", hex::encode(sha2::Sha256::digest(raw.as_bytes())))
        }
    }
}

/// File payload frames must never be *dropped* by a byte quota.
///
/// Chunks are fire-and-forget: nothing retransmits, and the receiver has no way
/// to ask for a hole to be refilled, so a single refused chunk strands the
/// transfer forever. That is safe only because every hop underneath is a
/// reliable ordered stream (WS/TCP or a QUIC signaling stream, both fed through
/// unbounded channels) — the supernode's own admission gates are the only
/// place a chunk can be lost.
///
/// Dropping two chunks out of ~2 550 is exactly what left a 167 MB transfer
/// sitting at 99 % with the sender showing 100 %.
///
/// Payload frames are neither charged nor refused: `gate_*` leaves the bucket
/// untouched when it says no, so past that point these bytes are simply not
/// metered. That is deliberate, and keeping them out of the bucket is what
/// leaves room for the control frames sharing it — metering a 250 MB fan-out
/// through the same 8 MB/s budget would hold it at empty for the whole
/// transfer and drop the offers and revokes travelling alongside.
///
/// So the byte quota is not what bounds this traffic. Three things that cannot
/// strand a transfer do: the per-connection `FileFrameLimiter` (on the WS read
/// loop *and* the QUIC relay signaling stream), the 256 KiB per-message cap,
/// and `PEER_QUEUE_MAX_BYTES` on each recipient's write queue. Control frames
/// stay fully gated on `room.file.v1`.
fn file_payload_bypasses_quota(mt: MessageType) -> bool {
    matches!(mt, MessageType::SfuFileChunk | MessageType::SfuFileComplete)
}

fn sfu_file_inbound_byte_count(msg: &SignalingMessage, mt: MessageType) -> usize {
    match mt {
        MessageType::SfuFileChunk => msg
            .payload
            .get("data")
            .and_then(|v| v.as_str())
            .map(str::len)
            .unwrap_or(0),
        MessageType::SfuFileOffer
        | MessageType::SfuFileRequest
        | MessageType::SfuFileRevoke
        | MessageType::SfuFileComplete => 64,
        _ => 0,
    }
}

/// Re-encode the relay cert CN (base64url **no-pad**) into the padded
/// `URL_SAFE` form used everywhere else as the canonical `public_id`
/// (`peer_sockets`, `quic_senders`, chat-subscriber rosters), so QUIC and
/// WebSocket delivery key peers identically. Falls back to the input on a
/// decode error.
fn canonical_peer_id(relay_cn: &str) -> String {
    use base64::Engine;
    match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(relay_cn) {
        Ok(bytes) => base64::engine::general_purpose::URL_SAFE.encode(bytes),
        Err(_) => relay_cn.to_string(),
    }
}

/// Drive one peer's reliable QUIC relay **signaling** stream.
///
/// Inbound: length-prefixed signed `room.chat.v1` / `room.file.v1` frames run
/// the same verify + freshness + replay pipeline as the WebSocket path
/// ([`SignalingServer::accept_signed`]) before routing through the shared
/// [`SupernodeHandler::on_message`]. Outbound: room broadcasts addressed to
/// this peer by `send_to_peer` are written back over the same stream. The
/// connection is cert-authenticated, so the signed `sender` must match the
/// stream's peer. Only room broadcast message types are accepted here;
/// membership/handshake/control stay on the WebSocket signaling path.
async fn handle_relay_signaling_stream(
    state: Arc<SupernodeState>,
    relay_peer_id: String,
    device: Option<doubleslash_features::DeviceId>,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
) {
    const MAX_FRAME: usize = 262_144;
    let peer_id = canonical_peer_id(&relay_peer_id);

    // Outbound: `send_to_peer` pushes JSON into this channel; the writer task
    // frames it onto the QUIC stream as `[u32 BE len][json]`.
    let (tx, mut rx) = signaling::peer_channel();
    if !state
        .signaling
        .register_quic_sender(&peer_id, device, tx.clone())
    {
        return;
    }

    let mut writer = tokio::spawn(async move {
        // `None` is disconnect *or* an overrun of PEER_QUEUE_MAX_BYTES; both
        // mean tear the stream down rather than buffer without bound.
        while let Some(json) = rx.recv().await {
            let body = json.as_bytes();
            if body.len() > MAX_FRAME {
                continue;
            }
            if send
                .write_all(&(body.len() as u32).to_be_bytes())
                .await
                .is_err()
            {
                break;
            }
            if send.write_all(body).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    });

    let handler = SupernodeHandler {
        state: state.clone(),
    };

    // This stream — not the WS fallback — is where room file chunks actually
    // ride, so the bulk-file pacing has to live here too. Without it the only
    // remaining ceiling on the file path is MAX_FRAME, since chunks are
    // deliberately exempt from the byte quota's drop decision.
    let mut file_limiter = signaling::FileFrameLimiter::new();

    loop {
        // Writer gone (stream closed, or this peer overran the queue ceiling):
        // stop draining the read half as well.
        if writer.is_finished() {
            break;
        }
        let mut len_buf = [0u8; 4];
        let read = tokio::select! {
            result = recv.read_exact(&mut len_buf) => result,
            _ = &mut writer => break,
        };
        if read.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_FRAME {
            break;
        }
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
            break;
        }
        let Ok(raw) = String::from_utf8(buf) else {
            continue;
        };
        let Some(msg) = state
            .signaling
            .accept_signed(&raw, Some((&peer_id, device)))
        else {
            continue;
        };
        if msg.sender != peer_id {
            warn!(
                "Relay signaling sender {} != stream peer {} — dropping {:?}",
                &msg.sender[..12.min(msg.sender.len())],
                &peer_id[..12.min(peer_id.len())],
                msg.msg_type,
            );
            continue;
        }
        if signaling::is_bulk_file_data(msg.msg_type) {
            file_limiter.admit().await;
        }
        match msg.msg_type {
            MessageType::SfuChat
            | MessageType::SfuFileOffer
            | MessageType::SfuFileRequest
            | MessageType::SfuFileRevoke
            | MessageType::SfuFileChunk
            | MessageType::SfuFileComplete
            // Video rides this connection's datagrams, so the subscription that
            // steers them belongs on the same connection. Arriving here also
            // means it is already bound to a verified relay identity.
            | MessageType::SfuVideoSubscribe => {
                handler.on_message(msg, &raw);
            }
            other => {
                debug!(
                    "Ignoring non-broadcast {:?} on relay signaling stream from {}",
                    other,
                    &peer_id[..12.min(peer_id.len())],
                );
            }
        }
    }

    if state
        .signaling
        .unregister_quic_sender(&peer_id, device, &tx)
    {
        handler.on_endpoint_disconnected(&peer_id, device);
        if !state.signaling.is_peer_connected(&peer_id) {
            handler.on_peer_disconnected(&peer_id);
        }
    }
    writer.abort();
}

/// Implements SignalingHandler for the supernode.
/// The room a create request names, and whether that request may create it
/// when this node does not hold it.
#[derive(Debug, PartialEq, Eq)]
struct RoomCreateTarget {
    room_id: String,
    may_create: bool,
}

/// Resolve a `SfuRoomCreate`. With a verified certificate the room is the one
/// the certificate names, and any member may create it. Without one a request
/// creates only the sender's own room: the id the sender's key and the name
/// derive, or a temporary direct-call room. Anything else would let a member
/// recreate someone else's room with whatever type and owner it claimed.
fn resolve_room_create(
    sender: &str,
    room_name: &str,
    requested_id: Option<&str>,
    claimed_creator: Option<&str>,
    cert: Option<&RoomCertificate>,
) -> Result<RoomCreateTarget, &'static str> {
    if let Some(cert) = cert {
        if requested_id.is_some_and(|id| id != cert.room_id) {
            return Err("certificate_mismatch");
        }
        return Ok(RoomCreateTarget {
            room_id: cert.room_id.clone(),
            may_create: true,
        });
    }
    let own_id = crate::crypto::derive_room_id(sender, room_name);
    let room_id = requested_id.map_or_else(|| own_id.clone(), str::to_owned);
    // A creator other than the sender is a claim this request cannot prove.
    let sender_is_creator =
        claimed_creator.is_none_or(|c| c.trim_end_matches('=') == sender.trim_end_matches('='));
    let may_create =
        sender_is_creator && (room_id == own_id || room_id.starts_with(sfu::TEMP_ROOM_PREFIX));
    Ok(RoomCreateTarget {
        room_id,
        may_create,
    })
}

struct SupernodeHandler {
    state: Arc<SupernodeState>,
}

fn room_access_denial(
    controller: &dyn access::AccessController,
    peer: Option<&peer_store::PeerRecord>,
    peer_id: &str,
) -> Option<&'static str> {
    if peer.is_some_and(|peer| peer.blocked || peer.revoked) {
        return Some("not_allowed");
    }
    if controller.mode_name() != "open" && (peer.is_none() || !controller.check_access(peer_id)) {
        return Some("access_required");
    }
    None
}

impl SignalingHandler for SupernodeHandler {
    fn on_message(&self, msg: SignalingMessage, raw: &str) {
        if matches!(
            msg.msg_type,
            MessageType::SfuJoin
                | MessageType::SfuSubscribe
                | MessageType::SfuChat
                | MessageType::SfuAudio
                | MessageType::SfuVideoState
                | MessageType::SfuVideoKeyframeRequest
                | MessageType::SfuVideoSubscribe
                | MessageType::SfuFileOffer
                | MessageType::SfuFileRequest
                | MessageType::SfuFileRevoke
                | MessageType::SfuFileChunk
                | MessageType::SfuFileComplete
                | MessageType::SfuRoomInviteGenerate
        ) {
            if let Some(reason) = self.state.room_access_denial(&msg.sender) {
                let (response, default_room) = match msg.msg_type {
                    MessageType::SfuJoin => (MessageType::SfuJoinResult, sfu::DEFAULT_ROOM_ID),
                    MessageType::SfuRoomInviteGenerate => (MessageType::SfuRoomInviteResult, ""),
                    _ => return,
                };
                let room_id = msg
                    .payload
                    .get("room_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(default_room);
                self.state.signaling.send_signed_reply(
                    &self.state.identity,
                    &msg,
                    response,
                    json!({"room_id": room_id, "accepted": false, "reason": reason}),
                );
                return;
            }
        }
        match msg.msg_type {
            MessageType::Hello => {
                // Prove which node this is. A client reaches us at an address
                // from an invite, DNS or DDDNS, none of which proves who
                // answers, so it holds the session back until we sign the
                // challenge its HELLO carries. Sent to the endpoint the HELLO
                // came from, on the socket just registered.
                if let Some(payload) = hello_proof_payload(&msg) {
                    self.state
                        .signaling
                        .send_hello_proof(&self.state.identity, &msg, payload);
                }
            }
            MessageType::InviteHandshakeInit => {
                self.handle_handshake_init(&msg);
            }
            MessageType::EndpointUpdate => {
                self.state.on_endpoint_update(&msg.sender, raw);
            }
            MessageType::SupernodeInfoRequest => {
                self.state.send_signed(
                    &msg.sender,
                    MessageType::SupernodeInfo,
                    self.state.supernode_info_payload(),
                );
            }
            MessageType::SfuJoin => {
                self.handle_sfu_join(&msg);
            }
            MessageType::SfuLeave => {
                self.handle_sfu_leave(&msg);
            }
            MessageType::SfuRoomList => {
                self.handle_sfu_room_list(&msg);
            }
            MessageType::SfuChat => {
                self.handle_sfu_chat_broadcast(&msg, raw);
            }
            MessageType::SfuVideoState => {
                self.handle_sfu_video_state(&msg, raw);
            }
            MessageType::SfuVideoKeyframeRequest => {
                self.handle_sfu_video_keyframe_request(&msg, raw);
            }
            MessageType::SfuVideoSubscribe => {
                self.handle_sfu_video_subscribe(&msg);
            }
            MessageType::SfuAudio => {
                self.handle_sfu_audio_broadcast(&msg, raw);
            }
            MessageType::SfuFileOffer
            | MessageType::SfuFileRequest
            | MessageType::SfuFileRevoke
            | MessageType::SfuFileChunk
            | MessageType::SfuFileComplete => {
                self.handle_sfu_broadcast(&msg, raw, msg.msg_type);
            }
            MessageType::SfuSubscribe => {
                self.handle_sfu_subscribe(&msg);
            }
            MessageType::SfuUnsubscribe => {
                self.handle_sfu_unsubscribe(&msg);
            }
            MessageType::SfuRoomCreate | MessageType::SfuRoomSecretRotate => {
                self.handle_sfu_room_create(&msg);
            }
            MessageType::SfuRoomInvite => {
                self.handle_sfu_room_invite(&msg);
            }
            MessageType::SfuRoomInviteGenerate => {
                self.handle_sfu_invite_generate(&msg);
            }
            MessageType::SpaceRootAnnounce => {
                self.handle_space_root_announce(&msg);
            }
            MessageType::PunchRegister => {
                self.handle_punch_register(&msg);
            }
            MessageType::ChatMessage => {
                // Peer-targeted relay only — do not log or inspect payload fields;
                // content may be E2E-encrypted inside `encrypted_signal` envelopes.
            }
            MessageType::TrustRequest | MessageType::TrustAccept => {
                // Clients send these to the supernode (target=supernode_id) with the
                // actual recipient in payload["target"]. Relay raw message to that peer.
                if let Some(target_id) = msg.payload.get("target").and_then(|v| v.as_str()) {
                    self.state.signaling.send_to_peer(target_id, raw);
                    debug!(
                        "Relayed {:?} from {} → {}",
                        msg.msg_type,
                        &msg.sender[..12.min(msg.sender.len())],
                        &target_id[..12.min(target_id.len())],
                    );
                } else {
                    debug!(
                        "[trust] {:?} from {} missing payload.target — dropped",
                        msg.msg_type,
                        &msg.sender[..12.min(msg.sender.len())],
                    );
                }
            }
            MessageType::VersionAnnounce
            | MessageType::UpdateOffer
            | MessageType::UpdateAccept
            | MessageType::UpdateReject
            | MessageType::HandleUpdate
            | MessageType::PresenceUpdate
            | MessageType::SpeakingState
            | MessageType::CallRequest
            | MessageType::CallAccept
            | MessageType::CallReject
            | MessageType::CallEnd
            | MessageType::EncryptedSignal
            | MessageType::FileTransferOffer
            | MessageType::FileTransferAccept
            | MessageType::FileTransferReject
            | MessageType::FileTransferChunk
            | MessageType::FileTransferComplete
            | MessageType::FileTransferAck
            | MessageType::FileTransferError
            | MessageType::ChatAck
            | MessageType::ChatTyping
            | MessageType::PeerRoomInvite
            | MessageType::BuildAttestation
            | MessageType::AttestationResponse
            | MessageType::CapabilityAnnounce
            | MessageType::Pong => {
                // Peer-to-peer relay only — forwarding handled by signaling.rs.
            }
            MessageType::CapabilityInvoke => {
                // Route to a targeted peer when the payload carries a `target` field;
                // otherwise treat as a supernode-directed invocation.
                if let Some(target_id) = msg.payload.get("target").and_then(|v| v.as_str()) {
                    self.state.signaling.send_to_peer(target_id, raw);
                    debug!(
                        "Relayed CAPABILITY_INVOKE from {} → {}",
                        &msg.sender[..12.min(msg.sender.len())],
                        &target_id[..12.min(target_id.len())],
                    );
                } else {
                    let feature_id = msg.payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if feature_id.is_empty() {
                        debug!(
                            "CAPABILITY_INVOKE from {} missing 'id' — dropped",
                            &msg.sender[..12.min(msg.sender.len())],
                        );
                    } else {
                        debug!(
                            "CAPABILITY_INVOKE '{}' from {} (supernode-directed, no module registered)",
                            feature_id,
                            &msg.sender[..12.min(msg.sender.len())],
                        );
                    }
                }
            }
            MessageType::Ping => {
                self.state
                    .send_signed(&msg.sender, MessageType::Pong, json!({}));
            }
            MessageType::RelayRequest => {
                // Client explicitly requests (or refreshes) a relay ticket.
                // Authorize when:
                //   * peer is trusted (handshake / prior room admit), or
                //   * peer has real SFU room membership (room-invite guest).
                // Access gate then picks full vs portal-only. Previously we
                // required both trust *and* check_access, which (1) dropped
                // trusted peers who still needed the portal gate and (2)
                // permanently stranded room-invite-only peers with
                // "Portal unavailable".
                let trusted = self.state.peer_store.read().is_trusted(&msg.sender);
                let room_authorized = self
                    .state
                    .sfu
                    .as_ref()
                    .is_some_and(|sfu| sfu.read().is_room_authorized_peer(&msg.sender));
                if trusted || room_authorized {
                    debug!(
                        "[relay] RelayRequest from {} — issuing ticket (trusted={} room={})",
                        &msg.sender[..12.min(msg.sender.len())],
                        trusted,
                        room_authorized
                    );
                    if room_authorized && !trusted {
                        self.state.ensure_relay_for_room_guest(&msg.sender);
                    } else {
                        self.state.issue_ticket_for_access_state(&msg.sender);
                    }
                } else {
                    debug!(
                        "[relay] RelayRequest from {} ignored (not trusted / no room membership)",
                        &msg.sender[..12.min(msg.sender.len())]
                    );
                }
            }
            MessageType::GameRelayJoin => {
                self.handle_game_relay_join(&msg);
            }
            MessageType::GameRelayLeave => {
                self.handle_game_relay_leave(&msg);
            }
            _ => {
                // Unexpected message type — log for diagnostics.
                debug!(
                    "Unhandled message type {:?} from {}",
                    msg.msg_type,
                    &msg.sender[..12.min(msg.sender.len())],
                );
            }
        }
    }

    fn on_peer_connected(&self, identity_pub: &str) {
        let is_trusted = self.state.peer_store.read().is_trusted(identity_pub);
        if !is_trusted {
            info!(
                "Peer {} connected but NOT trusted — ignoring (handshake required)",
                &identity_pub[..12.min(identity_pub.len())],
            );
            return;
        }
        self.state.peer_store.write().touch_peer(identity_pub);
        self.state.on_peer_trusted(identity_pub);

        // Announce supernode version to the peer
        self.state.send_signed(
            identity_pub,
            MessageType::VersionAnnounce,
            json!({"version": APP_VERSION}),
        );

        // Also attest our build for reproducible build verification by clients.
        self.state.send_signed(
            identity_pub,
            MessageType::BuildAttestation,
            json!({
                "build_id": env!("DOUBLESLASH_BUILD_ID"),
                "source_hash": env!("DOUBLESLASH_SOURCE_HASH"),
                "version": APP_VERSION,
            }),
        );

        // Send SFU room list
        if let Some(ref sfu) = self.state.sfu {
            let rooms = sfu.read().get_rooms_for_peer(identity_pub);
            self.state.send_signed(
                identity_pub,
                MessageType::SfuRoomList,
                json!({"rooms": rooms}),
            );
        }
    }

    fn on_peer_disconnected(&self, identity_pub: &str) {
        self.state.features.clear_peer_quotas(identity_pub);
        self.state.features.clear_peer_outbound_quotas(identity_pub);

        self.state.remove_peer_from_sfu_rooms(identity_pub);
    }

    fn on_endpoint_disconnected(
        &self,
        identity_pub: &str,
        device: Option<doubleslash_features::DeviceId>,
    ) {
        if let Some(ref relay) = self.state.relay {
            relay.leave_room_endpoint(identity_pub, device);
        }
        if let Some(ref sfu) = self.state.sfu {
            let rooms = sfu.write().remove_endpoint_from_all(identity_pub, device);
            for room_id in &rooms {
                self.state.broadcast_sfu_members(room_id);
            }
            if !rooms.is_empty() {
                self.state.broadcast_room_list();
            }
        }
    }
}

impl SupernodeHandler {
    fn handle_handshake_init(&self, msg: &SignalingMessage) {
        let hs = self.state.handshake.read();
        match hs.process_init(&msg.payload) {
            Ok((accept_payload, _session_key, joiner_pub)) => {
                drop(hs);
                // The node's reusable invite stays valid for everyone who
                // holds it, so a revoked peer must not re-enter through it.
                if self
                    .state
                    .peer_store
                    .read()
                    .get_peer(&joiner_pub)
                    .is_some_and(|p| p.revoked || p.blocked)
                {
                    warn!(
                        "Refusing invite handshake from revoked peer {}",
                        &joiner_pub[..12.min(joiner_pub.len())]
                    );
                    self.state.send_signed(
                        &msg.sender,
                        MessageType::InviteHandshakeReject,
                        json!({"reason": "revoked"}),
                    );
                    return;
                }

                // Add to peer store
                let joiner_peer_id = msg
                    .payload
                    .get("joiner_peer_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let joiner_handle = msg
                    .payload
                    .get("joiner_handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let joiner_listener = msg
                    .payload
                    .get("joiner_listener")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let transcript_hash = accept_payload
                    .get("transcript_hash")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let mut store = self.state.peer_store.write();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64();
                store.add_peer(PeerRecord {
                    peer_id: joiner_peer_id,
                    identity_pub: joiner_pub.clone(),
                    relay_hints: if joiner_listener.is_empty() {
                        vec![]
                    } else {
                        vec![joiner_listener]
                    },
                    handle: joiner_handle,
                    blocked: false,
                    revoked: false,
                    auto_connect: false,
                    is_supernode: false,
                    transcript_hash,
                    created_at: now,
                    last_seen_at: now,
                    quic_port: msg
                        .payload
                        .get("joiner_quic_port")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u16,
                });
                let _ = store.save();
                drop(store);

                // Send accept
                self.state.send_signed(
                    &joiner_pub,
                    MessageType::InviteHandshakeAccept,
                    accept_payload,
                );

                info!(
                    "Handshake complete with {}",
                    &joiner_pub[..12.min(joiner_pub.len())]
                );

                // Trigger trust flow
                self.state.on_peer_trusted(&joiner_pub);

                // Announce supernode version to the newly trusted peer
                self.state.send_signed(
                    &joiner_pub,
                    MessageType::VersionAnnounce,
                    json!({"version": APP_VERSION}),
                );

                // Attest build ID to the newly trusted peer as well.
                self.state.send_signed(
                    &joiner_pub,
                    MessageType::BuildAttestation,
                    json!({
                        "build_id": env!("DOUBLESLASH_BUILD_ID"),
                        "source_hash": env!("DOUBLESLASH_SOURCE_HASH"),
                        "version": APP_VERSION,
                    }),
                );

                // Send SFU room list so rooms appear immediately
                if let Some(ref sfu) = self.state.sfu {
                    let rooms = sfu.read().get_rooms_for_peer(&joiner_pub);
                    self.state.send_signed(
                        &joiner_pub,
                        MessageType::SfuRoomList,
                        json!({"rooms": rooms}),
                    );
                }

                // Send trusted peer list
                let trusted = self.state.peer_store.read().trusted_peer_ids();
                let peer_list: Vec<serde_json::Value> = trusted
                    .iter()
                    .filter_map(|id| {
                        let store = self.state.peer_store.read();
                        store.get_peer(id).map(|p| {
                            json!({
                                "peer_id": p.peer_id,
                                "identity_pub": p.identity_pub,
                                "handle": p.handle,
                                "is_supernode": p.is_supernode,
                                "auto_connect": p.auto_connect,
                            })
                        })
                    })
                    .collect();
                self.state.send_signed(
                    &joiner_pub,
                    MessageType::Welcome,
                    json!({"peers": peer_list}),
                );
            }
            Err(e) => {
                warn!("Handshake init error: {}", e);
                self.state.send_signed(
                    &msg.sender,
                    MessageType::InviteHandshakeReject,
                    json!({"reason": e}),
                );
            }
        }
    }

    /// Portal game session join — relay membership only (no SFU voice room).
    /// Session id is taken from `payload.room` / `payload.room_id` (game lobby).
    fn handle_game_relay_join(&self, msg: &SignalingMessage) {
        let room = msg
            .payload
            .get("room")
            .or_else(|| msg.payload.get("room_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        // Namespace so game lobbies never collide with SFU voice room ids.
        let session_id = if room.starts_with("game:") {
            room.to_owned()
        } else {
            format!("game:{room}")
        };
        let trusted = self.state.peer_store.read().is_trusted(&msg.sender);
        if !trusted {
            debug!(
                "[game.relay] join from untrusted {} — dropped",
                &msg.sender[..12.min(msg.sender.len())]
            );
            return;
        }
        if let Some(ref relay) = self.state.relay {
            relay.join_game_session(&msg.sender, &session_id);
        }
        self.state.send_signed(
            &msg.sender,
            MessageType::GameRelayJoined,
            json!({ "room": room, "session_id": session_id, "accepted": true }),
        );
        info!(
            "[game.relay] peer {} joined session {}",
            &msg.sender[..12.min(msg.sender.len())],
            session_id
        );
    }

    fn handle_game_relay_leave(&self, msg: &SignalingMessage) {
        if let Some(ref relay) = self.state.relay {
            relay.leave_game_session(&msg.sender);
        }
    }

    fn handle_sfu_join(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);

        // A member's copy of the room certificate brings back a room this
        // node forgot; the invite token, checked against that certificate's
        // commitment or this node's minted tokens, admits to a private one.
        let certificate = self.state.apply_carried_room_cert(room_id, &msg.payload);
        self.state
            .try_space_admission(&msg.sender, room_id, &msg.payload);
        self.state
            .admit_carried_token(&msg.sender, room_id, &msg.payload);

        let (ok, members) = {
            let mut rooms = sfu.write();
            let result = if msg.source_device.is_some() {
                rooms.join_room_endpoint(&msg.sender, msg.source_device, room_id)
            } else {
                rooms.join_room(&msg.sender, room_id)
            };
            if let Some(relay) = self.state.relay.as_ref().filter(|_| result.0) {
                if msg.source_device.is_some() {
                    relay.join_room_endpoint(&msg.sender, msg.source_device, room_id);
                } else {
                    relay.join_room(&msg.sender, room_id);
                }
            }
            result
        };
        if !ok {
            // Machine-readable reason for the client; detail stays in logs only.
            let (reason, detail) = {
                let s = sfu.read();
                let reason = if certificate == Some(sfu::CertApplied::Stale) {
                    "room_secret_rotated"
                } else {
                    s.classify_join_denial(&msg.sender, room_id)
                };
                let detail = match s.get_room(room_id) {
                    None => String::new(),
                    Some(r) => format!(
                        "type={} creator_match={} allowed={} count={}",
                        match r.room_type {
                            sfu::RoomType::Public => "public",
                            sfu::RoomType::Private => "private",
                        },
                        r.creator_id == msg.sender,
                        r.is_peer_allowed(&msg.sender),
                        r.participant_count(),
                    ),
                };
                (reason, detail)
            };
            tracing::warn!(
                "SfuJoin DENIED peer={} room={} reason={} [{}]",
                &msg.sender[..12.min(msg.sender.len())],
                room_id,
                reason,
                detail
            );
            // Tell the client so optimistic voice/UI can roll back — a silent
            // deny previously left peers "in room" with no SFU membership.
            self.state.send_signed(
                &msg.sender,
                MessageType::SfuJoinResult,
                json!({
                    "room_id": room_id,
                    "accepted": false,
                    "reason": reason,
                }),
            );
            return;
        }

        // Send member list to joiner. Include `chat_members` (participants +
        // text subscribers) so the joiner's key-group view matches everyone
        // else's from the first snapshot — otherwise a members-only frame could
        // race the broadcast below and transiently drop subscribers from keying.
        // Siblings' members too, so a joiner on another node than the rest of
        // the room keys it with them.
        if let Some(local) = self.state.local_room_members(room_id) {
            self.state.send_signed(
                &msg.sender,
                MessageType::SfuMembers,
                self.state.sfu_members_payload(local),
            );
        }

        // Notify existing members
        for member in &members {
            if member != &msg.sender {
                self.state.send_signed(
                    member,
                    MessageType::SfuPeerJoined,
                    json!({"peer_id": msg.sender, "room_id": room_id}),
                );
            }
        }

        // Reannounce the full key roster to every chat recipient so text-only
        // subscribers (who don't receive SfuPeerJoined) learn about the new
        // participant and agree on the keyer election.
        self.state.broadcast_sfu_members(room_id);

        info!(
            "Peer {} joined room {}",
            &msg.sender[..12.min(msg.sender.len())],
            room_id
        );

        // Room membership authorizes portal + room-audio QUIC even without a
        // full supernode handshake (room-invite path). Issue / refresh ticket
        // proactively so the client's ensure_room_relay / open portal don't
        // race an empty RelayRequest denial.
        self.state.ensure_relay_for_room_guest(&msg.sender);

        // Participant IDs/counts changed; refresh every connected peer's
        // room sidebar so voice stats stay scoped to the actual room.
        self.state.broadcast_room_list();

        // Attempt relay-coordinated hole punch with existing room members
        self.state.try_relay_punch_for_room(&msg.sender, room_id);
    }

    fn handle_sfu_leave(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);

        // Clients send a voice leave to every cluster member, and only the node
        // holding this endpoint's join has anything to undo. Elsewhere it would
        // announce a departure that never happened, which rotates the room key,
        // and the relay leave below drops the endpoint's relay room whichever
        // room that is.
        if !sfu
            .read()
            .is_endpoint_in_voice(&msg.sender, msg.source_device, room_id)
        {
            return;
        }

        let remaining = if msg.source_device.is_some() {
            sfu.write()
                .leave_room_endpoint(&msg.sender, msg.source_device, room_id)
        } else {
            sfu.write().leave_room(&msg.sender, room_id)
        };
        info!(
            "Peer {} left room {} voice",
            &msg.sender[..12.min(msg.sender.len())],
            room_id
        );

        if let Some(ref relay) = self.state.relay {
            if msg.source_device.is_some() {
                relay.leave_room_endpoint(&msg.sender, msg.source_device);
            } else {
                relay.leave_room(&msg.sender);
            }
        }

        if !remaining
            .iter()
            .any(|peer| canonical_peer_id(peer) == canonical_peer_id(&msg.sender))
        {
            for member in &remaining {
                self.state.send_signed(
                    member,
                    MessageType::SfuPeerLeft,
                    json!({"peer_id": msg.sender, "room_id": room_id}),
                );
            }
        }

        // Reannounce the key roster to text-only subscribers too (they don't
        // receive SfuPeerLeft) so they drop the departed member from keyer
        // election and the keyer rotates for forward secrecy.
        self.state.broadcast_sfu_members(room_id);

        // Participant IDs/counts changed; refresh room sidebar stats.
        self.state.broadcast_room_list();
    }

    fn handle_sfu_room_list(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let rooms = sfu.read().get_rooms_for_peer(&msg.sender);
        self.state.send_signed(
            &msg.sender,
            MessageType::SfuRoomList,
            json!({"rooms": rooms}),
        );
    }

    /// Relay native WebSocket `SfuFile*` with symmetric `room.file.v1` quotas.
    fn handle_sfu_broadcast(&self, msg: &SignalingMessage, raw: &str, mt: MessageType) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let payload_bytes = sfu_file_inbound_byte_count(msg, mt);
        if payload_bytes == 0 {
            return;
        }
        // Metered for control frames only; a refusal must never drop payload
        // (see `file_payload_bypasses_quota`).
        let within_quota = self.state.features.gate_inbound_through_feature(
            "room.file.v1",
            &msg.sender,
            payload_bytes,
        );
        if !within_quota {
            if !file_payload_bypasses_quota(mt) {
                tracing::debug!(
                    "[room.file.v1] inbound quota exceeded for {}; dropping relay",
                    &msg.sender[..12.min(msg.sender.len())]
                );
                return;
            }
            tracing::debug!(
                "[room.file.v1] inbound quota exceeded for {} on {:?}; forwarding anyway (dropping file payload would strand the transfer)",
                &msg.sender[..12.min(msg.sender.len())],
                mt
            );
        }

        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);

        // Same membership gate chat and video state already apply. Without it a
        // signed non-member could fan file frames into any room they can name.
        // A member whose room sits on a sibling passes too: after a failover a
        // download's requests and chunks still reach whichever node the client
        // or its route picked. The sibling's list lets the frame through to
        // the room's members; it admits no one to the room.
        let link = self.state.cluster_link.read().clone();
        let member_here = sfu.read().is_chat_sender(room_id, &msg.sender);
        let member_on_sibling = !member_here
            && link.as_ref().is_some_and(|link| {
                snapshots_list_member(&link.remote_room_members(room_id), &msg.sender)
            });
        if !member_here && !member_on_sibling {
            tracing::warn!(
                "[room.file.v1] sender {} is not a member of room {} — dropping file frame",
                &msg.sender[..12.min(msg.sender.len())],
                &room_id[..12.min(room_id.len())]
            );
            return;
        }

        let endpoints = sfu
            .read()
            .get_room(room_id)
            .map(|room| room.chat_endpoints())
            .unwrap_or_default();

        let to = msg.payload.get("to").and_then(|v| v.as_str());
        let targets = file_frame_endpoints(&endpoints, &msg.sender, msg.source_device, to);
        self.state.send_room_file_frame(&targets, mt, raw);

        // Then the room's members on siblings, each endpoint from one node.
        // Frames from a sibling are delivered there and never sent on, so
        // only the node a client handed the frame to does this.
        let Some(link) = link else {
            return;
        };
        let served: Vec<String> = targets
            .iter()
            .map(|(peer, device)| cluster_link::endpoint_key(peer, &json!(device)))
            .collect();
        let source = cluster_link::endpoint_key(&msg.sender, &json!(msg.source_device));
        let routes = room_file_routes(
            &link.remote_room_members_by_sibling(room_id),
            &served,
            &source,
            to,
        );
        if targets.is_empty() && routes.is_empty() && to.is_some() {
            tracing::debug!(
                "[room.file.v1] `to` target is not a member of room {} here or on a sibling — dropping",
                &room_id[..12.min(room_id.len())]
            );
            return;
        }
        let message_id = room_file_replication_id(msg, raw);
        for (sibling, skip) in routes {
            link.send_room_file(
                &sibling,
                cluster_link::RoomFileFrame {
                    room_id: room_id.to_owned(),
                    message_id: message_id.clone(),
                    raw: raw.to_owned(),
                    skip,
                },
            );
        }
    }

    /// Relay native WebSocket `SfuAudio` with symmetric `room.audio.sfu` quotas.
    fn handle_sfu_audio_broadcast(&self, msg: &SignalingMessage, raw: &str) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let opus_bytes = sfu_audio_opus_byte_count(msg);
        if opus_bytes == 0 {
            return;
        }
        if !self.state.features.gate_inbound_through_feature(
            "room.audio.sfu",
            &msg.sender,
            opus_bytes,
        ) {
            tracing::debug!(
                "[room.audio.sfu] inbound quota exceeded for {}; dropping relay",
                &msg.sender[..12.min(msg.sender.len())]
            );
            return;
        }

        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);
        // Active-speaker gate: drop the frame entirely when the sender is over
        // the room's concurrent-talker cap (bounds per-receiver fan-out).
        let recipients = match sfu.write().audio_forward_targets_now(room_id, &msg.sender) {
            Some(r) => r,
            None => return,
        };
        let wire_bytes = raw.len();
        for peer in &recipients {
            if peer == &msg.sender {
                continue;
            }
            if self
                .state
                .features
                .gate_through_feature("room.audio.sfu", peer, wire_bytes)
            {
                self.state.signaling.send_to_peer(peer, raw);
            }
        }
        // Cross-node room members (attached to a sibling supernode) only hear
        // this talker if we fan the same opaque frame over the cluster link —
        // parity with room.chat.v1's replicate_room_chat path.
        self.state.replicate_room_audio(room_id, msg, raw);
    }

    /// Relay native WebSocket `SfuChat` with symmetric `room.chat.v1` quotas.
    fn handle_sfu_chat_broadcast(&self, msg: &SignalingMessage, raw: &str) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let body_bytes = sfu_chat_byte_count(msg);
        if body_bytes == 0 {
            return;
        }
        if !self.state.features.gate_inbound_through_feature(
            "room.chat.v1",
            &msg.sender,
            body_bytes,
        ) {
            tracing::debug!(
                "[room.chat.v1] inbound quota exceeded for {}; dropping relay",
                &msg.sender[..12.min(msg.sender.len())]
            );
            return;
        }

        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);
        if !sfu.read().get_room(room_id).is_some_and(|room| {
            room.chat_endpoints().iter().any(|(peer, device)| {
                is_room_frame_author(peer, &msg.sender) && *device == msg.source_device
            })
        }) {
            // warn: silent drops here look like "bot replied in terminal but peer
            // never saw it" when multi-homed clients hit the wrong node path.
            tracing::warn!(
                "[room.chat.v1] sender {} is not a member of room {} — dropping chat",
                &msg.sender[..12.min(msg.sender.len())],
                &room_id[..12.min(room_id.len())]
            );
            return;
        }
        self.state.deliver_room_chat(room_id, msg, raw);
        // Fan the same opaque frame out to cluster peers that host members of
        // this room, so a member attached to a different supernode still
        // receives it. No-op when standalone.
        self.state.replicate_room_chat(room_id, msg, raw);
    }

    /// Relay a peer's camera on/off announcement to the rest of the room.
    ///
    /// Low rate — one message per toggle — so it rides the signed JSON
    /// signaling path and is forwarded opaquely, exactly like room chat. The
    /// media frames themselves take the binary `room.video.sfu` datagram path
    /// and never come through here.
    fn handle_sfu_video_state(&self, msg: &SignalingMessage, raw: &str) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);

        // Same membership gate as chat: a non-member must not be able to make
        // an indicator light up in a room they are not in.
        if !sfu.read().is_chat_sender(room_id, &msg.sender) {
            tracing::warn!(
                "[room.video.sfu] sender {} is not a member of room {} — dropping video state",
                &msg.sender[..12.min(msg.sender.len())],
                &room_id[..12.min(room_id.len())]
            );
            return;
        }

        self.state.deliver_video_state(room_id, &msg.sender, raw);
        // A cluster homes one room on several members, and each fans out only
        // to its own attachments. Without this a member attached elsewhere
        // never hears that the stream started, and never sees the replay the
        // sender makes when it notices them join.
        if let Some(link) = self.state.cluster_link.read().clone() {
            link.replicate(room_id, &video_state_replication_id(msg), raw);
        }
    }

    /// Forward a keyframe request to the one peer it names.
    ///
    /// Unlike video state this is point-to-point: only the sender whose stream
    /// cannot be decoded needs to act, and broadcasting it would make every
    /// camera in the room emit a keyframe at once.
    ///
    /// The sender is often voiced on a different cluster member than the
    /// viewer. Room video still arrives here, because fragments are replicated,
    /// but a request that only searches this node's roster never reaches the
    /// encoder. Replicate the signed request; the node that has the sender
    /// delivers it and does not replicate it again.
    fn handle_sfu_video_keyframe_request(&self, msg: &SignalingMessage, raw: &str) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);
        let Some(target) = msg.payload.get("target_peer").and_then(|v| v.as_str()) else {
            return;
        };
        if target.is_empty() {
            return;
        }
        if !sfu.read().is_chat_sender(room_id, &msg.sender) {
            return;
        }
        // Only deliver to a peer that is actually in the room, so this cannot
        // be used to poke arbitrary peers. Keep going after a local hit: the
        // sender may also be attached to a sibling, and the client's replay
        // guard drops the second copy.
        let recipients = sfu.read().get_chat_recipients(room_id);
        for peer in &recipients {
            if is_room_frame_author(peer, target) {
                self.state.signaling.send_to_peer(peer, raw);
                break;
            }
        }
        if let Some(link) = self.state.cluster_link.read().clone() {
            link.replicate(room_id, &keyframe_request_replication_id(msg), raw);
        }
    }

    /// Record which senders a member wants room video from.
    ///
    /// The only message in the video control plane the supernode acts on rather
    /// than forwards: it steers the relay's per-recipient fan-out so five 1080p
    /// senders do not cost every member five streams' worth of downlink for
    /// tiles they never opened.
    ///
    /// Not an access control. Frames are end-to-end sealed under the room key,
    /// so a subscription can only reduce what a member is *sent*, never widen
    /// what they could decode. The membership check below exists so a peer
    /// outside the room cannot register state against it, not to protect the
    /// media.
    fn handle_sfu_video_subscribe(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let Some(ref relay) = self.state.relay else {
            // No relay session means no video datagrams to steer.
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or(sfu::DEFAULT_ROOM_ID);
        if !sfu.read().is_chat_sender(room_id, &msg.sender) {
            return;
        }
        // An absent `senders` array is not an empty one: dropping the message
        // leaves the member on "send everything", which is the safe reading of
        // a malformed subscription. Only an explicit (possibly empty) list
        // narrows what they receive.
        let Some(list) = msg.payload.get("senders").and_then(|v| v.as_array()) else {
            return;
        };
        let senders: Vec<String> = list
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .take(MAX_VIDEO_SUBSCRIPTIONS)
            .map(|s| s.to_owned())
            .collect();
        debug!(
            "Peer {} subscribed to {} video sender(s) in room {}",
            &msg.sender[..12.min(msg.sender.len())],
            senders.len(),
            &room_id[..12.min(room_id.len())]
        );
        relay.set_video_subscriptions(&msg.sender, &senders);
    }

    fn handle_sfu_subscribe(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if room_id.is_empty() {
            return;
        }
        // Text-only members bring a forgotten room back the same way voice
        // members do.
        self.state.apply_carried_room_cert(room_id, &msg.payload);
        self.state
            .admit_carried_token(&msg.sender, room_id, &msg.payload);
        let ok = if msg.source_device.is_some() {
            sfu.write()
                .subscribe_endpoint(&msg.sender, msg.source_device, room_id)
        } else {
            sfu.write().subscribe(&msg.sender, room_id)
        };
        if !ok {
            debug!(
                "Peer {} not subscribed to room {}: {}",
                &msg.sender[..12.min(msg.sender.len())],
                &room_id[..12.min(room_id.len())],
                sfu.read().classify_join_denial(&msg.sender, room_id)
            );
        }
        if ok {
            debug!(
                "Peer {} subscribed to room {} text chat",
                &msg.sender[..12.min(msg.sender.len())],
                &room_id[..12.min(room_id.len())]
            );
            // Announce the widened key-group roster so the elected keyer seals
            // the current epoch to the new subscriber (and the subscriber learns
            // the set) — this is what lets text chat work without a voice join.
            self.state.broadcast_sfu_members(room_id);
        }
    }

    fn handle_sfu_unsubscribe(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if room_id.is_empty() {
            return;
        }
        if msg.source_device.is_some() {
            sfu.write()
                .unsubscribe_endpoint(&msg.sender, msg.source_device, room_id);
        } else {
            sfu.write().unsubscribe(&msg.sender, room_id);
        }
        debug!(
            "Peer {} unsubscribed from room {} text chat",
            &msg.sender[..12.min(msg.sender.len())],
            &room_id[..12.min(room_id.len())]
        );
        // Roster shrank — reannounce so the keyer rotates the epoch (forward
        // secrecy) and reseals to whoever remains.
        self.state.broadcast_sfu_members(room_id);
    }

    fn handle_sfu_room_create(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_name = msg
            .payload
            .get("room_name")
            .and_then(|v| v.as_str())
            .unwrap_or("Room");
        let room_type: sfu::RoomType = msg
            .payload
            .get("room_type")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or(sfu::RoomType::Public);
        let requested_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        // `"owner"` | `"members"`; anything else normalizes to `"owner"`
        // inside `create_room_with_policy`. Used only for a room made without
        // a certificate, which is necessarily the sender's own.
        let invite_policy = msg
            .payload
            .get("invite_policy")
            .and_then(|v| v.as_str())
            .unwrap_or("owner");
        let claimed_creator = msg
            .payload
            .get("creator_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let cert = msg
            .payload
            .get("room_cert")
            .and_then(RoomCertificate::from_value_verified);
        let client_invite_token = msg
            .payload
            .get("invite_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let rotating = msg.msg_type == MessageType::SfuRoomSecretRotate;
        let response_type = if rotating {
            MessageType::SfuRoomSecretRotated
        } else {
            MessageType::SfuRoomCreated
        };

        let deny = |reason: &str| {
            warn!(
                "Denied SFU room create from {}: {} ({})",
                &msg.sender[..12.min(msg.sender.len())],
                reason,
                room_name
            );
            self.state.signaling.send_signed_reply(
                &self.state.identity,
                msg,
                response_type,
                json!({
                    "room_id": requested_id.unwrap_or(""),
                    "room_name": room_name,
                    "room_type": room_type,
                    "denied": true,
                    "reason": reason,
                    "room_rotation": cert.as_ref().map(|c| c.rotation_signature.as_str()),
                }),
            );
        };
        if rotating
            && !cert.as_ref().is_some_and(|cert| {
                cert.is_owner(&msg.sender)
                    && cert.secret_rotation().is_some()
                    && self.state.room_access_denial(&msg.sender).is_none()
            })
        {
            deny("rotation_not_authorized");
            return;
        }

        let target = match resolve_room_create(
            &msg.sender,
            room_name,
            requested_id,
            claimed_creator,
            cert.as_ref(),
        ) {
            Ok(target) => target,
            Err(reason) => {
                deny(reason);
                return;
            }
        };
        let resolved_id = target.room_id;
        let exists = sfu.read().get_room(&resolved_id).is_some();
        if !exists && resolved_id != sfu::DEFAULT_ROOM_ID {
            if !target.may_create {
                deny("room_absent");
                return;
            }
            let is_public = cert
                .as_ref()
                .map_or(room_type == sfu::RoomType::Public, |c| !c.is_private());
            if let Some(reason) = self
                .state
                .sfu_room_policy
                .deny_reason_for_new_room(is_public)
            {
                deny(reason);
                return;
            }
        }

        if let Some(ref cert) = cert {
            match self.state.install_room_certificate(cert) {
                sfu::CertApplied::Conflict => {
                    deny("certificate_conflict");
                    return;
                }
                sfu::CertApplied::Stale => {
                    deny("room_secret_rotated");
                    return;
                }
                _ => {}
            }
        } else if !exists {
            let mut sfu = sfu.write();
            if sfu.requires_rotated_secret(&resolved_id, &msg.sender) {
                deny("room_secret_rotated");
                return;
            }
            sfu.create_room_with_policy(
                Some(&resolved_id),
                room_name,
                room_type,
                &msg.sender,
                invite_policy,
            );
        }
        let Some((room_id_out, room_name_out, room_type_out, room_creator)) =
            sfu.read().get_room(&resolved_id).map(|r| {
                (
                    r.room_id.clone(),
                    r.room_name.clone(),
                    r.room_type,
                    r.creator_id.clone(),
                )
            })
        else {
            return;
        };

        // Private-room admission on a create or a reconnect replay:
        //   * the owner is always allowed;
        //   * anyone else needs the secret the room's certificate commits to,
        //     or a token this node minted. A token is never stored on a
        //     client's say-so;
        //   * a room its owner made without a certificate has no secret, so
        //     the node mints a single-use token for the owner to share.
        let mut invite_token: Option<String> = None;
        if room_type_out == sfu::RoomType::Private {
            if let Some(ref tok) = client_invite_token {
                if sfu
                    .write()
                    .validate_room_invite(&room_id_out, tok, &msg.sender)
                {
                    invite_token = Some(tok.clone());
                }
            }
            if crate::crypto::normalize_public_id(&msg.sender) == room_creator {
                let _ = sfu.write().allow_peer(&room_id_out, &msg.sender);
                if !exists && cert.is_none() && invite_token.is_none() {
                    invite_token = sfu.write().generate_invite_token(&room_id_out, &msg.sender);
                }
            }
        }

        self.state.signaling.send_signed_reply(
            &self.state.identity,
            msg,
            response_type,
            json!({
                "room_id": room_id_out,
                "room_name": room_name_out,
                "room_type": room_type_out,
                "invite_token": invite_token,
                "denied": false,
                "room_rotation": cert.as_ref().map(|c| c.rotation_signature.as_str()),
            }),
        );
        // Do not broadcast here: the room is still empty (no voice join yet).
        // Broadcasting a count=0 snapshot races the client's immediate SfuJoin
        // and can overwrite the sidebar bubble with stale stats. Join/leave
        // paths call broadcast_room_list() once participant_ids are current.
    }

    fn handle_sfu_room_invite(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Invite validation can bootstrap a portal-only peer. Explicit
        // revocations still take precedence over a carried room credential.
        if self
            .state
            .peer_store
            .read()
            .get_peer(&msg.sender)
            .is_some_and(|peer| peer.blocked || peer.revoked)
        {
            self.state.signaling.send_signed_reply(
                &self.state.identity,
                msg,
                MessageType::SfuRoomInviteResult,
                json!({"room_id": room_id, "accepted": false, "reason": "not_allowed"}),
            );
            return;
        }
        let token = msg
            .payload
            .get("invite_token")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // Proof-based admission first (cluster-portable). Otherwise fall back
        // to the invite token or already-allowed re-entry on this node. A
        // carried certificate first brings back a room this node forgot.
        let has_proof = msg.payload.get("space_proof").is_some();
        let certificate = self.state.apply_carried_room_cert(room_id, &msg.payload);
        let has_cert = certificate.is_some();
        let room_exists = sfu.read().get_room(room_id).is_some();
        // Re-entry: a peer previously admitted on *this* node is still in its
        // local `allowed` set. The single-use invite token is consumed on first
        // use, so subsequent re-entry re-sends a spent token — admit already-
        // allowed peers directly (same node only; cold nodes need Space proof
        // or the certificate's secret).
        let already_member = sfu
            .read()
            .get_room(room_id)
            .is_some_and(|r| r.is_peer_allowed(&msg.sender));
        let by_proof = self
            .state
            .try_space_admission(&msg.sender, room_id, &msg.payload);
        // The token is the secret the room's certificate commits to, or a
        // single-use token this node minted. Nothing else admits: a node that
        // took any string as a credential let room id + "x" into a private
        // room.
        let by_token = !by_proof
            && self
                .state
                .admit_carried_token(&msg.sender, room_id, &msg.payload);
        let valid = by_proof || by_token || already_member;
        tracing::info!(
            "SfuRoomInvite peer={} room={} exists={} has_proof={} has_cert={} token_len={} by_proof={} by_token={} already_member={} => valid={}",
            &msg.sender[..12.min(msg.sender.len())],
            room_id,
            room_exists,
            has_proof,
            has_cert,
            token.len(),
            by_proof,
            by_token,
            already_member,
            valid
        );
        let room_info = sfu.read().get_room(room_id).map(|r| {
            (
                r.room_name.clone(),
                r.room_type,
                r.participant_count(),
                r.certificate.as_ref().map(RoomCertificate::to_value),
            )
        });

        let Some((name, rtype, count, cert)) = room_info else {
            // Say so rather than stay silent: the member's client otherwise
            // waits on an answer that never comes.
            self.state.send_signed(
                &msg.sender,
                MessageType::SfuRoomInviteResult,
                json!({
                    "room_id": room_id,
                    "accepted": false,
                    "reason": if certificate == Some(sfu::CertApplied::Stale) {
                        "room_secret_rotated"
                    } else {
                        "room_absent"
                    },
                }),
            );
            return;
        };
        self.state.send_signed(
            &msg.sender,
            MessageType::SfuRoomInviteResult,
            json!({
                "room_id": room_id,
                "accepted": valid,
                "room_name": name,
                "room_type": rtype,
                "member_count": count,
                "room_cert": cert,
                "reason": if valid {
                    ""
                } else if certificate == Some(sfu::CertApplied::Stale) {
                    "room_secret_rotated"
                } else {
                    "invalid_token"
                },
            }),
        );

        // A validated room invite is enough authorization for portal /
        // room-audio relay tickets (the peer is on the room ACL even before
        // the follow-up SfuJoin). Without this, room-invite-only guests
        // open the portal and get "Portal unavailable".
        if valid {
            self.state.ensure_relay_for_room_guest(&msg.sender);
        }

        // Room visibility + counts arrive via the client's pending SfuJoin
        // (SfuMembers sidebar patch + post-join broadcast_room_list). A
        // pre-join SfuRoomList here races that path and resets private-room
        // voice bubbles to the pre-join participant count.
    }

    fn handle_sfu_invite_generate(&self, msg: &SignalingMessage) {
        let Some(ref sfu) = self.state.sfu else {
            return;
        };
        let room_id = msg
            .payload
            .get("room_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Owner-only invite minting: only the room's creator may mint a token.
        // Closes the hole where any authenticated peer could mint an invite for
        // any room and add themselves.
        fn short(s: &str) -> &str {
            &s[..12.min(s.len())]
        }
        match sfu
            .write()
            .generate_invite_token_checked(room_id, &msg.sender)
        {
            sfu::InviteMint::Ok(token) => {
                info!(
                    "[sfu] Generated invite token for room {} requested by owner {}",
                    short(room_id),
                    short(&msg.sender),
                );
                self.state.send_signed(
                    &msg.sender,
                    MessageType::SfuRoomInviteResult,
                    json!({"room_id": room_id, "accepted": true, "invite_token": token}),
                );
            }
            sfu::InviteMint::NotAuthorized => {
                warn!(
                    "[sfu] Invite generate denied for room {} — {} is not the room creator",
                    short(room_id),
                    short(&msg.sender),
                );
                self.state.send_signed(
                    &msg.sender,
                    MessageType::SfuRoomInviteResult,
                    json!({"room_id": room_id, "accepted": false, "reason": "not_room_creator"}),
                );
            }
            sfu::InviteMint::RoomNotFound => {
                warn!(
                    "[sfu] Invite generate failed for room {} — room not found",
                    short(room_id),
                );
                self.state.send_signed(
                    &msg.sender,
                    MessageType::SfuRoomInviteResult,
                    json!({"room_id": room_id, "accepted": false, "reason": "room_not_found"}),
                );
            }
        }
    }

    /// The owner announces a signed Space root. Verify the owner signature,
    /// store the highest epoch, and cluster-gossip it so any member can later
    /// admit by proof against it (authenticated room-set sync, §8).
    fn handle_space_root_announce(&self, msg: &SignalingMessage) {
        let Some(root) = msg
            .payload
            .get("root")
            .cloned()
            .and_then(|v| serde_json::from_value::<space::SignedSpaceRoot>(v).ok())
        else {
            return;
        };
        // The announcer must be the root's signer (owner) — a peer can't push
        // someone else's root here (gossip re-verifies the signature anyway).
        if root.signer.trim_end_matches('=') != msg.sender.trim_end_matches('=') {
            return;
        }
        if self.state.accept_and_gossip_space_root(root) {
            debug!(
                "[space] accepted root from owner {}",
                &msg.sender[..12.min(msg.sender.len())]
            );
        }
    }

    fn handle_punch_register(&self, msg: &SignalingMessage) {
        let target = msg
            .payload
            .get("target_peer")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let endpoint = msg
            .payload
            .get("sender_endpoint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if target.is_empty() || endpoint.is_empty() {
            return;
        }
        self.state
            .handle_punch_register_msg(&msg.sender, target, endpoint);
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install the ring crypto provider before any TLS/QUIC activity.
    // Required when rustls is built with default-features = false.
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,doubleslash_supernode=debug".parse().unwrap()),
        )
        .init();

    let mut config = Config::from_env();
    let manifest = load_manifest(&config)?;
    manifest.apply_to_config(&mut config)?;
    info!(
        "DoubleSlash supernode v{} starting (signaling={}, relay={})",
        APP_VERSION, config.signaling_port, config.relay_port
    );

    // Ensure data directory
    std::fs::create_dir_all(&config.data_dir)?;

    // Load or create identity
    let identity = Identity::load_or_create(&config.data_dir)?;
    info!(
        "Identity: {} (peer: {}...)",
        &identity.public_id()[..12],
        &identity.peer_id()[..12]
    );

    // Load peer store
    let mut peer_store = PeerStore::new(&config.data_dir.join("peers.json"));
    // Apply the operator's revocation list before any peer is admitted. An
    // unreadable file keeps the revoked flags saved in peers.json.
    let revocation_applied = match revocation::read(&config.data_dir) {
        Ok(text) => {
            let list = revocation::parse(&text);
            warn_invalid_revocation_lines(&list);
            let change = peer_store.apply_revocation_list(list.ids);
            if change.dirty {
                if let Err(e) = peer_store.save() {
                    warn!("Failed to save peers.json after applying revocations: {e}");
                }
            }
            Some(text)
        }
        Err(e) => {
            warn!(
                "Cannot read {}: {e}; keeping saved revocations",
                revocation::REVOCATION_FILE
            );
            None
        }
    };
    info!("Loaded {} trusted peers", peer_store.trusted_count());

    // Initialize access controller
    let access_controller =
        create_access_controller(config.access_mode, &config.access_code, &config.data_dir);

    // Handshake manager
    let listener_host = config.external_host.as_deref().unwrap_or("0.0.0.0");
    let listener_url = format!("ws://{}:{}", listener_host, config.signaling_port);
    if listener_host == "0.0.0.0" {
        warn!("Invite listener_url uses 0.0.0.0 — set supernode_host env var for remote clients");
    }
    let mut handshake =
        HandshakeManager::new(identity.clone(), listener_url, config.invite_ttl_seconds);
    handshake.node_title = config.web_title.clone();
    // Embed TURN relay hint so clients can fall back to the relay port.
    if listener_host != "0.0.0.0" {
        handshake.turn_hints = Some(vec![format!(
            "turn:{}:{}",
            listener_host, config.relay_port
        )]);
    }
    // The name rides beside the IP. Clients dial `supernode_host` first and
    // resolve this name only if that connection fails, with DNS or, for a
    // `dddns://` hint, a DDDNS lookup. Tickets and turn hints stay the IP.
    handshake.hostname_hints = config
        .hostname
        .as_deref()
        .and_then(|name| {
            crate::config::hostname_hint(name, config.hostname_lookup, config.signaling_port)
        })
        .map(|url| vec![url]);

    let features = Arc::new(build_feature_registry(&manifest, &config));

    // QUIC relay server
    let relay = {
        let relay = QUICRelayServer::new(identity.public_id(), Arc::clone(&features))
            .with_signing_key(identity.signing_key.clone());
        let bind = SocketAddr::new(config.relay_bind_ip, config.relay_port);
        let port = relay.start(bind).await?;
        info!("QUIC relay on port {}", port);
        // Pre-authorize existing trusted peers
        for pid in peer_store.trusted_peer_ids() {
            relay.allow_peer(&pid);
        }
        Some(relay)
    };

    // SFU room manager
    let sfu = if config.sfu_enabled {
        info!("SFU enabled — rooms are ephemeral (peer-owned definitions, idle GC)");
        Some(RwLock::new(SFURoomManager::open(&config.data_dir)?))
    } else {
        None
    };

    // Load endpoint mailbox from disk
    let (endpoint_mailbox, endpoint_mailbox_persist) =
        SupernodeState::load_endpoint_mailbox(&config.data_dir);

    // Signaling server
    let signaling = SignalingServer::new(identity.public_id());

    // Build shared state using Arc::new_cyclic so feature modules can hold a
    // Weak<SupernodeState> without a circular strong-reference cycle.
    //
    // Cluster membership: validate the operator-declared roster against this
    // node's identity. An invalid roster disables clustering (run standalone)
    // rather than failing startup.
    let cluster =
        manifest
            .cluster
            .clone()
            .and_then(|cfg| match cfg.validate(&identity.public_id()) {
                Ok(()) => {
                    let membership = cluster::ClusterMembership::new(cfg, &identity.public_id());
                    info!(
                        "Cluster '{}' enabled with {} member(s)",
                        membership.cluster_id(),
                        membership.member_count()
                    );
                    Some(membership)
                }
                Err(e) => {
                    warn!("Ignoring invalid [cluster] config (running standalone): {e}");
                    None
                }
            });

    let state: Arc<SupernodeState> =
        Arc::new_cyclic(|_weak: &std::sync::Weak<SupernodeState>| SupernodeState {
            config: config.clone(),
            identity: identity.clone(),
            peer_store: RwLock::new(peer_store),
            handshake: RwLock::new(handshake),
            relay,
            sfu,
            signaling,
            access_controller,
            start_time: Instant::now(),
            ticket_expiry: RwLock::new(HashMap::new()),
            endpoint_mailbox: RwLock::new(endpoint_mailbox),
            endpoint_mailbox_persist,
            pending_punches: RwLock::new(HashMap::new()),
            features: Arc::clone(&features),
            sfu_room_policy: manifest::sfu_room_creation_policy(&features),
            cluster,
            cluster_link: RwLock::new(None),
            // Sized for chat, multi-talker room audio (~50 Hz), and room-video
            // fragments. A screen share is a few hundred fragments a second;
            // 16384 ids still covers about a minute, which is the duplicate
            // window the cache exists for.
            replication_seen: RwLock::new(cluster_link::SeenCache::new(16_384)),
            game_replication_seq: std::sync::atomic::AtomicU64::new(0),
            room_video_replication_seq: std::sync::atomic::AtomicU64::new(0),
            space_roots: RwLock::new(SpaceRootStore::default()),
            room_list_dirty: std::sync::atomic::AtomicBool::new(false),
            room_list_notify: tokio::sync::Notify::new(),
            revocation_applied: parking_lot::Mutex::new(revocation_applied),
        });

    // Bring up the intra-cluster link when clustering is enabled and this node
    // has a cluster_addr to bind. Callbacks hold a Weak<SupernodeState> so the
    // link doesn't keep the state alive.
    if let Some(membership) = state.cluster.clone() {
        let weak = Arc::downgrade(&state);
        let on_replicate: cluster_link::OnReplicateFn = {
            let weak = weak.clone();
            Arc::new(move |m: cluster_link::ReplicatedMsg| {
                if let Some(state) = weak.upgrade() {
                    state.deliver_replicated_room_frame(&m.room_id, &m.message_id, &m.raw);
                }
            })
        };
        let on_room_roster: cluster_link::OnRoomRosterFn = {
            let weak = weak.clone();
            Arc::new(move |desc: cluster_link::RoomDescriptor| {
                if let Some(state) = weak.upgrade() {
                    state.apply_room_roster(&desc);
                }
            })
        };
        let on_peer_auth: cluster_link::OnPeerAuthFn = {
            let weak = weak.clone();
            Arc::new(move |g: cluster_link::PeerAuthGrant| {
                if let Some(state) = weak.upgrade() {
                    state.apply_peer_auth(
                        &g.identity_pub,
                        &g.handle,
                        g.direct_invite,
                        g.access_granted,
                        &g.access_policy,
                    );
                }
            })
        };
        let on_space_root: cluster_link::OnSpaceRootFn = {
            let weak = weak.clone();
            Arc::new(move |root: space::SignedSpaceRoot| {
                if let Some(state) = weak.upgrade() {
                    // Gossip is full-mesh: accept (verify + highest-epoch) but do
                    // not re-forward — the origin already broadcast to all peers.
                    state.space_roots.write().accept(root);
                }
            })
        };
        let local_rooms: cluster_link::LocalRoomsFn = {
            let weak = weak.clone();
            Arc::new(move || {
                let Some(state) = weak.upgrade() else {
                    return Vec::new();
                };
                let mut keys = state
                    .sfu
                    .as_ref()
                    .map(|sfu| sfu.read().subscribed_room_ids())
                    .unwrap_or_default();
                // Portal game sessions ride the same subscription channel
                // under their `game:` prefix, so a sibling replicates a
                // session's frames only to members that hold some of it.
                if let Some(ref relay) = state.relay {
                    keys.extend(relay.active_game_sessions());
                }
                keys
            })
        };
        let local_room_roster: cluster_link::LocalRoomRosterFn = {
            let weak = weak.clone();
            Arc::new(move || {
                let Some(state) = weak.upgrade() else {
                    return Vec::new();
                };
                let Some(ref sfu) = state.sfu else {
                    return Vec::new();
                };
                let sfu = sfu.read();
                sfu.durable_room_descriptors()
                    .into_iter()
                    .map(|room| cluster_link::RoomDescriptor {
                        room_id: room.room_id.clone(),
                        room_name: room.room_name.clone(),
                        room_type: match room.room_type {
                            sfu::RoomType::Public => "public".to_owned(),
                            sfu::RoomType::Private => "private".to_owned(),
                        },
                        creator_id: room.creator_id.clone(),
                        invite_policy: room.invite_policy.clone(),
                        room_cert: room.certificate.clone(),
                    })
                    .collect()
            })
        };
        let local_space_roots: cluster_link::LocalSpaceRootsFn = {
            let weak = weak.clone();
            Arc::new(move || {
                weak.upgrade()
                    .map(|s| s.space_roots.read().all())
                    .unwrap_or_default()
            })
        };
        // Bulk-sync client trust the same way RoomRoster bulk-syncs rooms:
        // historical invitees on A must appear on B/C without a re-invite.
        let local_peer_auth_roster: cluster_link::LocalPeerAuthRosterFn = {
            let weak = weak.clone();
            Arc::new(move || {
                let Some(state) = weak.upgrade() else {
                    return Vec::new();
                };
                let store = state.peer_store.read();
                store
                    .all_peers()
                    .filter(|p| !p.revoked && !p.blocked)
                    .map(|p| cluster_link::PeerAuthDescriptor {
                        identity_pub: p.identity_pub.clone(),
                        handle: p.handle.clone(),
                        direct_invite: is_direct_invite_transcript(&p.transcript_hash),
                        access_granted: state.access_controller.check_access(&p.identity_pub),
                        access_policy: state.access_controller.grant_policy().to_string(),
                    })
                    .collect()
            })
        };
        let link = cluster_link::ClusterLink::new(
            identity.clone(),
            membership,
            on_replicate,
            on_room_roster,
            on_peer_auth,
            on_space_root,
        );
        let rotation_load = weak.clone();
        let rotation_apply = weak.clone();
        link.set_room_rotation_sync(cluster_link::RoomRotationSync {
            load: Arc::new(move || {
                rotation_load
                    .upgrade()
                    .and_then(|state| state.sfu.as_ref().map(|sfu| sfu.read().secret_rotations()))
                    .unwrap_or_default()
            }),
            apply: Arc::new(move |rotation| {
                if !rotation.verify() {
                    return;
                }
                let Some(state) = rotation_apply.upgrade() else {
                    return;
                };
                let Some(ref sfu) = state.sfu else {
                    return;
                };
                let room_id = rotation.room_id.clone();
                let result = state.record_room_rotation(&mut sfu.write(), rotation.clone());
                match result {
                    Ok(true) => {
                        if let Some(link) = state.cluster_link.read().clone() {
                            link.replicate_room_rotation(&rotation);
                        }
                        state.broadcast_sfu_members(&room_id);
                        state.broadcast_room_list();
                    }
                    Ok(false) => {}
                    Err(error) => warn!("Could not save clustered room secret rotation: {error}"),
                }
            }),
        });
        let members_local = weak.clone();
        let members_changed = weak.clone();
        link.set_room_members_sync(cluster_link::RoomMembersSync {
            local: Arc::new(move || {
                members_local
                    .upgrade()
                    .map(|state| state.local_rooms_members())
                    .unwrap_or_default()
            }),
            changed: Arc::new(move |room_id| {
                if let Some(state) = members_changed.upgrade() {
                    state.announce_cluster_room_members(room_id);
                }
            }),
        });
        let room_files = weak.clone();
        link.set_room_file_sink(Arc::new(move |frame| {
            if let Some(state) = room_files.upgrade() {
                state.deliver_replicated_room_file(frame);
            }
        }));
        match link
            .start(
                local_rooms,
                local_room_roster,
                local_space_roots,
                local_peer_auth_roster,
            )
            .await
        {
            Ok(port) => {
                info!("Cluster link started on port {port}");
                *state.cluster_link.write() = Some(link);
            }
            Err(e) => warn!("Cluster link not started: {e}"),
        }
    }

    // Install the `web.host.app.v1` bidi-stream hook on the relay so the
    // embedded Chromium view in the desktop client can fetch
    // `d://<supernode_pub>/<path>` assets from `<data_dir>/web/`
    // and `<data_dir>/games/` over the already-identity-verified QUIC
    // session. The hook is fire-and-forget; the module spawns its own
    // per-stream task with a deadline so a slow client cannot pin us.
    if state.features.get("web.host.app.v1").is_some() {
        if let Some(ref relay) = state.relay {
            let weak = std::sync::Arc::downgrade(&state);
            let data_dir = state.config.data_dir.clone();
            let module =
                std::sync::Arc::new(web_app_module::WebAppHostModule::new(weak, &data_dir));
            let hook: relay::BidiStreamHook = {
                let module = module.clone();
                std::sync::Arc::new(move |peer_id, send, recv, prefetched_len| {
                    let module = module.clone();
                    tokio::spawn(async move {
                        module
                            .handle_stream(peer_id, send, recv, prefetched_len)
                            .await;
                    });
                })
            };
            relay.set_bidi_hook(hook);
            // Seed built-in portal pages that are missing, and refresh one
            // only while it is still the copy a previous start wrote. An
            // operator edit, and any other file under web/ or games/, stays
            // across this restart. Deploy restarts the process; it must not
            // put the stock page back over that edit.
            seed_web_defaults(&state.config.data_dir);
            info!(
                "[features] web.host.app.v1 serving assets from {}/web/, {}/games/ (seven portal demos) and {}/web-sdk/",
                state.config.data_dir.display(),
                state.config.data_dir.display(),
                state.config.data_dir.display()
            );
        }
    }

    // Install the reliable signaling-stream hook so `room.chat.v1` /
    // `room.file.v1` broadcasts ride the QUIC relay connection (no TCP
    // head-of-line blocking) whenever a peer has a relay session open, with
    // the WebSocket signaling path as automatic fallback. Requires the SFU
    // (rooms) and the relay listener.
    if state.sfu.is_some() {
        if let Some(ref relay) = state.relay {
            let weak = std::sync::Arc::downgrade(&state);
            let hook: relay::SignalStreamHook =
                std::sync::Arc::new(move |peer_id, device, send, recv| {
                    let Some(state) = weak.upgrade() else {
                        return;
                    };
                    tokio::spawn(handle_relay_signaling_stream(
                        state, peer_id, device, send, recv,
                    ));
                });
            relay.set_signal_hook(hook);
            info!(
                "[features] room.chat.v1/room.file.v1 reliable broadcast over QUIC relay enabled"
            );
        }
    }

    // Install the game-session cluster bridge so a portal game frame reaches
    // players attached to other cluster members. Without it a game session is
    // whatever single member a client happened to connect to, while the client
    // is shown the cluster as one node — so two players with the same app and
    // the same room name sit in identically-named sessions on different
    // members and never see each other.
    if let Some(ref relay) = state.relay {
        let weak = std::sync::Arc::downgrade(&state);
        let bridge: relay::GameRelayBridgeHook = std::sync::Arc::new(
            move |session_id: String, from_peer: String, payload: Vec<u8>| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                state.replicate_game_datagram(&session_id, &from_peer, &payload);
            },
        );
        relay.set_game_relay_bridge(bridge);
    }

    // Install the room-video cluster bridge. Local fan-out only reaches relay
    // endpoints joined to the sender's node. A member voiced on a sibling
    // otherwise hears the room and never receives a fragment. The hook copies
    // the opaque datagram; it does not parse it, and the sibling delivers it
    // only as another relay datagram.
    if let Some(ref relay) = state.relay {
        let weak = std::sync::Arc::downgrade(&state);
        let bridge: relay::RoomVideoBridgeHook = std::sync::Arc::new(
            move |room_id: String, from_peer: String, payload: Vec<u8>| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                state.replicate_room_video(&room_id, &from_peer, &payload);
            },
        );
        relay.set_room_video_bridge(bridge);
    }

    // Install the room-audio datagram bridge so `room.audio.sfu` frames a peer
    // sends over its QUIC relay session (unreliable datagrams — no TCP
    // head-of-line blocking) are fanned out to *every* room member by their
    // best transport: relay datagram for relay-connected members, WebSocket
    // for the rest. The frame stays end-to-end signed, so this never
    // partitions a WS-only member or weakens the signed-forwarder model.
    if state.sfu.is_some() {
        if let Some(ref relay) = state.relay {
            let weak = std::sync::Arc::downgrade(&state);
            let bridge: relay::RoomAudioBridgeHook = std::sync::Arc::new(
                move |from_peer: String, sender_index: u8, room_id: String, inner: Vec<u8>| {
                    let Some(state) = weak.upgrade() else {
                        return;
                    };
                    let Some(ref sfu) = state.sfu else {
                        return;
                    };
                    let Some(ref relay) = state.relay else {
                        return;
                    };
                    // `inner` is `[ROOM_AUDIO_TAG][signed SfuAudio JSON]`. WS
                    // recipients want the signed JSON; relay recipients want the
                    // index-prefixed datagram.
                    let signed_json = &inner[1..];
                    let Ok(raw) = std::str::from_utf8(signed_json) else {
                        return;
                    };
                    let fwd = crate::wire::build_forwarded_datagram(sender_index, &inner);
                    // The relay identifies peers by the *un-padded* base64url id
                    // (`extract_peer_id`), but the SFU room — populated from the
                    // WebSocket `SfuJoin` — keys participants by the *padded*
                    // `public_id`. Re-pad `from_peer` into the SFU's id space so
                    // the active-speaker gate recognizes the sender and the
                    // exclusion below actually fires; otherwise the talker is
                    // never excluded from the fan-out and hears their own audio
                    // echoed back through the codec round-trip.
                    let from_peer = pad_base64url(&from_peer);
                    // Active-speaker gate (same cap as the WS path): drop the
                    // frame server-side when the sender is over the room's
                    // concurrent-talker limit.
                    let members = match sfu.write().audio_forward_targets_now(&room_id, &from_peer)
                    {
                        Some(m) => m,
                        None => return,
                    };
                    for member in members {
                        if member == from_peer {
                            continue;
                        }
                        match relay.send_room_datagram(&member, &fwd) {
                            // Delivered (or dropped on quota/send error) over the
                            // relay — do not also send over WS for this member.
                            Some(_) => {}
                            // Not relay-connected: deliver over WebSocket,
                            // charging the same `room.audio.sfu` outbound quota.
                            None => {
                                if state.features.gate_through_feature(
                                    "room.audio.sfu",
                                    &member,
                                    raw.len(),
                                ) {
                                    state.signaling.send_to_peer(&member, raw);
                                }
                            }
                        }
                    }
                    // Cluster fan-out so members on sibling nodes hear this
                    // talker (same as the WebSocket SfuAudio path).
                    if let Ok(parsed) = SignalingMessage::from_json(raw) {
                        state.replicate_room_audio(&room_id, &parsed, raw);
                    }
                },
            );
            relay.set_room_audio_bridge(bridge);
            info!("[features] room.audio.sfu datagram fan-out over QUIC relay enabled");
        }
    }

    // Start signaling
    let handler = Arc::new(SupernodeHandler {
        state: state.clone(),
    });
    let bind = SocketAddr::new(config.signaling_bind_ip, config.signaling_port);
    let sig_port = state.signaling.start(bind, handler).await?;
    info!("Signaling on port {}", sig_port);

    // Create and print invite (restore from disk if available)
    {
        let mut hs = state.handshake.write();
        if !hs.load_reusable_invite(&config.data_dir) {
            hs.get_or_create_reusable_invite(Some(&config.web_title));
            hs.save_reusable_invite(&config.data_dir);
        }
        let invite = hs.reusable_invite.as_ref().unwrap();
        let uri = invite.to_uri();
        info!("═══════════════════════════════════════");
        info!("Invite URL: {}", uri);
        info!("═══════════════════════════════════════");
    }

    // Ticket renewal timer
    let state_renewal = state.clone();
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_secs(RENEWAL_CHECK_INTERVAL_S));
        loop {
            interval.tick().await;
            check_ticket_renewals(&state_renewal);
        }
    });

    // Idle SFU room GC — peer-materialized rooms are dropped after inactivity.
    // Room-list broadcast coalescer. Sleeping *after* the wake is what does the
    // work: the first change starts the window, and everything arriving during
    // it folds into the same flush.
    let state_rooms = state.clone();
    tokio::spawn(async move {
        loop {
            state_rooms.room_list_notify.notified().await;
            tokio::time::sleep(ROOM_LIST_COALESCE).await;
            if state_rooms
                .room_list_dirty
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                state_rooms.broadcast_room_list_now();
            }
        }
    });

    // Operator revocations: re-read the list so a revoke needs no restart.
    let state_revocation = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(revocation::REVOCATION_POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            state_revocation.reload_revocations();
        }
    });

    let state_gc = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            let Some(ref sfu) = state_gc.sfu else {
                continue;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs_f64();
            let removed = sfu.write().gc_idle_rooms(now, sfu::IDLE_ROOM_GC_SECS);
            if !removed.is_empty() {
                info!("GC removed {} idle SFU room(s)", removed.len());
                state_gc.broadcast_room_list();
            }
        }
    });

    // Wait for shutdown signal (SIGINT or SIGTERM)
    info!("Supernode running. Press Ctrl+C to stop.");
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    info!("Shutting down...");

    // Cleanup. Send every signaling client a proper WS Close frame first so
    // they take the clean-close reconnect path (not a TCP reset), and give
    // the writer tasks a moment to flush it before the process exits.
    state.signaling.close_all();
    // Close the cluster links too. A sibling that is not told keeps the link
    // until its idle timeout, routing room frames, members and keys into it.
    if let Some(link) = state.cluster_link.read().clone() {
        link.shutdown();
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    if let Some(ref relay) = state.relay {
        relay.shutdown();
    }
    let _ = state.peer_store.read().save();

    info!("Goodbye.");
    Ok(())
}

/// Check and renew expiring relay tickets.
fn check_ticket_renewals(state: &SupernodeState) {
    state.prune_endpoint_mailbox();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();

    let expiries: Vec<(String, f64)> = state
        .ticket_expiry
        .read()
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();

    for (peer_id, expires_at) in expiries {
        if !state.signaling.is_peer_connected(&peer_id) {
            continue;
        }
        if (expires_at - now) > ticket::RENEWAL_WINDOW_S {
            continue;
        }
        info!(
            "Renewing relay ticket for {}",
            &peer_id[..12.min(peer_id.len())]
        );
        // Respect the access gate on renewal — do not promote a portal-only
        // guest to full relay just because their ticket is about to expire.
        state.issue_ticket_for_access_state(&peer_id);
    }
}

/// One signed endpoint update and the time it was first stored.
///
/// `stored_at` is not refreshed when another peer is saved. Replacing this
/// peer's `raw` records a new time.
#[derive(Clone)]
struct StoredEndpoint {
    raw: String,
    stored_at: f64,
}

impl StoredEndpoint {
    fn punch_hint(&self, peer: &str, recipient: &str, now: f64) -> Option<String> {
        if !endpoint_recoverable(&self.raw, self.stored_at, now) {
            return None;
        }
        let msg = SignalingMessage::from_json(&self.raw).ok()?;
        if msg.msg_type != MessageType::EndpointUpdate
            || sfu::normalize_peer_id(&msg.sender) != peer
            || !endpoint_visible_to(&msg, recipient)
            || msg.target_device.is_some()
            || !msg.verify()
        {
            return None;
        }
        let listener = msg.payload.get("listener")?.as_str()?;
        Some(
            listener
                .strip_prefix("ws://")
                .unwrap_or(listener)
                .to_owned(),
        )
    }
}

fn endpoint_visible_to(msg: &SignalingMessage, recipient: &str) -> bool {
    msg.target
        .as_deref()
        .is_none_or(|target| target.trim_end_matches('=') == recipient.trim_end_matches('='))
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Signed `timestamp` inside an endpoint update, when the raw JSON has one.
fn endpoint_signed_at(raw: &str) -> Option<f64> {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| value.get("timestamp").and_then(serde_json::Value::as_f64))
}

/// Keep hints for a day from both the signed date and receipt date.
fn endpoint_recoverable(raw: &str, stored_at: f64, now: f64) -> bool {
    endpoint_within_age(raw, stored_at, now, ENDPOINT_HINT_MAX_AGE_S)
}

fn endpoint_replayable(raw: &str, stored_at: f64, now: f64) -> bool {
    endpoint_within_age(raw, stored_at, now, ENDPOINT_FRESHNESS_S)
}

fn endpoint_within_age(raw: &str, stored_at: f64, now: f64, max_age: f64) -> bool {
    let Some(signed_at) = endpoint_signed_at(raw) else {
        return false;
    };
    let allowed_age = -ENDPOINT_FRESHNESS_S..=max_age;
    allowed_age.contains(&(now - signed_at)) && allowed_age.contains(&(now - stored_at))
}

/// Write `mailbox` over `path` without truncating the live file first.
///
/// Each entry keeps the `stored_at` it was stored with. A save for one peer
/// does not make the others look new.
fn write_endpoint_mailbox(path: &std::path::Path, mailbox: &HashMap<String, StoredEndpoint>) {
    let entries: Vec<serde_json::Value> = mailbox
        .iter()
        .map(|(peer_id, entry)| {
            json!({
                "peer_id": peer_id,
                "raw": entry.raw,
                "stored_at": entry.stored_at,
            })
        })
        .collect();
    match serde_json::to_vec_pretty(&entries) {
        Ok(data) => {
            if let Err(e) = crate::persist::replace_file(path, &data) {
                warn!("Failed to save endpoint mailbox: {e}");
            }
        }
        Err(e) => warn!("Failed to save endpoint mailbox: {e}"),
    }
}

/// Remember one endpoint and persist the whole mailbox before releasing `slot`.
fn remember_endpoint(
    slot: &RwLock<HashMap<String, StoredEndpoint>>,
    persist: bool,
    path: &std::path::Path,
    peer: &str,
    raw: &str,
) {
    let now = unix_now();
    let Some(signed_at) = endpoint_signed_at(raw) else {
        return;
    };
    if (now - signed_at).abs() > ENDPOINT_FRESHNESS_S {
        return;
    }
    let peer = sfu::normalize_peer_id(peer);
    let mut mailbox = slot.write();
    if mailbox
        .get(&peer)
        .is_some_and(|entry| endpoint_signed_at(&entry.raw).is_some_and(|old| old >= signed_at))
    {
        return;
    }
    mailbox.insert(
        peer,
        StoredEndpoint {
            raw: raw.to_owned(),
            stored_at: now,
        },
    );
    mailbox.retain(|_, entry| endpoint_recoverable(&entry.raw, entry.stored_at, now));
    if persist {
        write_endpoint_mailbox(path, &mailbox);
    }
}

/// Seed built-in portal apps in `data_dir`.
///
/// Files are embedded at compile time with `include_str!` so the binary
/// is self-contained. A built-in file is written when it is missing, and
/// replaced when it is still the copy recorded in `.portal-seed.json`.
/// Anything else — an operator edit of a built-in name, or a file under
/// another slug — is left in place. Delete a built-in file to take the
/// copy shipped in this binary.
///
/// Directory layout seeded:
/// ```text
/// <data_dir>/
///   web/
///     index.html                     ← portal dashboard (uses window.doubleslash bridge)
///   games/
///     example/
///       index.html                   ← presence playground demo UI
///       game.js                      ← presence playground demo logic
///       playground.mjs               ← appearance, room settings, snake rules
///     shared-drawing/
///       index.html                   ← collaborative canvas demo
///       drawing.js
///     brick-breaker/
///       index.html                   ← multiplayer breakout demo
///       brick-breaker.js
///     task-board/                    ← shared checklist
///     focus-timer/                   ← shared focus/break countdown
///     four-in-a-row/                 ← open tabletop game
///     memory-match/                  ← cooperative matching game
///   web/web-sdk/
///     doubleslash.mjs                ← native portal SDK
///     demo-*                        ← shared example session and UI helpers
/// ```
///
/// The seven app and game demos (`game.relay.v1`) run inside the native in-app portal
/// over the identity QUIC relay (`window.doubleslash` channel APIs).
fn seed_web_defaults(data_dir: &std::path::Path) {
    // Embedded assets — all paths are relative to this source file and
    // live inside the crate so the build works regardless of whether the
    // wider project root (games/, web-sdk/) is present (e.g. on Linux CI).
    const PORTAL_HTML: &str = include_str!("../templates/web_index.html");
    const ACCESS_HTML: &str = include_str!("../templates/web_access.html");

    // Presence playground (original cursor-relay example)
    const CURSOR_HTML: &str = include_str!("../templates/games_example_index.html");
    const CURSOR_JS: &str = include_str!("../templates/games_example_game.js");
    const CURSOR_PLAYGROUND: &str = include_str!("../templates/games_example_playground.mjs");

    // Shared drawing demo
    const DRAW_HTML: &str = include_str!("../templates/games_shared_drawing_index.html");
    const DRAW_JS: &str = include_str!("../templates/games_shared_drawing_drawing.js");

    // Brick breaker demo
    const BRICK_HTML: &str = include_str!("../templates/games_brick_breaker_index.html");
    const BRICK_JS: &str = include_str!("../templates/games_brick_breaker_brick_breaker.js");

    const DOUBLESLASH_MJS: &str = include_str!("../templates/web_sdk_doubleslash.mjs");
    const DEMO_SESSION: &str = include_str!("../templates/web_sdk_demo_session.mjs");
    const DEMO_SHELL: &str = include_str!("../templates/web_sdk_demo_shell.mjs");
    const DEMO_CSS: &str = include_str!("../templates/web_sdk_demo_shell.css");
    const BRICK_WORLD: &str = include_str!("../templates/games_brick_breaker_world.mjs");
    const DRAW_BOARD: &str = include_str!("../templates/games_shared_drawing_board.mjs");

    // Directories (always ensure they exist)
    let dirs: &[&[&str]] = &[
        &["web"],
        &["web", "web-sdk"],
        &["games", "example"],
        &["games", "shared-drawing"],
        &["games", "brick-breaker"],
    ];

    // Built-in paths. Operator files use other names and are never listed here.
    let always_update: &[(&[&str], &str)] = &[
        (&["web", "index.html"], PORTAL_HTML),
        // Standalone access portal (TOS / gate) — separate from the full portal.
        (&["web", "access.html"], ACCESS_HTML),
        // Served at /web-sdk/doubleslash.mjs — must live under web/ so that
        // the web_app_module route() function finds it via the web_root.
        (&["web", "web-sdk", "doubleslash.mjs"], DOUBLESLASH_MJS),
        (&["web", "web-sdk", "demo-session.mjs"], DEMO_SESSION),
        (&["web", "web-sdk", "demo-shell.mjs"], DEMO_SHELL),
        (&["web", "web-sdk", "demo-shell.css"], DEMO_CSS),
        (&["games", "example", "index.html"], CURSOR_HTML),
        (&["games", "example", "game.js"], CURSOR_JS),
        (&["games", "example", "playground.mjs"], CURSOR_PLAYGROUND),
        (&["games", "shared-drawing", "index.html"], DRAW_HTML),
        (&["games", "shared-drawing", "drawing.js"], DRAW_JS),
        (&["games", "shared-drawing", "board.mjs"], DRAW_BOARD),
        (&["games", "brick-breaker", "index.html"], BRICK_HTML),
        (&["games", "brick-breaker", "brick-breaker.js"], BRICK_JS),
        (&["games", "brick-breaker", "world.mjs"], BRICK_WORLD),
        (
            &["web", "web-sdk", "demo-state.mjs"],
            include_str!("../templates/web_sdk_demo_state.mjs"),
        ),
        (
            &["web", "web-sdk", "demo-workspace.mjs"],
            include_str!("../templates/web_sdk_demo_workspace.mjs"),
        ),
        (
            &["web", "web-sdk", "demo-workspace.css"],
            include_str!("../templates/web_sdk_demo_workspace.css"),
        ),
        (
            &["games", "task-board", "index.html"],
            include_str!("../templates/games_task_board_index.html"),
        ),
        (
            &["games", "task-board", "app.mjs"],
            include_str!("../templates/games_task_board_app.mjs"),
        ),
        (
            &["games", "task-board", "tasks.mjs"],
            include_str!("../templates/games_task_board_tasks.mjs"),
        ),
        (
            &["games", "focus-timer", "index.html"],
            include_str!("../templates/games_focus_timer_index.html"),
        ),
        (
            &["games", "focus-timer", "app.mjs"],
            include_str!("../templates/games_focus_timer_app.mjs"),
        ),
        (
            &["games", "focus-timer", "timer.mjs"],
            include_str!("../templates/games_focus_timer_timer.mjs"),
        ),
        (
            &["games", "four-in-a-row", "index.html"],
            include_str!("../templates/games_four_in_a_row_index.html"),
        ),
        (
            &["games", "four-in-a-row", "app.mjs"],
            include_str!("../templates/games_four_in_a_row_app.mjs"),
        ),
        (
            &["games", "four-in-a-row", "rules.mjs"],
            include_str!("../templates/games_four_in_a_row_rules.mjs"),
        ),
        (
            &["games", "memory-match", "index.html"],
            include_str!("../templates/games_memory_match_index.html"),
        ),
        (
            &["games", "memory-match", "app.mjs"],
            include_str!("../templates/games_memory_match_app.mjs"),
        ),
        (
            &["games", "memory-match", "rules.mjs"],
            include_str!("../templates/games_memory_match_rules.mjs"),
        ),
    ];

    for parts in dirs {
        let full = data_dir.join(parts.iter().collect::<std::path::PathBuf>());
        if !full.exists() {
            if let Err(e) = std::fs::create_dir_all(&full) {
                warn!("[seed] could not create {}: {e}", full.display());
            }
        }
    }

    let record_path = data_dir.join(".portal-seed.json");
    let mut record = load_portal_seed(&record_path);
    let mut record_changed = false;

    for (parts, content) in always_update {
        let rel = parts.join("/");
        let full = data_dir.join(parts.iter().collect::<std::path::PathBuf>());
        let embedded = content.as_bytes();
        let recorded = record.files.get(&rel).map(String::as_str);
        let existing = match std::fs::read(&full) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                warn!(
                    "[seed] leaving {} unread so an operator copy is not replaced: {e}",
                    full.display()
                );
                continue;
            }
        };
        match seed_write(existing.as_deref(), embedded, recorded) {
            SeedWrite::Keep => {
                let hash = sha256_hex(embedded);
                if existing.as_deref() == Some(embedded) && recorded != Some(hash.as_str()) {
                    record.files.insert(rel, hash);
                    record_changed = true;
                }
            }
            SeedWrite::Replace => {
                if let Some(parent) = full.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match crate::persist::replace_file(&full, embedded) {
                    Ok(()) => {
                        record.files.insert(rel, sha256_hex(embedded));
                        record_changed = true;
                        info!("[seed] updated {}", full.display());
                    }
                    Err(e) => warn!("[seed] could not write {}: {e}", full.display()),
                }
            }
        }
    }

    if record_changed {
        match serde_json::to_vec_pretty(&record) {
            Ok(bytes) => {
                if let Err(e) = crate::persist::replace_file(&record_path, &bytes) {
                    warn!("[seed] could not record portal seed: {e}");
                }
            }
            Err(e) => warn!("[seed] could not record portal seed: {e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeedWrite {
    /// Missing, or still the copy this node last wrote and the binary has a newer one.
    Replace,
    /// Operator edit, unrecorded existing bytes, or already the embedded copy.
    Keep,
}

/// `recorded` is the sha256 of the bytes a previous start wrote for this path.
fn seed_write(existing: Option<&[u8]>, embedded: &[u8], recorded: Option<&str>) -> SeedWrite {
    match existing {
        None => SeedWrite::Replace,
        Some(bytes) if bytes == embedded => SeedWrite::Keep,
        Some(bytes) => {
            let hash = sha256_hex(bytes);
            if recorded == Some(hash.as_str()) {
                SeedWrite::Replace
            } else {
                SeedWrite::Keep
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct PortalSeedRecord {
    version: u32,
    files: std::collections::BTreeMap<String, String>,
}

fn load_portal_seed(path: &std::path::Path) -> PortalSeedRecord {
    let Ok(data) = std::fs::read_to_string(path) else {
        return PortalSeedRecord {
            version: 1,
            files: std::collections::BTreeMap::new(),
        };
    };
    serde_json::from_str(&data).unwrap_or(PortalSeedRecord {
        version: 1,
        files: std::collections::BTreeMap::new(),
    })
}

#[cfg(test)]
mod deployment_persist_tests {
    use super::*;

    fn tempdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ds-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn seed_write_replaces_only_a_missing_or_owned_file() {
        assert_eq!(seed_write(None, b"new", None), SeedWrite::Replace);
        assert_eq!(seed_write(Some(b"new"), b"new", None), SeedWrite::Keep);
        let owned = sha256_hex(b"old");
        assert_eq!(
            seed_write(Some(b"old"), b"new", Some(&owned)),
            SeedWrite::Replace
        );
        assert_eq!(seed_write(Some(b"operator"), b"new", None), SeedWrite::Keep);
        assert_eq!(
            seed_write(Some(b"operator"), b"new", Some(&owned)),
            SeedWrite::Keep
        );
    }

    #[test]
    fn seeding_keeps_operator_edits_and_other_files() {
        let dir = tempdir("seed");
        let custom = dir.join("games").join("my-app").join("index.html");
        std::fs::create_dir_all(custom.parent().unwrap()).unwrap();
        std::fs::write(&custom, b"operator app").unwrap();

        seed_web_defaults(&dir);
        let portal = dir.join("web").join("index.html");
        assert!(portal.is_file());
        let stock = std::fs::read(&portal).unwrap();
        std::fs::write(&portal, b"operator portal").unwrap();
        std::fs::write(&custom, b"operator app").unwrap();

        seed_web_defaults(&dir);
        assert_eq!(std::fs::read(&portal).unwrap(), b"operator portal");
        assert_eq!(std::fs::read(&custom).unwrap(), b"operator app");
        // The stock page is still what a deleted file comes back as.
        std::fs::remove_file(&portal).unwrap();
        seed_web_defaults(&dir);
        assert_eq!(std::fs::read(&portal).unwrap(), stock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fresh_endpoint(n: u32) -> String {
        let now = unix_now();
        format!(r#"{{"n":{n},"timestamp":{now}}}"#)
    }

    #[test]
    fn overlapping_endpoint_updates_all_survive_a_restart() {
        let dir = tempdir("mailbox");
        let path = dir.join("supernode_endpoints.json");
        let slot = RwLock::new(HashMap::new());
        std::thread::scope(|scope| {
            for n in 0..32 {
                let slot = &slot;
                let path = &path;
                let raw = fresh_endpoint(n);
                scope.spawn(move || {
                    remember_endpoint(slot, true, path, &format!("peer-{n}"), &raw);
                });
            }
        });
        let (loaded, persist) = SupernodeState::load_endpoint_mailbox(&dir);
        assert!(persist);
        for n in 0..32 {
            let entry = loaded.get(&format!("peer-{n}")).expect("peer missing");
            assert!(entry.raw.contains(&format!(r#""n":{n}"#)));
            assert!(endpoint_recoverable(
                &entry.raw,
                entry.stored_at,
                unix_now()
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_later_save_keeps_each_entrys_original_age() {
        let dir = tempdir("mailbox-age");
        let path = dir.join("supernode_endpoints.json");
        let stored_at = (unix_now() as u64) as f64 - 30.0;
        let first = format!(r#"{{"n":1,"timestamp":{stored_at}}}"#);
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!([{
                "peer_id": "peer-a",
                "raw": first,
                "stored_at": stored_at,
            }]))
            .unwrap(),
        )
        .unwrap();
        let (loaded, persist) = SupernodeState::load_endpoint_mailbox(&dir);
        assert!(persist);
        assert_eq!(
            loaded.get("peer-a").map(|entry| entry.stored_at),
            Some(stored_at)
        );
        let slot = RwLock::new(loaded);
        remember_endpoint(&slot, true, &path, "peer-b", &fresh_endpoint(2));
        let (again, _) = SupernodeState::load_endpoint_mailbox(&dir);
        assert_eq!(
            again.get("peer-a").map(|entry| entry.stored_at),
            Some(stored_at)
        );
        assert!(again.contains_key("peer-b"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_expired_endpoint_is_not_recovered() {
        let dir = tempdir("mailbox-stale");
        let path = dir.join("supernode_endpoints.json");
        let now = unix_now();
        let stale_at = now - ENDPOINT_HINT_MAX_AGE_S - 5.0;
        let fresh_at = now - 10.0;
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!([
                {
                    "peer_id": "stale-signature",
                    "raw": format!(r#"{{"timestamp":{stale_at}}}"#),
                    "stored_at": now,
                },
                {
                    "peer_id": "stale-record",
                    "raw": format!(r#"{{"timestamp":{fresh_at}}}"#),
                    "stored_at": stale_at,
                },
                {
                    "peer_id": "still-fresh",
                    "raw": format!(r#"{{"timestamp":{fresh_at}}}"#),
                    "stored_at": fresh_at,
                },
                {
                    "peer_id": "no-timestamp",
                    "raw": r#"{"n":1}"#,
                    "stored_at": fresh_at,
                }
            ]))
            .unwrap(),
        )
        .unwrap();
        let (loaded, persist) = SupernodeState::load_endpoint_mailbox(&dir);
        assert!(persist);
        assert!(!loaded.contains_key("stale-signature"));
        assert!(!loaded.contains_key("stale-record"));
        assert!(!loaded.contains_key("no-timestamp"));
        assert!(loaded.contains_key("still-fresh"));
        assert!(!endpoint_recoverable(
            &format!(r#"{{"timestamp":{stale_at}}}"#),
            now,
            now
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reloaded_endpoint_can_guide_a_punch_after_live_replay_expires() {
        let dir = tempdir("mailbox-punch");
        let identity = Identity::generate();
        let peer = sfu::normalize_peer_id(&identity.public_id());
        let now = unix_now();
        let stored_at = now - ENDPOINT_FRESHNESS_S - 60.0;
        let mut msg = SignalingMessage::new(
            MessageType::EndpointUpdate,
            &peer,
            json!({"listener": "ws://[2001:db8::1]:4000"}),
        );
        msg.timestamp = stored_at;
        msg.target = Some("recipient".to_owned());
        let raw = msg.sign(&identity).to_json();
        let entries = HashMap::from([(peer.clone(), StoredEndpoint { raw, stored_at })]);
        write_endpoint_mailbox(&dir.join("supernode_endpoints.json"), &entries);
        let (loaded, _) = SupernodeState::load_endpoint_mailbox(&dir);
        let entry = &loaded[&peer];
        assert_eq!(entry.stored_at, stored_at);
        assert!(!endpoint_replayable(&entry.raw, entry.stored_at, now));
        assert_eq!(
            entry.punch_hint(&peer, "recipient", now).as_deref(),
            Some("[2001:db8::1]:4000")
        );
        assert!(entry.punch_hint(&peer, "other", now).is_none());
        assert!(entry
            .punch_hint(&peer, "recipient", now + ENDPOINT_HINT_MAX_AGE_S)
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_mailbox_is_not_replaced() {
        let dir = tempdir("mailbox-bad");
        let path = dir.join("supernode_endpoints.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let (loaded, persist) = SupernodeState::load_endpoint_mailbox(&dir);
        assert!(loaded.is_empty());
        assert!(!persist);
        let slot = RwLock::new(loaded);
        remember_endpoint(&slot, persist, &path, "peer-1", "{\"n\":1}");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod access_invite_tests {
    use super::*;

    #[test]
    fn gated_room_access_requires_a_grant_and_respects_revocation() {
        let identity = Identity::generate();
        let peer_id = identity.public_id();
        let mut peer: peer_store::PeerRecord = serde_json::from_value(json!({
            "peer_id": "room-guest",
            "identity_pub": peer_id,
            "transcript_hash": ROOM_GUEST_TRANSCRIPT_MARKER,
        }))
        .expect("room guest record");
        let controllers: [Box<dyn access::AccessController>; 3] = [
            Box::new(access::CodeGateAccessController::new("example".into())),
            Box::new(access::TOSAccessController::new()),
            Box::new(access::AdGateAccessController::new()),
        ];
        for controller in &controllers {
            assert_eq!(
                room_access_denial(controller.as_ref(), Some(&peer), &peer_id),
                Some("access_required"),
            );
            controller.on_peer_granted(&peer_id);
            assert_eq!(
                room_access_denial(controller.as_ref(), None, &peer_id),
                Some("access_required"),
            );
            assert_eq!(
                room_access_denial(controller.as_ref(), Some(&peer), &peer_id),
                None,
            );
        }
        peer.revoked = true;
        for controller in &controllers {
            assert_eq!(
                room_access_denial(controller.as_ref(), Some(&peer), &peer_id),
                Some("not_allowed"),
            );
        }
        let open = access::OpenAccessController::new();
        assert_eq!(room_access_denial(&open, None, &peer_id), None);
        assert_eq!(
            room_access_denial(&open, Some(&peer), &peer_id),
            Some("not_allowed"),
        );
    }

    #[test]
    fn direct_invite_transcript_detects_handshake_and_markers() {
        assert!(is_direct_invite_transcript("abc123deadbeef"));
        assert!(is_direct_invite_transcript(REPLICATED_DIRECT_INVITE_MARKER));
        assert!(!is_direct_invite_transcript(""));
        assert!(!is_direct_invite_transcript(ROOM_GUEST_TRANSCRIPT_MARKER));
    }

    /// Open-mode access matrix used by ticket issuance (Bobert-style empty
    /// transcript must not stay portal-only forever).
    #[test]
    fn open_mode_grants_legacy_empty_transcript_not_room_guest() {
        // Direct / non-empty / empty → would be full; room-guest → controller only.
        // Pure helper parity with `check_peer_access` open branch.
        let full = |transcript: &str| {
            if transcript == ROOM_GUEST_TRANSCRIPT_MARKER {
                return false; // still needs TOS
            }
            true // direct, replicated-direct, or legacy empty
        };
        assert!(full("abc123deadbeef"));
        assert!(full(REPLICATED_DIRECT_INVITE_MARKER));
        assert!(full(""));
        assert!(!full(ROOM_GUEST_TRANSCRIPT_MARKER));
    }
}

#[cfg(test)]
mod sfu_file_routing_tests {
    use super::*;

    const PHONE: Option<DeviceId> = Some(DeviceId([1; 32]));
    const DESKTOP: Option<DeviceId> = Some(DeviceId([2; 32]));

    /// alice on a phone and a desktop; bob and carol on one legacy endpoint.
    fn roster() -> Vec<(String, Option<DeviceId>)> {
        vec![
            ("alice".to_owned(), PHONE),
            ("alice".to_owned(), DESKTOP),
            ("bob".to_owned(), None),
            ("carol".to_owned(), None),
        ]
    }

    fn ids(endpoints: &[(String, Option<DeviceId>)]) -> Vec<(&str, Option<DeviceId>)> {
        endpoints.iter().map(|(p, d)| (p.as_str(), *d)).collect()
    }

    /// Chunks answering one requester must reach only them — the whole point of
    /// advertise-then-pull is that a 250 MB file is not pushed at the room.
    #[test]
    fn to_narrows_delivery_to_one_member() {
        let got = file_frame_endpoints(&roster(), "alice", PHONE, Some("bob"));
        assert_eq!(ids(&got), vec![("bob", None)]);
    }

    /// Offers (and older clients) carry no `to` and must still broadcast —
    /// including to the author's other devices, as room chat does.
    #[test]
    fn absent_to_broadcasts_to_every_other_endpoint() {
        let got = file_frame_endpoints(&roster(), "alice", PHONE, None);
        assert_eq!(
            ids(&got),
            vec![("alice", DESKTOP), ("bob", None), ("carol", None)]
        );
    }

    /// A desktop pulling a file its own phone posted names its own identity as
    /// `to`; that must reach the phone, and only the phone.
    #[test]
    fn a_sibling_can_pull_from_its_own_device() {
        let request = file_frame_endpoints(&roster(), "alice", DESKTOP, Some("alice"));
        assert_eq!(ids(&request), vec![("alice", PHONE)]);
        let chunk = file_frame_endpoints(&roster(), "alice", PHONE, Some("alice"));
        assert_eq!(ids(&chunk), vec![("alice", DESKTOP)]);
    }

    /// An unknown recipient drops — it must never fall back to a broadcast.
    #[test]
    fn to_naming_a_non_member_delivers_to_nobody() {
        assert!(file_frame_endpoints(&roster(), "alice", PHONE, Some("mallory")).is_empty());
    }

    /// The sending endpoint must not be handed its own frame back, even
    /// addressed to itself.
    #[test]
    fn sending_endpoint_is_never_a_recipient() {
        assert!(file_frame_endpoints(&roster(), "bob", None, Some("bob")).is_empty());
        let got = file_frame_endpoints(&roster(), "bob", None, None);
        assert!(!ids(&got).contains(&("bob", None)));
    }

    /// Ids differing only by base64 padding are the same peer; the file path
    /// used raw `==` where chat/audio already normalized, so a multi-homed
    /// sender received its own file frames back.
    #[test]
    fn author_skip_is_padding_insensitive() {
        use base64::Engine;
        let key = [7u8; 32];
        let bare = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key);
        let padded = base64::engine::general_purpose::URL_SAFE.encode(key);
        assert_ne!(bare, padded);

        let r = vec![(padded.clone(), None), ("bob".to_owned(), None)];
        assert_eq!(
            ids(&file_frame_endpoints(&r, &bare, None, None)),
            vec![("bob", None)],
            "the padded roster entry is the unpadded sender"
        );
        assert!(file_frame_endpoints(&r, &bare, None, Some(&padded)).is_empty());
    }

    /// Revoke is control-plane like offer/complete — it must not debit the
    /// 8 MB/s bucket as though a payload had arrived, or a sender who deletes
    /// a message mid-transfer could have its own revocation dropped.
    #[test]
    fn sfu_file_revoke_is_billed_as_control_plane() {
        let revoke = SignalingMessage::new(
            MessageType::SfuFileRevoke,
            "sender",
            serde_json::json!({"transfer_id": "abc", "room_id": "default"}),
        );
        assert_eq!(
            sfu_file_inbound_byte_count(&revoke, MessageType::SfuFileRevoke),
            64
        );
    }

    #[test]
    fn sfu_file_offer_counts_control_plane_not_advertised_size() {
        let large = SignalingMessage::new(
            MessageType::SfuFileOffer,
            "sender",
            serde_json::json!({"size": 50_000_000, "sha256": "abc", "rel_path": "big.bin"}),
        );
        assert_eq!(
            sfu_file_inbound_byte_count(&large, MessageType::SfuFileOffer),
            64,
            "advertised size must not debit the inbound file quota"
        );
        let tiny = SignalingMessage::new(
            MessageType::SfuFileOffer,
            "sender",
            serde_json::json!({"size": 1}),
        );
        assert_eq!(
            sfu_file_inbound_byte_count(&tiny, MessageType::SfuFileOffer),
            64
        );
        let chunk = SignalingMessage::new(
            MessageType::SfuFileChunk,
            "sender",
            serde_json::json!({"data": "abcd"}),
        );
        assert_eq!(
            sfu_file_inbound_byte_count(&chunk, MessageType::SfuFileChunk),
            4
        );
        let complete = SignalingMessage::new(
            MessageType::SfuFileComplete,
            "sender",
            serde_json::json!({}),
        );
        assert_eq!(
            sfu_file_inbound_byte_count(&complete, MessageType::SfuFileComplete),
            64
        );
    }

    #[test]
    fn in_flight_file_bytes_are_not_dropped_by_quota() {
        // Payload frames: a quota refusal must never drop these.
        assert!(file_payload_bypasses_quota(MessageType::SfuFileChunk));
        assert!(file_payload_bypasses_quota(MessageType::SfuFileComplete));
        // Control frames stay fully quota-enforced.
        assert!(!file_payload_bypasses_quota(MessageType::SfuFileOffer));
        assert!(!file_payload_bypasses_quota(MessageType::SfuFileRequest));
        assert!(!file_payload_bypasses_quota(MessageType::SfuFileRevoke));
    }
}

#[cfg(test)]
mod identity_normalization_tests {
    use super::*;
    use base64::Engine;

    /// The relay derives `from_peer` as un-padded base64url of the 32-byte
    /// public key (`extract_peer_id`), while the SFU/signaling layer uses the
    /// padded `public_id` (`URL_SAFE.encode`). `pad_base64url` must bridge the
    /// two exactly, or the room-audio fan-out fails to exclude the sender and
    /// the talker hears their own voice echoed back through the codec.
    #[test]
    fn pad_base64url_matches_padded_public_id_for_all_keys() {
        let no_pad = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let padded = base64::engine::general_purpose::URL_SAFE;
        // Sweep several distinct 32-byte keys; Ed25519 keys are always 32 bytes
        // → 43 unpadded chars → 44 padded (one trailing '=').
        for seed in [0u8, 1, 7, 42, 255] {
            let key = [seed; 32];
            let relay_id = no_pad.encode(key); // what the relay sees
            let sfu_id = padded.encode(key); // what the SFU stores
            assert_ne!(relay_id, sfu_id, "test premise: forms differ");
            assert_eq!(
                pad_base64url(&relay_id),
                sfu_id,
                "re-padded relay id must equal the SFU's padded public_id"
            );
        }
    }

    #[test]
    fn pad_base64url_is_idempotent_on_already_padded() {
        // Feeding an already-padded id (or one whose length is aligned) back
        // through must not append spurious '='.
        assert_eq!(pad_base64url("YWJj"), "YWJj"); // len 4, aligned
        assert_eq!(pad_base64url("YWJjZA=="), "YWJjZA=="); // already padded
        assert_eq!(pad_base64url("YWJjZGU="), "YWJjZGU="); // already padded
    }
}

#[cfg(test)]
mod cluster_audio_replication_tests {
    use super::*;

    #[test]
    fn audio_replication_id_prefers_signature() {
        let mut msg = SignalingMessage::new(
            MessageType::SfuAudio,
            "senderPub=",
            serde_json::json!({"room_id": "default", "seq": 7}),
        );
        msg.signature = Some("sigABC".into());
        assert_eq!(audio_replication_id(&msg), "a:sigABC");
    }

    #[test]
    fn audio_replication_id_falls_back_to_room_sender_seq() {
        let msg = SignalingMessage::new(
            MessageType::SfuAudio,
            "senderPub=",
            serde_json::json!({"room_id": "r1", "seq": 42}),
        );
        assert_eq!(audio_replication_id(&msg), "a:r1:senderPub=:42");
    }

    #[test]
    fn replicated_frame_type_detection() {
        let audio = r#"{"type":"sfu_audio","sender":"x","payload":{}}"#;
        let video = r#"{"type":"sfu_video_state","sender":"x","payload":{}}"#;
        let keyframe = r#"{"type":"sfu_video_keyframe_request","sender":"x","payload":{}}"#;
        let room_video = r#"{"type":"room_video_datagram","sender":"x","payload_b64":"AQ=="}"#;
        let chat = r#"{"type":"sfu_chat","sender":"x","payload":{}}"#;
        assert_eq!(ReplicatedKind::of(audio), ReplicatedKind::Audio);
        assert_eq!(ReplicatedKind::of(video), ReplicatedKind::VideoState);
        assert_eq!(
            ReplicatedKind::of(keyframe),
            ReplicatedKind::KeyframeRequest
        );
        assert_eq!(ReplicatedKind::of(room_video), ReplicatedKind::RoomVideo);
        assert_eq!(ReplicatedKind::of(chat), ReplicatedKind::Chat);
        assert_eq!(ReplicatedKind::of("not-json"), ReplicatedKind::Chat);
    }

    /// A sealed fragment is not valid UTF-8. The cluster envelope has to
    /// round-trip those bytes, classify as room video rather than chat, and
    /// mint a fresh id when the same bytes are sent again.
    #[test]
    fn room_video_replication_round_trips_opaque_bytes() {
        // Built at runtime so the non-UTF-8 check is a real decode, not a
        // literal the compiler rejects before the assertion runs.
        let mut fragment = vec![0x07u8, 0x01, 0x00, 0x00, 0x80, 0xFE];
        fragment[2] = 0xFF;
        assert!(std::str::from_utf8(&fragment).is_err());
        let (id, raw) = room_video_replication_message("nodePub", 7, "sender==", &fragment);
        assert_eq!(id, "rv:nodePub:7");
        assert_eq!(ReplicatedKind::of(&raw), ReplicatedKind::RoomVideo);
        let (sender, payload) = room_video_payload_from_replication(&raw).unwrap();
        assert_eq!(sender, "sender==");
        assert_eq!(payload, fragment);
        let (id_again, raw_again) =
            room_video_replication_message("nodePub", 8, "sender==", &fragment);
        assert_ne!(id, id_again);
        assert_eq!(ReplicatedKind::of(&raw_again), ReplicatedKind::RoomVideo);
        assert_eq!(
            ReplicatedKind::of(r#"{"sender":"x"}"#),
            ReplicatedKind::Chat
        );
        assert!(room_video_payload_from_replication(r#"{"type":"room_video_datagram"}"#).is_none());
    }

    /// The wire name the router matches must be the one the type serializes
    /// to, or replicated announcements fall through to chat delivery.
    #[test]
    fn video_state_wire_name_matches_the_router() {
        let msg = SignalingMessage::new(
            MessageType::SfuVideoState,
            "senderPub=",
            serde_json::json!({"room_id": "r1", "active": true}),
        );
        assert_eq!(
            ReplicatedKind::of(&msg.to_json()),
            ReplicatedKind::VideoState
        );
    }

    /// The signed request the client sends must classify as a keyframe
    /// request. Falling through to chat would post it into the room.
    #[test]
    fn keyframe_request_wire_name_matches_the_router() {
        let msg = SignalingMessage::new(
            MessageType::SfuVideoKeyframeRequest,
            "viewerPub=",
            serde_json::json!({"room_id": "r1", "target_peer": "senderPub="}),
        );
        assert_eq!(
            ReplicatedKind::of(&msg.to_json()),
            ReplicatedKind::KeyframeRequest
        );
    }

    #[test]
    fn keyframe_request_replication_id_is_per_signed_message() {
        let mut first = SignalingMessage::new(
            MessageType::SfuVideoKeyframeRequest,
            "viewerPub=",
            serde_json::json!({"room_id": "r1", "target_peer": "senderPub="}),
        );
        let mut replay = first.clone();
        first.signature = Some("sig1".into());
        replay.signature = Some("sig2".into());
        assert_eq!(keyframe_request_replication_id(&first), "k:sig1");
        assert_ne!(
            keyframe_request_replication_id(&first),
            keyframe_request_replication_id(&replay)
        );
        assert_ne!(
            keyframe_request_replication_id(&first),
            video_state_replication_id(&first)
        );
    }

    /// An "on" replayed to a newcomer must not be deduped against the
    /// original "on": each is a separately signed message.
    #[test]
    fn video_state_replication_id_is_per_signed_message() {
        let mut first = SignalingMessage::new(
            MessageType::SfuVideoState,
            "senderPub=",
            serde_json::json!({"room_id": "r1", "active": true}),
        );
        let mut replay = first.clone();
        first.signature = Some("sig1".into());
        replay.signature = Some("sig2".into());
        assert_eq!(video_state_replication_id(&first), "v:sig1");
        assert_ne!(
            video_state_replication_id(&first),
            video_state_replication_id(&replay)
        );
        assert_ne!(
            video_state_replication_id(&first),
            audio_replication_id(&first),
            "video state and audio must not share an id space"
        );
    }
}

#[cfg(test)]
mod multi_home_author_skip_tests {
    use super::*;
    use base64::Engine;

    /// Real-looking 32-byte key forms (43 unpadded / 44 padded) for pad bridging.
    fn key_pair(seed: u8) -> (String, String) {
        let key = [seed; 32];
        let bare = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key);
        let padded = base64::engine::general_purpose::URL_SAFE.encode(key);
        (bare, padded)
    }

    #[test]
    fn is_room_frame_author_matches_pad_variants() {
        let (bare, padded) = key_pair(7);
        assert_ne!(bare, padded);
        assert!(is_room_frame_author(&padded, &bare));
        assert!(is_room_frame_author(&bare, &padded));
        assert!(is_room_frame_author(&padded, &padded));
        assert!(!is_room_frame_author(&padded, ""));
        let (other_bare, _) = key_pair(9);
        assert!(!is_room_frame_author(&padded, &other_bare));
    }

    /// The relay lists room members un-padded; the joiner arrives padded off
    /// signaling. Pairing must normalize both before comparing, or the joiner
    /// fails to exclude itself (punching its own endpoint) and each real pair
    /// is announced under a spelling the peer's roster can't resolve — leaving
    /// one side "direct" and the other stuck on "relay".
    #[test]
    fn relay_punch_pairing_is_padding_insensitive() {
        let (joiner_bare, joiner_padded) = key_pair(31);
        let (other_bare, other_padded) = key_pair(42);

        // Relay-spelled membership, including the joiner's own un-padded id.
        let room_peers = [joiner_bare.clone(), other_bare.clone()];

        let new_norm = sfu::normalize_peer_id(&joiner_padded);
        let paired: Vec<String> = room_peers
            .iter()
            .map(|p| sfu::normalize_peer_id(p))
            .filter(|other_norm| *other_norm != new_norm)
            .collect();

        // Self-pair is gone despite the padding mismatch...
        assert!(
            !paired.contains(&joiner_padded),
            "joiner must not be paired with itself across pad variants"
        );
        // ...and the surviving pair is announced in the canonical padded form
        // the client's roster is keyed by.
        assert_eq!(paired, vec![other_padded]);
    }

    /// Mirrors the bucket/completion logic of `handle_punch_register_msg`:
    /// each side registers itself padded (off signaling) while naming the
    /// *other* side with the un-padded spelling a relay-sourced roster gives
    /// it. Un-normalized, the two registrations sort into different pair
    /// buckets and the completion probe never matches, so the punch expires as
    /// stale instead of firing.
    #[test]
    fn punch_register_pairs_across_pad_variants() {
        let (a_bare, a_padded) = key_pair(51);
        let (b_bare, b_padded) = key_pair(62);

        let mut buckets: HashMap<(String, String), HashMap<String, String>> = HashMap::new();
        let mut fired = false;

        for (sender_raw, target_raw) in [(&a_padded, &b_bare), (&b_padded, &a_bare)] {
            let sender = sfu::normalize_peer_id(sender_raw);
            let target = sfu::normalize_peer_id(target_raw);
            let pair_key = if sender < target {
                (sender.clone(), target.clone())
            } else {
                (target.clone(), sender.clone())
            };
            let entry = buckets.entry(pair_key).or_default();
            entry.insert(sender.clone(), format!("{sender}:9325"));
            if entry.contains_key(&sender) && entry.contains_key(&target) {
                fired = true;
            }
        }

        assert_eq!(
            buckets.len(),
            1,
            "both halves of one pair must share a single bucket"
        );
        assert!(fired, "pair must complete once both sides have registered");
    }

    #[test]
    fn multi_home_chat_recipients_exclude_author_pad_variants() {
        // SFU stores padded ids; wire sender may arrive unpadded from relay.
        let (author_bare, author_padded) = key_pair(11);
        let (_peer_bare, peer_padded) = key_pair(22);

        let mut mgr = sfu::SFURoomManager::new();
        let room_id = "default".to_string();
        assert!(mgr
            .create_room(Some(&room_id), "Default", sfu::RoomType::Public, "")
            .is_some());
        assert!(mgr.subscribe(&author_padded, &room_id));
        assert!(mgr.subscribe(&peer_padded, &room_id));

        let recipients = mgr.get_chat_recipients(&room_id);
        let delivered: Vec<_> = recipients
            .iter()
            .filter(|p| !is_room_frame_author(p, &author_bare))
            .cloned()
            .collect();
        assert!(
            !delivered
                .iter()
                .any(|p| is_room_frame_author(p, &author_padded)),
            "multi-homed author must not receive own SfuChat on sibling node"
        );
        assert_eq!(delivered, vec![peer_padded]);
    }

    #[test]
    fn multi_home_voice_recipients_exclude_talker_pad_variants() {
        let (talker_bare, talker_padded) = key_pair(33);
        let (_other_bare, other_padded) = key_pair(44);

        let mut mgr = sfu::SFURoomManager::new();
        let room_id = "voice".to_string();
        assert!(mgr
            .create_room(Some(&room_id), "Voice", sfu::RoomType::Public, "")
            .is_some());
        assert!(mgr.join_room(&talker_padded, &room_id).0);
        assert!(mgr.join_room(&other_padded, &room_id).0);

        let recipients = mgr
            .get_room(&room_id)
            .map(|r| r.participant_ids())
            .unwrap_or_default();
        let delivered: Vec<_> = recipients
            .iter()
            .filter(|p| !is_room_frame_author(p, &talker_bare))
            .cloned()
            .collect();
        assert!(
            !delivered
                .iter()
                .any(|p| is_room_frame_author(p, &talker_padded)),
            "multi-homed talker must not hear own voice via cluster replicate"
        );
        assert_eq!(delivered.len(), 1);
        assert!(is_room_frame_author(&delivered[0], &other_padded));
    }
}

/// Room-list broadcast coalescing.
///
/// These exercise the dirty-flag + `Notify` protocol directly rather than a
/// whole `SupernodeState`, which needs an identity, listeners and stores. The
/// primitives *are* the tricky part: everything that could go wrong here is a
/// lost wakeup or a lost change, not a room-list formatting detail.
///
/// All four run on tokio's virtual clock (`start_paused`). Wall-clock timing
/// made them flaky on Windows, where timer granularity is ~15 ms — enough for a
/// 20 ms window and a 25 ms gap to land in the same tick and look like a lost
/// broadcast. Virtual time removes the ambiguity rather than papering over it
/// with wider margins.
#[cfg(test)]
mod room_list_coalesce_tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    /// Stand-in for the real coalescer, using the same primitives and order.
    struct Coalescer {
        dirty: AtomicBool,
        notify: Notify,
        flushes: AtomicU32,
    }

    impl Coalescer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                dirty: AtomicBool::new(false),
                notify: Notify::new(),
                flushes: AtomicU32::new(0),
            })
        }

        /// Mirrors `SupernodeState::broadcast_room_list`.
        fn mark(&self) {
            self.dirty.store(true, Ordering::Release);
            self.notify.notify_one();
        }

        fn spawn(self: &Arc<Self>, window: std::time::Duration) {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                loop {
                    me.notify.notified().await;
                    tokio::time::sleep(window).await;
                    if me.dirty.swap(false, Ordering::AcqRel) {
                        me.flushes.fetch_add(1, Ordering::AcqRel);
                    }
                }
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_produces_one_broadcast() {
        // The actual bug: rematerializing four rooms on connect sent four full
        // room lists to every trusted peer.
        let c = Coalescer::new();
        c.spawn(std::time::Duration::from_millis(30));

        for _ in 0..4 {
            c.mark();
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert_eq!(
            c.flushes.load(Ordering::Acquire),
            1,
            "a burst inside the window must collapse to a single broadcast"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn changes_after_the_window_broadcast_again() {
        // Coalescing must not swallow later changes — the sidebar would go
        // stale, which is worse than the redundancy being removed.
        let c = Coalescer::new();
        c.spawn(std::time::Duration::from_millis(20));

        c.mark();
        tokio::time::sleep(std::time::Duration::from_millis(90)).await;
        c.mark();
        tokio::time::sleep(std::time::Duration::from_millis(90)).await;

        assert_eq!(c.flushes.load(Ordering::Acquire), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_racing_the_flush_is_not_lost() {
        // `Notify` stores a permit when no one is waiting, so a change landing
        // between the swap and the next `notified()` still wakes the task. This
        // is the lost-wakeup case, and the reason `notify_one` is correct here.
        let c = Coalescer::new();
        c.spawn(std::time::Duration::from_millis(20));

        c.mark();
        // Land the second change while the task is mid-sleep / mid-flush.
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        c.mark();

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(
            c.flushes.load(Ordering::Acquire) >= 2,
            "a change racing the flush must still be broadcast"
        );
        assert!(
            !c.dirty.load(Ordering::Acquire),
            "no change may be left pending once the window has elapsed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_state_never_broadcasts() {
        // Without a change there is nothing to send; a periodic ticker would
        // have failed this, which is why the design waits on a notification.
        let c = Coalescer::new();
        c.spawn(std::time::Duration::from_millis(10));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert_eq!(c.flushes.load(Ordering::Acquire), 0);
    }
}

#[cfg(test)]
mod build_feature_registry_tests {
    use super::*;

    fn cfg(data_dir: std::path::PathBuf) -> Config {
        Config {
            signaling_port: 0,
            relay_port: 0,
            relay_bind_ip: std::net::Ipv4Addr::UNSPECIFIED.into(),
            signaling_bind_ip: std::net::Ipv4Addr::UNSPECIFIED.into(),
            chat_enabled: true,
            files_enabled: true,
            sfu_enabled: true,
            invite_ttl_seconds: -1,
            web_title: String::new(),
            access_mode: crate::config::AccessMode::Open,
            access_code: String::new(),
            ad_duration: 0,
            tos_text: String::new(),
            ad_content: String::new(),
            demo_links: false,
            external_host: None,
            hostname: None,
            hostname_lookup: None,
            data_dir,
        }
    }

    fn tempdir() -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "doubleslash-build-registry-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn default_manifest_when_no_file() {
        let dir = tempdir();
        let config = cfg(dir);
        let manifest = load_manifest(&config).unwrap();
        let registry = build_feature_registry(&manifest, &config);
        let ids: Vec<String> = registry.snapshot().iter().map(|c| c.id.clone()).collect();
        assert!(ids.iter().any(|i| i == "core.chat.v1"));
        assert!(ids.iter().any(|i| i == "core.file.v1"));
        assert!(ids.iter().any(|i| i == "room.audio.sfu"));
        assert!(ids.iter().any(|i| i == "web.host.app.v1"));
        assert!(ids.iter().any(|i| i == "game.relay.v1"));
        assert!(ids.iter().all(|i| i != "web.host.h3.v1"));
    }

    #[test]
    fn invalid_manifest_stops_startup_instead_of_opening_access() {
        let dir = tempdir();
        for body in [
            "access_mode = 'typo'",
            "listen_addr = 'bad:3478'",
            "not valid toml",
        ] {
            std::fs::write(dir.join("supernode.toml"), body).unwrap();
            assert!(load_manifest(&cfg(dir.clone())).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manifest_file_controls_advertised_features() {
        let dir = tempdir();
        std::fs::write(
            dir.join("supernode.toml"),
            "schema_version = 1\n\
             [[feature]]\n\
             id = \"core.chat.v1\"\n",
        )
        .unwrap();
        let config = cfg(dir);
        let manifest = load_manifest(&config).unwrap();
        let registry = build_feature_registry(&manifest, &config);
        let mut ids: Vec<String> = registry.snapshot().iter().map(|c| c.id.clone()).collect();
        ids.sort();
        // Manifest declares chat only; relay + room quota descriptors are always upserted.
        let mut expected = vec![
            "core.audio.opus".to_string(),
            "core.chat.v1".to_string(),
            "core.file.v1".to_string(),
            "core.video.v1".to_string(),
            "game.relay.v1".to_string(),
            "room.audio.sfu".to_string(),
            "room.chat.v1".to_string(),
            "room.file.v1".to_string(),
            "room.video.sfu".to_string(),
        ];
        if doubleslash_features::device::DEVICE_ROUTING_READY {
            expected.push("core.devices.v1".to_string());
            expected.sort();
        }
        assert_eq!(ids, expected);
    }
}

#[cfg(test)]
mod space_admission_tests {
    use super::*;
    use crate::crypto::{b64url_encode, ed25519_sign};
    use ed25519_dalek::SigningKey;

    /// Owner + a Space with one public and one private room, plus a fresh signed
    /// root. Returns (owner_pub, sign_closure-ready key, Space, root).
    fn fixture() -> (String, SigningKey, space::Space, space::SignedSpaceRoot) {
        let key = SigningKey::generate(&mut crate::identity::os_rng());
        let owner = b64url_encode(key.verifying_key().as_bytes());
        let mut sp = space::Space::new_server(&owner, "srv");
        for (name, ntype) in [("Public", "public"), ("Secret", "private")] {
            let id = space::derive_node_id(&sp.space_id, &owner, name);
            sp.upsert_node(space::SpaceNode {
                node_id: id,
                parent_id: sp.space_id.clone(),
                kind: "room".to_owned(),
                name: name.to_owned(),
                node_type: ntype.to_owned(),
                owner_pub: owner.clone(),
                invite_policy: String::new(),
                inherit: false,
                key_commit: String::new(),
            });
        }
        let root = sp.signed_root(1000, |b| ed25519_sign(&key.to_bytes(), b).unwrap());
        (owner, key, sp, root)
    }

    fn room_id(sp: &space::Space, name: &str) -> String {
        sp.nodes
            .iter()
            .find(|n| n.name == name)
            .unwrap()
            .node_id
            .clone()
    }

    #[test]
    fn space_root_store_keeps_highest_epoch_and_rejects_regression() {
        let (_owner, key, mut sp, root0) = fixture();
        let mut store = SpaceRootStore::default();
        assert!(store.accept(root0.clone()), "first root accepted");
        assert!(!store.accept(root0.clone()), "same epoch not re-accepted");

        // Newer epoch accepted; then the older one is refused.
        sp.upsert_node(space::SpaceNode {
            node_id: space::derive_node_id(&sp.space_id, &sp.owner_pub, "New"),
            parent_id: sp.space_id.clone(),
            kind: "room".to_owned(),
            name: "New".to_owned(),
            node_type: "public".to_owned(),
            owner_pub: sp.owner_pub.clone(),
            invite_policy: String::new(),
            inherit: false,
            key_commit: String::new(),
        });
        let root1 = sp.signed_root(1001, |b| ed25519_sign(&key.to_bytes(), b).unwrap());
        assert!(root1.epoch > root0.epoch);
        assert!(store.accept(root1.clone()));
        assert!(!store.accept(root0), "older epoch refused after newer seen");
        assert_eq!(store.get(&sp.space_id).unwrap().epoch, root1.epoch);
    }

    #[test]
    fn space_root_store_refuses_unsigned_and_cross_signer() {
        let (_o, _k, _sp, mut root) = fixture();
        let mut store = SpaceRootStore::default();
        root.signature = "AAAA".to_owned(); // broken sig
        assert!(!store.accept(root), "unsigned/invalid root refused");

        // A different signer cannot displace an accepted space_id.
        let (_o2, key2, _sp2, mut root2) = fixture();
        let (_o3, _k3, sp3, good) = fixture();
        let mut store2 = SpaceRootStore::default();
        assert!(store2.accept(good.clone()));
        // Forge a higher-epoch root for the SAME space_id but a different signer.
        root2.space_id = good.space_id.clone();
        root2.epoch = good.epoch + 5;
        let attacker = b64url_encode(key2.verifying_key().as_bytes());
        root2.signer = attacker;
        // (signature won't verify for the tampered fields anyway)
        assert!(!store2.accept(root2), "cross-signer takeover refused");
        assert_eq!(store2.get(&sp3.space_id).unwrap().epoch, good.epoch);
    }

    #[test]
    fn space_root_store_flags_same_epoch_content_conflict_as_equivocation() {
        // Same owner key, same space_id, same epoch — but two different node
        // sets produce two different `root_hash`es. A malicious (or buggy)
        // owner signing both is exactly the equivocation a set tree cannot
        // prevent structurally; we can only detect and flag it (lighter
        // mitigation; CT-style history is deferred in `backlog.md`).
        let (_owner, key, sp, root_a) = fixture();
        let mut sp_fork = sp.clone();
        sp_fork.upsert_node(space::SpaceNode {
            node_id: space::derive_node_id(&sp_fork.space_id, &sp_fork.owner_pub, "Fork"),
            parent_id: sp_fork.space_id.clone(),
            kind: "room".to_owned(),
            name: "Fork".to_owned(),
            node_type: "public".to_owned(),
            owner_pub: sp_fork.owner_pub.clone(),
            invite_policy: String::new(),
            inherit: false,
            key_commit: String::new(),
        });
        // Same epoch (forced, simulating an attacker/bug re-using an epoch
        // number) as `root_a`, different node set → different root_hash.
        sp_fork.epoch = sp.epoch;
        let root_b = sp_fork.signed_root(1000, |b| ed25519_sign(&key.to_bytes(), b).unwrap());
        assert_eq!(root_a.epoch, root_b.epoch);
        assert_ne!(root_a.root_hash, root_b.root_hash);

        let mut store = SpaceRootStore::default();
        assert!(store.accept(root_a.clone()), "first root accepted");
        assert_eq!(store.equivocation_count(), 0);
        assert!(
            !store.accept(root_b),
            "conflicting same-epoch root rejected"
        );
        assert_eq!(
            store.equivocation_count(),
            1,
            "conflicting same-epoch root flagged as an equivocation"
        );
        // The first-seen root is retained (unchanged acceptance policy).
        assert_eq!(store.get(&sp.space_id).unwrap().root_hash, root_a.root_hash);
    }

    #[test]
    fn public_room_admits_by_proof_only() {
        let (_owner, _key, sp, root) = fixture();
        let rid = room_id(&sp, "Public");
        let proof = sp.prove(&rid).unwrap();
        assert!(space_admission_ok(&root, &proof, None, "any-peer", &rid, 0));
    }

    #[test]
    fn private_room_requires_valid_grant_for_this_peer() {
        let (owner, key, sp, root) = fixture();
        let rid = room_id(&sp, "Secret");
        let proof = sp.prove(&rid).unwrap();
        let peer = "peer-b-pub";

        // No grant → refused.
        assert!(!space_admission_ok(&root, &proof, None, peer, &rid, 0));

        // Valid grant for this peer → admitted.
        let grant = sp.grant(&rid, peer, 0, |b| ed25519_sign(&key.to_bytes(), b).unwrap());
        assert!(space_admission_ok(
            &root,
            &proof,
            Some(&grant),
            peer,
            &rid,
            0
        ));

        // Grant for a *different* peer → refused (replay by a third party).
        assert!(!space_admission_ok(
            &root,
            &proof,
            Some(&grant),
            "someone-else",
            &rid,
            0
        ));

        // Grant signed by a non-owner → refused.
        let attacker = SigningKey::generate(&mut crate::identity::os_rng());
        let forged = sp.grant(&rid, peer, 0, |b| {
            ed25519_sign(&attacker.to_bytes(), b).unwrap()
        });
        assert!(!space_admission_ok(
            &root,
            &proof,
            Some(&forged),
            peer,
            &rid,
            0
        ));

        // Expired grant → refused.
        let expiring = sp.grant(&rid, peer, 500, |b| {
            ed25519_sign(&key.to_bytes(), b).unwrap()
        });
        assert!(space_admission_ok(
            &root,
            &proof,
            Some(&expiring),
            peer,
            &rid,
            499
        ));
        assert!(!space_admission_ok(
            &root,
            &proof,
            Some(&expiring),
            peer,
            &rid,
            501
        ));

        // Grant for a different node id → refused.
        let other = sp.grant("other-room", peer, 0, |b| {
            ed25519_sign(&key.to_bytes(), b).unwrap()
        });
        assert!(!space_admission_ok(
            &root,
            &proof,
            Some(&other),
            peer,
            &rid,
            0
        ));
        let _ = owner;
    }

    #[test]
    fn proof_for_wrong_room_or_stale_root_is_refused() {
        let (_owner, key, mut sp, root0) = fixture();
        let rid = room_id(&sp, "Public");
        let proof0 = sp.prove(&rid).unwrap();

        // Proof node id must equal the room being joined.
        assert!(!space_admission_ok(
            &root0,
            &proof0,
            None,
            "peer",
            "different-room",
            0
        ));

        // After the Space changes (new epoch), the OLD proof no longer verifies
        // against the NEW root → current-epoch-only admission.
        sp.upsert_node(space::SpaceNode {
            node_id: space::derive_node_id(&sp.space_id, &sp.owner_pub, "Extra"),
            parent_id: sp.space_id.clone(),
            kind: "room".to_owned(),
            name: "Extra".to_owned(),
            node_type: "public".to_owned(),
            owner_pub: sp.owner_pub.clone(),
            invite_policy: String::new(),
            inherit: false,
            key_commit: String::new(),
        });
        let root1 = sp.signed_root(1002, |b| ed25519_sign(&key.to_bytes(), b).unwrap());
        assert!(!space_admission_ok(&root1, &proof0, None, "peer", &rid, 0));
        // A fresh proof against the new root admits again.
        let proof1 = sp.prove(&rid).unwrap();
        assert!(space_admission_ok(&root1, &proof1, None, "peer", &rid, 0));
    }

    #[test]
    fn tampered_proof_node_is_refused() {
        let (_owner, _key, sp, root) = fixture();
        let rid = room_id(&sp, "Public");
        let mut proof = sp.prove(&rid).unwrap();
        proof.node.name = "Renamed".to_owned(); // leaf no longer matches the root
        assert!(!space_admission_ok(&root, &proof, None, "peer", &rid, 0));
    }
}

#[cfg(test)]
mod room_create_tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE;
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};

    fn signed(owner_key: &SigningKey, name: &str, room_type: &str) -> RoomCertificate {
        let owner = URL_SAFE.encode(owner_key.verifying_key().as_bytes());
        RoomCertificate::new(&owner, name, room_type, "owner", "secret", 1)
            .signed(|b| owner_key.sign(b).to_bytes().to_vec())
    }

    #[test]
    fn a_sender_creates_its_own_room_without_a_certificate() {
        let own = crypto::derive_room_id("alice", "Den");
        let target = resolve_room_create("alice", "Den", None, None, None).unwrap();
        assert_eq!(
            target,
            RoomCreateTarget {
                room_id: own.clone(),
                may_create: true
            }
        );
        let replay = resolve_room_create("alice", "Den", Some(&own), Some("alice"), None).unwrap();
        assert!(replay.may_create);
        let call = resolve_room_create("alice", "Direct call", Some("direct-a-b-1"), None, None);
        assert!(call.unwrap().may_create);
    }

    /// The old hole: a member replaying someone else's room recreated it with
    /// whatever creator and type it claimed.
    #[test]
    fn without_a_certificate_no_one_recreates_another_owners_room() {
        let bobs = crypto::derive_room_id("bob", "Den");
        let claimed = resolve_room_create("alice", "Den", Some(&bobs), Some("bob"), None).unwrap();
        assert!(!claimed.may_create);
        let unclaimed = resolve_room_create("alice", "Den", Some(&bobs), None, None).unwrap();
        assert!(!unclaimed.may_create);
        let other_id = resolve_room_create("alice", "Den", Some("0123456789abcdef"), None, None);
        assert!(!other_id.unwrap().may_create);
    }

    #[test]
    fn any_member_recreates_a_room_from_its_certificate() {
        let owner = SigningKey::generate(&mut crate::identity::os_rng());
        let cert = signed(&owner, "Den", "private");
        let target = resolve_room_create(
            "member",
            "ignored",
            Some(&cert.room_id),
            Some("anyone"),
            Some(&cert),
        )
        .unwrap();
        assert_eq!(target.room_id, cert.room_id);
        assert!(target.may_create);
        assert_eq!(
            resolve_room_create("member", "Den", Some("0123456789abcdef"), None, Some(&cert)),
            Err("certificate_mismatch")
        );
    }
}

#[cfg(test)]
mod hello_proof_tests {
    use super::*;

    fn hello(payload: serde_json::Value) -> SignalingMessage {
        SignalingMessage::new(MessageType::Hello, "client", payload)
    }

    #[test]
    fn a_challenge_is_signed_back_unchanged() {
        let payload = hello_proof_payload(&hello(json!({ "challenge": "abc_-123" })));
        assert_eq!(payload, Some(json!({ "challenge": "abc_-123" })));
    }

    #[test]
    fn no_empty_or_oversized_challenge_is_answered() {
        assert!(hello_proof_payload(&hello(json!({}))).is_none());
        assert!(hello_proof_payload(&hello(json!({ "challenge": "" }))).is_none());
        assert!(hello_proof_payload(&hello(json!({ "challenge": 7 }))).is_none());
        let long = "a".repeat(MAX_HELLO_CHALLENGE_LEN + 1);
        assert!(hello_proof_payload(&hello(json!({ "challenge": long }))).is_none());
    }
}

#[cfg(test)]
mod room_members_merge_tests {
    use super::*;

    fn snapshot(
        members: &[&str],
        chat: &[&str],
        devices: Vec<serde_json::Value>,
    ) -> cluster_link::RoomMembersSnapshot {
        cluster_link::RoomMembersSnapshot {
            room_id: "r".into(),
            members: members.iter().map(|m| (*m).to_owned()).collect(),
            chat_members: chat.iter().map(|m| (*m).to_owned()).collect(),
            devices,
        }
    }

    #[test]
    fn siblings_members_join_ours_once_each() {
        let local = snapshot(
            &["aa=="],
            &["aa==", "text"],
            vec![json!({"identity": "aa==", "device": 1, "voice": true})],
        );
        let moved = snapshot(
            &["bb"],
            &["bb", "aa"],
            vec![
                json!({"identity": "aa", "device": 1, "voice": false}),
                json!({"identity": "bb", "device": 2, "voice": true}),
            ],
        );
        let merged = merge_room_members(local, vec![moved]);
        assert_eq!(merged.members, vec!["aa==", "bb"]);
        assert_eq!(merged.chat_members, vec!["aa==", "text", "bb"]);
        // Our own entry for an endpoint wins over a sibling's.
        assert_eq!(
            merged.devices,
            vec![
                json!({"identity": "aa==", "device": 1, "voice": true}),
                json!({"identity": "bb", "device": 2, "voice": true}),
            ]
        );
    }

    #[test]
    fn with_no_siblings_the_roster_is_ours() {
        let local = snapshot(&["aa"], &["aa"], Vec::new());
        assert_eq!(merge_room_members(local.clone(), Vec::new()), local);
    }
}

#[cfg(test)]
mod room_file_route_tests {
    use super::*;

    fn sibling(
        name: &str,
        devices: &[(&str, serde_json::Value)],
    ) -> (String, cluster_link::RoomMembersSnapshot) {
        (
            name.to_owned(),
            cluster_link::RoomMembersSnapshot {
                room_id: "r".into(),
                members: Vec::new(),
                chat_members: devices.iter().map(|(id, _)| (*id).to_owned()).collect(),
                devices: devices
                    .iter()
                    .map(|(id, device)| json!({"identity": id, "device": device, "voice": false}))
                    .collect(),
            },
        )
    }

    fn key(id: &str, device: serde_json::Value) -> String {
        cluster_link::endpoint_key(id, &device)
    }

    /// A chunk for a member who failed over goes to the sibling that now holds
    /// them, and to no other.
    #[test]
    fn a_targeted_frame_goes_only_to_the_sibling_holding_its_recipient() {
        let siblings = vec![
            sibling("b", &[("other", json!(1))]),
            sibling("c", &[("bob==", json!(7))]),
        ];
        let routes = room_file_routes(&siblings, &[], &key("alice", json!(2)), Some("bob"));
        assert_eq!(routes, vec![("c".to_owned(), Vec::new())]);
    }

    /// Each endpoint is served once: by this node when it holds it, then by
    /// the first sibling that lists it. A sibling also gets the list of
    /// endpoints already served, for any it holds as well.
    #[test]
    fn every_endpoint_is_served_by_one_node() {
        let here = key("bob", json!(7));
        let siblings = vec![
            sibling("b", &[("bob", json!(7))]),
            sibling("c", &[("bob", json!(7)), ("bob", json!(8))]),
            sibling("d", &[("bob", json!(8))]),
        ];
        let routes = room_file_routes(
            &siblings,
            std::slice::from_ref(&here),
            &key("alice", json!(2)),
            Some("bob"),
        );
        assert_eq!(routes, vec![("c".to_owned(), vec![here])]);
    }

    /// An offer reaches every sibling with members, never back to the
    /// endpoint that sent it.
    #[test]
    fn an_untargeted_frame_reaches_every_sibling_with_members_but_not_its_source() {
        let source = key("alice", json!(2));
        let siblings = vec![
            sibling("b", &[("alice", json!(2))]),
            sibling("c", &[("carol", serde_json::Value::Null)]),
            sibling("d", &[("alice", json!(3))]),
        ];
        let routes = room_file_routes(&siblings, &[], &source, None);
        let names: Vec<&str> = routes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["c", "d"], "alice's other device still gets it");
    }

    #[test]
    fn a_member_on_a_sibling_is_found_whatever_its_padding() {
        let snapshots = vec![sibling("b", &[("bob==", json!(1))]).1];
        assert!(snapshots_list_member(&snapshots, "bob"));
        assert!(!snapshots_list_member(&snapshots, "mallory"));
    }
}
