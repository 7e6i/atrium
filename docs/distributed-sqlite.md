# Replicated metadata prototype (rqlite) + mesh leases

Atrium runs its control-plane metadata against an rqlite HTTP endpoint so
several mesh hosts share a Raft-replicated SQLite state machine. rqlite is the
only production metadata backend for `atrium control`; local SQLite is not used.

## Decision: use the rqlite binary, don't reimplement Raft on top of it

We use the **real rqlited binary** as the consensus store and talk to it over
its HTTP/SQLite API. `atrium control` requires `ATRIUM_RQLITE_URL` and sends all
metadata SQL there through the Rust rqlite client in
`crates/atrium-control/src/db.rs`; `/api/mesh/status` reports rqlite
health/leader and active leases.

For tighter mesh integration, the sensible options in order are:

1. **Keep rqlited as a managed sidecar/child process** (one binary, units
   started by the mesh/bootstrap or container entrypoint) with Atrium owning
   config, enrollment tokens, backups, and the lease/client layer. This is the
   current direction and gives mesh-wide consensus without writing consensus
   code.
2. **Only if we later need a single Rust process with no sidecar**, use a
   proven Rust Raft library (`openraft` or `raft-rs`) with SQLite as the state
   machine — embed that in the coordinator/control-plane rather than building
   Raft ourselves.
3. Avoid implementing Raft from scratch unless the goal is explicitly a
   learning exercise; correctness (log safety, elections, membership changes,
   snapshot install) is much harder than the mesh-specific integration we
   actually want.

The mesh-specific features (join/bootstrap, leases for repair/eviction,
backup/snapshot hooks, quorum guidance) stay in Atrium regardless of whether
consensus is delegated to rqlited or later embedded via openraft.

## Enable

```bash
export ATRIUM_RQLITE_URL=http://127.0.0.1:4001
# optional Basic auth (base64 user:pass) if rqlite is configured with auth
export ATRIUM_RQLITE_AUTH=...
atrium ...  # control plane app reads the same env vars
```

On startup `atrium control` creates/migrates the schema in rqlite. All
subsequent reads/writes go through rqlite; an existing `control.db` can be
imported with rqlite's SQLite import tooling before first start.

Run rqlite as a sidecar on 1 or 3 control-hosting machines (3 voters give
quorum durability; a 2-node cluster has no fault tolerance):

```bash
rqlited -node-id node-a -http-addr 0.0.0.0:4001 -raft-addr 0.0.0.0:4002 data/rqlite-a
# additional voters join with -join http://node-a:4001
```

`GET /api/mesh/status` reports metadata backend, rqlite health/leader, and
active leases.

## Leader/leases for repair and eviction

Repair and eviction acquire a named lease in `mesh_leases`
(`name, owner, expires`):

- `eviction` lease wraps `_evict_once` (in addition to the local worker lock)
- `repair` lease wraps `POST /api/storage/repair`
- another node holding a valid lease makes the operation skip/return `409`

This prevents duplicate maintenance across mesh members and provides a
leader-ish coordination primitive stored in rqlite. Future work (docs/todo.md) promotes this prototype into the full
distributed database service.
