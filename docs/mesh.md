# Atrium mesh — unified nodes

A **mesh** is an instance of Atrium: one rqlite cluster, one logical namespace,
and a set of **nodes**. A node is an installed instance of Atrium on a machine.
Every node runs the same stack with the same capabilities; only configuration
differs (owner, location, Atrium roots, storage volumes, DNS target).

## Every node runs the full stack

There is one binary and one service per machine. Each node runs:

- **storage** on `7363` — serves restic repositories over HTTP;
- **rqlite** on `4001` / `4002` (HTTP / Raft) — the first node is a voting
  member; joined nodes run as non-voting replicas by default (administrators
  can promote/demote any node from the Admin page);
- **control plane** on `7361` — management API (no web UI);
- **coordinator** on `7362` — node registry, placement, repair, leases;
- an optional **in-process entrypoint** on `80` / `8080`.

No role is a separate install type, and there is no storage-only or
control-only node.

## Shared state

All mesh state lives in the rqlite cluster: users, sessions, nodes, volumes,
desired node config, repositories, placement, and leases. Because sessions and
node config are in rqlite, any node can serve any request; logging in against
the shared user table works on every node.

rqlite requires a majority quorum, so the number of *available* voters matters.
Use an odd voter count (1 for a single host, 3 spanning failure domains for
HA). An unavailable majority blocks writes and strong reads.

## Web UI and management

The web portal is served only by a **client** component (Tauri or
`http://127.0.0.1:7360`). Server components expose only the JSON control-plane
API; server control comes from the GUI (via a client) or the `atrium admin` CLI.
Node actions are mesh operations authorized by the shared user/session model.

## Encryption key handling

Only clients hold data keys and perform crypto (see `docs/zero-trust.md`).
Servers never create, wrap, store, deliver or use data keys; there is no session
key cookie and no key-push channel. Clients can back up an opaque encrypted vault
blob per user on the server.

## Entry point and networking

The entrypoint is tailnet-only by default:

- `mesh.example.com` is a DNS-only `A` record pointing at an always-on node's
  Tailscale IP.
- All nodes answer on their own tailnet IP on `:80` (edge → control) and
  `:7361` (control plane directly).
- A Tailscale Services VIP is an optional HA upgrade later.

Node-to-node traffic — object transfers and Raft replication — stays on
Tailscale. Public exposure is optional and covered by
[`cloudflare.md`](cloudflare.md).

## Enrollment and node identity

Joining requires a **per-admin enrollment token** for setup plus a **per-node
token** issued at registration. Node/agent API calls require the node token.

## Node management from the web

Node lifecycle is driven through the node's desired config: **start / stop /
restart node** commands are written as desired config, executed by the node's
agent, and reported back with a result. There is no local UI on the server
node and no key delivery to server nodes.

## Bootstrapping

- The first server bootstraps rqlite:

  ```bash
  sudo /usr/local/bin/atrium setup --preset server
  ```

  The first account created through a client claims the server node and
  becomes the mesh administrator. On a headless server use
  `sudo /usr/local/bin/atrium admin bootstrap --username admin` instead.
- Additional servers join an existing mesh from the **Add server** dialog on
  the Server tab, or with the same values on the CLI:

  ```bash
  sudo /usr/local/bin/atrium setup --yes --preset server \
    --mesh-url http://<mesh-url>:7361 --join-token <enrollment-token>
  ```

  The **Add server** dialog mints a short-lived, single-server enrollment token
  bound to the signed-in administrator. Setup validates that token via
  `/api/mesh/join`, discovers a voting rqlite member, and starts the local
  rqlited with `-join <raft-addr> -raft-non-voter`. The first server node to
  register claims the token, and the new server and storage components are
  automatically assigned to that administrator — no owner flag is needed. The
  new server replicates the existing mesh metadata (users, sessions, nodes,
  mesh config) and serves the control plane and coordinator against its local
  rqlite replica. Replicas can be promoted to voting members later from
  **Server → RQLite metadata**.

## Deployment scope

Fly.io support is removed: `deploy/fly-*` no longer exists. The optional public
entry path later is documented in [`cloudflare.md`](cloudflare.md).
