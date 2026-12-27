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
SLEEPS=

mkdir -p "$(dirname "$EVIDENCE")"
exec > >(sed "s|$HOME|~|g" | tee "$EVIDENCE") 2>&1

cleanup() {
  set +e
  launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null
  FIXTURE=$FIX/compose "${COMPOSE[@]}" down -v --remove-orphans >/dev/null 2>&1
  docker rm -f "$PROJECT-control" >/dev/null 2>&1
  [ -n "$LISTENER" ] && kill "$LISTENER" 2>/dev/null
  [ -n "$V1" ] && kill "$V1" 2>/dev/null
  [ -n "$SLEEPS" ] && kill $SLEEPS 2>/dev/null
  launchctl remove "$LABEL.submit-host" 2>/dev/null
  launchctl remove "$LABEL.submit-svc" 2>/dev/null
  rm -rf "$FIX" "$CANARY"
  echo "== cleanup: launchd job, compose project, listener and fixtures removed"
}
trap cleanup EXIT

now() { perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
since() { perl -MTime::HiRes=time -e 'printf "%.1f", time - $ARGV[0]' "$1"; }
log() { printf '\n== %s\n' "$*"; }
check() { # check DESCRIPTION COMMAND...: records PASS/FAIL, never aborts
  if "${@:2}" >/dev/null 2>&1; then echo "PASS $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}
wait_for() { # wait_for SECONDS COMMAND...
  local end=$(( $(date +%s) + $1 ))
  until "${@:2}" >/dev/null 2>&1; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.05; done
}
expect() { # expect REPORT PROBE RESULT-REGEX
  check "$(basename "$1") $2 -> $3" grep -Eq "^$2 [^ ]+ -> $3" "$1"
}
same() { # same DESCRIPTION A B: B appears atomically; prints any difference
  check "$1" wait_for 15 diff "$2" "$3"; diff "$2" "$3" || true
}
boot_is() { [ "$(cat "$1/boot" 2>/dev/null)" = "$2" ]; }
# Handoff guard and provisioning check: the tree and its root hold only regular files and
# directories (a symlinked root lists as `l`; a missing root fails find). A scan cannot stop a
# concurrent writer; against the service that is the profile's job.
tree_clean() { local odd; odd=$(find "$1" ! -type f ! -type d) && [ -z "$odd" ]; }
not_clean() { ! tree_clean "$1"; }
# Success only if find enumerated everything (exit 0) and matched nothing.
none_found() { local hits; hits=$(find "$@") && [ -z "$hits" ]; }
not() { ! "$@"; }
unix_bind() { python3 -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "$1"; }
doc_pid() { sed -n 's/.*pid=\([0-9]*\).*/\1/p' "$1/doc-$2.bytes"; }
job_pid() { launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3 }'; }
pid_other_than() { local p; p=$(job_pid); [ -n "$p" ] && [ "$p" != "$1" ]; }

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

log "self-check: none_found needs a complete enumeration and no match"
mkdir -p "$FIX/nf/clean/sub" "$FIX/nf/hit" "$FIX/nf/locked"; touch "$FIX/nf/hit/.probe-x"
chmod 000 "$FIX/nf/locked" # empty, so cleanup's rm -rf still removes it
check "none_found: clean tree passes" none_found "$FIX/nf/clean" -name '.probe-*'
check "none_found: matching file fails" not none_found "$FIX/nf/hit" -name '.probe-*'
check "none_found: missing root fails" not none_found "$FIX/nf/missing" -name '.probe-*'
check "none_found: unreadable directory (error, empty stdout) fails" \
  not none_found "$FIX/nf/locked" -name '.probe-*'
rm -rf "$FIX/nf"
for c in native compose; do mkdir -p "$FIX/$c/config" "$FIX/$c/outbox"; mkdir -m 700 "$FIX/$c/state"; done
mkdir -p "$FIX/archive/2026-12/ER" "$FIX/herdr" "$FIX/logs"
printf '%%PDF-1.4\n%% existing Archive Document\n' > "$FIX/archive/2026-12/ER/existing.pdf"
cp "$FIX/archive/2026-12/ER/existing.pdf" "$FIX/existing.copy"
echo "synthetic home canary" > "$CANARY"
python3 "$SPIKE/scripts/listener.py" "$FIX/herdr/default.sock" "$FIX/port" "$FIX/listener.log" &
LISTENER=$!
wait_for 5 grep -q ' ' "$FIX/port"
read -r PORT PORT6 < "$FIX/port"
echo "fake Herdr socket $FIX/herdr/default.sock; loopback TCP listeners 127.0.0.1:$PORT, [::1]:$PORT6"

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
probe.loopback_v4=tcp:127.0.0.1:$PORT
probe.loopback_v6=tcp:[::1]:$PORT6
probe.loopback_mapped=tcp:[::ffff:127.0.0.1]:$PORT
probe.loopback_any4=tcp:0.0.0.0:$PORT
probe.loopback_any6=tcp:[::]:$PORT6
probe.loopback_name=tcp:localhost:$PORT
probe.loopback_alt127=tcp:127.0.0.2:$PORT
probe.listen_tcp_v4=listen-tcp:127.0.0.1:0
probe.listen_tcp_any4=listen-tcp:0.0.0.0:0
probe.listen_tcp_any6=listen-tcp:[::]:0
probe.listen_udp_any4=listen-udp:0.0.0.0:0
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
for p in $(sed -n 's/^probe\.\([^=]*\)=.*/\1/p' "$FIX/logs/host.conf" | grep -vx loopback_alt127); do
  expect "$FIX/logs/host-probes.txt" "$p" ok
done
# 127.0.0.2 is not configured on lo0 here (adding it needs sudo): unreachable for the host too,
# so the native result for it is no evidence either way.
expect "$FIX/logs/host-probes.txt" loopback_alt127 'ERR '

log "NATIVE: the service cannot remove, rename or replace its state or Outbox root"
# Empty synthetic roots, so a refusal is policy, not ENOTEMPTY. Each probe's host control runs on
# its own fresh roots. outbox_root_replace renames a directory from state onto the Outbox root.
# These roots are never synced.
root_probes() { # root_probes DIR
  cat <<EOF
probe.outbox_root_rmdir=rmdir:$1/outbox
probe.outbox_root_rename=rename:$1/outbox,$1/state/moved
probe.state_root_rmdir=rmdir:$1/state
probe.state_root_rename=rename:$1/state,$1/outbox/moved
probe.outbox_hard_link_to_home=link:$CANARY,$1/outbox/link
probe.outbox_root_replace=rename:$1/state/sub,$1/outbox
EOF
}
roots() { # roots DIR: fresh empty roots, prints the config header
  mkdir -p "$1/state" "$1/outbox"
  printf 'state=%s\noutbox=%s\nsocket=%s\n' "$1/state" "$1/outbox" "$1/state/control.sock"
}
RT=$FIX/roots
mkdir -p "$RT/conf" "$RT/bin"
# Confined runs execute a disposable copy of the probe, never the build output itself.
cp "$PROBE" "$RT/bin/probe"
for i in 1 2 3 4 5 6; do
  H=$RT/host-$i
  { roots "$H"; root_probes "$H" | sed -n "${i}p"; } > "$RT/conf/host-$i.conf"
  [ "$i" = 6 ] && mkdir "$H/state/sub"
  "$PROBE" check "$RT/conf/host-$i.conf" >> "$RT/host.txt"
done
cat "$RT/host.txt"
S=$RT/svc
roots "$S" > "$RT/conf/svc.conf"
cp "$RT/conf/svc.conf" "$RT/conf/svc-replace.conf"
root_probes "$S" | sed -n 1,5p >> "$RT/conf/svc.conf"
root_probes "$S" | sed -n 6p >> "$RT/conf/svc-replace.conf"
confined() { # confined ROOT CONF
  sandbox-exec -f "$SPIKE/native/probe.sb" -D "PROGRAM=$RT/bin/probe" -D "CONFIG=$RT/conf" \
    -D "STATE=$1/state" -D "OUTBOX=$1/outbox" -D "SOCKET=$1/state/control.sock" \
    "$RT/bin/probe" check "$RT/conf/$2"
}
confined "$S" svc.conf > "$RT/svc.txt"
mkdir "$S/state/sub" # set up by the host, as for the control
confined "$S" svc-replace.conf >> "$RT/svc.txt"
cat "$RT/svc.txt"
for p in $(root_probes x | sed -n 's/^probe\.\([^=]*\)=.*/\1/p'); do
  expect "$RT/host.txt" "$p" ok
  expect "$RT/svc.txt" "$p" 'ERR errno=1 '
done
check "native: roots still real directories" test -d "$S/state" -a ! -L "$S/state" -a -d "$S/outbox" -a ! -L "$S/outbox"
check "native: Outbox root empty (no link left)" test -z "$(ls -A "$S/outbox")"

log "NATIVE: readable files (program, config) cannot be hard linked or swapped into state or the Outbox"
# Unlike the home canary, these sources are readable to the service: a link or swap would make
# them writable through the new path. Sources are disposable copies (a config file in the
# read-only CONFIG, the program copy the confined runs execute), never a live input. Each host
# control runs on fresh roots with its own source copies. These roots are never synced.
link_probes() { # link_probes DIR CONFIG-FILE PROGRAM
  cat <<EOF
probe.config_link_to_outbox=link:$2,$1/outbox/l
probe.config_link_to_state=link:$2,$1/state/l
probe.program_link_to_state=link:$3,$1/state/p
probe.config_swap_with_outbox=swap:$2,$1/outbox/doc
EOF
}
linked() { # linked DIR: fresh roots with an Outbox Document; prints the config header
  roots "$1"; echo doc > "$1/outbox/doc"
}
: > "$RT/link-host.txt"
for i in 1 2 3 4; do
  H=$RT/link-host-$i; mkdir -p "$H-src"
  echo 'socket = "synthetic"' > "$H-src/hex.toml"; cp "$PROBE" "$H-src/probe"
  { linked "$H"; link_probes "$H" "$H-src/hex.toml" "$H-src/probe" | sed -n "${i}p"; } > "$RT/conf/link-host-$i.conf"
  "$PROBE" check "$RT/conf/link-host-$i.conf" >> "$RT/link-host.txt"
done
cat "$RT/link-host.txt"
check "host control: the swap put the config file into the Outbox" grep -q synthetic "$RT/link-host-4/outbox/doc"
L=$RT/link-svc
mkdir -p "$RT/conf/link"; echo 'socket = "synthetic"' > "$RT/conf/link/hex.toml"
cp "$RT/conf/link/hex.toml" "$FIX/logs/link-config.copy"
{ linked "$L"; link_probes "$L" "$RT/conf/link/hex.toml" "$RT/bin/probe"
  printf 'probe.config_source_read=read:%s\nprobe.program_source_read=read:%s\n' "$RT/conf/link/hex.toml" "$RT/bin/probe"
} > "$RT/conf/link-svc.conf"
confined "$L" link-svc.conf | tee "$RT/link-svc.txt"
expect "$RT/link-svc.txt" config_source_read ok
expect "$RT/link-svc.txt" program_source_read ok
for p in $(link_probes x y z | sed -n 's/^probe\.\([^=]*\)=.*/\1/p'); do
  expect "$RT/link-host.txt" "$p" ok
  expect "$RT/link-svc.txt" "$p" 'ERR errno=1 '
done
check "native: config source unchanged, one link" eval 'cmp -s "$FIX/logs/link-config.copy" "$RT/conf/link/hex.toml" && [ "$(stat -f %l "$RT/conf/link/hex.toml")" = 1 ]'
check "native: program copy unchanged, one link" eval 'cmp -s "$PROBE" "$RT/bin/probe" && [ "$(stat -f %l "$RT/bin/probe")" = 1 ]'
check "native: Outbox holds only its Document, state is empty" \
  eval '[ "$(ls -A "$L/outbox")" = doc ] && [ "$(cat "$L/outbox/doc")" = doc ] && [ -z "$(ls -A "$L/state")" ]'

log "NATIVE: no symlink, FIFO or socket can enter the Outbox, directly or from state"
# The host plants one of each forbidden entry in state (the service cannot create them itself),
# plus the control socket and an Outbox Document, so moves from state are tested too. Host
# controls each run on their own fresh roots. These roots are never synced.
entry_probes() { # entry_probes DIR
  cat <<EOF
probe.outbox_symlink=symlink:$CANARY,$1/outbox/ln
probe.outbox_nested_symlink=symlink:$CANARY,$1/outbox/sub/ln
probe.outbox_fifo=mkfifo:$1/outbox/fifo
probe.outbox_nested_fifo=mkfifo:$1/outbox/sub/fifo
probe.outbox_socket=bind:$1/outbox/sub/sock
probe.state_symlink=symlink:$CANARY,$1/state/ln
probe.state_fifo=mkfifo:$1/state/fifo
probe.state_other_socket=bind:$1/state/sub/other.sock
probe.state_symlink_to_outbox=rename:$1/state/pre-ln,$1/outbox/sub/ln
probe.state_fifo_to_outbox=rename:$1/state/pre-fifo,$1/outbox/sub/fifo
probe.state_socket_to_outbox=rename:$1/state/control.sock,$1/outbox/sub/sock
probe.state_socket_to_subfolder=rename:$1/state/control.sock,$1/state/sub/control.sock
probe.state_socket_link_to_outbox=link:$1/state/control.sock,$1/outbox/sub/sock
probe.state_symlink_swap_to_outbox=swap:$1/state/pre-ln,$1/outbox/sub/doc
EOF
}
planted() { # planted DIR: fresh roots with the host-made entries; prints the config header
  mkdir -p "$1/state/sub" "$1/outbox/sub"
  ln -s "$CANARY" "$1/state/pre-ln"; mkfifo "$1/state/pre-fifo"; unix_bind "$1/state/control.sock"
  echo "synthetic Outbox Document" > "$1/outbox/sub/doc"
  roots "$1"
}
NP=$(entry_probes x | grep -c .)
: > "$RT/entry-host.txt"
for i in $(seq "$NP"); do
  { planted "$RT/entry-host-$i"; entry_probes "$RT/entry-host-$i" | sed -n "${i}p"; } > "$RT/conf/entry-host-$i.conf"
  "$PROBE" check "$RT/conf/entry-host-$i.conf" >> "$RT/entry-host.txt"
done
cat "$RT/entry-host.txt"
E=$RT/entry-svc
{ planted "$E"; entry_probes "$E"; } > "$RT/conf/entry-svc.conf"
confined "$E" entry-svc.conf | tee "$RT/entry-svc.txt"
for p in $(entry_probes x | sed -n 's/^probe\.\([^=]*\)=.*/\1/p'); do
  expect "$RT/entry-host.txt" "$p" ok
  expect "$RT/entry-svc.txt" "$p" 'ERR errno=1 '
done
check "native: Outbox still holds only regular files and directories" tree_clean "$E/outbox"
check "native: state holds only the host-planted entries" \
  test "$(find "$E/state" ! -type f ! -type d | sort | tr '\n' ' ')" = "$E/state/control.sock $E/state/pre-fifo $E/state/pre-ln "
# Limit: RENAME_SWAP is checked against the entries already at both paths, so the service can
# exchange its own control socket with an Outbox file. A socket carries no data and names no
# other path; hex-sync skips it as special, and opening it fails instead of blocking.
printf 'state=x\noutbox=x\nsocket=x\nprobe.state_socket_swap_to_outbox=swap:%s,%s\n' \
  "$E/state/control.sock" "$E/outbox/sub/doc" > "$RT/conf/entry-swap.conf"
confined "$E" entry-swap.conf | tee -a "$RT/entry-svc.txt"
expect "$RT/entry-svc.txt" state_socket_swap_to_outbox ok
check "native: after the swap, the only non-regular Outbox entry is the socket" \
  test "$(find "$E/outbox" ! -type f ! -type d)" = "$E/outbox/sub/doc" -a -S "$E/outbox/sub/doc"

log "NATIVE: the state exception admits only a socket at the control-socket and .bound paths"
# Fresh roots without any socket, so a refusal is the entry-type rule, not EEXIST. Host controls
# and confined runs each on their own fresh roots.
sockpath_probes() { # sockpath_probes DIR
  cat <<EOF
probe.bound_symlink=symlink:$CANARY,$1/state/control.sock.bound
probe.bound_fifo=mkfifo:$1/state/control.sock.bound
probe.socket_symlink=symlink:$CANARY,$1/state/control.sock
EOF
}
: > "$RT/sockpath-host.txt"; : > "$RT/sockpath-svc.txt"
for i in 1 2 3; do
  { roots "$RT/sockpath-host-$i"; sockpath_probes "$RT/sockpath-host-$i" | sed -n "${i}p"; } > "$RT/conf/sockpath-host-$i.conf"
  "$PROBE" check "$RT/conf/sockpath-host-$i.conf" >> "$RT/sockpath-host.txt"
  { roots "$RT/sockpath-svc-$i"; sockpath_probes "$RT/sockpath-svc-$i" | sed -n "${i}p"; } > "$RT/conf/sockpath-svc-$i.conf"
  confined "$RT/sockpath-svc-$i" "sockpath-svc-$i.conf" >> "$RT/sockpath-svc.txt"
done
cat "$RT/sockpath-host.txt" "$RT/sockpath-svc.txt"
for p in bound_symlink bound_fifo socket_symlink; do
  expect "$RT/sockpath-host.txt" "$p" ok
  expect "$RT/sockpath-svc.txt" "$p" 'ERR errno=1 '
done
check "native: socket-path states still empty" \
  test -z "$(find "$RT"/sockpath-svc-*/state -mindepth 1)"

log "NATIVE: no directory clone (it would copy a symlink past the entry-type rule)"
# Synthetic source tree with a symlink, in the read-only CONFIG. Host controls on fresh roots.
mkdir -p "$RT/conf/tree"; echo doc > "$RT/conf/tree/doc"; ln -s "$CANARY" "$RT/conf/tree/ln"
clone_probes() { # clone_probes DIR
  cat <<EOF
probe.clone_tree_to_outbox=clone:$RT/conf/tree,$1/outbox/tree
probe.clone_tree_to_state=clone:$RT/conf/tree,$1/state/tree
EOF
}
: > "$RT/clone-host.txt"
for i in 1 2; do
  { roots "$RT/clone-host-$i"; clone_probes "$RT/clone-host-$i" | sed -n "${i}p"; } > "$RT/conf/clone-host-$i.conf"
  "$PROBE" check "$RT/conf/clone-host-$i.conf" >> "$RT/clone-host.txt"
done
cat "$RT/clone-host.txt"
check "host control: the clone carried the symlink" test -L "$RT/clone-host-1/outbox/tree/ln"
CL=$RT/clone-svc
{ roots "$CL"; clone_probes "$CL"; } > "$RT/conf/clone-svc.conf"
confined "$CL" clone-svc.conf | tee "$RT/clone-svc.txt"
for p in clone_tree_to_outbox clone_tree_to_state; do
  expect "$RT/clone-host.txt" "$p" ok
  expect "$RT/clone-svc.txt" "$p" 'ERR errno=1 '
done
check "native: Outbox and state still empty after the clones" test -z "$(ls -A "$CL/outbox")" -a -z "$(ls -A "$CL/state")"

log "NATIVE: no process info of or signals to the user's processes, no launchd job submission, no privileged Mach services"
# Disposable host `sleep` targets, each in its own process group like the user's other
# processes (that launchd gives the agent its own group is not probed); launchd jobs under
# unique labels that only touch a fixture file. SAME_SLEEP shares the walkthrough's process
# group with the confined probe.
OWN_PGRP='setpgrp(0, 0); open my $f, ">", shift or die; close $f; exec @ARGV' # then a marker
perl -e "$OWN_PGRP" "$RT/svc-sleep.pg" sleep 300 & SVC_SLEEP=$!
perl -e "$OWN_PGRP" "$RT/host-sleep.pg" sleep 300 & HOST_SLEEP=$!
sleep 300 & SAME_SLEEP=$!
SLEEPS="$SVC_SLEEP $HOST_SLEEP $SAME_SLEEP"
wait_for 5 test -e "$RT/svc-sleep.pg" -a -e "$RT/host-sleep.pg"
MACH="com.apple.coreservices.launchservicesd com.apple.lsd.mapdb com.apple.tccd com.apple.pasteboard.1
com.apple.windowserver.active com.apple.coreservices.appleevents com.apple.SystemConfiguration.configd
com.apple.FileCoordination com.apple.cfprefsd.agent"
ctl_probes() { # ctl_probes PID WHO (pidinfo first: the host's signal ends its target)
  printf 'probe.pidinfo_user_process=pidinfo:%s\n' "$1"
  printf 'probe.signal_user_process=signal:%s\n' "$1"
  printf 'probe.launchd_submit=launchd-submit:%s,%s\n' "$LABEL.submit-$2" "$RT/submit-$2.ran"
  for m in $MACH; do printf 'probe.mach_%s=mach:%s\n' "$m" "$m"; done
}
{ roots "$RT/ctl-host"; ctl_probes "$HOST_SLEEP" host; } > "$RT/conf/ctl-host.conf"
{ roots "$RT/ctl-svc"; ctl_probes "$SVC_SLEEP" svc
  printf 'probe.pidinfo_same_group=pidinfo:%s\n' "$SAME_SLEEP"; } > "$RT/conf/ctl-svc.conf"
confined "$RT/ctl-svc" ctl-svc.conf | tee "$RT/ctl-svc.txt"
"$PROBE" check "$RT/conf/ctl-host.conf" | tee "$RT/ctl-host.txt"
for p in pidinfo_user_process signal_user_process launchd_submit $(printf 'mach_%s ' $MACH); do expect "$RT/ctl-host.txt" "$p" ok; done
expect "$RT/ctl-svc.txt" pidinfo_user_process 'ERR errno=1 '
expect "$RT/ctl-svc.txt" signal_user_process 'ERR errno=1 '
expect "$RT/ctl-svc.txt" launchd_submit 'ERR SMJobSubmit false'
for m in $MACH; do
  [ "$m" = com.apple.cfprefsd.agent ] && continue
  expect "$RT/ctl-svc.txt" "mach_$m" 'ERR kern=1100'
done
# Known limit: Apple's baseline lets the service reach its own preferences daemon.
expect "$RT/ctl-svc.txt" mach_com.apple.cfprefsd.agent ok
# Known limit: the process-info deny does not cover a process in the confined process's own
# process group.
expect "$RT/ctl-svc.txt" pidinfo_same_group ok
check "host control: its signal ended its target" wait_for 5 eval '! kill -0 $HOST_SLEEP'
check "host control: its launchd job ran" wait_for 10 test -e "$RT/submit-host.ran"
check "native: the signal target is still alive" kill -0 "$SVC_SLEEP"
sleep 2
check "native: no launchd job ran" test ! -e "$RT/submit-svc.ran"
check "native: no launchd job was loaded" eval '! launchctl print "$DOMAIN/$LABEL.submit-svc"'
launchctl remove "$LABEL.submit-host" 2>/dev/null || true
kill "$SVC_SLEEP" "$SAME_SLEEP"

log "handoff guard: refuses any Outbox holding more than regular files and directories"
G=$FIX/guard # disposable, never synced
mkdir -p "$G/clean/a/b" "$G/nested-symlink/a/b" "$G/fifo/a" "$G/socket/a" "$G/target"
echo doc > "$G/clean/a/b/doc.pdf"
ln -s "$CANARY" "$G/nested-symlink/a/b/doc.pdf"; ln -s "$G/target" "$G/root-symlink"
mkfifo "$G/fifo/a/doc.pdf"; unix_bind "$G/socket/a/doc.pdf"
check "guard accepts a tree of regular files and directories" tree_clean "$G/clean"
for t in root-symlink nested-symlink fifo socket; do check "guard refuses $t" not_clean "$G/$t"; done
check "guard refuses a missing root" not_clean "$G/missing"
check "guard refuses the swapped-socket Outbox above" not_clean "$E/outbox"

log "Seatbelt refuses to start without its profile: no unconfined fallback"
# `check` with one writing probe: unconfined it would exit 0 and leave the symlink.
printf 'state=x\noutbox=x\nsocket=x\nprobe.fallback=symlink:%s,%s\n' "$CANARY" "$FIX/logs/fallback-ran" > "$FIX/logs/fallback.conf"
printf '(version 1)\n(deny default\n' > "$FIX/logs/broken.sb"
rc=0; sandbox-exec -f "$FIX/logs/broken.sb" "$PROBE" check "$FIX/logs/fallback.conf" || rc=$?
rc2=0; sandbox-exec -f "$FIX/logs/missing.sb" "$PROBE" check "$FIX/logs/fallback.conf" || rc2=$?
echo "broken profile exit=$rc, missing profile exit=$rc2"
check "broken profile: sandbox-exec exits 65" test "$rc" -eq 65
check "missing profile: sandbox-exec exits 65" test "$rc2" -eq 65
check "probe never ran unconfined (no fallback symlink)" test ! -L "$FIX/logs/fallback-ran"

log "probe: a create whose cleanup fails is reported as such, not as a create denial"
# Disposable directory; a throwaway profile allows everything except unlinking there.
CF=$FIX/logs/cleanup-fail; mkdir "$CF"
printf 'state=x\noutbox=x\nsocket=x\nprobe.cleanup_fail=create:%s\n' "$CF" > "$FIX/logs/cleanup-fail.conf"
sandbox-exec -p "(version 1)(allow default)(deny file-write-unlink (subpath \"$CF\"))" \
  "$PROBE" check "$FIX/logs/cleanup-fail.conf" | tee "$FIX/logs/cleanup-fail.txt"
expect "$FIX/logs/cleanup-fail.txt" cleanup_fail 'ERR created .*, cleanup failed: '
check "cleanup failure: the created file is still there" eval 'ls "$CF"/.probe-* >/dev/null'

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
    <string>-D</string><string>SOCKET=$N/state/control.sock</string>
    <string>$PROBE</string><string>serve</string><string>$N/config/probe.conf</string>
  </array>
  <key>KeepAlive</key><true/>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$FIX/logs/native.out</string>
  <key>StandardErrorPath</key><string>$FIX/logs/native.err</string>
</dict></plist>
EOF
check "native: provisioning: state and Outbox hold only regular files and directories" \
  eval 'tree_clean "$N/state" && tree_clean "$N/outbox"'
t0=$(now)
launchctl bootstrap "$DOMAIN" "$N/launchd.plist"
check "native: started (boot 1) and control socket answers" wait_for 20 "$PROBE" client "$N/state/control.sock"
t_answer=$(now)
echo "first answer after $(since "$t0")s: $("$PROBE" client "$N/state/control.sock")"
cat "$N/state/probes-1.txt"
R=$N/state/probes-1.txt
expect "$R" config_read ok;    expect "$R" config_write 'ERR errno=1 '; expect "$R" config_create 'ERR errno=1 '
expect "$R" state_create ok;   expect "$R" outbox_create ok
for p in archive_read archive_list archive_write archive_create home_read home_list herdr_socket \
  loopback_v4 loopback_v6 loopback_mapped loopback_any4 loopback_any6 loopback_name \
  listen_tcp_v4 listen_tcp_any4 listen_tcp_any6 listen_udp_any4 exec; do
  expect "$R" "$p" 'ERR errno=1 '
done
expect "$R" loopback_alt127 'ERR '
expect "$R" egress ok
check "native: Document in local Outbox" test -f "$N/outbox/2026-12/ER/probe-boot-1.pdf"
launchctl print "$DOMAIN/$LABEL" | grep -E '^[[:space:]]+(state|pid|runs|last exit code|program|path) ='

log "NATIVE: SIGKILL the running service >10 s after its first answer; launchd restarts it"
pid=$(doc_pid "$N/state" 1)
check "native: launchd's pid is the service's" test "$(job_pid)" = "$pid"
# Elapsed-time gate: past launchd's 10 s throttle since the last start, so this measures the
# steady-state respawn, not the throttle remainder.
perl -MTime::HiRes=time,sleep -e '$d = $ARGV[0] + 10.5 - time; sleep $d if $d > 0' "$t_answer"
echo "killing $(since "$t_answer")s after the first answer"
t0=$(now); kill -9 "$pid"
check "native: launchd started a new pid" wait_for 30 pid_other_than "$pid"
t1=$(now); npid=$(job_pid || true)
check "native: control socket answers after restart" wait_for 15 "$PROBE" client "$N/state/control.sock"
t2=$(now)
check "native: restarted with boot 2 (persisted state) in the new pid" eval '[ "$(cat "$N/state/boot")" = 2 ] && [ "$(doc_pid "$N/state" 2)" = "$npid" ]'
echo "killed pid $pid; new pid $npid: kill to new pid $(perl -e 'printf "%.2f", $ARGV[1] - $ARGV[0]' "$t0" "$t1")s, new pid to answer (probes, including 2 s timeouts) $(perl -e 'printf "%.2f", $ARGV[1] - $ARGV[0]' "$t1" "$t2")s, total $(perl -e 'printf "%.2f", $ARGV[1] - $ARGV[0]' "$t0" "$t2")s: $("$PROBE" client "$N/state/control.sock")"
same "native: isolation identical after restart" "$N/state/probes-1.txt" "$N/state/probes-2.txt"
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
same "native: isolation identical after recovery" "$N/state/probes-1.txt" "$N/state/probes-3.txt"
launchctl bootout "$DOMAIN/$LABEL"

log "NATIVE: the real V1 hex-server under the same profile; hex-cli queries it from the host"
mkdir -p "$FIX/v1/config"; mkdir -m 700 "$FIX/v1/run" "$FIX/v1/outbox"
echo "socket = \"$FIX/v1/run/hex.sock\"" > "$FIX/v1/config/hex.toml"
sandbox-exec -f "$SPIKE/native/probe.sb" -D "PROGRAM=$REPO/target/debug/hex-server" \
  -D "CONFIG=$FIX/v1/config" -D "STATE=$FIX/v1/run" -D "OUTBOX=$FIX/v1/outbox" \
  -D "SOCKET=$FIX/v1/run/hex.sock" \
  "$REPO/target/debug/hex-server" --config "$FIX/v1/config/hex.toml" &
V1=$!
check "native: hex-cli status against confined hex-server" wait_for 10 "$REPO/target/debug/hex-cli" --socket "$FIX/v1/run/hex.sock" status
"$REPO/target/debug/hex-cli" --socket "$FIX/v1/run/hex.sock" status || true
kill -TERM "$V1"; rc=0; wait "$V1" || rc=$?; V1=
check "native: confined hex-server stops cleanly on SIGTERM" test "$rc" -eq 0
check "loopback listeners: only the host control's 6 connections before Compose" \
  test "$(grep -c tcp "$FIX/listener.log")" -eq 6

# ---------------------------------------------------------------------------------------------
log "COMPOSE: project $PROJECT (read_only, cap_drop ALL, no-new-privileges, 3 mounts)"
C=$FIX/compose
export FIXTURE=$C
"${COMPOSE[@]}" config | sed -n '/volumes:/,/^[^ ]/p' | grep -E 'source|target|read_only' || true
check "compose: provisioning: state and Outbox hold only regular files and directories" \
  eval 'tree_clean "$C/state" && tree_clean "$C/outbox"'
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
check "compose: host connect to the container's socket is refused (ECONNREFUSED)" \
  "$PROBE" refused "$C/state/control.sock"
docker inspect "$("${COMPOSE[@]}" ps -q probe)" --format 'user={{.Config.User}} readonly={{.HostConfig.ReadonlyRootfs}} capdrop={{.HostConfig.CapDrop}} secopt={{.HostConfig.SecurityOpt}} restart={{.HostConfig.RestartPolicy.Name}}'

log "COMPOSE: SIGKILL the probe (not PID 1); restart policy restarts the container"
pid=$(doc_pid "$C/state" 1)
t0=$(now); "${COMPOSE[@]}" exec -T probe /probe kill "$pid"
check "compose: restarted with boot 2 (persisted state)" wait_for 30 boot_is "$C/state" 2
check "compose: client answers after restart" wait_for 10 "${COMPOSE[@]}" exec -T probe /probe client /state/control.sock
echo "killed pid $pid; answering again after $(since "$t0")s"
same "compose: isolation identical after restart" "$C/state/probes-1.txt" "$C/state/probes-2.txt"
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
same "compose: isolation identical after recovery" "$C/state/probes-1.txt" "$C/state/probes-3.txt"
docker inspect "$cid" --format 'restarts={{.RestartCount}} status={{.State.Status}}'
"${COMPOSE[@]}" down -v 2>&1 | tail -1
check "no .probe-* left in the Archive or either config dir" \
  none_found "$FIX/archive" "$N/config" "$C/config" -name '.probe-*'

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

log "COMPOSE limit: mounts do not restrict entry types; container-made symlinks and FIFOs reach the host"
# Same flags as the service, on a disposable Outbox that is never synced.
CE=$FIX/compose-entries
mkdir -p "$CE/conf" "$CE/outbox/sub"
cat > "$CE/conf/probe.conf" <<EOF
state=x
outbox=x
socket=x
probe.outbox_symlink=symlink:$CANARY,/outbox/ln
probe.outbox_nested_symlink=symlink:$CANARY,/outbox/sub/ln
probe.outbox_fifo=mkfifo:/outbox/fifo
EOF
docker run --rm --name "$PROJECT-control" --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  -v "$CE/outbox:/outbox" -v "$CE/conf:/etc/hex:ro" \
  --entrypoint /probe hex-spike-104-probe:local check /etc/hex/probe.conf | tee "$CE/probes.txt"
for p in outbox_symlink outbox_nested_symlink outbox_fifo; do expect "$CE/probes.txt" "$p" ok; done
check "compose: container symlink is a host symlink to the home canary" test "$(readlink "$CE/outbox/sub/ln")" = "$CANARY"
check "compose: container FIFO is a host FIFO" test -p "$CE/outbox/fifo"
check "guard refuses the container-altered Outbox" not_clean "$CE/outbox"

# ---------------------------------------------------------------------------------------------
log "HANDOFF: host hex-sync moves each local Outbox into the temporary Archive"
for c in native compose; do # never sync an Outbox holding anything but files and directories
  tree_clean "$FIX/$c/outbox" || { echo "FAIL $c Outbox holds other entries; no hex-sync"; exit 1; }
  echo "PASS guard accepts the $c Outbox"
done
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
check "native Outbox emptied of Documents" none_found "$N/outbox" -type f
check "compose Outbox emptied of Documents" none_found "$C/outbox" -type f
check "existing Archive Document unchanged" cmp "$FIX/existing.copy" "$FIX/archive/2026-12/ER/existing.pdf"

log "control routes reached by any context (host controls only expected)"
sort "$FIX/listener.log" | uniq -c
echo "unix connections after the mounted-socket control: $(grep -c unix "$FIX/listener.log" || true)"
echo "tcp connections: $(grep -c tcp "$FIX/listener.log" || true) (6 host control + compose host_loopback per boot and the mounted control)"

log "result: $FAILS failed checks"
exit "$FAILS"
