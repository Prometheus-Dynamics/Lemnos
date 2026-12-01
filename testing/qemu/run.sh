#!/usr/bin/env bash
# Builds the module and its checks against a kernel, boots that kernel in QEMU
# with them as the whole image, and fails unless every check passed and the
# kernel reported nothing wrong while they ran.
#
#   KDIR    a built kernel tree (default: this machine's headers)
#   KERNEL  its bootable image (default: this machine's kernel)
#   CC      a compiler that can link static binaries (default: gcc)
#   JOBS    parallel jobs for the module build (default: 2)
#
# With no argument it is the whole run: one guest, every stanza of the guest's init
# (testing/crates/init, STANZAS) in order. That is the run that says a branch is good, and the only
# one a landing uses. The two arguments below are for the work before it:
#
#   run.sh --only <names>      one guest that runs the named stanzas (and the ones they start from):
#                              a failing check looked at alone, or a fail-before on the check a
#                              change is about. Names are separated by commas.
#   run.sh --split <names>...  the whole list of stanzas dealt out over guests that boot side by
#                              side: one guest per argument, and one more with every stanza no
#                              argument names. Every stanza runs, in fewer seconds; what it does not
#                              show is the stanzas one after another in one boot.
set -euo pipefail

mode=whole
groups=()
case "${1:-}" in
  "") ;;
  --only)
    mode=only
    [[ $# -eq 2 && -n "$2" ]] || { echo "usage: run.sh --only <stanza>[,<stanza>...]" >&2; exit 2; }
    groups=("$2")
    ;;
  --split)
    mode=split
    shift
    [[ $# -ge 1 ]] || { echo "usage: run.sh --split <stanza>[,<stanza>...] ..." >&2; exit 2; }
    groups=("$@")
    ;;
  *) echo "usage: run.sh [--only <names> | --split <names>...]" >&2; exit 2 ;;
esac
for group in ${groups[@]+"${groups[@]}"}; do
  # The names go on the kernel command line as one word.
  [[ "$group" =~ ^[a-z0-9,-]+$ ]] || { echo "run.sh: stanza names are lower-case words separated by commas, not '$group'" >&2; exit 2; }
done

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
release="$(uname -r)"
KDIR="${KDIR:-/lib/modules/$release/build}"
KERNEL="${KERNEL:-/boot/vmlinuz-$release}"
CC="${CC:-gcc}"
JOBS="${JOBS:-2}"

# A Rust kernel is built with clang, so every module built against it is too (LLVM=1).
llvm=()
if grep -q '^CONFIG_RUST=y' "$KDIR/.config" 2>/dev/null; then llvm=(LLVM=1); fi

work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

# Copies, so the build leaves nothing in the source tree.
cp -r "$repo/kernel" "$work/kernel"
cp -r "$here/test_block" "$work/test_block"
cp -r "$here/mock_rp1" "$work/mock_rp1"
# The modules built here, by their paths under the work directory.
built_modules() {
  (cd "$work" && ls kernel/lemnos.ko test_block/lemnos_test_*.ko mock_rp1/rp1_pio_mock.ko kernel/rust/lemnos_rs.ko)
}
# LEMNOS_QEMU_MODULES names a directory that keeps the built modules under the hash of everything
# they are built from: every source file copied above, this script, the kernel tree they are built
# against and the compilers. A run whose hash is there takes those modules and builds none: the
# same sources against the same kernel, built before. A changed source file is another hash, and
# is built. The lander sets it. Left unset, every run builds its modules.
kept=""
if [[ -n "${LEMNOS_QEMU_MODULES:-}" ]]; then
  key="$({
    cat "$here/run.sh"
    (cd "$work" && find kernel test_block mock_rp1 -type f -print0 | sort -z | xargs -0 sha256sum)
    realpath "$KDIR"
    cat "$KDIR/.config" "$KDIR/Module.symvers"
    # The kernel build's own stamp, where the tree has one (a distribution's headers may not).
    cat "$KDIR/include/generated/compile.h" "$KDIR/include/generated/utsrelease.h" 2>/dev/null || true
    echo "${llvm[*]-}"
    env | LC_ALL=C sort | grep -E '^(ARCH|CC|CROSS_COMPILE|HOSTCC|KBUILD_[A-Z_]*|KCFLAGS|KRUSTFLAGS|LEMNOS_[A-Z_]*|LLVM|RUSTFLAGS)=' || true
    for tool in clang rustc bindgen gcc; do "$tool" --version 2>&1 || echo "no $tool"; done
  } | sha256sum | cut -c1-32)"
  kept="$LEMNOS_QEMU_MODULES/$key"
fi
if [[ -n "$kept" && -f "$kept/complete" ]]; then
  cp -r "$kept/kernel" "$kept/test_block" "$kept/mock_rp1" "$work/"
  echo "qemu: modules taken from $kept"
else
  make -s -j"$JOBS" -C "$KDIR" ${llvm[@]+"${llvm[@]}"} M="$work/test_block" modules
  # The real PIO driver only exists on one family of boards, so this guest gets a stand-in for it.
  make -s -j"$JOBS" -C "$KDIR" ${llvm[@]+"${llvm[@]}"} M="$work/mock_rp1" LEMNOS_MOCK_RP1=1 modules
  make -s -j"$JOBS" -C "$KDIR" ${llvm[@]+"${llvm[@]}"} M="$work/kernel" CONFIG_RP1_PIO=m \
    LEMNOS_EXTRA_CFLAGS="-I$work/mock_rp1" KBUILD_EXTRA_SYMBOLS="$work/mock_rp1/Module.symvers" modules
  # The Rust half's skeleton (kernel/rust): built beside the C module, loaded by lemnos-init.
  make -s -j"$JOBS" -C "$KDIR" ${llvm[@]+"${llvm[@]}"} M="$work/kernel/rust" modules
  if [[ -n "$kept" ]]; then
    # Written beside its place and moved there whole, so a run never takes half of one.
    part="$kept.$$"
    rm -rf -- "$part"
    mkdir -p "$part"
    built_modules | (cd "$work" && cpio --quiet -pdm "$part")
    touch "$part/complete"
    mv -T "$part" "$kept" 2>/dev/null || rm -rf -- "$part"
    echo "qemu: modules built and kept in $kept"
  fi
fi

root="$work/root"
mkdir -p "$root"/{dev,proc,sys}
# lemnos_board_check is Rust now (CZ-GUEST-2): built by cargo above so it keeps compiling; it runs only on a board.
# Its uAPI header is the kernel's own.
source="$KDIR/source/include/uapi/linux/media/raspberrypi"
[[ -d "$source" ]] || source="$KDIR/include/uapi/linux/media/raspberrypi"
# The real backend, static so the image needs no libraries.
target=x86_64-unknown-linux-musl
# The bounce trace of the link check (its comm core's log and each read and write on the link) is off
# unless asked for: LINK_CHECK_TRACE=1 builds it in. Left out, the check runs as it does in CI.
link_check_features=()
if [[ "${LINK_CHECK_TRACE:-0}" == 1 ]]; then
  link_check_features=(--features lemnos-orion-link-check/trace)
fi
(cd "$repo" && cargo build -q -j"$JOBS" -p lemnos-module-check -p lemnos-gadget-check -p lemnos-unit-check -p lemnosd -p lemnos-stream-compose-check -p lemnos-shm-ring-check -p lemnos-shm-holds-check -p lemnos-shm-bell-check -p lemnos-nand-check -p lemnos-orion-link-check -p lemnos-orion -p lemnos-claim-check -p lemnos-unbind-check -p lemnos-gpio-check -p lemnos-power-check -p lemnos-irq-check -p lemnos-bus-check -p lemnos-board-check -p lemnos-check-main -p lemnos-regjob-check -p lemnos-regjob-isp-check -p lemnos-pio-check -p lemnos-lend-check -p lemnos-lend-raw-check -p lemnos-pisp-be-check -p lemnos-pisp-be-version-check -p lemnos-pisp-fe-check -p lemnos-stream-check -p lemnos-gsdma-check -p lemnos-vip-check -p lemnos-rp1-csi2-check -p lemnos-init --target "$target" ${link_check_features[@]+"${link_check_features[@]}"})
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-module-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-gadget-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-unit-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnosd" "$root/"
# The route-A check runs the real daemon with its boot chain stood in (lemnosd's `testing-boot-roots`
# feature). That daemon is built on its own, after the shipped one is copied above, and goes in as
# /lemnosd-route-a: the feature never reaches /lemnosd.
(cd "$repo" && cargo build -q -j"$JOBS" -p lemnos-route-a-check -p lemnos-way-back --target "$target")
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-way-back" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-route-a-check" "$root/"
(cd "$repo" && cargo build -q -j"$JOBS" -p lemnosd --features testing-boot-roots --target "$target")
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnosd" "$root/lemnosd-route-a"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-stream-compose-check" "$root/"
# The lend check through lemnosd is Rust (CZ-GUEST); init runs it as /lemnos-lend-raw-check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-lend-raw-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-shm-ring-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-shm-holds-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-shm-bell-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-nand-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-orion-link-check" "$root/"
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-orion" "$root/"
# The claim check is Rust (CZ-GUEST); init runs it as /lemnos_claim_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-claim-check" "$root/lemnos_claim_check"
# The unbind check is Rust (CZ-GUEST slice 2); init runs it as /lemnos_unbind_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-unbind-check" "$root/lemnos_unbind_check"
# The GPIO check is Rust (CZ-GUEST-2); init runs it as /lemnos_gpio_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-gpio-check" "$root/lemnos_gpio_check"
# The power check is Rust (CZ-GUEST-2); init runs it as /lemnos_power_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-power-check" "$root/lemnos_power_check"
# The irq check is Rust (CZ-GUEST-2); init runs it as /lemnos_irq_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-irq-check" "$root/lemnos_irq_check"
# The bus check is Rust (CZ-GUEST-2); init runs it as /lemnos_bus_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-bus-check" "$root/lemnos_bus_check"
# The board check is Rust (CZ-GUEST-2). It is built so it keeps compiling; it runs only on a board.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-board-check" "$root/lemnos_board_check"
# The block check is Rust (CZ-GUEST-2); init runs it as /lemnos_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-check-main" "$root/lemnos_check"
# The register-job check is Rust (CZ-GUEST-2); init runs it as /lemnos_regjob_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-regjob-check" "$root/lemnos_regjob_check"
# The register-job check on the ISP is Rust (CZ-GUEST-2); init runs it as /lemnos_regjob_isp_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-regjob-isp-check" "$root/lemnos_regjob_isp_check"
# The PIO check is Rust (CZ-GUEST-2); init runs it as /lemnos_pio_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-pio-check" "$root/lemnos_pio_check"
# The dma-buf lend check is Rust (CZ-GUEST-2); init runs it as /lemnos_lend_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-lend-check" "$root/lemnos_lend_check"
# The PiSP back-end check is Rust (CZ-GUEST-3); init runs it as /lemnos_pisp_be_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-pisp-be-check" "$root/lemnos_pisp_be_check"
# The PiSP back-end version check is Rust (CZ-GUEST-3); init runs it as /lemnos_pisp_be_version_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-pisp-be-version-check" "$root/lemnos_pisp_be_version_check"
# The PiSP front-end check is Rust (CZ-GUEST-3); init runs it as /lemnos_pisp_fe_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-pisp-fe-check" "$root/lemnos_pisp_fe_check"
# The frame stream check is Rust (CZ-GUEST-4); init runs it as /lemnos_stream_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-stream-check" "$root/lemnos_stream_check"
# The graphics DMA check is Rust (CZ-GUEST-4); init runs it as /lemnos_gsdma_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-gsdma-check" "$root/lemnos_gsdma_check"
# The VIP9000 check is Rust (CZ-GUEST-4); init runs it as /lemnos_vip_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-vip-check" "$root/lemnos_vip_check"
# The rp1-csi2 check is Rust (CZ-GUEST-5, the last C check ported); init runs it as /lemnos_rp1_csi2_check.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-rp1-csi2-check" "$root/lemnos_rp1_csi2_check"
# The first process is Rust (CZ-GUEST-3): it runs as the image's init.
cp "${CARGO_TARGET_DIR:-$repo/target}/$target/debug/lemnos-init" "$root/init"
cp "$work/kernel/lemnos.ko" "$work"/test_block/lemnos_test_*.ko "$work/mock_rp1/rp1_pio_mock.ko" "$work/kernel/rust/lemnos_rs.ko" "$root/"
# The kernel's own test modules: from the built tree, or, for this machine's kernel, installed.
# gpio-sim and spidev may be built in instead, and then there's no file to bring.
# Installed modules only fit this machine's kernel, so they're only looked at when that's what boots.
places=("$KDIR/drivers")
if [[ "$KERNEL" == "/boot/vmlinuz-$release" ]]; then places+=("/lib/modules/$release/kernel/drivers"); fi
for module in i2c-stub gpio-sim spidev; do
  found="$(find -L "${places[@]}" -name "$module.ko*" 2>/dev/null | head -1 || true)"
  case "$found" in
    "")
      [[ "$module" == gpio-sim || "$module" == spidev ]] && continue
      echo "qemu: $module not found under $KDIR" >&2
      exit 1
      ;;
    *.zst) zstd -q -d -o "$root/$module.ko" "$found" ;;
    *.xz) xz -d -c "$found" >"$root/$module.ko" ;;
    *) cp "$found" "$root/$module.ko" ;;
  esac
done
# The NAND simulator is a module (testing/qemu/kernel.config): init loads it with its geometry.
nandsim="$(find -L "$KDIR/drivers" -name 'nandsim.ko*' 2>/dev/null | head -1 || true)"
if [[ -z "$nandsim" ]]; then echo "qemu: nandsim not found under $KDIR" >&2; exit 1; fi
case "$nandsim" in
  *.zst) zstd -q -d -o "$root/nandsim.ko" "$nandsim" ;;
  *.xz) xz -d -c "$nandsim" >"$root/nandsim.ko" ;;
  *) cp "$nandsim" "$root/nandsim.ko" ;;
esac
# The guest's programs are static binaries with debug info, many MB each unstripped (lemnosd about 55 MB).
# No check reads their symbols or line tables (they compare output lines), so every one of them is stripped
# here to keep the initramfs within the guest's memory: its root is a tmpfs of half the guest's RAM, and a
# full one fails the guest's first mkdir. The kernel modules (*.ko) keep their symbols: the kernel needs
# them to load. The workspace's debug profile is unchanged.
for guest in "$root"/*; do
  [[ -f "$guest" && "$guest" != *.ko ]] || continue
  if [[ "$(head -c 4 "$guest" | od -An -c | tr -d ' ')" == '177ELF' ]]; then
    strip "$guest"
  fi
done
(cd "$root" && find . -print0 | cpio --quiet --null -o -H newc | gzip -1) >"$work/initramfs"

accel=tcg
if [[ -r /dev/kvm && -w /dev/kvm ]]; then accel=kvm; fi

# The link check's daemon restarts with traffic on the board's network link (step 7): ten times in every
# run, or LINK_CHECK_RESTARTS=N times.
extra=""
if [[ -n "${LINK_CHECK_RESTARTS:-}" ]]; then
  [[ "$LINK_CHECK_RESTARTS" =~ ^[1-9][0-9]*$ ]] || { echo "LINK_CHECK_RESTARTS must be a positive number" >&2; exit 2; }
  extra=" lemnos-qemu.link_restarts=$LINK_CHECK_RESTARTS"
fi
# LINK_CHECK_START_ONLY=1: the link check only starts the daemon and its gadget, for a narrow run of
# the poison stanza (ncm-after-controller), which starts from there.
if [[ "${LINK_CHECK_START_ONLY:-}" == 1 ]]; then extra+=" lemnos-qemu.link_start_only"; fi
# And its kill steps (step 8): all seven in every run, or LINK_CHECK_KILLS=<step>,... (the names in
# testing/crates/orion-link-check/src/daemon.rs, KillAt) or LINK_CHECK_KILLS=none.
if [[ -n "${LINK_CHECK_KILLS:-}" ]]; then
  [[ "$LINK_CHECK_KILLS" =~ ^(none|[A-Za-z]+(,[A-Za-z]+)*)$ ]] || { echo "LINK_CHECK_KILLS must be none or step names separated by commas" >&2; exit 2; }
  extra+=" lemnos-qemu.link_kills=$LINK_CHECK_KILLS"
fi
# The seams of the link check's tail watch (the watch after the held-pair restart in step 7), each
# off unless set, for the runs that show what the watch fails on. A gate run sets none of them.
#   LINK_CHECK_TAIL_SECS=N      the watch runs N s instead of its 90 s.
#   LINK_CHECK_TAIL_STOP=S:MS   a real silence: at second S of the watch the check stops its own
#                               host session's child (SIGSTOP to the pid it started) for MS ms, then
#                               continues it. The watch must fail.
#   LINK_CHECK_CONSOLE_STALL=S:SECS[:N]  a console that backs up: when a guest's console shows the
#                               watch's line for second S (or, with S `restarts`, the line that
#                               the Orion session is up, just before step 7's restarts), this
#                               script stops that guest's console
#                               reader (the cat below, by the pid it recorded, and no other process)
#                               for SECS s, then continues it; with N, N times more it lets the
#                               reader run 0.1 s and stops it again for 3 s (a console that drains
#                               slowly, in bursts, as under load). The guest runs on and its console
#                               writers wait, as they do when the host reads the console slowly
#                               under load (TAIL-CONSOLE-STAMP). The pipe holds 64 KiB first, so a
#                               stall that makes the writers wait lasts past what the guest prints
#                               in that time (about 20 s of the daemon's start trace). With --only
#                               or --split: a whole run's console goes through tee, not this cat.
if [[ -n "${LINK_CHECK_TAIL_SECS:-}" ]]; then
  [[ "$LINK_CHECK_TAIL_SECS" =~ ^[1-9][0-9]*$ ]] || { echo "LINK_CHECK_TAIL_SECS must be a positive number" >&2; exit 2; }
  extra+=" lemnos-qemu.link_tail_secs=$LINK_CHECK_TAIL_SECS"
fi
if [[ -n "${LINK_CHECK_TAIL_STOP:-}" ]]; then
  [[ "$LINK_CHECK_TAIL_STOP" =~ ^[1-9][0-9]*:[1-9][0-9]*$ ]] || { echo "LINK_CHECK_TAIL_STOP must be <second>:<milliseconds>" >&2; exit 2; }
  extra+=" lemnos-qemu.link_tail_stop=$LINK_CHECK_TAIL_STOP"
fi
stall_at=""
stall_for=""
stall_again=0
if [[ -n "${LINK_CHECK_CONSOLE_STALL:-}" ]]; then
  [[ "$LINK_CHECK_CONSOLE_STALL" =~ ^([1-9][0-9]*|restarts):([1-9][0-9]*)(:([1-9][0-9]*))?$ ]] || { echo "LINK_CHECK_CONSOLE_STALL must be <second>:<seconds>[:<times>] or restarts:<seconds>[:<times>]" >&2; exit 2; }
  [[ "$mode" != whole ]] || { echo "LINK_CHECK_CONSOLE_STALL needs --only or --split" >&2; exit 2; }
  stall_at="tail: +${BASH_REMATCH[1]} s:"
  [[ "${BASH_REMATCH[1]}" != restarts ]] || stall_at="ok   an Orion session over the link is up"
  stall_for="${BASH_REMATCH[2]}"
  stall_again="${BASH_REMATCH[4]:-0}"
fi

# boot [<word for the kernel command line>]: one guest, its console on standard output.
boot() {
  timeout 600 qemu-system-x86_64 -accel "$accel" -cpu max -smp 2 -m 768 -nographic -no-reboot \
    -kernel "$KERNEL" -initrd "$work/initramfs" \
    -append "console=ttyS0 panic=-1 oops=panic cma=64M loglevel=4 memmap=64K\$0x20000000 lemnos.serial=0123456789abcdef${1:+ $1}$extra"
}

# verdict <console log> <QEMU's status> <what the guest was asked for>: fails unless the guest's
# checks passed and the kernel reported nothing wrong while they ran.
verdict() {
  local log="$1" status="$2" asked="$3" after
  # Only what happened after the guest started the checks counts.
  after="$(sed -n '/lemnos-qemu: start/,$p' "$log")"
  if [[ $status -ne 0 ]]; then
    echo "qemu: exited with status $status" >&2
    return 1
  fi
  if ! grep -q 'lemnos-qemu: passed' <<<"$after"; then
    echo "qemu: the checks did not pass" >&2
    return 1
  fi
  # The guest says which stanzas it ran when it was not all of them. A whole run with that line is
  # not a whole run, and a selected run without it ran something else than it was asked for.
  if [[ -z "$asked" ]] && grep -q 'lemnos-qemu: only ' <<<"$after"; then
    echo "qemu: the guest ran a selection, and this is the whole run" >&2
    return 1
  fi
  if [[ -n "$asked" ]] && ! grep -q 'lemnos-qemu: only ' <<<"$after"; then
    echo "qemu: the guest did not take its selection ($asked)" >&2
    return 1
  fi
  # dev_warn from the module's test parameters is expected, and says "test_".
  # The kernel's UBI says so on any error it finds (the first-flash check reads what its UBI attaches).
  if grep -E 'BUG:|WARNING:|Oops|possible (circular|recursive) locking|UBSAN|KASAN|Call Trace|UBI error|bad VID header|corrupted' <<<"$after" >&2; then
    echo "qemu: the kernel reported a problem during the checks" >&2
    return 1
  fi
}

if [[ "$mode" == whole ]]; then
  log="$work/console.log"
  status=0
  boot "" | tee "$log" || status=$?
  verdict "$log" "$status" "" || exit 1
  echo "qemu: passed on $accel"
  exit 0
fi

# One guest per group, side by side. A split adds the guest that runs every stanza no group names,
# so between them the guests run the whole list.
words=()
for group in "${groups[@]}"; do words+=("lemnos-qemu.only=$group"); done
if [[ "$mode" == split ]]; then
  all="$(IFS=,; echo "${groups[*]}")"
  words+=("lemnos-qemu.except=$all")
fi
# stall_console: LINK_CHECK_CONSOLE_STALL's stall. Waits (bounded) for the line $stall_at on any
# guest's console, then stops that guest's console reader by its recorded pid for
# $stall_for s and continues it.
stall_console() {
  local n i pid start
  for ((n = 0; n < 6000; n++)); do
    for i in "${!words[@]}"; do
      grep -qF "$stall_at" "$work/console-$i.log" 2>/dev/null || continue
      pid="$(cat "$work/reader-$i.pid" 2>/dev/null || true)"
      [[ "$pid" =~ ^[1-9][0-9]*$ ]] || { echo "qemu: guest $((i + 1))'s console reader has no recorded pid" >&2; return 1; }
      # The reader's start time, so a signal never reaches another process that took its pid
      # after the reader ended (the guest may power off while the stall runs).
      start="$(reader_start "$pid")"
      [[ -n "$start" ]] || { echo "qemu: guest $((i + 1))'s console reader (pid $pid) has ended" >&2; return 1; }
      echo "qemu: LINK_CHECK_CONSOLE_STALL: SIGSTOP to guest $((i + 1))'s console reader (cat, pid $pid) for $stall_for s, then $stall_again times 0.1 s on and 3 s stopped" >&2
      signal_reader STOP "$pid" "$start" || return 0
      sleep "$stall_for"
      for ((n = 0; n < stall_again; n++)); do
        signal_reader CONT "$pid" "$start" || return 0
        sleep 0.1
        signal_reader STOP "$pid" "$start" || return 0
        sleep 3
      done
      signal_reader CONT "$pid" "$start" || return 0
      echo "qemu: LINK_CHECK_CONSOLE_STALL: SIGCONT to pid $pid" >&2
      return 0
    done
    sleep 0.2
  done
  echo "qemu: LINK_CHECK_CONSOLE_STALL: no guest showed the line '$stall_at'" >&2
}
# reader_start <pid>: the process's start time (field 22 of its stat, after the name in parentheses).
reader_start() {
  local stat
  stat="$(cat "/proc/$1/stat" 2>/dev/null)" || return 0
  stat="${stat##*) }"
  read -r -a fields <<<"$stat"
  echo "${fields[19]}"
}
# signal_reader <STOP|CONT> <pid> <start time>: signals the reader only while it is the process
# recorded (the same start time); false once it has ended.
signal_reader() {
  if [[ "$(reader_start "$2")" != "$3" ]]; then
    echo "qemu: LINK_CHECK_CONSOLE_STALL: the console reader (pid $2) has ended; the stall ends" >&2
    return 1
  fi
  kill "-$1" "$2"
}
pids=()
for i in "${!words[@]}"; do
  # The console goes through a pipe, never straight into a file. QEMU writes the guest's serial
  # output from the vCPU, holding its big lock: a write into a file on a busy disk waits there,
  # and the whole guest stands still with it (the orion-link stanza's host session Lost after
  # 15 s of silence while nothing in the guest was stuck; STUCK-CALL-LINK-LOST). A pipe that is full
  # makes QEMU hold the byte and try again, and the guest runs on; only its console writers wait.
  # In a subshell so its pid is waited for below, and pipefail (above) makes QEMU's status its own.
  # The reader records its pid (the exec keeps it) for LINK_CHECK_CONSOLE_STALL.
  (boot "${words[$i]}" 2>&1 </dev/null | { echo "$BASHPID" >"$work/reader-$i.pid"; exec cat >"$work/console-$i.log"; }) &
  pids+=($!)
done
staller=""
if [[ -n "$stall_at" ]]; then stall_console & staller=$!; fi
failed=0
for i in "${!words[@]}"; do
  status=0
  wait "${pids[$i]}" || status=$?
  echo "==> guest $((i + 1)) of ${#words[@]}: ${words[$i]}"
  cat "$work/console-$i.log"
  echo
  verdict "$work/console-$i.log" "$status" "${words[$i]}" || { echo "qemu: guest $((i + 1)) (${words[$i]}) failed" >&2; failed=1; }
done
# Every guest's reader has ended: the staller signals no pid but its own reader's, so it is let go here.
if [[ -n "$staller" ]]; then kill "$staller" 2>/dev/null || true; wait "$staller" 2>/dev/null || true; fi
[[ $failed -eq 0 ]] || exit 1
if [[ "$mode" == only ]]; then
  echo "qemu: passed on $accel, only ${groups[0]}: not the whole run"
else
  echo "qemu: passed on $accel, split over ${#words[@]} guests: every stanza, not in one boot"
fi
