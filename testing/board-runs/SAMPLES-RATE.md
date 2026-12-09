# SAMPLES-RATE: the IMU over Orion at its own rate, not the bridge's period

Status: **ran on board 2026-12-09** (WPILib SystemCore). Steps 2, 3, 4 and 6 pass. Step 5 could
not be shown: another client on the board keeps the IMU subscribed.

## What changed
The bridge read every value it publishes at one period, `LEMNOS_ORION_PERIOD_MS` (250 ms by
default). So the IMU reached Orion four times a second, and HeliOS set the period to 33 ms on Raze
for its sake, which read every other value that fast too.

Now a value whose contract method reads the newest of a series of samples (`#[samples]`:
`accelerometer/1`, `gyroscope/1`, `magnetometer/1` and `orientation/1` `read`) is subscribed below
any read floor. lemnosd reads it at the board's read floor (`[host] read_floor_ms`, 10 ms by
default) and, as the subscription is on change, each new sample goes to the topic once. x, y and z
are one subscription. Every other value keeps the period. On the PC, the bridge test
`a_sample_series_is_published_at_the_devices_rate_and_a_polled_device_at_the_period`
(`service/orion/tests/orion_bridge.rs`) has a 100 Hz fake arrive at about 100 a second with the
period at 250 ms, and a counter stay at the period. Without the change the fake arrived 9 times in
2 s.

On the SystemCore the `nt4-imu` driver takes the newest sample from the vendor's NT4 server every
`period_ms` (10 by default), so `read` has a new sample about every 10 ms: expect about 100 a second
on `lemnos.imu.values`, for each contract.

## Steps
1. Install a package with `lemnosd` and `lemnos-orion` at the round 12 head. Do not set
   `LEMNOS_ORION_PERIOD_MS`: the bridge runs at 250 ms.
2. Over Orion, subscribe to `lemnos.imu.values` for 10 s, the board at rest. Count the distinct
   values of one accelerometer axis and one gyroscope axis. Expect about 1000 each (at least 600).
   A board at rest repeats a value now and then, and a repeat is not sent, so the count can be
   somewhat under 1000.
3. In the same 10 s, subscribe to one value read on demand (a thermal zone or a power reading).
   Expect at most about 42 values: one each 250 ms, plus the refresh.
4. Record, over a 60 s window with step 2's subscription held: lemnosd's and lemnos-orion's CPU %
   and voluntary switches a second, per thread, as READ-FLOOR did. Expect the IMU's lane at about
   100 reads a second for each sampled contract, and nothing else faster than before.
5. Drop the subscription. Expect the IMU's lane to fall back to its tick alone within a second
   (READ-WHEN-WATCHED: an unwatched device is not read).
6. Report to HeliOS whether its 33 ms override on Raze can go: it can once every value it needs
   fast is a sample series.

## Results

Run on 2026-12-09 by the HeliOS session on WPILib SystemCore `e9957f8c880f3c99`:
- packages `systemcore-*` `2026.1.0-dev.1223+981e14b3`, installed with `atlas controller install`;
- `lemnosd` and `lemnos-orion` at Lemnos `6716ee04` (`lemnosd --version`: `2.0.1-dev (6716ee04…)`);
- `LEMNOS_ORION_PERIOD_MS` not overridden: `/etc/lemnos/lemnos-orion.env` sets the default, 250;
- an Orion watch of `lemnos.imu.values` from the PC, with per-thread CPU and voluntary switches read
  from `/proc` over SSH.

**Step 2: pass.** One 72 s window:

| Field | Samples | A second |
|---|---|---|
| 0 | 6944 | 96.4 |
| 1 | 6885 | 95.6 |
| 2 | 6930 | 96.3 |
| 3 | 5889 | 81.8 |
| 4 | 6152 | 85.4 |
| 5 | 5202 | 72.2 |
| 6 | 30 | 0.41 |

That is 720 to 960 values in 10 s for each axis, over the 600 asked. A second board on
`dev.1171`, same Lemnos rev, gave 94.6, 92.7, 94.2, 79.4, 89.4 and 79.1 a second.

**Step 3: pass.** In the same window `lemnos.cpu-thermal.values` field 0 gave 31 values in about
10 s (3.2 a second), field 1 0.44 a second, under the 42 allowed.

**Step 4: pass.** Over 60 s with the IMU watched, as % of one CPU: `lemnosd` 3.52, `lemnos-orion`
1.19. Unwatched for 10 s: 3.11 and 0.87. The busiest threads:

| Thread | CPU % | Switches a second |
|---|---|---|
| `lemnosd-readers` | 1.64 | 511 |
| `lemnosd` (main) | 0.61 | 292 |
| `lemnos-lane-16` (the IMU) | 0.63 | 248 |
| `lemnosd-serve` | 0.45 | 227 |
| `lemnos-orion` | 0.60 | about 200 |
| `lemnosd-events` | 0.38 | about 114 |
| every other lane | | 4 to 13 |

The IMU's lane runs at about 250 a second, near 100 for each sampled contract (accelerometer,
gyroscope, orientation). Nothing else runs faster than on `dev.1171`.

**Step 5: not shown.** 5 s after the watch was dropped, `lemnosd` was at 2.83% and the IMU's lane
still at 268 switches a second; it ran at that rate before the watch too. Another client on the
board holds the IMU subscribed, most likely `helios-api`, which reads it for its `board_fast` topic.
It cannot be stopped without root on the SystemCore, so the fall-back cannot be seen there.

**Step 6: done.** Neither HeliOS's `devices/` nor its `crates/` sets `LEMNOS_ORION_PERIOD_MS` for
the Raze any more: the 33 ms override is already gone.

Also seen in this round: since HeliOS `78f674bb` the SystemCore's board file has
`[host] dma_heaps = []`, and `lemnosd` starts without the warning it gave at every start since
2026-11-04, that `/dev/dma_heap/linux,cma` was not readable and writable by group `lemnos`.
