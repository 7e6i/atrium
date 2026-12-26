# Configuration

Atrium keeps configuration in per-user files and installs system services
that run as the invoking user. This page explains the defaults chosen by the
installer and where to change them later.

## Where configuration lives

### Linux and macOS

| Path | Purpose |
|---|---|
| `~/.config/atrium/components.json` | Which components are enabled on this machine. |
| `~/.config/atrium/client.json` | Client sync folders, server URL, owner, local listen port. |
| `~/.config/atrium/client-key.json` | Client-held data key (mode 0600). Back it up with `atrium client key backup`. |
| `~/.config/atrium/storage.json` | Storage node id, bind address, coordinator/control URLs, volume paths and storage capacities. |
| `~/.config/atrium/node.json` | Server node settings (id, owner, location, storage paths, edge/upgrade settings). |
| `~/.config/atrium/preferences.json` | Installation preferences, including the release channel (`stable` or `dev`). |
| `~/.local/share/atrium/rqlite` | Production metadata database. |
| `~/Atrium` | Default client sync folder. |
| `/etc/systemd/system/atrium-*.service` | Linux system service units (installed via sudo, run as the invoking user). |

### Windows

Configs live under `%ProgramData%\atrium\` with the same names
(`components.json`, `client.json`, `storage.json`, `node.json`,
`preferences.json`), and `service.json` describes the components supervised by
the `AtriumNode` Windows service.

## Setup defaults

Defaults can be changed later by editing with `atrium components enable ...`
or from the web/GUI configuration screens. Running the installer again keeps
existing component selections and existing config/data unless you explicitly
change them.

| Setting | Default |
|---|---|
| Owner | Client owner is bound during first-run onboarding; server installs start unowned (`default`) and are claimed by the first administrator |
| Location | `default` (an arbitrary failure-domain label such as `home`) |
| Client sync folder | `~/Atrium` |
| Mesh/control URL | local `http://127.0.0.1:7361` unless `--mesh-url` is given |
| GUI | installed when Client is selected; otherwise optional |

### Ports

| Service | Port |
|---|---|
| Client web UI / file API (only portal) | `7360` |
| Control-plane API (no web UI) | `7361` |
| Storage coordinator | `7362` |
| Storage | `7363` |
| rqlite HTTP / Raft | `4001` / `4002` |
| Optional edge entrypoint | `80` |

### Interactive defaults

On a fresh interactive install, the installer first asks for a starting-point
preset (Server, Client, or Custom) that changes the defaults of the component
questions while still letting you override each one:

| Preset | Client | Storage | Server | GUI |
|---|---:|---:|---:|---:|
| Server | No | Yes | Yes | No |
| Client | Yes | No | No | Yes |
| Custom | Yes | Yes | No | follows Client |

The same presets are available non-interactively with
`sudo atrium setup --preset server|client|custom --yes`; `--components`
overrides a preset. When Client is selected, setup does not prompt for a server URL; open the
local UI/GUI on first launch to enter it. Pass `--mesh-url` (for example
`http://server-host:7361`) to preconfigure the client non-interactively. See
[components.md](components.md#setup-presets).

Storage installs with no volumes or capacity by default. After the server is
claimed, add volumes explicitly:

```bash
sudo atrium storage volume list
sudo atrium storage volume add /srv/atrium 500G
sudo atrium storage volume remove /srv/atrium
```

No directory is created and no capacity is assumed until you add a volume.

The installer prints prompts with `[Y/n]` (default Yes — press Enter) and
`[y/N]` (default No — press Enter).

If you re-run the installer after a selection already exists, it preserves
`components.json` and skips the prompts. Use `--components=...` or remove/move
`components.json` to choose again.

## Capacity and usage terminology

Atrium uses **usage** and **capacity**, not “quota”, in user-facing UI and
documentation:

- **Usage** — bytes currently stored or accounted for an owner or volume
  (`used_bytes`).
- **Storage capacity** — the hard limit configured for a storage volume.
  Uploads beyond that capacity are rejected.
- **Pool capacity** — the sum of all storage volumes' capacities across the
  mesh.
- **Account allowance** — `pool capacity / number of accounts`. When an
  owner's usage reaches their allowance, their backups pause; nothing is
  deleted automatically and capacities can be adjusted later.

Some internal JSON/API field names retain the historical `quota_bytes` /
`/api/quota` names for compatibility; those fields represent storage capacity
and usage.

## Service scope

Linux, macOS and Windows use system services at boot. Install scripts stage the
binary without privileges and then prompt for sudo/UAC to run the setup command:

- Linux: `sudo /usr/local/bin/atrium setup` -> systemd units in
  `/etc/systemd/system`.
- macOS: `sudo /usr/local/bin/atrium setup` -> LaunchDaemons in
  `/Library/LaunchDaemons`.
- Windows: elevated `atrium.exe setup` -> `AtriumNode` Windows service and
  `%ProgramData%\atrium` configs.

`atrium components enable|disable|restart` touch services and require
sudo/Administrator elevation, failing cleanly before changing anything if run
without it. On Unix, service binaries live in `/usr/local/bin`; sudo setup uses
`SUDO_USER` to keep configuration and data in your home directory and fix their
ownership.

## Updates

The CLI and GUI share the same updater:

```bash
sudo atrium upgrade                    # follow the saved channel preference
sudo atrium upgrade --enable-dev       # save dev channel + upgrade
sudo atrium upgrade --disable-dev      # save stable channel + upgrade
sudo atrium upgrade --channel stable   # one-off channel override (can switch/downgrade)
```

`atrium upgrade` replaces the system `atrium` binary and the installed desktop
`atrium-gui` app when the GUI component is enabled, verifies the downloaded binary version,
and restarts local services. On Linux/macOS the system binary is root-owned, so GUI updates
use the native OS authorization dialog (`pkexec` on Linux, `osascript ... with administrator
privileges` on macOS, UAC on Windows if needed) and invoke the same `atrium upgrade` path.

The navbar version chip shows the local client version. It turns yellow with an up arrow when
a newer build is available on the selected channels; clicking opens the update dialog with the
current version, the latest stable version, and (when pre-releases are enabled) the latest dev
version. The selected version is pinned to its release tag `v<version>` and installed after
confirmation. The pre-release preference checkbox is saved to `preferences.json` (the same file
the CLI reads), not browser localStorage.

## Changing settings later

```bash
# Show enabled components and config paths
atrium components status

# Add storage capacity explicitly
sudo atrium storage volume add /srv/atrium 500G

# Reconfigure a component (existing values are preserved unless flags change)
sudo atrium components enable client --server http://server.example.com:7361
sudo atrium components restart
```

The API and GUI expose the same storage capacities, owner allowances,
locations and volume paths. On first install, the administrator account is
created through the **client onboarding flow** or `atrium admin bootstrap` on a
headless server; server components serve no web UI. Clients bind their owner
automatically during sign-in or account setup. See [onboarding.md](onboarding.md).

## Keys and security

- Data keys stay on client devices in `client-key.json` / `client-key-dev.json`
  (mode 0600). The server and storage components only see ciphertext.
- Back up the client key encrypted to the server vault with
  `atrium client key backup` and restore with `atrium client key restore`.
- Never copy a production key into a dev config directory; dev components
  intentionally use separate key files.
