#!/bin/sh
# Builds the static busybox the D12 board run uses, from the pinned 1.37.0 release. Three builds:
#
#   ship-aarch64  the board's applets plus the ones D12-run.sh needs beyond them (timeout, od, awk,
#                 basename, readlink, wget, sort, dirname, touch, chmod, seq): shipped to the board
#                 at /run/d12/bin/busybox, cross-built with zig for aarch64 musl
#   ship-x86      the same configuration for x86_64 musl, for the PC rehearsal's shipped copy
#   board-x86     exactly the applets the board reports (BOARD_APPLETS below), for the PC rehearsal's
#                 restricted PATH: an applet the board lacks is "applet not found" here too
#
#   build-d12-busybox.sh OUTDIR ship-aarch64|ship-x86|board-x86
#
# The release tarball is taken from the cache directory (D12_BUSYBOX_CACHE, default OUTDIR/cache),
# and downloaded from busybox.net when absent; either way its sha256 must match the pin below. The
# result is OUTDIR/<name>/busybox, its sha256 in OUTDIR/<name>/busybox.sha256.
set -eu
VERSION=1.37.0
PIN=3311dff32e746499f4df0d5df04d7eb396382d7e108bb9250e7b519b837043a4
# The board's applet list, as read from the board on 2026-11-29 (the coordinator's record).
BOARD_APPLETS="ash cat cp cut date df dmesg du false find flock free grep head hexdump i2cdetect i2cdump i2cget i2cset id install ip kill less ln login ls md5sum mkdir mv ping ps rm rmdir sed sh sha256sum sleep sync tail top tr uname wc xargs"
EXTRA_APPLETS="timeout od awk basename readlink wget sort dirname touch chmod seq"
# The shipped shell's own applets (echo, test, printf, kill, true): busybox's ash runs them through
# PATH unless FEATURE_SH_STANDALONE is on, and the board's PATH has none of them. The shipped build
# runs them in-process, so D12-run.sh needs no PATH entry for them.
SHELL_APPLETS="echo test printf kill true"

out=${1:?usage: build-d12-busybox.sh OUTDIR ship-aarch64|ship-x86|board-x86}
kind=${2:?usage: build-d12-busybox.sh OUTDIR ship-aarch64|ship-x86|board-x86}
case $kind in
  ship-aarch64) cc="zig cc -target aarch64-linux-musl"; applets="$BOARD_APPLETS $EXTRA_APPLETS $SHELL_APPLETS" ;;
  ship-x86) cc="zig cc -target x86_64-linux-musl"; applets="$BOARD_APPLETS $EXTRA_APPLETS $SHELL_APPLETS" ;;
  board-x86) cc="zig cc -target x86_64-linux-musl"; applets="$BOARD_APPLETS" ;;
  *) echo "unknown build $kind" >&2; exit 2 ;;
esac
mkdir -p "$out"
out=$(cd "$out" && pwd)
cache=${D12_BUSYBOX_CACHE:-$out/cache}
mkdir -p "$cache"
tarball=$cache/busybox-$VERSION.tar.bz2
if [ ! -f "$tarball" ]; then
  curl -fsSL -o "$tarball.part" "https://busybox.net/downloads/busybox-$VERSION.tar.bz2"
  mv "$tarball.part" "$tarball"
fi
echo "$PIN  $tarball" | sha256sum -c - >&2 || { echo "tarball does not match the pin" >&2; exit 1; }

src=$out/src-$kind
rm -rf "$src"; mkdir -p "$src"
bzip2 -dc "$tarball" | tar -C "$src" -xf -
cd "$src/busybox-$VERSION"
make -s allnoconfig >/dev/null
set_on() {
  if grep -q "^# CONFIG_$1 is not set" .config; then sed -i "s/^# CONFIG_$1 is not set/CONFIG_$1=y/" .config
  else echo "CONFIG_$1=y" >>.config; fi
}
set_on STATIC
set_on ASH
set_on FEATURE_SH_MATH
set_on FEATURE_SH_MATH_BASE
case $kind in ship-*) set_on FEATURE_SH_STANDALONE ;; esac
for a in $applets; do
  sym=$(echo "$a" | tr 'a-z-' 'A-Z_')
  case $a in sh) sym=SH_IS_ASH ;; esac
  set_on "$sym"
done
(yes "" || true) | make -s oldconfig >/dev/null
for a in $applets; do
  sym=$(echo "$a" | tr 'a-z-' 'A-Z_')
  case $a in sh) sym=SH_IS_ASH ;; esac
  grep -qx "CONFIG_$sym=y" .config || { echo "CONFIG_$sym did not take (applet $a)" >&2; exit 1; }
done
# zig's linker refuses the GNU link-map options trylink adds (diagnostic output only): blank them.
if grep -q 'echo "-Wl,--warn-common -Wl,-Map,$EXE.map -Wl,--verbose"' scripts/trylink; then
  sed -i 's/echo "-Wl,--warn-common -Wl,-Map,$EXE.map -Wl,--verbose"/echo ""/' scripts/trylink
fi
# busybox strips its link with the host's strip, which cannot read a cross-built binary: the
# cross build takes the unstripped link (the same code; larger).
target=busybox
case $kind in ship-aarch64) target=busybox_unstripped ;; esac
make -s -j"${JOBS:-13}" HOSTCC="${HOSTCC:-gcc}" CC="$cc" EXTRA_CFLAGS="" LDFLAGS="-static" $target >"$out/$kind.build.log" 2>&1 || {
  tail -n 40 "$out/$kind.build.log" >&2; exit 1; }
mkdir -p "$out/$kind"
cp $target "$out/$kind/busybox"
sha256sum "$out/$kind/busybox" | sed "s|$out/$kind/busybox|busybox|" >"$out/$kind/busybox.sha256"
echo "built $kind: $(cat "$out/$kind/busybox.sha256")"
