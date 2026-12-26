# Glossary

Canonical vocabulary for Atrium. If a term is not here, it probably should not
be in the UI.

## Places and people

- **Atrium** — the logical namespace a user owns, assembled from all their Atrium
  roots across nodes. Only one mesh per install.
- **Atrium root** — a physical folder on a node (default `~/Atrium`) whose
  contents are part of the logical Atrium. Extra roots are allowed, with
  per-folder overrides.
- **Node** — an installed instance of Atrium on a machine running one or more
  components (server, storage, client). Server components hold metadata and
  ciphertext; only a **client** component holds keys, decrypts files and serves
  the web portal. Use "node" in UI, CLI and docs — never "device" or "agent" for
  an installed instance.
- **Edge** — an optional read-only resolver service on a full node, enabled
  per node by an administrator from the Mesh page. It runs on its own port
  (default `8081`) and returns only the active nodes' Tailscale IP addresses
  (newest Atrium version first). Multiple nodes can enable Edge for failover;
  it is separate from the control plane and never proxies requests back into
  it. (An older `atrium edge --edge-bind` reverse-proxy entrypoint still exists
  for tailnet/local routing, but public Cloudflare tunnels should target the
  resolver.)
- **Entrypoint / router node** — informal: an always-on node chosen to run the
  Edge resolver and a Cloudflare Tunnel connector. It remains a full node with
  storage and rqlite participation.
- **Volume** — a physical storage directory with a hard storage capacity. Not a
  logical folder; those are Atrium roots.
- **Location / failure domain** — a stable label such as `home`, `office` or a
  ZIP/postal code (`10001`), edited on the Nodes page. Copies in the same
  location may die together, so placement prefers distinct locations. It is
  independent of where a node's marker is drawn and is never overwritten by
  geolocation.
- **Map position** — the optional, owner-managed `map_position` ZIP code
  (`postal_code`, `source`, `updated_at`; ZIP+4 accepted) that places a node on
  the Map page's 3D globe. It can differ from the location label and change
  when a device moves; without it the Map page falls back to approximate
  geocoding of the location label. A node's map-position ZIP is visible only to
  the node's owner; other viewers see the location-label fallback.

## Roles

Components are selected per machine (client, storage, server, gui). The
server role runs the control-plane API, coordinator and rqlite; storage can run
alongside it or on other machines; a client holds keys, performs crypto/sync
and serves the web UI. Any number of chosen nodes may additionally enable the
read-only Edge resolver.

- **Control plane** — accounts, sessions, nodes, mesh config, capacity/usage
  APIs, installers, ingress. Runs on port 7361; no web UI and no decryption.
- **Storage coordinator** — the placement/registry service: node registry and
  health, repository catalog, object placement, repair, prune leases. Runs on
  port 7362 on every node; all instances share the same rqlite metadata, so
  any node's coordinator gives the same answers. Not the web load balancer.
- **Storage** — serves restic repositories over HTTP. Runs on port 7363.
- **Client** — holds the data key, syncs files, decrypts locally and serves the
  only web portal/UI on port 7360.
- **Edge resolver** — optional read-only IP discovery service described above.
  Separate listener (default port `8081`), returns active Tailscale IPs only;
  no control-plane routes, no proxying, no loopback.

## Snapshots

- **Backup** — user-facing word for everything the pool stores for an owner. Say
  "backup", not "repository", in the UI.
- **Repository** — the implementation of a backup: one restic-format repository
  per owner. Holds encrypted, deduplicated snapshot data. Not a filesystem. Use
  this word in code and docs, not in the UI.
- **Repository object** — one file inside a repository: `config`, a `data/<xx>/
  <id>` pack, `index/<id>`, `snapshots/<id>`, `keys/<id>`, `locks/<id>`.
  Non-config objects are named by the SHA-256 of their stored bytes.
- **Pack** — a bundle of encrypted, content-defined chunks (`data/...`).
- **Snapshot** — an encrypted, point-in-time view of an Atrium root: a tree of
  names and blob references. Cheap because unchanged chunks are shared.
- **Placement** — the coordinator's record of which nodes hold an object
  (`repo_objects`).
- **Replica** — one stored copy of a repository object on one node.
- **Repair** — verifying recorded holders and copying missing objects until the
  replication factor is met.
- **Replication factor** — how many nodes should hold every object (default 2).
- **Prune** — dropping objects no snapshot references, under a repository lease.
- **Lease** — a short exclusive claim on a repository, used to stop two processes
  from pruning at once.
- **Residency** — where a path is allowed to live: `local` (node only, never
  snapshot), `sync` (node + pool; default for files in an Atrium root),
  `cloud` (pool only; default for client portal uploads).

## Live status

The client explorer reads snapshots (and its encrypted local tree cache) from
the fleet; files synced by other clients appear after their snapshots commit.

- **Local** — present on this node's disk, but this version is not in a
  committed snapshot yet (waiting to upload / changed since the last backup).
- **Synced** — present on this node and committed in a snapshot. The Replicas
  column separately shows how many storage nodes hold the snapshot's objects.
- **Cloud only** — present in a committed snapshot but not on this client's
  disk (downloadable from the client portal; a restore pass can materialize it
  locally).

## Capacity and usage

- **Usage** — bytes currently stored or accounted for an owner or volume
  (`used_bytes`).
- **Storage capacity** — the configured hard limit for a storage volume
  (`quota_bytes` in internal JSON/API fields for compatibility). Uploads beyond
  capacity are rejected.
- **Pool capacity** — the sum of storage volumes' capacities across the mesh.
- **Account allowance** — `pool capacity / number of accounts`; hard, no
  borrowing, no eviction. When usage reaches the allowance, backups pause;
  nothing is deleted. Use "capacity" and "usage" in UI and docs, not "quota".
- **Eviction** — removed. Nothing is deleted automatically.

## Ports

- `80` / `8080` — optional tailnet reverse-proxy entrypoint (`--edge-bind`)
- `8081` — read-only Edge resolver (admin-enabled on chosen full nodes)
- `7360` — client web UI / file API (the only portal)
- `7361` — control-plane API (no web UI)
- `7362` — storage coordinator (on every node)
- `7363` — storage
- `4001` / `4002` — rqlite HTTP / Raft
