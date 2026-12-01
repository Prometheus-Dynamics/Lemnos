#!/bin/sh
# stream-hang.sh: the camera chain started one piece at a time, to name the step a hard hang comes
# in (testing/board-runs/STREAM-HANG.md).
#
# Each step appends a start line to the marker log and syncs before it runs, and an end line with
# its exit status after. A board that hangs and is reset by the watchdog leaves the step it hung
# in as the last start line with no end line. Every line carries the firmware's throttled state
# (lemnos-throttled: tag 0x00030046 through /dev/vcio, sticky bits kept), and the uptime.
#
# Uses only the board image's busybox applets (cat cut date flock grep head id mkdir sh sleep sync
# wc and the shell's own builtins); no dirname, no flock -w.
#
# Run as root on the board, with the installed lemnosd running (this script talks to it through
# its socket; it never stops, restarts or reconfigures it) and nothing else using the camera: the
# run refuses while CAMERA_UNIT is active. It takes the board lock itself.
#
# Settings (environment):
#   BIN          directory of lemnos-ctl, lemnos-stream-replay, lemnos-throttled [/run/stream-hang/bin]
#   BE_CONFIG    the camera service's back-end configuration, 16720 bytes [$BIN/../be-config.bin]
#   SOCKET       lemnosd's socket [/run/lemnos/lemnosd.sock]
#   MARKERS      the marker log [/data/board/lemnos-stream.log]
#   RUN          this run's directory, each step's output [/data/board/stream-hang-<utc>]
#   POWER SENSOR ISP    the board's device ids [cam0-power cam0-sensor cam0-isp]
#   MODE_RAW10   the mode the camera service uses, 1280x800 RAW10 [0]
#   MODE_RAW8    the side pass's mode, 1280x800 RAW8 [1]
#   LINES_60_RAW10 LINES_60_RAW8   the frame lengths for 60 fps [1742 2091]
#   SECONDS_STEP seconds of each streaming step [60]
#   TICK_S       seconds between the tick markers a running step writes [2]
#   ONLY         run only the steps named (space separated), for a rehearsal or a re-run
#   CAMERA_UNIT  the camera service's systemd unit, which must not be active; required, `-` when
#                the image has none
#   LOCKFILE     [/run/lock/board-gpu.lock]
#   THROTTLED_DEVICE    the mailbox node [/dev/vcio]
#   REQUIRE_ROOT 0 for the PC rehearsal only (no mailbox there: every reading is `unreadable`; the
#                cpu-load step starts no busy loops) [1]
#
# Steps, in order: baseline, power-on, identify, mode, pattern, then the main pass at RAW10 through
# lemnos-stream-replay (the camera service's path: the receiver's own stream, no front end, each frame
# unpacked to 16-bit and sent through the back end with the service's configuration): receiver,
# receiver-read, be-first, be-two-outputs, be-read, be-two-in-flight, controls, cpu-load
# (these last three with two jobs in flight, as the service runs), with cpu-only (every core busy, no
# camera) and cpu-receiver (every core busy, the receiver streaming) before cpu-load; then the side pass
# raw8-receiver.
#
# Exit status: 0 when every step ran and ended 0; 1 when a step failed (the run goes on to the
# next step, a failed step is not a hang); 2 for a refusal before anything ran.

set -u
BIN=${BIN:-/run/stream-hang/bin}
SOCKET=${SOCKET:-/run/lemnos/lemnosd.sock}
MARKERS=${MARKERS:-/data/board/lemnos-stream.log}
RUN=${RUN:-/data/board/stream-hang-$(date -u +%Y%m%dT%H%M%SZ)}
POWER=${POWER:-cam0-power}
SENSOR=${SENSOR:-cam0-sensor}
ISP=${ISP:-cam0-isp}
MODE_RAW8=${MODE_RAW8:-1}
MODE_RAW10=${MODE_RAW10:-0}
LINES_60_RAW10=${LINES_60_RAW10:-1742}
LINES_60_RAW8=${LINES_60_RAW8:-2091}
SECONDS_STEP=${SECONDS_STEP:-60}
TICK_S=${TICK_S:-2}
BE_CONFIG=${BE_CONFIG:-$BIN/../be-config.bin}
ONLY=${ONLY:-}
CAMERA_UNIT=${CAMERA_UNIT:-}
LOCKFILE=${LOCKFILE:-/run/lock/board-gpu.lock}
THROTTLED_DEVICE=${THROTTLED_DEVICE:-/dev/vcio}
REQUIRE_ROOT=${REQUIRE_ROOT:-1}

CTL="$BIN/lemnos-ctl"
export LEMNOSD_SOCKET="$SOCKET"
FAILED=0
# This run's background processes, by PID: stopped by PID on every exit.
PIDS=""

refuse() {
  echo "stream-hang: refused: $1" >&2
  exit 2
}

throttled() {
  "$BIN/lemnos-throttled" --device "$THROTTLED_DEVICE" 2>&1 | head -n 1
}

uptime_s() {
  cut -d ' ' -f 1 /proc/uptime
}

# One marker line, synced to the disk before anything else runs.
mark() {
  printf '%s %s %s uptime=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" "$(throttled)" \
    "$(uptime_s)" >>"$MARKERS"
  sync
}

wanted() {
  [ -z "$ONLY" ] && return 0
  for name in $ONLY; do
    [ "$name" = "$1" ] && return 0
  done
  return 1
}

# step NAME COMMAND...: the start marker (synced), the command with its output in RUN/NAME.log,
# the end marker with its status.
step() {
  name=$1
  shift
  wanted "$name" || return 0
  mark "start step=$name"
  # A tick every TICK_S seconds while the step runs: a reset leaves the throttled word from just
  # before it.
  (
    while :; do
      sleep "$TICK_S"
      mark "tick step=$name"
    done
  ) &
  ticker=$!
  "$@" >"$RUN/$name.log" 2>&1
  rc=$?
  kill "$ticker" 2>/dev/null
  wait "$ticker" 2>/dev/null
  sync
  mark "end step=$name rc=$rc"
  echo "step $name: rc=$rc"
  [ "$rc" -eq 0 ] || FAILED=1
  return 0
}

stop_ours() {
  for pid in $PIDS; do
    kill "$pid" 2>/dev/null
  done
  for pid in $PIDS; do
    wait "$pid" 2>/dev/null
  done
  PIDS=""
}

trap 'stop_ours' EXIT
trap 'stop_ours; exit 130' INT TERM HUP

# --- refusals, before anything runs -------------------------------------------------------------

[ "$REQUIRE_ROOT" = 0 ] || [ "$(id -u)" = 0 ] || refuse "run as root (the mailbox node is root's)"
for tool in lemnos-ctl lemnos-stream-replay lemnos-throttled; do
  [ -x "$BIN/$tool" ] || refuse "$BIN/$tool is missing"
done
[ -S "$SOCKET" ] || refuse "no lemnosd socket at $SOCKET"
[ "$(wc -c <"$BE_CONFIG" 2>/dev/null)" = 16720 ] || refuse "$BE_CONFIG is not a 16720-byte configuration"
[ -n "$CAMERA_UNIT" ] || refuse "set CAMERA_UNIT to the camera service's unit (- for none)"
if [ "$CAMERA_UNIT" != - ] && command -v systemctl >/dev/null 2>&1 &&
  systemctl is-active -q "$CAMERA_UNIT" 2>/dev/null; then
  refuse "$CAMERA_UNIT is active: stop it first, nothing else may use the camera"
fi
mkdir -p "$RUN" "${MARKERS%/*}" || refuse "can't make $RUN"

# The board lock, held for the whole run on descriptor 9.
exec 9>>"$LOCKFILE" || refuse "can't open $LOCKFILE"
# busybox's flock has no -w: -n, tried each second for up to 900 s.
if command -v flock >/dev/null 2>&1; then
  waited=0
  until flock -n 9; do
    [ "$waited" -lt 900 ] || refuse "the board lock $LOCKFILE is held"
    sleep 1
    waited=$((waited + 1))
  done
fi

mark "run begins run=$RUN socket=$SOCKET sensor=$SENSOR isp=$ISP"

# --- the steps ------------------------------------------------------------------------------------

# Nothing started: the reading every later one is compared with.
step baseline "$CTL" list

# The sensor's supply on. Throttled is read before (the start marker) and after (the end marker).
step power-on "$CTL" on "$POWER"

# The first I2C traffic: the sensor's description.
step identify "$CTL" call "$SENSOR" info

# A mode select, then the pattern off, as the camera service does: register writes, nothing streams.
step mode "$CTL" call "$SENSOR" select_mode "$MODE_RAW10"
step pattern "$CTL" call "$SENSOR" set_test_pattern 0

replay() {
  "$BIN/lemnos-stream-replay" --socket "$SOCKET" --sensor "$SENSOR" --isp "$ISP" "$@"
}
RAW10="--mode $MODE_RAW10 --frame-length $LINES_60_RAW10"

# The main pass: the camera service's own path at 1280x800 RAW10, 60 fps, a piece more each step.
# The receiver only, frames released unread.
step receiver replay $RAW10 --seconds "$SECONDS_STEP"
# The CPU reading every frame through the client's mapping.
step receiver-read replay $RAW10 --seconds "$SECONDS_STEP" --read 1
# The back end for one second (about 60 jobs), with the service's configuration, which writes both
# outputs (NV12 1280x800 and 640x400): a job that leaves one out is refused (bad-config).
step be-first replay $RAW10 --seconds 1 --be-config "$BE_CONFIG"
# The back end at the frame rate, one job in flight.
step be-two-outputs replay $RAW10 --seconds "$SECONDS_STEP" --be-config "$BE_CONFIG"
# The application reading both outputs with the CPU.
step be-read replay $RAW10 --seconds "$SECONDS_STEP" --be-config "$BE_CONFIG" --read 1
# Two jobs in flight, as the service runs: the next frame unpacked, its configuration written and
# its job posted while the last job is on the engine.
step be-two-in-flight replay $RAW10 --seconds "$SECONDS_STEP" --be-config "$BE_CONFIG" --in-flight 2
# The application's controls arriving while it reads.
step controls replay $RAW10 --seconds "$SECONDS_STEP" --be-config "$BE_CONFIG" --read 1 --controls 1 --in-flight 2

# Every core busy: one busy loop per core, this run's, stopped by PID. Only on the board: a PC
# rehearsal (REQUIRE_ROOT=0) starts none (starve it from outside, by the rehearsal unit's CPU
# quota, if needed).
busy_start() {
  if [ "$REQUIRE_ROOT" = 0 ]; then
    mark "busy cores=0 (rehearsal: no busy loops off the board)"
    return
  fi
  cores=$(grep -c '^processor' /proc/cpuinfo)
  i=0
  while [ "$i" -lt "$cores" ]; do
    sh -c 'while :; do :; done' &
    PIDS="$PIDS $!"
    i=$((i + 1))
  done
  mark "busy cores=$cores"
}

# Every core busy and no camera at all: the CPU and the board's power alone.
cpu_only() {
  busy_start
  sleep "$SECONDS_STEP"
  stop_ours
}

# Every core busy with the receiver streaming, no back end.
cpu_receiver() {
  busy_start
  replay $RAW10 --seconds "$SECONDS_STEP" --read 1
  rc=$?
  stop_ours
  return "$rc"
}

# Every core busy while the whole service path runs: the current step of a loaded application.
cpu_load() {
  busy_start
  replay $RAW10 --seconds "$SECONDS_STEP" --be-config "$BE_CONFIG" --read 1 --controls 1 --in-flight 2
  rc=$?
  stop_ours
  return "$rc"
}
step cpu-only cpu_only
step cpu-receiver cpu_receiver
step cpu-load cpu_load

# The side pass: 1280x800 RAW8 at 60 fps into the receiver only (the back end refuses 8-bit input).
step raw8-receiver replay --mode "$MODE_RAW8" --frame-length "$LINES_60_RAW8" --seconds 20 --read 1

mark "run ends failed=$FAILED"
echo "stream-hang: done, failed=$FAILED; markers in $MARKERS, outputs in $RUN"
exit "$FAILED"
