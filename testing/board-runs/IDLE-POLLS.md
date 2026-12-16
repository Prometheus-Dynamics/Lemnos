# Camera, ISP and NPU drivers not polled for a ringing consumer

Run on the board: the "after" figures are below. The "before" figures are from the lane log on Raze #1,
2026-12-11: image dev.1322 (Lemnos `fc98c2aa`), camera at 120 frames a second through the ISP, the
AprilTag graph at 120 Hz with `lemnos.imu`, `lemnos.orientation` and `imu_fuse`, LEDs off, 70 s
under `LEMNOSD_LANE_LOG`, 165 120 records, none dropped.

| Device | Driver | Ticks in 70 s | Run time, share of one core |
|---|---|---|---|
| cam0-isp | `pisp-be` | 60 074 (858 a second) | 7.35 % |
| cam0-sensor | `ov9782` | 57 563 (822 a second) | 6.52 % |
| cam0-receiver | `rp1-csi2` | 16 778 (240 a second) | 1.83 % |

`pisp-be` looked at its job ring and the module every 1 ms, and `ov9782` at its `values` ring every
1 ms, whether or not anything had been posted. The ISP streams were made with no doorbell.

The change: `pisp-be` and `pisp-fe` give the module an eventfd as their stream's doorbell (it rings
at each finished job) and wait on it (`wait_fd`). While the config stream's consumer rings the job
bell ([`docs/wire.md`](../../docs/wire.md#the-job-bell)), neither driver polls; the state check
every 1 s is the backstop. `ov9782` does not poll a ringing `values` consumer (backstop 1 s; the
receiver watch every 100 ms still runs). `coral-edgetpu` does not poll a ringing `jobs` consumer
(backstop 1 s). A consumer that does not ring is polled every 1 ms as before.

A stream nothing has open is not polled either: the producer reads `jobs_wake` as true with no
consumer attached, and the host kicks the producer when one attaches. On Raze #1 the board file
declared `cam0-sensor`'s `values` stream and nothing opened it (Styx sets exposure by call), so
`ov9782` polled it every 1 ms for no one.

## The check

On a board with the camera chain running through the ISP at 120 frames a second, with a client
built against a `lemnos-client` that has the job bell (8e5c002b or later):

1. Run `lemnosd` with `LEMNOSD_LANE_LOG=/run/lemnos-lane.log` for 60 s under the same load.
2. `scripts/lane-log.py /run/lemnos-lane.log` on a copy.
3. Expect `cam0-isp` ticks near its jobs and finished frames (a few hundred a second at 120 jobs a
   second), not 858; `cam0-sensor` ticks near its posts plus 10 a second, not 822 (10 a second
   with no `values` consumer). Frames stay at 120 a second with none lost.
4. If the ticks stay near 1000 a second for a stream a client has open, that client's streams are
   not ringing: it did not get a job bell for them.
5. Remove the variable and the log, and restart `lemnosd`.

## After

Raze #2, 2026-12-11, run by HeliOS: image dev.1370 (Lemnos `5caf46b7`), apriltag-live on cam0 at
120 frames a second, LEDs off, 70.2 s under `LEMNOSD_LANE_LOG`, 52 648 records, none dropped, frames
at 120 a second throughout. The same board design as the "before" run, with a lighter load: no
`imu_fuse` or `orientation` consumers in the graph (fusion is off by default), and the IMU's FIFO on
at 1000/800 Hz.

| Device | Ticks a second, before → after | Run time, share of one core |
|---|---|---|
| cam0-sensor (`ov9782`) | 822.4 → 6.4 | 6.56 % → 0.25 % |
| cam0-isp (`pisp-be`) | 858.3 → 240.0 (two a frame) | 7.35 % → 7.31 % |
| cam0-receiver (`rp1-csi2`) | 239.7 → 239.9 | 1.83 % → 1.87 % |
| imu (`bmi088`, FIFO) | 0.1 → 29.7 | 5.82 % → 32.05 % |
| all devices | 1922.9 → 519.6 | 32.4 % → 50.0 % |

The ISP's run time is its real work. The IMU's is lane time spent waiting on its I2C bus: a drain
of about 400 bytes at 400 kHz, run p50 7.9 ms, p90 13.7 ms, which is not CPU. `lemnosd`'s CPU from
its cgroup over 30 s was 17.5 % of a core, against 26.4 to 26.7 % on Raze #1 before.

The IMU is alone on its bus, so its drains hold up no other device: the magnetometer and the power
monitor on i2c-1 waited p90 15 and 12 µs for their lane. They held up reads of the IMU itself:
orientation's accelerometer and gyroscope reads waited p90 3.2 to 3.6 ms, at most 23 ms, behind
drains of both dies in one tick. `bmi088` now drains one die a tick (the other is due at once),
so such a read waits for one drain. Not run on the board yet.

