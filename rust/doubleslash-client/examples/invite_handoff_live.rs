//! Headless inviter for the desktop invite-activation check (backlog, Phase 1,
//! "Invite activation").
//!
//! Runs a throwaway identity with no supernode, mints personal invites through
//! the manager (`GenerateInvite`, the same path the desktop uses) and writes
//! each one to `<out-dir>/invite-<n>.txt` when the previous one was redeemed.
//! A desktop profile under test is then launched with that link on its command
//! line: the first time with the profile closed (cold start), the second time
//! while its window is already open and connected to this inviter (the
//! running-window hand-off, whose handshake goes out on the open session).
//!
//! ```text
//! cargo run --example invite_handoff_live -- <out-dir> [invites=2] [timeout-secs=180] [quic-port]
//! ```
//!
//! Exits 0 once every invite was redeemed, 1 on a timeout. Every manager event
//! is printed (truncated) so the run can be matched against the desktop log.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use doubleslash_client::{
    connection_manager::{ConnectionCommand as Cmd, ConnectionEvent as Event, ConnectionManager},
    device::DeviceKey,
    identity::Identity,
    peer_store::PeerStore,
};
use parking_lot::RwLock;

fn short(event: &Event) -> String {
    let text = format!("{event:?}");
    if text.len() > 220 {
        let mut end = 220;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    } else {
        text
    }
}

fn stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        now.subsec_millis()
    )
}

fn main() -> Result<()> {
    // The manager keeps per-profile state (the saved QUIC listener port) in
    // the default profile directory. Point that at a throwaway directory
    // before any thread exists, or this run writes into the user's profile.
    let profile = tempfile::tempdir()?;
    std::env::set_var(doubleslash_features::ENV_HOME, profile.path());
    std::env::set_var(doubleslash_features::ENV_KEY_DIR, profile.path());
    // Optional fourth argument: the QUIC port to listen on, for example the
    // address a stale contact of the profile under test still points at.
    if let Some(port) = std::env::args().nth(4) {
        port.parse::<u16>().context("port")?;
        std::fs::write(profile.path().join("quic_listener_port"), port)?;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(profile.path().to_path_buf()))
}

async fn run(profile: PathBuf) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "doubleslash_client=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(
        args.next()
            .context("usage: <out-dir> [invites] [timeout-secs] [quic-port]")?,
    );
    let invites: usize = args.next().map(|n| n.parse()).transpose()?.unwrap_or(2);
    let timeout = Duration::from_secs(args.next().map(|n| n.parse()).transpose()?.unwrap_or(180));
    std::fs::create_dir_all(&out)?;

    let identity = Arc::new(Identity::generate());
    let peers = PeerStore::open(&identity, Some(&profile.join("peers.dat")))?;
    // A real endpoint, as the desktop and phone run: a manager with no device
    // id drops a session whose TLS carries a device claim.
    let device = DeviceKey::load_or_create(&identity, &profile)?.id();
    let (tx, mut events, future) = ConnectionManager::split_with_device(
        Arc::clone(&identity),
        Arc::new(RwLock::new(peers)),
        Some(device),
    );
    let task = tokio::spawn(future);
    println!("{} inviter {}", stamp(), identity.public_id());

    // Optional: join a supernode first (`DS_SUPERNODE_INVITE`), so the joiner
    // and the inviter share one, as two desktop profiles on acdc do.
    // Its own `InviteAccepted` is not a joiner redeeming ours.
    let mut not_joiners = std::collections::HashSet::new();
    if let Ok(url) = std::env::var("DS_SUPERNODE_INVITE") {
        tx.send(Cmd::AcceptInvite { invite_url: url }).await?;
        let node = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(event) = events.recv().await {
                if let Event::SupernodeConnected(node) = &event {
                    return Some(node.clone());
                }
            }
            None
        })
        .await
        .context("supernode did not connect within 30s")?
        .context("manager stopped")?;
        println!("{} supernode {node} verified", stamp());
        if let Ok(key) = doubleslash_client::crypto::b64url_decode(&node) {
            not_joiners.insert(doubleslash_client::crypto::derive_peer_id(&key));
        }
        not_joiners.insert(node);
    }

    let result = async {
        for n in 1..=invites {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            tx.send(Cmd::GenerateInvite { reply_tx }).await?;
            let url =
                tokio::task::spawn_blocking(move || reply_rx.recv_timeout(Duration::from_secs(5)))
                    .await??
                    .context("manager minted no invite")?;
            let path = out.join(format!("invite-{n}.txt"));
            std::fs::write(&path, &url)?;
            println!("{} minted invite {n} -> {}", stamp(), path.display());

            let redeemed = tokio::time::timeout(timeout, async {
                while let Some(event) = events.recv().await {
                    println!("{} event {}", stamp(), short(&event));
                    if let Event::InviteAccepted { peer_id, handle } = &event {
                        if !not_joiners.contains(peer_id) {
                            return Some((peer_id.clone(), handle.clone()));
                        }
                    }
                }
                None
            })
            .await;
            match redeemed {
                Ok(Some((peer_id, handle))) => {
                    println!("{} REDEEMED invite {n} by {peer_id} ({handle})", stamp());
                    std::fs::write(out.join(format!("redeemed-{n}.txt")), &peer_id)?;
                    // A joiner sharing a supernode sends the INIT both ways and
                    // gets an ACCEPT for each. `InviteAccepted` names no invite,
                    // so let the duplicate land before minting the next one.
                    let _ = tokio::time::timeout(Duration::from_secs(3), async {
                        while let Some(event) = events.recv().await {
                            println!("{} event {}", stamp(), short(&event));
                        }
                    })
                    .await;
                }
                Ok(None) => bail!("manager stopped before invite {n} was redeemed"),
                Err(_) => bail!("invite {n} not redeemed within {}s", timeout.as_secs()),
            }
        }
        // Stay up briefly so the joiner sees the accept and the session settles.
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = events.recv().await {
                println!("{} event {}", stamp(), short(&event));
            }
        })
        .await;
        Ok(())
    }
    .await;

    let _ = tx.send(Cmd::Shutdown).await;
    let _ = task.await;
    match &result {
        Ok(()) => println!("{} PASS: {invites} invite(s) redeemed", stamp()),
        Err(err) => println!("{} FAIL: {err:#}", stamp()),
    }
    result
}
