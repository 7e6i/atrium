# Atrium design

## 1. Vision

Atrium is a self-hosted, zero-trust personal data mesh. It combines file sync, a
logical cloud-drive view, encrypted snapshots, and replicated backup storage
across machines contributed by members of a mesh.

Today these capabilities are usually split across different products:

- Syncthing syncs files between devices but is not designed around snapshot
  backup, distributed storage capacity, or a cloud-drive-style view.
- OneDrive provides a familiar logical file view with per-device availability,
  but is centralized, proprietary, and not a self-hosted encrypted mesh.
- Backup services snapshot data but do not provide continuous multi-device sync
  or shared storage supplied by other users.

Atrium aims to provide one coherent experience:

- Synchronize files continuously between a user's devices.
- Show one logical personal Atrium containing every file, even when only some
  files are present on the current device.
- Let each device choose whether files are synced locally or only in the cloud.
- Encrypt all file data end to end on clients.
- Store encrypted blobs across storage contributed by other machines, ideally
  across multiple geographic/failure-domain locations.
- Keep the server out of the plaintext path: clients hold keys and decrypt;
  the server authenticates, routes, and coordinates.

The long-term picture is a mesh where enough users and devices contribute
enough independent storage to make backups resilient without relying on one
central cloud provider.

## 2. Core concepts and terminology

- **Mesh**: one Atrium installation consisting of a control/server side, users,
  clients/devices, and storage capacity.
- **Client / device**: a user-facing device that holds the owner's data key,
  performs encryption and decryption, syncs files, and shows the logical
  Atrium. Clients include laptops and desktops; mobile clients are future work.
- **Logical Atrium**: the owner-scoped, flat namespace of files and folders
  presented by the client UI. It is similar to a OneDrive view: users browse
  one tree, while individual files are either present locally, in the pool, or
  both.
- **Atrium root**: the local folder on a device where the client's local copy
  of the logical Atrium lives. MVP supports one Atrium root per device.
- **Storage component / storage node**: a machine or process that contributes
  encrypted blob storage to the pool. A storage component can have multiple
  storage volumes.
- **Storage volume**: one explicitly configured path with its own hard capacity
  limit. Different volumes may live on different drives or partitions on the
  same device.
- **Storage location / failure domain**: a label attached to a storage node or
  volume used for replica placement. Copies must prefer distinct locations so
  one site failure does not destroy all replicas.
- **Pool**: the combined encrypted storage capacity contributed by storage
  components in the mesh.
- **Server node**: an administrator-run node providing the control plane,
  coordinator, routing, and metadata services. Server nodes never decrypt user
  files and never serve the web UI.
- **Admin**: a user role that can manage server nodes, mesh policy, users,
  capacity, and operational controls, but cannot decrypt other users' files.
- **Blob**: an opaque encrypted object stored by a storage node, identified by a
  content hash (for example SHA-256).
- **Snapshot**: point-in-time versioned state of files. The exact snapshot versus
  recycle-bin model is still an open design decision.

## 3. Goals

### User-facing goals

- End-to-end encrypted file sync and backup with client-held keys.
- Continuous two-way sync between a user's devices, similar to Syncthing.
- One logical owner-level Atrium namespace, similar to OneDrive.
- A per-device choice of file availability modes:
  - **Sync**: local working copy plus encrypted backup in the mesh.
  - **Only on device**: file stays local and is not uploaded to the pool.
  - **Only in cloud**: local working copy is removed ("free up space"), while
    the encrypted copy remains in the pool.
  - **Always keep on device**: explicitly pin a file/folder locally. For MVP
    this is effectively sync plus a guarantee that the local copy will not be
    cleaned up by "free up space" or eviction.
  - **Download on demand**: possible future mode; not required for MVP.
- Files deleted locally propagate deletion like OneDrive, subject to a recovery
  mechanism (recycle bin or snapshots; see open questions).
- Conflict copies when two devices modify the same path independently or when
  different files collide at the same logical path.
- Browsing, downloading, restoring, and browsing history are primarily done in
  the GUI.
- Local files remain visible and usable even when storage capacity is absent or
  unreachable; they are simply marked as local-only/not yet backed up.
- Adding a root or setting up the mesh is GUI-first and does not require manual
  path/capacity defaults.

### Storage and reliability goals

- Any user may donate storage to the pool.
- Storage is configured as one or more explicit volumes, each with its own path
  and hard capacity. Donating storage must not expose or consume the user's
  entire drive by default.
- Storage nodes report a location/failure-domain label so placement can prefer
  copies on distinct locations.
- Target at least three replicas in distinct locations when capacity and nodes
  allow. Behavior with fewer locations should be explicit and visible to users.
- Storage nodes should know as little as possible: ideally only opaque blobs
  and capacity accounting, not file names, folder structure, owners, or
  application-level metadata.
- Clients should learn as little as possible about other users' devices and
  mesh topology.

### Security and privacy goals

- Clients own encryption keys and perform all encryption/decryption.
- Server nodes and storage nodes must not be able to decrypt user files.
- Privacy-respecting routing:
  - Clients talk to the server/coordinator; clients do not directly connect to
    other users' clients or storage devices.
  - A user's own devices may optionally connect directly to each other because
    the user owns both ends and already knows both addresses.
  - Cross-user data transport is proxied/brokered through the server or
    coordinator so clients do not learn other users' topology.
- Build toward minimizing what coordination servers know. They will necessarily
  see operational metadata such as timestamps, IP addresses, storage node
  locations, and capacity. The long-term ideal is for clients to hold their own
  blob-location cache and ask the server for opaque device/blob identifiers
  rather than having the server maintain a full location map.

### Scope and platform goals

- Linux is the only supported platform for the MVP.
- Use portable technologies and keep core logic largely platform-independent so
  Windows, macOS, Android, and iOS clients can be added later without a major
  rewrite. Rust is chosen partly for this reason.
- All installed Atrium services run as system services at boot; no per-user
  service fallback.

## 4. Non-goals

For the current version:

- Not Windows, macOS, Android, or iOS clients.
- Not a real-time collaborative document editor or general collaboration suite.
- Not a hosted SaaS or paid storage marketplace.
- Not a system where administrators can decrypt other users' files.
- Not a mesh that exposes internal topology and storage-node placement to
  ordinary clients.
- Not a general-purpose distributed database exposed to every member; rqlite
  and control-plane metadata are restricted to admin-run server nodes.
- Not a FUSE/VFS filesystem driver unless explicitly revisited later.
- Not silent deletion of a user's local working copy.
- Not vendor lock-in to a particular cloud provider.
- Not full parity with OneDrive/Syncthing feature sets in the first release.

## 5. Trust and privacy model

### Roles and what they may know

| Role | Can see | Must not see |
|---|---|---|
| Client/device | Owner data key, plaintext files, decrypted logical tree and snapshots, its own cached blob/location state | Other users' keys, plaintext, or file structure; unnecessary mesh topology |
| Control plane/server | Accounts, sessions, roles, node/storage capacity, placement/routing metadata, operational timestamps and IP addresses | Plaintext files, file names/folder structure, data keys |
| Coordinator | Storage nodes, opaque blob/repository identifiers, sizes, placement/repair state, leases | Plaintext, file names/structure, keys |
| Storage node | Opaque encrypted blobs, blob IDs, local capacity/usage | Owner identity, file names, folder structure, plaintext, keys |
| Admin | Mesh operations, users, nodes, capacity, status | Other users' keys, plaintext, private file names/paths |

### Transport boundary

- **Default rule:** a client communicates only with the server/coordinator for
  mesh operations. The server fetches/stores or proxies encrypted blob data on
  the client's behalf, so clients do not learn where other users' storage lives.
- **Exception:** a user's own devices may establish direct connections to each
  other (same owner) for sync or transfer, since both devices belong to the
  same user and know each other's addresses.
- Clients must not connect directly to other users' devices.
- Server nodes should keep as little user data as possible. Long-term, blob
  placement knowledge should be cacheable/client-managed where feasible, with
  the server handing out opaque identifiers that contain no personal
  information.

### Storage-node privacy

Storage nodes should act as simple blob stores:

- accept encrypted blobs up to their configured volume capacity;
- store them by content-addressed identifier (e.g. SHA-256);
- return blobs on request;
- delete blobs on request;
- track used/remaining capacity.

A perfect-world storage node would know nothing beyond blob IDs, bytes, and
capacity accounting. It should not know file counts, folder structure, owner
names, or file metadata.

## 6. User-facing model

### Logical Atrium

- The owner has one flat logical namespace shown as a normal file tree.
- It behaves like a cloud drive: users can see all files, download/open local
  ones, and free up space on the current device.
- No artificial cap on logical Atrium size; size is limited only by available
  pool capacity and device choice.
- Every file has a local-presence state for the current device and a backup
  state in the pool.
- Deleting a file locally propagates deletion to the logical Atrium and other
  devices, with recovery handled by recycle bin or snapshots.

### Local roots

- MVP: one Atrium root per device, analogous to one OneDrive folder.
- Future: multiple Atrium roots per device stitched into one logical Atrium, so
  users can place frequently used files on fast storage and large/rare files on
  another drive. When adding a root, check for path collisions against existing
  roots and block the addition rather than silently merging conflicting trees.

### Availability modes

Per device/path:

- **Sync**: keep a local working copy and replicate changes to the pool.
- **Only on device**: keep local only; do not upload to the pool.
- **Only in cloud**: remove the local copy after confirming sufficient pool
  replicas; "Download"/"free up space" actions switch between local and cloud.
- **Always keep on device**: local copy is pinned and not removed by cleanup or
  eviction; MVP behavior overlaps with Sync.
- **Download on demand**: future; optionally fetch a cloud-only file on access.

## 7. Architecture and roles

Atrium ships as one Linux binary with independently enabled components.

- **Client**: owns the data key, performs crypto, syncs files, maintains the
  logical tree, serves the local UI/API on loopback, and interfaces with the
  server.
- **Storage**: manages contributing volumes and serves opaque blobs.
- **Server node**: runs the control plane, coordinator, metadata database
  (rqlite), and optional edge/router. Server nodes are run by admins.
- **GUI**: native desktop shell for the local client UI (Linux/WebKitGTK).
- **Local client UI**: embedded Vue application; all file/decryption UI lives
  here. Server components serve APIs only and no HTML portal.

The core logic should be structured to keep platform-specific concerns at the
edges, making future ports easier.

## 8. Sync, snapshots, and replication

### Sync model

- Multiple devices continuously sync edits through the mesh.
- Changes propagate as files are added, modified, renamed, or deleted.
- Deletes propagate to the logical Atrium and other devices like OneDrive, with
  recovery via recycle bin and/or snapshots.
- If two devices modify the same path independently, preserve both by creating
  a conflict copy (similar to Syncthing/Dropbox conflict naming) rather than
  silently overwriting.
- If different files collide at the same logical path (for example when adding
  roots in the future), block the collision or create a conflict copy according
  to a defined rule.
- Local presence should be shown clearly: local only / synced / cloud only.

### Snapshots and recovery

Undecided; needs further deliberation. Candidate approaches:

1. **Snapshots**: periodic point-in-time snapshots (for example daily snapshots
   kept for two weeks), global across the logical Atrium or per changed file,
   browsable/restorable in the GUI only.
2. **Recycle bin**: simpler OneDrive-like deleted-items bin kept for 30 days,
   then permanently removed.

Snapshots are one of the original motivations (backup, not only sync), but full
history/diff/version UI adds significant complexity. The MVP may choose recycle
bin first or snapshot snapshots at a coarse cadence; the decision should be
explicit.

### Replication and placement

- Replica target: ideally three copies in distinct storage locations.
- Placement prefers distinct locations/failure domains to avoid one site failure
  losing all copies.
- Storage nodes advertise location metadata so the coordinator can evaluate
  failure domains.
- Alternatives such as sharding, erasure coding, or parity are open design
  questions; MVP can use full replicas with clear trade-offs.
- Fair-share, donation-to-usage ratios (e.g. contribute 2x/3x of what you
  store), eviction, and quota policy need further discussion.

## 9. Server routing and protocol boundary

- Clients authenticate to the server and ask the server/coordinator to store or
  retrieve blob data.
- For cross-user resources, the server acts as the broker/router/proxy; the
  client should not receive other users' storage-node addresses.
- Same-owner devices may communicate directly if the user enables/knows the
  endpoints.
- The long-term privacy goal is for clients to ask for blobs using opaque
  server-provided identifiers and their own cached location knowledge, while
  the server stores minimal placement metadata. MVP may retain more placement
  metadata as long as the architecture moves toward minimizing it.
- Control-plane and coordinator metadata live in rqlite on admin-run server
  nodes; ordinary clients are not given database access.

## 10. Storage contribution and capacity

- Any user can contribute storage.
- Each storage component supports one or more **volumes**, each with:
  - explicit filesystem path;
  - hard capacity limit;
  - location/failure-domain label (node-level or volume-level).
- Donated capacity is never assumed from free disk space automatically; the
  user chooses exact paths and sizes per drive/partition.
- Uploads beyond a volume's capacity are rejected.
- Storage nodes remain operational with zero configured volumes; they just have
  no capacity to accept blobs.
- Storage node behavior is intentionally dumb: store/read/delete opaque blobs
  and enforce capacity.
- Placement/replication uses location labels and available capacity.
- Policy questions still open: minimum 3 replicas vs graceful degradation,
  whether users can force cloud-only with fewer replicas, contribution ratios,
  fair share, eviction, sharding/erasure options.

## 11. Admin and mesh governance

- Server/coordination nodes are run by administrators for the MVP; design may
  later allow other trusted members to host server nodes.
- Start with one primary server node.
- Architecture supports additional server nodes for high availability: at
  least two, ideally three or more, with rqlite/Raft quorum where applicable.
- Admins are expected to make a best-effort commitment to keep server nodes
  running and stable, but the system should function with whatever number of
  server nodes is available.
- Admins manage users, invites, server enrollment, nodes, capacity, and
  operational controls, but never receive user data keys or plaintext.

## 12. MVP scope versus later work

### MVP (Linux)

- Linux client, storage component, server node, and GUI.
- One Atrium root per device.
- Logical Atrium view with local/synced/cloud-only visibility.
- Sync mode, only-on-device, only-in-cloud ("free up space"), and pinned/always
  keep behavior.
- Continuous multi-device sync with conflict copies.
- Client-held encryption; server/storage ciphertext-only model.
- Server-brokered cross-user blob transport with no other-user direct
  connections.
- One primary admin-run server node, with architecture ready for additional
  server nodes.
- Storage volumes with explicit path and hard capacity, multiple volumes per
  component, location labels.
- Recovery via either recycle bin or basic snapshots (decision pending).
- Public/mesh operation over the current network setup, with a focus on
  minimizing server metadata over time.

### Later / deferred

- Multiple Atrium roots stitched into one logical Atrium with collision checks.
- Snapshot history browser, diffs, arbitrary point-in-time restore.
- Recycle-bin retention policy details.
- Cross-platform clients (Windows, macOS, Android, iOS) using the portable core.
- Mobile background sync behavior.
- Sharding/erasure coding/parity alternatives to full replicas.
- Fair-share accounting, eviction, donation ratios, capacity markets.
- Download-on-demand / FUSE-like filesystem integration.
- Allowing non-admin members to host server nodes.
- Advanced blob-location privacy where clients fully own placement metadata.

## 13. Open questions and decision log

### Decided

- Linux-only MVP, with portable core choices to ease future platforms.
- Client-held keys; clients encrypt/decrypt; server and storage never see
  plaintext.
- Cross-user traffic is brokered/proxied through server/coordinator; clients do
  not directly connect to other users' devices.
- Same-owner devices may optionally connect directly.
- Continuous multi-device sync with conflict copies on simultaneous edits or
  same-path collisions.
- Deletions propagate like OneDrive, with recovery to be decided.
- Single flat owner logical Atrium; MVP allows one root per device; future
  multiple roots with collision blocking.
- Modes: Sync, Only on device, Only in cloud, Always keep on device;
  download-on-demand deferred.
- Any user can donate storage; per-volume path, hard capacity, and location
  label; supports multiple volumes per component.
- Replica target ideally 3 copies in distinct locations.
- One primary admin-run server node initially; additional server nodes for HA
  supported by architecture; only admins run server nodes for MVP.
- GUI is the primary surface for browsing and restore.

### Still undecided

1. Recycle bin vs scheduled snapshots vs both; retention windows (e.g. 30-day
   bin vs daily snapshots for two weeks); snapshot scope (whole Atrium vs
   changed files).
2. Exact conflict-copy naming/format and resolution UX.
3. Whether cloud-only is allowed when fewer than three distinct locations exist.
4. Capacity policy: hard donation ratio (e.g. donate 2x/3x storage), fair-share
   allowances, eviction behavior, and whether storage can be borrowed.
5. Full replication vs sharding/parity/erasure coding.
6. How much placement metadata the server is allowed to know in MVP versus the
   long-term client-managed cache ideal.
7. Exact protocol for opaque device/blob IDs and server-brokered blob transfer.
8. Whether same-owner direct connections are required in MVP or a later
   optimization.
9. What "download on demand" means in UX and whether it becomes a filesystem
   integration.
10. Whether non-admin users will ever be allowed to run server nodes.
11. How multi-device sync handles renames, partial uploads, and offline edits in
    detail.
