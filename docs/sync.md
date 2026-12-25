# Sync, replication, and capacity model

This document describes the sync behavior we are implementing, including the
working ideas for fair-share capacity, eviction, explorer actions, and failure
domains. It is a living design doc: open questions are listed at the end.

## 0. Everything is a volume

All paths the program knows about are **volumes**:

- **Personal volumes** hold the user's unencrypted working copy. Adding a
  folder/file to sync creates a personal volume. These replace the older "sync
  path" concept. They carry ignore patterns, priority, and per-file modes.
- **Storage volumes** contribute encrypted pool capacity. They belong to a node
  and location; the sum of their quotas is the pool capacity. They are opaque
  blob stores and are managed from a "Storage volumes" section, not the file
  explorer.

A volume record is roughly:
`{id, kind: personal|storage, owner, device/node, location, path, quota_bytes,
used_bytes, ignore[], priority, created_at}`. Personal volumes are indexed into
files; storage volumes only hold chunks. In desired config the field is
`personal_volumes` (not `paths`); existing configs/coordinator metadata are
migrated automatically. Devices carry `owner`; volumes may also override it
for multi-user fair-share attribution.

## 1. Core goals

1. **Three distinct locations minimum.** Every synced file should have copies in
   three distinct failure domains (locations). More copies are welcome; fewer
   are treated as degraded and must be warned about.
2. **Local working copies count.** A user's normal file/folder on their device
   is a working copy and counts as the replica for that device's location. We
   do not make unnecessary extra copies; if the original is already in location
   `home`, the pool only needs replicas in two other locations.
3. **Fair share of the pool.** The pool is the total capacity across all
   volumes. Every user gets an equal baseline allotment; unused capacity can be
   borrowed by others, and borrowed copies are evictable when needed.
4. **Users stay in control locally.** We never silently delete a user's local
   working copy or re-download files just to manufacture a third replica.

## 2. Locations and failure domains

- Each node is tagged with a `location` (e.g. `home-apartment`,
  `brother-house`, `cousin-house`). Nodes at the same apartment on the same
  power/network share a location and count as **one** failure domain.
- Placement prefers nodes in distinct locations first. Only if fewer than three
  locations are online does it place multiple replicas in one location, and it
  emits a warning ("only N of 3 locations available").
- A device has a location too (where its local working copies live). Its local
  copy counts as a replica of that location; a node on the same device/location
  does not add a second location for the same chunk.
- Replica badges count distinct locations, not nodes.

## 2.5 Adding and growing personal volumes

When adding a personal volume the UI:

1. Opens the directory picker (or file path input).
2. Scans the selected path (applying default ignores) to estimate current size
   and file count.
3. Creates the volume with `quota_bytes` defaulting to the current estimated
   size (rounded up), which the user can accept or change.
4. The agent indexes it into file records and starts syncing in the background.

**Quota semantics (decided):**

- Every volume has `used_bytes` and `quota_bytes`, with the invariant
  `quota_bytes >= used_bytes`.
- **Storage volume:** `quota_bytes` is a **hard cap**. Uploads beyond
  `used_bytes + incoming <= quota_bytes` are rejected (`507` on the node) and
  placement will not choose a full storage volume.
- **Personal volume:** `quota_bytes` is a **soft cap**. When `used_bytes` grows
  past `quota_bytes` (a watcher finds new files), the agent simply raises
  `quota_bytes` to match `used_bytes` (a high-water mark). We never stop a user
  from adding files to a directory on their computer.

Personal-volume growth does **not** guarantee pool replication. Replicas stored
on storage volumes count against the user's fair-share allotment. If there is no
free pool capacity or the user is over allotment:

- the local working copy stays untouched and still counts as the local
  location replica (red `1` badge if no other copy exists yet, orange `2` if one
  remote copy exists);
- replication is deferred and shown as pending/degraded, not as an error that
  blocks local file creation;
- if the user marks the path/file **priority**, the engine evicts
  non-priority replicas (extra copies above three first, then over-allotment
  users' lowest-priority files) to make room for the priority data;
- if the user is under their fair-share allotment, they may borrow free space
  even while another user is over theirs.

## 2.7 UI surfaces (tabs)

Four primary tabs (more can be added later):

1. **My files** — personal volumes as roots in the file explorer, sync/cloud
   icons, replica-count circles, three-dot **sync mode** menu (Sync, Only on
   device, Only in cloud, Download, Priority), ignore-pattern editing, and
   adding/removing personal volumes (quota shown as a soft high-water mark).
   Includes **search** (name/path) and **filter/sort** by:
   - sync mode (Sync / Only on device / Only in cloud),
   - replica count (1 / 2 / 3+),
   - synchronization status (synced / pending / degraded / error),
   - priority and size/name/date.
2. **Pool storage** — storage volumes on this machine/all nodes with path, hard
   quota, used bytes, location, add/remove volume; pool capacity summary, fair
   share/allotment usage per user, eviction/degraded warnings, stored-files
   viewer.
3. **Nodes & locations** — nodes/devices, online status, location/failure-domain
   tags, volume membership, replica-health warnings (fewer than three distinct
   locations, under-replicated files).
4. **Status** — charts/overview; see section 2.8.

Warnings that affect the whole pool (e.g. "only 2 of 3 locations online") should
also surface as a banner across tabs rather than being buried in one tab.

## 2.8 Status page (charts)

**Pool capacity per user (stacked bar chart):**

- Pool = sum of storage-volume quotas (personal volumes are not counted).
- Baseline dashed line per user = `pool / number_of_users`.
- Fair-share ceiling dashed line per user =
  `pool - sum(min(usage_j, baseline) for j != i)` (equivalently
  `baseline + borrowed unused baseline from other users`).
- Each user's bar is stacked:
  1. usage up to baseline (base color),
  2. usage above baseline up to fair-share ceiling (borrowed color),
  3. usage above fair-share ceiling (over-allotment/evictable color).
- Even if a user's raw personal files are huge, their bar only counts replicas
  stored in storage volumes; the chart is about pool capacity.

**User file replication bars (per user or selected user):**

Three bars, ideally equal height:

1. **Raw files** — total size of unignored files in the user's personal volumes.
2. **Second replica** — total size of files that have replicas in at least 2
   distinct locations (local working copy + at least one remote location).
3. **Third replica** — total size of files that have replicas in at least 3
   distinct locations (local working copy + two remote locations, or three
   remote locations for cloud-only files).

The gap between bars highlights unreplicated/under-replicated data; the UI
links these gaps to the corresponding files in **My files** filters.

## 3. Sync modes and explorer actions

See `docs/local-api.md` for the local HTTP endpoints behind every explorer
action. The explorer is a hierarchical tree (volume roots and folders) with
aggregated worst-child badges, three-dot menus on folders/files, sorting and
filtering by status/mode/replica count/priority/size/date, and visible ignored
/ Only on device entries with a Restore action.

In the integrated file explorer, each folder/file row has a **three-dot menu**
on the right with a mode selector:

- **Sync (default)** — replicate with the pool, keep a local working copy. On a
  device that already has the file, the local copy is the local replica; only
  the remaining locations are uploaded.
- **Only on device** — keep this path local only. Implemented by adding it to
  the path's **ignore patterns** (no separate subsystem): ignored files are not
  scanned, uploaded, or removed by the pool. Removing the ignore entry returns
  it to Sync.
- **Only in cloud** — remove the local working copy to save space, relying on
  pool replicas.
  - **Disabled/grayed out** unless the coordinator confirms the file has
    replicas in **three distinct remote locations** (a local copy will not exist
    afterwards). Tooltip: *"Not enough locations to keep 3 copies (currently N)."*
  - This is deliberately out of the user's hands: three copies is the safety
    floor, and the UI will not let someone create a two-copy file just because
    only two nodes exist.
  - We never auto-download the file back to the same device to satisfy the
    three-copy rule. If the pool lacks three locations, the file stays local and
    the user is warned to add more nodes/locations.
  - **Download** on a cloud-only file (double-click or Download action) creates
    a local working copy and changes its mode to **Sync**; the local copy is then
    kept until the user chooses Only in cloud again or stops syncing.
- **Always keep on device / pin** — available for cloud-only files (and paths)
  so offline access is preserved. Pinned files are not candidates for local
  cleanup.
- **Stop syncing** — the path/file-level action that removes the path from sync
  configuration. This is distinct from deleting cloud data and distinct from
  Only in cloud. (We renamed the old ambiguous "Remove" path action to this.)

Ignore rules are stored on the personal volume; default ignores cover `.env`, `.env.*`,
`*.env`, `.git`, `node_modules`, `venv`, `.venv`, `__pycache__`, `*.pyc`,
`.cache`, `tmp`, `temp`, `*.tmp`, `*.log`, `.DS_Store`, `Thumbs.db`.

## 4. Explorer status indicators

Per row:

- **Local status**:
  - green check — local working copy present and in sync,
  - cloud icon — cloud-only (not on device),
  - spinner/warning — pending upload, queued download, or error.
- **Replica badge** (distinct locations holding the file's chunks):
  - green circle `3` (or higher) — target met,
  - orange circle `2` — degraded, needs another location,
  - red circle `1` or `0` — critical / unreplicated (e.g. local-only copy with
    no pool room, or a cloud-only record missing replicas). New files that
    cannot replicate yet show red `1` with a pending/deferred note.
- Folders aggregate the worst state of their contents (a folder shows red if
  any child is red and has no local/cloud conflict, etc.).
- **Priority** flag/rank (star/flag or order index) can be set from the menu;
  priority affects replication/repair ordering only.

## 5. Watcher and upload flow (`atrium`)

1. Personal volumes are scanned by the agent watcher, applying volume ignore
   patterns and the Only-on-device ignores.
2. New/changed files are chunked and hashed (content addressed).
3. For each file, the agent asks the coordinator for a placement plan (choosing
   nodes/volumes from distinct locations, preferably storage volumes with free
   capacity):
   - The plan includes the local working-copy replica (keyed by the device's
     location) when present.
   - The coordinator targets `replication_factor = 3` **distinct locations**,
     and picks volumes/nodes with capacity, preferring locations that don't
     already hold the chunk.
   - The plan warns if fewer than three locations or insufficient capacity are
     available.
4. Chunks are uploaded to the assigned nodes/volumes; the agent verifies hashes
   and commits the manifest plus actual replica locations (`node` ids and
   `local:<location>:<device-id>` working-copy markers). Unchanged chunks are
   reused from existing coordinator locations instead of being re-uploaded.
   Repair can also use a device's local working copy as a source (agent
   `/api/local/blob/:hash` + coordinator repair `local_sources`).
5. Later edits create new chunk hashes and manifests; unchanged chunks are
   deduplicated by hash.
6. **Repair** runs periodically (and after node/location loss): chunks below
   three distinct live locations are re-replicated, highest priority first,
   preferring locations that do not already have the chunk.
7. **Manual local deletion / reconciliation**: if a working copy disappears
   outside the app, the background watcher reconciliation job:
   - `always_keep`/pinned → restores it from a pool replica;
   - otherwise, if three remote locations exist → marks cloud-only and removes
     the local marker;
   - otherwise → warns, attempts to recover the local copy, and surfaces the
     state/error in `/api/local/status` and the local UI.
   Renames/moves with a matching fingerprint are detected and moved without
   re-upload; concurrent local+remote edits create a conflict copy and warn.
   Sync index/overrides are pruned when personal volumes are removed.

## 6. Pool capacity and fair-share allotment

- **Pool capacity** = sum of all volume quotas across all users/nodes.
- **Allotment** for `N` users = `pool capacity / N` (equal shares). Example:
  3 users, 100 GB pool → ~33 GB each. (Whether contributions should weight the
  share is an open question below; baseline is equal.)
- **Usage** counts a user's replicas stored in pool volumes (not local working
  copies outside the pool).
- A user may use less than their allotment (underutilization). Free space is
  shared, so another user may temporarily use more than their equal share when
  the pool has room ("borrowed capacity").
- A user who is still **under their allotment** must be able to add data even if
  another user is currently over their share. To make room, the coordinator may
  evict copies belonging to over-allotment users.

### Eviction rules (proposed)

When a user within/under their fair share needs space, or the pool is full:

1. Never evict the requesting user's own copies needed for the three-location
   target if another victim exists.
2. Prefer evicting **extra replicas**: dropping from 4→3 locations is invisible
   (no warning); dropping from 3→2 flags the file degraded and warns the owner
   ("One of your backup copies of *XYZ* was removed; only 2 copies remain").
3. Choose victims from users over their fair share first, using lowest priority
   files first, then most-redundant files.
4. Avoid evicting the last pool replica of a file; if no safe victim exists,
   reject the new upload with a clear "pool at capacity / not enough locations"
   warning rather than silently destroying data.
5. Eviction updates manifests/locations and the owner sees the replica badge
   change (e.g. green `3` → orange `2`). When capacity later frees up, repair
   re-replicates degraded files in priority order.
6. Local working copies on a user's own device are never evicted by the pool's
   capacity policy; only pool replicas are subject to eviction (`local:`
   markers are excluded from usage/eviction candidate lists).
7. Eviction runs in a dedicated locked background worker with metrics, not in
   the request path; on-demand `force_priority` eviction is available for
   under-baseline/priority uploads. Re-replication/repair runs only after
   capacity is available (or freed) and honours per-file/folder priority
   ordering. Warnings and repair failures are recorded in notification history.
8. 4→3 extra-replica removal is silent; 3→2 eviction writes an eviction warning
   notification; the last copy is never evicted.

## 6.5 Storage volume management

- Each node lists one or more storage volumes: `path`, `quota_bytes`,
  `used_bytes`, plus its node's `location`.
- Adding/removing a storage volume updates the pool capacity used for fair-share
  calculation. Removing a volume drains/re-replicates its chunks first (with
  warnings if that would break three locations).
- Storage volumes may share a disk with personal volumes but must be distinct
  paths/volumes; the blob directory is never treated as a personal volume.

## 7. Open questions

- **Contribution weighting:** equal `pool / users` vs weighting shares by how
  much storage-volume capacity each user contributes. Baseline is equal.
- **Fair-share enforcement granularity:** per user across all files; each
  user's own replicas stored in storage volumes count against their usage
  (personal-volume/local working copies do not count toward pool usage).
- **Eviction floor:** allow 3→2 with warning, but what about 2→1 under extreme
  pressure? Proposed: never silently; require explicit admin/owner action or
  reject the incoming upload.
- **Priority model:** discrete tiers (`normal`, `high`, `critical`) versus a
  numeric ordering per user. Proposal: numeric rank per user with a small set of
  UI labels.
- **Folder aggregation badge:** worst-child vs number of degraded children.
- **Conflict resolution** for concurrent edits across devices (last-writer-wins
  with conflict copies vs version vectors).
- **When local deletions are detected offline:** queue a reconciliation event
  and apply it when the coordinator is reachable.
- **Location auto-detection:** whether nodes can infer location from LAN/IP or
  whether it is always explicitly user-tagged (proposal: explicitly tagged with
  a sensible default from device name).
