# Atrium

**A mesh console for owning computers and sharing scoped access to them.**

Atrium is a single Rust binary with two subcommands:

- `atrium node` — the API-only node agent for one machine running Incus (no web UI, no user/guest knowledge).
- `atrium hub` — the mesh control plane and bundled web portal: owner/guest accounts, invites, permissions, quotas, node registry, bandwidth budgets, and WebSocket console proxy.

Browsers only talk to the hub. Nodes are reached by the hub over HTTP/WebSocket using per-node tokens. Workloads (Syncthing, restic, Garage, game servers, etc.) live inside guest instances, not in the platform.

See [`vision.md`](./vision.md) for the full model and scope guardrails.

## Repository layout

```text
atrium/
├── Cargo.toml
├── src/
│   ├── main.rs        # `atrium hub` / `atrium node` CLI
│   ├── hub.rs         # control plane, SQLite, auth, invites, quotas, console proxy
│   ├── node.rs        # Incus node agent API + PTY/console WebSocket
│   ├── images.rs      # shared image catalog
│   └── rates.rs       # bandwidth parsing/formatting
├── assets/static/     # embedded web UI (vanilla JS + vendored xterm.js)
├── install.sh         # downloads release binary, writes systemd units, starts services
├── .github/workflows/release.yml  # builds x86_64 + aarch64 release tarballs
├── vision.md
└── README.md
```

## Install on a server (from GitHub releases)

Prerequisites: Linux with systemd; Python is no longer required. If Incus is missing on the node machine, `install.sh` installs it automatically on Debian/Ubuntu (apt), Arch (pacman), and Fedora (dnf), adds the root subordinate UID/GID range, initializes a default storage pool + `incusbr0`, and allows `incusbr0` through UFW if UFW is active.

```bash
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sudo bash
```

or clone and run:

```bash
git clone https://github.com/7e6i/atrium.git
cd atrium
sudo ./install.sh
```

The installer asks whether this machine should run **Hub + node**, **Hub only**, or **Node only** (read from `/dev/tty`, so `curl | sudo bash` works interactively). In non-interactive environments it refuses to guess and requires one of `--both`, `--hub-only`, or `--node-only`.

The installer:

- re-runs itself with `sudo`
- downloads `atrium-linux-x86_64.tar.gz` or `atrium-linux-aarch64.tar.gz` from the latest GitHub Release and verifies its `.sha256`
- installs `/usr/local/bin/atrium`
- creates the `atrium` system user and `/var/lib/atrium`
- installs and starts two systemd services:
  - `atrium-hub.service` → `atrium hub --host 0.0.0.0 --port 7361 --db /var/lib/atrium/atrium.db`
  - `atrium-node.service` → `atrium node --config /etc/atrium/node.json` (when Incus is present)
- installs and initializes Incus when missing (unless `--skip-incus` or `--hub-only`), adds `incus-admin` group membership for the invoking user, and opens UFW for `incusbr0` if UFW is active
- creates `/etc/atrium/node.json` on first node start and prints its token

Useful installer options:

```bash
sudo ./install.sh --both              # hub + node (skip the prompt)
sudo ./install.sh --hub-only          # hub only, no Incus needed
sudo ./install.sh --node-only         # node agent only
sudo ./install.sh --skip-incus        # do not install Incus automatically
sudo ./install.sh --bind 0.0.0.0 --port 7361
sudo ATRIUM_VERSION=v0.3.0 ./install.sh
sudo ATRIUM_BINARY=target/release/atrium ./install.sh   # install a local build
sudo ./install.sh --uninstall
```

After install, open `http://<server-ip>:7361`, create the mesh owner account, then go to **Nodes → Add a node** and enter:

- URL: `http://127.0.0.1:7360`
- Token: printed by the installer (or in `/etc/atrium/node.json`)

> **Security:** binding to `0.0.0.0` serves plain HTTP. Use it on a trusted LAN/Tailscale, or put Caddy/Cloudflare Tunnel/TLS in front. Never expose the node agent port `7360` to guests or the public internet.

## Build from source

Requires Rust (stable) and a C compiler (for bundled SQLite).

```bash
cargo build --release
./target/release/atrium --help

# hub
./target/release/atrium hub --host 0.0.0.0 --port 7361 --db ./atrium.db

# node (must access the Incus socket; e.g. incus-admin group or root)
./target/release/atrium node --config ./node.json --listen 127.0.0.1:7360
```

`atrium node` creates the config file with a random token on first run and prints the token. `atrium hub` creates the SQLite schema on first run.

### Manual local dev

```bash
mkdir -p /tmp/atrium-dev
./target/release/atrium node --config /tmp/atrium-dev/node.json --listen 127.0.0.1:7360 &
./target/release/atrium hub --host 0.0.0.0 --port 7361 --db /tmp/atrium-dev/atrium.db &
```

## CLI

```text
atrium hub  [--host 127.0.0.1] [--port 7361] [--db atrium.db]
atrium node [--config node.json] [--listen 127.0.0.1:7360]
```

## Release workflow

`.github/workflows/release.yml` runs on tags matching `v*` (and manually via workflow_dispatch):

- builds release binaries with `cross` for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`
- packages `atrium-linux-x86_64.tar.gz` and `atrium-linux-aarch64.tar.gz`
- generates `.sha256` files
- publishes them to the GitHub Release
- `install.sh` points at `https://github.com/7e6i/atrium/releases/latest/download/atrium-linux-<arch>.tar.gz`

To cut a release:

```bash
git tag v0.3.0
git push origin v0.3.0
```

## Implemented basics

- One mesh per hub: owner/admin + guest accounts, cookie sessions, PBKDF2-SHA256 hashes
- Invite links with expiry and permission templates: containers/VMs, max instances, per-instance and total CPU/RAM/disk quotas, bandwidth caps, console/snapshot permissions, allowed nodes
- Nodes: owner registers URL + token + zone + upload/download budgets; online status, host/Incus info; edit/remove; adopts pre-existing node instances
- Instances: create containers/VMs (Debian/Ubuntu/Alpine), start/stop/restart/freeze/unfreeze/delete, snapshots create/list/restore/delete, per-instance ingress/egress limits, node bandwidth budget enforcement
- Console: hub proxies WebSocket to the node; containers get a bash/sh shell, VMs get the serial console; xterm.js is embedded in the binary
- Owner UI tabs: Instances, Nodes, Guests; guest view is scoped to own instances and permissions

## Scope boundaries (v1)

Intentionally not built yet: global accounts across meshes, cross-mesh federation, guest node registration, built-in sync/backup workloads, instance HA/live migration, HA hub, OIDC/passkeys/password-change UI, and outbound-only enrollment codes (node registration is owner-pasted URL + token).
