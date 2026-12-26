# API endpoints

The control plane, coordinator and storage APIs are JSON APIs. The Vue web
portal is served only by the **client** on `http://127.0.0.1:7360`; it talks to
the local client file/UI API, and proxies non-file requests (auth, mesh, admin,
nodes, map) to the server's control-plane API. Server components serve no HTML
or embedded bundle (`GET /` is a small JSON status response). All payloads are
JSON and everything except registration, login and the coordinator's storage
registry requires a session cookie. See `docs/glossary.md` for terminology.

## Auth

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/auth/setup` / `login` / `logout`, GET `/api/auth/me` | Accounts/sessions; first account is admin |
| GET | `/api/auth/providers` | Auth mode and enabled providers |
| POST | `/api/auth/oidc/login` / callback | OIDC Authorization Code + PKCE (when configured) |
| POST | `/api/auth/password` | Change the local account password (credentials only; keys stay on clients) |

The server has no `/api/keys` or `/api/keys/node-key` endpoints and never holds
data keys. Client-local key status lives at `/api/keys` on the client's
`127.0.0.1:7360` listener. There is no `/api/nodes/{id}/manifest` endpoint: the
client keeps its own encrypted tree cache and server nodes do not publish live
manifests.

## Mesh and users

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/setup/status` | First-run state and public mesh config |
| POST | `/api/mesh/bootstrap` | Create a new mesh + admin account (first run only) |
| GET/POST | `/api/mesh/join` | Validate a per-admin enrollment token and return the public mesh config/owner |
| GET/PUT | `/api/mesh`, GET `/api/mesh/status` | Mesh settings, warnings, auth, metadata status |
| GET/POST/DELETE | `/api/mesh/nodes`, `/api/mesh/nodes/{id}` | Node directory entries |
| GET/DELETE | `/api/users`, `/api/users/{name}` | Admin user listing/removal |
| PUT | `/api/users/{name}` | Admin-only: change a user role (`{"role":"admin"|"member"}`); cannot demote the last administrator |
| GET/POST/DELETE | `/api/invites`, `/api/invites/{token}` | Admin-only: list/create/revoke single-use account invite codes |
| POST | `/api/auth/register` | Create an account using an admin-issued invite code |
| GET/POST/DELETE | `/api/enrollment-tokens`, `/api/enrollment-tokens/{token}` | Admin-only: mint/list/revoke per-admin single-server enrollment tokens |
| GET | `/api/storage/summary` | Nodes, repository count/bytes, quota, warnings |
| GET | `/api/quota` | Quota accounts; `/api/quota/device/{id}` is used by nodes |

## Nodes

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/nodes/register` | Register a node (per-admin enrollment token required once an account exists; returns a node token) |
| GET | `/api/nodes` | All nodes with owner, roots, storage volumes, status |
| PUT/DELETE | `/api/nodes/{id}` | Update desired config / remove a node |
| POST | `/api/nodes/{id}/status` | Node heartbeat + status (requires `x-node-token`) |
| POST | `/api/nodes/{id}/desired` | Node pushes its local desired config (requires `x-node-token`) |
| POST | `/api/nodes/{id}/storage-volumes` | Local storage component syncs its configured volumes (requires `x-node-token`) |
| POST | `/api/nodes/upgrade`, `/api/nodes/{id}/upgrade` | Request a stable upgrade |
| POST | `/api/nodes/{id}/edge` | Admin-only: enable/disable the read-only Edge resolver (`{enabled, bind}`) |
| POST | `/api/nodes/{id}/command` | Queue restart (owner or admin) for the node |
| GET | `/api/admin/rqlite` | Admin-only: rqlite membership (leader, voters, replicas, warnings) |
| POST | `/api/admin/rqlite/{id}/role` | Admin-only: promote/demote a rqlite node (`{"voter": true|false}`) live |

## Zero-trust client endpoints

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/client/vault` | Authenticated: fetch the user's opaque client-encrypted key vault blob |
| PUT | `/api/client/vault` | Authenticated: store an opaque client-encrypted key vault (`{"vault": ...}`); server never decrypts it |
| GET | `/api/client/config` | Authenticated: client bootstrap hints (`coordinator_url`, `control_url`) |

Server-side repository browse/upload endpoints (`/api/repos*`) are absent from
the control plane; those paths currently return the server's JSON 404. Files
are encrypted/decrypted only by `atrium client`, which serves the explorer
compatibility endpoints locally at `http://127.0.0.1:7360`. See
`docs/zero-trust.md`.

## Client-local explorer/UI endpoints

These endpoints are served by the **client** listener (`127.0.0.1:7360`), not the server:

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/repos` | Repository catalog for the signed-in owner |
| GET | `/api/repos/{owner}/tree?path=...` | Logical Atrium: newest snapshot of every root merged with local client roots; returns `nodes` columns and per-entry `nodes: {id: local\|synced\|cloud}` even when no storage volume is available |
| GET | `/api/repos/{owner}/tree/all` (or `?recursive=1`) | Whole logical Atrium as one flat entry list for browser caching/search; `truncated: true` with no entries above the server limit so clients fall back to folder browsing |
| GET | `/api/client/roots` | Local client Atrium roots (folders synced by this device) plus a suggested new path |
| POST | `/api/client/roots` | Add a local Atrium root (`{"path": "..."}`); creates the folder if missing and saves it to `client.json` |
| DELETE | `/api/client/roots` | Remove a local Atrium root (`{"path": "..."}`); files on disk are kept |
| POST | `/api/repos/{owner}/tree/upload?path=...` | Upload raw file bytes (up to 16 MiB) into the owner's backup as cloud-only snapshot content; replaces an existing file at that path, rejects folder/parent conflicts |
| GET | `/api/repos/{owner}/tree/file?path=...` | Download a file from the logical Atrium |
| GET | `/api/repos/{owner}/snapshots` | Snapshot history |
| GET | `/api/repos/{owner}/snapshots/{id}/ls?path=...` | Folder listing of one snapshot |
| GET | `/api/repos/{owner}/snapshots/{id}/file?path=...` | Download a file from one snapshot |

## Client-local installation/update endpoints

Served by the client listener (`127.0.0.1:7360`):

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/client/version` | Local client version/commit/channel, device id, hostname, platform and update support |
| GET | `/api/client/update` | Check stable + dev channels and report update preference/status |
| POST | `/api/client/update` | Start an elevated update for `{channel, version}` (pinned release tag) |
| GET | `/api/client/update/status` | Poll update phase: `idle`, `authorizing`, `installing`, `restarting`, `failed` |
| GET | `/api/client/preferences` / PUT | Read/save device preferences such as the release channel (`stable` or `dev`) |

## Coordinator (storage registry and placement)

| Method | Path | Purpose |
|---|---|---|
| GET/POST | `/api/storage/nodes` | List/register storage nodes |
| GET | `/api/repos` | Repository catalog with owner, object count and bytes |
| POST | `/api/repos/{repo}` | Register/rename a repository owner |
| GET | `/api/repos/{repo}/nodes` | Online storage nodes for placement |
| POST | `/api/repos/{repo}/placement` | `{kind, id, size}` → holders and targets |
| GET/POST | `/api/repos/{repo}/objects` | List/record object placement |
| POST | `/api/repos/{repo}/objects/remove` | Drop node ids from an object |
| DELETE | `/api/repos/{repo}/objects/{kind}/{id}` | Drop an object record |
| POST | `/api/repos/{repo}/repair` | Verify holders and restore the replication factor |
| GET/POST/DELETE | `/api/repos/{repo}/lease` | Exclusive prune lease |
| GET | `/api/status` | Node health, repositories, bytes, warnings |

## Storage endpoints (restic REST protocol)

Served by each node's storage role on port 7363; see `docs/rustic-plan.md`.

## Edge resolver (separate listener, default `0.0.0.0:8081`)

Admin-enabled per node. It is intentionally not part of the control-plane API
and never proxies requests to it.

| Method | Path | Result |
|---|---|---|
| GET | `/` or `/resolve` | JSON array of active Tailscale IPs only, newest Atrium version first |
| any other path | — | `404` |
