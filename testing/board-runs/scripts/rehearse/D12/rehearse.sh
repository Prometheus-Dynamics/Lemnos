#!/bin/sh
# Rehearses testing/board-runs/scripts/D12-run.sh on the PC, for one CASE, against a stand-in world
# (standin.sh). Nothing real is touched: /sys is a tree under the world, no USB device is opened, no
# service is stopped, no network is used.
#
#   rehearse.sh CASE LOGDIR
#
# The script runs with PATH set to a directory of links to a busybox built with exactly the applets
# the board reports (board-x86, built by build-d12-busybox.sh). The script's other applets come from
# the shipped busybox (ship-x86), as on the board. The stand-ins run with /usr/bin and /bin.
#
# CASE:
#   success     the stand-in daemon detaches the camera and serves; every check that can run here
#               passes or is NOT-RUN with its reason; the restore rebinds uvcvideo, restarts the
#               app and sees fps above 0
#   real        the REAL lemnosd (--sim, the simulated board: no camera) and the real lemnos-ctl and
#               consumer: check 1 must FAIL, the consumer is refused, the restore still runs
#   interrupt   INT sent to the script during check 4: the restore runs and the second daemon is gone
#   start-fail  the second daemon refuses to start: start FAILs, the script stops, the restore runs
#   stubborn    the second daemon ignores TERM: the restore's KILL path ends it, the camera returns
#   app-fail    the app restarts but /stats stays at 0 fps: app-fps must FAIL and nothing else changes
#   mismatch    the camera's ids do not match 1bcf:0b15: the run refuses before any change
# REAL_LEMNOSD, REAL_CTL and REAL_CONSUMER name the built binaries; SHIP and BOARD_BB the busyboxes.
set -u
case_=$1; logdir=$2
here=$(cd "$(dirname "$0")" && pwd)
scripts=$(cd "$here/../.." && pwd)
standin=$here/standin.sh
REAL_CTL=${REAL_CTL:?REAL_CTL: the built lemnos-ctl}
REAL_LEMNOSD=${REAL_LEMNOSD:-}
REAL_CONSUMER=${REAL_CONSUMER:-}
SHIP=${SHIP:?SHIP: the shipped busybox (x86 build)}
BOARD_BB=${BOARD_BB:?BOARD_BB: the board-list busybox (x86 build)}
# D12_REHEARSE_ROOT keeps one session's worlds apart from another's (each case removes its own).
W=${D12_REHEARSE_ROOT:-/run/user/1000/tp/D12}/rehearse-$case_
rm -rf "$W"; mkdir -p "$W"/bin "$W"/boardbin "$W"/state "$W/sys/bus/usb/devices" "$W/sys/bus/usb/drivers/uvcvideo" "$W/run" "$W/runs" "$logdir"

# The camera, at port 3-1 with two interfaces (the SPCA2650 as sysfs shows it), and another device at
# 1-1 that must never be touched.
CAM_PRODUCT=0b15; [ "$case_" = mismatch ] && CAM_PRODUCT=0000
CAM=$W/sys/bus/usb/devices/3-1
mkdir -p "$CAM"
printf '1bcf' >"$CAM/idVendor"; printf '%s' "$CAM_PRODUCT" >"$CAM/idProduct"; printf 'SPCA2650 PC Camera' >"$CAM/product"
printf '\300\000\001\000\000\000' >"$CAM/descriptors"
for n in 0 1; do
  i=$W/sys/bus/usb/devices/3-1:1.$n
  mkdir -p "$i"; printf 0e >"$i/bInterfaceClass"; printf 0%s "$n" >"$i/bInterfaceSubClass"; printf '%s' "$n" >"$i/bInterfaceNumber"
  ln -s "$W/sys/bus/usb/drivers/uvcvideo" "$i/driver"
  [ "$n" -eq 1 ] && mkdir -p "$i/video4linux/video0"
  ln -s "$i" "$W/sys/bus/usb/drivers/uvcvideo/3-1:1.$n"
done
OTHER=$W/sys/bus/usb/devices/1-1
mkdir -p "$OTHER"; printf '1a6e' >"$OTHER/idVendor"; printf '089a' >"$OTHER/idProduct"; printf 'other device' >"$OTHER/product"
: >"$W/sys/bus/usb/drivers/uvcvideo/bind"; : >"$W/sys/bus/usb/drivers/uvcvideo/unbind"
echo 29.9 >"$W/fps"
echo active >"$W/state/stereo-live"; echo active >"$W/state/lemnosd"
sleep 1000 &
echo $! >"$W/installed.pid"
printf '[[devices]]\nid = "lemnosd-installed-stand-in"\ndriver = "hw-watchdog"\n' >"$W/installed-board.toml"

# The board's PATH: links to the board-list busybox, for exactly the applets the board reports.
for a in ash cat cp cut date df dmesg du false find flock free grep head hexdump i2cdetect i2cdump i2cget i2cset id install ip kill less ln login ls md5sum mkdir mv ping ps rm rmdir sed sh sha256sum sleep sync tail top tr uname wc xargs; do
  ln -sf "$BOARD_BB" "$W/boardbin/$a"
done

# The wrappers the script calls: the stand-ins, with their own PATH (they are the test's tools).
cat >"$W/bin/lemnosd" <<WRAP
#!/bin/sh
PATH=/usr/bin:/bin exec "$SHIP" ash "$standin" lemnosd "$W" "$REAL_CTL" "\$@"
WRAP
cat >"$W/bin/lemnos-ctl" <<WRAP
#!/bin/sh
PATH=/usr/bin:/bin exec "$SHIP" ash "$standin" ctl "$W" "$REAL_CTL" "\$@"
WRAP
cat >"$W/bin/systemctl" <<WRAP
#!/bin/sh
PATH=/usr/bin:/bin exec "$SHIP" ash "$standin" systemctl "$W" "\$@"
WRAP
cat >"$W/bin/app-start.sh" <<WRAP
#!/bin/sh
PATH=/usr/bin:/bin exec "$SHIP" ash "$standin" app-start "$W"
WRAP
cat >"$W/bin/stats" <<WRAP
#!/bin/sh
PATH=/usr/bin:/bin exec "$SHIP" ash "$standin" stats "$W"
WRAP
cat >"$W/bin/uvc-frames-check" <<WRAP
#!/bin/sh
PATH=/usr/bin:/bin exec "$SHIP" ash "$standin" consumer "$W" "\$@"
WRAP
chmod +x "$W"/bin/*
[ "$case_" = app-fail ] && echo 0 >"$W/fps"
if [ "$case_" = real ]; then
  cat >"$W/bin/lemnosd" <<WRAP
#!/bin/sh
exec "$REAL_LEMNOSD" --sim "\$@"
WRAP
  cat >"$W/bin/lemnos-ctl" <<WRAP
#!/bin/sh
exec "$REAL_CTL" "\$@"
WRAP
  cat >"$W/bin/uvc-frames-check" <<WRAP
#!/bin/sh
exec "$REAL_CONSUMER" "\$@"
WRAP
  chmod +x "$W"/bin/*
fi
PATH=/usr/bin:/bin "$SHIP" ash "$standin" watcher "$W" &
watch=$!
# The script's environment. Its PATH is set on its command line, below.
export D12_BB=$SHIP D12_LOCK=none D12_NONROOT=1
export D12_SYS=$W/sys D12_DRV=$W/sys/bus/usb/drivers/uvcvideo D12_USBMON=$W/no-usbmon
export D12_LEMNOSD=$W/bin/lemnosd D12_CTL=$W/bin/lemnos-ctl D12_RUNS=$W/runs D12_SOCK=$W/run/lemnos.sock
export D12_SYSTEMCTL=$W/bin/systemctl D12_APP_UNIT=stereo-live D12_APP_START=$W/bin/app-start.sh
export D12_INSTALLED_BOARD=$W/installed-board.toml D12_FETCH=$W/bin/stats D12_CONSUMER=$W/bin/uvc-frames-check
export D12_WINDOW=3 D12_FPS_WAIT=6 D12_STOP_WAIT=3 D12_SAMPLE_SLEEP=1
export D12_UNPLUG="$SHIP ash $standin unplug $W" D12_REPLUG="$SHIP ash $standin replug $W"
export FMT_UNCOMP=0 FMT_MJPEG=1 FRAME_BYTES=4147200 YUV_BYTES=614400
export STATS_URL=http://127.0.0.1:8765/stats
[ "$case_" = start-fail ] && export FAIL_START=1
[ "$case_" = stubborn ] && export STUB=1
out=$logdir/output.txt
if [ "$case_" = interrupt ]; then
  # INT from timeout, in the foreground: a background job would inherit SIGINT ignored. 20 s puts the
  # INT in check 4's wait, after the daemon is up.
  D12_WINDOW=6 PATH="$W/boardbin" /usr/bin/timeout -s INT --preserve-status 8 "$SHIP" ash "$scripts/D12-run.sh" >"$out" 2>&1
  rc=$?
else
  PATH="$W/boardbin" "$SHIP" ash "$scripts/D12-run.sh" >"$out" 2>&1
  rc=$?
fi
rundir=$(ls -d "$W"/runs/* 2>/dev/null | head -n1)
kill "$watch" 2>/dev/null
expect() { if eval "$2"; then echo "PASS $1"; else echo "FAIL $1"; fi; }
echo "== case $case_ exit $rc run $rundir"
[ -n "$rundir" ] && cp -r "$rundir" "$logdir/run" 2>/dev/null
[ -n "$rundir" ] && cat "$rundir/results" >"$logdir/results" 2>/dev/null
cp "$out" "$logdir/output-full.txt" 2>/dev/null
tail -n 40 "$out"
res=$rundir/results
# No process with this world's socket on its command line (pgrep: 1 is no match, anything else fails).
gone() { pgrep -f "$W/run/lemnos.sock" >/dev/null; test $? = 1; }
case_untouched() { [ -e "$OTHER/idVendor" ] && [ "$(cat "$OTHER/idVendor")" = 1a6e ] && [ "$(cat "$OTHER/idProduct")" = 089a ]; }
case $case_ in
success)
  expect "check1 ok" "grep -q '^check1 ok' $res"
  expect "check2 HAND" "grep -q '^check2 HAND' $res"
  expect "check3 NOT-RUN (no usbmon)" "grep -q '^check3 NOT-RUN' $res && grep '^check3 NOT-RUN' $res | grep -q usbmon"
  expect "check4 ok" "grep -q '^check4 ok' $res"
  expect "check5 ok" "grep -q '^check5 ok' $res"
  expect "check5-yuv ok" "grep -q '^check5-yuv ok' $res"
  expect "check6 ok" "grep -q '^check6 ok' $res"
  expect "check7 ok" "grep -q '^check7 ok' $res"
  expect "check8 ok" "grep -q '^check8 ok' $res"
  expect "check8-stream ok" "grep -q '^check8-stream ok' $res"
  expect "check9 NOT-RUN (no usbmon)" "grep -q '^check9 NOT-RUN' $res"
  expect "rebind 3-1:1.0 and 3-1:1.1 ok" "grep -q '^rebind-3-1:1.0 ok' $res && grep -q '^rebind-3-1:1.1 ok' $res"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  expect "second daemon gone" "gone"
  expect "other device 1-1 untouched" "case_untouched"
  expect "not passed" "[ $rc != 0 ] || ! grep -q 'all checks passed' $out"
  ;;
real)
  expect "validate ok" "grep -q '^validate ok' $res"
  expect "check1 FAIL" "grep -q '^check1 FAIL' $res"
  expect "check5 FAIL (the real device refuses the MJPEG mode)" "grep -q '^check5 FAIL' $res"
  expect "check6 FAIL (no drop counted, no health message)" "grep -q '^check6 FAIL' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  expect "second daemon gone" "gone"
  expect "other device 1-1 untouched" "case_untouched"
  ;;
interrupt)
  expect "exit 130" "[ $rc = 130 ]"
  expect "interrupted logged" "grep -q 'interrupted by signal' $rundir/log"
  expect "rebind ok" "grep -q '^rebind-3-1:1.0 ok' $res"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "second daemon gone" "gone"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
start-fail)
  expect "start FAIL" "grep -q '^start FAIL' $res"
  expect "exit 1" "[ $rc = 1 ]"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
stubborn)
  expect "stop killed" "gone"
  expect "rebind ok" "grep -q '^rebind-3-1:1.0 ok' $res"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
app-fail)
  expect "app-fps FAIL" "grep -q '^app-fps FAIL' $res"
  expect "rebind ok" "grep -q '^rebind-3-1:1.0 ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
mismatch)
  expect "exit 2 (refused)" "[ $rc = 2 ]"
  expect "refusal named" "grep -q 'refused: 0 devices have the ids' $out"
  expect "no second daemon started" "[ ! -e $W/claim-pid ] && gone"
  expect "stereo-live not stopped" "[ \"\$(cat $W/state/stereo-live)\" = active ]"
  expect "camera still on uvcvideo" "[ -e $W/sys/bus/usb/drivers/uvcvideo/3-1:1.0 ] && [ -e $W/sys/bus/usb/drivers/uvcvideo/3-1:1.1 ]"
  expect "other device 1-1 untouched" "case_untouched"
  ;;
esac
kill "$(cat "$W/installed.pid")" 2>/dev/null
