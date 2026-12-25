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
- **control plane** on `7361` — web UI and management API;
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

The web UI is the control plane on every node. There is no per-node "this
device" mode, no `/api/local/*` loopback-only management group, and no
auto-claim: a fresh node is not silently adopted by whoever reaches a local
page. Node actions are mesh operations authorized by the shared user/session
model.

## Encryption key handling

Signing in automatically unwraps the password-protected data key and sets an
`HttpOnly` session cookie holding the key for the session, marked `Secure`
when served over HTTPS and `SameSite=Strict`. This lets any node use the key
per request. The cookie is cleared on logout. The key is stored at rest only
wrapped under the account password; nodes receive it automatically on their
heartbeat.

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

Joining requires a **mesh join token** plus a **per-node token** issued at
registration. Node/agent API calls require the node token. The old open
register/claim flow is gone.

## Node management from the web

Node lifecycle is driven through the node's desired config: **start / stop /
restart node** commands are written as desired config, executed by the node's
agent, and reported back with a result. Encryption keys are delivered
automatically with the heartbeat when a node is missing the owner's current
key. There is no local UI for this on the node itself.

## Bootstrapping

- The first node bootstraps rqlite. The installer does this by default, or run
  `atrium node init`.
- Additional nodes join the rqlite cluster and mesh:

  ```bash
  atrium join http://<mesh-url> --owner <user> --token <join-token>
  ```

  `atrium join` writes the local-node config pointing the control plane and
  coordinator at `127.0.0.1`, then starts the local stack.

## Deployment scope

Fly.io support is removed: `deploy/fly-*` no longer exists. The optional public
entry path later is documented in [`cloudflare.md`](cloudflare.md).
