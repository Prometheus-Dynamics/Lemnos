#!/usr/bin/env bash
# Proves how the gate passes a step's exit status between processes (put and status_of in scripts/gate-bounds.sh).
# t74 (2026-11-30): "gate: lock-checks failed (exit )" from a step that had printed its pass. The status file was
# written in place (`echo "$rc" >file`): the shell creates the file, then writes, and a poller that looks in that gap
# finds it there and empty. Cases:
#   gap      the in-place write, with its gap held open: the file is seen there and empty (the t74 read).
#   put      put under the same held gap: the file is not there until it holds its value.
#   race     a reader against put, many rounds: it never reads an empty or partial status.
#   status   status_of: a number is the exit status; empty, not a number or missing is a harness fault, named,
#            125, never read as the step's exit.
#   finish   finish on an empty .rc names the harness fault, not "exit )"; unit and finish on a passing step pass.
set -uo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/gs.XXXXXX")" || exit 2
w=0
trap '[ "$w" = 0 ] || kill "$w" 2>/dev/null; rm -rf -- "$TMP"' EXIT
gate_out="$TMP/out"; mkdir -p "$gate_out"
stop_lanes() { :; }
step_dir() { echo "$TMP/s$1"; }
ccache_names() { :; }
ccache_growth() { :; }
step_tmp_check() { rm -rf -- "$2"; }
. "$repo/scripts/gate-bounds.sh" || exit 2
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }

# A reader that waits up to 5 s for the file to exist, then reads it at once, as bounded() and show() do.
wait_read() { local i; for i in $(seq 500); do [ -e "$1" ] && { cat -- "$1"; return 0; }; sleep 0.01; done; echo "never"; }

# gap: the write held 1 s after the create.
f="$TMP/gap.rc"
{ sleep 1; echo 0; } >"$f" & w=$!
got="$(wait_read "$f")"; wait "$w"; w=0
[ -z "$got" ] && ok "gap (in-place write: seen there and empty, as t74 read it)" || bad "gap: read '$got', want empty (the stand-in did not open the gap)"

# put: the same hold, in put's write. The value is held in printf's place, so the target exists only after.
f="$TMP/put.rc"
( printf() { sleep 1; builtin printf "$@"; }; put "$f" 0 ) & w=$!
got="$(wait_read "$f")"; wait "$w"; w=0
[ "$got" = 0 ] && ok "put (held 1 s: not there until it holds 0)" || bad "put: read '$got', want 0"

# race: 3000 puts of alternating statuses against a reader of each appearance.
f="$TMP/race.rc"; rounds=3000
( for i in $(seq "$rounds"); do put "$f" "$((i % 2 ? 0 : 101))"; done ) & w=$!
badreads=0 reads=0
while kill -0 "$w" 2>/dev/null; do
  if [ -e "$f" ]; then v="$(cat -- "$f" 2>/dev/null)"; reads=$((reads + 1))
    case "$v" in 0|101) ;; *) badreads=$((badreads + 1));; esac; fi
done
wait "$w"; w=0
[ "$badreads" = 0 ] && [ "$reads" -gt 0 ] && ok "race ($reads reads against $rounds puts, none empty or partial)" \
  || bad "race: $badreads bad of $reads reads"

# status: what status_of makes of each content.
sc() { # <label> <content or MISSING> <want status> <want fault words or ''>
  local f="$TMP/sc.$1" got err
  rm -f -- "$f"; [ "$2" = MISSING ] || printf '%s' "$2" >"$f"
  got="$(status_of "$f" 2>"$TMP/sc.err")"; err="$(cat "$TMP/sc.err")"
  if [ "$got" = "$3" ] && { [ -z "$4" ] && [ -z "$err" ] || [ -n "$4" ] && [[ "$err" == *"$4"* ]]; }; then ok "status $1 -> $got"
  else bad "status $1: got '$got' (stderr '$err'), want $3 ${4:+with '$4'}"; fi
}
sc zero 0 0 ''
sc one 1 1 ''
sc hundred 100 100 ''
sc empty '' 125 "holds '', not an exit status"
sc word abc 125 "holds 'abc', not an exit status"
sc missing MISSING 125 "not an exit status"

# finish: an .rc there and empty, as t74 read it.
k=e001; echo empty-rc >"$gate_out/$k.label"; : >"$gate_out/$k.out"; : >"$gate_out/$k.rc"
echo 0 >"$gate_out/$k.killed"; echo 0 >"$gate_out/$k.starved"
out="$( (finish "$k") 2>&1)"; rc=$?
if [ "$rc" = 1 ] && [[ "$out" == *"harness fault: $gate_out/$k.rc holds ''"* ]] && [[ "$out" == *"failed (exit 125)"* ]] && [[ "$out" != *"(exit )"* ]]; then
  ok "finish on an empty .rc (names the harness fault, exit 125)"
else bad "finish on an empty .rc: rc $rc, output: $out"; fi
# unit and finish on a passing step: the whole path, rename included.
k=p001
out="$( (unit "$k" passing 30 true && finish "$k") 2>&1)"; rc=$?
[ "$rc" = 0 ] && [ "$(cat "$gate_out/$k.rc")" = 0 ] && [ ! -e "$gate_out/$k.rc.part" ] && [ ! -e "$gate_out/$k.done.part" ] \
  && ok "unit and finish on a passing step (rc 0, no .part left)" || bad "unit and finish on a passing step: rc $rc, output: $out"

if [ "$fails" = 0 ]; then echo "gate-status: all cases as expected"; exit 0; fi
echo "gate-status: $fails case(s) not as expected"; exit 1
