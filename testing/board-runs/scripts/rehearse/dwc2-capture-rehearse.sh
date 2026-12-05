#!/bin/bash
# The PC rehearsal of dwc2-capture.sh: the script run by the board-x86 busybox (exactly the board's
# applets, build-d12-busybox.sh) with a PATH that holds only those applets, against a stand-in of the
# controller's debugfs, /proc and /sys. An applet the board lacks fails here as it would there.
#
#   dwc2-capture-rehearse.sh BUSYBOX WORKDIR
#
# Checks: the ring keeps KEEP snapshots and says which is newest; each snapshot has the time, state,
# fifo, every endpoint file, the controller's interrupt line and the network counters; testmode and
# regdump are never read in the loop (the stand-in's testmode can't be read at all); the stop takes the
# closing regdump and removes the PID file; a missing debugfs directory stops it at once with exit 2.
set -euo pipefail
busybox=${1:?usage: dwc2-capture-rehearse.sh BUSYBOX WORKDIR}
work=${2:?usage: dwc2-capture-rehearse.sh BUSYBOX WORKDIR}
here=$(cd "$(dirname "$0")/.." && pwd)
applets="ash cat cp cut date df dmesg du false find flock free grep head hexdump id install ip kill less ln login ls md5sum mkdir mv ping ps rm rmdir sed sh sha256sum sleep sync tail top tr uname wc xargs"

rm -rf "$work"
mkdir -p "$work/bin" "$work/debug/1000480000.usb" "$work/proc" "$work/sys/class/net/usb0/statistics"
for a in $applets; do ln -s "$busybox" "$work/bin/$a"; done
dbg=$work/debug/1000480000.usb
for f in state fifo ep0 ep1in ep2out ep3in params hw_params dr_mode regdump; do
  printf '%s of the stand-in\n' "$f" >"$dbg/$f"
done
printf 'secret\n' >"$dbg/testmode"
chmod 000 "$dbg/testmode"
printf '123.45 67.89\n' >"$work/proc/uptime"
printf ' 41:   5000   0  GICv2 105 Level  1000480000.usb\n 42:   10   0  GICv2 106 Level  other\n' >"$work/proc/interrupts"
for c in tx_bytes rx_bytes tx_packets; do printf '7\n' >"$work/sys/class/net/usb0/statistics/$c"; done

fail() { printf 'FAIL %s\n' "$*"; exit 1; }
ok() { printf 'ok   %s\n' "$*"; }

out=$work/out
env -i PATH="$work/bin" DWC2_DEBUGFS="$dbg" OUT="$out" KEEP=3 NET_IF=usb0 PROC="$work/proc" SYS="$work/sys" \
  "$busybox" sh "$here/dwc2-capture.sh" &
pid=$!
sleep 5
kill -TERM "$pid"
wait "$pid" || fail "the capture did not end cleanly on TERM (exit $?)"

ls -d "$out"/snap-* | wc -l | grep -qx 3 || fail "the ring keeps 3 snapshots: $(ls "$out")"
ok "the ring keeps KEEP snapshots"
read -r count newest <"$out/latest" || fail "no latest"
[ "$count" -ge 3 ] || fail "only $count snapshots taken in 5 s"
snap=$out/$newest
for f in when state fifo ep0 ep1in ep2out ep3in interrupts net; do
  [ -s "$snap/$f" ] || fail "$newest has no $f"
done
ok "the newest snapshot ($newest of $((count + 1))) has the time, state, fifo, every endpoint, interrupts, net"
grep -q '1000480000.usb' "$snap/interrupts" && ! grep -q other "$snap/interrupts" || fail "interrupts: $(cat "$snap/interrupts")"
ok "the controller's interrupt line, and only it"
grep -q 'tx_bytes:7' "$snap/net" || fail "net: $(cat "$snap/net")"
ok "the network counters, labelled"
for f in testmode regdump params hw_params dr_mode; do
  [ ! -e "$snap/$f" ] || fail "$f read in the loop"
done
ok "testmode, regdump and the fixed files are not read in the loop"
for f in params.txt hw_params.txt dr_mode.txt regdump-start.txt regdump-end.txt started stopped; do
  [ -s "$out/$f" ] || fail "no $f"
done
[ ! -e "$out/pid" ] || fail "the PID file is left after the stop"
ok "the start and stop files, and the closing regdump; the PID file removed"

set +e
env -i PATH="$work/bin" DWC2_DEBUGFS="$work/debug/none" OUT="$work/out2" "$busybox" sh "$here/dwc2-capture.sh" 2>"$work/err"
code=$?
set -e
[ "$code" = 2 ] && grep -q 'is not there' "$work/err" || fail "a missing debugfs: exit $code, $(cat "$work/err")"
[ ! -e "$work/out2" ] || fail "a missing debugfs made the output directory"
ok "a missing debugfs directory stops it at once, saying why"
