#!/usr/bin/env bash
# Before a push: the gate's cheap part (GATE_PART=cheap: every step scripts/gate.sh marks `cheap`, the ones that
# take seconds), then the lint and the tests of the crates named, with a temporary directory of their own that
# must be empty afterwards, as the gate's leak check wants it. What is left to a lander's train is what needs
# the whole gate: the workspace tests, the doc tests, the feature, library and product sets, the other targets,
# U-Boot, the QEMU guests and the consumers.
#
# The crates are chosen from the change, not by hand: every package the change touches and every package that
# depends on one of those (scripts/prepush-crates.py, against the merge base with PREPUSH_BASE, default
# origin/next). Crates named are added to them.
#
#   scripts/prepush.sh [CRATE...]
#
# Run from the tree to push. Prints the gate's lines, then one line per crate step, and ends
# "prepush: passed" or "prepush: FAILED: <steps>" (exit 1).
#
# JOBS caps every parallel build it starts (the cheap part's BusyBox builds read it, and cargo gets it
# as CARGO_BUILD_JOBS). Default: half the CPUs this process may run on, at least 1, so a caller that
# forgets it does not take the whole machine.
set -uo pipefail
if [ -z "${JOBS:-}" ]; then JOBS=$(( $(nproc) / 2 )); [ "$JOBS" -ge 1 ] || JOBS=1; fi
case "$JOBS" in ''|*[!0-9]*|0) echo "prepush: JOBS must be a positive number, not '$JOBS'"; exit 2;; esac
export JOBS CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-$JOBS}"
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2
failed=()
GATE_PART=cheap ./scripts/gate.sh || failed+=(gate-cheap)
reached="$(python3 -I scripts/prepush-crates.py "${PREPUSH_BASE:-origin/next}")" || { echo "prepush: the change's crates could not be found"; exit 2; }
crates=(); while read -r crate; do [ -n "$crate" ] && crates+=("$crate"); done < <(printf '%s\n' $reached "$@" | sort -u)
echo "prepush: ${#crates[@]} crates (the change's, those that depend on them, and any named)"
if [ "${#crates[@]}" -gt 0 ]; then
  packages=(); for crate in "${crates[@]}"; do packages+=(-p "$crate"); done
  cargo clippy -q "${packages[@]}" --all-targets -- -D warnings || failed+=(clippy)
  scratch="$(mktemp -d "${TMPDIR:-/tmp}/prepush.XXXXXX")" || exit 2
  TMPDIR="$scratch" cargo test -q "${packages[@]}" --no-fail-fast || failed+=(tests)
  left="$(find "$scratch" -mindepth 1 -maxdepth 1 -printf '%f\n' | head -5)"
  if [ -n "$left" ]; then echo "prepush: the tests left in their temporary directory:"; printf '  %s\n' $left; failed+=(tmp-left); fi
  rm -rf -- "$scratch"
fi
[ "${#failed[@]}" = 0 ] && { echo "prepush: passed"; exit 0; }
echo "prepush: FAILED: ${failed[*]}"; exit 1
