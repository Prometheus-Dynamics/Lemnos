#!/bin/bash
# Lander wrapper: runs l-train.sh as a systemd user unit. Machine paths, CPU sets and job counts come from
# the env file named by LEMNOS_LAND_ENV (template: scripts/land/env.example).
# Usage: land.sh <unit-suffix> <id>... ; runs l-train.sh as unit <LAND_UNIT_PREFIX><unit-suffix>.
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/env-load.sh" || exit 2
u=$1; shift
# Quiet preflight: a gate shares the machine with nothing heavy of ours. A heavy worker unit (the prefix
# list LAND_QUIET_UNITS, default w-) or a QEMU guest not started by a train starves the gate's timing
# bounds and its guests (ltrain 36: a whole-guest 7 s freeze at load 60). The lander refuses to start and
# names what is running; it never stops anything itself.
busy=$(systemctl --user list-units --no-legend --plain --state=active --type=service 2>/dev/null |
  awk -v pfx="${LAND_QUIET_UNITS:-w-}" 'BEGIN{n=split(pfx,p," ")} {for(i=1;i<=n;i++) if(index($1,p[i])==1) print $1}')
guests=$(for pid in $(ps -C qemu-system-x86_64,qemu-system-aarch64 -o pid= 2>/dev/null); do
  unit=$(grep -o '[^/]*\.service' "/proc/$pid/cgroup" 2>/dev/null | tail -1)
  case "$unit" in "$LAND_UNIT_PREFIX"*) ;; *) echo "qemu pid $pid (${unit:-no unit})";; esac; done)
if [ -n "$busy$guests" ]; then
  echo "land: refused: heavy work is running; a gate runs alone:" >&2
  printf '  %s\n' $busy >&2; [ -n "$guests" ] && printf '  %s\n' "$guests" >&2
  exit 3
fi
mkdir -p "$LAND_STATE_DIR"
nice_arg=(); [ -n "${LAND_UNIT_NICE:-}" ] && nice_arg=(-p "Nice=$LAND_UNIT_NICE")
# CPUWeight is the default, 100, set so the train never takes another: between units the weight
# decides the share, and every dep's heavy unit is at 100 with nice 10 inside it.
systemd-run --user --unit="$LAND_UNIT_PREFIX$u" -p LimitNOFILE=1048576 -p CPUWeight=100 -p "WorkingDirectory=$LAND_UNIT_DIR" "${nice_arg[@]}" \
  -E LEMNOS_LAND_ENV="$LEMNOS_LAND_ENV" -E HOME="$HOME" -E PATH="$PATH" \
  bash -c "$HERE/l-train.sh $* > $LAND_STATE_DIR/run-$u.log 2>&1"
