//! Processes that still have an install folder open.
//!
//! A running client maps `resources/icudtl.dat` from its own folder. Windows
//! then refuses to replace that file (`ERROR_USER_MAPPED_FILE`, 1224) until
//! both `DoubleSlash.exe` and `QtWebEngineProcess.exe` from that folder have
//! exited. Closing only the main executable leaves the WebEngine process, and
//! the mapping, in place.

#[cfg(windows)]
use anyhow::bail;
use anyhow::Result;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

/// Plain explanation when an update cannot replace a live install.
pub fn install_in_use_message(install_dir: &Path) -> String {
    format!(
        "DoubleSlash is still running from:\n{}\n\n\
         Close it and run the update again.\n\n\
         The running copy keeps resources\\icudtl.dat mapped, and Windows will \
         not replace a mapped file until that copy exits.",
        install_dir.display()
    )
}

/// Same explanation when the blocker is a specific file.
pub fn file_in_use_message(open_file: &str) -> String {
    format!(
        "DoubleSlash is still running, so this update cannot replace a file it has open.\n\n\
         Close DoubleSlash and run the update again.\n\n\
         Still open: {open_file}"
    )
}

/// True when `path` is `root` or a file inside it.
///
/// Compared as text so the answer is the same on every host. `Path` would treat
/// `\` as an ordinary character on Unix, and a Windows image path would then
/// fail to match the install folder in CI. The checks stay compiled for tests
/// on those hosts; only Windows uses them to find a running client.
#[cfg(any(windows, test))]
pub(crate) fn path_is_inside(path: &Path, root: &Path) -> bool {
    path_string_is_inside(&path.to_string_lossy(), &root.to_string_lossy())
}

#[cfg(any(windows, test))]
fn path_string_is_inside(path: &str, root: &str) -> bool {
    let path = normalize_os_path(path);
    let root = normalize_os_path(root);
    if root.is_empty() {
        return false;
    }
    path == root || path.starts_with(&format!("{root}\\"))
}

#[cfg(any(windows, test))]
fn normalize_os_path(raw: &str) -> String {
    let unified = raw.replace('/', "\\");
    let without_prefix = unified.strip_prefix(r"\\?\").unwrap_or(&unified);
    without_prefix.trim_end_matches('\\').to_ascii_lowercase()
}

#[cfg(any(windows, test))]
fn base_name(path: &Path) -> String {
    let norm = normalize_os_path(&path.to_string_lossy());
    norm.rsplit('\\').next().unwrap_or("").to_ascii_lowercase()
}

#[cfg(any(windows, test))]
pub(crate) fn is_installer_image(path: &Path) -> bool {
    base_name(path).starts_with("doubleslash-installer")
}

#[cfg(any(windows, test))]
fn is_named(path: &Path, name: &str) -> bool {
    base_name(path) == name.to_ascii_lowercase()
}

/// `QtWebEngineProcess.exe` shipped beside this client, not some other Qt app.
#[cfg(any(windows, test))]
fn is_our_webengine(path: &Path) -> bool {
    if !is_named(path, "QtWebEngineProcess.exe") {
        return false;
    }
    let norm = normalize_os_path(&path.to_string_lossy());
    norm.split('\\')
        .any(|component| component == "doubleslash" || component.starts_with("doubleslash_"))
}

#[cfg(any(windows, test))]
fn is_client_process(path: &Path) -> bool {
    if is_installer_image(path) {
        return false;
    }
    is_named(path, crate::brand::WINDOWS_EXE) || is_our_webengine(path)
}

#[cfg(windows)]
fn is_self_process(pid: u32, image: &Path) -> bool {
    if pid == std::process::id() {
        return true;
    }
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| same_path(image, &exe))
}

#[cfg(windows)]
fn same_path(a: &Path, b: &Path) -> bool {
    normalize_os_path(&a.to_string_lossy()) == normalize_os_path(&b.to_string_lossy())
}

/// Stop processes running from `dir` and wait until they have exited.
///
/// The installer process is never a target, even when it lives in that folder.
#[cfg(windows)]
pub fn ensure_install_dir_writable(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    wait_until_gone(|| pids_in_install(dir), || install_in_use_message(dir))
}

#[cfg(not(windows))]
pub fn ensure_install_dir_writable(_dir: &Path) -> Result<()> {
    Ok(())
}

/// Stop every DoubleSlash client and the WebEngine process it shipped with.
#[cfg(windows)]
pub fn release_all_clients() -> Result<()> {
    wait_until_gone(client_pids, || {
        "DoubleSlash is still running, so this update cannot replace files it has open.\n\n\
             Close DoubleSlash and run the update again."
            .to_owned()
    })
}

/// True when a client executable from `dir` is still running.
pub fn install_dir_busy(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        dir.exists() && !pids_in_install(dir).is_empty()
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        false
    }
}

#[cfg(windows)]
fn wait_until_gone<F, M>(mut find: F, message: M) -> Result<()>
where
    F: FnMut() -> Vec<u32>,
    M: Fn() -> String,
{
    let mut pids = find();
    if pids.is_empty() {
        return Ok(());
    }
    for pid in &pids {
        force_kill(*pid);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        pids = find();
        if pids.is_empty() {
            // The mapped section can outlive the process that created it.
            std::thread::sleep(std::time::Duration::from_millis(200));
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            bail!("{}", message());
        }
        for pid in &pids {
            force_kill(*pid);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

#[cfg(windows)]
fn pids_in_install(dir: &Path) -> Vec<u32> {
    snapshot()
        .into_iter()
        .filter(|process| {
            process.image.as_ref().is_some_and(|image| {
                !is_self_process(process.pid, image)
                    && !is_installer_image(image)
                    && path_is_inside(image, dir)
            })
        })
        .map(|process| process.pid)
        .collect()
}

#[cfg(windows)]
fn client_pids() -> Vec<u32> {
    snapshot()
        .into_iter()
        .filter(|process| {
            process.image.as_ref().is_some_and(|image| {
                !is_self_process(process.pid, image) && is_client_process(image)
            })
        })
        .map(|process| process.pid)
        .collect()
}

#[cfg(windows)]
struct ProcInfo {
    pid: u32,
    image: Option<PathBuf>,
}

#[cfg(windows)]
fn snapshot() -> Vec<ProcInfo> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut found = Vec::new();
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let pid = entry.th32ProcessID;
                let image = image_path(pid).or_else(|| exe_name(&entry));
                found.push(ProcInfo { pid, image });
                entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

#[cfg(windows)]
fn exe_name(
    entry: &windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W,
) -> Option<PathBuf> {
    let len = entry
        .szExeFile
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(entry.szExeFile.len());
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(
        &entry.szExeFile[..len],
    )))
}

#[cfg(windows)]
fn image_path(pid: u32) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let len = (len as usize).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..len]);
        Some(PathBuf::from(text))
    }
}

/// Kill one process. Does not kill its children: the installer is a child of
/// the client that launched it, and a tree kill would stop the update.
#[cfg(windows)]
fn force_kill(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    if pid == 0 || pid == std::process::id() {
        return;
    }
    let terminated = unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            false
        } else {
            let ok = TerminateProcess(handle, 1) != 0;
            CloseHandle(handle);
            ok
        }
    };
    if terminated {
        return;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    const NIGHTLY: &str = r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly";

    #[test]
    fn an_install_contains_its_client_and_webengine_images() {
        let root = Path::new(NIGHTLY);
        assert!(path_is_inside(
            Path::new(
                r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\DoubleSlash.exe"
            ),
            root
        ));
        assert!(path_is_inside(
            Path::new(
                r"\\?\C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\QtWebEngineProcess.exe"
            ),
            root
        ));
        assert!(path_is_inside(
            Path::new(
                r"C:/Users/AWOL/AppData/Local/DoubleSlash/doubleslash_nightly/resources/icudtl.dat"
            ),
            root
        ));
    }

    #[test]
    fn a_longer_or_sibling_folder_is_not_inside_the_install() {
        let root = Path::new(NIGHTLY);
        assert!(!path_is_inside(
            Path::new(
                r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly_backup\DoubleSlash.exe"
            ),
            root
        ));
        assert!(!path_is_inside(
            Path::new(
                r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_1.0.467.0\DoubleSlash.exe"
            ),
            root
        ));
        assert!(!path_is_inside(
            Path::new(r"C:\Windows\System32\notepad.exe"),
            root
        ));
    }

    #[test]
    fn client_processes_include_our_webengine_and_exclude_the_installer() {
        let nightly_engine = Path::new(
            r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\QtWebEngineProcess.exe",
        );
        let other_engine = Path::new(r"C:\Qt\6.8.3\bin\QtWebEngineProcess.exe");
        let installer = Path::new(
            r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\doubleslash-installer.exe",
        );
        let client = Path::new(
            r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\DoubleSlash.exe",
        );

        assert!(is_client_process(client));
        assert!(is_our_webengine(nightly_engine));
        assert!(is_client_process(nightly_engine));
        assert!(!is_our_webengine(other_engine));
        assert!(!is_client_process(other_engine));
        assert!(is_installer_image(installer));
        assert!(!is_client_process(installer));
        assert!(is_installer_image(Path::new(
            r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash-installer-nightly.exe"
        )));
    }

    #[test]
    fn in_use_message_names_the_install_and_the_mapped_file() {
        let message = install_in_use_message(Path::new(NIGHTLY));
        assert!(message.contains(NIGHTLY));
        assert!(message.contains("icudtl.dat"));
        assert!(message.contains("Close it and run the update again"));
        assert!(!message.contains("Uncategorized"));

        let file = file_in_use_message(
            r"C:\Users\AWOL\AppData\Local\DoubleSlash\doubleslash_nightly\resources\icudtl.dat",
        );
        assert!(file.contains("icudtl.dat"));
        assert!(file.contains("Close DoubleSlash"));
    }

    #[test]
    fn a_fresh_directory_has_no_running_client() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!install_dir_busy(dir.path()));
    }
}
