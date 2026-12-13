# DoubleSlash on Android

The Android client runs the **same Rust core as the desktop client** — the same
transport, crypto, stores and feature registry — behind a native Kotlin/Compose
UI. Nothing about the trust model changes: identity is generated on the device,
with encrypted backup export available only at the user's request. There is no
mandatory first-party identity, discovery or presence backend.

## Why not Qt/QML

The desktop UI is cxx-qt over QML. That was considered and rejected for Android:

* `cxx-qt-build` has no `androiddeployqt` integration, so APK packaging would be
  bespoke build-system work rather than configuration.
* The QML is desktop-shaped — a custom title bar, pop-out windows, hover states,
  right-click menus — so "reuse the UI" would have meant rewriting most of it
  regardless.
* Qt WebEngine, which backs the in-app portal, the browser panel and file
  preview, **does not exist on Android at all**.

The core was already separable (`build_headless.bat` builds it with no `qt-ui`
feature), so the split cost nothing structurally.

## Layout

| Path | What it is |
|---|---|
| `rust/doubleslash-android/` | JNI bridge crate — `cdylib`, its own workspace |
| `android/` | Gradle project (Kotlin, Compose, Material 3) |
| `android/app/src/main/jniLibs/` | Where cargo-ndk drops the built `.so` (gitignored) |

The bridge crate depends on `doubleslash-client` as a plain library. It never
enables `qt-ui`, which is what keeps Qt out of the Android dependency graph.

## The JNI boundary

Four lifecycle/command methods, on `com.doubleslash.client.NativeCore`:

```
String nativeVersion()
long   nativeStart(String homeDir, String passphrase, String keyfilePath,
                   String storedKey, Context context, EventSink sink)
String nativeCommand(long handle, String json)
void   nativeStop(long handle)
```

Plus three for what JSON cannot carry:

```
void nativeSubmitCameraFrame(ByteBuffer y, ..., int rotationDegrees)  // CameraX -> encoder
long nativeAttachVideoSurface(Surface surface, String peerId)         // decoder -> view
void nativeDetachVideoSurface(long token)
```

Everything else rides a **JSON command/event channel**. Kotlin sends
`{"cmd": "...", ...}` and gets `{"ok": true, ...}` or `{"ok": false, "error": "..."}`;
the core pushes events as `{"event": "...", ...}` to `EventSink.onEvent`.

This is deliberate. The desktop bridge exposes many QML invokables; mirroring
each as its own `external fun` would mean changing declarations on both sides of
the boundary every time one moved. One channel means a new feature is a new
`match` arm in `command.rs` and a new `when` branch in Kotlin.

**Real-time payloads stay out of the JSON channel.** `SfuAudioReceived`,
`DirectAudioReceived`, `VideoFrameReceived`, `ContentAudioReceived` and
`PortalGameDatagram` are filtered out in `event.rs` — they arrive hundreds of
times a second carrying raw payload bytes, and their pipelines live on the Rust
side. Audio I/O reaches the device through cpal's Oboe backend without touching
JNI at all. Received video is decoded in Rust and drawn into the `Surface`
a `TextureView` attached. The window is asked for an RGBA buffer the size of
the frame; a lock that comes back a different size is scaled into, so the tile
is not posted empty. The buffer keeps the consumer's dataspace unless that
dataspace is HDR, in which case it is set to sRGB. Only rare, edge-triggered
facts (`peer_video_size`, `peer_video_stalled`) come back as events.

### Threading

Events are pumped by a dedicated OS thread (`doubleslash-events`), not a tokio
task. Delivering an event means calling into the JVM, which requires the calling
thread to stay attached — and tokio moves tasks between worker threads freely,
so a task would have to attach and detach around every single event.

## Building

### One-time setup

```powershell
# NDK + a CMake that libopus accepts (CMake 4 rejects its cmake_minimum_required)
sdkmanager "ndk;28.2.13676358" "cmake;3.31.6" "platforms;android-36" "build-tools;36.0.0"

rustup target add aarch64-linux-android
cargo install cargo-ndk
```

Then point `android/local.properties` at the SDK, using **forward slashes** —
Java properties files silently eat single backslashes, which turns
`C:\Users\...` into `C:UsersAWOL...`:

```properties
sdk.dir=C:/Users/you/AppData/Local/Android/Sdk
```

### Build

Packaging also requires Node.js 20+ and `cargo-about` 0.8.4. Every variant gets
the same notices: Rust dependency texts, the vendored Opus and libvpx notices,
and the Android native/JVM supplements under
`packaging/licenses/<target>/android/`. See [dependency licensing](LICENSING.md).

```powershell
cd android
./gradlew assembleDebug          # or assembleRelease
./gradlew bundleRelease          # Play Store artifact (.aab); needs DOUBLESLASH_KEYSTORE
```

Gradle runs `cargo ndk` itself — `cargoBuildDebug` / `cargoBuildRelease` are
wired ahead of `mergeDebugJniLibFolders`, so one command builds the whole thing.
The Android debug build maps to cargo's dev profile and release to release; a
release APK carrying a dev-profile core would be unusably slow through the Opus
and VP8/VP9 paths, whose C (and NEON intrinsics) are only fast when optimised.
The repository pins AGP 8.9.3, Gradle 8.11.1, NDK 28.2.13676358 and CameraX
1.4.2. Read current values from `gradle/libs.versions.toml`, the Gradle wrapper
and `app/build.gradle.kts`; these are build inputs, not store-policy guarantees.

To build the core alone:

```powershell
cd rust/doubleslash-android
cargo ndk -t arm64-v8a --platform 26 -o ../../android/app/src/main/jniLibs build --lib
```

### ABIs

`gradle.properties` sets `doubleslash.abis=arm64-v8a`. Each extra ABI is a full
Rust build of the core *including libopus and libvpx*, so add `x86_64` only when
you actually need the emulator. An `x86_64` build also needs nasm 2.14+ for
libvpx's SIMD assembly, or `DOUBLESLASH_VPX_GENERIC=1`. `doubleslash.ndkApi` must stay equal to `minSdk`
(26): cargo-ndk bakes it into the clang target triple, and a mismatch produces a
library `dlopen` refuses on older devices with no useful diagnostic.

## Tests

Host checks (fmt, clippy, `cargo test` of the JNI crate) run as part of
[scripts/ci_local.ps1](../scripts/ci_local.ps1) / [ci_local.sh](../scripts/ci_local.sh).
When an Android SDK is configured they also run `gradlew testDebugUnitTest`;
when the pinned NDK, `cargo-ndk`, and `aarch64-linux-android` are present they
clippy the JNI cdylib through cargo-ndk. Pass `-IncludeAndroidApk` /
`--include-android-apk` for `assembleDebug`. Skip the NDK clippy with
`-SkipAndroidNdk` / `--skip-android-ndk`. The Android workflow runs those
Gradle unit tests and the cargo-ndk clippy on `develop`, and it also runs
`assembleRelease` so the minified release build is exercised. The nightly
prerelease stays the debug APK.

```powershell
cd rust/doubleslash-android && cargo test        # host - no device needed
cd android && ./gradlew testDebugUnitTest     # JVM
```

Both run on any machine: the Rust tests cover the pure halves of the JNI layer
(frame packing and rotation, command parsing, event mapping, media routing) and
the Kotlin tests cover the JSON boundary and the display models.

Two of them exist because of specific regressions and should not be deleted as
redundant:

* `session::tests::inbound_direct_audio_reaches_the_call_controller` - filtering
  media out of the event JSON *without* routing it to `CallController` made
  calls connect, signal correctly and stay completely silent. A wiring bug, so
  only a wiring test catches it.
* `command::tests::every_known_command_has_a_match_arm` - a range edit once
  deleted `room.join` and `room.leave` while leaving them advertised;
  everything still compiled, because a missing arm just falls through to the
  catch-all. The test reads its own source, which is crude, but `dispatch`
  needs a live `Session` and cannot be called from a unit test.

**Not covered, and worth knowing:** the JNI boundary itself (no instrumented
tests), session lifecycle, and anything needing a device or a live core. Those
gaps are why on-device logcat has been the real test harness so far.

## 16 KB page alignment

Android 15+ can run with 16 KB memory pages, and a shared library whose `LOAD`
segments are 4 KB-aligned will not load there. Check every native library in the
APK, not just ours:

```powershell
unzip -o app-debug.apk "lib/arm64-v8a/*"
llvm-readelf -l lib/arm64-v8a/<name>.so | findstr LOAD   # Align must be 0x4000
zipalign -c -P 16 -v 4 app-debug.apk                     # and the zip itself
```

**NDK r28 emits 16 KB-aligned segments by default**, so `libdoubleslash_android.so`
needs no linker flags. The risk is dependencies: CameraX **1.3.4** shipped
`libimage_processing_util_jni.so` at 4 KB and produced exactly this warning on a
Pixel. Fixed by moving to CameraX **1.4.2**. Any new dependency carrying a `.so`
is worth re-checking with the commands above.

## Install and debug

```powershell
adb install -r android/app/build/outputs/apk/debug/app-debug.apk
adb logcat -s DoubleSlash
```

Rust logging goes to logcat under the tag `DoubleSlash` via a `MakeWriter` over
liblog (`logcat.rs`) — an Android process has no stdout anyone can read, so the
default `tracing_subscriber` writer would send every line into the void.

## Cross-compilation fixes this required

Four changes; the first three were latent cross-compilation bugs in shared
crates rather than Android special-casing:

1. **`doubleslash-opus/build.rs`** keyed its platform branches off `cfg!(target_os)`,
   which in a build script describes the *host*. It now reads
   `CARGO_CFG_TARGET_OS`, and passes the NDK's `android.toolchain.cmake` plus
   `ANDROID_ABI` / `ANDROID_PLATFORM` — without the toolchain file, cmake's
   Android-Determine module aborts with "Neither the NDK or a standalone
   toolchain was found".
2. **`doubleslash-vpx/build.rs`** emitted `cargo:rustc-link-lib=pthread` for every
   non-Windows target. Bionic implements pthreads inside libc and ships no
   `libpthread` at all, so that is a hard link error rather than a no-op.
3. **`arboard`** (clipboard) has no Android backend. It is only ever used by the
   Qt bridge, so it moved to an optional dependency behind the `qt-ui` feature —
   which also drops it from headless desktop builds.
4. **`libc++abi` was never linked** (`rust/doubleslash-android/build.rs`).
   `oboe-sys` emits only `-lc++_static`, which supplies libc++ but not the ABI
   layer under it. The link *succeeded* — a shared object may have undefined
   symbols — and failed only on the device as
   `dlopen failed: cannot locate symbol "__cxa_pure_virtual"`. The build script
   now adds `-lc++abi` **and** `-Wl,--no-undefined`, so any future missing
   library is a build error instead of a crash on someone's phone.

## Wireless debugging

Bootstrapping over USB is the shortest path and skips the pairing-code flow:

```powershell
adb tcpip 5555                     # phone must be on USB for this one command
adb connect <phone-ip>:5555        # ip from: adb shell ip -o -f inet addr
adb -s <phone-ip>:5555 install -r android/app/build/outputs/apk/debug/app-debug.apk
```

The phone and the host have to be on the same subnet. `adb tcpip` mode does not
survive a reboot — redo those two commands after one, or use
Developer options > Wireless debugging > *Pair device with pairing code* and
`adb pair` if no cable is available at all.

**With both transports attached, always pass `-s`.** Plain `adb` refuses when
two devices are listed, and scripts that shell out to it will fail on the
ambiguity rather than pick one — `push_android_profile.ps1` takes `-Serial` for
exactly this.

A 35 MB debug APK installs in about four seconds over Wi-Fi, so there is little
reason to stay tethered.

## Using your desktop identity on the phone

Use the **Devices & Backups** wizard for normal transfers, including release
builds: export a `.dbackup` on desktop, transfer the encrypted file, and choose
**Restore backup or load another identity** on Android's unlock screen. The
backup password is sufficient; restore sets a new local unlock passphrase and
preserves any existing profile. Available attachments can travel with history.
See [Devices and backups](DEVICES_AND_BACKUPS.md). Quit the desktop before
connecting the phone; this is still a move, not simultaneous device linking.

The following script is an alternative for developer/debug installations.

`scripts/push_android_profile.ps1` copies an existing profile onto a connected
device — `identity.dat` plus, unless you pass `-IdentityOnly`, `peers.dat`,
`my_rooms.dat` and `chat_history.db`. The stores are encrypted with keys
*derived from* the identity, so they decrypt on the phone once the identity
matches.

```powershell
adb install -r android/app/build/outputs/apk/debug/app-debug.apk
./scripts/push_android_profile.ps1              # or -IdentityOnly
```

App-private storage is not writable by `adb push`, so the script stages through
`/data/local/tmp` and copies in with `run-as` — which only works against a
**debug** build, because release builds are not debuggable.

### Running one identity on the phone and the desktop

Builds include `device-routing` by default, so one identity can stay live on
the phone and the desktop at the same time, as long as **every** client and
supernode involved is such a build. See "Simultaneous-identity preview testing"
in `DEVICES_AND_BACKUPS.md`.

A single older build without it breaks this silently. An earlier nightly
running next to a current phone build makes the two devices keep dropping each
other's connections, and room keys split between them, so room chat reaches
some members and not others.

This is still a preview. There is no history sync: a direct message sent from
one device does not appear on the other.

### The passphrase does not travel

For a raw profile copy made by the script, the desktop OS keyring does not
travel: it caches the *derived AES key*, not the passphrase. Unlock the copied
identity with the original passphrase/keyfile. Android can then cache the file
key through its own Keystore if you choose to stay unlocked. A `.dbackup`
restore instead uses its independent backup password and sets a fresh local
passphrase, so it does not require the original credentials.

## What is wired, and what is not

The per-feature answer lives in [CLIENT_FEATURES.md](CLIENT_FEATURES.md), which
compares every desktop capability against the Android command surface. Keeping
the list in one place stops the two documents disagreeing — as they did while
camera capture, call accept/reject and Keystore auto-unlock landed here but the
list below still called them missing.

What is worth knowing here, because it is Android-specific rather than a
feature gap:

**`ndk_context` must be initialised in `nativeStart` and must stay there.** cpal's
Oboe backend asks it for the JavaVM and Android `Context` when opening a stream;
frameworks like `android-activity` register those, a plain JNI library does not.
Without it the first `StartAudio` panics and kills the `CallController` task, and
every later command then fails on a closed channel far from the real cause.
Relatedly, the panic hook that routes panics to logcat is load-bearing: Android
discards stderr, so a panicking tokio task otherwise dies in complete silence.

**The identity file key, not the passphrase, is what gets stored.** The `keyring`
crate compiles for Android but has no backend there, so `IdentityVault.kt` seals
the key the core exports (`identity.export_key`) with an AndroidKeyStore AES-GCM
key. See the identity section of [CLIENT_FEATURES.md](CLIENT_FEATURES.md).

**A foreground service owns the session.** A peer-to-peer client that dies when
the screen turns off cannot hold a session or receive a message, so the core
runs under a `specialUse` foreground service that upgrades to `microphone` /
`camera` before capture starts — Android 14+ refuses those types otherwise.
`dataSync` is the wrong bucket: Android 15 caps it at six hours and Play only
accepts it for short user-initiated transfers. The notification has a
Disconnect action; `Service.onTimeout` stops the service rather than crashing.
Play Console still needs a `specialUse` declaration (and a video of the
notification) at upload time.

The repository uses `compileSdk` / `targetSdk` 36 and `minSdk` 26. Before raising
the target, re-check platform local-network permission behavior and current Play
submission requirements; see [Phase 4 in the backlog](../backlog.md#access-local-network).

**Play policy surfaces in the client.** Terms of use (`TERMS.md`) must be
accepted after unlock before the Home screen; the version is stored in
`AppSettings.acceptedTermsVersion`. Mic and camera prompts show an in-app
disclosure first, because a call keeps capture running with the screen off.
The peer long-press menu and each room member's expanded actions offer **Block**
or **Unblock**, including members you have never trusted. **Settings → Privacy →
Blocked people** also lets you unblock anyone after leaving their room. Tap or
long-press another author's avatar on a room-chat message for the same action,
including on saved messages and attachments; your own avatar has no block menu.
Blocks are local to this device and suppress new direct contact, room messages, file
offers and media, and trust requests. Plain **Block** keeps history. **Block and
purge messages** confirms before clearing the whole private conversation,
including your replies, and removing only that person's messages from every saved
room on this device. Already blocked people also offer **Purge messages** in their
actions and the blocked list. Downloaded files and remote copies remain. Blocking
does not remove members or stop them seeing what you send in shared rooms. Blocked trusted peers are
hidden until you show hidden peers. There is no in-app reporting flow or central
report backend. The portal WebView loads only `d://` / `doubleslash://`; anything
else is blocked or opened in the system browser so the JS bridge cannot ride
along. The public privacy policy is
https://github.com/DoubleSlashSpace/DoubleSlash/blob/develop/PRIVACY.md.

The peer long-press menu also offers **Clear chat history**. It deletes that
conversation's sent and received messages on this device only; the contact,
other conversations and the peer's copy remain. A successful clear refreshes
the conversation immediately.

**Incoming calls while backgrounded.** `IncomingCallNotifier` posts a
`CallStyle` (API 31+) notification with Answer / Decline and a full-screen
intent for the lock screen. Decline is handled by `CoreService` so the
activity does not have to come up; Answer opens `MainActivity`. Play Console
needs a **full-screen intent** declaration for calling apps (`USE_FULL_SCREEN_INTENT`).

**Room text alerts while backgrounded.** Opt-in room notifications are posted
by `CoreService`, so they continue when the activity and its ViewModel are
destroyed while the session stays connected. Opening or muting a room cancels
its notification and any pending alert; disconnecting clears all room alerts.
Cluster copies are deduplicated. A notification stores the delivering supernode, and tapping it opens that cluster's room. The unread count stays keyed by room id. While a room is open, a `default` message is shown only when the event's supernode is in that room's cluster. Messages received from our other devices alert
too; local sends do not. The Peers page pins our own row above the peers: it
shows whether this device is online and how many other devices using the same
identity are connected, and tapping it (**Message myself**) opens a dedicated
text conversation between those devices.

The connection notification's **Disconnect** action stops the session, clears
its notifications, and closes the app task. It preserves the identity and the
existing **Stay unlocked** choice, so reopening uses the saved login when that
option is enabled. **Lock identity** remains the separate action that forgets
the saved key and requires unlocking again.

**Dependency notices.** Settings > Legal > Third-party licenses opens an offline
reader for the packaged Rust and supplemental notices. Source links using HTTPS
open in the system browser. Distribution reviews are scoped by Rust target and
debug/release variant; see [the licensing guide](LICENSING.md). Gradle's
`collectDebugRuntimeLicenses` and `collectReleaseRuntimeLicenses` retain resolved
artifacts/POMs, nested notices, NDK notices and per-ABI C++ runtime hashes under
`app/build/reports/licenses/`.

See `backlog.md` for the ordered list of what to build next.
