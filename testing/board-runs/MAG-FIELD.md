# MAG-FIELD: the field the board itself adds at its magnetometer

Status: **measured on Raze #2, 2026-12-09.** Nothing was built or changed. The rotation capture,
which a hard- and soft-iron fit needs, is not done: no one was there to turn the board.

## Setup

- Raze #2 (serial `a317bcbee5226d57`), slot `helios-raze-2026.1.0-dev.1223-981e14b3`, `lemnosd` at
  Lemnos `6716ee04`. The board lay still on the bench, `apriltag-live` running as usual.
- The `bmm150` on `i2c-1` at `0x10`, at the driver's defaults: regular preset, 10 Hz. The board
  file gives it no settings. `orientation` runs `mode = "6axis"`, so the magnetometer is read but
  not used.
- Each axis was read with `lemnos-ctl watch magnetometer magnetic_field.<axis> --period-ms 25`, as
  root, holding `/run/lock/raze-gpu.lock`. The chip's samples are the changes in the series. Each
  window had about 10 a second: 603 in idle 1's 60 s.
- The image has no fan control: no `pwm-fan` hwmon and no cooling device in sysfs, and Lemnos
  binds no fan. So "fan stopped" could not be set. Instead:
  - load 1: the Coral accelerator on `1-1` running MobileNet inference (`coral-check`, 9000 runs);
  - load 2: four `sha256sum /dev/zero` workers, one per core.
- The power readings are the board's `ina2xx` (`power` device) at the start and middle of each
  window. The temperature is `thermal_zone0` at the start.

## Static field

In µT, mean ± standard deviation of the chip's samples:

| Window | Board | x | y | z | \|B\| |
|---|---|---|---|---|---|
| idle 1 | 39.2 °C, 0.82 A | 59.52 ± 0.55 | −22.87 ± 1.25 | −26.33 ± 0.69 | 68.99 ± 0.62 |
| inference running | 38.6 °C, 0.70–0.74 A | 59.43 ± 0.60 | −23.12 ± 1.24 | −25.93 ± 0.72 | 68.85 ± 0.59 |
| after inference | | 59.35 ± 0.61 | −23.00 ± 1.22 | −26.00 ± 0.75 | 68.77 ± 0.62 |
| idle 2 | 40.8 °C, 0.70–0.80 A | 59.63 ± 0.58 | −22.79 ± 1.25 | −26.54 ± 0.73 | 69.14 ± 0.60 |
| CPU load, first 60 s | 44.7 °C, 1.09–1.10 A | 58.98 ± 0.56 | −24.06 ± 1.18 | −24.99 ± 0.72 | 68.44 ± 0.65 |
| idle 3, after 6 min of CPU load | 54.6 °C, 0.71–0.99 A | 58.95 ± 0.56 | −21.89 ± 1.20 | −28.44 ± 0.78 | 69.03 ± 0.61 |

What this shows:
- |B| reads 69 µT at rest. A rotation capture is what separates the board's offset from the
  Earth's field. These still windows cannot.
- Inference moves the mean by under 0.4 µT, inside the noise.
- The CPU load moves it by (−0.5, −1.2, +1.3) µT, 1.9 µT in all, with the board drawing 0.3 A
  more.
- Six minutes later, at 55 °C and drawing less, it sits (−0.6, +1.0, −2.1) µT, 2.4 µT in all,
  from where it started. So a load term and a heat term both exist, of a few µT, and they do not
  point the same way.

## Varying component

The y axis carries one tone, 3 to 8 times the floor of its spectrum. x and z carry it at
0.15–0.2 µT. The spectrum is a Hann window over the chip's samples, and the floor is the median
bin, 0.05–0.08 µT.

| Window | Tone at 10 Hz | Amplitude on y |
|---|---|---|
| idle 1 | 4.29 Hz | 0.60 µT |
| inference running | 4.07 Hz | 1.00 µT |
| idle 2 | 3.68 Hz | 0.92 µT |
| CPU load | 1.92 Hz | 0.56 µT |
| idle 3, cooling | 2.81 Hz | 0.76 µT |

At 10 Hz this is an alias. The true frequency is a multiple of 10 Hz minus the tone, because the
tone fell as the board heated and rose again as it cooled. Plausible values, cool to hot:
- 5.7 → 8.1 Hz;
- 15.7 → 18.1 Hz;
- 25.7 → 28.1 Hz.

A fan whose speed follows the temperature fits. Which multiple it is needs one capture at a second
data rate, for example `data_rate = 30` on the `bmm150`, for one window. That is a board setting,
not done here.

## Not measured

- The field while the board is turned slowly. This is the rotation capture a hard- and soft-iron
  fit needs. No one could turn the board.
