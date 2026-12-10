//! Peer store — local, client-owned storage for trusted peers.
//!
//! Data is stored on disk as an AES-256-GCM envelope keyed by an HKDF
//! subkey of the user's Identity.
//!
//! ## Schema versioning
//!
//! The on-disk envelope contains JSON with a top-level `"version": 1` field.
//! Bump this to `2` (and add a migration in `load`) whenever a field is
//! renamed, removed, or changes type. New optional fields (with `#[serde(default)]`)
//! do NOT require a version bump.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::warn;

use crate::avatar_config::AvatarConfig;
use crate::crypto::{decrypt_blob, encrypt_blob};
use crate::error::{ClientError, Result};
use crate::identity::Identity;

pub const PEER_STORE_FILE: &str = "peers.dat";
pub const PEER_STORE_LABEL: &str = "doubleslash-store/peers/v1";

#[cfg(test)]
#[path = "peer_store/blocking_tests.rs"]
mod blocking_tests;

/// Longest name [`PeerStore::set_local_name`] keeps.
pub const LOCAL_NAME_MAX_CHARS: usize = 64;

/// Directional marks and overrides. They are format characters rather than
/// control ones, and in a list they can make one name read as another.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// A name this device gives something: control and bidi characters removed,
/// trimmed, and capped at [`LOCAL_NAME_MAX_CHARS`].
pub(crate) fn clean_local_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .collect::<String>()
        .trim()
        .chars()
        .take(LOCAL_NAME_MAX_CHARS)
        .collect();
    // Cutting at the cap can leave a trailing space.
    clean.trim_end().to_owned()
}

// ---------------------------------------------------------------------------
// PeerRecord
// ---------------------------------------------------------------------------

/// A single trusted-peer entry. Existing `peers.dat` files deserialise
/// without migration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PeerRecord {
    pub peer_id: String,
    pub identity_pub: String,
    #[serde(default)]
    pub relay_hints: Vec<String>,
    #[serde(default)]
    pub handle: String,
    /// What this device calls the peer, set here and never sent. Empty means
    /// use the name the peer itself gives: for a supernode, its operator
    /// title. Survives re-accepting the peer's invite.
    #[serde(default)]
    pub local_name: String,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub auto_connect: bool,
    #[serde(default)]
    pub is_supernode: bool,
    /// Set when the invite payload explicitly advertised `is_supernode`.
    #[serde(default)]
    pub supernode_from_invite: bool,
    #[serde(default)]
    pub transcript_hash: String,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub last_seen_at: f64,
    #[serde(default)]
    pub last_ice: Option<serde_json::Value>,
    #[serde(default)]
    pub quic_port: u16,
    #[serde(default)]
    pub peer_version: String,
    #[serde(default)]
    pub peer_build_hash: String,
    /// Content hash of the sources the peer was built from (computed at build time
    /// by hashing relevant files). Helps detect source modifications even if
    /// the git-based build_id is spoofed via environment variable.
    #[serde(default)]
    pub peer_source_hash: String,
    #[serde(default)]
    pub peer_protocol_hash: String,
    #[serde(default)]
    pub peer_attestation_sig: String,
    #[serde(default)]
    pub last_attestation_at: f64,
    #[serde(default = "default_attestation_status")]
    pub attestation_status: String,
    #[serde(default)]
    pub last_nonce_challenge: String,
    /// Avatar visual config received from this peer after handshake.
    /// `None` = peer connected but hasn't sent config yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_config: Option<AvatarConfig>,
}

fn default_attestation_status() -> String {
    "unknown".to_owned()
}

impl PeerRecord {
    /// Human-friendly label: handle if set, otherwise truncated peer_id.
    pub fn display_name(&self) -> String {
        if !self.handle.is_empty() {
            self.handle.clone()
        } else {
            format!("{}…", &self.peer_id[..self.peer_id.len().min(12)])
        }
    }
}

// ---------------------------------------------------------------------------
// PeerStore
// ---------------------------------------------------------------------------

pub struct PeerStore {
    file_path: PathBuf,
    key: [u8; 32],
    records: HashMap<String, PeerRecord>,
    // A denial is not a trust record. Unblocking a stranger grants no trust.
    blocked_identities: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockedIdentity {
    pub public_id: String,
    pub label: String,
}

/// A validated, already-blocked identity whose local history may be purged.
/// Owns the aliases so no peer-store lock is held during a SQLite operation.
pub struct BlockedHistoryTarget {
    public_id: String,
    aliases: Vec<String>,
}

impl BlockedHistoryTarget {
    pub fn public_id(&self) -> &str {
        &self.public_id
    }
    pub fn aliases(&self) -> &[String] {
        &self.aliases
    }
}

impl PeerStore {
    /// Open the peer store associated with `identity`.
    pub fn open(identity: &Identity, file_path: Option<&Path>) -> Result<Self> {
        let default_dir = Identity::default_key_dir();
        let path = file_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_dir.join(PEER_STORE_FILE));
        crate::store_migration::upgrade_file(identity, &path, PEER_STORE_LABEL);
        let key = identity.derive_store_key(PEER_STORE_LABEL)?;
        Self::open_with_key(&key, &path)
    }

    /// Open with the peers subkey, without granting identity signing authority.
    ///
    /// A file that cannot be read or decrypted is an error. The bytes on disk
    /// stay as they are, so a later save cannot replace them with an empty store.
    pub fn open_with_key(key: &[u8; 32], path: &Path) -> Result<Self> {
        let mut store = Self {
            file_path: path.to_owned(),
            key: *key,
            records: HashMap::new(),
            blocked_identities: HashMap::new(),
        };
        store.load()?;
        Ok(store)
    }

    /// Load records from disk.
    ///
    /// A missing file is an empty store. So is a path that cannot name a file
    /// because a parent is itself a file: nothing was stored there. A file
    /// that is present but cannot be read, decrypted, or parsed is left
    /// unchanged and returned as an error. One malformed peer record is
    /// skipped; the rest of a readable file loads.
    pub fn load(&mut self) -> Result<()> {
        let envelope = match std::fs::read(&self.file_path) {
            Ok(bytes) => bytes,
            // Linux and macOS report `file/peers.dat` as "not a directory"
            // when `file` is a file. That is an absent store, not a damaged one.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(self.unreadable(error)),
        };
        let plaintext =
            decrypt_blob(&self.key, &envelope).map_err(|error| self.unreadable(error))?;
        let doc: serde_json::Value =
            serde_json::from_slice(&plaintext).map_err(|error| self.unreadable(error))?;

        let mut blocked_identities: HashMap<String, String> = doc
            .get("blocked_identities")
            .and_then(|value| serde_json::from_value::<HashMap<String, String>>(value.clone()).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|(id, label)| {
                (
                    id.trim_end_matches('=').to_owned(),
                    clean_local_name(&label),
                )
            })
            .collect();
        if let Some(version) = doc["version"].as_u64() {
            if version != 1 {
                warn!(
                    "Peer store schema version {version} is newer than supported (1); \
                     some fields may be ignored"
                );
            }
        }
        let mut records = HashMap::new();
        if let Some(peers) = doc["peers"].as_array() {
            for entry in peers {
                match serde_json::from_value::<PeerRecord>(entry.clone()) {
                    Ok(mut rec) => {
                        rec.blocked |=
                            blocked_identities.contains_key(rec.identity_pub.trim_end_matches('='));
                        if rec.blocked {
                            blocked_identities
                                .entry(rec.identity_pub.trim_end_matches('=').to_owned())
                                .or_insert_with(|| clean_local_name(&rec.display_name()));
                        }
                        records.insert(rec.peer_id.clone(), rec);
                    }
                    Err(error) => warn!("Skipping malformed peer record: {error}"),
                }
            }
        }
        self.blocked_identities = blocked_identities;
        self.records = records;
        Ok(())
    }

    fn unreadable(&self, error: impl std::fmt::Display) -> ClientError {
        ClientError::Store(format!(
            "peer store {} is unreadable ({error}); it was left unchanged",
            self.file_path.display()
        ))
    }

    /// Persist records to disk as an encrypted envelope.
    ///
    /// The new envelope is flushed to a sibling file and then replaces
    /// `peers.dat`. A failure leaves the previous file in place.
    pub fn save(&self) -> Result<()> {
        crate::durable_file::replace_file(&self.file_path, &self.backup_snapshot()?)?;
        Ok(())
    }

    /// Snapshot the live records, including block and trust state.
    pub fn backup_snapshot(&self) -> Result<Vec<u8>> {
        let mut sorted_peers: Vec<&PeerRecord> = self.records.values().collect();
        sorted_peers.sort_by(|a, b| {
            a.created_at
                .partial_cmp(&b.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let payload = serde_json::json!({
            "version": 1,
            "updated_at": unix_now(),
            "peers": sorted_peers,
            "blocked_identities": self.blocked_identities,
        });
        let plaintext = serde_json::to_vec(&payload)?;
        encrypt_blob(&self.key, &plaintext)
    }

    // -- accessors ----------------------------------------------------------

    /// Accept a stored peer id or either public-id spelling. A block does not
    /// grant or revoke trust or room membership.
    pub fn is_blocked(&self, id: &str) -> bool {
        self.blocked_identities
            .contains_key(id.trim_end_matches('='))
            || self.records.get(id).is_some_and(|rec| {
                rec.blocked
                    || self
                        .blocked_identities
                        .contains_key(rec.identity_pub.trim_end_matches('='))
            })
    }

    pub fn blocked_people(&self) -> Vec<BlockedIdentity> {
        let mut entries = self.blocked_identities.clone();
        for rec in self.records.values().filter(|r| r.blocked) {
            entries
                .entry(rec.identity_pub.trim_end_matches('=').to_owned())
                .or_insert_with(|| clean_local_name(&rec.display_name()));
        }
        let mut people: Vec<_> = entries
            .into_iter()
            .map(|(public_id, label)| BlockedIdentity { public_id, label })
            .collect();
        people.sort_by(|a, b| {
            a.label
                .to_lowercase()
                .cmp(&b.label.to_lowercase())
                .then_with(|| a.public_id.cmp(&b.public_id))
        });
        people
    }

    pub fn blocked_history_target(
        &self,
        id: &str,
        own_public_id: &str,
    ) -> Result<BlockedHistoryTarget> {
        let record = self.find_identity(id);
        let public_id = record
            .map_or(id, |r| r.identity_pub.as_str())
            .trim_end_matches('=')
            .to_owned();
        let key = crate::crypto::b64url_decode(&public_id)?;
        if key.len() != 32 || public_id == own_public_id.trim_end_matches('=') {
            return Err(ClientError::Store(
                "cannot purge this identity's messages".into(),
            ));
        }
        if !self.is_blocked(&public_id) {
            return Err(ClientError::Store(
                "block this person before purging their messages".into(),
            ));
        }
        let mut aliases = vec![public_id.clone(), crate::crypto::derive_peer_id(&key)];
        if let Some(record) = record {
            let alias = record.peer_id.trim_end_matches('=');
            if !alias.is_empty() && !alias.starts_with("room:") {
                aliases.push(alias.to_owned());
            }
        }
        aliases.sort();
        aliases.dedup();
        Ok(BlockedHistoryTarget { public_id, aliases })
    }

    /// Persist a denial without creating a contact. Restore the in-memory
    /// state on a save failure so the UI never claims a block was saved.
    pub fn set_identity_blocked(&mut self, id: &str, label: &str, blocked: bool) -> Result<String> {
        let record = self.find_identity(id);
        let public_id = record
            .map_or(id, |r| r.identity_pub.as_str())
            .trim_end_matches('=')
            .to_owned();
        if record.is_none()
            && crate::crypto::b64url_decode(&public_id)
                .ok()
                .is_none_or(|key| key.len() != 32)
        {
            return Err(ClientError::Store(
                "a valid identity public ID is required".into(),
            ));
        }
        let display = record
            .map(|r| {
                if r.local_name.is_empty() {
                    r.display_name()
                } else {
                    r.local_name.clone()
                }
            })
            .unwrap_or_else(|| label.to_owned());
        let old_blocks = self.blocked_identities.clone();
        let old_records = self.records.clone();
        if blocked {
            self.blocked_identities
                .insert(public_id.clone(), clean_local_name(&display));
        } else {
            self.blocked_identities.remove(&public_id);
        }
        for rec in self
            .records
            .values_mut()
            .filter(|r| r.identity_pub.trim_end_matches('=') == public_id)
        {
            rec.blocked = blocked;
        }
        if let Err(error) = self.save() {
            self.blocked_identities = old_blocks;
            self.records = old_records;
            return Err(error);
        }
        Ok(public_id)
    }

    pub fn list_peers(&self) -> Vec<&PeerRecord> {
        let mut v: Vec<&PeerRecord> = self.records.values().collect();
        v.sort_by(|a, b| {
            a.created_at
                .partial_cmp(&b.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v
    }

    /// Trusted peers for the navigation rail — excludes supernodes.
    pub fn list_non_supernode_peers(&self) -> Vec<&PeerRecord> {
        let mut v: Vec<&PeerRecord> = self.records.values().filter(|r| !r.is_supernode).collect();
        v.sort_by(|a, b| {
            a.created_at
                .partial_cmp(&b.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v
    }

    pub fn get(&self, peer_id: &str) -> Option<&PeerRecord> {
        self.records.get(peer_id)
    }

    pub fn get_by_identity(&self, identity_pub: &str) -> Option<&PeerRecord> {
        self.records
            .values()
            .find(|r| r.identity_pub == identity_pub)
    }

    /// The record for a room member or other `public_id`, whichever spelling.
    ///
    /// Room rosters carry padded base64url ids while some stored identities are
    /// unpadded, so an exact [`Self::get_by_identity`] can miss a peer we do
    /// hold — and a miss here reads as "not trusted".
    pub fn find_identity(&self, id: &str) -> Option<&PeerRecord> {
        let bare = id.trim_end_matches('=');
        if bare.is_empty() {
            return None;
        }
        self.records.get(id).or_else(|| {
            self.records
                .values()
                .find(|r| r.identity_pub.trim_end_matches('=') == bare)
        })
    }

    pub fn get_mut(&mut self, peer_id: &str) -> Option<&mut PeerRecord> {
        self.records.get_mut(peer_id)
    }

    pub fn upsert(&mut self, mut record: PeerRecord) {
        self.keep_local_name(&mut record);
        record.blocked |= self.is_blocked(&record.identity_pub);
        if record.blocked {
            self.blocked_identities
                .entry(record.identity_pub.trim_end_matches('=').to_owned())
                .or_insert_with(|| clean_local_name(&record.display_name()));
        }
        self.records.insert(record.peer_id.clone(), record);
    }

    /// A replacement record built from the wire knows nothing of the name
    /// this device chose. Carry it over from the record it replaces.
    fn keep_local_name(&self, record: &mut PeerRecord) {
        if !record.local_name.is_empty() || record.identity_pub.is_empty() {
            return;
        }
        if let Some(name) = self
            .records
            .values()
            .find(|r| r.identity_pub == record.identity_pub && !r.local_name.is_empty())
            .map(|r| r.local_name.clone())
        {
            record.local_name = name;
        }
    }

    /// Name a peer on this device only, by hex `peer_id` or `identity_pub`.
    ///
    /// Control and bidi-override characters are dropped, and the name is
    /// trimmed and capped at [`LOCAL_NAME_MAX_CHARS`]. An empty name goes back
    /// to the peer's own. Returns false when no record matches. The caller
    /// saves.
    pub fn set_local_name(&mut self, id: &str, name: &str) -> bool {
        let clean = clean_local_name(name);
        let bare = id.trim_end_matches('=');
        let Some(record) = self.records.values_mut().find(|r| {
            r.peer_id == id || (!bare.is_empty() && r.identity_pub.trim_end_matches('=') == bare)
        }) else {
            return false;
        };
        record.local_name = clean;
        true
    }

    /// Insert or replace a peer accepted via invite without clobbering an
    /// unrelated record that happens to share the same `peer_id` HashMap key.
    pub fn upsert_from_invite(&mut self, mut record: PeerRecord) {
        self.keep_local_name(&mut record);
        record.blocked |= self.is_blocked(&record.identity_pub);
        if record.blocked {
            self.blocked_identities
                .entry(record.identity_pub.trim_end_matches('=').to_owned())
                .or_insert_with(|| clean_local_name(&record.display_name()));
        }
        let stale_keys: Vec<String> = self
            .records
            .iter()
            .filter(|(_, r)| r.identity_pub == record.identity_pub)
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale_keys {
            self.records.remove(&k);
        }
        if let Some(existing) = self.records.get(&record.peer_id) {
            if existing.identity_pub != record.identity_pub {
                record.peer_id = record.identity_pub.clone();
            }
        }
        self.records.insert(record.peer_id.clone(), record);
    }

    /// Append a signaling URL for a peer we already store. Returns false when
    /// the peer is unknown or the hint is already there.
    pub fn add_relay_hint(&mut self, identity_pub: &str, hint: &str) -> bool {
        let hint = hint.trim();
        if hint.is_empty() {
            return false;
        }
        let bare = identity_pub.trim_end_matches('=');
        if bare.is_empty() {
            return false;
        }
        let Some(record) = self.records.values_mut().find(|record| {
            record.identity_pub == identity_pub || record.identity_pub.trim_end_matches('=') == bare
        }) else {
            return false;
        };
        if record.relay_hints.iter().any(|existing| existing == hint) {
            return false;
        }
        record.relay_hints.push(hint.to_owned());
        true
    }

    pub fn remove(&mut self, peer_id: &str) -> Option<PeerRecord> {
        self.records.remove(peer_id)
    }

    /// Remove by hex `peer_id` or base64url `identity_pub`.
    pub fn remove_by_any_id(&mut self, id: &str) -> Option<PeerRecord> {
        if let Some(rec) = self.records.remove(id) {
            return Some(rec);
        }
        let key = self
            .records
            .iter()
            .find(|(_, r)| r.identity_pub == id)
            .map(|(k, _)| k.clone());
        key.and_then(|k| self.records.remove(&k))
    }

    pub fn contains(&self, peer_id: &str) -> bool {
        self.records.contains_key(peer_id)
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn auto_connect_peers(&self) -> Vec<&PeerRecord> {
        self.records
            .values()
            .filter(|r| r.auto_connect && !r.blocked && !r.revoked)
            .collect()
    }

    /// Returns trusted supernode records eligible for WS auto-reconnect.
    pub fn supernodes(&self) -> Vec<&PeerRecord> {
        self.records
            .values()
            .filter(|r| !r.blocked && r.is_supernode)
            .collect()
    }

    /// The supernode this device joined first, by invite where there is one:
    /// the node the built-in room's history from before it was keyed per node
    /// is filed under.
    pub fn first_joined_supernode_id(&self) -> Option<String> {
        self.supernodes()
            .into_iter()
            .filter(|r| !r.identity_pub.is_empty())
            .min_by(|a, b| {
                b.supernode_from_invite
                    .cmp(&a.supernode_from_invite)
                    .then(a.created_at.total_cmp(&b.created_at))
                    .then_with(|| a.identity_pub.cmp(&b.identity_pub))
            })
            .map(|r| r.identity_pub.clone())
    }

    /// True when `id` matches a trusted supernode (`peer_id` or `identity_pub`).
    pub fn is_supernode_id(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        self.records
            .values()
            .any(|r| !r.blocked && r.is_supernode && (r.identity_pub == id || r.peer_id == id))
    }

    /// True when `id` is a trusted supernode the user explicitly joined via an
    /// invite (as opposed to one only learned from a cluster roster). Used to
    /// pin a cluster's single display identity to the member the user actually
    /// connected through, which is also guaranteed to be a known supernode.
    pub fn is_invite_supernode_id(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        self.records.values().any(|r| {
            !r.blocked
                && r.is_supernode
                && r.supernode_from_invite
                && (r.identity_pub == id || r.peer_id == id)
        })
    }

    /// Resolve a supernode sidebar / signaling id to the canonical
    /// `identity_pub` (base64url Ed25519 key). Returns `None` for ordinary peers.
    pub fn resolve_supernode_identity_pub(&self, id: &str) -> Option<String> {
        if id.is_empty() {
            return None;
        }
        for record in self.records.values() {
            if record.blocked || !record.is_supernode {
                continue;
            }
            if record.identity_pub == id || record.peer_id == id {
                return Some(record.identity_pub.clone());
            }
        }
        None
    }

    /// Re-promote trusted peers referenced by saved room definitions. Used on
    /// startup when a supernode was demoted from the Rooms sidebar but room
    /// history still points at its `identity_pub`.
    pub fn restore_supernodes_referenced_by_ids(&mut self, supernode_ids: &[String]) -> bool {
        let mut changed = false;
        for id in supernode_ids {
            if id.is_empty() {
                continue;
            }
            if self.is_supernode_id(id) {
                continue;
            }
            let keys: Vec<String> = self
                .records
                .iter()
                .filter(|(_, r)| r.identity_pub == *id || r.peer_id == *id)
                .map(|(k, _)| k.clone())
                .collect();
            for key in keys {
                let Some(record) = self.records.get_mut(&key) else {
                    continue;
                };
                if record.blocked || record.revoked {
                    continue;
                }
                if !record.is_supernode {
                    warn!(
                        "Restored demoted supernode {} from room-store reference",
                        &record.identity_pub[..record.identity_pub.len().min(12)]
                    );
                    record.is_supernode = true;
                    record.supernode_from_invite = true;
                    changed = true;
                }
            }
        }
        changed
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_identity() -> Identity {
        Identity::generate()
    }

    #[test]
    fn empty_store_loads_cleanly() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn upsert_save_load_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(PEER_STORE_FILE);
        let id = make_identity();

        let mut store = PeerStore::open(&id, Some(&path)).unwrap();
        let rec = PeerRecord {
            peer_id: "abc123".to_owned(),
            identity_pub: "pubkey_b64".to_owned(),
            handle: "Alice".to_owned(),
            auto_connect: true,
            created_at: 1000.0,
            ..Default::default()
        };
        store.upsert(rec);
        store.save().unwrap();

        // Reload from disk
        let store2 = PeerStore::open(&id, Some(&path)).unwrap();
        let loaded = store2.get("abc123").unwrap();
        assert_eq!(loaded.handle, "Alice");
        assert!(loaded.auto_connect);
    }

    #[test]
    fn resolve_supernode_identity_pub_accepts_peer_id_or_identity_pub() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(PeerRecord {
            peer_id: "hex_peer".to_owned(),
            identity_pub: "b64_identity".to_owned(),
            relay_hints: vec!["ws://relay:34935/ws".to_owned()],
            is_supernode: true,
            ..Default::default()
        });

        assert_eq!(
            store.resolve_supernode_identity_pub("hex_peer"),
            Some("b64_identity".to_owned())
        );
        assert_eq!(
            store.resolve_supernode_identity_pub("b64_identity"),
            Some("b64_identity".to_owned())
        );
        assert!(store.resolve_supernode_identity_pub("unknown").is_none());
    }

    #[test]
    fn first_joined_supernode_prefers_the_oldest_invite_node() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        assert!(store.first_joined_supernode_id().is_none());
        let node = |peer: &str, identity: &str, at: f64, from_invite: bool| PeerRecord {
            peer_id: peer.to_owned(),
            identity_pub: identity.to_owned(),
            is_supernode: true,
            supernode_from_invite: from_invite,
            created_at: at,
            ..Default::default()
        };
        store.upsert(node("p-new", "new-node", 300.0, true));
        store.upsert(node("p-old", "old-node", 100.0, true));
        // Older, but not joined by invite.
        store.upsert(node("p-restored", "restored", 50.0, false));
        store.upsert(PeerRecord {
            peer_id: "p-friend".to_owned(),
            identity_pub: "friend".to_owned(),
            created_at: 1.0,
            ..Default::default()
        });
        assert_eq!(
            store.first_joined_supernode_id().as_deref(),
            Some("old-node")
        );
    }

    #[test]
    fn ordinary_peer_with_ws_relay_hint_is_not_listed_as_supernode() {
        // Classification is explicit on the record — no load-time heuristic.
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(PeerRecord {
            peer_id: "peer_hex".to_owned(),
            identity_pub: "peer_b64".to_owned(),
            relay_hints: vec!["ws://relay.example.com:34935/ws".to_owned()],
            handle: "Alice".to_owned(),
            quic_port: 34934,
            is_supernode: false,
            ..Default::default()
        });
        store.save().unwrap();

        let store2 = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        assert!(store2.supernodes().is_empty());
        assert!(!store2.is_supernode_id("peer_b64"));
        assert_eq!(store2.list_non_supernode_peers().len(), 1);
    }

    #[test]
    fn invite_flagged_supernode_persists_across_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(PEER_STORE_FILE);
        let id = make_identity();

        let mut store = PeerStore::open(&id, Some(&path)).unwrap();
        store.upsert(PeerRecord {
            peer_id: "sn_hex".to_owned(),
            identity_pub: "sn_b64".to_owned(),
            relay_hints: vec!["ws://relay.example.com:34935/ws".to_owned()],
            handle: "My Home Server".to_owned(),
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });
        store.save().unwrap();

        let store2 = PeerStore::open(&id, Some(&path)).unwrap();
        assert_eq!(store2.supernodes().len(), 1);
        assert!(store2.is_supernode_id("sn_b64"));
        assert!(store2.get("sn_hex").unwrap().supernode_from_invite);
    }

    #[test]
    fn two_supernodes_sharing_ws_hint_both_persist() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(PEER_STORE_FILE);
        let id = make_identity();
        let shared_hint = "ws://relay.example.com:34935/ws".to_owned();

        let mut store = PeerStore::open(&id, Some(&path)).unwrap();
        store.upsert(PeerRecord {
            peer_id: "sn_a_hex".to_owned(),
            identity_pub: "sn_a_b64".to_owned(),
            relay_hints: vec![shared_hint.clone()],
            handle: "My Home Server".to_owned(),
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });
        store.upsert(PeerRecord {
            peer_id: "sn_b_hex".to_owned(),
            identity_pub: "sn_b_b64".to_owned(),
            relay_hints: vec![shared_hint],
            handle: "Backup Node".to_owned(),
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });
        store.save().unwrap();

        let store2 = PeerStore::open(&id, Some(&path)).unwrap();
        assert_eq!(store2.supernodes().len(), 2);
        assert!(store2.is_supernode_id("sn_a_b64"));
        assert!(store2.is_supernode_id("sn_b_b64"));
    }

    #[test]
    fn add_relay_hint_appends_a_hostname_once() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert_from_invite(PeerRecord {
            peer_id: "sn".into(),
            identity_pub: "sn_pub".into(),
            relay_hints: vec!["ws://198.51.100.7:34935".into()],
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });
        assert!(store.add_relay_hint("sn_pub", "ws://relay.example.com:34935"));
        assert!(!store.add_relay_hint("sn_pub", "ws://relay.example.com:34935"));
        assert!(!store.add_relay_hint("missing", "ws://other.example:34935"));
        assert_eq!(
            store.get("sn").unwrap().relay_hints,
            vec![
                "ws://198.51.100.7:34935".to_owned(),
                "ws://relay.example.com:34935".to_owned(),
            ]
        );
    }

    #[test]
    fn upsert_from_invite_does_not_clobber_unrelated_peer_id_key() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(PeerRecord {
            peer_id: "shared_hex".to_owned(),
            identity_pub: "sn_a_b64".to_owned(),
            handle: "Node A".to_owned(),
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });

        store.upsert_from_invite(PeerRecord {
            peer_id: "shared_hex".to_owned(),
            identity_pub: "sn_b_b64".to_owned(),
            handle: "Node B".to_owned(),
            relay_hints: vec!["ws://relay:34935/ws".to_owned()],
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });

        assert_eq!(store.supernodes().len(), 2);
        assert!(store.is_supernode_id("sn_a_b64"));
        assert!(store.is_supernode_id("sn_b_b64"));
    }

    #[test]
    fn restore_supernodes_referenced_by_ids_promotes_demoted_row() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(PeerRecord {
            peer_id: "sn_a_hex".to_owned(),
            identity_pub: "sn_a_b64".to_owned(),
            relay_hints: vec!["ws://relay:34935/ws".to_owned()],
            handle: "Alice Node".to_owned(),
            is_supernode: false,
            ..Default::default()
        });

        assert!(store.restore_supernodes_referenced_by_ids(&["sn_a_b64".to_owned()]));
        assert!(store.is_supernode_id("sn_a_b64"));
    }

    #[test]
    fn remove_by_any_id_accepts_peer_id_or_identity_pub() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(PeerRecord {
            peer_id: "hex_peer".to_owned(),
            identity_pub: "b64_identity".to_owned(),
            is_supernode: true,
            supernode_from_invite: true,
            ..Default::default()
        });

        assert!(store.remove_by_any_id("b64_identity").is_some());
        assert!(store.is_empty());
    }

    #[test]
    fn list_non_supernode_peers_excludes_supernodes() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(PeerRecord {
            peer_id: "peer_hex".to_owned(),
            identity_pub: "peer_b64".to_owned(),
            handle: "Alice".to_owned(),
            ..Default::default()
        });
        store.upsert(PeerRecord {
            peer_id: "sn_hex".to_owned(),
            identity_pub: "sn_b64".to_owned(),
            relay_hints: vec!["ws://relay:34935/ws".to_owned()],
            is_supernode: true,
            ..Default::default()
        });

        let peers = store.list_non_supernode_peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].identity_pub, "peer_b64");
    }

    /// Manual diagnostic for a live profile (uses OS keyring unlock).
    /// Run: `cargo test -p doubleslash-client --features manual-diagnostics dump_live_profile -- --nocapture`
    /// Optional: `DOUBLESLASH_HOME=C:\Users\YOU\.doubleslash` to target a specific profile.
    #[cfg(feature = "manual-diagnostics")]
    #[test]
    fn dump_live_profile() {
        use std::path::PathBuf;
        let key_dir = crate::identity::Identity::default_key_dir();
        eprintln!("DOUBLESLASH_HOME={}", key_dir.display());
        let (identity, _) =
            crate::identity::Identity::load_with_keyring_or_passphrase(b"", &key_dir)
                .expect("unlock identity");
        eprintln!("my_public_id={}", identity.public_id());
        let peer_path = key_dir.join(PEER_STORE_FILE);
        let store = PeerStore::open(&identity, Some(&peer_path)).expect("open peers");
        eprintln!("total_records={}", store.len());
        for p in store.list_peers() {
            eprintln!(
                "peer_id={} identity_pub={} handle={} is_supernode={} supernode_from_invite={} relay_hints={:?}",
                p.peer_id, p.identity_pub, p.handle, p.is_supernode, p.supernode_from_invite, p.relay_hints
            );
        }
        eprintln!("--- supernodes ---");
        for sn in store.supernodes() {
            eprintln!(
                "  {} handle={} hints={:?}",
                sn.identity_pub, sn.handle, sn.relay_hints
            );
        }
        let room_path = key_dir.join(crate::room_store::ROOM_STORE_FILE);
        if room_path.exists() {
            let rs =
                crate::room_store::RoomStore::open(&identity, Some(&room_path)).expect("rooms");
            eprintln!("--- rooms ---");
            for r in rs.list() {
                eprintln!(
                    "  supernode_id={} room_id={} name={}",
                    r.supernode_id, r.room_id, r.room_name
                );
            }
        }
    }

    #[test]
    fn wrong_key_leaves_the_store_unchanged() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(PEER_STORE_FILE);
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&path)).unwrap();
        store.upsert(PeerRecord {
            peer_id: "x".to_owned(),
            identity_pub: "y".to_owned(),
            ..Default::default()
        });
        store.save().unwrap();
        let before = std::fs::read(&path).unwrap();

        let id2 = Identity::generate();
        let Err(error) = PeerStore::open(&id2, Some(&path)) else {
            panic!("a store that cannot be decrypted must surface");
        };
        assert!(
            error.to_string().contains("unreadable"),
            "a store that cannot be decrypted must surface: {error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn an_unreadable_peer_store_is_not_replaced() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(PEER_STORE_FILE);
        let damaged = b"not-a-peer-store";
        std::fs::write(&path, damaged).unwrap();
        let id = make_identity();
        let Err(error) = PeerStore::open(&id, Some(&path)) else {
            panic!("garbage bytes must surface as unreadable");
        };
        assert!(error.to_string().contains("unreadable"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), damaged);

        let key = id.derive_store_key(PEER_STORE_LABEL).unwrap();
        let envelope = crate::crypto::encrypt_blob(&key, b"not-json").unwrap();
        std::fs::write(&path, &envelope).unwrap();
        let Err(error) = PeerStore::open(&id, Some(&path)) else {
            panic!("a store that is not JSON must surface as unreadable");
        };
        assert!(error.to_string().contains("unreadable"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), envelope);
    }

    /// Wire-format field stability guard.
    ///
    /// If you rename a field in `PeerRecord`, add `#[serde(rename = "old_name")]`
    /// to keep the on-disk key stable, then update this list.
    /// If you intentionally change the wire name, bump `"version"` in `save()`
    /// and add a migration in `load()`.
    #[test]
    fn peer_record_wire_fields_are_stable() {
        let rec = PeerRecord {
            peer_id: "pid".into(),
            identity_pub: "pub_b64".into(),
            relay_hints: vec!["ws://relay:34935/ws".into()],
            handle: "Alice".into(),
            local_name: "Al".into(),
            blocked: true,
            revoked: false,
            auto_connect: true,
            is_supernode: false,
            supernode_from_invite: false,
            transcript_hash: "abc".into(),
            created_at: 1.0,
            last_seen_at: 2.0,
            last_ice: Some(serde_json::json!({"candidate": "test"})),
            quic_port: 34934,
            peer_version: "1.0".into(),
            peer_build_hash: "bld".into(),
            peer_source_hash: "src".into(),
            peer_protocol_hash: "prot".into(),
            peer_attestation_sig: "sig".into(),
            last_attestation_at: 3.0,
            attestation_status: "verified".into(),
            last_nonce_challenge: "nonce".into(),
            avatar_config: None,
        };
        let json = serde_json::to_value(&rec).unwrap();
        let obj = json.as_object().unwrap();
        // These are the canonical on-disk field names. Changing any of these
        // without a serde rename breaks backward-read of existing stores.
        let required = [
            "peer_id",
            "identity_pub",
            "relay_hints",
            "handle",
            "local_name",
            "blocked",
            "revoked",
            "auto_connect",
            "is_supernode",
            "supernode_from_invite",
            "transcript_hash",
            "created_at",
            "last_seen_at",
            "last_ice",
            "quic_port",
            "peer_version",
            "peer_build_hash",
            "peer_source_hash",
            "peer_protocol_hash",
            "peer_attestation_sig",
            "last_attestation_at",
            "attestation_status",
            "last_nonce_challenge",
        ];
        for key in required {
            assert!(
                obj.contains_key(key),
                "PeerRecord wire field missing or renamed: `{key}`"
            );
        }
        // avatar_config uses skip_serializing_if = "Option::is_none"; absent when None
        assert!(
            !obj.contains_key("avatar_config"),
            "avatar_config should be absent when None"
        );
    }

    fn supernode(peer_id: &str, identity_pub: &str) -> PeerRecord {
        PeerRecord {
            peer_id: peer_id.into(),
            identity_pub: identity_pub.into(),
            is_supernode: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_local_name_is_cleaned_and_can_be_cleared() {
        let dir = tempdir().unwrap();
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&dir.path().join(PEER_STORE_FILE))).unwrap();
        store.upsert(supernode("hex", "b64="));

        // Found by either id, padded or not; bidi overrides and controls go.
        assert!(store.set_local_name("b64", "  Home\u{202e}lab\n  "));
        assert_eq!(store.get("hex").unwrap().local_name, "Homelab");
        let long = "x".repeat(LOCAL_NAME_MAX_CHARS + 10);
        assert!(store.set_local_name("hex", &long));
        assert_eq!(
            store.get("hex").unwrap().local_name.chars().count(),
            LOCAL_NAME_MAX_CHARS
        );
        assert!(store.set_local_name("hex", "   "));
        assert_eq!(store.get("hex").unwrap().local_name, "");
        assert!(!store.set_local_name("nobody", "x"));
    }

    #[test]
    fn a_local_name_survives_reaccepting_the_invite_and_a_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(PEER_STORE_FILE);
        let id = make_identity();
        let mut store = PeerStore::open(&id, Some(&path)).unwrap();
        store.upsert(supernode("hex", "b64="));
        store.set_local_name("hex", "Homelab");
        // A fresh record from the invite carries no local name.
        store.upsert_from_invite(supernode("hex", "b64="));
        assert_eq!(store.get("hex").unwrap().local_name, "Homelab");
        store.upsert(supernode("hex", "b64="));
        assert_eq!(store.get("hex").unwrap().local_name, "Homelab");
        store.save().unwrap();

        let reloaded = PeerStore::open(&id, Some(&path)).unwrap();
        assert_eq!(reloaded.get("hex").unwrap().local_name, "Homelab");
    }
}
