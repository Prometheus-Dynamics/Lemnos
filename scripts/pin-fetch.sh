#!/usr/bin/env bash
# Puts one pinned release tarball (testing/pins/pins.txt) at the path given, checked against its sha256. Every script
# that builds or runs a pinned release gets its tarball through here, never with a curl of its own.
#
#   pin-fetch.sh <file>                    <file>'s name is a line of testing/pins/pins.txt
#   pin-fetch.sh --fill <dir> [NAME...]    the same for <dir>/<NAME>, each name given (default: every pin)
#
# The sources, in order, the first one there wins:
#   1. <file> itself, already there;
#   2. LEMNOS_PINS_DIR/<name>: a cache of the tarballs (CI restores one actions cache per tarball, keyed by its
#      sha256, there);
#   3. testing/pins/<name>: the vendored copy (the tarballs under about 5 MB);
#   4. the upstream URL of its line, and only when LEMNOS_OFFLINE is not 1.
# A copy that does not match the pin is an error, wherever it came from: a corrupt cache is never passed over.
# With LEMNOS_OFFLINE=1 (CI sets it for the gate and every step after its pins step) a tarball in none of 1-3 is
# refused, exit 3, naming the path: no gate step reaches an upstream host. An upstream fetch that fails exits 4
# and says it is an infrastructure failure (on CI as an ::error:: titled so), never a check's result.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
pins="$(cd "$here/../testing/pins" && pwd)"
manifest="$pins/pins.txt"

# line_of <name>: prints "<sha256> <url>" of the pin, or fails.
line_of() {
  local line
  line="$(awk -v n="$1" '$1 == n { print $2, $3; found = 1 } END { exit !found }' "$manifest")" ||
    { echo "pin-fetch: no pin named $1 in testing/pins/pins.txt" >&2; return 2; }
  echo "$line"
}

# matches <file> <sha256>
matches() { [ "$(sha256sum "$1" | cut -d' ' -f1)" = "$2" ]; }

fetch_one() {
  local dest="$1" name sha url line src
  name="$(basename "$dest")"
  line="$(line_of "$name")" || return 2
  sha="${line%% *}" url="${line#* }"
  mkdir -p "$(dirname "$dest")"
  if [ -f "$dest" ]; then
    matches "$dest" "$sha" && return 0
    echo "pin-fetch: $dest does not match the pinned sha256 $sha" >&2; return 1
  fi
  for src in "${LEMNOS_PINS_DIR:+$LEMNOS_PINS_DIR/$name}" "$pins/$name"; do
    [ -n "$src" ] && [ -f "$src" ] || continue
    cp "$src" "$dest.part"
    if ! matches "$dest.part" "$sha"; then
      rm -f "$dest.part"; echo "pin-fetch: $src does not match the pinned sha256 $sha" >&2; return 1
    fi
    mv "$dest.part" "$dest"
    echo "pin-fetch: $name from $src" >&2
    return 0
  done
  if [ "${LEMNOS_OFFLINE:-}" = 1 ]; then
    echo "pin-fetch: not in the cache: $dest (nor in LEMNOS_PINS_DIR=${LEMNOS_PINS_DIR:-<unset>}, nor vendored in testing/pins); LEMNOS_OFFLINE=1, so nothing is fetched: the workflow's pins step fills LEMNOS_PINS_DIR (.github/workflows/next.yml)" >&2
    return 3
  fi
  local host="${url#https://}"; host="${host%%/*}"
  if ! curl -fsSL --retry 3 --connect-timeout 30 -o "$dest.part" "$url"; then
    rm -f "$dest.part"
    local msg="infrastructure failure, not a check result: $name could not be fetched from its upstream host $host ($url)"
    echo "pin-fetch: $msg" >&2
    [ "${GITHUB_ACTIONS:-}" != true ] || echo "::error title=infra (upstream $host)::$msg"
    return 4
  fi
  if ! matches "$dest.part" "$sha"; then
    rm -f "$dest.part"; echo "pin-fetch: $url does not match the pinned sha256 $sha" >&2; return 1
  fi
  mv "$dest.part" "$dest"
  echo "pin-fetch: $name from $host" >&2
}

if [ "${1:-}" = --fill ]; then
  dir="${2:?usage: pin-fetch.sh --fill <dir> [NAME...]}"; shift 2
  names=("$@")
  if [ "${#names[@]}" = 0 ]; then mapfile -t names < <(awk '!/^#/ && NF { print $1 }' "$manifest"); fi
  [ "${#names[@]}" -gt 0 ] || { echo "pin-fetch: testing/pins/pins.txt lists no pin" >&2; exit 2; }
  rc=0
  for name in "${names[@]}"; do
    # The cache being filled is not a source for itself.
    r=0; LEMNOS_PINS_DIR="" fetch_one "$dir/$name" || r=$?
    [ "$r" = 0 ] || { echo "pin-fetch: $name: exit $r" >&2; [ "$rc" = 4 ] || rc=$r; }
  done
  exit "$rc"
fi
fetch_one "${1:?usage: pin-fetch.sh <file> | --fill <dir> [NAME...]}"
