#!/usr/bin/env bash
# Build the macOS `atrium` binary and the Tauri desktop app (universal .app/.dmg).
# Requirements on macOS: Xcode Command Line Tools, Rust (with
# aarch64-apple-darwin and x86_64-apple-darwin targets), Node 26+, and
# @tauri-apps/cli v2 (`npm install -g @tauri-apps/cli@^2`).
#
# Signing/notarization (optional):
#   export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID)"
#   export APPLE_ID / APPLE_PASSWORD / APPLE_TEAM_ID for notarization.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "==> Building atrium CLI/server binary (macOS)"
if [ "$(uname -s)" != "Darwin" ]; then
  echo "warning: this script builds macOS artifacts; run it on macOS." >&2
fi
cargo build --release -p atrium
ls -l target/release/atrium

cd local-app/src-tauri
if ! rustup target list --installed | grep -q aarch64-apple-darwin; then
  rustup target add aarch64-apple-darwin
fi
if ! rustup target list --installed | grep -q x86_64-apple-darwin; then
  rustup target add x86_64-apple-darwin
fi

echo "==> Building Tauri macOS app (universal)"
if [ -d gen/android ]; then :; fi
tauri build --target universal-apple-darwin

echo "==> Artifacts"
find target/universal-apple-darwin/release/bundle -maxdepth 3 \( -name '*.dmg' -o -name '*.app' \) -print 2>/dev/null || true
