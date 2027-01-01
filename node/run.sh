#!/usr/bin/env bash
# Start the Atrium node agent API on this machine.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

if ! command -v incus >/dev/null 2>&1; then
  echo "Incus is not installed. Install and initialize Incus first (see README.md)." >&2
  exit 1
fi

if [ ! -f node.json ]; then
  python3 - <<'PY'
import json, os, secrets, socket
from pathlib import Path
cfg = {
    "name": socket.gethostname(),
    "listen": "127.0.0.1:8790",
    "token": secrets.token_hex(32),
    "zone": "",
}
p = Path("node.json")
p.write_text(json.dumps(cfg, indent=2) + "\n", encoding="utf-8")
os.chmod(p, 0o600)
PY
  echo "Created node/node.json with a fresh token."
fi

echo "Node config: $PWD/node.json"
echo "Use the URL + token from node.json when adding this node in the mesh hub."

run_agent() {
  if incus list >/dev/null 2>&1 || id -nG | tr ' ' '\n' | grep -qx 'incus-admin'; then
    exec python3 agent.py "$@"
  fi
  if getent group incus-admin >/dev/null 2>&1; then
    echo "Entering the incus-admin group for this process..."
    local quoted
    quoted="$(printf '%q ' "$@")"
    exec newgrp incus-admin -c "exec python3 agent.py $quoted"
  fi
  echo "Cannot access the Incus daemon. Ensure incus.socket is running and you are in the incus-admin group." >&2
  exit 1
}

run_agent "$@"
