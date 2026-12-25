#!/usr/bin/env bash
# Build an Android APK of the Atrium Tauri client (debug-signed preview).
# Requires: Rust with Android targets, Android SDK + NDK, Java 17, Node 26+,
# and `@tauri-apps/cli` (npm install -g @tauri-apps/cli@^2).
set -euo pipefail
cd "$(dirname "$0")/../local-app/src-tauri"
if [ ! -d gen/android ]; then
  tauri android init --ci
fi
tauri android build --debug --apk --target "${1:-aarch64}"
echo "APK(s):"
find gen/android/app/build/outputs/apk -name '*.apk' -print 2>/dev/null || true
