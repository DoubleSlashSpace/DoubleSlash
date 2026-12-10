// DoubleSlash supernode — access.rs
// Access control: trait + built-in implementations (open, TOS, ad, code).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::warn;

use crate::config::AccessMode;

/// Persisted set of peers that have passed the access gate.
///
/// Grants used to live in a bare in-memory `HashSet`, so every supernode
/// restart silently revoked everyone who had accepted the gate and a room
/// guest had to accept again before their relay traffic (notably
/// `room.audio.sfu`) was admitted. Writes go through to disk immediately —
/// a grant is a durable statement about a person, not session state.
pub struct GrantStore {
    granted: parking_lot::RwLock<HashSet<String>>,
    /// `None` in tests and for controllers built without a data directory,
    /// which keeps the store in-memory exactly as before.
    path: Option<PathBuf>,
    /// When set, only grants stamped with this policy are loaded. A code
    /// change uses a new policy, so peers who passed the previous code are
    /// not granted again. Open, TOS, and ad gates leave this unset: their
    /// file name is the gate.
    policy: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GrantsFile {
    version: u32,
    updated_at: f64,
    /// Code-gate policy that issued `granted`. Empty for the other gates.
    /// The code itself is never written here.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    policy: String,
    granted: Vec<String>,
}

/// Policy id for a code gate. The hash is what grants and cluster messages
/// carry; the code stays in the node configuration.
pub fn code_grant_policy(code: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("code:{}", hex::encode(Sha256::digest(code.as_bytes())))
}

impl GrantStore {
    /// In-memory only; nothing is written or read.
    pub fn ephemeral() -> Self {
        Self {
            granted: parking_lot::RwLock::new(HashSet::new()),
            path: None,
            policy: None,
        }
    }

    /// Backed by `path`, loading any previously persisted grants.
    pub fn new(path: &Path) -> Self {
        Self::with_policy(path, None)
    }

    /// Like [`Self::new`], but grants are honored only when the file was
    /// written under `policy`. A missing or different policy loads nothing
    /// and the file is rewritten empty under `policy`.
    pub fn with_policy(path: &Path, policy: Option<String>) -> Self {
        let store = Self {
            granted: parking_lot::RwLock::new(HashSet::new()),
            path: Some(path.to_path_buf()),
            policy,
        };
        store.load();
        store
    }

    fn load(&self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if !path.exists() {
            return;
        }
        // A missing or corrupt file must not take the node down; it degrades to
        // "nobody is granted yet", which is the same state a fresh node is in.
        let Ok(data) = std::fs::read_to_string(path) else {
            warn!(
                "[access] could not read {}; starting with no grants",
                path.display()
            );
            return;
        };
        let Ok(file) = serde_json::from_str::<GrantsFile>(&data) else {
            warn!(
                "[access] could not parse {}; starting with no grants",
                path.display()
            );
            return;
        };
        if let Some(expected) = &self.policy {
            if file.policy != *expected {
                // A grant with no policy, or one issued under another code,
                // is not evidence this code was accepted. Leave the previous
                // peers out and replace the file so a later start cannot
                // treat that list as current.
                warn!(
                    "[access] {} was not issued under the current code policy; previous grants were not loaded",
                    path.display()
                );
                self.write_locked(&HashSet::new());
                return;
            }
        }
        let mut granted = self.granted.write();
        for peer in file.granted {
            granted.insert(peer);
        }
    }

    /// Persist `granted` before its write guard is dropped.
    ///
    /// A deploy restarts the node and the peers come back together. Saving
    /// after the lock is released lets one of those overlapping writes put
    /// an older snapshot back on disk and drop a grant the file already held.
    fn write_locked(&self, granted: &HashSet<String>) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let file = GrantsFile {
            version: 1,
            updated_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            policy: self.policy.clone().unwrap_or_default(),
            granted: granted.iter().cloned().collect(),
        };
        match serde_json::to_vec_pretty(&file) {
            Ok(bytes) => {
                if let Err(error) = crate::persist::replace_file(path, &bytes) {
                    // Losing the write means this grant reverts on restart,
                    // which is the old behaviour — worth a warning, not a
                    // failed grant. The previous file is still in place.
                    warn!(
                        "[access] could not persist grants to {}: {error}",
                        path.display()
                    );
                }
            }
            Err(error) => {
                warn!(
                    "[access] could not persist grants to {}: {error}",
                    path.display()
                );
            }
        }
    }

    pub fn contains(&self, peer_id: &str) -> bool {
        self.granted.read().contains(peer_id)
    }

    /// Record a grant and persist it. Idempotent: re-granting an already
    /// granted peer does not rewrite the file.
    pub fn insert(&self, peer_id: &str) {
        let mut granted = self.granted.write();
        if !granted.insert(peer_id.to_string()) {
            return;
        }
        self.write_locked(&granted);
    }
}

/// Access controller determines whether a peer gets relay access immediately
/// or must visit the web portal first.
///
/// **Open mode semantics** (enforced in `SupernodeState::check_peer_access`):
/// peers who completed a **direct supernode invite** (handshake transcript)
/// are granted immediately. Everyone else (room-invite guests, etc.) must
/// accept the presented TOS via the access portal before full relay access.
pub trait AccessController: Send + Sync {
    /// Return true → grant relay immediately. False → redirect to portal.
    fn check_access(&self, peer_id: &str) -> bool;

    /// Called after access is granted via portal.
    fn on_peer_granted(&self, _peer_id: &str) {}

    /// Validate whatever extra credential the gate's portal page collects
    /// alongside acceptance (e.g. the code typed into the code gate). Modes
    /// that require nothing beyond clicking accept (open/tos/ad) accept any
    /// input, including none.
    fn check_submission(&self, _submitted: Option<&str>) -> bool {
        true
    }

    /// The portal entry path for this access mode.
    fn portal_entry_path(&self) -> &str {
        "/access.html"
    }

    /// Display name for stats.
    fn mode_name(&self) -> &str;

    /// Gate policy that issued grants recorded here. Open, TOS, and ad use
    /// the mode name. The code gate uses [`code_grant_policy`] so a code
    /// change is a different policy.
    fn grant_policy(&self) -> &str {
        self.mode_name()
    }

    /// Whether a cluster peer's grant was issued under this gate's policy.
    ///
    /// An empty policy is an older peer that did not name a gate. Open, TOS,
    /// and ad still accept that, because those gates have no separate secret.
    /// The code gate does not: an unscoped grant is how a previous code
    /// stayed valid after the code changed.
    fn accepts_replicated_policy(&self, policy: &str) -> bool {
        policy.is_empty() || policy == self.grant_policy()
    }
}

/// Open mode: the controller only tracks **guest** TOS accepts. Direct-invite
/// peers bypass this controller in `SupernodeState::check_peer_access`.
pub struct OpenAccessController {
    /// Room-invite / non-handshake peers who accepted the open-mode TOS.
    guest_accepted: GrantStore,
}

impl OpenAccessController {
    /// In-memory only (tests).
    pub fn new() -> Self {
        Self {
            guest_accepted: GrantStore::ephemeral(),
        }
    }

    /// Persist grants to `path` and load any already recorded there.
    pub fn with_store(path: &Path) -> Self {
        Self {
            guest_accepted: GrantStore::new(path),
        }
    }
}

impl Default for OpenAccessController {
    fn default() -> Self {
        Self::new()
    }
}

impl AccessController for OpenAccessController {
    fn check_access(&self, peer_id: &str) -> bool {
        self.guest_accepted.contains(peer_id)
    }

    fn on_peer_granted(&self, peer_id: &str) {
        self.guest_accepted.insert(peer_id);
    }

    fn portal_entry_path(&self) -> &str {
        "/access.html"
    }

    fn mode_name(&self) -> &str {
        "open"
    }
}

/// Requires TOS acceptance via web portal (all peers, including direct invite).
pub struct TOSAccessController {
    accepted: GrantStore,
}

impl TOSAccessController {
    /// In-memory only (tests); production goes through [`Self::with_store`].
    #[cfg_attr(not(test), expect(dead_code, reason = "exercised by unit tests only"))]
    pub fn new() -> Self {
        Self {
            accepted: GrantStore::ephemeral(),
        }
    }

    /// Persist grants to `path` and load any already recorded there.
    pub fn with_store(path: &Path) -> Self {
        Self {
            accepted: GrantStore::new(path),
        }
    }
}

impl AccessController for TOSAccessController {
    fn check_access(&self, peer_id: &str) -> bool {
        self.accepted.contains(peer_id)
    }

    fn on_peer_granted(&self, peer_id: &str) {
        self.accepted.insert(peer_id);
    }

    fn portal_entry_path(&self) -> &str {
        "/access.html"
    }

    fn mode_name(&self) -> &str {
        "tos"
    }
}

/// Requires watching an ad/timer via web portal.
pub struct AdGateAccessController {
    granted: GrantStore,
}

impl AdGateAccessController {
    /// In-memory only (tests); production goes through [`Self::with_store`].
    #[cfg_attr(not(test), expect(dead_code, reason = "exercised by unit tests only"))]
    pub fn new() -> Self {
        Self {
            granted: GrantStore::ephemeral(),
        }
    }

    /// Persist grants to `path` and load any already recorded there.
    pub fn with_store(path: &Path) -> Self {
        Self {
            granted: GrantStore::new(path),
        }
    }
}

impl AccessController for AdGateAccessController {
    fn check_access(&self, peer_id: &str) -> bool {
        self.granted.contains(peer_id)
    }

    fn on_peer_granted(&self, peer_id: &str) {
        self.granted.insert(peer_id);
    }

    fn portal_entry_path(&self) -> &str {
        "/access.html"
    }

    fn mode_name(&self) -> &str {
        "ad"
    }
}

/// Requires entering an access code via web portal.
pub struct CodeGateAccessController {
    code: String,
    /// [`code_grant_policy`] of `code`. Stored so [`AccessController::grant_policy`]
    /// can return it without hashing on every check.
    policy: String,
    granted: GrantStore,
}

impl CodeGateAccessController {
    /// In-memory only (tests); production goes through [`Self::with_store`].
    #[cfg_attr(not(test), expect(dead_code, reason = "exercised by unit tests only"))]
    pub fn new(code: String) -> Self {
        let policy = code_grant_policy(&code);
        Self {
            code,
            policy,
            granted: GrantStore::ephemeral(),
        }
    }

    /// Persist grants to `path` and load those issued under this code.
    pub fn with_store(code: String, path: &Path) -> Self {
        let policy = code_grant_policy(&code);
        Self {
            code,
            policy: policy.clone(),
            granted: GrantStore::with_policy(path, Some(policy)),
        }
    }

    pub fn check_code(&self, submitted: &str) -> bool {
        !self.code.is_empty() && submitted == self.code
    }
}

impl AccessController for CodeGateAccessController {
    fn check_access(&self, peer_id: &str) -> bool {
        self.granted.contains(peer_id)
    }

    fn on_peer_granted(&self, peer_id: &str) {
        self.granted.insert(peer_id);
    }

    fn check_submission(&self, submitted: Option<&str>) -> bool {
        submitted.is_some_and(|code| self.check_code(code))
    }

    fn portal_entry_path(&self) -> &str {
        "/access.html"
    }

    fn mode_name(&self) -> &str {
        "code"
    }

    fn grant_policy(&self) -> &str {
        &self.policy
    }

    fn accepts_replicated_policy(&self, policy: &str) -> bool {
        policy == self.policy
    }
}

/// Create the appropriate access controller from config, persisting grants
/// under `data_dir` so they survive a restart.
///
/// Each mode keeps its own file: switching modes must not silently carry a
/// grant earned under different terms. The code file is also stamped with
/// [`code_grant_policy`]; a different code does not load the previous grants.
pub fn create_access_controller(
    mode: AccessMode,
    code: &str,
    data_dir: &Path,
) -> Box<dyn AccessController> {
    let path = |name: &str| data_dir.join(name);
    match mode {
        AccessMode::Open => Box::new(OpenAccessController::with_store(&path(
            "access_grants_open.json",
        ))),
        AccessMode::Tos => Box::new(TOSAccessController::with_store(&path(
            "access_grants_tos.json",
        ))),
        AccessMode::Ad => Box::new(AdGateAccessController::with_store(&path(
            "access_grants_ad.json",
        ))),
        AccessMode::Code => Box::new(CodeGateAccessController::with_store(
            code.to_string(),
            &path("access_grants_code.json"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── OpenAccessController ────────────────────────────────────────────────

    #[test]
    fn open_denies_guests_until_tos_accepted() {
        let ac = OpenAccessController::new();
        assert!(!ac.check_access("peer-abc"));
        assert!(!ac.check_access(""));
    }

    #[test]
    fn open_grants_guest_after_on_peer_granted() {
        let ac = OpenAccessController::new();
        ac.on_peer_granted("guest-1");
        assert!(ac.check_access("guest-1"));
        assert!(!ac.check_access("guest-2"));
    }

    #[test]
    fn open_mode_name() {
        assert_eq!(OpenAccessController::new().mode_name(), "open");
    }

    #[test]
    fn open_portal_entry_path_is_access_html() {
        assert_eq!(
            OpenAccessController::new().portal_entry_path(),
            "/access.html"
        );
    }

    // ── TOSAccessController ─────────────────────────────────────────────────

    #[test]
    fn tos_denies_before_grant() {
        let ac = TOSAccessController::new();
        assert!(!ac.check_access("peer-1"));
    }

    #[test]
    fn tos_grants_after_on_peer_granted() {
        let ac = TOSAccessController::new();
        ac.on_peer_granted("peer-1");
        assert!(ac.check_access("peer-1"));
        assert!(!ac.check_access("peer-2"));
    }

    #[test]
    fn tos_portal_path_and_mode_name() {
        let ac = TOSAccessController::new();
        assert_eq!(ac.portal_entry_path(), "/access.html");
        assert_eq!(ac.mode_name(), "tos");
    }

    // ── AdGateAccessController ──────────────────────────────────────────────

    #[test]
    fn ad_gate_denies_before_grant() {
        let ac = AdGateAccessController::new();
        assert!(!ac.check_access("peer-x"));
    }

    #[test]
    fn ad_gate_grants_after_on_peer_granted() {
        let ac = AdGateAccessController::new();
        ac.on_peer_granted("peer-x");
        assert!(ac.check_access("peer-x"));
        assert!(!ac.check_access("peer-y"));
    }

    #[test]
    fn ad_gate_portal_path_and_mode_name() {
        let ac = AdGateAccessController::new();
        assert_eq!(ac.portal_entry_path(), "/access.html");
        assert_eq!(ac.mode_name(), "ad");
    }

    // ── CodeGateAccessController ────────────────────────────────────────────

    #[test]
    fn code_gate_denies_before_grant() {
        let ac = CodeGateAccessController::new("secret".into());
        assert!(!ac.check_access("peer-z"));
    }

    #[test]
    fn code_gate_check_code_correct() {
        let ac = CodeGateAccessController::new("secret".into());
        assert!(ac.check_code("secret"));
        assert!(!ac.check_code("wrong"));
        assert!(!ac.check_code(""));
    }

    #[test]
    fn code_gate_check_submission_requires_the_correct_code() {
        // The bug this guards: the portal's accept endpoint used to call
        // `on_peer_granted` directly, never consulting `check_code` at all,
        // so the code gate granted access to anyone who asked.
        let ac = CodeGateAccessController::new("secret".into());
        assert!(ac.check_submission(Some("secret")));
        assert!(!ac.check_submission(Some("wrong")));
        assert!(!ac.check_submission(Some("")));
        assert!(!ac.check_submission(None));
    }

    #[test]
    fn code_gate_empty_configured_code_never_matches() {
        let ac = CodeGateAccessController::new(String::new());
        assert!(!ac.check_submission(Some("")));
        assert!(!ac.check_submission(None));
    }

    #[test]
    fn open_tos_ad_accept_any_submission() {
        assert!(OpenAccessController::new().check_submission(None));
        assert!(TOSAccessController::new().check_submission(None));
        assert!(AdGateAccessController::new().check_submission(Some("anything")));
    }

    #[test]
    fn code_gate_grants_after_on_peer_granted() {
        let ac = CodeGateAccessController::new("secret".into());
        ac.on_peer_granted("peer-z");
        assert!(ac.check_access("peer-z"));
        assert!(!ac.check_access("peer-w"));
    }

    #[test]
    fn code_gate_portal_path_and_mode_name() {
        let ac = CodeGateAccessController::new("x".into());
        assert_eq!(ac.portal_entry_path(), "/access.html");
        assert_eq!(ac.mode_name(), "code");
    }

    // ── factory ─────────────────────────────────────────────────────────────

    /// Unique empty directory per call: these controllers now persist, so a
    /// grant from a previous run must not leak into the next assertion.
    fn fresh_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ds-access-{tag}-{nanos}"));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn grants_survive_a_restart() {
        // The bug this guards: grants lived in memory only, so every restart
        // silently revoked everyone who had accepted the gate and a room guest
        // was refused relay (and therefore room audio) until they re-accepted.
        let dir = fresh_dir("restart");
        let path = dir.join("access_grants_open.json");
        {
            let ac = OpenAccessController::with_store(&path);
            assert!(!ac.check_access("guest-1"));
            ac.on_peer_granted("guest-1");
            assert!(ac.check_access("guest-1"));
        }
        // Same path, new process.
        let reloaded = OpenAccessController::with_store(&path);
        assert!(reloaded.check_access("guest-1"));
        assert!(!reloaded.check_access("never-granted"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_grants_all_survive_on_disk() {
        // The bug this guards: a deploy restarts the node and every peer
        // who still needs the gate is granted together. Each save used to
        // snapshot the set, drop the lock, then write. A slower snapshot
        // landed last and the file lost grants it had already stored.
        let dir = fresh_dir("overlap");
        let path = dir.join("access_grants_open.json");
        let ac = std::sync::Arc::new(OpenAccessController::with_store(&path));
        std::thread::scope(|scope| {
            for n in 0..32 {
                let ac = std::sync::Arc::clone(&ac);
                scope.spawn(move || ac.on_peer_granted(&format!("guest-{n}")));
            }
        });
        let reloaded = OpenAccessController::with_store(&path);
        for n in 0..32 {
            assert!(
                reloaded.check_access(&format!("guest-{n}")),
                "guest-{n} missing after overlapping grants"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ephemeral_store_persists_nothing() {
        let ac = OpenAccessController::new();
        ac.on_peer_granted("guest-1");
        assert!(ac.check_access("guest-1"));
    }

    #[test]
    fn unreadable_grant_file_degrades_to_no_grants() {
        // A corrupt file must not take the node down; it reads as "nobody is
        // granted yet", which is just a fresh node.
        let dir = fresh_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("access_grants_open.json");
        std::fs::write(&path, "{ not json").unwrap();
        let ac = OpenAccessController::with_store(&path);
        assert!(!ac.check_access("guest-1"));
        // And it recovers: a new grant overwrites the bad file.
        ac.on_peer_granted("guest-1");
        assert!(OpenAccessController::with_store(&path).check_access("guest-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_mode_keeps_its_own_grant_file() {
        // Switching gate mode must not carry over a grant earned under
        // different terms.
        let dir = fresh_dir("modes");
        let open = create_access_controller(AccessMode::Open, "", &dir);
        open.on_peer_granted("guest-1");
        assert!(open.check_access("guest-1"));
        let tos = create_access_controller(AccessMode::Tos, "", &dir);
        assert!(!tos.check_access("guest-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn factory_open_denies_until_guest_tos() {
        let dir = fresh_dir("open");
        let ac = create_access_controller(AccessMode::Open, "irrelevant", &dir);
        assert!(!ac.check_access("anyone"));
        assert_eq!(ac.mode_name(), "open");
        ac.on_peer_granted("anyone");
        assert!(ac.check_access("anyone"));
    }

    #[test]
    fn factory_tos_denies_initially() {
        let dir = fresh_dir("tos");
        let ac = create_access_controller(AccessMode::Tos, "irrelevant", &dir);
        assert!(!ac.check_access("anyone"));
        assert_eq!(ac.mode_name(), "tos");
    }

    #[test]
    fn factory_ad_denies_initially() {
        let dir = fresh_dir("ad");
        let ac = create_access_controller(AccessMode::Ad, "irrelevant", &dir);
        assert!(!ac.check_access("anyone"));
        assert_eq!(ac.mode_name(), "ad");
    }

    #[test]
    fn factory_code_denies_initially() {
        let dir = fresh_dir("code");
        let ac = create_access_controller(AccessMode::Code, "mycode", &dir);
        assert!(!ac.check_access("anyone"));
        assert_eq!(ac.mode_name(), "code");
    }

    #[test]
    fn code_grants_reload_only_for_the_code_that_issued_them() {
        let dir = fresh_dir("code-policy");
        let path = dir.join("access_grants_code.json");
        {
            let ac = CodeGateAccessController::with_store("correct horse".into(), &path);
            ac.on_peer_granted("guest-1");
            assert!(ac.check_access("guest-1"));
        }
        let same = CodeGateAccessController::with_store("correct horse".into(), &path);
        assert!(same.check_access("guest-1"));
        let changed = CodeGateAccessController::with_store("different horse".into(), &path);
        assert!(!changed.check_access("guest-1"));
        // The replacement file is the new policy and does not keep the old peer.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("correct horse"));
        assert!(!raw.contains("guest-1"));
        assert!(raw.contains(&code_grant_policy("different horse")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unscoped_code_grant_file_is_not_honored() {
        // Grants written before the policy stamp name a mode, not a code.
        // Loading them under the current code would keep access the operator
        // meant to revoke.
        let dir = fresh_dir("code-unscoped");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("access_grants_code.json");
        std::fs::write(
            &path,
            r#"{"version":1,"updated_at":1.0,"granted":["guest-1"]}"#,
        )
        .unwrap();
        let ac = CodeGateAccessController::with_store("current".into(), &path);
        assert!(!ac.check_access("guest-1"));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("guest-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replicated_code_grant_must_name_this_code() {
        let current = CodeGateAccessController::new("current".into());
        let other = code_grant_policy("other");
        assert!(current.accepts_replicated_policy(current.grant_policy()));
        assert!(!current.accepts_replicated_policy(&other));
        assert!(!current.accepts_replicated_policy(""));
        assert!(!current.accepts_replicated_policy("open"));

        let open = OpenAccessController::new();
        assert!(open.accepts_replicated_policy(""));
        assert!(open.accepts_replicated_policy("open"));
        assert!(!open.accepts_replicated_policy(current.grant_policy()));
    }

    #[test]
    fn concurrent_grant_and_check_tos() {
        use std::sync::Arc;
        let ac = Arc::new(TOSAccessController::new());
        let ac2 = ac.clone();
        let handle = std::thread::spawn(move || {
            ac2.on_peer_granted("peer-concurrent");
        });
        handle.join().unwrap();
        assert!(ac.check_access("peer-concurrent"));
    }
}
