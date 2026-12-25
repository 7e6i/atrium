#!/usr/bin/env bash
# Build and run the Rust control plane (web UI + management API) for local dev.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ ! -x target/debug/atrium ]; then
  cargo build -p atrium
fi

exec ./target/debug/atrium control "$@"
