#!/bin/bash
# The rehearsal of pc-usb-watch.sh against a stand-in sysfs: the gadget found by its serial among other
# devices, its NCM interface's counters read, a second without the device written as `absent`, and the
# device found again at a new device number once it is back.
#
#   pc-usb-watch-rehearse.sh WORKDIR
set -euo pipefail
work=${1:?usage: pc-usb-watch-rehearse.sh WORKDIR}
here=$(cd "$(dirname "$0")/.." && pwd)
fail() { printf 'FAIL %s\n' "$*"; exit 1; }
ok() { printf 'ok   %s\n' "$*"; }

rm -rf "$work"
devs=$work/sys/bus/usb/devices
device() { # PATH SERIAL DEVNUM
  mkdir -p "$devs/$1/$1:1.1/net/usbX/statistics" "$devs/$1/$1:1.0"
  printf '%s\n' "$2" >"$devs/$1/serial"
  printf '%s\n' "$3" >"$devs/$1/devnum"
  printf '480\n' >"$devs/$1/speed"
  printf '100\n' >"$devs/$1/urbnum"
  for c in rx_bytes rx_packets rx_errors rx_dropped tx_bytes tx_packets tx_errors; do
    printf '5\n' >"$devs/$1/$1:1.1/net/usbX/statistics/$c"
  done
}
device 1-4.1 someoneelse 29
device 1-4.2 a317bcbee5226d57 30
mkdir -p "$devs/usb1" # a root hub: no serial file read as ours
log=$work/watch.log

SYS=$work/sys "$here/pc-usb-watch.sh" a317bcbee5226d57 "$log" &
pid=$!
# The watch stops however the rehearsal ends, a failure included.
trap 'kill "$pid" 2>/dev/null || true' EXIT
sleep 2.5
first=$(head -n 1 "$log")
[[ $first =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}\.[0-9]{3}\ path=1-4\.2\ devnum=30\ speed=480\ urbnum=100\ if=usbX\ rx_bytes=5 ]] ||
  fail "the first line: $first"
ok "the gadget by its serial, with its NCM interface's counters"
rm -rf "${devs:?}/1-4.2"
sleep 2
tail -n 1 "$log" | grep -q ' absent$' || fail "gone: $(tail -n 1 "$log")"
ok "a second with no device says absent"
device 1-4.2 a317bcbee5226d57 31
sleep 2
tail -n 1 "$log" | grep -q 'devnum=31' || fail "back: $(tail -n 1 "$log")"
ok "found again at its new device number"
grep -q "devnum=29" "$log" && fail "another device read as the gadget"
ok "no other device read as the gadget"
