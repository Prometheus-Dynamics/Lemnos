#!/bin/sh
# sibling-port-cycle.sh: takes a board's USB device off the bus and puts it back, CYCLES times, through
# its controller's soft_connect, for USB-IN-STALL step 6. Run on Raze #1 as root, as a transient unit:
# the board's Orion link runs over this same USB port, so the shell that starts it loses its link at
# the first disconnect, and the unit goes on without it. Uses only the board's applets: there is no
# echo, test or printf on its PATH, so every write goes through cat.
#
#   systemd-run --unit=r10-sibling-cycle /run/sibling-port-cycle.sh
#
# Environment (defaults in brackets):
#   UDC      the controller, as /sys/class/udc names it [1000480000.usb]
#   CYCLES   how many times [20]
#   OFF      seconds off the bus each time [2]
#   ON       seconds on the bus after each time [20]
#   LOG      one line per change: the UTC time, the uptime, and what was written [/run/sibling-cycle.log]
#   SYS      /sys, a stand-in's in the PC rehearsal; PROC likewise for /proc
#
# However it ends (the last cycle, TERM or INT), the controller is left connected.

set -u
UDC=${UDC:-1000480000.usb}
CYCLES=${CYCLES:-20}
OFF=${OFF:-2}
ON=${ON:-20}
LOG=${LOG:-/run/sibling-cycle.log}
SYS=${SYS:-/sys}
PROC=${PROC:-/proc}
SOFT=$SYS/class/udc/$UDC/soft_connect

# Writes WORD to soft_connect and logs it with the time. The kernel takes "connect" and "disconnect"
# with the newline cat gives.
put() {
  cat >"$SOFT" <<EOF
$1
EOF
  ok=$?
  { date -u '+%Y-%m-%dT%H:%M:%S'; cat "$PROC/uptime"; } | tr '\n' ' ' >>"$LOG"
  cat >>"$LOG" <<EOF
$1 (cycle $n, write status $ok)
EOF
}

if ! ls "$SOFT" >/dev/null 2>&1; then
  cat >&2 <<EOF
sibling-port-cycle: $SOFT is not there; see ls $SYS/class/udc
EOF
  exit 2
fi

n=0
finish() {
  put connect
  exit 0
}
trap finish TERM INT

while :; do
  case $n in
    "$CYCLES") break ;;
  esac
  n=$((n + 1))
  put disconnect
  sleep "$OFF"
  put connect
  sleep "$ON"
done
cat >>"$LOG" <<EOF
done: $n cycles
EOF
