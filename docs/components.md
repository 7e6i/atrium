# Components

Atrium ships as one binary (`atrium`), but each machine only runs the roles you
choose. Components are independent, can be enabled side by side, and are
recorded in `~/.config/atrium/components.json` (Linux/macOS) or
`%ProgramData%\atrium\components.json` (Windows).

The Linux installer only installs the `atrium` binary. Run `sudo atrium setup`
to choose components, write configs, and install system services. You can also
pass an explicit list with `sudo atrium setup --components client,storage,...`,
and change components later with `sudo atrium components enable|disable`.

## Setup presets

Interactive `sudo atrium setup` runs begin with a starting-point question that
sets the defaults for the component questions; every component can still be
overridden:

```text
Set up this machine as:
  1) Server - control plane + storage
  2) Client - local file sync + GUI
  3) Custom - choose components individually
Choose a starting point [1/2/3] (default 2):
```

| Prompt default | Server preset | Client preset | Custom |
|---|---:|---:|---:|
| Client | No | Yes | Yes |
| Storage | Yes | No | Yes |
| Server | Yes | No | No |
| GUI | No | Yes | follows Client |
| Dev components | No | No | No |

Non-interactive setup can use `sudo atrium setup --preset server|client|custom`
with `--yes`. An explicit `--components` list takes precedence over the preset.
The dev-components question stays separate and defaults to No in every preset.

## Components

### Client (`client`)

Local file sync and the local web UI.

- Owns this device's data key and performs all encryption/decryption locally.
- Syncs configured local folders into the owner's encrypted backup on the mesh.
- Serves the local UI and file API on `127.0.0.1:7360` (`http://127.0.0.1:7360`).
- Needs a server/control-plane URL. On first sign-in/setup the local client is
  bound to the authenticated account and restarts with owner-scoped sync.
- Configuration: `~/.config/atrium/client.json` and `client-key.json`.
- Service: `atrium-client.service` (Linux user unit) or its launchd/Windows
  equivalent.

Run `client` on the computers where you read and edit files. A headless server
does not need a client component.

### Storage (`storage`)

Shares disk space with the mesh as an encrypted blob store.

- Stores opaque encrypted repository objects; it never holds the data key or
  plaintext files.
- Registers its advertised URL and location with the mesh coordinator.
- Uses a local directory and a configured **storage capacity**; uploads that
  would exceed that capacity are rejected.
- Configuration: `~/.config/atrium/storage.json`; data defaults to
  `~/atrium-data` with 100 GiB capacity.
- Service: `atrium-storage.service`; listens on port `7363` by default.

Enable `storage` on any machine that should contribute disk space — for a
personal mesh that is usually your always-on server, and optionally a laptop or
second location.

### Server (`server`)

Runs the control plane and coordination services for a mesh.

- Control plane / web UI and management API on port `7361`.
- Storage coordinator on port `7362`.
- Metadata database (rqlite) on ports `4001`/`4002`.
- The first server bootstraps a new mesh and its first administrator account.
  Additional servers need a per-admin enrollment token.
- Configuration: `~/.config/atrium/node.json`.
- Services: `atrium-rqlited.service` and `atrium-server.service` (plus
  `*-dev` variants for development meshes).

A server does not store user keys or decrypt files. It can run with or without
the `storage` component; enabling both on an always-on machine is the simplest
setup.

### GUI (`gui`)

The native management/desktop app.

- Installs the Tauri webview shell and a launcher (`atrium-gui`, plus
  `~/.local/bin/atrium-ui` and an application-menu entry on Linux).
- The GUI is a shell over a mesh/local UI connection: it can open the local
  production client (`127.0.0.1:7360`), a development client
  (`127.0.0.1:7460`), or a remote server UI from **Preferences → Connections**.
- It does not run a background service.
- Default selection follows the Client choice: enabled by default when Client
  is selected, disabled by default otherwise.

### Development components (`client-dev`, `storage-dev`, `server-dev`)

Side-by-side development/test copies of each service, built from the dev
channel (`atrium-dev`).

- Separate config files (`client-dev.json`, `storage-dev.json`,
  `node-dev.json`) and keys.
- Ports shifted by +100: client `7460`, control `7461`, coordinator `7462`,
  storage `7463`; rqlite uses `4401`/`4402`.
- Separate default folders (`~/Atrium-dev`, `~/atrium-data-dev`) and data
  directories.
- Disabled by default. Enable them when you want to test a dev mesh on the same
  machines as production.

## Common layouts

| Machine | Recommended components | Notes |
|---|---|---|
| Always-on server | `server`, `storage` | Hosts the control plane, coordinator, rqlite and disk storage. |
| Laptop / desktop | `client`, `gui` (optionally `storage`) | Syncs files and provides the management app; storage is optional. |
| Development on either machine | `client-dev`, `storage-dev`, `server-dev` | Runs alongside production on +100 ports with separate config/data. |

## Services and login sessions

All platforms use **system services** at boot. Service operations require
elevation and fail without it; there is no per-user service fallback and no
partial configuration.

- **Linux:** `install.sh` without sudo installs the binary only. Then
  `sudo /path/to/atrium setup` configures components and installs systemd units
  in `/etc/systemd/system/atrium-*.service`, running as the invoking user
  through `User=`/`Group=`. Setup preserves the invoking user's home/files via
  `SUDO_USER` and removes legacy per-user units when installing system units.
  CLI service commands (`atrium components enable|disable|restart` for
  service components) require sudo and otherwise fail with a clear “run with
  sudo” message before changing any files.
- **macOS:** the same `install.sh` downloads the macOS universal binary into
  `~/.local/bin` and prompts for sudo to run `atrium setup`, which configures
  components and installs system LaunchDaemons in
  `/Library/LaunchDaemons/net.atrium.*.plist`. Component service commands also
  require sudo and fail cleanly otherwise.
- **Windows:** `install.ps1` stages the binary under
  `%LOCALAPPDATA%\atrium\bin` without admin rights and prompts UAC to run
  `atrium.exe setup`, which writes configs/service metadata under
  `%ProgramData%\atrium` and installs/starts the `AtriumNode` Windows service.
  Component service commands also require an elevated PowerShell.

Change components later with:

```bash
atrium components status
sudo atrium components enable storage --help
sudo atrium components disable client
sudo atrium components restart
```

Re-running `sudo atrium setup` re-applies component selection; existing config
and data are preserved by component enable/disable operations.

Server installs do not require an owner. The first client onboarding flow
creates the administrator account and claims the server node. See
[onboarding.md](onboarding.md).

Running components report health, version, channel and volume status to the
control plane. The GUI **Components** tab lists them and lets administrators
restart or update them.

## Release channels

- `atrium` — stable channel (`releases/latest`).
- `atrium-dev` — development channel (`dev-latest`), used by the `*-dev`
  components.

Both use the same generic release asset names. See [config.md](config.md) for
where each component stores its configuration and defaults.
