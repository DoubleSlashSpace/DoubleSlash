# DoubleSlash Privacy Policy

**Effective date:** 2026-11-15

**Documentation corrected:** 2026-11-20 (existing local logging, storage and Store-update behavior)

This policy covers the DoubleSlash **desktop** and **Android** clients, the
public website, and the optional paid **DoubleSlash DDNS (DDDNS)** service at
`users.doubleslash.space` and lookup names under `doubleslash.space`.
The public URL for store listings and in-app links is
[github.com/DoubleSlashSpace/DoubleSlash/blob/develop/PRIVACY.md](https://github.com/DoubleSlashSpace/DoubleSlash/blob/develop/PRIVACY.md).

DoubleSlash is a local-first, invite-only peer-to-peer application. Voice, video,
chat, and file transfer travel directly between clients you connect to, or
through volunteer supernodes you explicitly choose to trust. Application
payloads are encrypted on the wire; supernodes relay signed/encrypted frames and
cannot read message, audio, or video content. DoubleSlash does not operate any
central servers that store your identity, messages, or call data.

Using the app does not require an account. Deleting the app, or purging local
history in Settings, removes what this device holds; we have no central copy of
your conversations to retrieve. The optional DDNS service has a separate account
and server-side records, described below. Removing the app does not delete that
account or cancel its subscription.

---

## Optional DoubleSlash DDNS service and website

DDNS helps clients find a supernode after its address changes. Paying for DDNS
is optional and supports development. You can use DoubleSlash without it, use
your own DNS records, or host a compatible HTTPS JSON record yourself.

### Information the service handles

- **Account and security records:** a random account ID, a hash of the account
  key, account status and creation time, accepted terms/privacy versions and
  acceptance time for new signups, session/CSRF records, and hashed update tokens
  with their name scope and creation time. Account keys and update tokens are
  shown when created; the service keeps hashes rather than retrievable copies.
- **Supernode records:** claimed names, ownership, current IPv4/IPv6 addresses
  and port, status, timestamps and address-change history. We use these to answer
  lookups and let the account holder manage the records.
- **Billing references:** Stripe customer, checkout, subscription and event IDs,
  payment/plan status and billing-period dates. Our account form does not ask
  for an email address. Stripe's hosted checkout may collect an email, billing
  address and payment details. We do not receive full card numbers or card
  security codes. Authorized operators can access billing/contact information
  through Stripe for support, refunds and payment disputes.
- **Request and support information:** request IP addresses, browser/request
  metadata, rate-limit counters, security/operational events and administrative
  audit records. A support message also provides its sender address and whatever
  information you include. Do not send account keys, update tokens or full card
  details in a support message.

DDNS does not receive your app identity's private keys, messages, contacts,
voice/video content or files. An account key controls this optional service;
it is separate from your app identity.

### Public records and access

**An active supernode's published name, IP addresses and port are public.**
Anyone who knows or guesses the name can request its machine-readable lookup
record. Browser visits redirect to the main site, but that does not make the
record private or restrict lookups to DoubleSlash clients. Other people may
cache or copy a record they retrieve. Owner account IDs, billing references,
keys and owner-only address history are not included in public lookup records.

### Providers, cookies and storage

We use the records above to provide the service, authenticate account actions,
process subscriptions, prevent abuse, resolve support requests and meet applicable
obligations. We do not sell DDNS personal data or use it for advertising profiles.

- **Stripe** processes payments, billing emails and customer-portal actions under
  its [Privacy Policy](https://stripe.com/privacy). Service records and account/name
  references are sent to Stripe to associate a purchase with the right account.
- **Cloudflare** provides DNS, HTTPS delivery, tunnels and abuse protection. It
  receives request IP addresses and traffic passing through it. The signup page
  loads **Turnstile**, which processes browser/device signals to distinguish human
  visitors from bots; we send its token and the request IP for verification. See
  [Cloudflare's Privacy Policy](https://www.cloudflare.com/privacypolicy/) and
  [Turnstile Privacy Addendum](https://www.cloudflare.com/turnstile-privacy-policy/).
- **Hosting providers** run the service infrastructure. The public main website
  and linked policy pages use GitHub hosting; see
  [GitHub's Privacy Statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement).
- **Support email:** mail providers process your sender address and message
  to deliver and handle your request.

The users site uses a necessary, secure, HTTP-only session cookie for sign-in
and request protection; sessions normally expire after seven days. The site also
uses local storage to remember your selected visual theme. We do not add analytics
or advertising trackers to the users site. Providers may use their own necessary
security/payment storage. Their infrastructure may process data in countries
other than yours, under their respective policies.

### Retention and your choices

Current name/account and billing-reference records are kept while needed to
operate the account, enforce name ownership and resolve billing or abuse issues.
Unused accounts that have never claimed a name and have no Stripe customer are
eligible for automatic cleanup after 24 hours. Paid/previously used accounts do
not have a fixed automatic deletion deadline. Address-history entries older than
30 days are trimmed when the record is updated; older entries can remain until
that next update or an operator cleanup. Operational logs, audit/change records
and backups can retain earlier data until rotated or removed. We do not promise
that a name release or cancellation immediately erases all related records.
Stripe retains its records under its own policy and applicable obligations.

You can edit addresses, revoke update tokens and release names on the users site.
Releasing a name stops its published address record; copies already retrieved by
others cannot be recalled. Cancelling renewal in the Stripe portal does not
delete the DDNS account. For account data access, correction, deletion, privacy
questions or account-key recovery, contact
[admin@doubleslash.space](mailto:admin@doubleslash.space). We may need to verify account
control or a payment receipt before acting. There is currently no self-service
account-deletion/export button or email password reset. Deletion requests and any
continuing billing must be handled together; some records may need to be retained
for security, disputes or applicable legal obligations. Depending on where you
live, additional data-protection rights may apply; you can raise a concern with
the relevant privacy authority.

---

## Information stored on your device

Desktop profile data is resolved through `DOUBLESLASH_KEY_DIR`, then
`DOUBLESLASH_HOME`, otherwise `~/.doubleslash/`, with `active-profile` selecting
a restored profile where present. Received files, OS keyring entries and
platform-managed caches can live outside that directory. This data
does not leave your device unless you explicitly connect to a peer or
supernode and exchange it as part of normal operation, or you initiate an
optional feature described below (updates, link previews, Ollama, and so on).

| File / location | What it contains |
|---|---|
| `identity.dat` | Your Ed25519 identity (v2, AES-256-GCM encrypted at rest) |
| `identity.json` | Legacy v1 plaintext identity (read-only after migration, if present) |
| `peers.dat` | Trusted-peer records (encrypted): public keys, handles, relay hints, block state, optional avatar config, build-attestation metadata; a separate local list of blocked identities and labels, including people never trusted |
| `chat_history.db` | Local chat history; message bodies and sender handles are AES-256-GCM encrypted at rest |
| `settings.json` | App preferences (audio, video/capture choices, plugins, privacy toggles, window size, etc.) |
| `my_rooms.dat` | Saved room invites (encrypted) |
| `device-key.dat` / `device-trust.db` | Local endpoint key and accepted device registries, where present (encrypted); endpoint keys are not copied into backups |
| `managed_supernodes.dat` | Only if you host or import a supernode from Settings › Network (encrypted): this profile's SSH login key, each server's address, login name and pinned host key, and its node identity. Server passwords are never stored. Not included in backups |
| OS keyring (`doubleslash` service) | Optional cached AES unlock key so you are not prompted for your passphrase every launch |
| OS **Downloads** folder | Files received from peers (saved by the desktop client on completion) |
| `installer.log` | Installer/updater activity log (written when `doubleslash-installer` runs) |
| `logs/doubleslash-client.log` | Desktop diagnostic session log in the active profile, truncated at startup |

The desktop client writes diagnostic logs to the session file above and to its
console output where available. Normal logging is enabled by default; the
debug-logging setting increases detail, and `RUST_LOG` overrides the filter.
Logs can contain connection addresses, peer/room identifiers, control state and
errors. They are local files, not telemetry. Copy a log before restarting if you
need to retain it, and review it before sharing it with anyone.

### Android

On Android the same encrypted stores live in **app-private storage**
(`filesDir/doubleslash/`), not under `~/.doubleslash/`. Other apps cannot read
that directory. Cloud backup is turned off (`allowBackup="false"`) so a
device backup cannot copy the identity key or chat database off the phone.

| Location | What it contains |
|---|---|
| App-private `doubleslash/` | `identity.dat`, `peers.dat`, `chat_history.db`, `my_rooms.dat` — same encrypted formats as desktop |
| Android Keystore + app-private preferences | Optional “stay unlocked” wrapping of the identity *file key* (never the passphrase). Off until you turn it on. A copy of that wrapped blob is useless without this device’s Keystore key. |
| App cache (`cacheDir/outbound`) | Temporary copies of files you chose to send, because a Storage Access Framework `content://` URI is not a path the transfer can stream from |
| App-private received files | Downloads stay in app storage until you export them with the system document picker |
| Logcat (`DoubleSlash` tag) | Diagnostic logs on a USB-debuggable build. Not a persistent file. |

Android does **not** run the desktop GitHub update checker or UPnP mapper.

### User-created backups and restored profiles

The **Devices & Backups** wizard exports an encrypted `.dbackup` file only when
you request it. The file contains identity recovery material, saved peer trust
and blocks, rooms and Space trees (including hidden rooms), chat history, and
preferences. Available files referenced by chat history are included by default;
you can turn attachment inclusion off. The completion report counts missing files.
The backup password protects the entire archive, including metadata. Anyone with
both the file and its password can recover the identity and read its saved data.
There is no password-reset service.

The destination is chosen with the platform file picker. If you choose a cloud
document provider on Android, that provider receives the encrypted backup file.
Android uses a temporary encrypted copy in app cache during import/export. While
verifying an import, the app extracts its data into a private staging directory;
attachment contents there have the same protection as ordinary received files.
Normal cancellation and failed verification remove staging data. A process or
device crash can leave a private staging directory behind.

Successful imports are stored in `profiles/<random-id>/` beneath the profile
collection root. `active-profile` selects the profile to load; existing profiles
are preserved. Restore sets a new local unlock passphrase and does not copy
keyring/Keystore entries, OS permission grants, or native plugin binaries. Camera
sharing and capture-source selections are reset. A backup is a snapshot, not a
live sync or a revocable device credential; deleting or replacing it elsewhere
does not revoke an already copied identity.

No telemetry, analytics, advertising ID, or usage reporting is collected by
DoubleSlash on any platform.

---

## Information transmitted automatically

The following network contacts can occur without an extra confirmation step
beyond normal app use. No account credentials, message content, or contact lists
are sent in these paths.

### Update check (GitHub Releases API) — desktop only

**What:** When *Check for updates automatically* is enabled (the default), the
desktop client polls the GitHub Releases API at startup and once per hour while
the app remains open to see whether a newer version is available. The Android
client does not do this.

The Microsoft Store edition is an exception: a Windows process with MSIX package
identity skips GitHub update checks and standalone installer handoffs. Microsoft
Store handles that package's updates through Windows.

**Endpoint:** `https://api.github.com/repos/DoubleSlashSpace/DoubleSlash/releases/latest`

**What is disclosed:** Your IP address is visible to GitHub (Microsoft Corp.) as
part of the HTTPS request. The client sends `User-Agent:
doubleslash-client/{version}` (for example `doubleslash-client/1.0.467.0`) and accepts
`application/vnd.github+json`. GitHub may log this alongside your IP. No
personal information beyond what any HTTPS request carries is sent.

**Settings note:** The preference is persisted as `update_check_enabled` in
`settings.json` and takes effect immediately. Turning it off prevents both the
startup request and subsequent hourly checks. It does not hide an update that
was already discovered or prevent you from applying that update manually.

**How to limit:** Turn off *Check for updates automatically* in Settings. You
can additionally block outbound HTTPS to `api.github.com`. When you choose to
apply an update, `doubleslash-installer` downloads release archives, checksums, and
(when published) `releases_manifest.json` from GitHub. Repair of a stable
installation, when no local archive is provided, requests
`https://api.github.com/repos/DoubleSlashSpace/DoubleSlash/releases/tags/<installed-version>`
for that installed version. It does not request the latest release to patch an
older installation. Nightly repair downloads the published nightly archive only
when its hash matches the hash recorded at install time.

### UPnP port mapping — desktop only

**What:** When *Enable UPnP port mapping* is on (the default), DoubleSlash sends
SSDP discovery multicast on your **local area network** to locate a UPnP-capable
router and requests a temporary port-forwarding rule. This can improve direct
peer-to-peer reachability without a relay. The Android client does not use UPnP.

**Servers contacted:** No external Internet servers are contacted. UPnP traffic
stays on your LAN (multicast to `239.255.255.250`). Only your router responds.

**What is disclosed:** Your internal IP address and the port DoubleSlash is
listening on are sent to your local router. Nothing leaves your network.

**How to disable:** Uncheck *Enable UPnP port mapping* in Settings, or set
`upnp_enabled` to `false` in `settings.json`. DoubleSlash falls back to direct
QUIC/WebSocket candidates and supernode relay when needed.

---

## Information transmitted when you opt in or take an action

### Camera, screen, and shared-audio capture

**What:** Nothing is captured until you start it. Turning your camera on in a
call, opening the local preview in **Settings → Video**, or choosing a source
from the **Share video** control starts capture; stopping the share or the call
ends it. Starting the app alone does not start sharing. An explicitly started
session can remain active while the app is in the background; stop the call or
share to end its capture. A settings preview must be stopped or closed separately.

Three kinds of source can be captured, and they differ in how much they expose:

| Source | Platforms | What it captures |
|---|---|---|
| Camera | Windows, Linux, macOS, Android | The camera device you select |
| Microphone (voice) | All platforms | Active calls/room voice; desktop also offers an explicit local microphone test |
| Screen or single window | **Windows only** (`Windows.Graphics.Capture`) | Everything visible on the chosen monitor, or the contents of the chosen window |
| Audio shared with a video | **Windows only** (WASAPI loopback) | Either *all* sound this machine plays, or the sound of one application's process tree |

On **Android**, a call that you have answered or placed keeps the microphone
(and camera, if you turned video on) while the screen is off or another app is
in front. A persistent notification (“DoubleSlash is connected” / “call in
progress”) is shown for as long as that is true. Disconnect from the
notification, or lock the identity in the app, to stop it. DoubleSlash does
not start call capture merely because the session is connected.

**Two things worth knowing before you share:**

- **Sharing a whole screen shares everything on it** — notifications, other
  windows you switch to, and anything that pops up while the share is running.
- **Whole-machine audio capture picks up every sound the machine plays**,
  including notification chimes and audio from another call. Per-application
  capture is narrower, but it requires Windows 10 build 20348 or later; on older
  builds DoubleSlash **falls back to whole-machine audio** rather than sharing
  nothing. If you are on an older Windows build and picked a single application,
  assume system audio is what your peers hear.

**Where it goes:** only to the peers in that call. Direct 1:1 media travels over
your authenticated QUIC session to that peer. Room media is end-to-end sealed
under the per-room sender key before it leaves your machine, so a supernode
forwards opaque bytes it cannot decode. A supernode can see that a stream is
flowing, its byte volume, and whether your camera is on or off — never the
picture or the sound.

**What is not done with it:** captured video and audio are not recorded, not
written to disk, and not sent to the optional DoubleSlash DDNS service. Device
enumeration for the settings list and the local preview stay on your machine.

**How to disable:** turn the camera off, stop the share, or simply never start
one. Which audio accompanies a share is chosen when the share starts and is also
settable in **Settings → Video** (`content_audio_mode` in `settings.json`):
`auto` follows the source (an application shares its own audio, a monitor shares
the machine, a camera shares nothing), `system` always shares the whole machine,
and `off` never shares audio at all.

### Inline link / video previews in chat

**What:** When *Show YouTube preview cards in chat* is enabled (default: on),
messages containing YouTube, Vimeo, or direct video URLs show a local preview
card in the chat UI. Expanding the inline player (after the first-time
acknowledgement, if shown) loads the embed in an embedded Chromium view
(Qt WebEngine).

**Servers contacted (only after you expand inline playback or open the link):**
YouTube (`youtube.com`, `googlevideo.com`, `ytimg.com`, …), Vimeo
(`vimeo.com`, `player.vimeo.com`, …), or the direct video host. DoubleSlash does
**not** use `yt-dlp` for this feature.

**What is disclosed:** The video host sees a normal browser/embed request from
your IP. No chat message text is sent to the optional DoubleSlash DDNS service.

**How to disable:** Uncheck *Show YouTube preview cards in chat* in Settings
(`youtube_preview_enabled` in `settings.json`). Opening links with *Open* still
launches your system browser.

### Ollama AI assistant (optional plugin)

**What:** When *Enable AI assistant* is on, DoubleSlash sends HTTP requests to the
Ollama base URL you configure (default `http://localhost:11434`) to list
installed models (`/api/tags`), see which are currently loaded (`/api/ps`),
and stream completions. Chat text you route to the assistant is included in
those local requests.

**Servers contacted:** Only the Ollama instance you configure — by default your
own machine. No DoubleSlash cloud service is involved.

**Peer visibility:** The `x.ollama.v1` capability may be advertised to
connected peers as a presence signal; message content is not sent to peers
through the plugin. If *Allow assistant to control this client* is on
(`ollama_tools_enabled`), the local model can drive this client (send chat,
join rooms, start or answer calls). Those actions are ordinary client
traffic and are visible to the peers they target. Tool results stay local
to Ollama. If *Speak in voice sessions* is on (`ollama_voice_enabled`),
auto-replies are synthesised with the Windows speech engine and sent as
ordinary call audio. If `ollama_stt_model` is set, decoded remote voice is
sent to your local Ollama URL for transcription — not to any other host.
Inbound chat image attachments may be base64-encoded and sent to that same
local Ollama instance when auto-reply or `view_image` runs, so a vision
model can see them. If *Let the assistant send files* is on
(`ollama_file_sharing_enabled`, off by default), the model can send peers and
rooms any attachment already in this profile's chat history, from any
conversation, and any file in the folder you pick (`ollama_share_folder`,
including up to four levels of subfolders). Anyone who can chat with the
assistant can ask it for those files, so share a folder that holds only what
you are willing to give them. The file names in that folder are sent to your
local Ollama instance when the model lists them. Paths that lead outside the
folder are refused, and so is a folder that contains, or sits inside, the
DoubleSlash profile.

**How to disable:** Turn off *Enable AI assistant* in Settings
(`ollama_enabled` in `settings.json`). Turn off *Allow assistant to control
this client* to keep auto-reply text-only, or just *Let the assistant send
files* to stop it sending files. Restored backups strip the auto-respond,
tools, and file-sharing settings, including the shared folder.

### Hosting your own supernode — desktop only

**What:** When you choose *Host a supernode* in Settings › Network, DoubleSlash
connects to the server you name over SSH. It installs and configures the
supernode and the security settings you select, and later runs the status,
log, update and removal actions you click.

**Import existing:** The client reads systemd metadata, manifests and public node
identities/invites over pinned SSH, then saves selected deployment metadata locally.
Import does not install SSH keys, change configuration, restart services or join
Rooms. It reads private identity files only on the server to extract public fields;
private identity keys are not returned. SSH passwords are used only for the current
scan, hostname Apply or address Refresh and are not retained. Later hostname Apply
edits only the selected instance's hostname fields and restarts that instance.

**Servers contacted:** Your server, over SSH, using the address, login and
password or key you enter. The password is used only for the current operation and is not
stored. For the install, for update checks and for Update now, the desktop client
downloads the supernode release from GitHub
(`github.com/DoubleSlashSpace/DoubleSlash`), checks its SHA-256, and uploads it
to the server. If you choose automatic updates on the server, the server
downloads them from the same place itself. Its operating-system updates come
from its distribution's mirrors.

**What is disclosed:** GitHub sees your desktop's IP address when DoubleSlash
downloads a release, and your server's when the server updates itself. The distribution mirrors see your
server's address. Whoever runs the server, usually you, can see the commands
DoubleSlash runs on it.

**Optional DDDNS record updates:** When you supply a DDDNS update token while
setting up a server or applying its hostname, the desktop sends one authenticated
HTTPS update to the URL displayed in that form. Names under `doubleslash.space`
use the fixed endpoint `https://users.doubleslash.space/v1/update`; another provider needs
its explicit HTTPS update URL. The provider receives the token, the name's label,
the selected server's signaling IPv4/IPv6 addresses and WebSocket port, and sees
your desktop's request IP address. Both address families are sent explicitly,
including an empty value to remove a previous server's address. The token is
masked, cleared from the form when submitted or closed, and is not saved to
settings, backups, the managed-server inventory or the supernode. Request bodies,
tokens and arbitrary service replies are not logged. Redirects are refused.
This is a user-requested update; no background record updater is installed.

### Supernode portal and gated relay pages

**What:** When you connect to a supernode that exposes a portal or access gate,
DoubleSlash may load operator-hosted pages inside the embedded browser (typically
`d://` over the QUIC portal, or HTTPS where configured). External links
from those pages open in your system browser.

**Servers contacted:** The supernode operator you chose — not DoubleSlash.

**What is disclosed:** The operator can see that you visited their portal and
your IP address for any HTTPS content they host. Portal traffic over
`d://` is carried on your authenticated QUIC session to that supernode.

On Android the portal runs in the system WebView with JavaScript enabled for
the `window.doubleslash` bridge. File and content-provider access are disabled.
The page is fetched over the same authenticated QUIC session as desktop.

### Android connection notification

**What:** While the Android identity is unlocked, a foreground-service
notification stays in the status bar so the process can hold peer sessions
when the screen is off. There is no central push server; without this, the
phone would drop the session when you leave the app.

**How to stop:** tap **Disconnect** on the notification, or lock the identity
in the app. The notification is not shown while the app is locked.

**Permissions used:** `INTERNET`, `POST_NOTIFICATIONS` (the connection notice),
`RECORD_AUDIO` and `CAMERA` only when you start a call or turn video on. Files
use the system document picker; DoubleSlash does not request broad photo or
storage access.

### Build attestation between peers

**What:** After connecting, peers may exchange signed build-attestation
metadata (version string, reproducible build id, source hash) so each side can
show whether the other appears to be running an official release. This is
governed by the *Attestation policy* setting (`off` / `warn` / `strict`).

**What is disclosed:** Build metadata only — not message or audio content.

---

## Peer-to-peer communication

Direct connections and supernode relays expose your **IP address** to the
peer or operator on the other end of that path. That is how packet networks
work; DoubleSlash has no first-party server that could hide it. Handles,
public keys, and whatever you send are also visible to the people you chose
to invite.

When you connect to a peer, the following data is transmitted over encrypted
signaling and session channels:

- Your display name (chosen during onboarding)
- Your long-term Ed25519 public key (your identity)
- Messages, voice audio, and files you explicitly send
- Video and shared audio while you are sharing (see *Camera, screen, and
  shared-audio capture* above)
- Optional `AvatarConfig` after handshake (trusted peers only)
- Negotiated capability descriptors (`CAPABILITY_ANNOUNCE`)

If you choose **Invite to trusted peers** on a room member, that member receives
an ordinary personal invite from you: your display name, public key, and, when
known, your local-network QUIC address. It is encrypted to them before it
reaches the supernode. The supernode can see that you sent them an encrypted
message, but not what it contains. Nothing is sent unless you choose the
action, and neither of you trusts the other until they accept.

When you use a volunteer **supernode** for relay or group voice:

- The supernode forwards encrypted/signed payloads between peers but **cannot
  decrypt** application content — it has no access to your identity key material
  or session keys.
- The operator can observe connection/relay activity and approximate traffic
  volumes, but not message or audio content.

These private-content protections do not cover operator-hosted portal assets or
unsealed `game.relay.v1` application datagrams. The game SDK provides authenticated
transport and opaque forwarding, not payload encryption against the relay.
Applications needing that confidentiality must supply it themselves. Signed
signaling can expose routing/control metadata; plain `ws://` is not transport
encryption, even when the node proves its identity.

Supernodes are configured by you and run by peers or operators you choose to
trust. DoubleSlash does not operate any supernodes.

---

## Third-party components

DoubleSlash bundles the following open-source components. They do not phone home
on their own; external contact happens only through the behaviors described
above.

| Component | Purpose | External contacts |
|---|---|---|
| [Qt 6 / CXX-Qt](https://www.qt.io/privacy-policy) | Desktop UI | None from Qt itself |
| [Qt WebEngine](https://www.qt.io/privacy-policy) | Inline previews, supernode portal | Only when you load external or embed URLs (see above) |
| [quinn](https://github.com/quinn-rs/quinn) | QUIC transport | None |
| [libopus](https://opus-codec.org/) (vendored, `doubleslash-opus`) | Voice and shared-audio codec | None |
| [libvpx](https://www.webmproject.org/) (vendored, `doubleslash-vpx`) | VP8 and VP9 video codecs on every platform | None |
| OS media APIs (Media Foundation, `Windows.Graphics.Capture`, WASAPI, V4L2, AVFoundation, CameraX, Oboe) | Camera / screen / audio capture and H.264 encode | None — local device access only |
| [egui / eframe](https://github.com/emilk/egui) | Installer UI | None |
| [Ollama](https://ollama.com/) (user-installed, optional) | Local AI backend | Only the URL you configure |
| AndroidX / Jetpack Compose / CameraX | Android UI and camera | None from these libraries |

---

## Deleting data

The app does not have a central conversation or identity account. To remove data
on a device:

- **Desktop:** Settings → Privacy (trim or purge stored messages). Deleting the
  profile directory (`~/.doubleslash/`) removes identity,
  peers, rooms, and history. Clearing the OS keyring entry forgets the cached
  unlock key.
- **Android:** Settings can purge chat history. Uninstalling the app deletes
  app-private storage, including identity. Turning off “stay unlocked” deletes
  the Keystore wrapping key and the sealed blob. Disconnect or lock ends the
  live session without wiping stores.

Peers who already received a message, file, or call still have their own copy.
Both clients also offer **Block and purge messages**, or **Purge messages** for
an already blocked person. After confirmation, this clears the entire local
private conversation, including your replies, and only that person's authored
messages across all locally saved rooms. Plain **Block** keeps history. Purging
does not delete downloaded files or copies on other devices, and a failed purge
leaves the person blocked.
A revoke of a room file offer stops further downloads; bytes already delivered
cannot be un-sent.

---

## Children's privacy

DoubleSlash is not directed at children under 13. It does not knowingly collect
personal information from children.

---

## Changes to this policy

Material changes will be noted in the
[GitHub releases](https://github.com/DoubleSlashSpace/DoubleSlash/releases) (and the README
"Release Notes" section) and this file updated with a new effective date.

---

## Contact

For privacy concerns and private DDNS account/billing requests, contact
[admin@doubleslash.space](mailto:admin@doubleslash.space).

For non-sensitive software questions, you can also use
[GitHub issues](https://github.com/DoubleSlashSpace/DoubleSlash/issues). Issues are
public; never post account keys, update tokens, payment details or private
conversations there.
