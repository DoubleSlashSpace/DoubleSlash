//! Room store — client-owned, encrypted persistence for voice room definitions.
//!
//! The supernode never persists rooms; rooms are client-owned data. When the
//! client connects to a supernode, saved rooms are sent via `SFU_ROOM_CREATE`
//! to be recreated on the fly.
//!
//! File: `~/.doubleslash/my_rooms.dat` — AES-256-GCM envelope keyed by HKDF
//! subkey of the user's Identity.
//!
//! ## Schema versioning
//!
//! The inner JSON carries `"schema": 1`. Bump to `2` (and add a migration
//! in `load`) if a field is renamed, removed, or changes type. New optional
//! fields with `#[serde(default)]` do NOT require a bump.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use doubleslash_features::RoomCertificate;

use crate::crypto::{decrypt_blob, encrypt_blob};
use crate::error::Result;
use crate::identity::Identity;

mod own_sync;

pub use own_sync::{OwnRoomMerge, OwnRoomSnapshot, RoomRemoval};

/// Removal records one store keeps; the oldest go first.
const MAX_STORED_REMOVALS: usize = 1024;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub const ROOM_STORE_FILE: &str = "my_rooms.dat";
pub const ROOM_STORE_LABEL: &str = "doubleslash-store/rooms/v1";

// ---------------------------------------------------------------------------
// RoomEntry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomEntry {
    pub room_id: String,
    pub room_name: String,
    #[serde(default = "default_room_type")]
    pub room_type: String,
    #[serde(default)]
    pub supernode_id: String,
    #[serde(default)]
    pub creator_id: String,
    #[serde(default)]
    pub invite_token: String,
    #[serde(default)]
    pub is_creator: bool,
    /// Space tree fields (Layer 1). `""` = legacy flat room (no Space).
    #[serde(default)]
    pub space_id: String,
    /// Parent node id in the Space; `""` = top-level / legacy.
    #[serde(default)]
    pub parent_id: String,
    /// Owner-controlled invite policy: `""` (inherit) | `"owner"` | `"members"`.
    #[serde(default)]
    pub invite_policy: String,
    /// The owner-signed certificate for this room. Any member presents it to
    /// bring the room back on a node that has forgotten it; see
    /// [`doubleslash_features::room_cert`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_cert: Option<RoomCertificate>,
}

fn default_room_type() -> String {
    "public".to_string()
}

/// The certificate to keep for `room_id`: `incoming` when it verifies, names
/// this room and is newer than `held` from the same owner; otherwise `held`.
fn newer_room_cert(
    room_id: &str,
    held: Option<RoomCertificate>,
    incoming: Option<RoomCertificate>,
) -> Option<RoomCertificate> {
    let Some(incoming) = incoming.filter(|c| c.room_id == room_id && c.verify().is_ok()) else {
        return held;
    };
    match held {
        Some(held) if held == incoming || !incoming.supersedes(&held) => Some(held),
        _ => Some(incoming),
    }
}

/// Take the owner-signed description over whatever the entry held: the
/// certificate is the owner's word on the room's name, type and policy.
fn apply_room_cert(entry: &mut RoomEntry) {
    let Some(cert) = entry.room_cert.as_ref() else {
        return;
    };
    entry.room_name = cert.room_name.clone();
    entry.room_type = cert.room_type.clone();
    entry.invite_policy = cert.invite_policy.clone();
    if entry.creator_id.is_empty() {
        entry.creator_id = cert.owner_pub.clone();
    }
    if !cert.rotation_signature.is_empty() && !cert.admits_secret(&entry.invite_token) {
        entry.invite_token.clear();
    }
}

impl RoomEntry {
    pub fn new(room_id: impl Into<String>, room_name: impl Into<String>) -> Self {
        Self {
            room_id: room_id.into(),
            room_name: room_name.into(),
            room_type: "public".to_string(),
            supernode_id: String::new(),
            creator_id: String::new(),
            invite_token: String::new(),
            is_creator: false,
            space_id: String::new(),
            parent_id: String::new(),
            invite_policy: String::new(),
            room_cert: None,
        }
    }

    pub fn with_room_cert(mut self, cert: Option<RoomCertificate>) -> Self {
        self.room_cert = cert;
        self
    }

    pub fn with_type(mut self, room_type: impl Into<String>) -> Self {
        self.room_type = room_type.into();
        self
    }

    pub fn with_supernode(mut self, supernode_id: impl Into<String>) -> Self {
        self.supernode_id = supernode_id.into();
        self
    }

    pub fn with_creator(mut self, creator_id: impl Into<String>, is_creator: bool) -> Self {
        self.creator_id = creator_id.into();
        self.is_creator = is_creator;
        self
    }

    pub fn with_invite_token(mut self, token: impl Into<String>) -> Self {
        self.invite_token = token.into();
        self
    }

    /// Set the room's invite-mint policy (`"owner"` or `"members"`). Empty
    /// stays empty (interpreted as "unset" — the supernode defaults to
    /// `"owner"`); any non-`"members"` value is left as-is here (normalization
    /// to a known value happens supernode-side).
    pub fn with_invite_policy(mut self, policy: impl Into<String>) -> Self {
        self.invite_policy = policy.into();
        self
    }
}

// ---------------------------------------------------------------------------
// Serialized format
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct StoreData {
    #[serde(default = "default_schema")]
    schema: u32,
    rooms: Vec<RoomEntry>,
    #[serde(default)]
    deleted_ids: Vec<String>,
    /// Owner-held Space trees (Layer 1), keyed on disk by insertion order.
    /// Additive `#[serde(default)]` field — no schema bump per the file's rule.
    #[serde(default)]
    spaces: Vec<crate::space::Space>,
    /// When the user last added each room here, by room id. Own-device sync
    /// compares it with a sibling's removal; additive, no schema bump.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    added_at: std::collections::BTreeMap<String, u64>,
    /// Rooms removed on this device or a sibling, for own-device sync.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    removals: Vec<RoomRemoval>,
}

fn default_schema() -> u32 {
    1
}

// ---------------------------------------------------------------------------
// RoomStore
// ---------------------------------------------------------------------------

/// Thread-safe encrypted store for the peer's room definitions.
///
/// Rooms are keyed by `(supernode_id, room_id)`. Sidebar hide keys use the
/// same composite format so removals stay scoped per supernode.
pub struct RoomStore {
    file_path: PathBuf,
    key: [u8; 32],
    rooms: HashMap<String, RoomEntry>,
    deleted_ids: HashSet<String>,
    /// Owner-held Space trees keyed by `space_id`.
    spaces: HashMap<String, crate::space::Space>,
    /// When the user last added each room on this device (seconds), keyed by
    /// room id. Only an explicit add counts: a supernode's room list and a
    /// reconnect replay leave it alone, so neither outranks a removal made on
    /// a sibling device.
    added_at: HashMap<String, u64>,
    /// Removals to pass to our other devices, keyed by room id.
    removals: HashMap<String, RoomRemoval>,
}

impl RoomStore {
    /// Composite storage key for a room on a specific supernode.
    pub fn entry_key(supernode_id: &str, room_id: &str) -> String {
        format!("{supernode_id}:{room_id}")
    }

    /// Open and load the room store. Creates an empty store if the file does
    /// not exist yet.
    pub fn open(identity: &Identity, file_path: Option<&Path>) -> Result<Self> {
        let default_dir = Identity::default_key_dir();
        let path = file_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_dir.join(ROOM_STORE_FILE));
        crate::store_migration::upgrade_file(identity, &path, ROOM_STORE_LABEL);
        let key = identity.derive_store_key(ROOM_STORE_LABEL)?;
        Self::open_with_key(&key, &path)
    }

    /// Open with the rooms subkey, without granting identity signing authority.
    pub fn open_with_key(key: &[u8; 32], path: &Path) -> Result<Self> {
        let mut store = Self {
            file_path: path.to_owned(),
            key: *key,
            rooms: HashMap::new(),
            deleted_ids: HashSet::new(),
            spaces: HashMap::new(),
            added_at: HashMap::new(),
            removals: HashMap::new(),
        };
        store.load()?;
        Ok(store)
    }

    fn load(&mut self) -> Result<()> {
        if !self.file_path.exists() {
            return Ok(());
        }
        let envelope = std::fs::read(&self.file_path).map_err(crate::error::ClientError::Io)?;
        let plaintext = decrypt_blob(&self.key, &envelope)?;
        let data: StoreData = serde_json::from_slice(&plaintext)
            .map_err(|e| crate::error::ClientError::Store(e.to_string()))?;
        if data.schema != 1 {
            warn!(
                "Room store schema version {} is newer than supported (1); \
                 some fields may be ignored",
                data.schema
            );
        }
        for entry in data.rooms {
            if entry.supernode_id.is_empty() {
                warn!(
                    "RoomStore: skipping malformed entry with missing supernode_id ({})",
                    &entry.room_id[..entry.room_id.len().min(12)]
                );
                continue;
            }
            let key = Self::entry_key(&entry.supernode_id, &entry.room_id);
            self.rooms.insert(key, entry);
        }
        for id in data.deleted_ids {
            self.deleted_ids.insert(id);
        }
        for space in data.spaces {
            self.spaces.insert(space.space_id.clone(), space);
        }
        self.added_at.extend(data.added_at);
        for removal in data.removals {
            self.removals.insert(removal.room_id.clone(), removal);
        }
        Ok(())
    }

    /// Flush the new envelope to a sibling file, then replace `my_rooms.dat`.
    /// A failure leaves the previous file in place.
    fn save(&self) -> Result<()> {
        crate::durable_file::replace_file(&self.file_path, &self.backup_snapshot()?)?;
        Ok(())
    }

    /// Snapshot definitions, Space trees and sidebar tombstones together.
    pub fn backup_snapshot(&self) -> Result<Vec<u8>> {
        let data = StoreData {
            schema: 1,
            rooms: {
                let mut v: Vec<RoomEntry> = self.rooms.values().cloned().collect();
                v.sort_by(|a, b| {
                    a.supernode_id
                        .cmp(&b.supernode_id)
                        .then_with(|| a.room_name.cmp(&b.room_name))
                });
                v
            },
            deleted_ids: self.deleted_ids.iter().cloned().collect(),
            spaces: {
                let mut v: Vec<crate::space::Space> = self.spaces.values().cloned().collect();
                v.sort_by(|a, b| a.space_id.cmp(&b.space_id));
                v
            },
            added_at: self
                .added_at
                .iter()
                .map(|(room, at)| (room.clone(), *at))
                .collect(),
            removals: self.removals_newest_first(),
        };
        let plaintext = serde_json::to_vec(&data)
            .map_err(|e| crate::error::ClientError::Store(e.to_string()))?;
        encrypt_blob(&self.key, &plaintext)
    }

    // -- Space tree (Layer 1) ----------------------------------------------

    /// The `space_id` (Server node id) for a Space owned by `owner_pub` on
    /// `supernode_id`. Deterministic, so a room can be adopted before its Space
    /// exists in the store.
    pub fn space_id_for(owner_pub: &str, supernode_id: &str) -> String {
        crate::space::derive_node_id("", owner_pub, supernode_id)
    }

    /// A snapshot of an owned Space by id, if present.
    pub fn get_space(&self, space_id: &str) -> Option<crate::space::Space> {
        self.spaces.get(space_id).cloned()
    }

    /// All owned Spaces (sorted by id), for building invite proofs / roots.
    pub fn all_spaces(&self) -> Vec<crate::space::Space> {
        let mut v: Vec<crate::space::Space> = self.spaces.values().cloned().collect();
        v.sort_by(|a, b| a.space_id.cmp(&b.space_id));
        v
    }

    /// Adopt `room_id` as a Room node in the owner's Space for `supernode_id`,
    /// creating the Space (Server root) on first use. The room leaf's `node_id`
    /// is the existing `room_id` (design §3.3) so live room state and sidebar
    /// keys don't churn.
    ///
    /// `parent_node_id` selects where the room nests: `""` → directly under the
    /// Server node (a top-level room); otherwise the given node id (a nested
    /// sub-room under another room). Bumps the epoch, re-signs the root with
    /// `sign` (e.g. `|b| identity.sign(b)`), persists, stamps the stored
    /// `RoomEntry`, and returns the new signed root.
    #[allow(clippy::too_many_arguments)]
    pub fn adopt_room_into_space(
        &mut self,
        owner_pub: &str,
        supernode_id: &str,
        room_id: &str,
        room_name: &str,
        room_type: &str,
        parent_node_id: &str,
        issued_at: u64,
        sign: impl Fn(&[u8]) -> Vec<u8>,
    ) -> Result<crate::space::SignedSpaceRoot> {
        let space_id = Self::space_id_for(owner_pub, supernode_id);
        // Empty / self-referential parent → nest directly under the Server node.
        let parent_id = if parent_node_id.is_empty() || parent_node_id == room_id {
            space_id.clone()
        } else {
            parent_node_id.to_owned()
        };
        let space = self
            .spaces
            .entry(space_id.clone())
            .or_insert_with(|| crate::space::Space::new_server(owner_pub, supernode_id));
        let node_type = if room_type.eq_ignore_ascii_case("private") {
            "private"
        } else {
            "public"
        };
        space.upsert_node(crate::space::SpaceNode {
            node_id: room_id.to_owned(),
            parent_id: parent_id.clone(),
            kind: "room".to_owned(),
            name: room_name.to_owned(),
            node_type: node_type.to_owned(),
            owner_pub: owner_pub.to_owned(),
            invite_policy: String::new(),
            inherit: false,
            key_commit: String::new(),
        });
        let root = space.signed_root(issued_at, sign);
        // Stamp the stored RoomEntry (if it exists) so the sidebar can render
        // the nesting: `space_id` = the tree, `parent_id` = Server or parent room.
        if let Some(entry) = self.rooms.get_mut(&Self::entry_key(supernode_id, room_id)) {
            entry.space_id = space_id.clone();
            entry.parent_id = parent_id;
        }
        self.save()?;
        Ok(root)
    }

    /// Stamp Space-tree linkage onto an already-stored room (e.g. from an
    /// accepted invite's inclusion proof) so the sidebar can nest it under its
    /// parent. Only overwrites with non-empty values; no-op if the room isn't
    /// stored or nothing changes. Persists when it does.
    pub fn set_space_linkage(
        &mut self,
        supernode_id: &str,
        room_id: &str,
        parent_id: &str,
        space_id: &str,
    ) -> Result<()> {
        let Some(entry) = self.rooms.get_mut(&Self::entry_key(supernode_id, room_id)) else {
            return Ok(());
        };
        let mut changed = false;
        if !parent_id.is_empty() && entry.parent_id != parent_id {
            entry.parent_id = parent_id.to_owned();
            changed = true;
        }
        if !space_id.is_empty() && entry.space_id != space_id {
            entry.space_id = space_id.to_owned();
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    // -- CRUD ---------------------------------------------------------------

    /// Add or replace a room entry and persist.
    pub fn add(&mut self, entry: RoomEntry) -> Result<()> {
        if entry.supernode_id.is_empty() {
            return Err(crate::error::ClientError::Store(
                "room entry missing supernode_id".to_owned(),
            ));
        }
        let hide_key = Self::sidebar_hide_key(&entry.supernode_id, &entry.room_id);
        let was_hidden = self.deleted_ids.remove(&hide_key);
        info!(
            "RoomStore: saving room '{}' ({}) on supernode {}",
            entry.room_name,
            &entry.room_id[..entry.room_id.len().min(12)],
            &entry.supernode_id[..entry.supernode_id.len().min(12)]
        );
        let key = Self::entry_key(&entry.supernode_id, &entry.room_id);
        if was_hidden || !self.rooms.contains_key(&key) {
            self.note_added(&entry.room_id);
        }
        self.rooms.insert(key, entry);
        self.save()
    }

    /// Merge a room entry with any existing record (keeps non-empty prior fields).
    ///
    /// For explicit user actions: create, join, accept an invite. A room this
    /// adds or brings back counts as added now for own-device sync.
    pub fn upsert(&mut self, entry: RoomEntry) -> Result<()> {
        if self.merge_in_memory(entry, true)? {
            self.save()?;
        }
        Ok(())
    }

    /// Record that the user added `room_id` on this device just now, which
    /// outranks a sibling's earlier removal and cancels our own.
    fn note_added(&mut self, room_id: &str) {
        if room_id.is_empty() || room_id == "default" {
            return;
        }
        self.added_at.insert(room_id.to_owned(), now_secs());
        self.removals.remove(room_id);
    }

    /// Removal records, newest first, capped at [`MAX_STORED_REMOVALS`].
    fn removals_newest_first(&self) -> Vec<RoomRemoval> {
        let mut v: Vec<RoomRemoval> = self.removals.values().cloned().collect();
        v.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.room_id.cmp(&b.room_id)));
        v.truncate(MAX_STORED_REMOVALS);
        v
    }

    /// Merge `entry` into the in-memory map **without persisting**.
    ///
    /// Returns whether anything actually changed, so callers can skip the write
    /// entirely. That matters because [`save`](Self::save) re-serialises,
    /// re-encrypts and rewrites the *whole* store: a room list arriving with 4
    /// unchanged rooms previously cost 4 full-file writes for no state change,
    /// and a reconnect replays that list several times over.
    ///
    /// `explicit` marks a user action, which stamps a newly added or un-hidden
    /// room for own-device sync. A passive room list must not: a room a sibling
    /// removed would come back on the strength of a list that still names it.
    fn merge_in_memory(&mut self, entry: RoomEntry, explicit: bool) -> Result<bool> {
        if entry.supernode_id.is_empty() {
            return Err(crate::error::ClientError::Store(
                "room entry missing supernode_id".to_owned(),
            ));
        }
        let key = Self::entry_key(&entry.supernode_id, &entry.room_id);
        let merged = if let Some(existing) = self.rooms.get(&key) {
            let mut m = entry;
            let incoming_name_is_id = m.room_name == m.room_id;
            if m.room_name.is_empty()
                || (incoming_name_is_id
                    && !existing.room_name.is_empty()
                    && existing.room_name != existing.room_id)
            {
                m.room_name = existing.room_name.clone();
            }
            if m.room_type.is_empty() {
                m.room_type = existing.room_type.clone();
            } else if existing.room_type == "private"
                && m.room_type == "public"
                && (existing.is_creator || !existing.invite_token.is_empty())
            {
                // Passive room-list sync must not downgrade a stored private room
                // back to public — that flips join_room off the invite path and the
                // supernode silently denies SfuJoin for non-members.
                m.room_type = existing.room_type.clone();
            }
            if m.creator_id.is_empty() {
                m.creator_id = existing.creator_id.clone();
            }
            if m.invite_token.is_empty() {
                m.invite_token = existing.invite_token.clone();
            }
            // Preserve client-only Space-tree fields: the supernode room list
            // (synced via `sync_from_room_list`) carries none of these, so
            // without this a sub-room's parent linkage would be wiped on the next
            // room-list update and the sidebar tree would flatten.
            if m.space_id.is_empty() {
                m.space_id = existing.space_id.clone();
            }
            if m.parent_id.is_empty() {
                m.parent_id = existing.parent_id.clone();
            }
            if m.invite_policy.is_empty() {
                m.invite_policy = existing.invite_policy.clone();
            }
            m.is_creator = m.is_creator || existing.is_creator;
            m.room_cert = newer_room_cert(&m.room_id, existing.room_cert.clone(), m.room_cert);
            if m.room_cert.as_ref().is_some_and(|cert| {
                !cert.rotation_signature.is_empty()
                    && !cert.admits_secret(&m.invite_token)
                    && cert.admits_secret(&existing.invite_token)
            }) {
                m.invite_token = existing.invite_token.clone();
            }
            apply_room_cert(&mut m);
            m
        } else {
            let mut m = entry;
            m.room_cert = newer_room_cert(&m.room_id, None, m.room_cert);
            apply_room_cert(&mut m);
            m
        };

        let hide_key = Self::sidebar_hide_key(&merged.supernode_id, &merged.room_id);
        let was_hidden = self.deleted_ids.remove(&hide_key);
        let is_new = !self.rooms.contains_key(&key);
        if explicit && (is_new || was_hidden) {
            self.note_added(&merged.room_id);
        }
        let unchanged = self.rooms.get(&key).is_some_and(|cur| *cur == merged);
        if unchanged && !was_hidden {
            return Ok(false);
        }

        info!(
            "RoomStore: saving room '{}' ({}) on supernode {}",
            merged.room_name,
            &merged.room_id[..merged.room_id.len().min(12)],
            &merged.supernode_id[..merged.supernode_id.len().min(12)]
        );
        self.rooms.insert(key, merged);
        Ok(true)
    }

    /// Merge many entries, persisting **once** at the end.
    ///
    /// The room-list sync path calls this instead of upserting per room: with
    /// per-room saves, a 4-room list cost 4 whole-file re-encrypts, and a single
    /// reconnect replayed that list around eleven times — 44 rewrites of the
    /// entire store where at most one was needed.
    pub fn upsert_many_from_remote(
        &mut self,
        entries: impl IntoIterator<Item = RoomEntry>,
    ) -> Result<()> {
        let mut dirty = false;
        for entry in entries {
            // Same tombstone rule as `upsert_from_remote`: a room the user hid
            // locally must not be resurrected by a passive list sync.
            if !entry.supernode_id.is_empty()
                && self.is_hidden_from_sidebar(&entry.supernode_id, &entry.room_id)
            {
                continue;
            }
            match self.merge_in_memory(entry, false) {
                Ok(changed) => dirty |= changed,
                Err(e) => warn!("room_store sync from list error: {e}"),
            }
        }
        if dirty {
            self.save()?;
        }
        Ok(())
    }

    /// Save the rooms a supernode lists, under `supernode_id`.
    ///
    /// Both clients call this when a node's room list arrives, so a node shows
    /// its rooms, `default` included, before this device has joined any of
    /// them. A remote name or type only replaces the stored one when present,
    /// and a hidden room stays hidden (see [`upsert_many_from_remote`]).
    pub fn sync_from_room_list(
        &mut self,
        supernode_id: &str,
        rooms: &serde_json::Value,
    ) -> Result<()> {
        let Some(arr) = rooms.as_array() else {
            return Ok(());
        };
        let mut pending: Vec<RoomEntry> = Vec::with_capacity(arr.len());
        for room in arr {
            let room_id = room
                .get("room_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if room_id.is_empty() {
                continue;
            }
            let existing = self.get(supernode_id, room_id);
            let room_name = room
                .get("name")
                .or_else(|| room.get("room_name"))
                .and_then(|v| v.as_str())
                .filter(|n| !n.is_empty() && *n != room_id)
                .map(str::to_owned)
                .or_else(|| {
                    existing
                        .filter(|e| !e.room_name.is_empty() && e.room_name != room_id)
                        .map(|e| e.room_name.clone())
                })
                .unwrap_or_else(|| room_id.to_owned());
            // Only take the remote room_type when it is explicitly present and
            // non-empty; otherwise keep the stored type. Defaulting an absent value
            // to "public" here would downgrade a stored *private* room (via upsert's
            // non-empty-wins merge), flipping join_room off the token/invite path so
            // the supernode silently denies entry to the private room.
            let room_type = room
                .get("room_type")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    existing
                        .map(|e| e.room_type.clone())
                        .filter(|t| !t.is_empty())
                })
                .unwrap_or_else(|| "public".to_owned());
            let creator_id = room
                .get("creator_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let is_creator = existing.map(|e| e.is_creator).unwrap_or(false);
            let invite_token = existing.map(|e| e.invite_token.as_str()).unwrap_or("");
            // The node hands out the certificate so members can keep it; it is
            // checked before it is stored.
            let room_cert = room
                .get("room_cert")
                .and_then(RoomCertificate::from_value_verified);
            let entry = RoomEntry::new(room_id, room_name)
                .with_room_cert(room_cert)
                .with_type(&room_type)
                .with_supernode(supernode_id)
                .with_creator(
                    if creator_id.is_empty() {
                        existing.map(|e| e.creator_id.as_str()).unwrap_or("")
                    } else {
                        creator_id
                    },
                    is_creator,
                )
                .with_invite_token(invite_token);
            pending.push(entry);
        }

        // Persist once for the whole list rather than once per room. A room the
        // user hid locally is not resurrected: a plain upsert would clear the
        // hide tombstone and un-hide every listed room each time a list arrives.
        self.upsert_many_from_remote(pending)
    }

    /// Passive-sync variant of [`upsert`] for the supernode's room list.
    ///
    /// A room the supernode still lists but the user hid locally must NOT be
    /// resurrected: [`add`] clears the hide tombstone, so upserting every listed
    /// room would un-hide them all the moment a room list arrives (e.g. right
    /// after accepting an invite). When the room is currently hidden this is a
    /// no-op — the tombstone and stored entry are left untouched. Explicit user
    /// actions (create / join / accept-invite) still go through [`upsert`] and
    /// intentionally un-hide.
    pub fn upsert_from_remote(&mut self, entry: RoomEntry) -> Result<()> {
        if !entry.supernode_id.is_empty()
            && self.is_hidden_from_sidebar(&entry.supernode_id, &entry.room_id)
        {
            return Ok(());
        }
        if self.merge_in_memory(entry, false)? {
            self.save()?;
        }
        Ok(())
    }

    /// Keep `cert` on every stored copy of its room, and `secret` as the
    /// invite token when the certificate commits to it. Returns whether
    /// anything changed. A certificate that does not verify, or is older than
    /// the one held, changes nothing.
    pub fn set_room_cert(&mut self, cert: &RoomCertificate, secret: &str) -> Result<bool> {
        if cert.verify().is_err() {
            return Ok(false);
        }
        let mut previous = Vec::new();
        for (key, entry) in self
            .rooms
            .iter_mut()
            .filter(|(_, e)| e.room_id == cert.room_id)
        {
            let before = entry.clone();
            entry.room_cert =
                newer_room_cert(&cert.room_id, entry.room_cert.take(), Some(cert.clone()));
            apply_room_cert(entry);
            if entry.room_cert.as_ref() == Some(cert) && cert.admits_secret(secret) {
                entry.invite_token = secret.to_owned();
            }
            if *entry != before {
                previous.push((key.clone(), before));
            }
        }
        if previous.is_empty() {
            return Ok(false);
        }
        if let Err(error) = self.save() {
            self.rooms.extend(previous);
            return Err(error);
        }
        Ok(true)
    }

    fn owned_private_room_cert(&self, room_id: &str, owner: &str) -> Option<RoomCertificate> {
        if let Some(cert) = self.room_cert_for(room_id) {
            return (cert.is_private() && cert.is_owner(owner)).then_some(cert);
        }
        let entry = self.rooms.values().find(|entry| {
            entry.room_id == room_id && entry.room_type == "private" && entry.is_creator
        })?;
        let mut cert = RoomCertificate::new(
            owner,
            &entry.room_name,
            "private",
            &entry.invite_policy,
            &entry.invite_token,
            0,
        );
        if !doubleslash_features::room_cert::room_id_matches(room_id, owner, &entry.room_name) {
            return None;
        }
        cert.room_id = room_id.to_owned();
        Some(cert)
    }

    pub fn can_rotate_room_secret(&self, room_id: &str, owner: &str) -> bool {
        self.owned_private_room_cert(room_id, owner).is_some()
    }

    /// Rotated private-room credentials this device can present.
    ///
    /// One entry per room: the newest stored certificate that carries a
    /// rotation, with the secret that certificate commits to. A copy that
    /// still holds the secret the rotation replaced is left out.
    pub fn held_secret_rotations(&self) -> Vec<(RoomCertificate, String)> {
        let mut best: std::collections::BTreeMap<String, (RoomCertificate, String)> =
            std::collections::BTreeMap::new();
        for entry in self.rooms.values() {
            let Some(cert) = entry.room_cert.clone() else {
                continue;
            };
            if cert.secret_rotation().is_none() || !cert.admits_secret(&entry.invite_token) {
                continue;
            }
            let keep = match best.get(&entry.room_id) {
                Some((held, _)) => &cert == held || cert.supersedes(held),
                None => true,
            };
            if keep {
                best.insert(entry.room_id.clone(), (cert, entry.invite_token.clone()));
            }
        }
        best.into_values().collect()
    }

    /// Save the owner's new credential before publishing it. Reconnect replay
    /// carries it even if the connection is interrupted during publication.
    pub fn rotate_room_secret(
        &mut self,
        room_id: &str,
        identity: &crate::identity::Identity,
    ) -> Result<(RoomCertificate, String)> {
        let cert = self
            .owned_private_room_cert(room_id, &identity.public_id())
            .ok_or_else(|| {
                crate::error::ClientError::Store(
                    "Only the private room owner can reset invites".into(),
                )
            })?;
        let secret = crate::crypto::generate_nonce_hex(16);
        let next = cert
            .rotated(&secret, now_secs(), |bytes| identity.sign(bytes))
            .ok_or_else(|| {
                crate::error::ClientError::Store("Could not sign the room secret rotation".into())
            })?;
        if !self.set_room_cert(&next, &secret)? {
            return Err(crate::error::ClientError::Store(
                "Could not save the new room secret".into(),
            ));
        }
        Ok((next, secret))
    }

    /// Keep a certificate the connection manager reports
    /// (`ConnectionEvent::RoomCertificateLearned`): its JSON, and the secret
    /// it commits to, or empty.
    pub fn keep_reported_room_cert(&mut self, room_cert: &str, invite_token: &str) -> Result<bool> {
        match RoomCertificate::from_json_verified(room_cert) {
            Some(cert) => self.set_room_cert(&cert, invite_token),
            None => Ok(false),
        }
    }

    /// The newest certificate stored for `room_id` on any node.
    pub fn room_cert_for(&self, room_id: &str) -> Option<RoomCertificate> {
        self.rooms
            .values()
            .filter(|e| e.room_id == room_id)
            .filter_map(|e| e.room_cert.clone())
            .reduce(|a, b| if b.supersedes(&a) { b } else { a })
    }

    /// Drop every local copy of a room and tombstone each host.
    ///
    /// Hide keeps the stored room so Show hidden can restore it. This removes
    /// the entry, so the room is gone from this device. The tombstone stops a
    /// later room list from writing it back. Joining again goes through
    /// [`upsert`] and clears that tombstone.
    ///
    /// `extra_supernode_ids` covers hosts the room was never stored under, so a
    /// list from a cluster sibling is tombstoned too. The built-in `default`
    /// room is refused.
    ///
    /// The removal is also recorded for our other devices, which drop the room
    /// unless they added it again after this.
    pub fn delete_local(&mut self, room_id: &str, extra_supernode_ids: &[String]) -> Result<()> {
        self.delete_local_at(room_id, extra_supernode_ids, now_secs())
    }

    fn delete_local_at(
        &mut self,
        room_id: &str,
        extra_supernode_ids: &[String],
        at: u64,
    ) -> Result<()> {
        if room_id.is_empty() || room_id == "default" {
            return Ok(());
        }
        let mut hosts: Vec<String> = self
            .rooms
            .values()
            .filter(|entry| entry.room_id == room_id)
            .map(|entry| entry.supernode_id.clone())
            .collect();
        hosts.extend(
            extra_supernode_ids
                .iter()
                .filter(|id| !id.is_empty())
                .cloned(),
        );
        hosts.sort();
        hosts.dedup();
        for host in &hosts {
            let key = Self::entry_key(host, room_id);
            self.rooms.remove(&key);
            self.deleted_ids.insert(key);
        }
        self.added_at.remove(room_id);
        self.removals.insert(
            room_id.to_owned(),
            RoomRemoval {
                room_id: room_id.to_owned(),
                hosts,
                at,
            },
        );
        info!(
            "RoomStore: deleted room {} on this device",
            &room_id[..room_id.len().min(12)]
        );
        self.save()
    }

    /// Remove a room by supernode + id, record as deleted, and persist.
    pub fn remove(&mut self, supernode_id: &str, room_id: &str) -> Result<()> {
        let key = Self::entry_key(supernode_id, room_id);
        self.rooms.remove(&key);
        self.deleted_ids.insert(key);
        info!(
            "RoomStore: removed room {} on supernode {}",
            &room_id[..room_id.len().min(12)],
            &supernode_id[..supernode_id.len().min(12)]
        );
        self.save()
    }

    /// Return `true` if this room was explicitly deleted by the user.
    pub fn is_deleted(&self, supernode_id: &str, room_id: &str) -> bool {
        self.deleted_ids
            .contains(&Self::entry_key(supernode_id, room_id))
    }

    /// Composite key for hiding a supernode room from the local sidebar only.
    pub fn sidebar_hide_key(supernode_id: &str, room_id: &str) -> String {
        Self::entry_key(supernode_id, room_id)
    }

    /// Hide a room from the local Rooms sidebar (does not delete on the supernode).
    pub fn hide_from_sidebar(&mut self, supernode_id: &str, room_id: &str) -> Result<()> {
        let key = Self::sidebar_hide_key(supernode_id, room_id);
        self.deleted_ids.insert(key);
        info!(
            "RoomStore: hid room {} on supernode {}",
            &room_id[..room_id.len().min(12)],
            &supernode_id[..supernode_id.len().min(12)]
        );
        self.save()
    }

    /// Return `true` when the user hid this room from the local sidebar.
    pub fn is_hidden_from_sidebar(&self, supernode_id: &str, room_id: &str) -> bool {
        self.deleted_ids
            .contains(&Self::sidebar_hide_key(supernode_id, room_id))
    }

    /// Un-hide a room, restoring it to the local Rooms list.
    ///
    /// The persisting counterpart to [`Self::hide_from_sidebar`], so a restart
    /// does not restore the tombstone and silently hide the room again.
    pub fn unhide_from_sidebar(&mut self, supernode_id: &str, room_id: &str) -> Result<()> {
        let key = Self::sidebar_hide_key(supernode_id, room_id);
        if !self.deleted_ids.remove(&key) {
            // Nothing was hidden under this key. Not an error: hide state is
            // written against every cluster member, so most keys in a sweep
            // legitimately miss.
            return Ok(());
        }
        info!(
            "RoomStore: un-hid room {} on supernode {}",
            &room_id[..room_id.len().min(12)],
            &supernode_id[..supernode_id.len().min(12)]
        );
        self.save()
    }

    // -- Queries ------------------------------------------------------------

    pub fn get(&self, supernode_id: &str, room_id: &str) -> Option<&RoomEntry> {
        self.rooms.get(&Self::entry_key(supernode_id, room_id))
    }

    pub fn list(&self) -> Vec<&RoomEntry> {
        let mut v: Vec<&RoomEntry> = self.rooms.values().collect();
        v.sort_by(|a, b| {
            a.supernode_id
                .cmp(&b.supernode_id)
                .then_with(|| a.room_name.cmp(&b.room_name))
        });
        v
    }

    /// Saved room definitions for one supernode (for replay on reconnect).
    pub fn list_for_supernode(&self, supernode_id: &str) -> Vec<&RoomEntry> {
        let mut v: Vec<&RoomEntry> = self
            .rooms
            .values()
            .filter(|e| e.supernode_id == supernode_id)
            .collect();
        v.sort_by(|a, b| a.room_name.cmp(&b.room_name));
        v
    }

    /// Like [`list_for_supernode`], but matches hex `peer_id` aliases via `peer_store`.
    pub fn list_for_supernode_resolved(
        &self,
        peer_store: &crate::peer_store::PeerStore,
        supernode_id: &str,
    ) -> Vec<RoomEntry> {
        let canon = peer_store
            .resolve_supernode_identity_pub(supernode_id)
            .unwrap_or_else(|| supernode_id.to_owned());
        let mut v: Vec<RoomEntry> = self
            .rooms
            .values()
            .filter(|e| {
                peer_store
                    .resolve_supernode_identity_pub(&e.supernode_id)
                    .unwrap_or_else(|| e.supernode_id.clone())
                    == canon
            })
            .cloned()
            .collect();
        v.sort_by(|a, b| a.room_name.cmp(&b.room_name));
        v
    }

    /// All saved rooms whose `supernode_id` matches any member of a cluster
    /// (pad-tolerant + peer-store aliases). Used to rematerialize client-owned
    /// definitions onto a live multi-home sibling after the invite host is down.
    pub fn list_for_cluster_members(
        &self,
        peer_store: &crate::peer_store::PeerStore,
        member_ids: &[String],
    ) -> Vec<RoomEntry> {
        let mut bare: HashSet<String> = HashSet::new();
        for m in member_ids {
            bare.insert(m.trim_end_matches('=').to_owned());
            if let Some(c) = peer_store.resolve_supernode_identity_pub(m) {
                bare.insert(c.trim_end_matches('=').to_owned());
            }
        }
        if bare.is_empty() {
            return Vec::new();
        }
        let mut seen_rooms: HashSet<String> = HashSet::new();
        let mut v: Vec<RoomEntry> = Vec::new();
        for e in self.rooms.values() {
            let resolved = peer_store
                .resolve_supernode_identity_pub(&e.supernode_id)
                .unwrap_or_else(|| e.supernode_id.clone());
            let hit = bare.contains(resolved.trim_end_matches('='))
                || bare.contains(e.supernode_id.trim_end_matches('='));
            if hit && seen_rooms.insert(e.room_id.clone()) {
                v.push(e.clone());
            }
        }
        v.sort_by(|a, b| a.room_name.cmp(&b.room_name));
        v
    }

    /// Rewrite room rows keyed by hex `peer_id` to canonical `identity_pub`.
    pub fn normalize_supernode_ids(
        &mut self,
        peer_store: &crate::peer_store::PeerStore,
    ) -> Result<bool> {
        let mut changed = false;
        let entries: Vec<RoomEntry> = self.rooms.values().cloned().collect();
        for entry in entries {
            let Some(canon) = peer_store.resolve_supernode_identity_pub(&entry.supernode_id) else {
                continue;
            };
            if canon == entry.supernode_id {
                continue;
            }
            let old_key = Self::entry_key(&entry.supernode_id, &entry.room_id);
            let new_key = Self::entry_key(&canon, &entry.room_id);
            let mut moved = entry;
            moved.supernode_id = canon;
            self.rooms.remove(&old_key);
            self.rooms.insert(new_key, moved);
            changed = true;
        }
        let old_deleted: Vec<String> = self.deleted_ids.iter().cloned().collect();
        for key in old_deleted {
            let Some((sn, rid)) = key.split_once(':') else {
                continue;
            };
            let Some(canon) = peer_store.resolve_supernode_identity_pub(sn) else {
                continue;
            };
            if canon == sn {
                continue;
            }
            self.deleted_ids.remove(&key);
            self.deleted_ids.insert(Self::entry_key(&canon, rid));
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(changed)
    }

    pub fn len(&self) -> usize {
        self.rooms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rooms.is_empty()
    }

    pub fn contains(&self, supernode_id: &str, room_id: &str) -> bool {
        self.rooms
            .contains_key(&Self::entry_key(supernode_id, room_id))
    }

    /// Rooms created by this peer on any supernode.
    pub fn owned_rooms(&self) -> Vec<&RoomEntry> {
        self.rooms.values().filter(|r| r.is_creator).collect()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use tempfile::tempdir;

    fn make_identity() -> Identity {
        Identity::generate()
    }

    #[test]
    fn roundtrip_empty() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let store = RoomStore::open(&id, Some(&path)).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn an_unreadable_room_store_is_not_replaced() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(ROOM_STORE_FILE);
        let damaged = b"not-a-room-store";
        std::fs::write(&path, damaged).unwrap();
        let id = make_identity();
        assert!(RoomStore::open(&id, Some(&path)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn add_and_reload() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);

        {
            let mut store = RoomStore::open(&id, Some(&path)).unwrap();
            store
                .add(
                    RoomEntry::new("room-123", "Test Room")
                        .with_type("public")
                        .with_supernode("sn-abc")
                        .with_creator("creator-abc", true),
                )
                .unwrap();
            assert_eq!(store.len(), 1);
        }

        let store2 = RoomStore::open(&id, Some(&path)).unwrap();
        let entry = store2.get("sn-abc", "room-123").unwrap();
        assert_eq!(entry.room_name, "Test Room");
        assert!(entry.is_creator);
    }

    #[test]
    fn list_for_cluster_members_finds_rooms_under_any_member() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(
                RoomEntry::new("r1", "Greens")
                    .with_type("private")
                    .with_supernode("node-A-pub")
                    .with_invite_token("tok"),
            )
            .unwrap();
        store
            .add(
                RoomEntry::new("r2", "Other")
                    .with_type("private")
                    .with_supernode("node-X-unrelated"),
            )
            .unwrap();
        let ps =
            crate::peer_store::PeerStore::open(&id, Some(&dir.path().join("peers.dat"))).unwrap();
        // Empty peer store — match by bare supernode_id only.
        let members = vec!["node-A-pub".into(), "node-B-pub".into()];
        let got = store.list_for_cluster_members(&ps, &members);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].room_id, "r1");
        assert_eq!(got[0].invite_token, "tok");
    }

    #[test]
    fn list_for_supernode_filters() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(
                RoomEntry::new("r1", "A")
                    .with_supernode("sn-a")
                    .with_creator("me", true),
            )
            .unwrap();
        store
            .add(
                RoomEntry::new("r2", "B")
                    .with_supernode("sn-b")
                    .with_creator("me", true),
            )
            .unwrap();
        assert_eq!(store.list_for_supernode("sn-a").len(), 1);
        assert_eq!(store.list_for_supernode("sn-a")[0].room_id, "r1");
    }

    #[test]
    fn upsert_preserves_display_name_when_join_passes_room_id() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        let room_id = "a1b2c3d4e5f67890";
        store
            .add(
                RoomEntry::new(room_id, "My Private Room")
                    .with_type("private")
                    .with_supernode("sn-a")
                    .with_creator("creator-x", true),
            )
            .unwrap();
        // join_room/subscribe_room_chat used to pass room_id as the display name.
        store
            .upsert(
                RoomEntry::new(room_id, room_id)
                    .with_type("private")
                    .with_supernode("sn-a"),
            )
            .unwrap();
        let e = store.get("sn-a", room_id).unwrap();
        assert_eq!(e.room_name, "My Private Room");
    }

    #[test]
    fn upsert_merges_fields() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(
                RoomEntry::new("r1", "Full Name")
                    .with_supernode("sn-a")
                    .with_creator("creator-x", true)
                    .with_invite_token("tok"),
            )
            .unwrap();
        store
            .upsert(
                RoomEntry::new("r1", "")
                    .with_supernode("sn-a")
                    .with_creator("", false),
            )
            .unwrap();
        let e = store.get("sn-a", "r1").unwrap();
        assert_eq!(e.room_name, "Full Name");
        assert_eq!(e.creator_id, "creator-x");
        assert_eq!(e.invite_token, "tok");
        assert!(e.is_creator);
    }

    #[test]
    fn upsert_does_not_downgrade_private_to_public() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        store
            .add(
                RoomEntry::new("priv", "Secret")
                    .with_type("private")
                    .with_supernode("sn-a")
                    .with_invite_token("tok-abc"),
            )
            .unwrap();

        // Simulates a remote room-list entry that omits type and defaults to public.
        store
            .upsert(
                RoomEntry::new("priv", "Secret")
                    .with_type("public")
                    .with_supernode("sn-a"),
            )
            .unwrap();

        let e = store.get("sn-a", "priv").unwrap();
        assert_eq!(
            e.room_type, "private",
            "stored private rooms must not be downgraded to public"
        );
        assert_eq!(e.invite_token, "tok-abc");
    }

    #[test]
    fn upsert_preserves_space_tree_fields() {
        // A sub-room whose parent linkage lives only in the local store must not
        // be wiped when the supernode room list re-syncs a parent-less entry.
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        let mut nested = RoomEntry::new("child", "Closet").with_supernode("sn-a");
        nested.space_id = "space-1".to_owned();
        nested.parent_id = "parent-room".to_owned();
        nested.invite_policy = "members".to_owned();
        store.add(nested).unwrap();

        // Simulates `sync_from_room_list`: a fresh entry from the remote
        // room list with no Space fields.
        store
            .upsert(RoomEntry::new("child", "Closet").with_supernode("sn-a"))
            .unwrap();

        let e = store.get("sn-a", "child").unwrap();
        assert_eq!(e.parent_id, "parent-room", "parent_id must survive re-sync");
        assert_eq!(e.space_id, "space-1");
        assert_eq!(e.invite_policy, "members");
    }

    #[test]
    fn a_room_list_saves_a_new_nodes_rooms_without_unhiding_or_downgrading() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(
                RoomEntry::new("vault", "Vault")
                    .with_type("private")
                    .with_supernode("sn-a")
                    .with_invite_token("tok"),
            )
            .unwrap();
        store
            .add(RoomEntry::new("old", "Old").with_supernode("sn-a"))
            .unwrap();
        store.hide_from_sidebar("sn-a", "old").unwrap();

        let list = serde_json::json!([
            { "room_id": "default", "name": "Lobby" },
            { "room_id": "vault" },
            { "room_id": "old", "name": "Old" },
            { "room_id": "" },
        ]);
        store.sync_from_room_list("sn-a", &list).unwrap();

        // A node seen for the first time shows its built-in room.
        let lobby = store.get("sn-a", "default").unwrap();
        assert_eq!(lobby.room_name, "Lobby");
        assert_eq!(lobby.room_type, "public");
        // A list without a type keeps a private room private, and its token.
        let vault = store.get("sn-a", "vault").unwrap();
        assert_eq!(vault.room_type, "private");
        assert_eq!(vault.invite_token, "tok");
        assert_eq!(vault.room_name, "Vault");
        assert!(store.is_hidden_from_sidebar("sn-a", "old"));
        assert_eq!(store.len(), 3);

        // It is saved, not only held in memory.
        let reopened = RoomStore::open(&id, Some(&path)).unwrap();
        assert!(reopened.get("sn-a", "default").is_some());
    }

    #[test]
    fn normalize_supernode_ids_rekeys_hex_peer_id_to_identity_pub() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let peer_path = dir.path().join(crate::peer_store::PEER_STORE_FILE);
        let room_path = dir.path().join(ROOM_STORE_FILE);

        let mut peer_store = crate::peer_store::PeerStore::open(&id, Some(&peer_path)).unwrap();
        peer_store.upsert(crate::peer_store::PeerRecord {
            peer_id: "hex_sn".to_owned(),
            identity_pub: "b64_sn".to_owned(),
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });
        peer_store.save().unwrap();

        let mut room_store = RoomStore::open(&id, Some(&room_path)).unwrap();
        room_store
            .add(
                RoomEntry::new("room-1", "yes")
                    .with_supernode("hex_sn")
                    .with_type("public"),
            )
            .unwrap();

        room_store.normalize_supernode_ids(&peer_store).unwrap();
        let rooms = room_store.list_for_supernode("b64_sn");
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].room_id, "room-1");
    }

    // ── Write amplification on room-list sync ───────────────────────────────

    /// Re-syncing an unchanged room list must not rewrite the store at all.
    ///
    /// Regression guard for a real symptom: on every reconnect the supernode's
    /// room list was replayed about eleven times, and each listed room did a
    /// full re-serialise + re-encrypt + whole-file write. Four rooms became
    /// ~44 rewrites of the entire store, for no state change.
    #[test]
    fn resyncing_an_unchanged_list_writes_nothing() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        let listing = || {
            vec![
                RoomEntry::new("r1", "Alpha").with_supernode("sn-a"),
                RoomEntry::new("r2", "Beta").with_supernode("sn-a"),
            ]
        };

        store.upsert_many_from_remote(listing()).unwrap();
        let after_first = std::fs::metadata(&path).unwrap().modified().unwrap();
        let bytes_first = std::fs::read(&path).unwrap();

        // Replay the identical list several times, as a reconnect does.
        for _ in 0..10 {
            store.upsert_many_from_remote(listing()).unwrap();
        }

        let after_replays = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            after_first, after_replays,
            "an unchanged room list must not touch the file"
        );
        assert_eq!(
            bytes_first,
            std::fs::read(&path).unwrap(),
            "store contents must be untouched"
        );
    }

    #[test]
    fn batch_sync_persists_real_changes_once() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        store
            .upsert_many_from_remote(vec![
                RoomEntry::new("r1", "Alpha").with_supernode("sn-a"),
                RoomEntry::new("r2", "Beta").with_supernode("sn-a"),
            ])
            .unwrap();

        // Reopening proves the batch actually hit disk — batching must not
        // trade write amplification for lost writes.
        let reopened = RoomStore::open(&id, Some(&path)).unwrap();
        let mut names: Vec<String> = reopened
            .list()
            .iter()
            .map(|e| e.room_name.clone())
            .collect();
        names.sort();
        assert_eq!(names, vec!["Alpha".to_string(), "Beta".to_string()]);
    }

    #[test]
    fn unhide_from_sidebar_persists_across_reopen() {
        let dir = tempdir().expect("temp dir");
        let identity = Identity::generate();
        let path = dir.path().join("my_rooms.dat");

        {
            let mut store = RoomStore::open(&identity, Some(&path)).expect("open");
            store.hide_from_sidebar("sn-a", "r1").expect("hide");
            assert!(store.is_hidden_from_sidebar("sn-a", "r1"));
            store.unhide_from_sidebar("sn-a", "r1").expect("unhide");
            assert!(!store.is_hidden_from_sidebar("sn-a", "r1"));
        }

        // The whole point: it must still be un-hidden after a restart.
        let store = RoomStore::open(&identity, Some(&path)).expect("reopen");
        assert!(!store.is_hidden_from_sidebar("sn-a", "r1"));
    }

    #[test]
    fn delete_local_drops_the_entry_and_blocks_a_list_sync() {
        let dir = tempdir().expect("temp dir");
        let identity = Identity::generate();
        let mut store =
            RoomStore::open(&identity, Some(&dir.path().join("my_rooms.dat"))).expect("open");
        store
            .add(RoomEntry::new("raid", "Raid").with_supernode("sn-a"))
            .expect("add");
        store
            .delete_local("raid", &["sn-b".to_owned()])
            .expect("delete");
        assert!(store.get("sn-a", "raid").is_none());
        assert!(store.is_hidden_from_sidebar("sn-a", "raid"));
        assert!(store.is_hidden_from_sidebar("sn-b", "raid"));
        store
            .upsert_from_remote(RoomEntry::new("raid", "Raid").with_supernode("sn-a"))
            .expect("sync");
        assert!(
            store.get("sn-a", "raid").is_none(),
            "a room list must not restore a room this device deleted"
        );
        store
            .delete_local("default", &["sn-a".to_owned()])
            .expect("default");
        assert!(
            !store.is_hidden_from_sidebar("sn-a", "default"),
            "the built-in room is not deleted"
        );
    }

    #[test]
    fn unhide_of_a_visible_room_is_a_no_op() {
        let dir = tempdir().expect("temp dir");
        let identity = Identity::generate();
        let mut store =
            RoomStore::open(&identity, Some(&dir.path().join("my_rooms.dat"))).expect("open");
        store
            .unhide_from_sidebar("sn-a", "never-hidden")
            .expect("no-op");
        assert!(!store.is_hidden_from_sidebar("sn-a", "never-hidden"));
    }

    #[test]
    fn batch_sync_respects_hide_tombstones() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        store
            .add(RoomEntry::new("r1", "Alpha").with_supernode("sn-a"))
            .unwrap();
        store.hide_from_sidebar("sn-a", "r1").unwrap();

        store
            .upsert_many_from_remote(vec![
                RoomEntry::new("r1", "Alpha").with_supernode("sn-a"),
                RoomEntry::new("r2", "Beta").with_supernode("sn-a"),
            ])
            .unwrap();

        assert!(
            store.is_hidden_from_sidebar("sn-a", "r1"),
            "batch sync must not resurrect a locally hidden room"
        );
        assert!(
            store.list().iter().any(|e| e.room_id == "r2"),
            "other rooms in the same batch must still be stored"
        );
    }

    #[test]
    fn changed_room_in_batch_triggers_a_write() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        store
            .upsert_many_from_remote(vec![RoomEntry::new("r1", "Alpha").with_supernode("sn-a")])
            .unwrap();
        let before = std::fs::read(&path).unwrap();

        // A genuinely new room must still persist.
        store
            .upsert_many_from_remote(vec![
                RoomEntry::new("r1", "Alpha").with_supernode("sn-a"),
                RoomEntry::new("r9", "Gamma").with_supernode("sn-a"),
            ])
            .unwrap();

        assert_ne!(before, std::fs::read(&path).unwrap());
        let reopened = RoomStore::open(&id, Some(&path)).unwrap();
        assert!(reopened.list().iter().any(|e| e.room_id == "r9"));
    }

    #[test]
    fn hide_from_sidebar_is_scoped_by_supernode() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store.hide_from_sidebar("sn-a", "room-1").unwrap();
        assert!(store.is_hidden_from_sidebar("sn-a", "room-1"));
        assert!(!store.is_hidden_from_sidebar("sn-b", "room-1"));

        let store2 = RoomStore::open(&id, Some(&path)).unwrap();
        assert!(store2.is_hidden_from_sidebar("sn-a", "room-1"));
    }

    #[test]
    fn upsert_from_remote_does_not_unhide() {
        // A passive room-list sync must not resurrect a room the user hid: the
        // regression where accepting an invite pulled a fresh list and un-hid
        // every previously hidden room.
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        store
            .add(RoomEntry::new("r1", "Test Room").with_supernode("sn-a"))
            .unwrap();
        store.hide_from_sidebar("sn-a", "r1").unwrap();
        assert!(store.is_hidden_from_sidebar("sn-a", "r1"));

        // Supernode re-lists the room (as `sync_from_room_list` does).
        store
            .upsert_from_remote(RoomEntry::new("r1", "r1").with_supernode("sn-a"))
            .unwrap();
        assert!(
            store.is_hidden_from_sidebar("sn-a", "r1"),
            "passive sync must not un-hide a room the user hid"
        );

        // An explicit re-add / join still un-hides intentionally.
        store
            .upsert(RoomEntry::new("r1", "r1").with_supernode("sn-a"))
            .unwrap();
        assert!(!store.is_hidden_from_sidebar("sn-a", "r1"));
    }

    #[test]
    fn set_space_linkage_stamps_and_nests_invited_room() {
        // The invite-accept path stamps the room's parent/space from the proof so
        // the sidebar nests it. Empty values must not clobber an existing stamp.
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();

        store
            .add(RoomEntry::new("child", "test").with_supernode("sn-a"))
            .unwrap();
        // No-op for an unknown room.
        store
            .set_space_linkage("sn-a", "missing", "default", "space-1")
            .unwrap();

        store
            .set_space_linkage("sn-a", "child", "default", "space-1")
            .unwrap();
        let e = store.get("sn-a", "child").unwrap();
        assert_eq!(e.parent_id, "default");
        assert_eq!(e.space_id, "space-1");

        // Empty args leave the existing linkage intact.
        store.set_space_linkage("sn-a", "child", "", "").unwrap();
        let e = store.get("sn-a", "child").unwrap();
        assert_eq!(e.parent_id, "default");
        assert_eq!(e.space_id, "space-1");

        // Survives a reload.
        let store2 = RoomStore::open(&id, Some(&path)).unwrap();
        assert_eq!(store2.get("sn-a", "child").unwrap().parent_id, "default");
    }

    #[test]
    fn remove_marks_deleted() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);

        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(RoomEntry::new("room-del", "Delete Me").with_supernode("sn-a"))
            .unwrap();
        store.remove("sn-a", "room-del").unwrap();
        assert!(!store.contains("sn-a", "room-del"));
        assert!(store.is_deleted("sn-a", "room-del"));
    }

    /// Wire-format field stability guard.
    ///
    /// If you rename a field in `RoomEntry`, add `#[serde(rename = "old_name")]`
    /// to keep the on-disk key stable, then update this list.
    /// If you intentionally change the wire name, bump `schema` in `StoreData`
    /// and add a migration in `load()`.
    #[test]
    fn room_entry_wire_fields_are_stable() {
        let entry = RoomEntry {
            room_id: "room-abc".into(),
            room_name: "Test Room".into(),
            room_type: "public".into(),
            supernode_id: "sn-xyz".into(),
            creator_id: "creator-abc".into(),
            invite_token: "tok123".into(),
            is_creator: true,
            space_id: "space-abc".into(),
            parent_id: "parent-abc".into(),
            invite_policy: "owner".into(),
            room_cert: None,
        };
        let json = serde_json::to_value(&entry).unwrap();
        let obj = json.as_object().unwrap();
        let required = [
            "room_id",
            "room_name",
            "room_type",
            "supernode_id",
            "creator_id",
            "invite_token",
            "is_creator",
            "space_id",
            "parent_id",
            "invite_policy",
        ];
        for key in required {
            assert!(
                obj.contains_key(key),
                "RoomEntry wire field missing or renamed: `{key}`"
            );
        }
    }

    #[test]
    fn spaces_round_trip_and_adopt_room() {
        use crate::crypto::ed25519_sign;
        use ed25519_dalek::SigningKey;

        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let key = SigningKey::generate(&mut crate::crypto::os_rng());
        let owner = crate::crypto::b64url_encode(key.verifying_key().as_bytes());

        let root = {
            let mut store = RoomStore::open(&id, Some(&path)).unwrap();
            // The room entry exists first (as created rooms are remembered),
            // then it is adopted into the Space and stamped.
            store
                .add(RoomEntry::new("room-1", "General").with_supernode("sn-a"))
                .unwrap();
            let root = store
                .adopt_room_into_space(
                    &owner,
                    "sn-a",
                    "room-1",
                    "General",
                    "public",
                    "",
                    100,
                    |b| ed25519_sign(&key.to_bytes(), b).unwrap(),
                )
                .unwrap();
            assert!(root.verify());
            assert_eq!(root.space_id, RoomStore::space_id_for(&owner, "sn-a"));
            // A top-level room (empty parent) is stamped with the Server node.
            let entry = store.get("sn-a", "room-1").expect("entry present");
            assert_eq!(entry.space_id, root.space_id);
            assert_eq!(entry.parent_id, root.space_id);
            root
        };

        // Reopen: the Space persisted and rebuilds to the same root/proofs.
        let store = RoomStore::open(&id, Some(&path)).unwrap();
        let space = store.get_space(&root.space_id).expect("space persisted");
        assert_eq!(space.root_hash(), root.root_hash);
        let proof = space.prove("room-1").expect("room node present");
        assert!(proof.verify_against(&root));
        // The stamp survived the round-trip.
        assert_eq!(store.get("sn-a", "room-1").unwrap().space_id, root.space_id);
    }

    #[test]
    fn adopt_nested_sub_room_parents_to_room() {
        use crate::crypto::ed25519_sign;
        use ed25519_dalek::SigningKey;

        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let key = SigningKey::generate(&mut crate::crypto::os_rng());
        let owner = crate::crypto::b64url_encode(key.verifying_key().as_bytes());
        let sign = |b: &[u8]| ed25519_sign(&key.to_bytes(), b).unwrap();

        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(RoomEntry::new("parent-room", "Lobby").with_supernode("sn-a"))
            .unwrap();
        store
            .add(RoomEntry::new("child-room", "Closet").with_supernode("sn-a"))
            .unwrap();

        // Parent room nests under the Server node.
        let r1 = store
            .adopt_room_into_space(
                &owner,
                "sn-a",
                "parent-room",
                "Lobby",
                "public",
                "",
                1,
                sign,
            )
            .unwrap();
        assert_eq!(
            store.get("sn-a", "parent-room").unwrap().parent_id,
            r1.space_id
        );

        // Child room nests under the parent room's node id, not the Server.
        let r2 = store
            .adopt_room_into_space(
                &owner,
                "sn-a",
                "child-room",
                "Closet",
                "private",
                "parent-room",
                2,
                sign,
            )
            .unwrap();
        let child = store.get("sn-a", "child-room").unwrap();
        assert_eq!(child.parent_id, "parent-room");
        assert_eq!(child.space_id, r2.space_id);

        // Both rooms are provable leaves of the same signed root.
        let space = store.get_space(&r2.space_id).unwrap();
        assert!(space.prove("parent-room").unwrap().verify_against(&r2));
        assert!(space.prove("child-room").unwrap().verify_against(&r2));
        // The child leaf records the parent linkage in the tree itself.
        let child_node = space
            .nodes
            .iter()
            .find(|n| n.node_id == "child-room")
            .unwrap();
        assert_eq!(child_node.parent_id, "parent-room");
    }

    #[test]
    fn store_data_carries_schema_version() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        store
            .add(RoomEntry::new("room-v", "Version Check").with_supernode("sn-a"))
            .unwrap();
        // Read the raw decrypted bytes and verify schema field is present
        let key = id.derive_store_key(ROOM_STORE_LABEL).unwrap();
        let envelope = std::fs::read(&path).unwrap();
        let plaintext = crate::crypto::decrypt_blob(&key, &envelope).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&plaintext).unwrap();
        assert_eq!(
            doc["schema"].as_u64(),
            Some(1),
            "StoreData must carry schema version 1"
        );
    }

    fn owners_cert(
        owner: &Identity,
        name: &str,
        room_type: &str,
        secret: &str,
        at: u64,
    ) -> RoomCertificate {
        RoomCertificate::new(&owner.public_id(), name, room_type, "owner", secret, at)
            .signed(|b| owner.sign(b))
    }

    /// A certificate lands on every copy of its room, with the secret it
    /// commits to, and its signed description wins over a stored one.
    #[test]
    fn set_room_cert_keeps_it_on_every_copy_with_its_secret() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let path = dir.path().join(ROOM_STORE_FILE);
        let mut store = RoomStore::open(&id, Some(&path)).unwrap();
        let owner = make_identity();
        let cert = owners_cert(&owner, "Den", "private", "sec", 1);
        for node in ["sn-a", "sn-b"] {
            store
                .upsert(
                    RoomEntry::new(cert.room_id.clone(), "Den")
                        .with_type("public")
                        .with_supernode(node),
                )
                .unwrap();
        }
        assert!(store.set_room_cert(&cert, "sec").unwrap());
        for node in ["sn-a", "sn-b"] {
            let e = store.get(node, &cert.room_id).unwrap();
            assert_eq!(e.room_cert.as_ref(), Some(&cert));
            assert_eq!(e.invite_token, "sec");
            assert_eq!(e.room_type, "private", "the signed type wins");
        }
        assert!(!store.set_room_cert(&cert, "sec").unwrap(), "unchanged");

        // A secret the certificate does not commit to is not stored, and a
        // forgery changes nothing.
        let mut forged = cert.clone();
        forged.room_type = "public".into();
        assert!(!store.set_room_cert(&forged, "").unwrap());
        let reopened = RoomStore::open(&id, Some(&path)).unwrap();
        assert_eq!(reopened.room_cert_for(&cert.room_id), Some(cert));
    }

    #[test]
    fn a_later_certificate_replaces_an_earlier_one() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = RoomStore::open(&id, Some(&dir.path().join(ROOM_STORE_FILE))).unwrap();
        let owner = make_identity();
        let first = owners_cert(&owner, "Den", "private", "a", 1);
        let second = owners_cert(&owner, "Den", "private", "b", 2);
        store
            .upsert(RoomEntry::new(first.room_id.clone(), "Den").with_supernode("sn-a"))
            .unwrap();
        store.set_room_cert(&second, "b").unwrap();
        assert!(
            !store.set_room_cert(&first, "a").unwrap(),
            "older one ignored"
        );
        let e = store.get("sn-a", &first.room_id).unwrap();
        assert_eq!(e.room_cert.as_ref(), Some(&second));
        assert_eq!(e.invite_token, "b");
    }

    /// A node's room list hands out certificates; members keep them.
    #[test]
    fn room_lists_hand_members_the_certificate() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = RoomStore::open(&id, Some(&dir.path().join(ROOM_STORE_FILE))).unwrap();
        let owner = make_identity();
        let cert = owners_cert(&owner, "Den", "private", "sec", 1);
        let mut forged = owners_cert(&owner, "Other", "private", "x", 1);
        forged.room_name = "Renamed".into();
        let list = serde_json::json!([
            {"room_id": cert.room_id, "name": "Den", "room_type": "private",
             "room_cert": cert.to_value()},
            {"room_id": forged.room_id, "name": "Other", "room_type": "private",
             "room_cert": forged.to_value()},
        ]);
        store.sync_from_room_list("sn-a", &list).unwrap();
        assert_eq!(
            store.get("sn-a", &cert.room_id).unwrap().room_cert.as_ref(),
            Some(&cert)
        );
        assert!(store
            .get("sn-a", &forged.room_id)
            .unwrap()
            .room_cert
            .is_none());
    }

    /// Only a rotated certificate, and only with the secret it commits to.
    #[test]
    fn held_secret_rotations_returns_the_new_secret_only() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = RoomStore::open(&id, Some(&dir.path().join(ROOM_STORE_FILE))).unwrap();
        let owner = make_identity();
        let first = owners_cert(&owner, "Den", "private", "old-secret", 1);
        let rotated = first
            .rotated("new-secret", 2, |b| owner.sign(b))
            .expect("rotation");
        store
            .upsert(
                RoomEntry::new(rotated.room_id.clone(), "Den")
                    .with_supernode("sn-a")
                    .with_invite_token("old-secret")
                    .with_room_cert(Some(rotated.clone())),
            )
            .unwrap();
        assert!(
            store.held_secret_rotations().is_empty(),
            "the secret the rotation replaced is not presented"
        );
        store
            .upsert(
                RoomEntry::new(rotated.room_id.clone(), "Den")
                    .with_supernode("sn-b")
                    .with_invite_token("new-secret")
                    .with_room_cert(Some(rotated.clone())),
            )
            .unwrap();
        let plain = owners_cert(&owner, "Other", "private", "sec", 1);
        store
            .upsert(
                RoomEntry::new(plain.room_id.clone(), "Other")
                    .with_supernode("sn-a")
                    .with_invite_token("sec")
                    .with_room_cert(Some(plain)),
            )
            .unwrap();
        let held = store.held_secret_rotations();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].0, rotated);
        assert_eq!(held[0].1, "new-secret");
    }
}
