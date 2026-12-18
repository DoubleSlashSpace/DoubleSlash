# Manual acceptance and recorded results

Procedures for the core manual checks in [`backlog.md`](../backlog.md) that no unit or
harness test can stand in for. Each one lists its setup, the steps, what counts
as a pass, and the log lines that serve as evidence. A check passes only when
someone has run it on the stated build and recorded the result under
[Results](#results). Compiling does not count, and neither do the harness tests.

## Setup common to every check

- **Two desktop profiles on one machine.** Launch the packaged binary
  (`dist\DoubleSlash\DoubleSlash.exe`, from `build_win64.ps1`) directly, once
  per profile, with its own home and key directory:

  ```bat
  set DOUBLESLASH_HOME=Z:\ds-accept\A
  set DOUBLESLASH_KEY_DIR=%DOUBLESLASH_HOME%
  dist\DoubleSlash\DoubleSlash.exe
  ```

  Do the same for `B` from a second console. `run_client.bat` always uses
  `.clientA`, so it cannot provide the second profile. A Cargo build under
  `rust\target` has no Qt beside it and may load another Qt from `PATH`.
  [`scripts/acceptance_group_key.ps1`](../scripts/acceptance_group_key.ps1)
  does all of this for §1 (see there).
- **Logs.** Each profile writes to `%DOUBLESLASH_HOME%\logs`. The client
  truncates that log on every start, so copy it aside before restarting a
  profile, or a kill-and-restart step loses its first half. Android logs to
  logcat with tag `DoubleSlash`. Logcat keeps only about a minute of history,
  so start `adb logcat -v time > phone.log` *before* the step being tested.
- **Use a private two-party room**, not the public `default` room. Members of
  `default` run clients you do not control, and a single out-of-date client
  acting as a competing keyer looks exactly like a local bug.
- **Record the build:** the commit and packaged version of each client, the
  OS/device/network and profile arrangement, plus the supernode version/hash
  reported by the manager. A current source checkout is not proof that an
  installed binary came from it. Record skipped steps and partial results.

## 1. Group-key convergence (live)

Unit and harness tests cover election padding, catch-up minting, forward epoch
jumps, reseal to a lagging member, and a listen-only member asking for a
missed epoch. These steps confirm the same behaviour between real clients.

1. A creates a private room and invites B. Both join voice.
2. A third profile or device C joins and then leaves, so the keyer rotates.
   Repeat twice so the room reaches at least epoch 2.
3. B is the listener: B stays muted the whole time. A talks.
4. Kill B's process during a rotation, restart it, and rejoin. Separately, cut
   B's network for about 30 s during a rotation, then restore it.

**Pass:** B hears A within a few seconds after every step, and both clients'
logs show the same final epoch for the room.

**Evidence:** Capture the **keyer's** log, not just the member's. The elected
keyer is the member whose public id sorts lowest. Look for these lines:

- `[group-key] keyer view of room <id> changed via <node>: -[..] +[..] ... per node ...`
  shows each change to the keyer's membership union and which supernode
  snapshot caused it. If a member vanished from every node's snapshot at once,
  this line shows it.
- `[group-key] rotating room <id> to epoch N after [..] left; sealing to [..]`
- `[group-key] no key for room <id>; asking keyer <id> (attempt n)` on the
  member, followed by `[group-key] installed epoch N` on the member.

If a member is still stranded, attach both logs to the backlog item. The
unexplained "desktop never got epochs 2 and 3" case needs exactly this pair.

**Script.** [`scripts/acceptance_group_key.ps1`](../scripts/acceptance_group_key.ps1)
runs A, B and C from separate copies of the packaged bundle under
`Z:\ds-accept`, keeps each session's log across restarts, and records its own
actions in the timeline. The room, invites, voice and talking stay manual.

```powershell
.\scripts\acceptance_group_key.ps1 -Action Start          # A, B and C
.\scripts\acceptance_group_key.ps1 -Action Status         # keyer order, once each profile has unlocked
.\scripts\acceptance_group_key.ps1 -Action Mark -Note "C left, rotation 1"
.\scripts\acceptance_group_key.ps1 -Action Kill -Profile B   # step 4, kill
.\scripts\acceptance_group_key.ps1 -Action Start -Profile B
.\scripts\acceptance_group_key.ps1 -Action Cut -Profile B    # step 4, network; elevated shell
.\scripts\acceptance_group_key.ps1 -Action Restore -Profile B
.\scripts\acceptance_group_key.ps1 -Action Report
```

`Report` prints each profile's final epoch per room, an epoch verdict for A
and B, key-request and rejoin-to-key times (over 5 s is flagged), every member
a keyer dropped from its view, and key rejections. It writes the merged
timeline to `Z:\ds-accept\reports`. `Cut` blocks one profile's copy of the
bundle in Windows Firewall and then waits for that profile's log to show the
connection dropping. A block rule may leave flows that were already open
alone, so if no drop appears, the step does not count: cut B's network another
way (a second machine). `Freeze` / `Thaw` suspend the process instead. That
makes B go silent to everyone else, but B does not notice the outage itself,
so it is a weaker test than a cut. Audibility is still judged by ear.

## 2. Android: private-room voice and the background

Needs a phone with an APK built from the same commit, plus one desktop.

1. **Room voice:** desktop and phone join a private two-party room (not
   `default`). Talk in both directions for 60 s.
2. **Screen off:** with the room active, lock the phone for 2 minutes, then
   unlock it.
3. **Doze:** with the phone unplugged, force idle with
   `adb shell dumpsys deviceidle force-idle`, wait 2 minutes, then run
   `adb shell dumpsys deviceidle unforce`.
4. **Handover:** during a direct 1:1 call, switch the phone from Wi-Fi to
   cellular, then back.
5. Repeat the handover while voicing the private room. Check that the room stays
   selected during the bounded handover window, its original node/relay is
   recovered and media returns without manual rejoin. Separately leave that
   node unreachable past the window and verify ordinary loss/cluster failover.

**Pass:** Audio flows both ways before and after each step. The persistent
connected notification stays up the whole time, and the session reconnects
without the user opening the app. Record how long the audio gap was after each
disruption.

## 3. Windows two-client + room media

This checklist decides whether "video calls ship". Run it on two machines if
you can. On one machine, two cameras (or one camera and screen share) will do.

| # | Step | Pass |
|---|---|---|
| 3.1 | A calls B directly and both turn cameras on | Each side sees the other's camera, and the local preview shows the local camera, not the remote one |
| 3.2 | Room with three members, two cameras on; opt in to watching both senders | Each opted-in member sees both cameras. Camera-off state does not leave a frozen frame; unwatched senders are not silently subscribed |
| 3.3 | A fourth member joins mid-stream and opts in | The joiner sees video within about 2 s (keyframe recovery), not after the next scheduled keyframe |
| 3.4 | Block direct UDP between A and B (firewall rule), then call | After about 5 s the log shows `No direct QUIC to … within fallback grace` then `Direct-call fallback for …: creating temp private room`, and **video** still flows over the fallback room |
| 3.5 | Unplug the camera, or start with none | The UI shows the camera as unavailable. The log shows `[video] could not open camera source` or `[video] capture ended on its own`, with no crash or hang |
| 3.6 | Open the camera in another app first | Same as 3.5 |
| 3.7 | Run a build without a video encoder, or force encoder failure | `[video] no usable … encoder` and an explicit unavailable state |
| 3.8 | Camera off (user action) vs. sender stall (kill the sender's network) | Receivers show "camera off" for the first case and a stall for the second (`SfuVideoState`). The two must not look the same |
| 3.9 | Throttle the uplink (see §4) until quota or ABR sheds | Video degrades (lower bitrate or resolution) and voice stays intact |

## 4. A/V sync on a real network

Target: audio leads by 40–80 ms, never lags. Unit coverage uses a fake clock.

**Measure with a clap and flash.** Share a window that shows a full-screen
flash timed to a sharp sound (or clap in front of a camera with a light).
Record the *receiving* screen and speaker with a phone at 120 or 240 fps. Count
the frames between the flash and the audio transient.

Run each condition for at least 3 measurements:

1. Clean LAN.
2. 1–2 % random loss. On Windows use [clumsy](https://jagt.github.io/clumsy/)
   (Drop, 1.5 %, outbound). On Linux use
   `tc qdisc add dev <if> root netem loss 1.5%`.
3. Keyframe burst: during the test, have a new member join (forcing a keyframe)
   or toggle the camera.
4. **Multi-peer:** two senders share content audio + video at the same time.
   Each receiver's per-sender sync must hold independently. One sender's
   stall must not freeze or skew the other's picture.

**Pass:** Every measurement falls in 0 to +80 ms (audio first). None shows
video leading audio, even under loss.

**Voice unchanged (already confirmed, 2026-09-22):** the direct voice datagram
(`[AUDIO_TAG][id_len][peer_id][opus]`), the room `SfuAudio` envelope, the
sealed frame layout, the voice AAD, and the Opus encoder settings all match
the pre-video code at `3c2ceb5f^`. The `voice_aad_bytes_are_frozen` and
`voice_media_aad_is_identical_to_legacy_voice_aad` tests pin the AAD.

## 5. Linux / macOS camera hardware

**Linux:** needs a real Linux machine, a VM with true USB passthrough, or a
kernel with `vivid`. WSL's `usbipd` cannot stream UVC because it lacks
isochronous support.

```sh
cd rust/doubleslash-client
cargo test --lib video::camera -- --ignored --nocapture --test-threads=1
```

Record the `offers:` / `chose:` / `negotiated` lines. Then, with the client
running a call:

- **Unplug mid-call:** the capture ends as "camera lost". It must not hang
  the call or panic.
- **Starvation:** a stalled driver now times out every 2 s and is reported
  lost after three stalls in a row (`camera delivered no frame in 6s`). Ending
  the call during a stall must release the camera within about 2 s.

**macOS:** same test command on a Mac. The first run triggers the TCC prompt.
Accept it and run again. Record the `requested 640x360, session delivers WxH`
line: that is the answer to whether `AVCaptureSessionPreset` gives the
requested size.

## 6. Portal over real QUIC

Two real devices, not the in-tree fixtures. Follow [`games/README.md`](../games/README.md):
open the same app/room on both, then check catch-up (join late), coordinator
leave (close the first page), and the Focus/Session layout. Focus Timer assumes
synchronised clocks, so skew between devices is a known demo limit.

## Results

Add a row per run. Link logs and recordings instead of pasting them. Historical
rows below are retained from earlier project records; this documentation cleanup
did not rerun those checks. A source comparison is not a live media pass, and a
partial checklist does not close the remaining backlog item.

| Date | Check | Client build(s) | Supernode | Result | Evidence / notes |
|---|---|---|---|---|---|
| 2026-09-22 | 4 (voice unchanged) | `bc366cce`+ | — | Pass | Source comparison against `3c2ceb5f^`; see §4 |
| 2026-09-22 | Same-identity desktop/phone routing preview | Installed desktop normal profile + phone; exact builds not recorded here | Not recorded here | Partial | Connected, room-chat, reconnect, third-contact and relay checks reported by the user; [details and limits](DEVICES_AND_BACKUPS.md#simultaneous-identity-preview-testing). Call answering and restore edge cases remain open. |
| 2026-10-27 | Guided administration library | `examples/supernode_admin_live.rs`; exact commit not recorded here | IPv6-only Debian 12 host | Partial | Existing backlog record: client-key and client-key-only setup, reachable SSH after firewall, key-only lockdown, sandboxed service/portal/invite, identity-preserving repeat setup, client-pushed update/no-op and forced rollback. Timer refused because the host could not reach GitHub; headless invite handshake used WebSocket. Packaged wizard, timer execution and IPv6-only QUIC relay media were not accepted. |
| 2026-11-19 | Supernode identity proof: two-client room chat and voice | 1.0.501.0 (`0269e34`), desktop profiles A and B on one machine | 1.0.502.0 (`a2063226`), acdc a/b/c + ac1 | Pass | Both profiles logged `proved its identity` for all four nodes. Private room: chat both ways before and after a restart, voice heard both ways. B hard-killed and restarted with its QUIC stream still registered: all four proofs and relays within 0.1 s, then it fetched its key from keyer A (epoch 1, 1 ms). A rejoined voice at epoch 2 after B, alone, rotated to 3; A's first unopenable frame minted epoch 4, installed by B in the same millisecond. Not a full §1 run. The profiles first shared UDP 61045, which cost A its relays until B was moved; fixed in `quic_tls.rs` after this build. |
| 2026-11-22 | Room certificates: a member restores a forgotten room | 1.0.511.0 dev package from `ab8b84c` plus the uncommitted room-certificate change, desktop profiles A (owner) and B (member) on one machine | `ced45ed8210d` (same change), acdc a/b/c + ac1 | Partial pass | A's replay signed the certificate for its private room "test it" and B took it from the room list. All four nodes stopped together, then started, so no node held the room. B alone, A closed: every node logged `Materialized SFU room from its certificate` and admitted B to its chat. A temporary probe with a fresh identity, the room id and the token `x` got `room_absent` while the room was gone, then `invalid_token` (chat) and `not_allowed` (voice) once it was back. A then rejoined from its stored certificate, minted epoch 0, and B installed it within 30 ms. Chat and voice between A and B were not exercised: nobody operated the windows. A rolling restart does not clear a room, because a sibling re-gossips it. |
| 2026-11-22 | Idle room expires across a cluster | Desktop profile B, 1.0.511.0 dev package as above | `3a7919132981` (rooms in use only in `RoomRoster`), acdc a/b/c + ac1 | Pass | B subscribed to "test it" at 19:55:18 and closed at 19:56. All four nodes logged `GC idle SFU room: 716071e59523d47f` between 20:13:43 and 20:14:07, and none recreated it through 20:15:18. On the previous build each node got the room back from a sibling's roster about 13 s after collecting it, every 16 minutes. |
| 2026-12-11 | Chat and voice after certificate restoration and invite reset | Two local Rust client sessions with disposable profiles via [room_certificate_live](../rust/doubleslash-client/examples/room_certificate_live.rs) | Local Windows supernode, pre-rotation baseline and updated build | Transport pass | With the owner offline, the member restored the room after a supernode restart. Both clients exchanged decrypted chat and decoded Opus in both directions. On the updated build, resetting invites evicted the member. The old link was refused before and after a second restart. A fresh link restored access and both directions of chat and Opus worked again. This run used generated audio and left installed desktop and phone microphone and speaker checks open. |
| 2026-12-11 | 3 (Windows two-client + room media) | Packaged `dist\DoubleSlash\DoubleSlash.exe` 1.0.526.0, file dated 2026-12-08, copied into `Z:\ds-accept\bin\A` and `bin\B`. Checkout when this row was written was `d7f053f`; that is not the binary's commit. Profiles A ("test") and B ("test 2") on one Windows 11 Pro 10.0.26300 machine, one Logi C270. | acdc O6EyR6ul, GrdMbVSf, mFZjzAeQ, and hmv4hle_ each logged `proved its identity`. The build attestation is debug-level and was not in this info log. | Partial | Direct call stayed up (Direct, about 5 ms, 19 minutes). 3.1 not passed: A sent the C270 as VP9 640x360 at 15.1/30 fps and ~300 kbps from 01:31:36Z; B's tile of "test" was near-black, not an identifiable picture. B sent a window, logged as HDR screen capture at 29.8/30 fps from 01:34:13Z; A's tile of "test 2" showed that window. The call view has no local preview tile, so the local-versus-remote preview check could not be made. 3.2 and 3.3 not run: no third or fourth profile. 3.4 not run: this shell was not elevated, so the UDP firewall cut was not applied. 3.5 not run: the camera was not unplugged or disabled. 3.6 partial: ffmpeg held the C270 over DirectShow, B selected it and started, open succeeded, then `camera failed 121 times` with `0xC00D3704` and `capture ended on its own` at 01:49:04Z. There was no `could not open camera source` line. The share control returned to off and the peer tile stayed "Camera off". Nothing on screen said the camera was unavailable; that text is only the tray tooltip. No crash. 3.7 not run: this build encoded VP9. 3.8 partial: stopping A's camera at 01:34:57Z left B on avatar plus "Camera off", not a frozen frame. Suspending B for 12 s while it was sharing (not a network cut) made A log `no frames from 7ab9d54e for 10s; marking the tile stale` at 01:40:18Z and show the last frame with "Stream stalled — waiting for video". Resume cleared the badge. The two states do not look the same. A firewall cut of the sender was not run. 3.9 not run: clumsy is not installed. Log copies and screenshots are under `Z:\ds-accept\reports\s3\`. The checklist stays open. |
| 2026-12-11 | 1 (group-key convergence, keyer log) | Packaged `dist\DoubleSlash\DoubleSlash.exe` 1.0.526.0, file dated 2026-12-09 02:11 UTC. Profiles A and B ran from `Z:\ds-accept\bin`. Profile C ran through a junction onto A's bundle. Checkout when this row was written was `d7f053f`; that is not the binary's commit. A ("test", SwuHKTKE), B ("test 2", yrA02xhZ), and new C ("test3", jGgW9lU0) on one Windows 11 Pro 10.0.26300 machine. | acdc O6EyR6ul, GrdMbVSf, mFZjzAeQ, and hmv4hle_ each logged `proved its identity`. The build attestation is debug-level and was not in this info log. | Partial | Private room "test it" (`716071e5`), not `default`. A and B joined voice and B was muted. A stayed the keyer. C accepted the room invite at 03:24:07Z, which subscribed it to chat, then was killed, restarted, killed, restarted, and killed. A's `keyer view of room 716071e5 changed via` lines were: `+[yrA02xhZ]` and mint epoch 0; `+[jGgW9lU0]` at epoch 0; `-[jGgW9lU0]` via GrdMbVSf and rotate to epoch 1, sealing to yrA02xhZ; `+[jGgW9lU0]`; `-[jGgW9lU0]` via GrdMbVSf and rotate to epoch 2; `+[jGgW9lU0]`; `-[jGgW9lU0]` via mFZjzAeQ and rotate to epoch 3. Every departed set was only jGgW9lU0. Per-node sizes stayed at the remaining members. B installed epochs 0, 1, 2, and 3. Epoch 0 was rejected once (`not elected keyer or bad epoch`), then B asked and installed it about 900 ms later. Epochs 1, 2, and 3 were installed within 1 ms of the rotation, and B logged no further key request. The staying member was not dropped, the epochs-2-and-3 miss did not repeat, and there was no code change. Not run: killing B during a rotation, the firewall cut (this shell was not elevated), and an ear check that B could hear A. Logs are under `Z:\ds-accept\reports\gk\`. The checklist stays open. |
| 2026-12-12 | 1 (group-key: kill across a rotation) | Same packaged 1.0.526.0 clients and profiles as the 2026-12-11 §1 row. Checkout when this row was written was `d7f053f`; that is not the binary's commit. | Same acdc nodes. Each proved its identity. hmv4hle_ logged as a sibling in cluster `acdc` with the other three, so this fleet is one cluster. | Partial | Private room "test it" (`716071e5`). A stayed the keyer and minted epoch 0; B and C each asked A and installed epoch 0. A and B joined voice; B was muted. C was hard-killed at 05:47:57Z. No rotation had been logged by 05:48:27Z, when B was hard-killed. A's next keyer-view line was at 05:50:02Z: `-[jGgW9lU0]` via mFZjzAeQ, then `rotating room 716071e5 to epoch 1 after [jGgW9lU0] left; sealing to [yrA02xhZ]`. B had been dead for about 95 s. B's log from that process stops at epoch 0. A logged `giving up waiting for ack from yrA02xhZ room 716071e5 epoch 1 after 16 attempts` at 05:50:18Z. B's own departure was applied at 05:50:37Z (`-[yrA02xhZ]`, rotate to epoch 2, sealing to nobody). B was restarted at 05:50:48Z, logged `no key for room 716071e5; asking keyer SwuHKTKE (attempt 1)`, and installed epoch 2 in the same millisecond. A logged the rejoin and B's ack of epoch 2. Both logs end on epoch 2. B rejoined voice muted at 05:51:16Z. This was not a kill inside the rotation: the cluster took about two minutes to drop each hard-killed member, and the earlier same-day kills had rotated in about 150 ms. Not run: an elevated firewall cut (`Cut needs an elevated PowerShell`), an ear check, and a second unrelated cluster for the public-room key check. Copies: `Z:\ds-accept\reports\gk\A-20261212-kill-rotation.log`, `B-20261212-dead-across-rotation.log`, `B-20261212-rejoin.log`, `C-20261212-before-kill.log`. The checklist stays open. |
| 2026-12-12 | 3 (Windows camera probe) | `d7f053f` working tree, client library tests on Windows with a Logi C270 | — | Capture probe passed | `cargo test --locked --offline --no-default-features --lib video::camera::tests::captures_a_frame_from_the_default_camera -- --ignored --nocapture --test-threads=1` enumerated the camera and negotiated 640×360 outside the sandbox. The test checked frame dimensions, plane consistency, and nonuniform luma. The sandboxed run failed to open the device with `0x80070005`. Rechecking the near-black remote camera tile in a packaged call remains open. |
| 2026-12-12 | 1 and 3 (room camera fan-out and rotation) | Three headless Rust clients from the `d7f053f` working tree on Windows, with a Logi C270 and fresh disposable profiles | Temporary standalone LAN supernode from the working tree, reported version 1.0.488.0 | Transport passed | A captured a 640×360 frame through Media Foundation, encoded it as VP9, and sent it through the private-room QUIC relay. Only B and C subscribed. Both decoded a 640×360 image with luma spanning 57–255. After C shut down, B installed epoch 1 about 24 ms after the keyer rotated and received another frame. Packaged rendering, late-join recovery, listener audio, and network cuts remain open. |
| 2026-12-12 | 2 and 3 (test setup) | Windows nightly and Pixel 11 on Android 17, both reporting 1.0.540.0. Two disposable Windows profiles. | Temporary standalone LAN supernode built from the working tree, reported version 1.0.488.0 | Setup only | Both Windows test profiles authenticated the node and replayed the private room. The phone reached the signaling port over Wi-Fi. Android was locked before it joined, and a Windows firewall prompt blocked the packaged client controls. No audio or video passed between the packaged clients during this run. |
| 2026-12-12 | 2 (Android private-room voice and short Wi-Fi cut) | Packaged Windows nightly and Pixel 11 on Android 17, both reporting 1.0.540.0. Disposable Windows profile. | Temporary standalone Wi-Fi/LAN node, reported version 1.0.488.0, attestation `82898893097c-dirty` | Two-way audio confirmed. Handover still open. | Both clients joined a private room over QUIC and shared epoch 0. The tester initially heard neither direction while desktop used push-to-talk. They heard both directions on the retry with desktop Voice Activation. The 60-second audio check was not timed. With the phone in voice, Wi-Fi was disabled for four seconds and restored. The room node's WebSocket aborted at 17:29:54.117 CST, about 650 ms before the first handover probe. Wi-Fi returned by 17:29:58.352. A dial started on cellular still ran to its 15-second timeout. The phone verified the node again at 17:30:11.825 and reconnected its QUIC relay at 17:30:11.951. No automatic voice rejoin was recorded. Cellular could not reach this LAN node. Screen-off, Doze, a long outage, and direct-call handover were not run. |
| 2026-12-14 | 3 (Windows two-client + room media) | Debug `rust\target\debug\doubleslash-client.exe` 1.0.546.0, 62,821,888 bytes, written 2026-12-13 20:31 local, `--features qt-ui,console`. Checkout `eaaea26`. That binary also contains the uncommitted invite-handoff edit in `bridge.rs`; the video path was not part of that edit. Profiles A ("test", SwuHKTKE), B ("test 2", yrA02xhZ), and C ("test3", jGgW9lU0) on one Windows machine, one Logi C270. The Store app stayed on its own profile. | acdc O6EyR6ul, GrdMbVSf, mFZjzAeQ, and hmv4hle_. Each connection used for the room logged `proved its identity`. Private room "test it" (`716071e5`). | Partial | One machine. 3.1's two-camera sentence was not run. On the direct call, A sent the C270 as VP9 640×360 at 30 fps and about 590 kbps from 04:32:38Z. B's tile showed the ceiling light (sampled luma max 255). B sent the primary 3840×2160 HDR display, scaled to 640×360, from 04:35:33Z, and A's tile showed that desktop. Settings › Video, with that desktop on the call, showed the local ceiling. The call view has no local preview tile. The 2026-12-11 near-black direct-call tile was not reproduced. 3.2: all three joined voice in "test it". Senders were the camera and the screen. A saw the desktop. The camera scene had become a dark ceiling with the fixture at the edge (capture about 57 ms, 15.1/30 fps, about 300 kbps); the local preview and B's tile matched it. B also opened a second tile labeled with the full public id that stayed on "Waiting for video…". C's decode thread started at 04:47:24Z on the first inbound frame, before Watch. Watch at 04:48:01Z logged `subscribing to 1 sender(s)` then `subscribing to 2 sender(s)`. Join does not publish the empty watched set, so the room forwarded video before C opted in. Stopping the camera at 04:48:52Z left C on the avatar and "Camera off" while the screen stayed up. 3.3: no fourth profile. C was the third member, joining a stream whose keyframe interval is 4 s. About 2.2 s after Watch, C showed the camera and "Waiting for video…" for the screen. C logged `rebuilding vp9 decoder for yrA02xhZ after 15 failures: libvpx VP9 decode failed` at 04:48:06Z, 04:48:07Z, 04:48:14Z, and 04:48:33Z. The screen was visible on the 04:48:15Z shot, about 14 s after Watch. 3.4 not run: this shell was not elevated. 3.5 not run: the camera was not unplugged, and disabling it needs elevation. 3.6: ffmpeg held the C270 and was capturing. A then started it. The log was `camera capture started`, then `camera failed 121 times` with `0xC00D3704` and `capture ended on its own` at 04:42:08Z. Settings showed "Camera off" and "Sharing is off". No on-screen unavailable state. No crash. A stop before that hold had released the device. 3.7 not run: this build encoded VP9, and libvpx is not a feature flag. 3.8: stopping the camera at 04:36:15Z left B on the avatar and "Camera off", including after `no frames from 3b984635 for 10s; marking the tile stale` at 04:36:25Z. Suspending the debug client A from 04:40:40.984Z to 04:40:54.220Z made B log that stale line at 04:40:50.990Z and show the last frame with "Stream stalled — waiting for video". Resume cleared the badge. The Store app was not suspended. A firewall cut of the sender was not run. 3.9 not run: clumsy is not installed, and this shell cannot add a QoS policy. Shots and log copies are under `Z:\ds-accept\reports\s3\20261214\`. The checklist stays open. |
| 2026-12-14 | 3 (empty subscribe and mid-join pictures, later the same day) | Debug `rust\target\debug\doubleslash-client.exe` 1.0.546.0, 63,029,760 bytes, written 2026-12-14 10:14:33 local, `--features qt-ui,console`. Checkout `eaaea26` plus the uncommitted pending-subscription flush. An earlier binary the same morning, 63,025,664 bytes written 09:50:06, stored a watch set and resent it on join, and still dropped the desktop's startup publish because that call returns before unlock installs the command channel. Profiles A (SwuHKTKE), B (yrA02xhZ), and C (jGgW9lU0). One Logi C270. The Store app stayed on its own profile. | Same acdc cluster, nightly@5b4b1c03dd40, which replicates signed keyframe requests. Private room "test it" (`716071e5`). | Partial | The 09:50 binary is not a clean empty-subscribe result: C's decode thread started at 16:08:20.110Z, about 165 ms after voice connected, and C never logged `subscribing to 0 sender(s)`. On the 10:14:33 binary, C logged `subscribing to 0 sender(s)` at 16:15:21.584Z, about 30 ms after voice connected. A then sent the C270 as VP9 640×360 at 30 fps and 600 kbps from 16:15:29.594Z. B sent the primary 3840×2160 HDR display, scaled to 640×360, from 16:15:34.840Z, and also started content-audio capture. C's decode thread stayed down through both of those. Watch was clicked at 16:15:43.064Z. C subscribed to 1 sender at 16:15:43.069Z and to 2 at 16:15:43.106Z, and the decode thread started at 16:15:43.114Z. One keyframe request followed at 16:15:43.150Z, for SwuHKTKE, after 3 VP9 decode failures. There was no decoder rebuild and no second request. The shot `Z:\ds-accept\reports\s3\20261214-retest\c2\27676.png` at 16:15:45.570Z shows the ceiling and the desktop, with no "Waiting for video…". That is a 2.5 s upper bound from the click to the shot, not a sampled first-frame time. 3.3's fourth-member sentence was not run. 3.1's two-camera sentence, 3.4, 3.5, 3.6, 3.7, and 3.9 were not run on this binary. The checklist stays open. |
| 2026-12-14 | 3.6 (camera held by another app) | Same 10:14:33 debug binary and profiles as the empty-subscribe row. ffmpeg 9.0 held `video=Logi C270 HD WebCam` over DirectShow at 640×480. Profile A was in voice in "test it" and was not sharing when the hold started. | Same acdc cluster. | 3.6 passed. Section stays Partial. | A started the default camera at 16:21:58.302Z. The log was `camera capture started`, then `camera failed 121 times, stopping: ReadSample: Hardware MFT failed to start streaming due to lack of hardware resources. (0xC00D3704)` at 16:21:59.166Z, then `capture ended on its own` with that same reason. The voice dock showed `Camera unavailable. ReadSample: … (0xC00D3704)`. The share button's accessible name was that sentence. No crash. Shot: `Z:\ds-accept\reports\s3\20261214-retest\cam\35492.png`. After ffmpeg exited, A started the camera again at 16:24:00.187Z and sent frames (26.5/30 fps). A chosen stop at 16:24:18.805Z logged only `camera capture stopped`. The dock button returned to `Share video`, and the unavailable sentence was gone. Shot: `Z:\ds-accept\reports\s3\20261214-retest\cam3\35492.png`. 3.5 was not run: the camera was not unplugged. |
| 2026-12-14 | 2 (phone joined the private room) | Pixel 11, installed `com.doubleslash.client` 1.0.540.0 from 2026-12-10. Desktop profiles A, B, and C on the 10:14:33 debug binary, 1.0.546.0. Not the same commit. | acdc, private room "test it" (`716071e5`). | Not a pass | The user joined the phone into the room. The phone header showed 4 in voice and a 15 ms ping with no loss. Profile A's dock showed Voice connected, Direct, about 35 ms, 4/4 nodes, and the room's voice count was 4. The phone's own dock stayed on Offline for the whole look, including while that roster and ping were live. Speaker was on and the microphone was unmuted for 16:38:39Z–16:39:39Z. At 10:39:51 local the phone posted one 640×360 video buffer, luma 16–204, after subscribing to 1 sender. No timed both-ways sample was logged in that window. The user later confirmed, by ear, that audio is working, and then that video and audio are visible on both sides of this session. Screen off, Doze, and handover were not run. The phone stayed on USB. The phone APK and the desktop binaries are different builds, so §2 stays open. |
| 2026-12-16 | Store item: invite activation, portable client | Packaged `dist\DoubleSlash` 1.0.559.0 (`52ad6fb`) copied into `Z:\ds-accept\bin\B`, then the same bundle with a release `qt-ui,webengine` exe from `52ad6fb` plus the uncommitted log, in-handshake identity and single-INIT changes. Profile B ("test 2", yrA02xhZ), keyring unlock. Inviter: [invite_handoff_live](../rust/doubleslash-client/examples/invite_handoff_live.rs), a headless manager with a device key, a throwaway identity and no supernode, on the same Windows 11 machine. | B was connected to acdc; the inviter had no supernode, so every handshake went direct over LAN QUIC. | Pass for the portable client. Store package still open. | On `52ad6fb` as built: B started with invite 1 on its command line and accepted it 1.2 s later; with B's window open and directly connected, a second launch with invite 2 exited in 0.05 s, logged `handed the invite to that window`, and the inviter redeemed invite 2 0.26 s after that launch. Three faults showed up and are fixed in the working tree: (1) the second launch truncated the running window's log, leaving a NUL-filled gap; (2) a stale contact of B whose stored LAN address now belonged to the inviter was redialed every few seconds, and each misdirected connection replaced B's live session on the inviter's side, so the open-session path was never reached; (3) with the session open B sent INIT twice (on the session and as a relay copy that also took the session), which drew `InviteHandshakeAccept for unknown invite_id`. Final run 02:54Z on the fixed exe, inviter on the stale contacts' port 61075: every stale redial failed in the TLS handshake (`invalid peer certificate`), the inviter logged no session drop, invite 2 went `on the open QUIC session` and drew one ACCEPT, and the window's log had the duplicate's line appended and no NUL bytes. HKCU `doubleslash`/`d` commands were saved and restored around each run. |
| 2026-12-17 | Large file: room pull with voice; group key after a failover | Two headless sessions in one process, [room_file_voice_live](../rust/doubleslash-client/examples/room_file_voice_live.rs), release build from `c328020` plus the uncommitted failover change. Fresh identities each run, private room on node a, one session voicing a tone in 3 s talkspurts. | acdc a/b/c and ac1 a1: nightly `7809c4ddaf3a`, then local builds `a154c50e5a66`, `509cbd9c461e` and `e09aa51c7530` (room members shared between nodes; room set announced on change; diagnostic lines). | Keying after a failover passed. The room pull does not pass. | Nightly, 4 GiB: within 3 s of the download starting, node a overran its queue to the receiver and closed it; the receiver failed over to hmv4hle_. The sender, still on node a, saw the receiver leave, rotated to epoch 1 sealed to no one, and refused the receiver's epoch 2 for the rest of the run: the receiver heard nothing after that. With members shared: a forced failover (`ss -K` on the receiver's socket) showed no key change at all; the moving member joined b, c and a1, and without the client change stayed on all three, so it heard every frame three times. With the client change it left b and c, and a later forced failover lost one frame. In one run the receiver, dropped by the queue overrun, heard nothing for about 5 s, before the nodes logged enough to say why. The download stalled at every failover: room file frames are not replicated between nodes. During this work one forced close hit the user's own desktop connection by mistake; it reconnected in about a second. |
| 2026-12-17 | Large file: room pull with voice, paced by acknowledgements | Same harness, release build from `fc63378` plus the uncommitted pacing change (32-chunk window, an acknowledgement every 8 chunks). Fresh identities, private room on node a, 1 GiB, 3 s talkspurts, 20 s baseline. | acdc a/b/c and ac1 a1 on local build `e09aa51c7530`; the pacing change is client-only. | Pass for one node. | The receiver stayed within one percentage point of the sender for the whole 361 s (about 3 MB/s), with no retries and no disconnect, and the SHA-256 matched. Voice during the transfer: 12,041 frames, 1 lost (0.01%), worst gap 66 ms; baseline and after were clean. The run before the change (same parameters) had node a close the receiver at about 20 s. Not covered: failover during a download (room file frames still do not cross nodes), the 4 GiB size, and 1:1 transfers relayed through a node. |
| 2026-12-17 | Large file: 4 GiB room pull with voice, paced | Same harness and pacing build as the row above (the change was committed as `02a0d39`). Fresh identities, private room on node a, 4 GiB, 3 s talkspurts, 20 s baseline. | acdc a/b/c and ac1 a1 on local build `e09aa51c7530`. | Pass for one node, headless clients. | 4,294,967,296 bytes in about 1,440 s (about 3 MB/s). The receiver stayed in step with the sender, with no retries and no disconnect, and the SHA-256 matched. Voice during the transfer: 48,040 frames, 1 lost, worst 10 s window 0.3% lost, worst gap 69 ms; baseline and after were clean. Not covered: the packaged desktop and Android clients, 1:1 transfers relayed through a node, a transfer lasting over an hour, and a full disk. |
| 2026-12-17 | Large file: room pull across forced failovers | Same harness, release build from `02a0d39`. Fresh identities, private room on node a, 1 GiB, offer window 900 s, 3 s talkspurts. | All four nodes on local build `8f651afb410e` (room file frames cross nodes), deployed at 04:21:21Z. | Pass for the download. Voice from the sender went silent for about 70 s after the first failover, because of stale cluster links. That is fixed in `9cebe50227be`, which has not yet been through a failover run. | At 04:22:48Z the receiver's WebSocket to node a was closed (`ss -K`), and it failed over to a1. The download then stalled at 6% until 04:24:21, and the receiver heard nothing from 04:22:58 to about 04:24:05 (2,546 frames lost). Cause: the deployment had restarted b and a1 minutes earlier, and the binaries they replaced did not close their cluster links. Node a kept the dead links until the 120 s QUIC idle timeout, giving up on them at 04:23:23 and 04:24:03. Meanwhile it told the sender the room was empty, so the sender rotated the key with no one to seal it to. Once the link to a1 came back, the receiver was keyed again, and its resume crossed nodes (a1 to a to the sender). From then on it stayed in step. At 04:26:05Z the sender's WebSocket was closed, and it failed over to a1: 2 voice frames were lost, the download did not stall, and the key did not change. The transfer finished in 453 s (2.4 MB/s) with no retries, and the SHA-256 matched. Voice during the whole transfer: 12,528 frames, 2,551 lost (16.92%), almost all of them in that one window. Afterwards nodes close their links on shutdown, and a dialed link gives up after 30 s of silence. On `9cebe50227be`, restarting node b at 04:35:07Z: a and c logged the link closed within 10 ms and relinked within 1.1 s. While that build was being deployed, a1's old binary again stopped without closing, and node a gave up on it 39 s later. |
