#!/usr/bin/env bash
# Atrium installer — downloads a GitHub release binary, installs systemd services.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sudo bash
#   sudo ./install.sh [--both|--hub-only|--node-only] [--bind 0.0.0.0] [--port 7361] [--skip-incus]
#   sudo ATRIUM_BINARY=target/release/atrium ./install.sh   # local build / dev
#   sudo ./install.sh --uninstall
set -euo pipefail

REPO="7e6i/atrium"
BIN=/usr/local/bin/atrium
CONF_DIR=/etc/atrium
STATE_DIR=/var/lib/atrium
HUB_USER=atrium
BIND_ADDR="${ATRIUM_BIND:-0.0.0.0}"
PORT="${ATRIUM_PORT:-7361}"
NODE_PORT="${ATRIUM_NODE_PORT:-7360}"
MODE=""
UNINSTALL=0
INSTALL_INCUS=1
LOCAL_BIN="${ATRIUM_BINARY:-}"

ORIG_ARGS=("$@")

usage() {
  sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
  exit 0
}
while [ $# -gt 0 ]; do
  case "$1" in
    --both|--all) MODE="both" ;;
    --hub-only) MODE="hub" ;;
    --node-only) MODE="node" ;;
    --bind) BIND_ADDR="$2"; shift ;;
    --port) PORT="$2"; shift ;;
    --uninstall) UNINSTALL=1 ;;
    --skip-incus) INSTALL_INCUS=0 ;;
    -h|--help) usage ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

# Re-run as root so the user only authenticates once.
if [ "$(id -u)" -ne 0 ]; then
  if [ -f "$0" ]; then
    exec sudo -E bash "$0" "${ORIG_ARGS[@]}"
  fi
  echo "Run the piped installer with sudo, e.g.: curl -fsSL ... | sudo bash" >&2
  exit 1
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

choose_mode() {
  if [ -n "$MODE" ]; then
    echo "Install mode: $MODE"
    return
  fi
  if [ -r /dev/tty ] && { true >/dev/tty; } 2>/dev/null; then
    echo
    echo "What should this machine run?"
    echo "  1) Hub + node  — portal/control plane and an Incus node on this machine"
    echo "  2) Hub only    — portal/control plane only (no Incus)"
    echo "  3) Node only   — join this machine to an existing mesh as a node"
    while true; do
      read -r -p "Choose [1-3]: " choice < /dev/tty || exit 2
      case "$choice" in
        1) MODE="both"; break ;;
        2) MODE="hub"; break ;;
        3) MODE="node"; break ;;
        *) echo "Please enter 1, 2, or 3." >/dev/tty ;;
      esac
    done
    echo "Selected mode: $MODE"
  else
    echo "No install mode selected and no terminal is available." >&2
    echo "Pass --both, --hub-only, or --node-only for non-interactive installs." >&2
    exit 2
  fi
}

choose_mode

ensure_incus() {
  # Install Incus if missing, and always make sure dnsmasq is present
  # (Incus needs it to create the bridge; some Debian installs skip recommends).
  if ! command -v incus >/dev/null 2>&1 || ! command -v dnsmasq >/dev/null 2>&1; then
    echo "Installing Incus dependencies..."
    if command -v apt-get >/dev/null 2>&1; then
      export DEBIAN_FRONTEND=noninteractive
      apt-get update -y
      if ! apt-get install -y incus dnsmasq-base; then
        echo "Could not install Incus/dnsmasq-base from the configured apt repositories." >&2
        return 1
      fi
    elif command -v pacman >/dev/null 2>&1; then
      pacman -Sy --noconfirm --needed incus dnsmasq || return 1
    elif command -v dnf >/dev/null 2>&1; then
      dnf install -y incus dnsmasq || return 1
    else
      echo "No supported package manager found to install Incus (tried apt, pacman, dnf)." >&2
      return 1
    fi
  fi
  command -v incus >/dev/null 2>&1 || return 1
  command -v dnsmasq >/dev/null 2>&1 || { echo "dnsmasq is still missing; cannot create Incus bridge." >&2; return 1; }

  # Incus unprivileged containers need a subordinate UID/GID range for root.
  if ! grep -q '^root:' /etc/subuid 2>/dev/null; then
    echo 'root:1000000:1000000000' >> /etc/subuid
  fi
  if ! grep -q '^root:' /etc/subgid 2>/dev/null; then
    echo 'root:1000000:1000000000' >> /etc/subgid
  fi

  systemctl enable --now incus.socket >/dev/null 2>&1 || true
  if systemctl list-unit-files incus.service >/dev/null 2>&1; then
    systemctl restart incus.service >/dev/null 2>&1 || true
  fi

  # Initialize Incus idempotently: storage pool, bridge, default profile, images remote.
  # (This also repairs a partial init, e.g. if dnsmasq was missing during an earlier run.)
  echo "Ensuring Incus storage pool, bridge and profile..."
  if ! incus storage show default </dev/null >/dev/null 2>&1; then
    incus storage create default dir </dev/null >/dev/null || true
  fi
  if ! incus network show incusbr0 </dev/null >/dev/null 2>&1; then
    incus network create incusbr0 --type=bridge </dev/null >/dev/null || true
  fi
  incus profile device add default root disk path=/ pool=default </dev/null >/dev/null 2>&1 || true
  incus profile device add default eth0 nic network=incusbr0 name=eth0 </dev/null >/dev/null 2>&1 || true
  incus remote add images https://images.linuxcontainers.org --protocol simplestreams --public </dev/null >/dev/null 2>&1 || true
  if ! incus storage show default >/dev/null 2>&1 || ! incus network show incusbr0 </dev/null >/dev/null 2>&1; then
    echo "Incus initialization failed. Check 'incus storage list' and 'incus network list' as root." >&2
    return 1
  fi

  # If UFW is enforcing, let the Incus bridge handle DHCP/DNS and instance traffic.
  if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q '^Status: active'; then
    ufw allow in on incusbr0 >/dev/null 2>&1 || true
    ufw route allow in on incusbr0 >/dev/null 2>&1 || true
    ufw route allow out on incusbr0 >/dev/null 2>&1 || true
  fi

  if [ -n "${SUDO_USER:-}" ] && getent group incus-admin >/dev/null 2>&1 && id "$SUDO_USER" >/dev/null 2>&1; then
    usermod -aG incus-admin "$SUDO_USER" >/dev/null 2>&1 || true
    echo "Added $SUDO_USER to the incus-admin group (log out/in for CLI access)."
  fi
  return 0
}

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
  systemctl enable atrium-hub.service
  systemctl restart atrium-hub.service
fi

NODE_STARTED=0
if [ "$MODE" != "hub" ]; then
  if [ "$INSTALL_INCUS" = "1" ]; then
    ensure_incus || true
  fi
  if command -v incus >/dev/null 2>&1; then
    cat > /etc/systemd/system/atrium-node.service <<EOF
[Unit]
Description=Atrium node agent (Incus API)
After=network-online.target incus.socket
Wants=network-online.target incus.socket

[Service]
Type=simple
User=root
ExecStart=$BIN node --config $CONF_DIR/node.json --listen 127.0.0.1:$NODE_PORT
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable atrium-node.service
    systemctl restart atrium-node.service
    NODE_STARTED=1
    sleep 1
  else
    echo
    echo "Incus is unavailable, so the node agent service was skipped."
    echo "Install and initialize Incus, then re-run: sudo ./install.sh --node-only"
    if [ "$MODE" = "node" ]; then exit 1; fi
  fi
fi

echo
echo "Atrium installed."
if [ "$MODE" != "node" ]; then
  IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
  echo "  Hub:      http://${IP:-<server-ip>}:$PORT   (bound to $BIND_ADDR)"
  echo "  Enable:   sudo systemctl enable --now atrium-hub.service"
  echo "  Status:   sudo systemctl status atrium-hub.service"
  echo "  Logs:     sudo journalctl -u atrium-hub -f"
  echo "  Manual:   $BIN hub --host $BIND_ADDR --port $PORT --db $STATE_DIR/atrium.db  (stop the service first)"
fi
if [ "$NODE_STARTED" = "1" ] && [ -f "$CONF_DIR/node.json" ]; then
  TOKEN="$(sed -n 's/.*"token": "\([^"]*\)".*/\1/p' "$CONF_DIR/node.json" | head -1)"
  echo "  Node API: http://127.0.0.1:$NODE_PORT  (local to the hub)"
  echo "  Node cfg: $CONF_DIR/node.json"
  echo "  Token:    $TOKEN"
  echo "  Enable:   sudo systemctl enable --now atrium-node.service"
  echo "  Logs:     sudo journalctl -u atrium-node -f"
  echo "  Manual:   $BIN node --config $CONF_DIR/node.json --listen 127.0.0.1:$NODE_PORT  (stop the service first)"
fi
echo
echo "Open the hub URL, create your mesh owner account, then add this node in Nodes using"
echo "URL http://127.0.0.1:$NODE_PORT and the token above."
echo "Note: binding 0.0.0.0 serves plain HTTP; use it on a trusted LAN/VPN or put TLS in front."
