# Sourced by land.sh and l-train.sh. qemu_seen prints one line per QEMU process (system or user mode,
# any architecture) that this train did not start:
#   outside:<name>:qemu-pid-<pid>   a known outside load (LAND_OUTSIDE_LOAD), logged, never refused
#   qemu-pid-<pid>(<unit>|no-unit)  anything else: unknown heavy work
# Each line is one word: the quiet watch splits the output on whitespace (2026-11-29, ltrain 52: a two-word
# "outside:<name> qemu-pid-<pid>" became two entries, and the bare pid read as unknown work). A process that
# exits while it is read is skipped. qemu-seen-test.sh holds both.
# LAND_OUTSIDE_LOAD is a space-separated list of <name>=<marker>[|<marker>...]. A marker is either a path
# (a QEMU whose command line or working directory contains it is that outside load; 2026-11-29: another
# repository's gate runs user-mode qemu test binaries from its own tree, and ltrain 48 and 49 logged them as
# unknown) or cg:<prefix> (a QEMU with a cgroup path component, a scope, service or slice name, that starts with
# the prefix; 2026-11-29, ltrain 53: that repository's doctests ran qemu-arm-static from a temp dir in its own
# scope, so no path matched). The unit named in an unknown line is the last .service or .scope in the cgroup.
# LAND_PROC (default /proc) is where the process files are read; qemu-seen-test.sh points it at a fixture.
qemu_outside() { # <cmd> <cwd> <cgroup text>: prints the outside load's name, or nothing
  local cmd=$1 cwd=$2 cg=$3 entry name spec m c IFS_
  for entry in ${LAND_OUTSIDE_LOAD:-}; do
    name=${entry%%=*}; spec=${entry#*=}
    [ -n "$name" ] && [ -n "$spec" ] && [ "$name" != "$entry" ] || continue
    IFS_=$IFS; IFS='|'; set -f; set -- $spec; set +f; IFS=$IFS_
    for m in "$@"; do
      case "$m" in
        '') ;;
        cg:?*) for c in $(printf '%s\n' "$cg" | cut -d: -f3- | tr '/' ' '); do
                 case "$c" in "${m#cg:}"*) echo "$name"; return;; esac; done ;;
        *) case "$cmd $cwd/" in *"$m"*) echo "$name"; return;; esac ;;
      esac
    done
  done
}
qemu_seen() {
  local pid comm u cmd cwd cg hit P=${LAND_PROC:-/proc}
  while read -r pid comm; do
    case "$comm" in qemu-*) ;; *) continue;; esac
    cg=$(cat 2>/dev/null < "$P/$pid/cgroup")
    u=$(printf '%s\n' "$cg" | grep -o '[^/]*\.service' | tail -1)
    case "$u" in "$LAND_UNIT_PREFIX"?*) continue;; esac
    u=$(printf '%s\n' "$cg" | grep -oE '[^/]*\.(service|scope)' | tail -1)
    cmd=$(tr '\0' ' ' 2>/dev/null < "$P/$pid/cmdline") || continue
    cwd=$(readlink "$P/$pid/cwd" 2>/dev/null)
    hit=$(qemu_outside "$cmd" "$cwd" "$cg")
    if [ -n "$hit" ]; then echo "outside:$hit:qemu-pid-$pid"; else echo "qemu-pid-$pid(${u:-no-unit})"; fi
  done < <(ps -eo pid=,comm= 2>/dev/null)
}
