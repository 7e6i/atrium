# Vision

Atrium is a free, self-hosted OneDrive replacement for a small circle of people who already
trust each other. Each person contributes storage from their own machine, and together those
machines form one private cloud that nobody has to pay for or administer centrally.

This document is the tiebreaker for design decisions: if a feature does not serve the product
described in [What Atrium is](#what-atrium-is), it belongs in the parking lot at the bottom
rather than the current roadmap.

## What Atrium is

**Audience.** A small group — family, friends, a household, a few people who know each other —
typically 2–10 people. They already trust one another and are not trying to defend against each
other.

**Shape.** Every member runs Atrium on their own machine (desktop, laptop, home server, NAS).
Each install is a node made of selected components: clients hold keys, decrypt files, sync
and serve the web portal; servers hold the control-plane API, coordinator and metadata; storage
nodes hold ciphertext blobs. There is no central operator, no tenant/operator split, and no
"customer" role — everyone is a full participant.

**Economics.** Free. Members contribute disk capacity they already own, and the pool is shared
among the group. There is no billing, no quota market, and no external cloud dependency
required.

**Product goal.** Be a *better* OneDrive for that group:

1. **Trivial to join.** A friend installs Atrium, joins with a token, and it works. No cloud
   account, no per-user hosting, no manual plumbing.
2. **Reliable sync.** Files sync automatically, laptops can sleep and come back, conflicts and
   offline edits are handled gracefully.
3. **Data safety first.** Snapshots and version history, restore, recovery from accidental
   deletion, copies in distinct machines/locations, and clear warnings when data is
   under-replicated.
4. **Self-healing.** Nodes disappear and reappear; the mesh repairs replicas automatically and
   does not require an administrator to babysit it.
5. **Accessible.** Browser and mobile access, cloud-only files, pinning, selective sync, and
   downloads that behave like a commercial drive.
6. **Home-friendly.** Single binary, simple installer, respects home bandwidth limits, and has
   no dependency on paid cloud services.
7. **Fault tolerant.** Any one machine can die without losing data, and the group can see the
   health of the pool without digging through logs.

**Trust model.** Members trust each other as people and good-faith operators, but the software
does not trust each other's devices with plaintext. Data keys live on clients, encryption and
decryption happen on clients, and servers/storage nodes only see ciphertext and routing
metadata. A compromised or stolen member device or server cannot read or forge user files;
it can still refuse service or withhold data, which replication and good-faith operation
mitigate. Metadata (placement, sizes, timing) is still visible to the group's servers.

**Operational reality.** A group of laptops and desktops is not an always-on datacenter.
Consumer machines go offline. The default topology should reflect that: a small, stable
quorum (ideally one always-on node, or three for high availability) holds the metadata, while
other members' machines can participate as non-voting nodes that come and go without taking
the mesh down.

**Decision rule.** Before adding something, ask: *does this make life better for a small group
of people who trust each other and want a free private OneDrive?* If it only pays off under a
different trust model, put it in the future-ideas section instead of the current design.

## What Atrium isn't

These are explicitly out of scope for the current product. They may be interesting directions
for a different product, but they should not leak into Atrium's design.

- **Not an open public pool.** No open enrollment of strangers, no untrusted or anonymous
  storage providers, and no "anyone can join" mesh.
- **Not a defense against member collusion or denial of service.** Members are trusted to
  keep machines running and contribute capacity in good faith; metadata remains visible to
  the group's servers and a hostile member could still withhold data or refuse to route.
  The zero-trust boundary is about content: devices and servers may be compromised without
  exposing plaintext or keys.
- **Not multi-tenant SaaS.** No organizations/tenants, hosted signup, central account service,
  or per-customer isolation.
- **Not a storage marketplace or paid service.** No billing, contribution credits, quota
  markets, Sybil resistance, payment rails, or service-level economics.
- **Not a volunteer storage network.** No erasure-coding economics for churny, untrusted
  contributors, proof-of-storage marketplaces, or reputation systems.
- **Not a federation protocol.** No cross-mesh federation, directory of public meshes, or
  standard for strangers' meshes talking to each other.
- **Not an abuse/legal platform.** No server-side content scanning (files are encrypted),
  public upload endpoints, abuse teams, or legal takedown infrastructure.
- **Not cloud-dependent.** No required external database, managed service, CDN, or paid
  infrastructure to make the core product function.
- **Not a replacement for Tailscale or the network layer.** Private mesh connectivity is a
  prerequisite the group sets up, not a service Atrium operates.
- **Not maximally efficient at all costs.** Erasure coding, role separation, and elaborate
  cryptography are not goals in themselves; reliability and simplicity win unless a concrete
  group-level pain point demands otherwise.

## Future: what a public/production service would require

These are fun directions to explore if Atrium were ever turned into a paid or public service.
They are **not** the current roadmap and should not be partially implemented in the current
architecture without adopting the corresponding trust-model change.

### Roles split into separate trust domains

Today every node runs everything (control plane, coordinator, rqlite voter, storage). A public
service would separate:

- **Storage nodes** — untrusted encrypted-blob daemons with no database, no admin API, and no
  keys. They only store opaque ciphertext objects, enforce quotas, and talk outbound to the
  coordinator.
- **Control plane + coordinator** — a hosted cluster (stateless frontends over 3–5 rqlite
  voters) that owns accounts, placement, repair, leases, and quotas. Only the operator sees
  the metadata database.
- **Clients** — talk only to the control plane, which resolves placement and proxies bytes or
  issues short-lived capability tokens.

That would require a storage-only node mode, per-node enrollment identities (no shared mesh
enrollment token that grants DB access), coordinator-side placement hiding, and likely a streaming
proxy/gateway in front of storage nodes.

### Client-side keys and true end-to-end encryption

Restic encryption hides content from storage disks, and the current architecture keeps keys,
decryption and portal uploads/browsing on the client component; servers never handle plaintext
or data keys. A public service assuming a distrusted coordinator would still need:

- Key unwrapping and restic operations moved to clients (WASM in the browser or the local
  agent/phone app).
- Login credentials separated from data keys (OPAQUE/SRP, passkeys, device linking).
- No data keys in server sessions; OIDC accounts needing per-user/client-held wrapping rather
  than a mesh-wide secret in rqlite.
- Encrypted indexes or client-side decryption for portal search/browsing, and per-file/group
  keys for least-privilege sharing.

### Multi-tenancy and public metadata isolation

A hosted service would need tenant/account scoping across the schema and authorization layer,
minimized metadata retention, opaque session IDs, audit logging, and a decision about how much
access-pattern metadata the coordinator is allowed to see (Signal-style minimization versus
stronger splitting of auth and placement).

### Public enrollment, economics, and abuse controls

Open storage contributions raise questions that do not exist in a trusted group:

- **Node accounting** — quotas, contribution-for-capacity, credits or payments, and
  fair-share/eviction policy.
- **Sybil resistance** — rate limits, proof of work, device attestation, or paid tiers.
- **Untrusted-node verification** — challenge/audit protocols, reputation, placement
  avoiding flaky nodes, and coordinator-driven repair.
- **Erasure coding** — Reed–Solomon-style `k+m` shards across distinct failure domains to cut
  storage overhead (e.g. `8+3` at 1.375× versus 3× replication) and repair bandwidth; likely
  hybrid with full replication for small metadata objects.
- **Abuse and legal posture** — E2EE limits server-side scanning; upload limits, rate limiting,
  client-assisted reporting, retention/takedown policies, and DDoS protection are required.

### Coordinated high availability

The coordinator/rqlite cluster would run as 3–5 voters across failure domains with backups and
health monitoring, behind load-balanced TLS frontends. Stateless control-plane instances could
restart freely; only metadata consensus needs quorum. Storage nodes remain independent and can
churn without affecting metadata availability.

### Migration path

If pursued, the order that preserves the most existing work is:

1. Extract a storage-only mode and remove database credentials from storage nodes.
2. Externalize the coordinator/rqlite cluster as a hosted 3-voter service with stateless
   frontends.
3. Add the gateway: clients query one origin; coordinator resolves placement and proxies or
   issues capabilities.
4. Move key handling and restic operations to clients; eliminate server-held data keys.
5. Add multi-tenant scoping, pool economics, and open node enrollment with auditing and abuse
   controls.

The pragmatic intermediate product is a hosted coordinator with client-side E2EE over
commodity object storage (S3/R2/B2) rather than volunteer storage nodes; open storage
contribution is a separate, much harder problem.
