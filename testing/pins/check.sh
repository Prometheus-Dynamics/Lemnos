#!/usr/bin/env bash
# The pinned tarballs (testing/pins/pins.txt) and scripts/pin-fetch.sh. Reaches no network: the one upstream case
# runs a stand-in curl that fails as an unreachable host does (exit 7).
#
#   testing/pins/check.sh
#
# 1. Each sha256 the fetching scripts pin is a line of pins.txt, and each line of pins.txt is pinned by a script.
# 2. Each vendored tarball here is a line of pins.txt and matches its sha256.
# 3. pin-fetch.sh: a vendored pin comes from here with LEMNOS_OFFLINE=1; one in LEMNOS_PINS_DIR comes from there; a
#    pin in neither is refused offline (exit 3, "not in the cache"), and never fetched; a cache copy that does not
#    match is refused (exit 1); an upstream fetch that fails is an infrastructure failure (exit 4), named so; --fill
#    fills what it can and exits 4 for the rest; an unknown name is exit 2.
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
fetch="$repo/scripts/pin-fetch.sh"
manifest="$here/pins.txt"
work="$(mktemp -d "${TMPDIR:-/tmp}/pins.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT
fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }

# ---- 1: the scripts' pins and the list agree ----
fetchers=(testing/mdev/build-busybox.sh testing/qemu/build-busybox-init.sh testing/devtree/build-dtc.sh
  testing/uboot/build-uboot.sh scripts/fetch-shellcheck.sh)
listed="$(awk '!/^#/ && NF { print $2 }' "$manifest" | sort -u)"
[ -n "$listed" ] || bad "pins.txt lists no pin"
pinned=""
for f in "${fetchers[@]}"; do
  s="$(grep -oE '\b[0-9a-f]{64}\b' "$repo/$f" | sort -u)"
  [ -n "$s" ] || bad "$f pins no sha256"
  pinned+="$s"$'\n'
  for sha in $s; do
    grep -qx "$sha" <<<"$listed" || bad "$f pins $sha, which pins.txt does not list"
  done
done
for sha in $listed; do
  grep -qx "$sha" <<<"$pinned" || bad "pins.txt lists $sha, which no fetching script pins"
done
[ "$fails" = 0 ] && ok "the scripts' pins and pins.txt agree"

# ---- 2: the vendored copies ----
vendored=0
for f in "$here"/*; do
  name="$(basename "$f")"
  case "$name" in pins.txt|check.sh) continue ;; esac
  sha="$(awk -v n="$name" '$1 == n { print $2 }' "$manifest")"
  if [ -z "$sha" ]; then bad "testing/pins/$name is not a line of pins.txt"; continue; fi
  if [ "$(sha256sum "$f" | cut -d' ' -f1)" = "$sha" ]; then vendored=$((vendored + 1)); else bad "testing/pins/$name does not match its sha256 $sha"; fi
done
[ "$vendored" -gt 0 ] && ok "$vendored vendored tarballs match their pins"

# ---- 3: pin-fetch.sh ----
# case <label> <wanted exit> <needle> <command...>: the command's exit and output. Each case runs with the
# caller's LEMNOS_PINS_DIR and LEMNOS_OFFLINE cleared, so it has only what it sets itself. (2026-11-29, CI on
# b8d0d225: the workflow exports LEMNOS_PINS_DIR, and the "vendored pin" case took the cache's copy, which comes
# first, and failed.)
case_() {
  local label="$1" want="$2" needle="$3" rc=0 out="$work/out"; shift 3
  env -u LEMNOS_PINS_DIR -u LEMNOS_OFFLINE "$@" >"$out" 2>&1 || rc=$?
  if [ "$rc" = "$want" ] && grep -qF -- "$needle" "$out"; then ok "$label (exit $rc)"
  else bad "$label: exit $rc, wanted $want with: $needle"; sed 's/^/      | /' "$out" | tail -n 5; fi
}
# A pin with a vendored copy, and one without (over the vendoring size).
small="$(cd "$here" && for f in *.tar.*; do echo "$f"; break; done)"
large="$(awk '!/^#/ && NF { print $1 }' "$manifest" | while read -r n; do [ -f "$here/$n" ] || { echo "$n"; break; }; done)"
[ -n "$small" ] && [ -n "$large" ] || bad "pins.txt needs a vendored and a not vendored pin for the cases"
sha_small="$(awk -v n="$small" '$1 == n { print $2 }' "$manifest")"
# Stand-in tools: a curl that fails as an unreachable host does, and one that records being run.
mkdir -p "$work/nonet" "$work/spy"
printf '#!/bin/sh\necho "curl: (7) Failed to connect: planted" >&2\nexit 7\n' >"$work/nonet/curl"
printf '#!/bin/sh\necho ran >>"%s/curl-ran"\nexit 7\n' "$work" >"$work/spy/curl"
chmod +x "$work/nonet/curl" "$work/spy/curl"

case_ "offline: a vendored pin comes from testing/pins" 0 "from $here/$small" \
  env LEMNOS_OFFLINE=1 PATH="$work/spy:$PATH" "$fetch" "$work/a/$small"
[ "$(sha256sum "$work/a/$small" 2>/dev/null | cut -d' ' -f1)" = "$sha_small" ] && ok "  and matches its pin" || bad "  the copy does not match its pin"
mkdir -p "$work/cache"; cp "$here/$small" "$work/cache/$small"
case_ "offline: a pin in LEMNOS_PINS_DIR comes from there" 0 "from $work/cache/$small" \
  env LEMNOS_OFFLINE=1 LEMNOS_PINS_DIR="$work/cache" PATH="$work/spy:$PATH" "$fetch" "$work/b/$small"
case_ "offline: a pin in no cache is refused, by path" 3 "not in the cache: $work/c/$large" \
  env LEMNOS_OFFLINE=1 LEMNOS_PINS_DIR="$work/cache" PATH="$work/spy:$PATH" "$fetch" "$work/c/$large"
[ -e "$work/curl-ran" ] && bad "  curl ran offline" || ok "  and curl never ran"
[ -e "$work/c/$large" ] || [ -e "$work/c/$large.part" ] && bad "  a file was left at the path" || ok "  and nothing is left at the path"
printf 'not the release\n' >"$work/cache/$large"
case_ "a cache copy that does not match is refused" 1 "does not match the pinned sha256" \
  env LEMNOS_OFFLINE=1 LEMNOS_PINS_DIR="$work/cache" "$fetch" "$work/d/$large"
case_ "an upstream fetch that fails is an infrastructure failure" 4 "infrastructure failure, not a check result: $large" \
  env -u LEMNOS_OFFLINE -u LEMNOS_PINS_DIR PATH="$work/nonet:$PATH" "$fetch" "$work/e/$large"
case_ "  and on CI an ::error:: titled infra" 4 "::error title=infra" \
  env -u LEMNOS_OFFLINE -u LEMNOS_PINS_DIR GITHUB_ACTIONS=true PATH="$work/nonet:$PATH" "$fetch" "$work/e/$large"
case_ "--fill: the vendored pins are filled, the rest exit 4" 4 "pin-fetch: $large: exit 4" \
  env -u LEMNOS_OFFLINE PATH="$work/nonet:$PATH" "$fetch" --fill "$work/fill"
[ -f "$work/fill/$small" ] && ok "  and $small is in the filled dir" || bad "  $small is not in the filled dir"
case_ "an unknown name is refused" 2 "no pin named planted.tar.xz" \
  env LEMNOS_OFFLINE=1 "$fetch" "$work/f/planted.tar.xz"

if [ "$fails" = 0 ]; then echo "pins: passed"; exit 0; fi
echo "pins: $fails failed"
exit 1
