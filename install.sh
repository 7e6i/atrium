#!/bin/sh
# Atrium binary installer for Linux and macOS.
#
# Downloads/stages the user-local `atrium` binary into ~/.local/bin, then
# runs `sudo ~/.local/bin/atrium setup` (prompting for sudo) to configure
# components and install system services. If sudo is cancelled/unavailable,
# setup can be run later with: sudo ~/.local/bin/atrium setup
#
# Optional environment overrides:
#   ATRIUM_BIN_DIR       install directory (default ~/.local/bin)
#   ATRIUM_BINARY        local binary path to install instead of downloading
#   ATRIUM_DOWNLOAD_URL  override binary download URL
#   ATRIUM_BUILD_FROM_SOURCE=1  build from source instead of downloading
#   ATRIUM_SKIP_SETUP=1  only install the binary; do not run sudo setup
set -eu

GITHUB_REPO="${ATRIUM_GITHUB_REPO:-7e6i/atrium}"
REPO="${ATRIUM_REPO:-https://github.com/${GITHUB_REPO}.git}"
SRC_DIR="${ATRIUM_SRC_DIR:-$HOME/.local/share/atrium}"
BIN_DIR="${ATRIUM_BIN_DIR:-$HOME/.local/bin}"
UPGRADE_ONLY=0

while [ $# -gt 0 ]; do
  case "$1" in
    --upgrade) UPGRADE_ONLY=1; shift ;;
    --help|-h)
      sed -n '2,20p' "$0" 2>/dev/null || true
      exit 0
      ;;
    *) break ;;
  esac
done
if [ "${ATRIUM_UPGRADE:-0}" = "1" ]; then UPGRADE_ONLY=1; fi

log() { printf '\n==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

mkdir -p "$BIN_DIR"

IN_REPO=0
if [ -f "./Cargo.toml" ] && [ -d "./crates/atrium" ]; then
  IN_REPO=1
fi

downloaded=0
if [ -n "${ATRIUM_BINARY:-}" ] && [ -f "${ATRIUM_BINARY}" ]; then
  install -m 0755 "${ATRIUM_BINARY}" "$BIN_DIR/atrium"
  downloaded=1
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

if [ "$downloaded" -eq 0 ] \
   && [ "${ATRIUM_BUILD_FROM_SOURCE:-0}" != "1" ] \
   && [ -n "$ASSET" ]; then
  tmpdir="$(mktemp -d)"
  github_bin="${ATRIUM_DOWNLOAD_URL:-https://github.com/${GITHUB_REPO}/releases/latest/download/${ASSET}}"
  log "Downloading $OS_NAME atrium build from $github_bin"
  if curl -fsSL --retry 3 --connect-timeout 20 "$github_bin" -o "$tmpdir/atrium" && [ -s "$tmpdir/atrium" ]; then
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
  "$BIN_DIR/atrium" setup "$@"
  exit $?
fi

if ! command -v sudo >/dev/null 2>&1; then
  printf '\nerror: sudo is required to run `atrium setup`. Install sudo, then run:\n' >&2
  printf '  sudo %s/atrium setup\n' "$BIN_DIR" >&2
  exit 1
fi

if [ -t 0 ] || { ( : </dev/tty ) 2>/dev/null && ( : >/dev/tty ) 2>/dev/null; }; then
  log "Running setup with sudo (you may be prompted for your password)"
  if sudo "$BIN_DIR/atrium" setup "$@" </dev/tty; then
    exit 0
  fi
  printf '\nerror: setup was cancelled or failed.\n' >&2
  printf 'Run it again with: sudo %s/atrium setup\n' "$BIN_DIR" >&2
  exit 1
fi

printf '\nNo interactive terminal available for sudo. Run setup manually:\n'
printf '  sudo %s/atrium setup\n' "$BIN_DIR"
