//! Replace a store file without truncating the live copy.
//!
//! `std::fs::write` empties the destination before the new bytes land. A crash
//! or a full disk in that window leaves the previous contacts or rooms
//! unreadable, and the next launch must not replace that file with whatever is
//! still in memory. The new bytes go to a sibling temporary file in the same
//! directory, are flushed, and then replace the original in one step.

use std::io::Write;
use std::path::Path;

pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::replace_file;

    #[test]
    fn replace_swaps_in_the_new_bytes_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.dat");
        std::fs::write(&path, b"previous").unwrap();
        replace_file(&path, b"next").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"next");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("peers.dat")]);
    }

    #[test]
    fn a_failed_replace_keeps_the_previous_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("not-a-directory");
        std::fs::write(&blocked, b"previous").unwrap();
        let path = blocked.join("peers.dat");
        assert!(replace_file(&path, b"next").is_err());
        assert_eq!(std::fs::read(&blocked).unwrap(), b"previous");
    }
}
