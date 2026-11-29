# Sourced by land.sh and l-train.sh. qemu_seen prints one line per QEMU process (system or user mode,
# any architecture) that this train did not start:
#   outside:<name> qemu-pid-<pid>   a known outside load (LAND_OUTSIDE_LOAD), logged, never refused
#   qemu-pid-<pid>(<unit>|no-unit)  anything else: unknown heavy work
# LAND_OUTSIDE_LOAD is a space-separated list of <name>=<path prefix>; a QEMU whose command line or
# working directory starts with or contains the prefix is that outside load (2026-11-29: another
# repository's gate runs user-mode qemu test binaries from its own tree; ltrain 48 and 49 logged them as
# unknown).
qemu_seen() {
  local pid comm u cmd cwd entry name pfx hit
  while read -r pid comm; do
    case "$comm" in qemu-*) ;; *) continue;; esac
    u=$(grep -o '[^/]*\.service' "/proc/$pid/cgroup" 2>/dev/null | tail -1)
    case "$u" in "$LAND_UNIT_PREFIX"?*) continue;; esac
    cmd=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null)
    cwd=$(readlink "/proc/$pid/cwd" 2>/dev/null)
    hit=
    for entry in ${LAND_OUTSIDE_LOAD:-}; do
      name=${entry%%=*}; pfx=${entry#*=}
      [ -n "$name" ] && [ -n "$pfx" ] && [ "$name" != "$entry" ] || continue
      case "$cmd $cwd/" in *"$pfx"*) hit=$name; break;; esac
    done
    if [ -n "$hit" ]; then echo "outside:$hit qemu-pid-$pid"; else echo "qemu-pid-$pid(${u:-no-unit})"; fi
  done < <(ps -eo pid=,comm= 2>/dev/null)
}
