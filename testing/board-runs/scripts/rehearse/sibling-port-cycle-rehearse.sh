#!/bin/bash
# The PC rehearsal of sibling-port-cycle.sh: the script run by the board-x86 busybox with a PATH that
# holds only the board's applets, against a stand-in soft_connect file.
#
#   sibling-port-cycle-rehearse.sh BUSYBOX WORKDIR
#
# Checks: every cycle writes disconnect then connect, and the log has a timed line for each; a TERM in
# the middle of a cycle leaves the controller connected; a missing controller stops it with exit 2.
set -euo pipefail
busybox=${1:?usage: sibling-port-cycle-rehearse.sh BUSYBOX WORKDIR}
work=${2:?usage: sibling-port-cycle-rehearse.sh BUSYBOX WORKDIR}
here=$(cd "$(dirname "$0")/.." && pwd)
applets="ash cat cp cut date df dmesg du false find flock free grep head hexdump id install ip kill less ln login ls md5sum mkdir mv ping ps rm rmdir sed sh sha256sum sleep sync tail top tr uname wc xargs"
fail() { printf 'FAIL %s\n' "$*"; exit 1; }
ok() { printf 'ok   %s\n' "$*"; }

rm -rf "$work"
mkdir -p "$work/bin" "$work/sys/class/udc/1000480000.usb" "$work/proc"
for a in $applets; do ln -s "$busybox" "$work/bin/$a"; done
soft=$work/sys/class/udc/1000480000.usb/soft_connect
printf 'connect\n' >"$soft"
printf '123.45 67.89\n' >"$work/proc/uptime"
run() { env -i PATH="$work/bin" SYS="$work/sys" PROC="$work/proc" "$@" "$busybox" sh "$here/sibling-port-cycle.sh"; }

# Three quick cycles. A writer that records each write shows the order.
log=$work/one.log
run CYCLES=3 OFF=0 ON=0 LOG="$log" || fail "three cycles exited $?"
[ "$(grep -c ' disconnect (cycle' "$log")" = 3 ] || fail "disconnects: $(cat "$log")"
[ "$(grep -c ' connect (cycle' "$log")" = 3 ] || fail "connects: $(cat "$log")"
grep -q '^done: 3 cycles$' "$log" || fail "no done line: $(cat "$log")"
grep -E '^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8} 123\.45 67\.89 disconnect \(cycle 1, write status 0\)$' "$log" >/dev/null ||
  fail "a line's form: $(head -n 1 "$log")"
ok "each cycle writes disconnect then connect, each timed, with the uptime"
mapfile -t words < <(sed -n 's/.* \(disconnect\|connect\) (cycle.*/\1/p' "$log")
[ "${words[*]}" = "disconnect connect disconnect connect disconnect connect" ] || fail "order: ${words[*]}"
grep -qx connect "$soft" || fail "left as: $(cat "$soft")"
ok "in order, and left connected"

# A TERM while it is off the bus.
log=$work/two.log
# Started straight from env, so the PID is the script's own shell (env execs busybox).
env -i PATH="$work/bin" SYS="$work/sys" PROC="$work/proc" CYCLES=50 OFF=3 ON=3 LOG="$log" \
  "$busybox" sh "$here/sibling-port-cycle.sh" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT
sleep 1
grep -qx disconnect "$soft" || fail "not off the bus after 1 s: $(cat "$soft")"
kill -TERM "$pid"
wait "$pid" || fail "TERM: exit $?"
grep -qx connect "$soft" || fail "left as $(cat "$soft") after TERM"
tail -n 1 "$log" | grep -q ' connect (cycle 1' || fail "TERM's write not logged: $(tail -n 1 "$log")"
ok "a TERM while off the bus leaves the controller connected"

# No such controller.
set +e
env -i PATH="$work/bin" SYS="$work/sys" PROC="$work/proc" UDC=nope LOG="$work/three.log" \
  "$busybox" sh "$here/sibling-port-cycle.sh" 2>"$work/three.err"
rc=$?
set -e
[ "$rc" = 2 ] && grep -q 'is not there' "$work/three.err" || fail "missing controller: rc $rc, $(cat "$work/three.err")"
ok "a controller that is not there stops it with exit 2"
