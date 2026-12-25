#!/usr/bin/env bash
# Isolated development/test Atrium mesh (zero-trust server + storage).
# Does NOT touch the live mesh's config, data, ports (7361-7363) or rqlite.
#
#   scripts/dev-mesh.sh start     # start rqlite + coordinator + zero-trust control + storage
#   scripts/dev-mesh.sh stop
#   scripts/dev-mesh.sh status
#   scripts/dev-mesh.sh reset     # stop + delete dev data
#
# Ports: control 7461, coordinator 7462, storage 7463, rqlite 4471/4472.
# Data:  ${ATRIUM_DEV_DIR:-$HOME/.atrium-dev}
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$(pwd)"
DIR="${ATRIUM_DEV_DIR:-$HOME/.atrium-dev}"
BIN="${ATRIUM_BIN:-$ROOT/target/debug/atrium}"
RQLITED="${RQLITED_BIN:-$HOME/.local/bin/rqlited}"
mkdir -p "$DIR/rqlite" "$DIR/storage" "$DIR/control" "$DIR/logs"

is_running() { [ -f "$DIR/$1.pid" ] && kill -0 "$(cat "$DIR/$1.pid")" 2>/dev/null; }
stop_one() { if is_running "$1"; then kill "$(cat "$DIR/$1.pid")" 2>/dev/null || true; fi; rm -f "$DIR/$1.pid"; }

start() {
  if [ ! -x "$BIN" ]; then
    echo "==> building $BIN"
    cargo build -p atrium
  fi
  [ -x "$RQLITED" ] || { echo "rqlited not found at $RQLITED (set RQLITED_BIN)"; exit 1; }
  if is_running control; then echo "dev mesh already running in $DIR"; status; return 0; fi

  "$RQLITED" -node-id dev-node -http-addr 127.0.0.1:4471 -raft-addr 127.0.0.1:4472 \
    "$DIR/rqlite" >"$DIR/logs/rqlite.log" 2>&1 & echo $! >"$DIR/rqlite.pid"
  for _ in $(seq 1 80); do curl -sf http://127.0.0.1:4471/readyz >/dev/null && break; sleep 0.25; done

  "$BIN" coord --bind 127.0.0.1:7462 --rqlite-url http://127.0.0.1:4471 --replication 1 \
    >"$DIR/logs/coord.log" 2>&1 & echo $! >"$DIR/coord.pid"
  sleep 1

  cat >"$DIR/storage.json" <<EOF
{"id":"dev-storage","bind":"127.0.0.1:7463","volumes":[{"path":"$DIR/storage","quota_bytes":10737418240}],"coordinator_url":"http://127.0.0.1:7462","advertise_url":"http://127.0.0.1:7463","location":"dev"}
EOF
  "$BIN" storage run --config "$DIR/storage.json" >"$DIR/logs/storage.log" 2>&1 & echo $! >"$DIR/storage.pid"

  ATRIUM_ZERO_TRUST=1 "$BIN" control --bind 127.0.0.1:7461 --data "$DIR/control" \
    --rqlite-url http://127.0.0.1:4471 --coordinator http://127.0.0.1:7462 \
    --control-url http://127.0.0.1:7461 >"$DIR/logs/control.log" 2>&1 & echo $! >"$DIR/control.pid"
  sleep 1
  echo "Dev mesh started:"
  echo "  control:     http://127.0.0.1:7461  (first-run setup: create a dev admin account)"
  echo "  coordinator: http://127.0.0.1:7462"
  echo "  storage:     http://127.0.0.1:7463"
  echo "  logs:        $DIR/logs/"
  echo
  echo "Use a separate client config so the live client is untouched:"
  echo "  export ATRIUM_CLIENT_CONFIG=$DIR/client.json ATRIUM_CLIENT_KEY_FILE=$DIR/client-key.json ATRIUM_CLIENT_CACHE_DIR=$DIR/cache"
  echo "  $BIN client init --server http://127.0.0.1:7461 --owner dev --volume $DIR/Atrium"
  echo "  $BIN client run   # http://127.0.0.1:7360"
}

stop() {
  stop_one control; stop_one storage; stop_one coord; stop_one rqlite
  echo "Dev mesh stopped"
}

status() {
  for n in rqlite coord storage control; do
    if is_running "$n"; then echo "$n: running (pid $(cat "$DIR/$n.pid"))"; else echo "$n: stopped"; fi
  done
}

reset() {
  stop
  rm -rf "$DIR"
  echo "Dev mesh removed: $DIR"
}

case "${1:-help}" in
  start) start ;;
  stop) stop ;;
  status) status ;;
  reset) reset ;;
  *) echo "usage: $0 start|stop|status|reset"; exit 1 ;;
esac
