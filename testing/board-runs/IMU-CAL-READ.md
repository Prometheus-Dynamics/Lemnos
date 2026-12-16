# IMU-CAL-READ: what a sensor calibration costs a read through the daemon

Status: **measured on Raze #2, 2026-12-09.** The correction is on the device, in the read path of
`bmi088` (accelerometer and gyroscope) and `bmm150`. This run checks that it costs nothing a
client can see.

## Setup

- Raze #2 (serial `a317bcbee5226d57`), slot `helios-raze-2026.1.0-dev.1226-5f2a9ac9`. The image's
  `lemnosd` is Lemnos `2ef77a5e`.
- `imu` is the `bmi088` on the PIO I2C bus at 400 kHz, with `fifo = false`. `magnetometer` is the
  `bmm150` on `i2c-1` at `0x10`.
- `lemnos-read-timing` (`testing/crates/read-timing`) made the reads. For each sensor it made 200
  warm-up reads, then timed 5000 `read` calls one after another on `CLOCK_MONOTONIC`. Each time is
  the whole round trip: client, daemon, driver and bus. It ran three rounds, with the three sensors
  interleaved in each round, as root under `/run/lock/raze-gpu.lock`. Load average was 1.1 to 2.0.
- There were three phases:
  1. The image's `lemnosd`. Its drivers have no `calibration()` and answer `NOT_SUPPORTED`.
  2. `lemnosd` built from this change (service profile, `aarch64-unknown-linux-musl`), on a RAM copy
     of `/etc/lemnos/board.toml`, with no calibration (id 0).
  3. The same build, with all twelve values of `accel_cal_*`, `gyro_cal_*` and `mag_cal_*` in that
     copy's `imu` and `magnetometer` config.
- Phases 2 and 3 ran through a drop-in under `/run/systemd/system/lemnosd.service.d/`. Afterwards
  the drop-in and `/run/lemnos-rt` were removed, and `lemnosd` was restarted on `/usr/bin/lemnosd`
  and `/etc/lemnos/board.toml`. That makes 3 restarts in all. Nothing was written outside `/run`.

## Result

Each range spans the three rounds. Times are in µs.

| Phase | Device, contract | Calibration id | Median | Mean | p99 |
|---|---|---|---|---|---|
| 1 image | imu, accelerometer | not supported | 361.2–366.2 | 469.0–476.4 | 1717–1764 |
| 1 image | imu, gyroscope | not supported | 363.0–365.0 | 470.7–479.7 | 1730–1785 |
| 1 image | magnetometer | not supported | 1184.4–1188.1 | 1309.3–1315.7 | 2419–2485 |
| 2 new, none | imu, accelerometer | `0x00000000` | 360.3–364.0 | 469.6–479.7 | 1742–1798 |
| 2 new, none | imu, gyroscope | `0x00000000` | 361.3–363.0 | 472.6–476.2 | 1776–1836 |
| 2 new, none | magnetometer | `0x00000000` | 1182.3–1188.6 | 1313.9–1319.2 | 2449–2469 |
| 3 new, calibrated | imu, accelerometer | `0xab303452` | 362.4–363.8 | 475.1–478.2 | 1790–1856 |
| 3 new, calibrated | imu, gyroscope | `0xedaa27c3` | 360.8–362.0 | 472.2–474.5 | 1776–1822 |
| 3 new, calibrated | magnetometer | `0x17aab9b4` | 1182.6–1184.6 | 1309.0–1316.7 | 2418–2435 |

In every phase the medians agree to within the spread between rounds: about 5 µs on the imu and
6 µs on the magnetometer. The correction itself is about 5 ns of arithmetic per reading, so the bus
and the round trip hide it.

All three ids were computed again on the PC with FNV-1a over the same twelve values, as 32-bit
floats, offset then matrix, little-endian, and they match:
- accel offset (0.05, −0.03, 0.1);
- gyro offset (0.001, −0.002, 0.0005) with the identity matrix;
- mag offset (2, −1, 3) µT.

## Changes to the board

- 3 restarts of `lemnosd`.
- One drop-in and the files in `/run/lemnos-rt`, both removed.
- No module loads, unbinds, slot changes or reboots.

After the last restart, 24 devices were running `ok`, including `npu@usb:4-1`. `power` was
`degraded` on its low bus voltage, as before the run.
