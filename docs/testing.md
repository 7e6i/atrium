# Testing and trying builds

## Versions and update notifications

Atrium ships **stable only** from GitHub Releases, versioned by calendar date:
`<YYYY.M.D.N>` (UTC date plus a per-day build counter that resets at 00:00 UTC),
tagged `v<version>` plus the rolling `latest` pointer used by installers.
Release builds inject `ATRIUM_VERSION`; a local `cargo build` is stamped
`dev-<commit>`.

```bash
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sh
atrium upgrade
```

The mesh **Nodes** tab shows each node's version and an **Upgrade** button
(plus "Upgrade outdated"); `GET /api/version` and `GET /api/version/check`
expose the underlying data.

Releasing is just "push to `main`": the workflow computes the version, injects
it into the binary, and tags the release.

## First node (no repo checkout)

```bash
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sh
sudo /usr/local/bin/atrium setup --preset server
```

`install.sh` stages the binary without privileges, installs it into
`/usr/local/bin` with sudo, and then runs `sudo /usr/local/bin/atrium setup`. Choose the Server preset for the first server; setup
writes component configs and installs system services, and the first account
created through a client claims the mesh. To join an existing mesh as an
additional server, use the command from the Server tab's **Add server** dialog:

```bash
sudo /usr/local/bin/atrium setup --yes --preset server \
  --mesh-url http://<mesh-host>:7361 --join-token <enrollment-token>
```

## Install the latest Linux build (no repo checkout)

```bash
# Install the binary only (latest linux-x86_64 release asset from GitHub)
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh \
  | ATRIUM_SKIP_SETUP=1 sh
```

The installer downloads `atrium-linux-x86_64` from the `latest` GitHub
release, falling back to a source build on other platforms, then runs
`sudo atrium setup`. On macOS use the same `install.sh`; on Windows use
`install.ps1` and an elevated `atrium.exe setup`.

## Upgrade to the latest release

```bash
# From the installer (downloads latest and restarts atrium-node if present):
curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh \
  | ATRIUM_UPGRADE=1 sh

# Or from an installed binary:
sudo atrium upgrade
sudo atrium upgrade --repo 7e6i/atrium
```

`atrium --version` confirms the installed version.

## Local mesh for testing the setup flow

Run rqlite + the control plane locally:

```bash
rqlited -node-id local -http-addr 127.0.0.1:4001 -raft-addr 127.0.0.1:4002 \
  ~/.local/share/atrium/rqlite &

ATRIUM_RQLITE_URL=http://127.0.0.1:4001 atrium control --bind 127.0.0.1:7361
```

Open <http://127.0.0.1:7361> and choose **Create a new mesh** (first-run
setup). Use **Mesh & ingress** to manage node directory/ingress, and **Add
server** to mint per-admin enrollment tokens.

## Delete/reset a mesh (test onboarding again)

This clears accounts, devices, mesh config, node directory, leases, warnings,
and coordinator metadata from rqlite. It is intended for dev/testing only.

```bash
ATRIUM_RQLITE_URL=http://127.0.0.1:4001 atrium mesh reset --yes

# Also remove local mesh.json and node.json on this machine:
ATRIUM_RQLITE_URL=http://127.0.0.1:4001 atrium mesh reset --yes --local
```

Reload the control-plane page and first-time **Create a new mesh** setup will
be available again.
