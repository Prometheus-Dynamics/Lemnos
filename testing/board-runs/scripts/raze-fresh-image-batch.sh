#!/usr/bin/env bash
# Single-pass host-driven fresh-image verification batch for a Raze CM5 board over orion-run.
#
# Usage:
#   ORION_RUN=/path/to/orion-run \
#     testing/board-runs/scripts/raze-fresh-image-batch.sh orion+tcp://<ip>:9200 [--bins DIR] [--with-reboot]
#
# Runs non-hands board checks in one pass using only POSIX/BusyBox utilities present on the board
# (no awk, seq, findmnt, touch, chmod, curl, or fractional sleep on the board):
#   1. Preflight (kernel, boot_id, cmdline, failed units, governor, lemnos-ctl list/health, ina2xx power)
#   2. GROW (first-boot auto-grow, eMMC/MBR partition geometry, slots info, watchdog cadence)
#   3. DTB-NAME-RUN-A (model, compatible, chosen/bootloader/* and chosen/{os_prefix,overlay_prefix,*})
#   4. SLOT-MACHINE-ID steps 1-5 and 7 (ID1, ro bind, write refusal, slot-init log, identity contract, journal)
#   5. Optional proof-binary checks when --bins DIR holds stripped aarch64 lemnos-throttled and
#      lemnos-stream-replay: throttled read, CZ-MOD-FE-ACK 10 stop cycles, F2f1 concurrent observing
#      reads, F2f2 5x SIGKILL cycles, and cleanup of /tmp/lemnos-check
#   6. Optional SLOT-MACHINE-ID step 6 reboot (--with-reboot) ONLY when ina2xx bus_voltage >= 4.7 V
#
# Leaves the board online, clean (/tmp/lemnos-check removed), with lemnosd active and dma idle.
set -euo pipefail

usage() {
  echo "usage: ORION_RUN=/path/to/orion-run $0 orion+tcp://<ip>:9200 [--bins DIR] [--with-reboot]" >&2
  exit 2
}

[ $# -ge 1 ] || usage
ADDR="$1"
shift

BINS_DIR=""
WITH_REBOOT=0
while [ $# -gt 0 ]; do
  case "$1" in
    --bins)
      [ $# -ge 2 ] || usage
      BINS_DIR="$2"
      shift 2
      ;;
    --with-reboot)
      WITH_REBOOT=1
      shift
      ;;
    *) usage ;;
  esac
done

ORION_RUN="${ORION_RUN:-orion-run}"
command -v "$ORION_RUN" >/dev/null 2>&1 || [ -x "$ORION_RUN" ] || {
  echo "error: ORION_RUN not executable: $ORION_RUN" >&2
  exit 2
}

# Extract board IP from orion+tcp://<ip>:<port>
BOARD_IP="${ADDR#orion+tcp://}"
BOARD_IP="${BOARD_IP%%:*}"

remote() {
  "$ORION_RUN" "$ADDR" root "$1"
}

echo "=== 1. PREFLIGHT, POWER, GROW, DTB-NAME-RUN-A, SLOT-MACHINE-ID (steps 1-5, 7) ==="
PREFLIGHT_OUT="$(remote '
echo "--- PREFLIGHT ---"
uname -a
cat /proc/sys/kernel/random/boot_id
cat /proc/cmdline
systemctl --failed --no-pager 2>&1 || true
cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || true
lemnos-ctl health 2>&1 || true
lemnos-ctl list
echo "--- POWER (ina2xx) ---"
lemnos-ctl read power 2>&1 || true
echo "--- GROW ---"
df -h / /data 2>&1 || true
df -k /data 2>&1 || true
echo "mmcblk0.size=$(cat /sys/block/mmcblk0/size 2>/dev/null || echo missing)"
for p in /sys/block/mmcblk0/mmcblk0p*/size; do
  [ -f "$p" ] && echo "$p=$(cat "$p")"
done
cat /data/board/slots/grow-state 2>/dev/null || echo "grow-state: absent"
hexdump -s 446 -n 66 -C /dev/mmcblk0 2>/dev/null || true
lemnos-ctl call slots info 2>&1 || true
journalctl -b 0 -k --no-pager -o short-monotonic 2>&1 | grep -iE "slot-init|grow|watchdog|machine id|MACHINE-ID|lemnos" | head -60 || true
journalctl -b 0 -u lemnosd --no-pager -o short-monotonic 2>&1 | head -40 || true
echo "--- WATCHDOG ---"
for f in timeout timeleft state identity; do
  [ -f "/sys/class/watchdog/watchdog0/$f" ] && echo "wdt.$f=$(cat "/sys/class/watchdog/watchdog0/$f")"
done
echo "--- DTB-NAME-RUN-A ---"
tr "\0" "\n" < /proc/device-tree/model 2>/dev/null; echo
tr "\0" " " < /proc/device-tree/compatible 2>/dev/null; echo
for f in os_prefix overlay_prefix rpi-boardrev-ext rpi-serial64 rpi-machine-id; do
  [ -f "/proc/device-tree/chosen/$f" ] && echo "chosen/$f:" && hexdump -C "/proc/device-tree/chosen/$f"
done
echo "--- SLOT-MACHINE-ID (steps 1-5, 7) ---"
ID1=$(cat /etc/machine-id)
echo "ID1=$ID1 (len=${#ID1})"
grep "/etc/machine-id" /proc/self/mountinfo || true
( : >> /etc/machine-id ) 2>&1 || echo "write_refused_rc=$?"
lemnos-ctl call identity serial 64 2>&1 || true
lemnos-ctl call identity machine_id 64 2>&1 || true
lemnos-ctl show identity 2>&1 || true
ls -la /var/log/journal/ 2>&1 || true
')"
printf '%s\n' "$PREFLIGHT_OUT"

ID1="$(printf '%s\n' "$PREFLIGHT_OUT" | sed -n 's/^ID1=\([0-9a-f]*\).*/\1/p' | head -n 1)"
BUS_V="$(printf '%s\n' "$PREFLIGHT_OUT" | sed -n 's/^bus_voltage = \([0-9.]*\).*/\1/p' | head -n 1)"
echo "parsed: ID1=${ID1:-unknown} bus_voltage=${BUS_V:-unknown} V"

if [ -n "$BINS_DIR" ]; then
  echo "=== 2. UPLOAD PROOF BINARIES & RUN CZ-MOD-FE-ACK / F2f1 / F2f2 ==="
  python3 - "$ORION_RUN" "$ADDR" "$BOARD_IP" "$BINS_DIR" <<'PY'
import hashlib, os, socket, subprocess, sys, time

orion_run, addr, host_ip, bins_dir = sys.argv[1:5]
subprocess.run([orion_run, addr, "root", "mkdir -p /tmp/lemnos-check"], check=True)

for idx, name in enumerate(["lemnos-throttled", "lemnos-stream-replay"]):
    local = os.path.join(bins_dir, name)
    if not os.path.isfile(local):
        print(f"skip {name}: not in {bins_dir}")
        continue
    raw = f"/tmp/lemnos-check/{name}.raw"
    remote_path = f"/tmp/lemnos-check/{name}"
    port = 19970 + idx
    data = open(local, "rb").read()
    want = hashlib.sha256(data).hexdigest()
    cmd = (
        f"rm -f {raw} {remote_path}; "
        f"systemd-socket-activate -a --inetd -l 0.0.0.0:{port} /bin/sh -c 'cat > {raw}' 2>/dev/null & "
        f"P=$!; "
        f"i=0; while [ $i -lt 15 ]; do "
        f"  if [ -f {raw} ]; then sz=$(wc -c < {raw}); [ \"$sz\" = \"{len(data)}\" ] && break; fi; "
        f"  sleep 1; i=$((i+1)); "
        f"done; "
        f"kill $P 2>/dev/null || true; wait $P 2>/dev/null || true; "
        f"install -m 755 {raw} {remote_path} && rm -f {raw} && sha256sum {remote_path}"
    )
    proc = subprocess.Popen([orion_run, addr, "root", cmd], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    sent = False
    for _ in range(80):
        try:
            with socket.create_connection((host_ip, port), timeout=1.0) as s:
                s.sendall(data)
                s.shutdown(socket.SHUT_WR)
            sent = True
            break
        except OSError:
            time.sleep(0.1)
    out, err = proc.communicate(timeout=25)
    assert sent and want in out, f"upload failed for {name}: sent={sent} out={out} err={err}"
    print(f"uploaded {name} ({len(data)} B) sha256={want[:16]}... OK")
PY

  remote '
DMA=/sys/class/misc/lemnos-rp1-csi2-1f00110000.csi/dma
FEDMA=/sys/class/misc/lemnos-rp1-csi2-1f00110000.csi/fe_dma

if [ -x /tmp/lemnos-check/lemnos-throttled ]; then
  echo "--- THROTTLED ---"
  /tmp/lemnos-check/lemnos-throttled 2>&1 || true
fi

if [ -x /tmp/lemnos-check/lemnos-stream-replay ]; then
  echo "--- CZ-MOD-FE-ACK step 1 + F2f1 concurrent read ---"
  /tmp/lemnos-check/lemnos-stream-replay --seconds 3 > /tmp/lemnos-check/s1.out 2>&1 &
  SPID=$!
  sleep 1
  cat "$DMA"
  lemnos-ctl call cam0-receiver counters 2>&1 || true
  lemnos-ctl call cam0-sensor applied 2>&1 || true
  wait "$SPID"
  cat /tmp/lemnos-check/s1.out
  cat "$DMA"

  echo "--- CZ-MOD-FE-ACK 10 stop cycles ---"
  for i in 1 2 3 4 5 6 7 8 9 10; do
    /tmp/lemnos-check/lemnos-stream-replay --seconds 1 > /tmp/lemnos-check/c.out 2>&1
    rc=$?
    echo "cycle $i: rc=$rc | $(tr "\n" " " < "$DMA") | $(tail -n 1 /tmp/lemnos-check/c.out)"
  done

  echo "--- F2f2 5x SIGKILL cycles ---"
  for i in 1 2 3 4 5; do
    /tmp/lemnos-check/lemnos-stream-replay --seconds 20 > /tmp/lemnos-check/k.out 2>&1 &
    KPID=$!
    sleep 1
    mid_state=$(head -n 1 "$DMA")
    kill -9 "$KPID" 2>/dev/null || true
    wait "$KPID" 2>/dev/null || true
    sleep 1
    after_kill=$(tr "\n" " " < "$DMA")
    /tmp/lemnos-check/lemnos-stream-replay --seconds 1 > /tmp/lemnos-check/r.out 2>&1
    r_rc=$?
    echo "f2f2 cycle $i: pid=$KPID mid=\"$mid_state\" after_kill=\"$after_kill\" fresh_rc=$r_rc ($(tail -n 1 /tmp/lemnos-check/r.out))"
  done
fi

rm -rf /tmp/lemnos-check
echo "--- POST-CAMERA STATE ---"
cat "$DMA"
cat "$FEDMA"
cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || true
systemctl --failed --no-pager 2>&1 || true
lemnos-ctl health 2>&1 || true
'
fi

if [ "$WITH_REBOOT" = 1 ]; then
  echo "=== 3. SLOT-MACHINE-ID STEP 6 (REBOOT PERSISTENCE) ==="
  if [ -z "$BUS_V" ] || ! python3 -c "import sys; sys.exit(0 if float(sys.argv[1]) >= 4.7 else 1)" "$BUS_V"; then
    echo "SKIPPED reboot: ina2xx bus_voltage=${BUS_V:-unknown} V is below 4.7 V safety floor"
    exit 0
  fi
  remote 'lemnos-ctl call reboot reboot' || true
  echo "waiting up to 120 s for board to return..."
  i=0
  while [ "$i" -lt 60 ]; do
    sleep 2
    if remote 'true' >/dev/null 2>&1; then
      break
    fi
    i=$((i + 1))
  done
  remote '
echo "ID2=$(cat /etc/machine-id)"
lemnos-ctl call identity machine_id 64 2>&1 || true
ls -la /var/log/journal/ 2>&1 || true
lemnos-ctl call slots info 2>&1 || true
lemnos-ctl health 2>&1 || true
'
fi
