#!/bin/bash
# pc-usb-watch.sh: the PC's view of a USB gadget, once a second, read as a normal user from sysfs, for
# USB-IN-STALL step 5. No root, no usbmon. One line per second goes to OUTFILE.
#
#   pc-usb-watch.sh SERIAL OUTFILE      runs until stopped (kill its PID)
#
# Each line: the UTC time (to the millisecond), then the device found by its USB serial, as
# `path=… devnum=… speed=… urbnum=…`, then the counters of the network interface its NCM function
# has on the PC (`if=… rx_bytes=… rx_packets=… rx_errors=… rx_dropped=… tx_bytes=… tx_packets=…
# tx_errors=…`). `urbnum` counts every URB the PC has submitted to the device. If it keeps rising
# while rx_bytes stands still, the PC is still asking for IN data and the device is not answering. A
# second with no device says `absent`; the device number changes when the gadget enumerates again.
#
# SYS (default /sys) is a stand-in's in the rehearsal.
set -u
serial=${1:?usage: pc-usb-watch.sh SERIAL OUTFILE}
out=${2:?usage: pc-usb-watch.sh SERIAL OUTFILE}
sys=${SYS:-/sys}

line() {
  local d dev="" i net
  for d in "$sys"/bus/usb/devices/*; do
    [[ -f $d/serial ]] || continue
    [[ $(<"$d/serial") == "$serial" ]] || continue
    dev=$d
    break
  done
  if [[ -z $dev ]]; then
    printf ' absent'
    return
  fi
  printf ' path=%s devnum=%s speed=%s urbnum=%s' "${dev##*/}" "$(<"$dev/devnum")" "$(<"$dev/speed")" \
    "$(<"$dev/urbnum")"
  for i in "$dev"/"${dev##*/}":*/net/*; do
    [[ -d $i/statistics ]] || continue
    net=${i##*/}
    printf ' if=%s' "$net"
    local c
    for c in rx_bytes rx_packets rx_errors rx_dropped tx_bytes tx_packets tx_errors; do
      printf ' %s=%s' "$c" "$(<"$i/statistics/$c")"
    done
  done
}

while :; do
  { printf '%s' "$(date -u '+%Y-%m-%dT%H:%M:%S.%3N')"; line; printf '\n'; } >>"$out" 2>&1
  sleep 1
done
