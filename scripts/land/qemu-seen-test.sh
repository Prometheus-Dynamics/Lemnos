#!/usr/bin/env bash
# qemu_seen (qemu-seen.sh) against real processes, through the quiet watch's own word splitting
# (l-train.sh: `for x in $(q)`). Two processes named qemu-*: one whose working directory is under a
# LAND_OUTSIDE_LOAD prefix, one not. Each must come out as exactly one word, the outside one as
# outside:<name>:qemu-pid-<pid>, the other as qemu-pid-<pid>(...). A pid gone before its cmdline is read
# prints nothing on stderr and no line. Then, from a fixture process directory (LAND_PROC), a cg:<prefix>
# marker: a QEMU whose cgroup has a scope starting with the prefix is that outside load, whatever its path;
# one in an auto-named scope stays unknown and names the scope; a component that only contains the prefix
# does not match.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/qemu-seen.sh" || exit 2
t=$(mktemp -d) || exit 2
mkdir -p "$t/outside" "$t/other"
# The fakes name themselves with prctl(PR_SET_NAME) (15), so their comm is qemu-seen-fake whatever the
# host's coreutils is. (2026-11-29, CI on 871e26cf: the runner's coreutils is a multi-call binary that
# dispatches on its name, so a qemu-named copy of sleep printed "coreutils: unknown program
# 'qemu-seen-fake'" and never ran.) python3 is what the gate's other self-tests already run on.
# Each lives until this test kills it, however slow the machine (2026-11-30, ltrain 73: a fixed 60 s
# sleep put a lifetime on the census at load 116), and never past this test: its parent's death kills
# it (prctl(PR_SET_PDEATHSIG, SIGKILL), 1), and the trap below kills both on any exit.
fake='import ctypes, time
libc = ctypes.CDLL(None, use_errno=True)
if libc.prctl(15, b"qemu-seen-fake", 0, 0, 0) != 0:
    raise SystemExit("prctl(PR_SET_NAME) failed")
if libc.prctl(1, 9, 0, 0, 0) != 0:
    raise SystemExit("prctl(PR_SET_PDEATHSIG) failed")
while True:
    time.sleep(3600)'
(cd "$t/outside" && exec python3 -I -c "$fake") & a=$!
(cd "$t/other" && exec python3 -I -c "$fake") & b=$!
trap 'kill "$a" "$b" 2>/dev/null; rm -rf -- "$t"' EXIT
fail=0
# Wait until both have exec'd and named themselves: 0.1 s steps, at most 10 s, in python3 so the wait does
# not depend on the host's sleep either (2026-11-29: the first form waited with `read -t 0.1 < <(:)`, which
# returns at once on the closed pipe, so its 50 tries took about 70 ms; and not every sleep takes 0.1). Not
# started in 10 s is a failure of its own, named as such.
started=
python3 -I -c 'import sys, time
for _ in range(100):
    try:
        if all(open("/proc/%s/comm" % p).read().strip() == "qemu-seen-fake" for p in sys.argv[1:]):
            sys.exit(0)
    except OSError:
        pass
    time.sleep(0.1)
sys.exit(1)' "$a" "$b" && started=1
[ -n "$started" ] || { echo "FAIL: the two qemu-named processes had not started within 10 s"; fail=1; }
t_check=$(date +%s%N)
ps_seen=$(ps -eo pid=,comm= 2>/dev/null | awk -v a="$a" -v b="$b" '$1 == a || $1 == b')
out=$(LAND_UNIT_PREFIX=no-such-unit- LAND_OUTSIDE_LOAD="tst=$t/outside/" qemu_seen 2>"$t/err")
t_census=$(date +%s%N)
words=(); for x in $out; do words+=("$x"); done   # the watch's split
got_a=0; got_b=0
for x in "${words[@]}"; do
  case "$x" in
    "outside:tst:qemu-pid-$a") got_a=$((got_a+1));;
    "qemu-pid-$b("*")") got_b=$((got_b+1));;
    *"-pid-$a"*|*"-pid-$b"*|outside:*) echo "FAIL: unexpected word '$x'"; fail=1;;
  esac
done
[ "$got_a" = 1 ] || { echo "FAIL: outside process came out $got_a times as one word (want 1): $out"; fail=1; }
[ "$got_b" = 1 ] || { echo "FAIL: other process came out $got_b times as one word (want 1): $out"; fail=1; }
# FLAKE-QEMU-SEEN-FAKES (ltrain 73: neither fake in the census though the start check had seen both
# named): when either is missing, what each fake was at that moment. Nothing here changes the verdict.
if [ "$got_a" != 1 ] || [ "$got_b" != 1 ]; then
  echo "diag: start check to census $(( (t_census - t_check) / 1000000 )) ms; ps lines for the fakes before the census: ${ps_seen:-none}"
  for p in "$a" "$b"; do
    alive=no; kill -0 "$p" 2>/dev/null && alive=yes
    echo "diag: fake $p alive=$alive comm=$(cat /proc/$p/comm 2>/dev/null || echo gone)" \
      "state=$(grep -m1 '^State:' /proc/$p/status 2>/dev/null | tr -s '\t ' ' ')" \
      "ppid=$(grep -m1 '^PPid:' /proc/$p/status 2>/dev/null | tr -s '\t ' ' ')" \
      "cgroup=$(cat /proc/$p/cgroup 2>/dev/null | tr '\n' ' ')" \
      "ps=$(ps -o pid=,comm= -p "$p" 2>/dev/null || echo none)"
  done
fi
kill "$a" "$b" 2>/dev/null
for p in "$a" "$b"; do wait "$p" 2>/dev/null; r=$?
  if [ "$got_a" != 1 ] || [ "$got_b" != 1 ]; then echo "diag: fake $p exit status $r (143 is the kill above)"; fi
done
# A pid that is gone: feed qemu_seen a ps line for the exited process.
ps() { echo "$a qemu-seen-fake"; }
out=$(LAND_UNIT_PREFIX=no-such-unit- qemu_seen 2>"$t/err2")
unset -f ps
[ -z "$out" ] || { echo "FAIL: a gone pid printed '$out'"; fail=1; }
[ -s "$t/err2" ] && { echo "FAIL: a gone pid wrote to stderr: $(cat "$t/err2")"; fail=1; }
[ -s "$t/err" ] && { echo "FAIL: stderr: $(cat "$t/err")"; fail=1; }
# The fixture: pid 999999999 is over any pid_max, so no real process is read by mistake.
fx() { # <cgroup line> <expected word>
  local P="$t/proc" f=999999999 got
  rm -rf -- "$t/proc"; mkdir -p "$P/$f"
  printf '%s\n' "$1" > "$P/$f/cgroup"
  printf '/tmp/rustdoctestABC/rust_out\0--test\0' > "$P/$f/cmdline"
  ln -s /tmp/rustdoctestABC "$P/$f/cwd"
  ps() { echo "999999999 qemu-arm-static"; }
  got=$(LAND_PROC=$P LAND_UNIT_PREFIX=no-such-unit- LAND_OUTSIDE_LOAD="tst=$t/outside/|cg:peer-" qemu_seen 2>"$t/err3")
  unset -f ps
  [ "$got" = "$2" ] || { echo "FAIL: cgroup '$1': got '$got', want '$2'"; fail=1; }
  [ -s "$t/err3" ] && { echo "FAIL: stderr: $(cat "$t/err3")"; fail=1; }
}
fx "0::/user.slice/user-1000.slice/user@1000.service/app.slice/peer-gate-4242.scope" "outside:tst:qemu-pid-999999999"
fx "0::/user.slice/user-1000.slice/user@1000.service/app.slice/run-u77.scope" "qemu-pid-999999999(run-u77.scope)"
fx "0::/user.slice/user-1000.slice/user@1000.service/app.slice/run-peer-gate-1.scope" "qemu-pid-999999999(run-peer-gate-1.scope)"
rm -rf -- "$t"
[ "$fail" = 0 ] && echo "qemu-seen self-test: passed (one word each, gone pid silent, cgroup marker)"
exit "$fail"
