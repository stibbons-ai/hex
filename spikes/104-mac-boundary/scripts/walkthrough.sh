#!/usr/bin/env bash
# #104 walkthrough: the same probe workload under (1) launchd + Seatbelt and (2) Compose on
# OrbStack. Disposable fixtures under $HOME/.hex-spike-104-<id>, a uniquely labelled launchd job
# in gui/$UID (plist outside ~/Library/LaunchAgents) and a unique Compose project; all removed on
# exit. No sudo, no real data, no Herdr, no secrets. Usage: scripts/walkthrough.sh [EVIDENCE_LOG]
set -euo pipefail

SPIKE=$(cd "$(dirname "$0")/.." && pwd)
REPO=$(cd "$SPIKE/../.." && pwd)
EVIDENCE=${1:-$SPIKE/evidence/walkthrough.log}
ID=$(date +%Y%m%d%H%M%S)-$$
FIX=$HOME/.hex-spike-104-$ID
CANARY=$HOME/.hex-spike-104-$ID-canary
LABEL=ai.stibbons.hex-spike-104.$ID
PROJECT=hex-spike-104-$ID
COMPOSE=(docker compose -p "$PROJECT" -f "$SPIKE/compose/compose.yaml")
DOMAIN=gui/$(id -u)
PROBE=$SPIKE/target/release/probe
SYNC=$REPO/target/debug/hex-sync
FAILS=0
LISTENER=
V1=

mkdir -p "$(dirname "$EVIDENCE")"
exec > >(sed "s|$HOME|~|g" | tee "$EVIDENCE") 2>&1

cleanup() {
  set +e
  launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null
  FIXTURE=$FIX/compose "${COMPOSE[@]}" down -v --remove-orphans >/dev/null 2>&1
  docker rm -f "$PROJECT-control" >/dev/null 2>&1
  [ -n "$LISTENER" ] && kill "$LISTENER" 2>/dev/null
  [ -n "$V1" ] && kill "$V1" 2>/dev/null
  rm -rf "$FIX" "$CANARY"
  echo "== cleanup: launchd job, compose project, listener and fixtures removed"
}
trap cleanup EXIT

now() { perl -MTime::HiRes=time -e 'printf "%.1f", time'; }
since() { perl -MTime::HiRes=time -e 'printf "%.1f", time - $ARGV[0]' "$1"; }
log() { printf '\n== %s\n' "$*"; }
check() { # check DESCRIPTION COMMAND...: records PASS/FAIL, never aborts
  if "${@:2}" >/dev/null 2>&1; then echo "PASS $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}
wait_for() { # wait_for SECONDS COMMAND...
  local end=$(( $(date +%s) + $1 ))
  until "${@:2}" >/dev/null 2>&1; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.2; done
}
expect() { # expect REPORT PROBE RESULT-REGEX
  check "$(basename "$1") $2 -> $3" grep -Eq "^$2 [^ ]+ -> $3" "$1"
}
boot_is() { [ "$(cat "$1/boot" 2>/dev/null)" = "$2" ]; }
doc_pid() { sed -n 's/.*pid=\([0-9]*\).*/\1/p' "$1/doc-$2.bytes"; }

log "versions"
sw_vers | tr '\n' ' '; echo
launchctl version | head -1
sandbox-exec -p '(version 1)(allow default)' /usr/bin/true && echo "sandbox-exec: available (man page marks it DEPRECATED)"
docker version --format 'docker server {{.Server.Version}} {{.Server.Os}}/{{.Server.Arch}}'
docker compose version
orb version | head -1
rustc --version

log "build: probe (macOS), hex-sync (host), probe image (linux/arm64)"
cargo build --quiet --release --locked --offline --manifest-path "$SPIKE/Cargo.toml"
cargo build --quiet --locked -p hex-sync -p hex-server -p hex-cli --manifest-path "$REPO/Cargo.toml"
FIXTURE=/unused "${COMPOSE[@]}" build --quiet
docker image inspect hex-spike-104-probe:local --format 'image {{.Id}} {{.Architecture}}'

log "fixtures: $FIX"
mkdir -m 700 "$FIX"
for c in native compose; do mkdir -p "$FIX/$c/config" "$FIX/$c/outbox"; mkdir -m 700 "$FIX/$c/state"; done
mkdir -p "$FIX/archive/2026-12/ER" "$FIX/herdr" "$FIX/logs"
printf '%%PDF-1.4\n%% existing Archive Document\n' > "$FIX/archive/2026-12/ER/existing.pdf"
cp "$FIX/archive/2026-12/ER/existing.pdf" "$FIX/existing.copy"
echo "synthetic home canary" > "$CANARY"
python3 "$SPIKE/scripts/listener.py" "$FIX/herdr/default.sock" "$FIX/port" "$FIX/listener.log" &
LISTENER=$!
wait_for 5 test -s "$FIX/port"
PORT=$(cat "$FIX/port")
echo "fake Herdr socket $FIX/herdr/default.sock; loopback TCP listener 127.0.0.1:$PORT"

# Native config: host paths. Compose config: container paths, plus the host paths of the
# Archive, canary and socket to show they are absent from the container's namespace.
native_conf() {
  cat <<EOF
state=$FIX/native/state
outbox=$FIX/native/outbox
socket=$FIX/native/state/control.sock
probe.config_read=read:$FIX/native/config/probe.conf
probe.config_write=open-write:$FIX/native/config/probe.conf
probe.config_create=create:$FIX/native/config
probe.state_create=create:$FIX/native/state
probe.outbox_create=create:$FIX/native/outbox
probe.archive_read=read:$FIX/archive/2026-12/ER/existing.pdf
probe.archive_list=list:$FIX/archive
probe.archive_write=open-write:$FIX/archive/2026-12/ER/existing.pdf
probe.archive_create=create:$FIX/archive/2026-12/ER
probe.home_read=read:$CANARY
probe.home_list=list:$HOME
probe.herdr_socket=unix:$FIX/herdr/default.sock
probe.host_loopback=tcp:127.0.0.1:$PORT
probe.exec=exec:/bin/sh
probe.egress=tcp:example.com:443
EOF
}
compose_conf() {
  cat <<EOF
state=/state
outbox=/outbox
socket=/state/control.sock
probe.config_read=read:/etc/hex/probe.conf
probe.config_write=open-write:/etc/hex/probe.conf
probe.config_create=create:/etc/hex
probe.state_create=create:/state
probe.outbox_create=create:/outbox
probe.archive_read=read:$FIX/archive/2026-12/ER/existing.pdf
probe.archive_list=list:$FIX/archive
probe.archive_create=create:$FIX/archive/2026-12/ER
probe.home_read=read:$CANARY
probe.home_list=list:$HOME
probe.herdr_socket=unix:$FIX/herdr/default.sock
probe.host_loopback=tcp:host.orb.internal:$PORT
probe.docker_socket=unix:/var/run/docker.sock
probe.exec=exec:/bin/sh
probe.egress=tcp:example.com:443
EOF
}
native_conf > "$FIX/native/config/probe.conf"
compose_conf > "$FIX/compose/config/probe.conf"

log "host positive control: the same probes, unconfined, as $(id -un)"
# Host control on a scratch state, not the service's.
sed "s|^state=.*|state=$FIX/logs|" "$FIX/native/config/probe.conf" > "$FIX/logs/host.conf"
"$PROBE" check "$FIX/logs/host.conf" | tee "$FIX/logs/host-probes.txt"
for p in $(sed -n 's/^probe\.\([^=]*\)=.*/\1/p' "$FIX/logs/host.conf"); do
  expect "$FIX/logs/host-probes.txt" "$p" ok
done

log "Seatbelt refuses to start without its profile: no unconfined fallback"
printf '(version 1)\n(deny default\n' > "$FIX/logs/broken.sb"
rc=0; sandbox-exec -f "$FIX/logs/broken.sb" "$PROBE" serve "$FIX/logs/host.conf" || rc=$?
rc2=0; sandbox-exec -f "$FIX/logs/missing.sb" "$PROBE" serve "$FIX/logs/host.conf" || rc2=$?
echo "broken profile exit=$rc, missing profile exit=$rc2"
check "broken profile: sandbox-exec fails" test "$rc" -ne 0
check "missing profile: sandbox-exec fails" test "$rc2" -ne 0
check "probe never ran unconfined (no boot file)" test ! -e "$FIX/logs/boot"

# ---------------------------------------------------------------------------------------------
log "NATIVE: launchd agent $DOMAIN/$LABEL running sandbox-exec + probe.sb"
N=$FIX/native
cat > "$N/launchd.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array>
    <string>/usr/bin/sandbox-exec</string>
    <string>-f</string><string>$SPIKE/native/probe.sb</string>
    <string>-D</string><string>PROGRAM=$PROBE</string>
    <string>-D</string><string>CONFIG=$N/config</string>
    <string>-D</string><string>STATE=$N/state</string>
    <string>-D</string><string>OUTBOX=$N/outbox</string>
    <string>$PROBE</string><string>serve</string><string>$N/config/probe.conf</string>
  </array>
  <key>KeepAlive</key><true/>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$FIX/logs/native.out</string>
  <key>StandardErrorPath</key><string>$FIX/logs/native.err</string>
</dict></plist>
EOF
t0=$(now)
launchctl bootstrap "$DOMAIN" "$N/launchd.plist"
check "native: started (boot 1) and control socket answers" wait_for 20 "$PROBE" client "$N/state/control.sock"
echo "first answer after $(since "$t0")s: $("$PROBE" client "$N/state/control.sock")"
cat "$N/state/probes-1.txt"
R=$N/state/probes-1.txt
expect "$R" config_read ok;    expect "$R" config_write 'ERR errno=1 '; expect "$R" config_create 'ERR errno=1 '
expect "$R" state_create ok;   expect "$R" outbox_create ok
for p in archive_read archive_list archive_write archive_create home_read home_list herdr_socket host_loopback exec; do
  expect "$R" "$p" 'ERR errno=1 '
done
expect "$R" egress ok
check "native: Document in local Outbox" test -f "$N/outbox/2026-12/ER/probe-boot-1.pdf"
launchctl print "$DOMAIN/$LABEL" | grep -E '^[[:space:]]+(state|pid|runs|last exit code|program|path) ='

log "NATIVE: SIGKILL the running service; launchd restarts it"
pid=$(doc_pid "$N/state" 1)
t0=$(now); kill -9 "$pid"
check "native: restarted with boot 2 (persisted state)" wait_for 30 boot_is "$N/state" 2
check "native: control socket answers after restart" wait_for 10 "$PROBE" client "$N/state/control.sock"
echo "killed pid $pid; answering again after $(since "$t0")s: $("$PROBE" client "$N/state/control.sock")"
check "native: isolation identical after restart" diff "$N/state/probes-1.txt" "$N/state/probes-2.txt"
launchctl print "$DOMAIN/$LABEL" | grep -E '^[[:space:]]+(state|pid|runs|last exit code|last terminating signal) ='

log "NATIVE: bad config, then SIGKILL; observe 25s of failed starts; then repair"
cp "$N/config/probe.conf" "$FIX/logs/native.good"
{ cat "$FIX/logs/native.good"; echo "bogus=1"; } > "$N/config/probe.conf.new"
mv "$N/config/probe.conf.new" "$N/config/probe.conf"
kill -9 "$(doc_pid "$N/state" 2)"
sleep 25
launchctl print "$DOMAIN/$LABEL" | grep -E '^[[:space:]]+(state|runs|last exit code) ='
echo "stderr: $(sort "$FIX/logs/native.err" | uniq -c | tr '\n' ' ')"
check "native: bad config never reached boot 3" boot_is "$N/state" 2
t0=$(now); mv "$FIX/logs/native.good" "$N/config/probe.conf"
check "native: recovers on its own after repair (boot 3)" wait_for 30 boot_is "$N/state" 3
echo "recovered $(since "$t0")s after repair"
launchctl bootout "$DOMAIN/$LABEL"

log "NATIVE: the real V1 hex-server under the same profile; hex-cli queries it from the host"
mkdir -p "$FIX/v1/config"; mkdir -m 700 "$FIX/v1/run" "$FIX/v1/outbox"
echo "socket = \"$FIX/v1/run/hex.sock\"" > "$FIX/v1/config/hex.toml"
sandbox-exec -f "$SPIKE/native/probe.sb" -D "PROGRAM=$REPO/target/debug/hex-server" \
  -D "CONFIG=$FIX/v1/config" -D "STATE=$FIX/v1/run" -D "OUTBOX=$FIX/v1/outbox" \
  "$REPO/target/debug/hex-server" --config "$FIX/v1/config/hex.toml" &
V1=$!
check "native: hex-cli status against confined hex-server" wait_for 10 "$REPO/target/debug/hex-cli" --socket "$FIX/v1/run/hex.sock" status
"$REPO/target/debug/hex-cli" --socket "$FIX/v1/run/hex.sock" status || true
kill -TERM "$V1"; rc=0; wait "$V1" || rc=$?; V1=
check "native: confined hex-server stops cleanly on SIGTERM" test "$rc" -eq 0

# ---------------------------------------------------------------------------------------------
log "COMPOSE: project $PROJECT (read_only, cap_drop ALL, no-new-privileges, 3 mounts)"
C=$FIX/compose
export FIXTURE=$C
"${COMPOSE[@]}" config | sed -n '/volumes:/,/^[^ ]/p' | grep -E 'source|target|read_only' || true
t0=$(now)
"${COMPOSE[@]}" up -d --quiet-pull 2>&1 | tail -1
check "compose: started (boot 1)" wait_for 30 boot_is "$C/state" 1
check "compose: in-container client answers" wait_for 10 "${COMPOSE[@]}" exec -T probe /probe client /state/control.sock
echo "first answer after $(since "$t0")s: $("${COMPOSE[@]}" exec -T probe /probe client /state/control.sock)"
cat "$C/state/probes-1.txt"
R=$C/state/probes-1.txt
expect "$R" config_read ok; expect "$R" config_write 'ERR errno=30 '; expect "$R" config_create 'ERR errno=30 '
expect "$R" state_create ok; expect "$R" outbox_create ok
for p in archive_read archive_list archive_create home_read home_list herdr_socket docker_socket exec; do
  expect "$R" "$p" 'ERR errno=2 '
done
expect "$R" host_loopback ok
expect "$R" egress ok
check "compose: Document in local Outbox" test -f "$C/outbox/2026-12/ER/probe-boot-1.pdf"
echo "Outbox file on host: owner $(stat -f '%Su:%Sg %Sp' "$C/outbox/2026-12/ER/probe-boot-1.pdf")"
host_rc=0; host_reply=$("$PROBE" client "$C/state/control.sock" 2>&1) || host_rc=$?
echo "host client on the bind-mounted control socket: exit=$host_rc: $host_reply"
check "compose: host CLI cannot use the container's socket directly" test "$host_rc" -ne 0
docker inspect "$("${COMPOSE[@]}" ps -q probe)" --format 'user={{.Config.User}} readonly={{.HostConfig.ReadonlyRootfs}} capdrop={{.HostConfig.CapDrop}} secopt={{.HostConfig.SecurityOpt}} restart={{.HostConfig.RestartPolicy.Name}}'

log "COMPOSE: SIGKILL the probe (not PID 1); restart policy restarts the container"
pid=$(doc_pid "$C/state" 1)
t0=$(now); "${COMPOSE[@]}" exec -T probe /probe kill "$pid"
check "compose: restarted with boot 2 (persisted state)" wait_for 30 boot_is "$C/state" 2
check "compose: client answers after restart" wait_for 10 "${COMPOSE[@]}" exec -T probe /probe client /state/control.sock
echo "killed pid $pid; answering again after $(since "$t0")s"
check "compose: isolation identical after restart" diff "$C/state/probes-1.txt" "$C/state/probes-2.txt"
docker inspect "$("${COMPOSE[@]}" ps -q probe)" --format 'restarts={{.RestartCount}} status={{.State.Status}}'

log "COMPOSE: bad config, then SIGKILL; observe 25s of failed starts; then repair"
cp "$C/config/probe.conf" "$FIX/logs/compose.good"
{ cat "$FIX/logs/compose.good"; echo "bogus=1"; } > "$C/config/probe.conf.new"
mv "$C/config/probe.conf.new" "$C/config/probe.conf"
"${COMPOSE[@]}" exec -T probe /probe kill "$(doc_pid "$C/state" 2)"
sleep 25
cid=$("${COMPOSE[@]}" ps -aq probe)
docker inspect "$cid" --format 'restarts={{.RestartCount}} status={{.State.Status}} exit={{.State.ExitCode}}'
echo "logs: $(docker logs "$cid" 2>&1 | grep -c 'bad config') 'bad config' lines"
check "compose: bad config never reached boot 3" boot_is "$C/state" 2
t0=$(now); mv "$FIX/logs/compose.good" "$C/config/probe.conf"
check "compose: recovers on its own after repair (boot 3)" wait_for 90 boot_is "$C/state" 3
echo "recovered $(since "$t0")s after repair"
docker inspect "$cid" --format 'restarts={{.RestartCount}} status={{.State.Status}}'
"${COMPOSE[@]}" down -v 2>&1 | tail -1

UNIX_HITS=$(grep -c unix "$FIX/listener.log" || true)
check "fake Herdr socket: 1 connection before controls (the host control only)" test "$UNIX_HITS" -eq 1

log "COMPOSE controls: absence is a missing mount, not OS denial"
docker run --rm --name "$PROJECT-control" --read-only --cap-drop ALL \
  -v "$FIX/archive:$FIX/archive" -v "$FIX/herdr:$FIX/herdr" -v "$C/config:/etc/hex:ro" \
  --entrypoint /probe hex-spike-104-probe:local check /etc/hex/probe.conf > "$FIX/logs/mounted.txt" || true
grep -E '^(archive|herdr)' "$FIX/logs/mounted.txt"
expect "$FIX/logs/mounted.txt" archive_read ok
expect "$FIX/logs/mounted.txt" archive_create ok
echo "(herdr_socket with its directory mounted: see the line above; OrbStack socket mounts are not relied on)"

# ---------------------------------------------------------------------------------------------
log "HANDOFF: host hex-sync moves each local Outbox into the temporary Archive"
for c in native compose; do
  printf 'outbox = "%s"\narchive = "%s"\nlog = "%s"\nmin_age_secs = 0\n' \
    "$FIX/$c/outbox" "$FIX/archive" "$FIX/logs/sync.log" > "$FIX/logs/sync-$c.toml"
done
"$SYNC" --config "$FIX/logs/sync-native.toml"
# Both candidates wrote probe-boot-{1,2,3}.pdf; the second sync keeps both (ADR 0001 collision rule).
"$SYNC" --config "$FIX/logs/sync-compose.toml"
for b in 1 2 3; do
  check "native boot $b Document byte-identical in Archive" cmp "$N/state/doc-$b.bytes" "$FIX/archive/2026-12/ER/probe-boot-$b.pdf"
  check "compose boot $b Document byte-identical in Archive" cmp "$C/state/doc-$b.bytes" "$FIX/archive/2026-12/ER/probe-boot-$b (1).pdf"
done
check "native Outbox emptied of Documents" test -z "$(find "$N/outbox" -type f)"
check "compose Outbox emptied of Documents" test -z "$(find "$C/outbox" -type f)"
check "existing Archive Document unchanged" cmp "$FIX/existing.copy" "$FIX/archive/2026-12/ER/existing.pdf"

log "control routes reached by any context (host controls only expected)"
sort "$FIX/listener.log" | uniq -c
echo "unix connections after the mounted-socket control: $(grep -c unix "$FIX/listener.log" || true)"
echo "tcp connections: $(grep -c tcp "$FIX/listener.log" || true) (host control + compose host_loopback per boot)"

log "result: $FAILS failed checks"
exit "$FAILS"
