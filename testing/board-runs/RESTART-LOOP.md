# RESTART-LOOP board run

Status: untested on board. Nothing here has touched a board.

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
