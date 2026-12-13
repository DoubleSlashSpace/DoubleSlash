//! Run against a built supernode (or pass `--baseline` to check restoration
//! against a pre-rotation build). The process uses disposable profiles.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use doubleslash_client::{
    connection_manager::{
        reset_room_invites, ConnectionCommand as Cmd, ConnectionEvent as Event, ConnectionManager,
    },
    identity::Identity,
    peer_store::{PeerRecord, PeerStore},
    room_store::{RoomEntry, RoomStore},
};
use doubleslash_features::RoomCertificate;
use doubleslash_opus::{Application, OpusDecoder, OpusEncoder};
use parking_lot::RwLock;
use tokio::sync::mpsc;

struct Node {
    binary: PathBuf,
    profile: PathBuf,
    port: u16,
    process: Option<Child>,
}

impl Node {
    async fn start(&mut self) -> Result<String> {
        let log = std::fs::File::create(self.profile.join("server.log"))?;
        self.process = Some(
            Command::new(&self.binary)
                .env(doubleslash_features::ENV_HOME, &self.profile)
                .env("supernode_signaling_port", self.port.to_string())
                .env("supernode_port", "0")
                .env("supernode_host", "127.0.0.1")
                .env("RUST_LOG", "warn")
                .stdout(Stdio::from(log.try_clone()?))
                .stderr(Stdio::from(log))
                .spawn()?,
        );
        let identity = self.profile.join("identity.json");
        for _ in 0..200 {
            if TcpStream::connect_timeout(
                &([127, 0, 0, 1], self.port).into(),
                Duration::from_millis(50),
            )
            .is_ok()
            {
                let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&identity)?)?;
                return Ok(value["public_key"].as_str().context("node id")?.to_owned());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Err(anyhow!(
            "node did not start: {}",
            std::fs::read_to_string(self.profile.join("server.log"))?
        ))
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.process.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Client {
    tx: mpsc::Sender<Cmd>,
    events: mpsc::Receiver<Event>,
    task: tokio::task::JoinHandle<()>,
}

impl Client {
    async fn connect(
        identity: &Arc<Identity>,
        profile: &Path,
        node: &str,
        port: u16,
    ) -> Result<Self> {
        let mut peers = PeerStore::open(identity, Some(profile))?;
        peers.upsert(PeerRecord {
            peer_id: doubleslash_client::crypto::derive_peer_id(
                &doubleslash_client::crypto::b64url_decode(node)?,
            ),
            identity_pub: node.to_owned(),
            is_supernode: true,
            relay_hints: vec![format!("ws://127.0.0.1:{port}")],
            ..Default::default()
        });
        let (tx, events, future) =
            ConnectionManager::split(Arc::clone(identity), Arc::new(RwLock::new(peers)));
        let mut client = Self {
            tx,
            events,
            task: tokio::spawn(future),
        };
        client
            .event("verified supernode connection", |event| {
                matches!(event, Event::SupernodeConnected(_))
            })
            .await?;
        Ok(client)
    }

    async fn stop(self) -> Result<()> {
        self.tx.send(Cmd::Shutdown).await?;
        self.task.await?;
        Ok(())
    }

    async fn event(&mut self, label: &str, matches: impl Fn(&Event) -> bool) -> Result<Event> {
        tokio::time::timeout(Duration::from_secs(12), async {
            while let Some(event) = self.events.recv().await {
                if matches(&event) {
                    return Ok(event);
                }
            }
            Err(anyhow!("client stopped"))
        })
        .await
        .with_context(|| format!("waiting for {label}"))?
    }

    async fn invite(&self, node: &str, cert: &RoomCertificate, secret: &str) -> Result<String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.tx
            .send(Cmd::GenerateRoomInvite {
                supernode_id: node.into(),
                room_id: cert.room_id.clone(),
                room_name: cert.room_name.clone(),
                room_type: cert.room_type.clone(),
                invite_token: secret.into(),
                space_root: String::new(),
                space_proof: String::new(),
                space_grant: String::new(),
                reply_tx,
            })
            .await?;
        tokio::task::spawn_blocking(move || reply_rx.recv_timeout(Duration::from_secs(5)))
            .await??
            .context("room invite")
    }

    async fn join(&mut self, url: &str, node: &str, id: &str, secret: &str) -> Result<()> {
        self.tx
            .send(Cmd::AcceptInvite {
                invite_url: url.into(),
            })
            .await?;
        self.event(
            "loaded room invite",
            |event| matches!(event, Event::RoomInviteReady { room_id, .. } if room_id == id),
        )
        .await?;
        self.tx
            .send(Cmd::JoinRoomWithInvite {
                supernode_id: node.into(),
                room_id: id.into(),
                invite_token: secret.into(),
            })
            .await?;
        Ok(())
    }
}

async fn exchange(
    sender: &Client,
    receiver: &mut Client,
    node: &str,
    id: &str,
    label: &str,
) -> Result<()> {
    let pcm: Vec<i16> = (0..960)
        .map(|sample| ((sample as f32 * 0.0576).sin() * 4000.0) as i16)
        .collect();
    let mut packet = [0; 1024];
    let size = OpusEncoder::new(48_000, 1, Application::Voip)?.encode(&pcm, &mut packet)?;
    let mut chat = false;
    let mut audio = false;
    for attempt in 0..30 {
        sender
            .tx
            .send(Cmd::SendSfuChat {
                supernode_id: node.into(),
                room_id: id.into(),
                body: label.into(),
                sender_handle: "fixture".into(),
                message_id: format!("{label}-{attempt}"),
            })
            .await?;
        sender
            .tx
            .send(Cmd::SendRoomAudio {
                opus_data: packet[..size].to_vec(),
            })
            .await?;
        let _ = tokio::time::timeout(Duration::from_millis(300), async {
            while let Some(event) = receiver.events.recv().await {
                match event {
                    Event::RoomChatMessage { body, .. } if body == label => chat = true,
                    Event::SfuAudioReceived { opus_data, .. } if opus_data == packet[..size] => {
                        audio = true
                    }
                    _ => {}
                }
                if chat && audio {
                    break;
                }
            }
        })
        .await;
        if chat && audio {
            let mut decoded = [0; 960];
            ensure!(
                OpusDecoder::new(48_000, 1)?.decode(Some(&packet[..size]), &mut decoded, false)?
                    == 960
            );
            println!("{label}: decrypted chat and decoded Opus");
            return Ok(());
        }
    }
    Err(anyhow!(
        "{label}: chat received={chat}, audio received={audio}"
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let binary = std::fs::canonicalize(args.next().context("path to doubleslash-supernode")?)?;
    let baseline = args.next().is_some_and(|arg| arg == "--baseline");
    let root = tempfile::tempdir()?;
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut server = Node {
        binary,
        profile: root.path().join("node"),
        port,
        process: None,
    };
    std::fs::create_dir(&server.profile)?;
    let node = server.start().await?;
    let owner = Arc::new(Identity::generate());
    let member = Arc::new(Identity::generate());
    let owner_path = root.path().join("owner.dat");
    let member_path = root.path().join("member.dat");
    let mut a = Client::connect(&owner, &owner_path, &node, port).await?;
    a.tx.send(Cmd::CreateRoom {
        supernode_id: node.clone(),
        room_name: "Certificate live check".into(),
        room_type: "private".into(),
        room_id: None,
        creator_id: None,
        materialize_only: false,
        invite_policy: "owner".into(),
        invite_token: String::new(),
        room_cert: String::new(),
    })
    .await?;
    let Event::RoomCertificateLearned {
        room_cert,
        invite_token: old_secret,
        ..
    } = a
        .event("owner's room certificate", |event| {
            matches!(event, Event::RoomCertificateLearned { .. })
        })
        .await?
    else {
        return Err(anyhow!("missing owner certificate"));
    };
    let cert = RoomCertificate::from_json_verified(&room_cert).context("verified certificate")?;
    let id = &cert.room_id;
    let old_link = a.invite(&node, &cert, &old_secret).await?;
    let mut b = Client::connect(&member, &member_path, &node, port).await?;
    b.join(&old_link, &node, id, &old_secret).await?;
    b.event("original room admission", |event| matches!(event, Event::RoomMembersChanged { room_id, members, .. } if room_id == id && members.contains(&member.public_id()))).await?;
    a.stop().await?;
    b.stop().await?;
    server.stop();
    server.start().await?;

    let mut b = Client::connect(&member, &member_path, &node, port).await?;
    b.join(&old_link, &node, id, &old_secret).await?;
    b.event("member restores room with owner offline", |event| matches!(event, Event::RoomMembersChanged { room_id, members, .. } if room_id == id && members == &[member.public_id()])).await?;
    println!("Member restored the room with the owner offline");
    let mut a = Client::connect(&owner, &owner_path, &node, port).await?;
    a.join(&old_link, &node, id, &old_secret).await?;
    exchange(&a, &mut b, &node, id, "restored owner to member").await?;
    exchange(&b, &mut a, &node, id, "restored member to owner").await?;
    if baseline {
        return Ok(());
    }

    let rooms = Arc::new(RwLock::new(RoomStore::open(
        &owner,
        Some(&root.path().join("rooms.dat")),
    )?));
    rooms.write().add(
        RoomEntry::new(id, &cert.room_name)
            .with_type("private")
            .with_supernode(&node)
            .with_room_cert(Some(cert.clone()))
            .with_invite_token(&old_secret),
    )?;
    reset_room_invites(
        Arc::clone(&rooms),
        Arc::clone(&owner),
        a.tx.clone(),
        node.clone(),
        id.clone(),
    )
    .await
    .map_err(|error| anyhow!(error))?;
    let fresh = rooms
        .read()
        .get(&node, id)
        .cloned()
        .context("rotated room")?;
    let new_cert = fresh.room_cert.context("rotated certificate")?;
    let new_link = a.invite(&node, &new_cert, &fresh.invite_token).await?;
    b.event("member evicted by reset", |event| matches!(event, Event::RoomJoinRejected { reason, .. } if reason == "room_secret_rotated")).await?;
    b.join(&old_link, &node, id, &old_secret).await?;
    b.event("old invite denied on the live node", |event| {
        matches!(event, Event::RoomJoinRejected { .. })
    })
    .await?;
    println!("Reset evicted the member and rejected the old invite");
    a.stop().await?;
    b.stop().await?;
    server.stop();
    server.start().await?;
    let mut b = Client::connect(&member, &member_path, &node, port).await?;
    b.join(&old_link, &node, id, &old_secret).await?;
    b.event("old invite denied after restart", |event| {
        matches!(event, Event::RoomJoinRejected { .. })
    })
    .await?;
    b.join(&new_link, &node, id, &fresh.invite_token).await?;
    b.event("fresh invite admitted after restart", |event| matches!(event, Event::RoomMembersChanged { room_id, members, .. } if room_id == id && members.contains(&member.public_id()))).await?;
    let mut a = Client::connect(&owner, &owner_path, &node, port).await?;
    a.join(&new_link, &node, id, &fresh.invite_token).await?;
    exchange(&a, &mut b, &node, id, "reset owner to member").await?;
    exchange(&b, &mut a, &node, id, "reset member to owner").await?;
    a.stop().await?;
    b.stop().await?;
    Ok(())
}
