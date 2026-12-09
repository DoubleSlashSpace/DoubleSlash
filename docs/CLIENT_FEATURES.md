# Client Feature Reference

The desktop client is the reference implementation. This document says what it
does, feature by feature, so a second client — Android today, others later —
can be measured against it rather than guessed at.

It is deliberately *not* an architecture document. [ARCHITECTURE.md](ARCHITECTURE.md)
explains how the pieces fit and how data flows; [ANDROID.md](ANDROID.md) covers
the JNI boundary and the Android build. This one answers: **what can a user do,
what does the core already provide, and does my client have it yet?**

## How to read it

Every feature area lists three things:

| Field | Meaning |
|---|---|
| **Core** | The module in `rust/doubleslash-client/src/`. Shared by every client — if it is here, you do not reimplement it, you expose it. |
| **Desktop** | The `#[qinvokable]` methods on `AppBridge` (`src/ui/bridge.rs`) and the QML that drives them. Named entry points below are examples, not a frozen API inventory. |
| **Android** | The command name in `rust/doubleslash-android/src/command.rs` (`KNOWN_COMMANDS`), or what is missing. |

The core is the same Rust library in both clients. A feature missing on Android
is almost never missing from the core — it is missing a command, a UI, or both.
That distinction is the point of this document, so it is called out per feature.

---

## The client contract

Things every client must get right, regardless of platform.

### Identity forms are not interchangeable

An identity is one Ed25519 keypair (`identity.rs`). It surfaces as three
strings, and mixing them up is the most common cross-client bug:

| Form | Encoding | Produced by | Used for |
|---|---|---|---|
| `public_id` | URL-safe base64 **with padding** — ends in `=` | `derive_public_id` | Signaling, room membership, peer records, ACLs |
| `peer_id` | Hex SHA-256 of the public key | `derive_peer_id` | Stable short identifier, chat store keys, UI |
| `fingerprint` | Colon-separated hex of the 32 public key bytes | `Identity::fingerprint` | Human verification only |

`crypto::b64url_decode` accepts **padded or un-padded** input, so parsing is
forgiving and emitting is not. Do not assume the form you received is the form
the next hop wants. The invite handshake is the live example: ephemeral X25519
public keys go on the wire **un-padded** (`b64url_encode_nopad` in
`connection_manager/manager/invite.rs`), while `public_id` is padded. A client
that round-trips one through the other's encoding produces IDs that compare
unequal to the same key.

### The identity file

`identity.dat` is AES-256-GCM over the Ed25519 seed, keyed by Argon2id
(t=3, m=64 MiB, p=4) over the passphrase, with `public_id` as AAD. Version 2.
The KDF parameters live in the file and are floor-checked on load — a file
claiming weaker parameters than the current minimum is rejected as tampered
rather than honoured.

Two things follow for any client:

* **Never store the passphrase.** To skip the prompt, protect the *derived* key
  (`load_with_passphrase_keyed` / `save_encrypted_keyed` hand it back) in the OS
  keyring or Keystore. That key can unlock a copy of the matching identity file;
  it remains sensitive recovery material even though it is not the passphrase.
* **A keyfile can substitute for or augment the passphrase.**
  `crypto::build_passphrase_material` concatenates the text with SHA-256 of a
  keyfile. Both clients expose passphrase and keyfile unlock.

### Local stores

Peer and room records are encrypted files (`peers.dat`, `my_rooms.dat`);
chat history is SQLite with encrypted message fields. Accepted device registries
use a separate encrypted-row SQLite database, `device-trust.db`. These are
client-owned stores. `Identity::default_key_dir()` resolves `DOUBLESLASH_KEY_DIR`,
then `DOUBLESLASH_HOME`, then `~/.doubleslash`, and applies `active-profile`.
Android must select its app-private collection root before opening stores.
The desktop keeps one process for that directory. A second launch of the same
profile exits; another profile directory can run beside it.

### Transport

`connection_manager/` owns signaling (WebSocket to a supernode), QUIC peer
sessions, and the invite handshake. `connection_fallback.rs` decides direct
versus relayed. A client does not implement transport; it starts the manager
and consumes its events.

---

## Feature areas

### 1. Identity and unlock

Create or unlock an identity at start-up; optionally stay unlocked.

* **Core** — `identity.rs`. Passphrase and/or keyfile, OS keyring helpers
  (`keyring_store_aes_key` / `keyring_load_aes_key` / `keyring_delete_aes_key`).
* **Desktop** — `unlockWithPassphraseAndFile(passphrase, keyfile, remember)`,
  `lockIdentityAndQuit`. `PassphraseDialog.qml`. Auto-unlock stores the derived
  key in Windows Credential Manager / macOS Keychain / the Linux Secret Service
  via the `keyring` crate, opt-in per unlock and cleared when unticked.
* **Android** — `identity.info`, `identity.export_key`, `identity.set_handle`. The `keyring` crate has
  no Android backend, so the Kotlin side seals the exported key with an
  AndroidKeyStore AES-GCM key (`IdentityVault.kt`). Keyfiles are supported:
  the picked document is staged into the sandbox first, because the core reads
  the file itself rather than taking bytes.

### 2. Peers and trust

The peer list is the client's own record of who it trusts.

Both clients offer **Block/Unblock** on room members, whether trusted or not,
and list them under **Settings → Privacy → Blocked people**. You can also block
from a room-chat message: click or tap the other author's
avatar for **Block/Unblock**, including on saved messages and file attachments.
Own avatars have no block action. A separate identity
denial map in encrypted `peers.dat` persists blocks without creating contacts;
unblocking a stranger grants no trust. Legacy peer blocks migrate into it and
remain when a contact is removed. Portable backups carry it; live device sync
does not. On this device, new direct contact, room chat/file offers, voice,
video/shared audio and trust requests from that identity are suppressed. Active
transfers with them stop. Room membership and key exchange remain unchanged,
including when the blocked member is the elected keyer. Plain **Block** preserves
history. **Block and purge messages** requires confirmation and additionally
clears this device's entire private conversation (including your replies) and only
that person's messages from all saved rooms. **Purge messages** is also available
for already blocked people, including in Settings. Other authors' room messages,
downloaded files and remote copies remain. Blocking does not prevent them
receiving your shared-room content.

* **Core** — `peer_store.rs`: add, `remove`, `remove_by_any_id`, block state,
  display names, per-peer audio preferences.
* **Desktop** — `selectPeer`, `removePeer`, `blockPeer`, `unblockPeer`,
  `peerDisplayName`, `clearPeerHistory`, `setPeerAudioPref`,
  `applyPeerAudioPrefs`. Right-click context menu in `PeerList.qml`.
* **Android** — `peer.list`, `peer.block` (optional `purge_messages` intent),
  `peer.unblock`, `peer.remove`, `chat.clear`, `chat.purge_blocked`.
  Long-press a peer row for Block/Unblock, Remove, or Clear chat history; removal confirms
  first, and blocked peers are labelled in the list. `audio.peer_pref` supplies
  per-member voice mute/volume. Peer display-name editing is not exposed.

**Clear chat history** deletes both incoming and outgoing messages for that
direct conversation on this device only. Both clients refresh the open chat
immediately after a successful clear; other conversations and the peer's copy
remain. Desktop also resets the unread badge and history pagination. Android
serializes history reads with clears so an old page cannot restore deleted rows.

### 3. Invites

The only way a peer relationship starts. Shareable HTTPS fragment links wrap
the native `d://` / `doubleslash://` invite carrying ephemeral X25519 material.
The signed handshake can use direct or supernode signaling paths.

The manager records every personal invite it mints (`issued_invites`). The
inviter side of the handshake admits a joiner only by redeeming one of those
(single use, within its 15 minutes) or when the joiner is already trusted.
Anything else gets an `InviteHandshakeReject`. The joiner reports the refusal
only if no accept follows within a few seconds, because another device signed
in as the inviter may be the one that minted the invite. Invites are held in
memory only, so links minted before a restart stop working.

* **Core** — `connection_manager/manager/invite.rs`.
* **Desktop** — `generateInvite`, `copyInvite`, `pasteInvite`. The invite popup
  can show that same link as a QR symbol (`qrRows`). It does not mint another invite.
* **Android** — `invite.generate`, `invite.accept`, `qr.rows`, plus a `d://` intent
  filter so a tapped link opens the app. Links that arrive before unlock are
  held and replayed. The invite dialog can show the same link as a QR symbol.

**Trust invites.** You can offer a room member you do not yet trust a personal
invite without leaving the room. The core
(`connection_manager/manager/trust_invite.rs`) mints an ordinary invite and
wraps it in a signed `TrustRequest`. It seals that to the member inside an
`EncryptedSignal`, so the supernode cannot redeem the invite. The receiver
checks four things:

* the message came sealed;
* the sender is a current member of the room it names;
* we hold no record of the sender;
* the invite was minted by the sender and is still live.

Offers are rate-limited per sender and in total. Accepting is `AcceptInvite`
with the carried URL.

* **Desktop** — `sendTrustInvite`, `trustInviteResult`, `trustInviteReceived`
  (`TrustInviteDialog.qml`).
* **Android** — `room.trust_invite`, the `trust_invite_result` and
  `trust_invite_received` events, and `invite.accept` to answer.

### 4. Direct chat

* **Core** — `chat_store.rs`. Persistent history, delivery acks, failure state,
  unread counts, retention trimming.
* **Desktop** — `sendChat`, `sendTyping`, `deleteMessage`, `retryMessage`,
  `loadMoreHistory`, `clearUnread`, `getStoredMessageCount`,
  `purgeAllChatHistory`, `trimMessagesByAge`, `trimMessagesByCount`.
* **Android** — `chat.history`, `chat.send`, `chat.mark_read`,
  `chat.unread_total`, `chat.typing`, `chat.delete`, `chat.retry`,
  `chat.purge_all`, `chat.trim`. Long-press a bubble for Copy / Try again /
  Delete, with retry offered only on your own failed messages; Settings carries
  purge and age trimming. `chat.trim` folds the desktop's two trim invokables
  into one command with `days` and `keep_per_peer` bounds.

Both clients pin **Message myself** above trusted contacts. It uses `core.chat.v1`
to send live text to other connected devices of the same root identity. Own-chat
frames must be sealed, signed, fresh, targeted at our identity and from another
non-empty device; acknowledgements target the source device. Own-device presence
supplies the other-device count and never feeds contact presence. Local history
is separate from contacts; this entry has no calls, file sending, offline delivery,
history synchronization or automatic replies.

### 5. Rooms

Multi-party chat and voice hosted by a supernode. End-to-end encrypted with
sender keys (`group_key.rs`), so the supernode fans out ciphertext it cannot
read.

* **Core** — `room_store.rs`, `group_key.rs`, `sfu_client.rs`.
* **Desktop** — `createRoom`, `createSubRoom`, `joinRoom`,
  `joinRoomWithVoice`, `leaveRoom`, `removeRoom`, `deleteRoom`, `subscribeRoomChat`,
  `sendRoomChat`, `loadRoomChatHistory`, `generateRoomInvite`,
  `generateRoomInviteForPeer`. Accepting a room invite opens the room's text
  chat; voice starts from the room's call icon. `subscribeRoomChat` presents a
  private room's stored invite token before it subscribes.
* **Room certificates** — the owner's client signs one for each room it
  creates; both clients store it with the room and attach it to every room
  request, so any member brings back a room a supernode has forgotten.
* **Android** — `room.list`, `room.create`, `room.join`, `room.leave`,
  `room.hide`, `room.unhide`, `room.delete`, `room.chat.subscribe`, `room.chat.unsubscribe`,
  `room.chat.send`, `room.history`, `room.request_list`, `room.voice.join`,
  `room.voice.leave`, `room.invite`. Opening a room sends `room.chat.subscribe`
  only. `room.join` is the voice join, sent when voice starts. `room.create` takes an optional
  `parent_room_id`. A shareable link carries a Space inclusion proof and no
  grant. `room.invite` with `peer_id` adds an owner-signed SpaceGrant for that
  contact, the same link the desktop's `generateRoomInviteForPeer` copies.
  Press and hold a room for Join Voice Room, Copy Room Invite, Invite
  Contact to Room, Hide room, and Remove room. Hide room only takes it off
  this device's list. Remove room deletes it here and on our other devices,
  and asks whether to also delete this device's chat history for it. The built-in default room has no Remove item.

  `persist_if_room_created` in `session.rs` persists a newly created room,
  adopts it into its Space tree and announces the signed root. Room-list
  arrivals also persist definitions through `RoomStore::sync_from_room_list`;
  own-device sync merges definitions and removals. These paths must retain
  hidden state and must not turn a reconnect replay into an explicit re-add.

Hiding is local-only and exists on both clients — the room stays on the
supernode and other members are unaffected. Desktop Hide also leaves that
room's voice and unsubscribes its chat; Android Hide only writes the local
tombstone. Remove leaves/unsubscribes on both clients and syncs the removal
to own devices. Room history uses `chat_store::room_history_id`: user-created
rooms follow the room ID; `default` is scoped to its node/cluster representative.

### 6. Spaces

A signed Merkle tree over nested rooms: rooms can contain rooms, the root is
signed, and admission is proved against it rather than asserted.

* **Core** — `space.rs` (Layer 1: nested tree, signed-root sync, proof-based
  admission).
* **Desktop** — nested room UI; membership proofs on join.
* **Android** — nested room list and sub-room creation.

  Two things were already true before any Android work, and are worth knowing
  before you build this for another client. **Proof-carrying joins are handled
  by the core, not the client**: `handle_accept_room_invite` stashes the
  invite's space creds and `send_room_join` attaches them to the `SfuJoin`
  single-use, so any client that forwards a `d://…room#…` link to
  `AcceptInvite` gets proof-based admission for free. And **`room.list`
  already carries the nesting** — `space_id` and `parent_id` are stamped onto
  the stored entry by `adopt_room_into_space` — so a flat list is a UI choice,
  not a data gap.

  What a client does have to supply is the parent for a create it initiates:
  the supernode's `RoomCreated` reply carries the new room id but not what you
  asked to nest it under, so the intent is held between request and reply
  (`pending_sub_room_parent`, keyed `supernode_id:room_name`, the same shape
  the desktop bridge uses).

### 7. Direct voice calls

* **Core** — `call_controller.rs` (lifecycle state machine), `aec.rs`,
  jitter buffering, Opus via `doubleslash-opus`.
* **Desktop** — `startCall`, `acceptCall`, `rejectCall`, `endCall`, `setMuted`,
  plus the full audio stack: `listAudioDevices`, `setAudioDevices`,
  `setInputVolume`, `setOutputVolume`, `startMicTest`, `stopMicTest`,
  `testSpeaker`, `stopSpeakerTest`, `setVoiceActivation`, `setNoiseStrength`,
  `setJitterDepth`, `setVoiceBitrate`, `setDecoderComplexity`, `enablePtt`,
  `disablePtt`.
  Decoder complexity is 0–10 and local to this device (5 is Deep PLC).
  Mic test and the speaker-test tone stop when Settings closes or the Audio
  section is no longer showing.
* **Android** — `call.start`, `call.accept`, `call.reject`, `call.end`,
  `audio.start`, `audio.stop`, `audio.set_muted`, `audio.tune`. The last takes
  input/output gain, noise suppression and strength, bitrate ceiling, voice
  activation, and `decoder_complexity` as optional fields — they are set
  together from one screen, and the call controller persists none of them, so
  the client re-applies on every start. No device selection (the platform
  picks), no mic test, no PTT, and no jitter-depth control — that one has no
  `CallCommand` behind it.

`ndk_context` must be initialised in `nativeStart` before any audio starts, or
cpal's Oboe backend panics and takes the call controller with it.

### 8. Room voice

Same audio pipeline, fanned out by the supernode's SFU instead of sent
peer-to-peer, sealed under the room sender key.

* **Desktop** — `joinRoomWithVoice`, the Rooms tree (`RoomTree.qml`,
  `RoomTreeMember.qml`) and `VoiceDock`. Each room lists a Voice leaf and a
  Text-only leaf from the `voice_members` / `text_members` the bridge adds to
  its sidebar entry. The voice count opens the voice list and hides once
  that list is open; the Voice leaf keeps the count, and the chevron toggles
  the list. The text-only
  leaf stays shut until that row's text count is clicked. While you are in
  that room's voice and nobody is left text-only, that count stays and lists
  the voice roster, so it can still be opened onto who is in the room. The open room's
  header uses the same green call icon and the same two counts; each count
  reveals that list in the tree. On the rooms list the green join handset is
  drawn while the pointer is over that room or while that room is the open
  one; the hang-up on the live voice room stays visible and is the marker
  that this room is the one we are voicing. That hang-up is a solid danger
  square with the X cut out of it, the same mark as the voice dock's Leave. Supernode rows start in name
  order. Move up and Move down on a node's menu save that order in the shared
  room-list JSON (`nodes`); the rooms under a node keep their own sort. The live session's
  leaf is drawn from `roomModel`, so it
  carries levels and per-member mute and volume.
* **Android** — `room.voice.join`, `room.voice.leave`, the same tree
  (`ui/RoomTree.kt`), and `VoiceDock` at the foot of every screen. The voice
  count opens the voice list and hides once that list is open, and the text count opens the text list, as on
  the desktop. While you are in that room's voice and nobody is left
  text-only, the text count stays and lists who is in the room. The room screen joins voice with the same green call icon and
  shows the same two counts; each count opens the Members sheet on that list.
  The rooms list draws the green join handset only for the open room and keeps
  the hang-up on the live voice room. That hang-up is a solid danger square
  with the X cut out of it, the same mark as the voice dock's Leave, and it
  is the marker that this room is the one we are voicing. A supernode row's long-press moves that
  node up or down, saved as `nodes` in the same room-list JSON the desktop
  uses. Long-press still offers Join Voice Room.
  The sheet shows that room's two leaves
  with the same rows.
  Speaking rings come from `remote_speaking` / `local_speaking`; per-member
  mute and volume go through `audio.peer_pref`.

### 9. Video

* **Core** — `video/`: camera capture, codec seam (VP9 and VP8 everywhere via
  `doubleslash-vpx`, H.264 via Media Foundation on Windows), fragmentation over
  datagrams, picture-in-picture compositing before encode. Rooms default to VP9
  and fall back to VP8 on a device that cannot encode it in real time.
* **Desktop** — `setVideoEnabled`, `setVideoPreviewEnabled`, `listVideoDevices`,
  `listVideoCodecs`, `setVideoAdaptiveBitrate`, `setVideoSubscriptions`, plus
  screen share, a pop-out video window, and full screen for that window.
* **Android** — `video.start`, `video.stop`, with CameraX capture feeding
  `nativeSubmitCameraFrame`. Receiving is opt-in per peer from the Rooms tree or
  call card: `video.watch` sets which senders are forwarded and decoded,
  and frames are drawn into a `TextureView` through
  `nativeAttachVideoSurface`. Sends VP9 into rooms and negotiates direct calls;
  decodes VP9 and VP8, so only a desktop that chose H.264 shows no picture.
  No screen share.

### 10. Content audio and A/V sync

Sending the audio a machine is *playing* alongside video, and holding video to
meet it.

* **Core** — `content_audio.rs`, `content_capture.rs`, `content_sender.rs`,
  `content_playout.rs`, `media_clock.rs`, `media_sync.rs`.
* **Desktop** — `setContentAudioEnabled`, `setContentAudioPref`,
  `setContentAudioViewers`. Capture is WASAPI loopback, Windows-only.
* **Android** — no capture source. Incoming shared audio goes directly from
  `session.rs` to `CallController::ContentAudioInbound`, preserving sequence
  and PTS for reordering, mixing and the per-sender video playout anchor.
  Gain follows the watched-peer set independently of voice mute. Video and
  shared-audio playback still need physical-device acceptance.

### 11. File transfer

* **Core** — `file_transfer.rs`. Streaming to 4 GiB, quota-gated through the
  feature registry, direct (`core.file.v1`) and room (`room.file.v1`) paths.
  Room files are advertised then pulled rather than pushed. The originator
  refuses a request for an offer it withdrew or let expire. A pull that goes
  30 seconds without a chunk re-asks from the first missing chunk. When every
  chunk is already stored and COMPLETE has not arrived, the re-ask uses
  `total_chunks` and the sender answers with COMPLETE only. The
  bytes already stored are kept, up to three times. The next quiet window keeps the
  partial and offers Retry (`retryFile` / `file.retry`), which starts another
  cycle. Hash, size, and protocol failures still discard the partial.
  Each streamed download creates a separate `.part` file in the download
  directory, including when two local profiles receive the same offer.
  Active transfers use an idle timeout rather than the offer's one-hour age;
  decompression and reconstructed delta output remain capped at 8 MiB.
* **Desktop** — `sendFile`, `acceptFile`, `rejectFile`, `retryFile`,
  `sendRoomFile`, `acceptRoomFile`, `declineRoomFile`, `openContainingFolder`.
  A picture sent from this device is drawn from the local file as soon as the
  offer is in the chat. The transfer card stays underneath until the send
  finishes or fails. A received picture appears once its download has a path.
* **Android** — `file.send`, `file.accept`, `file.reject`, `file.cancel`,
  `file.retry`, plus `file.send_room`, `file.accept_room`, `file.decline_room`.
  The room path is advertise-then-pull: nothing moves until a member accepts, so accepting is a
  request back to the originator rather than a local decision, and declining
  tells nobody.

  Two Android-specific constraints shape this. A SAF `content://` uri cannot be
  handed to the core — the core streams from a path for the length of the
  transfer, and the picker's grant does not last that long — so `FileStaging`
  copies a picked document into the sandbox first, and copies a finished
  download back out to wherever the user saves it. And `FileComplete` carries a
  payload that cannot cross the JNI boundary, so `persist_if_file_complete`
  writes it, records it in chat history, and stamps the path onto the event.

### 12. Supernodes and clusters

Several supernodes can present as one logical node; a room recorded under any
member must resolve to the same place, and sessions fail over between members.

* **Core** — `cluster.rs`, `quic_relay_client.rs`, `connection_fallback.rs`.
* **Desktop** — `isKnownSupernode`, `removeSupernode`, `resolveSupernodeNodeId`,
  `clusterRepresentative`, `configureDirectP2p`, `openNodePortal`,
  `renameSupernode`. Settings > Network > Your servers embeds SSH deployment,
  updates, lifecycle, clustering and existing-deployment import through
  `supernode_admin::AdminService`; see [the manager guide](supernode-manager.md).
* **Android** — `supernode.list`, `supernode.rename` and `supernode.remove`, surfaced in Settings
  with the cluster size beside each node. Adding one is still done by accepting
  its invite, as on the desktop. Removing leaves the rooms it hosted in the
  store so re-adding finds them again. Both clients group rooms per node/cluster,
  keep unrelated nodes' rooms separate even when IDs match, and support local
  node names, folds and saved node order. Android SSH administration is unfinished.

### 13. Connection state

* **Core** — `session_state.rs`, `connection_fallback.rs`. Direct-versus-relay
  decisions, per-peer session scalars, online presence.
* **Desktop** — `ConnectionStatsChip`, `StatsPanel`, `SessionBanner`.
* **Android** — an online dot per peer. An online row and the open chat say
  Direct when that peer has a live QUIC session, with that peer's own ping, or
  Relayed plus the name of the supernode carrying them, with that node's ping.
  The open chat draws that ping as the desktop connection chip, with "relay"
  when a supernode is carrying the chat. Tapping it opens ping, loss, jitter,
  bandwidth, quality, and path.
  A node whose QUIC relay is up is preferred over one that is only on its
  WebSocket. The peer id is not on the row; long-press still copies it.
  Supernode rows and the open room keep their own ping. The voice dock still
  shows Direct, Relayed, or Offline during a call. There is no list-wide
  connection strip.

### 14. Portal and web apps

`d://` pages hosted by a supernode, with a JS SDK that reaches the
client's QUIC channels — the multiplayer game demos run on this.

* **Core** — `web_app_client.rs` (`web.host.app.v1`), `ui/scheme.rs`.
* **Desktop** — `openNodePortal`, `DoubleSlashWebView.qml` (Qt WebEngine).
* **Android** — a `WebView` reached from a supernode row in Settings.
  `portal.fetch` answers every request the WebView makes, because a
  `d://` URL is not fetchable by a browser: there is no such network
  protocol, and the page is served over the identity QUIC relay. Bodies run to
  32 MB, so a fetch is written to a cache file and the reply carries the path —
  `shouldInterceptRequest` wants a stream anyway.

  `portal.open` / `portal.send` / `portal.poll` / `portal.close` back the game
  channel. The web SDK **polls** (`pollDatagrams` every 33 ms) rather than being
  pushed to, so inbound datagrams are buffered in the session and drained by
  the poll instead of crossing the JNI event pump — `event::to_json` already
  refused to render them. The queue is bounded and drops oldest: these are
  real-time frames, so a page that stopped polling wants current state, not a
  backlog. That is the opposite of the file path, where a dropped chunk is data
  loss.

  `addJavascriptInterface` can only pass strings, so `PortalBridge.BOOTSTRAP_JS`
  builds the promise-shaped `window.doubleslash` the SDK awaits on top of the
  string calls. Every bridge call returns JSON rather than throwing: an
  exception across that boundary reaches the page as a bare "Error", losing
  what the core said.

### 15. Plugins and feature modules

Bespoke `x.*` namespaces, discovered and instantiated at run time, with signed
manifests (`MANIFEST_SCHEMA_VERSION`) and trust gating for non-first-party
code.

* **Core** — `plugin_manager.rs`, `plugin_runtime.rs`, `feature_trust.rs`.
* **Desktop** — plugin discovery and lifecycle; attestation policy in settings.
* **Android** — **nothing**.

### 16. Ollama

A local LLM as a feature module, optionally auto-replying in direct chats or
rooms.

* **Core** — `ollama_module.rs` (`x.ollama.v1`).
* **Desktop** — `askOllama`, `cancelOllama`, `fetchOllamaModels`, with base URL,
  model, system prompt, auto-respond, and `ollama_tools_enabled` toggles in
  settings. When tools are on, auto-reply chat advertises client-control
  functions (list peers/rooms, send chat, join/leave voice, start/end/accept
  calls, accept invites, speak, view_image) and runs them through the same
  connection/call commands as the UI. Inbound raster images are auto-accepted
  when the assistant is on and attached to the auto-reply turn (or via
  `view_image`). With `ollama_file_sharing_enabled` (off by default, needs
  tools) it also gets `send_file` and `list_shareable_files`: these re-share
  chat attachments by `xfer-…` id, or send a file from `ollama_share_folder`,
  which `ollama_share.rs` enforces on each file's real path. The sent message
  is recorded under its `xfer-…` id, like a desktop send. Voice audio is
  spoken only when the model calls `speak`,
  not on every text reply. Off by default; the Bobert headless launcher turns tools
  and voice on. Prefer a tools-capable model. `ollama_voice_enabled` speaks
  auto-replies and `speak` tool lines into the live capture path via Windows
  SpeechSynthesizer (48 kHz PCM injected into Opus). Optional
  `ollama_stt_model` transcribes remote speakers through local Ollama
  `/v1/audio/transcriptions` and feeds that text into auto-reply. The model
  picker lists installed models
  with size, context, capabilities (tools / vision / thinking), and a chat vs
  vision grouping; GPU vs CPU-split is shown when Ollama currently has the
  model loaded. The in-app `askOllama` single-shot query path does not run
  tools.
* **Android** — **nothing**.

### 17. Avatars and handles

Identity-derived avatars, so a peer looks the same everywhere without anyone
hosting an image.

* **Core** — `avatar_config.rs`.
* **Desktop** — `avatarSvg`, `avatarTintColor`, `avatarImageSmooth`,
  `setAvatarConfigJson`, `broadcastAvatarConfig`, `broadcastAvatarConfigToAll`,
  `broadcastHandleToAll`.
* **Android** — `avatar.svg` returns the core-rendered SVG and tint; the peer
  list draws it beside the status dot.

  The SVG is parsed rather than reimplemented. The colour rules (islands,
  dual-hue modes, shade modes) are intricate enough that a second
  implementation would drift, and an avatar that differs between a peer's
  desktop and phone is worse than none. `Avatar.kt`'s parser is deliberately
  strict — it expects the fixed shape `build_avatar_svg` emits and falls back
  to a flat tint rather than guessing, so a change there surfaces as a plain
  square instead of a wrong picture.

  `avatar.set_config` stores the config on our own peer record — the same place
  the handle lives, and the place `avatar.svg` already reads a peer's config
  from — then broadcasts it, because peers cache it. The editor previews
  through `avatar.svg` with an explicit config, so what it shows is what peers
  will draw. It exposes grid, shading, dual-hue and islands; the remaining
  knobs are refinements that need a bigger screen to be worth the space.

### 18. Updates

* **Core** — `github_updater.rs`, polling GitHub Releases.
* **Desktop** — `applyUpdate`, `setAutomaticUpdateChecks`; hands off to
  `doubleslash-installer` when unpackaged. An MSIX process skips GitHub checks
  and installer handoffs; Microsoft Store delivers its updates.
* **Android** — not applicable in this form; distribution is the store or a
  sideloaded APK.

### 19. Desktop-only platform integration

`platform.rs`, `uri_scheme.rs`, `taskbar_badge.rs`, `upnp.rs`. Protocol
registration (`registerUriScheme` / `unregisterUriScheme`), desktop shortcuts
(`createDesktopShortcuts`, `removeDesktopShortcuts`, `hasDesktopShortcuts`),
taskbar unread and missed-call badges, tray and minimise behaviour, UPnP port
mapping, ringtone.

The Android equivalents are different mechanisms for the same jobs: an intent
filter for the URI scheme, a foreground service for session survival, and
notification channels for unread state.

### 20. Settings

The desktop persists settings (`ui/settings_model.rs`) covering
audio devices and tuning, video codec/resolution/fps/bitrate, relay and UPnP,
theme, notifications, tray and window geometry, Ollama, attestation policy,
update checks, onboarding state, and `icon_pack_dir` (a folder of replacement
SVGs or PNGs named like those SVGs; the phone does not load it) and
`icon_scale_percent` (desktop icon size, −50 to +200; the phone keeps its own
sizes). Empty `audio_input_device` /
`audio_output_device` follow the OS default, including when it changes during
a call; a named device stays pinned.

**Android uses separate device preferences.** `AppSettings` (SharedPreferences)
holds camera facing, speaker routing, input/output gain, voice activation,
noise strength, bitrate, decoder complexity, theme/skin, text scale, date format,
room ordering and opt-in room alerts; the display name is *not*
there — it lives on the identity's own peer record via `identity.set_handle`,
because peers cache their copy of it and every outbound message already reads
the sender handle from that record. The rest of the desktop's list is device
pickers, window geometry and tray behaviour that a phone either decides for
itself or does not have.

A client adding more should check whether the setting needs a core command
(`audio.tune` already exposes gain, noise, bitrate and decoder complexity), a
platform route (`AudioRouter`), or only local UI state. Android still has no
desktop-style device picker, PTT or jitter-depth control.

---

## Parity at a glance

| Feature | Desktop | Android |
|---|---|---|
| Identity create / unlock | Passphrase + keyfile | Passphrase + keyfile |
| Stay unlocked | OS keyring, opt-in | AndroidKeyStore, opt-in |
| Peer list / presence | Yes | Yes |
| Peer block / unblock | Yes | Yes |
| Peer remove | Yes | Yes |
| Invites generate / accept | Yes | Yes |
| Direct chat | Full | Full, minus per-peer clear |
| Message myself | Live text, local history | Live text, local history |
| Backup / restore | Encrypted archive, selectable profiles | Same archive through document picker |
| Own-device rooms / removals | Sealed sync; hide stays local | Sealed sync; hide stays local |
| Rooms join / leave / chat | Yes | Yes |
| Room create | Yes | Yes |
| Sub-rooms | Yes | Yes |
| Room invites | Link + per-peer grant | Link + per-peer grant |
| Room hide | Yes | Yes |
| Spaces (nested, proof admission) | Yes | Nested list, sub-rooms, proof joins |
| Direct voice | Full stack + tuning | Call, mute, gain/noise/bitrate |
| Room voice | Yes | Yes |
| Video send | Camera + screen share | Camera only |
| Video receive | Implemented; media acceptance pending | Opt-in VP9/VP8; device acceptance pending |
| Content audio / A/V sync | Windows capture; shared receive/sync pipeline | Receive/sync implemented; device acceptance pending; no capture |
| File transfer | Direct + room | Direct + room |
| Supernode / cluster management | List, rename, remove; SSH administration | List, rename and remove; no SSH administration |
| Portal / web apps | Yes | Pages + game channel |
| Plugins (`x.*`) | Yes | **No** |
| Ollama | Yes | **No** |
| Avatars / handles | Yes, editable | Yes, editable |
| Settings | Desktop preferences | Camera, routing, voice tuning, history, theme/skin, text, room order/alerts |

---

## Traps that bite second clients

1. **ID encoding.** Padded `public_id` versus hex `peer_id` versus un-padded
   ephemeral keys. Decode leniently, emit exactly.
2. **`DOUBLESLASH_HOME` before any store.** The stores resolve their own paths;
   set it first or they land somewhere unwritable.
3. **Cluster fan-out duplicates rooms.** Group by the canonical node/cluster
   representative, then deduplicate room IDs within that group. Keep routing
   hosts separate from sidebar identity and history keys.
4. **Room frames arrive N times in a multi-homed session.** Deduplicate rather
   than rendering each copy.
5. **Signed manifests are version-gated.** `MANIFEST_SCHEMA_VERSION` mismatches
   are rejected outright, not negotiated.
6. **Preserve ordered file delivery.** Supernode forwarding of room file
   chunk/completion frames observes quota refusal without dropping those frames.
   Keep sender pacing, frame limits, bounded queues and retries. This exception
   does not permit blocking the manager loop or bypassing other feature quotas.

---

## Keeping this true

The desktop surface is enumerable, so drift is detectable:

```bash
# Every desktop capability
grep -A2 '#\[qinvokable\]' rust/doubleslash-client/src/ui/bridge.rs \
  | grep -oE 'fn [a-zA-Z_]+' | sed 's/fn //' | sort

# Every Android capability
sed -n '/KNOWN_COMMANDS/,/];/p' rust/doubleslash-android/src/command.rs
```

`KNOWN_COMMANDS` has a test requiring a match arm for each entry. That checks
dispatch coverage, not feature behavior, UI reachability or this document's
accuracy. When an entry point changes, inspect its caller and update the
relevant feature area here. Keep manual results in [acceptance](ACCEPTANCE.md)
and unfinished work in the [backlog](../backlog.md).
