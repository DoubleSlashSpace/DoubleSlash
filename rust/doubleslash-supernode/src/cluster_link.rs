//! Intra-cluster transport — the supernode↔supernode replication fabric.
//!
//! Each cluster member runs one [`ClusterLink`]: a dedicated QUIC endpoint
//! (separate from the client-facing relay) that
//!
//! * **accepts** links from other members, authenticating the dialer's cert CN
//!   against the cluster roster ([`ClusterMembership::is_peer_member`]);
//! * **dials** every other member's `cluster_addr`, reconnecting with backoff;
//! * exchanges **Ed25519-signed** cluster messages, so a spoofed cert CN can
//!   never forge a subscription update or replicated frame;
//! * maintains a **remote subscription table** (`room_id → members that have
//!   local subscribers`) used to route replication; and
//! * forwards inbound [`ClusterMsgKind::Replicate`] frames to a callback (the
//!   SFU broadcast path consumes them in B.3).
//!
//! Wire framing on each cluster stream is one length-prefixed JSON
//! [`ClusterMsg`] per `[u32 BE len][json]`, matching the supernode's other
//! reliable stream encodings.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use quinn::Endpoint;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::cluster::ClusterMembership;
use crate::identity::Identity;
use crate::relay::{build_quinn_client_config, build_quinn_server_config, extract_peer_id};
use crate::space::SignedSpaceRoot;
use doubleslash_features::room_cert::RoomSecretRotation;

/// Reconnect backoff bounds for dialing a peer member.
const DIAL_BACKOFF_START: Duration = Duration::from_secs(1);
const DIAL_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Bound a single dial attempt so a stalled handshake fails fast and the
/// `DIAL_BACKOFF_*` cadence actually governs retry timing, instead of QUIC's
/// own (much longer) handshake timeout silently stretching every failed
/// attempt. A cold member's `RoomRoster` only reaches its peers once this
/// link comes up, so a slow dial here directly widens the `room_absent`
/// window clients hit right after that member restarts.
const DIAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a member re-advertises its local room subscriptions to peers.
const SUBSCRIPTION_REFRESH: Duration = Duration::from_secs(15);
/// How long a dialed link may hear nothing before it is given up.
///
/// A sibling that stops without closing (a crash, or a node from before it
/// closed its links on shutdown) leaves the link open until this passes, and
/// room frames, members and keys sent into it are lost meanwhile. The relay's
/// 120 s held a failed-over member silent for two minutes. Keep-alives every
/// [`CLUSTER_KEEPALIVE`] keep a quiet link alive; the shorter of the two
/// sides' timeouts applies, so the dialer setting it is enough.
const CLUSTER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CLUSTER_KEEPALIVE: Duration = Duration::from_secs(5);
/// Max accepted cluster frame size (defensive bound).
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// A signed message on a cluster link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterMsg {
    pub kind: ClusterMsgKind,
    /// base64url Ed25519 identity of the sending member.
    pub sender: String,
    /// base64url Ed25519 signature over [`ClusterMsg::signing_bytes`].
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClusterMsgKind {
    /// First frame on a link: announce the cluster id we believe we're in.
    Hello {
        cluster_id: String,
    },
    /// The full set of `room_id`s the sender currently has local subscribers
    /// for. Sent periodically and on change; replaces the sender's prior set.
    Subscriptions {
        rooms: Vec<String>,
    },
    /// A room broadcast to replicate. `raw` is the already-signed, opaque
    /// client message (e.g. an `SfuChat` envelope) verbatim.
    Replicate {
        room_id: String,
        message_id: String,
        raw: String,
    },
    /// The durable (client-owned) rooms the sender hosts that are in use there.
    /// Sent on link-up and periodically so every member can materialize the same
    /// rooms and accept a failed-over join. Idle rooms are left out so they
    /// expire cluster-wide instead of being recreated by each other's rosters. Existence, creator and the room's
    /// certificate only — per-peer private-room ACLs are *not*
    /// cluster-replicated; cold members admit via Space proof, the secret the
    /// certificate commits to, or creator self-admit.
    RoomRoster {
        rooms: Vec<RoomDescriptor>,
    },
    /// A client-authorization grant: trust `identity_pub` (add to the peer store,
    /// relay allow-list, and access grants) so any member accepts the client's
    /// signaling/relay after it fails over. Idempotent.
    PeerAuth {
        identity_pub: String,
        handle: String,
        /// True when the origin node admitted this peer via a **direct supernode
        /// invite handshake** (non-empty transcript). Room-invite guests leave
        /// this false so open-mode TOS still applies after failover.
        #[serde(default)]
        direct_invite: bool,
        /// True when the origin node has already admitted this peer through the
        /// access gate. Without it a grant stayed on whichever member served
        /// the portal, leaving the other members portal-only — so a client
        /// whose room audio landed elsewhere was silently refused.
        #[serde(default)]
        access_granted: bool,
        /// Gate policy that approved `access_granted`: `open`, `tos`, `ad`,
        /// or `code:` plus the hash of the access code. Empty on peers that
        /// predate the field. Receivers apply a code grant only when this
        /// matches their own code.
        #[serde(default)]
        access_policy: String,
    },
    /// Full set of client-authorization grants this member currently holds.
    /// Sent on link-up and periodically so cold / restarted members converge
    /// on the same trusted-client set without re-inviting each peer. Receivers
    /// apply each entry via the same path as a single [`ClusterMsgKind::PeerAuth`].
    PeerAuthRoster {
        peers: Vec<PeerAuthDescriptor>,
    },
    /// Sent once after `Hello` to advertise this node's software version.
    VersionInfo {
        version: String,
        build_id: String,
        source_hash: String,
    },
    /// A verified signed Space root to reconcile (authenticated room-set sync).
    /// Sent on change; receivers keep the highest epoch per `(space_id, signer)`
    /// after re-verifying the owner signature.
    SpaceRoot {
        root: SignedSpaceRoot,
    },
    RoomSecretRotation {
        rotation: RoomSecretRotation,
    },
    /// The sender's own members of one room, sent when they change. Replaces
    /// the sender's earlier snapshot of that room; an empty one removes it.
    RoomMembers {
        room: RoomMembersSnapshot,
    },
    /// Every room the sender has members in. Sent on link-up and periodically;
    /// replaces all of the sender's earlier snapshots, so a room left out is
    /// one it no longer has anyone in.
    RoomMembersRoster {
        rooms: Vec<RoomMembersSnapshot>,
    },
    /// A room file frame (`SfuFileOffer`, `SfuFileRequest`, `SfuFileRevoke`,
    /// `SfuFileChunk`, `SfuFileComplete`) for the receiving node's own members
    /// of the room. `raw` is the signed client message verbatim. The receiver
    /// delivers it as the origin would, skips the endpoints named in `skip`
    /// (already served elsewhere), and never sends it on.
    ///
    /// Its own kind rather than `Replicate`: a node that predates it skips an
    /// unknown kind, where an unknown `Replicate` type is delivered as room
    /// chat, which would hand a file chunk to everyone in the room.
    RoomFile {
        room_id: String,
        message_id: String,
        raw: String,
        #[serde(default)]
        skip: Vec<String>,
    },
}

/// A room file frame from a sibling, for this node's own members.
#[derive(Debug, Clone)]
pub struct RoomFileFrame {
    pub room_id: String,
    pub message_id: String,
    pub raw: String,
    /// [`endpoint_key`]s of the endpoints another node already served.
    pub skip: Vec<String>,
}

/// Most endpoints a `RoomFile` frame may name as already served.
pub const MAX_ROOM_FILE_SKIP: usize = 256;
/// Largest `raw` a `RoomFile` frame may carry: the client message cap.
pub const MAX_ROOM_FILE_RAW: usize = 262_144;

/// How a room endpoint is named between nodes: the identity without base64
/// padding and the device as its JSON, as `device_roster` writes it.
pub fn endpoint_key(identity: &str, device: &serde_json::Value) -> String {
    format!("{}|{}", identity.trim_end_matches('='), device)
}

/// One node's own members of a room: the peers attached to that node, not the
/// ones it has heard of from siblings.
///
/// A node reports only the peers attached to it, but clients key a room over
/// everyone in it. A member that moves to a sibling (its socket was dropped,
/// or it joined through another address) vanished from every other member's
/// view, so they rotated the room key away from it and then refused the key
/// it minted. Siblings exchange these snapshots, and each node adds theirs to
/// the `SfuMembers` it sends its own members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomMembersSnapshot {
    pub room_id: String,
    /// Voice participants.
    #[serde(default)]
    pub members: Vec<String>,
    /// Voice participants plus text-only subscribers.
    #[serde(default)]
    pub chat_members: Vec<String>,
    /// `{identity, device, voice}` endpoint entries, as in `SfuMembers`.
    #[serde(default)]
    pub devices: Vec<serde_json::Value>,
}

impl RoomMembersSnapshot {
    fn is_empty(&self) -> bool {
        self.members.is_empty() && self.chat_members.is_empty() && self.devices.is_empty()
    }

    /// Within the bounds a receiver keeps. A sibling is trusted, but one
    /// misbehaving must not grow every other member's memory without limit.
    fn within_bounds(&self) -> bool {
        self.room_id.len() <= MAX_ROOM_ID_BYTES
            && self.members.len() <= MAX_ROOM_MEMBERS
            && self.chat_members.len() <= MAX_ROOM_MEMBERS
            && self.devices.len() <= MAX_ROOM_MEMBERS
    }
}

/// Most members one sibling snapshot of a room may list. Matches the client,
/// which refuses a larger device roster.
const MAX_ROOM_MEMBERS: usize = 1024;
/// Most rooms one sibling may report members in.
const MAX_MEMBER_ROOMS_PER_SIBLING: usize = 4096;
/// Longest room id a sibling snapshot may carry.
const MAX_ROOM_ID_BYTES: usize = 256;

/// One client-authorization entry as advertised in a [`ClusterMsgKind::PeerAuthRoster`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAuthDescriptor {
    pub identity_pub: String,
    #[serde(default)]
    pub handle: String,
    /// Origin admitted via direct supernode invite (handshake transcript).
    #[serde(default)]
    pub direct_invite: bool,
    /// Origin has already admitted this peer through the access gate.
    #[serde(default)]
    pub access_granted: bool,
    /// Gate policy that approved [`Self::access_granted`]. See
    /// [`ClusterMsgKind::PeerAuth`].
    #[serde(default)]
    pub access_policy: String,
}

/// One durable room as advertised in a [`ClusterMsgKind::RoomRoster`]. Carries
/// exactly what a receiver needs to materialize the room via `create_room`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomDescriptor {
    pub room_id: String,
    pub room_name: String,
    /// "public" | "private".
    pub room_type: String,
    /// Room owner's identity_pub (may be empty for legacy anonymous rooms, which
    /// are not advertised). Preserved so the owner can rejoin on any member.
    pub creator_id: String,
    pub invite_policy: String,
    /// The owner-signed certificate the room holds, so a sibling admits
    /// members by the room's secret too. Absent for rooms created without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_cert: Option<doubleslash_features::RoomCertificate>,
}

impl ClusterMsg {
    /// Deterministic bytes covered by the signature (everything but the sig).
    fn signing_bytes(kind: &ClusterMsgKind, sender: &str) -> Vec<u8> {
        // serde_json with sorted struct field order is deterministic for these
        // shapes; prefix with sender to bind the signature to the claimed id.
        let mut out = Vec::new();
        out.extend_from_slice(b"doubleslash-cluster-msg-v1|");
        out.extend_from_slice(sender.as_bytes());
        out.push(b'|');
        out.extend_from_slice(serde_json::to_vec(kind).unwrap_or_default().as_slice());
        out
    }

    /// Build a signed message from this node's identity.
    pub fn signed(kind: ClusterMsgKind, identity: &Identity) -> Self {
        let sender = identity.public_id();
        let sig = identity.sign(&Self::signing_bytes(&kind, &sender));
        Self {
            kind,
            sender,
            signature: crate::crypto::b64url_encode(&sig),
        }
    }

    /// Verify the signature binds `kind` to `sender`.
    pub fn verify(&self) -> bool {
        let (Ok(pk), Ok(sig)) = (
            crate::crypto::b64url_decode(&self.sender),
            crate::crypto::b64url_decode(&self.signature),
        ) else {
            return false;
        };
        Identity::verify_with_pub(&pk, &sig, &Self::signing_bytes(&self.kind, &self.sender))
    }

    fn encode_frame(&self) -> Vec<u8> {
        let json = serde_json::to_vec(self).unwrap_or_default();
        let mut out = Vec::with_capacity(4 + json.len());
        out.extend_from_slice(&(json.len() as u32).to_be_bytes());
        out.extend_from_slice(&json);
        out
    }
}

/// Bounded set of recently-seen ids, for replication dedup (loop/duplicate
/// guard). Insertion returns whether the id was newly seen.
pub struct SeenCache {
    set: HashSet<String>,
    order: std::collections::VecDeque<String>,
    cap: usize,
}

impl SeenCache {
    pub fn new(cap: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: std::collections::VecDeque::new(),
            cap,
        }
    }

    /// Record `id`; returns `true` if it had not been seen before.
    pub fn insert_new(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return true; // no id to dedup on — always deliver
        }
        if self.set.contains(id) {
            return false;
        }
        self.set.insert(id.to_string());
        self.order.push_back(id.to_string());
        if self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

/// A replicated room message handed to the local delivery path (B.3).
#[derive(Debug, Clone)]
pub struct ReplicatedMsg {
    pub room_id: String,
    pub message_id: String,
    pub raw: String,
}

/// A client-authorization grant replicated from another member (B.4b).
#[derive(Debug, Clone)]
pub struct PeerAuthGrant {
    pub identity_pub: String,
    pub handle: String,
    /// Origin admitted via direct supernode invite (handshake transcript).
    pub direct_invite: bool,
    /// Origin has already admitted this peer through the access gate.
    pub access_granted: bool,
    /// Gate policy that approved [`Self::access_granted`]. Empty when the
    /// sender did not name one.
    pub access_policy: String,
}

/// Fetches the `room_id`s this node currently has local subscribers for.
pub type LocalRoomsFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
/// Fetches the currently-held signed Space roots (one per `space_id`) so they
/// can be periodically re-gossiped (§8 periodic re-broadcast) for members that
/// missed the on-change gossip or joined the cluster later.
pub type LocalSpaceRootsFn = Arc<dyn Fn() -> Vec<SignedSpaceRoot> + Send + Sync>;
/// Consumes a replicated room message (delivers to local subscribers).
pub type OnReplicateFn = Arc<dyn Fn(ReplicatedMsg) + Send + Sync>;
/// Fetches this node's durable room descriptors to advertise to peers.
pub type LocalRoomRosterFn = Arc<dyn Fn() -> Vec<RoomDescriptor> + Send + Sync>;
/// Materializes a room advertised by a peer's roster (idempotent).
pub type OnRoomRosterFn = Arc<dyn Fn(RoomDescriptor) + Send + Sync>;
/// Applies a replicated client-authorization grant (trust the peer).
pub type OnPeerAuthFn = Arc<dyn Fn(PeerAuthGrant) + Send + Sync>;
/// Fetches this node's trusted-client descriptors to advertise to peers.
pub type LocalPeerAuthRosterFn = Arc<dyn Fn() -> Vec<PeerAuthDescriptor> + Send + Sync>;
/// Accepts a gossiped signed Space root (store highest epoch per space).
pub type OnSpaceRootFn = Arc<dyn Fn(SignedSpaceRoot) + Send + Sync>;

/// Per-member outbound channel + version info.
struct PeerLink {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    version: Option<String>,
    source_hash: Option<String>,
}

/// Shared mutable cluster-link state.
struct LinkState {
    /// member_id → outbound sender (present only while a link is up).
    peers: HashMap<String, PeerLink>,
    /// member_id → set of room_ids that member has local subscribers for.
    remote_subs: HashMap<String, HashSet<String>>,
    /// member_id → room_id → that member's own members of the room. Present
    /// only while the member's link is up.
    remote_members: HashMap<String, HashMap<String, RoomMembersSnapshot>>,
}

impl LinkState {
    fn new() -> Self {
        Self {
            peers: HashMap::new(),
            remote_subs: HashMap::new(),
            remote_members: HashMap::new(),
        }
    }

    /// Store `member`'s snapshot of one room. Returns whether it changed.
    fn set_room_members(&mut self, member: &str, room: RoomMembersSnapshot) -> bool {
        if !room.within_bounds() {
            return false;
        }
        let rooms = self.remote_members.entry(member.to_owned()).or_default();
        if room.is_empty() {
            return rooms.remove(&room.room_id).is_some();
        }
        if rooms.get(&room.room_id) == Some(&room) {
            return false;
        }
        if !rooms.contains_key(&room.room_id) && rooms.len() >= MAX_MEMBER_ROOMS_PER_SIBLING {
            return false;
        }
        rooms.insert(room.room_id.clone(), room);
        true
    }

    /// Replace everything `member` reported. Returns the rooms whose snapshot
    /// changed, removed ones included.
    fn replace_room_members(
        &mut self,
        member: &str,
        rooms: Vec<RoomMembersSnapshot>,
    ) -> Vec<String> {
        let mut next: HashMap<String, RoomMembersSnapshot> = HashMap::new();
        for room in rooms {
            if room.is_empty() || !room.within_bounds() {
                continue;
            }
            if next.len() >= MAX_MEMBER_ROOMS_PER_SIBLING && !next.contains_key(&room.room_id) {
                break;
            }
            next.insert(room.room_id.clone(), room);
        }
        let previous = self.remote_members.remove(member).unwrap_or_default();
        let mut changed: Vec<String> = previous
            .iter()
            .filter(|(room_id, room)| next.get(*room_id) != Some(*room))
            .map(|(room_id, _)| room_id.clone())
            .collect();
        changed.extend(
            next.keys()
                .filter(|room_id| !previous.contains_key(*room_id))
                .cloned(),
        );
        if !next.is_empty() {
            self.remote_members.insert(member.to_owned(), next);
        }
        changed.sort_unstable();
        changed
    }

    /// Forget `member` as the link that sends on `tx` knew it.
    ///
    /// A sibling that restarted and linked again has a newer entry by the
    /// time its old link times out. That entry, its rooms and its members
    /// belong to the new link and stay: removing them left the new link
    /// unable to send anything. `None` when a newer link owns the member,
    /// otherwise the rooms whose members went with the link.
    fn drop_link(
        &mut self,
        member: &str,
        tx: &mpsc::UnboundedSender<Vec<u8>>,
    ) -> Option<Vec<String>> {
        if !self
            .peers
            .get(member)
            .is_some_and(|link| link.tx.same_channel(tx))
        {
            return None;
        }
        self.peers.remove(member);
        self.remote_subs.remove(member);
        Some(self.replace_room_members(member, Vec::new()))
    }

    /// Every sibling's snapshot of `room_id`.
    fn room_members(&self, room_id: &str) -> Vec<RoomMembersSnapshot> {
        self.remote_members
            .values()
            .filter_map(|rooms| rooms.get(room_id).cloned())
            .collect()
    }

    /// Members (other than us) that have local subscribers for `room_id`.
    fn members_for_room(&self, room_id: &str) -> Vec<String> {
        self.remote_subs
            .iter()
            .filter(|(_, rooms)| rooms.contains(room_id))
            .map(|(m, _)| m.clone())
            .collect()
    }
}

/// The cluster transport for this node.
pub struct ClusterLink {
    identity: Identity,
    membership: ClusterMembership,
    state: Arc<RwLock<LinkState>>,
    on_replicate: OnReplicateFn,
    on_room_roster: OnRoomRosterFn,
    on_peer_auth: OnPeerAuthFn,
    on_space_root: OnSpaceRootFn,
    /// Set in [`ClusterLink::start`]; lets a freshly-established link advertise
    /// this node's current subscriptions immediately instead of waiting for the
    /// periodic refresh.
    local_rooms: RwLock<Option<LocalRoomsFn>>,
    /// The room set last announced by [`ClusterLink::announce_subscriptions`].
    announced_rooms: parking_lot::Mutex<Vec<String>>,
    /// Set in [`ClusterLink::start`]; source of durable room descriptors for the
    /// periodic roster gossip and the initial advertise on a new link.
    local_room_roster: RwLock<Option<LocalRoomRosterFn>>,
    /// Set in [`ClusterLink::start`]; source of trusted-client grants for the
    /// periodic PeerAuth roster gossip and the initial advertise on a new link.
    local_peer_auth_roster: RwLock<Option<LocalPeerAuthRosterFn>>,
    /// Set in [`ClusterLink::start`]; source of truth for the periodic Space-root
    /// re-gossip (and the initial advertise on a freshly-established link).
    local_space_roots: RwLock<Option<LocalSpaceRootsFn>>,
    room_rotations: RwLock<Option<RoomRotationSync>>,
    room_members: RwLock<Option<RoomMembersSync>>,
    /// Delivers a sibling's room file frame to this node's members.
    room_files: RwLock<Option<OnRoomFileFn>>,
    /// Fired by [`ClusterLink::shutdown`] to stop all background loops.
    shutdown: Arc<Notify>,
    /// The accept-side endpoint, retained so shutdown can close it.
    server_endpoint: RwLock<Option<Endpoint>>,
    /// Each dialed link's endpoint, by member, so shutdown closes those links
    /// too: dropping one sends no close, and the sibling waits out its idle
    /// timeout.
    dial_endpoints: parking_lot::Mutex<HashMap<String, (u64, Endpoint)>>,
    next_dial: std::sync::atomic::AtomicU64,
    /// Set by shutdown. A dial that was connecting when the shutdown
    /// notification fired never heard it, and checks this instead.
    stopping: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
pub struct RoomRotationSync {
    pub load: Arc<dyn Fn() -> Vec<RoomSecretRotation> + Send + Sync>,
    pub apply: Arc<dyn Fn(RoomSecretRotation) + Send + Sync>,
}

/// Delivers a room file frame from a sibling to this node's own members.
pub type OnRoomFileFn = Arc<dyn Fn(RoomFileFrame) + Send + Sync>;

/// How a node shares its room members with its siblings.
#[derive(Clone)]
pub struct RoomMembersSync {
    /// This node's own members of every room that has any.
    pub local: Arc<dyn Fn() -> Vec<RoomMembersSnapshot> + Send + Sync>,
    /// A sibling's members of this room changed, or its link went down. Called
    /// with no cluster-link lock held.
    pub changed: Arc<dyn Fn(&str) + Send + Sync>,
}

impl ClusterLink {
    pub fn new(
        identity: Identity,
        membership: ClusterMembership,
        on_replicate: OnReplicateFn,
        on_room_roster: OnRoomRosterFn,
        on_peer_auth: OnPeerAuthFn,
        on_space_root: OnSpaceRootFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            identity,
            membership,
            state: Arc::new(RwLock::new(LinkState::new())),
            on_replicate,
            on_room_roster,
            on_peer_auth,
            on_space_root,
            local_rooms: RwLock::new(None),
            announced_rooms: parking_lot::Mutex::new(Vec::new()),
            local_room_roster: RwLock::new(None),
            local_peer_auth_roster: RwLock::new(None),
            local_space_roots: RwLock::new(None),
            room_rotations: RwLock::new(None),
            room_members: RwLock::new(None),
            room_files: RwLock::new(None),
            shutdown: Arc::new(Notify::new()),
            server_endpoint: RwLock::new(None),
            dial_endpoints: parking_lot::Mutex::new(HashMap::new()),
            next_dial: std::sync::atomic::AtomicU64::new(0),
            stopping: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Stop all background loops and close the cluster endpoint. Idempotent.
    ///
    /// Called when the node stops, so siblings see it go at once instead of
    /// at their idle timeout.
    pub fn shutdown(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.shutdown.notify_waiters();
        if let Some(ep) = self.server_endpoint.read().clone() {
            ep.close(0u32.into(), b"shutdown");
        }
        for (_, ep) in self.dial_endpoints.lock().drain().map(|(_, dialed)| dialed) {
            ep.close(0u32.into(), b"shutdown");
        }
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Replicate a room message to every peer member that has local subscribers
    /// for `room_id`. Loop-safe: replicated frames are delivered locally by the
    /// receiver and never re-replicated.
    pub fn replicate(&self, room_id: &str, message_id: &str, raw: &str) {
        let targets = self.state.read().members_for_room(room_id);
        if targets.is_empty() {
            return;
        }
        let msg = ClusterMsg::signed(
            ClusterMsgKind::Replicate {
                room_id: room_id.to_string(),
                message_id: message_id.to_string(),
                raw: raw.to_string(),
            },
            &self.identity,
        );
        let frame = msg.encode_frame();
        let st = self.state.read();
        for member in targets {
            if let Some(link) = st.peers.get(&member) {
                let _ = link.tx.send(frame.clone());
            }
        }
    }

    /// Broadcast a client-authorization grant to all peer members so any member
    /// accepts this client's signaling/relay after it fails over.
    pub fn replicate_peer_auth(
        &self,
        identity_pub: &str,
        handle: &str,
        direct_invite: bool,
        access_granted: bool,
        access_policy: &str,
    ) {
        let msg = ClusterMsg::signed(
            ClusterMsgKind::PeerAuth {
                identity_pub: identity_pub.to_string(),
                handle: handle.to_string(),
                direct_invite,
                access_granted,
                access_policy: access_policy.to_string(),
            },
            &self.identity,
        );
        self.send_to_all_peers(&msg.encode_frame());
    }

    /// Broadcast a verified signed Space root to all peer members (authenticated
    /// room-set sync). Every member re-verifies and keeps the highest epoch.
    pub fn replicate_space_root(&self, root: &SignedSpaceRoot) {
        let msg = ClusterMsg::signed(
            ClusterMsgKind::SpaceRoot { root: root.clone() },
            &self.identity,
        );
        self.send_to_all_peers(&msg.encode_frame());
    }

    pub fn set_room_rotation_sync(&self, sync: RoomRotationSync) {
        *self.room_rotations.write() = Some(sync);
    }

    pub fn replicate_room_rotation(&self, rotation: &RoomSecretRotation) {
        self.send_to_all_peers(&self.room_rotation_frame(rotation.clone()));
    }

    /// Set before [`ClusterLink::start`], so the first link-up already carries
    /// this node's members.
    pub fn set_room_members_sync(&self, sync: RoomMembersSync) {
        *self.room_members.write() = Some(sync);
    }

    /// Tell every sibling this node's own members of one room changed. An
    /// empty snapshot tells them nobody is left here.
    pub fn publish_room_members(&self, room: RoomMembersSnapshot) {
        let msg = ClusterMsg::signed(ClusterMsgKind::RoomMembers { room }, &self.identity);
        self.send_to_all_peers(&msg.encode_frame());
    }

    /// Every linked sibling's own members of `room_id`.
    pub fn remote_room_members(&self, room_id: &str) -> Vec<RoomMembersSnapshot> {
        self.state.read().room_members(room_id)
    }

    /// Each linked sibling's own members of `room_id`, by sibling.
    pub fn remote_room_members_by_sibling(
        &self,
        room_id: &str,
    ) -> Vec<(String, RoomMembersSnapshot)> {
        let st = self.state.read();
        let mut out: Vec<(String, RoomMembersSnapshot)> = st
            .remote_members
            .iter()
            .filter(|(member, _)| st.peers.contains_key(*member))
            .filter_map(|(member, rooms)| {
                rooms
                    .get(room_id)
                    .map(|room| (member.clone(), room.clone()))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Set before [`ClusterLink::start`]: where siblings' room file frames go.
    pub fn set_room_file_sink(&self, sink: OnRoomFileFn) {
        *self.room_files.write() = Some(sink);
    }

    /// Send a room file frame to one sibling, for its own members.
    pub fn send_room_file(&self, member: &str, frame: RoomFileFrame) {
        let msg = ClusterMsg::signed(
            ClusterMsgKind::RoomFile {
                room_id: frame.room_id,
                message_id: frame.message_id,
                raw: frame.raw,
                skip: frame.skip,
            },
            &self.identity,
        );
        if let Some(link) = self.state.read().peers.get(member) {
            let _ = link.tx.send(msg.encode_frame());
        }
    }

    fn room_members_roster_frame(&self) -> Option<Vec<u8>> {
        let sync = self.room_members.read().clone()?;
        let rooms = (sync.local)();
        Some(
            ClusterMsg::signed(ClusterMsgKind::RoomMembersRoster { rooms }, &self.identity)
                .encode_frame(),
        )
    }

    fn notify_room_members_changed(&self, rooms: &[String]) {
        if rooms.is_empty() {
            return;
        }
        let Some(sync) = self.room_members.read().clone() else {
            return;
        };
        for room_id in rooms {
            (sync.changed)(room_id);
        }
    }

    fn room_rotation_frame(&self, rotation: RoomSecretRotation) -> Vec<u8> {
        ClusterMsg::signed(
            ClusterMsgKind::RoomSecretRotation { rotation },
            &self.identity,
        )
        .encode_frame()
    }

    /// Send a pre-encoded frame to every connected peer member.
    fn send_to_all_peers(&self, frame: &[u8]) {
        let st = self.state.read();
        for link in st.peers.values() {
            let _ = link.tx.send(frame.to_vec());
        }
    }

    /// IDs of peer members with a live link, used by the portal cluster stats.
    pub fn connected_peer_ids(&self) -> Vec<String> {
        self.state.read().peers.keys().cloned().collect()
    }

    /// Version info for each connected peer, keyed by peer id.
    pub fn peer_versions(&self) -> HashMap<String, (Option<String>, Option<String>)> {
        self.state
            .read()
            .peers
            .iter()
            .map(|(id, p)| (id.clone(), (p.version.clone(), p.source_hash.clone())))
            .collect()
    }

    /// Start the cluster endpoint: bind the local `cluster_addr`, accept inbound
    /// links, dial peer members, and periodically advertise local subscriptions
    /// and currently-held Space roots.
    pub async fn start(
        self: &Arc<Self>,
        local_rooms: LocalRoomsFn,
        local_room_roster: LocalRoomRosterFn,
        local_space_roots: LocalSpaceRootsFn,
        local_peer_auth_roster: LocalPeerAuthRosterFn,
    ) -> anyhow::Result<u16> {
        *self.local_space_roots.write() = Some(Arc::clone(&local_space_roots));
        let bind: SocketAddr = self
            .my_cluster_addr()
            .ok_or_else(|| anyhow::anyhow!("this node has no cluster_addr configured"))?;

        *self.local_rooms.write() = Some(Arc::clone(&local_rooms));
        *self.local_room_roster.write() = Some(Arc::clone(&local_room_roster));
        *self.local_peer_auth_roster.write() = Some(Arc::clone(&local_peer_auth_roster));

        let (server_config, _cert) = build_quinn_server_config(&self.identity.signing_key)?;
        let endpoint = Endpoint::server(server_config, bind)?;
        let port = endpoint.local_addr()?.port();
        info!("Cluster link listening on {}", endpoint.local_addr()?);
        *self.server_endpoint.write() = Some(endpoint.clone());

        // Accept loop.
        {
            let this = Arc::clone(self);
            let endpoint = endpoint.clone();
            let shutdown = Arc::clone(&self.shutdown);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        incoming = endpoint.accept() => {
                            let Some(incoming) = incoming else { break };
                            let this = Arc::clone(&this);
                            tokio::spawn(async move {
                                if let Err(e) = this.handle_incoming(incoming).await {
                                    debug!("cluster inbound link error: {e}");
                                }
                            });
                        }
                        _ = shutdown.notified() => break,
                    }
                }
            });
        }

        // Dial each peer member that advertises a cluster_addr. To avoid two
        // links between the same pair (both sides dialing), only the member with
        // the lexicographically smaller id dials; the larger one accepts.
        let self_id = self.identity.public_id().trim_end_matches('=').to_string();
        for member in self.membership.peers() {
            let Some(addr) = member.cluster_addr.clone() else {
                continue;
            };
            let member_id = member.identity_pub.trim_end_matches('=').to_string();
            if self_id >= member_id {
                continue; // the peer dials us
            }
            let this = Arc::clone(self);
            tokio::spawn(async move {
                this.dial_loop(member_id, addr).await;
            });
        }

        // Periodic subscription + room / peer-auth roster + Space-root
        // re-advertisement. PeerAuth is otherwise only fire-and-forget on new
        // trust, so a member that missed that gossip (or joined later) would
        // never learn historical clients without this bulk roster.
        {
            let this = Arc::clone(self);
            let shutdown = Arc::clone(&self.shutdown);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(SUBSCRIPTION_REFRESH);
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            this.broadcast_subscriptions(&local_rooms());
                            this.broadcast_room_roster(&local_room_roster());
                            this.broadcast_peer_auth_roster(&local_peer_auth_roster());
                            // Sent even when empty: it is what clears a room a
                            // sibling missed the last change of.
                            if let Some(frame) = this.room_members_roster_frame() {
                                this.send_to_all_peers(&frame);
                            }
                            for root in local_space_roots() {
                                this.replicate_space_root(&root);
                            }
                        }
                        _ = shutdown.notified() => break,
                    }
                }
            });
        }

        Ok(port)
    }

    fn my_cluster_addr(&self) -> Option<SocketAddr> {
        self.membership
            .self_member()
            .and_then(|m| m.cluster_addr.as_ref())
            .and_then(|a| a.parse().ok())
    }

    /// Tell siblings at once when the rooms this node has members in change.
    ///
    /// A sibling copies a room's frames only to nodes that have announced the
    /// room. Left to the periodic refresh, a member that failed over to this
    /// node heard nothing from the rest of the room for up to
    /// [`SUBSCRIPTION_REFRESH`]. Sends nothing when the set is unchanged.
    pub fn announce_subscriptions(&self) {
        let Some(local_rooms) = self.local_rooms.read().clone() else {
            return;
        };
        let mut rooms = local_rooms();
        rooms.sort_unstable();
        rooms.dedup();
        {
            let mut announced = self.announced_rooms.lock();
            if *announced == rooms {
                return;
            }
            announced.clone_from(&rooms);
        }
        debug!("cluster: announcing members in {} room(s)", rooms.len());
        self.broadcast_subscriptions(&rooms);
    }

    /// Send this node's current local room subscriptions to all connected peers.
    fn broadcast_subscriptions(&self, rooms: &[String]) {
        let msg = ClusterMsg::signed(
            ClusterMsgKind::Subscriptions {
                rooms: rooms.to_vec(),
            },
            &self.identity,
        );
        self.send_to_all_peers(&msg.encode_frame());
    }

    /// Advertise this node's durable rooms to all peers so they can materialize
    /// them and accept a failed-over join. No-op when this node hosts none.
    fn broadcast_room_roster(&self, rooms: &[RoomDescriptor]) {
        if rooms.is_empty() {
            return;
        }
        let msg = ClusterMsg::signed(
            ClusterMsgKind::RoomRoster {
                rooms: rooms.to_vec(),
            },
            &self.identity,
        );
        self.send_to_all_peers(&msg.encode_frame());
    }

    /// Advertise this node's trusted-client set so cold members accept
    /// multi-homed / failed-over clients without a re-invite. No-op when empty.
    fn broadcast_peer_auth_roster(&self, peers: &[PeerAuthDescriptor]) {
        if peers.is_empty() {
            return;
        }
        let msg = ClusterMsg::signed(
            ClusterMsgKind::PeerAuthRoster {
                peers: peers.to_vec(),
            },
            &self.identity,
        );
        self.send_to_all_peers(&msg.encode_frame());
    }

    /// Dial a peer with exponential backoff, holding the link open until it drops.
    async fn dial_loop(self: Arc<Self>, member_id: String, addr: String) {
        let mut backoff = DIAL_BACKOFF_START;
        while !self.is_stopping() {
            tokio::select! {
                r = self.dial_once(&member_id, &addr) => match r {
                    Ok(()) => backoff = DIAL_BACKOFF_START, // closed cleanly; retry
                    Err(e) => debug!("cluster dial to {} ({}) failed: {e}", short(&member_id), addr),
                },
                _ = self.shutdown.notified() => break,
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = self.shutdown.notified() => break,
            }
            backoff = (backoff * 2).min(DIAL_BACKOFF_MAX);
        }
    }

    async fn dial_once(&self, member_id: &str, addr: &str) -> anyhow::Result<()> {
        let remote: SocketAddr = addr
            .parse()
            .map_err(|e| anyhow::anyhow!("bad cluster_addr {addr}: {e}"))?;
        let mut client_cfg = build_quinn_client_config(self.identity.public_key_bytes())?;
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(CLUSTER_IDLE_TIMEOUT.try_into()?));
        transport.keep_alive_interval(Some(CLUSTER_KEEPALIVE));
        client_cfg.transport_config(Arc::new(transport));
        let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
        endpoint.set_default_client_config(client_cfg);
        let dial = self
            .next_dial
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            // Checked under the lock shutdown drains, so an endpoint is
            // either registered before the drain or never used.
            let mut dialed = self.dial_endpoints.lock();
            if self.is_stopping() {
                return Ok(());
            }
            dialed.insert(member_id.to_string(), (dial, endpoint.clone()));
        }
        let result = self.dial_and_run(&endpoint, member_id, remote, addr).await;
        {
            let mut dialed = self.dial_endpoints.lock();
            if dialed.get(member_id).is_some_and(|(id, _)| *id == dial) {
                dialed.remove(member_id);
            }
        }
        // Tell the sibling the link is gone rather than let it wait out its
        // idle timeout.
        endpoint.close(0u32.into(), b"link closed");
        result
    }

    async fn dial_and_run(
        &self,
        endpoint: &Endpoint,
        member_id: &str,
        remote: SocketAddr,
        addr: &str,
    ) -> anyhow::Result<()> {
        let connecting = endpoint.connect(remote, "doubleslash")?;
        let conn = timeout(DIAL_CONNECT_TIMEOUT, connecting)
            .await
            .map_err(|_| {
                anyhow::anyhow!("connect to {addr} timed out after {DIAL_CONNECT_TIMEOUT:?}")
            })??;
        // The server cert is self-signed with a non-hex CN, so we don't bind the
        // peer identity here. Authenticity is enforced per-message instead:
        // `run_link`/`read_loop` require every frame to be Ed25519-signed with
        // `sender == member_id` (the configured target), which an imposter at
        // this address cannot forge.
        let (send, recv) = conn.open_bi().await?;
        info!("Cluster link up (dialed) to {}", short(member_id));
        self.run_link(member_id.to_string(), send, recv).await
    }

    async fn handle_incoming(self: &Arc<Self>, incoming: quinn::Incoming) -> anyhow::Result<()> {
        let conn = incoming.await?;
        let peer_id = extract_peer_id(&conn)?;
        let peer_id = peer_id.trim_end_matches('=').to_string();
        if !self.membership.is_peer_member(&peer_id) {
            warn!("rejecting cluster link from non-member {}", short(&peer_id));
            conn.close(0u32.into(), b"not_a_member");
            return Ok(());
        }
        let (send, recv) = conn.accept_bi().await?;
        info!("Cluster link up (accepted) from {}", short(&peer_id));
        self.run_link(peer_id, send, recv).await
    }

    /// Drive a single established link: register the outbound channel, send an
    /// initial Hello + subscriptions, then pump frames until either side ends.
    async fn run_link(
        &self,
        member_id: String,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let own_tx = tx.clone();
        self.state.write().peers.insert(
            member_id.clone(),
            PeerLink {
                tx,
                version: None,
                source_hash: None,
            },
        );

        // Greet with our cluster id so a misconfigured peer is detected early.
        let hello = ClusterMsg::signed(
            ClusterMsgKind::Hello {
                cluster_id: self.membership.cluster_id().to_string(),
            },
            &self.identity,
        );
        let _ = send.write_all(&hello.encode_frame()).await;

        // Advertise our software version so peers can display it in the portal.
        let version_info = ClusterMsg::signed(
            ClusterMsgKind::VersionInfo {
                version: env!("DOUBLESLASH_VERSION").to_string(),
                build_id: env!("DOUBLESLASH_BUILD_ID").to_string(),
                source_hash: env!("DOUBLESLASH_SOURCE_HASH").to_string(),
            },
            &self.identity,
        );
        let _ = send.write_all(&version_info.encode_frame()).await;

        // Advertise our current subscriptions immediately so the peer can route
        // replication to us without waiting for the periodic refresh. Clone the
        // fn out of the guard first so no lock is held across the await.
        let local_rooms = self.local_rooms.read().clone();
        if let Some(local_rooms) = local_rooms {
            let subs = ClusterMsg::signed(
                ClusterMsgKind::Subscriptions {
                    rooms: local_rooms(),
                },
                &self.identity,
            );
            let _ = send.write_all(&subs.encode_frame()).await;
        }

        // Advertise our durable rooms in use immediately so a member that just came up
        // (or reconnected) materializes them without waiting for the periodic
        // refresh — existence self-heal for cold members (no per-peer ACL push).
        let local_room_roster = self.local_room_roster.read().clone();
        if let Some(local_room_roster) = local_room_roster {
            let rooms = local_room_roster();
            if !rooms.is_empty() {
                let roster =
                    ClusterMsg::signed(ClusterMsgKind::RoomRoster { rooms }, &self.identity);
                let _ = send.write_all(&roster.encode_frame()).await;
            }
        }

        // Advertise our currently-held Space roots immediately too, so a member
        // that just joined the cluster converges without waiting up to
        // `SUBSCRIPTION_REFRESH` for the periodic re-gossip.
        let local_space_roots = self.local_space_roots.read().clone();
        if let Some(local_space_roots) = local_space_roots {
            for root in local_space_roots() {
                let msg = ClusterMsg::signed(ClusterMsgKind::SpaceRoot { root }, &self.identity);
                if send.write_all(&msg.encode_frame()).await.is_err() {
                    break;
                }
            }
        }

        // Advertise trusted clients immediately so a cold member accepts
        // multi-homed clients without waiting for the next periodic tick (or a
        // re-invite). Mirrors RoomRoster self-heal for the peer trust set.
        let local_peer_auth_roster = self.local_peer_auth_roster.read().clone();
        if let Some(local_peer_auth_roster) = local_peer_auth_roster {
            let peers = local_peer_auth_roster();
            if !peers.is_empty() {
                let roster =
                    ClusterMsg::signed(ClusterMsgKind::PeerAuthRoster { peers }, &self.identity);
                let _ = send.write_all(&roster.encode_frame()).await;
            }
        }

        // Our members at once, so the sibling's clients see them without
        // waiting for the periodic refresh.
        if let Some(frame) = self.room_members_roster_frame() {
            let _ = send.write_all(&frame).await;
        }

        // Sync durable revocation metadata even when no room is active. Keep
        // the reader running during this transfer so two large ledgers
        // cannot exhaust each other's stream credit before either reads.
        let room_rotations = self.room_rotations.read().clone();
        let identity = self.identity.clone();
        let writer = tokio::spawn(async move {
            if let Some(sync) = room_rotations {
                for rotation in (sync.load)() {
                    let frame = ClusterMsg::signed(
                        ClusterMsgKind::RoomSecretRotation { rotation },
                        &identity,
                    )
                    .encode_frame();
                    if send.write_all(&frame).await.is_err() {
                        return;
                    }
                }
            }
            while let Some(frame) = rx.recv().await {
                if send.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });

        // Reader loop: length-prefixed JSON frames. Cancel on shutdown.
        let read_result = tokio::select! {
            r = self.read_loop(&member_id, &mut recv) => r,
            _ = self.shutdown.notified() => Ok(()),
        };

        // Teardown.
        writer.abort();
        let gone = self.state.write().drop_link(&member_id, &own_tx);
        // Its members are no longer known to be anywhere. If they moved, the
        // sibling they moved to reports them again.
        if let Some(gone) = gone {
            self.notify_room_members_changed(&gone);
        }
        debug!("Cluster link to {} closed", short(&member_id));
        read_result
    }

    async fn read_loop(&self, member_id: &str, recv: &mut quinn::RecvStream) -> anyhow::Result<()> {
        loop {
            let mut len_buf = [0u8; 4];
            match recv.read_exact(&mut len_buf).await {
                Ok(()) => {}
                Err(_) => return Ok(()), // peer closed
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 || len > MAX_FRAME_BYTES {
                anyhow::bail!("cluster frame length {len} out of bounds");
            }
            let mut buf = vec![0u8; len];
            recv.read_exact(&mut buf).await?;
            let Ok(msg) = serde_json::from_slice::<ClusterMsg>(&buf) else {
                debug!("malformed cluster frame from {}", short(member_id));
                continue;
            };
            // Authenticate: signature valid, sender is the link's member, and a
            // declared cluster peer. This is what makes a spoofed cert CN inert.
            if !msg.verify()
                || msg.sender.trim_end_matches('=') != member_id
                || !self.membership.is_peer_member(member_id)
            {
                warn!(
                    "dropping unauthenticated cluster frame from {}",
                    short(member_id)
                );
                continue;
            }
            self.handle_msg(member_id, msg.kind);
        }
    }

    fn handle_msg(&self, member_id: &str, kind: ClusterMsgKind) {
        match kind {
            ClusterMsgKind::Hello { cluster_id } => {
                if cluster_id != self.membership.cluster_id() {
                    warn!(
                        "cluster id mismatch from {}: {cluster_id}",
                        short(member_id)
                    );
                }
            }
            ClusterMsgKind::Subscriptions { rooms } => {
                debug!(
                    "cluster: {} has members in {} room(s)",
                    short(member_id),
                    rooms.len()
                );
                self.state
                    .write()
                    .remote_subs
                    .insert(member_id.to_string(), rooms.into_iter().collect());
            }
            ClusterMsgKind::Replicate {
                room_id,
                message_id,
                raw,
            } => {
                (self.on_replicate)(ReplicatedMsg {
                    room_id,
                    message_id,
                    raw,
                });
            }
            ClusterMsgKind::RoomRoster { rooms } => {
                for room in rooms {
                    (self.on_room_roster)(room);
                }
            }
            ClusterMsgKind::PeerAuth {
                identity_pub,
                handle,
                direct_invite,
                access_granted,
                access_policy,
            } => {
                (self.on_peer_auth)(PeerAuthGrant {
                    identity_pub,
                    handle,
                    direct_invite,
                    access_granted,
                    access_policy,
                });
            }
            ClusterMsgKind::PeerAuthRoster { peers } => {
                for p in peers {
                    (self.on_peer_auth)(PeerAuthGrant {
                        identity_pub: p.identity_pub,
                        handle: p.handle,
                        direct_invite: p.direct_invite,
                        access_granted: p.access_granted,
                        access_policy: p.access_policy,
                    });
                }
            }
            ClusterMsgKind::VersionInfo {
                version,
                source_hash,
                ..
            } => {
                if let Some(peer) = self.state.write().peers.get_mut(member_id) {
                    peer.version = Some(version);
                    peer.source_hash = Some(source_hash);
                }
            }
            ClusterMsgKind::SpaceRoot { root } => {
                (self.on_space_root)(root);
            }
            ClusterMsgKind::RoomSecretRotation { rotation } => {
                if let Some(sync) = self.room_rotations.read().clone() {
                    (sync.apply)(rotation);
                }
            }
            ClusterMsgKind::RoomMembers { room } => {
                let room_id = room.room_id.clone();
                let count = room.chat_members.len();
                let changed = self.state.write().set_room_members(member_id, room);
                debug!(
                    "cluster: {} has {count} member(s) in room {} (changed={changed})",
                    short(member_id),
                    short(&room_id)
                );
                if changed {
                    self.notify_room_members_changed(&[room_id]);
                }
            }
            ClusterMsgKind::RoomMembersRoster { rooms } => {
                let changed = self.state.write().replace_room_members(member_id, rooms);
                self.notify_room_members_changed(&changed);
            }
            ClusterMsgKind::RoomFile {
                room_id,
                message_id,
                raw,
                skip,
            } => {
                if raw.len() > MAX_ROOM_FILE_RAW || skip.len() > MAX_ROOM_FILE_SKIP {
                    debug!(
                        "cluster: oversized room file frame from {}; dropped",
                        short(member_id)
                    );
                    return;
                }
                let Some(sink) = self.room_files.read().clone() else {
                    return;
                };
                sink(RoomFileFrame {
                    room_id,
                    message_id,
                    raw,
                    skip,
                });
            }
        }
    }
}

fn short(id: &str) -> &str {
    &id[..12.min(id.len())]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg_for(kind: ClusterMsgKind, id: &Identity) -> ClusterMsg {
        ClusterMsg::signed(kind, id)
    }

    #[test]
    fn signed_message_round_trips() {
        let id = Identity::generate();
        let msg = msg_for(
            ClusterMsgKind::Subscriptions {
                rooms: vec!["r1".into(), "r2".into()],
            },
            &id,
        );
        assert_eq!(msg.sender, id.public_id());
        assert!(msg.verify());
    }

    #[test]
    fn tampered_message_fails_verify() {
        let id = Identity::generate();
        let mut msg = msg_for(
            ClusterMsgKind::Replicate {
                room_id: "r".into(),
                message_id: "m1".into(),
                raw: "ciphertext".into(),
            },
            &id,
        );
        // Mutate the payload after signing.
        msg.kind = ClusterMsgKind::Replicate {
            room_id: "r".into(),
            message_id: "m1".into(),
            raw: "TAMPERED".into(),
        };
        assert!(!msg.verify());
    }

    #[test]
    fn message_signed_by_other_key_does_not_match_claimed_sender() {
        let a = Identity::generate();
        let b = Identity::generate();
        let mut msg = msg_for(
            ClusterMsgKind::Hello {
                cluster_id: "c".into(),
            },
            &a,
        );
        // Claim to be b while signed by a.
        msg.sender = b.public_id();
        assert!(!msg.verify());
    }

    #[test]
    fn frame_encode_is_length_prefixed() {
        let id = Identity::generate();
        let msg = msg_for(
            ClusterMsgKind::Hello {
                cluster_id: "c".into(),
            },
            &id,
        );
        let frame = msg.encode_frame();
        let len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4);
        let decoded: ClusterMsg = serde_json::from_slice(&frame[4..]).unwrap();
        assert!(decoded.verify());
    }

    /// Reserve two *distinct* ephemeral ports. Binding one socket at a time and
    /// dropping it before the next bind can hand back the same port twice (the OS
    /// reassigns the just-freed port), so the second link fails to bind ("address
    /// already in use", os error 10048). Binding both sockets at once guarantees
    /// the kernel picks two different ports.
    fn reserve_two_addrs() -> (String, String) {
        let s1 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let s2 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let a = format!("127.0.0.1:{}", s1.local_addr().unwrap().port());
        let b = format!("127.0.0.1:{}", s2.local_addr().unwrap().port());
        (a, b)
    }

    /// Build the two-member `ClusterConfig`/`ClusterMembership` pair for a
    /// given address pair. Shared by `start_two_node_link` below.
    fn membership_pair(
        a_pub: &str,
        b_pub: &str,
        a_addr: &str,
        b_addr: &str,
    ) -> (ClusterMembership, ClusterMembership) {
        let mk = |id: &str, addr: &str| crate::cluster::ClusterMember {
            identity_pub: id.to_string(),
            relay_addr: addr.to_string(),
            cluster_addr: Some(addr.to_string()),
            ws_addr: None,
        };
        let cfg = crate::cluster::ClusterConfig {
            cluster_id: "test".into(),
            members: vec![mk(a_pub, a_addr), mk(b_pub, b_addr)],
        };
        (
            ClusterMembership::new(cfg.clone(), a_pub),
            ClusterMembership::new(cfg, b_pub),
        )
    }

    /// Construct and start a two-node cluster link, retrying with a fresh
    /// address pair a bounded number of times.
    ///
    /// `reserve_two_addrs()` reserves free ports by binding-then-dropping two
    /// sockets, but the real bind happens inside `ClusterLink::start()` only
    /// after building the QUIC server config (cert generation), which takes
    /// long enough that another concurrently-running test in this file can
    /// grab the just-freed port first (Windows: "Only one usage of each
    /// socket address...", os error 10048). Retrying with a fresh pair
    /// absorbs that race instead of failing the whole test run.
    /// Empty durable-room roster source, for tests that don't exercise roster
    /// replication.
    fn no_roster() -> LocalRoomRosterFn {
        Arc::new(Vec::new)
    }

    /// Empty peer-auth roster source, for tests that don't exercise trust sync.
    fn no_peer_auth_roster() -> LocalPeerAuthRosterFn {
        Arc::new(Vec::new)
    }

    struct TestRosters {
        rooms: LocalRoomsFn,
        roster: LocalRoomRosterFn,
        roots: LocalSpaceRootsFn,
    }

    async fn start_two_node_link(
        a_pub: &str,
        b_pub: &str,
        new_link_a: impl Fn(ClusterMembership) -> Arc<ClusterLink>,
        new_link_b: impl Fn(ClusterMembership) -> Arc<ClusterLink>,
        a: TestRosters,
        b: TestRosters,
    ) -> (Arc<ClusterLink>, Arc<ClusterLink>) {
        start_two_node_link_with_auth(
            a_pub,
            b_pub,
            new_link_a,
            new_link_b,
            a,
            b,
            (no_peer_auth_roster(), no_peer_auth_roster()),
        )
        .await
    }

    async fn start_two_node_link_with_auth(
        a_pub: &str,
        b_pub: &str,
        new_link_a: impl Fn(ClusterMembership) -> Arc<ClusterLink>,
        new_link_b: impl Fn(ClusterMembership) -> Arc<ClusterLink>,
        a: TestRosters,
        b: TestRosters,
        auth: (LocalPeerAuthRosterFn, LocalPeerAuthRosterFn),
    ) -> (Arc<ClusterLink>, Arc<ClusterLink>) {
        let TestRosters {
            rooms: rooms_a,
            roster: roster_a,
            roots: roots_a,
        } = a;
        let TestRosters {
            rooms: rooms_b,
            roster: roster_b,
            roots: roots_b,
        } = b;
        let (peer_auth_a, peer_auth_b) = auth;
        const ATTEMPTS: u32 = 5;
        for attempt in 1..=ATTEMPTS {
            let (a_addr, b_addr) = reserve_two_addrs();
            let (mem_a, mem_b) = membership_pair(a_pub, b_pub, &a_addr, &b_addr);
            let link_a = new_link_a(mem_a);
            let link_b = new_link_b(mem_b);
            let res_a = link_a
                .start(
                    rooms_a.clone(),
                    roster_a.clone(),
                    roots_a.clone(),
                    peer_auth_a.clone(),
                )
                .await;
            let res_b = if res_a.is_ok() {
                link_b
                    .start(
                        rooms_b.clone(),
                        roster_b.clone(),
                        roots_b.clone(),
                        peer_auth_b.clone(),
                    )
                    .await
            } else {
                Err(anyhow::anyhow!("link A start failed"))
            };
            if res_a.is_ok() && res_b.is_ok() {
                return (link_a, link_b);
            }
            link_a.shutdown();
            link_b.shutdown();
            if attempt == ATTEMPTS {
                panic!(
                    "failed to start cluster link pair after {ATTEMPTS} attempts \
                     (port bind race): a={:?} b={:?}",
                    res_a.err(),
                    res_b.err()
                );
            }
        }
        unreachable!()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_node_cluster_replicates_room_chat_over_quic() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());

        // B records what it receives; A receives nothing in this test.
        let received = Arc::new(parking_lot::Mutex::new(Vec::<ReplicatedMsg>::new()));
        let on_b: OnReplicateFn = {
            let r = received.clone();
            Arc::new(move |m| r.lock().push(m))
        };
        let on_a: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});

        // Only B has a local subscriber for "room1".
        let a_rooms: LocalRoomsFn = Arc::new(Vec::new);
        let b_rooms: LocalRoomsFn = Arc::new(|| vec!["room1".to_string()]);

        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    on_a.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    on_b.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            TestRosters {
                rooms: a_rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms: b_rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;

        // Once the link is up and B's subscription has reached A, A's replicate
        // routes the frame to B. Retry to absorb connect/propagation latency.
        let mut delivered = false;
        for _ in 0..100 {
            link_a.replicate("room1", "m1", "HELLO-B");
            if !received.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(delivered, "B never received the replicated room chat");
        {
            // Scope the guard — parking_lot mutexes are not reentrant, so it must
            // be dropped before we lock again below.
            let got = received.lock();
            assert_eq!(got[0].room_id, "room1");
            assert_eq!(got[0].message_id, "m1");
            assert_eq!(got[0].raw, "HELLO-B");
        }

        // A frame for a room nobody subscribes to routes nowhere.
        link_a.replicate("ghost-room", "m2", "NOPE");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(received.lock().iter().all(|m| m.room_id != "ghost-room"));

        // Tear down background tasks/endpoints so the test runtime exits cleanly.
        link_a.shutdown();
        link_b.shutdown();
    }

    /// A session id in the shape `handle_game_relay_join` mints, and the
    /// envelope `replicate_game_datagram` wraps an opaque game payload in.
    const GAME_SESSION: &str = "game:demo-v1:brick-breaker:lounge";
    const GHOST_SESSION: &str = "game:demo-v1:brick-breaker:elsewhere";
    const GAME_FRAME: &str =
        r#"{"type":"game_relay_datagram","sender":"peer-a","payload_b64":"AAEC"}"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_node_cluster_replicates_a_game_session_over_quic() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());

        // B records what it receives; A receives nothing in this test.
        let received = Arc::new(parking_lot::Mutex::new(Vec::<ReplicatedMsg>::new()));
        let on_b: OnReplicateFn = {
            let r = received.clone();
            Arc::new(move |m| r.lock().push(m))
        };
        let on_a: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});

        // Only B holds members of this game session. Session ids ride the
        // same subscription channel as room ids under a `game:` prefix -
        // which is the point of this test: a portal game session crosses
        // the cluster with no change to the cluster wire format.
        let a_rooms: LocalRoomsFn = Arc::new(Vec::new);
        let b_rooms: LocalRoomsFn = Arc::new(|| vec![GAME_SESSION.to_string()]);

        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    on_a.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    on_b.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            TestRosters {
                rooms: a_rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms: b_rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;

        // Once the link is up and B's subscription has reached A, A's replicate
        // routes the frame to B. Retry to absorb connect/propagation latency.
        let mut delivered = false;
        for _ in 0..100 {
            link_a.replicate(GAME_SESSION, "g1", GAME_FRAME);
            if !received.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(delivered, "B never received the replicated game frame");
        {
            // Scope the guard — parking_lot mutexes are not reentrant, so it must
            // be dropped before we lock again below.
            let got = received.lock();
            assert_eq!(got[0].room_id, GAME_SESSION);
            assert_eq!(got[0].message_id, "g1");
            assert_eq!(got[0].raw, GAME_FRAME);
        }

        // A session nobody holds members of routes nowhere, so an idle
        // member never carries another member's game traffic.
        link_a.replicate(GHOST_SESSION, "g2", "NOPE");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(received.lock().iter().all(|m| m.room_id != GHOST_SESSION));

        // Tear down background tasks/endpoints so the test runtime exits cleanly.
        link_a.shutdown();
        link_b.shutdown();
    }

    /// A freshly-established cluster link advertises the sender's durable rooms
    /// immediately, so a member that never had a room materialized (e.g. the
    /// client only pre-seeded other members) still learns it and can accept a
    /// failed-over join — no explicit trigger, just link establishment. Room
    /// *existence* self-heals this way; per-peer ACL is not cluster-replicated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_node_cluster_advertises_room_roster_on_link_establish() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());
        let owner = Identity::generate();
        let previous = doubleslash_features::RoomCertificate::new(
            &owner.public_id(),
            "Forgotten private room",
            "private",
            "owner",
            "old",
            1,
        );
        let rotated = previous
            .rotated("new", 2, |bytes| owner.sign(bytes).to_vec())
            .unwrap();
        let watermark = rotated.secret_rotation().unwrap();
        let received_rotations = Arc::new(parking_lot::Mutex::new(Vec::new()));

        // A hosts one durable room, advertised via `local_room_roster`.
        let a_roster: LocalRoomRosterFn = Arc::new(|| {
            vec![RoomDescriptor {
                room_id: "93735a1f6ac6446c".into(),
                room_name: "We Gamin?".into(),
                room_type: "public".into(),
                creator_id: "OWNER".into(),
                invite_policy: "owner".into(),
                room_cert: None,
            }]
        });

        // B records the rooms it is asked to materialize.
        let materialized = Arc::new(parking_lot::Mutex::new(Vec::<RoomDescriptor>::new()));
        let on_roster_b: OnRoomRosterFn = {
            let m = materialized.clone();
            Arc::new(move |desc| m.lock().push(desc))
        };
        let no_repl: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});

        let rooms: LocalRoomsFn = Arc::new(Vec::new);
        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                let link = ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                );
                let watermark = watermark.clone();
                link.set_room_rotation_sync(RoomRotationSync {
                    load: Arc::new(move || vec![watermark.clone()]),
                    apply: Arc::new(|_| {}),
                });
                link
            },
            |mem_b| {
                let link = ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    no_repl.clone(),
                    on_roster_b.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                );
                let received = Arc::clone(&received_rotations);
                link.set_room_rotation_sync(RoomRotationSync {
                    load: Arc::new(Vec::new),
                    apply: Arc::new(move |rotation| received.lock().push(rotation)),
                });
                link
            },
            TestRosters {
                rooms: rooms.clone(),
                roster: a_roster,
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;

        // No explicit send — B should materialize A's room purely from the
        // on-establish (and periodic) roster advertisement.
        let mut delivered = false;
        for _ in 0..100 {
            if !materialized.lock().is_empty() && !received_rotations.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(delivered, "B never received A's durable room roster");
        assert_eq!(received_rotations.lock().first(), Some(&watermark));
        {
            let got = materialized.lock();
            assert_eq!(got[0].room_id, "93735a1f6ac6446c");
            assert_eq!(got[0].room_name, "We Gamin?");
            assert_eq!(got[0].room_type, "public");
            assert_eq!(got[0].creator_id, "OWNER");
        }
        link_a.shutdown();
        link_b.shutdown();
    }

    /// A freshly-established cluster link advertises the owner's currently-held
    /// Space roots immediately (not just on-change via `replicate_space_root`),
    /// so a member that joins the cluster later converges without waiting for a
    /// client resend.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_node_cluster_advertises_space_root_on_link_establish() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());

        // A owns one signed Space root, advertised via `local_space_roots`.
        let owner = Identity::generate();
        let space = crate::space::Space::new_server(&owner.public_id(), "srv");
        let root = space.signed_root(1000, |b| owner.sign(b).to_vec());
        let a_roots: LocalSpaceRootsFn = {
            let root = root.clone();
            Arc::new(move || vec![root.clone()])
        };

        // B records roots it receives.
        let received = Arc::new(parking_lot::Mutex::new(Vec::<SignedSpaceRoot>::new()));
        let on_root_b: OnSpaceRootFn = {
            let r = received.clone();
            Arc::new(move |root| r.lock().push(root))
        };
        let no_repl: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});

        let rooms: LocalRoomsFn = Arc::new(Vec::new);
        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    on_root_b.clone(),
                )
            },
            TestRosters {
                rooms: rooms.clone(),
                roster: no_roster(),
                roots: a_roots,
            },
            TestRosters {
                rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;

        let mut delivered = false;
        for _ in 0..100 {
            if !received.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            delivered,
            "B never received A's Space root on link establish"
        );
        assert_eq!(received.lock()[0].space_id, root.space_id);
        assert_eq!(received.lock()[0].epoch, root.epoch);

        link_a.shutdown();
        link_b.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_node_cluster_replicates_peer_auth_over_quic() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());

        let auths = Arc::new(parking_lot::Mutex::new(Vec::<PeerAuthGrant>::new()));
        let on_auth_b: OnPeerAuthFn = {
            let a = auths.clone();
            Arc::new(move |grant| a.lock().push(grant))
        };
        let no_repl: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});

        let rooms: LocalRoomsFn = Arc::new(Vec::new);
        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    on_auth_b.clone(),
                    no_root.clone(),
                )
            },
            TestRosters {
                rooms: rooms.clone(),
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;

        let mut delivered = false;
        for _ in 0..100 {
            link_a.replicate_peer_auth("client-XYZ", "Alice", true, true, "open");
            if !auths.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(delivered, "B never received the replicated peer auth");
        {
            let got = auths.lock();
            assert_eq!(got[0].identity_pub, "client-XYZ");
            assert_eq!(got[0].handle, "Alice");
            assert!(got[0].direct_invite);
            // The gate decision has to cross the link too: without it a peer
            // that passed the portal on A stays portal-only on B, and their
            // room audio is refused wherever the session actually lands.
            assert!(got[0].access_granted);
            assert_eq!(got[0].access_policy, "open");
        }
        link_a.shutdown();
        link_b.shutdown();
    }

    /// A freshly-established cluster link advertises the sender's trusted-client
    /// roster immediately, so a cold member that missed fire-and-forget
    /// `PeerAuth` still converges without re-inviting every client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_node_cluster_advertises_peer_auth_roster_on_link_establish() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());

        let a_auth: LocalPeerAuthRosterFn = Arc::new(|| {
            vec![PeerAuthDescriptor {
                identity_pub: "client-HISTORIC".into(),
                handle: "Bob".into(),
                direct_invite: true,
                access_granted: true,
                access_policy: "tos".into(),
            }]
        });

        let auths = Arc::new(parking_lot::Mutex::new(Vec::<PeerAuthGrant>::new()));
        let on_auth_b: OnPeerAuthFn = {
            let a = auths.clone();
            Arc::new(move |grant| a.lock().push(grant))
        };
        let no_repl: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});

        let rooms: LocalRoomsFn = Arc::new(Vec::new);
        let (link_a, link_b) = start_two_node_link_with_auth(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    on_auth_b.clone(),
                    no_root.clone(),
                )
            },
            TestRosters {
                rooms: rooms.clone(),
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            (a_auth, no_peer_auth_roster()),
        )
        .await;

        let mut delivered = false;
        for _ in 0..100 {
            if !auths.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            delivered,
            "B never received A's PeerAuth roster on link establish"
        );
        {
            let got = auths.lock();
            assert_eq!(got[0].identity_pub, "client-HISTORIC");
            assert_eq!(got[0].handle, "Bob");
            assert!(got[0].direct_invite);
            assert!(got[0].access_granted);
            assert_eq!(got[0].access_policy, "tos");
        }

        link_a.shutdown();
        link_b.shutdown();
    }

    #[test]
    fn peer_auth_without_a_policy_decodes_as_unscoped() {
        let raw = r#"{"t":"peer_auth","identity_pub":"abc","handle":"Ada","direct_invite":true,"access_granted":true}"#;
        let kind: ClusterMsgKind = serde_json::from_str(raw).unwrap();
        match kind {
            ClusterMsgKind::PeerAuth {
                access_granted,
                access_policy,
                ..
            } => {
                assert!(access_granted);
                assert!(access_policy.is_empty());
            }
            other => panic!("decoded {other:?}"),
        }
    }

    #[test]
    fn members_for_room_routes_by_remote_subscriptions() {
        let mut st = LinkState::new();
        st.remote_subs
            .insert("B".into(), HashSet::from(["room1".to_string()]));
        st.remote_subs
            .insert("C".into(), HashSet::from(["room2".to_string()]));
        let mut got = st.members_for_room("room1");
        got.sort();
        assert_eq!(got, vec!["B".to_string()]);
        assert!(st.members_for_room("room3").is_empty());
    }

    fn snapshot(room_id: &str, members: &[&str]) -> RoomMembersSnapshot {
        let ids: Vec<String> = members.iter().map(|m| (*m).to_owned()).collect();
        RoomMembersSnapshot {
            room_id: room_id.to_owned(),
            members: ids.clone(),
            chat_members: ids,
            devices: Vec::new(),
        }
    }

    #[test]
    fn a_sibling_snapshot_is_replaced_and_an_empty_one_removes_it() {
        let mut st = LinkState::new();
        assert!(st.set_room_members("B", snapshot("r", &["x"])));
        assert!(
            !st.set_room_members("B", snapshot("r", &["x"])),
            "unchanged"
        );
        assert!(st.set_room_members("C", snapshot("r", &["y"])));
        let mut ids: Vec<String> = st
            .room_members("r")
            .into_iter()
            .flat_map(|room| room.members)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["x".to_owned(), "y".to_owned()]);

        assert!(st.set_room_members("B", snapshot("r", &[])));
        assert_eq!(st.room_members("r"), vec![snapshot("r", &["y"])]);
        assert!(
            !st.set_room_members("B", snapshot("r", &[])),
            "already gone"
        );
    }

    #[test]
    fn a_sibling_roster_reports_the_rooms_it_changed_and_the_ones_it_dropped() {
        let mut st = LinkState::new();
        st.replace_room_members(
            "B",
            vec![snapshot("kept", &["x"]), snapshot("left", &["y"])],
        );

        let changed = st.replace_room_members(
            "B",
            vec![
                snapshot("kept", &["x"]),
                snapshot("new", &["z"]),
                snapshot("empty", &[]),
            ],
        );
        assert_eq!(changed, vec!["left".to_owned(), "new".to_owned()]);
        assert!(st.room_members("left").is_empty());
        assert!(st.room_members("empty").is_empty());

        // A link going down is an empty roster.
        let gone = st.replace_room_members("B", Vec::new());
        assert_eq!(gone, vec!["kept".to_owned(), "new".to_owned()]);
        assert!(!st.remote_members.contains_key("B"));
    }

    #[test]
    fn an_oversized_sibling_snapshot_is_not_kept() {
        let mut st = LinkState::new();
        let many: Vec<String> = (0..=MAX_ROOM_MEMBERS).map(|i| i.to_string()).collect();
        let big = RoomMembersSnapshot {
            room_id: "r".into(),
            members: many.clone(),
            chat_members: many,
            devices: Vec::new(),
        };
        assert!(!st.set_room_members("B", big.clone()));
        assert!(st.replace_room_members("B", vec![big]).is_empty());
        assert!(st.room_members("r").is_empty());
    }

    /// A member that moved to a sibling stays in the room for the clients
    /// still on the node it left: the sibling reports it over the link, and
    /// the report goes away with the link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sibling_reports_its_room_members_and_they_go_with_its_link() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        // A goes away below. Only the larger id accepts, and only the accept
        // side's shutdown closes the connection; a dialer that stops leaves B
        // to find out at the idle timeout, as a node that dies does.
        let (id_a, id_b) = {
            let one = Identity::generate();
            let two = Identity::generate();
            if one.public_id().trim_end_matches('=') > two.public_id().trim_end_matches('=') {
                (one, two)
            } else {
                (two, one)
            }
        };
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());
        let no_repl: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});
        let changed_on_b = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));

        let rooms: LocalRoomsFn = Arc::new(Vec::new);
        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                let link = ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                );
                // A already has someone in "lobby" when the link comes up.
                link.set_room_members_sync(RoomMembersSync {
                    local: Arc::new(|| vec![snapshot("lobby", &["early"])]),
                    changed: Arc::new(|_| {}),
                });
                link
            },
            |mem_b| {
                let link = ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                );
                let changed = Arc::clone(&changed_on_b);
                link.set_room_members_sync(RoomMembersSync {
                    local: Arc::new(Vec::new),
                    changed: Arc::new(move |room: &str| changed.lock().push(room.to_owned())),
                });
                link
            },
            TestRosters {
                rooms: rooms.clone(),
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;

        async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
            for _ in 0..100 {
                if done() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("{what}");
        }

        // The link-up roster.
        wait_for("B never learned A's members at link-up", || {
            link_b.remote_room_members("lobby") == vec![snapshot("lobby", &["early"])]
        })
        .await;

        // A change, as it happens.
        link_a.publish_room_members(snapshot("call", &["moved"]));
        wait_for("B never learned the member that joined A", || {
            link_b.remote_room_members("call") == vec![snapshot("call", &["moved"])]
        })
        .await;
        assert!(changed_on_b.lock().contains(&"call".to_owned()));

        // Gone with the link.
        changed_on_b.lock().clear();
        link_a.shutdown();
        wait_for("B kept A's members after the link went down", || {
            link_b.remote_room_members("call").is_empty()
                && link_b.remote_room_members("lobby").is_empty()
        })
        .await;
        let mut changed = changed_on_b.lock().clone();
        changed.sort();
        assert_eq!(changed, vec!["call".to_owned(), "lobby".to_owned()]);
        link_b.shutdown();
    }

    /// An old link that ends after its sibling has linked again must leave
    /// the new link's entry, rooms and members alone.
    #[test]
    fn an_old_link_ending_leaves_the_newer_link_alone() {
        let mut st = LinkState::new();
        let (old_tx, _old_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (new_tx, _new_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let link = |tx: &mpsc::UnboundedSender<Vec<u8>>| PeerLink {
            tx: tx.clone(),
            version: None,
            source_hash: None,
        };
        st.peers.insert("b".into(), link(&old_tx));
        st.peers.insert("b".into(), link(&new_tx));
        st.remote_subs
            .insert("b".into(), ["room".to_owned()].into_iter().collect());
        assert!(st.set_room_members("b", snapshot("room", &["moved"])));

        assert_eq!(st.drop_link("b", &old_tx), None);
        assert!(st.peers.contains_key("b"));
        assert_eq!(st.members_for_room("room"), vec!["b".to_owned()]);
        assert_eq!(st.room_members("room").len(), 1);

        assert_eq!(st.drop_link("b", &new_tx), Some(vec!["room".to_owned()]));
        assert!(st.peers.is_empty());
        assert!(st.members_for_room("room").is_empty());
        assert!(st.room_members("room").is_empty());
    }

    /// A room file frame sent to a sibling reaches that sibling's sink as
    /// sent, skip list included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_room_file_frame_reaches_the_sibling_it_is_sent_to() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());
        let no_repl: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});
        let got = Arc::new(parking_lot::Mutex::new(Vec::<RoomFileFrame>::new()));
        let rooms: LocalRoomsFn = Arc::new(Vec::new);
        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                let link = ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                );
                let got = Arc::clone(&got);
                link.set_room_file_sink(Arc::new(move |frame| got.lock().push(frame)));
                link
            },
            TestRosters {
                rooms: rooms.clone(),
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;
        for _ in 0..100 {
            link_a.send_room_file(
                &b_pub,
                RoomFileFrame {
                    room_id: "r".into(),
                    message_id: "rf:1".into(),
                    raw: "{\"type\":\"sfu_file_chunk\"}".into(),
                    skip: vec!["bob|7".into()],
                },
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !got.lock().is_empty() {
                break;
            }
        }
        let frame = got.lock().first().cloned().expect("B never got the frame");
        assert_eq!(frame.room_id, "r");
        assert_eq!(frame.message_id, "rf:1");
        assert_eq!(frame.skip, vec!["bob|7".to_owned()]);
        link_a.shutdown();
        link_b.shutdown();
    }

    /// A node that shuts down must end its links on the sibling at once,
    /// whether it dialed them or accepted them. A sibling left holding a dead
    /// link routes room frames, members and keys into it until its idle
    /// timeout: after a redeploy that silenced a failed-over member for over
    /// a minute.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_that_shuts_down_ends_the_link_on_its_sibling_at_once() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        for stop_dialer in [true, false] {
            let id_a = Identity::generate();
            let id_b = Identity::generate();
            let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());
            let no_repl: OnReplicateFn = Arc::new(|_| {});
            let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
            let no_auth: OnPeerAuthFn = Arc::new(|_| {});
            let no_root: OnSpaceRootFn = Arc::new(|_| {});
            let rooms: LocalRoomsFn = Arc::new(Vec::new);
            let new_link = |id: &Identity| {
                let (id, repl, roster, auth, root) = (
                    id.clone(),
                    no_repl.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                );
                move |mem| {
                    ClusterLink::new(
                        id.clone(),
                        mem,
                        repl.clone(),
                        roster.clone(),
                        auth.clone(),
                        root.clone(),
                    )
                }
            };
            let (link_a, link_b) = start_two_node_link(
                &a_pub,
                &b_pub,
                new_link(&id_a),
                new_link(&id_b),
                TestRosters {
                    rooms: rooms.clone(),
                    roster: no_roster(),
                    roots: Arc::new(Vec::new),
                },
                TestRosters {
                    rooms,
                    roster: no_roster(),
                    roots: Arc::new(Vec::new),
                },
            )
            .await;
            let linked = |link: &ClusterLink| !link.state.read().peers.is_empty();
            for _ in 0..100 {
                if linked(&link_a) && linked(&link_b) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(linked(&link_a) && linked(&link_b), "the link never came up");

            // The smaller id dials.
            let a_dials = a_pub.trim_end_matches('=') < b_pub.trim_end_matches('=');
            let (stopped, survivor) = if a_dials == stop_dialer {
                (&link_a, &link_b)
            } else {
                (&link_b, &link_a)
            };
            stopped.shutdown();
            for _ in 0..60 {
                if !linked(survivor) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(
                !linked(survivor),
                "the sibling still holds the link 3 s after shutdown (stop_dialer={stop_dialer})"
            );
            survivor.shutdown();
        }
    }

    /// A member that fails over to B joins a room B had nobody in. A must
    /// start copying that room's frames to B at once, not at the next
    /// periodic refresh.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_room_gained_after_link_up_is_replicated_without_waiting_for_the_refresh() {
        let _ = rustls::crypto::ring::default_provider().install_default();

        let id_a = Identity::generate();
        let id_b = Identity::generate();
        let (a_pub, b_pub) = (id_a.public_id(), id_b.public_id());
        let received = Arc::new(parking_lot::Mutex::new(Vec::<ReplicatedMsg>::new()));
        let on_b: OnReplicateFn = {
            let r = received.clone();
            Arc::new(move |m| r.lock().push(m))
        };
        let on_a: OnReplicateFn = Arc::new(|_| {});
        let no_roster_rx: OnRoomRosterFn = Arc::new(|_| {});
        let no_auth: OnPeerAuthFn = Arc::new(|_| {});
        let no_root: OnSpaceRootFn = Arc::new(|_| {});
        let b_room_set = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let b_rooms: LocalRoomsFn = {
            let set = Arc::clone(&b_room_set);
            Arc::new(move || set.lock().clone())
        };

        let (link_a, link_b) = start_two_node_link(
            &a_pub,
            &b_pub,
            |mem_a| {
                ClusterLink::new(
                    id_a.clone(),
                    mem_a,
                    on_a.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            |mem_b| {
                ClusterLink::new(
                    id_b.clone(),
                    mem_b,
                    on_b.clone(),
                    no_roster_rx.clone(),
                    no_auth.clone(),
                    no_root.clone(),
                )
            },
            TestRosters {
                rooms: Arc::new(Vec::new),
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
            TestRosters {
                rooms: b_rooms,
                roster: no_roster(),
                roots: Arc::new(Vec::new),
            },
        )
        .await;
        for _ in 0..100 {
            if !link_a.connected_peer_ids().is_empty() && !link_b.connected_peer_ids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Let B's link-up subscriptions (empty) land first.
        tokio::time::sleep(Duration::from_millis(300)).await;

        b_room_set.lock().push("moved-in".to_owned());
        link_b.announce_subscriptions();

        // Well inside the 15 s refresh.
        let mut delivered = false;
        for _ in 0..30 {
            link_a.replicate("moved-in", "m1", "frame");
            if !received.lock().is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(delivered, "A did not learn B's new room until the refresh");
        link_a.shutdown();
        link_b.shutdown();
    }
}
