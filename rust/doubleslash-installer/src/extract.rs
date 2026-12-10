use anyhow::{bail, Context, Result};
use sevenz_rust2::{decompress_file_with_extract_fn, default_entry_extract_fn, ArchiveEntry};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Extract a .7z archive into `dest_dir`.
/// Returns a map of relative paths → SHA-256 hex digests for all extracted files.
pub fn extract_7z(archive: &Path, dest_dir: &Path) -> Result<HashMap<String, String>> {
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("Failed to create directory: {}", dest_dir.display()))?;

    decompress_archive(archive, dest_dir)
        .with_context(|| format!("Failed to extract archive: {}", archive.display()))?;

    // Walk the destination and hash every file
    let mut files = HashMap::new();
    collect_files(dest_dir, dest_dir, &mut files)?;
    Ok(files)
}

/// Whether an archive entry name is safe to write under the destination.
///
/// A 7z entry carries whatever path string the archive author chose, and
/// `dest.join(name)` does not defend the destination: `..` walks out of it, and
/// an absolute name (`/etc/...`, `C:\...`) makes `join` *discard* the
/// destination entirely and write wherever the name says. That is
/// RUSTSEC-2026-0245 — an arbitrary file write from opening an archive.
///
/// Rejecting the name is the whole check, and rejecting is deliberately all it
/// does: there is no rewriting-into-safety here, because a release bundle has
/// no legitimate reason to contain such an entry, and an archive that does is
/// either corrupt or hostile.
///
/// `sevenz-rust2` 0.21 performs an equivalent check of its own (`safe_join`)
/// before this is ever reached, so in the normal case the decoder rejects the
/// archive first and this never fires. It is kept anyway: it is one comparison
/// per entry on a component that writes to a user's filesystem, it is what made
/// 0.20 safe before the toolchain bump that allowed 0.21, and it means a future
/// downgrade or a decoder regression cannot silently remove the check. The
/// tests below assert the *outcome* — nothing lands outside the destination —
/// rather than which layer produced it.
///
/// # Why this parses the string instead of using `std::path`
///
/// `Path` semantics are a property of the *host*, not of the archive. An entry
/// named `C:\Windows\System32\evil.dll` is a drive-absolute path that discards
/// the destination on Windows, but on Linux the very same string is an ordinary
/// relative path whose first segment happens to be called `C:` — `is_absolute`
/// is false and every component is `Normal`. A guard written against `Path`
/// therefore accepts on Linux exactly what it rejects on Windows, which is the
/// worst shape a security check can have: it passes CI on one platform while
/// the behaviour that ships is never the one that was tested.
///
/// So the decision is made on the normalized string alone and comes out
/// identical on every host, which is also what lets Linux CI verify the rule
/// that matters on Windows.
fn entry_name_is_safe(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    // Normalize separators first: a Windows-style `..\` is a traversal even
    // where `\` is an ordinary filename character.
    let normalized = name.replace('\\', "/");

    // Absolute, and — after normalization — UNC (`\\server\share` → `//…`).
    if normalized.starts_with('/') {
        return false;
    }
    // A drive prefix: `C:/…` (absolute) and `C:foo` (drive-relative) both
    // escape on Windows. Checked by hand because `std::path` only recognises
    // this shape when compiled *for* Windows.
    let b = normalized.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return false;
    }
    // Finally the traversal itself. `.` is allowed through, matching the
    // decoder's own sanitizer: a curdir segment cannot escape anything, and
    // refusing it would reject an otherwise valid `./DoubleSlash.exe` — a real
    // archive failed by a guard meant to catch attacks rather than styles.
    normalized.split('/').all(|segment| segment != "..")
}

/// Decompress a .7z archive with the embedded `sevenz-rust2` decoder.
///
/// Release archives must be built non-solid (`7z a -ms=off`); solid archives
/// are not fully supported by the decoder.
///
/// Every entry is screened by [`entry_name_is_safe`] before a byte is written.
/// The extraction aborts on the first bad name rather than skipping it: a
/// bundle containing one is not a bundle we should be installing at all, and
/// half-extracting it would leave a partial install behind.
fn decompress_archive(archive: &Path, dest_dir: &Path) -> Result<()> {
    fs::create_dir_all(dest_dir)?;

    let mut rejected: Option<String> = None;
    let result = decompress_file_with_extract_fn(
        archive,
        dest_dir,
        |entry: &ArchiveEntry, reader: &mut dyn std::io::Read, dest: &PathBuf| {
            if !entry_name_is_safe(entry.name()) {
                rejected = Some(entry.name().to_owned());
                // Stop the walk. The name is reported through `rejected` because
                // this callback's error type belongs to the decoder.
                return Ok(false);
            }
            default_entry_extract_fn(entry, reader, dest)
        },
    );

    if let Some(name) = rejected {
        bail!(
            "Refusing to extract {}: entry {:?} escapes the destination directory",
            archive.display(),
            name
        );
    }
    result.with_context(|| format!("Failed to extract archive: {}", archive.display()))?;

    validate_bundle_layout(dest_dir)?;
    Ok(())
}

/// Return the directory that contains the client exe inside an install tree.
fn bundle_root(install_dir: &Path) -> PathBuf {
    let nested = install_dir.join(crate::brand::WINDOWS_INSTALL_DIR);
    if crate::brand::exe_in(&nested) {
        return nested;
    }
    install_dir.to_path_buf()
}

/// Ensure the extracted bundle contains the Qt runtime folders DoubleSlash needs.
fn validate_bundle_layout(install_dir: &Path) -> Result<()> {
    let root = bundle_root(install_dir);
    if !crate::brand::exe_in(&root) {
        bail!(
            "Extraction incomplete: {} not found under {}",
            crate::brand::WINDOWS_EXE,
            install_dir.display()
        );
    }

    // Match windeployqt6 output from build_win64.ps1 (--no-translations; no Qt Positioning).
    let required = [
        "platforms",
        "qml",
        "imageformats",
        "generic",
        "iconengines",
        "networkinformation",
        "qmltooling",
        "styles",
        "tls",
    ];
    let missing: Vec<_> = required
        .iter()
        .filter(|folder| !root.join(**folder).is_dir())
        .copied()
        .collect();
    if !missing.is_empty() {
        bail!(
            "Extraction incomplete: missing bundle folders: {}",
            missing.join(", ")
        );
    }

    if root.join("Qt6WebEngineCore.dll").is_file() && !root.join("resources").is_dir() {
        bail!("Extraction incomplete: missing resources/ (required for Qt WebEngine)");
    }

    Ok(())
}

fn collect_files(base: &Path, dir: &Path, files: &mut HashMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files(base, &path, files)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            // Skip the manifest itself
            if rel == "manifest.json" {
                continue;
            }

            let hash = hash_file(&path)?;
            files.insert(rel, hash);
        }
    }
    Ok(())
}

pub fn hash_file(path: &Path) -> Result<String> {
    let data =
        fs::read(path).with_context(|| format!("Failed to read file: {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    Ok(format!("{:x}", hasher.finalize()))
}

/// Compute SHA-256 of a file at `path`, returning the hex digest.
#[allow(dead_code)]
pub fn verify_hash(path: &Path, expected: &str) -> Result<bool> {
    let actual = hash_file(path)?;
    Ok(actual == expected)
}

/// Extract with progress callback.
/// The callback receives (files_hashed_so_far, total_file_count).
pub fn extract_7z_with_progress<F>(
    archive: &Path,
    dest_dir: &Path,
    progress_fn: F,
) -> Result<HashMap<String, String>>
where
    F: Fn(usize, usize),
{
    // sevenz-rust2 doesn't have per-file callbacks, so we extract all at once
    // then walk and hash with progress
    fs::create_dir_all(dest_dir)?;
    decompress_archive(archive, dest_dir)
        .with_context(|| format!("Failed to extract: {}", archive.display()))?;

    // Pre-count so the UI can show a determinate progress bar
    let total = count_extractable_files(dest_dir)?;

    let mut files = HashMap::new();
    collect_files_with_progress(dest_dir, dest_dir, &mut files, total, &progress_fn)?;
    Ok(files)
}

/// Install `archive` into `dest_dir`, replacing a copy that is already there.
///
/// The archive is unpacked into a per-run sibling folder. A lock on the
/// destination covers extraction, publication, and the repair manifest, so a
/// second installer cannot clear the files this run is about to publish. On
/// Windows a running client maps `resources/icudtl.dat` until both
/// `DoubleSlash.exe` and `QtWebEngineProcess.exe` from that folder have
/// exited, and the kernel refuses to overwrite a mapped file. The live folder
/// is renamed aside only after those processes have exited. The previous
/// directory is recorded first and kept through manifest and state publication. A
/// crash between the renames, or after the new files are in place but before
/// that manifest is written, is put back on the next run.
fn extract_replacing<F, S>(
    archive: &Path,
    dest_dir: &Path,
    progress_fn: F,
    mut status_fn: S,
    commit_state: impl FnOnce() -> Result<()>,
) -> Result<HashMap<String, String>>
where
    F: Fn(usize, usize),
    S: FnMut(&str),
{
    let _lock = InstallLock::acquire(dest_dir)?;
    // A crashed swap leaves the live directory missing and the previous tree
    // beside it. Put that tree back before this run publishes anything.
    recover_interrupted_swap(dest_dir)?;
    // Older installers shared one `.incoming` directory and deleted it at the
    // start of every run. Drop a leftover copy only while this lock is held.
    let _ = clear_path(&sibling_path(dest_dir, "incoming"));

    let staging = unique_sibling(dest_dir, "incoming");
    clear_path(&staging)?;
    status_fn("Extracting files\u{2026}");
    let extracted = match extract_7z_with_progress(archive, &staging, progress_fn) {
        Ok(files) => files,
        Err(err) => {
            let _ = clear_path(&staging);
            if chain_is_sharing(&err) {
                return Err(anyhow::anyhow!(user_message(&err)));
            }
            return Err(err);
        }
    };

    let previous = match commit_staging(&staging, dest_dir, &mut status_fn) {
        Ok(previous) => previous,
        Err(err) => {
            let _ = clear_path(&staging);
            return Err(err);
        }
    };
    status_fn("Publishing installation\u{2026}");
    if let Err(err) = seal_replaced_install(dest_dir, &extracted, previous.as_deref(), commit_state)
    {
        let _ = clear_path(&staging);
        return Err(err);
    }
    Ok(extracted)
}

/// Serialize publication across all versions sharing one current_version.json.
pub(crate) fn publish_install(
    base_dir: &Path,
    archive: &Path,
    version: &str,
    nightly: bool,
    archive_sha256: Option<String>,
    progress: impl Fn(usize, usize),
    status: impl FnMut(&str),
) -> Result<(crate::state::InstallState, usize)> {
    fs::create_dir_all(base_dir)?;
    let Some(_publication_lock) = try_lock_file(&base_dir.join("install.lock"))? else {
        bail!(
            "Another installer is already updating {}. Wait for it to finish and try again.",
            base_dir.display()
        );
    };
    let dest = crate::state::version_dir(base_dir, version);
    let mut state = crate::state::read_state(base_dir)?;

    let old_versions: Vec<_> = state
        .old_versions()
        .into_iter()
        .filter(|old| old.version != version && old.path != dest)
        .cloned()
        .collect();
    for old in &old_versions {
        state.remove_version(&old.version);
    }
    state.add_version(version, &dest);
    state.set_channel(nightly);
    if let Some(hash) = archive_sha256 {
        state.archive_sha256 = hash;
    }
    let files = extract_replacing(archive, &dest, progress, status, || {
        crate::state::write_state(base_dir, &state)
    })?;
    for old in &old_versions {
        let _ = fs::remove_dir_all(&old.path);
    }
    Ok((state, files.len()))
}

/// Text for the installer's error page. A file-in-use failure is explained
/// without the decoder's `Io(Os { code: 1224, ... })` dump.
pub fn user_message(err: &anyhow::Error) -> String {
    if let Some(path) = open_file_from_chain(err) {
        if path.is_empty() {
            return "DoubleSlash is still running, so this update cannot replace files it has open.\n\n\
                    Close DoubleSlash and run the update again."
                .to_owned();
        }
        return crate::processes::file_in_use_message(&path);
    }
    format!("{err:#}")
}

fn open_file_from_chain(err: &anyhow::Error) -> Option<String> {
    let mut found = None;
    for cause in err.chain() {
        if let Some(sevenz_rust2::Error::Io(io, path)) = cause.downcast_ref::<sevenz_rust2::Error>()
        {
            if io_error_is_sharing(io) {
                found = Some(path.to_string());
                break;
            }
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io_error_is_sharing(io) && found.is_none() {
                found = Some(String::new());
            }
        }
    }
    found
}

fn chain_is_sharing(err: &anyhow::Error) -> bool {
    open_file_from_chain(err).is_some()
}

/// Sharing violation, lock violation, or a user-mapped section (1224).
pub(crate) fn io_error_is_sharing(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32 | 33 | 1224))
}

/// Access denied is how Windows reports a directory rename while a file inside
/// it is still mapped. It is also a real permission failure, so callers retry
/// and then look at whether a client is still running.
fn replace_is_blocked(err: &std::io::Error) -> bool {
    io_error_is_sharing(err) || err.raw_os_error() == Some(5)
}

/// Copy one repaired file. A mapped destination becomes the same plain message
/// as an in-place extract, instead of a raw OS error.
pub(crate) fn replace_file(src: &Path, dest: &Path, install_dir: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::copy(src, dest) {
        Ok(_) => Ok(()),
        Err(err) if io_error_is_sharing(&err) => {
            bail!("{}", crate::processes::install_in_use_message(install_dir))
        }
        Err(err) => Err(err).with_context(|| format!("Failed to replace {}", dest.display())),
    }
}

fn sibling_path(dir: &Path, suffix: &str) -> PathBuf {
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "install".to_owned());
    let parent = dir.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{name}.{suffix}"))
}

fn clear_path(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("Failed to remove {}", path.display()))?;
    } else if path.exists() {
        fs::remove_file(path).with_context(|| format!("Failed to remove {}", path.display()))?;
    }
    Ok(())
}

fn unique_sibling(dir: &Path, label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    sibling_path(dir, &format!("{label}-{}-{n}", std::process::id()))
}

/// Exclusive lock for one install directory, held across extraction and publication.
///
/// The lock is an open file next to the destination. `LockFileEx` on Windows
/// and `flock` elsewhere own that file for as long as the handle is open, and
/// the kernel drops the lock when the process exits. A crashed installer
/// therefore leaves a file that the next run can lock. The file is not deleted
/// in order to take it: two runs that both saw a stale directory used to each
/// remove the lock the other had just created.
struct InstallLock {
    path: PathBuf,
}

struct HeldInstallLock {
    // Held open so the kernel keeps the exclusive lock until the last guard drops.
    _file: fs::File,
    holders: usize,
}

fn held_install_locks() -> &'static Mutex<HashMap<PathBuf, HeldInstallLock>> {
    use std::sync::OnceLock;
    static HELD: OnceLock<Mutex<HashMap<PathBuf, HeldInstallLock>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

impl InstallLock {
    fn acquire(dest: &Path) -> Result<Self> {
        match Self::try_acquire(dest)? {
            Some(lock) => Ok(lock),
            None => bail!(
                "Another installer is already updating {}. Wait for it to finish and try again.",
                dest.display()
            ),
        }
    }

    /// `Ok(None)` when another live installer holds the lock.
    fn try_acquire(dest: &Path) -> Result<Option<Self>> {
        let path = sibling_path(dest, "lock");
        {
            let mut held = held_install_locks()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(entry) = held.get_mut(&path) {
                entry.holders += 1;
                return Ok(Some(Self { path }));
            }
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // Installers before the handle lock used a directory. Take it over
        // only when its owner is gone. A live directory is left alone.
        if path.is_dir() {
            if legacy_dir_blocks(&path) {
                return Ok(None);
            }
            match fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound || path.is_file() => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to replace the old install lock at {}",
                            path.display()
                        )
                    });
                }
            }
        }
        let Some(file) = try_lock_file(&path)? else {
            return Ok(None);
        };
        let mut held = held_install_locks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(entry) = held.get_mut(&path) {
            // This process already published the lock while we were opening it.
            drop(file);
            entry.holders += 1;
            return Ok(Some(Self { path }));
        }
        held.insert(
            path.clone(),
            HeldInstallLock {
                _file: file,
                holders: 1,
            },
        );
        Ok(Some(Self { path }))
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let mut held = held_install_locks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(entry) = held.get_mut(&self.path) else {
            return;
        };
        entry.holders = entry.holders.saturating_sub(1);
        if entry.holders == 0 {
            // Dropping the file closes the handle. The kernel releases the
            // lock, including when the process exits without running this.
            held.remove(&self.path);
        }
    }
}

/// Lock one byte of `path`, creating the file when it is absent.
///
/// `Ok(None)` means another open handle already holds that byte. The returned
/// file owns the lock until it is closed.
fn try_lock_file(path: &Path) -> Result<Option<fs::File>> {
    let file = open_lock_file(path)?;
    if lock_handle(&file)? {
        Ok(Some(file))
    } else {
        Ok(None)
    }
}

fn open_lock_file(path: &Path) -> Result<fs::File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        // Share read and write so a second installer can open the same file
        // and fail the lock. Do not share delete: removing the path and
        // creating a new file would lock a different object.
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
    };
    #[cfg(not(windows))]
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    file.with_context(|| format!("Failed to open the install lock {}", path.display()))
}

#[cfg(windows)]
fn lock_handle(file: &fs::File) -> Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped = unsafe { std::mem::zeroed::<OVERLAPPED>() };
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    // ERROR_LOCK_VIOLATION: another handle already owns this byte.
    if error.raw_os_error() == Some(33) {
        return Ok(false);
    }
    Err(error).context("Failed to lock the install directory")
}

#[cfg(unix)]
fn lock_handle(file: &fs::File) -> Result<bool> {
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock || matches!(error.raw_os_error(), Some(11 | 35)) {
        return Ok(false);
    }
    Err(error).context("Failed to lock the install directory")
}

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

#[cfg(not(any(windows, unix)))]
fn lock_handle(_file: &fs::File) -> Result<bool> {
    bail!("Install locking is not available on this platform")
}

/// A directory left by an older installer that still owns it.
fn legacy_dir_blocks(path: &Path) -> bool {
    if let Some(owner) = read_lock_owner(path) {
        process_alive(owner)
    } else {
        lock_is_fresh(path)
    }
}

fn read_lock_owner(lock_dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(lock_dir.join("pid")).ok()?;
    text.trim().parse().ok()
}

fn lock_is_fresh(path: &Path) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return true;
    };
    modified
        .elapsed()
        .map(|age| age < std::time::Duration::from_secs(5))
        .unwrap_or(true)
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // Access denied means the process exists and is not ours to open.
                return std::io::Error::last_os_error().raw_os_error() == Some(5);
            }
            CloseHandle(handle);
            true
        }
    }
    #[cfg(unix)]
    {
        unix_process_exists(pid)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(unix)]
fn unix_process_exists(pid: u32) -> bool {
    const ESRCH: i32 = 3;
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if unsafe { kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM means the process exists. Only ESRCH means it does not.
    std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
}

fn recover_marker_path(dest: &Path) -> PathBuf {
    sibling_path(dest, "recover")
}

fn write_recover_marker(dest: &Path, previous: &Path) -> Result<()> {
    let text = previous.to_str().with_context(|| {
        format!(
            "Cannot record the previous install path {}: it is not valid Unicode",
            previous.display()
        )
    })?;
    crate::state::atomic_write(&recover_marker_path(dest), text.as_bytes())
}

fn clear_recover_marker(dest: &Path) -> Result<()> {
    clear_path(&recover_marker_path(dest))
}

fn read_recover_previous(dest: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(recover_marker_path(dest)).ok()?;
    let path = PathBuf::from(text.trim());
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

/// True when the install directory contains a DoubleSlash executable that can be opened.
pub fn install_is_readable(dest: &Path) -> bool {
    crate::state::find_exe(dest).is_some_and(|exe| fs::File::open(exe).is_ok())
}

/// Put the current installation back if a swap exited before the new tree was
/// sealed with a repair manifest.
///
/// Returns `true` when a previous directory was restored. A readable install
/// whose manifest is ready is kept, and the recorded previous directory is
/// removed. A readable install that has no manifest yet is put back from that
/// recorded directory: the new `DoubleSlash.exe` can open before the manifest
/// is written. A missing marker does not replace a readable install, so an
/// older tree that never had a manifest is left alone. A lock held by another
/// live installer leaves the tree alone.
pub fn recover_interrupted_swap(dest: &Path) -> Result<bool> {
    let _lock = match InstallLock::try_acquire(dest)? {
        Some(lock) => lock,
        None => return Ok(false),
    };
    if install_is_readable(dest) {
        if let Some(previous) = read_recover_previous(dest) {
            if !install_manifest_ready(dest) && install_is_readable(&previous) {
                move_previous_into_place(dest, &previous)?;
                let _ = clear_recover_marker(dest);
                return Ok(install_is_readable(dest));
            }
            if install_manifest_ready(dest) {
                let _ = clear_path(&previous);
                let _ = clear_recover_marker(dest);
            }
        }
        return Ok(false);
    }

    let previous = read_recover_previous(dest).unwrap_or_else(|| sibling_path(dest, "previous"));
    if !install_is_readable(&previous) {
        return Ok(false);
    }
    move_previous_into_place(dest, &previous)?;
    let _ = clear_recover_marker(dest);
    Ok(install_is_readable(dest))
}

/// True when `dest/manifest.json` is a readable manifest with at least one file.
///
/// An empty map is not enough for Repair, and a half-written file is not a
/// manifest. The previous directory stays until this is true.
fn install_manifest_ready(dest: &Path) -> bool {
    match crate::manifest::read_manifest(&dest.join("manifest.json")) {
        Ok(Some(manifest)) => !manifest.files.is_empty(),
        _ => false,
    }
}

/// Move `previous` onto `dest`. A dest that is already there is moved aside
/// first and put back if the restore rename fails.
fn move_previous_into_place(dest: &Path, previous: &Path) -> Result<()> {
    if dest.exists() {
        let aside = unique_sibling(dest, "aside");
        fs::rename(dest, &aside).with_context(|| {
            format!(
                "Failed to move {} aside so the previous install can be restored",
                dest.display()
            )
        })?;
        if let Err(err) = fs::rename(previous, dest) {
            if let Err(restore_err) = fs::rename(&aside, dest) {
                bail!(
                    "Could not restore {} from {} ({err}), and the current directory is at {} and could not be put back ({restore_err}).",
                    dest.display(),
                    previous.display(),
                    aside.display()
                );
            }
            return Err(err).context(format!(
                "Failed to restore the previous install from {}",
                previous.display()
            ));
        }
        let _ = clear_path(&aside);
    } else {
        fs::rename(previous, dest).with_context(|| {
            format!(
                "Failed to restore the previous install from {}",
                previous.display()
            )
        })?;
    }
    Ok(())
}

/// Restore the current version directory when a previous swap did not finish.
/// A missing or unreadable state file is left for the caller that needs it.
pub fn restore_current_install(base_dir: &Path) -> Result<()> {
    let st = match crate::state::read_state(base_dir) {
        Ok(st) => st,
        Err(_) => return Ok(()),
    };
    let mut dirs = Vec::new();
    if let Some(path) = st.current_path() {
        dirs.push(path.to_path_buf());
    }
    if !st.current_version.is_empty() {
        let version_dir = crate::state::version_dir(base_dir, &st.current_version);
        if !dirs.iter().any(|dir| dir == &version_dir) {
            dirs.push(version_dir);
        }
    }
    for dir in dirs {
        recover_interrupted_swap(&dir)?;
    }
    Ok(())
}

/// Publish `staging` as `dest`.
///
/// `Ok(None)` is a first install. `Ok(Some(previous))` is a replacement whose
/// previous directory and recover marker are still in place. The caller writes
/// `manifest.json` and only then removes that directory.
fn commit_staging(
    staging: &Path,
    dest: &Path,
    status: &mut impl FnMut(&str),
) -> Result<Option<PathBuf>> {
    if !dest.exists() {
        fs::rename(staging, dest)
            .with_context(|| format!("Failed to move the update into {}", dest.display()))?;
        return Ok(None);
    }

    let previous = begin_directory_swap(dest, status)?;
    if let Err(err) = fs::rename(staging, dest) {
        let restored = fs::rename(&previous, dest);
        let _ = clear_path(staging);
        if let Err(restore_err) = restored {
            bail!(
                "The update could not move into {} ({err}). The previous install is at {} and could not be restored ({restore_err}).",
                dest.display(),
                previous.display()
            );
        }
        if install_is_readable(dest) {
            let _ = clear_recover_marker(dest);
        }
        return Err(err).context(format!("Failed to move the update into {}", dest.display()));
    }
    Ok(Some(previous))
}

/// Write the repair manifest and commit install state before dropping the previous directory.
///
/// The manifest is read back before the previous directory is removed. A manifest
/// or state commit failure puts `previous` back and keeps the recover marker
/// until that restore succeeds.
fn seal_replaced_install(
    dest: &Path,
    files: &HashMap<String, String>,
    previous: Option<&Path>,
    commit_state: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let manifest_path = dest.join("manifest.json");
    let commit = || {
        crate::manifest::write_manifest(dest, files, &manifest_path)?;
        if !install_manifest_ready(dest) {
            bail!(
                "The repair manifest was not written to {}",
                manifest_path.display()
            );
        }
        commit_state()
    };
    let Err(error) = commit() else {
        let _ = clear_recover_marker(dest);
        if let Some(previous) = previous {
            let _ = clear_path(previous);
        }
        return Ok(());
    };
    if let Some(previous) = previous {
        if install_is_readable(previous) {
            if let Err(restore_err) = move_previous_into_place(dest, previous) {
                return Err(restore_err)
                    .context(error)
                    .context("Publication failed, and the previous install could not be restored");
            }
            let _ = clear_recover_marker(dest);
        }
    } else {
        let _ = clear_path(dest);
    }
    Err(error)
}

/// Record `previous`, then move the live directory there.
///
/// The marker is written before the live directory moves. It stays until the
/// new tree's repair manifest is on disk. If the process exits before that,
/// [`recover_interrupted_swap`] still knows where the previous installation is.
fn begin_directory_swap(dest: &Path, status: &mut impl FnMut(&str)) -> Result<PathBuf> {
    let previous = unused_previous(dest);
    write_recover_marker(dest, &previous)?;
    move_aside(dest, &previous, status)?;
    Ok(previous)
}

fn unused_previous(dest: &Path) -> PathBuf {
    let candidates = [
        sibling_path(dest, "previous"),
        sibling_path(dest, &format!("previous-{}", std::process::id())),
    ];
    for candidate in candidates {
        if !candidate.exists() {
            return candidate;
        }
        if clear_path(&candidate).is_ok() {
            return candidate;
        }
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    sibling_path(dest, &format!("previous-{}-{millis}", std::process::id()))
}

fn move_aside(dest: &Path, previous: &Path, status: &mut impl FnMut(&str)) -> Result<()> {
    let mut closed = false;
    let mut last_error = None;
    for attempt in 0..6 {
        match fs::rename(dest, previous) {
            Ok(()) => return Ok(()),
            Err(err) if replace_is_blocked(&err) => {
                // `ensure` waits until the processes exit. Call it when one is
                // still there, then give the kernel a moment to drop the mapping.
                if !closed || crate::processes::install_dir_busy(dest) {
                    status(if closed {
                        "Waiting for DoubleSlash to finish closing\u{2026}"
                    } else {
                        "Closing DoubleSlash so the update can replace files it has open\u{2026}"
                    });
                    crate::processes::ensure_install_dir_writable(dest)?;
                    closed = true;
                } else {
                    status("Waiting for DoubleSlash to finish closing\u{2026}");
                }
                std::thread::sleep(std::time::Duration::from_millis(200 + attempt * 150));
                last_error = Some(err);
            }
            Err(err) => {
                return Err(err).context(format!(
                    "Failed to move the current install aside ({})",
                    dest.display()
                ));
            }
        }
    }

    if crate::processes::install_dir_busy(dest)
        || last_error.as_ref().is_some_and(io_error_is_sharing)
    {
        bail!("{}", crate::processes::install_in_use_message(dest));
    }
    match last_error {
        Some(err) => Err(err).context(format!("The update could not replace {}", dest.display())),
        None => bail!("{}", crate::processes::install_in_use_message(dest)),
    }
}

/// Count files that will be hashed (excludes manifest.json).
fn count_extractable_files(dir: &Path) -> Result<usize> {
    let mut count = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            count += count_extractable_files(&path)?;
        } else if path.is_file() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if name != "manifest.json" {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn collect_files_with_progress<F>(
    base: &Path,
    dir: &Path,
    files: &mut HashMap<String, String>,
    total: usize,
    progress_fn: &F,
) -> Result<()>
where
    F: Fn(usize, usize),
{
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_with_progress(base, &path, files, total, progress_fn)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            if rel == "manifest.json" {
                continue;
            }

            let hash = hash_file(&path)?;
            files.insert(rel, hash);
            progress_fn(files.len(), total);
        }
    }
    Ok(())
}

// ── Repair: verify installed files against manifest ─────────────────────

/// Result of verifying the install directory against the manifest.
#[derive(Debug, Default)]
pub struct RepairReport {
    /// Files whose SHA-256 no longer matches the manifest.
    pub changed: Vec<String>,
    /// Files listed in the manifest but missing from disk.
    pub missing: Vec<String>,
    /// Total files checked.
    pub checked: usize,
}

impl RepairReport {
    /// Returns `true` if the installation is intact.
    pub fn is_ok(&self) -> bool {
        self.changed.is_empty() && self.missing.is_empty()
    }

    /// Number of files that need to be replaced.
    pub fn damaged_count(&self) -> usize {
        self.changed.len() + self.missing.len()
    }
}

/// Walk an installed version directory and compare every file against
/// the manifest.  Returns a [`RepairReport`] listing changed/missing files.
///
/// `progress_fn` receives `(files_checked, total_files)`.
pub fn verify_install<F>(
    install_dir: &Path,
    manifest: &std::collections::HashMap<String, String>,
    progress_fn: F,
) -> Result<RepairReport>
where
    F: Fn(usize, usize),
{
    let total = manifest.len();
    let mut report = RepairReport::default();

    for (i, (rel_path, expected_hash)) in manifest.iter().enumerate() {
        let file_path = install_dir.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));

        if !file_path.exists() {
            report.missing.push(rel_path.clone());
        } else {
            let actual = hash_file(&file_path)?;
            if actual != *expected_hash {
                report.changed.push(rel_path.clone());
            }
        }

        report.checked = i + 1;
        progress_fn(report.checked, total);
    }

    Ok(report)
}

/// Replace `damaged` files from `archive` only when each one hashes to the
/// installed manifest. A missing or different archive entry copies nothing and
/// returns an error. Success requires the manifest to verify and the install
/// to be launchable.
pub fn repair_from_archive<F>(
    archive: &Path,
    install_dir: &Path,
    manifest: &HashMap<String, String>,
    damaged: &[String],
    progress: F,
) -> Result<usize>
where
    F: FnMut(usize, usize),
{
    let _lock = InstallLock::acquire(install_dir)?;
    let staging = std::env::temp_dir().join(format!(
        "doubleslash_repair_{}-{}",
        std::process::id(),
        unique_nonce()
    ));
    let result = (|| -> Result<usize> {
        let extracted = extract_7z(archive, &staging)?;
        apply_repair(
            install_dir,
            &staging,
            &extracted,
            manifest,
            damaged,
            progress,
        )
    })();
    let _ = clear_path(&staging);
    result
}

fn unique_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn apply_repair<F>(
    install_dir: &Path,
    source_dir: &Path,
    extracted: &HashMap<String, String>,
    manifest: &HashMap<String, String>,
    damaged: &[String],
    mut progress: F,
) -> Result<usize>
where
    F: FnMut(usize, usize),
{
    ensure_archive_matches_manifest(extracted, manifest, damaged)?;
    let total = damaged.len();
    for (index, rel) in damaged.iter().enumerate() {
        let src = manifest_disk_path(source_dir, rel);
        let dest = manifest_disk_path(install_dir, rel);
        replace_file(&src, &dest, install_dir)?;
        progress(index + 1, total);
    }
    confirm_repair(install_dir, manifest, total)
}

/// Repair from an already extracted tree.
#[cfg(test)]
fn repair_from_tree<F>(
    install_dir: &Path,
    source_dir: &Path,
    manifest: &HashMap<String, String>,
    damaged: &[String],
    progress: F,
) -> Result<usize>
where
    F: FnMut(usize, usize),
{
    let _lock = InstallLock::acquire(install_dir)?;
    let mut extracted = HashMap::new();
    collect_files(source_dir, source_dir, &mut extracted)?;
    apply_repair(
        install_dir,
        source_dir,
        &extracted,
        manifest,
        damaged,
        progress,
    )
}

fn ensure_archive_matches_manifest(
    extracted: &HashMap<String, String>,
    manifest: &HashMap<String, String>,
    damaged: &[String],
) -> Result<()> {
    let mut problems = Vec::new();
    for rel in damaged {
        if !entry_name_is_safe(rel) {
            problems.push(format!("{rel}: refusing an unsafe manifest path"));
            continue;
        }
        let Some(expected) = manifest.get(rel) else {
            problems.push(format!("{rel}: not listed in the installed manifest"));
            continue;
        };
        match extracted.get(rel) {
            None => problems.push(format!("{rel}: missing from the repair archive")),
            Some(actual) if actual == expected => {}
            Some(actual) => problems.push(format!(
                "{rel}: archive hash {actual} does not match the installed manifest ({expected})"
            )),
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let extra = problems.len().saturating_sub(12);
    if extra > 0 {
        problems.truncate(12);
        problems.push(format!("and {extra} more"));
    }
    bail!(
        "Repair archive does not match the installed version. No files were changed.\n{}",
        problems.join("\n")
    )
}

fn manifest_disk_path(root: &Path, rel: &str) -> PathBuf {
    root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
}

fn confirm_repair(
    install_dir: &Path,
    manifest: &HashMap<String, String>,
    copied: usize,
) -> Result<usize> {
    let report = verify_install(install_dir, manifest, |_, _| {})?;
    if !report.is_ok() {
        bail!(
            "Repair copied {copied} file(s), but {} are still damaged ({} changed, {} missing). The installation was not repaired.",
            report.damaged_count(),
            report.changed.len(),
            report.missing.len()
        );
    }
    if !install_is_readable(install_dir) {
        bail!(
            "Repair copied {copied} file(s), but DoubleSlash cannot be launched from {}. The installation was not repaired.",
            install_dir.display()
        );
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_a_previous_version_respects_the_root_lock_and_keeps_its_bundle() {
        let work = tempfile::tempdir().expect("isolated installation");
        let base = work.path().join("install");
        let dest = crate::state::version_dir(&base, "1.0.0");
        let mut recorded = crate::state::InstallState::empty();
        recorded.add_version("1.0.0", &dest);
        recorded.add_version("2.0.0", &crate::state::version_dir(&base, "2.0.0"));
        crate::state::write_state(&base, &recorded).expect("initial state");

        let archive = work.path().join("bundle.7z");
        pack_bundle(&work.path().join("src"), b"installed-client", &archive);
        let lock = try_lock_file(&base.join("install.lock"))
            .expect("open root lock")
            .expect("take root lock");
        let install = || publish_install(&base, &archive, "1.0.0", false, None, |_, _| {}, |_| {});
        assert!(install().is_err());
        assert!(!dest.exists());
        drop(lock);

        let (state, _) = install().expect("publish the older version");
        assert_eq!(state.current_path(), Some(dest.as_path()));
        assert_eq!(read_client_exe(&dest), b"installed-client");
        let restored = crate::state::read_state(&base).expect("published state");
        assert_eq!(restored.current_path(), Some(dest.as_path()));
        assert!(install_manifest_ready(&dest));
    }

    #[test]
    fn a_failed_state_commit_keeps_the_previous_nightly_bundle() {
        let work = tempfile::tempdir().expect("isolated installation");
        let base = work.path().join("install");
        let dest = crate::state::version_dir(&base, "nightly");
        let old = work.path().join("old.7z");
        let new = work.path().join("new.7z");
        pack_bundle(&work.path().join("old-src"), b"old-client", &old);
        pack_bundle(&work.path().join("new-src"), b"new-client", &new);
        let publish = |archive: &Path, hash: &str| {
            publish_install(
                &base,
                archive,
                "nightly",
                true,
                Some(hash.to_owned()),
                |_, _| {},
                |_| {},
            )
        };
        publish(&old, "old-package").expect("initial publication");
        fs::create_dir(base.join("current_version.json.tmp")).expect("unwritable state temp path");

        assert!(publish(&new, "new-package").is_err());
        assert_eq!(read_client_exe(&dest), b"old-client");
        assert!(install_manifest_ready(&dest));
        let recorded = crate::state::read_state(&base).expect("last committed state");
        assert_eq!(recorded.archive_sha256, "old-package");
    }
    use std::collections::HashMap;
    use tempfile::TempDir;

    // ── RepairReport ────────────────────────────────────────────────────────

    #[test]
    fn repair_report_default_is_ok() {
        let r = RepairReport::default();
        assert!(r.is_ok());
        assert_eq!(r.damaged_count(), 0);
        assert_eq!(r.checked, 0);
    }

    #[test]
    fn repair_report_with_changed_is_not_ok() {
        let r = RepairReport {
            changed: vec!["bin/app.exe".into()],
            missing: vec![],
            checked: 1,
        };
        assert!(!r.is_ok());
        assert_eq!(r.damaged_count(), 1);
    }

    #[test]
    fn repair_report_with_missing_is_not_ok() {
        let r = RepairReport {
            changed: vec![],
            missing: vec!["lib/foo.dll".into()],
            checked: 1,
        };
        assert!(!r.is_ok());
        assert_eq!(r.damaged_count(), 1);
    }

    #[test]
    fn repair_report_damaged_count_sums_changed_and_missing() {
        let r = RepairReport {
            changed: vec!["a".into(), "b".into()],
            missing: vec!["c".into()],
            checked: 3,
        };
        assert_eq!(r.damaged_count(), 3);
        assert!(!r.is_ok());
    }

    // ── hash_file ───────────────────────────────────────────────────────────

    #[test]
    fn hash_file_produces_correct_sha256() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.bin");
        fs::write(&path, b"hello world").unwrap();
        let got = hash_file(&path).unwrap();
        // Round-trip: re-hash the same bytes and verify they match.
        assert_eq!(got.len(), 64, "SHA-256 hex must be 64 chars");
        assert!(got.chars().all(|c| c.is_ascii_hexdigit()));
        // Also verify a second call returns the same digest.
        assert_eq!(hash_file(&path).unwrap(), got);
    }

    #[test]
    fn hash_file_empty_file_has_64_char_hex_digest() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("empty.bin");
        fs::write(&path, b"").unwrap();
        let got = hash_file(&path).unwrap();
        assert_eq!(got.len(), 64);
        assert!(got.chars().all(|c| c.is_ascii_hexdigit()));
        // Different from non-empty file
        let path2 = tmp.path().join("nonempty.bin");
        fs::write(&path2, b"x").unwrap();
        assert_ne!(got, hash_file(&path2).unwrap());
    }

    // ── verify_hash ─────────────────────────────────────────────────────────

    #[test]
    fn verify_hash_returns_true_for_correct_hash() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("file.txt");
        fs::write(&path, b"hello world").unwrap();
        // Compute the actual hash, then verify it matches.
        let actual = hash_file(&path).unwrap();
        assert!(verify_hash(&path, &actual).unwrap());
    }

    #[test]
    fn verify_hash_returns_false_for_wrong_hash() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("file.txt");
        fs::write(&path, b"hello world").unwrap();
        assert!(!verify_hash(&path, "deadbeef").unwrap());
    }

    // ── verify_install ──────────────────────────────────────────────────────

    #[test]
    fn verify_install_empty_manifest_is_ok() {
        let tmp = TempDir::new().unwrap();
        let manifest = HashMap::new();
        let report = verify_install(tmp.path(), &manifest, |_, _| {}).unwrap();
        assert!(report.is_ok());
        assert_eq!(report.checked, 0);
    }

    #[test]
    fn verify_install_reports_clean_when_files_match() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("app.exe");
        fs::write(&path, b"binary data").unwrap();
        let hash = hash_file(&path).unwrap();
        let mut manifest = HashMap::new();
        manifest.insert("app.exe".into(), hash);
        let report = verify_install(tmp.path(), &manifest, |_, _| {}).unwrap();
        assert!(report.is_ok());
        assert_eq!(report.checked, 1);
    }

    #[test]
    fn verify_install_detects_missing_file() {
        let tmp = TempDir::new().unwrap();
        let mut manifest = HashMap::new();
        manifest.insert("missing.exe".into(), "abc123".into());
        let report = verify_install(tmp.path(), &manifest, |_, _| {}).unwrap();
        assert!(!report.is_ok());
        assert!(report.missing.contains(&"missing.exe".to_string()));
    }

    #[test]
    fn verify_install_detects_tampered_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("app.exe");
        fs::write(&path, b"original").unwrap();
        let original_hash = hash_file(&path).unwrap();
        // Tamper the file
        fs::write(&path, b"tampered").unwrap();
        let mut manifest = HashMap::new();
        manifest.insert("app.exe".into(), original_hash);
        let report = verify_install(tmp.path(), &manifest, |_, _| {}).unwrap();
        assert!(!report.is_ok());
        assert!(report.changed.contains(&"app.exe".to_string()));
    }

    #[test]
    fn verify_install_progress_callback_receives_expected_counts() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.exe"), b"a").unwrap();
        fs::write(tmp.path().join("b.exe"), b"b").unwrap();
        let h_a = hash_file(&tmp.path().join("a.exe")).unwrap();
        let h_b = hash_file(&tmp.path().join("b.exe")).unwrap();
        let mut manifest = HashMap::new();
        manifest.insert("a.exe".into(), h_a);
        manifest.insert("b.exe".into(), h_b);
        let call_count = std::cell::Cell::new(0usize);
        let last_total = std::cell::Cell::new(0usize);
        verify_install(tmp.path(), &manifest, |_done, total| {
            call_count.set(call_count.get() + 1);
            last_total.set(total);
        })
        .unwrap();
        assert_eq!(call_count.get(), 2);
        assert_eq!(last_total.get(), 2);
    }

    // ── bundle layout helpers ───────────────────────────────────────────────

    #[test]
    fn bundle_root_prefers_nested_doubleslash_folder_from_flat_root() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("DoubleSlash");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("DoubleSlash.exe"), b"x").unwrap();
        assert_eq!(bundle_root(tmp.path()), nested);
    }

    #[test]
    fn bundle_root_prefers_nested_doubleslash_folder() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("DoubleSlash");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("DoubleSlash.exe"), b"x").unwrap();
        assert_eq!(bundle_root(tmp.path()), nested);
    }

    #[test]
    fn bundle_root_falls_back_to_install_dir() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("DoubleSlash.exe"), b"x").unwrap();
        assert_eq!(bundle_root(tmp.path()), tmp.path());
    }

    #[test]
    fn validate_bundle_layout_requires_qt_runtime_folders() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("DoubleSlash");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("DoubleSlash.exe"), b"x").unwrap();
        fs::create_dir_all(root.join("platforms")).unwrap();
        fs::create_dir_all(root.join("qml")).unwrap();
        assert!(validate_bundle_layout(tmp.path()).is_err());
    }

    #[test]
    fn validate_bundle_layout_accepts_complete_flat_bundle() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("DoubleSlash.exe"), b"x").unwrap();
        for folder in [
            "platforms",
            "qml",
            "imageformats",
            "generic",
            "iconengines",
            "networkinformation",
            "qmltooling",
            "styles",
            "tls",
        ] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        validate_bundle_layout(tmp.path()).expect("complete bundle should validate");
    }

    #[test]
    fn extract_7z_round_trips_non_solid_bundle() {
        use sevenz_rust2::ArchiveWriter;
        use std::fs::File;
        use std::io::BufWriter;

        let src = TempDir::new().unwrap();
        let bundle = src.path().join("DoubleSlash");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join("DoubleSlash.exe"), b"stub").unwrap();
        for folder in [
            "platforms",
            "qml",
            "imageformats",
            "generic",
            "iconengines",
            "networkinformation",
            "qmltooling",
            "styles",
            "tls",
        ] {
            let dir = bundle.join(folder);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("placeholder.txt"), b"x").unwrap();
        }

        let archive = src.path().join("bundle.7z");
        let file = File::create(&archive).unwrap();
        let mut writer = ArchiveWriter::new(BufWriter::new(file)).unwrap();
        writer
            .push_source_path_non_solid(&bundle, |_| true)
            .unwrap();
        writer.finish().unwrap();

        let dest = TempDir::new().unwrap();
        let hashes = extract_7z(&archive, dest.path()).expect("non-solid archive should extract");
        assert!(
            hashes.keys().any(|path| path.ends_with("DoubleSlash.exe")),
            "expected DoubleSlash.exe in extracted hashes, got: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
        assert!(
            hashes
                .keys()
                .any(|path| path.contains("platforms/") && path.ends_with("placeholder.txt")),
            "expected platforms/placeholder.txt in extracted hashes, got: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
        validate_bundle_layout(dest.path()).expect("extracted bundle should be complete");
    }

    /// Entry names that must never reach a write. Both shapes matter:
    /// `..` walks out of the destination, and an absolute name makes
    /// `dest.join(name)` discard the destination altogether and write wherever
    /// the archive says.
    ///
    /// **Every case here must be refused on every host.** The Windows-shaped
    /// entries are the reason: an earlier version of this guard delegated to
    /// `std::path`, which recognises a `C:` drive prefix only when compiled for
    /// Windows — so `C:\Windows\System32\evil.dll` was rejected locally and
    /// accepted on Linux CI, where this test caught it. The verdict is a
    /// property of the archive, not of the machine reading it.
    #[test]
    fn traversal_entry_names_are_refused() {
        for name in [
            "../escaped.txt",
            "../../escaped.txt",
            "DoubleSlash/../../escaped.txt",
            r"..\escaped.txt",
            r"DoubleSlash\..\..\escaped.txt",
            "/etc/cron.d/pwned",
            // Drive-absolute and drive-*relative*; both discard the
            // destination on Windows and neither is a `Path` prefix on Unix.
            r"C:\Windows\System32\evil.dll",
            "C:/Windows/System32/evil.dll",
            r"C:evil.dll",
            r"z:\evil.dll",
            // UNC, which normalizes to a leading `//`.
            r"\\server\share\evil.dll",
            "",
        ] {
            assert!(
                !entry_name_is_safe(name),
                "{name:?} escapes the destination and must be refused"
            );
        }
    }

    #[test]
    fn ordinary_entry_names_are_accepted() {
        for name in [
            "DoubleSlash.exe",
            "DoubleSlash.exe",
            "DoubleSlash/DoubleSlash.exe",
            "DoubleSlash/DoubleSlash.exe",
            "DoubleSlash/platforms/qwindows.dll",
            r"DoubleSlash\platforms\qwindows.dll",
            "a.b.c/d-e_f/g.h",
            // A curdir component cannot escape, and some writers emit it.
            "./DoubleSlash.exe",
            "./DoubleSlash.exe",
            "DoubleSlash/./platforms/qwindows.dll",
        ] {
            assert!(entry_name_is_safe(name), "{name:?} is a normal entry");
        }
    }

    /// The end-to-end version of the above, against a real archive built to
    /// escape: RUSTSEC-2026-0245 is an arbitrary *file write*, so the property
    /// that matters is that nothing lands outside the destination — not merely
    /// that the call returns an error.
    #[test]
    fn a_traversal_archive_writes_nothing_outside_the_destination() {
        use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
        use std::fs::File;
        use std::io::BufWriter;

        let src = TempDir::new().unwrap();
        let archive = src.path().join("evil.7z");
        {
            let file = File::create(&archive).unwrap();
            let mut writer = ArchiveWriter::new(BufWriter::new(file)).unwrap();
            // The name is what carries the attack; the payload is irrelevant.
            let entry = ArchiveEntry {
                name: "../escaped.txt".to_owned(),
                has_stream: true,
                ..Default::default()
            };
            writer
                .push_archive_entry(entry, Some(&b"pwned"[..]))
                .unwrap();
            writer.finish().unwrap();
        }

        // `dest` is nested so there is a real directory above it to escape into,
        // and so the check is "did anything appear up there", not "did the call
        // fail".
        let outer = TempDir::new().unwrap();
        let dest = outer.path().join("install");
        fs::create_dir_all(&dest).unwrap();

        let err = extract_7z(&archive, &dest).expect_err("a traversal archive must be refused");

        // Asserted *first*, and deliberately: this is the vulnerability. Without
        // the guard the call still returns an error — `validate_bundle_layout`
        // rejects the archive for having no `DoubleSlash.exe` — so a test that led
        // with the error message would pass while the file sat outside the
        // destination. Checking the filesystem is what makes this a regression
        // test for RUSTSEC-2026-0245 rather than for an error string.
        assert!(
            !outer.path().join("escaped.txt").exists(),
            "the archive escaped the destination directory"
        );
        // Matched loosely on purpose: either layer may be the one that refuses
        // — the decoder's own `safe_join` (0.21+) or `entry_name_is_safe` here
        // — and they word it differently. Pinning the exact text would make
        // this a test of which layer fired rather than of the refusal.
        let text = format!("{err:#}").to_lowercase();
        assert!(
            text.contains("escape"),
            "expected a traversal refusal, got: {err:#}"
        );
    }

    #[test]
    fn a_mapped_file_error_is_explained_without_the_os_dump() {
        let io = std::io::Error::from_raw_os_error(1224);
        let decoded = sevenz_rust2::Error::Io(
            io,
            r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\resources\icudtl.dat"
                .into(),
        );
        let err = anyhow::Error::from(decoded)
            .context("Failed to extract archive: DoubleSlash-nightly-win64.7z")
            .context("Failed to extract: DoubleSlash-nightly-win64.7z");

        let message = user_message(&err);
        assert!(message.contains("Close DoubleSlash"));
        assert!(message.contains("icudtl.dat"));
        assert!(
            !message.contains("Uncategorized"),
            "the raw decoder error leaked into the UI: {message}"
        );
        assert!(!message.contains("code: 1224"), "{message}");
    }

    #[test]
    fn an_ordinary_extract_error_keeps_its_detail() {
        let err = anyhow::anyhow!("Extraction incomplete: missing bundle folders: qml");
        let message = user_message(&err);
        assert!(message.contains("missing bundle folders"));
    }

    #[test]
    fn replacing_an_install_swaps_the_new_bundle_and_drops_stale_files() {
        let work = TempDir::new().unwrap();
        let old_archive = work.path().join("old.7z");
        let new_archive = work.path().join("new.7z");
        pack_bundle(&work.path().join("old-src"), b"old-client", &old_archive);
        pack_bundle(&work.path().join("new-src"), b"new-client", &new_archive);

        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_nightly");
        extract_replacing(&old_archive, &dest, |_, _| {}, |_| {}, || Ok(()))
            .expect("first install");
        fs::write(dest.join("stale-marker.txt"), b"leftover").unwrap();

        extract_replacing(&new_archive, &dest, |_, _| {}, |_| {}, || Ok(()))
            .expect("replace install");

        assert_eq!(read_client_exe(&dest), b"new-client");
        assert!(
            !dest.join("stale-marker.txt").exists(),
            "a replaced install must not keep files from the previous tree"
        );
        let manifest = crate::manifest::read_manifest(&dest.join("manifest.json"))
            .expect("manifest reads")
            .expect("a replaced install keeps a repair manifest");
        assert!(
            manifest
                .files
                .keys()
                .any(|path| path.ends_with("DoubleSlash.exe")),
            "the manifest must name the installed executable"
        );
        assert!(!root.path().join("doubleslash_nightly.incoming").exists());
        assert!(!root.path().join("doubleslash_nightly.previous").exists());
        assert!(!root.path().join("doubleslash_nightly.recover").exists());
        assert!(
            root.path().join("doubleslash_nightly.lock").is_file(),
            "the update lock stays as a file the next run can lock"
        );
        let leftovers: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| {
                let text = name.to_string_lossy();
                text.contains("incoming") || text.contains(".recover")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "staging files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn install_lock_is_held_by_the_open_file_and_released_on_drop() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        fs::create_dir_all(&dest).unwrap();
        let lock_path = sibling_path(&dest, "lock");

        let outer = InstallLock::acquire(&dest).unwrap();
        let inner = InstallLock::try_acquire(&dest)
            .unwrap()
            .expect("the holding process can re-enter its own lock");
        assert!(
            try_lock_file(&lock_path).unwrap().is_none(),
            "a second handle must not acquire the byte the open file owns"
        );
        #[cfg(windows)]
        {
            let err = fs::remove_file(&lock_path).expect_err("held lock file was deleted");
            assert!(
                io_error_is_sharing(&err),
                "deleting the lock file must fail while the handle is open: {err}"
            );
        }
        drop(outer);
        assert!(
            try_lock_file(&lock_path).unwrap().is_none(),
            "the re-entered guard keeps the lock after the outer guard drops"
        );
        drop(inner);
        assert!(
            lock_path.is_file(),
            "dropping the lock leaves the file behind"
        );
        let released = try_lock_file(&lock_path)
            .unwrap()
            .expect("closing the last handle releases the lock");
        drop(released);

        fs::remove_file(&lock_path).unwrap();
        fs::create_dir_all(&lock_path).unwrap();
        fs::write(lock_path.join("pid"), "0").unwrap();
        let stolen = InstallLock::acquire(&dest).unwrap();
        assert!(
            lock_path.is_file(),
            "a dead directory lock becomes the file lock"
        );
        assert!(try_lock_file(&lock_path).unwrap().is_none());
        drop(stolen);

        fs::remove_file(&lock_path).unwrap();
        fs::create_dir_all(&lock_path).unwrap();
        let other = if cfg!(windows) { 4u32 } else { 1u32 };
        fs::write(lock_path.join("pid"), other.to_string()).unwrap();
        let err = match InstallLock::acquire(&dest) {
            Ok(_) => panic!("a live directory lock must block the new installer"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("Another installer"), "{err:#}");
        assert!(lock_path.is_dir());
        assert_eq!(
            fs::read_to_string(lock_path.join("pid")).unwrap(),
            other.to_string()
        );
    }

    #[test]
    fn two_handles_cannot_both_lock_the_install_file() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        fs::create_dir_all(&dest).unwrap();
        let lock_path = sibling_path(&dest, "lock");
        let (first, second) = std::thread::scope(|scope| {
            let left = scope.spawn(|| try_lock_file(&lock_path));
            let right = scope.spawn(|| try_lock_file(&lock_path));
            (
                left.join().unwrap().unwrap(),
                right.join().unwrap().unwrap(),
            )
        });
        let wins = u8::from(first.is_some()) + u8::from(second.is_some());
        assert_eq!(wins, 1, "exactly one open handle owns the install lock");
    }

    #[test]
    fn a_swap_that_stops_before_publish_is_restored() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("DoubleSlash.exe"), b"old-client").unwrap();

        let lock = InstallLock::acquire(&dest).unwrap();
        let previous = begin_directory_swap(&dest, &mut |_| {}).unwrap();
        assert!(!dest.exists());
        assert_eq!(
            fs::read(previous.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
        assert!(recover_marker_path(&dest).is_file());
        // Process exit closes the handle. The lock file stays, and the next run can lock it.
        drop(lock);
        assert!(sibling_path(&dest, "lock").is_file());

        assert!(recover_interrupted_swap(&dest).unwrap());
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
        assert!(!recover_marker_path(&dest).exists());
        assert!(!previous.exists());
        assert!(sibling_path(&dest, "lock").is_file());
    }

    #[test]
    fn a_readable_install_is_not_replaced_by_the_previous_tree() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("DoubleSlash.exe"), b"new-client").unwrap();
        let mut files = HashMap::new();
        files.insert("DoubleSlash.exe".into(), "new-hash".into());
        crate::manifest::write_manifest(&dest, &files, &dest.join("manifest.json")).unwrap();
        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();
        write_recover_marker(&dest, &previous).unwrap();

        assert!(!recover_interrupted_swap(&dest).unwrap());
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"new-client"
        );
        assert!(!previous.exists());
        assert!(!recover_marker_path(&dest).exists());
    }

    #[test]
    fn a_published_tree_without_a_manifest_is_restored() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_nightly");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("DoubleSlash.exe"), b"new-client").unwrap();

        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();
        let mut files = HashMap::new();
        files.insert("DoubleSlash.exe".into(), "old-hash".into());
        crate::manifest::write_manifest(&previous, &files, &previous.join("manifest.json"))
            .unwrap();
        write_recover_marker(&dest, &previous).unwrap();

        assert!(recover_interrupted_swap(&dest).unwrap());
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
        assert!(dest.join("manifest.json").is_file());
        assert!(!recover_marker_path(&dest).exists());
        assert!(!previous.exists());
    }

    #[test]
    fn a_readable_install_without_a_marker_keeps_a_stray_previous_tree() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("DoubleSlash.exe"), b"current-client").unwrap();
        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();

        assert!(!recover_interrupted_swap(&dest).unwrap());
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"current-client"
        );
        assert_eq!(
            fs::read(previous.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
    }

    #[test]
    fn a_failed_manifest_write_restores_the_previous_tree() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_nightly");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("DoubleSlash.exe"), b"new-client").unwrap();
        // A directory where the manifest file must go makes the atomic replace fail.
        fs::create_dir_all(dest.join("manifest.json")).unwrap();

        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();
        let mut files = HashMap::new();
        files.insert("DoubleSlash.exe".into(), "old-hash".into());
        crate::manifest::write_manifest(&previous, &files, &previous.join("manifest.json"))
            .unwrap();
        write_recover_marker(&dest, &previous).unwrap();

        let err = seal_replaced_install(&dest, &files, Some(&previous), || Ok(())).unwrap_err();
        assert!(
            format!("{err:#}").to_lowercase().contains("manifest"),
            "{err:#}"
        );
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
        assert!(dest.join("manifest.json").is_file());
        assert!(!recover_marker_path(&dest).exists());
        assert!(!previous.exists());
    }

    #[test]
    fn a_missing_install_is_restored_from_previous_without_a_marker() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();

        assert!(recover_interrupted_swap(&dest).unwrap());
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
    }

    #[test]
    fn an_unreadable_install_is_replaced_by_the_previous_tree() {
        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        fs::create_dir_all(&dest).unwrap();
        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();
        write_recover_marker(&dest, &previous).unwrap();

        assert!(recover_interrupted_swap(&dest).unwrap());
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
        assert!(!recover_marker_path(&dest).exists());
    }

    #[test]
    fn repair_restores_a_file_only_when_the_archive_hash_matches() {
        let work = TempDir::new().unwrap();
        let archive = work.path().join("app.7z");
        pack_bundle(&work.path().join("src"), b"original-client", &archive);

        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        let extracted = extract_replacing(&archive, &dest, |_, _| {}, |_| {}, || Ok(())).unwrap();
        let exe_rel = extracted
            .keys()
            .find(|path| path.ends_with("DoubleSlash.exe"))
            .unwrap()
            .clone();
        let exe = dest.join(exe_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        fs::write(&exe, b"tampered").unwrap();

        let restored =
            repair_from_archive(&archive, &dest, &extracted, &[exe_rel], |_, _| {}).unwrap();
        assert_eq!(restored, 1);
        assert_eq!(fs::read(&exe).unwrap(), b"original-client");
    }

    #[test]
    fn repair_copies_nothing_when_the_archive_is_a_different_version() {
        let work = TempDir::new().unwrap();
        let original = work.path().join("original.7z");
        let other = work.path().join("other.7z");
        pack_bundle(&work.path().join("a"), b"original-client", &original);
        pack_bundle(&work.path().join("b"), b"other-client", &other);

        let root = TempDir::new().unwrap();
        let dest = root.path().join("doubleslash_1.0.0");
        let extracted = extract_replacing(&original, &dest, |_, _| {}, |_| {}, || Ok(())).unwrap();
        let exe_rel = extracted
            .keys()
            .find(|path| path.ends_with("DoubleSlash.exe"))
            .unwrap()
            .clone();
        let exe = dest.join(exe_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        fs::write(&exe, b"tampered").unwrap();

        let err =
            repair_from_archive(&other, &dest, &extracted, &[exe_rel], |_, _| {}).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("No files were changed"), "{text}");
        assert_eq!(fs::read(&exe).unwrap(), b"tampered");
    }

    #[test]
    fn repair_copies_nothing_when_a_damaged_file_is_missing() {
        let root = TempDir::new().unwrap();
        let install = root.path().join("app");
        let source = root.path().join("source");
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(install.join("DoubleSlash.exe"), b"still-here").unwrap();
        fs::write(source.join("DoubleSlash.exe"), b"still-here").unwrap();

        let mut manifest = HashMap::new();
        manifest.insert(
            "DoubleSlash.exe".into(),
            hash_file(&install.join("DoubleSlash.exe")).unwrap(),
        );
        manifest.insert("DoubleSlash/missing.dll".into(), "abc".into());

        let err = repair_from_tree(
            &install,
            &source,
            &manifest,
            &["DoubleSlash/missing.dll".into()],
            |_, _| {},
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("missing from the repair archive"), "{text}");
        assert!(text.contains("No files were changed"), "{text}");
        assert_eq!(
            fs::read(install.join("DoubleSlash.exe")).unwrap(),
            b"still-here"
        );
    }

    #[test]
    fn restore_current_install_puts_the_recorded_version_back() {
        let root = TempDir::new().unwrap();
        let base = root.path();
        let dest = crate::state::version_dir(base, "1.2.3");
        let previous = sibling_path(&dest, "previous");
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("DoubleSlash.exe"), b"old-client").unwrap();

        let mut state = crate::state::InstallState::empty();
        state.add_version("1.2.3", &dest);
        crate::state::write_state(base, &state).unwrap();

        restore_current_install(base).unwrap();
        assert_eq!(
            fs::read(dest.join("DoubleSlash.exe")).unwrap(),
            b"old-client"
        );
    }

    fn pack_bundle(dir: &Path, exe_bytes: &[u8], archive: &Path) {
        use sevenz_rust2::ArchiveWriter;
        use std::fs::File;
        use std::io::BufWriter;

        let bundle = dir.join("DoubleSlash");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join("DoubleSlash.exe"), exe_bytes).unwrap();
        for folder in [
            "platforms",
            "qml",
            "imageformats",
            "generic",
            "iconengines",
            "networkinformation",
            "qmltooling",
            "styles",
            "tls",
        ] {
            let folder_path = bundle.join(folder);
            fs::create_dir_all(&folder_path).unwrap();
            fs::write(folder_path.join("placeholder.txt"), b"x").unwrap();
        }

        let file = File::create(archive).unwrap();
        let mut writer = ArchiveWriter::new(BufWriter::new(file)).unwrap();
        writer
            .push_source_path_non_solid(&bundle, |_| true)
            .unwrap();
        writer.finish().unwrap();
    }

    fn read_client_exe(dest: &Path) -> Vec<u8> {
        let nested = dest.join("DoubleSlash").join("DoubleSlash.exe");
        if nested.is_file() {
            return fs::read(nested).unwrap();
        }
        fs::read(dest.join("DoubleSlash.exe")).unwrap()
    }
}
