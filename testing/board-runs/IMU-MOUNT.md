# IMU mount on the reference board

Raze #2, 2026-12-12, from the passive still log (Lemnos `bb693309`, the board's own image, the
BMI088 at 200 Hz with the FIFO off, read through `lemnosd` by a client polling every 5 ms). The
board stood on the bench as it is mounted, untouched.

Mean of the first 400 000 samples (the chip's axes):

| | x | y | z |
|---|---|---|---|
| accelerometer, m/s² | 9.7419 | -0.2453 | -1.5831 |
| as a unit vector | 0.9867 | -0.0248 | -0.1603 |
| gyroscope, rad/s | 0.0036 | -0.0047 | 0.0016 |

Gravity is 9.3° off the chip's +x, so the chip's x is the board's up and the chip lies on its
side. The 9.3° is the bench's tilt, mostly toward the chip's -z. The board file's IMU device has
`mount_pitch_deg = -90`, which takes the chip's x to the board's z, so its samples are given in the
board's frame.

The gyroscope's mean is its zero-rate bias as the board sits: 0.21 °/s about the chip's x, which is
up. Summed about up, unlearnt, that is a heading drift of 740 °/h.

## The lens direction, checked

Raze #1, 2026-12-11, read by HeliOS, read-only (image dev.1322, no mount in its board file, nothing
moved). The board lay on its back on the bench, lens up: its camera saw the ceiling. Three reads of
the accelerometer in the chip's axes: (-0.83, +0.44, -9.72) m/s². Gravity is along the chip's -z, so
up, out of the lens, is the chip's -z. `mount_pitch_deg = -90` takes the chip's -z to the board's
+x: the board's x reads +9.72 lens-up, as it should. No `mount_yaw_deg` is needed. This assumes the
chip sits on Raze #1 as on Raze #2, as it does on one board design.

The check this replaces, kept for another board:

Which way the chip's z faces, toward the lens or away from it. The mount puts the chip's -z along
the board's x (out of the lens). To check: stand the board on its back, lens up, and read
`lemnos-ctl watch imu acceleration.x --count 1`, the board's x. With the mount right, it reads about
+9.8 m/s². If it reads -9.8, the mount is `mount_pitch_deg = -90` with `mount_yaw_deg = 180`.
