# TODO — remaining alpha work

Status: all items completed. See `docs/developer.md` for the local multi-node + Tailscale test setup and `docs/local-api.md` for the explorer/local API reference.

## 1. Unified volume model / naming

- [x] Rename `desired.paths` to `personal_volumes` end-to-end (agent config,
      central `DeviceDesired`, local API, Vue UI) so personal and storage volumes
      share one vocabulary and schema.
- [x] Expose personal volume `quota_bytes` as read-only soft high-water mark in
      all surfaces (currently shown in local UI, not central device cards).
- [x] Add owner management UI / multi-user editing for devices and volumes.
      `DeviceDesired.owner` exists but is not editable from the website; fair
      share currently maps the single-account `default` bucket to the account.
- [x] Validate/remove duplicate paths between primary storage directory and
      extra `storage_volumes`.
- [x] Show per-volume hard quota usage (`used_bytes`) from node `/stats` in the
      Pool storage tab rather than only configured quota.

## 2. Locations / failure domains / repair

- [x] Persist node locations in coordinator metadata (rqlite tables; legacy
      `coordinator.json` importable with `--import-meta`).
- [x] Make `atrium coord` warnings distinguish "fewer than 3 distinct locations"
      from "fewer than 3 nodes" in all endpoints (upload plan has this; repair
      report only has free-text details).
- [x] Ensure local working-copy markers are removed from coordinator locations
      when a personal volume is removed/stopped, not only via Only in cloud.
- [x] Add a repair path that can use a device's local working copy as a source
      (currently repair fetches only from online nodes).
- [x] Test 3-location placement + repair with simulated offline nodes and a
      local replica marker.

## 3. Personal-volume watcher sync / status tracking

- [x] Handle files deleted outside the app:
  - [x] `always_keep` path → restore local file from pool.
  - [x] otherwise if 3 remote locations exist → mark as cloud-only.
  - [x] otherwise warn and preserve/recover local copy.
- [x] Expose per-volume last-sync time, pending/error state, and file counts in
      the UI (currently only used/quota).
- [x] Incremental/partial file hashing (currently full scan + full upload when a
      file's chunk fingerprint changes).
- [x] Handle rename/move detection, conflict copies, and concurrent edits.
- [x] Ensure sync index is pruned when volumes or paths are removed.
- [x] Add tests for ignore glob semantics (path vs basename patterns).

## 4. Sync modes (Cloud-only / Download / Always keep / Stop syncing)

- [x] Add path-level three-dot menu with the full mode selector
      (`Sync`, `Only on device`, `Only in cloud`) on volume roots.
- [x] Make `Only on cloud` at folder/volume level (currently file-level only).
- [x] Implement **Download** button for cloud-only files in a tree view and test
      multi-chunk downloads / missing node fallback.
- [x] Add an explicit `Always keep on device` pin action per file (currently
      path-level checkbox only), and ensure pinned files are exempt from eviction
      and offered restore.
- [x] Stop syncing should clarify cloud-data retention and offer separate
      "Delete from pool" action (not yet implemented).
- [x] External deletion reconciliation needs a background job + UI state.

## 5. Priority, fair share, eviction

- [x] Replace approximate usage calculation (remote node count × chunk size)
      with exact stored-byte accounting per owner.
- [x] Eviction loop runs every 45s in the background worker of `atrium control`
      with locking, distributed leases, and metrics.
- [x] Eviction candidate selection: implement true priority queue ranking per
      file/folder (currently path-level priority only, normalised 0/10 in UI)
      and ensure under-baseline/priority requests trigger eviction on demand.
- [x] Enforce hard "never evict last copy" across all chunks and re-test
      4→3 silent vs 3→2 warning paths.
- [x] Add user-facing notification history UI for eviction warnings and
      repair failures (currently only recent warning strings in Status summary).
- [x] Re-replication should run only after capacity frees up and respect
      priority ordering (currently calls coordinator `/api/repair` for all).
- [x] Avoid counting `local:` markers in eviction/usage and ensure local copies
      are never evicted by pool pressure.
- [x] Add per-user stacked fair-share chart tests with >1 user, multiple devices,
      and under/over baseline cases.

## 6. UI (four tabs + explorer tree)

- [x] Split local dashboard into tabs: **My files**, **Pool storage**,
      **Nodes & locations**, **Status** (local UI currently shows all cards on
      one page; central has 3 tabs: Nodes & locations, Pool storage, Status).
- [x] Add central **My files** surface or clarify that central manages devices
      only and personal file exploration lives in the local UI.
- [x] Upgrade local Explorer from flat list to hierarchical folder tree with:
  - [x] folder-level aggregated sync/replica badges (worst child),
  - [x] three-dot menu on folders and files,
  - [x] sorting/filtering by status, mode, replica count, priority, size/date,
  - [x] cloud-only rows with download action,
  - [x] disabled Only in cloud with tooltip count explanation (file list has
        this; tree rows need it).
- [x] Show ignored files / Only on device entries in explorer with a restore
      action.
- [x] Equip local node status / device cards with sync summary and replica
      health warnings from the status endpoint.
- [x] Add responsive styling/tests for the new tabs and explorer menus.

## 7. Docs

- [x] Refresh `docs/glossary.md` and `docs/sync.md` to match final implemented
      terminology (`paths` vs `personal_volumes`, owner field, local marker
      format, eviction loop behavior).
- [x] Document local API endpoints for file explorer actions and `todo` status.
- [x] Add a developer guide with the local multi-node + Tailscale test setup.

## 8. Tests / quality / deployment

- [x] Integration test: watcher sync uploads only non-ignored files and updates
      soft quota.
- [x] Integration test: Only in cloud rejected with <3 remote locations;
      succeeds with 3; removes local file + local marker; Download restores it.
- [x] Integration test: eviction removes extra replica silently, evicts
      over-baseline lowest priority, keeps last copy, writes warning at 2 copies.
- [x] Integration test: location-aware placement picks distinct locations and
      excludes local replica location.
- [x] Rust control-plane tests for auth, roles, mesh bootstrap, volumes,
      storage summary, fair share math, repair/notifications, assets/downloads.
- [x] Add CI job for `cargo build --workspace`, Vue + TypeScript build/tests,
      Rust control tests, and integration tests.
- [x] Verify installer downloads latest `atrium`/`atrium` binaries after
      each deploy.


## 9. Atrium v2 roadmap (next phases)

Planned after the mesh/single-binary/rqlite prototype:

- [ ] **4. Public-edge providers (non-Tailscale mesh access)**
  - [x] First-run create-new-mesh vs. join-existing setup (`atrium setup`,
        `POST /api/mesh/bootstrap`, installer prompts); creator becomes admin.
  - [x] Auth provider abstraction: local username/password for Tailscale/local,
        OIDC Authorization Code + PKCE + JWKS verification for public mode;
        public modes require OIDC.
  - [x] Admin/member roles; admin-only user management, mesh updates, and
        per-admin single-server enrollment tokens.
  - [ ] First-class `public-dns` mode with ACME/Let's Encrypt TLS and
        reverse-proxy configuration; mesh config service map
        (`domain -> endpoint/tailscale IP`) applied consistently by the control
        plane, agent, and web UI.
  - [ ] First-class `cloudflare-tunnel` mode for nodes behind CGNAT, with
        outbound-only connectors and per-service hostnames.
  - [ ] Application-level device auth/mTLS; do not rely solely on Tailscale
        ACLs in public mode (enrollment tokens + roles exist; device tokens still open).
  - [ ] Mesh DNS/service discovery helper: admin-configurable domain names and
        corresponding IP/endpoint records; validate/apply Tailscale MagicDNS
        names and static host/IP maps.
  - [ ] UI for mesh init/join, service map editing, enrollment-token
        management, and certificate/tunnel status (first-run create/join UI
        exists).

- [ ] **5. Distributed database service as a Atrium feature**
  - [ ] Promote the rqlite/SQLite replicated metadata prototype into an
        embedded/consensus-backed mesh store with documented leader/lease and
        snapshot/backup behavior.
  - [ ] Expose optional tenant databases (SQLite/rqlite-compatible) as a mesh
        service over the overlay/Tailscale (or authenticated public edge),
        separate from control-plane metadata and quota-limited.
  - [ ] Database backup/snapshot to the Atrium blob pool, restore flow, and
        consistency/staleness indicators for intermittently offline home PCs.
  - [ ] Quorum/availability guidance and tooling: 3 voting metadata nodes vs
        non-voting storage/agent nodes; quorum-loss read behavior and recovery.
  - [ ] API/UI for creating/connecting to mesh databases and managing per-user
        permissions.

## 10. Encryption key distribution

- [ ] **Save the key to every device from the mesh**
  - Today "Save to this device" writes `~/.config/atrium/node-key.json` via
    the local agent's loopback endpoint, so it only works from that machine's
    own `http://localhost:7361`. From `https://<mesh>` the browser can only
    download the key file, and every device has to be visited by hand.
  - Let an unlocked account session push the current data key to all of its
    devices: the control plane enqueues the key for each registered device and
    the agent picks it up on its next authenticated poll (never accept a
    pushed key from an unauthenticated caller; verify `key_id`). "Save to all
    devices" replaces the per-machine trip.
  - Nodes tab: flag any node that is not using the account's latest key, based
    on the `key_id` the agent reports with its status (missing key, old
    `key_id`, or key for another account), with a per-node "Send key" action
    and a fleet-wide "Save to all devices" button.
  - Rotating the passphrase re-wraps the same data key, so it does not change
    `key_id` and must not mark nodes stale; a real re-key (new data key)
    marks every node stale until updated.

## 11. Installer / upgrade lifecycle: ports, browser cache, stale repos

- [ ] **Kill whatever still holds Atrium's ports before starting the new
      process.** `install.sh` and `atrium upgrade` only restart known units, so a
      leftover `atrium run`, `atrium edge`, old `rqlited`, or a stray debug `atrium
      node` can hold 7361/7362/7363/8080 and make the new process fail silently
      ("address already in use") or leave an old server answering. Before
      starting (and after stopping units) scan listeners with `ss -ltnp`/`/proc`
      for processes whose executable is the atrium/rqlited binary, stop them
      (systemd unit if managed, otherwise kill the PID after verifying it is ours),
      and refuse/report if an unrelated process owns a port. Apply the same
      cleanup when switching a machine from first node to device (disable
      `atrium-rqlited`, remove old `atrium-edge`/`atrium-node` units) and verify
      the ports are free.
- [ ] **Don't serve a stale SPA after an upgrade.** `index.html` is `no-store`
      and assets are content-hashed, but an already-loaded tab keeps running the
      old bundle until the user hard-refreshes (and proxies such as
      tailscale serve/Fly may cache index). Poll `/api/version` (or embed the
      build in a response header) and reload/prompt when it changes; verify
      Cache-Control on `index.html` through every proxy.
- [ ] **Stale repository data after re-joining or creating a new mesh.** A node
      that still has `repos/<owner>` from an old mesh (different data key) breaks
      backups: `open_fleet` fails with "wrong password" and `init_fleet` cannot
      replace the existing config, so the device alternates errors. Key or
      validate the repo by `key_id` (new key -> fresh repo), or detect a
      mismatched existing repo and move it aside with a clear warning;
      `atrium join`/installer should flag leftover repo data from another mesh.

## 12. Setup/login and node onboarding rethink (shelved)

Decision: moving a new node onto the mesh should not involve a web "join an
existing mesh" form or asking the joiner for mesh settings they cannot know.
The administrator sets up the edge/entry node once; everyone else joins with a
command generated by the portal.

- [ ] **Simplify first-run setup to admin-only "Create this mesh".** Remove the
      "Join an existing mesh" choice from `LoginScreen.vue` (joining is an
      installer operation, not a web wizard). Keep only admin username/password
      up front (the data key is managed automatically from that password); auto-detect/derive mesh name,
      connectivity mode (Tailscale if available, else local), auth provider
      (local unless OIDC env is configured), control/coordinator URLs. Move
      overrides under Advanced.
- [ ] **One-time node enrollment codes.** In Nodes → New node, admin picks
      node name, owner (default self), location (default `default`) and quota;
      the control plane creates a short-lived, single-use, revocable enrollment
      token bound to those values. The dialog shows copy-paste commands:
      Linux `curl -fsSL .../install.sh | sh -s -- --enroll <code>` and Windows
      `$env:ATRIUM_ENROLL_CODE="<code>"; irm .../install.ps1 | iex`.
      Add `node_enrollments` table + redeem endpoint (`POST /api/join/:code`
      returning mesh config/owner/location/node id); `install.sh` and
      `install.ps1` redeem it automatically and write `node.json` without
      human-entered flags. Manual `--mesh-url/--token/...` flags stay only as an
      automation escape hatch.
- [ ] **Automatic key delivery on enrollment.** When the admin creates the
      invite while unlocked, queue the existing `node_key_push` (or a one-time
      encrypted key fetch redeemable with the enrollment code) for that node;
      registration/status delivers it automatically. Never put the raw data key
      in the shell command (it would leak into shell history/logs). If the admin
      is locked, the dialog prompts to unlock or falls back to the manual
      "Send key" action.
- [ ] **Joiner never sees setup.** A node installed via enrollment code is
      already registered, so its UI (and the shared mesh URL) only ever shows
      sign-in. Add a member account/invite flow separately if a family member
      needs their own login.
- [ ] **Tests/docs:** enrollment-code expiry/single-use/revoke, installer
      redemption on Linux/Windows, auto key push, first-run wizard only on an
      uninitialized mesh; update README/glossary/developer docs.
