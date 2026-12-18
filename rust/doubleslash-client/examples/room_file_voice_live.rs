//! Live check for the backlog's large-file item: a 4 GiB room pull with room
//! voice going on throughout, over a real supernode cluster.
//!
//! Two client sessions (the same manager the desktop and phone run) join a
//! fresh private room on the supernode named by `DS_SUPERNODE_INVITE`. A sends
//! an Opus tone every 20 ms in talkspurts (3 s on, 1.5 s off by default, as a
//! voice-activated or push-to-talk microphone sends) for the whole run. While
//! A's voice frames go out, A's client holds file bytes off the uplink, so a
//! pause of `0` (continuous voice) starves the transfer. After a voice-only
//! baseline, A shares a file of `size` random bytes with a short offer window
//! (default 60 s, the minimum), so the download has to outlive it. B pulls the
//! file, presses Retry when the client gives up and leaves the partial,
//! checks length and SHA-256, and deletes its copy. B measures A's voice the
//! whole time: frames lost (by sequence number) and the longest gap between
//! arrivals, for the baseline and in 10 s windows during the transfer.
//!
//! The room invite is written to `<out-dir>/room-invite.txt` so another
//! client (a phone) can join and listen to the same voice by ear.
//!
//! ```text
//! DS_SUPERNODE_INVITE=https://doubleslash.space/i#… \
//!   cargo run --release --example room_file_voice_live -- <out-dir> [size-bytes=4294967296] \
//!   [baseline-secs=60] [offer-ttl-secs=60] [tail-secs=20] [talk_ms:pause_ms=3000:1500]
//! ```
//!
//! The source file is `<out-dir>/payload.bin`, reused when its size matches.
//! B's copy lands in the user's Downloads folder (where the client saves
//! received files) and is deleted after verification.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use doubleslash_client::{
    connection_manager::{ConnectionCommand as Cmd, ConnectionEvent as Event, ConnectionManager},
    device::DeviceKey,
    file_transfer::TransferPayload,
    identity::Identity,
    peer_store::PeerStore,
};
use doubleslash_features::RoomCertificate;
use doubleslash_opus::{Application, OpusEncoder};
use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

const FRAME: Duration = Duration::from_millis(20);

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

macro_rules! say {
    ($($arg:tt)*) => {{
        println!("{} {}", stamp(), format!($($arg)*));
        let _ = std::io::stdout().flush();
    }};
}

struct Session {
    name: &'static str,
    tx: mpsc::Sender<Cmd>,
    events: mpsc::Receiver<Event>,
    identity: Arc<Identity>,
}

impl Session {
    async fn start(name: &'static str, profile: &Path) -> Result<Self> {
        std::fs::create_dir_all(profile)?;
        let identity = Arc::new(Identity::generate());
        let peers = PeerStore::open(&identity, Some(&profile.join("peers.dat")))?;
        let device = DeviceKey::load_or_create(&identity, profile)?.id();
        let (tx, events, future) = ConnectionManager::split_with_device(
            Arc::clone(&identity),
            Arc::new(RwLock::new(peers)),
            Some(device),
        );
        tokio::spawn(future);
        say!("{name} is {}", identity.public_id());
        Ok(Self {
            name,
            tx,
            events,
            identity,
        })
    }

    async fn wait<T>(
        &mut self,
        label: &str,
        secs: u64,
        mut pick: impl FnMut(&Event) -> Option<T>,
    ) -> Result<T> {
        let name = self.name;
        tokio::time::timeout(Duration::from_secs(secs), async {
            while let Some(event) = self.events.recv().await {
                if let Some(found) = pick(&event) {
                    return Ok(found);
                }
            }
            Err(anyhow!("{name} stopped"))
        })
        .await
        .with_context(|| format!("{name}: waiting for {label}"))?
    }

    async fn join_supernode(&mut self, invite: &str) -> Result<String> {
        self.tx
            .send(Cmd::AcceptInvite {
                invite_url: invite.to_owned(),
            })
            .await?;
        let node = self
            .wait("verified supernode", 30, |e| match e {
                Event::SupernodeConnected(node) => Some(node.clone()),
                _ => None,
            })
            .await?;
        say!("{} verified supernode {node}", self.name);
        Ok(node)
    }

    async fn join_room(&mut self, link: &str, node: &str, id: &str, secret: &str) -> Result<()> {
        self.tx
            .send(Cmd::AcceptInvite {
                invite_url: link.to_owned(),
            })
            .await?;
        self.wait("room invite", 30, |e| match e {
            Event::RoomInviteReady { room_id, .. } if room_id == id => Some(()),
            _ => None,
        })
        .await?;
        self.tx
            .send(Cmd::JoinRoomWithInvite {
                supernode_id: node.to_owned(),
                room_id: id.to_owned(),
                invite_token: secret.to_owned(),
            })
            .await?;
        Ok(())
    }
}

/// Write `size` pseudo-random bytes to `path` (xorshift; the content only has
/// to be incompressible and checkable) and return their SHA-256.
fn make_payload(path: &Path, size: u64) -> Result<String> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() == size {
            say!("reusing {} ({size} bytes); hashing", path.display());
            return hash_file(path);
        }
    }
    say!("writing {size} random bytes to {}", path.display());
    let mut out = std::io::BufWriter::with_capacity(8 << 20, std::fs::File::create(path)?);
    let mut hasher = Sha256::new();
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut block = vec![0u8; 4 << 20];
    let mut left = size;
    while left > 0 {
        for chunk in block.chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let n = left.min(block.len() as u64) as usize;
        out.write_all(&block[..n])?;
        hasher.update(&block[..n]);
        left -= n as u64;
    }
    out.flush()?;
    Ok(hex::encode(hasher.finalize()))
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = std::io::BufReader::with_capacity(8 << 20, std::fs::File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 8 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// A's voice: a two-note tone in talkspurts of `talk` followed by `pause`
/// with nothing sent, as a voice-activated or push-to-talk microphone sends
/// it (`pause` zero: one continuous stream). Frames are paced by deadline,
/// one per 20 ms of wall time, because a 20 ms timer on Windows fires late.
fn spawn_voice(
    tx: mpsc::Sender<Cmd>,
    run: Arc<AtomicBool>,
    talk: Duration,
    pause: Duration,
) -> tokio::task::JoinHandle<u64> {
    tokio::spawn(async move {
        let mut encoder = match OpusEncoder::new(48_000, 1, Application::Voip) {
            Ok(encoder) => encoder,
            Err(err) => {
                say!("opus encoder: {err}");
                return 0;
            }
        };
        let cycle = talk + pause;
        let start = Instant::now();
        let mut due = 0u64; // frame slots elapsed since start
        let mut sent = 0u64;
        let mut phase = 0f32;
        let mut packet = [0u8; 1024];
        while run.load(Ordering::Relaxed) {
            let next = start + FRAME * due as u32;
            let now = Instant::now();
            if next > now {
                tokio::time::sleep(next - now).await;
            }
            let slot_time = FRAME * due as u32;
            due += 1;
            let in_cycle =
                Duration::from_nanos((slot_time.as_nanos() % cycle.as_nanos().max(1)) as u64);
            if !pause.is_zero() && in_cycle >= talk {
                continue;
            }
            // 440 Hz and 660 Hz, alternating every half second.
            let freq = if (due / 25).is_multiple_of(2) {
                440.0
            } else {
                660.0
            };
            let pcm: Vec<i16> = (0..960)
                .map(|_| {
                    phase += std::f32::consts::TAU * freq / 48_000.0;
                    if phase > std::f32::consts::TAU {
                        phase -= std::f32::consts::TAU;
                    }
                    (phase.sin() * 6000.0) as i16
                })
                .collect();
            let Ok(size) = encoder.encode(&pcm, &mut packet) else {
                continue;
            };
            if tx
                .send(Cmd::SendRoomAudio {
                    opus_data: packet[..size].to_vec(),
                })
                .await
                .is_err()
            {
                break;
            }
            sent += 1;
        }
        sent
    })
}

/// B's view of A's voice over one window.
#[derive(Default)]
struct VoiceWindow {
    frames: u64,
    lost: u64,
    max_gap: Duration,
    gaps_over_60ms: u64,
    last_seq: Option<u64>,
    last_at: Option<Instant>,
}

impl VoiceWindow {
    fn note(&mut self, seq: Option<u64>, at: Instant) {
        self.frames += 1;
        if let (Some(seq), Some(last)) = (seq, self.last_seq) {
            if seq > last + 1 {
                self.lost += seq - last - 1;
            }
        }
        if let Some(prev) = self.last_at {
            let gap = at - prev;
            // A pause between talkspurts is silence, not a stall.
            if gap >= Duration::from_secs(1) {
                self.last_seq = seq.or(self.last_seq);
                self.last_at = Some(at);
                return;
            }
            self.max_gap = self.max_gap.max(gap);
            if gap > Duration::from_millis(60) {
                self.gaps_over_60ms += 1;
            }
        }
        if seq.is_some() {
            self.last_seq = seq;
        }
        self.last_at = Some(at);
    }

    /// Start the next window, keeping the continuity markers.
    fn roll(&mut self) -> String {
        let line = format!(
            "voice A->B: {} frames, {} lost by seq ({:.1}%), max gap {} ms, {} gaps over 60 ms",
            self.frames,
            self.lost,
            100.0 * self.lost as f64 / (self.frames + self.lost).max(1) as f64,
            self.max_gap.as_millis(),
            self.gaps_over_60ms
        );
        *self = Self {
            last_seq: self.last_seq,
            last_at: self.last_at,
            ..Self::default()
        };
        line
    }
}

fn main() -> Result<()> {
    // Keep the managers' per-profile state out of the user's profile.
    let home = tempfile::tempdir()?;
    std::env::set_var(doubleslash_features::ENV_HOME, home.path());
    std::env::set_var(doubleslash_features::ENV_KEY_DIR, home.path());
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(home.path().to_path_buf()))
}

async fn run(home: PathBuf) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "doubleslash_client=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    let out =
        PathBuf::from(args.next().context(
            "usage: <out-dir> [size-bytes] [baseline-secs] [offer-ttl-secs] [tail-secs] [talk_ms:pause_ms]",
        )?);
    let size: u64 = args
        .next()
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(4 << 30);
    let baseline = Duration::from_secs(args.next().map(|v| v.parse()).transpose()?.unwrap_or(60));
    let offer_ttl: f64 = args.next().map(|v| v.parse()).transpose()?.unwrap_or(60.0);
    let tail = Duration::from_secs(args.next().map(|v| v.parse()).transpose()?.unwrap_or(20));
    // Talkspurt shape, `talk_ms:pause_ms`; `0` pause sends without a break.
    let (talk, pause) = match args.next() {
        Some(shape) => {
            let (t, p) = shape.split_once(':').context("talk_ms:pause_ms")?;
            (
                Duration::from_millis(t.parse()?),
                Duration::from_millis(p.parse()?),
            )
        }
        None => (Duration::from_millis(3000), Duration::from_millis(1500)),
    };
    let node_invite = std::env::var("DS_SUPERNODE_INVITE").context("set DS_SUPERNODE_INVITE")?;
    std::fs::create_dir_all(&out)?;

    let source = out.join("payload.bin");
    let source_for_hash = source.clone();
    let source_hash =
        tokio::task::spawn_blocking(move || make_payload(&source_for_hash, size)).await??;
    say!("source sha256 {source_hash}");

    let mut a = Session::start("A", &home.join("a")).await?;
    let mut b = Session::start("B", &home.join("b")).await?;
    let node = a.join_supernode(&node_invite).await?;
    b.join_supernode(&node_invite).await?;

    a.tx.send(Cmd::CreateRoom {
        supernode_id: node.clone(),
        room_name: format!("large file live {}", &stamp()[..8]),
        room_type: "private".into(),
        room_id: None,
        creator_id: None,
        materialize_only: false,
        invite_policy: "owner".into(),
        invite_token: String::new(),
        room_cert: String::new(),
    })
    .await?;
    let (cert_json, secret) = a
        .wait("room certificate", 30, |e| match e {
            Event::RoomCertificateLearned {
                room_cert,
                invite_token,
                ..
            } => Some((room_cert.clone(), invite_token.clone())),
            _ => None,
        })
        .await?;
    let cert = RoomCertificate::from_json_verified(&cert_json).context("certificate")?;
    let room = cert.room_id.clone();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    a.tx.send(Cmd::GenerateRoomInvite {
        supernode_id: node.clone(),
        room_id: room.clone(),
        room_name: cert.room_name.clone(),
        room_type: cert.room_type.clone(),
        invite_token: secret.clone(),
        space_root: String::new(),
        space_proof: String::new(),
        space_grant: String::new(),
        reply_tx,
    })
    .await?;
    let link = tokio::task::spawn_blocking(move || reply_rx.recv_timeout(Duration::from_secs(5)))
        .await??
        .context("room invite")?;
    std::fs::write(out.join("room-invite.txt"), &link)?;
    say!(
        "room {room} \"{}\"; invite in room-invite.txt",
        cert.room_name
    );

    a.join_room(&link, &node, &room, &secret).await?;
    b.join_room(&link, &node, &room, &secret).await?;

    let voicing = Arc::new(AtomicBool::new(true));
    let voice = spawn_voice(a.tx.clone(), Arc::clone(&voicing), talk, pause);
    say!(
        "A talks {} ms, pauses {} ms",
        talk.as_millis(),
        pause.as_millis()
    );
    let a_id = a.identity.public_id();
    let from_a = |peer: &str| peer.trim_end_matches('=') == a_id.trim_end_matches('=');

    b.wait(
        "A's first voice frame (room key installed)",
        60,
        |e| match e {
            Event::SfuAudioReceived { peer_id, .. } if from_a(peer_id) => Some(()),
            _ => None,
        },
    )
    .await?;
    say!("B hears A; baseline for {}s", baseline.as_secs());

    let mut window = VoiceWindow::default();
    let base_end = Instant::now() + baseline;
    while Instant::now() < base_end {
        if let Ok(Some(Event::SfuAudioReceived { peer_id, seq, .. })) =
            tokio::time::timeout(Duration::from_millis(200), b.events.recv()).await
        {
            if from_a(&peer_id) {
                window.note(seq, Instant::now());
            }
        }
    }
    say!("BASELINE {}", window.roll());

    let transfer_id = uuid::Uuid::new_v4().to_string();
    a.tx.send(Cmd::SendSfuFile {
        supernode_id: node.clone(),
        room_id: room.clone(),
        rel_path: "large-file-live.bin".into(),
        path: source.to_string_lossy().into_owned(),
        transfer_id: transfer_id.clone(),
        purpose: "room_file".into(),
        offer_ttl_secs: offer_ttl,
    })
    .await?;
    say!("A shared {size} bytes as {transfer_id}, offer window {offer_ttl}s");

    // A's events: drain so its channel never fills, and report its progress.
    let a_progress = Arc::new(parking_lot::Mutex::new(0.0f64));
    {
        let a_progress = Arc::clone(&a_progress);
        let transfer_id = transfer_id.clone();
        let mut events = std::mem::replace(&mut a.events, mpsc::channel(1).1);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    Event::FileProgress {
                        transfer_id: id,
                        progress,
                    } if id == transfer_id => *a_progress.lock() = progress,
                    Event::FileFailed {
                        transfer_id: id,
                        reason,
                        retryable,
                    } if id == transfer_id => {
                        say!("A FileFailed: {reason} (retryable={retryable})")
                    }
                    _ => {}
                }
            }
        });
    }

    let started = Instant::now();
    let mut next_report = started + Duration::from_secs(10);
    let mut b_progress = 0.0f64;
    let mut retries = 0u32;
    let mut accepted = false;
    let mut worst_lost_pct = 0.0f64;
    let mut worst_gap = Duration::ZERO;
    let mut total = VoiceWindow::default();
    let saved: PathBuf = loop {
        let event = tokio::time::timeout(Duration::from_millis(200), b.events.recv()).await;
        let now = Instant::now();
        if now >= next_report {
            let lost_pct = 100.0 * window.lost as f64 / (window.frames + window.lost).max(1) as f64;
            worst_lost_pct = worst_lost_pct.max(lost_pct);
            worst_gap = worst_gap.max(window.max_gap);
            say!(
                "t+{:>5}s A sent {:5.1}% B stored {:5.1}% retries {retries} | {}",
                (now - started).as_secs(),
                *a_progress.lock() * 100.0,
                b_progress * 100.0,
                window.roll()
            );
            next_report = now + Duration::from_secs(10);
        }
        let Ok(Some(event)) = event else { continue };
        match event {
            Event::SfuAudioReceived { peer_id, seq, .. } if from_a(&peer_id) => {
                window.note(seq, now);
                total.note(seq, now);
            }
            Event::FileOffered {
                transfer_id: id,
                is_self: false,
                ..
            } if id == transfer_id && !accepted => {
                accepted = true;
                b.tx.send(Cmd::AcceptRoomFile {
                    transfer_id: id.clone(),
                })
                .await?;
                say!("B accepted the offer");
            }
            Event::FileProgress {
                transfer_id: id,
                progress,
            } if id == transfer_id => b_progress = progress,
            Event::FileFailed {
                transfer_id: id,
                reason,
                retryable,
            } if id == transfer_id => {
                say!(
                    "B FileFailed after {}s: {reason} (retryable={retryable})",
                    started.elapsed().as_secs()
                );
                ensure!(retryable && retries < 5, "download failed: {reason}");
                retries += 1;
                b.tx.send(Cmd::RetryFile {
                    transfer_id: id.clone(),
                })
                .await?;
                say!("B pressed Retry ({retries})");
            }
            Event::FileComplete {
                transfer_id: id,
                payload,
                ..
            } if id == transfer_id => match payload {
                TransferPayload::SavedAt { path, len } => {
                    say!(
                        "B complete after {}s: {len} bytes at {path}",
                        started.elapsed().as_secs()
                    );
                    ensure!(len == size, "length {len}, expected {size}");
                    break PathBuf::from(path);
                }
                TransferPayload::Bytes(bytes) => {
                    bail!("a {}-byte file arrived inline", bytes.len())
                }
            },
            _ => {}
        }
    };
    let elapsed = started.elapsed();
    say!(
        "TRANSFER {size} bytes in {}s ({:.1} MB/s), {retries} retries",
        elapsed.as_secs(),
        size as f64 / elapsed.as_secs_f64() / 1e6
    );
    say!(
        "DURING TRANSFER voice A->B: {} frames, {} lost ({:.2}%), worst 10 s window {:.1}% lost, worst gap {} ms",
        total.frames,
        total.lost,
        100.0 * total.lost as f64 / (total.frames + total.lost).max(1) as f64,
        worst_lost_pct,
        worst_gap.max(window.max_gap).as_millis()
    );

    let check = saved.clone();
    let got_hash = tokio::task::spawn_blocking(move || hash_file(&check)).await??;
    let hash_ok = got_hash == source_hash;
    say!(
        "B sha256 {got_hash} ({})",
        if hash_ok { "matches" } else { "MISMATCH" }
    );
    std::fs::remove_file(&saved).with_context(|| format!("delete {}", saved.display()))?;
    say!("deleted B's copy");

    let tail_end = Instant::now() + tail;
    let mut after = VoiceWindow::default();
    while Instant::now() < tail_end {
        if let Ok(Some(Event::SfuAudioReceived { peer_id, seq, .. })) =
            tokio::time::timeout(Duration::from_millis(200), b.events.recv()).await
        {
            if from_a(&peer_id) {
                after.note(seq, Instant::now());
            }
        }
    }
    say!("AFTER {}", after.roll());
    voicing.store(false, Ordering::Relaxed);
    let sent = voice.await.unwrap_or(0);
    say!("A sent {sent} voice frames in all");
    let _ = a.tx.send(Cmd::Shutdown).await;
    let _ = b.tx.send(Cmd::Shutdown).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    ensure!(hash_ok, "hash mismatch");
    say!("PASS: transfer verified; read the voice lines above against the baseline");
    Ok(())
}
