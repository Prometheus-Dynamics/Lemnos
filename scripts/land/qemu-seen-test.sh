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
cp /bin/sleep "$t/qemu-seen-fake" || exit 2
(cd "$t/outside" && exec "$t/qemu-seen-fake" 60) & a=$!
(cd "$t/other" && exec "$t/qemu-seen-fake" 60) & b=$!
fail=0
# Wait until both have exec'd (comm is the file name), at most 50 tries.
for _ in $(seq 50); do
  [ "$(cat /proc/$a/comm 2>/dev/null)" = qemu-seen-fake ] && [ "$(cat /proc/$b/comm 2>/dev/null)" = qemu-seen-fake ] && break
  read -r -t 0.1 _ < <(:) || true
done
out=$(LAND_UNIT_PREFIX=no-such-unit- LAND_OUTSIDE_LOAD="tst=$t/outside/" qemu_seen 2>"$t/err")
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
kill "$a" "$b" 2>/dev/null; wait "$a" "$b" 2>/dev/null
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
