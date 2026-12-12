# Camera, ISP and NPU drivers not polled for a ringing consumer

Not run on the board after the change. The "before" figures are from the lane log on Raze #1,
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
