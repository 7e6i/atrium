# Snapshots, backup and history

Atrium uses **restic-format repositories** for snapshots, and `rustic_core` as
the engine. We do not maintain a parallel manifest/chunk layer.

## What a repository is

A repository is a flat, immutable namespace of files, owned by one user:

```
config                     repository settings (version, chunker polynomial)
keys/<id>                  repository key wrapped by the user's password
data/<xx>/<id>             packs: encrypted, compressed, content-defined chunks
index/<id>                 encrypted index: which blob lives in which pack
snapshots/<id>             encrypted snapshot: tree, parents, tags, summary
locks/<id>                 restic lock files (used by the restic CLI)
```

Object names are SHA-256 hashes of the stored (already encrypted) bytes. That
gives us integrity for free: nodes verify `content == id` on upload, exactly
like `rest-server`.

File names and directory structure live inside encrypted tree blobs. The pool
sees pack sizes and timings, not paths.

## Two layers, deliberately separate

```
snapshot layer                     redundancy layer
----------------                   ----------------
logical, point-in-time             physical, file-level
"what did documents/ look          "which nodes hold this pack?"
 like last week?"
rustic repository                  placement in rqlite + repair
```

- **Snapshots** answer "what did it look like", and survive accidental deletion.
- **Redundancy** answers "what if a disk or node dies", and is handled by
  writing every repository object to N nodes and repairing missing copies.
- Snapshots are themselves repository objects, so they inherit replication and
  repair automatically.

Deleting a file from a root does not free pool space until every snapshot that
references it is forgotten and pruned. That is the point of a backup.

## One repository per owner

- Repository id = the owner's account name, sanitized.
- Repository password is derived from the owner's **data key**
  (`sha256("atrium-repo-password-v1" || data_key || owner)`), which stays on
  clients (key file or encrypted vault backup). There is no second secret to
  manage.
- Rotation is a repository-key operation (`rustic` adds a new key), not a
  re-encryption of data.
- Deduplication is per repository, so users never share storage or indexes.

## When snapshots are taken

The client component watches its Atrium roots. Every 15 seconds it compares a cheap
fingerprint (path, size, mtime) of each root; when it changes, the root is
snapshotted with `as_path = "/"`, so files from different devices line up under
the same logical names.

- A quiet device does no work.
- A snapshot that succeeds is followed by the restore-missing pass (below) and,
  at most once a day, retention (below).
- A root that fails to snapshot reports the error in its sync state and is
  retried on the next tick.
- Over-quota owners pause backups until space is freed or capacity is added.

## Retention

The agent applies a fixed retention policy after a successful snapshot, at most
once every 24 hours:

| keep | count |
|------|-------|
| last | 30 |
| daily | 7 |
| weekly | 4 |
| monthly | 12 |
| yearly | off (`monthly: 12` already reaches a year) |

`forget` + `prune` run on the engine inside the agent's blocking task. On a
fleet repository the prune holds the coordinator's per-repository lease
(900 s), so two processes cannot rewrite the repository at once.

- A device that finds the repository busy records a warning and retries the
  next day; `last_prune_ms` is recorded either way, so a conflict does not
  retry on every tick.
- Retention errors go to the sync summary's warnings and stderr. They never
  fail a backup and never forget extra snapshots.
- There is no retention UI yet; the policy is a constant in the agent.

## History and restore

The **client** opens the repository locally with its data key and serves the
explorer at `http://127.0.0.1:7360/api/repos/:owner/snapshots…`. The UI lists
snapshots, browses folders and downloads individual files; servers never hold
the key or expose these endpoints. Restoring a whole folder into a new pool
path is not exposed yet.

Devices also restore on their own. After a successful snapshot the agent lists
`latest` and pulls **missing** files into that root:

- only `file` entries are restored; directories are created as parents;
- a path that already exists is skipped — existing files are never overwritten,
  so a divergent local edit simply wins and the next snapshot records it
  (conflict copies are not implemented);
- ignored paths and `local_only` (residency `local`) prefixes are skipped;
- absolute paths, any `..` component and NUL bytes are rejected before anything
  is written;
- one pass restores at most 500 files, so a first sync is bounded and the rest
  arrives with the following snapshots;
- the pass is additive: no automatic deletes, and local deletions are never
  propagated to other devices.

`volume_sync` reports `restored_count` (files restored in the last pass) and
`last_restore_ms`. A failed restore pass is reported as a warning and leaves the
root's backup state `ok`; the next changed snapshot retries it.

## Client portal uploads

The client's Atrium page can upload files straight into the logical tree
without another client/node running. The client serves
`POST /api/repos/:owner/tree/upload?path=<folder/file>` locally, takes the raw
file bytes and encrypts them with its local data key before writing to the
pool:

- Requires the configured client key; the browser only sends file bytes and
  never sees the key. Servers have no upload/decrypt endpoint at all.
- Paths must be relative and plain: no absolute paths, drive prefixes,
  backslashes, `.`/`..`, empty segments, control characters or trailing slash.
- The previous client-upload snapshot is restored into a temporary staging directory,
  the new file is overlaid, and the result is backed up under snapshot host
  `atrium-portal` / label `portal` with `as_path = "/"`. Earlier portal-only
  files therefore stay in the tree.
- Uploaded files appear immediately in the client's `/api/repos/:owner/tree`
  and are downloadable through the client's `/api/repos/:owner/tree/file`.
- Uploading to an existing file path **replaces** it: the new portal snapshot is
  newest, so the logical view and downloads serve the new bytes. A folder at
  the destination, or a file used as a parent folder, returns `409 Conflict`.
  Existing local copies on nodes are not overwritten — the existing
  restore-missing pass only fills in missing paths.
- Client uploads on the same repository handle are serialized so two
  concurrent uploads cannot lose each other's files.

## Escape hatch

Because the format is restic's, the real binaries can always read an Atrium
repository:

```bash
restic -r rest:http://node-a:7363/repos/<owner>/ snapshots
rustic -r rest:http://node-a:7363/repos/<owner>/ ls latest
```
