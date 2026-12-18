# DoubleSlash

[Website](https://doubleslash.space) · [Releases](https://github.com/DoubleSlashSpace/DoubleSlash/releases) · [Privacy policy](PRIVACY.md) · [Documentation](docs/README.md)

DoubleSlash is an invite-only peer-connectivity framework with desktop and Android clients. It provides chat, voice, file transfers, rooms, and media sharing through negotiated features. Identity and trust are stored on the device; there is no central account, peer directory, or presence service.

Peers connect directly over QUIC or through chosen supernodes. Supernodes provide relay transport, group rooms, and in-app portal hosting. Chat, file contents, voice, and video are encrypted between participants; relays can still see routing and membership metadata.

## Features

### Chat, voice, and files

- Direct and room chat with local history. Your own row is pinned at the top of the Peers page, outside its Online/Offline groups. It shows whether this device is online and how many of your other devices are connected. Opening it (**Message myself**) starts a dedicated text chat between your connected devices; it has local history but no offline delivery or history synchronization. Direct chat includes delivery states, typing indicators, and unread badges. Room text alerts are off until enabled from that room's menu, and muting the room clears them. Messages from your other devices can alert too. On desktop, text is read while visible in the foreground; switching to another page or minimizing keeps new messages unread. Clicking a room notification opens that room on the message. Saved room badges return after unlocking. User-created room history follows the room ID across hosts. Each unrelated supernode or cluster has separate built-in `default` room history.
- Opus voice calls with push-to-talk, voice activation, noise suppression, and jitter buffering. Desktop controls include device selection, per-peer volume, and mute.
- File transfers up to 4 GiB. Files over 8 MiB stream from disk. Room files are advertised first and sent to members who request them; the sender must remain available. Revoking an offer stops further downloads but cannot remove copies already received.
- Local peer blocking, identity-derived avatars, and encrypted peer and room stores.

### Video & Screen Sharing

The desktop client includes video tiles, a pop-out view, full screen, local preview, quality controls, adaptive bitrate, and picture-in-picture compositing into one outgoing stream. Shared audio has its own volume/mute path and is synchronized with video.

| Platform | Implemented capture | Video codecs | Current limits |
|---|---|---|---|
| Windows | Camera, screen/window, system or application audio | Media Foundation H.264, VP9, VP8 | Full media path implemented; the remaining product acceptance checklist is in [backlog.md](backlog.md) |
| Linux | V4L2 camera | VP9, VP8 | Camera hardware validation pending; no screen/window or shared-audio capture |
| macOS | AVFoundation camera | VP9, VP8 | Camera hardware validation pending; no screen/window or shared-audio capture |
| Android | CameraX camera, sending and receiving | VP9, VP8 | Incoming video and shared audio follow the watched peers; device playback validation remains pending |

Direct video negotiates a common codec. Rooms default to VP9, which every build decodes; a device that cannot encode VP9 in real time drops to VP8 mid-call. H.264 is used in a room only when chosen in Settings, and only Windows members can display it. Room video requires QUIC relay datagrams. Room voice also has a WebSocket fallback.

### Rooms

- Supernodes host SFU (Selective Forwarding Unit) rooms for voice, chat, files, and video. The local room limit is 32 participants.
- Clients save room definitions in encrypted `my_rooms.dat` and replay them when reconnecting. Supernode room state is held in memory; user-created rooms are removed after about 15 minutes without voice participants or text subscribers. The built-in `default` room is retained.
- Both clients have compact invite entry, accept and copy controls. Copy mints a new invite link. Icon buttons above each list show hidden entries, sort the list, and refresh it, and the one above Rooms creates a room. Hidden peers are blocked contacts; revealing them does not unblock them. Peer sorting offers name ascending/descending and online first for the current session. Room sorting retains the saved room order.
- On both clients, each supernode heads its own rooms, a cluster counting as one: its avatar, green while connected, and its name. Tap or click the row to fold its rooms away; the fold is remembered. Its menu renames the node on this device only, opens its portal, and creates a room on it. A renamed node keeps that name until you reset it, which goes back to the name its operator set.
- The Rooms sidebar supports nested rooms and private-room invitations, including a “Members can invite” option. **Hide Room** hides it on this device. **Remove Room** removes the saved room on your devices and optionally deletes this device's chat history; it does not delete anyone else's room or history. The built-in `default` room can only be hidden. Leaving voice keeps the text room selected.
- A room's members are listed in the Rooms tree on both clients. Under each room come its Voice leaf and its Text-only leaf, then its sub-rooms; a folded room shows its voice and text counts. Android's room screen opens the same leaves as its Members sheet. Selecting a member opens their actions under their row. While you are in that room's voice, you can watch their video or set their volume and mute them for yourself. You can message them if they are a trusted peer, or, from a room you are in, invite them to become one. The invite is encrypted to that member, so the supernode cannot use it. They must accept before either side trusts the other.
- A live call stays at the foot of the screen: under the sidebar on desktop, under every screen on Android. It shows the room, the connection and a timer, anyone sharing video you are not watching, and the mute, video and leave controls. Watched video sits above the room's chat; on Android it floats when you leave the room.
- Public user-created rooms are disabled by default. The `room.audio.sfu` capability's room-creation policy controls this; operators can enable them.
- Signed Space trees and membership proofs support private-room admission across a supernode cluster. Each room carries an owner-signed certificate, so any member can bring back a room a supernode has forgotten. Cluster forwarding carries room chat, audio, and camera/screen on-off announcements between nodes.

### In-App Supernode Portal & Browser Games

The portal loads `d://<supernode_id>/…` through `web.host.app.v1` over the authenticated QUIC session. Desktop uses Qt WebEngine; Android uses WebView. Chromium uses `doubleslash://` internally to avoid interpreting `d:` as a Windows drive.

Portal games use `game.relay.v1` and the `window.doubleslash` channel bridge. There is no public HTTP/WebTransport game listener. Pages run inside the native client.

Seven demos are bundled: Presence Playground, Brick Breaker, Shared Canvas, Task Board, Focus Timer, Four in a Row, and Memory Match. Their shared state lives in open pages. See the [portal app guide](games/README.md) and [JavaScript SDK](web-sdk/doubleslash.mjs) for paths, examples, and limitations.

### Desktop and Android clients

The desktop UI uses Rust, Qt 6/QML, and CXX-Qt. It includes onboarding, invite links and QR codes, tray notifications, privacy controls, and an optional Ollama assistant (`x.ollama.v1`). Qt WebEngine enables the portal and inline video playback.

Android uses Kotlin/Compose with the same Rust core through JNI. It includes peer and room chat, voice, files, portal access, backups, and camera sending. An unlocked session runs a foreground service with a Disconnect notification action; incoming calls have notification controls. Room text alerts stay off until enabled on that room, and then raise a background notification. See [Android development](docs/ANDROID.md).

Both clients share one layout. A Settings gear | Peers | Rooms selector sits beside the D:// logo at the top, and there is no tab bar at the bottom. The gear opens Settings on Audio, the logo opens About, and your avatar opens Identity. On the desktop, the gear turns into Save while Settings has unsaved changes and saves them at once. Peers, Rooms, or Open Portal on a supernode asks whether to save those changes or revert to the last saved settings. The "+" beside it follows the list on screen: invites, blocked peers (hidden until "Show blocked") and Refresh for Peers; creating, joining, hidden rooms and Refresh for Rooms. They also share one palette and skin format: Settings › Appearance offers the built-in skins (DoubleSlash, Midnight, Slate, Forest, High contrast, Paper), per-colour editing, and Copy and Paste of a skin as JSON that either client reads. Android uses this palette rather than the phone's wallpaper colours.

### Known limitations

- Direct connectivity depends on network reachability. UPnP and coordinated hole punching cannot traverse every NAT or firewall; use a mutually trusted supernode for relay when direct connections fail.
- Media support differs by platform as listed above. Cross-platform and two-client/room acceptance work remains in [backlog.md](backlog.md).
- Device-aware routing is enabled by default and advertises `core.devices.v1`, but pairing, continuous history sync, and the remaining installed phone/desktop simultaneous-use checks (answering calls on either device, restore edge cases) are unfinished. Use backups for device moves and quit the source device before connecting the destination. Clients and nodes used by an identity must agree on `device-routing` support.
- Native feature plugins run in-process. A WASM sandbox is planned, not implemented.

## Quick Start

1. Install or build a client and create an identity with a local passphrase.
2. Create an invite and share the link or QR code with a peer.
3. The other peer pastes it into the Join dialog. A successful signed handshake adds the peer to the local trust store.
4. Select the peer to chat or start a call. To use rooms or relay connectivity, join a supernode using its operator's invite.

Invites use `https://doubleslash.space/i#…`. The fragment is not sent in the HTTP request; the landing page reads it locally and hands it to the installed client through `doubleslash://`. Invites can also be pasted directly into the app.

## Platform Support & Installation

The repository contains these packaging targets. Consult the [release assets](https://github.com/DoubleSlashSpace/DoubleSlash/releases) for a particular build's downloads.

| Platform | Package / build path |
|---|---|
| Windows | Installer or portable `DoubleSlash` folder (`build_win64.ps1`); Store MSIX (`build_msix.ps1`) |
| Linux | AppImage (`build_linux.sh`) |
| macOS | `.app` / `.dmg` (`build_macos.sh`) |
| Android | APK / AAB; Android 8.0+ (API 26), ARM64 by default |

The official Windows release is the [Microsoft Store app](https://apps.microsoft.com/detail/9N09Q23FW92M). For an unpackaged GitHub build, run `doubleslash-installer.exe` or extract the portable archive and run `DoubleSlash.exe`. The installer supports `--silent` and `--uninstall`. On macOS, open the DMG and drag the app to Applications. On Linux, mark the AppImage executable and run it. Android build and signing instructions are in [docs/ANDROID.md](docs/ANDROID.md).

### Uninstalling

- **Windows installer:** use Installed apps or `doubleslash-installer.exe --uninstall`.
- **Windows portable:** delete the extracted application directory. The client can register URI handlers on launch, so portable use is not guaranteed to leave the registry untouched.
- **Windows MSIX:** uninstall through Windows Installed apps. The profile remains separate from the application package; export a backup before deleting it manually.
- **macOS:** move the application to Trash.
- **Linux:** delete the AppImage. If installed separately, remove `~/.local/share/applications/doubleslash.desktop` and refresh the desktop database.
- **Android:** uninstall through system settings; this removes app-private identity and history data.

Desktop application removal does not by itself remove the profile. Export a backup before deleting identity data; see [Data and Files](#data-and-files).

## NAT Traversal

The client attempts direct QUIC connections using known endpoints and can ask a connected trusted supernode to coordinate UDP hole punching (`PunchRegister` / `PunchReady`). The node pairs registrations and supplies endpoints and a shared dial time. There is no STUN service in this path. See [peer_session.rs](rust/doubleslash-client/src/connection_manager/manager/peer_session.rs).

WebSocket signaling candidates are deduplicated and ordered with connected/known supernode endpoints first, then the peer endpoint, LAN hint, and further relay hints. This signaling order is separate from the media transport.

Desktop UPnP can map ports when the router supports it and the setting is enabled. It does not guarantee reachability through carrier NAT or restrictive firewalls. The default direct QUIC listener is UDP `61045`. Clients use one dual-stack IPv6/IPv4 socket when available, with an IPv4 fallback on systems that cannot bind it.

Rooms require a supernode. Direct one-to-one sessions do not, provided the peers can reach each other. Direct calls that fail to connect can fall back after five seconds to a temporary private SFU room on a trusted supernode. Relay tickets renew automatically. The supernode endpoint mailbox replays a peer's signed endpoint update only while that signature is still inside the client's five-minute freshness window.

To revoke access to an owned private room, open its room menu on desktop or Android and choose **Reset Room Invites**. The reset ends everyone else's voice and chat access and invalidates old invitations. Use **Copy Room Invite** to send a fresh link to the people you want to let back in. A reset needs an updated supernode, and a cluster applies it as its updated members receive the change.

## Running a Supernode

The standalone supernode does not require Qt. Release workflows package Linux x86_64, Linux ARM64, and Windows x86_64 binaries with SHA-256 sidecars. The [operator guide](docs/SUPERNODE.md) covers listeners, room policy, portal assets and persistent state. The [manager guide](docs/supernode-manager.md) covers Linux/systemd provisioning, CLI/TUI deployment and clustering.

On desktop, **Settings > Network > Your servers** can set up a rented Debian or Ubuntu host over pinned SSH, apply selected baseline hardening, manage updates with rollback, start/restart services, inspect logs and add cluster members. **Import existing** discovers existing systemd instances without changing the server; imported deployments keep their existing lifecycle and update tools. Hostname edits and one-time DDDNS publication are available for both kinds of entry. See the [desktop administration guide](docs/supernode-manager.md#desktop-administration) for the workflow and restrictions. The server remains your responsibility. Android administration is unfinished.

Implementation and manual acceptance differ: a library-driven Debian 12 setup/update/rollback run is recorded in the [backlog](backlog.md#host-a-supernode-from-the-client). The packaged desktop wizard, additional hosts, imported deployments and IPv6-only relay flows still need the listed live checks.

Build from the outer Rust workspace:

```sh
cd rust
cargo build --release -p doubleslash-supernode
```

From the repository root, run on Linux/macOS:

```sh
export DOUBLESLASH_HOME="$HOME/.doubleslash-supernode"
export supernode_host="198.51.100.7" # public IP clients dial
export supernode_hostname="relay.example.com" # optional; used only if that IP fails
./rust/target/release/doubleslash-supernode
```

Run on Windows (PowerShell):

```powershell
$env:DOUBLESLASH_HOME = "$env:USERPROFILE\.doubleslash-supernode"
$env:supernode_host = "198.51.100.7" # public IP clients dial
$env:supernode_hostname = "relay.example.com" # optional; used only if that IP fails
.\rust\target\release\doubleslash-supernode.exe
```

Use a separate data directory from your client. The node generates an identity and reusable invite on first launch and prints the invite for peers to join.

| Setting | Default | Purpose |
|---|---|---|
| `supernode_port` | `3478` | QUIC UDP listener |
| `supernode_signaling_port` | `34935` | WebSocket TCP listener |
| `supernode_host` | unset | Public IP in invites and relay tickets. An IPv6 address is bracketed |
| `supernode_hostname` | unset | Optional DNS name stored beside that IP. Clients dial the IP, and resolve this name only if the connection fails, as `supernode_hostname_lookup` says. Whatever answers must prove it holds the node's key before the client uses it. Relay tickets stay the IP |
| `supernode_hostname_lookup` | by name | `dns`: clients resolve the hostname with DNS. `dddns`: it is a [DDDNS](docs/DDDNS.md) name in any zone, looked up over HTTPS at `https://<name>/.well-known/doubleslash`, which returns the current IP and signaling port; the invite carries it as `dddns://<name>`. Unset: `dddns` under `*.doubleslash.space`, `dns` otherwise |
| `supernode_invite_ttl` | `-1` | Invite lifetime in minutes; `-1` means no expiry |
| `supernode_access_mode` | `open` | `open`, `tos`, `code`, or `ad` (timer gate) |
| `supernode_sfu` | `true` | Enable the SFU room manager |
| `DOUBLESLASH_HOME` | `~/.doubleslash` | Node data directory |

Allow/forward UDP `3478` and TCP `34935`, or the configured ports. `listen_addr` and `ws_listen_addr` in `supernode.toml` override the environment listener addresses. A cluster also needs its configured member-to-member connectivity; use the operator guide or manager for those rules.

Gated nodes use an in-app portal for terms, access-code, or timer approval. Portal-only access precedes full relay access. No wallet or payment system is built into the client.

### Why give your supernode a hostname?

A hostname gives your group a stable connection anchor even when your server's IP address changes. Clients try the saved IP first; if it fails, they look up the hostname for the current signaling address. The hostname travels inside the signed invite's Base64-encoded payload and is saved by clients, which can also learn it from the connected node. It is not the name people normally see in the Rooms list: that is the node's local name or operator title. Base64 is encoding, not encryption.

You have three choices, and none is required:

- **Your own domain with ordinary DNS.** Set `supernode_hostname` to a name such as `relay.example.com` and `supernode_hostname_lookup` to `dns`. Point its DNS `A` and/or `AAAA` records at your main node, and update them when its IP changes. DNS supplies the address; clients retain the signaling port they already know.
- **A JSON file on a website you control.** Set the lookup to `dddns` and serve a [DDDNS-compatible record](docs/DDDNS.md#the-record) directly at `https://relay.example.com/.well-known/doubleslash`. The website needs valid HTTPS, no login, and no redirect. Its DNS points to your website; the JSON supplies the supernode's current IP address and signaling port. No DoubleSlash-operated service is involved.
- **DoubleSlash's DDDNS service.** A name under `*.doubleslash.space` uses the same HTTPS lookup protocol. Using that service supports the project, but it is **100% optional**. Your own DNS, your own compatible JSON endpoint, or an IP-only setup remain valid choices.

For example, a self-hosted record for `relay.example.com` has this shape (replace the documentation IP with your server's public address):

```json
{
  "v": 1,
  "name": "relay",
  "status": "active",
  "ipv4": "198.51.100.20",
  "port": 34935
}
```

Add `ipv6` if available; the port is the WebSocket signaling TCP port, not the QUIC relay UDP port. Keep the record current after an address or signaling-port change. Desktop **Settings > Network > Your servers > Set hostname** offers DNS and DDDNS lookup; a static JSON file can simply be updated on your website without an update-token service.

Point the hostname at the main node of your supernode or cluster. Once a client connects, the node's verified cluster roster supplies the other servers for failover; the hostname does not need to list every member. This helps invited people return to the same group's Space through another server **in that cluster**, provided a saved route remains reachable and the node identities and cluster configuration are preserved.

A hostname is only an address hint, not a Space identity, membership grant, or automatic migration to an unrelated supernode. Every recovered connection must still prove the expected node's identity. If someone loses all saved paths and cannot recover through the hostname or cluster, send them a fresh invite. Without a hostname, an IP change can likewise require a fresh invite. A lookup outage does not prevent a working saved-IP connection.

### Enabling Features on a Supernode

`<data_dir>/supernode.toml` declares hosted capabilities, listener overrides, and optional cluster settings. When absent, the node loads first-party defaults. Built-in core, room, and game descriptors are also registered for traffic classification and quota accounting; omitting an entry is not a blanket traffic-disable switch.

For the schema and configuration examples, see [manifest.rs](rust/doubleslash-supernode/src/manifest.rs) and the [operator guide](docs/SUPERNODE.md).

## Architecture

| Component | Responsibility |
|---|---|
| [doubleslash-client](rust/doubleslash-client/) | Shared identity, stores, transport, calls, media, and desktop UI |
| [doubleslash-android](rust/doubleslash-android/) + [android](android/) | JNI bridge and Kotlin/Compose UI |
| [doubleslash-features](rust/doubleslash-features/) | Capability descriptors, negotiation, auth tiers, quotas, channel framing, module loading |
| [doubleslash-supernode](rust/doubleslash-supernode/) | QUIC relay, WebSocket signaling, ephemeral SFU rooms, portal and game hosting |
| [doubleslash-opus](rust/doubleslash-opus/) / [doubleslash-vpx](rust/doubleslash-vpx/) | Vendored Opus and VP8/VP9 codec wrappers |
| [doubleslash-installer](rust/doubleslash-installer/) | Release download, verification, installation, and repair |
| [doubleslash-supernode-manager](rust/doubleslash-supernode-manager/) | Cluster deployment and operations |

Direct and relay transport use `quinn`/`rustls`. Signaling uses signed JSON on QUIC streams or WebSocket. Audio I/O uses `cpal`; desktop state is exposed to QML through CXX-Qt. SQLite stores chat history with encrypted message fields.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the architecture diagram and [agents.md](agents.md) for implementation invariants.

## Modular Framework

Peers exchange capability descriptors after handshake. Compatibility requires the same capability ID and major version. A descriptor carries its channel kind, parameters, auth tier (`public`, `room-member`, or `trusted-peer`), and experimental flag.

`FeatureRegistry` registers descriptors and binds `FeatureModule` implementations. The runtime applies auth and quota checks before module dispatch. Bespoke namespaces require user consent on the client. Native module loading checks signatures against configured trusted signer keys; it does not isolate module code from the host process.

### Built-in Capabilities

| Capability | Purpose |
|---|---|
| `core.chat.v1`, `core.file.v1` | Direct chat and files |
| `core.audio.opus` | Direct voice |
| `core.video.v1`, `core.audio.content.v1` | Direct video and shared audio |
| `core.devices.v1` | Device routing support; not a completed pairing/sync product |
| `room.chat.v1`, `room.file.v1` | Room chat and requested file delivery |
| `room.audio.sfu`, `room.video.sfu`, `room.audio.content.sfu` | Room media |
| `web.host.app.v1` | In-app portal requests |
| `game.relay.v1` | Opaque game-session datagram relay |
| `transport.quic.*` | Transport framing and QUIC capability descriptors |

The full descriptors are in [wellknown.rs](rust/doubleslash-features/src/wellknown.rs). Media modules advertise capabilities and quotas while media bytes use dedicated datagram paths. The generic channel API also exposes streams and datagrams; dynamic channel tags are allocated from `0x10`–`0xEF`.

Auth and quotas apply to inbound and outbound traffic. Bulk room-file payload forwarding has a separate paced, bounded path so quota drops do not strand ordered transfers; signatures, freshness, frame limits, and queue limits still apply.

For module authors, [examples.rs](rust/doubleslash-features/src/examples.rs) contains an opt-in matchmaker example. Portal authors can use [web-sdk/doubleslash.mjs](web-sdk/doubleslash.mjs); game payload confidentiality beyond the authenticated transport is the application's responsibility.

## Security & Identity

- Long-term Ed25519 identities authenticate invites and signaling. Invite handshakes use ephemeral X25519, HKDF, and AES-GCM with transcript binding and expiry checks.
- A personal invite link works once, within 15 minutes, and only for the device that created it. A client restart invalidates any links it made before. A handshake that names an invite the inviter never issued is refused, so knowing someone's public ID is not enough to become their trusted peer.
- Post-handshake signed signaling has timestamp freshness checks and per-sender replay deduplication. Real-time SFU audio and receiver-idempotent file chunk/completion messages are exempt from deduplication, but still require valid signatures and fresh timestamps.
- Direct application signaling is session-encrypted. Room chat, file chunks, and media are sealed before reaching the supernode; group-key installation checks the elected keyer. Room names, membership, traffic volumes, and file-offer metadata remain visible to the relay.
- Peer build-attestation messages carry signed claims and release metadata. They are not proof that a remote process is executing unmodified code.

See the [threat model](docs/THREAT_MODEL.md) for trust boundaries and limitations. Report a vulnerability through [SECURITY.md](SECURITY.md).

## Updates

The desktop client checks GitHub Releases at startup and hourly when `update_check_enabled` is on (the default). Turning it off prevents automatic checks. Applying an update runs the bundled installer; application binaries are not distributed peer-to-peer. Android does not use this desktop update checker.

The official Windows release is the Microsoft Store app, product `9N09Q23FW92M`. Microsoft signs that package and delivers its updates. When the Windows process has MSIX package identity, Windows manages updates and invite protocol associations. The client does not check GitHub or launch the standalone updater, and Settings directs users to Microsoft Store for updates. The package uses the existing desktop profile location. See [Microsoft Store packaging](docs/MICROSOFT_STORE.md). GitHub Windows builds stay unsigned. SignPath signing waits until SignPath accepts the project on the strength of this Store distribution.

Installer verification is channel-dependent:

- Published `.sha256` sidecars are checked when available.
- For stable releases, a supplied `releases_manifest.json` must have a valid project Ed25519 signature and contain the downloaded archive hash for that version. The current installer permits a stable release without a manifest; manifest verification is not unconditional.
- Nightly installation requires a manifest and checks its platform archive hash, but accepts that manifest without an Ed25519 signature.

On Windows the installer downloads each release into its own temporary archive and removes that file when the run ends, so one installer cannot overwrite an archive another run is still checking. It unpacks the update into its own staging directory beside the current install, closes DoubleSlash and the WebEngine process that still has files such as `resources/icudtl.dat` mapped, and then swaps the new files into place. A lock covers that extract and swap, so a second installer does not clear the first one's staging. The swap records the previous directory before moving the live one aside, and that previous directory stays until the new install's manifest is written. If the installer stops before the swap finishes, or after the new files are in place but before that manifest is written, the next run puts the previous directory back before it launches or updates. Install state is written to a temporary file and renamed over `current_version.json`. If those processes do not exit, the current install is left unchanged and the installer asks you to close DoubleSlash and try again.

Repair replaces a file only when the archive copy hashes to the manifest stored for the installed version. It reports failure when a damaged file is missing or different, including when that would leave DoubleSlash unable to launch. A silent update writes that same manifest. With no local archive, repair downloads the GitHub release for the installed version. It does not download a newer release to patch an older installation. Nightly repair downloads the published nightly archive only when its hash is the one recorded at install.

The implementation is in [installer main.rs](rust/doubleslash-installer/src/main.rs), [gui.rs](rust/doubleslash-installer/src/gui.rs), and [release_manifest.rs](rust/doubleslash-installer/src/release_manifest.rs).

## Settings Reference

These are selected **desktop** defaults from [SettingsModel](rust/doubleslash-client/src/ui/settings_model.rs). Android has separate UI preferences.

| Setting key | Default | Meaning |
|---|---|---|
| `update_check_enabled` | `true` | Automatic GitHub update checks |
| `direct_p2p_enabled` | `true` | Accept direct QUIC sessions |
| `direct_p2p_port` | `61045` | Preferred direct UDP listener port |
| `upnp_enabled` | `true` | Router port mapping |
| `auto_connect` | `false` | Startup reconnection preference |
| `push_to_talk` / `voice_activation` | `false` / `false` | Optional transmission modes |
| `ptt_key` | `space` | Push-to-talk binding |
| `noise_suppression` / `noise_strength` | `true` / `moderate` | Microphone noise suppression |
| `jitter_buffer_depth` | `3` | Configured voice buffer depth, in frames |
| `decoder_complexity` | `5` | Opus decoder complexity, 0–10, on this device only. 5 is Deep PLC. 0–4 is basic concealment, 6 adds LACE, and 7–10 add NOLACE. The packets stay ordinary Opus, so other clients decode them at whatever complexity they use. Bandwidth extension stays off. The phone stores the same 0–10 int |
| `audio_input_device` / `audio_output_device` | empty | Follow the OS default devices, including when they change during a call |
| `video_enabled` / `video_input_device` | `false` / empty | Sharing off; no saved source |
| `video_quality` / `video_codec` | `balanced` / `auto` | Quality preset and codec preference |
| `video_adaptive_bitrate` | `true` | Lower bitrate in response to loss |
| `video_keyframe_secs` | `4` | Keyframe interval |
| `content_audio_mode` | `auto` | Follow the shared source; `system` shares machine audio, `off` disables it |
| `video_overlays_json` | `[]` | No picture-in-picture overlays |
| `attestation_policy` | `warn` | Peer build-attestation policy (`off`, `warn`, `strict`) |
| `ollama_enabled` | `false` | Optional AI assistant |
| `ollama_base_url` | `http://127.0.0.1:11434` | Ollama endpoint |
| `ollama_tools_enabled` | `false` | Let the assistant call client-control tools (test automation) |
| `ollama_voice_enabled` | `false` | Speak auto-replies in an active voice session (Windows TTS) |
| `ollama_stt_model` | empty | Optional Ollama model for transcribing remote speakers |
| `ollama_file_sharing_enabled` | `false` | Let the assistant send files: chat attachments, plus the shared folder (needs tools) |
| `ollama_share_folder` | empty | Folder the assistant may send files from; empty means attachments only |
| `youtube_preview_enabled` | `true` | Local link-preview cards; playback contacts the host |
| `debug_logging` | `false` | Verbose diagnostics |
| `theme` | `dark` | `system`, `dark` or `light` base palette |
| `skin_json` | empty | Built-in palette; otherwise the portable skin JSON (`{"v":1,"name","base","colors":{…}}`) shared with Android |
| `icon_pack_dir` | empty | Folder of SVG or PNG icons that replace the packaged desktop icons. A PNG uses the icon's name (`phone.png` for `phone.svg`); the SVG wins when both are present. Empty uses the packaged set. A missing file name keeps the built-in icon. Not part of `skin_json`. The phone keeps its own icons. `node scripts/export_icon_pack.mjs` writes a starter folder |
| `font_scale_percent` | `0` | Text size adjustment, −50 to +200. 0 is the designed size. Not part of `theme` or `skin_json`. The phone stores the same range |
| `icon_scale_percent` | `0` | Icon size adjustment, −50 to +200. 0 is the designed size. Not part of `theme`, `skin_json`, or the icon pack. The phone keeps its own icon sizes |
| `time_format` | `ampm` | Chat date and time, using this device's clock. `ampm` is 12-hour with AM/PM (`Oct 9, 2026 3:45 PM`). `military` is the previous 24-hour stamp (`Oct 9, 2026 15:45`). Also `us` (`10/9/2026 3:45 PM`), `uk` (`09/10/2026 15:45`), `eu` (`09.10.2026 15:45`), `iso` (`2026-10-09 15:45`), and `east_asia` (`2026/10/09 15:45`). Not part of `theme` or `skin_json`. The phone stores the same id. An unknown id becomes `ampm` |
| `file_offer_ttl_secs` | `3600` | How long a file this device shares can still be started, in seconds. `900`, `3600` (1 hour), `21600`, `86400`, or `604800`. Anything else becomes `3600`. The phone stores the same number. A download already in progress keeps going while it makes progress |
| `room_list_order_json` | `{"mode":"name_asc","pinned":[],"manual":[]}` | Rooms list order: name or people count, either way, a manual order, rooms kept at the top of their group, which supernodes have their rooms folded (`collapsed`), and the supernode row order (`nodes`, name A–Z until a row is moved). The phone stores the same JSON |

## Data and Files

Desktop profile resolution uses `DOUBLESLASH_KEY_DIR` / `DOUBLESLASH_HOME`, otherwise `~/.doubleslash`. Restored profiles are stored below the collection root in `profiles/<uuid>/`, selected by `active-profile`. The desktop runs one process for that selected profile. Starting it again shows that the identity is already running and exits. A `d://` or `doubleslash://` invite opened while that profile is running is handed to the open window, which accepts it once the profile is unlocked. A different profile directory can run at the same time. Android uses app-private storage.

| Profile file | Purpose |
|---|---|
| `identity.dat` | Encrypted identity |
| `peers.dat` | Encrypted trusted peers and block state |
| `chat_history.db` | SQLite history with encrypted message fields |
| `my_rooms.dat` | Encrypted room definitions and sidebar hide state |
| `settings.json` | Desktop preferences |
| `device-key.dat` / `device-trust.db` | Local endpoint key / accepted device registries, where present |
| `logs/doubleslash-client.log` | Desktop session log, truncated at startup |

Desktop received files normally go to Downloads. Android keeps received files in app storage until exported through the document picker. Optional OS keyring/Android Keystore integration caches local unlock material.

### Devices & Backups

Use **Settings → Identity → Devices & Backups** on desktop or **Settings → Devices & Backups** on Android to export a verified encrypted `.dbackup`. It includes identity recovery material, peers, rooms, history, preferences, and optionally available attachments.

Restore from the unlock screen using the backup password and choose a new local passphrase. The original passphrase, keyfile, and keyring are not required. Restore creates a separate profile and preserves existing profiles; local device keys and native plugin binaries are not copied. See [Devices and backups](docs/DEVICES_AND_BACKUPS.md).

Keep the backup and its password separately. There is no account-recovery service. An `identity.dat` copy alone still needs its original unlock credentials and does not include history or attachments.

Supernodes separately persist their identity, peer records, reusable invite, endpoint mailbox, access grants, and operator portal assets. Redeploying the node leaves those in place. Room hosting remains ephemeral; room definitions and chat history belong to clients.

## Privacy Policy

[PRIVACY.md](PRIVACY.md) contains the full policy; [TERMS.md](TERMS.md) covers user-generated content. Android requires terms acceptance before the home screen. Both clients offer **Block/Unblock** for peers and room members, including people you have never trusted. **Settings → Privacy → Blocked people** lists every blocked identity. Blocks apply on this device to direct contact and new room messages, files, voice and video. They do not remove anyone from a room or hide what you send there. Plain **Block** keeps history. **Block and purge messages** also clears the entire private conversation, including your replies, and removes only that person's messages from every saved room. Already blocked people have **Purge messages** in their actions and the blocked list. Purging requires confirmation, affects this device only, and leaves downloaded files and other people's copies intact. There is no central reporting service.

In room chat, click or tap another author's avatar for these blocking and purge actions, including on saved messages and attachments. Your own avatar has no block action.

DoubleSlash has no telemetry or central account/message store. Network activity includes peer/supernode connections, desktop update requests to GitHub, optional UPnP requests to the local router, user-opened video embeds, requests to the configured Ollama endpoint, and optional authenticated DDDNS record updates when you apply a hostname with its update token. Disable these optional integrations in Settings where provided. Android does not run the desktop UPnP mapper or update checker.

Capture starts through call, share, or preview controls. Local preview stays on the device; shared media goes to call participants. Android uses a foreground service for active calls, so leaving the app or turning off the screen is not a hang-up action; stop the call or use Disconnect. DoubleSlash does not record calls to disk.

**A whole-screen share includes notifications and anything that appears over it. Per-application audio capture requires Windows build 20348 or later; on older builds it falls back to whole-machine audio.** See [capture disclosures](PRIVACY.md#camera-screen-and-shared-audio-capture).

## Troubleshooting

- **Cannot connect:** confirm the invite handshake completed, check listener/firewall reachability, and try a common trusted supernode if direct connections fail.
- **No voice:** check the selected audio devices, microphone permission, mute, and push-to-talk/voice-activation settings.
- **Room video missing:** check codec compatibility and the QUIC relay path. WebSocket-only room connections do not carry video.
- **Supernode unreachable:** check its configured UDP/TCP listeners and `supernode_host`. Keep its advertised address and signaling port stable.
- **Diagnostics:** desktop logs are in the active profile's `logs/doubleslash-client.log`. Enable verbose logging in Settings or set `RUST_LOG`; an explicit environment filter takes precedence. Copy the log before restarting, since startup truncates it. Android diagnostics use Logcat.

## Developer Guide

### Prerequisites

- Rust stable and a native C/C++ toolchain (MSVC on Windows).
- CMake and Perl for the vendored codecs, and nasm 2.14 or newer for VP8/VP9 on x86-64 (`winget install NASM.NASM`, `apt install nasm`, `brew install nasm`; `DOUBLESLASH_VPX_GENERIC=1` builds a slow plain-C codec without it). With CMake 4, set `CMAKE_POLICY_VERSION_MINIMUM=3.5` when invoking Cargo from the repository root (workspace-local Cargo configs set it when building from their directories). Initialize submodules:

  ```sh
  git submodule update --init --recursive
  ```

- Fetch the Opus DNN weights before building (DRED/OSCE are enabled by default):

  ```powershell
  powershell -ExecutionPolicy Bypass -File scripts/fetch_opus_weights.ps1
  ```

  Or on Linux/macOS:

  ```sh
  bash scripts/fetch_opus_weights.sh
  ```

- Desktop UI: Qt 6 with Quick/QML; set `QMAKE` or `CMAKE_PREFIX_PATH`. Add Qt WebEngine for the `webengine` feature. Linux builds also need ALSA, D-Bus, and libclang development packages; see the [build script](build_linux.sh) for its package list.
- Android: SDK, NDK, JDK, `cargo-ndk`, and the Rust Android target; follow [docs/ANDROID.md](docs/ANDROID.md).

### Building from Source

Run each command from its workspace so Cargo loads its local configuration,
including the output directory and CMake compatibility settings:

```sh
# From the repository root; omit ,webengine if Qt WebEngine is unavailable
cd rust/doubleslash-client
cargo build --features qt-ui,webengine

# From the repository root, in another shell
cd rust
cargo build --release -p doubleslash-supernode -p doubleslash-installer
```

For Windows debug UI builds, put the matching Qt `bin` directory on `PATH` and run `rust\target\debug\doubleslash-client.exe`. `rust/doubleslash-client/.cargo/config.toml` sets `target-dir` to `../target`, so the binary is not under `rust/doubleslash-client/target/`. On Linux/macOS the corresponding binary has no `.exe` suffix.

Packaging entry points:

| Target | Command |
|---|---|
| Windows desktop | `.\build_win64.ps1` |
| Linux desktop | `bash build_linux.sh` |
| macOS desktop | `bash build_macos.sh` |
| Windows supernode | `.\scripts\build_supernode.ps1` |
| Linux/macOS supernode | `bash scripts/build_supernode.sh` |
| Android debug APK | From `android/`: `./gradlew assembleDebug` (`.\gradlew.bat assembleDebug` on Windows) |

Windows desktop packaging writes `dist/DoubleSlash/` and a versioned `.7z`. Set `QT_DIR` if the script cannot find Qt. `run_client.bat` launches the packaged `dist\DoubleSlash\DoubleSlash.exe` with the repository's `.clientA` profile. That folder carries Qt and WebEngine beside the executable. A Cargo binary under `rust\target` is used only when the package is absent, and it is not a general profile selector. Refresh the package with `build_win64.ps1` after UI changes.

### Two-Client Local Testing

Use distinct profile directories and identities. Launch the binary directly so the helper does not override the profile. In separate PowerShell terminals, from the repository root:

```powershell
# Terminal A
$env:DOUBLESLASH_HOME = "$PWD\.clientA"
$env:DOUBLESLASH_KEY_DIR = $env:DOUBLESLASH_HOME
.\dist\DoubleSlash\DoubleSlash.exe
```

```powershell
# Terminal B
$env:DOUBLESLASH_HOME = "$PWD\.clientB"
$env:DOUBLESLASH_KEY_DIR = $env:DOUBLESLASH_HOME
.\dist\DoubleSlash\DoubleSlash.exe
```

### Run Tests

There are separate Cargo workspaces for the outer crates, client, Android bridge, and supernode manager. The client is a library plus a desktop binary; headless tests do not require Qt.

```sh
# Each group starts at the repository root in a separate POSIX shell
(cd rust && cargo test --workspace)
(cd rust/doubleslash-client && cargo test --no-default-features)
(cd rust/doubleslash-android && cargo test)
(cd rust/doubleslash-supernode-manager && cargo test --workspace)
```

In PowerShell, enter each workspace with `Set-Location`, then run its Cargo command. Use `cargo test … -- --list` for current test inventories. [scripts/ci_local.ps1](scripts/ci_local.ps1) and [scripts/ci_local.sh](scripts/ci_local.sh) run host checks for all four workspaces, plus Gradle unit tests and an NDK clippy when those tools are installed. Device/APK steps remain in the [Android guide](docs/ANDROID.md). Automated tests do not replace two-client and physical-device media checks.

Run `cargo fmt --all -- --check` and targeted `cargo clippy … -- -D warnings` in affected workspaces. [Coverage scripts](scripts/coverage.ps1) produce LLVM line/region reports; the shell counterpart is [coverage.sh](scripts/coverage.sh).

## Code Signing Policy

The official Windows release is the Microsoft Store package. Microsoft signs it. The [release workflow](.github/workflows/release.yml) can submit GitHub Windows artifacts to SignPath after that program accepts the project. SignPath requires proof of an existing trusted distribution, and the Store release is that proof. Until then, a GitHub Windows build is unsigned and is not the official release. macOS Developer ID signing and notarization, and GitHub artifact attestations, run for pushed `v*` tags only when those credentials are configured. A version number does not show whether any of those signatures are present.

Develop pushes, scheduled nightlies, and manual workflow runs do not request SignPath, Apple signing, or notarization. Tagged release publication uses the GitHub `release` environment and its configured approval rules. Branch protection and any later SignPath approval are separate controls.

The project Ed25519 release-manifest key is separate from platform code-signing certificates. Its public key is in [keys/release-signer-public.pem](keys/release-signer-public.pem) and [installer release_manifest.rs](rust/doubleslash-installer/src/release_manifest.rs). Verification behavior, including nightly exceptions, is described under [Updates](#updates).

### Team Roles

| Role | Team |
|---|---|
| Authors | [doubleslash-authors](https://github.com/orgs/DoubleSlashSpace/teams/doubleslash-authors) |
| Reviewers | [doubleslash-reviewers](https://github.com/orgs/DoubleSlashSpace/teams/doubleslash-reviewers) |
| Release signing approvers | [doubleslash-approvers](https://github.com/orgs/DoubleSlashSpace/teams/doubleslash-approvers) |

The in-tree manifest helper can generate, sign, and verify release manifests. From the repository root:

```sh
cargo run --manifest-path rust/Cargo.toml -p doubleslash-installer --bin sign-release-manifest -- --help
```

## Release Notes

Version-specific notes are published with [GitHub releases](https://github.com/DoubleSlashSpace/DoubleSlash/releases). Open work and acceptance gaps are tracked in [backlog.md](backlog.md); this README describes the implementation rather than repeating a milestone changelog.

## License

[MIT](LICENSE)

Bundled dependencies retain their own licenses. Packaging requires Node.js 20+,
the pinned notice generator, and reviewed native/runtime supplements for desktop
and Android distribution. See [dependency licensing](docs/LICENSING.md) for
setup, packaged notices, and remaining release requirements.
