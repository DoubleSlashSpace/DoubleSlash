//! SFU rooms, group-key lifecycle, and cluster failover.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::{debug, info, warn};

use crate::group_key::GroupKeySource;
use crate::protocol::{MessageType, SignalingMessage};

use super::super::events::ConnectionEvent;
use super::room_scope::{slot_label, DEFAULT_ROOM};
use super::ConnectionManager;

use crate::connection_fallback::{DirectFallbackCoordinator, PendingFallback};

use super::{
    GroupKeyRequest, PendingGroupKeyAck, GROUP_KEY_MAX_ATTEMPTS, GROUP_KEY_REQUEST_BASE_MS,
    GROUP_KEY_REQUEST_MAX_MS, GROUP_KEY_RETRY_INTERVAL_MS, ROOM_JOIN_MAX_ATTEMPTS,
    ROOM_JOIN_RETRY_BASE_MS, ROOM_JOIN_RETRY_MAX_MS, VIDEO_KEYFRAME_REQUEST_INTERVAL,
};

/// The room group-key "elected keyer" tie-break: `me` acts iff it is present
/// in `members` and no other member present sorts before it lexicographically.
/// Every member evaluates this against the same authoritative membership
/// snapshot, so at most one of them distributes for a given snapshot — no
/// fixed "creator" required (see [`ConnectionManager::sync_room_membership`]
/// and `backlog.md` "Crypto — group key reliability").
pub fn is_elected_keyer(members: &[String], me: &str) -> bool {
    // Compare on the un-padded form. Membership is a union of snapshots from
    // several sources, and the relay path carries `public_id` without base64
    // padding while SFU/signaling carry it with — so the same identity can
    // appear as both `A…sg` and `A…sg=`. Compared raw, the un-padded copy
    // sorts *before* the padded one (a prefix is lexicographically smaller),
    // so a node sees "someone earlier than me" that is actually itself, or a
    // receiver rejects the rightful keyer's key as "not elected". The result
    // is a split-brain election: each side keeps its own epoch and every
    // inbound frame fails to open.
    //
    // Safe to normalise: an Ed25519 `public_id` is always 43 base64url chars
    // (44 padded), so no two *distinct* identities can be prefixes of one
    // another. Trimming only ever collapses the two spellings of one identity.
    // A nested fn rather than a closure: a closure returning a borrow of its
    // argument cannot express that the output lives as long as the input.
    fn bare(id: &str) -> &str {
        id.trim_end_matches('=')
    }
    let me_bare = bare(me);
    members.iter().any(|m| bare(m) == me_bare) && !members.iter().any(|m| bare(m) < me_bare)
}

/// Who [`is_elected_keyer`] would elect out of `members`, in the spelling
/// `members` used.
///
/// The boolean form answers "is it me", which is all the distribution paths
/// need. Asking for a key needs the winner's id to address the request to, and
/// it has to be the *membership* spelling: padded and un-padded are the same
/// identity but not the same routing key. Returns `None` for an empty set.
pub fn elected_keyer_for(members: &[String]) -> Option<&String> {
    members
        .iter()
        .min_by(|a, b| a.trim_end_matches('=').cmp(b.trim_end_matches('=')))
}

/// Comma-separated 8-character id prefixes, sorted, for group-key log lines.
fn short_ids(ids: &[String]) -> String {
    let mut short: Vec<&str> = ids.iter().map(|id| &id[..8.min(id.len())]).collect();
    short.sort_unstable();
    short.join(",")
}

/// Delay before the next `SfuGroupKeyRequest` for a room, given how many have
/// already gone unanswered.
///
/// Doubles from [`GROUP_KEY_REQUEST_BASE_MS`] and saturates at
/// [`GROUP_KEY_REQUEST_MAX_MS`].
pub fn group_key_request_backoff(attempts: u32) -> Duration {
    let shifted = GROUP_KEY_REQUEST_BASE_MS.saturating_mul(1u64 << attempts.min(16));
    Duration::from_millis(shifted.min(GROUP_KEY_REQUEST_MAX_MS))
}

/// How far ahead of our epoch an elected keyer's offer may be.
///
/// A member that misses rotations — unreachable through every reseal, or briefly
/// absent from the keyer's membership view — is behind by however many it
/// missed, and its only way back is to take the room's current epoch directly.
/// Admitting nothing past `current + 1` left it deaf in both directions until it
/// restarted, while every other health check stayed green.
///
/// Bounded rather than open so the far half of the `u8` ring still reads as a
/// rollback.
pub const MAX_EPOCH_ADVANCE: u8 = 64;

/// Epoch acceptance once the sender is known to be the elected keyer.
///
/// * No real key yet → accept any epoch (first install / dual-join race heal).
/// * Otherwise the current epoch (reseal after reconnect) or a later one up to
///   [`MAX_EPOCH_ADVANCE`] ahead (rotations we missed). Earlier epochs are
///   refused as rollbacks.
///
/// A forward jump is not a hostile-keyer hole. Only the elected keyer gets this
/// far, and it mints the key: it can silence a room with a bad `current + 1`
/// just as well, so refusing `current + 2` protected nothing.
pub fn accept_group_key_epoch(has_real_key: bool, current_epoch: u8, offered: u8) -> bool {
    if !has_real_key {
        return true;
    }
    offered.wrapping_sub(current_epoch) <= MAX_EPOCH_ADVANCE
}

/// Whether the elected keyer should reopen distribution to a member whose frames
/// are still sealed under `member_epoch` while the room is on `room_epoch`, which
/// became current `epoch_age` ago.
///
/// Distribution gives up after [`GROUP_KEY_MAX_ATTEMPTS`] and nothing re-arms it
/// short of a membership change, so a member unreachable for that long stays on
/// its old epoch indefinitely. Its frames are the evidence.
///
/// Waits out the ordinary distribution first: until that has been acked or given
/// up, an old epoch on the wire is a frame in flight across the rotation, not a
/// member left behind. Never for a member too far behind to take the offer, nor
/// one *ahead* of us — that is `rekey_room_if_behind`'s case.
pub fn should_reseal_to_lagging_member(
    member_epoch: u8,
    room_epoch: u8,
    epoch_age: Duration,
) -> bool {
    let behind = room_epoch.wrapping_sub(member_epoch);
    behind != 0 && behind <= MAX_EPOCH_ADVANCE && epoch_age >= group_key_distribution_window()
}

/// How long one distribution runs before the keyer gives up on a member.
fn group_key_distribution_window() -> Duration {
    Duration::from_millis(GROUP_KEY_RETRY_INTERVAL_MS * u64::from(GROUP_KEY_MAX_ATTEMPTS))
}

/// Whether the elected keyer should mint the first real room key now.
///
/// Defers until at least one *other* member is visible so two solo joiners
/// cannot each mint a different epoch-0 key (dual-keyer bootstrap race).
pub fn should_mint_first_room_key(
    is_elected: bool,
    has_real_key: bool,
    other_member_count: usize,
) -> bool {
    is_elected && !has_real_key && other_member_count > 0
}

/// Fail-closed gate for outbound room E2E content (audio / chat / file chunks).
///
/// Real (distributed) key material is required so the supernode cannot derive
/// the content key from `room_id` alone. The deterministic epoch-0 fallback is
/// intentionally *not* used for outbound sends.
pub fn may_send_room_e2e_content(has_real_key: bool) -> bool {
    has_real_key
}

/// Composite key for pending materialize / private-join / room-store maps.
pub fn room_scope_key(supernode_id: &str, room_id: &str) -> String {
    format!("{supernode_id}:{room_id}")
}

/// Normalize client-supplied `room_type` for `SfuRoomCreate` (unknown → public).
pub fn normalize_room_type(room_type: &str) -> &'static str {
    match room_type.trim().to_ascii_lowercase().as_str() {
        "private" => "private",
        _ => "public",
    }
}

/// Track `pending_materialize` only when replaying a client-owned definition
/// with a known room id (reconnect / GC rematerialize).
pub fn should_track_pending_materialize(materialize_only: bool, room_id: Option<&str>) -> bool {
    materialize_only && room_id.is_some_and(|s| !s.is_empty())
}

/// After a successful `SfuRoomCreated` ack: auto-join + emit `RoomCreated` only
/// for user-initiated creates. Materialize-only, denied, and empty room_id
/// must never auto-join (reconnect must not steal the active voice room).
pub fn should_auto_join_on_room_created(
    denied: bool,
    room_id_empty: bool,
    materialize_only: bool,
) -> bool {
    !denied && !room_id_empty && !materialize_only
}

/// Whether `join_room` should take the private invite round-trip
/// (`JoinRoomWithInvite`) instead of a plain `SfuJoin`.
///
/// Creators self-admit via `creator_id` on any cluster member (RoomRoster).
/// Non-creators present their RoomStore invite token, the secret the room's
/// certificate commits to, so a cold member admits them — even if this
/// session already admitted them on *another* cluster node (`already_admitted`
/// is not host-scoped). Skipping the token after admit-on-A breaks
/// join-on-B/C.
///
/// Shared with the Qt bridge so UI and CM cannot diverge on this policy.
pub fn should_use_private_room_invite(
    _already_admitted: bool,
    is_private: bool,
    is_creator: bool,
    has_invite_token: bool,
) -> bool {
    is_private && !is_creator && has_invite_token
}

/// Cluster-wide union of a room's members across every supernode snapshot.
///
/// `snapshots` is keyed by `"{supernode_id}:{room_id}"` (per-node last-seen
/// member sets, excluding self). Under clustering the same logical room is
/// hosted on multiple members, each with its own snapshot; the union is the
/// authoritative "who is in this room anywhere" set used for keyer election and
/// join/leave diffing, so a peer present on any node is never mistaken for
/// having left. Supernode ids are base64url and room ids hex, so neither
/// contains `':'` — the single separator makes the `":{room_id}"` suffix exact.
pub fn union_members_for_room(
    snapshots: &HashMap<String, HashSet<String>>,
    room_id: &str,
) -> HashSet<String> {
    let suffix = format!(":{room_id}");
    let mut union = HashSet::new();
    for (key, members) in snapshots {
        if key.ends_with(&suffix) {
            union.extend(members.iter().cloned());
        }
    }
    union
}

/// Whether `after` names anyone `before` did not, ignoring how each spelled
/// the id: nodes report the same member padded or not depending on the path.
fn roster_gained(before: &HashSet<String>, after: &HashSet<String>) -> bool {
    let known: HashSet<&str> = before.iter().map(|m| m.trim_end_matches('=')).collect();
    after
        .iter()
        .any(|m| !known.contains(m.trim_end_matches('=')))
}

/// Parameters for `send_room_create`, bundled into one struct to keep the
/// function under clippy's argument-count lint — every field maps 1:1 to a
/// `SfuRoomCreate` wire field or a client-only replay/materialize flag, so
/// there is no natural way to shrink the field count further.
pub(super) struct RoomCreateRequest<'a> {
    pub(super) supernode_id: &'a str,
    pub(super) room_name: &'a str,
    pub(super) room_type: &'a str,
    pub(super) room_id: Option<&'a str>,
    pub(super) creator_id: Option<&'a str>,
    pub(super) materialize_only: bool,
    pub(super) invite_policy: &'a str,
    /// The room's join secret from the room store (empty on first create).
    pub(super) invite_token: &'a str,
    /// The room's certificate from the room store as JSON, or empty.
    pub(super) room_cert: &'a str,
}

/// What to do with a room whose hosting supernode was just lost, given the
/// verified cluster siblings we could move it to.
#[derive(Debug, PartialEq, Eq)]
pub enum FailoverPlan {
    /// No verified sibling advertises a signaling address — nothing to do.
    None,
    /// Resume the room across the cluster. We cannot know which sibling still
    /// has the room materialized (a denied join returns *no* response, so we
    /// can't probe one-at-a-time), so we attempt the rejoin on **every** live
    /// sibling at once — whichever holds the room answers with `SfuMembers`,
    /// the rest silently deny — and arm the not-yet-connected ones for a replay
    /// when they come back.
    Fanout {
        /// Sibling ids with a live session; attempt the rejoin on all now.
        live: Vec<String>,
        /// `(identity_pub, ws_url)` for siblings without a live session; arm
        /// each for a rejoin on its next connect and dial the ones we have no
        /// session task for yet.
        cold: Vec<(String, String)>,
    },
}

/// Plan how a lost room should resume, given `targets` in roster order and a
/// `session` lookup returning `Some(connected)` when we hold a session with
/// that sibling (`None` when we have never dialed it).
///
/// Eager multi-homing keeps a session open to every sibling, so the common case
/// is a non-empty `live` set and an immediate rejoin with no dial and no wait.
pub fn plan_cluster_failover(
    targets: &[(String, String)],
    session: impl Fn(&str) -> Option<bool>,
) -> FailoverPlan {
    if targets.is_empty() {
        return FailoverPlan::None;
    }
    let mut live = Vec::new();
    let mut cold = Vec::new();
    for (id, url) in targets {
        if session(id) == Some(true) {
            live.push(id.clone());
        } else {
            cold.push((id.clone(), url.clone()));
        }
    }
    FailoverPlan::Fanout { live, cold }
}

impl ConnectionManager {
    /// Store the verified cluster siblings of `supernode_id` for failover. The
    /// roster has already been signature-checked against `supernode_id`.
    pub(super) fn record_cluster_members(
        &mut self,
        supernode_id: &str,
        members: &[crate::cluster::ClusterMember],
    ) {
        if members.is_empty() {
            self.cluster_members.remove(supernode_id);
            return;
        }
        self.cluster_members
            .insert(supernode_id.to_owned(), members.to_vec());
        // Log the resolved failover attach points, reusing the same ws scheme as
        // the supernode we're connected to.
        let scheme = self
            .supernodes
            .get(supernode_id)
            .and_then(|sn| sn.ws_url.split("://").next())
            .unwrap_or("ws")
            .to_owned();
        let urls = self.cluster_failover_ws_urls(supernode_id, &scheme);
        debug!(
            "cluster: {} failover attach point(s) for supernode {}: {:?}",
            urls.len(),
            &supernode_id[..12.min(supernode_id.len())],
            urls
        );
        // Surface the verified roster to the UI so it can replay client-owned
        // rooms saved under a sibling's identity onto this supernode too (a
        // cluster presents as one logical supernode to peers).
        let member_ids: Vec<String> = members
            .iter()
            .map(|m| m.identity_pub.trim_end_matches('=').to_owned())
            .collect();
        let relay_addrs = members
            .iter()
            .map(|m| {
                (
                    m.identity_pub.trim_end_matches('=').to_owned(),
                    m.relay_addr.clone(),
                )
            })
            .collect();
        self.emit_event(ConnectionEvent::ClusterMembersUpdated {
            supernode_id: supernode_id.to_owned(),
            members: member_ids,
            relay_addrs,
        });
    }

    /// Proactively open sessions to any verified cluster siblings of
    /// `supernode_id` we don't already have one with. Without this, a peer
    /// that only ever opened one session to the cluster becomes unreachable
    /// the instant that single node goes down — other members can't relay
    /// `EncryptedSignal`/room traffic to it because they have no live session
    /// to route through (`"Relay target ... not connected"` on the supernode).
    /// Reuses the same signature-verified roster `maybe_failover_to_cluster`
    /// uses reactively; this just does it eagerly instead of waiting for our
    /// own room's host to die. Purely a runtime session — does not touch
    /// `PeerStore` trust (same as the existing reactive failover path).
    pub(super) async fn connect_cluster_siblings(&mut self, supernode_id: &str) {
        let scheme = self
            .supernodes
            .get(supernode_id)
            .and_then(|sn| sn.ws_url.split("://").next())
            .unwrap_or("ws")
            .to_owned();
        let targets: Vec<(String, String)> = self
            .cluster_sibling_targets(supernode_id, &scheme)
            .into_iter()
            .filter(|(id, _)| !self.supernodes.contains_key(id))
            .collect();
        for (sibling_id, ws_url) in targets {
            info!(
                "cluster: multi-homing to sibling {} at {} (reachability for cluster failover)",
                &sibling_id[..12.min(sibling_id.len())],
                ws_url
            );
            self.connect_supernode_ws(sibling_id, vec![ws_url]).await;
        }
    }

    /// Ordered WebSocket attach-point URLs for `supernode_id`'s verified
    /// siblings. Pure read of the stored, verified roster.
    pub(super) fn cluster_failover_ws_urls(&self, supernode_id: &str, scheme: &str) -> Vec<String> {
        self.cluster_sibling_targets(supernode_id, scheme)
            .into_iter()
            .map(|(_, url)| url)
            .collect()
    }

    /// Every verified `(sibling_identity_pub, ws_url)` attach point for
    /// `supernode_id`, in roster order. Siblings we already hold a session with
    /// are **included** — failover needs to see them precisely because a live
    /// session is the cheapest place to resume the room.
    pub(super) fn cluster_sibling_targets(
        &self,
        supernode_id: &str,
        scheme: &str,
    ) -> Vec<(String, String)> {
        let Some(members) = self.cluster_members.get(supernode_id) else {
            return Vec::new();
        };
        members
            .iter()
            .map(|m| (m.identity_pub.trim_end_matches('=').to_owned(), m))
            .filter_map(|(id, m)| m.ws_url(scheme).map(|url| (id, url)))
            .collect()
    }

    /// When the supernode hosting our current room is lost, move the room to a
    /// verified cluster sibling. Guarded so the per-retry disconnect storm
    /// triggers this once.
    ///
    /// A denied `SfuJoin` (e.g. the room isn't materialized on that member)
    /// returns *no* response, so we can't probe siblings one at a time. Instead
    /// we fan the rejoin out to **every** live sibling at once: the member that
    /// still holds the room answers with `SfuMembers` (which promotes it to
    /// `current_supernode_id`), and the rest silently deny. Siblings that aren't
    /// connected yet — plus the node we just lost — are armed to replay the join
    /// when they return, so the room only truly dies once no member is reachable.
    pub(super) async fn maybe_failover_to_cluster(&mut self, lost_supernode: &str, room_id: &str) {
        if room_id.is_empty() || self.failover_in_progress.contains(lost_supernode) {
            return;
        }
        let scheme = self
            .supernodes
            .get(lost_supernode)
            .and_then(|sn| sn.ws_url.split("://").next())
            .unwrap_or("ws")
            .to_owned();
        let targets = self.cluster_sibling_targets(lost_supernode, &scheme);
        let plan = plan_cluster_failover(&targets, |id| {
            self.supernodes.get(id).map(|sn| sn.connected)
        });

        let FailoverPlan::Fanout { live, cold } = plan else {
            return; // FailoverPlan::None — no verified sibling to fail over to
        };
        self.failover_in_progress.insert(lost_supernode.to_owned());
        self.current_room_id = room_id.to_owned();
        // Only a node recorded here may confirm the move. Another cluster's
        // copy of this room id (always `default`) must not.
        self.failover_confirm_from.clear();

        // Attempt the rejoin on every live sibling now. Whichever still has the
        // room replies with `SfuMembers`; until one does, point outbound room
        // ops at the first live sibling so they have somewhere to go. The
        // `SfuMembers` handler reassigns `current_supernode_id` to the actual
        // responder (which may differ from this optimistic guess).
        if let Some(first) = live.first() {
            self.current_supernode_id = first.clone();
            self.failover_pending_room = Some(room_id.to_owned());
            info!(
                "Cluster failover: supernode {} lost — attempting rejoin on {} live sibling(s)",
                &lost_supernode[..12.min(lost_supernode.len())],
                live.len()
            );
            for sibling_id in &live {
                if self.queue_room_join(sibling_id, room_id).await {
                    self.failover_confirm_from.insert(sibling_id.clone());
                    self.ensure_room_relay(sibling_id).await;
                }
            }
            if self.failover_confirm_from.is_empty() {
                if cold.is_empty() {
                    self.failover_pending_room = None;
                    self.failover_in_progress.remove(lost_supernode);
                    self.local_join_failed(first, room_id);
                    return;
                }
                self.current_supernode_id.clear();
                self.failover_pending_room = None;
            }
        }

        // Arm every not-yet-live sibling to replay the join when it (re)connects,
        // dialing the ones we have no session task for. The first to come back
        // and accept the room wins, if this room is still the voice selection.
        //
        // Only arm the node we just lost when there is *no* live sibling to fan
        // out to — its return is a valid resume path then. When a fan-out is in
        // flight, arming it would let the fresh, roomless node (post-restart,
        // before roster gossip refills it) hijack a working failover and strand
        // us on `room_absent`. A successful fan-out also disarms these on
        // confirmation, but not arming it here removes the race entirely.
        if self.failover_confirm_from.is_empty() {
            self.pending_failover_rejoin
                .insert(lost_supernode.to_owned(), room_id.to_owned());
            self.failover_confirm_from.insert(lost_supernode.to_owned());
        }
        for (sibling_id, ws_url) in cold {
            self.pending_failover_rejoin
                .insert(sibling_id.clone(), room_id.to_owned());
            self.failover_confirm_from.insert(sibling_id.clone());
            // A sibling with an existing session has a task already retrying on
            // its own backoff; only one we have never dialed needs one spawned.
            if !self.supernodes.contains_key(&sibling_id) {
                self.connect_supernode_ws(sibling_id, vec![ws_url]).await;
            }
        }
    }

    /// Leave `room_id` on every node a failover asked except `kept`.
    ///
    /// The fan-out joins on every live sibling at once, and any sibling holding
    /// the room accepts. Left joined there, we stayed in the room on several
    /// nodes and received each frame once from each of them. Every sibling
    /// reports its members to the rest of the cluster, so leaving the extra
    /// ones is no departure for the others: we are still on `kept`. A leave
    /// sent on the same session as the join is handled after it, and a node
    /// that refused or never got the join ignores it.
    pub(super) async fn leave_other_failover_nodes(
        &mut self,
        asked: &HashSet<String>,
        kept: &str,
        room_id: &str,
    ) {
        let extra: Vec<String> = asked
            .iter()
            .filter(|node| !Self::same_node(node, kept))
            .filter(|node| self.supernodes.get(*node).is_some_and(|s| s.connected))
            .cloned()
            .collect();
        for node in extra {
            self.send_room_leave(&node, room_id).await;
        }
    }

    /// Pad-tolerant node id compare. Two empty ids do not match.
    pub(super) fn same_node(a: &str, b: &str) -> bool {
        !a.is_empty() && (a == b || a.trim_end_matches('=') == b.trim_end_matches('='))
    }

    pub(super) fn confirm_set_has(set: &HashSet<String>, id: &str) -> bool {
        set.iter().any(|known| Self::same_node(known, id))
    }

    /// True when a live failover for `room_id` is waiting on an answer from `sender`.
    pub(super) fn failover_confirmed_by(&self, room_id: &str, sender: &str) -> bool {
        self.failover_pending_room.as_deref() == Some(room_id)
            && Self::confirm_set_has(&self.failover_confirm_from, sender)
    }

    /// Drop saved rejoins and confirmation rights for `room_id` on `supernode_id`'s
    /// cluster. Another cluster's copy of the same room id is left armed.
    fn disarm_failover_cluster(&mut self, supernode_id: &str, room_id: &str) {
        let cluster = self.cluster_member_ids(supernode_id);
        let in_cluster = |node: &str| {
            Self::same_node(supernode_id, node)
                || cluster.iter().any(|id| Self::same_node(id, node))
        };
        self.pending_failover_rejoin
            .retain(|node, r| !(r == room_id && in_cluster(node)));
        let pending_is_room = self.failover_pending_room.as_deref() == Some(room_id);
        // A cold failover never sets `failover_pending_room`. Its confirm set
        // still names this cluster, and a leave has to drop those too.
        if pending_is_room || self.failover_pending_room.is_none() {
            self.failover_confirm_from.retain(|id| !in_cluster(id));
            if pending_is_room && self.failover_confirm_from.is_empty() {
                self.failover_pending_room = None;
            }
        }
    }

    /// An explicit voice join replaces whatever failover was in flight.
    pub(super) fn take_over_voice_selection(&mut self) {
        self.pending_failover_rejoin.clear();
        self.failover_pending_room = None;
        self.failover_confirm_from.clear();
    }

    /// True when `room_id` is still the voice room a returning `peer_id` may resume.
    ///
    /// Host empty: every sibling was down and the user has not left or switched.
    /// Host is `peer_id`: that node is already the selection. Both in the confirm
    /// set: a live fan-out is still waiting, and the first returning sibling wins.
    fn failover_resume_still_selected(&self, peer_id: &str, room_id: &str) -> bool {
        if self.current_room_id != room_id {
            return false;
        }
        if self.current_supernode_id.is_empty()
            || Self::same_node(&self.current_supernode_id, peer_id)
        {
            return true;
        }
        Self::confirm_set_has(&self.failover_confirm_from, peer_id)
            && Self::confirm_set_has(&self.failover_confirm_from, &self.current_supernode_id)
    }

    /// Adopt a saved rejoin now that `peer_id` is connected, when that room is
    /// still the voice selection.
    pub(super) async fn resume_pending_failover(&mut self, peer_id: &str) {
        let Some(room_id) = self.pending_failover_rejoin.remove(peer_id) else {
            return;
        };
        if !self.failover_resume_still_selected(peer_id, &room_id) {
            info!(
                "Cluster failover: room {} is no longer the voice selection; not resuming on {}",
                &room_id[..12.min(room_id.len())],
                &peer_id[..12.min(peer_id.len())]
            );
            return;
        }
        info!(
            "Cluster failover: resuming room {} on sibling {}",
            &room_id[..12.min(room_id.len())],
            &peer_id[..12.min(peer_id.len())]
        );
        // This node won. Disarm the rest of its cluster so a later sibling
        // does not seize the room, and drop a live fan-out that was waiting
        // on this same cluster. Another cluster's rejoins for the same room
        // id stay armed.
        self.disarm_failover_cluster(peer_id, &room_id);
        self.current_supernode_id = peer_id.to_owned();
        self.current_room_id = room_id.clone();
        if !self.send_room_join(peer_id, &room_id).await {
            return;
        }
        self.ensure_room_relay(peer_id).await;
        // This resume disarms the failover confirm, so the roster that comes
        // back will not replay the watch set. Say it here, while the join is
        // already on the wire.
        self.resend_video_subscriptions().await;
        self.emit_event(ConnectionEvent::RoomFailedOver {
            supernode_id: peer_id.to_owned(),
            room_id,
        });
    }

    /// Seal `inner` into an `EncryptedSignal` envelope addressed to `member_pub`
    /// (a room member's public_id, which *is* their Ed25519 identity key), using
    /// the deterministic pairwise key. Unlike [`Self::maybe_wrap_for_relay`] this
    /// does not consult the peer store, so it works for room members we have no
    /// prior relationship with. The supernode routes the envelope by `target` and
    /// never sees the sealed group key. Returns the signed envelope to dispatch.
    pub(super) fn seal_signal_to_member(
        &self,
        inner: &SignalingMessage,
        member_pub: &str,
    ) -> Option<SignalingMessage> {
        let inner_json = inner.to_json().ok()?;
        let key = self.identity.derive_pairwise_relay_key(member_pub).ok()?;
        let ciphertext = crate::crypto::encrypt_blob(&key, inner_json.as_bytes()).ok()?;
        let ciphertext_b64 = crate::crypto::b64url_encode(&ciphertext);
        let mut env =
            SignalingMessage::new(MessageType::EncryptedSignal, self.identity.public_id());
        env.target = Some(member_pub.to_owned());
        env.source_device = self.device_id;
        env.target_device = inner.target_device;
        env.payload
            .insert("ciphertext".to_owned(), Value::String(ciphertext_b64));
        Some(env)
    }

    /// Owner: seal the group key for `(slot, epoch)` to each member and send
    /// it (inside an `EncryptedSignal` envelope) so the supernode forwards it
    /// blind. `members` must already exclude ourselves. The message names the
    /// slot's room, and for the public room its cluster (see [`super::room_scope`]).
    ///
    /// The **inner** `SfuGroupKey` is Ed25519-signed before sealing. The
    /// receiver unwraps the envelope and re-dispatches the inner message through
    /// the full inbound pipeline (signature + freshness + replay). An unsigned
    /// inner is dropped as "signature missing", so the peer never installs the
    /// epoch key, stays on the deterministic fallback, and E2E room audio is
    /// silenced for both sides (keyer seals under the real key; peer cannot open).
    ///
    /// Each successful send is tracked in [`Self::pending_group_key_acks`] until
    /// the member returns a sealed `SfuGroupKeyAck` (or we give up / they leave).
    /// Lost envelopes are re-sealed on a short timer — see
    /// [`Self::retry_pending_group_keys`].
    pub(super) async fn distribute_group_key(
        &mut self,
        slot: &str,
        epoch: u8,
        key: &[u8; 32],
        members: &[String],
    ) {
        let sender = self.identity.public_id();
        let key_b64 = crate::crypto::b64url_encode(key);
        for member in members {
            let mut inner = SignalingMessage::new(MessageType::SfuGroupKey, sender.clone());
            inner.source_device = self.device_id;
            self.put_slot_room(slot, &mut inner.payload);
            inner
                .payload
                .insert("epoch".to_owned(), Value::Number((epoch as u64).into()));
            inner
                .payload
                .insert("key".to_owned(), Value::String(key_b64.clone()));
            // Sign inner before seal — see doc comment above.
            let Ok(canonical) = inner.canonical_bytes() else {
                warn!(
                    "[group-key] could not canonicalize SfuGroupKey for {}",
                    &member[..8.min(member.len())]
                );
                continue;
            };
            let sig = self.identity.sign(&canonical);
            use base64::Engine;
            inner.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
            if let Some(env) = self.seal_signal_to_member(&inner, member) {
                self.dispatch_outbound(env).await;
                let now = std::time::Instant::now();
                self.pending_group_key_acks
                    .entry((slot.to_owned(), member.clone()))
                    .and_modify(|p| {
                        p.epoch = epoch;
                        p.last_sent = now;
                        p.attempts = p.attempts.saturating_add(1);
                    })
                    .or_insert(PendingGroupKeyAck {
                        epoch,
                        last_sent: now,
                        attempts: 1,
                    });
            } else {
                warn!(
                    "[group-key] could not seal group key to {}",
                    &member[..8.min(member.len())]
                );
            }
        }
    }

    /// Whether to install a sealed `SfuGroupKey` from `sender` for `slot` at
    /// `epoch`. Requires the sender to be in the room's membership as we hold
    /// it (or to be us, on another device), to be the elected keyer of that
    /// membership, and the epoch to pass [`accept_group_key_epoch`]: current or
    /// ahead by at most [`MAX_EPOCH_ADVANCE`], or any epoch when we have no real
    /// key yet.
    ///
    /// A sender we do not list is refused even while our snapshot is empty.
    /// Counting them in would elect anyone whose id sorts first: a fresh
    /// identity is cheap, and a supernode that pushed such a key to members
    /// could open the room content it forwards. A real keyer our roster has
    /// not caught up with reseals every 750 ms, and once the roster lists them
    /// our own key request asks them directly.
    pub(super) fn accept_group_key_from(
        &self,
        sender: &str,
        device: Option<doubleslash_features::DeviceId>,
        slot: &str,
        epoch: u8,
    ) -> bool {
        if !self.elected_room_device(slot, sender, device) {
            return false;
        }
        let me = self.identity.public_id();
        let bare = |id: &str| id.trim_end_matches('=').to_owned();
        let union = self.slot_members(slot);
        if bare(sender) != bare(&me) && !union.iter().any(|m| bare(m) == bare(sender)) {
            warn!(
                "[group-key] refusing key for room {} from {}: not in its membership ({} listed)",
                slot_label(slot),
                &sender[..12.min(sender.len())],
                union.len()
            );
            return false;
        }
        let mut present: Vec<String> = union.into_iter().collect();
        present.push(me);
        if !is_elected_keyer(&present, sender) {
            // Say *why*. A rejection here is indistinguishable from a hostile
            // key push unless the membership snapshot is visible, and the
            // usual cause is a benign disagreement about who is in the room.
            let mut sorted: Vec<&str> = present.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            warn!(
                "[group-key] not electing {} for room {}: membership snapshot is [{}]",
                &sender[..12.min(sender.len())],
                slot_label(slot),
                sorted
                    .iter()
                    .map(|id| &id[..12.min(id.len())])
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return false;
        }
        let has_real = self.group_keys.has_real_key(slot);
        let cur = self.group_keys.current_epoch(slot);
        accept_group_key_epoch(has_real, cur, epoch)
    }

    /// Member → keyer: confirm we installed `(slot, epoch)`. Sealed the same
    /// way as `SfuGroupKey` so the supernode never sees the ack in the clear.
    pub(super) async fn send_group_key_ack(&mut self, slot: &str, epoch: u8, keyer: &str) {
        let mut inner =
            SignalingMessage::new(MessageType::SfuGroupKeyAck, self.identity.public_id());
        inner.source_device = self.device_id;
        self.put_slot_room(slot, &mut inner.payload);
        inner
            .payload
            .insert("epoch".to_owned(), Value::Number((epoch as u64).into()));
        let Ok(canonical) = inner.canonical_bytes() else {
            warn!(
                "[group-key] could not canonicalize SfuGroupKeyAck for {}",
                &keyer[..8.min(keyer.len())]
            );
            return;
        };
        let sig = self.identity.sign(&canonical);
        use base64::Engine;
        inner.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
        if let Some(env) = self.seal_signal_to_member(&inner, keyer) {
            self.dispatch_outbound(env).await;
        } else {
            warn!(
                "[group-key] could not seal SfuGroupKeyAck to {}",
                &keyer[..8.min(keyer.len())]
            );
        }
    }

    /// Member → keyer: ask for the current epoch of `room_id`'s key.
    ///
    /// Sent when we are in a room's membership but hold no real key for it. The
    /// keyer distributes on join/leave *edges* and on seeing a frame sealed
    /// under an old epoch, and a member that restarts produces neither: it never
    /// left the cluster-wide union, so no edge fires, and it cannot send a frame
    /// because every room send fails closed without a key. Asking is the only
    /// move it has left.
    ///
    /// Also sent when we hold a key but the room has moved past it — we have
    /// seen frames under an epoch we cannot open. A member that missed a
    /// rotation and only *listens* is otherwise stuck until the next membership
    /// change: its stale epoch never reaches the wire, so the keyer's
    /// lagging-member reseal has nothing to notice it by.
    ///
    /// Addressed to the elected keyer *identity*, not a device — device routing
    /// fans it to all of that identity's endpoints and the one that is the
    /// elected device answers, exactly as `SfuGroupKeyAck` already behaves.
    /// When that identity is ours and another of our devices is elected, the
    /// own-device handoff is re-asked instead.
    pub(super) async fn request_group_key(&mut self, slot: &str) {
        // Holding the room's key is the whole point; stop asking the moment we
        // do. An old epoch does not count once the wire shows a newer one.
        if self.group_keys.has_real_key(slot) && !self.group_keys.is_behind(slot) {
            self.group_key_requests.remove(slot);
            return;
        }
        let me = self.identity.public_id();
        let union = self.slot_members(slot);
        if union.is_empty() {
            // Nobody to ask. Alone in the room is not a strand: whoever else
            // shows up will trigger an ordinary join-edge distribution.
            self.group_key_requests.remove(slot);
            return;
        }
        let mut present: Vec<String> = union.into_iter().collect();
        present.push(me.clone());
        let Some(keyer) = elected_keyer_for(&present) else {
            return;
        };
        let own_identity_keys = keyer.trim_end_matches('=') == me.trim_end_matches('=');
        if own_identity_keys
            && (self.elected_room_device(slot, &me, self.device_id)
                || !present
                    .iter()
                    .any(|m| m.trim_end_matches('=') != me.trim_end_matches('=')))
        {
            // We are the keyer device: minting is `sync_room_membership`'s job
            // (it waits for a second member first), and asking ourselves is not
            // a path. Or only our own devices are here, which is not a strand.
            self.group_key_requests.remove(slot);
            return;
        }
        let keyer = keyer.clone();

        let now = Instant::now();
        let attempts = match self.group_key_requests.get(slot) {
            Some(req)
                if now.duration_since(req.last_sent) < group_key_request_backoff(req.attempts) =>
            {
                return;
            }
            Some(req) => req.attempts.saturating_add(1),
            None => 0,
        };

        if own_identity_keys {
            // Another device of ours keys this room, and keys pass between our
            // own devices through the roster- and challenge-bound handoff, not
            // `SfuGroupKeyRequest`. That round may already have settled on an
            // answer the sibling gave before it held a key, which left this
            // device unable to open or send room frames until the next rotation.
            if !self.reopen_own_room_key_round(slot) {
                return;
            }
            info!(
                "[group-key] no key for room {}; asking our elected device (attempt {})",
                slot_label(slot),
                attempts + 1
            );
            self.request_own_room_key(slot).await;
            self.group_key_requests.insert(
                slot.to_owned(),
                GroupKeyRequest {
                    last_sent: now,
                    attempts,
                },
            );
            return;
        }

        let mut inner =
            SignalingMessage::new(MessageType::SfuGroupKeyRequest, self.identity.public_id());
        inner.source_device = self.device_id;
        self.put_slot_room(slot, &mut inner.payload);
        let Ok(canonical) = inner.canonical_bytes() else {
            warn!(
                "[group-key] could not canonicalize SfuGroupKeyRequest for room {}",
                slot_label(slot)
            );
            return;
        };
        let sig = self.identity.sign(&canonical);
        use base64::Engine;
        inner.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
        let Some(env) = self.seal_signal_to_member(&inner, &keyer) else {
            warn!(
                "[group-key] could not seal SfuGroupKeyRequest to {}",
                &keyer[..8.min(keyer.len())]
            );
            return;
        };
        info!(
            "[group-key] no key for room {}; asking keyer {} (attempt {})",
            slot_label(slot),
            &keyer[..8.min(keyer.len())],
            attempts + 1
        );
        self.dispatch_outbound(env).await;
        self.group_key_requests.insert(
            slot.to_owned(),
            GroupKeyRequest {
                last_sent: now,
                attempts,
            },
        );
    }

    /// Re-ask for every room we are in but hold no key for. Called on the same
    /// short timer as [`Self::retry_pending_group_keys`].
    ///
    /// Membership updates alone are not enough to drive this: a member that
    /// restarts into a quiet room gets its `SfuMembers` burst at join and then
    /// nothing, so a keyer that was briefly unable to answer would never be
    /// asked again. The timer is what makes the recovery eventual rather than
    /// dependent on someone else moving.
    pub(super) async fn retry_group_key_requests(&mut self) {
        if self.group_key_requests.is_empty() && self.room_group_members.is_empty() {
            return;
        }
        let slots = self.member_slots();
        // Rooms we have asked about but no longer have any snapshot for: drop
        // the backoff state rather than leave it to age forever.
        self.group_key_requests
            .retain(|slot, _| slots.contains(slot));
        for slot in slots {
            self.request_group_key(&slot).await;
        }
    }

    /// Keyer → member: serve an `SfuGroupKeyRequest` for `slot`.
    ///
    /// Hands out the current epoch and nothing older, to a peer the room's
    /// authoritative membership already contains — so it reveals nothing the
    /// requester could not receive by rejoining, and a non-member gets nothing
    /// at all. The outer `EncryptedSignal` has already proved `sender` holds the
    /// identity it claims.
    pub(super) async fn serve_group_key_request(&mut self, slot: &str, sender: &str) {
        let union = self.slot_members(slot);
        // Membership can spell one id padded or not. Seal and track under the
        // spelling membership uses, as every other distribution does.
        let Some(member) = union
            .iter()
            .find(|m| m.trim_end_matches('=') == sender.trim_end_matches('='))
            .cloned()
        else {
            debug!(
                "[group-key] key request from {} for room {}: not a member — ignoring",
                &sender[..8.min(sender.len())],
                slot_label(slot)
            );
            return;
        };
        let me = self.identity.public_id();
        let mut present: Vec<String> = union.into_iter().collect();
        present.push(me.clone());
        if !is_elected_keyer(&present, &me)
            || !self.elected_room_device(slot, &me, self.device_id)
            || !self.own_room_key_ready(slot)
        {
            // Not ours to answer. The elected device got the same request —
            // device routing fanned it to every endpoint of this identity.
            return;
        }
        if !self.group_keys.has_real_key(slot) {
            // We are elected but hold nothing yet. `sync_room_membership` mints
            // once a second member is visible, and the requester is that member,
            // so this resolves itself on the next snapshot.
            return;
        }
        let epoch = self.group_keys.current_epoch(slot);
        let pending = (slot.to_owned(), member.clone());
        if self
            .pending_group_key_acks
            .get(&pending)
            .is_some_and(|p| p.epoch == epoch)
        {
            // Already on its way; the retry timer owns it.
            return;
        }
        let Some(key) = self.group_keys.epoch_key(slot, epoch) else {
            return;
        };
        info!(
            "[group-key] {} asked for room {}'s key; sealing epoch {}",
            &member[..8.min(member.len())],
            slot_label(slot),
            epoch
        );
        // A fresh distribution, not one more attempt at a stale one.
        self.pending_group_key_acks.remove(&pending);
        self.distribute_group_key(slot, epoch, &key, &[member])
            .await;
    }

    /// Reseal any un-acked group keys (lost EncryptedSignal / offline peer).
    /// Called on a short timer from the connection manager run loop.
    pub(super) async fn retry_pending_group_keys(&mut self) {
        if self.pending_group_key_acks.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let interval = Duration::from_millis(GROUP_KEY_RETRY_INTERVAL_MS);
        let me = self.identity.public_id();

        let mut drop_keys: Vec<(String, String)> = Vec::new();
        let mut retries: Vec<(String, String, u8)> = Vec::new();

        for ((slot, member), pending) in &self.pending_group_key_acks {
            let union = self.slot_members(slot);
            if !union.contains(member) {
                drop_keys.push((slot.clone(), member.clone()));
                continue;
            }
            let mut present: Vec<String> = union.iter().cloned().collect();
            present.push(me.clone());
            if !is_elected_keyer(&present, &me)
                || !self.elected_room_device(slot, &me, self.device_id)
                || !self.own_room_key_ready(slot)
            {
                // Another peer is now keyer — they will distribute.
                drop_keys.push((slot.clone(), member.clone()));
                continue;
            }
            if pending.attempts >= GROUP_KEY_MAX_ATTEMPTS {
                warn!(
                    "[group-key] giving up waiting for ack from {} room {} epoch {} after {} attempts",
                    &member[..8.min(member.len())],
                    slot_label(slot),
                    pending.epoch,
                    pending.attempts
                );
                drop_keys.push((slot.clone(), member.clone()));
                continue;
            }
            if now.duration_since(pending.last_sent) >= interval {
                retries.push((slot.clone(), member.clone(), pending.epoch));
            }
        }

        for k in drop_keys {
            self.pending_group_key_acks.remove(&k);
        }

        for (slot, member, epoch) in retries {
            let Some(key) = self.group_keys.epoch_key(&slot, epoch) else {
                // Key material gone (forgot / rotated out of retention) — stop.
                self.pending_group_key_acks.remove(&(slot, member));
                continue;
            };
            debug!(
                "[group-key] resealing epoch {} to {} for room {} (awaiting ack)",
                epoch,
                &member[..8.min(member.len())],
                slot_label(&slot)
            );
            self.distribute_group_key(&slot, epoch, &key, &[member])
                .await;
        }
    }

    /// Retry `SfuJoin`s denied with the transient `room_absent` reason.
    ///
    /// A cluster member only knows a room exists if it was created there or
    /// gossiped to it via `RoomRoster`, which is pushed once the member's
    /// `cluster_link` to the room's home node comes up — not on demand. A
    /// member that just restarted can deny a join for a room that lives
    /// elsewhere in the cluster for as long as that link takes to
    /// reconnect. Retrying the same join with backoff bridges that window
    /// instead of surfacing a hard failure the instant it opens. Called on a
    /// short timer from the connection manager run loop.
    pub(super) async fn retry_pending_room_joins(&mut self) {
        if self.pending_room_join_retries.is_empty() {
            return;
        }
        let now = std::time::Instant::now();

        let mut stale: Vec<(String, String)> = Vec::new();
        let mut exhausted: Vec<(String, String)> = Vec::new();
        let mut due: Vec<(String, String)> = Vec::new();

        for ((supernode_id, room_id), pending) in &self.pending_room_join_retries {
            if !self.supernodes.contains_key(supernode_id) {
                // Session gone; WsDisconnected handling covers surfacing this.
                stale.push((supernode_id.clone(), room_id.clone()));
                continue;
            }
            if pending.attempts >= ROOM_JOIN_MAX_ATTEMPTS {
                exhausted.push((supernode_id.clone(), room_id.clone()));
                continue;
            }
            let delay_ms = ROOM_JOIN_RETRY_BASE_MS
                .saturating_mul(1u64 << u32::from(pending.attempts))
                .min(ROOM_JOIN_RETRY_MAX_MS);
            if now.duration_since(pending.last_sent) >= Duration::from_millis(delay_ms) {
                due.push((supernode_id.clone(), room_id.clone()));
            }
        }

        for k in stale {
            self.pending_room_join_retries.remove(&k);
        }
        for (supernode_id, room_id) in exhausted {
            self.pending_room_join_retries
                .remove(&(supernode_id.clone(), room_id.clone()));
            warn!(
                "giving up on room_absent join for room {} on {} — room never materialized there",
                room_id,
                &supernode_id[..8.min(supernode_id.len())]
            );
            self.emit_event(ConnectionEvent::RoomJoinRejected {
                supernode_id,
                room_id,
                reason: "room_absent".to_owned(),
            });
        }

        for (supernode_id, room_id) in due {
            if let Some(pending) = self
                .pending_room_join_retries
                .get_mut(&(supernode_id.clone(), room_id.clone()))
            {
                pending.attempts += 1;
                pending.last_sent = now;
            }
            debug!(
                "retrying room_absent join for room {} on {}",
                room_id,
                &supernode_id[..8.min(supernode_id.len())]
            );
            if !self.send_room_join(&supernode_id, &room_id).await {
                continue;
            }
            // A retry that finally lands has to carry the watch set too. The
            // copies sent with the denied joins were dropped with them.
            self.resend_video_subscriptions().await;
        }
    }

    /// Reconcile a room's group key against the current, authoritative member
    /// set. Any member holding real (distributed) key material for `room_id`
    /// — not just whoever created it — can act as its "keyer": it bootstraps
    /// the first epoch, rotates on departure (forward secrecy / PCS), or seals
    /// the current epoch to newcomers. Exactly one member acts via a
    /// deterministic tie-break (the lexicographically smallest `public_id`
    /// currently present) — every member computes the same winner from the same
    /// authoritative set, so this needs no fixed "creator" at all, which is what
    /// lets it also cover the built-in `default` room (no client-side creator).
    ///
    /// The membership set is the **cluster-wide union** across every supernode
    /// we're multi-homed to, not the single `supernode_id` snapshot that carried
    /// this update. That matters under clustering: the same logical room is
    /// hosted on several members, and each sends its own `SfuMembers`. If we
    /// diffed a single node's snapshot, a peer that had merely not yet joined on
    /// *this* node (but is present on a sibling) would look like a departure and
    /// trigger a **spurious key rotation**, advancing the epoch and stranding
    /// that peer on stale key material — silencing E2E audio. Diffing the union
    /// means a member counts as present while on any node, and a rotation fires
    /// only on a true, cluster-wide leave.
    pub(super) async fn sync_room_membership(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        members: &[String],
    ) {
        let room_key = format!("{supernode_id}:{room_id}");
        let me = self.identity.public_id();
        // The cluster's copy of the room. Only the built-in public room needs
        // this: every node hosts one, and an unrelated node's is another room.
        let slot = self.claim_key_slot(supernode_id, room_id);
        let slot = slot.as_str();

        // Cluster-wide union of this room's members BEFORE applying this node's
        // snapshot, then apply the snapshot and recompute. Snapshots exclude us,
        // so the union does too.
        let union_old = self.slot_members(slot);
        let has_sibling = self.device_id.is_some() && self.room_devices(slot, &me).len() > 1;
        let node_new: HashSet<String> = members
            .iter()
            .filter(|m| **m != me || has_sibling)
            .cloned()
            .collect();
        self.room_group_members.insert(room_key, node_new);
        let union_new = self.slot_members(slot);
        self.request_own_room_key(slot).await;

        // Keyer election over the union (plus us): only the deterministic winner
        // across the whole cluster distributes, so members never disagree on who
        // keys or race competing epochs once they share a view.
        let mut present: Vec<String> = union_new.iter().cloned().collect();
        present.push(me.clone());
        let elected = is_elected_keyer(&present, &me);
        let elected_device = self.elected_room_device(slot, &me, self.device_id);
        let own_ready = self.own_room_key_ready(slot);
        if !elected || !elected_device || !own_ready {
            if elected && elected_device && !own_ready {
                // This device should key the room, but its own-device handoff has
                // not settled. That handoff is otherwise silent, so say so.
                tracing::debug!(
                    "[group-key] room {}: waiting on own-device key handoff before keying (own_devices={})",
                    slot_label(slot),
                    self.room_devices(slot, &me).len()
                );
            }
            // Not the keyer: drop any pending seals we queued while we briefly
            // thought we were (solo bootstrap race). Keep installed key material
            // until a legitimate keyer's SfuGroupKey overwrites it.
            self.pending_group_key_acks.retain(|(r, _), _| r != slot);
            // If we are in this room holding no key, say so. The keyer only
            // distributes on membership edges and on frames sealed under an old
            // epoch, and a member that restarted produces neither — it never
            // left the union, and it cannot send while unkeyed.
            self.request_group_key(slot).await;
            return;
        }

        let departed: Vec<String> = union_old.difference(&union_new).cloned().collect();
        let removed = !departed.is_empty();
        let added: Vec<String> = union_new.difference(&union_old).cloned().collect();
        if removed || !added.is_empty() {
            // The keyer's view of the union is what every rotation is computed
            // from, and a member it briefly drops misses that rotation. Record
            // which node's snapshot moved it and what each node held, so a
            // stranded member can be traced to the edge that stranded it.
            info!(
                "[group-key] keyer view of room {} changed via {}: -[{}] +[{}] now {} member(s); per node {}",
                slot_label(slot),
                &supernode_id[..8.min(supernode_id.len())],
                short_ids(&departed),
                short_ids(&added),
                union_new.len(),
                self.room_snapshot_sizes(slot)
            );
        }

        // Drop pending acks for members who left this room entirely.
        self.pending_group_key_acks
            .retain(|(r, m), _| r != slot || union_new.contains(m));

        // Defer first real-key generation until at least one *other* member is
        // present. Solo minting was the dual-keyer bootstrap race: both peers
        // join alone, each mint a different epoch-0 key, then cannot open each
        // other's audio until a later reseal. Waiting for a non-empty union
        // means only the elected keyer mints once both are visible.
        let has_real = self.group_keys.has_real_key(slot);
        if should_mint_first_room_key(true, has_real, union_new.len()) {
            // First keying: generate epoch 0 and seal to everyone present.
            // (Caller already established we are elected keyer.)
            let (epoch, key) = self.group_keys.new_owner_epoch(slot);
            let all: Vec<String> = union_new.iter().cloned().collect();
            info!(
                "[group-key] minting epoch {} for room {} to [{}]",
                epoch,
                slot_label(slot),
                short_ids(&all)
            );
            self.distribute_group_key(slot, epoch, &key, &all).await;
        } else if has_real && removed {
            // A member left the cluster entirely → rotate for forward secrecy
            // and reseal to the rest.
            let (epoch, key) = self.group_keys.rotate(slot);
            let all: Vec<String> = union_new.iter().cloned().collect();
            info!(
                "[group-key] rotating room {} to epoch {} after [{}] left; sealing to [{}]",
                slot_label(slot),
                epoch,
                short_ids(&departed),
                short_ids(&all)
            );
            // Stale-epoch pendings for this room are obsolete after rotate.
            self.pending_group_key_acks.retain(|(r, _), _| r != slot);
            self.distribute_group_key(slot, epoch, &key, &all).await;
        } else if has_real && !added.is_empty() {
            // Pure join(s) → seal the current epoch to the newcomers only.
            let epoch = self.group_keys.current_epoch(slot);
            if let Some(key) = self.group_keys.epoch_key(slot, epoch) {
                self.distribute_group_key(slot, epoch, &key, &added).await;
            }
        }
        // else: elected but alone (or still no real key and no others) — wait.
    }

    /// `node=size` for every supernode snapshot of `slot`, for log lines.
    fn room_snapshot_sizes(&self, slot: &str) -> String {
        let mut sizes: Vec<String> = self
            .room_group_members
            .iter()
            .filter_map(|(key, members)| {
                let (node, _) = key.split_once(':')?;
                self.scope_in_slot(key, slot)
                    .then(|| format!("{}={}", &node[..8.min(node.len())], members.len()))
            })
            .collect();
        sizes.sort_unstable();
        sizes.join(" ")
    }

    /// A room frame from `sender` sealed under `epoch` would not open.
    ///
    /// The frame is the only evidence of where the room's keying actually is,
    /// so every room content path — chat, voice, video, shared audio, files —
    /// routes its failure here rather than just dropping it. Which side is
    /// behind decides who moves: a keyer behind the room mints above it, a
    /// member behind it asks the keyer, and a sender behind us is resealed to.
    pub(super) async fn on_unopenable_room_frame(&mut self, slot: &str, sender: &str, epoch: u8) {
        self.group_keys.note_observed_epoch(slot, epoch);
        self.rekey_room_if_behind(slot).await;
        self.request_group_key(slot).await;
        self.reseal_to_lagging_member(slot, sender, epoch).await;
    }

    /// Catch up when the room has moved to an epoch we cannot open.
    ///
    /// A keyer holds its epochs in memory by design - room chat is re-encrypted
    /// at rest and audio is ephemeral, so nothing needs to survive a restart.
    /// But `accept_group_key_epoch` cannot tell a restarted keyer from a
    /// rollback attempt, so a keyer that comes back at epoch 0 offers something
    /// every member still running refuses, silently, until it gives up. The
    /// room is then wedged: the keyer keeps offering an epoch nobody will take
    /// and nobody else will mint, because the keyer is elected.
    ///
    /// The way out is to stay monotonic rather than to persist keys. A frame we
    /// cannot open tells us the epoch the room is actually on, so the keyer
    /// mints above it and distributes. Members accept that as the ordinary
    /// `current + 1` rotation, which is exactly what it is.
    ///
    /// No-op unless we are the elected keyer and genuinely behind.
    pub(super) async fn rekey_room_if_behind(&mut self, slot: &str) {
        if !self.group_keys.is_behind(slot) {
            return;
        }
        let me = self.identity.public_id();
        let union = self.slot_members(slot);
        let mut present: Vec<String> = union.iter().cloned().collect();
        present.push(me.clone());
        if !is_elected_keyer(&present, &me)
            || !self.elected_room_device(slot, &me, self.device_id)
            || !self.own_room_key_ready(slot)
        {
            // Someone else keys this room; they will distribute and we will be
            // sent the epoch we are missing.
            return;
        }
        if union.is_empty() {
            // Alone. Minting here is the dual-keyer bootstrap race again.
            return;
        }

        let (epoch, key) = self.group_keys.rotate(slot);
        info!(
            "[group-key] room {} moved ahead of us; minting epoch {} for {} member(s)",
            slot_label(slot),
            epoch,
            union.len()
        );
        // Anything pending was for an epoch the room has already passed.
        self.pending_group_key_acks.retain(|(r, _), _| r != slot);
        let all: Vec<String> = union.iter().cloned().collect();
        self.distribute_group_key(slot, epoch, &key, &all).await;
    }

    /// Reopen distribution to a member still sealing under an old epoch.
    ///
    /// See [`should_reseal_to_lagging_member`] for when. It gets the member what a
    /// rejoin would — the current epoch and nothing older — without the rejoin,
    /// so it hands out nothing a member present in the room is not entitled to.
    ///
    /// No-op unless we are the elected keyer and `sender` is a member.
    pub(super) async fn reseal_to_lagging_member(
        &mut self,
        slot: &str,
        sender: &str,
        sender_epoch: u8,
    ) {
        let Some(age) = self.group_keys.current_epoch_age(slot) else {
            return;
        };
        let epoch = self.group_keys.current_epoch(slot);
        if !should_reseal_to_lagging_member(sender_epoch, epoch, age) {
            return;
        }
        let union = self.slot_members(slot);
        // Membership can spell one id padded or not. Seal and track under the
        // spelling membership uses, as every other distribution does.
        let Some(member) = union
            .iter()
            .find(|m| m.trim_end_matches('=') == sender.trim_end_matches('='))
            .cloned()
        else {
            return;
        };
        let me = self.identity.public_id();
        let mut present: Vec<String> = union.into_iter().collect();
        present.push(me.clone());
        if !is_elected_keyer(&present, &me)
            || !self.elected_room_device(slot, &me, self.device_id)
            || !self.own_room_key_ready(slot)
        {
            return;
        }
        let pending = (slot.to_owned(), member.clone());
        if self
            .pending_group_key_acks
            .get(&pending)
            .is_some_and(|p| p.epoch == epoch)
        {
            // Already on its way; the retry timer owns it.
            return;
        }
        let Some(key) = self.group_keys.epoch_key(slot, epoch) else {
            return;
        };
        info!(
            "[group-key] {} is still on epoch {} in room {}; resealing epoch {}",
            &member[..8.min(member.len())],
            sender_epoch,
            slot_label(slot),
            epoch
        );
        // A fresh distribution, not one more attempt at a stale one.
        self.pending_group_key_acks.remove(&pending);
        self.distribute_group_key(slot, epoch, &key, &[member])
            .await;
    }

    /// Request a relay grant for `supernode_id` so room audio can ride QUIC
    /// datagrams. No-op when a live relay session already exists. The grant
    /// flow (`RelayGranted` → background connect) is best-effort; room audio
    /// transparently falls back to the WebSocket SFU path if it never lands.
    pub(super) async fn ensure_room_relay(&mut self, supernode_id: &str) {
        let route = self
            .resolve_supernode_ws_target(supernode_id)
            .unwrap_or_else(|| supernode_id.to_owned());
        if self.quic_relays.get(&route).is_some_and(|r| r.is_alive()) {
            return;
        }
        self.request_relay(&route).await;
    }

    pub(super) async fn request_relay(&mut self, supernode_id: &str) {
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::RelayRequest, sender.clone());
        msg.target = Some(supernode_id.to_owned());
        msg.payload
            .insert("requester".to_owned(), Value::String(sender));
        self.dispatch_outbound(msg).await;
    }

    /// Where room media (voice, video, shared audio) goes: the room's node.
    ///
    /// Media rides the node's QUIC relay, so while that relay is open the node
    /// is reachable even with its WebSocket down, as during a network move
    /// (see [`super::handover`]). Rerouting to a cluster sibling then would
    /// send it somewhere that never admitted us. Otherwise this is
    /// [`Self::live_room_route`]. Outside a move a node that drops its
    /// WebSocket also loses its relay entry, so the two agree there.
    pub(super) fn room_media_route(&self) -> String {
        let node = &self.current_supernode_id;
        if self.quic_relays.get(node).is_some_and(|r| r.is_alive()) {
            return node.clone();
        }
        self.live_room_route(node)
    }

    /// Prefer a live cluster session when `supernode_id` is offline so room
    /// control traffic is not dropped after the invite host dies.
    pub(super) fn live_room_route(&self, supernode_id: &str) -> String {
        self.resolve_supernode_ws_target(supernode_id)
            .unwrap_or_else(|| supernode_id.to_owned())
    }

    /// Whether a join of `room_id` through `supernode_id` is the voice room we
    /// are already in, so its route may become the microphone's destination.
    ///
    /// Any room id but [`DEFAULT_ROOM`] names one room on any host, and a
    /// cluster failover rewrites that room's route. `default` is a different
    /// room on every cluster, so a join adopts the route only for this node
    /// or a verified sibling of the node we are already voicing.
    fn join_keeps_voice_host(&self, supernode_id: &str, room_id: &str) -> bool {
        let current = self.current_supernode_id.trim_end_matches('=');
        let target = supernode_id.trim_end_matches('=');
        if !current.is_empty() && current == target {
            return true;
        }
        if room_id != DEFAULT_ROOM {
            return true;
        }
        self.cluster_member_ids(&self.current_supernode_id)
            .iter()
            .any(|id| id.trim_end_matches('=') == target)
    }

    pub(super) async fn send_room_join(&mut self, supernode_id: &str, room_id: &str) -> bool {
        if self.queue_room_join(supernode_id, room_id).await {
            return true;
        }
        self.local_join_failed(supernode_id, room_id);
        false
    }

    pub(super) fn local_join_failed(&mut self, node: &str, room: &str) {
        self.pending_room_join_retries
            .remove(&(node.to_owned(), room.to_owned()));
        if self.current_room_id == room && self.join_keeps_voice_host(node, room) {
            self.current_room_id.clear();
            self.current_supernode_id.clear();
        }
        self.emit_event(ConnectionEvent::RoomJoinRejected {
            supernode_id: node.to_owned(),
            room_id: room.to_owned(),
            reason: "join_failed".to_owned(),
        });
    }

    async fn queue_room_join(&mut self, supernode_id: &str, room_id: &str) -> bool {
        // An unknown host must not fall through to the peer fan-out path.
        let Some(route) = self.resolve_supernode_ws_target(supernode_id) else {
            return false;
        };
        // Keep the microphone on the node that will process this join when it
        // is the room we are already in. A join for another cluster's
        // `default` must not retarget it: that id is shared, and the rooms
        // are not. Sidebar rows stay keyed under the cluster representative.
        let in_this_room =
            self.current_room_id == room_id && self.join_keeps_voice_host(supernode_id, room_id);
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuJoin, sender.clone());
        msg.target = Some(route.clone());
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        msg.payload
            .insert("peer_id".to_owned(), Value::String(sender));
        // The room's certificate brings it back on a node that forgot it; its
        // secret admits us to a private one there.
        self.attach_room_credentials(room_id, &mut msg.payload, true);
        // Attach Space proof-based admission creds carried by the invite we used
        // to reach this room (single-use), so the supernode can admit + materialize
        // it by proof on any cluster member. Absent → legacy ACL applies.
        if let Some((root, proof, grant)) = self.pending_join_space_creds.get(room_id) {
            for (key, text) in [
                ("space_root", root),
                ("space_proof", proof),
                ("space_grant", grant),
            ] {
                if !text.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(text) {
                        msg.payload.insert(key.to_owned(), v);
                    }
                }
            }
        }
        if !self.dispatch_outbound(msg).await {
            return false;
        }
        self.pending_join_space_creds.remove(room_id);
        if self.current_room_id.is_empty() || in_this_room {
            self.current_supernode_id = route;
            self.current_room_id = room_id.to_owned();
        }
        true
    }

    /// Announce a signed Space root to `supernode_id` (authenticated room-set
    /// sync). `root_json` is a serialized `SignedSpaceRoot`; the supernode
    /// verifies + stores + cluster-gossips it.
    pub(super) async fn send_space_root_announce(&mut self, supernode_id: &str, root_json: &str) {
        let Ok(root) = serde_json::from_str::<Value>(root_json) else {
            return;
        };
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SpaceRootAnnounce, sender);
        msg.target = Some(supernode_id.to_owned());
        msg.payload.insert("root".to_owned(), root);
        self.dispatch_outbound(msg).await;
    }

    /// Leave `room_id`'s voice, keeping its text chat when that is still wanted.
    ///
    /// The leave goes to every connected member of the room's cluster, not only
    /// to today's route. A node lists us in voice until it hears our leave or
    /// loses our connection, and the join may have gone elsewhere: the route is
    /// resolved again for the leave, a failover joins every live sibling, and a
    /// previous run of this client may have joined before it exited. With a
    /// second device on the identity the connection never drops, and the
    /// built-in room is never collected, so a missed leave listed us in its
    /// voice for as long as the node ran. A node that never had us ignores it.
    pub(super) async fn leave_room_voice(&mut self, supernode_id: &str, room_id: &str) {
        let mut targets = self.connected_cluster_sessions(supernode_id);
        let route = self.live_room_route(supernode_id);
        if !targets.contains(&route) {
            targets.push(route);
        }
        // Voice routing scope names the node that took the join, which is often
        // a sibling of the one the UI names. Left set, a later drop of that node
        // would fail over into the room we just left.
        let joined_here = self.current_room_id == room_id
            && (self.current_supernode_id == supernode_id
                || targets.contains(&self.current_supernode_id));
        // Every sibling was offline, so the host is empty and the rejoin is
        // only a saved request. That request is still this room's voice.
        // Cluster ids are taken first: the closure cannot borrow `self`.
        let cluster = self.cluster_member_ids(supernode_id);
        let waiting_here = self.current_supernode_id.is_empty()
            && self.current_room_id == room_id
            && self.pending_failover_rejoin.iter().any(|(node, saved)| {
                saved == room_id
                    && (Self::same_node(supernode_id, node)
                        || cluster.iter().any(|id| Self::same_node(id, node)))
            });
        if joined_here || waiting_here {
            self.current_room_id.clear();
            self.current_supernode_id.clear();
            if joined_here {
                // Video state is per *stream*, and every stream in that room just
                // ended. Keeping the completed-frame history would judge the next
                // session's numbering against this one's.
                self.video_reassembler.clear();
            }
            // The saved rejoin would otherwise put us back in this room when
            // its node returns, including over a room joined since.
            self.disarm_failover_cluster(supernode_id, room_id);
        }
        // An intentional leave outranks any in-flight `room_absent` retry for
        // this room — don't let the retry timer rejoin a room we just left.
        self.pending_room_join_retries
            .retain(|(_, r), _| r != room_id);
        let room_key = room_scope_key(supernode_id, room_id);
        let keep_chat = self.chat_active_rooms.contains(&room_key);
        if !keep_chat {
            // Fully leaving this room's content surface.
            self.forget_room_keys(supernode_id, room_id);
            self.room_group_members.remove(&room_key);
            self.room_voice_members.remove(&room_key);
            self.forget_room_device_scope(supernode_id, room_id);
        }
        for target in &targets {
            self.send_room_leave(target, room_id).await;
        }
        // SfuLeave drops voice participation only; text chat requires an
        // explicit subscriber entry once we are no longer a participant.
        // Re-subscribe so private (and any chat-active) rooms keep receiving
        // messages while we voice elsewhere.
        if keep_chat {
            self.send_room_subscribe(supernode_id, room_id).await;
        }
    }

    pub(super) async fn send_room_leave(&mut self, supernode_id: &str, room_id: &str) {
        let route = self.live_room_route(supernode_id);
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuLeave, sender.clone());
        msg.target = Some(route);
        msg.payload
            .insert("peer_id".to_owned(), Value::String(sender));
        let rid = if room_id.is_empty() {
            "default".to_owned()
        } else {
            room_id.to_owned()
        };
        msg.payload.insert("room_id".to_owned(), Value::String(rid));
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_room_subscribe(&mut self, supernode_id: &str, room_id: &str) {
        // Establish a QUIC relay session (if not already up) so room chat/file
        // ride the reliable signaling stream rather than the WebSocket path —
        // even for chat-only rooms with no active voice. No-op if a live relay
        // already exists; room messaging still works over WS if the grant
        // never lands.
        let route = self.live_room_route(supernode_id);
        self.ensure_room_relay(&route).await;
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuSubscribe, sender.clone());
        msg.target = Some(route);
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        // A text-only member brings a forgotten room back as a voice member
        // does.
        self.attach_room_credentials(room_id, &mut msg.payload, true);
        self.dispatch_outbound(msg).await;
    }

    /// Open `room_id`'s text chat without joining its voice.
    ///
    /// A node refuses `SfuSubscribe` from a peer it has not admitted to a
    /// private room, so a room that still needs its credential presents it
    /// first: the invite token, or the Space proof a room invite carried, goes
    /// in an `SfuRoomInvite`, and its acceptance sends the subscribe
    /// (`SfuRoomInviteResult`), never an `SfuJoin`. A public room, or one with
    /// neither credential, subscribes at once.
    pub(in crate::connection_manager) async fn subscribe_room_chat(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        invite_token: &str,
    ) {
        self.learn_room_secret(room_id, invite_token);
        self.chat_active_rooms
            .insert(room_scope_key(supernode_id, room_id));
        if invite_token.is_empty() && !self.pending_join_space_creds.contains_key(room_id) {
            self.send_room_subscribe(supernode_id, room_id).await;
            return;
        }
        let route = self.live_room_route(supernode_id);
        self.pending_private_room_subscribes
            .insert(format!("{route}:{room_id}"));
        if route != supernode_id {
            self.pending_private_room_subscribes
                .insert(format!("{supernode_id}:{room_id}"));
        }
        if !self.send_room_invite(&route, room_id, invite_token).await {
            for node in [route.as_str(), supernode_id] {
                self.pending_private_room_subscribes
                    .remove(&room_scope_key(node, room_id));
            }
            self.emit_event(ConnectionEvent::RoomJoinRejected {
                supernode_id: supernode_id.to_owned(),
                room_id: room_id.to_owned(),
                reason: "join_failed".to_owned(),
            });
        }
    }

    pub(super) async fn send_room_unsubscribe(&mut self, supernode_id: &str, room_id: &str) {
        let route = self.live_room_route(supernode_id);
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuUnsubscribe, sender);
        msg.target = Some(route);
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_room_invite(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        invite_token: &str,
    ) -> bool {
        // The voice room (`current_*`) is the caller's to set: a text-only
        // admission must not make this room the one an accepted invite joins.
        let Some(route) = self.resolve_supernode_ws_target(supernode_id) else {
            return false;
        };
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuRoomInvite, sender.clone());
        msg.target = Some(route);
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        msg.payload.insert(
            "invite_token".to_owned(),
            Value::String(invite_token.to_owned()),
        );
        self.learn_room_secret(room_id, invite_token);
        self.attach_room_credentials(room_id, &mut msg.payload, true);
        // Attach the Space proof-based admission creds carried by the invite link
        // (mirrors `send_room_join`) so the supernode can verify the proof,
        // materialize the room, and adopt its proven owner on any cluster member
        // — without this the invite is token-only and the proof path never runs.
        // Peek (not consume): the follow-up `SfuJoin` removes them after accept.
        if let Some((root, proof, grant)) = self.pending_join_space_creds.get(room_id).cloned() {
            for (key, text) in [
                ("space_root", root),
                ("space_proof", proof),
                ("space_grant", grant),
            ] {
                if !text.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        msg.payload.insert(key.to_owned(), v);
                    }
                }
            }
        }
        self.dispatch_outbound(msg).await
    }

    pub(super) async fn send_room_create(&mut self, req: RoomCreateRequest<'_>) {
        let RoomCreateRequest {
            supernode_id,
            room_name,
            room_type,
            room_id,
            creator_id,
            materialize_only,
            invite_policy,
            invite_token,
            room_cert,
        } = req;
        let normalized = normalize_room_type(room_type);
        if let Some(cert) = doubleslash_features::RoomCertificate::from_json_verified(room_cert) {
            self.learn_room_cert(cert, invite_token);
        }
        // Our own room carries a certificate we sign, once; a member's replay
        // carries the owner's, from the room store.
        let me = self.identity.public_id();
        let ours = creator_id
            .filter(|c| !c.is_empty())
            .is_none_or(|c| c.trim_end_matches('=') == me.trim_end_matches('='));
        let own_cert = if ours {
            self.sign_own_room_cert(
                room_id.filter(|s| !s.is_empty()),
                room_name,
                normalized,
                invite_policy,
                invite_token,
            )
        } else {
            None
        };
        let cert_room_id = room_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| own_cert.map(|c| c.room_id));
        // Prefer a live cluster session when the invite host is offline so
        // rematerialize of private rooms still lands on B/C.
        let route = self.live_room_route(supernode_id);
        let rid_opt = room_id.filter(|s| !s.is_empty());
        if should_track_pending_materialize(materialize_only, rid_opt) {
            if let Some(rid) = rid_opt {
                *self
                    .pending_materialize
                    .entry(room_scope_key(&route, rid))
                    .or_insert(0) += 1;
            }
        }
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuRoomCreate, sender.clone());
        msg.target = Some(route.clone());
        msg.payload
            .insert("room_name".to_owned(), Value::String(room_name.to_owned()));
        msg.payload
            .insert("room_type".to_owned(), Value::String(normalized.to_owned()));
        if let Some(rid) = rid_opt {
            msg.payload
                .insert("room_id".to_owned(), Value::String(rid.to_owned()));
        }
        if let Some(cid) = creator_id.filter(|s| !s.is_empty()) {
            msg.payload
                .insert("creator_id".to_owned(), Value::String(cid.to_owned()));
        }
        if !invite_policy.is_empty() {
            msg.payload.insert(
                "invite_policy".to_owned(),
                Value::String(invite_policy.to_owned()),
            );
        }
        // The room's secret admits us to a private room we do not own; the
        // node checks it against the certificate, never stores it on our
        // word. Without a certificate, a node mints a token for a new room.
        if !invite_token.is_empty() {
            msg.payload.insert(
                "invite_token".to_owned(),
                Value::String(invite_token.to_owned()),
            );
        }
        if let Some(ref id) = cert_room_id {
            self.attach_room_credentials(id, &mut msg.payload, true);
        }
        info!(
            "[cm] SfuRoomCreate: supernode={} name={room_name} type={normalized} materialize_only={materialize_only} has_token={} has_cert={}",
            &route[..8.min(route.len())],
            msg.payload.contains_key("invite_token"),
            msg.payload.contains_key("room_cert")
        );
        self.dispatch_outbound(msg).await;
    }

    #[inline]
    pub(super) fn check_room_audio_outbound_quota(&self, target: &str, byte_count: usize) -> bool {
        self.feature_registry
            .gate_through_feature("room.audio.sfu", target, byte_count)
    }

    /// Ask one peer for a keyframe, at most once per second per peer.
    ///
    /// The rate limit is the whole point of routing this through the manager:
    /// the decode thread will ask on every failed frame, and at 30 fps with
    /// several receivers that becomes a storm which makes the loss it is trying
    /// to recover from worse.
    pub(super) async fn send_video_keyframe_request(&mut self, peer_id: &str) {
        // Rate-limited before the routing decision, so a direct call gets the
        // same storm protection a room does.
        let now = std::time::Instant::now();
        if let Some(last) = self.video_keyframe_last.get(peer_id) {
            if now.duration_since(*last) < VIDEO_KEYFRAME_REQUEST_INTERVAL {
                return;
            }
        }
        self.video_keyframe_last.insert(peer_id.to_owned(), now);

        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuVideoKeyframeRequest, sender);

        if self.current_room_id.is_empty() || self.current_supernode_id.is_empty() {
            // Direct 1:1 call: ask the peer straight out. The receiver's
            // handler keys off `msg.sender`, so it does not care which
            // transport carried the request.
            msg.target = Some(peer_id.to_owned());
        } else {
            let room_id = self.current_room_id.clone();
            let supernode_id = self.live_room_route(&self.current_supernode_id.clone());
            msg.target = Some(supernode_id);
            msg.payload
                .insert("room_id".to_owned(), Value::String(room_id));
            // The supernode relays to this member; on the direct path the
            // target is the envelope target, so this key is room-only.
            msg.payload
                .insert("target_peer".to_owned(), Value::String(peer_id.to_owned()));
        }
        self.dispatch_outbound(msg).await;
    }

    /// Tell the supernode which senders' room video to forward to us.
    ///
    /// Suppressed when the set has not changed, because the callers that drive
    /// this — a tile opening, a roster update, a reconnect — fire far more
    /// often than the set actually moves, and each message would otherwise cost
    /// a signature and a round trip to say nothing.
    ///
    /// Sent again unconditionally after a room join or failover even if the set
    /// is identical, since the *supernode's* copy is per-connection and a new
    /// one starts out knowing nothing. That is why `force` exists rather than
    /// the caller clearing the cache.
    pub(super) async fn send_video_subscriptions(&mut self, senders: Vec<String>, force: bool) {
        let mut senders: Vec<_> = senders
            .into_iter()
            .filter(|id| !self.peer_store.read().is_blocked(id))
            .collect();
        senders.sort();
        senders.dedup();
        if self.current_room_id.is_empty() || self.current_supernode_id.is_empty() {
            // The UI has spoken, including when the set is empty. There is no
            // room to name yet, so remember it and let the voice join announce
            // it. Dropping it here is what left the supernode forwarding every
            // sender until the user opened a tile.
            self.video_subscriptions = Some((String::new(), senders));
            return;
        }
        let room_id = self.current_room_id.clone();
        let unchanged = self
            .video_subscriptions
            .as_ref()
            .is_some_and(|(room, sent)| *room == room_id && *sent == senders);
        if !force && unchanged {
            return;
        }

        let supernode_id = self.live_room_route(&self.current_supernode_id.clone());
        let mut msg =
            SignalingMessage::new(MessageType::SfuVideoSubscribe, self.identity.public_id());
        msg.target = Some(supernode_id);
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.clone()));
        msg.payload.insert(
            "senders".to_owned(),
            Value::Array(
                senders
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect::<Vec<_>>(),
            ),
        );
        debug!(
            "[room.video.sfu] subscribing to {} sender(s)",
            senders.len()
        );
        self.video_subscriptions = Some((room_id, senders));
        self.dispatch_outbound(msg).await;
    }

    /// Re-announce the set the UI last asked for to a supernode that has not
    /// seen it — after a join, a reconnect, or a failover onto another node.
    ///
    /// A no-op when the UI has never published. An empty set is a real
    /// decision, not that absence: the supernode forwards every sender until
    /// it hears an explicit list, so a voice join must say so even when no
    /// tile is open.
    pub(super) async fn resend_video_subscriptions(&mut self) {
        if let Some((_, current)) = self.video_subscriptions.clone() {
            self.send_video_subscriptions(current, true).await;
        }
    }

    /// Tell the room, or a single peer, that our camera turned on or off.
    ///
    /// Uses the signed JSON signaling envelope, unlike the media frames
    /// themselves: this is one message per toggle, so the envelope's cost is
    /// irrelevant and its authenticity guarantees come for free.
    ///
    /// `direct_peer` picks the route — see
    /// [`ConnectionCommand::SendVideoState`](crate::connection_manager::events::ConnectionCommand::SendVideoState).
    /// The same `SfuVideoState` type serves both because the receiver's handler
    /// reads only `active` and the signed `sender`; a separate direct-only
    /// message type would be a second wire format conveying identical facts.
    pub(super) async fn send_video_state(&mut self, active: bool, direct_peer: Option<String>) {
        // Remembered before the routing checks below, which can return without
        // sending: this records what our camera *is*, not what we managed to
        // announce, and that is what a later joiner has to be told.
        self.local_video_active = active;
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuVideoState, sender);

        match direct_peer {
            Some(peer) if !peer.is_empty() => {
                msg.target = Some(peer);
            }
            _ => {
                if self.current_room_id.is_empty() || self.current_supernode_id.is_empty() {
                    return;
                }
                let room_id = self.current_room_id.clone();
                let supernode_id = self.live_room_route(&self.current_supernode_id.clone());
                msg.target = Some(supernode_id);
                msg.payload
                    .insert("room_id".to_owned(), Value::String(room_id));
            }
        }
        msg.payload.insert("active".to_owned(), Value::Bool(active));

        // dispatch_outbound signs and routes (relay stream or WS fallback).
        self.dispatch_outbound(msg).await;
    }

    /// Replay our camera state to a room that just gained a member.
    ///
    /// `SfuVideoState` is broadcast once per toggle, so a peer who joins while
    /// we are already streaming missed it and would show us as camera-off until
    /// we toggled again. Announcing on join is what closes that window, and it
    /// closes it symmetrically: the joiner learns about every member already
    /// streaming, because each of them replays on seeing the same join.
    ///
    /// Only "on" is replayed. Camera-off is the state a member who never heard
    /// from us already assumes, so re-broadcasting it would be one signed
    /// message per join conveying nothing.
    ///
    /// The room is re-fanned rather than targeted at the newcomer because the
    /// supernode relays this type to the whole room; members who already knew
    /// simply re-apply the same value, which their UI dedupes.
    pub(super) async fn reannounce_video_state(&mut self, room_id: &str) {
        if !self.local_video_active || room_id != self.current_room_id {
            return;
        }
        self.send_video_state(true, None).await;
    }

    /// Apply one node's `SfuMembers` for `room_id`: reconcile the group key
    /// over the text roster, record the voice roster, and replay our camera
    /// state if the room now holds anyone it did not.
    ///
    /// `SfuPeerJoined` covers a join on the node that sent it, but a cluster
    /// homes one room on several members and each tells only its own
    /// attachments. A member who joins through another node reaches us only as
    /// a bigger roster from that node — we are subscribed on every node we are
    /// multi-homed to — so that growth is the replay trigger too. Voice and
    /// text are compared separately: a text member stepping into voice is
    /// still news, since a client resets what it knows about cameras when its
    /// own voice session ends.
    pub(super) async fn apply_room_rosters(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        members: &[String],
        chat_members: &[String],
    ) {
        // This room's people only: another cluster's public room shares the id.
        let slot = self.key_slot(supernode_id, room_id);
        let voice_before = self.slot_union(&self.room_voice_members, &slot);
        let text_before = self.slot_members(&slot);

        let me = self.identity.public_id();
        let voice: HashSet<String> = members
            .iter()
            .filter(|m| m.trim_end_matches('=') != me.trim_end_matches('='))
            .cloned()
            .collect();
        self.room_voice_members
            .insert(room_scope_key(supernode_id, room_id), voice);
        self.sync_room_membership(supernode_id, room_id, chat_members)
            .await;

        let voice_after = self.slot_union(&self.room_voice_members, &slot);
        let text_after = self.slot_members(&slot);
        if roster_gained(&voice_before, &voice_after) || roster_gained(&text_before, &text_after) {
            self.reannounce_video_state(room_id).await;
        }
    }

    /// Apply an `SfuPeerJoined` from `supernode_id`: key the newcomer and
    /// replay our camera state to them.
    pub(super) async fn apply_room_peer_joined(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        peer_id: &str,
    ) {
        // Reseal the current epoch key to the newcomer if we're the elected
        // keyer (see `sync_room_membership`).
        let room_key = room_scope_key(supernode_id, room_id);
        let me = self.identity.public_id();
        let mut set = self
            .room_group_members
            .get(&room_key)
            .cloned()
            .unwrap_or_default();
        set.insert(me.clone());
        set.insert(peer_id.to_owned());
        let members: Vec<String> = set.into_iter().collect();
        self.sync_room_membership(supernode_id, room_id, &members)
            .await;
        // Counted as seen now, so the `SfuMembers` this node sends right after
        // the join does not replay a second time.
        if peer_id.trim_end_matches('=') != me.trim_end_matches('=') {
            self.room_voice_members
                .entry(room_key)
                .or_default()
                .insert(peer_id.to_owned());
        }
        // The newcomer never saw our camera-on edge; replay it so their
        // indicator (and ours on their side) reflects who is streaming.
        self.reannounce_video_state(room_id).await;
    }

    pub(super) fn check_room_video_outbound_quota(&self, target: &str, byte_count: usize) -> bool {
        self.feature_registry
            .gate_through_feature("room.video.sfu", target, byte_count)
    }

    /// Send one encoded video frame to the supernode for SFU fan-out.
    ///
    /// Structurally different from [`send_room_audio`](Self::send_room_audio)
    /// in three ways, each deliberate:
    ///
    /// 1. **No JSON envelope.** The payload is the binary fragment format from
    ///    [`crate::video::fragment`]. The signed-JSON framing room audio uses
    ///    would eat over half of each 1200-byte datagram and force the
    ///    supernode to `serde_json`-parse every datagram — at video frame rates
    ///    that is a serious cluster-wide CPU regression.
    /// 2. **One signature per frame, not per datagram.** The group key is
    ///    shared, so GCM alone cannot tell room members apart; the signature is
    ///    what preserves per-sender authenticity. It rides fragment 0.
    /// 3. **No WebSocket fallback.** A late video frame is worth less than the
    ///    head-of-line blocking that reliable delivery would impose, so a frame
    ///    that cannot go out as datagrams is simply dropped.
    ///
    /// Quota is charged once for the whole frame's wire size, including every
    /// fragment header, so it matches what the supernode meters inbound.
    pub(super) async fn send_room_video(
        &mut self,
        encoded: Vec<u8>,
        keyframe: bool,
        codec: doubleslash_features::video_codec::VideoCodec,
        pts_us: u64,
    ) {
        if self.current_room_id.is_empty() || self.current_supernode_id.is_empty() {
            return; // Not in a room
        }
        let sender = self.identity.public_id();
        let room_id = self.current_room_id.clone();
        let slot = self.voice_key_slot();
        let supernode_id = self.room_media_route();

        // Same fail-closed rule as audio: never emit content the relay could
        // derive. The deterministic fallback key is a function of room_id, so
        // it is not supernode-opaque.
        if !may_send_room_e2e_content(self.group_keys.has_real_key(&slot)) {
            warn!("[room.video.sfu] no real group key yet; dropping frame");
            return;
        }

        let seq = self.room_video_seq;
        let Some(sealed) = crate::group_key::seal_media_frame(
            &self.slot_keys(&slot),
            crate::group_key::MediaKind::Video,
            &room_id,
            &sender,
            u64::from(seq),
            &encoded,
        ) else {
            warn!("[room.video.sfu] seal failed; dropping frame");
            return;
        };

        let signing_bytes =
            crate::video::video_frame_signing_bytes(&room_id, &sender, seq, codec, pts_us, &sealed);
        let sig_vec = self.identity.sign(&signing_bytes);
        let Ok(signature) = <[u8; crate::video::fragment::SIGNATURE_LEN]>::try_from(&sig_vec[..])
        else {
            warn!("[room.video.sfu] unexpected signature length; dropping frame");
            return;
        };

        // Relay session decides the real datagram budget; without one there is
        // nowhere to send anyway.
        let Some(relay) = self
            .quic_relays
            .get(&supernode_id)
            .filter(|r| r.is_alive())
            .cloned()
        else {
            debug!("[room.video.sfu] no live relay session; dropping frame");
            return;
        };

        let Some(fragments) = crate::video::fragment::fragment_frame(
            &sender,
            seq,
            keyframe,
            codec,
            pts_us,
            &signature,
            &sealed,
            relay.max_video_fragment_len(),
        ) else {
            warn!(
                "[room.video.sfu] frame of {}B does not fit the fragment budget; dropping",
                sealed.len()
            );
            return;
        };

        // Charge the whole frame at once. Per-fragment gating would let a
        // partially-sent frame through, which wastes bandwidth on something the
        // receiver must discard anyway.
        let wire_bytes: usize = fragments.iter().map(|f| f.len() + 2).sum();
        if !self.check_room_video_outbound_quota(&supernode_id, wire_bytes) {
            debug!(
                "[room.video.sfu] outbound quota exceeded for {}; dropping frame",
                &supernode_id[..8.min(supernode_id.len())]
            );
            return;
        }

        self.room_video_seq = self.room_video_seq.wrapping_add(1);
        let total = fragments.len();
        let mut sent = 0usize;
        for fragment in &fragments {
            if relay.send_room_video(fragment) {
                sent += 1;
            }
        }
        if sent != total {
            // Partial sends are expected under congestion; the receiver's
            // reassembly timeout collects the remains. Logged at debug because
            // at 30 fps this must never become a per-frame warning.
            debug!("[room.video.sfu] sent {sent}/{total} fragments for seq {seq}");
        }
    }

    #[inline]
    pub(super) fn check_room_content_audio_quota(&self, target: &str, byte_count: usize) -> bool {
        self.feature_registry
            .gate_through_feature("room.audio.content.sfu", target, byte_count)
    }

    /// Send one content-audio frame to the supernode for SFU fan-out.
    ///
    /// Content audio is the system/application audio that accompanies video —
    /// distinct from the call microphone, which keeps its own untouched path.
    /// `pts_us` comes from the same session clock the video capture stamps
    /// from, which is what lets a receiver line the two up.
    pub(super) async fn send_room_content_audio(&mut self, opus: Vec<u8>, pts_us: u64) {
        if self.current_room_id.is_empty() || self.current_supernode_id.is_empty() {
            return; // Not in a room
        }
        let sender = self.identity.public_id();
        let room_id = self.current_room_id.clone();
        let slot = self.voice_key_slot();
        let supernode_id = self.room_media_route();

        // Same fail-closed rule as every other room content type: never emit
        // something the relay could derive. The deterministic fallback key is a
        // function of room_id, so it is not supernode-opaque.
        if !may_send_room_e2e_content(self.group_keys.has_real_key(&slot)) {
            warn!("[room.audio.content.sfu] no real group key yet; dropping frame");
            return;
        }

        let seq = self.room_content_audio_seq;
        let Some(sealed) = crate::group_key::seal_media_frame(
            &self.slot_keys(&slot),
            crate::group_key::MediaKind::ContentAudio,
            &room_id,
            &sender,
            u64::from(seq),
            &opus,
        ) else {
            warn!("[room.audio.content.sfu] seal failed; dropping frame");
            return;
        };

        let signing_bytes = crate::content_audio::content_audio_signing_bytes(
            &room_id, &sender, seq, pts_us, &sealed,
        );
        let sig_vec = self.identity.sign(&signing_bytes);
        let Ok(signature) = <[u8; crate::content_audio::SIGNATURE_LEN]>::try_from(&sig_vec[..])
        else {
            warn!("[room.audio.content.sfu] unexpected signature length; dropping frame");
            return;
        };

        let Some(relay) = self
            .quic_relays
            .get(&supernode_id)
            .filter(|r| r.is_alive())
            .cloned()
        else {
            debug!("[room.audio.content.sfu] no live relay session; dropping frame");
            return;
        };

        let Some(frame) =
            crate::content_audio::encode_frame(&sender, seq, pts_us, &signature, &sealed)
        else {
            warn!("[room.audio.content.sfu] could not encode frame; dropping");
            return;
        };

        // +2 for the relay's broadcast index and channel tag, matching how the
        // supernode meters it inbound.
        if !self.check_room_content_audio_quota(&supernode_id, frame.len() + 2) {
            debug!(
                "[room.audio.content.sfu] outbound quota exceeded for {}; dropping frame",
                &supernode_id[..8.min(supernode_id.len())]
            );
            return;
        }

        self.room_content_audio_seq = self.room_content_audio_seq.wrapping_add(1);
        if !relay.send_room_content_audio(&frame) {
            debug!("[room.audio.content.sfu] relay refused frame seq {seq}");
        }
    }

    /// Send a room audio frame to the supernode for SFU fan-out.
    ///
    /// Prefers an unreliable QUIC **relay datagram** when a live relay session
    /// to the room's supernode exists: datagrams avoid the TCP head-of-line
    /// blocking that dominates room-audio latency on the WebSocket path. The
    /// frame is the *same signed `SfuAudio` JSON* either way, so the receiver
    /// verifies the sender's Ed25519 signature identically and the supernode
    /// stays a dumb forwarder. Falls back to the WebSocket SFU path when no
    /// relay session is available or the datagram could not be sent.
    ///
    /// Outbound quota uses `room.audio.sfu` (gated against the supernode peer id).
    /// See `send_audio_datagram` for the direct P2P `core.audio.opus` path.
    ///
    /// Quota is charged on the **signed wire size** (`1 + json.len()` for the
    /// relay tag + envelope), matching the supernode inbound gate — not raw
    /// Opus length (which under-counted by ~3–5× and let the client flood past
    /// the supernode's 32 KiB/s cap before that was raised).
    pub(super) async fn send_room_audio(&mut self, opus_data: Vec<u8>) {
        if self.current_room_id.is_empty() || self.current_supernode_id.is_empty() {
            return; // Not in a room
        }
        let sender = self.identity.public_id();
        let room_id = self.current_room_id.clone();
        let slot = self.voice_key_slot();
        // Prefer a live cluster sibling when the original room host is offline.
        let supernode_id = self.room_media_route();
        use base64::Engine;

        // E2E-seal under real group-key material only. The deterministic
        // fallback is not supernode-opaque (key = f(room_id)); drop until the
        // elected keyer's SfuGroupKey is installed. A few 20 ms frames of
        // silence at join is preferable to content the relay can derive.
        if !may_send_room_e2e_content(self.group_keys.has_real_key(&slot)) {
            warn!("[room.audio.sfu] no real group key yet; dropping frame");
            return;
        }
        let seq = self.room_audio_seq;
        let Some(sealed) = crate::group_key::seal_voice_frame(
            &self.slot_keys(&slot),
            &room_id,
            &sender,
            seq,
            &opus_data,
        ) else {
            warn!("[room.audio.sfu] seal failed; dropping frame");
            return;
        };
        self.room_audio_seq = self.room_audio_seq.wrapping_add(1);
        let audio_b64 = base64::engine::general_purpose::URL_SAFE.encode(&sealed);
        let mut msg = SignalingMessage::new(MessageType::SfuAudio, sender);
        msg.target = Some(supernode_id.clone());
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id));
        msg.payload
            .insert("audio".to_owned(), Value::String(audio_b64));
        msg.payload.insert("e2e".to_owned(), Value::Bool(true));
        msg.payload
            .insert("seq".to_owned(), Value::Number(seq.into()));

        // Sign once so both the relay path and the WS fallback share the same
        // wire bytes — and so outbound quota can charge the real envelope size
        // (ROOM_AUDIO_TAG + signed JSON), matching supernode inbound accounting.
        let Some(json) = self.sign_message_json(&mut msg) else {
            return;
        };
        // +1 for ROOM_AUDIO_TAG on the relay datagram path (WS is comparable).
        let wire_bytes = json.len().saturating_add(1);
        if !self.check_room_audio_outbound_quota(&supernode_id, wire_bytes) {
            debug!(
                "[room.audio.sfu] outbound quota exceeded for {}; dropping frame",
                &supernode_id[..8.min(supernode_id.len())]
            );
            return;
        }
        // File chunks share this uplink. Hold them off the wire for the tail
        // of this frame before the datagram or the WebSocket fallback is sent.
        self.voice_hold.note_voice();

        // Fast path: relay datagram (no TCP head-of-line blocking), unless we're
        // in a WS cooldown after repeated relay failures (anti-thrash). The Arc
        // clone drops the `self.quic_relays` borrow before we send / fall back.
        let try_relay = self.room_relay_cooldown_frames == 0;
        if self.room_relay_cooldown_frames > 0 {
            self.room_relay_cooldown_frames -= 1;
            if self.room_relay_cooldown_frames == 0 {
                self.voice_hold.set_ws_cooldown(false);
            }
        }
        let relay = if try_relay {
            self.quic_relays
                .get(&supernode_id)
                .filter(|r| r.is_alive())
                .cloned()
        } else {
            None
        };
        if let Some(relay) = relay {
            if relay.send_room_audio(json.as_bytes()) {
                self.room_relay_fail_streak = 0;
                return;
            }
            // Relay path is unhealthy; after a short streak, prefer WS for a
            // ~3 s cooldown (≈150 frames at 50 fps) rather than retrying — and
            // probably failing — on every frame.
            self.room_relay_fail_streak += 1;
            if self.room_relay_fail_streak >= 5 {
                self.room_relay_cooldown_frames = 150;
                self.room_relay_fail_streak = 0;
                self.voice_hold.set_ws_cooldown(true);
                debug!("[room.audio.sfu] relay datagram unhealthy; using WS for ~3 s");
            }
        }
        // Fallback: WebSocket SFU relay. Message is already signed.
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_sfu_chat(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        body: &str,
        sender_handle: &str,
        message_id: &str,
    ) {
        // Prefer a live cluster session when the inbound host is down — same
        // rewrite join/subscribe already use. Without this, multi-home room
        // chat can target the node that *delivered* an inbound frame even after
        // that WS session died mid Ollama reply, and the message is dropped.
        let route = self.live_room_route(supernode_id);
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuChat, sender.clone());
        msg.target = Some(route.clone());
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        // E2E-seal the body under the room group key (`AAD = room_id ‖ sender ‖
        // message_id`). Fail closed until real (distributed) key material is
        // installed — the deterministic fallback is not confidential vs. the
        // supernode (it knows `room_id`), and cleartext is worse. Keying is
        // near-instant at join with ACK/reseal.
        let slot = self.key_slot(supernode_id, room_id);
        if !may_send_room_e2e_content(self.group_keys.has_real_key(&slot)) {
            warn!(
                "[room.chat] no real group key for room {} yet; dropping outbound message (route={})",
                &room_id[..12.min(room_id.len())],
                &route[..12.min(route.len())]
            );
            return;
        }
        let Some((epoch, sealed)) = crate::group_key::seal_chat_body(
            &self.slot_keys(&slot),
            room_id,
            &sender,
            message_id,
            body.as_bytes(),
        ) else {
            warn!(
                "[room.chat] seal failed for room {}; dropping outbound message",
                &room_id[..12.min(room_id.len())]
            );
            return;
        };
        msg.payload.insert(
            "body".to_owned(),
            Value::String(crate::crypto::b64url_encode(&sealed)),
        );
        msg.payload.insert("e2e".to_owned(), Value::Bool(true));
        msg.payload
            .insert("epoch".to_owned(), Value::Number((epoch as u64).into()));
        msg.payload.insert(
            "sender_handle".to_owned(),
            Value::String(sender_handle.to_owned()),
        );
        if !message_id.is_empty() {
            msg.payload.insert(
                "message_id".to_owned(),
                Value::String(message_id.to_owned()),
            );
        }
        info!(
            "[room.chat] sending SfuChat room={} via {}… mid={}",
            &room_id[..12.min(room_id.len())],
            &route[..12.min(route.len())],
            &message_id[..8.min(message_id.len())]
        );
        self.dispatch_outbound(msg).await;
    }

    /// Direct QUIC to `peer_id` is unavailable — fall back to a temporary
    /// private SFU room on a trusted supernode.
    ///
    /// Flow: pick a supernode (connected preferred) → create a `direct-…`
    /// private room → on its `SfuRoomCreated` ack we auto-join and send the
    /// peer a `CallRequest` carrying the room coordinates + invite token (see
    /// [`Self::complete_direct_call_fallback`]). The callee joins the room on
    /// accept instead of waiting for a P2P path. Cancelled if direct QUIC
    /// recovers first (`QuicConnected`) or the call ends.
    pub(in crate::connection_manager) async fn start_direct_call_fallback(
        &mut self,
        peer_id: &str,
    ) {
        if self.direct_fallback.is_pending_for(peer_id) {
            return; // already in flight for this peer
        }
        let connected: HashSet<String> = self
            .supernodes
            .iter()
            .filter(|(_, sn)| sn.connected)
            .map(|(id, _)| id.clone())
            .collect();
        let trusted: Vec<String> = {
            let store = self.peer_store.read();
            store
                .supernodes()
                .iter()
                .map(|r| r.identity_pub.clone())
                .collect()
        };
        let supernode_id = DirectFallbackCoordinator::pick_supernode(
            trusted.iter().map(String::as_str),
            &connected,
        );
        if supernode_id.is_empty() {
            warn!(
                "Direct-call fallback for {}: no trusted supernode available",
                &peer_id[..8.min(peer_id.len())]
            );
            self.emit_event(ConnectionEvent::CallEnded {
                peer_id: peer_id.to_owned(),
            });
            return;
        }
        let counter = self.direct_fallback.next_counter();
        let room_id =
            DirectFallbackCoordinator::build_room_id(&self.identity.public_id(), peer_id, counter);
        info!(
            "Direct-call fallback for {}: creating temp private room {} on {}",
            &peer_id[..8.min(peer_id.len())],
            room_id,
            &supernode_id[..8.min(supernode_id.len())]
        );
        self.direct_fallback.set_pending(PendingFallback {
            peer_id: peer_id.to_owned(),
            room_id: room_id.clone(),
            supernode_id: supernode_id.clone(),
        });
        self.send_room_create(RoomCreateRequest {
            supernode_id: &supernode_id,
            room_name: "Direct call",
            room_type: "private",
            room_id: Some(&room_id),
            creator_id: None,
            materialize_only: false,
            invite_policy: "owner",
            invite_token: "",
            room_cert: "",
        })
        .await;
    }

    /// Fire due direct-call fallback checks (armed when a callee accepted but
    /// no direct QUIC session existed). If the peer still isn't connected over
    /// QUIC when the grace deadline passes, start the private-room fallback.
    /// Runs on the 1 s reconnect tick.
    pub(super) async fn tick_call_fallback_checks(&mut self) {
        if self.pending_call_fallback_checks.is_empty() {
            return;
        }
        let now = Instant::now();
        let due: Vec<String> = self
            .pending_call_fallback_checks
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(peer, _)| peer.clone())
            .collect();
        for peer_id in due {
            self.pending_call_fallback_checks.remove(&peer_id);
            let direct_connected = self.direct_media_sender(&peer_id).is_some();
            if !direct_connected {
                info!(
                    "No direct QUIC to {} within fallback grace — starting private-room fallback",
                    &peer_id[..8.min(peer_id.len())]
                );
                self.start_direct_call_fallback(&peer_id).await;
            }
        }
    }

    /// The pending fallback room was created (its `SfuRoomCreated` ack matched
    /// [`DirectFallbackCoordinator::is_pending_room`]) and we auto-joined it.
    /// Invite the original call target: send a `CallRequest` carrying the room
    /// coordinates + single-use invite token, and tell the local UI to switch
    /// audio to room mode via [`ConnectionEvent::CallFallbackRoomReady`].
    pub(super) async fn complete_direct_call_fallback(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        invite_token: &str,
    ) {
        let Some(peer_id) = self.direct_fallback.pending().map(|p| p.peer_id.clone()) else {
            return;
        };
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::CallRequest, sender);
        msg.target = Some(peer_id.clone());
        msg.payload.insert(
            "fallback_supernode_id".to_owned(),
            Value::String(supernode_id.to_owned()),
        );
        msg.payload.insert(
            "fallback_room_id".to_owned(),
            Value::String(room_id.to_owned()),
        );
        msg.payload.insert(
            "fallback_invite_token".to_owned(),
            Value::String(invite_token.to_owned()),
        );
        self.dispatch_outbound(msg).await;
        self.emit_event(ConnectionEvent::CallFallbackRoomReady {
            peer_id,
            supernode_id: supernode_id.to_owned(),
            room_id: room_id.to_owned(),
        });
    }

    pub(super) async fn send_room_list_request(&mut self, supernode_id: &str) {
        let route = self.live_room_route(supernode_id);
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SfuRoomList, sender);
        msg.target = Some(route);
        self.dispatch_outbound(msg).await;
    }

    pub(super) async fn send_supernode_info_request(&mut self, supernode_id: &str) {
        let sender = self.identity.public_id();
        let mut msg = SignalingMessage::new(MessageType::SupernodeInfoRequest, sender);
        msg.target = Some(supernode_id.to_owned());
        self.dispatch_outbound(msg).await;
    }
}

#[cfg(test)]
mod tests {
    //! The unkeyed-member strand and its way out.
    //!
    //! A member that restarts loses its in-memory epochs while never leaving the
    //! room's cluster-wide membership union. The keyer distributes on join/leave
    //! *edges* and on frames sealed under an old epoch, and a restarted member
    //! produces neither — it cannot even send, because every room send fails
    //! closed without a key. These tests pin the request that breaks the
    //! deadlock, and the authorization that keeps it from being a key oracle.

    use super::*;
    use parking_lot::RwLock;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use crate::identity::Identity;

    const ROOM: &str = "room";
    const HOST: &str = "host";
    const EPOCH: u8 = 3;
    const KEY: [u8; 32] = [7; 32];

    struct Client {
        manager: ConnectionManager,
        outgoing: mpsc::Receiver<Message>,
        _events: mpsc::Receiver<ConnectionEvent>,
        _profile: tempfile::TempDir,
    }

    fn client(identity: Arc<Identity>) -> Client {
        let profile = tempfile::tempdir().unwrap();
        let store =
            crate::peer_store::PeerStore::open(&identity, Some(&profile.path().join("peers.dat")))
                .unwrap();
        let (mut manager, events) =
            ConnectionManager::new_for_test(identity, Arc::new(RwLock::new(store)));
        let outgoing = manager.test_add_supernode_session(HOST);
        Client {
            manager,
            outgoing,
            _events: events,
            _profile: profile,
        }
    }

    #[tokio::test]
    async fn full_join_queue_rolls_back_voice_and_preserves_space_credentials() {
        let mut c = client(Arc::new(Identity::generate()));
        let tx = c.manager.supernodes[HOST].send_tx.clone();
        while tx.try_send(Message::Ping(Vec::new())).is_ok() {}
        c.manager.test_set_room(HOST, ROOM);
        c.manager
            .pending_join_space_creds
            .insert(ROOM.into(), ("{}".into(), "{}".into(), "{}".into()));
        assert!(!c.manager.send_room_join(HOST, ROOM).await);
        assert_eq!(
            c.manager.test_current_room(),
            (String::new(), String::new())
        );
        assert!(
            matches!(c._events.try_recv(), Ok(ConnectionEvent::RoomJoinRejected { reason, .. }) if reason == "join_failed")
        );
        assert!(c.manager.pending_join_space_creds.contains_key(ROOM));
        while c.outgoing.try_recv().is_ok() {}
        assert!(c.manager.send_room_join(HOST, ROOM).await);
        assert!(!c.manager.pending_join_space_creds.contains_key(ROOM));
        let Message::Text(json) = c.outgoing.try_recv().unwrap() else {
            panic!("missing join")
        };
        let msg = SignalingMessage::from_json(&json).unwrap();
        assert_eq!(msg.msg_type, MessageType::SfuJoin);
        assert!(msg.payload.contains_key("space_proof"));
    }

    /// Two identities whose ids order deterministically, so the first is always
    /// the one `is_elected_keyer` picks.
    fn ordered_pair() -> (Arc<Identity>, Arc<Identity>) {
        loop {
            let a = Arc::new(Identity::generate());
            let b = Arc::new(Identity::generate());
            let (ap, bp) = (a.public_id(), b.public_id());
            match ap.trim_end_matches('=').cmp(bp.trim_end_matches('=')) {
                std::cmp::Ordering::Less => return (a, b),
                std::cmp::Ordering::Greater => return (b, a),
                std::cmp::Ordering::Equal => continue,
            }
        }
    }

    /// Hand everything `source` queued to `target`. Returns how many sealed
    /// envelopes moved.
    async fn forward(source: &mut Client, target: &mut Client) -> usize {
        let mut moved = 0;
        while let Ok(Message::Text(raw)) = source.outgoing.try_recv() {
            let message = SignalingMessage::from_json(&raw).unwrap();
            if message.msg_type != MessageType::EncryptedSignal {
                continue;
            }
            // The key itself must never cross in the clear.
            assert!(!raw.contains(&crate::crypto::b64url_encode(&KEY)));
            moved += 1;
            target
                .manager
                .handle_inbound_from_supernode(HOST.to_owned(), message)
                .await;
        }
        moved
    }

    /// The strand as it occurs in the field: both sides already list each other,
    /// the keyer holds an epoch, and the member holds nothing. Membership is
    /// installed directly so that *no* join edge exists for either side — that
    /// absence is the whole point.
    fn stranded() -> (Client, Client) {
        let (keyer_id, member_id) = ordered_pair();
        let (keyer_pub, member_pub) = (keyer_id.public_id(), member_id.public_id());
        let mut keyer = client(keyer_id);
        let mut member = client(member_id);

        keyer.manager.group_keys.install(ROOM, EPOCH, KEY);
        let room_key = format!("{HOST}:{ROOM}");
        keyer
            .manager
            .room_group_members
            .insert(room_key.clone(), HashSet::from([member_pub]));
        member
            .manager
            .room_group_members
            .insert(room_key, HashSet::from([keyer_pub]));

        assert!(keyer.manager.group_keys.has_real_key(ROOM));
        assert!(
            !member.manager.group_keys.has_real_key(ROOM),
            "the member restarted: it holds nothing"
        );
        (keyer, member)
    }

    #[tokio::test]
    async fn an_unkeyed_member_asks_the_keyer_and_is_given_the_current_epoch() {
        let (mut keyer, mut member) = stranded();

        member.manager.request_group_key(ROOM).await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1, "request sent");
        assert_eq!(forward(&mut keyer, &mut member).await, 1, "key sealed back");

        assert!(member.manager.group_keys.has_real_key(ROOM));
        assert_eq!(member.manager.group_keys.current_epoch(ROOM), EPOCH);
        assert_eq!(
            member.manager.group_keys.epoch_key(ROOM, EPOCH),
            Some(KEY),
            "member ends up on the same key as the keyer"
        );
        // And having it, it stops asking.
        assert!(!member.manager.group_key_requests.contains_key(ROOM));
    }

    #[tokio::test]
    async fn mutually_blocked_members_still_recover_the_room_key() {
        let (mut keyer, mut member) = stranded();
        let keyer_id = keyer.manager.identity.public_id();
        let member_id = member.manager.identity.public_id();
        keyer
            .manager
            .set_identity_blocked(&member_id, "Member", true)
            .await;
        member
            .manager
            .set_identity_blocked(&keyer_id, "Keyer", true)
            .await;
        assert!(keyer.manager.peer_store.read().list_peers().is_empty());
        assert!(member.manager.peer_store.read().list_peers().is_empty());
        member.manager.request_group_key(ROOM).await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1);
        assert_eq!(forward(&mut keyer, &mut member).await, 1);
        assert_eq!(member.manager.group_keys.epoch_key(ROOM, EPOCH), Some(KEY));
        assert!(member
            .manager
            .room_group_members
            .values()
            .any(|members| members.contains(&keyer_id)));
    }

    /// Until the key lands the member is silent in both directions, which is why
    /// nothing else can rescue it.
    #[tokio::test]
    async fn a_stranded_member_cannot_send_and_so_cannot_be_noticed() {
        let (_keyer, member) = stranded();
        assert!(
            !may_send_room_e2e_content(member.manager.group_keys.has_real_key(ROOM)),
            "an unkeyed member emits no frame for reseal_to_lagging_member to see"
        );
    }

    /// Membership — not peer trust, and not merely knowing the room id — is what
    /// authorizes the answer.
    #[tokio::test]
    async fn a_key_request_from_a_non_member_is_refused() {
        let (mut keyer, mut member) = stranded();
        // The keyer forgets the member: it is no longer in the room.
        keyer
            .manager
            .room_group_members
            .insert(format!("{HOST}:{ROOM}"), HashSet::new());

        member.manager.request_group_key(ROOM).await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1);
        assert_eq!(
            forward(&mut keyer, &mut member).await,
            0,
            "a non-member gets nothing back"
        );
        assert!(!member.manager.group_keys.has_real_key(ROOM));
    }

    /// A peer that is not the elected keyer must not answer, or two members
    /// would hand out competing epochs.
    #[tokio::test]
    async fn a_peer_that_is_not_the_elected_keyer_does_not_answer() {
        let (mut keyer, mut member) = stranded();
        // Flip the election: put a third id that sorts before the keyer into the
        // room, so the keyer is no longer the one elected to distribute.
        //
        // '-' is the lowest character in the base64url alphabet, so a string of
        // them is below every real id. "A"s are not: an id may begin "A-" or
        // "A0", which sorts earlier and would leave the keyer still elected
        // about one run in three hundred.
        let earlier = "-".repeat(43);
        assert!(
            earlier < keyer.manager.identity.public_id(),
            "the third member must really outrank the keyer"
        );
        keyer.manager.room_group_members.insert(
            format!("{HOST}:{ROOM}"),
            HashSet::from([member.manager.identity.public_id(), earlier]),
        );

        member.manager.request_group_key(ROOM).await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1);
        assert_eq!(
            forward(&mut keyer, &mut member).await,
            0,
            "only the elected keyer distributes"
        );
        assert!(!member.manager.group_keys.has_real_key(ROOM));
    }

    /// The burst of `SfuMembers` a join produces — one per cluster node — must
    /// collapse to a single request.
    #[tokio::test]
    async fn repeated_notices_collapse_into_one_request() {
        let (mut keyer, mut member) = stranded();
        for _ in 0..5 {
            member.manager.request_group_key(ROOM).await;
        }
        assert_eq!(
            forward(&mut member, &mut keyer).await,
            1,
            "backoff holds the rest"
        );
    }

    /// The keyer already has a seal in flight for this member; a request must
    /// not start a second one alongside it.
    #[tokio::test]
    async fn a_request_does_not_duplicate_an_in_flight_distribution() {
        let (mut keyer, mut member) = stranded();
        keyer.manager.pending_group_key_acks.insert(
            (ROOM.to_owned(), member.manager.identity.public_id()),
            PendingGroupKeyAck {
                epoch: EPOCH,
                last_sent: Instant::now(),
                attempts: 1,
            },
        );

        member.manager.request_group_key(ROOM).await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1);
        assert_eq!(
            forward(&mut keyer, &mut member).await,
            0,
            "the retry timer owns the in-flight seal"
        );
    }

    /// Asking is for members who cannot mint. The elected keyer minting for
    /// itself is `sync_room_membership`'s job.
    #[tokio::test]
    async fn the_elected_keyer_does_not_ask_itself() {
        let (mut keyer, mut member) = stranded();
        keyer.manager.group_keys.forget(ROOM);
        assert!(!keyer.manager.group_keys.has_real_key(ROOM));

        keyer.manager.request_group_key(ROOM).await;
        assert_eq!(forward(&mut keyer, &mut member).await, 0);
        assert!(!keyer.manager.group_key_requests.contains_key(ROOM));
    }

    /// Alone in a room is not a strand — whoever arrives next brings an ordinary
    /// join edge with them.
    #[tokio::test]
    async fn a_member_alone_in_a_room_does_not_ask() {
        let (_keyer, mut member) = stranded();
        member
            .manager
            .room_group_members
            .insert(format!("{HOST}:{ROOM}"), HashSet::new());

        member.manager.request_group_key(ROOM).await;
        assert!(member.outgoing.try_recv().is_err(), "nobody to ask");
        assert!(!member.manager.group_key_requests.contains_key(ROOM));
    }

    /// The timer is what makes recovery eventual: a member that restarts into a
    /// quiet room gets no further membership updates to prompt it.
    /// An identity whose id sorts before `than`.
    fn sorting_before(than: &str) -> Arc<Identity> {
        loop {
            let id = Arc::new(Identity::generate());
            if id.public_id().trim_end_matches('=') < than.trim_end_matches('=') {
                return id;
            }
        }
    }

    #[tokio::test]
    async fn a_key_from_someone_the_room_does_not_list_is_refused() {
        // A fresh identity that sorts first would win any election it were
        // counted in. Pushed by whoever forwards the room, its key would let
        // them open what members then send.
        let (keyer, mut member) = stranded();
        let member_pub = member.manager.identity.public_id();
        let mut stranger = client(sorting_before(&keyer.manager.identity.public_id()));
        stranger.manager.group_keys.install(ROOM, EPOCH, [5; 32]);
        stranger
            .manager
            .distribute_group_key(ROOM, EPOCH, &[5; 32], std::slice::from_ref(&member_pub))
            .await;

        assert_eq!(forward(&mut stranger, &mut member).await, 1);
        assert!(!member.manager.group_keys.has_real_key(ROOM));
    }

    #[tokio::test]
    async fn an_empty_roster_elects_nobody_who_sends_a_key() {
        let (_keyer, mut member) = stranded();
        member.manager.room_group_members.clear();
        let member_pub = member.manager.identity.public_id();
        let mut stranger = client(sorting_before(&member_pub));
        stranger.manager.group_keys.install(ROOM, EPOCH, [5; 32]);
        stranger
            .manager
            .distribute_group_key(ROOM, EPOCH, &[5; 32], &[member_pub])
            .await;

        assert_eq!(forward(&mut stranger, &mut member).await, 1);
        assert!(!member.manager.group_keys.has_real_key(ROOM));
    }

    #[tokio::test]
    async fn a_keyer_heard_before_our_roster_lists_them_keys_us_once_it_does() {
        let (mut keyer, mut member) = stranded();
        let (keyer_pub, member_pub) = (
            keyer.manager.identity.public_id(),
            member.manager.identity.public_id(),
        );
        // The keyer's seal outran our roster: refused for now.
        member.manager.room_group_members.clear();
        keyer
            .manager
            .distribute_group_key(ROOM, EPOCH, &KEY, std::slice::from_ref(&member_pub))
            .await;
        assert_eq!(forward(&mut keyer, &mut member).await, 1);
        assert!(!member.manager.group_keys.has_real_key(ROOM));
        while member.outgoing.try_recv().is_ok() {}

        // The roster arrives and we ask the keyer it names. Its distribution is
        // still awaiting our ack, so it leaves the request to its own resend.
        member
            .manager
            .sync_room_membership(HOST, ROOM, &[keyer_pub, member_pub.clone()])
            .await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1, "request sent");
        assert_eq!(forward(&mut keyer, &mut member).await, 0);

        let pending = (ROOM.to_owned(), member_pub);
        keyer
            .manager
            .pending_group_key_acks
            .get_mut(&pending)
            .expect("still awaiting our ack")
            .last_sent -= Duration::from_millis(GROUP_KEY_RETRY_INTERVAL_MS + 1);
        keyer.manager.retry_pending_group_keys().await;
        assert_eq!(forward(&mut keyer, &mut member).await, 1, "resealed");
        assert_eq!(member.manager.group_keys.epoch_key(ROOM, EPOCH), Some(KEY));
    }

    #[tokio::test]
    async fn a_keyer_listed_without_padding_is_still_accepted() {
        let (mut keyer, mut member) = stranded();
        let keyer_pub = keyer.manager.identity.public_id();
        let member_pub = member.manager.identity.public_id();
        assert!(
            keyer_pub.ends_with('='),
            "public ids are padded on the wire"
        );
        member.manager.room_group_members.insert(
            format!("{HOST}:{ROOM}"),
            HashSet::from([keyer_pub.trim_end_matches('=').to_owned()]),
        );
        keyer
            .manager
            .distribute_group_key(ROOM, EPOCH, &KEY, &[member_pub])
            .await;
        assert_eq!(forward(&mut keyer, &mut member).await, 1);
        assert_eq!(member.manager.group_keys.epoch_key(ROOM, EPOCH), Some(KEY));
    }

    #[tokio::test]
    async fn the_retry_timer_asks_for_rooms_we_hold_no_key_for() {
        let (mut keyer, mut member) = stranded();

        member.manager.retry_group_key_requests().await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1);
        assert_eq!(forward(&mut keyer, &mut member).await, 1);
        assert!(member.manager.group_keys.has_real_key(ROOM));

        // Installing acks, so drain that before asking about requests.
        assert_eq!(
            forward(&mut member, &mut keyer).await,
            1,
            "the install is acked back to the keyer"
        );

        // Keyed now, so the timer stops asking for this room.
        member.manager.retry_group_key_requests().await;
        assert_eq!(forward(&mut member, &mut keyer).await, 0);
    }

    const ROTATED_KEY: [u8; 32] = [9; 32];

    /// Keyer and member both on `EPOCH`, then the keyer rotates and the member
    /// misses the distribution. The member still holds a real key — just not
    /// the room's.
    fn left_behind() -> (Client, Client) {
        let (mut keyer, mut member) = stranded();
        member.manager.group_keys.install(ROOM, EPOCH, KEY);
        keyer
            .manager
            .group_keys
            .install(ROOM, EPOCH + 1, ROTATED_KEY);
        (keyer, member)
    }

    /// Room voice from `sender`, genuinely sealed under its current epoch.
    fn voice_from(sender: &Client) -> SignalingMessage {
        use base64::Engine;
        let me = sender.manager.identity.public_id();
        let sealed = crate::group_key::seal_voice_frame(
            &sender.manager.group_keys,
            ROOM,
            &me,
            1,
            &[1, 2, 3],
        )
        .expect("sender holds a real key");
        let mut msg = SignalingMessage::new(MessageType::SfuAudio, me);
        msg.payload.insert(
            "audio".to_owned(),
            Value::String(base64::engine::general_purpose::URL_SAFE.encode(&sealed)),
        );
        msg.payload.insert("e2e".to_owned(), Value::Bool(true));
        msg.payload
            .insert("room_id".to_owned(), Value::String(ROOM.to_owned()));
        msg.payload
            .insert("seq".to_owned(), Value::Number(1u64.into()));
        let canonical = msg.canonical_bytes().unwrap();
        let sig = sender.manager.identity.sign(&canonical);
        msg.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
        msg
    }

    /// The listen-only strand: a member that missed a rotation sends nothing,
    /// so the keyer's lagging-member reseal never sees it. Hearing a frame it
    /// cannot open is its cue to ask.
    #[tokio::test]
    async fn a_listener_left_behind_by_a_rotation_asks_for_the_new_epoch() {
        let (mut keyer, mut member) = left_behind();

        let frame = voice_from(&keyer);
        member
            .manager
            .handle_inbound_from_supernode(HOST.to_owned(), frame)
            .await;
        assert_eq!(
            forward(&mut member, &mut keyer).await,
            1,
            "an unopenable frame prompts a request"
        );
        assert_eq!(forward(&mut keyer, &mut member).await, 1, "key sealed back");

        assert_eq!(member.manager.group_keys.current_epoch(ROOM), EPOCH + 1);
        assert_eq!(
            member.manager.group_keys.epoch_key(ROOM, EPOCH + 1),
            Some(ROTATED_KEY)
        );
        assert!(!member.manager.group_key_requests.contains_key(ROOM));
    }

    /// Recovery must not depend on the next frame arriving: once the member has
    /// seen the room move on, the timer keeps asking.
    #[tokio::test]
    async fn the_retry_timer_asks_for_a_room_that_has_moved_past_us() {
        let (mut keyer, mut member) = left_behind();
        member
            .manager
            .group_keys
            .note_observed_epoch(ROOM, EPOCH + 1);

        member.manager.retry_group_key_requests().await;
        assert_eq!(forward(&mut member, &mut keyer).await, 1);
        assert_eq!(forward(&mut keyer, &mut member).await, 1);
        assert_eq!(member.manager.group_keys.current_epoch(ROOM), EPOCH + 1);
    }

    /// Holding the room's current epoch is the ordinary state; it must stay
    /// silent, or every member would poll the keyer forever.
    #[tokio::test]
    async fn a_member_on_the_current_epoch_does_not_ask() {
        let (_keyer, mut member) = stranded();
        member.manager.group_keys.install(ROOM, EPOCH, KEY);

        member.manager.request_group_key(ROOM).await;
        member.manager.retry_group_key_requests().await;
        assert!(member.outgoing.try_recv().is_err());
        assert!(!member.manager.group_key_requests.contains_key(ROOM));
    }

    #[tokio::test]
    async fn a_join_for_another_clusters_default_leaves_the_microphone_where_it_is() {
        let mut here = client(Arc::new(Identity::generate()));
        let _other = here.manager.test_add_supernode_session("other");
        here.manager.test_set_room("other", "default");
        here.manager.send_room_join(HOST, "default").await;
        assert_eq!(
            here.manager.test_current_room(),
            ("other".to_owned(), "default".to_owned())
        );
    }

    #[tokio::test]
    async fn a_join_for_this_nodes_default_keeps_the_microphone_here() {
        let mut here = client(Arc::new(Identity::generate()));
        here.manager.test_set_room("host=", "default");
        here.manager.send_room_join(HOST, "default").await;
        assert_eq!(
            here.manager.test_current_room(),
            (HOST.to_owned(), "default".to_owned())
        );
    }

    #[tokio::test]
    async fn a_join_for_a_sibling_of_this_clusters_default_follows_the_route() {
        let mut here = client(Arc::new(Identity::generate()));
        let _sibling = here.manager.test_add_supernode_session("sibling");
        here.manager.record_cluster_members(
            HOST,
            &[crate::cluster::ClusterMember {
                identity_pub: "sibling".to_owned(),
                relay_addr: "127.0.0.1:1".to_owned(),
                cluster_addr: None,
                ws_addr: None,
            }],
        );
        here.manager.test_set_room(HOST, "default");
        here.manager.send_room_join("sibling", "default").await;
        assert_eq!(
            here.manager.test_current_room(),
            ("sibling".to_owned(), "default".to_owned())
        );
    }

    #[tokio::test]
    async fn a_join_for_the_same_unique_room_on_another_node_follows_the_route() {
        let mut here = client(Arc::new(Identity::generate()));
        let _other = here.manager.test_add_supernode_session("other");
        here.manager.test_set_room("other", "room-x");
        here.manager.send_room_join(HOST, "room-x").await;
        assert_eq!(
            here.manager.test_current_room(),
            (HOST.to_owned(), "room-x".to_owned())
        );
    }
}

#[cfg(test)]
mod leave_tests {
    //! A voice leave must reach the node that holds the join, whichever
    //! cluster member the UI names.

    use super::*;
    use parking_lot::RwLock;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use crate::identity::Identity;

    const ROOM: &str = "default";
    const NODE_A: &str = "node-a";
    const NODE_B: &str = "node-b";
    const NODE_C: &str = "node-c";
    const OUTSIDER: &str = "node-outside";

    fn member(id: &str) -> crate::cluster::ClusterMember {
        crate::cluster::ClusterMember {
            identity_pub: id.to_owned(),
            relay_addr: "127.0.0.1:1".to_owned(),
            cluster_addr: None,
            ws_addr: None,
        }
    }

    /// Rooms each outbox asked to leave.
    fn leaves(outgoing: &mut mpsc::Receiver<Message>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Message::Text(raw)) = outgoing.try_recv() {
            let message = SignalingMessage::from_json(&raw).unwrap();
            if message.msg_type == MessageType::SfuLeave {
                out.push(
                    message.payload["room_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
        }
        out
    }

    #[tokio::test]
    async fn a_leave_reaches_every_connected_cluster_member() {
        let profile = tempfile::tempdir().unwrap();
        let identity = Arc::new(Identity::generate());
        let store =
            crate::peer_store::PeerStore::open(&identity, Some(&profile.path().join("peers.dat")))
                .unwrap();
        let (mut manager, _events) =
            ConnectionManager::new_for_test(identity, Arc::new(RwLock::new(store)));
        let mut a = manager.test_add_supernode_session(NODE_A);
        let mut b = manager.test_add_supernode_session(NODE_B);
        let mut c = manager.test_add_supernode_session(NODE_C);
        let mut outsider = manager.test_add_supernode_session(OUTSIDER);
        manager.record_cluster_members(NODE_A, &[member(NODE_B), member(NODE_C)]);

        // The join went to C; the UI names the room under A.
        manager.test_set_room(NODE_C, ROOM);
        manager.leave_room_voice(NODE_A, ROOM).await;

        assert_eq!(leaves(&mut c), vec![ROOM], "the node holding the join");
        assert_eq!(leaves(&mut a), vec![ROOM]);
        assert_eq!(leaves(&mut b), vec![ROOM]);
        assert!(leaves(&mut outsider).is_empty(), "not in this cluster");
        assert!(
            manager.current_room_id.is_empty() && manager.current_supernode_id.is_empty(),
            "a later drop of C must not fail over into the room we left"
        );
    }

    #[tokio::test]
    async fn a_standalone_node_gets_one_leave() {
        let profile = tempfile::tempdir().unwrap();
        let identity = Arc::new(Identity::generate());
        let store =
            crate::peer_store::PeerStore::open(&identity, Some(&profile.path().join("peers.dat")))
                .unwrap();
        let (mut manager, _events) =
            ConnectionManager::new_for_test(identity, Arc::new(RwLock::new(store)));
        let mut a = manager.test_add_supernode_session(NODE_A);
        let mut outsider = manager.test_add_supernode_session(OUTSIDER);

        manager.test_set_room(OUTSIDER, ROOM);
        manager.leave_room_voice(NODE_A, ROOM).await;

        assert_eq!(leaves(&mut a), vec![ROOM]);
        assert!(leaves(&mut outsider).is_empty());
        assert_eq!(
            manager.current_supernode_id, OUTSIDER,
            "voice in another node's room of the same name is untouched"
        );
    }
}

#[cfg(test)]
mod failover_tests {
    //! A failover is confirmed only by a node that was asked to take the room.
    //! A saved rejoin resumes only while that room is still the voice selection.

    use std::sync::Arc;

    use base64::Engine;
    use parking_lot::RwLock;
    use tokio::sync::mpsc;

    use super::*;
    use crate::connection_manager::events::ConnectionEvent;
    use crate::connection_manager::internal::InternalEvent;
    use crate::identity::Identity;

    const ROOM: &str = "default";

    fn bare(identity: &Identity) -> String {
        identity.public_id().trim_end_matches('=').to_owned()
    }

    fn sign(identity: &Identity, msg: &mut SignalingMessage) {
        let canonical = msg.canonical_bytes().unwrap();
        let sig = identity.sign(&canonical);
        msg.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
    }

    fn members_from(identity: &Identity, room_id: &str) -> SignalingMessage {
        let mut msg = SignalingMessage::new(MessageType::SfuMembers, bare(identity));
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        msg.payload
            .insert("members".to_owned(), Value::Array(vec![]));
        msg.payload
            .insert("chat_members".to_owned(), Value::Array(vec![]));
        sign(identity, &mut msg);
        msg
    }

    fn denial_from(identity: &Identity, room_id: &str) -> SignalingMessage {
        let mut msg = SignalingMessage::new(MessageType::SfuJoinResult, bare(identity));
        msg.payload
            .insert("room_id".to_owned(), Value::String(room_id.to_owned()));
        msg.payload
            .insert("accepted".to_owned(), Value::Bool(false));
        msg.payload
            .insert("reason".to_owned(), Value::String("room_absent".to_owned()));
        sign(identity, &mut msg);
        msg
    }

    fn member(id: &str) -> crate::cluster::ClusterMember {
        crate::cluster::ClusterMember {
            identity_pub: id.to_owned(),
            relay_addr: "127.0.0.1:1".to_owned(),
            cluster_addr: None,
            ws_addr: Some("127.0.0.1:1".to_owned()),
        }
    }

    fn open_manager() -> (
        tempfile::TempDir,
        ConnectionManager,
        mpsc::Receiver<ConnectionEvent>,
    ) {
        let profile = tempfile::tempdir().unwrap();
        let identity = Arc::new(Identity::generate());
        let store =
            crate::peer_store::PeerStore::open(&identity, Some(&profile.path().join("peers.dat")))
                .unwrap();
        let (manager, events) =
            ConnectionManager::new_for_test(identity, Arc::new(RwLock::new(store)));
        (profile, manager, events)
    }

    fn failed_over(events: &mut mpsc::Receiver<ConnectionEvent>) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let ConnectionEvent::RoomFailedOver {
                supernode_id,
                room_id,
            } = event
            {
                out.push((supernode_id, room_id));
            }
        }
        out
    }

    /// Live sibling plus an unrelated cluster, both hosting `default`.
    async fn live_fanout() -> (
        tempfile::TempDir,
        ConnectionManager,
        mpsc::Receiver<ConnectionEvent>,
        Arc<Identity>,
        Arc<Identity>,
        String,
        String,
    ) {
        let (profile, mut manager, events) = open_manager();
        let lost_id = Arc::new(Identity::generate());
        let live_id = Arc::new(Identity::generate());
        let other_id = Arc::new(Identity::generate());
        let lost = bare(&lost_id);
        let live = bare(&live_id);
        let other = bare(&other_id);
        // Hold the outbound queues so a routed join has a session to land in.
        let _lost_rx = manager.test_add_supernode_session(&lost);
        let _live_rx = manager.test_add_supernode_session(&live);
        let _other_rx = manager.test_add_supernode_session(&other);
        manager.record_cluster_members(&lost, &[member(&live)]);
        manager.test_set_room(&lost, ROOM);
        manager.maybe_failover_to_cluster(&lost, ROOM).await;
        (profile, manager, events, live_id, other_id, live, other)
    }

    #[tokio::test]
    async fn another_clusters_roster_does_not_confirm_failover() {
        let (_profile, mut manager, mut events, live_id, other_id, live, other) =
            live_fanout().await;
        assert_eq!(manager.current_supernode_id, live);
        assert_eq!(manager.current_room_id, ROOM);
        assert_eq!(manager.failover_pending_room.as_deref(), Some(ROOM));
        assert!(manager.failover_confirm_from.contains(&live));
        assert!(!ConnectionManager::confirm_set_has(
            &manager.failover_confirm_from,
            &other
        ));
        assert!(manager.pending_failover_rejoin.is_empty());
        let _ = failed_over(&mut events);

        manager
            .handle_inbound_from_supernode(other.clone(), members_from(&other_id, ROOM))
            .await;
        assert_eq!(manager.current_supernode_id, live);
        assert_eq!(manager.failover_pending_room.as_deref(), Some(ROOM));
        assert!(manager.failover_confirm_from.contains(&live));
        assert!(
            failed_over(&mut events).is_empty(),
            "an ordinary roster for this room id is not a failover"
        );

        manager
            .handle_inbound_from_supernode(other.clone(), denial_from(&other_id, ROOM))
            .await;
        assert_eq!(manager.test_current_room(), (live.clone(), ROOM.to_owned()));
        assert_eq!(manager.failover_pending_room.as_deref(), Some(ROOM));
        assert!(manager.failover_confirm_from.contains(&live));

        manager
            .handle_inbound_from_supernode(live.clone(), members_from(&live_id, ROOM))
            .await;
        assert_eq!(manager.test_current_room(), (live.clone(), ROOM.to_owned()));
        assert!(manager.failover_pending_room.is_none());
        assert!(manager.failover_confirm_from.is_empty());
        assert_eq!(failed_over(&mut events), vec![(live, ROOM.to_owned())]);
    }

    fn sent_types(
        rx: &mut mpsc::Receiver<tokio_tungstenite::tungstenite::Message>,
    ) -> Vec<(MessageType, String)> {
        let mut out = Vec::new();
        while let Ok(tokio_tungstenite::tungstenite::Message::Text(text)) = rx.try_recv() {
            if let Ok(msg) = serde_json::from_str::<SignalingMessage>(&text) {
                let room = msg
                    .payload
                    .get("room_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                out.push((msg.msg_type, room));
            }
        }
        out
    }

    /// Both siblings take the fan-out join. The one that answers first keeps
    /// the room and the other is left, or we hear every frame twice.
    #[tokio::test]
    async fn a_confirmed_failover_leaves_the_other_siblings_it_asked() {
        let (_profile, mut manager, _events) = open_manager();
        let first_id = Arc::new(Identity::generate());
        let lost = "node-lost".to_owned();
        let first = bare(&first_id);
        let second = bare(&Identity::generate());
        let _lost_rx = manager.test_add_supernode_session(&lost);
        let mut first_rx = manager.test_add_supernode_session(&first);
        let mut second_rx = manager.test_add_supernode_session(&second);
        manager.record_cluster_members(&lost, &[member(&first), member(&second)]);
        manager.test_set_room(&lost, ROOM);
        manager.maybe_failover_to_cluster(&lost, ROOM).await;
        for rx in [&mut first_rx, &mut second_rx] {
            assert!(
                sent_types(rx).contains(&(MessageType::SfuJoin, ROOM.to_owned())),
                "the fan-out joins on every live sibling"
            );
        }

        manager
            .handle_inbound_from_supernode(first.clone(), members_from(&first_id, ROOM))
            .await;
        assert_eq!(manager.test_current_room(), (first, ROOM.to_owned()));
        assert!(
            sent_types(&mut second_rx).contains(&(MessageType::SfuLeave, ROOM.to_owned())),
            "the sibling that did not answer first is left"
        );
        assert!(
            !sent_types(&mut first_rx)
                .iter()
                .any(|(ty, _)| *ty == MessageType::SfuLeave),
            "the room stays on the sibling that kept it"
        );
    }

    #[tokio::test]
    async fn an_asked_denial_ends_that_failover() {
        let (_profile, mut manager, _events, live_id, _other_id, live, _other) =
            live_fanout().await;
        manager
            .handle_inbound_from_supernode(live.clone(), denial_from(&live_id, ROOM))
            .await;
        assert!(manager.current_room_id.is_empty());
        assert!(manager.current_supernode_id.is_empty());
        assert!(manager.failover_pending_room.is_none());
        assert!(manager.failover_confirm_from.is_empty());
        assert!(manager
            .pending_room_join_retries
            .contains_key(&(live, ROOM.to_owned())));
    }

    /// Every sibling is down. The lost node and the cold sibling are armed,
    /// and the voice room stays selected with an empty host.
    async fn cold_wait() -> (
        tempfile::TempDir,
        ConnectionManager,
        mpsc::Receiver<ConnectionEvent>,
        String,
        String,
    ) {
        let (profile, mut manager, events) = open_manager();
        let lost = "node-a".to_owned();
        let sibling = "node-a2".to_owned();
        let _lost_rx = manager.test_add_supernode_session(&lost);
        let _sibling_rx = manager.test_add_supernode_session(&sibling);
        // Already in `supernodes`, so the cold arm does not dial a real socket.
        manager
            .supernodes
            .get_mut(&sibling)
            .expect("sibling session")
            .connected = false;
        manager.record_cluster_members(&lost, &[member(&sibling)]);
        manager.test_set_room(&lost, ROOM);
        manager
            .handle_internal_event(InternalEvent::WsDisconnected {
                generation: 0,
                peer_id: lost.clone(),
            })
            .await;
        (profile, manager, events, lost, sibling)
    }

    #[tokio::test]
    async fn a_leave_cancels_a_cold_rejoin_and_a_later_connect_stays_gone() {
        let (_profile, mut manager, mut events, lost, sibling) = cold_wait().await;
        let _other_rx = manager.test_add_supernode_session("node-b");
        assert!(manager.current_supernode_id.is_empty());
        assert_eq!(manager.current_room_id, ROOM);
        assert!(manager.failover_pending_room.is_none());
        assert_eq!(
            manager
                .pending_failover_rejoin
                .get(&lost)
                .map(String::as_str),
            Some(ROOM)
        );
        assert_eq!(
            manager
                .pending_failover_rejoin
                .get(&sibling)
                .map(String::as_str),
            Some(ROOM)
        );

        // Leaving the other cluster's public room is a different room.
        manager.leave_room_voice("node-b", ROOM).await;
        assert_eq!(manager.current_room_id, ROOM);
        assert!(manager.current_supernode_id.is_empty());
        assert!(manager.pending_failover_rejoin.contains_key(&lost));
        assert!(manager.pending_failover_rejoin.contains_key(&sibling));

        manager.leave_room_voice(&lost, ROOM).await;
        assert!(manager.current_room_id.is_empty());
        assert!(manager.current_supernode_id.is_empty());
        assert!(manager.pending_failover_rejoin.is_empty());
        assert!(manager.failover_confirm_from.is_empty());

        let _ = failed_over(&mut events);
        manager
            .handle_internal_event(InternalEvent::WsConnected {
                generation: 0,
                peer_id: lost.clone(),
            })
            .await;
        assert!(manager.current_room_id.is_empty());
        assert!(manager.current_supernode_id.is_empty());
        assert!(
            failed_over(&mut events).is_empty(),
            "the node coming back does not rejoin a room the user left"
        );
    }

    #[tokio::test]
    async fn a_returning_sibling_resumes_the_room_while_it_is_still_selected() {
        let (_profile, mut manager, mut events, lost, sibling) = cold_wait().await;
        // The cold fixture dropped both writers' receivers. Install a live one.
        let mut wire = manager.test_add_supernode_session(&sibling);
        let _ = failed_over(&mut events);
        manager
            .handle_internal_event(InternalEvent::WsConnected {
                generation: 0,
                peer_id: sibling.clone(),
            })
            .await;
        assert!(
            std::iter::from_fn(|| wire.try_recv().ok()).any(|frame| frame
                .to_text()
                .ok()
                .and_then(|text| SignalingMessage::from_json(text).ok())
                .is_some_and(|msg| msg.msg_type == MessageType::SfuJoin))
        );
        assert_eq!(
            manager.test_current_room(),
            (sibling.clone(), ROOM.to_owned())
        );
        assert!(manager.pending_failover_rejoin.is_empty());
        assert_eq!(
            failed_over(&mut events),
            vec![(sibling.clone(), ROOM.to_owned())]
        );

        // The node we lost comes back after the sibling already took the room.
        manager
            .handle_internal_event(InternalEvent::WsConnected {
                generation: 0,
                peer_id: lost,
            })
            .await;
        assert_eq!(manager.test_current_room(), (sibling, ROOM.to_owned()));
        assert!(failed_over(&mut events).is_empty());
    }

    #[tokio::test]
    async fn a_reconnect_leaves_a_room_the_user_already_moved_to() {
        let (_profile, mut manager, mut events, lost, sibling) = cold_wait().await;
        manager.take_over_voice_selection();
        assert!(manager.pending_failover_rejoin.is_empty());
        assert!(manager.failover_pending_room.is_none());
        assert!(manager.failover_confirm_from.is_empty());

        // The join cleared the request. A stale copy is still armed, and the
        // user is already speaking in another room.
        manager
            .pending_failover_rejoin
            .insert(lost.clone(), ROOM.to_owned());
        manager.test_set_room("node-b", "lobby");
        let _ = failed_over(&mut events);
        manager
            .handle_internal_event(InternalEvent::WsConnected {
                generation: 0,
                peer_id: lost.clone(),
            })
            .await;
        assert_eq!(
            manager.test_current_room(),
            ("node-b".to_owned(), "lobby".to_owned())
        );
        assert!(!manager.pending_failover_rejoin.contains_key(&lost));
        assert!(failed_over(&mut events).is_empty());

        // Same room id, other cluster: `default` on node-b is not this rejoin.
        manager
            .pending_failover_rejoin
            .insert(lost.clone(), ROOM.to_owned());
        manager.failover_confirm_from.insert(lost.clone());
        manager.failover_confirm_from.insert(sibling);
        manager.test_set_room("node-b", ROOM);
        manager
            .handle_internal_event(InternalEvent::WsConnected {
                generation: 0,
                peer_id: lost,
            })
            .await;
        assert_eq!(
            manager.test_current_room(),
            ("node-b".to_owned(), ROOM.to_owned())
        );
        assert!(failed_over(&mut events).is_empty());
    }
}
