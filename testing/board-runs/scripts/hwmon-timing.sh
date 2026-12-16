#!/bin/sh
# Times reads and writes of a board's sensor and fan files, for the call deadline's margin
# (testing/board-runs/RESTART-LOOP.md). Runs on the board with its busybox applets only (cat, date,
# i2cget, sleep, mkdir, echo): no awk, no sort, no timeout. Percentiles are worked out afterwards on
# the PC by hwmon-timing-stats.sh; this prints each target's count and max as it ends.
#
#   hwmon-timing.sh OUT SECONDS TARGET...
#
# OUT       a new directory for the samples: one file per target, one time per line in microseconds.
# SECONDS   how long to sample each target. About ten samples a second: ten back to back, then a
#           second's sleep, so the sampling never crowds the bus.
# TARGET    what to time, one of:
#   r:PATH            read the file (a hwmon input such as in1_input or fan1_input)
#   w:PATH            read the file, then write the value it read back into it (pwm1): the same
#                     value, so the fan's duty does not change
#   i2c:BUS:ADDR:REG  read one 16-bit register with i2cget (a chip no kernel driver has, which the
#                     daemon reaches through /dev/i2c-BUS): a read writes only the register address
#
# Each time includes starting the command (the read's cat or i2cget), so it is an upper bound on the
# bus's own time. The empty command's time is sampled first as `baseline`, to read it against.
#
# Exit: 0 all sampled; 1 a target failed (its error is printed, the rest are not run); 2 bad
# arguments or a date without nanoseconds.
set -u

if [ $# -lt 3 ]; then
  echo "usage: hwmon-timing.sh OUT SECONDS TARGET..." >&2
  exit 2
fi
out=$1 seconds=$2
shift 2
case $seconds in
  '' | *[!0-9]*) echo "SECONDS must be a whole number: $seconds" >&2; exit 2 ;;
esac

# A busybox date built without nanoseconds prints them as a literal N.
probe=$(date +%s%N)
case $probe in
  *[!0-9]*) echo "this date has no %N (it printed $probe): stopping" >&2; exit 2 ;;
esac

if ! mkdir "$out"; then
  echo "can't make $out: it must be new" >&2
  exit 2
fi

now_us() {
  t=$(date +%s%N)
  echo $((t / 1000))
}

# One sample of target $1, its time in microseconds on stdout. Nonzero when the operation failed.
sample() {
  case $1 in
    baseline)
      a=$(date +%s%N); : ; b=$(date +%s%N)
      ;;
    r:*)
      a=$(date +%s%N)
      cat "${1#r:}" > /dev/null || return 1
      b=$(date +%s%N)
      ;;
    w:*)
      path=${1#w:}
      a=$(date +%s%N)
      value=$(cat "$path") || return 1
      echo "$value" > "$path" || return 1
      b=$(date +%s%N)
      ;;
    i2c:*)
      rest=${1#i2c:}
      bus=${rest%%:*}; rest=${rest#*:}
      addr=${rest%%:*}; reg=${rest#*:}
      a=$(date +%s%N)
      i2cget -y "$bus" "$addr" "$reg" w > /dev/null || return 1
      b=$(date +%s%N)
      ;;
    *)
      echo "unknown target $1" >&2
      return 2
      ;;
  esac
  echo $(((b - a) / 1000))
}

for target in baseline "$@"; do
  name=$(echo "$target" | tr '/:' '__')
  file=$out/$name.us
  : > "$file"
  count=0 max=0
  end=$(($(now_us) + seconds * 1000000))
  while [ "$(now_us)" -lt "$end" ]; do
    n=0
    while [ $n -lt 10 ]; do
      if ! us=$(sample "$target"); then
        echo "FAIL $target: the operation failed after $count samples" >&2
        exit 1
      fi
      echo "$us" >> "$file"
      count=$((count + 1))
      [ "$us" -gt "$max" ] && max=$us
      n=$((n + 1))
    done
    sleep 1
  done
  echo "$target: $count samples, max ${max} us"
done
