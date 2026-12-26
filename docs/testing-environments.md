# Development, testing and live environments

Atrium is meant to be tested in disposable **cells** while your real mesh
keeps running. Never point development binaries, test installers or test
clients at the production data directories, rqlite cluster or enrollment
tokens.

## Environment tiers

| Tier | Purpose | Where it runs | Mutates live mesh? |
|---|---|---|---|
| Unit tests | Pure Rust/Vue logic | anywhere, no services | no |
| Integration tests (`tests/`) | Real processes on loopback random ports | CI / local | no |
| Dev mesh (`scripts/dev-mesh.sh`) | Manual zero-trust testing | loopback ports 7461–7463, 4471/4472 | no |
| Installer VMs | Verify systemd/Windows service/macOS app | disposable VM/snapshot | no |
| Production mesh | Your production mesh domain (`mesh.example.com`) | always-on server + member devices | — |

## Keeping your live mesh untouched

- Live production ports/config: server control `7361`, coordinator `7362`,
  storage `7363`, rqlite `4001/4002`; client UI `127.0.0.1:7360`; configs in
  `~/.config/atrium/`.
- Test server/storage: `scripts/dev-mesh.sh start` uses ports `7461/7462/7463`
  and rqlite `4471/4472` with data under `~/.atrium-dev/`. It never touches
  production data.
- Test client: point `ATRIUM_CLIENT_CONFIG`, `ATRIUM_CLIENT_KEY_FILE`,
  `ATRIUM_CLIENT_CACHE_DIR` at a separate directory (e.g.
  `~/.atrium-dev/client.json`) so the live client config/key/UI are untouched.
- Test installer binaries with `ATRIUM_BIN_DIR`, `ATRIUM_INSTALL_DIR`
  (Windows), and `ATRIUM_COMPONENTS_FILE` overrides, ideally in a VM snapshot.
- Windows test machines join the test server URL (`http://<test-host>:7461`),
  not production; they never run `rqlited -join` against production.
- Android emulators/phones use the test server URL too; each test config is
  isolated under the app's data dir.
- Create a throwaway admin account on the dev mesh; don't reuse the live
  account/password or live enrollment tokens.

## Branches and releases

- Feature branches + PRs run CI only (no release).
- The release workflow publishes each main build as a dev prerelease; the
  **Promote Release** workflow marks a chosen tag as stable latest. Upgrades
  are manual, so production nodes only move when you run `atrium upgrade` or
  click Upgrade.
- Developer guide rule: never copy `target/release/atrium` over
  `/usr/local/bin/atrium`; run `target/debug/atrium` locally.

## Manual test matrix

1. `cargo test --workspace` and `npm test` before pushing.
2. `scripts/dev-mesh.sh start`, create dev admin, run `atrium client` against
   `127.0.0.1:7461` and exercise upload/download/restore/vault.
3. Installer smoke tests in snapshots:
   - Linux VM: `install.sh` defaults client+storage; `--server` on separate
     server VM; check `atrium components status`, services start at boot.
   - Windows VM: `install.ps1` interactive component prompt; check
     `components.json`, service children, `components enable/disable` live.
   - macOS: `scripts/build-macos.sh` builds universal `.app`/`.dmg`;
     install and point at dev mesh.
   - Android: build APK with `scripts/build-android.sh` or the Android
     workflow; install on emulator/phone and point at dev mesh.

## macOS build

`scripts/build-macos.sh` builds the `atrium` CLI/server binary and the Tauri
universal macOS app (`universal-apple-darwin` `.app`/`.dmg`) on a macOS host
(Xcode CLT, Rust targets, Node 26, Tauri CLI v2). This build is local-only; the
`Release` workflow does not build or publish macOS artifacts.

The Tauri app requires a running local client service on
`127.0.0.1:7360` (`atrium client run`); on macOS the same URL works in a plain
browser if the Tauri app is not built. The root `atrium` CLI builds on Linux,
macOS and Windows; installers and system services in `install.sh`/`install.ps1`
are Linux/Windows only for now.
