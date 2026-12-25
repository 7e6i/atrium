#!/bin/sh
# Atrium component installer (Linux).
#
# One binary, independently enabled components:
#   client  - local key/crypto/sync + local UI (default on)
#   storage - encrypted blob store sharing disk space (default on)
#   server  - control plane + coordinator + rqlite (advanced/admin-gated, off by default)
#
# Interactive installs prompt for component selection. Non-interactive installs
# default to client,storage; override with ATRIUM_COMPONENTS=client,storage or
# flags --client/--no-client, --storage/--no-storage, --server/--no-server.
# Components can be added/removed later with `atrium components enable|disable`.
# Non-interactive preset: `--preset server|client|custom`.
#
#   Install the binary (no sudo):
#     curl -fsSL .../install.sh | sh
#   Configure components and install system services (requires sudo):
#     curl -fsSL .../install.sh | sudo sh
#   First server (bootstrap mesh admin):
#     curl -fsSL .../install.sh | sudo sh -s -- --server --no-client
#   Member device joining a mesh:
#     curl -fsSL .../install.sh | sudo sh -s -- --mesh-url http://<mesh-url> \
#       --owner <account> --token <mesh-join-token> --location <place>
#   Upgrade the binary (no sudo; restart services separately):
#     curl -fsSL .../install.sh | ATRIUM_UPGRADE=1 sh
#
set -eu

GITHUB_REPO="${ATRIUM_GITHUB_REPO:-7e6i/atrium}"
RUNNING_AS_ROOT=0
if [ "$(id -u)" -eq 0 ]; then
  RUNNING_AS_ROOT=1
  if [ -n "${SUDO_USER:-}" ] && [ "${SUDO_USER}" != "root" ]; then
    TARGET_USER="$SUDO_USER"
  else
    TARGET_USER="$(id -un)"
  fi
  TARGET_HOME="$(getent passwd "$TARGET_USER" 2>/dev/null | cut -d: -f6 || true)"
  [ -n "$TARGET_HOME" ] || TARGET_HOME="$(eval echo "~$TARGET_USER" 2>/dev/null || true)"
  [ -n "$TARGET_HOME" ] || TARGET_HOME="$HOME"
  TARGET_GROUP="$(id -gn "$TARGET_USER" 2>/dev/null || id -gn)"
  export HOME="$TARGET_HOME"
  export USER="$TARGET_USER"
  export LOGNAME="$TARGET_USER"
else
  TARGET_USER="$(id -un)"
  TARGET_HOME="$HOME"
  TARGET_GROUP="$(id -gn)"
fi

REPO="${ATRIUM_REPO:-https://github.com/${GITHUB_REPO}.git}"
SRC_DIR="${ATRIUM_SRC_DIR:-$HOME/.local/share/atrium}"
BIN_DIR="${ATRIUM_BIN_DIR:-$HOME/.local/bin}"
UPGRADE_ONLY=0
MESH_URL="${ATRIUM_MESH_URL:-}"
OWNER="${ATRIUM_OWNER:-}"
TOKEN="${ATRIUM_TOKEN:-}"
LOCATION="${ATRIUM_LOCATION:-}"
EDGE_BIND="${ATRIUM_EDGE_BIND:-}"
COMPONENTS="${ATRIUM_COMPONENTS:-}"
PRESET="${ATRIUM_PRESET:-}"
FLAG_CLIENT=""
FLAG_STORAGE=""
FLAG_SERVER=""
FLAG_DEV=""
FLAG_GUI=""
FLAG_CLIENT_DEV=""
FLAG_STORAGE_DEV=""
FLAG_SERVER_DEV=""
STORAGE_DIR="${ATRIUM_STORAGE_DIR:-}"
STORAGE_GB="${ATRIUM_STORAGE_GB:-}"
SYNC_DIR="${ATRIUM_SYNC_DIR:-}"
SERVER_CONFIG="${ATRIUM_NODE_CONFIG:-}"
while [ $# -gt 0 ]; do
  arg="$1"; shift
  case "$arg" in
    --upgrade) UPGRADE_ONLY=1 ;;
    --components=*) COMPONENTS="${arg#--components=}" ;;
    --components)
      [ $# -gt 0 ] || { printf 'error: --components needs a value\n' >&2; exit 1; }
      COMPONENTS="$1"; shift ;;
    --preset=*) PRESET="${arg#--preset=}" ;;
    --preset)
      [ $# -gt 0 ] || { printf 'error: --preset needs a value\n' >&2; exit 1; }
      PRESET="$1"; shift ;;
    --client) FLAG_CLIENT=1 ;;
    --no-client) FLAG_CLIENT=0 ;;
    --storage) FLAG_STORAGE=1 ;;
    --no-storage) FLAG_STORAGE=0 ;;
    --server) FLAG_SERVER=1 ;;
    --no-server) FLAG_SERVER=0 ;;
    --dev) FLAG_DEV=1 ;;
    --no-dev) FLAG_DEV=0 ;;
    --gui) FLAG_GUI=1 ;;
    --no-gui) FLAG_GUI=0 ;;
    --client-dev) FLAG_CLIENT_DEV=1 ;;
    --no-client-dev) FLAG_CLIENT_DEV=0 ;;
    --storage-dev) FLAG_STORAGE_DEV=1 ;;
    --no-storage-dev) FLAG_STORAGE_DEV=0 ;;
    --server-dev) FLAG_SERVER_DEV=1 ;;
    --no-server-dev) FLAG_SERVER_DEV=0 ;;
    --storage-dir=*) STORAGE_DIR="${arg#--storage-dir=}" ;;
    --storage-dir)
      [ $# -gt 0 ] || { printf 'error: --storage-dir needs a value\n' >&2; exit 1; }
      STORAGE_DIR="$1"; shift ;;
    --storage-gb=*) STORAGE_GB="${arg#--storage-gb=}" ;;
    --storage-gb)
      [ $# -gt 0 ] || { printf 'error: --storage-gb needs a value\n' >&2; exit 1; }
      STORAGE_GB="$1"; shift ;;
    --sync-dir=*) SYNC_DIR="${arg#--sync-dir=}" ;;
    --sync-dir)
      [ $# -gt 0 ] || { printf 'error: --sync-dir needs a value\n' >&2; exit 1; }
      SYNC_DIR="$1"; shift ;;
    --server-config=*) SERVER_CONFIG="${arg#--server-config=}" ;;
    --server-config)
      [ $# -gt 0 ] || { printf 'error: --server-config needs a value\n' >&2; exit 1; }
      SERVER_CONFIG="$1"; shift ;;
    --mesh-url=*) MESH_URL="${arg#--mesh-url=}" ;;
    --mesh-url)
      [ $# -gt 0 ] || { printf 'error: --mesh-url needs a value\n' >&2; exit 1; }
      MESH_URL="$1"; shift ;;
    --owner=*) OWNER="${arg#--owner=}" ;;
    --owner)
      [ $# -gt 0 ] || { printf 'error: --owner needs a value\n' >&2; exit 1; }
      OWNER="$1"; shift ;;
    --token=*) TOKEN="${arg#--token=}" ;;
    --token)
      [ $# -gt 0 ] || { printf 'error: --token needs a value\n' >&2; exit 1; }
      TOKEN="$1"; shift ;;
    --location=*) LOCATION="${arg#--location=}" ;;
    --location)
      [ $# -gt 0 ] || { printf 'error: --location needs a value\n' >&2; exit 1; }
      LOCATION="$1"; shift ;;
    --entry) EDGE_BIND="0.0.0.0:80" ;;
    --entry-port=*) EDGE_BIND="0.0.0.0:${arg#--entry-port=}" ;;
    --entry-port)
      [ $# -gt 0 ] || { printf 'error: --entry-port needs a value\n' >&2; exit 1; }
      EDGE_BIND="0.0.0.0:$1"; shift ;;
    --role=*|--role|--first-node|--first-node=*) ;;
    *) ;;
  esac
done
if [ "${ATRIUM_UPGRADE:-0}" = "1" ]; then UPGRADE_ONLY=1; fi

if [ -n "$SERVER_CONFIG" ]; then
  CONFIG_PATH="$SERVER_CONFIG"
elif [ -n "${XDG_CONFIG_HOME:-}" ]; then
  CONFIG_PATH="$XDG_CONFIG_HOME/atrium/node.json"
else
  CONFIG_PATH="$HOME/.config/atrium/node.json"
fi
SERVICE_USER="$TARGET_USER"
SERVICE_GROUP="$TARGET_GROUP"

log() { printf '\n==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
fix_ownership() {
  [ "$RUNNING_AS_ROOT" -eq 1 ] || return 0
  [ "$TARGET_USER" != "root" ] || return 0
  for p in "$BIN_DIR" "$HOME/.config/atrium" "$HOME/.local/share/atrium" "$HOME/.cache/atrium" "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor" "$HOME/.atrium" "$HOME/atrium-data" "$HOME/atrium-data-dev" "$HOME/Atrium" "$HOME/Atrium-dev" ${STORAGE_DIR:+"$STORAGE_DIR"} ${SYNC_DIR:+"$SYNC_DIR"} ${DEV_STORAGE_DIR:+"$DEV_STORAGE_DIR"} ${DEV_SYNC_DIR:+"$DEV_SYNC_DIR"}; do
    [ -n "$p" ] && [ -e "$p" ] && chown -R "$TARGET_USER:$TARGET_GROUP" "$p" 2>/dev/null || true
  done
}
trap fix_ownership EXIT


as_root() {
  if [ "$(id -u)" -eq 0 ]; then
    "$@"
  else
    command -v sudo >/dev/null 2>&1 || die "sudo is required to install system services"
    sudo "$@"
  fi
}

IN_REPO=0
if [ -f "./Cargo.toml" ] && [ -d "./crates/atrium" ]; then
  IN_REPO=1
fi

DATA_DIR="${ATRIUM_DATA_DIR:-$HOME/.local/share/atrium}"
CONTROL_BIND="${ATRIUM_CONTROL_BIND:-0.0.0.0:7361}"
COORD_BIND="${ATRIUM_COORD_BIND:-0.0.0.0:7362}"
RQLITE_VERSION="${ATRIUM_RQLITE_VERSION:-v10.10.2}"
REPLICATION="${ATRIUM_REPLICATION:-3}"
DEV_BIN="$BIN_DIR/atrium-dev"

if [ -t 0 ]; then
  HAVE_TTY=1
elif ( : </dev/tty ) 2>/dev/null && ( : >/dev/tty ) 2>/dev/null; then
  HAVE_TTY=1
else
  HAVE_TTY=0
fi

wait_url() {
  url="$1"; tries="${2:-200}"; i=0
  while [ "$i" -lt "$tries" ]; do
    if curl -sf --max-time 2 "$url" >/dev/null 2>&1; then return 0; fi
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

install_gui_binary() {
  if [ -n "${ATRIUM_GUI_BINARY:-}" ] && [ -f "${ATRIUM_GUI_BINARY}" ]; then
    install -m 0755 "${ATRIUM_GUI_BINARY}" "$BIN_DIR/atrium-gui"
    log "Installed $BIN_DIR/atrium-gui (from ${ATRIUM_GUI_BINARY})"
    return 0
  fi
  tmpdir="$(mktemp -d)"
  url="${ATRIUM_GUI_URL:-https://github.com/${GITHUB_REPO}/releases/latest/download/atrium-gui-linux-x86_64}"
  if curl -fsSL --retry 3 --connect-timeout 20 "$url" -o "$tmpdir/atrium-gui" && [ -s "$tmpdir/atrium-gui" ]; then
    chmod +x "$tmpdir/atrium-gui"
    install -m 0755 "$tmpdir/atrium-gui" "$BIN_DIR/atrium-gui"
    rm -rf "$tmpdir"
    log "Installed $BIN_DIR/atrium-gui"
    return 0
  fi
  rm -rf "$tmpdir"
  log "warning: could not download Tauri GUI app from $url; browser UI will still work"
  return 1
}

install_rqlite() {
  if [ -x "$BIN_DIR/rqlited" ] && [ "${ATRIUM_FORCE_RQLITE:-0}" != "1" ]; then
    log "Using existing $BIN_DIR/rqlited"
    return 0
  fi
  [ "$(uname -s)" = "Linux" ] || die "rqlite auto-install supports Linux; install rqlited manually"
  rqlite_url="https://github.com/rqlite/rqlite/releases/download/${RQLITE_VERSION}/rqlite-${RQLITE_VERSION}-linux-amd64.tar.gz"
  log "Downloading rqlite ${RQLITE_VERSION}"
  tmp="$(mktemp -d)"
  if ! curl -fsSL --retry 6 --retry-all-errors --retry-delay 3 --connect-timeout 20 "$rqlite_url" -o "$tmp/rqlite.tar.gz"; then
    rm -rf "$tmp"
    die "could not download rqlite from $rqlite_url; set ATRIUM_RQLITE_VERSION or install rqlited manually"
  fi
  tar -xzf "$tmp/rqlite.tar.gz" -C "$tmp"
  install -m 0755 "$tmp/rqlite-${RQLITE_VERSION}-linux-amd64/rqlited" "$BIN_DIR/rqlited"
  install -m 0755 "$tmp/rqlite-${RQLITE_VERSION}-linux-amd64/rqlite" "$BIN_DIR/rqlite" 2>/dev/null || true
  rm -rf "$tmp"
  log "Installed $BIN_DIR/rqlited"
}

install_dev_binary() {
  if [ -n "${ATRIUM_DEV_BINARY:-}" ] && [ -f "${ATRIUM_DEV_BINARY}" ]; then
    install -m 0755 "${ATRIUM_DEV_BINARY}" "$DEV_BIN"
    log "Installed $DEV_BIN (from ${ATRIUM_DEV_BINARY})"
    return 0
  fi
  if [ "${downloaded:-0}" -eq 0 ] && [ -x "$BIN_DIR/atrium" ]; then
    install -m 0755 "$BIN_DIR/atrium" "$DEV_BIN"
    log "Installed $DEV_BIN (dev build from current source)"
    return 0
  fi
  tmpdir="$(mktemp -d)"
  dev_url="${ATRIUM_DEV_DOWNLOAD_URL:-https://github.com/${GITHUB_REPO}/releases/download/dev-latest/atrium-linux-x86_64}"
  log "Downloading dev Linux atrium build from $dev_url"
  if curl -fsSL --retry 3 --connect-timeout 20 "$dev_url" -o "$tmpdir/atrium-dev" && [ -s "$tmpdir/atrium-dev" ]; then
    chmod +x "$tmpdir/atrium-dev"
    install -m 0755 "$tmpdir/atrium-dev" "$DEV_BIN"
    rm -rf "$tmpdir"
    log "Installed $DEV_BIN (dev channel)"
    return 0
  fi
  rm -rf "$tmpdir"
  die "could not download dev binary from $dev_url (set ATRIUM_DEV_BINARY or ATRIUM_DEV_DOWNLOAD_URL)"
}

mkdir -p "$BIN_DIR"

# ---------------------------------------------------------------- binary ----
downloaded=0
if [ -n "${ATRIUM_BINARY:-}" ] && [ -f "${ATRIUM_BINARY}" ]; then
  install -m 0755 "${ATRIUM_BINARY}" "$BIN_DIR/atrium"
  downloaded=1
  log "Installed $BIN_DIR/atrium (from ${ATRIUM_BINARY})"
fi
if [ "$downloaded" -eq 0 ] && { [ "$IN_REPO" -eq 0 ] || [ "$UPGRADE_ONLY" -eq 1 ]; } \
   && [ "${ATRIUM_BUILD_FROM_SOURCE:-0}" != "1" ] \
   && [ "$(uname -s)" = "Linux" ] && [ "$(uname -m)" = "x86_64" ]; then
  tmpdir="$(mktemp -d)"
  github_bin="${ATRIUM_DOWNLOAD_URL:-https://github.com/${GITHUB_REPO}/releases/latest/download/atrium-linux-x86_64}"
  log "Downloading Linux atrium build from $github_bin"
  if curl -fsSL "$github_bin" -o "$tmpdir/atrium" && [ -s "$tmpdir/atrium" ]; then
    chmod +x "$tmpdir/atrium"
    install -m 0755 "$tmpdir/atrium" "$BIN_DIR/atrium"
    rm -rf "$tmpdir"
    downloaded=1
    log "Installed $BIN_DIR/atrium (prebuilt from GitHub)"
  else
    rm -rf "$tmpdir"
    log "Could not download prebuilt binary; falling back to building from source"
  fi
fi

if [ "$downloaded" -eq 0 ]; then
  command -v git >/dev/null 2>&1 || die "git is required"
  command -v curl >/dev/null 2>&1 || die "curl is required"
  if ! command -v cargo >/dev/null 2>&1; then
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
      PATH="$HOME/.cargo/bin:$PATH"; export PATH
    else
      log "Rust not found; installing rustup (minimal profile)"
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
      PATH="$HOME/.cargo/bin:$PATH"; export PATH
    fi
  fi
  command -v cc >/dev/null 2>&1 || die "A C compiler/linker (cc) is required to build."
  if [ "$IN_REPO" -eq 1 ]; then SRC_DIR="$(pwd)"; fi
  if [ -f "$SRC_DIR/Cargo.toml" ]; then
    log "Updating source in $SRC_DIR"
    if [ -d "$SRC_DIR/.git" ]; then git -C "$SRC_DIR" pull --ff-only || true; fi
  else
    log "Cloning $REPO into $SRC_DIR"
    mkdir -p "$(dirname "$SRC_DIR")"
    git clone --depth 1 "$REPO" "$SRC_DIR"
  fi
  log "Building atrium (release)"
  cd "$SRC_DIR"
  cargo build --release --locked -p atrium
  install -m 0755 target/release/atrium "$BIN_DIR/atrium"
  log "Installed $BIN_DIR/atrium (built from source)"
fi

case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) log "Note: $BIN_DIR is not in PATH. Add it with: export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac


if [ "$RUNNING_AS_ROOT" -ne 1 ]; then
  if [ "$UPGRADE_ONLY" -eq 1 ]; then
    version="$("$BIN_DIR/atrium" --version 2>/dev/null || true)"
    log "Upgraded $BIN_DIR/atrium ${version:+($version)}"
    if [ -x "$DEV_BIN" ]; then
      install_dev_binary || log "warning: could not update $DEV_BIN"
    fi
    log "System services require elevated privileges. Restart them with:"
    printf '  sudo %s components restart\n' "$BIN_DIR/atrium"
    exit 0
  fi
  log "Installed $BIN_DIR/atrium"
  log "Configure components and install system services by re-running the installer with sudo:"
  printf '  curl -fsSL https://raw.githubusercontent.com/%s/main/install.sh | sudo sh\n' "$GITHUB_REPO"
  log "Or run component commands with sudo, for example:"
  printf '  sudo %s/atrium components enable server --bootstrap\n' "$BIN_DIR"
  exit 0
fi

COMPONENTS_REGISTRY="${ATRIUM_COMPONENTS_FILE:-$HOME/.config/atrium/components.json}"
CONFIG_DEV_PATH="${ATRIUM_NODE_DEV_CONFIG:-$HOME/.config/atrium/node-dev.json}"

if [ "$UPGRADE_ONLY" -eq 1 ]; then
  version="$("$BIN_DIR/atrium" --version 2>/dev/null || true)"
  log "Upgraded $BIN_DIR/atrium ${version:+($version)}"
  if [ -x "$DEV_BIN" ]; then
    install_dev_binary || log "warning: could not update $DEV_BIN"
  fi
  if [ -x "$BIN_DIR/atrium" ]; then
    "$BIN_DIR/atrium" components restart >/dev/null 2>&1 || true
  fi
  exit 0
fi

if [ -z "${ATRIUM_SKIP_SETUP:-}" ] && [ "$IN_REPO" -eq 1 ] && [ -z "$MESH_URL" ] && [ -z "${ATRIUM_FORCE_SETUP:-}" ] \
   && [ -z "$COMPONENTS" ] && [ -z "$PRESET" ] && [ -z "$FLAG_CLIENT" ] && [ -z "$FLAG_STORAGE" ] && [ -z "$FLAG_SERVER" ]; then
  # Local checkout without explicit mode: just install the binary.
  log "Installed $BIN_DIR/atrium from the checkout (set ATRIUM_FORCE_SETUP=1 to configure this machine)"
  exit 0
fi

# ------------------------------------------------------ component selection ----
host="$(hostname 2>/dev/null | cut -d. -f1 || echo node)"
[ -n "$host" ] || host=node
NODE_ID="$host"
[ -n "$LOCATION" ] || LOCATION="default"
[ -n "$OWNER" ] || OWNER="default"

HAS_EXISTING=0
if [ -f "$COMPONENTS_REGISTRY" ]; then HAS_EXISTING=1; fi

ask_component() {
  prompt="$1"; default="$2"; answer=""
  if [ "$HAVE_TTY" -eq 1 ]; then
    if [ "$default" = 1 ]; then
      printf '\n\t%s [Y/n] ' "$prompt" >/dev/tty
    else
      printf '\n\t%s [y/N] ' "$prompt" >/dev/tty
    fi
    read -r answer </dev/tty || answer=""
  fi
  [ -n "$answer" ] || answer="$default"
  case "$answer" in
    1|y|Y|yes|YES|true|TRUE) COMPONENT_ANSWER=1 ;;
    0|n|N|no|NO|false|FALSE) COMPONENT_ANSWER=0 ;;
    *) COMPONENT_ANSWER="$default" ;;
  esac
}

normalize_preset() {
  case "$(printf '%s' "$1" | tr 'A-Z' 'a-z' | tr -d ' ')" in
    client|laptop) printf 'client' ;;
    server) printf 'server' ;;
    custom) printf 'custom' ;;
    "") printf '' ;;
    *) die "unknown preset '$1' (expected server, client or custom)" ;;
  esac
}

apply_preset_defaults() {
  case "$1" in
    server) client=0; storage=1; server=1; gui=0 ;;
    client) client=1; storage=0; server=0; gui=1 ;;
    *) client=1; storage=1; server=0; gui=1 ;;
  esac
}

ask_starting_point() {
  while :; do
    printf '\n\tSet up this machine as:\n\t  1) Server - control plane + storage\n\t  2) Client - local file sync + GUI\n\t  3) Custom - choose components individually\n\tChoose a starting point [1/2/3] (default 2): ' >/dev/tty
    if ! IFS= read -r answer </dev/tty; then
      INTERACTIVE_PRESET="client"
      return
    fi
    case "$(printf '%s' "$answer" | tr 'A-Z' 'a-z' | tr -d ' ')" in
      ""|2|client|laptop) INTERACTIVE_PRESET="client"; return ;;
      1|server) INTERACTIVE_PRESET="server"; return ;;
      3|custom) INTERACTIVE_PRESET="custom"; return ;;
      *) printf '\tEnter 1, 2, or 3.\n' >/dev/tty ;;
    esac
  done
}

[ -n "$PRESET" ] && PRESET="$(normalize_preset "$PRESET")"

client=0; storage=0; server=0; gui=0
client_dev=0; storage_dev=0; server_dev=0
if [ -n "$COMPONENTS" ]; then
  # explicit list, e.g. client,storage or server-dev,storage-dev
  old_ifs="$IFS"; IFS=,
  for c in $COMPONENTS; do
    case "$(printf '%s' "$c" | tr 'A-Z' 'a-z' | tr -d ' ')" in
      client) client=1 ;;
      storage) storage=1 ;;
      server) server=1 ;;
      gui) gui=1 ;;
      client-dev) client_dev=1 ;;
      storage-dev) storage_dev=1 ;;
      server-dev) server_dev=1 ;;
      ""|none) ;;
      *) die "unknown component in ATRIUM_COMPONENTS: $c" ;;
    esac
  done
  IFS="$old_ifs"
elif [ -n "$FLAG_CLIENT" ] || [ -n "$FLAG_STORAGE" ] || [ -n "$FLAG_SERVER" ] || [ -n "$FLAG_GUI" ] || [ -n "$FLAG_CLIENT_DEV" ] || [ -n "$FLAG_STORAGE_DEV" ] || [ -n "$FLAG_SERVER_DEV" ] || { [ -z "$PRESET" ] && [ -n "$FLAG_DEV" ]; }; then
  client="${FLAG_CLIENT:-1}"
  storage="${FLAG_STORAGE:-1}"
  server="${FLAG_SERVER:-0}"
  gui="${FLAG_GUI:-$client}"
  client_dev="${FLAG_CLIENT_DEV:-${FLAG_DEV:-0}}"
  storage_dev="${FLAG_STORAGE_DEV:-${FLAG_DEV:-0}}"
  server_dev="${FLAG_SERVER_DEV:-${FLAG_DEV:-0}}"
elif [ -n "$PRESET" ]; then
  log "Using preset: $PRESET"
  apply_preset_defaults "$PRESET"
  if [ "${FLAG_DEV:-0}" = 1 ] || [ -n "${ATRIUM_DEV_COMPONENTS:-}" ]; then
    client_dev=1; storage_dev=1; server_dev=1
  fi
elif [ "$HAS_EXISTING" -eq 1 ]; then
  log "Found existing component selection in $COMPONENTS_REGISTRY; preserving it (pass --components=... or --preset=... to change it, or move the file to re-run the prompts)"
  current="$("$BIN_DIR/atrium" components current 2>/dev/null || true)"
  old_ifs="$IFS"; IFS=,
  for c in $current; do
    case "$c" in
      client) client=1 ;;
      storage) storage=1 ;;
      server) server=1 ;;
      gui) gui=1 ;;
      client-dev) client_dev=1 ;;
      storage-dev) storage_dev=1 ;;
      server-dev) server_dev=1 ;;
    esac
  done
  IFS="$old_ifs"
elif [ "$HAVE_TTY" -eq 1 ]; then
  log "Select Atrium components to install"
  ask_starting_point
  case "$INTERACTIVE_PRESET" in
    server) client_default=0; storage_default=1; server_default=1 ;;
    client) client_default=1; storage_default=0; server_default=0 ;;
    *) client_default=1; storage_default=1; server_default=0 ;;
  esac
  printf '\tSee docs/components.md for more details.\n' >/dev/tty
  ask_component "Install Client (local file sync)?" "$client_default"
  client="$COMPONENT_ANSWER"
  ask_component "Install Storage (share space with the mesh)?" "$storage_default"
  storage="$COMPONENT_ANSWER"
  ask_component "Install Server (control plane/coordination)?" "$server_default"
  server="$COMPONENT_ANSWER"
  ask_component "Install GUI (management app)?" "$client"
  gui="$COMPONENT_ANSWER"
  ask_component "Install dev components (client-dev, storage-dev, server-dev)?" 0
  if [ "$COMPONENT_ANSWER" = 1 ]; then
    client_dev=1; storage_dev=1; server_dev=1
  fi
else
  client=1; storage=1; server=0; gui=1
  if [ "${FLAG_DEV:-0}" = 1 ] || [ -n "${ATRIUM_DEV_COMPONENTS:-}" ]; then
    client_dev=1; storage_dev=1; server_dev=1
  fi
fi

if [ "$client_dev" -eq 1 ] || [ "$storage_dev" -eq 1 ] || [ "$server_dev" -eq 1 ]; then
  install_dev_binary
fi

# ------------------------------------------------------------------ components ----
if [ "$server" -eq 1 ] || [ "$server_dev" -eq 1 ]; then
  install_rqlite
fi
if [ "$server" -eq 1 ]; then
  set -- --listen "$CONTROL_BIND" --coord-listen "$COORD_BIND"
  if [ -f "$CONFIG_PATH" ] && [ -z "$MESH_URL" ]; then
    set -- "$@" --config "$CONFIG_PATH"
  else
    set -- "$@" --bootstrap --location "$LOCATION" --id "$NODE_ID"
  fi
  if [ -n "$EDGE_BIND" ]; then
    set -- "$@" --edge-bind "$EDGE_BIND"
  fi
  "$BIN_DIR/atrium" components enable server "$@" || die "failed to enable server component"
fi

if [ "$server_dev" -eq 1 ]; then
  set -- --listen 0.0.0.0:7461 --coord-listen 0.0.0.0:7462 --edge-bind 127.0.0.1:8080
  if [ -f "$CONFIG_DEV_PATH" ]; then
    set -- "$@" --config "$CONFIG_DEV_PATH"
  else
    set -- "$@" --bootstrap --location "$LOCATION" --id "${NODE_ID}-dev"
  fi
  "$DEV_BIN" components enable server-dev "$@" || die "failed to enable server-dev component"
fi

if [ "$client" -eq 1 ]; then
  if [ "$HAS_EXISTING" -eq 1 ] && [ "$client" -eq 1 ] && [ -z "$SYNC_DIR" ] && [ -z "$MESH_URL" ] && [ -z "$FLAG_CLIENT" ]; then
    "$BIN_DIR/atrium" components enable client || die "failed to enable client component"
  else
    if [ -z "$SYNC_DIR" ]; then
      SYNC_DIR="$HOME/Atrium"
    fi
    if [ -z "$MESH_URL" ] && [ "$HAVE_TTY" -eq 1 ]; then
      printf '\n\tConfigure client\n\tServer URL [http://127.0.0.1:7361]: ' >/dev/tty
      read -r answer </dev/tty || answer=""
      [ -n "$answer" ] && MESH_URL="$answer"
    fi
    mkdir -p "$SYNC_DIR"
    CLIENT_SERVER_URL="${MESH_URL:-http://127.0.0.1:7361}"
    set -- enable client --server "$CLIENT_SERVER_URL" --volume "$SYNC_DIR" --listen 127.0.0.1:7360
    if [ -n "$MESH_URL" ]; then
      set -- "$@" --coordinator "$MESH_URL"
    elif [ "$server" -eq 1 ]; then
      set -- "$@" --coordinator http://127.0.0.1:7362
    fi
    "$BIN_DIR/atrium" components "$@" || die "failed to enable client component"
  fi
fi

if [ "$gui" -eq 1 ]; then
  install_gui_binary || true
  "$BIN_DIR/atrium" components enable gui || die "failed to enable gui component"
elif [ "$HAS_EXISTING" -eq 1 ]; then
  "$BIN_DIR/atrium" components disable gui >/dev/null 2>&1 || true
fi

if [ "$client_dev" -eq 1 ]; then
  DEV_SYNC_DIR="${ATRIUM_SYNC_DEV_DIR:-$HOME/Atrium-dev}"
  mkdir -p "$DEV_SYNC_DIR"
  if [ -n "$MESH_URL" ]; then
    DEV_COORD="$MESH_URL"
  elif [ "$server_dev" -eq 1 ]; then
    DEV_COORD="http://127.0.0.1:7462"
  else
    DEV_COORD="http://127.0.0.1:7462"
  fi
  if [ "$server_dev" -eq 1 ]; then
    DEV_CLIENT_SERVER="http://127.0.0.1:7461"
  elif [ -n "$MESH_URL" ]; then
    DEV_CLIENT_SERVER="$MESH_URL"
  else
    DEV_CLIENT_SERVER="http://127.0.0.1:7461"
  fi
  "$DEV_BIN" components enable client-dev --server "$DEV_CLIENT_SERVER" \
    --coordinator "$DEV_COORD" --volume "$DEV_SYNC_DIR" --listen 127.0.0.1:7460 || die "failed to enable client-dev component"
fi

if [ "$storage" -eq 1 ]; then
  if [ "$HAS_EXISTING" -eq 1 ] && [ "$storage" -eq 1 ] && [ -z "$STORAGE_DIR" ] && [ -z "$STORAGE_GB" ] && [ -z "$FLAG_STORAGE" ]; then
    "$BIN_DIR/atrium" components enable storage || die "failed to enable storage component"
  else
    if [ -z "$STORAGE_DIR" ]; then
      STORAGE_DIR="$HOME/atrium-data"
    fi
    if [ -z "$STORAGE_GB" ]; then
      STORAGE_GB=100
    fi
    if [ "$HAVE_TTY" -eq 1 ] && [ -z "${ATRIUM_STORAGE_DIR:-}" ] && [ -z "${ATRIUM_STORAGE_GB:-}" ]; then
      printf '\n\tConfigure defaults (can change later). See docs/config.md for more details.\n' >/dev/tty
      printf '\n\tStorage volume [%s]: ' "$STORAGE_DIR" >/dev/tty
      read -r answer </dev/tty || answer=""
      [ -n "$answer" ] && STORAGE_DIR="$answer"
      printf '\n\tStorage capacity (GiB) [%s]: ' "$STORAGE_GB" >/dev/tty
      read -r answer </dev/tty || answer=""
      [ -n "$answer" ] && STORAGE_GB="$answer"
    fi
    mkdir -p "$STORAGE_DIR"
    STORAGE_BYTES=$((STORAGE_GB * 1024 * 1024 * 1024))
    if [ -n "$MESH_URL" ]; then
      COORD_URL="$MESH_URL"
    elif [ "$server" -eq 1 ]; then
      COORD_URL="http://127.0.0.1:7362"
    else
      COORD_URL="${MESH_URL:-http://127.0.0.1:7362}"
    fi
    set -- enable storage --id "$NODE_ID" --coordinator "$COORD_URL" --owner "$OWNER" \
      --volume "$STORAGE_DIR=$STORAGE_BYTES" --location "$LOCATION"
    if [ -n "$MESH_URL" ]; then
      set -- "$@" --control "$MESH_URL"
    elif [ "$server" -eq 1 ]; then
      set -- "$@" --control "http://127.0.0.1:7361"
    fi
    "$BIN_DIR/atrium" components "$@" || die "failed to enable storage component"
  fi
fi

if [ "$storage_dev" -eq 1 ]; then
  DEV_STORAGE_DIR="${ATRIUM_STORAGE_DEV_DIR:-$HOME/atrium-data-dev}"
  DEV_STORAGE_GB="${ATRIUM_STORAGE_DEV_GB:-10}"
  mkdir -p "$DEV_STORAGE_DIR"
  DEV_STORAGE_BYTES=$((DEV_STORAGE_GB * 1024 * 1024 * 1024))
  if [ -n "$MESH_URL" ]; then
    DEV_COORD="$MESH_URL"
  elif [ "$server_dev" -eq 1 ]; then
    DEV_COORD="http://127.0.0.1:7462"
  else
    DEV_COORD="http://127.0.0.1:7462"
  fi
  set -- enable storage-dev --id "${NODE_ID}-dev" --coordinator "$DEV_COORD" --owner "$OWNER" \
    --volume "$DEV_STORAGE_DIR=$DEV_STORAGE_BYTES" --location "$LOCATION"
  if [ -n "$MESH_URL" ]; then
    set -- "$@" --control "$MESH_URL"
  elif [ "$server_dev" -eq 1 ]; then
    set -- "$@" --control "http://127.0.0.1:7461"
  fi
  "$DEV_BIN" components "$@" || die "failed to enable storage-dev component"
fi

fix_ownership
log "Atrium components installed"
"$BIN_DIR/atrium" components status || true
printf '\n'
printf '  Client UI:    http://127.0.0.1:7360 (when client is enabled)\n'
printf '  Server admin: http://127.0.0.1:7361 (when server is enabled)\n'
printf '  Client-dev:   http://127.0.0.1:7460 (when client-dev is enabled)\n'
printf '  Server-dev:   http://127.0.0.1:7461 (when server-dev is enabled)\n'
printf '  Add/remove later: %s components enable|disable client|storage|server|gui|*-dev\n' "$BIN_DIR/atrium"
