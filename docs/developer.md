# Developer guide — local multi-node + Tailscale test setup

This guide describes how to run the whole stack locally (coordinator + three
storage nodes + control plane + local UI) and how to test the same setup over a
Tailscale tailnet.

## Prerequisites

- Rust stable (`cargo build --workspace`)
- Python 3.10+ / pytest (for end-to-end integration tests under `tests/`)
- Node 26+ / npm (for the Vue + TypeScript UI)
- Optional: `tailscale` for multi-machine tests

## 1. Build everything

```bash
cargo build --workspace
cargo test --workspace

cd local-app/web
npm install
npm run typecheck
npm run build          # writes ../server/static (embedded into atrium-client only)
npm test               # explorer helper tests
cd ../..

python -m pytest -q tests   # starts Rust atrium coord/nodes/control
```

## 2. Local three-location / three-node stack

The coordinator targets three **distinct locations**. Give each node its own
location tag when registering:

```bash
WORK=$(mktemp -d)
# rqlite + coordinator (replication factor 3, metadata in rqlite)
rqlited -node-id local-node -http-addr 127.0.0.1:4001 -raft-addr 127.0.0.1:4002 \
  "$WORK/rqlite" &
ATRIUM_RQLITE_URL=http://127.0.0.1:4001 \
  ./target/debug/atrium coord --bind 127.0.0.1:7362 --replication 3 &

for i in 1 2 3; do
  port=$((7362 + i))
  ./target/debug/atrium --id "node-$i" --bind "127.0.0.1:$port" \
    --volume "$WORK/node-$i=104857600" &
done

for i in 1 2 3; do
  port=$((7362 + i))
  curl -s -X POST http://127.0.0.1:7362/api/storage/nodes \
    -H 'Content-Type: application/json' \
    -d "{\"id\":\"node-$i\",\"url\":\"http://127.0.0.1:$port\",\"location\":\"loc-$i\"}"
done
```

Point a real client at one of the nodes to exercise the repository protocol:

```bash
restic -r rest:http://127.0.0.1:7363/repos/dev/ init
restic -r rest:http://127.0.0.1:7363/repos/dev/ backup ./some-dir
```

The vehicle for placement and repair is `crates/atrium-backend::fleet`
(`cargo test -p atrium-backend --test fleet`).

## 3. Control plane + local device

Run the Rust central control plane on a separate port when `atrium` already
owns 7361:

```bash
ATRIUM_APP_DIR=/tmp/atrium-app ATRIUM_APP_HOST=127.0.0.1 ATRIUM_APP_PORT=7361 \
  ./target/debug/atrium control
# server API only; the UI is served by the client on 7360
```

Configure a local client component against that control plane and start the
client service:

```bash
sudo ./target/debug/atrium components enable client \
  --server http://127.0.0.1:7361 --volume /tmp/atrium-sync
```

The local client UI is at <http://127.0.0.1:7360>. Add a personal volume (e.g.
`/tmp/atrium-sync`) and observe the client upload unignored files to the
three nodes. For headless server administration use `atrium admin ...`.

## 4. Tailscale multi-machine test

1. On the coordinator/control-plane machine, expose the coordinator port
   (7362) and control plane (80/7361) on the tailnet, e.g. with
   `tailscale serve --bg --https=443 http://127.0.0.1:7361` and
   `tailscale serve --bg --tcp=7362 tcp://127.0.0.1:7362`.
2. On each additional server machine, install the binary and join with
   `sudo /usr/local/bin/atrium setup --preset server --mesh-url http://<mesh>:7361
   --join-token <enrollment-token> --location <place>` (unique location per machine,
   e.g. `home-apartment`, `brother-house`, `cousin-house`). Use the **Add
   server** dialog in the Server tab to copy the filled-in command.
3. Verify `curl -s http://<coordinator>:7362/api/status` reports three online
   nodes and three distinct locations.
4. Test failure domains by stopping one node (or putting two nodes behind the
   same location tag), then run `POST /api/repos/<owner>/repair` on the
   coordinator and confirm the replication factor is restored.

## 5. Tests

- Rust unit tests: node REST protocol, repository round trip/dedup,
  location-aware placement, repair, prune lease, device snapshot helpers, quota
  math.
- Integration tests (`tests/`): real `atrium` processes + rqlited; repository
  placement, node loss, repair, quota accounting.
- Rust control tests (`crates/atrium-control/src/tests.rs`): auth/roles, mesh
  bootstrap, device config, storage summary, quota, notifications,
  downloads, no-portal/no-key server guarantees.
- `crates/atrium-storage/tests/restic_rest.rs` also runs the real `restic` and
  `rustic` binaries when installed (CI pins both).
- CI (`.github/workflows/ci.yml`) runs `cargo build --workspace`,
  `cargo test --workspace`, the Vue + TypeScript build/tests, integration
  tests, and installer verification.

### Development builds vs releases

- `cargo build` (with `ATRIUM_VERSION` unset) stamps the binary `dev-<commit>`
  (`-dirty` when the tree has changes) and the `dev` channel. It never reports
  the Cargo package version.
- Never copy `target/release/atrium` over an installed release at
  `/usr/local/bin/atrium`. Iterate in the repo, push, and let the release workflow
  publish. `sudo atrium upgrade` installs the current stable release, or
  `sudo atrium upgrade --enable-dev` follows `dev-latest`. That keeps the
  installed binary on a CalVer and the navbar release chip meaningful.
- Calendar versioning is `YYYY.MM.DD.NNN` in **UTC**: the date rolls at 00:00 UTC
  and `N` counts builds within that UTC day, so it resets to 1 on the first
  build of a new day. The workflow derives `N` from the previous release's
  version, not from `GITHUB_RUN_NUMBER` (which counts runs repo-wide).

## 5.5 Services / headless install

- **Linux:** `install.sh` stages `atrium`, installs it into `/usr/local/bin`
  (or `$ATRIUM_BIN_DIR`), then `sudo /usr/local/bin/atrium setup` configures
  the selected components and installs system-wide systemd units under
  `/etc/systemd/system` (the units run as the installing user, `User=...`).
  They start at boot without a login session. Additional servers join rqlited
  with `-raft-non-voter` by default via
  `atrium setup --preset server --mesh-url ... --join-token <enrollment-token>`; the first
  node is the voting member. Manage with
  `sudo systemctl status atrium-server.service` /
  `sudo journalctl -u atrium-server.service -f`.
- **Windows:** run `install.ps1` as Administrator. It downloads `atrium.exe`
  and `rqlited.exe` from GitHub (override the binary with `-BinaryUrl` /
  `ATRIUM_BINARY_URL`; the rqlite version with `ATRIUM_RQLITE_VERSION`), joins
  the mesh (the node points at the mesh control plane, and a local non-voting
  rqlited replica keeps a full metadata copy), writes
  `%ProgramData%\atrium\node.json` + `service.json`, and registers the
  `AtriumNode` **Windows service** running as **SYSTEM** at boot. The service
  (`atrium.exe service`) supervises the `rqlited.exe` replica and
  `atrium.exe server ... run` children, restarting either if it exits; upgrades
  exit the child and the service starts the new binary. Server port 7361 is the
  control-plane API only; the UI is served by the client on
  `http://localhost:7360`. Logs: `%ProgramData%\atrium\logs\`. Older
  scheduled-task installs are removed and replaced by the service on reinstall.

## 6. Deploy / installer verification

The Docker image builds the single `atrium` binary from the current
checkout and copies the binaries to `/opt/control/bin/`. The control plane
serves them at `/downloads/atrium` and `/downloads/atrium` with
`Cache-Control: no-store` and `X-Binary-Sha256` headers;
`GET /api/downloads/versions` reports the current binary mtime/size/sha256.
After a deploy, verify the served binaries match the built ones
(`/downloads/*` is served by the control plane; installers are fetched from
GitHub or a checkout):

```bash
curl -fsSL http://<control-node-on-mesh>/downloads/atrium | sha256sum
curl -fsSL http://<control-node-on-mesh>/api/downloads/versions | python3 -m json.tool
```

`scripts/verify-installer.sh` performs this comparison and is run in CI.
