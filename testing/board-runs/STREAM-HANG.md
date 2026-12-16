# STREAM-HANG: the camera chain started one piece at a time, to name the step a hard hang is in

Status: **untested on board.** Rehearsed on the PC against the stand-in (`offboard-daemon` with
`testing/boards/pisp-camera-chain.toml`, `--pace real`); results below.

Why: a board hangs hard (no lockup report, watchdog reset) while its camera streams through the
receiver and the back end. A step that wedges one block leaves the CPU running (every wait in
the receiver and back-end drivers is bounded, and a wedged block is logged and recovered), so a
silent stop of the whole SoC points at the bus or at power. This run names the step it happens
in, and reads the firmware's throttled word (tag `0x00030046`) before and after each.

## The pieces

- `testing/board-runs/scripts/stream-hang.sh` (busybox `sh`): the steps, each with a start marker
  and an end marker in the marker log, synced to disk before the step runs. A hang leaves its
  step as the last start line with no end line.
- `lemnos-stream-replay` (`testing/crates/camera-proof`): the camera service's path through
  lemnosd. Sensor mode and frame length set, the receiver's own stream (no front end), each frame
  unpacked from RAW10 to 16-bit and sent through the back end with the service's configuration,
  NV12 output 0 at the sensor size and output 1 at 640x400, two config buffers alternated, the
  configuration written by the CPU before each post, one or two jobs in flight.
  Options for reading the outputs with the CPU and changing sensor controls while streaming.
  A refused job is reported with its reason.
- `lemnos-throttled` (`testing/crates/camera-proof`): one read of the throttled word through
  `/dev/vcio`. It asks with 0, so the sticky bits are kept (the kernel's hwmon asks with
  `0xffff`, which clears them).

## Steps

`baseline`, `power-on`, `identify`, `mode`, `pattern`; the main pass at RAW10 60 fps: `receiver`,
`receiver-read`, `be-first` (1 s), `be-two-outputs`, `be-read` (one job in flight, both outputs: the service's
configuration writes both, and a job naming one is refused `bad-config`),
then as the service runs, two jobs in flight (the next frame unpacked, its configuration written
and its job posted while the last runs): `be-two-in-flight`, `controls`, `cpu-load` (a busy loop
per core, this run's PIDs only), with `cpu-only` (every core busy, no camera) and `cpu-receiver`
(every core busy, the receiver streaming) before it; the side pass `raw8-receiver` (receiver
only: the back end refuses 8-bit input).

Every step also writes a `tick` marker every `TICK_S` seconds (2) while it runs, so a reset leaves
the throttled word and the uptime from just before it, and whether user space was still running.

## Running it

Build for aarch64 (`cargo build --release --target aarch64-unknown-linux-gnu -p lemnos-ctl
-p lemnos-camera-proof --bin lemnos-ctl --bin lemnos-stream-replay --bin lemnos-throttled`). On
the board, as root, with the installed lemnosd running and the camera service stopped:

```
mkdir -p /run/stream-hang/bin            # the three tools here, the script beside them
cp <the service's 16720-byte BE configuration> /run/stream-hang/be-config.bin
CAMERA_UNIT=<the service's unit> sh /run/stream-hang/stream-hang.sh
```

The configuration is the camera service's own dump; it is not in this repository. The run takes
the board lock, refuses before anything runs when a tool, the socket or the configuration is
missing or the service is active, and never stops or reconfigures lemnosd. Markers go to
`/data/board/lemnos-stream.log`; each step's output to `/data/board/stream-hang-<utc>/<step>.log`.

## What to report

The marker log, the last step's output, and whether the board reset. The throttled word at the
last start marker against the baseline says whether power moved.

## PC rehearsal

2026-12-01, against `offboard-daemon` with `testing/boards/pisp-camera-chain.toml` changed only in the
back end's streams, to the board's own (`output0` 4 x 1536000, `output1` 4 x 384000), `--pace real`,
`ISP=cam0-be`, `SECONDS_STEP=5`, the service's 16720-byte RAW10 configuration (sha256 `193e92e9…`),
`REQUIRE_ROOT=0`, `CAMERA_UNIT=-`. Every step from `baseline` to `controls` and `raw8-receiver` ended 0;
`be-two-in-flight`: 20 frames, 20 jobs, none dropped. The simulated chips run slower than real
time (3 to 4 frames a second), so a job's time there says nothing about the board's.

What the rehearsal found and changed: a job that leaves output 1 unnamed is refused `bad-config`
(the service's configuration writes both outputs), so there is no output-0-only step; the stand-in
had no `output1` stream at all; the camera service's unit is a setting, not a default. In a PC
rehearsal the `cpu-load` step starts no busy loops: it runs the replay alone.
