// DoubleSlash supernode — revocation.rs
// The operator's list of revoked identities.

use std::collections::HashSet;
use std::path::Path;

use crate::crypto::{b64url_decode, normalize_public_id};

/// File in the data directory naming the identities this node refuses.
///
/// One Ed25519 public id per line, padded or unpadded; `#` starts a comment.
/// The node reads it at startup and again every [`REVOCATION_POLL`], so an
/// operator revokes or restores a peer by editing it, without a restart. The
/// file is the whole truth: an identity removed from it is trusted again if it
/// was trusted before, and one listed before it ever connected is refused when
/// it does.
pub const REVOCATION_FILE: &str = "revoked_peers.txt";

/// How often the running node re-reads [`REVOCATION_FILE`].
pub const REVOCATION_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Parsed contents of [`REVOCATION_FILE`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RevocationList {
    /// Listed identities, normalized to the padded `public_id` form.
    pub ids: HashSet<String>,
    /// Lines that are not an Ed25519 public id, as written.
    pub invalid: Vec<String>,
}

/// Parse the revocation file. Never fails: a line that is not a public id is
/// reported in [`RevocationList::invalid`] and otherwise ignored.
pub fn parse(text: &str) -> RevocationList {
    let mut list = RevocationList::default();
    for line in text.lines() {
        let entry = line.split('#').next().unwrap_or("").trim();
        if entry.is_empty() {
            continue;
        }
        if is_public_id(entry) {
            list.ids.insert(normalize_public_id(entry));
        } else {
            list.invalid.push(entry.to_owned());
        }
    }
    list
}

/// Read the revocation file from `data_dir`. A missing file is an empty list.
/// Any other read error is returned, so the caller keeps the revocations it
/// already applied rather than restoring everyone.
pub fn read(data_dir: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(data_dir.join(REVOCATION_FILE)) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

fn is_public_id(entry: &str) -> bool {
    let bare = entry.trim_end_matches('=');
    bare.len() == 43
        && bare
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && b64url_decode(bare).is_ok_and(|bytes| bytes.len() == 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    #[test]
    fn parses_ids_comments_and_padding_variants() {
        let text = format!("# revoked\n\n{ID}   # spam\n{ID}=\n  \n");
        let list = parse(&text);
        assert_eq!(list.ids, HashSet::from([format!("{ID}=")]));
        assert!(list.invalid.is_empty());
    }

    #[test]
    fn reports_lines_that_are_not_public_ids() {
        let list = parse("not-an-id\nAAAA\nhex:0011\n");
        assert!(list.ids.is_empty());
        assert_eq!(list.invalid, vec!["not-an-id", "AAAA", "hex:0011"]);
    }

    #[test]
    fn missing_file_is_an_empty_list() {
        let dir = std::env::temp_dir().join("doubleslash_test_revocation_missing");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read(&dir).unwrap(), "");
        std::fs::write(dir.join(REVOCATION_FILE), ID).unwrap();
        assert_eq!(read(&dir).unwrap(), ID);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
