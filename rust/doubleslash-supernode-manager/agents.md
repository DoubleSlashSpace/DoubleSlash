# supernode-manager

A standalone Rust CLI + TUI for deploying and operating fleets of `doubleslash-supernode` instances over SSH. It lives at `rust/doubleslash-supernode-manager/` in the DoubleSlash repository, in its own Cargo workspace; it is independent of the application crates but targets the same supernode release artifacts.

This is the contributor/operator contract. User instructions belong in the
[manager guide](../../docs/supernode-manager.md), code structure in
[DESIGN.md](DESIGN.md), and open acceptance work in the
[backlog](../../backlog.md#host-a-supernode-from-the-client). Historical fleet
runs do not establish current deployment health. Linux/systemd is the remote
install target; no subcommand opens the TUI. Guided setup, import and the safe
updater are embedding-library flows and are not all exposed by the CLI/TUI.

---

## 1. Goal

Let one operator, from a laptop, manage many supernodes:

- **Multiple instances on a single machine** (different ports + isolated data dirs).
- **Many machines** (VPS, bare metal, ARM) reached over plain SSH.
- A declarative `inventory.toml` plus commands for install, lifecycle, status, logs, config push, invite, and uninstall.
- No agent pre-installed on hosts: bootstrap everything over SSH.

**Non-goals:** not a DoubleSlash backend, identity authority, or discovery service. Only provisions and supervises the supernode process. Does not weaken the client-only, invite-only trust model — operates below DoubleSlash at the OS/process layer.

---

## 2. What a supernode needs to run (host contract)

Derived from `rust/doubleslash-supernode` in the DoubleSlash repo (`config.rs`, `manifest.rs`, `main.rs`) and `docs/SUPERNODE.md`. The manager must honor this contract; it does not import DoubleSlash application crates.

### Binary

- Executable: `doubleslash-supernode` (`.exe` on Windows builds).
- Distributed via GitHub Releases (`DoubleSlashSpace/DoubleSlash`, overridable via `defaults.release_repo` or `SNM_SUPERNODE_RELEASE_REPO`):
  - **Linux:** `doubleslash-supernode-<version>-<platform>.tar.gz` + `.sha256`
  - **Windows x86_64:** `doubleslash-supernode-<version>-win64.zip` + `.sha256` (zip extraction **not implemented** in the manager yet)
- Supported release platforms: `linux-x86_64`, `linux-aarch64`, `win64` (Linux only for remote install today).
- On the host the manager stages `{install_root}/bin/doubleslash-supernode-{version}` and symlinks `{install_root}/bin/current` → that file.
- `defaults.version` may be a release tag (`1.0.0`, `nightly`), or `"local"` with `defaults.binary_path` pointing at a local binary on the operator machine.

### Data directory (per instance, isolated)

Resolved from `DOUBLESLASH_HOME` (manager sets this per instance). Default layout: `{data_root}/{instance_id}` e.g. `/var/lib/doubleslash/a`. The acdc/ac1 dev fleet pins the pre-rename paths (`/opt/doubleslash`, `/var/lib/doubleslash`, user `doubleslash`) in its inventory.

| File / dir | Purpose | Manager concern |
|---|---|---|
| `supernode.toml` | Typed feature manifest (`schema_version = 1`) | Manager renders and pushes via `install` / `config-push` |
| `identity.json` | Ed25519 node identity (first run) | **Persistent — never clobber** |
| `peers.json` | Known peers | Persistent |
| `supernode_endpoints.json` | Endpoint mailbox | Persistent. Install, config-push, and the updater must not remove or replace it |
| `access_grants_*.json` | Peers who passed the access gate, one file per mode. The code file is scoped to a hash of the configured code; a code change leaves the previous grants unloaded | Persistent. Same rule as the mailbox |
| `reusable_invite.json` | Invite payload | Read by `invite` command. Removed only when a nameless address change would leave it pointing at the old socket |
| `web/`, `games/<slug>/` | In-app portal assets | The binary seeds a missing built-in file and refreshes one only while it still matches the copy recorded in `.portal-seed.json`. Operator edits and any other file stay across restart and redeploy. Not synced by the manager |
| `trusted_module_keys.txt` | Plugin signer keys | Not pushed by manager yet |
| `revoked_peers.txt` | Operator revocation list, one public id per line. The node re-reads it every five seconds | Edited only by `revoke` / `unrevoke`, on every member of a selected instance's cluster. Persistent. Never edit `peers.json` instead: the running node owns it |

There is deliberately no `sfu_rooms.json`: room definitions are encrypted, client-owned state, while supernodes host SFU rooms in memory and idle-GC them. The manager must never add room persistence to a supernode deployment.

### Configuration surface

- **Preferred:** `<data_dir>/supernode.toml` — manager generates per instance via `snm-supernode::manifest::render_supernode_toml`.
- **SFU room policy:** `[defaults.supernode]` / per-instance overrides for `allow_public_rooms` / `allow_private_rooms` are emitted as **inline** `params = { … }` on the `room.audio.sfu` feature row (not a separate `[feature.params]` table).
- **Legacy env vars** (still written in systemd drop-ins): `supernode_host`, `supernode_port`, `supernode_signaling_port`. Manifest fields (`listen_addr`, `ws_listen_addr`) are authoritative in `supernode.toml`. The in-app portal uses QUIC (`web.host.app.v1`) — no public HTTP port.
- **Runtime settings:** `listen_addr` and `ws_listen_addr` preserve the bind IP and port. Manifest `access_mode` overrides the environment and accepts `open`, `tos`, `access_code`/`code`, and `timer`/`ad`; unsupported values or invalid manifests stop startup. Code credentials and gate presentation still come from the related environment variables. `identity_file` remains descriptive only: the runtime loads `<data_dir>/identity.json`.
- **Clustering:** an optional `[cluster]` section (with `[[cluster.member]]` rows) links several supernodes into one logical node. Additive to `schema_version = 1` — the manager renders and pushes the shared roster to every member. Full contract, provisioning flow, and firewalling in §8.
- `DOUBLESLASH_BUILD_ID` is compiled into the binary; status probes it via `strings` when present.

### Ports per instance

Each instance binds at minimum:

- QUIC relay (UDP): default `3478 + 100×index`
- WS signaling (TCP): default `34935 + 100×index`
- **Cluster QUIC link (UDP): only when the instance is part of a cluster** — a dedicated port distinct from the relay port, set via `cluster_addr`. Suggested default `4478 + 100×index` (relay + 1000). Reachable **between cluster members only**, not the public. See §8.

There is **no** public web/game port. The in-app portal is served over the peer's existing QUIC session (`web.host.app.v1`).

Omitted relay/ws/cluster ports in inventory are auto-allocated at resolve time (`snm-core::inventory::default_*_port`). They are **not** written back into `inventory.toml` automatically — pin ports explicitly for stability.

`public_host` on each instance must be the IP remote clients use for relay tickets. Optional `hostname` is a DNS name advertised beside that IP. It is not the ticket address. Clients dial the IP and resolve the name only after that connection fails. `hostname_lookup` says how: `dns`, or `dddns` for a DDDNS name in any zone, looked up over HTTPS (`docs/DDDNS.md` in the client repository). Unset, it is `dddns` under `*.doubleslash.space` and `dns` otherwise. When `hostname` is set, a deploy keeps the reusable invite id across an address change.

### Existing deployment discovery (embedding API)

`inspect_existing_supernodes` reads Linux systemd instance units, their actual
`DOUBLESLASH_HOME`, schema-1 manifests, and public identity/invite fields through
a pinned transport. Requires Python 3 and root or passwordless sudo; it installs
nothing. Private identity/invite key fields must never leave the host. Discovery
and local client import must never call install, hardening, key installation,
config push, cluster sync or restart. `has_existing_supernodes` is the setup
preflight before remote writes. Imported metadata is descriptive; shared-root
inventory operations are unsafe for arbitrary existing layouts. Explicit hostname
Apply uses `update_existing_hostname` to compare identity/path/roster/hash and
patch only root hostname fields while retaining the rest of the TOML; restart is
separate and targets its exact unit. Linked/shared manifest files are refused.
Automated tests use fake transports; live multi-host import acceptance is pending.

### Process lifecycle

- No hot-reload; config/binary changes need a **restart** (`config-push` restarts by default; `--no-restart` to skip).
- Graceful shutdown on SIGTERM.
- Supervisor: systemd templated unit `doubleslash-supernode@.service` + per-instance drop-in under `doubleslash-supernode@{id}.service.d/override.conf`.

### Health / observability

Status today comes from `systemctl is-active`, binary identity probe (SHA-256 + mtime + optional embedded build id), and `journalctl`. There is no public HTTP health endpoint (portal is in-app over QUIC).

---

## 3. Architecture

```mermaid
flowchart LR
    OP[Operator laptop\nsupernode-manager]
    INV[(inventory.toml\nsecrets.local.ps1)]
    OP --- INV
    OP -- SSH --> H1[Host A\nlinux-x86_64]
    OP -- SSH --> H2[Host B\nlinux-aarch64]
    subgraph H1
      S1A[supernode@a\nrelay :3478 / WS :34935 / cluster :4478]
      S1B[supernode@b\nrelay :3578 / WS :35035 / cluster :4578]
    end
```

- **Control plane:** operator machine. Holds inventory + SSH credentials. Stateless beyond local config and a release download cache under the system temp dir.
- **Transport:** SSH (port 22). Two backends behind `SshTransport` (see §4).
- **Per host:** one or more instances — shared versioned binary, separate data dir, systemd unit instance, relay/WS ports, and an additional cluster port when clustered.

**Crate layout:**

```
rust/doubleslash-supernode-manager/
  Cargo.toml                 # workspace
  inventory.toml             # operator fleet definition (not committed secrets)
  launch.ps1                 # Windows launcher: loads SSH credentials, runs TUI/CLI
  crates/
    snm-cli/                 # clap binary `supernode-manager` + ratatui TUI
    snm-core/                # inventory model, selector, supernode config resolution
    snm-transport/           # Transport trait; embedded (russh) + openssh backends
    snm-supernode/           # install/ops, manifest render, systemd, release download,
                             #   firewall (ufw), invite, binary identity probe
```

---

## 4. SSH transport

Both backends are implemented behind `snm_transport::SshTransport`:

| Backend | Flag / env | Notes |
|---|---|---|
| **Embedded** (default) | `--ssh-backend embedded` | Pure Rust (`russh` + `russh-sftp`). Reads `~/.ssh` keys; falls back to `SNM_SSH_PASSWORD[_<HOST>]`, then interactive keyboard-interactive. Host keys via `known_hosts`. |
| **OpenSSH** | `--ssh-backend openssh` | Wraps system `ssh`/`scp`; honors `~/.ssh/config`, agent, jump hosts. |

`SNM_SSH_BACKEND=openssh` also selects OpenSSH. On Windows, `launch.ps1` loads `secrets.local.ps1` for password auth.

Credentials are resolved per host. `SNM_SSH_PASSWORD_<HOST>` and `SNM_SSH_USER_<HOST>` — where `<HOST>` is the `[[host]].name` from `inventory.toml`, uppercased with non-alphanumerics as `_` — take precedence over the bare `SNM_SSH_PASSWORD` / `SNM_SSH_USER`. `SNM_SSH_USER_<HOST>` also overrides the `user@` in that host's `ssh` string; the bare `SNM_SSH_USER` only fills in when there is none. Typed passwords are cached per `user@host:port` for the process, never shared across hosts. Only the user override reaches the OpenSSH backend — it delegates auth to the system `ssh` client.

Capabilities used today: remote command + exit code, upload bytes/files (SFTP or scp), no streaming log follow over SSH in TUI (fetches journal snapshot).

**Embedding applications** (the desktop client) build the embedded backend with `SshTransport::with_auth(target, SessionAuth)`. That transport logs in only with the keys and password in `SessionAuth` (plus `~/.ssh/id_*` when asked), never reads `SNM_SSH_*` or prompts on a terminal, and trusts only the pinned host key: any other key fails the connection, naming both fingerprints. `fetch_host_key` reads a host's key without authenticating so the user can confirm its `SHA256:` fingerprint before it is pinned. `generate_ed25519_key` makes a login key in OpenSSH encoding; storing it encrypted is the caller's job. Terminal password prompts (and `crossterm`) sit behind `snm-transport`'s `terminal` feature: the CLI enables it, the workspace dependency leaves it off, so an embedding application builds without them.

---

## 5. Inventory model

Declarative TOML; edited by hand or via the TUI (add/edit nodes, settings panel).

```toml
[defaults]
version = "nightly"              # or "1.0.0", "local"
access_mode = "open"
user = "doubleslash"
install_root = "/opt/doubleslash"
data_root = "/var/lib/doubleslash"
release_repo = "DoubleSlashSpace/DoubleSlash"
privilege = "root"               # sudo | root | rootless-systemd (last: not implemented)
firewall = "ufw"                 # ufw | off | report
# binary_path = "..."            # required when version = "local"

[defaults.supernode]
listen_bind = "0.0.0.0"
identity_file = "identity.json"
allow_public_rooms = false
allow_private_rooms = true

[[host]]
name = "acdc"
ssh = "root@155.138.244.189"
# arch = "linux-x86_64"          # optional; auto-detected via ping

  [[host.instance]]
  id = "a"
  public_host = "155.138.244.189"
  relay_port = 3478
  ws_port = 34935
  features = ["core.chat.v1", "room.audio.sfu", "web.host.app.v1", "game.relay.v1", ...]
```

Rules:

- `(host.name, instance.id)` is the unique deployment key.
- `[[host.instance]]` in TOML deserializes to `host.instances` in Rust.
- Effective per-instance overrides: `listen_bind`, `access_mode`, `allow_public_rooms`, and `allow_private_rooms`. IPv6 bind IPs are bracketed in generated socket addresses. `identity_file` is accepted by the schema but remains unapplied; see §2.
- Features accept bare strings or `{ id, enabled, params }` objects.
- `init` scaffolds `inventory.toml` and a `secrets.toml` template; live SSH passwords typically live in gitignored `secrets.local.ps1` on Windows.

**Clusters (implemented model, §8):** group instances that should act as one logical supernode.

```toml
[[cluster]]
id = "acme-us"                              # becomes cluster_id in every member's supernode.toml
members = ["acdc/a", "acdc/b", "west/a"]    # host/instance keys
cluster_port = 4478                         # base UDP port; per-instance offset like other ports
```

The manager resolves each member's `relay_addr` / `cluster_addr` / `ws_addr` from its `public_host` + port set, and its `identity_pub` (collected after first run — see §8), then renders the shared roster into every member.

---

## 6. Command surface (implemented)

```
supernode-manager [global options] [subcommand]

Global:
  --inventory <path>     default: inventory.toml (also searched upward from exe)
  --ssh-backend <embedded|openssh>

  (no subcommand)        → TUI fleet dashboard (default)

  init [--force]
  connect [--host …] [--instance …] [--all]
  ping    [--host …] [--instance …] [--all]
  install [--host …] [--instance …] [--all] [--allow-decluster]
  config-push [--host …] [--instance …] [--all] [--no-restart] [--allow-decluster]
  start | stop | restart
  status  [--host …] [--instance …] [--all]
  logs    [--host …] [--instance …] [--all] [-f] [-n lines]
  invite  [--host …] [--instance …] [--all]
  revoke | unrevoke [--host …] [--instance …] [--all] <peer-id>…
  exec    [--host …] [--instance …] <remote shell command>
  remove  [--host …] [--instance …] [--yes]   # local inventory only
  uninstall [--host …] [--instance …] [--purge] [--yes]
  cluster-sync [--cluster <id>]
  build-deploy [--host …] [--instance …] [--all] --source <package-dir>
               [--target <triple>] [--build-tool <cargo|zigbuild|cross>]
               [--allow-decluster]
  tui
```

**TUI** (ratatui): fleet table, node add/edit, per-node supernode config editor (features + SFU policy), settings (version/repo/privilege/firewall/build source), install/start/stop/restart, build and deploy, cluster sync, config push, logs viewer, invite copy, uninstall with purge confirmation, auto-refresh.

`build-deploy` requires `--source` in CLI mode even when `defaults.build_source` is configured; the TUI reads `defaults.build_source` directly. Local builds locate the executable through Cargo compiler-artifact messages, honoring workspace and custom target directories and cross-target executable suffixes.

**Not implemented yet:** `plan` (dry-run diff), a CLI `update` subcommand (the library updater in §10 has no CLI or TUI entry yet), signed `releases_manifest.json` verification, audit log, HTTP metrics scrape.

---

## 7. Multi-instance on one machine

Each instance is independent:

| Concern | Layout |
|---|---|
| Data dir | `{data_root}/{instance_id}` via `DOUBLESLASH_HOME` in systemd drop-in |
| Binary | Shared `{install_root}/bin/doubleslash-supernode-{version}` + `current` symlink |
| Unit | `doubleslash-supernode@{id}.service` from template `doubleslash-supernode@.service` |
| Drop-in | `/etc/systemd/system/doubleslash-supernode@{id}.service.d/override.conf` — `DOUBLESLASH_HOME`, `supernode_host`, legacy port env vars |
| Manifest | `{data_root}/{id}/supernode.toml` — listen addresses, access mode, features and optional cluster roster; `identity_file` remains descriptive only (see §2) |

Install flow (`snm-supernode::ops::install_instance`): guard against accidental declustering → ensure service user + dirs → upload notices and binary → symlink `current` → push `supernode.toml` → push unit template + drop-in → `daemon-reload` → optional ufw rules → `enable` + `restart`. This is not the health-checked updater flow.

Uninstall: stop/disable → remove drop-in → optional `--purge` of data dir → remove tagged ufw rules. Does not remove the shared unit template or binary.

**Privilege modes:** `sudo` and `root` work. `rootless-systemd` is recognized in inventory/TUI but install/uninstall bail with "not implemented".

**Firewall:** `firewall = "ufw"` adds idempotent tagged `ufw allow` rules on install and removes them on uninstall. `report` prints required ports only. `off` skips mutation.

**Unit sandbox:** the template runs the node with no capabilities, `NoNewPrivileges`, `ProtectSystem=strict` with only `data_root` writable, and the usual kernel/home/device protections (`systemd.rs`). Every file the supernode writes lives in its data directory; a new write path elsewhere must be added to `ReadWritePaths` or it will fail with `EROFS`. `RestrictAddressFamilies` keeps `AF_NETLINK` for interface discovery. The next `install` or `build-deploy` rewrites the template on existing hosts.

---

## 8. Clustering — logical supernodes

> **Supernode side: implemented** (`doubleslash-supernode` `cluster.rs` / `cluster_link.rs`; client failover in `connection_manager`). **Manager side: implemented** — `cluster-sync` collects identities, renders the shared roster into every member's `supernode.toml`, applies restricted cluster-port firewall rules, and restarts members. See §6 for the CLI and §13 for the testing workflow.

Several supernodes can be **linked into a cluster** that presents as one logical supernode to clients. A client attaches to any member; members replicate opaque room/game frames, camera on/off state, room existence (`RoomRoster`), each node's own room members (`RoomMembers`), room file frames for a member on another node (`RoomFile`), Space roots and client trust (`PeerAuth`) over a dedicated supernode↔supernode QUIC mesh. Private-room allowed sets are not replicated (cold-node admission is Space proof / the secret the room's certificate commits to / creator self-admission). A client fails over to a verified sibling if its member goes down. Private participant content remains sealed; game payloads are opaque forwarding without SDK-provided encryption against the relay. Room rosters remain in memory, not durable node storage. One cluster hosts a given room; cross-operator sharing means linking those operators' supernodes into one cluster (there is no inter-cluster federation).

### `[cluster]` manifest section

The manager renders this into **every** member's `supernode.toml` (additive to `schema_version = 1`; older builds ignore it):

```toml
[cluster]
cluster_id = "acme-us"                    # shared by every member

[[cluster.member]]
identity_pub = "BASE64URL_ED25519"        # the member node's public_id
relay_addr   = "node-a.example:3478"      # client relay attach point
cluster_addr = "node-a.example:4478"      # dedicated supernode↔supernode QUIC link
ws_addr      = "node-a.example:34935"     # client signaling / failover attach point

[[cluster.member]]
identity_pub = "..."
relay_addr   = "node-b.example:3478"
cluster_addr = "node-b.example:4478"
ws_addr      = "node-b.example:34935"
```

- Every member lists the **full roster, including itself**; the list is identical on every member.
- A member whose own identity is **absent** from the roster logs a warning and **runs standalone** (fail-safe) — the manager must include each node in its own copy.
- `cluster_addr` is a **new dedicated UDP/QUIC port** (see §2), separate from `relay_addr`. A member without a `cluster_addr` cannot be dialed for replication.
- Members authenticate each other's links by cert CN against the roster and require every cluster message to be Ed25519-signed, so a spoofed identity cannot inject replication.
- The roster is signed by each member and advertised to clients in `SUPERNODE_INFO`; clients verify the signature against the supernode they already trust before using siblings for failover.

### Identity-first provisioning (two-phase)

The roster needs each member's `identity_pub`, which only exists **after** the node's first run generates `identity.json`. Cluster provisioning is therefore two-phase:

1. **Install** every member instance normally (first run generates `identity.json` → `public_id`).
2. **Collect** each member's `public_id` by reading `identity.json`'s `public_key` over SSH (same mechanism the manager already uses to read `reusable_invite.json`).
3. **Render** the `[cluster]` roster — all members with `relay_addr` / `cluster_addr` / `ws_addr` resolved from each instance's `public_host` + ports — into **every** member's `supernode.toml`.
4. **`config-push`** (with restart) to all members.

Adding or removing a member re-renders and re-pushes the roster to the whole cluster (a restart is required — no hot reload).

### Firewall

The `cluster_addr` UDP port must be reachable **between cluster members only**, never the public. The manager's ufw integration should open the cluster port **restricted to the member source IPs** (not `0.0.0.0`), tagged like the other rules for clean uninstall. Client-facing relay and WS ports stay publicly open as today; there is no public web port.

`install` / `build-deploy` firewall cleanup must preserve `snm:<host>/<instance>:cluster` rules. Only `cluster-sync` refreshes those restricted rules; reinstalling client-facing relay/WS rules must not remove them. Match the instance tag with its trailing colon so `a` does not match `a1`. Uninstall still removes all rules for the instance.

### Manager work (complete)

| Capability | Notes |
|---|---|
| Cluster declaration in inventory | `[[cluster]]` id + members + `cluster_port` (see §5) |
| Cluster-port allocation | Third listener (after relay and signaling); default `4478 + 100×index`, pin for stability |
| Identity collection | read `identity.json` `public_key` per member over SSH |
| Roster render into `supernode.toml` | shared `[cluster]` block pushed to every member |
| Re-push on membership change | `cluster-sync` re-renders + restarts fleet-wide |
| Restricted cluster-port firewall | ufw allows the cluster port from member IPs only |
| Cluster section preservation | Resolve the roster from inventory membership and `cluster_cache.toml`. Refuse replacing a deployed cluster section with no roster unless `--allow-decluster` is explicit; run `cluster-sync` to rebuild a missing cache |

---

## 9. Binary version identity (status)

`status` and the TUI fleet table show more than the inventory pin so operators can compare builds across instances:

| Field | Source |
|---|---|
| Inventory pin | `defaults.version` (`nightly`, `1.0.0`, …) |
| SHA-256 short | First 12 hex chars of running binary behind `bin/current` |
| Date suffix | Binary mtime `·MM-DD` |
| Build id | Optional `DOUBLESLASH_BUILD_ID` / git sha from `strings` |

**Display format:** `nightly@878696fcec9e·06-14` (CLI `version_detail()` also prints `build=…`, `mtime=…`, `bin=…`).

Implementation: `snm-supernode::binary_probe` — remote `readlink`, `sha256sum`, `stat`, `strings`.

---

## 10. Release download and updates

**Implemented:**

- Resolve GitHub release URL from `version` + detected/normalized platform (`linux-x86_64`, `linux-aarch64`).
- Download archive + `.sha256` sidecar; verify SHA-256 before extract.
- Cache the extracted binary and all `licenses/` files locally; upload notices
  before promoting the binary on `install`. Missing distribution notices block
  installation. Adjacent notices use `<binary>.licenses/` locally and remotely.

**Partial / gaps:**

- Re-running `install` overwrites the versioned binary path and refreshes the `current` symlink without a health check.
- `autoupdate.rs` installs an on-server updater (`/usr/local/lib/doubleslash/update-supernode`, config in `/etc/doubleslash/update.env`, unit `doubleslash-supernode-update.service`). It downloads the release package over HTTPS, checks it against the `.sha256` sidecar and the notice files, installs it as `doubleslash-supernode-<channel>-<sha12>` beside the running binary, flips `current`, restarts every active, activating, reloading or failed instance on the host (leaving inactive services stopped), and flips back if an instance is not active, or has restarted, 23 seconds later. It keeps the running and previous builds and records the installed package hash under `/var/lib/doubleslash-update`. `UpdateMode::ServerTimer` enables a daily timer (randomised by two hours, persistent); `ClientDriven` leaves the timer off. The client's Check for update and Update now download and verify the release locally and push it (`published_release_sha256`, `installed_package`, `push_update`, script mode `local`), which also serves servers that cannot reach GitHub (as in the recorded IPv6-only test host). A lock (`/run/doubleslash-update.lock`) keeps a timer run and a push from overlapping, and a rolled-back build is deleted. The probe records whether github.com:443 is reachable, and the server-timer mode is refused when it is not. Restart and rollback clear systemd start limits. Failure to list units aborts before promotion. Client-pushed updates refresh the updater script; the client also refreshes it when the binary is current. Explicit Start clears the failed/start-limit state for its exact instance. Linux regression tests run with `python3 -m unittest discover -s tests -p test_autoupdate.py -v` using fake systemd and no root or network. Data directories are never touched. The updater is reached only through the library (the guided client flow); the CLI and TUI do not install it.
- No Ed25519 verification against DoubleSlash `releases_manifest.json`.
- `version = "local"` skips download; operator must set `defaults.binary_path`
  and supply its adjacent `.licenses/` directory. `build-deploy` generates that
  directory using Node and cargo-about 0.8.4 before deployment.
- Windows `.zip` artifacts are rejected at extract time.

`identity.json` and other persistent state are never regenerated by install/config-push (manifest upload only touches `supernode.toml`).

---

## 11. Security considerations

- **SSH host-key verification** enabled for embedded backend (`known_hosts`, accept-new); OpenSSH uses system `known_hosts`. A `SessionAuth` transport instead requires the one pinned key.
- **SSH lockdown** (`ssh_access.rs`) writes `/etc/ssh/sshd_config.d/10-doubleslash.conf` (password and keyboard-interactive login off, root key-only). It needs a `KeyLoginVerified`, which only a successful key-only login produces; sshd validates the file before reload, a rejected file is removed, and the guided flow logs in with the key again afterwards. It refuses hosts whose `sshd_config` does not include `sshd_config.d`.
- **Host hardening** (`harden.rs`, Debian 11+/Ubuntu 20.04+ only): ufw default-deny with SSH allowed on the port sshd actually accepted the session on (`SSH_CONNECTION`) before ufw is enabled. Not `ufw limit`: the manager opens a connection per command, and `limit` locked the installer out mid-setup on a live host; unattended-upgrades with optional 04:00 reboot; optional fail2ban on the systemd journal. Packages wait up to 10 minutes for apt's lock. These are a baseline, not ongoing administration.
- **Secrets:** `SNM_SSH_PASSWORD[_<HOST>]` / `SNM_SSH_USER[_<HOST>]` via gitignored `secrets.local.ps1`; `secrets.toml` template for future access codes — not logged.
- **Least privilege:** dedicated service user created on install; `sudo`/`root` for unit installation.
- **Binary provenance:** SHA-256 sidecar verified on download; running binary SHA shown in status. Signed manifest verification not yet implemented.
- **Destructive actions:** TUI confirm dialogs for remove/uninstall/purge; CLI `--yes` to skip prompts.
- **No trust escalation into DoubleSlash:** manager never mints client identities or invites — only reads `reusable_invite.json` from the node data dir.
- **Cluster links:** supernode↔supernode QUIC authenticates peers by cert CN against the signed roster and requires Ed25519-signed cluster messages, so a spoofed identity cannot inject replication. The manager must firewall `cluster_addr` to member IPs only (§8) — it is a trusted, intra-cluster surface, not a public one.

---

## 12. Implementation status

| Area | State |
|---|---|
| Single + multi-instance Linux deploy | Done |
| Multi-host fleet | Done |
| TUI dashboard | Done (default entry) |
| Embedded + OpenSSH transport | Done |
| GitHub release fetch + sha256 | Done |
| `config-push` + SFU inline params | Done |
| Manager-generated `identity_file` runtime application | Gap — runtime always loads `identity.json` |
| ufw firewall tagging | Done |
| Binary identity in status/TUI | Done |
| Supernode clustering (opaque room/game frames, rosters, Space roots, peer trust, client failover) | Implemented; private allowed sets are not replicated |
| Manager cluster provisioning (roster render, identity collection, cluster port + firewall, cluster section preservation across redeploys) | Done |
| Updater with rollback: client push (`push_update`) or server timer | Push, no-op and forced-rollback verified live on Debian 12 (2026-10-27); timer mode not yet run live |
| Guided setup (`guided.rs`: probe, key install, hardening, install, updater, SSH lockdown, invite) | Verified live on IPv6-only Debian 12 (2026-10-27) with `client-key` and `client-key-only`; desktop UI in Settings › Network |
| `plan`; CLI `update` | Not started |
| rootless systemd | Stub only |
| Signed manifest verify | Not started |
| Audit log | Not started |
| macOS/Windows remote supervisors | Not started |
| Plugin keys / asset sync | Not started |

Open work and live-check criteria belong in the [backlog](../../backlog.md#host-a-supernode-from-the-client). The implementation table is descriptive, not a current test report. `identity_file`, CLI plan/update, rootless systemd and signed release verification remain gaps.

---

## 13. Operator quick reference (Windows)

```powershell
# Build
cargo build --release

# Launch TUI (loads password from secrets.local.ps1)
.\launch.ps1

# CLI examples
.\launch.ps1 status --host acdc --all
.\launch.ps1 config-push --host acdc --instance a
.\launch.ps1 invite --host acdc --instance b
.\launch.ps1 logs --host acdc --instance a -n 200
```

Compare `VERSION` column hashes after deploy — matching `@` suffix means the same binary bytes even when both pins read `nightly`.

---

## 13a. Testing real supernodes and clusters

The manager is the primary integration-testing tool for the DoubleSlash supernode. Use it to set up a live cluster, verify cluster state, and debug remotely without logging into VMs.

### Cluster bring-up

```powershell
# 1. Install all nodes (or build + deploy from source)
.\launch.ps1 install --host acdc --all         # download nightly
# or
.\launch.ps1 build-deploy --host acdc --all --source ..\doubleslash-supernode    # compile local source

# 2. Provision cluster — collect identity keys, push shared roster, restart
.\launch.ps1 cluster-sync

# 3. Inspect each roster, including self, and compare identities/addresses
.\launch.ps1 exec --host acdc --instance a "cat /var/lib/doubleslash/a/supernode.toml"
.\launch.ps1 status --host acdc --all
```

### Direct remote debugging via `exec`

`exec` runs an arbitrary shell command on the first matching instance over SSH and streams the output. Use it to inspect live state without an SSH session:

```powershell
# Read the live manifest
.\launch.ps1 exec --host acdc --instance a "cat /var/lib/doubleslash/a/supernode.toml"

# Check the web portal template is seeded
.\launch.ps1 exec --host acdc --instance a "head -5 /var/lib/doubleslash/a/web/index.html"

# Confirm identity
.\launch.ps1 exec --host acdc --instance a "cat /var/lib/doubleslash/a/identity.json | python3 -c 'import sys,json; d=json.load(sys.stdin); print(d[\"public_key\"][:20])'"

# Tail recent logs
.\launch.ps1 logs --host acdc --instance a -n 100

# Check systemd unit status
.\launch.ps1 exec --host acdc --instance a "systemctl status doubleslash-supernode@a --no-pager"
```

### Workflow: redeploy without losing cluster config

`install`, `config-push` and `build-deploy` use the roster resolved from inventory membership and the local cluster cache. A missing roster refuses an accidental cluster removal unless `--allow-decluster` is explicit. `cluster-sync` collects fresh identities and rebuilds that cache. Keep inventory/cache together; arbitrary remote edits are not imported automatically. Redeploy sequence:

```powershell
# Build and redeploy — cluster section is preserved, service restarted
.\launch.ps1 build-deploy --host acdc --all --source ..\doubleslash-supernode

# Spot-check cluster config survived
.\launch.ps1 exec --host acdc --instance a "grep cluster_id /var/lib/doubleslash/a/supernode.toml"
```

If a manifest somehow loses the cluster section (e.g. manual edit), just re-run `cluster-sync` to restore it.

### Fetch invite for client testing

```powershell
.\launch.ps1 invite --host acdc --instance a
```

Prints the reusable invite URL. Paste the invite into the DoubleSlash client to join the cluster via node a; the client will receive the full cluster roster in `SUPERNODE_INFO` and can fail over to b or c automatically.

---

## 14. Open questions

- Should auto-allocated ports be written back to `inventory.toml` or a sidecar lock file?
- Should `update` replace `install` for binary-only changes, or remain separate?
- macOS as a remote target (launchd) — needed?
- Firewall: keep ufw-only, or add firewalld/cloud SG reporting?
- Long-running reconciliation daemon vs strict invocation-based CLI?
