#!/bin/sh
# Smoke test of the shipped busybox: every applet D12-run.sh uses, run on the binary that goes to the
# board, each with a small real input and its expected output.
#
#   smoke.sh BUSYBOX
#
# BUSYBOX is a ship build of build-d12-busybox.sh. SMOKE_RUNNER runs it [qemu-aarch64-static, for the
# aarch64 ship build; set it empty for an x86 build]. The rehearsal's stand-in once ran only the x86
# build and missed that awk and wget died with SIGSEGV on aarch64; this runs the board's binary.
#
# The applet set is read, not listed by hand: every applet the build script compiles in that appears
# as a word in D12-run.sh's code (comments left out), plus the ones it links for the board
# (EXTRA_APPLETS) and the shell's own (SHELL_APPLETS), plus the board applets the run's operator may
# reach through the shipped shell (cut ps find xargs ip mv). An applet in that set without a case
# below is a FAIL, so the set and the cases cannot drift apart.
#
# The PC's binfmt entry for aarch64 has no P flag, so a binary that ash execs through it loses its
# argv[0]: ash's own re-exec of an applet (FEATURE_SH_STANDALONE, /proc/self/exe) arrives as
# "busybox ARGS" and fails with "applet not found". That is the PC, not the board (native exec keeps
# argv[0]). So each applet is run directly, and the shell cases use the shell's builtins and a host
# binary by its full path; ash's re-exec itself is checked on the board (D12.md, open question 4).
#
# wget is checked against a local HTTP server on 127.0.0.1 (python3 -m http.server on a free high
# port, in this run's own directory), stopped by its recorded PID. Nothing else leaves the directory.
# Exit 0 only when every applet passed.
set -u
BB=${1:?usage: smoke.sh BUSYBOX}
RUNNER=${SMOKE_RUNNER-qemu-aarch64-static}
here=$(cd "$(dirname "$0")" && pwd)
scripts=$(cd "$here/../.." && pwd)
build=$scripts/build-d12-busybox.sh
run=$scripts/D12-run.sh
BB=$(cd "$(dirname "$BB")" && pwd)/$(basename "$BB")
# A crashing applet must not leave a core file behind.
ulimit -c 0

lists() { sed -n "s/^$1=\"\(.*\)\"$/\1/p" "$build"; }
compiled="$(lists BOARD_APPLETS) $(lists EXTRA_APPLETS) $(lists SHELL_APPLETS)"
code=$(grep -v '^[[:space:]]*#' "$run")
set_=
add() { case " $set_ " in *" $1 "*) ;; *) set_="$set_ $1" ;; esac; }
for a in $compiled; do
  printf '%s\n' "$code" | grep -qw -- "$a" && add "$a"
done
for a in $(lists EXTRA_APPLETS) $(lists SHELL_APPLETS) ash cut ps find xargs ip mv; do add "$a"; done
echo "smoke: $BB ($(sha256sum "$BB" | cut -c1-16)...) under '${RUNNER:-native}'"
echo "smoke: applets:$set_"

W=$(mktemp -d "${TMPDIR:-/tmp}/d12-smoke.XXXXXX")
srv=
cleanup() {
  test -n "$srv" && kill "$srv" 2>/dev/null && wait "$srv" 2>/dev/null
  rm -rf "$W"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# The HTTP server for wget: the stats body the board's app serves.
mkdir -p "$W/www"
printf '{"fps": 29.9, "frames": 120}\n' >"$W/www/stats"
port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
python3 -I -m http.server --bind 127.0.0.1 --directory "$W/www" "$port" >"$W/http.log" 2>&1 &
srv=$!
n=0
until python3 -I -c "import urllib.request,sys; urllib.request.urlopen('http://127.0.0.1:$port/stats', timeout=1)" 2>/dev/null; do
  n=$((n + 1)); test "$n" -lt 50 || { echo "smoke: the local HTTP server did not come up" >&2; exit 2; }
  sleep 0.1
done

# bb ARGS...: the applet under the runner, bounded in time.
bb() { timeout 20 $RUNNER "$BB" "$@"; }
pass=0; fail=0
# check NAME WANT_RC WANT_OUT: the output of the case function, compared exactly; stderr kept.
check() {
  if test "$rc" = "$2" && test "$out" = "$3"; then
    echo "PASS $1"; pass=$((pass + 1))
  else
    echo "FAIL $1: exit $rc (want $2)"
    printf '%s\n' "$out" | sed 's/^/  got:  /' | head -n 8
    printf '%s\n' "$3" | sed 's/^/  want: /' | head -n 8
    sed 's/^/  err:  /' "$W/err" | head -n 4
    fail=$((fail + 1))
  fi
}
nl='
'
cd "$W" || exit 2
for a in $set_; do
  : >"$W/err"
  case $a in
  ash|sh) out=$(bb "$a" -c 'x=$((2+3)); echo "$x"; test "$x" -gt 4 && printf "%s\n" big; fps_i=29; case "$fps_i" in *[1-9]*) echo positive ;; esac' 2>"$W/err"); rc=$?
       check "$a" 0 "5${nl}big${nl}positive" ;;
  awk) out=$(printf 'check1 ok a\ncheck2 FAIL b\ncheck3 NOT-RUN c\ncheck4 FAIL d\n' | bb awk '$2=="FAIL"' 2>"$W/err"); rc=$?
       check "awk (the summary's program)" 0 "check2 FAIL b${nl}check4 FAIL d"
       printf '1 s 21 01 0100 x\n2 s a1 81 0100 x\n3 s 21 01 0200 x\n4 s 01 0b 0001 x\n' >"$W/mon"
       out=$(bb awk 'BEGIN { p = g = c = s = 0 }
         / s 21 01 0100 / { if (!p) p = NR }
         / s a1 81 0100 / { if (!g) g = NR }
         / s 21 01 0200 / { if (!c) c = NR }
         / s 01 0b / { if (!s) s = NR }
         END { exit !(p && g && c && s && p < g && g < c && c < s) }' "$W/mon" 2>"$W/err"); rc=$?
       check "awk (order_ok's program)" 0 ""
       out=$(echo 1 2 | bb awk '{ printf "%s %.1f\n", $2, $1 * 1.5 }' 2>"$W/err"); rc=$?
       check "awk (fields, float)" 0 "2 1.5" ;;
  basename) out=$(bb basename /sys/bus/usb/devices/3-1:1.0 2>"$W/err"); rc=$?; check basename 0 "3-1:1.0" ;;
  cat) printf 'line1\nline2\n' >"$W/c"; out=$(bb cat "$W/c" 2>"$W/err"); rc=$?; check cat 0 "line1${nl}line2" ;;
  chmod) : >"$W/m"; bb chmod 755 "$W/m" 2>"$W/err"; rc=$?; out=$(stat -c %a "$W/m"); check chmod 0 755 ;;
  cut) out=$(echo '1bcf:0b15' | bb cut -d: -f2 2>"$W/err"); rc=$?; check cut 0 0b15 ;;
  date) out=$(bb date -u -d @0 +%Y%m%dT%H%M%SZ 2>"$W/err"); rc=$?; check date 0 19700101T000000Z ;;
  dirname) out=$(bb dirname /run/d12/bin/busybox 2>"$W/err"); rc=$?; check dirname 0 /run/d12/bin ;;
  echo) out=$(bb echo camera found 2>"$W/err"); rc=$?; check echo 0 "camera found" ;;
  find) mkdir -p "$W/f/a"; : >"$W/f/a/x.txt"; out=$(bb find "$W/f" -name '*.txt' 2>"$W/err"); rc=$?; check find 0 "$W/f/a/x.txt" ;;
  flock) out=$(bb flock -n "$W/lock" "$BB" echo locked 2>"$W/err"); rc=$?; check flock 0 locked ;;
  grep) out=$(printf 'webcam Ok idle\nother Failed\n' | bb grep -w '^webcam .*Ok' 2>"$W/err"); rc=$?
        check "grep -w" 0 "webcam Ok idle"
        printf 'a s 01 0b 0001 x\nb s 01 0b 0000 x\n' >"$W/g"
        out=$(bb grep -m1 ' s 01 0b ' "$W/g" 2>"$W/err"); rc=$?; check "grep -m1" 0 "a s 01 0b 0001 x"
        out=$(printf 'frames 5\nresult ok\ntruncated 0\n' | bb grep -E '^(frames|truncated) ' 2>"$W/err"); rc=$?
        check "grep -E" 0 "frames 5${nl}truncated 0"
        out=$(bb grep -h '0000' "$W/g" "$W/g" 2>"$W/err"); rc=$?; check "grep -h" 0 "b s 01 0b 0000 x${nl}b s 01 0b 0000 x"
        bb grep -q 'absent' "$W/g" 2>"$W/err"; rc=$?; out=; check "grep -q (no match)" 1 "" ;;
  head) out=$(printf '1\n2\n3\n' | bb head -n1 2>"$W/err"); rc=$?; check head 0 1 ;;
  hexdump) printf '0123456789abcdef' >"$W/h"; out=$(bb hexdump -v -e '16/1 "%02x " "\n"' "$W/h" 2>"$W/err"); rc=$?
           check hexdump 0 "30 31 32 33 34 35 36 37 38 39 61 62 63 64 65 66" ;;
  id) out=$(bb id -u 2>"$W/err"); rc=$?; check id 0 "$(id -u)" ;;
  ip) out=$(bb ip 2>"$W/err"); rc=$?; check "ip (no objects in this configuration: runs, exit 1, no signal)" 1 "" ;;
  kill) out=$(bb kill -l 9 2>"$W/err"); rc=$?; check "kill (applet)" 0 KILL
        # The child is the host's sleep by its full path: see "the PC's binfmt" below.
        out=$(bb ash -c "$(command -v sleep)"' 30 & p=$!; kill -TERM "$p"; wait "$p"; echo "$?"' 2>"$W/err"); rc=$?
        check "kill -TERM (the shell's, on its own child)" 0 143 ;;
  ln) bb ln -s /run/d12/bin/busybox "$W/l" 2>"$W/err"; rc=$?; out=$(readlink "$W/l"); check ln 0 /run/d12/bin/busybox ;;
  ls) mkdir -p "$W/d/3-1:1.1/video4linux/video0"; : >"$W/d/3-1:1.0"
      out=$(bb ls "$W/d" 2>"$W/err" | sort); rc=$?; check "ls (any order)" 0 "3-1:1.0${nl}3-1:1.1"
      out=$(bb ls -d "$W"/d/3-1:*/video4linux/video* 2>"$W/err"); rc=$?; check "ls -d" 0 "$W/d/3-1:1.1/video4linux/video0"
      out=$(bb ls -l "$W/d" 2>"$W/err" | grep -c '3-1:1.1$'); rc=$?; check "ls -l" 0 1 ;;
  mkdir) bb mkdir -p "$W/a/b/c" 2>"$W/err"; rc=$?; out=$(test -d "$W/a/b/c" && echo dir); check mkdir 0 dir ;;
  mv) echo x >"$W/mv1"; bb mv "$W/mv1" "$W/mv2" 2>"$W/err"; rc=$?; out=$(test ! -e "$W/mv1" && cat "$W/mv2"); check mv 0 x ;;
  od) out=$(printf 'AB' | bb od -b 2>"$W/err"); rc=$?; check od 0 "0000000 101 102${nl}0000002" ;;
  printf) out=$(bb printf '%-10s %-7s %s\n' check1 ok done 2>"$W/err"); rc=$?; check printf 0 "check1     ok      done" ;;
  ps) out=$(bb ps 2>"$W/err" | grep -c '^ *1 '); rc=$?; check "ps (pid 1 listed)" 0 1 ;;
  readlink) ln -sf ../drivers/uvcvideo "$W/drv"; out=$(bb readlink "$W/drv" 2>"$W/err"); rc=$?; check readlink 0 ../drivers/uvcvideo ;;
  rm) : >"$W/r"; bb rm -f "$W/r" "$W/absent" 2>"$W/err"; rc=$?; out=$(test -e "$W/r" || echo gone); check rm 0 gone ;;
  sed) out=$(printf '{"fps": 29.9, "frames": 120}' | bb sed -n 's/.*"fps"[[:space:]]*:[[:space:]]*\([0-9.][0-9.]*\).*/\1/p' 2>"$W/err"); rc=$?
       check "sed (the fps parse)" 0 29.9 ;;
  seq) out=$(bb seq 3 2>"$W/err"); rc=$?; check seq 0 "1${nl}2${nl}3" ;;
  sleep) bb sleep 1 2>"$W/err"; rc=$?; out=; check sleep 0 "" ;;
  sort) out=$(printf '8000\n250\n1000\n' | bb sort -n 2>"$W/err"); rc=$?; check sort 0 "250${nl}1000${nl}8000" ;;
  tail) out=$(printf '1\n2\n3\n' | bb tail -n1 2>"$W/err"); rc=$?; check tail 0 3 ;;
  test) bb test 3 -lt 30 2>"$W/err"; rc=$?; out=; check "test (true)" 0 ""
        bb test -S "$W/c" 2>"$W/err"; rc=$?; out=; check "test (false)" 1 "" ;;
  timeout) out=$(bb timeout 5 "$BB" echo answered 2>"$W/err"); rc=$?; check "timeout (in time)" 0 answered
           out=$(bb timeout 1 "$BB" sleep 10 2>"$W/err"); rc=$?; check "timeout (expires: TERM)" 143 "" ;;
  touch) bb touch "$W/t" 2>"$W/err"; rc=$?; out=$(test -f "$W/t" && echo made); check touch 0 made ;;
  tr) out=$(printf 'lemnosd\000--board\000x' | bb tr '\0' ' ' 2>"$W/err"); rc=$?; check "tr (cmdline)" 0 "lemnosd --board x"
      out=$(printf '3-1:1.0\n3-1:1.1\n' | bb tr '\n' ' ' 2>"$W/err"); rc=$?; check "tr (newlines)" 0 "3-1:1.0 3-1:1.1 " ;;
  true) bb true 2>"$W/err"; rc=$?; out=; check true 0 "" ;;
  wc) out=$(printf 'a\nb\n' | bb wc -l 2>"$W/err"); rc=$?; check wc 0 2 ;;
  wget) out=$(bb wget -q -T 5 -O - "http://127.0.0.1:$port/stats" 2>"$W/err"); rc=$?
        check "wget (local HTTP server)" 0 '{"fps": 29.9, "frames": 120}' ;;
  xargs) out=$(printf '3-1:1.0\n3-1:1.1\n' | bb xargs "$BB" echo 2>"$W/err"); rc=$?; check xargs 0 "3-1:1.0 3-1:1.1" ;;
  *) echo "FAIL $a: no smoke case for this applet (add one)"; fail=$((fail + 1)) ;;
  esac
done
echo "smoke: $pass PASS, $fail FAIL"
test "$fail" = 0
