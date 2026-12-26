> Note: the portal described below now ships only in the client component; server components serve no web UI, hold no keys, and perform no decryption. The historical notes below describe the earlier server-side portal.

# Switching Atrium to rustic

Status: plan for `dev2`. `dev` keeps shipping the current engine until parity.

## Decision

Use **`rustic_core`** (Rust) as the storage engine instead of our hand-rolled
manifest/chunk layer, and instead of shelling out to the restic binary.

- rustic reads and writes the **restic repository format**, so the escape hatch
  works: `restic -r <repo> snapshots` can open any Atrium repository for
  recovery, auditing, or migration away.
- Being a library, it lets the control plane browse, list and restore files
  in-process — no child processes, no password temp files per request.
- It is actively developed (`rustic_core` 0.14.0, commits landing daily), and it
  is pre-1.0: **pin exact versions and hide it behind our own trait** so an
  upstream breaking change is a compile error in one module, not everywhere.

Pinned crates (exact, not caret):

```toml
rustic_core = "=0.14.0"
rustic_backend = "=0.8.0"
```

## What we get from rustic

| Concern | Provided by |
|---|---|
| Chunking (content-defined, Rabin) | `rustic_core::chunker` via backup |
| Dedup | repository indexes + blob ids |
| Encryption (repo key wrapped by passwords) | `Credentials`, `KeyOptions`, `repokey` |
| Encrypted file names and trees | repository format (paths live in encrypted tree blobs) |
| Snapshots, parent chains | `SnapshotOptions`, `get_all_snapshots` |
| Retention (`forget`) | `ForgetGroup`, `KeepOptions` |
| Prune / space reclaim | `PruneOptions`, `PrunePlan` |
| Integrity check / repair | `CheckOptions`, `RepairIndexOptions` |
| File browsing | `rustic_core::vfs` |
| Restore (full or selective) | `RestoreOptions`, `RestorePlan` |
| Backend abstraction | `ReadBackend`, `WriteBackend`, `HotColdBackend` |

## Architecture after the switch

```
device (Atrium roots, plaintext)
  └── thin sync layer: compare local tree ↔ latest snapshot, backup/restore
        │
        └── rustic_core::Repository  (per-user repository)
                 │
                 │  ReadBackend / WriteBackend  ← our impl
                 ▼
        AtriumBackend (crates/atrium-backend)
          save(): write to N nodes, record placement in rqlite
          get():  read from any replica, prefer local site
          list(): union of node listings (must be complete for prune)
          remove(): delete every replica
                 │
        ┌────────┼────────┐
      node A   node B   node C     (append-only file store by name)
                 │
rqlite: users/devices · node registry+locations · repos · repo keys (wrapped)
        · file→node placement · locks/leases · snapshot cache for UI
```

### Two backend shapes, both supported

1. **Direct fleet backend** (default): `AtriumBackend` implements
   `ReadBackend + WriteBackend` and talks to nodes over our HTTP API. Placement,
   replication and repair are ours; rustic never knows.
2. **Hot/cold wrapper** (optimization): rustic already ships `HotColdBackend`,
   which writes to a *hot* backend and reads hot-then-cold. We can use it with a
   local cache or a "primary node" as hot, and the fleet as cold. Useful if repo
   reads become latency-sensitive.

### Node storage layout

Nodes stop being content-addressed blob stores and become **name-keyed file
stores** for repository objects:

```
<volume>/repos/<repo_id>/config
<volume>/repos/<repo_id>/keys/<id>
<volume>/repos/<repo_id>/data/<2 hex>/<id>
<volume>/repos/<repo_id>/index/<id>
<volume>/repos/<repo_id>/snapshots/<id>
<volume>/repos/<repo_id>/locks/<id>
```

Each object's name *is* its hash, so nodes can verify integrity on write
(`content == id`) without knowing anything about the format.

We also implement the **restic REST protocol** (`HEAD/GET/POST/DELETE
/<type>/<name>`, `GET /?o=list&type=…`, `POST /?create`) on nodes. Costs little
and lets us test with the real binaries:

```bash
restic -r rest:http://node-a:7363/repos/<repo>/ snapshots
rustic -r rest:http://node-a:7363/repos/<repo>/ snapshots
```

## Mapping from today

| Today | After |
|---|---|
| `coord_files` manifests | repository `index/` + tree blobs |
| `/api/files/plan|commit|remove-replica` | deleted; placement is per repository file |
| `atrium-core::crypto` (AES-GCM chunks) | deleted; repo encryption |
| `MeshVolume`/logical-volume registry | deleted (see "Metadata") |
| per-chunk repair | per-object repair (replicate missing repository files) |
| per-file/per-chunk eviction | pack/repo-level eviction (see limitations) |
| per-user wrapped data key | per-user repository password (wrapped with the same key material) |

## Metadata in rqlite (and what stays out)

Keep:

- `users`, `sessions`, `auth_states`, `devices`, `warnings`, `mesh_*`, `user_keys`
- `repos`: `id, owner, name, created_at, password_wrapped, key_id, replication`
- `repo_objects`: `repo_id, file_type, file_id, size, node_ids[]` — our placement
  map, written by `AtriumBackend`, used by repair and quota accounting
- `repo_locks`: prune leases (reuse `mesh_leases` semantics)
- `snapshots_cache` (optional): id, time, paths, size, tags — populated after
  writes so the UI can list history without opening every repo

Do **not** put repository indexes in rqlite. They are format-owned, encrypted,
and large; they belong in the repository. rqlite holds *where* things are, not
what they contain.

## Per-user repositories

- One repository per owner per mesh: `repos(owner, name)`. Encryption, dedup and
  retention are per repository, matching "scoped to the user".
- Repository password: derive from the user's existing data key
  (`blake3::derive_key("atrium-repo-password", data_key)`) so there is no second
  secret to manage. `user_keys` still holds the wrapped data key.
- Rotation: add/replace a repository key (`KeyOptions`), which is cheap and does
  not rewrite data. Rotating the *data key* remains a re-encryption job.
- Dedup does not cross repositories (same as today), so no regression.

## Device behaviour

rustic is backup/restore, not two-way sync. We keep a **thin sync layer**:

- watch Atrium roots (existing watcher) → debounce → `Repository::backup` with
  tags for the root and logical path;
- new remote files: compare local tree with the latest snapshot, `restore` the
  missing/changed paths into the default root or a `root_overrides` target;
- deletions: policy-driven (snapshot first, then remove locally) — never silent;
- conflicts: if the local file changed since the snapshot parent, write a
  conflict copy before restoring. (Not built yet: P4 skips files that already
  exist rather than overwriting them, so there is nothing to conflict with.)

Residency keeps its three values:

- `local` — present only in an Atrium root, excluded from backups (prefix list,
  unchanged from today);
- `sync` — in the root *and* snapshotted (default for device-detected files);
- `cloud` — snapshotted only (default for portal uploads).

## Portal

`atrium control` gets a `RepoHandle` per (user, repo) built with
`rustic_core::Repository`, opened after unlock:

| UI action | rustic call |
|---|---|
| list history | `get_all_snapshots()` / `snapshots_cache` |
| browse a snapshot | `vfs` over the snapshot tree |
| list a folder | `vfs` listing / `LsOptions` |
| download a file | `vfs` open → stream to HTTP response |
| upload a file | stage previous portal snapshot + overlay → `backup` as portal snapshot |
| restore to pool | `restore` into a temp dir then re-snapshot (or leave as is) |
| prune / retention | `forget` + `PrunePlan` under a lease |

## Limitations we accept

1. **Eviction granularity.** Packs bundle files. Fair-share accounting becomes
   pack bytes per owner; eviction/prune is repo- or pack-level. Per-file
   fairness is not recoverable without keeping our own file→pack index.
2. **Sync semantics** are ours, as above. rustic never syncs two devices.
3. **Lock discipline.** Concurrent backups are fine; `prune` needs an exclusive
   repository lock. rqlite leases already give us that; the backend must reject
   writes when the lease holder is pruning.
4. **Pre-1.0 dependency.** Pin and isolate.
5. **Old data.** Existing `coord_files` blobs are not a restic repository. We
   either re-upload from Atrium roots (cheap for a young mesh) or write a
   one-off importer. Plan for re-upload; document it as a breaking change.

## Phases

Each phase ends with something demonstrable.

**P0 — spike (done, `dev2`)**
- Pinned `rustic_core = "=0.14.0"` / `rustic_backend = "=0.8.0"` in
  `crates/atrium-backend`, which is the only crate allowed to depend on them.
- `Repo` exposes init/open/backup/snapshots/ls/read/restore/forget_and_prune
  with Atrium-owned types (`SnapshotInfo`, `Entry`, `BackupSpec`, …).
- Tests: `crates/atrium-backend/tests/roundtrip.rs` proves init → backup → dedup
  → snapshots → ls → read → partial restore → full restore → forget+prune, plus
  wrong-password and reopen-after-restart cases.
- Acceptance: `cargo test -p atrium-backend` passes against a local backend.

Findings worth keeping (each one cost a debug cycle):

1. **Dedup reads the in-memory index only.** `rustic_core` writes new index
   files during backup but does not merge the new blob ids into the index the
   open `Repository` already holds. A second backup on the same handle
   re-uploads identical blobs. `Repo` therefore re-opens the index after every
   write (`refresh()`); reusing a raw `Repository` across backups is a bug.
   The restic CLI never hits this because it re-opens on every invocation.
2. **`BackupOptions::as_path` is how paths stay logical.** Backing up
   `~/Atrium` with `as_path = "/"` stores `documents/notes.txt`, not the device
   path, so snapshots from different devices line up.
3. **`Node`/`NodeType` are unreachable types in 0.14** (`backend` is private),
   even though `ls` returns them. Classify via `NodeType`'s `Display`
   (`file`, `dir`, `symlink:…`).
4. **Restore target semantics differ by node type.** A directory node restores
   *into* the target directory; a file node restores *to* the target path. The
   wrapper documents this because a download endpoint must pass a file path.
5. **Exact versions, and take the API from the 0.14.0 tag.** `main` already has
   breaking changes (`fix!: key a blob by its type and id`) that are not in the
   released crate.

**P1 — node file store + REST protocol (done, `dev2`)**
- `crates/atrium-node/src/restic.rs` serves the restic REST protocol next to
  the legacy blob API. Repositories live at
  `<volume>/repos/<repo>/{config,data/<xx>/<id>,index,keys,locks,snapshots}`.
- Every non-config object is named by the SHA-256 of the stored bytes and that
  is verified on upload, so a mismatched body is rejected before it can enter
  the repository. `config` is write-once (`403`), matching `rest-server`.
- Implemented: `POST ?create=true`, `HEAD/GET/POST/DELETE config`, listings
  (v1 bare array, v2 `[{name,size}]`, plus the older `?o=list&type=…` form),
  `HEAD/GET/POST/DELETE` of every object, `Range` reads (`206`/`416`), and
  idempotent deletes and re-uploads (`200`).
- Quota accounting now includes repository bytes; startup scans both `blobs/`
  and `repos/`. One object is capped at 256 MiB (restic tunes pack size up to
  128 MiB).
- Tests: six in `crates/atrium-node/tests/restic_rest.rs`. Two drive the real
  binaries when present: restic 0.20.0 does init → backup → snapshots →
  `check --read-data` → restore → `forget --prune`, and rustic 0.12.0 does
  init → backup → ls. CI installs both pinned binaries with checksum checks.

Findings worth keeping:

1. **Clients disagree on pack URLs.** `restic` 0.20 (and `rest-server`) use the
   sharded `data/<xx>/<id>` URL; `rustic_core`'s REST backend uses flat
   `data/<id>`. Both must be accepted, and they map to the same file.
2. **Listings must be flat names.** Neither client wants the `xx/` prefix in
   `?o=list` results, because it reconstructs the path itself.
3. **Every object is content-addressed, not just packs.** Keys, locks, index
   and snapshot files are also named `sha256(stored bytes)`, exactly as
   `rest-server` verifies. Do not skip verification for those.
4. **Duplicate uploads should return `200`, not `403`.** `rest-server` answers
   `403` when a blob exists; restic classifies `403` as a *permanent* error, so
   a retried upload can fail a backup. Since the name is the content hash, the
   bytes are identical by definition and `200` is both safe and kinder.
5. **`Range` is not optional.** `restic check --read-data` and rustic's
   `read_partial` depend on it. Full reads stream from disk; no whole-pack
   buffering.
6. **`config` is the one special file.** It has no id and is written exactly
   once; refusing the second write is what makes `init` fail against an
   existing repository instead of silently adopting it.

**P2 — AtriumBackend + placement + repair (done, `dev2`)**
- `atrium-backend::fleet` implements rustic's `ReadBackend`/`WriteBackend` with
  a blocking `ureq` client: writes go to location-diverse nodes, placement is
  recorded with the coordinator, reads try recorded holders first and then any
  online node, listings union every node.
- `atrium-coord` is now a placement service: node registry/health plus
  `repos`/`repo_objects`/`coord_leases`. The manifest/file/plan/commit/repair
  endpoints are gone.
- Repair verifies every recorded holder with `HEAD` before counting it, drops
  copies that vanished from disk, then copies from a verified source until the
  replication factor is met. It never "repairs" from an offline node.
- `forget_and_prune` on a fleet repository takes the coordinator's per-repo
  lease; a second process gets a clear "repository is busy" error.
- Tests (`crates/atrium-backend/tests/fleet.rs`) run three real node routers
  and the real coordinator against a throwaway `rqlited`: replicate every object
  to two nodes, kill a holder, reopen and read, delete a verified copy, repair,
  restore, and prove the prune lease is exclusive.
- Integration tests (`tests/`) exercise the same path through the real `atrium`
  processes and check quota accounting from repository bytes.

**Legacy removed with P2.** The old engine is gone, not kept behind a flag:
node `/blobs`, `coord_files`, plan/commit/remove-replica, `atrium-core`'s
manifest/chunk/repair types, per-chunk repair, the demo `atrium client`, the
portal file service (`/api/fs/*`), and the agent's manifest sync engine. Devices
now snapshot roots into the fleet repository.

**P3 — control plane repos + portal read path (done, `dev2`)**
- `crates/atrium-control/src/repos.rs` exposes `GET /api/repos` (catalog filtered
  to the caller unless admin), `GET /api/repos/:owner/snapshots`,
  `…/:snapshot/ls?path=` (one folder at a time) and `…/:snapshot/file?path=`
  (streamed attachment).
- Every read requires an unlocked session (`423` otherwise), derives the
  repository password from the session's data key, and opens the fleet
  repository on the blocking pool. Owners can only browse their own history;
  admins can try any owner (which only opens with a matching data key).
- The Vue `SnapshotBrowser` is wired into both surfaces: mesh (owner selector)
  and device (the local owner). Existing logical-volume registry removed:
  `/api/volumes`, `volumes.rs`, `mesh_volumes` and the Volumes registry UI.
- Acceptance: `crates/atrium-control/tests/portal_read.rs` inits a real
  repository as a device does, then lists history and downloads a file through
  the control plane with no device running.

**P4 — device integration (done, `dev2`)**
- The agent snapshots every changed root into the owner's fleet repository
  (`Repo::open_fleet`, `as_path = "/"`) every 15 seconds, and skips a root whose
  fingerprint (paths, sizes, mtimes) has not changed. There is no separate sync
  index: rustic's parent snapshots give the incremental behaviour.
- After a successful snapshot the agent runs a **restore missing** pass for that
  root, in the same `spawn_blocking` task as the backup:
  - `ls("latest")`; every entry with kind `file` is restored with
    `restore("latest:<path>", <root>/<path>)` when the target does not exist.
    Existing files are never overwritten, so a divergent local edit wins and no
    conflict-copy logic is needed yet.
  - Paths that match the root's ignore patterns or `local_only` prefixes are
    skipped, as are absolute paths, paths with any `..` component and NUL bytes.
  - Parent directories are created; one pass is capped at 500 files so a fresh
    device does not block the agent for minutes. The following snapshots pick up
    the rest.
  - The pass is additive: no automatic deletes, and local deletions are not
    propagated to other devices.
- `VolumeSyncState` (persisted in `node.json`) gained `restored_count` (files
  restored by the last pass) and `last_restore_ms`, both surfaced in the sync
  summary's `volumes`. A failed restore pass does **not** flip the root out of
  `ok` — it becomes a `reconcile_warnings` entry (one per root, replaced on the
  next successful pass) and is retried on the next changed snapshot.
- Acceptance: a device with an empty root pulls the owner's files from the pool
  (up to 500 per snapshot); an existing file is left untouched; the next change
  is snapshotted and the remaining files are restored.

**P5 — retention, quota, cleanup (done, `dev2`)**
- Once per 24 hours, and only after a snapshot succeeded in that run, the agent
  runs `forget_and_prune` in `spawn_blocking` with
  `KeepPolicy { last: 30, daily: 7, weekly: 4, monthly: 12, yearly: none }`
  (a month of history; `monthly: 12` already reaches a year, so yearly is off).
- On a fleet repository the prune holds the coordinator's per-repository lease
  (900 s TTL), so two devices cannot rewrite the repository at once. A device
  that finds the repository busy records a warning and retries the next day.
- `AgentFile.last_prune_ms` is written whether retention succeeded or not, so a
  busier lease does not retry every 15 seconds. Errors go to
  `reconcile_warnings` and stderr and never fail the backup or forget extra
  snapshots.
- Coordinator GC: `repair` now persists the pruned placement as soon as it
  drops holders that no longer answer. If no live copy is left it still writes
  that (or deletes the `repo_objects` row when the node list became empty),
  instead of leaking stale placements through the old `continue` path.
  `Repo`'s delete path goes through `objects/remove`, which deletes the row when
  the last holder is removed.
- Quota accounting is unchanged (from `repo_objects` sizes); eviction stays
  repo/pack level, as described under limitations.
- Acceptance: `cargo test -p atrium-node`, `-p atrium-backend` and
  `-p atrium-coord` pass; `crates/atrium-backend/tests/fleet.rs` also proves the
  stale-placement row is dropped by repair.

## Open questions

1. **Conflict copies.** Two devices editing the same path produce two snapshots;
   neither device overwrites the other, and restore-missing ignores files that
   exist. We still need a visible "remote version" / save-as-copy flow.
2. **Restore to a chosen folder from the portal.** Browsing and download work;
   a server-side restore into a new pool path does not exist yet.
3. **Device index cache.** Opening a repository decrypts and loads its index.
   Devices and the portal would benefit from a bounded local cache.
4. **Automatic repair scheduling.** Repair is an explicit coordinator call; a
   periodic pass with quotas/limits is still to come.
5. **Metadata hiding.** File names are inside encrypted trees, but object
   sizes/timings and the owner-scoped repository id are still visible to nodes.
