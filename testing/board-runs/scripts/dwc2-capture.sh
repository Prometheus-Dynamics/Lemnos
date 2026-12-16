#!/bin/sh
# dwc2-capture.sh: the reference board's USB device controller (dwc2), as its debugfs shows it, once a
# second, kept as a ring, for USB-IN-STALL step 6. Runs on the board as root under the board's own sh,
# with only the board's applets: there is no echo, test or printf on its PATH, so every line it writes
# goes through cat.
#
#   dwc2-capture.sh        runs until stopped: kill -TERM the PID in $OUT/pid
#
# Environment (defaults in brackets):
#   DWC2_DEBUGFS  the controller's debugfs directory [/sys/kernel/debug/usb/1000480000.usb]
#   OUT           where the capture goes [/run/dwc2-capture]; /run is RAM, so copy it off before a reboot
#   KEEP          snapshots kept; the oldest is written over [180]
#   NET_IF        the gadget's network interface, whose counters go in each snapshot [none]
#   PROC, SYS     /proc and /sys, a stand-in's in the PC rehearsal
#
# Read once at the start and once at the stop: params, hw_params, dr_mode and regdump. regdump reads the
# host-mode registers too. On a controller in device mode that may raise a mode-mismatch interrupt (the
# kernel's own note in drivers/usb/dwc2/debugfs.c), so regdump is never read in the loop. testmode is
# writable and never touched.
#
# Each second: state, fifo and every endpoint file (ep0, epNin, epNout: the device-mode registers, the
# requests queued and total_data), the controller's line in interrupts and NET_IF's counters. A file it
# can't read leaves its error in the snapshot in its place.

set -u
DBG=${DWC2_DEBUGFS:-/sys/kernel/debug/usb/1000480000.usb}
OUT=${OUT:-/run/dwc2-capture}
KEEP=${KEEP:-180}
NET_IF=${NET_IF:-}
PROC=${PROC:-/proc}
SYS=${SYS:-/sys}
# The controller's interrupt is requested under its device name, the directory's own name.
IRQ=${DBG##*/}

if ! ls "$DBG/state" >/dev/null 2>&1; then
  cat >&2 <<EOF
dwc2-capture: $DBG/state is not there. Either debugfs is not mounted at /sys/kernel/debug, or the
kernel has no CONFIG_DEBUG_FS, or the controller has another device name: see ls /sys/kernel/debug/usb.
EOF
  exit 2
fi
mkdir -p "$OUT" || exit 2

# Once, at the start.
for name in params hw_params dr_mode; do
  cat "$DBG/$name" >"$OUT/$name.txt" 2>&1
done
{ date -u '+%Y-%m-%dT%H:%M:%S'; cat "$PROC/uptime"; } >"$OUT/started" 2>&1
cat "$DBG/regdump" >"$OUT/regdump-start.txt" 2>&1
cat >"$OUT/pid" <<EOF
$$
EOF

stop() {
  { date -u '+%Y-%m-%dT%H:%M:%S'; cat "$PROC/uptime"; } >"$OUT/stopped" 2>&1
  cat "$DBG/regdump" >"$OUT/regdump-end.txt" 2>&1
  rm -f "$OUT/pid"
  exit 0
}
trap stop TERM INT

n=0
while :; do
  slot=$((n % KEEP))
  d=$OUT/snap-$slot
  rm -rf "$d"
  mkdir "$d"
  { date -u '+%Y-%m-%dT%H:%M:%S'; cat "$PROC/uptime"; } >"$d/when" 2>&1
  for f in "$DBG"/*; do
    name=${f##*/}
    case $name in
      testmode | params | hw_params | dr_mode | regdump) continue ;;
    esac
    cat "$f" >"$d/$name" 2>&1
  done
  grep -e "$IRQ" "$PROC/interrupts" >"$d/interrupts" 2>&1
  case $NET_IF in
    ?*) grep -H '' "$SYS/class/net/$NET_IF/statistics/"* >"$d/net" 2>&1 ;;
  esac
  # Written last: the newest whole snapshot, and how many came before it.
  cat >"$OUT/latest" <<EOF
$n snap-$slot
EOF
  n=$((n + 1))
  sleep 1
done
