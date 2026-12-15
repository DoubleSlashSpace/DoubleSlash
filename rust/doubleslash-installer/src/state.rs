use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STATE_FILE: &str = "current_version.json";

pub const CHANNEL_STABLE: &str = "stable";
pub const CHANNEL_NIGHTLY: &str = "nightly";

/// Tracks all installed versions and which one is current.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallState {
    /// The currently active version string (e.g. "1.0.0").
    pub current_version: String,
    /// All installed versions, newest first.
    pub versions: Vec<InstalledVersion>,
    /// Update channel: `stable` or `nightly`.
    #[serde(default)]
    pub channel: String,
    /// SHA-256 of the last installed archive (used for nightly update checks).
    #[serde(default)]
    pub archive_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledVersion {
    pub version: String,
    /// Absolute path to the versioned directory (e.g. …\DoubleSlash\doubleslash_1.0.0).
    pub path: PathBuf,
    /// Unix timestamp when this version was installed.
    pub installed_at: u64,
}

impl InstallState {
    /// Create a fresh state with no versions installed.
    pub fn empty() -> Self {
        Self {
            current_version: String::new(),
            versions: Vec::new(),
            channel: CHANNEL_STABLE.to_string(),
            archive_sha256: String::new(),
        }
    }

    pub fn is_nightly_channel(&self) -> bool {
        self.channel == CHANNEL_NIGHTLY
    }

    pub fn set_channel(&mut self, nightly: bool) {
        self.channel = if nightly {
            CHANNEL_NIGHTLY.to_string()
        } else {
            CHANNEL_STABLE.to_string()
        };
    }

    /// Register a newly installed version and mark it current.
    pub fn add_version(&mut self, version: &str, path: &Path) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Remove any existing entry for this version
        self.versions.retain(|v| v.version != version);

        self.versions.push(InstalledVersion {
            version: version.to_string(),
            path: path.to_path_buf(),
            installed_at: now,
        });

        self.current_version = version.to_string();
    }

    /// Remove a version entry by version string.
    pub fn remove_version(&mut self, version: &str) {
        self.versions.retain(|v| v.version != version);
        if self.current_version == version {
            // Point current to the newest remaining version
            self.current_version = self
                .versions
                .iter()
                .max_by_key(|v| v.installed_at)
                .map(|v| v.version.clone())
                .unwrap_or_default();
        }
    }

    /// Return the path to the current version's directory, if any.
    pub fn current_path(&self) -> Option<&Path> {
        self.versions
            .iter()
            .find(|v| v.version == self.current_version)
            .map(|v| v.path.as_path())
    }

    /// Return versions that are NOT current (candidates for cleanup).
    pub fn old_versions(&self) -> Vec<&InstalledVersion> {
        self.versions
            .iter()
            .filter(|v| v.version != self.current_version)
            .collect()
    }
}

/// Return the path to `current_version.json` inside the base install dir.
pub fn state_path(base_dir: &Path) -> PathBuf {
    base_dir.join(STATE_FILE)
}

/// Read the install state from disk. Returns empty state if file doesn't exist.
pub fn read_state(base_dir: &Path) -> Result<InstallState> {
    let path = state_path(base_dir);
    if !path.exists() {
        return Ok(InstallState::empty());
    }
    let data = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let state: InstallState = serde_json::from_str(&data)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    Ok(state)
}

/// Write install state to disk.
///
/// The JSON is flushed to a temporary file in the same directory and then
/// renamed over `current_version.json`. An interruption during the write
/// leaves the previous file in place.
pub fn write_state(base_dir: &Path, state: &InstallState) -> Result<()> {
    std::fs::create_dir_all(base_dir)?;
    let path = state_path(base_dir);
    let json = serde_json::to_string_pretty(state)?;
    atomic_write(&path, json.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

/// Write `bytes` to `path` by flushing a sibling temporary file and renaming it
/// into place. Readers of `path` see the previous contents or the new contents.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = temporary_path_for(path);
    let write_result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp)
            .with_context(|| format!("Failed to create {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("Failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to flush {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn temporary_path_for(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "state".into());
    name.push(".tmp");
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn replace_file(from: &Path, to: &Path) -> Result<()> {
    if let Err(err) = std::fs::rename(from, to) {
        #[cfg(windows)]
        {
            if to.exists() {
                return move_file_replace(from, to);
            }
        }
        return Err(err).with_context(|| {
            format!(
                "Failed to move {} into place as {}",
                from.display(),
                to.display()
            )
        });
    }
    Ok(())
}

/// `std::fs::rename` cannot replace an existing file on Windows.
#[cfg(windows)]
fn move_file_replace(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let from_w = wide(from);
    let to_w = wide(to);
    let ok = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!("Failed to replace {} with {}", to.display(), from.display())
        });
    }
    Ok(())
}

/// Build the versioned subdirectory path: `<base_dir>/doubleslash_<version>`.
pub fn version_dir(base_dir: &Path, version: &str) -> PathBuf {
    base_dir.join(format!("doubleslash_{version}"))
}

/// Find the DoubleSlash executable inside a versioned install directory.
pub fn find_exe(version_dir: &Path) -> Option<PathBuf> {
    let candidates = [crate::brand::WINDOWS_EXE, "DoubleSlash/DoubleSlash.exe"];
    for rel in &candidates {
        let p = version_dir.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Compare two version strings.  Returns true if `remote` > `local`.
pub fn is_newer(remote: &str, local: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> { s.split('.').filter_map(|p| p.parse().ok()).collect() };
    parse(remote) > parse(local)
}

/// Stop running DoubleSlash clients and the WebEngine process each one shipped
/// with, then wait until they have exited. The installer itself is left running.
#[cfg(windows)]
pub fn kill_running_instances() {
    let _ = crate::processes::release_all_clients();
}

#[cfg(not(windows))]
pub fn kill_running_instances() {
    let _ = std::process::Command::new("pkill")
        .args(["-f", "DoubleSlash"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Installed launcher filename for the given update channel.
pub fn installer_exe_name(nightly: bool) -> &'static str {
    if nightly {
        "doubleslash-installer-nightly.exe"
    } else {
        "doubleslash-installer.exe"
    }
}

/// Path to the installed launcher for the given update channel.
pub fn installer_path(base_dir: &Path, nightly: bool) -> PathBuf {
    base_dir.join(installer_exe_name(nightly))
}

/// True when the running installer binary differs from the copy in `base_dir`
/// (or no installed copy exists). Used to offer a launcher-only update when the
/// client app is already current.
pub fn needs_installer_update(base_dir: &Path, nightly: bool) -> Result<bool> {
    use crate::extract;

    let running = std::env::current_exe().context("Cannot determine own exe path")?;
    let dest = installer_path(base_dir, nightly);
    if !dest.exists() {
        return Ok(true);
    }
    if let (Ok(a), Ok(b)) = (
        std::fs::canonicalize(&running),
        std::fs::canonicalize(&dest),
    ) {
        if a == b {
            return Ok(false);
        }
    }
    Ok(extract::hash_file(&running)? != extract::hash_file(&dest)?)
}

/// Copy the running installer into `base_dir` and optionally refresh shortcuts
/// so they continue to target the installed launcher.
pub fn update_installed_launcher(
    base_dir: &Path,
    nightly: bool,
    refresh_shortcuts: bool,
) -> Result<()> {
    self_copy(base_dir, nightly)?;
    if refresh_shortcuts {
        crate::shortcuts::create_shortcuts_for_launcher(
            &installer_path(base_dir, nightly),
            nightly,
        )?;
    }
    Ok(())
}

/// Copy the running installer exe into base_dir if it isn't already there.
pub fn self_copy(base_dir: &Path, nightly: bool) -> Result<()> {
    let self_exe = std::env::current_exe().context("Cannot determine own exe path")?;
    let dest = installer_path(base_dir, nightly);

    // Don't copy over ourselves
    if let (Ok(a), Ok(b)) = (
        std::fs::canonicalize(&self_exe),
        std::fs::canonicalize(&dest),
    ) {
        if a == b {
            return Ok(());
        }
    }

    std::fs::create_dir_all(base_dir)?;
    std::fs::copy(&self_exe, &dest)
        .with_context(|| format!("Failed to copy installer to {}", dest.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    // ── InstallState data operations ────────────────────────────────────────

    #[test]
    fn empty_state_has_no_versions() {
        let s = InstallState::empty();
        assert_eq!(s.current_version, "");
        assert!(s.versions.is_empty());
        assert!(s.current_path().is_none());
        assert!(s.old_versions().is_empty());
    }

    #[test]
    fn add_version_sets_current() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/tmp/doubleslash_1.0.0"));
        assert_eq!(s.current_version, "1.0.0");
        assert_eq!(s.versions.len(), 1);
        assert_eq!(s.current_path(), Some(Path::new("/tmp/doubleslash_1.0.0")));
    }

    #[test]
    fn add_version_replaces_existing_entry_for_same_version() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/old/path"));
        s.add_version("1.0.0", Path::new("/new/path"));
        assert_eq!(s.versions.len(), 1);
        assert_eq!(s.current_path(), Some(Path::new("/new/path")));
    }

    #[test]
    fn add_multiple_versions_last_is_current() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/v1"));
        s.add_version("1.1.0", Path::new("/v2"));
        assert_eq!(s.current_version, "1.1.0");
        assert_eq!(s.old_versions().len(), 1);
        assert_eq!(s.old_versions()[0].version, "1.0.0");
    }

    #[test]
    fn remove_version_non_current() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/v1"));
        s.add_version("1.1.0", Path::new("/v2"));
        s.remove_version("1.0.0");
        assert_eq!(s.current_version, "1.1.0");
        assert_eq!(s.versions.len(), 1);
    }

    #[test]
    fn remove_current_version_points_to_remaining() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/v1"));
        s.add_version("1.1.0", Path::new("/v2"));
        s.remove_version("1.1.0");
        // current should fall back to the only remaining version
        assert_eq!(s.current_version, "1.0.0");
        assert_eq!(s.versions.len(), 1);
    }

    #[test]
    fn remove_last_version_leaves_empty_current() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/v1"));
        s.remove_version("1.0.0");
        assert_eq!(s.current_version, "");
        assert!(s.versions.is_empty());
        assert!(s.current_path().is_none());
    }

    #[test]
    fn old_versions_excludes_current() {
        let mut s = InstallState::empty();
        s.add_version("1.0.0", Path::new("/v1"));
        s.add_version("1.1.0", Path::new("/v2"));
        s.add_version("1.2.0", Path::new("/v3"));
        let old = s.old_versions();
        assert_eq!(old.len(), 2);
        assert!(old.iter().all(|v| v.version != "1.2.0"));
    }

    // ── version_dir / state_path helpers ───────────────────────────────────

    #[test]
    fn version_dir_uses_expected_format() {
        let base = Path::new("/base");
        let dir = version_dir(base, "1.2.3");
        assert_eq!(dir, PathBuf::from("/base").join("doubleslash_1.2.3"));
    }

    #[test]
    fn state_path_is_inside_base() {
        let base = Path::new("/install");
        let sp = state_path(base);
        assert_eq!(sp, PathBuf::from("/install/current_version.json"));
    }

    #[test]
    fn find_exe_finds_direct_executable() {
        let dir = tmp_dir();
        let exe = dir.path().join("DoubleSlash.exe");
        fs::write(&exe, b"test").expect("write exe marker");

        assert_eq!(find_exe(dir.path()), Some(exe));
    }

    #[test]
    fn find_exe_finds_nested_packaged_executable() {
        let dir = tmp_dir();
        let app_dir = dir.path().join("DoubleSlash");
        fs::create_dir_all(&app_dir).expect("app dir");
        let exe = app_dir.join("DoubleSlash.exe");
        fs::write(&exe, b"test").expect("write exe marker");

        assert_eq!(find_exe(dir.path()), Some(exe));
    }

    // ── disk I/O (read_state / write_state) ────────────────────────────────

    #[test]
    fn read_state_returns_empty_when_file_missing() {
        let dir = tmp_dir();
        let s = read_state(dir.path()).expect("should succeed");
        assert_eq!(s.current_version, "");
        assert!(s.versions.is_empty());
    }

    #[test]
    fn write_then_read_state_round_trips() {
        let dir = tmp_dir();
        let mut s = InstallState::empty();
        s.add_version("1.0.0", dir.path());
        write_state(dir.path(), &s).expect("write should succeed");

        let loaded = read_state(dir.path()).expect("read should succeed");
        assert_eq!(loaded.current_version, "1.0.0");
        assert_eq!(loaded.versions.len(), 1);
    }

    #[test]
    fn write_state_creates_directory_if_missing() {
        let dir = tmp_dir();
        let nested = dir.path().join("a").join("b");
        let s = InstallState::empty();
        write_state(&nested, &s).expect("should create dirs and write");
        assert!(state_path(&nested).exists());
    }

    #[test]
    fn read_state_fails_on_corrupt_json() {
        let dir = tmp_dir();
        let path = state_path(dir.path());
        fs::write(&path, b"not valid json").unwrap();
        assert!(read_state(dir.path()).is_err());
    }

    #[test]
    fn write_state_replaces_a_corrupt_file_and_leaves_no_temp() {
        let dir = tmp_dir();
        let path = state_path(dir.path());
        fs::write(&path, b"{not json").unwrap();

        let mut s = InstallState::empty();
        s.add_version("2.0.0", dir.path());
        write_state(dir.path(), &s).expect("replace corrupt state");

        let loaded = read_state(dir.path()).expect("replacement should parse");
        assert_eq!(loaded.current_version, "2.0.0");
        assert!(
            !temporary_path_for(&path).exists(),
            "atomic write left {}",
            temporary_path_for(&path).display()
        );
    }

    // ── is_newer ────────────────────────────────────────────────────────────

    #[test]
    fn is_newer_detects_newer_patch() {
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0.1"));
    }

    #[test]
    fn is_newer_detects_newer_minor() {
        assert!(is_newer("1.1.0", "1.0.9"));
        assert!(!is_newer("1.0.9", "1.1.0"));
    }

    #[test]
    fn is_newer_detects_newer_major() {
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.99.99", "2.0.0"));
    }

    #[test]
    fn is_newer_same_version_is_not_newer() {
        assert!(!is_newer("1.0.0", "1.0.0"));
    }

    #[test]
    fn is_newer_detects_newer_build() {
        assert!(is_newer("1.0.467.0", "1.0.466.0"));
        assert!(!is_newer("1.0.466.0", "1.0.467.0"));
        assert!(!is_newer("1.0.467.0", "1.0.467.0"));
    }

    // ── needs_installer_update ──────────────────────────────────────────────

    #[test]
    fn needs_installer_update_when_installed_copy_missing() {
        let dir = tmp_dir();
        assert!(needs_installer_update(dir.path(), false).unwrap());
    }

    #[test]
    fn needs_installer_update_when_hashes_differ() {
        let dir = tmp_dir();
        let dest = installer_path(dir.path(), false);
        fs::write(&dest, b"old-installer").unwrap();
        let running = std::env::current_exe().unwrap();
        let differs = crate::extract::hash_file(&running).unwrap()
            != crate::extract::hash_file(&dest).unwrap();
        assert_eq!(needs_installer_update(dir.path(), false).unwrap(), differs);
    }
}
