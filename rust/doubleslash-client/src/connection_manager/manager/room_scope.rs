//! Which room a group key belongs to.
//!
//! Room ids are unique across supernodes, with one exception: every node hosts
//! the built-in public room under the literal id `default`. A client connected
//! to two unrelated supernodes is in two different public rooms, with different
//! people, that share that id. Keyed by room id alone, their membership was
//! unioned into one keyer election, one room's key could be sealed to the
//! other's members, and both rooms' keyers wrote the same epoch slot.
//!
//! So group-key state is kept per *key slot*. For every room but `default` the
//! slot is the room id, exactly as before. For `default` it is `default@{tag}`,
//! one per cluster, where the tag is the first node of that cluster this
//! session keyed through. Slots are local bookkeeping: the wire, the AAD and
//! the own-device roster fingerprint still carry the room id itself. Key
//! messages for `default` also carry `room_nodes`, the cluster they are about,
//! so a receiver can find its own slot for that room whichever path delivered
//! them.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::group_key::{GroupKeySource, SenderKeysGroup};

use super::ConnectionManager;

/// The built-in public room, hosted by every supernode under this id.
pub const DEFAULT_ROOM: &str = "default";

/// Key-slot prefix for one cluster's copy of [`DEFAULT_ROOM`].
const DEFAULT_SLOT_PREFIX: &str = "default@";

/// Payload field naming the nodes of the cluster a `default`-room key message
/// is about.
pub const ROOM_NODES_FIELD: &str = "room_nodes";

/// The most `room_nodes` entries read from one message. A cluster is a handful
/// of nodes; the cap only bounds the work a peer can ask of us.
const MAX_ROOM_NODES: usize = 64;

/// Whether `room_id`, as a peer or node sent it, could name a room. A public
/// room slot is local bookkeeping and never a room id: room ids are derived
/// hashes or `direct-` call ids, so one shaped like a slot is refused rather
/// than read as ours.
fn is_wire_room(room_id: &str) -> bool {
    !room_id.is_empty() && !room_id.starts_with(DEFAULT_SLOT_PREFIX)
}

/// The room id a key slot belongs to: what goes on the wire and into the AAD.
pub fn slot_room(slot: &str) -> &str {
    if slot.starts_with(DEFAULT_SLOT_PREFIX) {
        DEFAULT_ROOM
    } else {
        slot
    }
}

/// Short form of a slot for log lines.
pub fn slot_label(slot: &str) -> &str {
    match slot.strip_prefix(DEFAULT_SLOT_PREFIX) {
        Some(tag) => &slot[..DEFAULT_SLOT_PREFIX.len() + 8.min(tag.len())],
        None => &slot[..8.min(slot.len())],
    }
}

fn bare(id: &str) -> &str {
    id.trim_end_matches('=')
}

/// One key slot's group keys, seen through [`GroupKeySource`].
///
/// The frame codecs bind the room id they are given into the AAD, and that has
/// to stay the room id every member uses, so the codecs are handed this view:
/// their room id goes into the AAD while the keys come from the slot. With no
/// real key installed for the slot, [`GroupKeySource::epoch_key`] returns
/// nothing. The deterministic epoch-0 fallback stays on [`SenderKeysGroup`]
/// and must not reach a live receive path: a signature proves who sent the
/// frame, not that they hold the distributed room key. A frame that arrives
/// before a key is installed fails to open and goes through
/// `on_unopenable_room_frame`.
pub struct SlotKeys<'a> {
    keys: &'a SenderKeysGroup,
    slot: &'a str,
}

impl GroupKeySource for SlotKeys<'_> {
    fn current_epoch(&self, conv_id: &str) -> u8 {
        if self.keys.has_real_key(self.slot) {
            self.keys.current_epoch(self.slot)
        } else {
            self.keys.current_epoch(conv_id)
        }
    }

    fn epoch_key(&self, _conv_id: &str, epoch: u8) -> Option<[u8; 32]> {
        if self.keys.has_real_key(self.slot) {
            self.keys.epoch_key(self.slot, epoch)
        } else {
            None
        }
    }
}

impl ConnectionManager {
    /// `node` and every verified cluster sibling of it, padding stripped.
    fn cluster_set(&self, node: &str) -> HashSet<String> {
        let mut set: HashSet<String> = self
            .cluster_member_ids(node)
            .iter()
            .map(|id| bare(id).to_owned())
            .collect();
        set.insert(bare(node).to_owned());
        set
    }

    /// The tag of `node`'s cluster's public-room slot: the slot already made
    /// for that cluster, else `node` itself.
    ///
    /// The first node of a cluster we key through names its slot, and siblings
    /// learned later from the cluster roster map onto it. Deriving the tag from
    /// the roster instead (its smallest id, say) would move the slot, and lose
    /// its keys, every time a roster arrived naming a smaller sibling.
    fn default_slot_tag(&self, node: &str) -> String {
        let set = self.cluster_set(node);
        self.default_room_slots
            .iter()
            .filter(|tag| set.contains(tag.as_str()))
            .min()
            .cloned()
            .unwrap_or_else(|| bare(node).to_owned())
    }

    /// The key slot for `room_id` reached through `node`.
    pub(super) fn key_slot(&self, node: &str, room_id: &str) -> String {
        if room_id != DEFAULT_ROOM {
            return room_id.to_owned();
        }
        format!("{DEFAULT_SLOT_PREFIX}{}", self.default_slot_tag(node))
    }

    /// [`Self::key_slot`], recording a new public-room slot so its cluster's
    /// other nodes map onto it from now on.
    pub(super) fn claim_key_slot(&mut self, node: &str, room_id: &str) -> String {
        let slot = self.key_slot(node, room_id);
        if let Some(tag) = slot.strip_prefix(DEFAULT_SLOT_PREFIX) {
            if !self.default_room_slots.iter().any(|t| t == tag) {
                self.default_room_slots.push(tag.to_owned());
            }
        }
        slot
    }

    /// The slot for room content `node` delivered, or for content that came
    /// some other way (`None`).
    ///
    /// Without a node only an unambiguous public room can be named: one we are
    /// keyed for on a single cluster.
    pub(super) fn inbound_key_slot(&self, node: Option<&str>, room_id: &str) -> Option<String> {
        if !is_wire_room(room_id) {
            return None;
        }
        if let Some(node) = node {
            return Some(self.key_slot(node, room_id));
        }
        if room_id != DEFAULT_ROOM {
            return Some(room_id.to_owned());
        }
        match self.default_room_slots.as_slice() {
            [only] => Some(format!("{DEFAULT_SLOT_PREFIX}{only}")),
            _ => None,
        }
    }

    /// The slot of the voice room we are in.
    pub(super) fn voice_key_slot(&self) -> String {
        self.key_slot(&self.current_supernode_id, &self.current_room_id)
    }

    /// Whether the `"{node}:{room}"` membership key `scope` belongs to `slot`.
    pub(super) fn scope_in_slot(&self, scope: &str, slot: &str) -> bool {
        let Some((node, room)) = scope.split_once(':') else {
            return false;
        };
        room == slot_room(slot) && (room != DEFAULT_ROOM || self.key_slot(node, room) == slot)
    }

    /// Everyone in `slot`'s room, across the nodes that host it, excluding us.
    ///
    /// The authoritative membership for keyer election and distribution. A
    /// cluster hosts one room on several nodes, so this unions their
    /// snapshots; an unrelated node's public room is a different room and is
    /// left out.
    pub(super) fn slot_members(&self, slot: &str) -> HashSet<String> {
        self.slot_union(&self.room_group_members, slot)
    }

    /// The union of the `"{node}:{room}"`-keyed `rosters` that belong to
    /// `slot`.
    pub(super) fn slot_union(
        &self,
        rosters: &HashMap<String, HashSet<String>>,
        slot: &str,
    ) -> HashSet<String> {
        let mut union = HashSet::new();
        for (scope, members) in rosters {
            if self.scope_in_slot(scope, slot) {
                union.extend(members.iter().cloned());
            }
        }
        union
    }

    /// Every slot we hold a membership snapshot for.
    pub(super) fn member_slots(&self) -> Vec<String> {
        let mut slots: Vec<String> = self
            .room_group_members
            .keys()
            .filter_map(|scope| {
                let (node, room) = scope.split_once(':')?;
                Some(self.key_slot(node, room))
            })
            .collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    /// Drop the keys of `room_id` as reached through `node`, and the
    /// distribution and requests in flight for them.
    pub(super) fn forget_room_keys(&mut self, node: &str, room_id: &str) {
        let slot = self.key_slot(node, room_id);
        self.group_keys.forget(&slot);
        self.pending_group_key_acks.retain(|(s, _), _| *s != slot);
        self.group_key_requests.remove(&slot);
    }

    /// The group keys of `slot`, for the frame codecs.
    pub(super) fn slot_keys<'a>(&'a self, slot: &'a str) -> SlotKeys<'a> {
        SlotKeys {
            keys: &self.group_keys,
            slot,
        }
    }

    /// The nodes of `slot`'s cluster, padding stripped and sorted, for
    /// [`ROOM_NODES_FIELD`]. Empty for any room but `default`.
    fn slot_room_nodes(&self, slot: &str) -> Vec<String> {
        let Some(tag) = slot.strip_prefix(DEFAULT_SLOT_PREFIX) else {
            return Vec::new();
        };
        let mut nodes = self.cluster_set(tag);
        for scope in self.room_group_members.keys() {
            if self.scope_in_slot(scope, slot) {
                if let Some((node, _)) = scope.split_once(':') {
                    nodes.insert(bare(node).to_owned());
                }
            }
        }
        let mut nodes: Vec<String> = nodes.into_iter().collect();
        nodes.sort_unstable();
        nodes
    }

    /// Put `slot`'s room on an outgoing key message: its room id, and for the
    /// public room the cluster it is about.
    pub(super) fn put_slot_room(&self, slot: &str, payload: &mut BTreeMap<String, Value>) {
        payload.insert(
            "room_id".to_owned(),
            Value::String(slot_room(slot).to_owned()),
        );
        let nodes = self.slot_room_nodes(slot);
        if !nodes.is_empty() {
            payload.insert(
                ROOM_NODES_FIELD.to_owned(),
                Value::Array(nodes.into_iter().map(Value::String).collect()),
            );
        }
    }

    /// Whether `node` is a supernode we hold anything for in the public room:
    /// a session, a membership snapshot, or a public-room slot's cluster.
    fn knows_room_node(&self, node: &str) -> bool {
        let node = bare(node);
        if node.is_empty() {
            return false;
        }
        self.supernodes.keys().any(|id| bare(id) == node)
            || self.room_group_members.keys().any(|scope| {
                scope
                    .split_once(':')
                    .is_some_and(|(n, room)| room == DEFAULT_ROOM && bare(n) == node)
            })
            || self
                .default_room_slots
                .iter()
                .any(|tag| self.cluster_set(tag).contains(node))
    }

    /// The slot a key message from `sender` about `room_id` belongs to, or
    /// `None` when it names a public room we are not in.
    ///
    /// For the public room the message names its cluster in
    /// [`ROOM_NODES_FIELD`]; the slot is ours for whichever of those nodes we
    /// know. A message without it, from an older build, is placed by its
    /// sender: the one public room whose membership lists them, or the only
    /// public room we have.
    pub(super) fn slot_from_wire(
        &self,
        room_id: &str,
        payload: &BTreeMap<String, Value>,
        sender: &str,
    ) -> Option<String> {
        if !is_wire_room(room_id) {
            return None;
        }
        if room_id != DEFAULT_ROOM {
            return Some(room_id.to_owned());
        }
        let has_sender = |slot: &String| {
            self.slot_members(slot)
                .iter()
                .any(|m| bare(m) == bare(sender))
        };
        let pick = |mut slots: Vec<String>| -> Option<String> {
            slots.sort_unstable();
            slots.dedup();
            match slots.len() {
                0 => None,
                1 => slots.pop(),
                _ => {
                    let listed: Vec<String> = slots.into_iter().filter(has_sender).collect();
                    match listed.as_slice() {
                        [only] => Some(only.clone()),
                        _ => None,
                    }
                }
            }
        };
        if let Some(nodes) = payload.get(ROOM_NODES_FIELD).and_then(Value::as_array) {
            let slots = nodes
                .iter()
                .take(MAX_ROOM_NODES)
                .filter_map(Value::as_str)
                .filter(|node| self.knows_room_node(node))
                .map(|node| self.key_slot(node, DEFAULT_ROOM))
                .collect();
            return pick(slots);
        }
        let slots: Vec<String> = self
            .member_slots()
            .into_iter()
            .filter(|slot| slot_room(slot) == DEFAULT_ROOM)
            .collect();
        let listed: Vec<String> = slots.iter().filter(|s| has_sender(s)).cloned().collect();
        if listed.is_empty() {
            pick(slots)
        } else {
            pick(listed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_wire_room, slot_label, slot_room, DEFAULT_ROOM};

    #[test]
    fn a_slot_names_its_room() {
        assert_eq!(slot_room("default@nodeA"), DEFAULT_ROOM);
        assert_eq!(slot_room("0123abcd"), "0123abcd");
        // A room id that merely starts like the public room is its own room.
        assert_eq!(slot_room("defaultish"), "defaultish");
    }

    #[test]
    fn a_slot_is_never_a_wire_room() {
        assert!(is_wire_room(DEFAULT_ROOM));
        assert!(is_wire_room("0123abcd"));
        assert!(!is_wire_room("default@nodeA"));
        assert!(!is_wire_room(""));
    }

    #[test]
    fn slot_labels_stay_short() {
        assert_eq!(slot_label("default@abcdefghijkl"), "default@abcdefgh");
        assert_eq!(slot_label("0123456789abcdef"), "01234567");
        assert_eq!(slot_label("ab"), "ab");
    }
}

#[cfg(test)]
mod slot_tests {
    //! Two unrelated supernodes each host a public room called `default`. A
    //! client on both is in two rooms with different people, and each must
    //! elect and key on its own.

    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::Arc;

    use parking_lot::RwLock;
    use serde_json::Value;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use super::{DEFAULT_ROOM, ROOM_NODES_FIELD};
    use crate::connection_manager::manager::ConnectionManager;
    use crate::connection_manager::ConnectionEvent;
    use crate::group_key::GroupKeySource;
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};

    const NODE_A: &str = "node-a";
    const NODE_A2: &str = "node-0-sibling";
    const NODE_B: &str = "node-b";

    struct Client {
        manager: ConnectionManager,
        outboxes: HashMap<String, mpsc::Receiver<Message>>,
        events: mpsc::Receiver<ConnectionEvent>,
        _profile: tempfile::TempDir,
    }

    impl Client {
        fn new(identity: Arc<Identity>, nodes: &[&str]) -> Self {
            let profile = tempfile::tempdir().unwrap();
            let store = crate::peer_store::PeerStore::open(
                &identity,
                Some(&profile.path().join("peers.dat")),
            )
            .unwrap();
            let (mut manager, events) =
                ConnectionManager::new_for_test(identity, Arc::new(RwLock::new(store)));
            let outboxes = nodes
                .iter()
                .map(|node| (node.to_string(), manager.test_add_supernode_session(node)))
                .collect();
            Self {
                manager,
                outboxes,
                events,
                _profile: profile,
            }
        }

        fn id(&self) -> String {
            self.manager.identity.public_id()
        }

        fn slot(&self, node: &str) -> String {
            self.manager.key_slot(node, DEFAULT_ROOM)
        }

        fn key(&self, node: &str, epoch: u8) -> Option<[u8; 32]> {
            let slot = self.slot(node);
            self.manager
                .group_keys
                .has_real_key(&slot)
                .then(|| self.manager.group_keys.epoch_key(&slot, epoch))
                .flatten()
        }
    }

    /// Three identities in id order.
    fn ordered() -> [Arc<Identity>; 3] {
        let mut ids: Vec<Arc<Identity>> = (0..3).map(|_| Arc::new(Identity::generate())).collect();
        ids.sort_by(|a, b| {
            a.public_id()
                .trim_end_matches('=')
                .cmp(b.public_id().trim_end_matches('='))
        });
        [ids[0].clone(), ids[1].clone(), ids[2].clone()]
    }

    fn sibling(id: &str) -> crate::cluster::ClusterMember {
        crate::cluster::ClusterMember {
            identity_pub: id.to_owned(),
            relay_addr: "127.0.0.1:1".to_owned(),
            cluster_addr: None,
            ws_addr: None,
        }
    }

    /// Deliver the sealed signals `source` queued for `target` over `node`,
    /// as that node would.
    async fn forward(source: &mut Client, node: &str, target: &mut Client) -> usize {
        let to = target.id();
        let mut moved = 0;
        let outbox = source.outboxes.get_mut(node).unwrap();
        let mut queued = Vec::new();
        while let Ok(Message::Text(raw)) = outbox.try_recv() {
            queued.push(SignalingMessage::from_json(&raw).unwrap());
        }
        for message in queued {
            if message.msg_type == MessageType::EncryptedSignal
                && message.target.as_deref() == Some(to.as_str())
            {
                moved += 1;
                target
                    .manager
                    .handle_inbound_from_supernode(node.to_owned(), message)
                    .await;
            }
        }
        moved
    }

    fn drain(client: &mut Client) {
        for outbox in client.outboxes.values_mut() {
            while outbox.try_recv().is_ok() {}
        }
    }

    /// A signed `SfuGroupKey` from `keyer` for `default`, naming `nodes` if
    /// given, sealed to `member`.
    fn key_offer(
        keyer: &Client,
        member: &str,
        nodes: Option<&[&str]>,
        epoch: u8,
        key: [u8; 32],
    ) -> SignalingMessage {
        let mut inner = SignalingMessage::new(MessageType::SfuGroupKey, keyer.id());
        inner.source_device = keyer.manager.device_id;
        inner
            .payload
            .insert("room_id".into(), Value::String(DEFAULT_ROOM.into()));
        if let Some(nodes) = nodes {
            inner.payload.insert(
                ROOM_NODES_FIELD.into(),
                Value::Array(nodes.iter().map(|n| Value::String(n.to_string())).collect()),
            );
        }
        inner
            .payload
            .insert("epoch".into(), Value::Number(u64::from(epoch).into()));
        inner.payload.insert(
            "key".into(),
            Value::String(crate::crypto::b64url_encode(&key)),
        );
        sign(keyer, &mut inner);
        let mut envelope = keyer
            .manager
            .seal_signal_to_member(&inner, member)
            .expect("sealed");
        // `dispatch_outbound` signs the envelope too.
        envelope.source_device = keyer.manager.device_id;
        sign(keyer, &mut envelope);
        envelope
    }

    fn sign(by: &Client, message: &mut SignalingMessage) {
        use base64::Engine;
        let sig = by
            .manager
            .identity
            .sign(&message.canonical_bytes().unwrap());
        message.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
    }

    /// We are on unrelated nodes A and B; Alice is in A's public room, Bob in
    /// B's. Membership is set without the keying a real roster sets off.
    fn on_two_clusters(order: [usize; 3]) -> (Client, Client, Client) {
        let ids = ordered();
        let me = Client::new(ids[order[0]].clone(), &[NODE_A, NODE_B]);
        let alice = Client::new(ids[order[1]].clone(), &[NODE_A]);
        let bob = Client::new(ids[order[2]].clone(), &[NODE_B]);
        (me, alice, bob)
    }

    fn set_members(client: &mut Client, node: &str, members: &[String]) {
        client.manager.claim_key_slot(node, DEFAULT_ROOM);
        client.manager.room_group_members.insert(
            format!("{node}:{DEFAULT_ROOM}"),
            members.iter().cloned().collect(),
        );
    }

    #[tokio::test]
    async fn each_clusters_public_room_elects_and_keys_on_its_own() {
        // Alice < me < Bob. One union over both rooms elected Alice for both,
        // so nobody keyed Bob: Alice cannot reach him and we deferred to her.
        let (mut me, mut alice, mut bob) = on_two_clusters([1, 0, 2]);
        let (me_id, alice_id, bob_id) = (me.id(), alice.id(), bob.id());
        assert_ne!(me.slot(NODE_A), me.slot(NODE_B));

        me.manager
            .sync_room_membership(NODE_A, DEFAULT_ROOM, &[alice_id.clone(), me_id.clone()])
            .await;
        me.manager
            .sync_room_membership(NODE_B, DEFAULT_ROOM, &[bob_id.clone(), me_id.clone()])
            .await;
        let b_key = me
            .key(NODE_B, 0)
            .expect("we are B's keyer and mint for Bob");
        assert!(me.key(NODE_A, 0).is_none(), "A is Alice's to key");
        assert_eq!(
            me.manager.slot_members(&me.slot(NODE_A)),
            HashSet::from([alice_id.clone()])
        );
        assert_eq!(
            me.manager.slot_members(&me.slot(NODE_B)),
            HashSet::from([bob_id.clone()])
        );

        bob.manager
            .sync_room_membership(NODE_B, DEFAULT_ROOM, &[me_id.clone(), bob_id.clone()])
            .await;
        drain(&mut bob);
        assert!(forward(&mut me, NODE_B, &mut bob).await > 0);
        assert_eq!(bob.key(NODE_B, 0), Some(b_key), "Bob holds B's key");

        alice
            .manager
            .sync_room_membership(NODE_A, DEFAULT_ROOM, &[me_id.clone(), alice_id.clone()])
            .await;
        let a_key = alice.key(NODE_A, 0).expect("Alice keys A");
        assert!(forward(&mut alice, NODE_A, &mut me).await > 0);
        assert_eq!(me.key(NODE_A, 0), Some(a_key), "A's key lands in A's slot");
        assert_eq!(me.key(NODE_B, 0), Some(b_key), "and leaves B's alone");
        assert_ne!(a_key, b_key);
    }

    #[tokio::test]
    async fn a_key_is_judged_by_the_election_of_the_room_it_names() {
        // Alice < Bob < me: Alice keys A, Bob keys B. One union over both
        // rooms elected Alice for both and refused Bob's key for his own room.
        let (mut me, alice, bob) = on_two_clusters([2, 0, 1]);
        let me_id = me.id();
        set_members(&mut me, NODE_A, &[alice.id()]);
        set_members(&mut me, NODE_B, &[bob.id()]);

        let wrong = key_offer(&bob, &me_id, Some(&[NODE_A]), 0, [1; 32]);
        me.manager
            .handle_inbound_from_supernode(NODE_B.to_owned(), wrong)
            .await;
        assert!(me.key(NODE_A, 0).is_none(), "A elects Alice, not Bob");
        assert!(me.key(NODE_B, 0).is_none(), "nor is the key put in B's");

        let right = key_offer(&bob, &me_id, Some(&[NODE_B]), 0, [2; 32]);
        me.manager
            .handle_inbound_from_supernode(NODE_B.to_owned(), right)
            .await;
        assert_eq!(me.key(NODE_B, 0), Some([2; 32]));
        assert!(me.key(NODE_A, 0).is_none());
    }

    #[tokio::test]
    async fn a_key_from_an_older_build_is_placed_by_its_sender() {
        // Without `room_nodes`, Alice's key goes to the room that lists her.
        let (mut me, alice, bob) = on_two_clusters([1, 0, 2]);
        let me_id = me.id();
        set_members(&mut me, NODE_A, &[alice.id()]);
        set_members(&mut me, NODE_B, &[bob.id()]);

        let legacy = key_offer(&alice, &me_id, None, 0, [3; 32]);
        me.manager
            .handle_inbound_from_supernode(NODE_B.to_owned(), legacy)
            .await;
        assert_eq!(me.key(NODE_A, 0), Some([3; 32]));
        assert!(me.key(NODE_B, 0).is_none());
    }

    #[tokio::test]
    async fn a_key_naming_no_node_we_know_is_refused() {
        let (mut me, alice, bob) = on_two_clusters([1, 0, 2]);
        let me_id = me.id();
        set_members(&mut me, NODE_A, &[alice.id()]);
        set_members(&mut me, NODE_B, &[bob.id()]);

        let elsewhere = key_offer(&alice, &me_id, Some(&["node-unknown"]), 0, [4; 32]);
        me.manager
            .handle_inbound_from_supernode(NODE_A.to_owned(), elsewhere)
            .await;
        assert!(me.key(NODE_A, 0).is_none());
        assert!(me.key(NODE_B, 0).is_none());
    }

    #[tokio::test]
    async fn a_sibling_learned_later_joins_its_clusters_slot() {
        let (mut me, alice, _bob) = on_two_clusters([1, 0, 2]);
        let slot = me.manager.claim_key_slot(NODE_A, DEFAULT_ROOM);
        // The roster names a sibling whose id sorts first. The slot must stay
        // where it is, or its keys would be lost.
        me.manager
            .record_cluster_members(NODE_A, &[sibling(NODE_A2)]);
        assert_eq!(me.manager.claim_key_slot(NODE_A2, DEFAULT_ROOM), slot);
        assert_eq!(me.slot(NODE_A), slot);
        assert_ne!(me.slot(NODE_B), slot, "an unrelated node keeps its own");

        // Rosters from either node fold into one room.
        let carol = Identity::generate().public_id();
        set_members(&mut me, NODE_A, &[alice.id()]);
        set_members(&mut me, NODE_A2, std::slice::from_ref(&carol));
        assert_eq!(
            me.manager.slot_members(&slot),
            HashSet::from([alice.id(), carol])
        );

        // A key that names only the sibling still lands in the slot.
        let mut payload = BTreeMap::new();
        payload.insert(
            ROOM_NODES_FIELD.to_owned(),
            Value::Array(vec![Value::String(NODE_A2.into())]),
        );
        assert_eq!(
            me.manager
                .slot_from_wire(DEFAULT_ROOM, &payload, &alice.id()),
            Some(slot.clone())
        );

        // And what we send names the whole cluster.
        let mut out = BTreeMap::new();
        me.manager.put_slot_room(&slot, &mut out);
        assert_eq!(out["room_id"], Value::String(DEFAULT_ROOM.into()));
        let named: Vec<&str> = out[ROOM_NODES_FIELD]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(named, vec![NODE_A2, NODE_A]);
    }

    #[tokio::test]
    async fn other_rooms_key_by_their_id_as_before() {
        let (mut me, alice, bob) = on_two_clusters([1, 0, 2]);
        const ROOM: &str = "0123abcd";
        assert_eq!(me.manager.claim_key_slot(NODE_A, ROOM), ROOM);
        assert_eq!(me.manager.claim_key_slot(NODE_B, ROOM), ROOM);
        // A room id is unique on any host, so every node's roster is one room.
        for (node, who) in [(NODE_A, alice.id()), (NODE_B, bob.id())] {
            me.manager
                .room_group_members
                .insert(format!("{node}:{ROOM}"), HashSet::from([who]));
        }
        assert_eq!(
            me.manager.slot_members(ROOM),
            HashSet::from([alice.id(), bob.id()])
        );
        let mut out = BTreeMap::new();
        me.manager.put_slot_room(ROOM, &mut out);
        assert!(!out.contains_key(ROOM_NODES_FIELD));
        assert!(me.manager.default_room_slots.is_empty());
    }

    #[tokio::test]
    async fn a_slot_shaped_room_id_from_the_wire_is_refused() {
        let (mut me, alice, _bob) = on_two_clusters([1, 0, 2]);
        set_members(&mut me, NODE_A, &[alice.id()]);
        let slot = me.slot(NODE_A);
        assert_eq!(
            me.manager
                .slot_from_wire(&slot, &BTreeMap::new(), &alice.id()),
            None
        );
        assert_eq!(me.manager.inbound_key_slot(Some(NODE_A), &slot), None);
        assert_eq!(me.manager.inbound_key_slot(None, &slot), None);
    }

    #[tokio::test]
    async fn content_without_a_node_is_placed_only_when_one_public_room_is_keyed() {
        let (mut me, alice, bob) = on_two_clusters([1, 0, 2]);
        set_members(&mut me, NODE_A, &[alice.id()]);
        assert_eq!(
            me.manager.inbound_key_slot(None, DEFAULT_ROOM),
            Some(me.slot(NODE_A))
        );
        set_members(&mut me, NODE_B, &[bob.id()]);
        assert_eq!(me.manager.inbound_key_slot(None, DEFAULT_ROOM), None);
        assert_eq!(
            me.manager.inbound_key_slot(Some(NODE_B), DEFAULT_ROOM),
            Some(me.slot(NODE_B))
        );
    }

    fn signed_by(identity: &Identity, message: &mut SignalingMessage) {
        use base64::Engine;
        let sig = identity.sign(&message.canonical_bytes().unwrap());
        message.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
    }

    fn take_events(client: &mut Client) -> Vec<ConnectionEvent> {
        let mut out = Vec::new();
        while let Ok(event) = client.events.try_recv() {
            out.push(event);
        }
        out
    }

    fn take_signals(client: &mut Client, node: &str) -> Vec<SignalingMessage> {
        let outbox = client.outboxes.get_mut(node).unwrap();
        let mut out = Vec::new();
        while let Ok(Message::Text(raw)) = outbox.try_recv() {
            let message = SignalingMessage::from_json(&raw).unwrap();
            if message.msg_type == MessageType::EncryptedSignal {
                out.push(message);
            }
        }
        out
    }

    /// A frame sealed under the deterministic epoch-0 key opens with
    /// `SenderKeysGroup` and must not be accepted as room content. The member
    /// holds no distributed key, so the frame is unopenable and the member
    /// asks the elected keyer.
    #[tokio::test]
    async fn a_fallback_sealed_frame_is_not_room_content_and_asks_for_a_key() {
        let ids = ordered();
        let sender = ids[0].clone();
        let sender_pub = sender.public_id();
        let mut us = Client::new(ids[1].clone(), &[NODE_A]);
        let me = us.id();
        set_members(&mut us, NODE_A, &[sender_pub.clone(), me]);
        let slot = us.slot(NODE_A);

        let fallback = crate::group_key::SenderKeysGroup::new();
        assert!(
            GroupKeySource::epoch_key(&fallback, DEFAULT_ROOM, 0).is_some(),
            "the low-level fallback still exists"
        );
        assert!(
            GroupKeySource::epoch_key(&us.manager.slot_keys(&slot), DEFAULT_ROOM, 0).is_none(),
            "a live receive path must not see it before a key is installed"
        );

        let (epoch, sealed) =
            crate::group_key::seal_chat_body(&fallback, DEFAULT_ROOM, &sender_pub, "m1", b"secret")
                .expect("fallback seals epoch 0");
        assert_eq!(epoch, 0);
        assert!(crate::group_key::open_chat_body(
            &fallback,
            DEFAULT_ROOM,
            &sender_pub,
            "m1",
            epoch,
            &sealed,
        )
        .is_some());

        let mut chat = SignalingMessage::new(MessageType::SfuChat, sender_pub.clone());
        chat.payload
            .insert("room_id".into(), Value::String(DEFAULT_ROOM.into()));
        chat.payload
            .insert("message_id".into(), Value::String("m1".into()));
        chat.payload.insert("e2e".into(), Value::Bool(true));
        chat.payload
            .insert("epoch".into(), Value::Number(u64::from(epoch).into()));
        chat.payload.insert(
            "body".into(),
            Value::String(crate::crypto::b64url_encode(&sealed)),
        );
        signed_by(&sender, &mut chat);

        take_events(&mut us);
        take_signals(&mut us, NODE_A);
        us.manager
            .handle_inbound_from_supernode(NODE_A.to_owned(), chat)
            .await;
        assert!(
            !take_events(&mut us)
                .iter()
                .any(|event| matches!(event, ConnectionEvent::RoomChatMessage { .. })),
            "a fallback-sealed body is not room chat"
        );
        let asked = take_signals(&mut us, NODE_A);
        assert_eq!(asked.len(), 1, "one key request");
        assert_eq!(asked[0].target.as_deref(), Some(sender_pub.as_str()));

        let voice =
            crate::group_key::seal_voice_frame(&fallback, DEFAULT_ROOM, &sender_pub, 1, b"opus")
                .expect("fallback seals voice");
        let mut audio = SignalingMessage::new(MessageType::SfuAudio, sender_pub.clone());
        audio.payload.insert(
            "audio".into(),
            Value::String(crate::crypto::b64url_encode(&voice)),
        );
        audio.payload.insert("e2e".into(), Value::Bool(true));
        audio
            .payload
            .insert("room_id".into(), Value::String(DEFAULT_ROOM.into()));
        audio
            .payload
            .insert("seq".into(), Value::Number(1u64.into()));
        signed_by(&sender, &mut audio);
        us.manager
            .handle_inbound_from_supernode(NODE_A.to_owned(), audio)
            .await;
        assert!(
            !take_events(&mut us)
                .iter()
                .any(|event| matches!(event, ConnectionEvent::SfuAudioReceived { .. })),
            "a fallback-sealed voice frame is not room audio"
        );
    }
}
