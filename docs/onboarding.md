# Onboarding

Atrium uses a **client-first onboarding** flow. The server installation is
infrastructure only: it starts the control plane, coordinator, rqlite and
storage but does not ask for a personal owner. The first person who completes
onboarding through a client becomes the mesh administrator and claims any
unowned (`default`) server node.

## 1. Install the server

On the always-on machine, run the installer:

```sh
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sh
```

Then run the explicit privileged setup step:

```sh
sudo /usr/local/bin/atrium setup
```

Choose the **Server** preset (or answer the component prompts so Server and
Storage are yes, Client/GUI are no). You can also be explicit:

```sh
sudo /usr/local/bin/atrium setup --preset server
```

No owner is needed for a server install. Storage installs with no volumes
configured; after you claim the server node from a client, add capacity
explicitly (for example `sudo atrium storage volume add /srv/atrium 500G`).
`atrium setup` writes configs as the invoking user (via `SUDO_USER`) and
installs systemd units in `/etc/systemd/system`. Direct component commands also
require sudo and fail cleanly if run without it. Server components expose only
the JSON control-plane API at `http://<server-host>:7361` and serve no web UI.
On a headless server create the first admin/mesh from the CLI:

```sh
sudo /usr/local/bin/atrium admin bootstrap --username admin --mesh-name atrium
```

Otherwise continue with a client below; its onboarding creates the admin
account and claims this server node. `atrium setup` prints the next step when it
finishes.

To add another server to an existing mesh, use the **Add server** dialog in the
Server tab. It mints a short-lived single-server enrollment token bound to your
admin account; run the generated command on the new machine (or pass the same
values yourself):

```sh
sudo /usr/local/bin/atrium setup --yes --preset server \
  --mesh-url http://primary.tailnet.ts.net:7361 --join-token <enrollment-token>
```

The new server joins the rqlite cluster as a non-voting replica and receives
the existing mesh metadata automatically. Promote it to a voting member from
**Server → RQLite metadata** once it is online.

## 2. Install the client and GUI

On the laptop/desktop, run the same installer:

```sh
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sh
sudo /usr/local/bin/atrium setup
```

Choose the **Client** preset. Setup starts the local client UI/GUI without
asking for a server URL; enter the server’s control-plane address (for example
`http://server.tailnet.ts.net:7361`) in the GUI on first launch. You can also
pass `--mesh-url` to `atrium setup` to preconfigure it.

Setup does **not** need an owner name yet; the first sign-in or account setup
binds the client to the mesh account.

### macOS and Windows

macOS uses the same `install.sh` (when a macOS build asset is available) and
then prompts for sudo to install `/usr/local/bin/atrium` and run setup. Windows
stages `atrium.exe` and prompts for UAC to install it under
`%ProgramData%\atrium\bin` and run setup:

```powershell
irm https://raw.githubusercontent.com/7e6i/atrium/main/install.ps1 | iex
# If UAC was cancelled, finish from an elevated PowerShell:
& "$env:LOCALAPPDATA\atrium\bin\atrium.exe" setup
```

## 3. First run: create the administrator account

Open the client UI (`http://127.0.0.1:7360`) or the GUI launcher. On macOS the
same URL works in a browser even without the Tauri app build. The client asks
the server whether any accounts exist.

If there are **no accounts**, it shows the first-run form:

- creates the mesh/administrator account,
- becomes the signed-in user,
- claims the server’s `default`-owned node for that account,
- binds the local client to that account (the client restarts once to begin
  syncing with the account’s key).

If the mesh was already bootstrapped via `atrium admin bootstrap`, sign in with
that account instead. Administrators can also manage invites, users and server
enrollment tokens from the CLI (`atrium admin --help`).

## 4. Joining an existing mesh

Once at least one account exists, a new client sees:

- **Sign in** for an existing account.
- **Create account** with an **invite code** from an administrator.

Administrators create invite codes in the GUI **Server** tab (choose User or
Admin, then **Create invite**). Invite codes are single-use, expire
automatically, and can be revoked. A public registration endpoint without an
invite is intentionally not available.

New users get their own client key and encrypted backup identity; creating an
account does not give access to anyone else’s data key.

## 5. Server tab and visibility

- **Everyone signed in** can see the mesh’s nodes and storage volumes on the
  Mesh page. Other owners’ nodes are shown with redacted hostnames/paths and
  no edit controls.
- **Node owners** can edit their own node settings, volumes/capacities, and
  restart/upgrade their own components.
- **Administrators** get the **Server** tab in the GUI (through a client), or
  the `atrium admin` CLI on a headless server: users, invite codes,
  mesh/ingress settings, enrollment tokens via the **Add server** dialog for
  joining an additional server node, rqlite membership, edge resolver and
  mesh-wide node/component overview. Administrators can see all nodes and
  their capacity/status and use operational controls (restart/upgrade/edge),
  while other owners’ private hostnames, filesystem paths and map positions
  remain redacted. Administrators still cannot decrypt another owner’s files
  because keys stay on clients.

## Related docs

- [components.md](components.md) — component roles and presets
- [config.md](config.md) — config files, defaults, ports, capacity/usage
- [zero-trust.md](zero-trust.md) — key ownership and zero-trust boundaries
