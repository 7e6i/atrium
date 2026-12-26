# Atrium — a distributed family data mesh

Atrium is a self-hostable data mesh for family and personal machines: one
plaintext working copy on each node, backed by encrypted, deduplicated
snapshots spread across your own storage nodes.

One binary runs one **node** per machine with every role built in: storage,
rqlite voter, coordinator, control plane (management API), and an optional
entrypoint. The Vue web portal is embedded and served only by the **client**
component; server components never decrypt files or serve HTML.
Metadata lives in **rqlite** (Raft-replicated SQLite); snapshots live in
**restic-format repositories** managed by `rustic_core`.

## Quick start

**Linux / macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sh
```

The script installs the binary into `/usr/local/bin` and then prompts for sudo
to run `atrium setup` (components + system services). If sudo is cancelled,
finish later with:

```bash
sudo /usr/local/bin/atrium setup
```

**Windows** (PowerShell; no Administrator required for the binary stage)

```powershell
irm https://raw.githubusercontent.com/7e6i/atrium/main/install.ps1 | iex
```

The script stages `atrium.exe` under `%LOCALAPPDATA%\atrium\bin` and requests
UAC elevation to run `atrium.exe setup`. If elevation is cancelled, finish
later from an elevated PowerShell:

```powershell
& "$env:LOCALAPPDATA\atrium\bin\atrium.exe" setup
```

On Linux, `sudo /usr/local/bin/atrium setup` offers independent components:

- **Client** (default on) — local data key, client-side encryption/decryption,
  sync and local UI on `http://127.0.0.1:7360`.
- **GUI** (default on with client) — installs the Tauri desktop app/launcher;
  can also be enabled independently with `atrium components enable gui`.
- **Storage** (default on) — encrypted blob storage sharing space with the mesh.
  No volume or capacity is assumed during setup; after claiming the server,
  allocate one explicitly with `sudo atrium storage volume add <path> <size>`.
- **Server** (default off) — control plane/coordination and rqlite
  (`atrium-rqlited.service` + `atrium-server.service`). Setup presets or
  `--components server,storage` select them; first server bootstraps a mesh,
  additional servers require a per-admin enrollment token from the Server tab
  or `atrium admin enrollment create`.

The install scripts stage the binary without privileges, then prompt for
sudo/UAC to install the system binary and run setup. The explicit
`sudo /usr/local/bin/atrium setup` step (or elevated `atrium.exe setup` on
Windows) writes component configs as you via `SUDO_USER` and installs system
services: systemd units on Linux, LaunchDaemons on macOS, and the
`AtriumNode` Windows service. Component commands that manage
services (`sudo atrium components enable|disable|restart ...`, or elevated on
Windows) also require elevation and fail cleanly without changing files when
run without it. The selection is persisted in
`~/.config/atrium/components.json` (`%ProgramData%\atrium\components.json` on
Windows). Add or remove components later:

```bash
atrium components status
sudo atrium components enable client --server http://<mesh> --volume ~/Atrium
sudo atrium components enable storage --coordinator http://<mesh> --volume /srv/atrium=500G
sudo atrium components enable server --bootstrap
sudo atrium components disable client
```

See [`docs/components.md`](docs/components.md) for what each component does and recommended machine layouts, and [`docs/config.md`](docs/config.md) for config file locations, defaults, ports, and capacity/usage terminology.

Running `client`, `storage` and `server` components report status heartbeats to the control plane; the GUI **Components** tab lists their health, channel/version, volumes and lets admins restart or update them. The GUI always loads a client UI; it can switch between saved local/remote client connections in **Preferences → Connections**. Server administration is done through the GUI (via a client) or the `atrium admin` CLI.

macOS uses the same `install.sh` as Linux; it installs the macOS universal
binary into `/usr/local/bin` and runs `sudo /usr/local/bin/atrium setup` for
LaunchDaemons. Windows uses `install.ps1` and prompts UAC for `atrium.exe
setup`.

Releases roll from `main`: every push publishes a tagged dev release (`dev-latest`) with one generic asset per platform; the **Promote Release** workflow just marks a chosen tag as latest stable without copying or rebuilding. There is one installed `atrium` binary and one component set. `sudo atrium upgrade` updates the core binary and, when installed, the desktop GUI app, then restarts local services; `--enable-dev` / `--disable-dev` switch the saved channel preference and `--channel stable|dev` overrides it for one run. The GUI version chip in the navbar turns yellow with an up arrow when an update is available; clicking it opens the update dialog (current, Stable and, when enabled, Dev versions) and runs the same updater through the OS native authorization dialog. The **Pre-release updates** preference is stored in the device configuration (`preferences.json`) so the CLI and GUI agree. See `docs/config.md`.


Non-interactive setup accepts `sudo atrium setup --preset server|client|custom`
(or `--components client,storage,...`) and `--yes`; see `atrium setup --help`.

The installer and `atrium components` also support the zero-trust client/server
architecture: keys/encryption stay on clients, servers route and store
ciphertext only. See [`docs/zero-trust.md`](docs/zero-trust.md). 

Windows installs the same components: interactive installs prompt for
**Client** (default yes), **Storage** (default yes) and **Server** (default no,
advanced/admin), or pass `ATRIUM_COMPONENTS=client,storage` / `-Components`.
The installer downloads `atrium.exe` (and `rqlited.exe` only when the server
component is selected), configures the chosen components under
`%ProgramData%\atrium\`, and registers the `AtriumNode` Windows service (runs
as SYSTEM at boot). The service supervisor reads
`%ProgramData%\atrium\components.json` and starts/stops only enabled
components, so `atrium.exe components enable|disable client|storage|server`
works later without reinstalling. Client UI: <http://localhost:7360>. Server
components expose only the control-plane API on port 7361 (no web UI); manage
them with the client GUI or `atrium admin ...`.

To add another server to an existing mesh, run the installer there and join it
with the mesh URL and per-admin enrollment token from the **Add server** dialog
in the Server tab (or pass them explicitly):

```bash
sudo /usr/local/bin/atrium setup --yes --preset server \
  --mesh-url http://<mesh-host>:7361 --join-token <enrollment-token>
```

### Upgrade or reset a test mesh

```bash
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | ATRIUM_UPGRADE=1 sh
sudo atrium components restart
sudo atrium upgrade       # --enable-dev / --disable-dev to switch release channel
atrium --version          # CalVer, e.g. 2026.12.23.57

# Delete all rqlite mesh metadata so first-run setup can be tested again:
ATRIUM_RQLITE_URL=http://127.0.0.1:4001 atrium mesh reset --yes --local
```

### Test locally from source

```bash
git clone https://github.com/7e6i/atrium.git
cd atrium
cargo build --workspace
(cd local-app/web && npm install && npm run build)

rqlited -node-id node-1 -http-addr 127.0.0.1:4001 -raft-addr 127.0.0.1:4002 ./data/rqlite &
ATRIUM_RQLITE_URL=http://127.0.0.1:4001 ./target/debug/atrium control --bind 127.0.0.1:7361
```

More testing/install/upgrade details: [`docs/testing.md`](docs/testing.md).

## Roles in the single binary

- **`atrium storage volume list|add|remove`** — manage explicit storage
  volumes after install.
- **`atrium admin bootstrap|invite|user|enrollment`** — headless server control:
  create the first admin/mesh, manage invites, user roles and server
  enrollment tokens without a GUI.
- **`atrium setup`** — choose and configure components (client, storage,
  server, GUI) and install system services. The server preset bootstraps the
  first server; pass `--mesh-url` and a per-admin enrollment token via
  `--join-token` to join an existing mesh as an additional server (non-voting
  rqlite replica by default).
- **`atrium node`** — storage capability. Serves restic repositories over the
  restic REST protocol, with per-volume hard capacity limits.
- **`atrium coord`** — coordinator capability: node registry/health, repository
  catalog, object placement, repair, prune leases.
- **`atrium control`** — control plane (management API, no web UI): users,
  sessions, nodes, desired config, mesh config, enrollment tokens,
  usage/capacity, installers, node directory, ingress.
- **`atrium mesh status|reset`** — local mesh metadata helpers.
- **`atrium edge`** — the optional entrypoint: a routing-only load balancer in
  front of the control plane and coordinator, in-process on each node. It
  health-checks backends discovered from rqlite.
- **`atrium upgrade`** — replace this binary and the installed desktop GUI app
  with the release for the configured channel. `--enable-dev` /
  `--disable-dev` toggle pre-release (`dev-latest`) updates; the GUI has a
  matching **Notify me of pre-releases** preference saved in device config.

The Vue + TypeScript frontend in `local-app/web/` builds to
`local-app/server/static` and is embedded in the **client** crate at compile
time. Server and node binaries do not embed or serve it.

Everything compiles on Linux, macOS, and Windows. This is an **alpha**: expect
breaking changes without migrations.

## How storage works

```
node (Atrium roots, plaintext)
  └─ snapshot on change ──> rustic_core repository
                                │
                      atrium-backend::fleet
             write N nodes · record placement · read any · repair
                                │
             ┌──────────────────┼──────────────────┐
           node A             node B             node C
                                │
rqlite: users/nodes · node registry + locations · repos
        · repo_objects (placement) · prune leases
```

- **One repository per owner.** Repository password is derived from the
  owner's data key; nodes only ever see ciphertext.
- **Nodes store files by name** (`config`, `data/<xx>/<id>`, `index/…`,
  `snapshots/…`, `keys/…`, `locks/…`) and reject any upload whose content does
  not hash to its name.
- **Placement**: every object is written to `--replication` nodes (default 2),
  preferring distinct locations. Reads try recorded holders first, then any
  online node.
- **Repair** verifies recorded holders, drops copies that vanished, and copies
  from a live replica until the replication factor is met.
- **Escape hatch**: the format is restic's. `restic -r
  rest:http://node:7363/repos/<owner>/ snapshots` works.

Ports: `7361` control-plane API, `7362` coordinator, `7363` storage, `7360` client UI,
`4001`/`4002` rqlite HTTP/Raft.

## Atrium roots, ignore rules and capacity

- **Atrium roots**: in the client UI add folders whose contents become part of
  your logical Atrium. Everything inside a root is snapshotted; a second root
  can live on another drive.
- **Ignore patterns** per root, seeded with common noise/secrets: `.git`,
  `node_modules`, `venv`, `.venv`, `__pycache__`, `*.pyc`, `.cache`, `tmp`,
  `temp`, `*.tmp`, `*.log`, `.env`, `.env.*`, `*.env`, `.DS_Store`, `Thumbs.db`.
- **Residency**: `local` paths are excluded from snapshots; everything else is
  backed up.
- **Capacity allowance**: `pool capacity / user count`, hard, no borrowing and
  no eviction. When an owner's usage reaches their allowance, their nodes pause
  backups with a clear message. Use capacity/usage terminology, not "quota".
- **Repair** is manual for now: `POST /api/repos/<owner>/repair` on the
  coordinator (retention/repair scheduling is next).
- **Updates**: upgrades are manual. The Nodes tab shows each node's version,
  flags outdated builds, and offers per-node and bulk Upgrade actions.

## Development

```bash
cargo test --workspace          # Rust: engine, node protocol, coordinator, control plane
(cd local-app/web && npm run typecheck && npm test && npm run build)
python3 -m venv .venv && .venv/bin/pip install -r tests/requirements.txt
.venv/bin/python -m pytest tests -q     # real processes + rqlited
```

The node protocol tests also run the real `restic` and `rustic` binaries when
they are on `PATH`; CI installs both pinned versions.

### Layout

- `crates/atrium-backend` — pinned `rustic_core` wrapper + fleet backend
- `crates/atrium-node` — storage node (restic REST protocol)
- `crates/atrium-coord` — placement, repair, leases
- `crates/atrium-control` — control plane API (no UI, no crypto)
- `crates/atrium-client` — client sync/crypto + the only embedded web UI
- `crates/atrium-node` — server node runtime (no crypto, no UI)
- `crates/atrium-core` — shared metadata records (no crypto)
- `crates/atrium-crypto` — client-side encryption/key primitives (client and backend tooling only)
- `crates/atrium-server`, `crates/atrium` — shared server helpers and the CLI

## Documentation

- [`docs/onboarding.md`](docs/onboarding.md) — client-first setup, admin invites, Server tab permissions
- [`docs/components.md`](docs/components.md) — component roles and layouts
- [`docs/config.md`](docs/config.md) — config files, defaults, ports, capacity/usage
- [`docs/snapshots.md`](docs/snapshots.md) — repositories, snapshots, retention
- [`docs/encryption.md`](docs/encryption.md) — threat model and key handling
- [`docs/mesh.md`](docs/mesh.md) — unified-node design, bootstrap, join, ingress
- [`docs/map.md`](docs/map.md) — Map page, ZIP geocoding and node latency probes
- [`docs/rustic-plan.md`](docs/rustic-plan.md) — the switch to rustic, phase by phase
- [`docs/glossary.md`](docs/glossary.md) — canonical vocabulary
- [`docs/testing.md`](docs/testing.md) — local and installer test flows

## What's missing

- Restore to a chosen folder from the client UI (browsing and file download
  work; clients already pull files that are missing locally).
- Conflict copies for divergent edits on two nodes.
- Device pairing/QR key transfer (keys stay on clients; use `atrium client key backup|restore` for now).
- Automatic repair scheduling (repair is an explicit coordinator call).
- Metadata is only partially hidden: file names are inside encrypted trees, but
  object sizes/timings and the owner-scoped repository id are visible.
