#!/usr/bin/env bash
# Verify /downloads/* serve the current built binaries (sha256 matches manifest).
set -euo pipefail
CONTROL_URL="${1:-${ATRIUM_CONTROL_URL:-http://localhost:7361}}"
CONTROL_URL="${CONTROL_URL%/}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
curl -fsSL "$CONTROL_URL/api/downloads/versions" -o "$TMP/versions.json"
for name in atrium atrium.exe; do
  expected="$(python3 - "$TMP/versions.json" "$name" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
item = (data.get("downloads") or {}).get(sys.argv[2])
print((item or {}).get("sha256") or "")
PY
)"
  if [ -z "$expected" ]; then
    if [ "$name" = "atrium.exe" ]; then echo "note: no Windows binary built (optional)"; continue; fi
    echo "error: manifest has no sha256 for $name" >&2; exit 1
  fi
  curl -fsSL -H 'Cache-Control: no-cache' "$CONTROL_URL/downloads/$name?ts=$(date +%s)" -o "$TMP/$name"
  actual="$(sha256sum "$TMP/$name" | awk '{print $1}')"
  if [ "$actual" != "$expected" ]; then
    echo "error: downloaded $name sha256 $actual != manifest $expected" >&2; exit 1
  fi
  echo "OK: $name sha256 $actual matches manifest"
done
