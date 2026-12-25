#!/usr/bin/env bash
# Atrium installer for macOS (launchd system LaunchDaemons by default, or
# per-user LaunchAgents with --user-services).
# Components: client (default on), storage (default on), server (default off),
# plus optional dev copies: client-dev, storage-dev, server-dev (ports +100).
#
#   scripts/install-macos.sh [--preset server|client|custom] [--components client,storage] [--dev]
#       [--mesh-url http://host:7461] [--owner USER] [--location home]
#       [--sync-dir ~/Atrium] [--storage-dir ~/atrium-data] [--storage-gb 100]
#
# Server needs rqlited on PATH (e.g. built from rqlite source or brew).
set -euo pipefail

COMPONENTS="${ATRIUM_COMPONENTS:-}"
PRESET="${ATRIUM_PRESET:-}"
SERVICE_SCOPE="${ATRIUM_SERVICE_SCOPE:-}"
UPGRADE_ONLY=0
FLAG_CLIENT=""; FLAG_STORAGE=""; FLAG_SERVER=""; FLAG_DEV=""; FLAG_GUI=""
MESH_URL="${ATRIUM_MESH_URL:-}"
OWNER="${ATRIUM_OWNER:-default}"
LOCATION="${ATRIUM_LOCATION:-default}"
SYNC_DIR="${ATRIUM_SYNC_DIR:-$HOME/Atrium}"
STORAGE_DIR="${ATRIUM_STORAGE_DIR:-$HOME/atrium-data}"
STORAGE_GB="${ATRIUM_STORAGE_GB:-100}"
SERVER_CONFIG=""
BIN_DIR="${ATRIUM_BIN_DIR:-$HOME/.local/bin}"

log() { printf '\n==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
as_root() { if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi; }

while [ $# -gt 0 ]; do
  arg="$1"; shift
  case "$arg" in
    --components=*) COMPONENTS="${arg#--components=}" ;;
    --components) COMPONENTS="${1:-}"; shift ;;
    --preset=*) PRESET="${arg#--preset=}" ;;
    --preset) PRESET="${1:-}"; shift ;;
    --client) FLAG_CLIENT=1 ;;
    --no-client) FLAG_CLIENT=0 ;;
    --storage) FLAG_STORAGE=1 ;;
    --no-storage) FLAG_STORAGE=0 ;;
    --server) FLAG_SERVER=1 ;;
    --no-server) FLAG_SERVER=0 ;;
    --gui) FLAG_GUI=1 ;;
    --no-gui) FLAG_GUI=0 ;;
    --dev) FLAG_DEV=1 ;;
    --no-dev) FLAG_DEV=0 ;;
    --mesh-url=*) MESH_URL="${arg#--mesh-url=}" ;;
    --mesh-url) MESH_URL="${1:-}"; shift ;;
    --owner=*) OWNER="${arg#--owner=}" ;;
    --owner) OWNER="${1:-}"; shift ;;
    --location=*) LOCATION="${arg#--location=}" ;;
    --location) LOCATION="${1:-}"; shift ;;
    --sync-dir=*) SYNC_DIR="${arg#--sync-dir=}" ;;
    --sync-dir) SYNC_DIR="${1:-}"; shift ;;
    --storage-dir=*) STORAGE_DIR="${arg#--storage-dir=}" ;;
    --storage-dir) STORAGE_DIR="${1:-}"; shift ;;
    --storage-gb=*) STORAGE_GB="${arg#--storage-gb=}" ;;
    --storage-gb) STORAGE_GB="${1:-}"; shift ;;
    --server-config=*) SERVER_CONFIG="${arg#--server-config=}" ;;
    --server-config) SERVER_CONFIG="${1:-}"; shift ;;
    --upgrade) UPGRADE_ONLY=1 ;;
    --system-services|--system) SERVICE_SCOPE=system ;;
    --user-services|--user) SERVICE_SCOPE=user ;;
    --service-scope=*) SERVICE_SCOPE="${arg#--service-scope=}" ;;
    --service-scope) SERVICE_SCOPE="${1:-}"; shift ;;
    *) die "unknown argument: $arg" ;;
  esac
done

if [ "$(uname -s)" != "Darwin" ]; then
  echo "warning: this installer targets macOS; running on $(uname -s) writes plists that will not be loaded." >&2
fi

# Service scope: system LaunchDaemons are the default. If sudo cannot
# authenticate, continue with per-user LaunchAgents.
[ -n "$SERVICE_SCOPE" ] || SERVICE_SCOPE="system"
case "$(printf '%s' "$SERVICE_SCOPE" | tr 'A-Z' 'a-z')" in
  system|user) SERVICE_SCOPE="$(printf '%s' "$SERVICE_SCOPE" | tr 'A-Z' 'a-z')" ;;
  *) die "unknown service scope '$SERVICE_SCOPE' (expected system or user)" ;;
esac
if [ "$SERVICE_SCOPE" = "system" ] && [ "$(id -u)" -ne 0 ]; then
  if command -v sudo >/dev/null 2>&1; then
    if ! sudo -v; then
      log "Could not authenticate sudo; continuing with per-user LaunchAgents."
      log "Re-run with --system-services later to move to system LaunchDaemons."
      SERVICE_SCOPE="user"
    fi
  else
    log "warning: sudo is not installed; using per-user LaunchAgents for this install."
    SERVICE_SCOPE="user"
  fi
fi
log "Service scope: $SERVICE_SCOPE"

# Locate/build atrium binary.
if [ -n "${ATRIUM_BIN:-}" ] && [ -x "$ATRIUM_BIN" ]; then
  BIN="$ATRIUM_BIN"
elif [ -x "$BIN_DIR/atrium" ]; then
  BIN="$BIN_DIR/atrium"
elif [ -f "$(dirname "$0")/../Cargo.toml" ]; then
  log "Building atrium release binary"
  (cd "$(dirname "$0")/.." && cargo build --release -p atrium)
  BIN="$(cd "$(dirname "$0")/.." && pwd)/target/release/atrium"
  mkdir -p "$BIN_DIR"
  install -m 0755 "$BIN" "$BIN_DIR/atrium"
  BIN="$BIN_DIR/atrium"
elif command -v atrium >/dev/null 2>&1; then
  BIN="$(command -v atrium)"
else
  die "atrium binary not found (set ATRIUM_BIN, build with cargo, or install to $BIN_DIR)"
fi
log "Using atrium binary: $BIN"
DEV_BIN="${ATRIUM_DEV_BIN:-$BIN_DIR/atrium-dev}"
if [ "$UPGRADE_ONLY" -eq 1 ]; then
  if [ "$SERVICE_SCOPE" = "system" ]; then
    as_root launchctl kickstart -k system/net.atrium.client 2>/dev/null || true
  else
    launchctl kickstart -k "gui/$(id -u)/net.atrium.client" 2>/dev/null || true
  fi
fi

ask_yn() {
  prompt="$1"; default="$2"; answer=""
  if [ -t 0 ]; then
    if [ "$default" = 1 ]; then printf '%s [Y/n] ' "$prompt"; else printf '%s [y/N] ' "$prompt"; fi
    read -r answer
  fi
  [ -n "$answer" ] || answer="$default"
  case "$answer" in
    y|Y|yes|YES|1|true|TRUE) ANSWER=1 ;;
    n|N|no|NO|0|false|FALSE) ANSWER=0 ;;
    *) ANSWER="$default" ;;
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
    printf '\n\tSet up this machine as:\n\t  1) Server - control plane + storage\n\t  2) Client - local file sync + GUI\n\t  3) Custom - choose components individually\n\tChoose a starting point [1/2/3] (default 2): '
    IFS= read -r answer || { INTERACTIVE_PRESET="client"; return; }
    case "$(printf '%s' "$answer" | tr 'A-Z' 'a-z' | tr -d ' ')" in
      ""|2|client|laptop) INTERACTIVE_PRESET="client"; return ;;
      1|server) INTERACTIVE_PRESET="server"; return ;;
      3|custom) INTERACTIVE_PRESET="custom"; return ;;
      *) printf '\tEnter 1, 2, or 3.\n' ;;
    esac
  done
}

[ -n "$PRESET" ] && PRESET="$(normalize_preset "$PRESET")"

client=0; storage=0; server=0; gui=0; client_dev=0; storage_dev=0; server_dev=0
if [ -n "$COMPONENTS" ]; then
  IFS=',' read -ra parts <<<"$COMPONENTS"
  for c in "${parts[@]}"; do
    c="$(printf '%s' "$c" | tr 'A-Z' 'a-z' | tr -d ' ')"
    case "$c" in
      client) client=1 ;; storage) storage=1 ;; server) server=1 ;; gui) gui=1 ;;
      client-dev) client_dev=1 ;; storage-dev) storage_dev=1 ;; server-dev) server_dev=1 ;;
      ""|none) ;; *) die "unknown component: $c" ;;
    esac
  done
elif [ -n "$FLAG_CLIENT$FLAG_STORAGE$FLAG_SERVER$FLAG_GUI$FLAG_CLIENT_DEV$FLAG_STORAGE_DEV$FLAG_SERVER_DEV" ] || { [ -z "$PRESET" ] && [ -n "$FLAG_DEV" ]; }; then
  client="${FLAG_CLIENT:-1}"; storage="${FLAG_STORAGE:-1}"; server="${FLAG_SERVER:-0}"
  gui="${FLAG_GUI:-$client}"
  client_dev="${FLAG_CLIENT_DEV:-${FLAG_DEV:-0}}"
  storage_dev="${FLAG_STORAGE_DEV:-${FLAG_DEV:-0}}"
  server_dev="${FLAG_SERVER_DEV:-${FLAG_DEV:-0}}"
elif [ -n "$PRESET" ]; then
  log "Using preset: $PRESET"
  apply_preset_defaults "$PRESET"
  if [ "${FLAG_DEV:-0}" = 1 ]; then client_dev=1; storage_dev=1; server_dev=1; fi
elif [ -t 0 ]; then
  log "Select Atrium components"
  ask_starting_point
  case "$INTERACTIVE_PRESET" in
    server) client_default=0; storage_default=1; server_default=1 ;;
    client) client_default=1; storage_default=0; server_default=0 ;;
    *) client_default=1; storage_default=1; server_default=0 ;;
  esac
  printf '\tSee docs/components.md for more details.\n'
  ask_yn "\tInstall Client (local file sync)?" "$client_default"; client="$ANSWER"
  ask_yn "\tInstall Storage (share space with the mesh)?" "$storage_default"; storage="$ANSWER"
  ask_yn "\tInstall Server (control plane/coordination)?" "$server_default"; server="$ANSWER"
  ask_yn "\tInstall GUI (management app)?" "$client"; gui="$ANSWER"
  ask_yn "\tInstall dev components (client-dev, storage-dev, server-dev)?" 0
  if [ "$ANSWER" = 1 ]; then client_dev=1; storage_dev=1; server_dev=1; fi
else
  client=1; storage=1; server=0; gui=1
fi

if [ "$client_dev" -eq 1 ] || [ "$storage_dev" -eq 1 ] || [ "$server_dev" -eq 1 ]; then
  if [ ! -x "$DEV_BIN" ]; then
    if [ -x "$BIN" ]; then
      install -m 0755 "$BIN" "$DEV_BIN"
      log "Installed dev binary $DEV_BIN (from $BIN)"
    else
      die "dev components selected but no atrium-dev binary at $DEV_BIN (set ATRIUM_DEV_BIN)"
    fi
  fi
fi

[ -n "$SERVER_CONFIG" ] || SERVER_CONFIG="$HOME/.config/atrium/node.json"
DEV_SERVER_CONFIG="$HOME/.config/atrium/node-dev.json"
CONFIG_DIR="$HOME/.config/atrium"
LOG_DIR="$HOME/Library/Logs/Atrium"
mkdir -p "$CONFIG_DIR" "$LOG_DIR"

# launchd LaunchDaemon helper (runs as the invoking user, starts at boot).
write_daemon() {
  local label="$1"; shift
  local log_name="$1"; shift
  local program="$1"; shift
  local -a args=("$@")
  local tmp; tmp="$(mktemp)"
  {
    echo '<?xml version="1.0" encoding="UTF-8"?>'
    echo '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">'
    echo '<plist version="1.0"><dict>'
    echo "  <key>Label</key><string>$label</string>"
    if [ "$SERVICE_SCOPE" = "system" ]; then
      echo "  <key>UserName</key><string>$(id -un)</string>"
    fi
    echo "  <key>WorkingDirectory</key><string>$HOME</string>"
    echo "  <key>RunAtLoad</key><true/>"
    echo "  <key>KeepAlive</key><true/>"
    echo "  <key>StandardOutPath</key><string>$LOG_DIR/$log_name.out.log</string>"
    echo "  <key>StandardErrorPath</key><string>$LOG_DIR/$log_name.err.log</string>"
    echo "  <key>ProgramArguments</key><array>"
    echo "    <string>$program</string>"
    for a in "${args[@]}"; do
      a="${a//&/&amp;}"; a="${a//</&lt;}"; a="${a//>/&gt;}"
      echo "    <string>$a</string>"
    done
    echo "  </array>"
    if [ -n "${PLIST_ENV:-}" ]; then
      echo "  <key>EnvironmentVariables</key><dict>"
      while IFS='=' read -r k v; do
        [ -n "$k" ] && echo "    <key>$k</key><string>$v</string>"
      done <<<"$PLIST_ENV"
      echo "  </dict>"
    fi
    echo '</dict></plist>'
  } >"$tmp"
  if [ "$SERVICE_SCOPE" = "system" ]; then
    local target="/Library/LaunchDaemons/$label.plist"
    # Migrate old per-user agent if present.
    launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    rm -f "$HOME/Library/LaunchAgents/$label.plist"
    as_root install -m 0644 -o root -g wheel "$tmp" "$target"
    rm -f "$tmp"
    as_root launchctl bootout "system/$label" >/dev/null 2>&1 || true
    as_root launchctl bootstrap system "$target" || die "launchctl bootstrap failed for $label"
    as_root launchctl enable "system/$label" >/dev/null 2>&1 || true
    log "Loaded launchd daemon $label"
  else
    local target="$HOME/Library/LaunchAgents/$label.plist"
    mkdir -p "$HOME/Library/LaunchAgents"
    install -m 0644 "$tmp" "$target"
    rm -f "$tmp"
    launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$(id -u)" "$target" || die "launchctl bootstrap failed for $label"
    launchctl enable "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    launchctl kickstart -k "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    log "Loaded launchd agent $label"
  fi
}

stop_daemon() {
  local label="$1"
  if [ "$SERVICE_SCOPE" = "system" ]; then
    as_root launchctl bootout "system/$label" >/dev/null 2>&1 || true
    as_root rm -f "/Library/LaunchDaemons/$label.plist"
  else
    launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
    rm -f "$HOME/Library/LaunchAgents/$label.plist"
  fi
}

# --- server / server-dev ----------------------------------------------------
if [ "$server" -eq 1 ] || [ "$server_dev" -eq 1 ]; then
  command -v rqlited >/dev/null 2>&1 || [ -n "${RQLITED_BIN:-}" ] || die "rqlited not found on PATH (needed for server component)"
  RQLITED="${RQLITED_BIN:-$(command -v rqlited)}"
fi
if [ "$server" -eq 1 ]; then
  args=(components enable server --listen 0.0.0.0:7361 --coord-listen 0.0.0.0:7362 --edge-bind 0.0.0.0:80)
  if [ -f "$SERVER_CONFIG" ]; then args+=(--config "$SERVER_CONFIG"); else args+=(--bootstrap --location "$LOCATION"); fi
  "$BIN" "${args[@]}"
  ADV="$(tailscale ip -4 2>/dev/null | head -1 || true)"; [ -n "$ADV" ] || ADV="$(hostname)"
  RQDIR="$HOME/.local/share/atrium/rqlite"; mkdir -p "$RQDIR"
  write_daemon net.atrium.rqlited rqlited "$RQLITED" -node-id "$(hostname | cut -d. -f1)" \
    -http-addr 0.0.0.0:4001 -raft-addr 0.0.0.0:4002 -raft-heartbeat-timeout 3s -raft-election-timeout 5s \
    -raft-commit-timeout 500ms -raft-leader-lease-timeout 2s -http-adv-addr "$ADV:4001" -raft-adv-addr "$ADV:4002" "$RQDIR"
  PLIST_ENV=$'ATRIUM_RQLITE_URL=http://127.0.0.1:4001\nATRIUM_MESH_INPROCESS=1\nATRIUM_ZERO_TRUST=1\nATRIUM_SERVER_ROLE=1\nATRIUM_REPLICATION=2' \
    write_daemon net.atrium.server server "$BIN" server --config "$SERVER_CONFIG" run --listen 0.0.0.0:7361 --coord-listen 0.0.0.0:7362 --edge-bind 0.0.0.0:80
  unset PLIST_ENV
elif [ -f "$CONFIG_DIR/components.json" ]; then
  "$BIN" components disable server >/dev/null 2>&1 || true
fi
if [ "$server_dev" -eq 1 ]; then
  args=(components enable server-dev --listen 0.0.0.0:7461 --coord-listen 0.0.0.0:7462 --edge-bind 127.0.0.1:8080)
  if [ -f "$DEV_SERVER_CONFIG" ]; then args+=(--config "$DEV_SERVER_CONFIG"); else args+=(--bootstrap --location "$LOCATION" --id "$(hostname | cut -d. -f1)-dev"); fi
  "$DEV_BIN" "${args[@]}"
  ADV="$(tailscale ip -4 2>/dev/null | head -1 || true)"; [ -n "$ADV" ] || ADV="$(hostname)"
  RQDIR="$HOME/.local/share/atrium/rqlite-dev"; mkdir -p "$RQDIR"
  write_daemon net.atrium.rqlited-dev rqlited-dev "$RQLITED" -node-id "$(hostname | cut -d. -f1)-dev" \
    -http-addr 0.0.0.0:4401 -raft-addr 0.0.0.0:4402 -raft-heartbeat-timeout 3s -raft-election-timeout 5s \
    -raft-commit-timeout 500ms -raft-leader-lease-timeout 2s -http-adv-addr "$ADV:4401" -raft-adv-addr "$ADV:4402" "$RQDIR"
  PLIST_ENV=$'ATRIUM_RQLITE_URL=http://127.0.0.1:4401\nATRIUM_MESH_INPROCESS=1\nATRIUM_ZERO_TRUST=1\nATRIUM_SERVER_ROLE=1\nATRIUM_REPLICATION=1' \
    write_daemon net.atrium.server-dev server-dev "$DEV_BIN" server --config "$DEV_SERVER_CONFIG" run --listen 0.0.0.0:7461 --coord-listen 0.0.0.0:7462 --edge-bind 127.0.0.1:8080
  unset PLIST_ENV
fi
# --- client / client-dev ----------------------------------------------------
if [ "$client" -eq 1 ]; then
  mkdir -p "$SYNC_DIR"
  CSERVER="${MESH_URL:-http://127.0.0.1:7361}"
  args=(components enable client --server "$CSERVER" --volume "$SYNC_DIR" --listen 127.0.0.1:7360)
  [ -n "$MESH_URL" ] && args+=(--coordinator "$MESH_URL")
  "$BIN" "${args[@]}"
  write_daemon net.atrium.client client "$BIN" client --config "$CONFIG_DIR/client.json" run
elif [ -f "$CONFIG_DIR/components.json" ]; then
  "$BIN" components disable client >/dev/null 2>&1 || true
  stop_daemon net.atrium.client
fi
if [ "$client_dev" -eq 1 ]; then
  mkdir -p "$HOME/Atrium-dev"
  CSERVER="${MESH_URL:-http://127.0.0.1:7461}"
  args=(components enable client-dev --server "$CSERVER" --volume "$HOME/Atrium-dev" --listen 127.0.0.1:7460)
  if [ "$server_dev" -eq 1 ] || [ -n "$MESH_URL" ]; then args+=(--coordinator "${MESH_URL:-http://127.0.0.1:7462}"); fi
  "$DEV_BIN" "${args[@]}"
  write_daemon net.atrium.client-dev client-dev "$DEV_BIN" client --config "$CONFIG_DIR/client-dev.json" run
fi
# --- storage / storage-dev --------------------------------------------------
if [ "$storage" -eq 1 ]; then
  mkdir -p "$STORAGE_DIR"
  BYTES=$((STORAGE_GB * 1024 * 1024 * 1024))
  args=(components enable storage --coordinator "${MESH_URL:-http://127.0.0.1:7362}" --owner "$OWNER" \
    --volume "$STORAGE_DIR=$BYTES" --location "$LOCATION")
  if [ -n "$MESH_URL" ]; then args+=(--control "$MESH_URL"); elif [ "$server" -eq 1 ]; then args+=(--control "http://127.0.0.1:7361"); fi
  "$BIN" "${args[@]}"
  write_daemon net.atrium.storage storage "$BIN" storage run --config "$CONFIG_DIR/storage.json"
elif [ -f "$CONFIG_DIR/components.json" ]; then
  "$BIN" components disable storage >/dev/null 2>&1 || true
  stop_daemon net.atrium.storage
fi
if [ "$storage_dev" -eq 1 ]; then
  mkdir -p "$HOME/atrium-data-dev"
  args=(components enable storage-dev --coordinator "${MESH_URL:-http://127.0.0.1:7462}" --owner "$OWNER" \
    --volume "$HOME/atrium-data-dev=$((10 * 1024 * 1024 * 1024))" --location "$LOCATION")
  if [ -n "$MESH_URL" ]; then args+=(--control "$MESH_URL"); elif [ "$server_dev" -eq 1 ]; then args+=(--control "http://127.0.0.1:7461"); fi
  "$DEV_BIN" "${args[@]}"
  write_daemon net.atrium.storage-dev storage-dev "$DEV_BIN" storage run --config "$CONFIG_DIR/storage-dev.json"
fi

if [ "$gui" -eq 1 ]; then
  "$BIN" components enable gui || log "warning: could not install GUI app"
elif [ -f "$CONFIG_DIR/components.json" ]; then
  "$BIN" components disable gui >/dev/null 2>&1 || true
fi

log "Atrium macOS components installed"
"$BIN" components status || true
echo "Client UI: http://127.0.0.1:7360 (client) / http://127.0.0.1:7460 (client-dev)"
echo "Server UI: http://127.0.0.1:7361 (server) / http://127.0.0.1:7461 (server-dev)"
if [ "$SERVICE_SCOPE" = "system" ]; then
  echo "Services live in /Library/LaunchDaemons/net.atrium.*.plist; logs in $LOG_DIR"
else
  echo "Services live in $HOME/Library/LaunchAgents/net.atrium.*.plist; logs in $LOG_DIR"
fi
