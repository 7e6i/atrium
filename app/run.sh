#!/usr/bin/env bash
# Start the Atrium mesh hub (control plane + web portal).
# Examples:
#   ./run.sh
#   ./run.sh --host 0.0.0.0 --port 8787
#   ./run.sh --host 0.0.0.0 --port 8787 --db /var/lib/atrium/atrium.db
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"
exec python3 server.py "$@"
