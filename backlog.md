# Backlog

Open work and acceptance criteria. Durable *shipped* invariants live in
[`agents.md`](agents.md); when an item here lands, move its invariant there and
**delete the item** rather than marking it shipped. This file is not a changelog.

Phases are **priority order**, not calendar dates. Finish or explicitly defer a
phase before treating a later one as current work. Public “in progress” claims
in [`README.md`](README.md) and on the website must have a home here.

| Public claim | Phase |
|---|---|
| Linux/macOS camera hardware validation | 1 |
| Two-client / room media acceptance | 1 |
| Shared-audio playout on Android | 2 |
| Device pairing and installed simultaneous-use | 2, 6 |
| Screen and shared-audio capture outside Windows | 3 |
| WASM plugin sandbox | 7 |
| Space Layer 2 cryptography | 7 |
| Desktop supernode administration: remaining acceptance and editing/import gaps | 5 |

---

## Phase 1 — Prove what already ships

Fixes and live acceptance of paths the product already advertises. Do not start
new capture backends or pairing protocols until these have a written result.

### Microsoft Store package: what certification did not cover

The Store listing (product `9N09Q23FW92M`) has passed certification and is
published; Microsoft signs the package and delivers its updates. Certification
checks that the package installs, launches and meets policy. It does not run
two-party flows or follow a profile across updates. These checks on an
installed Store package are still open:

- **Invite activation.** The portable client passed both cases on 2026-12-16
  against a headless inviter
  ([`invite_handoff_live`](rust/doubleslash-client/examples/invite_handoff_live.rs);
  [result](docs/ACCEPTANCE.md#results)): a cold start accepted the invite from
  its command line after unlock, and a second launch while the window was open
  and directly connected to the inviter exited in 0.06 s while the window sent
  the handshake on the open session. Still open on an installed Store package
  that contains this build: open a `doubleslash://` invite from a browser with
  the app closed and with it running. The portable build registers the same
  scheme in HKCU and the package through its manifest. With both installed,
  Store `1.0.546.0` took `doubleslash://` on 2026-12-13, so check which one
  Windows opens on that machine. Launching an unpackaged build rewrites the
  HKCU `doubleslash` and `d` commands to itself.
- **Profile across update and reinstall.** The profile, `settings.json` and
  keyring entries live outside the package's virtualised `AppData` and
  registry, so they should survive. Confirm that a Store update delivered while
  the app is running, and an uninstall followed by a reinstall, keep the same
  identity and selected profile.
- **Media and files from the package.** Camera and microphone permissions are
  granted per package in Windows privacy settings, and Qt WebEngine runs its
  helpers from the read-only `WindowsApps` folder. Run direct/room calls,
  camera, screen and shared audio, files, portals, notifications/tray and
  backup/restore from the installed package, not the portable build.

### Large file transfer acceptance

The client limit is 4 GiB. Verify a complete maximum-size file between packaged
desktop and Android clients on direct and relayed paths, including a room pull,
a slow transfer lasting over an hour, voice during transfer, and disconnect /
retry and insufficient-disk failures. Boundary and streaming unit tests do not
establish this live acceptance. Full-file hashing now runs off the manager loop
on both sides. On 2026-12-14, during a room pull of a 4 GiB file that was still
in progress, muting every mic but one: the sender's voice was barely audible
and garbled, the downloader's was clearer, and the member not in the transfer
was clean. Room voice and the file chunks shared that uplink. The client now
keeps file chunks and completion frames off the uplink while voice frames are
going out, and off the WebSocket while room voice is on it. That behavior is
library-tested. It has not been retested on a live call, so voice during a
maximum-size send and receive does not pass. The sender's percent is chunks
handed to the connection and the receiver's is chunks stored. Those read 96% and 39% while the partial's length was already
near the end of the file; the first missing chunk was 479, and the receiver
asked for a resume from there. Lost chunks are not subtracted from the sender.
The sharing client chooses how long a new download can start. The default is
one hour, and a download already in progress keeps going while it makes
progress. The clients in this run still treated that hour as a revoke. At
22:03 UTC the sender refused the next resume of transfer 641cd9ea as
revoked/expired, the receiver dropped the partial, and no file was published.
The first missing chunk was 1145. That run does not pass. The 4 GiB room pull
does not pass.

Reruns on 2026-12-17 with two headless clients
([room_file_voice_live](rust/doubleslash-client/examples/room_file_voice_live.rs))
on acdc, one sending a voice tone in 3-second talkspurts, left these open:

- **The sending node could disconnect the downloader.** Within seconds of a
  download starting, node a's send queue to the receiver overran
  `PEER_QUEUE_MAX_BYTES` and the node closed that connection. Room downloads
  are now paced by the requester's acknowledgements (32-chunk window, an
  acknowledgement every 8 chunks). A 1 GiB pull with voice on node a then
  passed with no disconnect (see the acceptance log). Still to do: the 4 GiB
  size, a run with the desktop and phone, and a window for 1:1 transfers
  relayed through a node.
- **Room file frames do not cross cluster nodes.** Chat, voice and video are
  replicated between siblings; `SfuFileRequest`, chunks and COMPLETE are not.
  Once either member fails over to another node, a download stalls and its
  resume is refused (`sender … is not a member of room`). The receiver also
  sends that resume to the node it left.
- **Continuous voice holds file bytes back indefinitely.** With voice that never
  pauses, no file bytes moved for ten minutes and the download failed as
  Interrupted. With talkspurts, a 64 MiB pull passed with no voice loss. Decide
  whether a talking member should let some file data through.
- **A 5-second silence after one failover is unexplained.** The receiver was
  dropped (first item) and failed over; for about 5 s it received no voice
  from the sender, which was still on the original node. A later run with a
  forced failover lost one frame. The nodes now log enough to trace it.

### Unified room member list and trust invites

The room member list lives in the Rooms tree on both clients (`RoomTree` /
`RoomTreeMember` on desktop, `RoomTree.kt` and the Members sheet on Android),
with Voice / Text-only leaves and inline per-member actions.
Room-member trust invites (`TrustRequest` sealed in `EncryptedSignal`) have
unit, bridge and two-manager tests. **Not yet verified live:**

- Desktop ↔ Android, both directions, on a private two-party room:
  1. Invite, Accept, then the peer appears in Peers on both sides, and
     Message opens the chat.
  2. Not now leaves nothing trusted.
  3. A second invite within a minute is refused with a notice.
- In-voice marks follow joins and leaves while a room is browsed without
  voice, across a cluster (the union of per-node voice rosters).
- Watch video from the member list, Stop watching for a popped-out window,
  and the level rings in the list while voice is live in that room.
- Invite handshake gate (issued-invite check, unit and manager tests only):
  1. An ordinary pasted link still completes desktop ↔ Android.
  2. The same link used a second time by someone else is refused, with a
     banner on their side.
  3. A link minted before the inviter restarts is refused afterwards.
  4. With the inviter's desktop and phone both online as one identity, a link
     minted on one still completes. The other device's refusal must not
     surface as a failure.

### Group-key: remaining live gaps

Election padding, catch-up minting, forward epoch jumps (`MAX_EPOCH_ADVANCE`),
reseal-to-lagging-member, and a listen-only member asking the keyer when it
hears an epoch it cannot open all have unit and manager-harness tests.
The 2026-11-19 two-profile run exercised key recovery after a restart and a
rotation mismatch ([result](docs/ACCEPTANCE.md#results)); it was not the full
rotation/listener/network-cut checklist. Run
[acceptance §1](docs/ACCEPTANCE.md#1-group-key-convergence-live).

Still open:

- The 2026-12-12 private-room capture is recorded under
  [Results](docs/ACCEPTANCE.md#results). In "test it" the keyer's
  `keyer view of room 716071e5 changed via` lines only added and removed the
  member who joined and left. The member who stayed was sealed epochs 1, 2,
  and 3 and installed each within a millisecond. The union did not drop that
  member, so the old "never received epochs 2 and 3" case did not repeat and
  there was no code change.
- A later run the same night killed C, then killed B before any rotation
  line. The cluster took about two minutes to drop each hard-killed member
  (the earlier kills had rotated in about 150 ms). B was already dead when
  the room went to epoch 1, so B never installed that epoch; A gave up the
  ack after 16 attempts. B's own drop then rotated the room to epoch 2.
  Restarted, B asked the keyer and installed epoch 2 in the same millisecond,
  and A's log shows the same epoch. That is recovery after a missed epoch,
  not a kill inside the rotation window. The firewall cut was not run
  because the shell was not elevated. Nobody listened, so the ear check is
  open. The item stays open.
- Live test of per-cluster public-room keys. Group-key state for `default` is
  kept per cluster (`room_scope.rs`), and its key messages name the cluster in
  `room_nodes`; manager tests cover two unrelated clusters, a sibling learned
  later and keys from builds without `room_nodes`. Not yet run between clients.
  On 2026-12-12 the four acdc nodes used for the private-room capture,
  including hmv4hle_, logged as one cluster, so that fleet cannot supply the
  second unrelated pair. Use two profiles, each on a different pair of
  unrelated nodes, and confirm each public room keys, rotates and recovers
  on its own. The same run covers the stricter key acceptance: a key is taken
  only from a sender the room's roster lists, so a join whose key outruns its
  roster should still be keyed within a second or two, by the keyer's reseal.
- Keying after one member fails over, with real clients. Nodes now share
  their room members over the cluster link and report the whole cluster's
  in `SfuMembers`, and a failover leaves the extra siblings it joined. Before
  that, a member that moved to a sibling vanished for the rest, who rotated
  away from it and refused its key, so it heard nothing for the rest of the
  call. Two headless clients on acdc passed on 2026-12-17: one keyed
  through, and one forced failover lost one frame
  ([result](docs/ACCEPTANCE.md#results)). Repeat with the desktop and phone,
  and listen.

**Testing note:** the public `default` room is a bad place to test room E2E. It
carries members on clients you do not control, and a single un-upgraded
participant acting as a competing keyer is indistinguishable from a local bug.
Use a private two-party room.

### Android: private-room voice and background

Direct 1:1 voice is proven. Distinct-identity desktop/phone chat passed
2026-09-13. Remaining:

1. **Room voice in a private two-party room.** On 2026-12-12, the tester heard
   audio both ways between a Pixel 11 and the Windows nightly over the LAN
   relay after the desktop switched to Voice Activation. The sustained
   60-second check remains open. On 2026-12-14 the user joined that phone
   (`com.doubleslash.client` 1.0.540.0) into private room "test it" on acdc
   with desktop profiles A, B, and C (debug 1.0.546.0) and confirmed that video and audio are visible on both sides. §2 stays open: the APK is not the desktop commit,
   the 60-second check was not timed, and screen-off, Doze, and handover were
   not run. [Recorded result](docs/ACCEPTANCE.md#results)
2. **Survive the background.** Doze, screen-off and Wi-Fi/cellular handover
   still need recorded phone acceptance. In the 2026-12-12 short Wi-Fi cut,
   the room node's WebSocket aborted about 650 ms before Android reported the
   new network. After Wi-Fi returned, the stale cellular dial waited out its
   timeout before the client verified the node and reconnected QUIC. No voice
   rejoin was recorded. Cover both event orders and a network callback that
   arrives during a dial, then retest direct calls and private rooms, including
   an outage longer than the handover window.

3. **A room invite opened while the app is running.** On 2026-12-16 a
   `doubleslash://room#…` link sent to the running Pixel 11 saved the room
   (22:09:23) but the app stayed on the Peers screen. It should open the
   room, as it does when the link starts the app.

The first two steps are scripted in [acceptance §2](docs/ACCEPTANCE.md#2-android-private-room-voice-and-the-background).

### Windows two-client + room media checklist

Gate “video calls ship” on the written manual checklist, not compile. It is
[acceptance §3](docs/ACCEPTANCE.md#3-windows-two-client--room-media). A partial
run on 2026-12-11 is recorded under [Results](docs/ACCEPTANCE.md#results):
direct video, camera-off versus a stalled picture, and a camera held by another
app were exercised on one machine. On 2026-12-12, a physical C270 frame survived
VP9 encoding and private-room QUIC fan-out to two headless receivers. One kept
receiving after the room rotated its key. A 2026-12-14 debug-client run
(1.0.546.0, one Logi C270, profiles A, B, and C) is recorded under
[Results](docs/ACCEPTANCE.md#results). The direct call showed the ceiling on
one side and the HDR desktop on the other, and the local settings preview
stayed the local camera. The 2026-12-11 near-black direct-call tile was not
reproduced. Voice join now announces the watch set the UI already published,
including an empty one, and a keyframe request is forwarded to the cluster
node that has the sender. The 09:50 debug binary stored that set and still
dropped the desktop's startup publish, because it arrives before unlock
installs the command channel. On that binary C decoded frames before Watch.
The 10:14:33 binary (63,029,760 bytes) holds the publish and flushes it at
unlock. C then logged `subscribing to 0 sender(s)` at voice join, and its
decode thread stayed down while A sent the C270 and B sent the HDR desktop.
Watch subscribed C to both senders. One keyframe request followed, with no
decoder rebuild. A shot 2.5 s after Watch showed both pictures. That is an
upper bound from the click to the shot, not a sampled first-frame time, and
there was no fourth member. The morning run's roughly 14 s screen recovery
was the earlier binary, before this flush. 3.6 passed on that binary: ffmpeg held the C270, A showed
`Camera unavailable.` with the `0xC00D3704` reason, and a later chosen stop
returned the dock to `Share video` without that sentence. Still open: two
physical cameras, a fourth member, unplugging the camera, an encoder-less
build, and the elevated UDP-block and uplink-throttle cases.

### A/V sync on a real network

Unit coverage uses a fake clock. Still unrun: clap+flash under a clean network,
~1–2 % loss, and a keyframe burst, plus a multi-peer check that per-sender
timelines never cross. Target is ±40–80 ms audio-led. Procedure:
[acceptance §4](docs/ACCEPTANCE.md#4-av-sync-on-a-real-network). If the
keyframe burst empties the video hold queue while audio keeps playing, align the
receiver's drop/keyframe-request policy with the sync hold queue.

### Linux / macOS camera hardware

Camera backends compile. Nothing outside Windows has delivered a captured frame
into a call.

| Backend | Compiles | Logic tested | Run against a camera |
|---|---|---|---|
| Windows `MfCamera` | yes | yes | yes (dev machine) |
| Linux `V4l2Camera` | yes (WSL + CI) | format choice | opens + negotiates, never streams |
| macOS `AvfCamera` | Rust half via `lint-macos` | — | no Mac on the team |

Linux 2026-09-03 against a Logitech C270 in WSL: enumeration and format
negotiation work (`YUYV` chosen, 640x360). Frame delivery cannot be answered
from WSL — UVC isochronous endpoints are unimplemented on USB/IP, so
`next_frame` blocks forever. Need a real Linux machine, a VM with true USB
passthrough, or a WSL kernel with `CONFIG_VIDEO_VIVID=m`. Padded-stride
conversion is unit-tested for all three formats. Dequeues now time out, so a
stalled driver is reported lost instead of wedging the capture thread; that
and unplug-mid-call still need a device
([acceptance §5](docs/ACCEPTANCE.md#5-linux--macos-camera-hardware)).

macOS still needs the Objective-C shim compiled on a Mac (`test-macos` CI is
the real signal), the TCC camera prompt, and confirmation that
`AVCaptureSessionPreset` yields the requested size. The `#[ignore]`d
`captures_a_frame_from_the_default_camera` test now has a macOS sibling that
prints the delivered size; it has never been compiled on a Mac.

### Portal over real QUIC

In-tree Qt fixtures do not establish real-device QUIC acceptance. Open the same
app/room on two devices, exercise catch-up, coordinator leave, and Focus/Session
layout as described in [`games/README.md`](games/README.md) and
[acceptance §6](docs/ACCEPTANCE.md#6-portal-over-real-quic). Focus Timer still
assumes synchronized device clocks; that is a demo limit, not a framework bug.

---

## Phase 2 — Advertised client gaps

Implemented receive/routing paths with remaining device acceptance, plus the
media and device limits disclosed in the README and architecture guide.

### Android incoming video and shared audio

Sending works (CameraX → `nativeSubmitCameraFrame` → VP9, or VP8). Receiving is
implemented: the voice rail's or call card's per-peer menu opts in, decoded I420
is drawn into a `TextureView` surface through `ANativeWindow`, and room
subscriptions are narrowed to the watched set. Still missing:

1. **Video receive on a device.** Host tests, clippy and an APK build pass; no
   phone has shown a picture yet. Run: room with a desktop camera on, open it
   from the rail, confirm the picture and aspect ratio, full screen, stop
   watching, camera off/on while watched, leave and rejoin (tile must not
   reappear unasked, but the sender must still show as streaming and be
   watchable again), a direct call both ways, and a desktop that chose H.264
   in Settings (expected: no picture). Check logcat for
   `[room.video.sfu] subscribing` with an empty set on voice join, and for
   `starting Android capture (vp9` when the phone's camera goes into a room.
2. **Shared-audio playback on a device.** Incoming `ContentAudioReceived` now
   reaches the Rust call controller's reorder buffer, speaker mixer and video
   playout anchor. It stays out of UI JSON. Shared audio follows the entire
   watched-peer set independently of voice mute. Verify playback and A/V sync
   from a desktop share, with two presenters, Stop watching, voice mute, and
   leave/rejoin. Android content-audio capture is still unbuilt.

### Screen share at 1080p60 and HDR: live acceptance

A 1080p60 desktop share looked like a slideshow to a viewer. The sender's log
showed Media Foundation H.264 keyframes of 330–560 KB, and every one was
dropped at the old ~130 KB fragment ceiling. The ceiling is now ~510 KB and the
encoders are capped below it. A frame that still does not fit is dropped before
it is sent and followed by a keyframe request. If keyframes keep coming out too
large, the bitrate is capped. An HDR desktop is now captured as FP16 and tone
mapped on the GPU, and every capture is scaled there. Unit tests cover all of
this, the shader included on WARP. Still to do:

1. **1080p60 live check.** Share a detailed desktop at 1080p60 in each codec
   (VP9, then H.264 from Settings). Every 10 s the sender logs a line starting
   `[video] screen <codec>: sent N/60 fps`. N should stay near 60, capture and
   encode should each fit in the 16 ms frame, and `oversized` should be 0 after
   the first keyframe. If the sender keeps its rate and the viewer still
   stutters, the problem is downstream. Look at the viewer's decoder: libvpx
   decodes on one thread.
2. **HDR live check.** On an HDR display, the capture log should read
   `capturing an HDR display (SDR white N nits), scaling on the GPU`, with N
   matching Windows' SDR content brightness. The viewer's picture should match
   the desktop's contrast. Also check a window share on the HDR display and an
   SDR display on the same machine.
3. **Viewers on older builds** still drop any keyframe over 128 fragments. Ship
   the receiver change before relying on large keyframes.

### VP9 room default: live acceptance

Rooms send VP9 and fall back to VP8 mid-call when encoding cannot keep up.
The codec benchmark is `rust/doubleslash-vpx/examples/encode_bench.rs`.
Historical plain-C and single-machine SIMD measurements are not acceptance for
all desktop CPUs. Record hardware, build flags, scene and encode/decode timing
when evaluating another machine.

Still to do:

1. **Live check.** Run a room with a Windows desktop and the phone both
   sending. Both must see each other, and the logs must show `vp9` at capture
   start. Force the fallback on a slow machine (or temporarily lower
   `BUDGET_MEAN_SHARE`) and confirm that receivers keep the picture across the
   switch.
2. **SIMD build on other x86-64 machines.** Measured on one desktop. Run the
   bench on a weak laptop and on an x86-64 Linux box to see whether VP8
   fallback still happens there.

### Installed simultaneous-use acceptance

`device-routing` is the default of `doubleslash-features` and advertises
`core.devices.v1`. Routing, device keys/registries, encrypted own-device
room-key handoff, and portable backups exist. This is **not** completed pairing
or continuous sync.

The installed desktop (normal packaged profile) and phone on one identity
passed the connected, room-chat, reconnect, third-contact, and relay checks on
2026-09-22 ([result](docs/DEVICES_AND_BACKUPS.md#simultaneous-identity-preview-testing)).
Still required before claiming the preview:

- **Incoming call answered on either device, stopping the ring on the other.**
  Not yet run live. The desktop's ringing dialog used to stay up after the call
  ended elsewhere and send a reject when it timed out; `CallAnsweredElsewhere`
  fixes that. Rerun on a build that includes it.
- **Own-device room sync.** Rooms and Space trees now sync between the
  identity's devices (`DeviceRoomSync`). Automated tests cover the merge and the
  sealed exchange. Still to run live: a room and a sub-room created on the phone
  appear nested on the desktop and the reverse, with both clients running and
  after a restart, and a room hidden on one device stays visible on the other.
  Removing a room now syncs too (unit tests only): run Remove on each device
  with the other running, with the other offline and connecting later, while
  the other is in that room's voice, and Remove on one then joining again on
  the other. Rooms cannot be renamed, so there is no rename to sync.
- **Restore edge cases.** A plain desktop → phone → desktop round trip works.
  Still to run: a large attachment, a missing attachment, a keyfile-protected
  source, a failed or cancelled document-picker copy, and a restart after
  profile selection. Check the actual history and files.

File-based device moves still require quitting the source before connecting the
destination. Do not enable a “ready” product gate on room-chat tests alone.

Pairing UX, history sync, and delegated authorization are Phase 6.

---

## Phase 3 — Capture outside Windows

The media layer (clock, PTS, content-audio wire, audio-led sync, ABR) is
shipped. What is left is platform capture. Adding a backend is a
[`PRIVACY.md`](PRIVACY.md) change in the same commit.

### Screen / window

| Platform | Camera | Screen / window |
|---|---|---|
| Windows | `MfCamera` | `Windows.Graphics.Capture` |
| Linux | `V4l2Camera` | **open** — PipeWire + `xdg-desktop-portal` (Wayland), X11 fallback |
| macOS | `AvfCamera` | **open** — ScreenCaptureKit |
| Android | CameraX send | **open** — `MediaProjection` → `VirtualDisplay` → `ImageReader` |

Linux: Wayland has no screen-scraping API; capture goes through
`xdg-desktop-portal` ScreenCast over D-Bus and returns a PipeWire node after
the *compositor* draws the picker. That dialog is not skippable and cannot be
replaced by our QML source list — `SourceSpec::Screen` needs a portal-shaped
variant. An X11 fallback (XComposite/XShm) can keep the current id model.
macOS needs Screen Recording entitlement and usage strings; not testable in CI.
VP9/VP8 already cover encode; a backend only has to produce tightly-packed I420
`RawFrame`.

### Content-audio capture

| Platform | Source | State |
|---|---|---|
| Windows | WASAPI loopback and per-app `VAD\Process_Loopback` | Built |
| Linux | PipeWire / PulseAudio monitor source | Unbuilt |
| macOS | Virtual device or ScreenCaptureKit audio | Unbuilt |

Whichever backend a platform gets must report **device capture offsets** per
frame (`CaptureTimeline`), not frame counts: a quiet loopback emits nothing,
and a counter converts silence into permanent audio-behind-video lag.

Pairs with screen capture (same permissions on Linux/macOS).

**Echo hazard (every platform):** if content is system loopback, remote peers'
audio played locally re-enters the loop. Needs exclude-our-own-output, ducking,
or a virtual cable.

---

## Phase 4 — Android distribution

App-side policy work for a first listing is in the tree (`targetSdk` 36,
`specialUse` FGS, terms gate, disclosures, locked portal WebView,
incoming-call notifications). What is left is mostly Play Console, CI, and
release hardening.

1. **CI coverage.** `.github/workflows/android.yml` builds a debug APK on
   `develop` pushes and publishes `android-nightly`. That job also runs
   `testDebugUnitTest`, `cargo ndk` clippy of the JNI library, and a minified
   `assembleRelease`. It still does not gate pull requests. A GitHub run of
   those steps has not been observed yet.
2. **Release APK hardening.** The workflow runs `assembleRelease`, which
   minifies and shrinks resources. An unset `ANDROID_KEYSTORE_B64` leaves that
   APK unsigned; it is uploaded as a run artifact and is not the nightly
   testers install. `bundleRelease` signs from `DOUBLESLASH_KEYSTORE` when
   set; a Play upload key has not been used.
3. <a id="access-local-network"></a>**Review local-network permissions before raising `targetSdk`.**
   The tree currently targets API 36. Verify the next target's permission
   behavior, implement the applicable request/rationale and test direct LAN
   discovery/dialing on a physical device. Do not copy a dated policy deadline
   into build requirements or add a permission without checking its effect.
4. **Call reconnect UX acceptance.** Speaking state and call duration are
   implemented in the voice dock. Verify reconnect/failure feedback during
   network loss, rather than reopening those controls as missing.
5. **Play Console (blocks a public listing, not more Kotlin):**
   - Signed AAB + Play App Signing. Package id `com.doubleslash.client` is
     frozen at first upload.
   - `specialUse` declaration + a short video of the persistent connected
     notification and Disconnect.
   - Full-screen intent declaration (`USE_FULL_SCREEN_INTENT`).
   - Data Safety matching `PRIVACY.md`; photo/video permissions declaration;
     encryption besides HTTPS; IARC (typically Teen / 13+; not Designed for
     Families); closed testing; developer identity verification.
   - Reviewer notes: unlock passphrase + a working invite.
   - First scan you cannot fake: upload the AAB to an **internal testing**
     track and read Play Protect + the pre-launch report.

Public policy URLs (only after these files are on `develop`):

- https://github.com/DoubleSlashSpace/DoubleSlash/blob/develop/PRIVACY.md
- https://github.com/DoubleSlashSpace/DoubleSlash/blob/develop/TERMS.md

**Not doing for Play:** `RECEIVE_BOOT_COMPLETED` autostart; in-app APK updater;
a second HTML privacy page on `doubleslash.space`.

Optional later: full Telecom `ConnectionService` / `phoneCall` FGS and support
improvements. The policy already lists `admin@doubleslash.space` for DDDNS
privacy/support requests; do not track that address as missing.

Android already has: CameraX send, portal WebView, SAF file staging, Keystore
stay-unlocked, Legal reader, backups. Do not re-open those as missing.

---

## Phase 5 — Client polish

### Supernode identity proof: transport boundary

A client built from this tree refuses a supernode WebSocket that does not
answer HELLO with `hello_proof`, signed by that node's identity key. Ship the
supernode build first, or in the same step as the client. An old node makes
the client log `sent no identity proof` and `may need an update`, then try the
next address. The 2026-11-19 result records successful proofs on the then-used
acdc/ac1 builds; it is not a current fleet deployment report. Verify compatibility
for each release rather than retaining that rollout as unfinished work.

The proof stops an impostor. Over plain `ws://` a host that relays to the real
node can still read signaling. Binding an encrypted channel to the node key is
design work; do not start it without a decision.

### DDDNS names

The client lookup and the `dddns://` invite hint are in the tree
([spec](docs/DDDNS.md)). A live moved-address recovery result is not recorded here.

- **One moved address.** Against a deployed HTTPS lookup service, a supernode
  with `hostname_lookup = "dddns"` whose IP changed must be reached through
  `https://<name>/.well-known/doubleslash`. Record the client lookup and identity
  proof. This repository does not establish the optional service's current
  proxy/origin deployment state.
- **Another zone.** Repeat with a name outside `doubleslash.space`, on a
  domain that has a wildcard record and certificate. Only parsing tests cover
  a foreign zone today.
- **Desktop hostname acceptance.** Setup and Your servers expose an optional
  hostname with Automatic/DNS/DDDNS lookup. Validate applying and clearing a
  hostname on a live managed server, including a clustered member, then fetch
  its invite and check the advertised hint. Check the hostname panel's SSH
  IPv4/IPv6 discovery on dual-stack, single-family and NAT hosts, including
  missing routes, missing `ip`, SSH errors and refresh. Automated service and
  QML checks do not establish live SSH/restart or DDDNS recovery acceptance.
  Validate dual-stack setup and wildcard-bind upgrades on a live Linux host:
  IPv4 and IPv6 WebSocket/QUIC clients on the same ports, IPv6 disabled,
  restart/reconnect and preserved explicit binds. Local socket tests cover
  both families, fallback policy and authenticated cross-family QUIC relay;
  they do not establish VPS firewall or Linux deployment acceptance.
- **Client publication acceptance.** Apply/setup now posts the selected
  server's explicit addresses and signaling port with a transient update
  token from the desktop. Validate against the deployed HTTPS control service:
  move one hostname between two servers, verify the old family is cleared,
  reject revoked/wrong-name tokens, retry partial failures and confirm lookup
  cache convergence. Verify an IPv4-only listener never publishes a detected
  IPv6 address. The token must not appear in client logs, inventory, backups
  or server files. Local HTTP fixtures and QML checks are not live acceptance.
- **Optional label check.** The client looks up any one-label name. The
  server refuses labels under 3 characters and `xn--` labels, so those cost
  one failed request. The spec allows a lenient client. Align
  `dddns_name` / `is_dddns_lookup_name` only if that request is worth
  avoiding.

### Room certificates: live acceptance

Members carry the owner-signed room certificate on every room request, and a
supernode recreates a forgotten room from it. Unit tests cover the node, the
manager and the store. Still to do:

- Two local Rust client sessions exchanged chat and decoded Opus after
  certificate restoration and after invite reset on 2026-12-11. Installed
  desktop and phone chat, microphone and speaker checks still need a live run,
  including reset and re-invite through an upgraded cluster.
  [Acceptance results](docs/ACCEPTANCE.md#results)
- Rooms stored before certificates: the owner's next replay signs one. Until
  the owner connects, members of those rooms still depend on the room being
  held somewhere in the cluster.
- A hidden room's certificate reaches the manager only from a room list or a
  replay, so opening a hidden room before either does not bring it back.

### Supernode rows in the Rooms list: live acceptance

Both clients head each node's rooms with a foldable avatar row. Run with two
unrelated supernodes on desktop and phone: two separate `default` rooms,
folds surviving restart, portal and Create room from the row menu, and one cluster
row after failover. Verify local rename, saved node ordering and separate
`default` histories for unrelated nodes.

### Host a supernode from the client

Operator workflow: [supernode manager](docs/supernode-manager.md).
Deferred client/provider design: [administration plan](docs/SUPERNODE_CLIENT_ADMIN_PLAN.md).
The manager library has the guided flow, host hardening, SSH key install and
lockdown, the unit sandbox, and the on-server updater with rollback. The
desktop has the encrypted managed-node store, the wizard with the
responsibility notice, the Your servers card (status, logs, restart, updates,
update mode, add a server as a cluster member, remove one server from a
cluster, sync a cluster, rename, copy the node's invite, uninstall, forget,
and checks across every supernode), and accepts the node's invite after setup.
Different supernodes run tasks side by side. The QML is only rendered against
a mock backend.

The library-driven 2026-10-27 IPv6-only Debian 12 run is recorded under
[acceptance results](docs/ACCEPTANCE.md#results). It covered client-key setup,
lockdown, client-pushed update/rollback and an invite handshake, not the
packaged wizard or IPv6-only relay media.

Remaining:

- **Existing deployment import: live acceptance.** Desktop read-only systemd
  discovery, per-instance selection, cross-VPS roster grouping and hostname-only
  edits are implemented with Rust/fake-transport and QML coverage. On a disposable
  Linux host with Python 3, import two co-located instances and a third on another
  VPS. Compare configs, units, firewall, SSH keys and running PIDs before/after
  import. Apply a DDDNS hostname to only the second instance; verify its advertised
  hint/current port and record, the unchanged full roster/custom configuration,
  and that siblings never restarted. Exercise key and password SSH, custom paths,
  changed identity/roster, concurrent file edits, and refused symlink/shared files.
  Do not treat automated tests as live Linux/SSH acceptance. Existing inventory-file
  import remains separate unfinished work.
- **IPv6-only relay: live acceptance.** The client now binds dual-stack with
  IPv4 fallback, and both dialers accept IPv6 literals. Loopback QUIC tests
  cover IPv4/IPv6 direct datagrams, reconnects, and the relay signaling and
  datagram adapter. Still run packaged desktop and Android clients against the
  IPv6-only node: portal fetch, room voice/video, relay traffic, and close/reopen
  without restarting the node. Confirm QUIC is active rather than only the
  WebSocket audio fallback. Keep an IPv4 peer/node in the same run.
- Not yet run:
  - reproduce the whole-VPS stall around VeteranBastards' timer update on a
    451 MiB host without swap; collect kernel/provider diagnostics if it
    recurs. The retained journal ends when the updater starts, without an
    OOM or crash cause. A provider reboot restored the enabled service and
    authenticated client/QUIC connection; updater recovery fixes do not
    establish the cause of the operating-system outage;
  - Start from the packaged desktop against a stopped and start-limited
    instance, including a failed start and a multi-server node. Backend/QML
    tests and a Qt build cover the new control; Linux fake-systemd tests
    cover updater recovery and rollback;
  - `own-key` access;
  - the server-timer update mode, on a host that can reach GitHub;
  - Ubuntu 24.04;
  - adding a second server as a cluster member;
  - removing a server from a cluster, both uninstalled and dropped without
    contact, then confirming clients still fail over between the rest and
    the removed address is gone from their cluster firewall rules;
  - Sync cluster after a failed link;
  - two tasks on different supernodes at once (for example updating one while
    restarting another);
  - uninstall;
  - the wizard in the real desktop app.
- Import an existing `inventory.toml`; edit a node's features and room policy.
- Android: the same flows.
- Redeploy the acdc fleet once, to confirm the sandboxed unit template on an
  existing cluster.

### Video non-goals (near-term)

- Multiple independent outbound streams per peer (camera + screen without
  composite) — wire identifies a stream by sender only.
- Frame-perfect / broadcast A/V sync — v1 target is ±40–80 ms audio-led.
- WebRTC / browser video — in-app portal stays on identity QUIC.
- In-tree AVC (openh264) — rejected for MPEG-LA exposure; Windows uses OS MFTs.
- Simulcast / SVC — single encode ladder + ABR first.
- WebSocket fallback for room video — relay-datagram-only; WS-only members keep
  audio, not video.

---

## Phase 6 — Devices as a product

Phase 2 is acceptance of the routing preview. This phase is the remaining
product:

1. **Short-lived QR pairing**, approval on both devices, and a dedicated
   authenticated capability with explicit device authorization and quotas.
   Supernodes forward opaque bytes only. Old clients must reject unsupported
   linking visibly; copying a seed cannot be the fallback.
2. **Delegated live authorization.** `DeviceTrustStore` persists encrypted
   registries with predecessor/revocation/fork checks, but is not consumed by
   live authentication. Current root-authorized device routes require full root identity
   authority. `open_with_key` separates data access from signing at the API
   boundary; it does not distribute storage keys to another device.
3. **Idempotent history sync** with stable message IDs, deletion/block
   tombstones, resumable attachment transfer, and deterministic offline
   conflict resolution. Without a history-holding backend, catch-up requires
   another reachable device holding the missing data.
4. **Remaining endpoint-state integration:** device-scoped file / room-media /
   game state, and coordinated cluster device rosters.
5. **Explicit device removal** and tests for offline catch-up and revoked
   devices.

See [Devices and backups](docs/DEVICES_AND_BACKUPS.md).

---

## Phase 7 — Deferred architecture

Planned, not current. Website/README mention WASM as planned; architecture.html
lists Space Layer 2 and WASM as deferred. Keep them here so those claims stay
honest.

### WASM plugin sandbox

Bespoke feature modules are native cdylibs with load-time trust prompts. A WASM
sandbox would remove the “trust the binary” requirement. Native plugins run
in-process today; registry replacement is not hot reload and is not a sandbox.

### Space Merkle tree — remaining

Layer 1 (authenticated room tree, admission proofs, reserved Layer 2 leaf
fields, `v1` hash-label freeze) is shipped. Invariants are in `agents.md`.

- **Root-equivocation: append-only history tree.** We use a **set** tree, not
  an append-only log, so there are no consistency proofs between epochs. A
  malicious owner can sign two different roots for the same epoch. Today's
  equivalent (creator controls the room set on the supernode it talks to) is
  strictly weaker, so this is not a regression; equivocation detection +
  logging is shipped. Still deferred: CT-style append-only history with
  consistency proofs — which could also make the cluster roster itself an
  auditable membership log.
- **Layer 2 — key hierarchy (entirely unbuilt).** Extends pairwise sender-keys
  `GroupKeySource` (TreeKEM declined). Scope: per-node epoch secrets; HKDF
  inheritance down `inherit=true` edges; `inherit=false` compartments as their
  own pairwise-distributed group; real values for reserved `inherit` /
  `key_commit` / invite `space_node_key`; capability-token admission under the
  node key without changing the admission call shape. Confirm before freezing
  `v1` hash labels: a `SpaceGrant` targets exactly one `node_id` and proofs
  don't inherit.

Space non-goals: literal MTC / X.509; subtree delegation in v1 (owner-signed
delegation leaves are a compatible later addition); a separate node `kind` such
as `Closet` (sub-rooms are Space children via `parent_id`); inter-cluster
federation, blinded tokens, payments.

### Post-quantum crypto

Not built; the codebase is fully classical. The 2026-07-11 assessment, role
table, findings, and build order are in
[docs/POST_QUANTUM.md](docs/POST_QUANTUM.md). First step if picked up: hybrid
`X25519MLKEM768` TLS via the `aws-lc-rs` rustls provider (transport only; do not
market as “PQ-ready”).

### Relay discovery (only if demand appears)

Only once relay sets grow past a hand-managed cluster. The invite-only trust
root stays intact; neither is a user directory.

- In-band capability gossip of supernode bundles.
- Signed `RelayAd` + capacity-aware selection.

---

## Declined / out of scope

Matches the website “Not planned” column plus earlier design rejections.

- **Accounts, a user directory, or discovery.** Identity and trust stay
  client-owned and invite-only.
- **A supernode that can read content.** Nodes route opaque bytes.
- **A public web client / WebTransport game listener.** Portal pages run
  inside the native app.
- **Telemetry or analytics.**
- **Custom minimal TreeKEM.** Rooms are invite-only and sized for manual
  invitation; O(N) pairwise rekeying is not the bottleneck. Revisit only if
  room size or churn actually bites.
- **Per-message forward secrecy (double-ratchet).** Marginal for ephemeral SFU
  rooms rekeyed on membership change.
- **Payments / usage receipts.** Conflicts with the no-backend,
  volunteer-supernode model.
- **Read receipts (`MessageStatus::Read`).** If ever revisited, gate behind a
  privacy toggle defaulting **off**.
- **Room-chat history for joiners / offline store-and-forward.** The supernode
  does not persist messages.
- **Inter-cluster federation or a DHT.** Linking nodes into one cluster is the
  scaling model; cross-operator federation reopens discovery.
- **Stereo / spatial voice mixdown.** Voice is mono end to end.
- **Polyphase resampling.** Nobody has reported a linear-interpolation
  artifact. Reopen only on one, with a recording.
- **Mic on the media timeline (talking-head lip sync).** The microphone stays
  off the synced PTS timeline; ±40–80 ms audio-led sync covers shared content.
- **Durable first-party portal documents.** Demo state lives in open pages;
  closing the last page loses it. Collaborative-tool durability is an app
  problem, not a relay cache.
