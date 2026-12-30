#!/usr/bin/env bash
# Start the Atrium mesh hub (control plane + web portal).
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

export ATRIUM_APP_HOST="${ATRIUM_APP_HOST:-127.0.0.1}"
export ATRIUM_APP_PORT="${ATRIUM_APP_PORT:-8787}"
mkdir -p "$(dirname "${ATRIUM_DB:-$PWD/data/atrium.db}")"

echo "Atrium hub starting on http://${ATRIUM_APP_HOST}:${ATRIUM_APP_PORT}"
exec python3 server.py
