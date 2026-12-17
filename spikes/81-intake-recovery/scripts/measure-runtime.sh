#!/bin/sh
# Measures what FINDINGS.md "Deployment and runtime" reports: release binary sizes, idle
# RSS and listening sockets of an idle Durare worker, restate-server and Restate worker.
#   scripts/measure-runtime.sh
# Loopback only, temporary state; kills only the PIDs it started. Fails unless the socket
# inventory succeeds and matches the configured listeners (scripts/check-sockets.sh).
set -eu
cd "$(dirname "$0")/.."
server=${RESTATE_SERVER_BIN:-.tools/restate-server}
idle=${IDLE_SECONDS:-20}
bins=$(cargo build --release --locked -p engine-durare -p engine-restate --message-format=json \
  | jq -r 'select(.executable != null) | .executable')
durare=$(printf '%s\n' "$bins" | grep '/intake-durare$')
restate=$(printf '%s\n' "$bins" | grep '/intake-restate$')
state=$(mktemp -d)
pids=
trap 'kill $pids 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$state"' EXIT
port() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
fabric=$(port) admin=$(port) ingress=$(port) endpoint=$(port)
# The consumer peer is never contacted: no Intake is accepted.
worker_args="--peer 127.0.0.1:9 --deadline-ms 700 --attempts 3"

echo "== $(date -u +%Y-%m-%dT%H:%MZ), $(uname -sm), $("$server" --version)"
echo "== release sizes (bytes)"
ls -lL "${durare#"$PWD"/}" "${restate#"$PWD"/}" "$server" | awk '{ print $5, $NF }'

"$durare" worker --db "sqlite:$state/state.db?mode=rwc" --app-version spike-81 $worker_args > "$state/durare.out" 2>&1 &
durare_pid=$!
pids="$pids $!"
env -i RESTATE_BASE_DIR="$state/restate" RESTATE_NODE_NAME=measure RESTATE_LISTEN_MODE=tcp \
  RESTATE_BIND_ADDRESS="127.0.0.1:$fabric" RESTATE_ADVERTISED_ADDRESS="http://127.0.0.1:$fabric/" \
  RESTATE_ADMIN__BIND_ADDRESS="127.0.0.1:$admin" RESTATE_INGRESS__BIND_ADDRESS="127.0.0.1:$ingress" \
  RESTATE_DISABLE_TELEMETRY=true RESTATE_ADMIN__DISABLE_WEB_UI=true RESTATE_DISABLE_PROMETHEUS=true \
  RESTATE_DEFAULT_NUM_PARTITIONS=4 "$server" --no-logo > "$state/server.out" 2>&1 &
server_pid=$!
pids="$pids $!"
"$restate" worker --listen "127.0.0.1:$endpoint" $worker_args > "$state/worker.out" 2>&1 &
worker_pid=$!
pids="$pids $!"
tries=0
until curl -sf "http://127.0.0.1:$admin/health" > /dev/null; do
  tries=$((tries + 1))
  [ "$tries" -lt 150 ] || { cat "$state/server.out" >&2; exit 1; }
  sleep 0.2
done
"$restate" register --admin "http://127.0.0.1:$admin" --endpoint "http://127.0.0.1:$endpoint"

sleep "$idle"
for pid in $pids; do
  kill -0 "$pid" 2>/dev/null || { echo "process $pid exited early" >&2; cat "$state"/*.out >&2; exit 1; }
done
echo "== idle ${idle}s after registration, no Intake accepted: RSS (KiB)"
ps -o pid=,rss=,ucomm= -p "$(echo $pids | tr ' ' ,)"
scripts/check-sockets.sh "$durare_pid" "$server_pid" "$worker_pid" "$fabric" "$admin" "$ingress" "$endpoint"
