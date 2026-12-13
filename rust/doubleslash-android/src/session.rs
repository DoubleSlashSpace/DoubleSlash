//! Session lifecycle — everything `nativeStart` sets up and `nativeStop` tears down.
//!
//! A session owns the tokio runtime the client core runs on, the three
//! on-disk stores, and the OS thread that pumps core events into Kotlin.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use doubleslash_client::call_controller::{CallCommand, CallController};
use doubleslash_client::chat_store::ChatStore;
use doubleslash_client::connection_manager::{
    ConnectionCommand, ConnectionEvent, ConnectionManager,
};
use doubleslash_client::identity::{self, Identity};
use doubleslash_client::peer_store::PeerStore;
use doubleslash_client::room_store::RoomStore;
use doubleslash_client::sfu_client::SfuClient;
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::event;
use crate::sink::EventSink;

/// A running client core.
/// How many unpolled game datagrams to hold before dropping the oldest.
///
/// A second or so at a typical game tick: enough to ride out a stalled poll,
/// short enough that a page which stopped polling does not accumulate stale
/// state it will act on when it resumes.
const PORTAL_DATAGRAM_QUEUE: usize = 64;

pub struct Session {
    /// Dropped last, on `stop`: dropping the runtime shuts down every spawned
    /// task, which closes the event channel and lets the pump thread finish.
    runtime: Runtime,
    pub cmd_tx: mpsc::Sender<ConnectionCommand>,
    pub call_tx: mpsc::Sender<CallCommand>,
    pub identity: Arc<Identity>,
    /// The Argon2id-derived key that opened (or sealed) `identity.dat`.
    ///
    /// Held so `identity.export_key` can hand it to Kotlin for the Android
    /// Keystore when - and only when - the user has asked to stay unlocked.
    /// It is the file key, not the passphrase: it opens this one identity on
    /// this one device and is worthless anywhere else.
    pub identity_key: [u8; 32],
    pub peer_store: Arc<RwLock<PeerStore>>,
    pub chat_store: Arc<ChatStore>,
    pub room_store: Arc<RwLock<RoomStore>>,
    /// Cached because `Identity::public_id` allocates and the chat path reads
    /// it for every outbound message.
    pub my_public_id: String,
    /// The live local video capture, if any.
    ///
    /// One at a time: the camera is a single device, and `AndroidCamera::open`
    /// refuses a second capture rather than silently stealing frames from the
    /// first.
    pub video: Arc<RwLock<Option<doubleslash_client::video::sender::VideoSender>>>,
    /// Inbound video: the peers the user chose to watch, and the decoder that
    /// exists only while there are any. Shared with the event pump, which is
    /// where frames arrive.
    pub video_in: crate::video::SharedInbound,
    /// A clone of the event sink, so a capture that dies on its own can say so.
    pub sink: EventSink,
    /// Where everything this client persists lives. Held because the portal
    /// cache and received files are written beside the stores.
    pub home_dir: PathBuf,
    /// Inbound portal game datagrams waiting to be polled.
    ///
    /// The web SDK polls (`pollDatagrams` every 33 ms) rather than being
    /// pushed to, so these are buffered here instead of being forwarded as
    /// events - a game at 30 frames a second would otherwise cross the JNI
    /// event pump continuously for no benefit.
    ///
    /// Bounded, oldest dropped: these are real-time frames, so a consumer that
    /// has stopped polling wants the newest state, not a backlog. That is the
    /// opposite of the file path, where dropping a chunk is data loss.
    pub portal_datagrams: Arc<Mutex<VecDeque<Vec<u8>>>>,
    /// Parent room for a create still in flight, keyed `supernode_id:room_name`.
    ///
    /// The supernode's `RoomCreated` reply carries the new room id but not the
    /// parent we asked for, so the intent has to be held between the request
    /// and the reply. Same approach as the desktop bridge's
    /// `pending_sub_room_parent`, and keyed the same way: a name is unique
    /// enough within one host for the moment a create is outstanding.
    pub pending_sub_room_parent: Arc<RwLock<HashMap<String, String>>>,
    /// Cluster rosters learned from `ClusterMembersUpdated`, keyed by the
    /// supernode that reported them.
    ///
    /// A cluster presents as one logical supernode, so the same room can be
    /// recorded under any member's id. Listing rooms without this shows one
    /// row per member instead of one per room, and misses hide state recorded
    /// against a sibling.
    pub cluster_members: Arc<RwLock<HashMap<String, Vec<String>>>>,
    /// Operator titles from `SupernodeInfo`, keyed by pad-normalized node id.
    /// The Rooms list names a node row with these, as the desktop does; the
    /// peer record of a node rarely has a handle.
    pub supernode_titles: Arc<RwLock<HashMap<String, String>>>,
    /// Supernodes with a live session, pad-normalized, kept from the
    /// connect and disconnect events. A screen that attaches to a session
    /// already running missed those events, so `supernode.list` reports this
    /// rather than leaving it to show "Offline" over a working connection.
    pub connected_supernodes: Arc<RwLock<HashSet<String>>>,
    /// The video codecs each peer advertised, from its capability announce.
    ///
    /// A direct call negotiates its codec from this; a peer missing here has
    /// not announced yet, which is "unknown", not "none".
    pub peer_video_codecs: PeerVideoCodecs,
    pump: Option<std::thread::JoinHandle<()>>,
    call_pump: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    /// Unlock (or create) the identity, open the stores, and start the core.
    ///
    /// `home_dir` is the app's private storage directory — everything the
    /// client persists lives under it. An empty `passphrase` means an
    /// unencrypted identity, matching the desktop client's "press Enter for no
    /// passphrase" path.
    ///
    /// `stored_key` is a previously exported file key, unsealed from the
    /// Android Keystore by the Kotlin side when the user turned on staying
    /// unlocked. When present the passphrase is not consulted at all; when it
    /// no longer opens the file (identity replaced, key stale) start-up fails
    /// so the caller falls back to prompting rather than silently running on a
    /// different identity.
    pub fn start(
        home_dir: &str,
        passphrase: &str,
        keyfile_path: &str,
        stored_key: Option<[u8; 32]>,
        sink: EventSink,
    ) -> anyhow::Result<Self> {
        let key_dir = doubleslash_client::backup::selected_profile(&PathBuf::from(home_dir))?;
        std::fs::create_dir_all(&key_dir)?;

        // The stores resolve their own default paths through
        // `Identity::default_key_dir()`, which reads this. Android has no
        // meaningful HOME, so it must be set before any store is opened.
        std::env::set_var("DOUBLESLASH_HOME", home_dir);

        let pending_sub_room_parent: Arc<RwLock<HashMap<String, String>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let portal_datagrams: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let (identity, identity_key) =
            unlock_identity(&key_dir, passphrase, keyfile_path, stored_key)?;
        let identity = Arc::new(identity);
        let my_public_id = identity.public_id();
        info!(
            "identity unlocked: {} ({})",
            my_public_id,
            identity.peer_id()
        );

        let peer_store = Arc::new(RwLock::new(PeerStore::open(&identity, None)?));
        let chat_store = Arc::new(ChatStore::open(&identity, None)?);
        let room_store = Arc::new(RwLock::new(RoomStore::open(&identity, None)?));
        adopt_shared_default_room_history(&chat_store, &peer_store.read());
        info!(
            "stores opened: {} peer(s), {} room definition(s)",
            peer_store.read().len(),
            room_store.read().list().len()
        );

        // A multi-thread runtime, as on the desktop: QUIC, the relay client,
        // and the audio pipeline all run concurrently and a current-thread
        // runtime would serialise them behind whichever one is blocking.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("doubleslash-core")
            .build()?;

        let device_id = if doubleslash_features::device::DEVICE_ROUTING_READY {
            Some(doubleslash_client::device::DeviceKey::load_or_create(&identity, &key_dir)?.id())
        } else {
            None
        };
        let (cmd_tx, event_rx, cm_fut) = ConnectionManager::split_with_device(
            Arc::clone(&identity),
            Arc::clone(&peer_store),
            device_id,
        );
        runtime.spawn(cm_fut);

        let (call_tx, call_events, call_fut) = CallController::split(Some(cmd_tx.clone()));
        runtime.spawn(call_fut);

        let (_sfu_tx, _sfu_events, sfu_fut) = SfuClient::split(Some(cmd_tx.clone()));
        runtime.spawn(sfu_fut);

        let cluster_members = Arc::new(RwLock::new(HashMap::new()));
        let supernode_titles = Arc::new(RwLock::new(HashMap::new()));
        let connected_supernodes = Arc::new(RwLock::new(HashSet::new()));
        let peer_video_codecs = PeerVideoCodecs::default();
        // The call controller has its own event channel, separate from the
        // connection manager's. Dropping it costs the real call state (the UI
        // is left guessing from signalling, and an answered call still reads
        // "calling"), the speaking indicators, and every capture error.
        let call_pump = spawn_call_event_pump(call_events, sink.clone())?;
        let sink_for_session = sink.clone();

        let video_in = crate::video::SharedInbound::default();
        let pump = spawn_event_pump(
            event_rx,
            sink,
            Arc::clone(&video_in),
            Arc::clone(&chat_store),
            key_dir.clone(),
            Arc::clone(&room_store),
            Arc::clone(&peer_store),
            Arc::clone(&pending_sub_room_parent),
            Arc::clone(&portal_datagrams),
            Arc::clone(&identity),
            cmd_tx.clone(),
            call_tx.clone(),
            Arc::clone(&cluster_members),
            Arc::clone(&supernode_titles),
            Arc::clone(&connected_supernodes),
            Arc::clone(&peer_video_codecs),
            my_public_id.clone(),
        )?;

        Ok(Self {
            runtime,
            cmd_tx,
            call_tx,
            identity,
            identity_key,
            peer_store,
            chat_store,
            room_store,
            my_public_id,
            home_dir: key_dir.clone(),
            pending_sub_room_parent,
            portal_datagrams,
            video: Arc::new(RwLock::new(None)),
            video_in,
            sink: sink_for_session,
            cluster_members,
            supernode_titles,
            connected_supernodes,
            peer_video_codecs,
            pump: Some(pump),
            call_pump: Some(call_pump),
        })
    }

    /// Every supernode id this profile might have filed a room under.
    ///
    /// The union of known supernodes and every cluster roster we have seen,
    /// because a room created against one member routinely comes back keyed to
    /// a sibling after a failover.
    pub fn known_supernode_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .peer_store
            .read()
            .supernodes()
            .iter()
            .map(|record| record.identity_pub.clone())
            .collect();

        for (host, members) in self.cluster_members.read().iter() {
            ids.push(host.clone());
            ids.extend(members.iter().cloned());
        }

        ids.sort();
        ids.dedup();
        ids
    }

    /// The history key for `room_id` as reached through `supernode_id`.
    pub fn room_history_key(&self, supernode_id: &str, room_id: &str) -> String {
        crate::command::room_history_key(
            &self.peer_store.read(),
            &self.cluster_members.read(),
            supernode_id,
            room_id,
        )
    }

    /// Queue a command for the connection manager.
    ///
    /// Returns `false` when the channel is full or closed. Callers surface
    /// that to the UI rather than retrying, so a wedged core shows up as a
    /// failed action instead of a silent no-op.
    pub fn send(&self, command: ConnectionCommand) -> bool {
        self.cmd_tx.try_send(command).is_ok()
    }

    pub(crate) fn reset_room_invites(
        &self,
        supernode_id: String,
        room_id: String,
    ) -> Result<(), String> {
        self.runtime
            .block_on(doubleslash_client::connection_manager::reset_room_invites(
                Arc::clone(&self.room_store),
                Arc::clone(&self.identity),
                self.cmd_tx.clone(),
                supernode_id,
                room_id,
            ))
    }

    /// Shut the core down and wait for the pump thread to finish.
    pub fn stop(mut self) {
        // Release the camera before anything else: the capture thread holds
        // the device, and a session that ends without stopping it leaves the
        // camera indicator lit on a phone with no call in progress.
        if let Some(video) = self.video.write().take() {
            video.stop();
        }
        // Taken out before the join so the lock is not held while the decode
        // thread winds down.
        let receiver = self.video_in.lock().take_receiver();
        drop(receiver);

        // Ask the manager to close cleanly first, so peers see a disconnect
        // rather than a dropped socket.
        let _ = self.cmd_tx.try_send(ConnectionCommand::Shutdown);

        // Dropping the runtime cancels the remaining tasks and closes the
        // event channel, which is what ends the pump loop.
        drop(std::mem::replace(
            &mut self.runtime,
            match tokio::runtime::Builder::new_current_thread().build() {
                Ok(rt) => rt,
                Err(e) => {
                    // Nothing to swap in; leave the original runtime to be
                    // dropped with the struct instead of aborting the process.
                    warn!("could not build placeholder runtime: {e}");
                    return;
                }
            },
        ));

        for (name, handle) in [
            ("core event", self.pump.take()),
            ("call event", self.call_pump.take()),
        ] {
            if let Some(handle) = handle {
                if handle.join().is_err() {
                    error!("{name} pump thread panicked");
                }
            }
        }
        info!("session stopped");
    }
}

/// Load the identity at `key_dir`, creating one on first launch.
fn unlock_identity(
    key_dir: &Path,
    passphrase: &str,
    keyfile_path: &str,
    stored_key: Option<[u8; 32]>,
) -> anyhow::Result<(Identity, [u8; 32])> {
    let exists = key_dir.join(identity::IDENTITY_FILENAME).exists();

    // A key from the Keystore skips Argon2id entirely - that is the whole
    // point of staying unlocked, and on a phone the 64 MiB hash is the slowest
    // thing in start-up.
    if let (true, Some(key)) = (exists, stored_key) {
        let identity = Identity::load_encrypted(&key, key_dir)
            .map_err(|e| anyhow::anyhow!("stored unlock key did not open the identity: {e}"))?;
        return Ok((identity, key));
    }

    // Text, keyfile, or both — `build_passphrase_material` concatenates the
    // passphrase with SHA-256 of the file, so the same identity opens on the
    // desktop with the same pair. An empty passphrase with no keyfile stays
    // legal: it is the unencrypted-identity path.
    let material = if keyfile_path.is_empty() {
        passphrase.as_bytes().to_vec()
    } else {
        doubleslash_client::crypto::build_passphrase_material(passphrase, keyfile_path)
            .map_err(|e| anyhow::anyhow!("could not read the keyfile: {e}"))?
    };

    if exists {
        return Identity::load_with_passphrase_keyed(&material, key_dir)
            .map_err(|e| anyhow::anyhow!("could not unlock identity: {e}"));
    }

    info!("no identity found — generating one");
    let fresh = Identity::generate();
    let (_, key) = fresh
        .save_encrypted_keyed(&material, key_dir)
        .map_err(|e| anyhow::anyhow!("could not save new identity: {e}"))?;
    Ok((fresh, key))
}

/// Start the thread that forwards core events to Kotlin.
///
/// This is a plain OS thread rather than a tokio task on purpose. Delivering
/// an event means calling into the JVM, which requires the calling thread to
/// stay attached — and tokio moves tasks between worker threads freely, so a
/// task would have to attach and detach around every single event.
#[allow(clippy::too_many_arguments)]
fn spawn_event_pump(
    mut event_rx: mpsc::Receiver<ConnectionEvent>,
    sink: EventSink,
    video_in: crate::video::SharedInbound,
    chat_store: Arc<ChatStore>,
    home_dir: PathBuf,
    room_store: Arc<RwLock<RoomStore>>,
    peer_store: Arc<RwLock<PeerStore>>,
    pending_sub_room_parent: Arc<RwLock<HashMap<String, String>>>,
    portal_datagrams: Arc<Mutex<VecDeque<Vec<u8>>>>,
    identity: Arc<Identity>,
    cmd_tx: mpsc::Sender<ConnectionCommand>,
    call_tx: mpsc::Sender<CallCommand>,
    cluster_members: Arc<RwLock<HashMap<String, Vec<String>>>>,
    supernode_titles: Arc<RwLock<HashMap<String, String>>>,
    connected_supernodes: Arc<RwLock<HashSet<String>>>,
    peer_video_codecs: PeerVideoCodecs,
    my_public_id: String,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("doubleslash-events".to_owned())
        .spawn(move || {
            let mut guard = match sink.attach() {
                Ok(g) => g,
                Err(e) => {
                    error!("could not attach event thread to the JVM: {e}");
                    return;
                }
            };

            while let Some(ev) = event_rx.blocking_recv() {
                route_media(&call_tx, &ev);
                route_video(&video_in, &ev);
                record_peer_codecs(&peer_video_codecs, &ev);
                persist_if_chat(&chat_store, &ev);
                // The built-in room's history is keyed by the node heading it.
                let history_key = |supernode_id: &str, room_id: &str| {
                    crate::command::room_history_key(
                        &peer_store.read(),
                        &cluster_members.read(),
                        supernode_id,
                        room_id,
                    )
                };
                persist_if_room_chat(&chat_store, &history_key, &ev);
                persist_if_room_file_offer(&chat_store, &history_key, &my_public_id, &ev);
                persist_if_room_created(
                    &room_store,
                    &pending_sub_room_parent,
                    &identity,
                    &cmd_tx,
                    &my_public_id,
                    &ev,
                );
                persist_if_room_invite_ready(&room_store, &ev);
                persist_if_room_cert(&room_store, &ev);
                persist_if_room_list(&room_store, &peer_store, &cluster_members, &ev);
                if let ConnectionEvent::RoomInviteReady { supernode_id, .. } = &ev {
                    // Joining doesn't reliably push a fresh roster back to the
                    // joiner on its own; ask so the accepted room's voice/text
                    // counts are right immediately instead of after the next
                    // reconnect.
                    let _ = cmd_tx.try_send(ConnectionCommand::RequestRoomList {
                        supernode_id: supernode_id.clone(),
                    });
                }

                if let ConnectionEvent::ClusterMembersUpdated {
                    supernode_id,
                    members,
                    ..
                } = &ev
                {
                    cluster_members
                        .write()
                        .insert(supernode_id.clone(), members.clone());
                    fold_default_room_history(
                        &chat_store,
                        &peer_store.read(),
                        &cluster_members.read(),
                        supernode_id,
                    );
                }
                if let ConnectionEvent::SupernodeInfoReceived {
                    supernode_id,
                    title,
                    ..
                } = &ev
                {
                    let title = title.trim();
                    if !title.is_empty() {
                        supernode_titles.write().insert(
                            supernode_id.trim_end_matches('=').to_owned(),
                            title.to_owned(),
                        );
                    }
                }

                // Remember which supernodes are up, for a screen that attaches
                // after these events went by (see `connected_supernodes`).
                match &ev {
                    ConnectionEvent::SupernodeConnected(id) => {
                        connected_supernodes
                            .write()
                            .insert(id.trim_end_matches('=').to_owned());
                    }
                    ConnectionEvent::SupernodeDisconnected(id) => {
                        connected_supernodes
                            .write()
                            .remove(id.trim_end_matches('='));
                    }
                    _ => {}
                }

                // Trade rooms with our other devices through each host we
                // reach; the manager spaces the sends.
                if let ConnectionEvent::SupernodeConnected(_) = &ev {
                    sync_own_rooms(&room_store, &cmd_tx, &my_public_id, true);
                }
                if let Some(removed) = merge_if_own_rooms(
                    &room_store,
                    &peer_store,
                    &cluster_members,
                    &identity,
                    &cmd_tx,
                    &my_public_id,
                    &ev,
                ) {
                    // `removed` names rooms another of our devices removed, so
                    // the UI can leave their voice and close them.
                    let removed: Vec<_> = removed
                        .iter()
                        .map(|(supernode_id, room_id)| {
                            serde_json::json!({ "supernode_id": supernode_id, "room_id": room_id })
                        })
                        .collect();
                    let event = serde_json::json!({ "event": "rooms_synced", "removed": removed });
                    sink.emit(&mut guard, &event.to_string());
                }

                queue_portal_datagram(&portal_datagrams, &ev);

                let outcome = persist_if_file_complete(
                    &chat_store,
                    &history_key,
                    &home_dir,
                    &my_public_id,
                    &ev,
                );

                // A save failure must not be reported as file_complete: the UI
                // drops the transfer, and the user would think the file landed.
                let Some(payload) = file_event_payload(&ev, outcome) else {
                    continue;
                };
                match serde_json::to_string(&payload) {
                    Ok(json) => sink.emit(&mut guard, &json),
                    Err(e) => warn!("could not encode event: {e}"),
                }
            }

            info!("event pump finished");
        })
}

/// Forward call-controller events to Kotlin.
///
/// A second thread rather than merging into the core pump: each needs its own
/// permanent JVM attachment, and merging two typed tokio channels would mean a
/// select loop inside a thread that is deliberately blocking.
fn spawn_call_event_pump(
    mut call_events: mpsc::Receiver<doubleslash_client::call_controller::CallEvent>,
    sink: EventSink,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("doubleslash-call-events".to_owned())
        .spawn(move || {
            let mut guard = match sink.attach() {
                Ok(g) => g,
                Err(e) => {
                    error!("could not attach call-event thread to the JVM: {e}");
                    return;
                }
            };

            while let Some(ev) = call_events.blocking_recv() {
                let Some(payload) = event::call_event_to_json(&ev) else {
                    continue;
                };
                match serde_json::to_string(&payload) {
                    Ok(json) => sink.emit(&mut guard, &json),
                    Err(e) => warn!("could not encode call event: {e}"),
                }
            }

            info!("call event pump finished");
        })
}

/// Per-peer advertised video codecs. See [`Session::peer_video_codecs`].
pub type PeerVideoCodecs =
    Arc<RwLock<HashMap<String, Vec<doubleslash_features::video_codec::VideoCodec>>>>;

/// Remember what video codecs a peer can run, from its capability announce.
fn record_peer_codecs(codecs: &PeerVideoCodecs, event: &ConnectionEvent) {
    let ConnectionEvent::CapabilityAnnounced { peer_id, caps_json } = event else {
        return;
    };
    let announced = doubleslash_client::video::codec::peer_codecs_from_caps_json(caps_json);
    let mut map = codecs.write();
    if announced.is_empty() {
        map.remove(peer_id);
    } else {
        map.insert(peer_id.clone(), announced);
    }
}

/// Hand inbound video to the decoder, and drop a peer's decoder the moment
/// their camera goes off.
///
/// Like audio, frames never become UI JSON; unlike audio, they are only kept
/// for peers the user asked to watch, which [`crate::video::Inbound`] decides.
fn route_video(video_in: &crate::video::SharedInbound, event: &ConnectionEvent) {
    match event {
        ConnectionEvent::VideoFrameReceived {
            peer_id,
            encoded,
            keyframe,
            codec,
            pts_us,
        } => video_in
            .lock()
            .submit(peer_id, encoded, *keyframe, *codec, *pts_us),
        ConnectionEvent::PeerVideoStateChanged {
            peer_id,
            active: false,
        } => video_in.lock().forget(peer_id),
        _ => {}
    }
}

/// Hand real-time media to the audio pipeline.
///
/// These events never reach Kotlin - they arrive hundreds of times a second
/// and the UI has no use for the bytes - but they still have to go
/// *somewhere*. Filtering them out of the JSON without routing them here is
/// what makes a call connect and stay silent: every inbound frame is dropped.
fn route_media(call_tx: &mpsc::Sender<CallCommand>, event: &ConnectionEvent) {
    if let ConnectionEvent::IdentityBlockResult {
        public_id,
        blocked: true,
        error,
        ..
    } = event
    {
        if error.is_empty() {
            for id in [
                public_id.clone(),
                format!("{}=", public_id.trim_end_matches('=')),
            ] {
                let _ = call_tx.try_send(CallCommand::RemovePeer { peer_id: id });
            }
        }
        return;
    }
    // `try_send` rather than blocking: the pump must keep draining the event
    // channel. A full audio queue means playout is already behind, and a
    // dropped frame there is concealed by the jitter buffer, whereas a stalled
    // pump would freeze chat and presence with it.
    let command = match event {
        ConnectionEvent::DirectAudioReceived { peer_id, opus_data } => {
            CallCommand::DirectAudioInbound {
                peer_id: peer_id.clone(),
                opus_data: opus_data.clone(),
            }
        }
        ConnectionEvent::SfuAudioReceived {
            peer_id,
            seq,
            opus_data,
        } => CallCommand::RoomAudioInbound {
            peer_id: peer_id.clone(),
            // Carried through so playout can drop the duplicate copies
            // multi-homing delivers; direct 1:1 audio has none to suppress.
            seq: *seq,
            opus_data: opus_data.clone(),
        },
        ConnectionEvent::ContentAudioReceived {
            peer_id,
            seq,
            pts_us,
            opus,
        } => CallCommand::ContentAudioInbound {
            peer_id: peer_id.clone(),
            seq: *seq,
            pts_us: *pts_us,
            opus: opus.clone(),
        },
        _ => return,
    };
    let _ = call_tx.try_send(command);
}

/// File the built-in room's shared history from before it was keyed per node
/// under the node this phone joined first. Does nothing once it has run.
fn adopt_shared_default_room_history(chat_store: &ChatStore, peers: &PeerStore) {
    let Some(first) = peers.first_joined_supernode_id() else {
        return;
    };
    let rosters = HashMap::new();
    let node = crate::command::room_node(peers, &rosters, &first).map_or(first, |(node, _)| node);
    if let Err(e) = chat_store.adopt_shared_default_room_history(&node) {
        warn!("could not file the public room's history under a node: {e}");
    }
}

/// Move built-in room history filed under a sibling onto the node heading
/// `supernode_id`'s cluster, now that its roster says which that is.
fn fold_default_room_history(
    chat_store: &ChatStore,
    peers: &PeerStore,
    rosters: &HashMap<String, Vec<String>>,
    supernode_id: &str,
) {
    let Some((node, members)) = crate::command::room_node(peers, rosters, supernode_id) else {
        return;
    };
    if let Err(e) = chat_store.fold_default_room_history(&node, &members) {
        warn!("could not fold the public room's history onto its node: {e}");
    }
}

/// The history key for a room as reached through a supernode
/// ([`crate::command::room_history_key`]).
type HistoryKey<'a> = dyn Fn(&str, &str) -> String + 'a;

/// Persist inbound room chat, so history survives leaving the room.
fn persist_if_room_chat(
    chat_store: &ChatStore,
    history_key: &HistoryKey<'_>,
    event: &ConnectionEvent,
) {
    use doubleslash_client::chat_store::{ChatMessage, MessageKind, MessageStatus};

    let ConnectionEvent::RoomChatMessage {
        supernode_id,
        room_id,
        sender_id,
        sender_handle,
        body,
        timestamp,
        message_id,
    } = event
    else {
        return;
    };

    let message_id = if message_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        message_id.clone()
    };

    // Multi-homing means the same frame is delivered once per attached cluster
    // member, so the id check is what keeps one message from being stored
    // three or four times.
    if chat_store
        .get_by_id(&message_id)
        .map(|found| found.is_some())
        .unwrap_or(false)
    {
        return;
    }

    let msg = ChatMessage {
        id: message_id,
        // Keyed on the room alone, as a room_id is already a hash over the
        // creator's public id and the room name; the built-in room, which
        // every node hosts as `default`, also by its node.
        peer_id: history_key(supernode_id, room_id),
        sender: sender_id.clone(),
        recipient: String::new(),
        body: body.clone(),
        timestamp: *timestamp,
        // A received sibling message is inbound for unread accounting. The
        // room UI derives authorship from sender_id independently.
        is_self: false,
        status: MessageStatus::Delivered,
        kind: MessageKind::Text,
        attachment_name: String::new(),
        attachment_path: String::new(),
        size_str: String::new(),
        status_note: String::new(),
        sender_handle: sender_handle.clone(),
    };
    if let Err(e) = chat_store.insert(&msg) {
        warn!("could not persist room chat: {e}");
    }
}

/// Buffer an inbound portal game datagram for the next poll.
///
/// `event::to_json` deliberately never renders these, so this is the only
/// path by which they reach the page.
fn queue_portal_datagram(queue: &Arc<Mutex<VecDeque<Vec<u8>>>>, event: &ConnectionEvent) {
    let ConnectionEvent::PortalGameDatagram { payload, .. } = event else {
        return;
    };

    let mut queue = queue.lock();
    if queue.len() >= PORTAL_DATAGRAM_QUEUE {
        queue.pop_front();
    }
    queue.push_back(payload.clone());
}

/// The one-line label a file shows as in chat, matching the desktop's icons.
pub(crate) fn attachment_label(
    kind: &doubleslash_client::chat_store::MessageKind,
    name: &str,
) -> String {
    use doubleslash_client::chat_store::MessageKind;
    match kind {
        MessageKind::Image => format!("🖼 {name}"),
        MessageKind::Video => format!("🎬 {name}"),
        _ => format!("📎 {name}"),
    }
}

/// What [`persist_if_file_complete`] did with one core event.
enum PersistOutcome {
    /// Not a completed file.
    Unrelated,
    /// Stored, or a completion that had no new bytes to write. The string is
    /// the absolute path, empty when this device already had the file.
    Stored(Option<String>),
    /// The bytes were verified and then could not be written.
    StoreFailed { transfer_id: String, reason: String },
}

/// Save a completed download and put it in the chat history.
///
/// Returns the absolute path the file ended up at, which the pump stamps onto
/// the outgoing event — the core hands the UI a payload it cannot serialise,
/// so without this Kotlin would be told a transfer finished and never told
/// where it landed.
///
/// Small files arrive as bytes and are written here under a name this device
/// generates. The wire transfer id stays the chat-row key and is not a path
/// component. A streamed file was already written and verified by the transfer
/// manager, and is left where it is rather than copied a second time.
fn persist_if_file_complete(
    chat_store: &ChatStore,
    history_key: &HistoryKey<'_>,
    home_dir: &Path,
    my_public_id: &str,
    event: &ConnectionEvent,
) -> PersistOutcome {
    use doubleslash_client::chat_store::{ChatMessage, MessageStatus};
    use doubleslash_client::file_transfer::TransferPayload;

    let ConnectionEvent::FileComplete {
        transfer_id,
        peer_id,
        room_id,
        supernode_id,
        rel_path,
        payload,
        ..
    } = event
    else {
        return PersistOutcome::Unrelated;
    };

    let saved_path = match payload {
        TransferPayload::SavedAt { path, .. } => path.clone(),
        TransferPayload::Bytes(bytes) => {
            let dir = home_dir.join("received");
            match save_received_bytes(&dir, rel_path, bytes) {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(reason) => {
                    warn!("{reason}");
                    return PersistOutcome::StoreFailed {
                        transfer_id: transfer_id.clone(),
                        reason,
                    };
                }
            }
        }
    };

    let byte_len = std::fs::metadata(&saved_path).map(|m| m.len()).unwrap_or(0);
    let kind = doubleslash_client::chat_store::message_kind_for_path(rel_path);

    // Room files belong to the room conversation, 1:1 files to the peer's.
    // The room key is the one `room.history` reads; the bare room id filed
    // downloads where no screen ever looks.
    let conversation = if room_id.is_empty() {
        peer_id.clone()
    } else {
        history_key(supernode_id, room_id)
    };

    let message_id = format!("xfer-{transfer_id}");
    let size_str = doubleslash_client::chat_store::format_byte_size(byte_len);
    // A room offer already put its bubble in history, without a path because
    // the bytes had not arrived. Fill the path in where the offer left it.
    // A row that has one is our own send, which must keep pointing at the
    // file we sent.
    if let Ok(Some(existing)) = chat_store.get_by_id(&message_id) {
        if existing.attachment_path.is_empty() {
            if let Err(e) = chat_store.update_attachment(&message_id, &saved_path, &size_str) {
                warn!("could not record the received file in history: {e}");
            }
        }
        return PersistOutcome::Stored(Some(saved_path));
    }

    let record = ChatMessage {
        id: message_id,
        peer_id: conversation.clone(),
        sender: peer_id.clone(),
        recipient: String::new(),
        body: attachment_label(&kind, rel_path),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        // Our other device's file is still ours.
        is_self: same_identity(peer_id, my_public_id),
        status: MessageStatus::Delivered,
        kind,
        attachment_name: rel_path.clone(),
        attachment_path: saved_path.clone(),
        size_str,
        status_note: String::new(),
        sender_handle: String::new(),
    };
    // Same reasoning as inbound chat: a re-delivered completion must not
    // re-key the row and move the file to the bottom of the conversation.
    if let Err(e) = chat_store.insert_new(&record) {
        warn!("could not record the received file in history: {e}");
    }

    PersistOutcome::Stored(Some(saved_path))
}

/// The event Kotlin should see for a completed file.
///
/// A storage failure replaces `file_complete`. The UI treats that event as
/// success and would otherwise drop the transfer with no error.
fn file_event_payload(
    event: &ConnectionEvent,
    outcome: PersistOutcome,
) -> Option<serde_json::Value> {
    match outcome {
        PersistOutcome::StoreFailed {
            transfer_id,
            reason,
        } => Some(serde_json::json!({
            "event": "file_failed",
            "transfer_id": transfer_id,
            "reason": reason,
            "retryable": false,
        })),
        PersistOutcome::Stored(path) => {
            let mut payload = event::to_json(event)?;
            if let Some(path) = path.filter(|path| !path.is_empty()) {
                payload["path"] = serde_json::Value::String(path);
            }
            Some(payload)
        }
        PersistOutcome::Unrelated => event::to_json(event),
    }
}

/// Write inline bytes under a name this device chose.
///
/// The wire transfer id is metadata on the chat row. Putting it in the path
/// let a sender aim the write outside `received` with `../` components.
fn save_received_bytes(dir: &Path, rel_path: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not save the received file: {e}"))?;
    let name = local_received_name(rel_path);
    let path = doubleslash_client::file_transfer::write_unique_file(dir, &name, bytes)
        .map_err(|e| format!("could not save the received file: {e}"))?;
    if !saved_path_is_inside(dir, &path) {
        let _ = std::fs::remove_file(&path);
        return Err(
            "could not save the received file: the path left the received folder".to_owned(),
        );
    }
    Ok(path)
}

/// `{local uuid}-{sanitised attachment name}`. The uuid is generated here.
fn local_received_name(rel_path: &str) -> String {
    let safe = doubleslash_client::file_transfer::safe_file_name(rel_path);
    let local = uuid::Uuid::new_v4().simple().to_string();
    format!("{local}-{safe}")
}

fn saved_path_is_inside(dir: &Path, path: &Path) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    path.starts_with(&dir) && path != dir
}

/// Pad-insensitive identity compare (URL-safe base64 with or without `=`).
fn same_identity(a: &str, b: &str) -> bool {
    !a.is_empty() && a.trim_end_matches('=') == b.trim_end_matches('=')
}

/// Put an inbound room file offer in the room's history, as the desktop does.
///
/// Room files are advertised and pulled, so this bubble is the only sign in
/// the room that a file exists until someone downloads it. Without it, a file
/// posted from the desktop — even by this identity — only ever showed as the
/// accept prompt. The row has no path yet; [`persist_if_file_complete`] fills
/// it in when the download lands.
fn persist_if_room_file_offer(
    chat_store: &ChatStore,
    history_key: &HistoryKey<'_>,
    my_public_id: &str,
    event: &ConnectionEvent,
) {
    use doubleslash_client::chat_store::{ChatMessage, MessageStatus};

    let ConnectionEvent::FileOffered {
        transfer_id,
        peer_id: room_id,
        rel_path,
        size,
        is_self,
        origin_id,
        supernode_id,
        ..
    } = event
    else {
        return;
    };
    // This device's own offer already has its row from `file.send_room`, and
    // an offer with no hosting supernode is a 1:1 one.
    if *is_self || supernode_id.is_empty() || room_id.is_empty() {
        return;
    }
    let kind = doubleslash_client::chat_store::message_kind_for_path(rel_path);
    let record = ChatMessage {
        id: format!("xfer-{transfer_id}"),
        peer_id: history_key(supernode_id, room_id),
        sender: origin_id.clone(),
        recipient: room_id.clone(),
        body: attachment_label(&kind, rel_path),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        is_self: same_identity(origin_id, my_public_id),
        status: MessageStatus::Delivered,
        kind,
        attachment_name: rel_path.clone(),
        attachment_path: String::new(),
        size_str: doubleslash_client::chat_store::format_byte_size(*size as u64),
        status_note: String::new(),
        sender_handle: String::new(),
    };
    if let Err(e) = chat_store.insert_new(&record) {
        warn!("could not record the room file offer in history: {e}");
    }
}

/// Persist a room the supernode just created for us.
///
/// Nothing else on Android writes to the room store — the rooms a phone lists
/// were put there by a desktop client and travelled with the identity — so
/// without this a room created here would show up once and vanish on restart.
///
/// Mirrors `bridge.rs`'s `RoomCreated` handler: skip rooms we already know
/// (a cluster replay or rematerialize re-announces them), persist the entry,
/// then adopt it into the Space tree and announce the signed root. The Space
/// half matters even though this client has no Space UI: a room outside the
/// tree cannot be admitted to by proof, so a phone-created room would behave
/// differently from a desktop-created one.
fn persist_if_room_created(
    room_store: &Arc<RwLock<RoomStore>>,
    pending_sub_room_parent: &Arc<RwLock<HashMap<String, String>>>,
    identity: &Arc<Identity>,
    cmd_tx: &mpsc::Sender<ConnectionCommand>,
    my_public_id: &str,
    event: &ConnectionEvent,
) {
    let ConnectionEvent::RoomCreated {
        supernode_id,
        room_id,
        room_name,
        room_type,
        invite_token,
    } = event
    else {
        return;
    };

    if supernode_id.is_empty() || room_id.is_empty() || room_id == "default" {
        return;
    }

    {
        let store = room_store.read();
        if store.get(supernode_id, room_id).is_some() {
            info!("ignoring RoomCreated for a room already in the store");
            return;
        }
    }

    let entry = doubleslash_client::room_store::RoomEntry::new(room_id, room_name)
        .with_type(if room_type.is_empty() {
            "public"
        } else {
            room_type
        })
        .with_supernode(supernode_id)
        .with_creator(my_public_id, true)
        .with_invite_token(invite_token)
        .with_invite_policy("owner");

    if let Err(e) = room_store.write().upsert(entry) {
        warn!("could not persist the created room: {e}");
        return;
    }

    let issued_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // The parent we asked for, if this create came from "inside" another
    // room. Removed rather than read: the intent belongs to one create.
    let parent_node_id = take_pending_parent(
        &mut pending_sub_room_parent.write(),
        supernode_id,
        room_name,
    );

    // Best-effort, exactly as on the desktop: a signing or persist hiccup
    // must not lose the room that was already created server-side.
    let adopted = room_store.write().adopt_room_into_space(
        my_public_id,
        supernode_id,
        room_id,
        room_name,
        room_type,
        &parent_node_id,
        issued_at,
        |b| identity.sign(b),
    );
    match adopted {
        Ok(root) => match serde_json::to_string(&root) {
            Ok(root_json) => {
                let _ = cmd_tx.try_send(ConnectionCommand::AnnounceSpaceRoot {
                    supernode_id: supernode_id.clone(),
                    root_json,
                });
            }
            Err(e) => warn!("could not encode the new space root: {e}"),
        },
        Err(e) => warn!("could not adopt the room into the space tree: {e}"),
    }
    sync_own_rooms(room_store, cmd_tx, my_public_id, true);
}

/// Persist a room reached through a pasted room-invite link (chat embed or
/// `AcceptInviteDialog`), mirroring the desktop bridge's `remember_room_in_store`
/// and `set_space_linkage`. Without this the room only ever lives in the
/// connection manager's transient `pending_room_invite_entries` map: the invite
/// embed's "Accept" flips to "Accepting…" and stays there forever because
/// `room.list` reads the on-disk store, which nothing ever wrote to.
fn persist_if_room_invite_ready(room_store: &Arc<RwLock<RoomStore>>, event: &ConnectionEvent) {
    let ConnectionEvent::RoomInviteReady {
        supernode_id,
        room_id,
        room_name,
        room_type,
        invite_token,
        parent_id,
        space_id,
    } = event
    else {
        return;
    };

    if supernode_id.is_empty() || room_id.is_empty() || room_id == "default" {
        return;
    }

    let entry = doubleslash_client::room_store::RoomEntry::new(room_id, room_name)
        .with_type(if room_type.is_empty() {
            "public"
        } else {
            room_type
        })
        .with_supernode(supernode_id)
        .with_creator("", false)
        .with_invite_token(invite_token)
        .with_invite_policy("");

    if let Err(e) = room_store.write().upsert(entry) {
        warn!("could not persist the accepted room invite: {e}");
        return;
    }

    if !parent_id.is_empty() || !space_id.is_empty() {
        if let Err(e) =
            room_store
                .write()
                .set_space_linkage(supernode_id, room_id, parent_id, space_id)
        {
            warn!("room_store set_space_linkage error: {e}");
        }
    }
}

/// Keep a room certificate the manager reports, with the secret it commits
/// to. The manager sends it after the `RoomCreated` or `RoomInviteReady` that
/// stored the room, so the room is there to keep it on.
fn persist_if_room_cert(room_store: &Arc<RwLock<RoomStore>>, event: &ConnectionEvent) {
    let ConnectionEvent::RoomCertificateLearned {
        room_cert,
        invite_token,
        ..
    } = event
    else {
        return;
    };
    if let Err(e) = room_store
        .write()
        .keep_reported_room_cert(room_cert, invite_token)
    {
        warn!("could not keep a room certificate: {e}");
    }
}

/// Send this device's rooms and Space trees to our other devices, as the
/// desktop bridge's `sync_own_rooms` does, so a room made on the phone shows
/// on the desktop. `reply_wanted` asks them to answer with theirs.
fn sync_own_rooms(
    room_store: &Arc<RwLock<RoomStore>>,
    cmd_tx: &mpsc::Sender<ConnectionCommand>,
    my_public_id: &str,
    reply_wanted: bool,
) {
    let snapshot = room_store.read().own_device_snapshot(my_public_id);
    let _ = cmd_tx.try_send(ConnectionCommand::SyncOwnRooms {
        snapshot,
        reply_wanted,
    });
}

/// Merge rooms another of our devices sent. Returns the rooms its removals
/// took off this phone when the room list changed, so the UI can reload it,
/// and `None` when nothing changed.
///
/// Announces any Space root the merge had to re-sign, unsubscribes the chat of
/// each removed room, and answers with our own snapshot when asked or when the
/// sender is behind.
fn merge_if_own_rooms(
    room_store: &Arc<RwLock<RoomStore>>,
    peer_store: &Arc<RwLock<PeerStore>>,
    cluster_members: &Arc<RwLock<HashMap<String, Vec<String>>>>,
    identity: &Arc<Identity>,
    cmd_tx: &mpsc::Sender<ConnectionCommand>,
    my_public_id: &str,
    event: &ConnectionEvent,
) -> Option<Vec<(String, String)>> {
    let ConnectionEvent::OwnRoomsReceived {
        snapshot,
        reply_wanted,
    } = event
    else {
        return None;
    };
    let issued_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let merged = {
        let peers = peer_store.read();
        let clusters = cluster_members.read();
        room_store.write().merge_own_device_snapshot(
            snapshot,
            my_public_id,
            |id| own_room_host(&peers, &clusters, id),
            |a, b| same_own_room_host(&clusters, a, b),
            issued_at,
            |b| identity.sign(b),
        )
    };
    let merged = match merged {
        Ok(merged) => merged,
        Err(e) => {
            warn!("could not merge rooms from another device: {e}");
            return None;
        }
    };
    for (supernode_id, root) in &merged.roots {
        match serde_json::to_string(root) {
            Ok(root_json) => {
                let _ = cmd_tx.try_send(ConnectionCommand::AnnounceSpaceRoot {
                    supernode_id: supernode_id.clone(),
                    root_json,
                });
            }
            Err(e) => warn!("could not encode a merged space root: {e}"),
        }
    }
    for (supernode_id, room_id) in &merged.removed {
        let _ = cmd_tx.try_send(ConnectionCommand::UnsubscribeRoomChat {
            supernode_id: supernode_id.clone(),
            room_id: room_id.clone(),
        });
    }
    if *reply_wanted || merged.sibling_behind {
        sync_own_rooms(room_store, cmd_tx, my_public_id, false);
    }
    if merged.changed {
        // Present the secret a sibling rotated. Until the manager holds that
        // certificate, a room message can pair the new store token with the
        // certificate the rotation replaced.
        for (room_cert, invite_token) in room_store.read().held_secret_rotations() {
            let _ = cmd_tx.try_send(ConnectionCommand::LearnRoomCredential {
                room_cert,
                invite_token,
            });
        }
    }
    merged.changed.then_some(merged.removed)
}

/// Save the rooms a supernode lists, as the desktop does, so a node shows its
/// rooms before this phone has created or joined any of them. A list from a
/// node this phone does not know is ignored.
fn persist_if_room_list(
    room_store: &Arc<RwLock<RoomStore>>,
    peer_store: &Arc<RwLock<PeerStore>>,
    cluster_members: &Arc<RwLock<HashMap<String, Vec<String>>>>,
    event: &ConnectionEvent,
) {
    let ConnectionEvent::RoomListReceived {
        supernode_id,
        rooms_json,
    } = event
    else {
        return;
    };
    let Some(host) = own_room_host(&peer_store.read(), &cluster_members.read(), supernode_id)
    else {
        return;
    };
    let rooms = match serde_json::from_str::<serde_json::Value>(rooms_json) {
        Ok(rooms) => rooms,
        Err(e) => {
            warn!("could not read a room list: {e}");
            return;
        }
    };
    if let Err(e) = room_store.write().sync_from_room_list(&host, &rooms) {
        warn!("could not save a room list: {e}");
    }
}

/// The id to file a synced room under, or `None` for a supernode this phone
/// does not know and so could not list the room for.
///
/// A trusted supernode files under its identity, as `RoomCreated` does. A
/// cluster member learned only from a roster keeps the id it came with.
fn own_room_host(
    peers: &PeerStore,
    clusters: &HashMap<String, Vec<String>>,
    id: &str,
) -> Option<String> {
    if let Some(canon) = peers.resolve_supernode_identity_pub(id) {
        return Some(canon);
    }
    let bare = id.trim_end_matches('=');
    clusters
        .iter()
        .any(|(host, members)| {
            host.trim_end_matches('=') == bare
                || members.iter().any(|m| m.trim_end_matches('=') == bare)
        })
        .then(|| id.to_owned())
}

/// Whether two supernode ids name one host: the same node, or two members of
/// one cluster, under which the same room may be filed.
fn same_own_room_host(clusters: &HashMap<String, Vec<String>>, a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('='), b.trim_end_matches('='));
    a == b
        || clusters.iter().any(|(host, members)| {
            let set: Vec<&str> = std::iter::once(host)
                .chain(members)
                .map(|id| id.trim_end_matches('='))
                .collect();
            set.contains(&a) && set.contains(&b)
        })
}

/// The parent a sub-room create asked for, keyed `"{supernode_id}:{room_name}"`.
///
/// The create names the supernode the way the app spelled it (its hex
/// `peer_id`), but `RoomCreated` comes back under the node's signing identity
/// — and in a cluster possibly a sibling's. An exact-key lookup therefore
/// missed, and the room was filed at the top of the Space instead of under its
/// parent. Fall back to the room name, which the reply does carry verbatim.
fn take_pending_parent(
    pending: &mut HashMap<String, String>,
    supernode_id: &str,
    room_name: &str,
) -> String {
    if let Some(parent) = pending.remove(&format!("{supernode_id}:{room_name}")) {
        return parent;
    }
    let key = pending
        .keys()
        .find(|k| k.split_once(':').is_some_and(|(_, name)| name == room_name))
        .cloned();
    key.and_then(|k| pending.remove(&k)).unwrap_or_default()
}

/// Persist inbound chat to the local history before the UI hears about it.
///
/// Order matters: the UI reloads history from the store on the back of these
/// events, so writing after emitting would race a fast reader into showing a
/// message that is not yet saved.
fn persist_if_chat(chat_store: &ChatStore, event: &ConnectionEvent) {
    use doubleslash_client::chat_store::{ChatMessage, MessageKind, MessageStatus};

    match event {
        ConnectionEvent::ChatMessage {
            peer_id,
            message_id,
            body,
            timestamp,
            sender_handle,
        } => {
            let msg = ChatMessage {
                id: message_id.clone(),
                peer_id: peer_id.clone(),
                sender: peer_id.clone(),
                recipient: String::new(),
                body: body.clone(),
                timestamp: *timestamp,
                is_self: false,
                status: MessageStatus::Delivered,
                kind: MessageKind::Text,
                attachment_name: String::new(),
                attachment_path: String::new(),
                size_str: String::new(),
                status_note: String::new(),
                sender_handle: sender_handle.clone(),
            };
            // `insert_new`, not `upsert`: history is ordered by rowid, and a
            // re-delivered frame replacing the row would re-key it to the end
            // of the conversation.
            if let Err(e) = chat_store.insert_new(&msg) {
                warn!("could not persist inbound chat: {e}");
            }
        }
        ConnectionEvent::ChatAck {
            message_id,
            peer_id: _,
        } => {
            if let Err(e) = chat_store.update_status(message_id, MessageStatus::Delivered) {
                warn!("could not record chat ack: {e}");
            }
        }
        ConnectionEvent::ChatSendFailed {
            message_id, reason, ..
        } => {
            if let Err(e) = chat_store.update_status_note(message_id, MessageStatus::Failed, reason)
            {
                warn!("could not record chat failure: {e}");
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_sub_room_keeps_its_parent_when_the_reply_names_the_node_differently() {
        // The create was keyed by the hex peer id; the reply names the node by
        // its signing identity. The parent must still be found, once.
        let mut pending = HashMap::new();
        pending.insert("0a1b2c:General".to_owned(), "awols-place".to_owned());
        assert_eq!(
            super::take_pending_parent(&mut pending, "O6EyR6uleEne", "General"),
            "awols-place"
        );
        assert!(pending.is_empty());
        assert_eq!(
            super::take_pending_parent(&mut pending, "O6EyR6uleEne", "General"),
            ""
        );
    }

    #[test]
    fn an_exact_match_wins_and_other_rooms_are_left_alone() {
        let mut pending = HashMap::new();
        pending.insert("node:General".to_owned(), "a".to_owned());
        pending.insert("node:Lounge".to_owned(), "b".to_owned());
        assert_eq!(
            super::take_pending_parent(&mut pending, "node", "General"),
            "a"
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(
            super::take_pending_parent(&mut pending, "node", "Other"),
            ""
        );
    }
    use super::*;
    use doubleslash_client::call_controller::CallCommand;

    /// A downloaded room file has to land under the key `room.history` reads.
    /// The bare room id filed it in a conversation no screen loads, so the
    /// file arrived and never got a bubble.
    #[test]
    fn a_received_room_file_is_filed_in_the_room_history() {
        let dir = std::env::temp_dir().join(format!(
            "doubleslash-android-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = Identity::generate();
        let store = ChatStore::open(&identity, Some(&dir.join("chat.db"))).unwrap();
        let event = ConnectionEvent::FileComplete {
            transfer_id: "t1".to_owned(),
            peer_id: "origin".to_owned(),
            room_id: "r1".to_owned(),
            supernode_id: "sn".to_owned(),
            purpose: "room_file".to_owned(),
            payload: doubleslash_client::file_transfer::TransferPayload::Bytes(b"hi".to_vec()),
            rel_path: "a.txt".to_owned(),
        };

        let PersistOutcome::Stored(Some(saved)) = persist_if_file_complete(
            &store,
            &|_, room| doubleslash_client::chat_store::room_history_id("", room),
            &dir,
            "me",
            &event,
        ) else {
            panic!("saved");
        };
        assert!(!saved.is_empty());
        let history = store
            .get_history(
                &doubleslash_client::chat_store::room_conversation_id("r1"),
                0,
            )
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, "xfer-t1");
        assert_eq!(history[0].attachment_path, saved);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file our desktop posts to a room gets its bubble here as soon as it is
    /// offered — ours, with nothing on disk yet — and the download then fills
    /// in that same bubble rather than adding another.
    #[test]
    fn our_other_devices_room_file_is_a_bubble_before_and_after_download() {
        let dir = std::env::temp_dir().join(format!(
            "doubleslash-android-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = Identity::generate();
        let store = ChatStore::open(&identity, Some(&dir.join("chat.db"))).unwrap();
        let me = "our-id=";
        let key = doubleslash_client::chat_store::room_conversation_id("r1");
        let plain_key =
            |_: &str, room: &str| doubleslash_client::chat_store::room_history_id("", room);

        persist_if_room_file_offer(
            &store,
            &plain_key,
            me,
            &ConnectionEvent::FileOffered {
                transfer_id: "t2".to_owned(),
                peer_id: "r1".to_owned(),
                rel_path: "photo.jpg".to_owned(),
                size: 2,
                purpose: "room_file".to_owned(),
                is_self: false,
                origin_id: "our-id".to_owned(),
                supernode_id: "sn".to_owned(),
            },
        );
        let offered = store.get_history(&key, 0).unwrap();
        assert_eq!(offered.len(), 1);
        assert!(offered[0].is_self, "our other device's file is ours");
        assert!(offered[0].attachment_path.is_empty());

        let PersistOutcome::Stored(Some(saved)) = persist_if_file_complete(
            &store,
            &plain_key,
            &dir,
            me,
            &ConnectionEvent::FileComplete {
                transfer_id: "t2".to_owned(),
                peer_id: "our-id".to_owned(),
                room_id: "r1".to_owned(),
                supernode_id: "sn".to_owned(),
                purpose: "room_file".to_owned(),
                payload: doubleslash_client::file_transfer::TransferPayload::Bytes(b"hi".to_vec()),
                rel_path: "photo.jpg".to_owned(),
            },
        ) else {
            panic!("saved");
        };
        let done = store.get_history(&key, 0).unwrap();
        assert_eq!(done.len(), 1, "the download fills in the offer's bubble");
        assert_eq!(done[0].attachment_path, saved);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wire transfer id is metadata. Directory components in it must not
    /// choose where the bytes are written, and two copies of one attachment
    /// name must both survive.
    #[test]
    fn a_hostile_transfer_id_cannot_leave_the_received_folder() {
        let dir = std::env::temp_dir().join(format!(
            "doubleslash-android-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = Identity::generate();
        let store = ChatStore::open(&identity, Some(&dir.join("chat.db"))).unwrap();
        let transfer_id = "../../outside\\..\\pwned";
        let save = |id: &str, bytes: &[u8]| {
            let event = ConnectionEvent::FileComplete {
                transfer_id: id.to_owned(),
                peer_id: "origin".to_owned(),
                room_id: String::new(),
                supernode_id: String::new(),
                purpose: "file".to_owned(),
                payload: doubleslash_client::file_transfer::TransferPayload::Bytes(bytes.to_vec()),
                rel_path: "../secret.txt".to_owned(),
            };
            let PersistOutcome::Stored(Some(saved)) =
                persist_if_file_complete(&store, &|peer, _| peer.to_owned(), &dir, "me", &event)
            else {
                panic!("saved");
            };
            saved
        };
        let first = save(transfer_id, b"secret");
        let second = save("other-id", b"second");
        let received = dir.join("received").canonicalize().unwrap();
        for (saved, bytes) in [(&first, &b"secret"[..]), (&second, &b"second"[..])] {
            let path = std::path::PathBuf::from(saved).canonicalize().unwrap();
            assert!(path.starts_with(&received), "{path:?} escaped {received:?}");
            assert_eq!(path.parent().unwrap(), received);
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.ends_with("-secret.txt"), "name was {name}");
            assert!(!name.contains(transfer_id));
            assert!(!name.contains('/') && !name.contains('\\'));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        assert_ne!(first, second);
        let row = store
            .get_by_id(&format!("xfer-{transfer_id}"))
            .unwrap()
            .unwrap();
        assert_eq!(row.id, format!("xfer-{transfer_id}"));
        assert_eq!(row.attachment_path, first);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A full disk, or a `received` path that is not a directory, is a failed
    /// download. The UI must not be told the transfer completed.
    #[test]
    fn a_failed_inline_save_is_a_failed_download() {
        let dir = std::env::temp_dir().join(format!(
            "doubleslash-android-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("received"), b"not a directory").unwrap();
        let identity = Identity::generate();
        let store = ChatStore::open(&identity, Some(&dir.join("chat.db"))).unwrap();
        let event = ConnectionEvent::FileComplete {
            transfer_id: "t-full".to_owned(),
            peer_id: "origin".to_owned(),
            room_id: String::new(),
            supernode_id: String::new(),
            purpose: "file".to_owned(),
            payload: doubleslash_client::file_transfer::TransferPayload::Bytes(b"hi".to_vec()),
            rel_path: "a.txt".to_owned(),
        };
        let outcome =
            persist_if_file_complete(&store, &|peer, _| peer.to_owned(), &dir, "me", &event);
        let payload = file_event_payload(&event, outcome).expect("event");
        assert_eq!(payload["event"], "file_failed");
        assert_eq!(payload["transfer_id"], "t-full");
        assert_eq!(payload["retryable"], false);
        let reason = payload["reason"].as_str().unwrap();
        assert!(
            reason.contains("could not save the received file"),
            "{reason}"
        );
        assert!(store.get_by_id("xfer-t-full").unwrap().is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The regression this exists for: filtering media out of the event JSON
    /// without routing it here made calls connect, signal correctly, and stay
    /// completely silent - every inbound frame was dropped, with no error
    /// anywhere. A wiring bug, not a logic bug, so only a wiring test catches
    /// it.
    #[test]
    fn inbound_direct_audio_reaches_the_call_controller() {
        let (tx, mut rx) = mpsc::channel(8);
        route_media(
            &tx,
            &ConnectionEvent::DirectAudioReceived {
                peer_id: "peer-a".to_owned(),
                opus_data: vec![1, 2, 3],
            },
        );

        match rx.try_recv() {
            Ok(CallCommand::DirectAudioInbound { peer_id, opus_data }) => {
                assert_eq!(peer_id, "peer-a");
                assert_eq!(opus_data, vec![1, 2, 3]);
            }
            _ => panic!("direct audio must be handed to the call controller"),
        }
    }

    #[test]
    fn inbound_room_audio_reaches_the_call_controller() {
        let (tx, mut rx) = mpsc::channel(8);
        route_media(
            &tx,
            &ConnectionEvent::SfuAudioReceived {
                peer_id: "peer-b".to_owned(),
                seq: Some(42),
                opus_data: vec![9],
            },
        );

        match rx.try_recv() {
            Ok(CallCommand::RoomAudioInbound {
                peer_id,
                seq,
                opus_data,
            }) => {
                assert_eq!(peer_id, "peer-b");
                // Without the sequence number the playout side cannot tell a
                // multi-homed duplicate from a distinct frame.
                assert_eq!(seq, Some(42));
                assert_eq!(opus_data, vec![9]);
            }
            _ => panic!("room audio must be handed to the call controller"),
        }
    }

    #[test]
    fn non_media_events_are_not_routed_to_audio() {
        let (tx, mut rx) = mpsc::channel(8);
        route_media(&tx, &ConnectionEvent::PeerConnected("peer".to_owned()));
        assert!(
            rx.try_recv().is_err(),
            "only media belongs on the call-controller channel",
        );
    }

    #[test]
    fn shared_audio_preserves_its_sequence_and_capture_time() {
        let (tx, mut rx) = mpsc::channel(1);
        let event = ConnectionEvent::ContentAudioReceived {
            peer_id: "presenter".into(),
            seq: 42,
            pts_us: 120_000,
            opus: vec![1, 2, 3],
        };
        assert!(event::to_json(&event).is_none());
        route_media(&tx, &event);
        match rx.try_recv().unwrap() {
            CallCommand::ContentAudioInbound {
                peer_id,
                seq,
                pts_us,
                opus,
            } => {
                assert_eq!(peer_id, "presenter");
                assert_eq!(seq, 42);
                assert_eq!(pts_us, 120_000);
                assert_eq!(opus, [1, 2, 3]);
            }
            _ => panic!("shared audio must reach its separate playout queue"),
        }
        // Backpressure must not stall the event pump or overwrite queued audio.
        route_media(&tx, &event);
        route_media(&tx, &event);
        assert!(matches!(
            rx.try_recv(),
            Ok(CallCommand::ContentAudioInbound { .. })
        ));
        assert!(rx.try_recv().is_err());
    }

    /// The pump must keep draining the event channel even when playout is
    /// behind. A dropped frame is concealed by the jitter buffer; a stalled
    /// pump would freeze chat and presence along with the audio.
    #[test]
    fn a_full_audio_queue_drops_rather_than_blocking() {
        let (tx, _rx) = mpsc::channel(1);
        for _ in 0..8 {
            route_media(
                &tx,
                &ConnectionEvent::SfuAudioReceived {
                    peer_id: "peer".to_owned(),
                    seq: None,
                    opus_data: vec![0],
                },
            );
        }
        // Reaching here without blocking is the assertion.
    }

    fn clusters() -> HashMap<String, Vec<String>> {
        HashMap::from([(
            "node-a=".to_owned(),
            vec!["node-b".to_owned(), "node-c".to_owned()],
        )])
    }

    #[test]
    fn synced_rooms_file_under_known_hosts_only() {
        let dir = std::env::temp_dir().join(format!(
            "doubleslash-android-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = Identity::generate();
        let mut peers = PeerStore::open(&identity, Some(&dir.join("peers.dat"))).unwrap();
        peers.upsert(doubleslash_client::peer_store::PeerRecord {
            peer_id: "0a1b".to_owned(),
            identity_pub: "trusted-node".to_owned(),
            is_supernode: true,
            ..Default::default()
        });
        let clusters = clusters();
        assert_eq!(
            own_room_host(&peers, &clusters, "0a1b").as_deref(),
            Some("trusted-node"),
            "a trusted node files under its identity"
        );
        assert_eq!(
            own_room_host(&peers, &clusters, "node-b=").as_deref(),
            Some("node-b="),
            "a roster-learned member keeps its id"
        );
        assert_eq!(own_room_host(&peers, &clusters, "stranger"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cluster_members_are_one_host_for_synced_rooms() {
        let clusters = clusters();
        assert!(same_own_room_host(&clusters, "node-a", "node-c="));
        assert!(same_own_room_host(&clusters, "node-b", "node-b="));
        assert!(!same_own_room_host(&clusters, "node-a", "elsewhere"));
    }
}
