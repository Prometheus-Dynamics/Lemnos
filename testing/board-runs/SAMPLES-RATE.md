# SAMPLES-RATE: the IMU over Orion at its own rate, not the bridge's period

Status: **untested on board.** The check is the SystemCore's IMU over Orion, in the round 12 slot.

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
None yet.
