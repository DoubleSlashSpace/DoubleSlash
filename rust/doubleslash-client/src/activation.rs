//! Hand a `doubleslash://` or `d://` invite to the process that already holds
//! the profile.
//!
//! Windows launches a new process for a protocol activation, including when
//! the app is already open. That process does not open a window. It leaves the
//! invite in the profile's `activation-inbox` and wakes the owner. The owner
//! accepts it once the profile is unlocked. A cold start keeps the same invite
//! in memory until unlock, then accepts it.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::warn;

#[cfg(windows)]
use crate::platform::identity_instance_key;

const INBOX_DIR: &str = "activation-inbox";
const MAX_URL_BYTES: usize = 64 * 1024;
const WAKE_MS: u64 = 200;

struct Shared {
    pending: Vec<String>,
    sink: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

/// The profile this process owns, and the thread that reads its inbox.
pub(crate) struct Inbox {
    shared: Arc<Mutex<Shared>>,
    profile: Option<PathBuf>,
    stop: Option<Arc<AtomicBool>>,
    thread: Option<JoinHandle<()>>,
    #[cfg(windows)]
    event: Option<isize>,
    #[cfg(unix)]
    lock: Option<std::fs::File>,
}

impl Inbox {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                pending: Vec::new(),
                sink: None,
            })),
            profile: None,
            stop: None,
            thread: None,
            #[cfg(windows)]
            event: None,
            #[cfg(unix)]
            lock: None,
        }
    }

    /// Watch `profile` for invites from a later process. Replaces a previous
    /// watch. The profile directory is created when it is missing.
    pub(crate) fn listen(&mut self, profile: PathBuf) {
        self.stop_thread();
        let Some(inbox) = prepare_inbox(&profile) else {
            return;
        };
        #[cfg(windows)]
        let event = match create_activation_event(&profile) {
            Some(handle) => handle,
            None => return,
        };
        #[cfg(unix)]
        let lock = match hold_listener_lock(&inbox) {
            Some(file) => file,
            None => return,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let shared = Arc::clone(&self.shared);
        let watched = profile.clone();
        let spawned = thread::Builder::new()
            .name("doubleslash-activation".into())
            .spawn(move || listen_loop(watched, inbox, shared, stop_thread));
        match spawned {
            Ok(thread) => {
                self.profile = Some(profile);
                self.stop = Some(stop);
                self.thread = Some(thread);
                #[cfg(windows)]
                {
                    self.event = Some(event);
                }
                #[cfg(unix)]
                {
                    self.lock = Some(lock);
                }
            }
            Err(error) => {
                warn!("[activation] could not watch this profile: {error}");
                #[cfg(windows)]
                close_handle(event);
                #[cfg(unix)]
                drop(lock);
            }
        }
    }

    /// Remember `url` until a sink is installed, or hand it over immediately.
    #[cfg(test)]
    fn accept(&self, url: String) {
        dispatch(&self.shared, url);
    }

    fn install(&mut self, sink: Arc<dyn Fn(String) + Send + Sync>) -> Vec<String> {
        let mut shared = self.shared.lock().unwrap_or_else(|err| err.into_inner());
        shared.sink = Some(sink);
        std::mem::take(&mut shared.pending)
    }

    #[cfg(test)]
    fn set_sink(&mut self, sink: Arc<dyn Fn(String) + Send + Sync>) {
        for url in self.install(sink.clone()) {
            sink(url);
        }
    }

    fn stop_thread(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(profile) = self.profile.take() {
            wake_owner(&profile);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        #[cfg(windows)]
        if let Some(handle) = self.event.take() {
            close_handle(handle);
        }
        #[cfg(unix)]
        {
            self.lock = None;
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

fn global() -> &'static Mutex<Inbox> {
    static INBOX: std::sync::OnceLock<Mutex<Inbox>> = std::sync::OnceLock::new();
    INBOX.get_or_init(|| Mutex::new(Inbox::new()))
}

/// Watch the claimed profile. A second claim for a new directory moves the watch.
pub(crate) fn listen(profile: &Path) {
    let mut inbox = global().lock().unwrap_or_else(|err| err.into_inner());
    inbox.listen(profile.to_path_buf());
}

/// Install the callback that accepts an invite. Queued invites are delivered
/// now, before this returns.
pub fn set_activation_sink(sink: Arc<dyn Fn(String) + Send + Sync>) {
    let pending = {
        let mut inbox = global().lock().unwrap_or_else(|err| err.into_inner());
        inbox.install(Arc::clone(&sink))
    };
    for url in pending {
        sink(url);
    }
}

/// The first invite on this process's command line.
pub fn launch_invite_from_args() -> Option<String> {
    std::env::args().skip(1).find(|arg| is_invite_url(arg))
}

/// Keep this process's own launch invite until the profile is unlocked.
pub fn note_launch_invite() {
    let Some(url) = launch_invite_from_args() else {
        return;
    };
    let shared = {
        let inbox = global().lock().unwrap_or_else(|err| err.into_inner());
        Arc::clone(&inbox.shared)
    };
    dispatch(&shared, url);
}

/// Leave `url` for the process that holds `profile`. False when `url` is not
/// an invite, or when no owner is listening.
pub fn deliver(profile: &Path, url: &str) -> bool {
    if !is_invite_url(url) {
        return false;
    }
    let Some(inbox) = prepare_inbox(profile) else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if owner_is_listening(profile) {
            let written = write_url(&inbox, url).is_some();
            if written {
                // The owner also wakes on its own timer. A missed signal still
                // arrives within WAKE_MS.
                let _ = wake_owner(profile);
            }
            return written;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn is_invite_url(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= MAX_URL_BYTES
        && !url.bytes().any(|byte| byte < 0x20)
        && doubleslash_features::looks_like_app_url(url)
}

fn dispatch(shared: &Mutex<Shared>, url: String) {
    if !is_invite_url(&url) {
        return;
    }
    // Decide under the lock. The callback runs after the lock drops so it
    // can install a sink without deadlocking.
    let ready = {
        let mut shared = shared.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(sink) = shared.sink.clone() {
            Some((sink, url))
        } else {
            shared.pending.push(url);
            None
        }
    };
    if let Some((sink, url)) = ready {
        sink(url);
    }
}

fn listen_loop(
    profile: PathBuf,
    inbox: PathBuf,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        drain_inbox(&inbox, &shared);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        wait_for_wake(&profile);
    }
    drain_inbox(&inbox, &shared);
}

fn drain_inbox(inbox: &Path, shared: &Mutex<Shared>) {
    let entries = match fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(error) => {
            warn!("[activation] could not read the inbox: {error}");
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.ends_with(".url") || name.contains(['/', '\\']) {
            continue;
        }
        let path = inbox.join(name);
        let bytes = fs::read(&path).ok();
        let _ = fs::remove_file(&path);
        let Some(bytes) = bytes else { continue };
        if bytes.len() > MAX_URL_BYTES {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let url = text.trim();
        if is_invite_url(url) {
            dispatch(shared, url.to_owned());
        }
    }
}

fn prepare_inbox(profile: &Path) -> Option<PathBuf> {
    fs::create_dir_all(profile).ok()?;
    let inbox = profile.join(INBOX_DIR);
    fs::create_dir_all(&inbox).ok()?;
    let inbox = inbox.canonicalize().ok()?;
    let profile = profile.canonicalize().ok()?;
    if inbox.parent() != Some(profile.as_path()) {
        warn!("[activation] inbox is not inside the profile");
        return None;
    }
    Some(inbox)
}

fn write_url(inbox: &Path, url: &str) -> Option<PathBuf> {
    let name = format!("{}.url", uuid::Uuid::new_v4());
    let path = inbox.join(&name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).ok()?;
    file.write_all(url.as_bytes()).ok()?;
    file.sync_all().ok()?;
    Some(path)
}

fn wake_owner(profile: &Path) -> bool {
    #[cfg(windows)]
    {
        signal_activation_event(profile)
    }
    #[cfg(not(windows))]
    {
        let _ = profile;
        true
    }
}

fn wait_for_wake(profile: &Path) {
    #[cfg(windows)]
    {
        if let Some(handle) = open_activation_event(profile) {
            unsafe {
                let _ =
                    windows::Win32::System::Threading::WaitForSingleObject(handle, WAKE_MS as u32);
            }
            close_handle(handle.0 as isize);
            return;
        }
    }
    let _ = profile;
    thread::sleep(Duration::from_millis(WAKE_MS));
}

fn owner_is_listening(profile: &Path) -> bool {
    #[cfg(windows)]
    {
        match open_activation_event(profile) {
            Some(handle) => {
                close_handle(handle.0 as isize);
                true
            }
            None => false,
        }
    }
    #[cfg(unix)]
    {
        listener_lock_is_held(profile)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = profile;
        false
    }
}

#[cfg(unix)]
fn hold_listener_lock(inbox: &Path) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.join("listener.lock"))
        .ok()?;
    // LOCK_EX. The lock stays until this file is closed.
    if unsafe { flock(file.as_raw_fd(), 2) } == 0 {
        Some(file)
    } else {
        None
    }
}

#[cfg(unix)]
fn listener_lock_is_held(profile: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let inbox = profile.join(INBOX_DIR);
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.join("listener.lock"))
    else {
        return false;
    };
    // LOCK_EX | LOCK_NB. Success means nobody else holds it.
    let fd = file.as_raw_fd();
    if unsafe { flock(fd, 2 | 4) } == 0 {
        unsafe { flock(fd, 8) };
        return false;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
}

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

#[cfg(windows)]
fn event_name(profile: &Path) -> Vec<u16> {
    let text = format!(
        "Local\\DoubleSlash-Activation-{}",
        identity_instance_key(profile)
    );
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn create_activation_event(profile: &Path) -> Option<isize> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Threading::CreateEventW;
    let name = event_name(profile);
    unsafe {
        match CreateEventW(None, false, false, PCWSTR(name.as_ptr())) {
            Ok(handle) => Some(handle.0 as isize),
            Err(error) => {
                warn!("[activation] could not create the wake event: {error}");
                None
            }
        }
    }
}

#[cfg(windows)]
fn open_activation_event(profile: &Path) -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{OpenEventW, EVENT_ALL_ACCESS};
    let name = event_name(profile);
    unsafe {
        OpenEventW(EVENT_ALL_ACCESS, false, PCWSTR(name.as_ptr()))
            .ok()
            .map(|handle| HANDLE(handle.0))
    }
}

#[cfg(windows)]
fn signal_activation_event(profile: &Path) -> bool {
    use windows::Win32::System::Threading::SetEvent;
    let Some(handle) = open_activation_event(profile) else {
        return false;
    };
    let ok = unsafe { SetEvent(handle).is_ok() };
    close_handle(handle.0 as isize);
    ok
}

#[cfg(windows)]
fn close_handle(handle: isize) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    unsafe {
        let _ = CloseHandle(HANDLE(handle as *mut std::ffi::c_void));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invite_is_held_until_a_sink_is_installed() {
        let mut inbox = Inbox::new();
        inbox.accept("doubleslash://invite#abc".to_owned());
        inbox.accept("doubleslash://not-an-invite".to_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        inbox.set_sink(Arc::new(move |url| {
            let _ = tx.send(url);
        }));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "doubleslash://invite#abc"
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_later_process_hands_an_invite_to_the_owner() {
        let dir = std::env::temp_dir().join(format!("ds-activation-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut inbox = Inbox::new();
        inbox.listen(dir.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        inbox.set_sink(Arc::new(move |url| {
            let _ = tx.send(url);
        }));
        assert!(deliver(
            &dir,
            "doubleslash://invite#from-the-second-process"
        ));
        assert!(!deliver(&dir, "doubleslash://activation-probe"));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            "doubleslash://invite#from-the-second-process"
        );
        drop(inbox);
        let _ = fs::remove_dir_all(&dir);
    }
}
