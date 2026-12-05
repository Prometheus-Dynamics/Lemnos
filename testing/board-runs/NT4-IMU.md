# NT4-IMU board run: the IMU a host daemon publishes over NT4

Status: untested on board under the daemon. The driver has bound to the reference board's NT4
server from a PC on the board's network (below). It has not run inside `lemnosd` on the board, and
the drop-in `packaging/systemd/lemnosd.service.d/nt4.conf` has only been scored by
`scripts/check-packaging.sh`.

## Why the driver exists

On the SystemCore (vendor Linux, `owner = "host"`) the IMU is not a Linux device. The vendor's
`iodaemon` owns it over `/dev/spidev10.0` (root only) and publishes every sample on the system NT4
server at `127.0.0.1:6810` as `/imu/data`, type `struct:IMUData`, 224 bytes, about 500 times a
second. The schema topic `/.schema/struct:IMUData` starts
`double accel[3];double gyro[3];double quat[4];double pitchFlat;...`: the accelerometer is in g
and the gyroscope in deg/s. Port 5810 is the robot program's NT4 server; the IMU is not on it.
There is no IIO device, so `linux-iio-imu` cannot bind there, and the board file shipped on the
board (`/etc/lemnos/systemcore.toml`, 16 devices) had no IMU at all. That is why no gyro was
reported.

The real server writes topic names with escaped slashes (`"\/imu\/data"`) and sends a WebSocket
ping first. Both are in the driver's tests (`tests/support/mod.rs`).

## Run from the PC (2026-12-05, read-only)

The driver, built on the PC, with `server = "172.27.0.1:6810"`, `topic = "/imu/data"`,
`accel_unit = "g"`, `gyro_unit = "deg/s"`, ticked every 10 ms for 300 ticks with the board at
rest:

- bound in 11 ms;
- 299 of 300 ticks served a sample (the first came before any value);
- accel about (0.15, 0.16, 9.9) m/s², gyro within ±0.008 rad/s on each axis;
- `health` Ok throughout.

Nothing was written to the board. The connection was one NT4 subscriber, closed at the end.

The same day, a probe from the PC (Python, read-only) sent NT4 time sync messages (`[-1, 0, 2,
client time]`) every 0.5 s while subscribed to `/imu/data` with `"all": true`. The server answered
each with type 2 and its own time. Its time less the PC's, as sent, stayed within about 40 µs
across six answers (round trips 266 to 370 µs over the network). 1507 samples came in 3 s, about
500 a second. Mapped onto the PC's clock with the smallest answer, every sample's own time was
2.1 to 21 ms before it came: the samples carry the times they were taken, and the driver's
batches use them.

## What to run on the board

Take the board lock for the whole run. Report every package install and restart.

1. Add the device to the board file:

   ```toml
   [[devices]]
   id = "imu"
   driver = "nt4-imu"
   owner = "host"
   config = { server = "127.0.0.1:6810", topic = "/imu/data", accel_unit = "g", gyro_unit = "deg/s" }
   ```

2. Install `nt4.conf` as `/etc/systemd/system/lemnosd.service.d/nt4.conf` (the packaged unit
   allows only `AF_UNIX` and `AF_NETLINK`), then `systemctl daemon-reload` and restart `lemnosd`.
3. `lemnos-ctl list`: expect `imu` Ready with `accelerometer/1` and `gyroscope/1`.
4. Read both at rest: accel near (0, 0, 9.8) m/s² in some order of axes, gyro near 0 rad/s. Turn
   the board by hand about one axis: that gyro axis must move, with the sign of the turn.
5. Read `read_batch_stamped` on the gyroscope every 100 ms for 10 s. Expect about 50 records a
   batch, mode 0 (the sample's own time) from the first batch on, stamps about 2 ms apart (the
   publisher's own times: 1.2 to 2.8 ms from the PC), each stamp before the time the batch was read and within a few ms of it.
6. Restart `iodaemon` (or the system NT4 server) while reading. Expect `health` to say it is
   reconnecting, reads to answer `TIMED_OUT` after `stale_ms`, and the readings back once the
   topic is announced again, without a `lemnosd` restart.
7. Without the drop-in, expect the bind refused with `Address family not supported by protocol`
   in `list`, and the daemon to keep answering.
8. Over Orion, `lemnos.imu.values` must carry the readings for the hardware snapshot.
