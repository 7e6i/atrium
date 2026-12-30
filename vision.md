# Atrium — Vision, Vocabulary & Plan

> **Status:** Draft / guiding document
> **Scope:** The single-admin mesh platform for provisioning containers and VMs across nodes you own.
> **One-sentence vision:** You own some computers, you run a mesh, and you give other people scoped access to your computers — without having to manage their workloads or their networking.

---

## 1. The problem

Distributed file sync and backup tools multiply because everyone wants a slightly different architecture: Syncthing here, restic there, rsync scripts, S3 buckets, peer-to-peer meshes, and so on. Building or managing "the one true sync platform" means chasing every user's feature requests and integrating every storage topology.

Atrium takes a layer down:

> **Don't distribute a sync app. Distribute compute.**

An admin owns machines and gives guests access to CPU, RAM, and storage as containers or VMs. Guests install whatever they want inside — Syncthing, restic, Kopia, Garage, a game server, a web app, whatever. The platform does not care. Its job is access, provisioning, isolation, limits, and lifecycle.

This also solves the networking problem by drawing a hard boundary:

- **The admin owns the infrastructure and the network.**
- **The mesh is the administrative domain.**
- **Guests are external users with scoped access.**
- **Nobody has to combine their networking or infrastructure with anyone else's.**

A single person can run a tiny mesh on one server with a local login and no public exposure. A power user can run a large mesh across nodes, multiple architectures, Tailscale, Cloudflare Tunnel, and a public domain. Both use the same model. The networking choices belong entirely to the mesh admin.

---

## 2. The core insight

> **I own some computers. I manage my computers. I give you access to my computers. That's it.**

Everything else follows from that:

- The admin decides how nodes talk to the portal (Tailscale, WireGuard, LAN, outbound agent connection, etc.).
- The admin decides how guests reach the mesh (local URL, Tailscale-only, Cloudflare Tunnel, public reverse proxy, etc.).
- Guests never need to understand the admin's topology.
- If someone wants to give access back, they run their own mesh and invite you as a guest.
- You are not trying to manage anyone else's networking, nodes, power, routing, or uptime.

This narrow, well-defined scope is intentional. It prevents the platform from turning into a distributed systems research project and keeps it debuggable: one admin, one mesh, a set of nodes, instances on those nodes, and scoped guest access.

---

## 3. Vocabulary

These terms are normative for the project. When a new concept is proposed, first check whether it fits one of these or whether it is actually a workload that belongs inside a guest's instance.

### Mesh

A single administrative domain and tenant boundary.

- Has one admin/owner (co-admins are a future option, not v1).
- Has one portal URL / entry point chosen by the admin.
- Has its own users, nodes, policies, quotas, and database.
- Nodes belong to exactly one mesh.
- A person who is a guest on multiple meshes has a separate account per mesh (optionally a future global identity layer).

### Admin / Owner

The person who owns and operates a mesh.

- Owns the infrastructure: servers, power, networking, ingress, DNS, TLS, backups.
- Registers nodes, assigns zones/capacity/bandwidth budgets.
- Invites guests, grants permissions, sets quotas, revokes access.
- Has full control over their mesh.
- Is the only role that can add or remove nodes in v1.

### Guest

An external user account local to one mesh.

- Created via an invite from the admin.
- Has only explicitly granted capabilities.
- Can own and manage instances within those permissions.
- Cannot add nodes, manage ingress, see the admin's infrastructure, or manage other guests.
- Can be suspended, expired, or revoked by the admin.

### Node

A machine registered into a mesh that contributes compute.

- Runs Incus plus the Atrium node agent/daemon.
- Has a stable node identity/keypair and belongs to exactly one mesh.
- Reports architecture, capacity, labels (e.g. `x86_64`, `kvm`, `arm64`), zone, and bandwidth budget.
- Executes local instance operations: create, start, stop, restart, snapshot, delete, console.
- Nodes do not need to be publicly reachable; outbound-only agent connections are supported.

### Portal / Hub

The mesh's web application and control plane.

- Admin creates the mesh here.
- Admin registers nodes and invites guests.
- Guests log in here, provision instances, and open consoles.
- Tracks mesh state: users, invites, nodes, instance ownership, quotas, permissions.
- Can be hosted by the admin anywhere (VPS, home server, one of the nodes).
- Is a single control plane for v1; portal downtime does not stop already-running instances.

### Entry Point

How guests reach the mesh portal.

- Chosen and managed by the admin.
- Examples: `https://app.example.com` behind Cloudflare Tunnel, a public reverse proxy, a Tailscale-only URL, or a LAN address.
- One URL is the guest-facing contract; node topology and internal transport stay private.

### Invite

A one-time (or limited-use), expiring link/code created by the admin.

- Carries a role and optionally a permission template/quotas.
- Redeemed by a guest to create their account on the mesh.
- Can be revoked before use.

### Permission / Grant

An explicit capability given to a guest (or embedded in a guest's role). Examples:

- create system containers / create VMs / both
- maximum instances, vCPUs, RAM, disk per instance, aggregate quotas
- per-instance and aggregate upload/download bandwidth limits
- allowed nodes or zones
- console access
- snapshot/restore/delete own instances
- network policy (e.g. internet egress on/off)

Default is deny. Guests have no infrastructure permissions.

### Node Contributor (future)

A separate future concept for someone who wants to donate a node to a mesh, distinct from a guest. Not part of v1. For now, nodes are added by the mesh admin only.

### Instance

A system container or virtual machine running on a node.

- Created from a supported image with CPU/RAM/disk and optional bandwidth limits.
- Owned by a user (admin or guest).
- Lives on exactly one node; node failure means the instance stops (no built-in HA/migration in v1).
- Guests are responsible for workloads and data inside their instances.

### Mesh Link (future)

A bookmark/quick link to another mesh's portal, possibly stored in one place. This is a convenience feature for people who are guests on multiple meshes, not a federation protocol. Requires more thought and is explicitly out of v1.

---

## 4. Roles and permissions

### Admin

Full control over the mesh:

- create/manage mesh settings and ingress
- add/remove nodes, assign zones/capacity/bandwidth budgets
- create/revoke invites and guest accounts
- grant/revoke permissions and quotas
- view all instances and node health
- manage their own instances

### Guest

Scoped access only. Examples of guest profiles:

- **Backup/storage guest:** can create one system container with fixed vCPU/RAM/disk and upload/download limits, console access, no VM creation.
- **VM guest:** can create up to N VMs and containers within aggregate quotas; allowed on specific nodes.
- **Power guest:** broader quotas, snapshots, maybe multiple instances.

Guests never receive:

- Incus daemon or host access
- node management
- ingress/DNS/TLS management
- other guests' accounts or data
- mesh admin tokens

Sharing a login is not a feature. Every guest gets their own account and can be revoked independently.

---

## 5. Architecture

### Layers

```text
                         Guest browser
                              │
                              │ HTTPS / WebSocket
                              ▼
                  ┌─────────────────────────┐
                  │   Mesh portal (hub)     │
                  │  identity, invites,     │
                  │  permissions, quotas,   │
                  │  scheduler, console     │
                  │  proxy, mesh database   │
                  └───────────┬─────────────┘
                              │ admin-chosen transport:
                              │ Tailscale / WireGuard / LAN /
                              │ outbound WSS + mTLS
              ┌───────────────┼───────────────┐
              ▼               ▼               ▼
        Node agent A    Node agent B    Node agent C
        ├─ Incus        ├─ Incus        ├─ Incus
        ├─ instances    ├─ instances    ├─ instances
        └─ local UI     └─ local UI     └─ local UI
```

### Control plane vs data plane

- **Control plane:** mesh portal, database, auth, invites, permissions, scheduler, quota enforcement, console proxy. Chosen and hosted by the admin.
- **Data plane:** node-local Incus operations and instance traffic. Nodes keep working and instances keep running even if the portal is down. Guests lose management/console access until the portal returns.

### Networking boundaries

1. **Portal ↔ nodes:** entirely the admin's choice. Tailscale is a great default; outbound node agent connections work behind NAT; LAN works; any private overlay works. Guests are not involved.
2. **Guests ↔ portal:** the mesh entry point. Admin chooses local-only, Tailscale-only, or public via a reverse proxy/tunnel with auth. Guests only need the URL the admin gives them.
3. **Guests ↔ their instances:** through the portal console proxy by default, or through whatever service exposure the admin permits. No implicit cross-mesh or direct node access.

Tailscale is an implementation detail for the admin, not the platform's identity model. Mesh permissions belong to the portal, not to Tailscale ACLs.

### Multi-architecture and multi-node complexity

The mesh does not need to abstract every platform difference in one place:

- Each node runs Incus locally and reports capabilities: architecture, KVM availability, container support, capacity, zone, labels.
- The portal schedules only compatible workloads/images to compatible nodes.
- Guest-facing UI hides architecture details unless relevant.
- Different nodes can be added/removed independently; no distributed cluster filesystem, live migration, or consensus protocol is required for v1.

---

## 6. Primary flows

### A. Admin creates a mesh

1. Install/run the portal (single binary/container or Compose stack).
2. Create the owner account and name the mesh.
3. Choose entry point and how nodes will connect (Tailscale, etc.).
4. Mesh is ready with zero nodes or one local node.

### B. Admin adds a node

1. Install the node daemon on a machine (Debian/Linux, Incus installed).
2. Generate an enrollment code in the portal.
3. Join the node to the mesh (`atrium join --hub ... --code ...` or equivalent).
4. Node exchanges keys, connects, reports capacity.
5. Admin assigns zone/capacity/bandwidth budget; node is ready.

### C. Admin invites a guest

1. Admin creates an invite with a role/permission template and limits.
2. Sends the invite URL/code to the guest.
3. Guest redeems it, sets credentials, logs into the mesh.
4. Guest sees only what they are allowed to see and do.

### D. Guest provisions an instance

1. Guest selects instance type (container/VM, if allowed), image, CPU/RAM/disk, optional limits.
2. Portal checks permission, quotas, and bandwidth budget.
3. Portal selects a compatible node with capacity and asks the node agent to create the instance.
4. Portal shows status and console access (proxied through the portal).

### E. Admin revokes access

- Suspend/delete a guest account.
- Revoke an invite.
- Remove/disable a node; existing instances on it stop being manageable unless the node returns.
- Change quotas/bandwidth limits for a guest or instance.

---

## 7. Explicit non-goals and scope guardrails

These are **out of scope for v1** unless intentionally revisited. They are the main sources of scope creep.

1. **No built-in sync/backup/file-sharing app.** That belongs inside a guest's instance. Atrium provides compute, storage, and access — not the workload.
2. **No global account system or cross-mesh identity.** Guest accounts are per mesh. Convenience links/files can come later.
3. **No mesh-of-meshes federation protocol.** Meshes do not merge, peer, or automatically share nodes. A guest simply logs into another mesh separately.
4. **No cross-mesh networking.** Each admin owns their own ingress and node transport.
5. **No guest-controlled node registration.** Only admins add nodes. Node contributors are a future role.
6. **No live migration / HA of instances.** Node failure stops its instances; backup/restore is the responsibility of the guest inside their instance (or a future optional feature).
7. **No highly available portal in v1.** Single control plane with backups; instances survive portal downtime. Replication/HA is a later operational feature.
8. **No marketplace, billing, credits, or public signup.** Invite-only, admin-mediated access.
9. **No automatic syncing or distributed storage layer.** If a guest wants Garage, Syncthing, or restic across instances, they install it themselves.
10. **No requirement that guests join the admin's tailnet.** The admin chooses the entry point; guests only need the resulting URL.
11. **No more than one admin per mesh in v1.** Co-admins can be added later only with a clear ownership model.
12. **No design for people who are guests on dozens of meshes.** Practical scope is a handful of meshes, consistent with 3-2-1-style redundancy (typically 1–3 meshes per person).

### Scope test for any proposed feature

Ask:

1. Does this help an admin manage their own mesh, nodes, or guests?
2. Does it preserve the single-admin, single-mesh boundary?
3. Does it keep guest infrastructure access explicitly permissioned?
4. If it is a workload (sync, backup, media, game server), does it belong inside a guest instance instead?
5. Does it avoid forcing cross-mesh networking or federation?

If the answer is no to #1–#3 or yes to #4, push it out of the core.

### Why the multi-mesh limitation is acceptable

A person rarely needs to be a guest on many meshes. Good backup practice (3-2-1) suggests at most a couple of off-site locations; beyond that the value drops quickly. For v1, a guest can keep portal URLs/logins in a password manager or notes. Future conveniences such as "mesh links" can reduce friction without introducing federation.

---

## 8. Data model (sketch)

```text
Mesh(id, name, slug, created_at)
MeshSettings(mesh_id, entry_url, default_policy, ...)

User(id, mesh_id, email, display_name, password_hash, role, status, created_at, last_login_at)
  role: owner | guest
  status: active | suspended

Invite(id, mesh_id, token_hash, role, permissions_json, expires_at, used_by, used_at, created_at)
Grant(id, user_id, permissions_json, quota_json, expires_at)

Node(id, mesh_id, name, pubkey, status, architecture, labels_json,
     zone, capacity_json, bandwidth_json, last_seen_at, created_at)
  status: pending | active | disabled | revoked

Instance(id, mesh_id, node_id, owner_user_id, name, kind, image,
         spec_json, limits_json, incus_name, state, created_at)
  kind: container | vm

AuditEvent(id, mesh_id, actor_user_id, action, target_type, target_id, details_json, created_at)
```

Every row is scoped by `mesh_id`. There is no global user table in v1.

---

## 9. Build plan

### Phase 0 — Single-node foundation (current state)

Atrium already provides a localhost portal for one node:

- Incus containers and VMs on Debian/Linux
- create/start/stop/restart/freeze/delete
- snapshots
- browser console (shell for containers, serial console for VMs)
- per-instance upload/download bandwidth limits
- node-wide bandwidth budget in `settings.json`
- local-only binding (`127.0.0.1`), no mesh features yet

### Phase 1 — Node daemon hardening

Make the current app a trustworthy node appliance:

- configurable bind address and authentication (owner/API token)
- node identity keypair and stable node ID
- local settings, logging, backups, upgrade story
- packaging as a single binary or container image
- local UI for break-glass administration
- outbound agent channel (WebSocket/mTLS) + enrollment code support

### Phase 2 — Mesh hub MVP

Build the smallest portal that manages multiple nodes:

- create/open a mesh with owner account
- node enrollment via one-time code
- node list, status, capacity, labels
- aggregate instance list across nodes
- remote create/start/stop/delete and console proxy
- simple node selection (admin chooses or basic scheduler)
- portal database + backup/restore

**Done when:** two machines running nodes can be managed from one portal; an instance can be created on either node and its console opened through the portal.

### Phase 3 — Guests, invites, and permissions

- guest accounts local to the mesh
- invite links/codes with expiry and templates
- permission grants and quotas:
  - allowed kinds (container/VM)
  - CPU/RAM/disk limits and aggregate quotas
  - bandwidth limits and aggregate budgets
  - allowed nodes/zones
  - console/snapshot permissions
- guest portal view (only own instances and allowed actions)
- suspend/revoke guest, revoke invite, audit events
- entry-point documentation/helpers (admin chooses ingress)

**Done when:** admin can invite a guest with a URL; guest can log in, create an allowed instance within quota/bandwidth, open its console; admin can revoke them and the guest loses access.

### Phase 4 — Operational polish

- backups and restore drills for mesh DB and node state
- monitoring, logs, health checks, update process
- multi-architecture node support and image compatibility hints
- threat model and security documentation
- tests covering mesh boundaries, permission checks, quota enforcement, driver edge cases

### Phase 5 — Optional future ideas (only if still needed)

- mesh links / bookmark manager for guests on multiple meshes
- co-admins / ownership transfer for a mesh
- node contributor role with approval flow
- OIDC/login providers and global identity
- portal HA/replication
- more images and resource policies
- public/guest service publication helpers

Do not start Phase 5 work until Phases 1–3 are solid.

---

## 10. What success looks like

- **Minimal case:** one person runs a mesh on one Linux box, installs one node, and uses a simple local web UI to create a container or VM for themselves — no Tailscale, no public domain, no Cloudflare required.
- **Power case:** an admin runs a mesh across Tailscale with nodes in multiple locations and architectures; the public portal is behind Cloudflare Tunnel/Caddy with real authentication; guests get a single URL and scoped access.
- **Guest case:** a guest joins with an invite, creates a container or VM within their quotas and bandwidth limits, opens a browser console, and installs Syncthing/restic/Garage/whatever without the admin caring.
- **Revocation case:** admin removes a guest or node; permissions disappear, sessions are invalidated, and no cross-mesh or hidden access remains.
- **Resilience case:** portal goes down; running instances keep running on nodes. Portal database can be restored and nodes reconnect.

---

## 11. Open questions (to resolve before or during implementation)

1. **Portal auth for owner/guests:** local email+password, magic link, passkey, or optional OIDC? (A local credential store is enough for v1; OIDC is optional.)
2. **Node enrollment transport:** outbound WebSocket + mTLS vs hub-to-agent HTTPS over Tailscale? (Outbound agent is more general; Tailscale can be recommended for simplicity.)
3. **Where is the mesh database live?** Portal host only; SQLite sufficient for small meshes, Postgres optional later.
4. **Image distribution:** nodes pull from `images.linuxcontainers.org` directly; portal passes image ID and validates support. Air-gapped/custom image catalog is later.
5. **Instance access:** console proxy only, or also port-forward/service publishing? Start with console proxy; service publishing is admin-defined.
6. **Owner recovery:** what happens if the sole admin loses credentials? Recovery kit/offline backup of mesh config and owner credentials.
7. **Bandwidth enforcement details:** per-instance tc limits + sum-of-limits <= node budget is known; host-wide aggregate shaping is a later enhancement.
8. **Guest identity across meshes:** out of scope v1; revisit "mesh links" only after real usage shows the need.

---

## 12. Guiding principle

**Atrium is not a file-sharing platform, a backup product, or a federated cloud. It is a small, legible way to own computers and grant people controlled access to them.**

If a feature makes the mesh harder to reason about, it probably belongs inside a guest's instance instead.
