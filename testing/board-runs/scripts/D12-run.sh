#!/bin/sh
# D12-run.sh: the uvc board run (testing/board-runs/D12.md), checks 0 to 9, in order.
#
# It runs under the shipped busybox ash (D12_BB, /run/d12/bin/busybox), which it re-executes itself
# under. The board's own applets come first on PATH. An applet the board lacks is taken from the
# shipped busybox through a directory of links in the run directory (timeout, od, awk, basename,
# readlink, wget, sort, dirname, touch, chmod, seq). Nothing is written under /data: every run path
# is on tmpfs (/run/d12). The app's own start script is run, and nothing else of the app is touched.
#
# Run as root on the board, under the board lock (AGENTS.md): this script takes
# /run/lock/board-gpu.lock itself. It never stops, restarts or reconfigures the installed lemnosd:
# it starts a second lemnosd with its own socket and a board file that holds only the camera, and
# that second one never holds the watchdog (no hw-watchdog device in its board file).
#
# The camera is found in sysfs by its ids (CAM_IDS, 1bcf:0b15: SPCA2650). Exactly one device must
# match, or the run refuses before anything is changed. Any other device is never touched.
#
# Settings (environment):
#   STATS_URL        the app's stats URL [http://127.0.0.1:8765/stats] (stereo_live listens on 8765)
#   BUS_PORT         optional: the camera's port, which must match CAM_IDS; by default it is found
#   CAM_IDS          the camera's idVendor:idProduct [1bcf:0b15]
#   FMT_UNCOMP       the format index of an uncompressed (YUYV) mode, from check 2
#   FMT_MJPEG        the format index of an MJPEG mode, from check 2
#   YUV_BYTES        the YUYV frame size, width x height x 2 [read from the format reply when it has
#                    the width and height; set this when it does not]
#   SMALL_FRAME_BYTES  check 6: the buffer size of the small-buffer board file [65536]; it must be
#                    below the largest MJPEG frame, so that frame is dropped
#   FRAME_BYTES      the frame_bytes of the board file [4147200]
#   D12_UNPLUG, D12_REPLUG  hands steps 7 and 8 as commands (the rehearsal's); without them, and
#                    without a terminal, those checks are NOT-RUN
#   D12_* paths: the defaults are under /run/d12 (the rehearsal overrides them, see rehearse/D12)
#
# Output: one line per check: ok, FAIL, HAND (the operator compares by hand; not a pass) or
# NOT-RUN (not a pass, with the reason). The run directory keeps every command's output. The restore
# runs on every exit once the run has changed something: normal, failure, INT, TERM and HUP. It
# stops this run's lemnosd by PID, rebinds the camera's interfaces to uvcvideo, restarts the app if
# it was running, and checks its /stats fps.

# Before anything else, and with nothing but the shell's own words: the run continues under the
# shipped busybox ash, which has the applets the board lacks (see the header).
BB=${D12_BB:-/run/d12/bin/busybox}
case ${D12_UNDER_BB:-} in
  '') D12_UNDER_BB=1 exec "$BB" ash "$0" "$@" ;;
esac
CAM_IDS=${CAM_IDS:-1bcf:0b15}
FRAME_BYTES=${FRAME_BYTES:-4147200}
SYS=${D12_SYS:-/sys}
DRV=${D12_DRV:-$SYS/bus/usb/drivers/uvcvideo}
DEVDIR=$SYS/bus/usb/devices
USBMON=${D12_USBMON:-/sys/kernel/debug/usb/usbmon}
LEMNOSD=${D12_LEMNOSD:-/run/d12/bin/lemnosd}
CTL=${D12_CTL:-/run/d12/bin/lemnos-ctl}
RUNS=${D12_RUNS:-/run/d12/runs}
SOCK=${D12_SOCK:-/run/d12/lemnosd.sock}
SYSTEMCTL=${D12_SYSTEMCTL:-systemctl}
APP_UNIT=${D12_APP_UNIT:-stereo-live}
APP_START=${D12_APP_START:-/data/app/stereo/start.sh}
INSTALLED_BOARD=${D12_INSTALLED_BOARD:-/etc/lemnos/board.toml}
FETCH=${D12_FETCH:-$BB wget -q -T 5 -O -}
LOCKFILE=${D12_LOCK:-/run/lock/board-gpu.lock}
STATS_URL=${STATS_URL:-http://127.0.0.1:8765/stats}
WEBCAM=webcam
CONSUMER_BIN=${D12_CONSUMER:-/run/d12/bin/lemnos-uvc-frames-check}
WINDOW=${D12_WINDOW:-10}
FPS_WAIT=${D12_FPS_WAIT:-30}
STOP_WAIT=${D12_STOP_WAIT:-10}
SAMPLE_SLEEP=${D12_SAMPLE_SLEEP:-2}

say() { echo "$*"; }
die() { echo "D12-run: $*" >&2; exit 2; }

# Under the board lock, once. D12_LOCK=none skips it (the PC rehearsal only).
if test -z "${D12_LOCKED:-}" && test "$LOCKFILE" != none; then
  D12_LOCKED=1 flock -n "$LOCKFILE" "$BB" ash "$0" "$@"
  rc=$?
  test "$rc" = 1 && echo "D12-run: the board lock $LOCKFILE is held by another session" >&2
  exit "$rc"
fi
test "$(id -u)" = 0 || test -n "${D12_NONROOT:-}" || die "run as root on the board"
test -n "${STATS_URL:-}" || die "STATS_URL is required (the app's /stats URL, read from its own config)"

STAMP=$(date -u +%Y%m%dT%H%M%SZ)
RUN=$RUNS/$STAMP
mkdir -p "$RUN" || die "cannot make $RUN"
RESULTS=$RUN/results
: >"$RESULTS"
LOG=$RUN/log

log() { echo "$*" >>"$LOG"; }
# verdict NAME STATUS TEXT: one line on the screen and in the results file.
verdict() { printf '%-10s %-7s %s\n' "$1" "$2" "$3"; printf '%s %s %s\n' "$1" "$2" "$3" >>"$RESULTS"; log "== $1 $2 $3"; }

# ---- the state the restore needs (written as it changes, read by the restore) ----
PID_FILE=$RUN/lemnosd.pid
USBMON_PID=$RUN/usbmon.pid
IFACES=$RUN/ifaces
APP_WAS_ACTIVE=$RUN/app-was-active
INSTALLED_PID_BEFORE=$RUN/installed-pid-before

# alive PID WANT: the pid runs and its command line names WANT (never signals a pid it did not start).
alive() { test -n "$1" && test -r "/proc/$1/cmdline" && tr "\0" " " <"/proc/$1/cmdline" 2>/dev/null | grep -q "$2"; }

stop_pid() { # PID WANT: TERM, wait 10 s, KILL. Only a pid this run recorded, checked by its command line.
  alive "$1" "$2" || return 0
  kill -TERM "$1" 2>/dev/null
  n=0
  while alive "$1" "$2" && test "$n" -lt "$STOP_WAIT"; do sleep 1; n=$((n + 1)); done
  alive "$1" "$2" && kill -KILL "$1" 2>/dev/null
  n=0
  while alive "$1" "$2" && test "$n" -lt 5; do sleep 1; n=$((n + 1)); done
  ! alive "$1" "$2"
}

stop_lemnosd() { # the second daemon only: by its recorded pid
  test -s "$PID_FILE" || return 0
  p=$(cat "$PID_FILE")
  stop_pid "$p" lemnosd || { verdict stop FAIL "second lemnosd pid $p did not end"; return 1; }
  rm -f "$PID_FILE"
  return 0
}

stop_usbmon() {
  test -s "$USBMON_PID" || return 0
  p=$(cat "$USBMON_PID")
  stop_pid "$p" "cat" || true
  rm -f "$USBMON_PID"
}

rebind() { # IFACE: put the interface back on uvcvideo, if it is not there
  i=$1
  test -e "$DRV/$i" && return 0
  test -d "$DEVDIR/$i" || { log "rebind $i: no such interface"; return 1; }
  n=0
  while test "$n" -lt 3; do
    echo "$i" >"$DRV/bind" 2>>"$LOG"
    test -e "$DRV/$i" && return 0
    sleep 1
    n=$((n + 1))
  done
  return 1
}

# fps_positive N: true when the decimal N is above 0 (no awk: the integer and fraction digits).
fps_positive() {
  fp_i=${1%%.*}; fp_f=${1#*.}
  test "$1" = "$fp_i" && fp_f=0
  case "$fp_i$fp_f" in *[1-9]*) return 0 ;; esac
  return 1
}
fps_check() { # up to FPS_WAIT s for /stats fps above 0
  n=0
  while test "$n" -lt "$FPS_WAIT"; do
    body=$($FETCH "$STATS_URL" 2>/dev/null)
    fps=$(printf '%s' "$body" | sed -n 's/.*"fps"[[:space:]]*:[[:space:]]*\([0-9.][0-9.]*\).*/\1/p' | head -n1)
    if test -n "$fps" && fps_positive "$fps"; then
      verdict app-fps ok "stats fps $fps after $n s"
      return 0
    fi
    sleep 1
    n=$((n + 1))
  done
  verdict app-fps FAIL "no fps above 0 in /stats within $FPS_WAIT s (last: '${fps:-none}')"
  return 1
}

RESTORED=
restore() {
  test -n "$RESTORED" && return 0
  RESTORED=1
  # The restore runs to its end: a further INT, TERM or HUP does not cut it short.
  trap '' INT TERM HUP
  say "restore: stopping this run's processes and putting the camera back on uvcvideo"
  stop_usbmon
  stop_lemnosd
  if test -s "$IFACES"; then
    for i in $(cat "$IFACES"); do
      if rebind "$i"; then verdict "rebind-$i" ok "on uvcvideo again"; else verdict "rebind-$i" FAIL "not bound back to uvcvideo"; fi
    done
  fi
  if test "$(cat "$APP_WAS_ACTIVE" 2>/dev/null)" = 1; then
    "$APP_START" >"$RUN/app-start.log" 2>&1 &
    sleep 2
    fps_check
  else
    say "restore: $APP_UNIT was not running before the run; not started"
  fi
  inst=$(cat "$INSTALLED_PID_BEFORE" 2>/dev/null)
  now=$($SYSTEMCTL show -p MainPID --value lemnosd 2>/dev/null)
  if test "$(cat "$RUN/installed-active-before" 2>/dev/null)" = active && test "$($SYSTEMCTL is-active lemnosd 2>/dev/null)" = active && test "$inst" = "$now"; then
    verdict installed ok "the installed lemnosd is the same process (pid $now), active"
  else
    verdict installed FAIL "the installed lemnosd changed: was $inst, now $now"
  fi
  say "results: $RESULTS   log: $LOG"
}

# Summary, after the restore (the EXIT trap below), so the restore's own verdicts count too. Defined
# before the trap is set: an early exit (a start that fails) runs it too.
summary() {
  fails=$(awk '$2=="FAIL"' "$RESULTS" | wc -l)
  hands=$(awk '$2=="HAND"' "$RESULTS" | wc -l)
  notrun=$(awk '$2=="NOT-RUN"' "$RESULTS" | wc -l)
  passed=$(awk '$2=="ok"' "$RESULTS" | wc -l)
  say "== summary: $passed ok, $fails FAIL, $hands HAND (by hand), $notrun NOT-RUN"
  if test "$fails" = 0 && test "$hands" = 0 && test "$notrun" = 0; then say "== RESULT: all checks passed"; return 0; fi
  say "== RESULT: not passed"
  return 1
}

interrupted() { log "interrupted by signal: restoring"; exit 130; }
trap 'st=$?; restore; summary || { test "$st" = 0 && st=1; }; exit $st' EXIT
trap interrupted INT TERM HUP

# ---- the applets the board lacks, from the shipped busybox (links in the run directory) ----
TOOLS=$RUN/tools
mkdir -p "$TOOLS" || die "cannot make $TOOLS"
for a in timeout od awk basename readlink wget sort dirname touch chmod seq; do
  command -v "$a" >/dev/null 2>&1 || ln -s "$BB" "$TOOLS/$a"
done
PATH="$TOOLS:$PATH"

# ---- the camera: found in sysfs by its ids. Exactly one device may match, or the run refuses
# before anything is changed. A given BUS_PORT must match too. No other device is touched.
n=0
found=
for d in "$DEVDIR"/*; do
  test -f "$d/idVendor" || continue
  case ${d##*/} in *:*) continue ;; esac
  ids="$(cat "$d/idVendor" 2>/dev/null):$(cat "$d/idProduct" 2>/dev/null)"
  if test "$ids" = "$CAM_IDS"; then n=$((n + 1)); found=${d##*/}; fi
done
if test -n "${BUS_PORT:-}"; then
  test -f "$DEVDIR/$BUS_PORT/idVendor" || die "refused: no device $BUS_PORT (nothing changed)"
  ids="$(cat "$DEVDIR/$BUS_PORT/idVendor"):$(cat "$DEVDIR/$BUS_PORT/idProduct")"
  test "$ids" = "$CAM_IDS" || die "refused: $BUS_PORT is $ids, not $CAM_IDS (nothing changed)"
fi
test "$n" = 1 || die "refused: $n devices have the ids $CAM_IDS; exactly one is needed (nothing changed)"
BUS_PORT=$found
BUS=${BUS_PORT%%-*}
echo "camera: $CAM_IDS at $BUS_PORT (found in sysfs)"

# ---- check 0: the camera's descriptors, recorded before anything is changed ----
say "== run $RUN"
DEV=$DEVDIR/$BUS_PORT
test -d "$DEV" || { verdict pre FAIL "no USB device $BUS_PORT under $DEVDIR"; exit 1; }
{
  for f in idVendor idProduct manufacturer product bcdDevice speed; do
    printf '%s: %s\n' "$f" "$(cat "$DEV/$f" 2>/dev/null)"
  done
  for d in "$DEVDIR"/$BUS_PORT:*; do
    test -d "$d" || continue
    printf '%s class %s subclass %s number %s driver %s\n' "$(basename "$d")" \
      "$(cat "$d/bInterfaceClass" 2>/dev/null)" "$(cat "$d/bInterfaceSubClass" 2>/dev/null)" \
      "$(cat "$d/bInterfaceNumber" 2>/dev/null)" "$(basename "$(readlink "$d/driver" 2>/dev/null)" 2>/dev/null)"
  done
} >"$RUN/descriptors.txt"
"$BB" hexdump -v -e '16/1 "%02x " "\n"' "$DEV/descriptors" >"$RUN/descriptors.hex" 2>/dev/null
command -v lsusb >/dev/null 2>&1 && lsusb -v -s "$BUS:" >"$RUN/lsusb-v.txt" 2>&1
verdict check0 ok "descriptors recorded in $RUN/descriptors.txt (and .hex)"

# ---- preflight: the installed daemon and its board are not ours to change ----
test -x "$LEMNOSD" || die "no lemnosd at $LEMNOSD"
test -x "$CTL" || die "no lemnos-ctl at $CTL"
if grep -q 'driver *= *"uvc"' "$INSTALLED_BOARD" 2>/dev/null; then
  die "the installed board $INSTALLED_BOARD names a uvc device: the camera would have two owners; stop here"
fi
$SYSTEMCTL is-active lemnosd >"$RUN/installed-active-before" 2>/dev/null
$SYSTEMCTL show -p MainPID --value lemnosd >"$INSTALLED_PID_BEFORE" 2>/dev/null

# The board file for the run: the webcam only, as D12.md gives it.
write_board() { # FILE FRAME_BYTES
  cat >"$1" <<BOARD
format = "lemnos.board"
schema_version = 1

[board]
id = "d12-webcam"

[[devices]]
id = "$WEBCAM"
driver = "uvc"
bus = "usb:$BUS_PORT"
config = { frame_bytes = $2 }

[devices.streams.frames]
buffers = 4
buffer_bytes = $2
BOARD
}
write_board "$RUN/board.toml" "$FRAME_BYTES"
if $CTL validate "$RUN/board.toml" >"$RUN/validate.txt" 2>&1; then
  verdict validate ok "lemnos-ctl validate accepts the board file"
else
  verdict validate FAIL "board file refused (see $RUN/validate.txt)"; exit 1
fi

# ---- check 1: the camera's interfaces are on uvcvideo before lemnosd starts ----
ls "$DRV" >"$RUN/uvcvideo-before.txt" 2>&1
grep "^$BUS_PORT:" "$RUN/uvcvideo-before.txt" >"$IFACES" || :
if test -s "$IFACES"; then
  verdict check1-pre ok "bound to uvcvideo before start: $(tr '\n' ' ' <"$IFACES")"
else
  verdict check1-pre FAIL "no $BUS_PORT interface is bound to uvcvideo: nothing for the driver to detach"; exit 1
fi
VIDEO_BEFORE=$(ls -d "$DEVDIR"/$BUS_PORT:*/video4linux/video* 2>/dev/null | wc -l)

# Stop the app (it holds the camera) and remember whether it ran, so the restore restarts it only then.
if $SYSTEMCTL is-active "$APP_UNIT" >/dev/null 2>&1; then echo 1 >"$APP_WAS_ACTIVE"; else echo 0 >"$APP_WAS_ACTIVE"; fi
if ! $SYSTEMCTL stop "$APP_UNIT" >"$RUN/app-stop.log" 2>&1; then
  verdict app-stop FAIL "systemctl stop $APP_UNIT failed (see $RUN/app-stop.log)"; exit 1
fi
verdict app-stop ok "$APP_UNIT stopped (was running: $(cat "$APP_WAS_ACTIVE"))"

# ---- start the second daemon: its own socket, the given board file, no watchdog ----
# start_second BOARD NAME: the result is a verdict named NAME.
start_second() {
  rm -f "$SOCK"
  # The installed unit's service-manager variables must not reach this daemon: its readiness and
  # watchdog messages would go to the installed unit's notify socket, and its file descriptor store
  # would hand it the installed daemon's descriptors.
  unset NOTIFY_SOCKET WATCHDOG_USEC WATCHDOG_PID LISTEN_FDS LISTEN_PID LISTEN_FDNAMES
  "$LEMNOSD" --board "$1" --socket "$SOCK" >>"$RUN/lemnosd.log" 2>&1 &
  echo $! >"$PID_FILE"
  P=$(cat "$PID_FILE")
  n=0
  # Until the socket is there: while the child lives (right after the fork it is still this shell,
  # so its command line does not name lemnosd yet; alive is checked once it has had the time).
  while test ! -S "$SOCK" && test "$n" -lt 30 && test -d "/proc/$P"; do sleep 1; n=$((n + 1)); done
  if test -S "$SOCK" && alive "$P" lemnosd; then
    verdict "$2" ok "second lemnosd pid $P on $SOCK, board $(basename "$1")"
  else
    verdict "$2" FAIL "second lemnosd did not come up after ${n}s (alive: $(alive "$P" lemnosd && echo yes || echo no), socket: $(test -S "$SOCK" && echo yes || echo no)); see $RUN/lemnosd.log"
    return 1
  fi
  if ls -l /proc/$P/fd 2>/dev/null | grep -q watchdog; then
    verdict "nowatchdog-$2" FAIL "the second lemnosd holds a watchdog device"
  else
    verdict "nowatchdog-$2" ok "the second lemnosd holds no watchdog"
  fi
  return 0
}
start_second "$RUN/board.toml" start || exit 1

# Check 1, after start: the links are gone, the camera's video nodes are gone, health Ok, idle.
ctl() { "$CTL" --socket "$SOCK" "$@"; }
ls "$DRV" >"$RUN/uvcvideo-after.txt" 2>&1
left=$(grep "^$BUS_PORT:" "$RUN/uvcvideo-after.txt" | tr '\n' ' ')
VIDEO_AFTER=$(ls -d "$DEVDIR"/$BUS_PORT:*/video4linux/video* 2>/dev/null | wc -l)
ctl list >"$RUN/list-1.txt" 2>&1
ctl describe $WEBCAM >"$RUN/describe-1.txt" 2>&1
if test -z "$left" && test "$VIDEO_AFTER" -eq 0 && grep "^$WEBCAM " "$RUN/list-1.txt" | grep -qw Ok && grep -q 'state: idle' "$RUN/describe-1.txt"; then
  verdict check1 ok "interfaces left uvcvideo, video nodes gone ($VIDEO_BEFORE -> $VIDEO_AFTER), health Ok, state idle"
else
  verdict check1 FAIL "still on uvcvideo: '${left:-none}'; video nodes $VIDEO_BEFORE -> $VIDEO_AFTER; see $RUN/list-1.txt and describe-1.txt"
fi

# ---- check 2: the formats, to compare by hand with lsusb -v ----
N=$(ctl call $WEBCAM format_count 2>>"$LOG")
: >"$RUN/formats.txt"
if test -n "$N" && test "$N" -gt 0 2>/dev/null; then
  i=0
  while test "$i" -lt "$N"; do ctl call $WEBCAM format "$i" >>"$RUN/formats.txt" 2>&1; i=$((i + 1)); done
  verdict check2 HAND "$N formats recorded in $RUN/formats.txt: compare each frame size and interval with $RUN/lsusb-v.txt (or descriptors.hex) by hand"
else
  verdict check2 FAIL "format_count answered '$N'"
fi

# Usbmon, when present: the capture of this bus, into FILE, for the time the caller runs.
usbmon_start() { # FILE
  if test -r "$USBMON/${BUS}u"; then cat "$USBMON/${BUS}u" >"$1" 2>/dev/null & echo $! >"$USBMON_PID"; return 0; fi
  return 1
}
usbmon_stop() { stop_usbmon; }
order_ok() { # FILE: SET_CUR probe, GET_CUR probe, SET_CUR commit, SET_INTERFACE, in that order
  awk 'BEGIN { p = g = c = s = 0 }
    / s 21 01 0100 / { if (!p) p = NR }
    / s a1 81 0100 / { if (!g) g = NR }
    / s 21 01 0200 / { if (!c) c = NR }
    / s 01 0b / { if (!s) s = NR }
    END { exit !(p && g && c && s && p < g && g < c && c < s) }' "$1"
}

# ---- check 3: select an uncompressed mode and an MJPEG mode, start, watch usbmon, stop ----
NO_USBMON="no usbmon on this board ($USBMON/${BUS}u is absent; no module is loaded for it): the order of the control requests has no witness here, so it is not checked"
if test ! -r "$USBMON/${BUS}u"; then
  verdict check3 NOT-RUN "$NO_USBMON"
elif test -z "${FMT_UNCOMP:-}" || test -z "${FMT_MJPEG:-}"; then
  verdict check3 NOT-RUN "FMT_UNCOMP and FMT_MJPEG are not set"
else
  c3=ok
  for mode in uncomp mjpeg; do
    case $mode in uncomp) idx=$FMT_UNCOMP ;; mjpeg) idx=$FMT_MJPEG ;; esac
    mon=$RUN/usbmon-3-$mode.txt
    if ! usbmon_start "$mon"; then verdict check3 FAIL "usbmon for bus $BUS is not readable ($USBMON/${BUS}u)"; c3=FAIL; break; fi
    sleep 1
    if ctl call $WEBCAM select_format "$idx" >>"$LOG" 2>&1 && ctl call $WEBCAM start >>"$LOG" 2>&1; then
      sleep 3
      ctl call $WEBCAM stop >>"$LOG" 2>&1
    else
      c3=FAIL; log "check3 $mode: select/start refused"
    fi
    usbmon_stop
    sleep 1
    if order_ok "$mon"; then
      log "check3 $mode: order ok"
      grep -m1 ' s 01 0b ' "$mon" | sed 's/^/  SET_INTERFACE: /' >>"$RUN/check3-alt.txt"
    else
      c3=FAIL; log "check3 $mode: probe/commit/interface order not seen (file $mon)"
    fi
  done
  if test "$c3" = ok; then verdict check3 ok "SET_CUR probe, GET_CUR probe, SET_CUR commit, SET_INTERFACE in order, both modes (see $RUN/check3-alt.txt for the alternate: check it covers dwMaxPayloadTransferSize by hand)"; else verdict check3 FAIL "see $RUN/log and usbmon-3-*.txt"; fi
fi

# ---- check 4: streaming with no consumer ----
ctl call $WEBCAM select_format "${FMT_UNCOMP:-0}" >>"$LOG" 2>&1 || true
if ctl call $WEBCAM start >>"$LOG" 2>&1; then
  a=$(ctl call $WEBCAM counters 2>>"$LOG"); sleep "$WINDOW"; b=$(ctl call $WEBCAM counters 2>>"$LOG")
  ctl list >"$RUN/list-4.txt" 2>&1
  f=$(printf '%s' "$b" | sed -n 's/.*frames[^0-9]*\([0-9][0-9]*\).*/\1/p' | head -n1)
  d1=$(printf '%s' "$a" | sed -n 's/.*dropped[^0-9]*\([0-9][0-9]*\).*/\1/p' | head -n1)
  d2=$(printf '%s' "$b" | sed -n 's/.*dropped[^0-9]*\([0-9][0-9]*\).*/\1/p' | head -n1)
  if test "${f:-x}" = 0 && test -n "$d1" && test -n "$d2" && test "$d2" -gt "$d1" && grep "^$WEBCAM " "$RUN/list-4.txt" | grep -qw Ok; then
    verdict check4 ok "frames 0, dropped $d1 -> $d2 in $WINDOW s, health Ok (rate by hand against the camera's)"
  else
    verdict check4 FAIL "counters before '$a' after '$b'; see $RUN/list-4.txt"
  fi
  if timeout 5 "$CTL" --socket "$SOCK" list >/dev/null 2>&1; then :; else verdict check4-host FAIL "lemnos-ctl list did not answer within 5 s"; fi
  ctl call $WEBCAM stop >>"$LOG" 2>&1
else
  verdict check4 FAIL "start refused (see $RUN/log)"
fi

# ---- the frames check: uvc-frames-check reads `frames` through the socket and checks it ----
# frames_run SECONDS EXPECT NAME [FRAME_BYTES]: the consumer's report goes to NAME.txt; 0 when it passed.
frames_run() {
  rn=$1; rex=$2; rname=$3; rfb=${4:-}
  if test -n "$rfb"; then
    "$CONSUMER_BIN" --socket "$SOCK" --device "$WEBCAM" --seconds "$rn" --expect "$rex" \
      --sample-dir "$RUN/samples-$rname" --frame-bytes "$rfb" >"$RUN/$rname.txt" 2>>"$LOG"
  else
    "$CONSUMER_BIN" --socket "$SOCK" --device "$WEBCAM" --seconds "$rn" --expect "$rex" \
      --sample-dir "$RUN/samples-$rname" >"$RUN/$rname.txt" 2>>"$LOG"
  fi
  rrc=$?
  cat "$RUN/$rname.txt" >>"$LOG" 2>/dev/null
  return $rrc
}
frames_summary() { grep -E '^(frames|sequence_gaps|truncated|bytes_per_frame) ' "$RUN/$1.txt" 2>/dev/null | tr '\n' ' '; }
frames_reason() { sed -n 's/^result FAIL: //p' "$RUN/$1.txt" 2>/dev/null | head -n1; }

if test ! -x "$CONSUMER_BIN"; then
  verdict consumer FAIL "no frames consumer at $CONSUMER_BIN"
fi

# Check 5: MJPEG, 60 s, every frame a whole JPEG; then YUYV at the size width x height x 2.
if ctl call $WEBCAM select_format "$FMT_MJPEG" >>"$LOG" 2>&1 && ctl call $WEBCAM start >>"$LOG" 2>&1; then
  if frames_run 60 frames check5; then verdict check5 ok "$(frames_summary check5)"
  else verdict check5 FAIL "$(frames_reason check5) [$(frames_summary check5)]"; fi
  ctl call $WEBCAM stop >>"$LOG" 2>&1
else
  verdict check5 FAIL "select_format/start of the MJPEG mode refused (see $RUN/log)"
fi
yuv=${YUV_BYTES:-}
if test -z "$yuv"; then
  w=$(sed -n 's/.*width[^0-9]*\([0-9][0-9]*\).*/\1/p' "$RUN/formats.txt" | sed -n "$((FMT_UNCOMP + 1))p")
  h=$(sed -n 's/.*height[^0-9]*\([0-9][0-9]*\).*/\1/p' "$RUN/formats.txt" | sed -n "$((FMT_UNCOMP + 1))p")
  test -n "$w" && test -n "$h" && yuv=$((w * h * 2))
fi
if test -z "$yuv"; then
  verdict check5-yuv FAIL "the YUYV frame size is not in the format reply: set YUV_BYTES to width x height x 2"
elif ctl call $WEBCAM select_format "$FMT_UNCOMP" >>"$LOG" 2>&1 && ctl call $WEBCAM start >>"$LOG" 2>&1; then
  if frames_run 20 frames check5-yuv "$yuv"; then verdict check5-yuv ok "$yuv bytes a frame: $(frames_summary check5-yuv)"
  else verdict check5-yuv FAIL "$(frames_reason check5-yuv) [$(frames_summary check5-yuv)]"; fi
  ctl call $WEBCAM stop >>"$LOG" 2>&1
else
  verdict check5-yuv FAIL "select_format/start of the uncompressed mode refused (see $RUN/log)"
fi

# Check 6: a second board file whose frame is smaller than the largest MJPEG frame. The driver drops
# the frame and counts it; the consumer must see no frame, and health must say why.
SMALL_FRAME_BYTES=${SMALL_FRAME_BYTES:-65536}
write_board "$RUN/board6.toml" "$SMALL_FRAME_BYTES"
if $CTL validate "$RUN/board6.toml" >"$RUN/validate6.txt" 2>&1; then
  stop_lemnosd || true
  if start_second "$RUN/board6.toml" start6; then
    ctl call $WEBCAM select_format "$FMT_MJPEG" >>"$LOG" 2>&1 && ctl call $WEBCAM start >>"$LOG" 2>&1
    before=$(ctl call $WEBCAM counters 2>>"$LOG")
    frames_run 20 none check6
    rc6=$?
    sleep 2
    after=$(ctl call $WEBCAM counters 2>>"$LOG")
    ctl list >"$RUN/list-6.txt" 2>&1
    ctl describe $WEBCAM >"$RUN/describe-6.txt" 2>&1
    d1=$(printf '%s' "$before" | sed -n 's/.*dropped[^0-9]*\([0-9][0-9]*\).*/\1/p' | head -n1)
    d2=$(printf '%s' "$after" | sed -n 's/.*dropped[^0-9]*\([0-9][0-9]*\).*/\1/p' | head -n1)
    said=$(grep -h "larger than the stream buffer" "$RUN/list-6.txt" "$RUN/describe-6.txt" 2>/dev/null | head -n1)
    if test "$rc6" = 0 && test -n "$d1" && test -n "$d2" && test "$d2" -gt "$d1" && test -n "$said"; then
      verdict check6 ok "no frame reached the consumer; dropped $d1 -> $d2; health: $said"
    else
      verdict check6 FAIL "consumer: $(frames_reason check6)$(frames_summary check6); dropped '${d1:-none}' -> '${d2:-none}'; health message: '${said:-none}' (see $RUN/list-6.txt)"
    fi
    ctl call $WEBCAM stop >>"$LOG" 2>&1
  else
    verdict check6 FAIL "the second daemon did not start on the small-buffer board"
  fi
  # Back to the run's own board for checks 7 to 9.
  stop_lemnosd || true
  start_second "$RUN/board.toml" restart6 || true
else
  verdict check6 FAIL "the small-buffer board file was refused (see $RUN/validate6.txt)"
fi

# ---- checks 7 and 8: unplug, then replug. A hands step: the operator at the terminal, or the
# commands in D12_UNPLUG and D12_REPLUG (the rehearsal's stand-in)
hands() { # PROMPT COMMAND: 0 when done; 2 when there is neither a terminal nor a command
  if test -n "$2"; then eval "$2" >>"$LOG" 2>&1; return 0; fi
  test -t 0 || return 2
  say "$1"
  read _ </dev/tty
  return 0
}
if hands "CHECK 7: unplug the camera now, then press Enter" "${D12_UNPLUG:-}"; then
  n=0; gone=
  while test "$n" -lt 30; do
    ctl list >"$RUN/list-7.txt" 2>&1
    if grep "^$WEBCAM " "$RUN/list-7.txt" | grep -q 'the device is gone'; then gone=1; break; fi
    sleep 1; n=$((n + 1))
  done
  if test -n "$gone"; then
    # the retry gap, sampled while it is gone: at most 8000 ms (the driver's cap)
    worst=$(for _ in 1 2 3 4 5; do ctl describe $WEBCAM 2>/dev/null | sed -n 's/.*next try in \([0-9][0-9]*\) ms.*/\1/p'; sleep "$SAMPLE_SLEEP"; done | sort -n | tail -n1)
    c=$(ctl call $WEBCAM counters 2>&1)
    if printf '%s' "$c" | grep -q NO_DEVICE && alive "$(cat "$PID_FILE")" lemnosd && test -n "$worst" && test "$worst" -le 8000; then
      verdict check7 ok "gone: health Failed, calls answer NO_DEVICE, retry gap at most ${worst:-0} ms, daemon up"
    else
      verdict check7 FAIL "reply '$c', retry gap '${worst:-none}' ms; see $RUN/list-7.txt"
    fi
  else
    verdict check7 FAIL "health never said 'the device is gone' within 30 s (see $RUN/list-7.txt)"
  fi
  if hands "CHECK 8: plug the camera back in now, then press Enter" "${D12_REPLUG:-}"; then
    n=0; back=
    while test "$n" -lt 60; do
      ls "$DRV" >"$RUN/uvcvideo-8.txt" 2>&1
      ctl list >"$RUN/list-8.txt" 2>&1
      if ! grep -q "^$BUS_PORT:" "$RUN/uvcvideo-8.txt" 2>/dev/null && grep "^$WEBCAM " "$RUN/list-8.txt" 2>/dev/null | grep -qw Ok; then back=1; break; fi
      sleep 1; n=$((n + 1))
    done
    if test -n "$back"; then
      verdict check8 ok "bound again without a call, detached from uvcvideo again, health Ok"
      if ctl call $WEBCAM select_format "$FMT_MJPEG" >>"$LOG" 2>&1 && ctl call $WEBCAM start >>"$LOG" 2>&1; then
        if frames_run 20 frames check8-stream; then verdict check8-stream ok "after replug: $(frames_summary check8-stream)"
        else verdict check8-stream FAIL "after replug: $(frames_reason check8-stream) [$(frames_summary check8-stream)]"; fi
        ctl call $WEBCAM stop >>"$LOG" 2>&1
      else
        verdict check8-stream FAIL "select_format/start refused after replug (see $RUN/log)"
      fi
    else
      verdict check8 FAIL "not detached and Ok within 60 s after replug (see $RUN/list-8.txt and uvcvideo-8.txt)"
    fi
  else
    verdict check8 NOT-RUN "replug is a hands step: needs a terminal, or D12_REPLUG"
    verdict check8-stream NOT-RUN "after the replug (check 8): not run"
  fi
else
  verdict check7 NOT-RUN "unplug is a hands step: needs a terminal, or D12_UNPLUG"
  verdict check8 NOT-RUN "replug is a hands step: needs a terminal, or D12_REPLUG"
  verdict check8-stream NOT-RUN "after the replug (check 8): not run"
fi

# ---- check 9: stop. The alternate goes back to 0 ----
mon=$RUN/usbmon-9.txt
if test ! -r "$USBMON/${BUS}u"; then
  ctl call $WEBCAM stop >>"$LOG" 2>&1
  verdict check9 NOT-RUN "$NO_USBMON: the alternate 0 on stop is not checked"
elif usbmon_start "$mon"; then
  sleep 1
  if ctl call $WEBCAM stop >>"$LOG" 2>&1; then :; fi
  sleep 2
  usbmon_stop
  if grep -q ' s 01 0b 0000 ' "$mon"; then verdict check9 ok "SET_INTERFACE alternate 0 on stop"
  else verdict check9 FAIL "no SET_INTERFACE to alternate 0 on stop (see $mon)"; fi
else
  verdict check9 NOT-RUN "$NO_USBMON: the alternate 0 on stop is not checked"
fi
