#!/bin/sh
# The percentiles of the samples hwmon-timing.sh wrote, worked out on the PC (the board has no sort or
# awk), and the call deadline's margin over each max.
#
#   hwmon-timing-stats.sh DIR [DEADLINE_MS]
#
# DEADLINE_MS is the board file's call_deadline_ms, 2000 when left out. A margin is the deadline over
# the max; RESTART-LOOP.md asks for at least 4. Exit 1 when any target's margin is under 4, or a file
# is empty.
set -eu

dir=$1
deadline_ms=${2:-2000}
low=0
printf '%-48s %7s %9s %9s %9s %7s\n' target samples p50_us p99_us max_us margin
for file in "$dir"/*.us; do
  name=$(basename "$file" .us)
  count=$(wc -l < "$file")
  if [ "$count" -eq 0 ]; then
    echo "$name: no samples" >&2
    low=1
    continue
  fi
  line=$(sort -n "$file" | awk -v n="$count" -v d="$deadline_ms" '
    { v[NR] = $1 }
    END {
      p50 = v[int((n - 1) * 0.50) + 1]
      p99 = v[int((n - 1) * 0.99) + 1]
      max = v[n]
      margin = max > 0 ? d * 1000 / max : 1e9
      printf "%d %d %d %.1f", p50, p99, max, margin
    }')
  set -- $line
  printf '%-48s %7d %9d %9d %9d %7s\n' "$name" "$count" "$1" "$2" "$3" "$4"
  if [ "$name" != baseline ] && awk -v m="$4" 'BEGIN { exit !(m < 4) }'; then
    low=1
  fi
done
if [ "$low" -ne 0 ]; then
  echo "under 4x margin (or no samples): see above" >&2
  exit 1
fi
