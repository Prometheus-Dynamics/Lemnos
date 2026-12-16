# NT4-IMU board run: the IMU a host daemon publishes over NT4

Status: runs under `lemnosd` on the SystemCore (2026-12-05, package dev.1131, `lemnosd` at
`12207369`; then package dev.1134, `lemnosd` at `81c061c1`). Steps 1 to 3, 5 and 8 below ran on the
board. Steps 6 and 7 cannot run there, because the SystemCore's Orion refuses a shell, and they are
covered by tests instead. Only step 4's turn by hand is left. The table at the end says which covers
what.

## Run on the board (2026-12-05, package dev.1131)

The HeliOS coordinator installed the package with the `imu` entry in the board file and HeliOS's
own SystemCore drop-in for `AF_INET`. Over Orion:

- `lemnos.imu` Ready, 17 devices in all;
- accel (0.148, 0.189, 9.902) m/s², gyro within ±0.009 rad/s on each axis, the board at rest;
- the readings carried on `lemnos.imu.values` for the hardware snapshot.
- RED: `read_batch` and `read_batch_stamped` on both contracts were refused `refused (-1): the
  call failed`, by the default size and by 2048, through `lemnos.imu.call`. The host runs a method
  on a host-owned device only when it only reads, and it knew that only from the description's
  items, which name `read` and no batch. Since then a contract marks such a method `#[reads]`
  (both batches are marked), and a refusal names the method and why. The bridge test
  `a_batch_read_on_a_host_owned_device_is_served_through_the_bridge`
  (`service/orion/tests/orion_bridge.rs`) failed with the board's words before the fix. Fixed on
  the board with package dev.1134, below.

## Stamped batches on the board (2026-12-05, package dev.1134)

The HeliOS coordinator installed package dev.1134 (`lemnosd` at `81c061c1`, with the `#[reads]`
fix) and called `read_batch_stamped` through `lemnos.imu.call` over Orion, the board at rest:

- `gyroscope/1` and `accelerometer/1` each answered `Succeeded`, by the default size and by 64
  bytes (two records, exactly);
- every record is 29 bytes, mode 0 (the sample's own time), stamps rising 1.95 to 2.06 ms apart:
  the publisher's 500 a second;
- accel about (0.21, 0.17, 9.868) m/s², gyro within about ±0.009 rad/s on each axis.

The proof tool printed the first 750 bytes of each default batch, so 25 records were decoded from
each; the bytes after them are the start of a 26th record, cut by the print. The run read one batch
from each contract and one 64-byte batch, not batches every 100 ms for 10 s as step 5 says. Whether
each stamp came before the time the batch was read was not checked on the board; the tests below
check it.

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

## The steps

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
   (The values at rest above came from step 8. The turn by hand has not been done.)
5. Read `read_batch_stamped` on the gyroscope every 100 ms for 10 s. Expect about 50 records a
   batch, mode 0 (the sample's own time) from the first batch on, stamps about 2 ms apart (the
   publisher's own times: 1.2 to 2.8 ms from the PC), each stamp before the time the batch was read and within a few ms of it.
6. Restart `iodaemon` (or the system NT4 server) while reading. Expect `health` to say it is
   reconnecting, reads to answer `TIMED_OUT` after `stale_ms`, and the readings back once the
   topic is announced again, without a `lemnosd` restart.
7. Without the drop-in, expect the bind refused as failed (`NOT_PERMITTED`), with a reason in
   `list` that says the process may not open an Internet socket and the service must allow
   `AF_INET`, and the daemon to keep answering.
8. Over Orion, `lemnos.imu.values` must carry the readings for the hardware snapshot.

## What covers each step

| Step | Covered by |
| --- | --- |
| 1. Board file entry | Board, dev.1131. |
| 2. `AF_INET` drop-in | Board, dev.1131 (HeliOS's own SystemCore drop-in; Lemnos's `nt4.conf` is scored by `scripts/check-packaging.sh`). |
| 3. `imu` Ready in the list | Board, dev.1131. Also `service/lemnosd/tests/host_owned_stack.rs`. |
| 4. Readings at rest, turn by hand | At rest: board, dev.1131 (over Orion) and the PC run. The turn: not run. Units and axes: `a_sample_is_served_in_si_units_from_the_fields_the_schema_places`, `another_layout_and_si_units_are_read_as_the_schema_and_config_say` (`drivers/nt4-imu/tests/driver.rs`). |
| 5. Stamped batches | Board, dev.1134 (over Orion, one batch from each contract). The PC run above, and `drivers/nt4-imu/tests/stamps.rs`: `batches_carry_each_samples_own_time`, `stamps_never_go_back_or_ahead_of_when_the_sample_came`, `a_batch_takes_what_fits_and_skips_what_was_overwritten`, `the_quickest_time_sync_answer_sets_the_offset`. |
| 6. The publisher goes away and comes back | `a_publisher_that_goes_away_and_comes_back_is_read_again` (health says reconnecting, reads answer `TIMED_OUT` after `stale_ms`, readings back without a restart) and `a_lost_server_is_reconnected_on_a_capped_backoff` (waits double from 100 ms, capped at 8 s), in `tests/driver.rs`; `a_reconnect_forgets_the_old_offset` in `tests/stamps.rs` (the time sync answers are dropped and the new server's clock is used). |
| 7. `AF_INET` blocked | `a_blocked_internet_socket_refuses_the_bind_and_says_why` (`drivers/nt4-imu/src/lib.rs`): `EAFNOSUPPORT`, the error a unit without `AF_INET` gives, refuses the bind as failed with `NOT_PERMITTED`, and the reason names the cause. That the daemon keeps answering when a bind is refused is `pure_userspace_host_owned_stack_binds_and_absent_imus_refuse_cleanly` (`service/lemnosd/tests/host_owned_stack.rs`). |
| 8. `lemnos.imu.values` over Orion | Board, dev.1131. |
