#!/bin/sh
# Stand-ins for the PC rehearsal of D12-run.sh (rehearse.sh runs them). Each role is one command the
# board script calls. Every path comes from the environment the rehearsal sets: nothing here touches
# the real /sys, a real USB device, a real service or a real network. Output formats are the stand-in's
# own: the real lemnos-ctl is used for `validate` only (see ctl below).
#
#   standin.sh lemnosd WORLD REALCTL ARGS...   the second daemon: detaches the webcam's interfaces from
#                                              uvcvideo (as USBDEVFS_DISCONNECT does), then serves its
#                                              socket until TERM. STUB=1 ignores TERM (the KILL path);
#                                              FAIL_START=1 refuses to start, as a daemon with a bad
#                                              socket directory would
#   standin.sh ctl WORLD REALCTL ARGS...       lemnos-ctl: validate runs the real binary, the rest answer
#                                              from the world's state
#   standin.sh systemctl WORLD ARGS...        is-active / stop / show MainPID, from the world's state files
#   standin.sh app-start WORLD                 the app's start.sh: marks stereo-live active
#   standin.sh stats WORLD                     the app's /stats: fps while it runs, else 0
#   standin.sh watcher WORLD                   the sysfs stand-in for uvcvideo's bind: a bind is refused
#                                              while the claiming lemnosd is alive, as a busy interface is
set -u
role=$1; W=$2; shift 2
DRV=$W/sys/bus/usb/drivers/uvcvideo
DEVDIR=$W/sys/bus/usb/devices

alive() { test -n "$1" && kill -0 "$1" 2>/dev/null; }

case $role in
lemnosd)
  shift
  board= sock=
  while test $# -gt 0; do
    case $1 in
      --board) board=$2; shift 2 ;;
      --socket) sock=$2; shift 2 ;;
      *) echo "lemnosd: unexpected argument $1" >&2; exit 2 ;;
    esac
  done
  if test -n "${FAIL_START:-}"; then
    echo "lemnosd: cannot create the socket directory for $sock" >&2
    exit 1
  fi
  test -f "$board" || { echo "lemnosd: no board file $board" >&2; exit 1; }
  sed -n 's/^frame_bytes = //p; s/.*frame_bytes = \([0-9][0-9]*\).*/\1/p' "$board" | head -n1 >"$W/frame-bytes"
  # The webcam's interfaces leave uvcvideo: the link goes, and the claim is this process's.
  for d in "$DEVDIR"/3-1:*; do
    test -d "$d" || continue
    rm -f "$DRV/$(basename "$d")"
    rm -rf "$d/video4linux"   # the kernel takes the camera's video nodes with the driver
  done
  echo $$ >"$W/claim-pid"
  rm -f "$sock"
  exec env STUB=${STUB:-} python3 -c '
import os, signal, socket, sys, time
if os.environ.get("STUB"):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
s = socket.socket(socket.AF_UNIX)
s.bind(sys.argv[1])
s.listen(1)
while True:
    time.sleep(0.2)
' "$sock" "$W/bin/lemnosd"
  ;;
ctl)
  real=$1; shift
  if test "${1:-}" = validate; then exec "$real" "$@"; fi
  test "${1:-}" = --socket || { echo "lemnos-ctl: usage: lemnos-ctl --socket PATH COMMAND" >&2; exit 2; }
  sock=$2; shift 2
  test -S "$sock" || { echo "lemnos-ctl: cannot connect to $sock" >&2; exit 1; }
  cmd=${1:-}; shift || true
  case $cmd in
  list)
    if test -e "$W/gone"; then
      echo "webcam uvc failed Failed [the device is gone: retrying, and waiting to be opened again by name, next try in 2000 ms]"
    elif test "$(cat "$W/frame-bytes" 2>/dev/null || echo 0)" -lt 1000000; then
      echo "webcam uvc running Ok [frames are larger than the stream buffer: each one is dropped and counted]"
    else
      echo "webcam uvc running Ok"
    fi
    ;;
  describe)
    echo "webcam uvc running Ok"
    if test "$(cat "$W/frame-bytes" 2>/dev/null || echo 0)" -lt 1000000; then echo "frames are larger than the stream buffer: each one is dropped and counted"; fi
    if test -e "$W/streaming"; then echo "state: streaming"; else echo "state: idle"; fi
    test -e "$W/gone" && echo "retrying: attempt 1, last reason: the device is gone, next try in 2000 ms"
    ;;
  call)
    m=${2:-}
    case $m in
    format_count) echo 2 ;;
    format) echo "$3 stand-in format $3" ;;
    select_format|stop) rm -f "$W/streaming"; test "$m" = select_format || true ;;
    start)
      if test -e "$W/gone"; then echo "lemnos-ctl: webcam is retrying: NO_DEVICE" >&2; exit 1; fi
      date +%s >"$W/start-time"; : >"$W/streaming" ;;
    counters)
      if test -e "$W/gone"; then echo "lemnos-ctl: webcam: NO_DEVICE" >&2; exit 1; fi
      now=$(date +%s); t0=$(cat "$W/start-time" 2>/dev/null || echo "$now")
      echo "frames=0 dropped=$(( (now - t0) * 10 + 1 )) errors=0" ;;
    *) echo "lemnos-ctl: stand-in does not know $m" >&2; exit 1 ;;
    esac
    ;;
  *) echo "lemnos-ctl: stand-in does not know $cmd" >&2; exit 2 ;;
  esac
  ;;
systemctl)
  cmd=$1; shift
  case $cmd in
  is-active) s=$(cat "$W/state/$1" 2>/dev/null || echo inactive); echo "$s"; test "$s" = active ;;
  stop) echo inactive >"$W/state/$1" ;;
  show) cat "$W/installed.pid" ;;
  *) exit 2 ;;
  esac
  ;;
app-start)
  mkdir -p "$W/state"; echo active >"$W/state/stereo-live"
  ;;
stats)
  if test "$(cat "$W/state/stereo-live" 2>/dev/null)" = active; then printf '{"fps": %s, "frames": 1}\n' "$(cat "$W/fps")"; else echo '{"fps": 0}'; fi
  ;;
watcher)
  while :; do
    if test -s "$DRV/bind"; then
      i=$(cat "$DRV/bind"); : >"$DRV/bind"
      if alive "$(cat "$W/claim-pid" 2>/dev/null)"; then
        echo "bind $i: busy (claimed)" >>"$W/bind.log"
      elif test -d "$DEVDIR/$i"; then
        ln -s "$DEVDIR/$i" "$DRV/$i"; echo "bind $i: ok" >>"$W/bind.log"
      fi
    fi
    sleep 1
  done
  ;;
consumer)
  # A stand-in for uvc-frames-check: the same lines, from the world's state. It is not streaming
  # refuses as the real one does; a frame larger than the buffer never reaches it.
  expect=frames seconds=1 dir= fb=
  while test $# -gt 0; do
    case $1 in
      --socket|--device) shift 2 ;;
      --seconds) seconds=$2; shift 2 ;;
      --expect) expect=$2; shift 2 ;;
      --sample-dir) dir=$2; shift 2 ;;
      --frame-bytes) fb=$2; shift 2 ;;
      *) echo "uvc-frames-check: unexpected $1" >&2; exit 2 ;;
    esac
  done
  if test ! -e "$W/streaming"; then echo "result FAIL: open frames: refused: the device is not running"; exit 1; fi
  if test "$(cat "$W/frame-bytes" 2>/dev/null || echo 0)" -lt 1000000; then n=0; else n=30; fi
  echo "frames $n"; echo "sequence_gaps 0"; echo "truncated 0"; echo "bytes_per_frame 6"
  if test -n "$dir" && test "$n" -gt 0; then mkdir -p "$dir"; printf '\377\330\001\002\377\331' >"$dir/sample.bin"; fi
  if test "$expect" = none; then
    if test "$n" -eq 0; then echo "result ok"; exit 0; fi
    echo "result FAIL: $n frames reached the consumer; none should"; exit 1
  fi
  if test "$n" -gt 0; then echo "result ok"; exit 0; fi
  echo "result FAIL: no frame in the check's time"; exit 1
  ;;
unplug)
  # The camera leaves: the stream stops, and the device is gone until it is plugged in again.
  : >"$W/gone"; rm -f "$W/streaming"
  ;;
replug)
  # Plugged in: the kernel binds uvcvideo, and the driver detaches it again on its next tick.
  rm -f "$W/gone"
  for d in "$DEVDIR"/3-1:*; do
    test -d "$d" || continue
    ln -s "$d" "$DRV/$(basename "$d")"
    rm -f "$DRV/$(basename "$d")"; rm -rf "$d/video4linux"
  done
  ;;
*) echo "standin: unknown role $role" >&2; exit 2 ;;
esac
