//! Operator revocation of peers a supernode already trusts.
//!
//! The supernode reads `revoked_peers.txt` from its data directory at startup
//! and every few seconds while running. A listed identity loses its relay
//! connection, ticket and SFU rooms, and is refused if it tries to come back
//! (invite handshake, room invite, or cluster `PeerAuth`). Removing the line
//! restores a peer that was trusted before. No restart is needed.
//!
//! The manager only edits that file over SSH. It never touches `peers.json`,
//! which the running node owns.

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use snm_core::ResolvedInstance;
use snm_transport::{shell_escape, SshTransport, Transport};

use crate::layout::{instance_label, privilege_prefix, InstanceLayout};
use crate::ops::upload_text_file;

/// File the supernode reads its revocation list from, in its data directory.
pub const REVOCATION_FILE: &str = "revoked_peers.txt";

pub fn revocation_path(data_dir: &str) -> String {
    format!("{data_dir}/{REVOCATION_FILE}")
}

/// What [`revoke_instance`] did on one instance.
#[derive(Debug, Clone)]
pub struct RevocationReport {
    pub label: String,
    pub path: String,
    /// Ids whose state changed (added when revoking, removed when restoring).
    pub changed: Vec<String>,
}

/// Check that `input` is an Ed25519 public id (base64url, 32 bytes, padded or
/// not) and return it unpadded, the form the manager writes.
pub fn normalize_peer_id(input: &str) -> Result<String> {
    let bare = input.trim().trim_end_matches('=');
    let decoded = URL_SAFE_NO_PAD
        .decode(bare)
        .with_context(|| format!("{input:?} is not a base64url public id"))?;
    if decoded.len() != 32 {
        bail!(
            "{input:?} is not a peer public id (expected 32 bytes, got {})",
            decoded.len()
        );
    }
    Ok(bare.to_string())
}

/// The id a line of the revocation file names, if any (comments and padding
/// stripped), in the unpadded form.
fn line_id(line: &str) -> Option<&str> {
    let entry = line.split('#').next().unwrap_or("").trim();
    (!entry.is_empty()).then(|| entry.trim_end_matches('='))
}

/// Add (`revoke`) or remove (`!revoke`) `ids` in the file text `existing`.
///
/// `ids` must already be normalized. Other lines, comments included, are kept
/// as they are. Returns the new text and the ids that changed.
pub fn edit_revocation_list(existing: &str, ids: &[String], revoke: bool) -> (String, Vec<String>) {
    let listed = |id: &str| existing.lines().any(|line| line_id(line) == Some(id));
    let mut changed = Vec::new();
    if revoke {
        let mut text = existing.to_string();
        for id in ids {
            if listed(id) || changed.contains(id) {
                continue;
            }
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(id);
            text.push('\n');
            changed.push(id.clone());
        }
        return (text, changed);
    }
    let mut text = String::with_capacity(existing.len());
    for line in existing.lines() {
        match line_id(line) {
            Some(id) if ids.iter().any(|wanted| wanted == id) => {
                if !changed.iter().any(|c| c == id) {
                    changed.push(id.to_string());
                }
            }
            _ => {
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    (text, changed)
}

/// Revoke (or, with `revoke == false`, restore) `ids` on one instance by
/// editing its revocation file. The running node applies the change within
/// seconds. `ids` must be normalized with [`normalize_peer_id`].
pub async fn revoke_instance(
    transport: &SshTransport,
    resolved: &ResolvedInstance<'_>,
    ids: &[String],
    revoke: bool,
) -> Result<RevocationReport> {
    let layout = InstanceLayout::from_resolved(resolved);
    let label = instance_label(&resolved.host.name, resolved.instance);
    let prefix = privilege_prefix(resolved.defaults.privilege);
    let path = revocation_path(&layout.data_dir);

    // A missing file is an empty list; any other read failure stops here
    // rather than replacing a list we could not read.
    let script = format!("if [ -e {p} ]; then cat {p}; fi", p = shell_escape(&path));
    let cmd = format!("{prefix}bash -lc {}", shell_escape(&script));
    let output = transport.run(&cmd).await?;
    if output.exit_code != 0 {
        bail!("failed to read {path} on {label}: {}", output.stderr.trim());
    }

    let (text, changed) = edit_revocation_list(&output.stdout, ids, revoke);
    if !changed.is_empty() {
        upload_text_file(transport, prefix, &path, &text, 0o644)
            .await
            .with_context(|| format!("write {path} on {label}"))?;
    }
    Ok(RevocationReport {
        label,
        path,
        changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const OTHER: &str = "ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8";

    #[test]
    fn normalize_accepts_padded_and_rejects_non_ids() {
        assert_eq!(normalize_peer_id(&format!(" {ID}= ")).unwrap(), ID);
        assert!(normalize_peer_id("not an id").is_err());
        assert!(normalize_peer_id("AAAA").is_err());
    }

    #[test]
    fn revoke_appends_once_and_keeps_other_lines() {
        let existing = format!("# spam accounts\n{OTHER}=  # old\n");
        let (text, changed) =
            edit_revocation_list(&existing, &[ID.to_string(), OTHER.to_string()], true);
        assert_eq!(changed, vec![ID.to_string()]);
        assert_eq!(text, format!("# spam accounts\n{OTHER}=  # old\n{ID}\n"));
        let (again, changed) = edit_revocation_list(&text, &[ID.to_string()], true);
        assert!(changed.is_empty());
        assert_eq!(again, text);
    }

    #[test]
    fn revoke_into_missing_or_unterminated_file() {
        let (text, _) = edit_revocation_list("", &[ID.to_string()], true);
        assert_eq!(text, format!("{ID}\n"));
        let (text, _) = edit_revocation_list(OTHER, &[ID.to_string()], true);
        assert_eq!(text, format!("{OTHER}\n{ID}\n"));
    }

    #[test]
    fn restore_removes_every_line_for_the_id_and_keeps_the_rest() {
        let existing = format!("# keep\n{ID}\n{OTHER}\n{ID}=  # dup\n");
        let (text, changed) = edit_revocation_list(&existing, &[ID.to_string()], false);
        assert_eq!(changed, vec![ID.to_string()]);
        assert_eq!(text, format!("# keep\n{OTHER}\n"));
        let (_, changed) = edit_revocation_list(&text, &[ID.to_string()], false);
        assert!(changed.is_empty());
    }
}
