# Atrium

**A mesh console for owning computers and sharing scoped access to them.**

Atrium is a small, legible control plane built around three ideas:

- **Nodes** are machines running Incus plus the Atrium node agent.
- **A mesh** is one admin’s collection of nodes with its own portal and policies.
- **Guests** are external accounts invited to a mesh with explicit permissions and quotas.

Guests provision system containers or VMs, open browser consoles, and install whatever they want inside. They never manage the admin’s nodes, networking, or other guests. Workloads like Syncthing, restic, or Garage live inside instances, not in the platform.

See [`vision.md`](./vision.md) for the full vocabulary, scope guardrails, and roadmap.

---

## Repository layout

```text
atrium/
├── app/                  # Mesh hub: control plane API + web portal
│   ├── server.py         # Python stdlib HTTP server, SQLite, auth, invites, quotas, console proxy
│   ├── run.sh
│   ├── static/           # Web UI (vanilla JS + xterm.js vendored locally)
│   └── data/             # Runtime SQLite DB (gitignored)
├── node/                 # Node agent: API-only, Incus driver
│   ├── agent.py          # Python stdlib HTTP/WebSocket API
│   ├── run.sh
│   └── node.json         # Runtime config + token (gitignored)
├── common/               # Shared constants/helpers (images, bandwidth parsing)
├── vision.md
└── README.md
```

### Why `node/` and `app/` in one repo?

Both pieces share the same vocabulary, image catalog, and deployment lifecycle, so one repo with two top-level folders is the simplest fit. They stay cleanly separated at runtime:

- **`node/`** is the node agent. It has **no web UI** and knows nothing about users, guests, invites, or quotas. It exposes a token-protected API for one machine: host info, Incus instances, snapshots, bandwidth limits, and console streams. Bind it to localhost/Tailscale/private network.
- **`app/`** is the mesh hub. It owns the browser UI, login/sessions, owner/guest accounts, invites, permissions, quotas, node registry, bandwidth budgets, job tracking, and the WebSocket console proxy. It talks to node agents using per-node bearer tokens.
- **`common/`** has only shared pure constants/helpers (image catalog, rate parsing).

This means:

- Every node runs `node/` (same binary/process on every machine).
- Exactly one mesh runs `app/` (on a VPS, a home server, or one of the nodes).
- Browsers only talk to `app/`; they never need node tokens or direct node access.
- A node can be removed/replaced without touching the hub UI; the hub can be backed up by copying its SQLite DB.

---

## Requirements

- Linux with **Incus** installed and initialized
- Python 3.11+ (stdlib only — no pip packages required)
- `incus-admin` group membership for the user running the node agent (or use `node/run.sh`, which enters the group via `newgrp` if needed)
- Node URL reachable from the hub (e.g. `http://100.x.y.z:8790` over Tailscale, or `http://127.0.0.1:8790` when both run locally)

The existing single-node setup on this machine already has Incus initialized and the `incusbr0` bridge working.

---

## Run locally

### 1. Start the node agent

```bash
cd ~/Documents/atrium/node
./run.sh
```

On first run it creates `node/node.json` with:

```json
{
  "name": "your-hostname",
  "listen": "127.0.0.1:8790",
  "token": "<64-char hex token>",
  "zone": ""
}
```

The log prints the agent URL and config path. Leave it running. The token in `node/node.json` is what you paste into the hub when adding this node.

To run the agent on another machine, copy this repo (or at least `node/` and `common/`), install Incus, edit `node/node.json` to listen on the machine’s Tailscale/LAN address (e.g. `"listen": "100.x.y.z:8790"`), and start it there.

### 2. Start the mesh hub

```bash
cd ~/Documents/atrium/app
./run.sh
```

The hub listens on `http://127.0.0.1:8787` by default and creates `app/data/atrium.db` on first start.

Bind to another address/port from the CLI:

```bash
# Listen on all interfaces so you can reach the portal from another PC on your LAN/VPN
./run.sh --host 0.0.0.0 --port 8787

# Or use a custom database path
./run.sh --host 0.0.0.0 --port 8787 --db /var/lib/atrium/atrium.db
```

Environment overrides still work too (`ATRIUM_APP_HOST`, `ATRIUM_APP_PORT`, `ATRIUM_DB`); CLI flags take precedence.

> **Security:** binding to `0.0.0.0` serves plain HTTP. Use it only on a trusted LAN/Tailscale interface, or put Caddy / a TLS reverse proxy / Cloudflare Tunnel in front before exposing it beyond your private network. Do not expose the node agent (`node/`, port 8790) to guests or the public internet.

### Install on a server from GitHub

```bash
git clone https://github.com/7e6i/atrium.git
cd atrium

# Prerequisites: Linux + Incus initialized + Python 3.11+
# Start the node agent (creates node/node.json with a token)
cd node && ./run.sh &

# Start the hub bound to all interfaces
cd ../app && ./run.sh --host 0.0.0.0 --port 8787
```

Then open `http://<server-ip>:8787` from your PC. If the hub runs on a different machine from the node, make the node reachable to the hub by binding the node to a Tailscale/LAN address (`node/run.sh --listen 100.x.y.z:8790` or edit `node/node.json`).

There is no packaged installer or systemd unit generator yet; the commands above are the current install path.

### 3. Open the portal

Open <http://127.0.0.1:8787>.

1. **Create your mesh** on first run (mesh name, owner name/email/password). The first account is the owner/admin.
2. Go to **Nodes** and add the local node:
   - Node URL: `http://127.0.0.1:8790`
   - Node token: copy from `node/node.json`
   - Zone: e.g. `local`
   - Optional upload/download budgets
3. Go to **Guests**, create an invite, pick permissions and quotas, and copy the invite link.
4. Send the link to a guest. They open it, create their own account on this mesh, and land in the guest portal.
5. Guests create instances, manage them, open consoles, and use snapshots according to their grants.
6. The owner can suspend/activate/remove guests, revoke invites, adjust node budgets, and remove nodes.

---

## Current local state on this machine

The hub and node agent are running locally:

| Service | URL | Notes |
|---|---|---|
| Mesh hub | `http://127.0.0.1:8787` | SQLite DB at `app/data/atrium.db` |
| Node agent | `http://127.0.0.1:8790` | Config/token at `node/node.json` |

A demo mesh was created during testing:

- **Mesh:** `Atrium Home Lab`
- **Owner login:** `owner@atrium.local` / `atrium-owner-123` (local only; change by resetting the DB/creating a new owner if needed)
- **Node:** `roma-local` registered with `http://127.0.0.1:8790`, budgets 200 Mbps download / 200 Mbps upload
- Existing Incus instances `atrium-f9zg5` and `atrium-ztqjs` were adopted as owner instances. `atrium-f9zg5` kept its existing 100/100 Mbps limits.

To reset to a completely fresh mesh and node identity:

```bash
# stop the hub and node agent first
rm -rf app/data node/node.json
# then start node/run.sh and app/run.sh again
```

Logs: `app/app.log`, `node/node.log`.

---

## What is implemented (basics from `vision.md`)

### Mesh + owner + guests

- Single mesh per hub, created by `/setup` with one owner account
- Cookie sessions (HttpOnly, SameSite=Lax), PBKDF2-SHA256 password hashes
- One owner (admin) with full control
- Guest accounts created by redeeming one-time invite links (expiring, email optional)
- Suspended guests lose sessions immediately; removed guests cannot log in
- Owner can view, suspend/activate, and remove guests

### Invites and permissions

Invites carry a permission template that becomes the guest’s permissions:

| Permission | Meaning |
|---|---|
| `allow_containers` / `allow_vms` | Instance types a guest may create |
| `max_instances` | Maximum instances owned |
| `max_cpus`, `max_memory_mb`, `max_disk_gb` | Per-instance caps |
| `max_cpus_total`, `max_memory_mb_total`, `max_disk_gb_total` | Aggregate caps across all owned instances |
| `max_ingress_mbps`, `max_egress_mbps` | Per-instance bandwidth caps (0 = no guest-specific cap) |
| `allow_console`, `allow_snapshots` | Feature permissions |
| `allowed_node_ids` | Node allowlist (empty = all nodes) |

Enforcement happens in the hub before contacting a node. Guests cannot see or act on other guests’ instances (404), and default is deny for infrastructure actions.

### Nodes

- Owner registers a node with name, URL, token, zone, and upload/download bandwidth budgets
- Hub verifies the node by calling `GET /api/info` with the token
- Node status, architecture, host specs, Incus version, KVM availability, and instances count shown in the Nodes tab
- Owner can edit node budgets/zone/URL/token and remove nodes
- Instances that already existed on a node before registration are adopted as owner instances when the node is first seen

### Instances, snapshots, bandwidth, console

- Create containers or VMs from Debian/Ubuntu/Alpine images with vCPU, RAM, disk, optional upload/download limits, optional “start immediately”
- Start, stop, restart, freeze/unfreeze, delete
- Snapshots: create, list, restore, delete
- Per-instance bandwidth limits applied as Incus NIC limits (`limits.ingress`, `limits.egress`); editable in Manage
- Node bandwidth budgets are enforced across all instances on the node (owner + guests); blank limits receive remaining budget when a budget is active
- Browser console: system containers get an interactive shell; VMs get their serial console. The browser connects to the hub’s WebSocket endpoint, which proxies raw frames to the node agent console; node tokens never leave the hub.

### UI

- Auth screen: mesh setup, login, invite acceptance
- Owner tabs: **Instances**, **Nodes**, **Guests**
- Guest view: **Instances** only, with scoped permissions and create form restricted to allowed kinds
- Dark responsive UI with xterm.js console modal, job toast/cards, modals for create/manage

---

## API summary

All hub endpoints are under `/api`; browser sessions use the `atrium_session` cookie.

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/api/auth/me` | public | setup_required, mesh, current user |
| POST | `/api/setup` | public (once) | create mesh + owner + session |
| POST | `/api/auth/login` / `/api/auth/logout` | public / cookie | session management |
| GET | `/api/invites/<token>` | public | invite metadata |
| POST | `/api/invites/<token>/accept` | public | redeem invite, create guest + session |
| GET | `/api/overview` | user | mesh, user, nodes (owner), instances (scoped), images |
| POST/GET | `/api/instances`, `/api/instances/<name>/action`, `/limits`, `/snapshots` | user (scoped) | instance lifecycle |
| WS | `/api/instances/<name>/console` | user cookie | console proxy |
| GET | `/api/jobs/<id>` | job owner | poll background job (create/action/limits/snapshot) |
| POST | `/api/nodes` | owner | register node |
| POST/DELETE | `/api/nodes/<id>` | owner | update/remove node |
| POST/GET/DELETE | `/api/invites`, `/api/invites/<id>` | owner | create/list/revoke invites |
| GET/POST/DELETE | `/api/users`, `/api/users/<id>` | owner | list/update/remove guests |

Node agent endpoints (require `Authorization: Bearer <node token>` except health):

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/health` | unauthenticated health/name |
| GET | `/api/info` | host/Incus info, KVM, images |
| GET/POST | `/api/instances` | list / create (synchronous) |
| POST | `/api/instances/<name>/action` | start/stop/restart/freeze/unfreeze/delete |
| POST | `/api/instances/<name>/limits` | update NIC rate limits |
| GET/POST | `/api/instances/<name>/snapshots` | list / create |
| POST | `/api/instances/<name>/snapshots/<snap>/restore` | restore snapshot |
| DELETE | `/api/instances/<name>/snapshots/<snap>` | delete snapshot |
| WS | `/api/instances/<name>/console` | PTY/serial console stream |

---

## Scope boundaries (v1)

Per `vision.md`, these are intentionally not built yet:

- No global accounts across meshes; each guest account is local to one mesh
- No cross-mesh federation or mesh-of-meshes; no guest-controlled node registration
- No built-in sync/backup workloads — those go inside instances
- No instance HA/live migration; node failure stops its instances
- No HA/replicated hub; back up the SQLite DB
- No OIDC/passkeys yet (local email/password only); no password-change UI yet
- No outbound-only node enrollment codes yet; registration is owner-pasted URL+token (works over Tailscale/LAN)
