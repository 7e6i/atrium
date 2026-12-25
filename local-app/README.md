# Atrium web frontend + control plane

Atrium has one Rust binary (`atrium`) that provides every role, including the
central web control plane:

- **`atrium control`** — central control plane (Vue UI + management API):
  accounts/sessions/roles (local password or OIDC), devices and desired config,
  mesh config/join tokens, storage summary/eviction/repair, installers and
  binary downloads. State is stored in rqlite (`ATRIUM_RQLITE_URL`), the shared Raft-replicated SQLite store.
- **Browse locally from `atrium`** — the `atrium run` agent also serves the same
  UI and local node APIs at `http://localhost:7361`, caching/refreshing the web
  bundle from the control plane when online.

## Stack

- **Backend:** Rust `crates/atrium-control` (Axum + rqlite HTTP) embedded into the
  single `atrium` binary.
- **Frontend:** Vue 3 + Vite + TypeScript in `local-app/web/` — first-run
  create-mesh/join-mesh setup, device management, storage pool, explorer, and
  status views.
- **Assets:** Vite builds into `local-app/server/static/`; that directory is
  embedded into `atrium` at compile time (`include_dir!`).

## Run it

From the repo root:

```bash
# Build the Rust binaries
cargo build --workspace

# Build the Vue + TypeScript frontend (writes local-app/server/static)
cd local-app/web
npm install
npm run typecheck
npm test
npm run build

# Run the control plane locally
cd ../..
./target/debug/atrium control --bind 127.0.0.1:7360 --data /tmp/atrium-control
# or: cd local-app && ./run.sh
```

Open <http://127.0.0.1:7360>. On first launch you can create a new mesh (you
become the administrator, with local password or OIDC) or see join instructions
for an existing mesh. Override with:

- `ATRIUM_APP_DIR` — local data/static/log directory
- `ATRIUM_APP_HOST` / `ATRIUM_APP_PORT` — bind address (default `127.0.0.1:7360`)
- `ATRIUM_COORDINATOR_URL` / `ATRIUM_INTERNAL_COORDINATOR_URL` — coordinator URL
- `ATRIUM_AUTH_MODE=local|hybrid|oidc`, `ATRIUM_OIDC_ISSUER`, `ATRIUM_OIDC_CLIENT_ID`
- `ATRIUM_STATIC_DIR` — override embedded frontend with a directory (dev)

### Frontend development

```bash
cd local-app/web
npm install
npm run dev     # http://127.0.0.1:5173, proxies /api to :7361
```

Rebuild the static bundle after frontend changes (and rebuild `atrium` so the
embedded copy updates):

```bash
npm run build   # writes ../server/static
```

`npm run build` runs `vue-tsc --noEmit` before Vite. Node 26+ is recommended
(the test script runs TypeScript directly via `node --test`).

## GUI app (Tauri)

`local-app/src-tauri/` wraps the same Vue UI in a native desktop window using
the operating system's webview (WebView2 on Windows, WKWebView on macOS,
WebKitGTK on Linux). It does not duplicate the frontend: the shell loads the
local client's UI at `http://127.0.0.1:7360` in production and uses the Vite
dev server on `:5173` during development. For the zero-trust architecture run
`atrium client run` (see `docs/zero-trust.md`); it serves the embedded Vue
bundle, decrypts files locally and proxies admin/auth routes to the server.

Prerequisites: Rust, Node 26+, and the Tauri CLI
(`cargo install tauri-cli --version "^2"` or `npx @tauri-apps/cli@latest`).
On Linux the usual Tauri system libraries are required (`libwebkit2gtk-4.1-dev`,
`libgtk-3-dev`, `librsvg2-dev`, `libssl-dev`, `patchelf`).

```bash
# Development (starts the Vite dev server, loads it in the native window)
cd local-app/src-tauri
tauri dev

# Run against the local node service
cargo run

# Build installers/bundles
tauri build
```

Tauri configuration lives in `local-app/src-tauri/tauri.conf.json`; app icons
are in `local-app/src-tauri/icons/`. Desktop packaging (Tauri shell) is
separate from the `atrium` release binary, which continues to build from the
root Cargo workspace.

### Android

On Android the Tauri app runs the Atrium client core in-process (Rust) and
serves the local UI/file API on `127.0.0.1:7360`. First launch shows a small
setup page (server URL, owner, optional key-file import); after saving it
restarts as the zero-trust client UI. See the `Release` workflow for CI builds (Linux/Windows binaries, Linux/macOS desktop apps, Android APK) (`atrium-android.apk`
asset) or build locally:

```bash
cd local-app/src-tauri
tauri android init --ci
tauri android build --debug --apk --target aarch64
```

Requires Android SDK/NDK, Java 17 and the Rust Android targets. This is an
early debug-signed preview build: the key is stored in the app-private data directory (OS keystore
integration and richer mobile setup UX are follow-up work), and background
sync is limited by Android's app lifecycle.

### macOS build

On macOS (Xcode CLT, Rust targets, Node 26+, Tauri CLI v2), build the `atrium`
binary and a universal Tauri `.app`/`.dmg` with `scripts/build-macos.sh`.
Sign/notarize by supplying `APPLE_SIGNING_IDENTITY` (and Apple ID/team secrets)
or produce an unsigned local build for testing. See
`docs/testing-environments.md` for running dev/test meshes alongside the live
mesh.

