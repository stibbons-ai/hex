#!/bin/sh
# Socket inventory for scripts/measure-runtime.sh. Prints raw lsof output, then fails unless
# the PIDs listen on TCP exactly at the configured loopback addresses and UDP inspection
# either succeeds (sockets reported) or exits 1 silently (none).
#   scripts/check-sockets.sh DURARE_PID SERVER_PID WORKER_PID FABRIC ADMIN INGRESS ENDPOINT
set -eu
[ $# -eq 7 ] || { echo "usage: $0 DURARE_PID SERVER_PID WORKER_PID FABRIC ADMIN INGRESS ENDPOINT" >&2; exit 2; }
durare=$1 server=$2 worker=$3
pids=$1,$2,$3
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
fail() { echo "socket inventory FAILED: $*" >&2; exit 1; }

# -w drops lsof warnings (e.g. unreachable macOS volumes); errors still print and set the status.
echo "== listening TCP sockets of PIDs $pids (raw lsof)"
status=0
lsof -nP -w -l -a -p "$pids" -iTCP -sTCP:LISTEN > "$out/tcp" 2> "$out/tcp.err" || status=$?
cat "$out/tcp" "$out/tcp.err"
[ "$status" -eq 0 ] || fail "TCP lsof exited $status"
[ ! -s "$out/tcp.err" ] || fail "TCP lsof wrote diagnostics"
awk 'NR > 1 { print $2, $9 }' "$out/tcp" | sort > "$out/tcp.got"
printf '%s\n' "$server 127.0.0.1:$4" "$server 127.0.0.1:$5" "$server 127.0.0.1:$6" \
  "$worker 127.0.0.1:$7" | sort > "$out/tcp.want"
cmp -s "$out/tcp.got" "$out/tcp.want" || {
  diff "$out/tcp.want" "$out/tcp.got" >&2 || true
  fail "TCP listeners differ from expected (< expected, > actual: PID address)"
}
echo "== TCP verdict: exactly server $server on 127.0.0.1 fabric $4, admin $5, ingress $6 and worker $worker on endpoint 127.0.0.1:$7; none for Durare $durare"

echo "== UDP sockets of PIDs $pids (raw lsof)"
status=0
lsof -nP -w -l -a -p "$pids" -iUDP > "$out/udp" 2> "$out/udp.err" || status=$?
cat "$out/udp" "$out/udp.err"
if [ "$status" -eq 1 ] && [ ! -s "$out/udp" ] && [ ! -s "$out/udp.err" ]; then
  # lsof also exits 1 silently for a vanished PID: confirm all three still run.
  for pid in $durare $server $worker; do
    kill -0 "$pid" 2>/dev/null || fail "PID $pid exited during inspection"
  done
  echo "== UDP verdict: none (lsof exit 1, no output)"
elif [ "$status" -eq 0 ] && [ ! -s "$out/udp.err" ]; then
  echo "== UDP verdict: $(awk 'NR > 1' "$out/udp" | wc -l | tr -d ' ') socket(s), listed above"
else
  fail "UDP lsof exited $status with unexpected output"
fi
