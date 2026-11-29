#!/bin/sh
# Rehearses testing/board-runs/scripts/D12-run.sh (under busybox ash) on the PC, for one CASE, against a stand-in world
# (standin.sh). Nothing real is touched: every path the script uses is set below, /sys is a tree
# under the world, no USB device is opened, no service is stopped, no network is used.
#
#   rehearse.sh CASE LOGDIR
#
# CASE:
#   success     the stand-in daemon detaches the webcam and serves; every check that can run here
#               passes; the restore rebinds uvcvideo, restarts the app and sees fps above 0
#   real        the REAL lemnosd (--sim, the simulated board: it has no camera) and the real
#               lemnos-ctl; the webcam fails to bind, so check 1 must FAIL, and the restore still runs
#   interrupt   INT sent to the script during check 4: the restore runs and the second daemon is gone
#   start-fail  the second daemon refuses to start: start FAILs, the script stops, the restore runs
#   stubborn    the second daemon ignores TERM: the restore's KILL path ends it, the camera returns
#   app-fail    the app restarts but /stats stays at 0 fps: app-fps must FAIL and nothing else changes
# REAL_LEMNOSD and REAL_CTL name the built binaries (the real case and validate need them).
# Each case is one short run (the board's one-minute rule); the expectations are printed as PASS/FAIL.
set -u
case_=$1; logdir=$2
here=$(cd "$(dirname "$0")" && pwd)
scripts=$(cd "$here/../.." && pwd)
standin=$here/standin.sh
REAL_CTL=${REAL_CTL:?REAL_CTL: the built lemnos-ctl}
REAL_LEMNOSD=${REAL_LEMNOSD:-}
# The board script runs under busybox ash, as on the board: BUSYBOX is the static ash build.
BB=${BUSYBOX:?BUSYBOX: the busybox binary with the ash applet}
W=/run/user/1000/tp/D12/rehearse-$case_
rm -rf "$W"; mkdir -p "$W"/bin "$W"/state "$W/sys/bus/usb/devices" "$W/sys/bus/usb/drivers/uvcvideo" "$W/usbmon" "$W/run" "$W/runs" "$logdir"
DEV=$W/sys/bus/usb/devices/1-1.4
mkdir -p "$DEV"
printf '0000' >"$DEV/idVendor"; printf '0000' >"$DEV/idProduct"; printf 'stand-in' >"$DEV/product"
printf '\300\000\001\000\000\000' >"$DEV/descriptors"
for n in 0 1 2; do
  i=$W/sys/bus/usb/devices/1-1.4:1.$n
  mkdir -p "$i"; printf 0e >"$i/bInterfaceClass"; printf 0%s "$n" >"$i/bInterfaceSubClass"; printf '%s' "$n" >"$i/bInterfaceNumber"
  ln -s "$W/sys/bus/usb/drivers/uvcvideo" "$i/driver"
  [ "$n" -gt 0 ] && mkdir -p "$i/video4linux/video$n"
  ln -s "$i" "$W/sys/bus/usb/drivers/uvcvideo/1-1.4:1.$n"
done
: >"$W/sys/bus/usb/drivers/uvcvideo/bind"; : >"$W/sys/bus/usb/drivers/uvcvideo/unbind"
# The usbmon fixture: the control transfers in their order, then the alternate back to 0 at the stop.
cat >"$W/usbmon/1u" <<'MON'
ffff8801 1000 S Co:1:002:0 s 21 01 0100 0001 0022 34 =
ffff8801 1001 C Co:1:002:0 0 34 >
ffff8801 1002 S Ci:1:002:0 s a1 81 0100 0001 0022 34 <
ffff8801 1003 C Ci:1:002:0 0 34 = 00
ffff8801 1004 S Co:1:002:0 s 21 01 0200 0001 0022 34 =
ffff8801 1005 S Co:1:002:0 s 01 0b 0001 0001 0000
ffff8801 1006 S Co:1:002:0 s 01 0b 0000 0000 0000
MON
echo 29.9 >"$W/fps"
echo active >"$W/state/stereo-live"; echo active >"$W/state/lemnosd"
sleep 1000 &
echo $! >"$W/installed.pid"
printf '[[devices]]\nid = "lemnosd-installed-stand-in"\ndriver = "hw-watchdog"\n' >"$W/installed-board.toml"
# The wrappers the script calls, each with the world in front.
cat >"$W/bin/lemnosd" <<WRAP
#!/bin/sh
exec "$BB" ash "$standin" lemnosd "$W" "$REAL_CTL" "\$@"
WRAP
cat >"$W/bin/lemnos-ctl" <<WRAP
#!/bin/sh
exec "$BB" ash "$standin" ctl "$W" "$REAL_CTL" "\$@"
WRAP
cat >"$W/bin/systemctl" <<WRAP
#!/bin/sh
exec "$BB" ash "$standin" systemctl "$W" "\$@"
WRAP
cat >"$W/bin/app-start.sh" <<WRAP
#!/bin/sh
exec "$BB" ash "$standin" app-start "$W"
WRAP
cat >"$W/bin/stats" <<WRAP
#!/bin/sh
exec "$BB" ash "$standin" stats "$W"
WRAP
chmod +x "$W"/bin/*
if [ "$case_" = app-fail ]; then echo 0 >"$W/fps"; fi
[ "$case_" = real ] && cat >"$W/bin/lemnosd" <<WRAP
#!/bin/sh
exec "$REAL_LEMNOSD" --sim "\$@"
WRAP
[ "$case_" = real ] && chmod +x "$W/bin/lemnosd"
[ "$case_" = real ] && cat >"$W/bin/lemnos-ctl" <<WRAP
#!/bin/sh
exec "$REAL_CTL" "\$@"
WRAP
[ "$case_" = real ] && chmod +x "$W/bin/lemnos-ctl"
"$BB" ash "$standin" watcher "$W" &
watch=$!
cat >"$W/bin/uvc-frames-check" <<WRAP
#!/bin/sh
exec "$BB" ash "$standin" consumer "$W" "\$@"
WRAP
chmod +x "$W/bin/uvc-frames-check"
export D12_CONSUMER=$W/bin/uvc-frames-check
[ "$case_" = real ] && export D12_CONSUMER=${REAL_CONSUMER:?REAL_CONSUMER: the built uvc-frames-check}
export YUV_BYTES=614400
export D12_UNPLUG="$BB ash $standin unplug $W" D12_REPLUG="$BB ash $standin replug $W"
mkdir -p "$W/applets"
for a in timeout flock od awk sed grep wc tr sort head tail cat ls mkdir rm ln sleep kill date readlink basename dirname cut id test printf true false touch mv cp chmod seq; do
  ln -sf "$BB" "$W/applets/$a"
done
export PATH="$W/applets:$PATH"
export D12_LOCK=none D12_NONROOT=1
export D12_SYS=$W/sys D12_DRV=$W/sys/bus/usb/drivers/uvcvideo D12_USBMON=$W/usbmon
export D12_LEMNOSD=$W/bin/lemnosd D12_CTL=$W/bin/lemnos-ctl D12_RUNS=$W/runs D12_SOCK=$W/run/lemnos.sock
export D12_SYSTEMCTL=$W/bin/systemctl D12_APP_UNIT=stereo-live D12_APP_START=$W/bin/app-start.sh
export D12_INSTALLED_BOARD=$W/installed-board.toml D12_FETCH=$W/bin/stats
export D12_WINDOW=3 D12_FPS_WAIT=6 D12_STOP_WAIT=3 D12_SAMPLE_SLEEP=1
export BUS_PORT=1-1.4 FRAME_BYTES=4147200 FMT_UNCOMP=0 FMT_MJPEG=1
export STATS_URL=http://stand-in.invalid/stats
[ "$case_" = start-fail ] && export FAIL_START=1
[ "$case_" = stubborn ] && export STUB=1
# lemnosd's role reads these from its environment: the stand-in forwards them
case $case_ in start-fail) export FAIL_START=1 ;; esac
out=$logdir/output.txt
if [ "$case_" = interrupt ]; then
  # INT sent by timeout, in the foreground: a background job would inherit SIGINT ignored. The
  # 20 s puts the INT in check 4's wait, after the daemon is up (start takes about 8 s here).
  D12_WINDOW=6 /usr/bin/timeout -s INT --preserve-status 20 "$BB" ash "$scripts/D12-run.sh" >"$out" 2>&1
  rc=$?
else
  "$BB" ash "$scripts/D12-run.sh" >"$out" 2>&1
  rc=$?
fi
rundir=$(ls -d "$W"/runs/* 2>/dev/null | head -n1)
# The restore is the script's own; the rehearsal checks what it left behind.
expect() { if eval "$2"; then echo "PASS $1"; else echo "FAIL $1"; fi; }
echo "== case $case_ exit $rc run $rundir"
[ -n "$rundir" ] && cp -r "$rundir" "$logdir/run" 2>/dev/null
[ -n "$rundir" ] && cat "$rundir/results" >"$logdir/results"
sed -n '1,200p' "$out" >"$logdir/output-full.txt"
tail -n 40 "$out"
res=$rundir/results

case $case_ in
success)
  expect "check1 ok" "grep -q '^check1 ok' $res"
  expect "check2 HAND" "grep -q '^check2 HAND' $res"
  expect "check3 ok" "grep -q '^check3 ok' $res"
  expect "check4 ok" "grep -q '^check4 ok' $res"
  expect "check9 ok" "grep -q '^check9 ok' $res"
  expect "check5 ok" "grep -q '^check5 ok' $res"
  expect "check5-yuv ok" "grep -q '^check5-yuv ok' $res"
  expect "check6 ok" "grep -q '^check6 ok' $res"
  expect "check7 ok" "grep -q '^check7 ok' $res"
  expect "check8 ok" "grep -q '^check8 ok' $res"
  expect "check8-stream ok" "grep -q '^check8-stream ok' $res"
  expect "no NOT-RUN left" "! grep -q 'NOT-RUN' $res"
  expect "rebind ok" "grep -q '^rebind-1-1.4:1.0 ok' $res && grep -q '^rebind-1-1.4:1.1 ok' $res"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  expect "second daemon gone" "! pgrep -f $W/run/lemnos.sock >/dev/null"
  expect "not passed" "[ $rc != 0 ] || ! grep -q 'all checks passed' $out"
  ;;
real)
  expect "validate ok" "grep -q '^validate ok' $res"
  expect "check1 FAIL" "grep -q '^check1 FAIL' $res"
  expect "check5 FAIL (the real device refuses the MJPEG mode)" "grep -q '^check5 FAIL' $res"
  expect "check6 FAIL (no drop counted, no health message)" "grep -q '^check6 FAIL' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  expect "app-fps ok or FAIL recorded" "grep -q '^app-fps' $res"
  expect "second daemon gone" "! pgrep -f $W/run/lemnos.sock >/dev/null"
  ;;
interrupt)
  expect "exit 130" "[ $rc = 130 ]"
  expect "interrupted logged" "grep -q 'interrupted by signal' $rundir/log"
  expect "rebind ok" "grep -q '^rebind-1-1.4:1.0 ok' $res"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "second daemon gone" "! pgrep -f $W/run/lemnos.sock >/dev/null"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
start-fail)
  expect "start FAIL" "grep -q '^start FAIL' $res"
  expect "exit 1" "[ $rc = 1 ]"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
stubborn)
  expect "stop killed" "! pgrep -f $W/run/lemnos.sock >/dev/null"
  expect "rebind ok" "grep -q '^rebind-1-1.4:1.0 ok' $res"
  expect "app-fps ok" "grep -q '^app-fps ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
app-fail)
  expect "app-fps FAIL" "grep -q '^app-fps FAIL' $res"
  expect "rebind ok" "grep -q '^rebind-1-1.4:1.0 ok' $res"
  expect "installed ok" "grep -q '^installed ok' $res"
  ;;
esac
kill "$watch" 2>/dev/null
[ -s "$W/installed.pid" ] && kill "$(cat "$W/installed.pid")" 2>/dev/null
