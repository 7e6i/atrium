#!/usr/bin/env bash
# Atrium installer — downloads a GitHub release binary, installs systemd services.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sudo bash
#   sudo ./install.sh [--hub-only|--node-only] [--bind 0.0.0.0] [--port 8787]
#   sudo ATRIUM_BINARY=target/release/atrium ./install.sh   # local build / dev
#   sudo ./install.sh --uninstall
set -euo pipefail

REPO="7e6i/atrium"
BIN=/usr/local/bin/atrium
CONF_DIR=/etc/atrium
STATE_DIR=/var/lib/atrium
HUB_USER=atrium
BIND_ADDR="${ATRIUM_BIND:-0.0.0.0}"
PORT="${ATRIUM_PORT:-8787}"
MODE="both"
UNINSTALL=0
LOCAL_BIN="${ATRIUM_BINARY:-}"

ORIG_ARGS=("$@")

usage() {
  sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
  exit 0
}
while [ $# -gt 0 ]; do
  case "$1" in
    --hub-only) MODE="hub" ;;
    --node-only) MODE="node" ;;
    --bind) BIND_ADDR="$2"; shift ;;
    --port) PORT="$2"; shift ;;
    --uninstall) UNINSTALL=1 ;;
    -h|--help) usage ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

# Re-run as root so the user only authenticates once.
if [ "$(id -u)" -ne 0 ]; then
  exec sudo -E bash "$0" "${ORIG_ARGS[@]}"
fi

if [ "$UNINSTALL" = "1" ]; then
  systemctl disable --now atrium-hub.service atrium-node.service 2>/dev/null || true
  rm -f /etc/systemd/system/atrium-hub.service /etc/systemd/system/atrium-node.service "$BIN"
  systemctl daemon-reload 2>/dev/null || true
  echo "Atrium services and binary removed. State in $STATE_DIR was kept."
  exit 0
fi

if ! command -v systemctl >/dev/null 2>&1; then
  echo "systemd is required for this installer." >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

if [ -n "$LOCAL_BIN" ]; then
  if [ ! -f "$LOCAL_BIN" ]; then echo "ATRIUM_BINARY not found: $LOCAL_BIN" >&2; exit 1; fi
  cp "$LOCAL_BIN" "$TMP/atrium"
  chmod +x "$TMP/atrium"
else
  case "$(uname -m)" in
    x86_64|amd64) ARCH="x86_64" ;;
    aarch64|arm64) ARCH="aarch64" ;;
    *) echo "Unsupported architecture: $(uname -m) (x86_64 and aarch64 are published)" >&2; exit 1 ;;
  esac
  TAG="${ATRIUM_VERSION:-latest}"
  if [ "$TAG" = "latest" ]; then
    BASE="https://github.com/$REPO/releases/latest/download"
  else
    BASE="https://github.com/$REPO/releases/download/$TAG"
  fi
  ASSET="atrium-linux-${ARCH}.tar.gz"
  echo "Downloading $ASSET ..."
  curl -fsSL "$BASE/$ASSET" -o "$TMP/$ASSET"
  if curl -fsSL "$BASE/$ASSET.sha256" -o "$TMP/$ASSET.sha256" 2>/dev/null; then
    (cd "$TMP" && sha256sum -c "$ASSET.sha256") || { echo "Checksum verification failed." >&2; exit 1; }
  fi
  tar -xzf "$TMP/$ASSET" -C "$TMP"
  chmod +x "$TMP/atrium"
fi

install -m 0755 "$TMP/atrium" "$BIN"
mkdir -p "$CONF_DIR" "$STATE_DIR" /etc/systemd/system
chmod 0750 "$STATE_DIR"
if ! id "$HUB_USER" >/dev/null 2>&1; then
  useradd --system --home-dir "$STATE_DIR" --shell /usr/sbin/nologin "$HUB_USER"
fi
chown -R "$HUB_USER:$HUB_USER" "$STATE_DIR"

if [ "$MODE" != "node" ]; then
  cat > /etc/systemd/system/atrium-hub.service <<EOF
[Unit]
Description=Atrium mesh hub (control plane + web portal)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$HUB_USER
Group=$HUB_USER
StateDirectory=atrium
ExecStart=$BIN hub --host $BIND_ADDR --port $PORT --db $STATE_DIR/atrium.db
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload
  systemctl enable --now atrium-hub.service
fi

NODE_STARTED=0
if [ "$MODE" != "hub" ]; then
  if command -v incus >/dev/null 2>&1; then
    cat > /etc/systemd/system/atrium-node.service <<EOF
[Unit]
Description=Atrium node agent (Incus API)
After=network-online.target incus.socket
Wants=network-online.target incus.socket

[Service]
Type=simple
User=root
ExecStart=$BIN node --config $CONF_DIR/node.json
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable --now atrium-node.service
    NODE_STARTED=1
    sleep 1
  else
    echo
    echo "Incus was not found, so the node agent service was skipped."
    echo "Install and initialize Incus, then re-run: sudo ./install.sh --node-only"
  fi
fi

echo
echo "Atrium installed."
if [ "$MODE" != "node" ]; then
  IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
  echo "  Hub:      http://${IP:-<server-ip>}:$PORT   (bound to $BIND_ADDR)"
  echo "  Logs:     journalctl -u atrium-hub -f"
fi
if [ "$NODE_STARTED" = "1" ] && [ -f "$CONF_DIR/node.json" ]; then
  TOKEN="$(sed -n 's/.*"token": "\([^"]*\)".*/\1/p' "$CONF_DIR/node.json" | head -1)"
  echo "  Node API: http://127.0.0.1:8790  (local to the hub)"
  echo "  Node cfg: $CONF_DIR/node.json"
  echo "  Token:    $TOKEN"
  echo "  Logs:     journalctl -u atrium-node -f"
fi
echo
echo "Open the hub URL, create your mesh owner account, then add this node in Nodes using"
echo "URL http://127.0.0.1:8790 and the token above."
echo "Note: binding 0.0.0.0 serves plain HTTP; use it on a trusted LAN/VPN or put TLS in front."
