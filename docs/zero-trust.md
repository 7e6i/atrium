# Zero-trust client/server architecture

Atrium's social model stays the same: a small group of people who trust each
other share storage for free. The software no longer trusts each other's
devices with plaintext or keys.

> Trust the people, not the machines. Members are trusted to keep their
> machines running and not abuse the group; every device and server is still
> treated as potentially compromised for confidentiality and integrity.

## Roles

- **Server** (`atrium server`, or `atrium control` + `atrium coord` +
  `rqlited`): accounts, sessions, device/node registry, placement metadata,
  routing and repair. 1 server is the simple setup; 3 rqlite voters give HA.
  It never unwraps, stores or delivers the data key and never decrypts files.
- **Storage** (`atrium node`): dumb encrypted blob store (restic repository
  files). Holds ciphertext only. May run on the same machine as a server.
- **Client** (`atrium client`): installed on people's devices. Holds the
  per-user data key locally (mode-0600 key file; optionally wrapped in an
  encrypted vault), builds/reads snapshots client-side, syncs personal
  volumes, keeps an encrypted local tree cache, and serves the Vue UI and a
  local file API on `127.0.0.1:7360` (which the Tauri desktop shell loads).

## Login and data flow

1. The client signs in to the server's control plane for API authorization.
   The server verifies the account password and returns a session cookie only.
2. The client unlocks its local data key (from its key file, OS keychain in
   the future, or the encrypted vault backup fetched from the server and
   unwrapped locally with a vault passphrase that never leaves the device).
3. The server issues placement/routing decisions. The client reads/writes
   encrypted restic objects to storage nodes via the coordinator, and
   encrypts/decrypts snapshots locally with a repository password derived
   from its data key.
4. The browser/Tauri UI talks only to the local client at
   `http://127.0.0.1:7360`. File browsing, downloads and uploads are handled
   and decrypted locally by the client; non-file endpoints (auth, mesh,
   admin, nodes, map) are proxied to the server.

What a compromised server/storage node sees: account metadata, placement,
sizes, timings, IPs and ciphertext — not file names or contents. What it can
still do: deny service, withhold replicas, serve stale valid snapshots
(availability/freshness is protected by replication, repair and clients
keeping the latest snapshot state, not by confidentiality).

## Implemented in this repository

- **Control plane zero-trust mode** (`crates/atrium-control`):
  - `ATRIUM_ZERO_TRUST` defaults to enabled for `atrium server` and
    `atrium control`.
  - In zero-trust mode setup/login/create-user/OIDC/password-change never
    unwrap or create a data key, never set the `atrium_key` cookie and never
    queue `node_key_push`.
  - `/api/keys` reports `zero_trust: true`, `/api/keys/node-key` is 403, and
    server-side repository browsing/upload endpoints return 403 (clients do
    crypto).
  - `GET/PUT /api/client/vault` stores an opaque client-encrypted key vault
    blob per user; `GET /api/client/config` returns routing hints.
- **Client** (`crates/atrium-client`, exposed as `atrium client ...`):
  - `init` writes `~/.config/atrium/client.json` and a 0600 key file;
    `--import-key PATH` imports an existing key file when needed.
  - `key show|backup|restore|export|import`: vault backup wraps the key with
    PBKDF2 + AES-GCM locally and uploads only the ciphertext; restore unwraps
    locally with the vault passphrase.
  - `run` starts the background sync loop and the local UI/file API on
    `127.0.0.1:7360`; only loopback Host headers are accepted.
  - `sync`, `ls`, `cat`, `upload`, `snapshots`, `restore`, `status` perform
    client-side crypto directly via `atrium-backend` (`FleetConfig`).
  - Local tree cache is encrypted with the data key at
    `~/.cache/atrium/client/tree-cache.enc`.
  - Local UI compatibility: the existing Vue explorer endpoints
    (`/api/repos/<owner>/tree`, `/tree/all`, `/tree/file`, `/tree/upload`,
    `/snapshots`, snapshot `ls`/`file`) are served locally with decrypted
    results; other `/api/*` calls and static assets are proxied/served so the
    same Vue UI + Tauri shell work unchanged.
- **Server role command:** `atrium server --config <node.json> ...` runs the
  in-process control plane + coordinator (+ storage child) with
  `ATRIUM_ZERO_TRUST=1` and `ATRIUM_SERVER_ROLE=1`; personal file sync is
  skipped.
- **Desktop shell:** `local-app/src-tauri` already points its webview at
  `http://127.0.0.1:7360`, so running `atrium client run` gives the native
  app the zero-trust client UI.

## Deployment sketch

Single server + storage (same machine) and clients:

```bash
# Server: rqlite (use 3 voters across machines for HA) + coordinator + zero-trust control
rqlited -node-id server -http-addr 0.0.0.0:4001 -raft-addr 0.0.0.0:4002 data/rqlite
atrium coord --bind 0.0.0.0:7362 --rqlite-url http://127.0.0.1:4001 --replication 2
atrium control --bind 0.0.0.0:7361 --rqlite-url http://127.0.0.1:4001 \
  --coordinator http://127.0.0.1:7362 --control-url http://mesh.example.com
atrium node --id server-storage --bind 0.0.0.0:7363 --volume /srv/atrium=1500000000000
# register storage node with coordinator
curl -X POST http://127.0.0.1:7362/api/storage/nodes -H 'Content-Type: application/json' \
  -d '{"id":"server-storage","url":"http://100.64.0.10:7363","location":"home"}'
```

Alternatively `atrium server --config ~/.config/atrium/node.json run --listen 0.0.0.0:7361 --coord-listen 0.0.0.0:7362 --edge-bind 0.0.0.0:80`
runs control + coordinator + storage in one process with zero-trust mode
(requires rqlited, as before).

```bash
# First client device (on the machine that already has node-key.json)
atrium client init --server http://mesh.example.com --owner test-user \
  --device-id laptop --volume ~/Atrium \
  --import-key ~/.config/atrium/node-key.json
ATRIUM_VAULT_PASSPHRASE=... atrium client key backup   # prompts for server login password
atrium client run        # local UI + sync on http://127.0.0.1:7360

# New client device
atrium client init --server http://mesh.example.com --owner test-user \
  --device-id desktop --volume ~/Atrium
ATRIUM_VAULT_PASSPHRASE=... atrium client key restore
atrium client run
```

## Component installer

`atrium components` and `install.sh` manage independent components persisted
in `~/.config/atrium/components.json`:

| Component | Default | Ports | Service | Config |
|---|---|---|---|---|
| client | on | 7360 | `atrium-client.service` (`atrium client run`) | `~/.config/atrium/client.json` + key |
| storage | on | 7363 | `atrium-storage.service` (`atrium storage run`) | `~/.config/atrium/storage.json` |
| server | off (explicit) | 7361/7362, rqlite 4001/4002 | `atrium-rqlited.service` + `atrium-server.service` | `~/.config/atrium/node.json` |
| client-dev | off | 7460 | `atrium-client-dev.service` | `~/.config/atrium/client-dev.json` + dev key |
| storage-dev | off | 7463 | `atrium-storage-dev.service` | `~/.config/atrium/storage-dev.json` |
| server-dev | off | 7461/7462, rqlite 4401/4402 | `atrium-rqlited-dev.service` + `atrium-server-dev.service` | `~/.config/atrium/node-dev.json` |
| gui | installer default with client | n/a | application launcher (no service) | `~/.local/bin/atrium-gui`, `.desktop` entry |

Development components use the same binary and installer but isolated ports
(+100), config/key files, rqlite data (`rqlite-dev`), defaults
(`~/Atrium-dev`, `~/atrium-data-dev`, edge `127.0.0.1:8080`) and systemd/launchd
units. Enable them interactively at install (`--dev` / ATRIUM_COMPONENTS
including `*-dev`), or later with e.g.
`atrium components enable client-dev --server http://127.0.0.1:7461`.
They can run alongside the production components on the same machine.

- The Linux installer prompts for component selection on fresh interactive
  installs; non-interactive defaults are `client,storage`, with
  `ATRIUM_COMPONENTS` / `--components` and `--client/--no-client`,
  `--storage/--no-storage`, `--server/--no-server` overrides.
- Existing component selections are preserved on reinstall/upgrade.
- `atrium components status|current|enable|disable|restart` adds or removes a
  component later without reinstalling; disabling stops/removes its unit and
  keeps config/data.
- `atrium components enable server` requires an explicit `--bootstrap` (first
  server), `--server URL --join-token ENROLLMENT_TOKEN` (join an existing
  mesh), or an
  existing config; server+storage can be colocated as
  separate services. Storage runs `atrium storage run` which registers its
  encrypted blob volume with the coordinator.
- Client default local UI port is `127.0.0.1:7360` so server+client can share
  a machine without colliding with control (7361), coordinator (7362) or
  storage (7363).
- macOS: the same `install.sh` installs the universal binary, then
  `sudo /usr/local/bin/atrium setup` configures components and launchd
  LaunchDaemons in `/Library/LaunchDaemons/net.atrium.*.plist` running as the
  invoking user at boot (server needs `rqlited` on PATH). Tauri macOS app build
  via `scripts/build-macos.sh`.
- Windows (`install.ps1`): prompts for Client/Storage/Server and optional dev
  components (defaults on/on/off, or `ATRIUM_COMPONENTS` / `-Components`), writes component configs
  under `%ProgramData%\atrium\` using `atrium components enable ...`, and
  generates `service.json` child specs tagged by component. The `AtriumNode`
  Windows service reads `components.json` on each supervisor tick and starts,
  stops or restarts only the enabled component processes, so later
  `atrium components enable|disable ...` changes take effect without
  reinstalling the service. rqlite is downloaded only when Server is selected.
- Running `client`, `storage` and `server` services send a heartbeat every 15s
  to the mesh control plane (`/api/components/heartbeat`) with host, owner,
  channel, version and role status (sync state, configured volumes, listen and
  coordinator/control URLs). The GUI **Components** tab reads
  `/api/components`; admins can queue **Restart** (exit so the service
  manager restarts the component) or **Update** (run `atrium upgrade
  --no-restart`, then exit to load the new binary). Commands are delivered on
  the component's next heartbeat. Non-admin users only see their own (or
  unowned) components.

## Release channels and the dev binary

- `main` is the only development line and every push publishes a tagged
  **dev** release (`vYYYY.MM.DD.NNN`) plus the rolling `dev-latest` release;
  both are marked non-Latest (not stable) so production does not pick them up.
  Releases contain generic artifacts with no channel suffix:
  `atrium-linux-x86_64`, `atrium.exe`, `atrium-gui-linux-x86_64`,
  `atrium-gui-windows-x86_64.exe`, and `atrium-android.apk`; the release
  channel determines whether an installer treats them as dev or stable.
  macOS code (binary, launchd setup, Tauri app) is kept and can be built
  locally with `scripts/build-macos.sh`; the Release workflow does not publish
  macOS artifacts.
- Production promotion is manual: run the **Promote Release** workflow with a
  tag. It simply marks that existing tag as Latest — GitHub's
  `releases/latest/download/...` now serves those exact bytes; nothing is
  copied or rebuilt. Production never receives an unpromoted main build.
- Two binaries share the same source:
  - `/usr/local/bin/atrium` — stable channel (GitHub `releases/latest`), used by
    production components (`client`, `storage`, `server`).
  - `/usr/local/bin/atrium-dev` — dev channel (`dev-latest` dev release), used by
    `client-dev`, `storage-dev`, `server-dev` components.
- `atrium components enable *-dev ...` resolves/records `atrium-dev` in the
  dev service units (set `ATRIUM_DEV_BIN` or run `atrium-dev components ...`
  explicitly); production components always use `atrium`.
- `sudo atrium upgrade` updates stable `atrium`; run `sudo atrium-dev upgrade`
  (or `sudo atrium upgrade --channel dev` from the dev binary) to update dev
  only. The dev channel refuses to overwrite the production binary.
- Installers download `atrium-dev` from `dev-latest` when dev components are
  selected (`ATRIUM_DEV_BINARY` / `ATRIUM_DEV_BINARY_URL` overrides; local
  source builds copy the built binary beside `atrium`).

## Implementation status / next steps

Already done: zero-trust control mode, opaque vault API, client crate with
client-side crypto/sync/API/UI, Tauri-compatible local server, component
registry + Linux and Windows component installers (`install.sh`,
`install.ps1`), `atrium storage` component daemon, component-aware Windows
service supervisor, tests.

Still to do:
1. Use OS keychain (Keychain / DPAPI / Secret Service) instead of the 0600
   key file, plus device pairing/QR key transfer.
2. Client-side live manifests and explorer node columns (local API currently
   exposes the client device as the node column).
3. Coordinator/control API authentication for clients (currently tailnet/LAN
   trust plus server session for vault; storage data is already ciphertext).
4. Mobile/Tauri client packaging and background sync limits.
