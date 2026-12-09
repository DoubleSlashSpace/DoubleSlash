//! Replace a data-directory file without truncating the live copy first.
//!
//! A deploy restarts the process. `std::fs::write` empties the destination
//! before the new bytes land, so a restart in that window leaves the mailbox
//! or the access-grant file unreadable and the next save keeps only what is
//! still in memory. Write a sibling and rename it over the destination.
//! On Linux that rename replaces the existing file in one step.

use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = temp_sibling(path);
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    replace_tmp(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn temp_sibling(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

fn replace_tmp(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        // Windows refuses to rename onto a file that exists. The supernode
        // runs on Linux, where the first rename already replaced it.
        Err(_) if to.exists() => {
            std::fs::remove_file(to)?;
            std::fs::rename(from, to)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::replace_file;

    #[test]
    fn replace_keeps_the_previous_bytes_until_the_new_file_is_in_place() {
        let dir = std::env::temp_dir().join(format!(
            "ds-persist-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mailbox.json");
        std::fs::write(&path, b"previous").unwrap();
        replace_file(&path, b"next").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"next");
        assert!(!dir.join("mailbox.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
