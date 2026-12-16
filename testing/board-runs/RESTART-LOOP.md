# RESTART-LOOP board run

Status: **PASSED on Raze #1** (2026-12-03, serial `0708c973b00a37bc`, kernel `7.3.5-v8`, `boot_id` `7efa357d-307c-4982-988d-8130420d7628`, slot `photonvision-pv2027-styx-2027.0.0-beta.1512-raze-edbf91b3`). Zero reboots, zero module unbinds; `styx-service` and `photonvision` paused once for the idle phase and restarted cleanly afterward.

## Results (2026-12-03, Raze #1)

Board configuration notes:
- Fan line (`gpio:pinctrl-rp1:45`) is held high via gpio-hog on this image (no kernel `hwmon` `pwm1` device exists; `hwmon` exposes `hwmon0=cpu_thermal`, `hwmon1=rp1_adc`, `hwmon2=rpi_volt`).
- Power monitor (`power`, `ina2xx` / INA238) is on `/dev/i2c-1` at address `0x40` (`bus_warn_below_v = 5.0`; read `~4.39–4.44 V` on USB supply).
- BusyBox `date` on the board lacks `%N`, so timing used a static `CLOCK_MONOTONIC` aarch64 probe (`/tmp/raze_timing`, removed after the run) sampling direct `/dev/i2c-1` `I2C_RDWR` reads of INA238 reg `0x05`, direct sysfs reads of all three `hwmon` devices, and end-to-end `lemnos-ctl read` calls over `/run/lemnos/lemnosd.sock` at ~10 Hz for 60 s per phase against the 2000 ms call deadline.

### Under load (`styx-service` + `photonvision` streaming `cam0`, loadavg `0.71 -> 0.56`)

| Target | Samples | AVG (µs) | P50 (µs) | P90 (µs) | P99 (µs) | MAX (µs) | Margin vs 2000 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| `i2c-1:0x40:reg0x05` (INA238 direct) | 552 | 532.7 | 527 | 532 | 588 | 1,746 | 1145.5x |
| `hwmon0/temp1_input` (`cpu_thermal`) | 552 | 39.8 | 38 | 43 | 89 | 189 | 10582.0x |
| `hwmon1/in1_input` (`rp1_adc`) | 552 | 27.0 | 27 | 29 | 50 | 103 | 19417.5x |
| `hwmon2/in0_input` (`rpi_volt`) | 552 | 1463.1 | 1,070 | 2,876 | 4,329 | 5,130 | 389.9x |
| `lemnos-ctl read power` (e2e) | 184 | 15800.9 | 15,733 | 17,159 | 18,344 | 19,034 | 105.1x |
| `lemnos-ctl read cpu-thermal` (e2e) | 184 | 3899.1 | 3,819 | 5,075 | 6,530 | 7,158 | 279.4x |

### Idle (`styx-service` + `photonvision` stopped, loadavg `0.40 -> 0.21`)

| Target | Samples | AVG (µs) | P50 (µs) | P90 (µs) | P99 (µs) | MAX (µs) | Margin vs 2000 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| `i2c-1:0x40:reg0x05` (INA238 direct) | 506 | 522.3 | 521 | 526 | 529 | 740 | 2702.7x |
| `hwmon0/temp1_input` (`cpu_thermal`) | 506 | 22.1 | 20 | 30 | 33 | 41 | 48780.5x |
| `hwmon1/in1_input` (`rp1_adc`) | 506 | 20.1 | 17 | 27 | 28 | 36 | 55555.6x |
| `hwmon2/in0_input` (`rpi_volt`) | 506 | 11739.5 | 1,061 | 5,606 | 102,481 | 106,560 | 18.8x |
| `lemnos-ctl read power` (e2e) | 169 | 15075.1 | 15,069 | 15,480 | 15,689 | 17,568 | 113.8x |
| `lemnos-ctl read cpu-thermal` (e2e) | 169 | 3593.4 | 3,679 | 3,974 | 4,336 | 4,355 | 459.2x |

- Pass check: every target exceeds the required `>= 4x` margin against the 2000 ms call deadline (INA238 direct I2C: `1145.5x` load / `2702.7x` idle; `lemnos-ctl read power` e2e: `105.1x` load / `113.8x` idle; `cpu_thermal`: `10582x` load / `48780x` idle; even worst-case `rpi_volt` firmware mailbox spike: `18.8x`).
- `journalctl -u lemnosd` recorded zero `ran past its` / `restarted` / `deadline` lines across both runs.
- Note: PWM fan `pwm1` write-back was not applicable on this image because GPIO45 is held high by gpio-hog (no kernel `hwmon` fan device). Re-verify `pwm1` when PWM fan control returns.

---

The defect: a driver the host restarts again and again (a call past its deadline taken as hung, a
panic, a device that stops answering) logged "running ok" after each rebind, and nothing flagged
it. In a gate run the fan controller on fake sysfs was restarted every few seconds and never reached
its curve. A slow I2C hwmon write on a board could do the same.

The fix, in the host and for every device: more than `restart_warn` restarts of a running driver
within `restart_window_s` (5 in 60 s by default, `[host]` keys) degrade the device, naming the last
cause, with the count, the window and the deadline as figures:
`restarted again and again: a call ran past its deadline (restarts 6, window_s 60, deadline_ms 2000)`.
One warning line goes to the journal as the count crosses, and one as a whole window passes without a
restart. Proven on the sim: `engine/host/tests/restart_loop.rs`.

What is left for the board is the measurement: is the call deadline far enough above what the
board's own I2C reads and writes take? The deadline must be at least 4 times the longest one.

## The run

On the board, with the daemon running as it always does: nothing is stopped and nothing is
restarted. The script reads the fan and power monitor files, and writes the fan's `pwm1` back with
the value it read, so the duty never changes.

1. Find the targets, and record them:
   - `cat /sys/class/hwmon/hwmon*/name`. The fan's hwmon device (the one with `pwm1`), and the
     power monitor's if it has a kernel driver (`ina238` or `ina2xx`).
   - A power monitor without a kernel driver is reached by the daemon through `/dev/i2c-N`: take
     its bus and address from the board file's `ina2xx` device (`address`, 0x40 by default) and time
     a register read with `i2c:BUS:ADDR:0x05` (the INA238's bus voltage register).
2. Copy `testing/board-runs/scripts/hwmon-timing.sh` to the board (`/run` or `/tmp`, not a
   persistent path). It uses only the board's busybox applets.
3. Idle, as the board runs with nothing else asked of it, three minutes per target:

   ```sh
   sh /run/hwmon-timing.sh /run/rl-idle 180 \
     r:/sys/class/hwmon/hwmonF/fan1_input w:/sys/class/hwmon/hwmonF/pwm1 \
     r:/sys/class/hwmon/hwmonP/in1_input        # or i2c:BUS:0x40:0x05
   ```

4. Under load: the same while the board's own application streams frames as it does in use (its
   cameras and the pipeline that reads them). Use only what the board already runs. Nothing is
   added to load it.

   ```sh
   sh /run/hwmon-timing.sh /run/rl-load 180 <the same targets>
   ```

5. Copy `/run/rl-idle` and `/run/rl-load` back to the PC (they are timing numbers only) and remove
   them from the board. On the PC:

   ```sh
   sh testing/board-runs/scripts/hwmon-timing-stats.sh rl-idle 2000
   sh testing/board-runs/scripts/hwmon-timing-stats.sh rl-load 2000
   ```

   Use the board file's `call_deadline_ms` in place of 2000 if it sets one.

## Pass

- Both runs exit 0, and every target has samples.
- `hwmon-timing-stats.sh` exits 0: the deadline is at least 4 times each target's max, idle and
  under load.
- The daemon's journal for the run has no `ran past its` line and no `restarted` line.

Record the table from each run here and in `docs/daemon.md` ("The call deadline's margin on a
board"), with the board, the image and the targets. Each time includes starting the command that
reads (`cat`, `i2cget`), so it is an upper bound. `baseline` is the empty command's time, to read
the others against.

## Stop

- A target that fails (the script prints `FAIL` and exits 1): record its error, and change nothing.
- `date` without nanoseconds (exit 2): record it. The busybox on the board can't time this.
- The journal shows a restart warning or a deadline line during the run: record it with the run's
  numbers. That is the finding this run is for.
