#!/bin/sh
# Atrium binary installer for Linux and macOS.
#
# Stages/downloads the `atrium` binary without privileges, installs it into
# /usr/local/bin (prompting for sudo), then runs `sudo /usr/local/bin/atrium
# setup` to configure components and install system services. If sudo is
# cancelled/unavailable, setup can be run later with:
#   sudo /usr/local/bin/atrium setup
#
# Optional environment overrides:
#   ATRIUM_BIN_DIR       system binary directory (default /usr/local/bin)
#   ATRIUM_BINARY        local binary path to install instead of downloading
#   ATRIUM_DOWNLOAD_URL  override binary download URL
#   ATRIUM_BUILD_FROM_SOURCE=1  build from source instead of downloading
#   ATRIUM_SKIP_SETUP=1  install the system binary only; do not run sudo setup
set -eu

GITHUB_REPO="${ATRIUM_GITHUB_REPO:-7e6i/atrium}"
REPO="${ATRIUM_REPO:-https://github.com/${GITHUB_REPO}.git}"
SRC_DIR="${ATRIUM_SRC_DIR:-$HOME/.local/share/atrium}"
BIN_DIR="${ATRIUM_BIN_DIR:-/usr/local/bin}"
UPGRADE_ONLY=0
STAGE_DIR=""

cleanup() {
  if [ -n "$STAGE_DIR" ]; then rm -rf "$STAGE_DIR"; fi
}
trap cleanup EXIT HUP INT TERM

while [ $# -gt 0 ]; do
  case "$1" in
    --upgrade) UPGRADE_ONLY=1; shift ;;
    --help|-h)
      sed -n '2,18p' "$0" 2>/dev/null || true
      exit 0
      ;;
    *) break ;;
  esac
done
if [ "${ATRIUM_UPGRADE:-0}" = "1" ]; then UPGRADE_ONLY=1; fi

log() { printf '\n==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

install_binary() {
  src="$1"
  if [ ! -d "$BIN_DIR" ]; then
    if ! mkdir -p "$BIN_DIR" 2>/dev/null; then
      command -v sudo >/dev/null 2>&1 || die "sudo is required to create $BIN_DIR"
      sudo mkdir -p "$BIN_DIR"
    fi
  fi
  if [ "$(id -u)" -eq 0 ] || [ -w "$BIN_DIR" ]; then
    install -m 0755 "$src" "$BIN_DIR/atrium"
  else
    command -v sudo >/dev/null 2>&1 || die "sudo is required to install to $BIN_DIR"
    log "Installing $BIN_DIR/atrium with sudo (you may be prompted for your password)"
    sudo install -m 0755 -o root -g root "$src" "$BIN_DIR/atrium"
  fi
}

IN_REPO=0
if [ -f "./Cargo.toml" ] && [ -d "./crates/atrium" ]; then
  IN_REPO=1
fi

built=0
if [ -n "${ATRIUM_BINARY:-}" ] && [ -f "${ATRIUM_BINARY}" ]; then
  install_binary "${ATRIUM_BINARY}"
  built=1
  log "Installed $BIN_DIR/atrium (from ${ATRIUM_BINARY})"
fi

OS_NAME="$(uname -s)"
ARCH_NAME="$(uname -m)"
ASSET=""
if [ "$OS_NAME" = "Linux" ] && [ "$ARCH_NAME" = "x86_64" ]; then
  ASSET="atrium-linux-x86_64"
elif [ "$OS_NAME" = "Darwin" ]; then
  ASSET="atrium-macos-universal"
fi

if [ "$built" -eq 0 ] \
   && [ "${ATRIUM_BUILD_FROM_SOURCE:-0}" != "1" ] \
   && [ -n "$ASSET" ]; then
  STAGE_DIR="$(mktemp -d)"
  github_bin="${ATRIUM_DOWNLOAD_URL:-https://github.com/${GITHUB_REPO}/releases/latest/download/${ASSET}}"
  log "Downloading $OS_NAME atrium build from $github_bin"
  if curl -fsSL --retry 3 --connect-timeout 20 "$github_bin" -o "$STAGE_DIR/atrium" && [ -s "$STAGE_DIR/atrium" ]; then
    chmod +x "$STAGE_DIR/atrium"
    install_binary "$STAGE_DIR/atrium"
    built=1
    log "Installed $BIN_DIR/atrium (prebuilt from GitHub)"
  else
    log "Could not download prebuilt binary; falling back to building from source"
  fi
fi

if [ "$built" -eq 0 ]; then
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
  install_binary target/release/atrium
  log "Installed $BIN_DIR/atrium (built from source)"
fi

case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) log "Note: $BIN_DIR is not in PATH. Add it with: export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac

version="$("$BIN_DIR/atrium" --version 2>/dev/null || true)"
if [ "$UPGRADE_ONLY" -eq 1 ]; then
  log "Upgraded $BIN_DIR/atrium ${version:+($version)}"
  printf '\nRestart installed system services with:\n  sudo %s/atrium components restart\n' "$BIN_DIR"
  exit 0
fi

log "Installed $BIN_DIR/atrium ${version:+($version)}"

if [ "${ATRIUM_SKIP_SETUP:-0}" = "1" ]; then
  printf '\nConfigure components and install system services with:\n'
  printf '  sudo %s/atrium setup\n' "$BIN_DIR"
  exit 0
fi

if [ "$(id -u)" -eq 0 ]; then
  ATRIUM_BIN_DIR="$BIN_DIR" "$BIN_DIR/atrium" setup "$@"
  exit $?
fi

if ! command -v sudo >/dev/null 2>&1; then
  printf '\nerror: sudo is required to run `atrium setup`. Install sudo, then run:\n' >&2
  printf '  sudo %s/atrium setup\n' "$BIN_DIR" >&2
  exit 1
fi

if [ -t 0 ] || { ( : </dev/tty ) 2>/dev/null && ( : >/dev/tty ) 2>/dev/null; }; then
  log "Running setup with sudo (you may be prompted for your password)"
  if sudo env ATRIUM_BIN_DIR="$BIN_DIR" "$BIN_DIR/atrium" setup "$@" </dev/tty; then
    exit 0
  fi
  printf '\nerror: setup was cancelled or failed.\n' >&2
  printf 'Run it again with: sudo %s/atrium setup\n' "$BIN_DIR" >&2
  exit 1
fi

printf '\nNo interactive terminal available for sudo. Run setup manually:\n'
printf '  sudo %s/atrium setup\n' "$BIN_DIR"
