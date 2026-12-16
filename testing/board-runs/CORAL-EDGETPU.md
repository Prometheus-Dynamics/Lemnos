# CORAL-EDGETPU: the USB Edge TPU accelerator through `coral-loader` and `coral-edgetpu`

Status: **ran on board 2026-12-09** (Raze #2), all four points shown. The register bring-up, the
transfers of a run, read-ahead output, parameters kept on the chip, every failure (a poll past its
deadline, a wrong event, the chip's fatal status, the device leaving) and the safe state on release
are also covered by unit tests over a stand-in for the device.

## What the check runs

`lemnos-coral-check run FIRMWARE MODEL IMAGE LABELS [RUNS]` (`testing/crates/coral-check`), on the
board, as a user that can open the device's usbfs node. It uses the drivers' own code over usbfs,
with no daemon in between: `coral-loader` takes the boot ROM through its firmware load, then
`coral-edgetpu` is bound to the runtime device, the model is framed for `npu/1` and loaded, its
input and output slots are attached (the framing is `drivers/coral-edgetpu-frame`, the library
callers use), and one job per run goes on the stream. Each run's
completion, output and time are printed, and the top five labels of the first.

The files, and where each comes from:

| File | Source | sha256 |
|---|---|---|
| `apex_latest_single_ep.bin` (10 783 bytes) | google-coral/libedgetpu, `driver/usb/` | `3b07311b174b81fd14fd2c887f40d646c0ebf2f140cc5ee5cf8befa0f3e3dc7f` |
| `mobilenet_v1_1.0_224_quant_edgetpu.tflite` | google-coral/test_data `104342d2` | `c1c8272e…` |
| `grace_hopper.bmp` | google-coral/test_data `104342d2` | `c43444bf…` |
| `imagenet_labels.txt` | google-coral/test_data `104342d2` | `b8aaeb56…` |

None of them is in this repository. They go to the board's RAM-backed `/tmp` for the run and are
removed after it.

## The framing, on the PC

`lemnos-coral-check frame mobilenet_v1_1.0_224_quant_edgetpu.tflite` (2026-12-09):

```text
program 4697392 bytes: slots 2, chunks 2, relocations 8, cache steps 3, steps 4, body 4697072, scratch 0, token 0x357d74bdc281a492
slot 0: input "input" 150528 bytes [224, 224, 3] zero 128 scale 0.0078125
slot 1: output "MobilenetV1/Predictions/Reshape_1" 1008 bytes [1, 1, 1001] zero 0 scale 0.00390625
cache 0: instructions chunk 0 (7248 bytes)
cache 1: Send { tag: 2, from: Body, offset: 0, bytes: 4464000 }
cache 2: Wait { interrupt: 0 }
run 3: instructions chunk 1 (225824 bytes)
run 4: Send { tag: 1, from: Slot(0), offset: 0, bytes: 150528 }
run 5: Receive { to: Slot(1), offset: 0, bytes: 1008 }
run 6: Wait { interrupt: 0 }
```

The package holds a parameter-caching executable and an execution-only one with the same token,
so the parameters go once, and every run after sends only its instructions and the input.

## What a board has to show

1. The firmware load: the boot ROM (`1a6e:089a`) is found, `coral-loader` ends `Ok`, and the
   runtime device (`18d1:9302`) is on the bus within 10 s. Record its speed.
2. The bring-up: `coral-edgetpu` reaches `Ok`. Record how long it took.
3. The round trip: every completion's frame covers its record (the check reads the record by the
   frame's length, as a client does), every run completes `Done`, every output is the same, and the top label for
   `grace_hopper.bmp` is `military uniform` (class 653). Record the scores and the times: the first
   run sends the parameters, the rest do not, so the first is expected to be the slowest.
4. Afterwards the device is left on the bus in its runtime identity, the chip halted and held in
   reset by the driver's release.

Board steps that change nothing persistent: the firmware load is to the accelerator's RAM, and a
replug returns it to its boot ROM.

## Run on Raze #2, 2026-12-09

The board: Raze #2 (serial `a317bcbee5226d57`), slot `helios-raze-2026.1.0-dev.1223-981e14b3`,
`lemnosd` at Lemnos `6716ee04` (not used: the check drives the device itself). The check binary is
`lemnos-coral-check` at Lemnos `bb15b4d3`, aarch64 musl, sha256 `5106ac6f…`. The accelerator is
on USB port `1-1`. The board has no SSH server; the files went to `/tmp/coral` through the root
shell of the board's Orion node, as `printf` pieces, and their sha256 matched the table above.
Every step ran as root, holding `/run/lock/raze-gpu.lock` (`flock -n` on a descriptor; the board's
BusyBox `flock` has no `-w`).

Before the run the accelerator was in its boot ROM (`1a6e:089a`, 480 Mb/s), no kernel driver bound
to `1-1:1.0`, and `lemnosd` did not list it. `lemnos-coral-check frame` on the board gave the same
program as on the PC.

First run, 10 jobs:

```text
boot ROM 1a6e:089a at UsbDeviceId { bus: 1, address: 2 }, High
coral-loader: Ok after 1218 ms (ended in time: true)
runtime device 18d1:9302 at UsbDeviceId { bus: 1, address: 3 }, High, 302 ms after the load
coral-edgetpu: Ok after 21 ms
loaded program 1: 4697392 bytes
counters: Ok(Counters { jobs: 10, errors: 0 })
   653 0.8867 military uniform
   907 0.0391 Windsor tie
   458 0.0156 bow tie, bow-tie, bowtie
   668 0.0117 mortarboard
   401 0.0039 academic gown, academic robe, judge's robe
10 runs, every output the same: true
run times (ms, post to completion; the first sends the parameters): 112.04 10.43 10.52 10.44 10.42 10.41 10.39 10.48 10.46 10.65
```

Second run, 100 jobs, straight after: the device was still `18d1:9302`, so the check skipped the
firmware load, and the driver opened the chip its own release had halted and held in reset.

```text
No boot ROM on the bus: the firmware is loaded already
runtime device 18d1:9302 at UsbDeviceId { bus: 1, address: 3 }, High, 0 ms after the load
coral-edgetpu: Ok after 20 ms
loaded program 1: 4697392 bytes
counters: Ok(Counters { jobs: 100, errors: 0 })
100 runs, every output the same: true
```

Its first run took 113.00 ms; the other 99 took 10.31 to 11.74 ms (most 10.3 to 10.6).

What this shows, by point:
1. The firmware load ends `Ok` in 1218 ms, and the runtime device is on the bus, at high speed,
   302 ms later.
2. The bring-up takes 20 to 21 ms.
3. Every completion was read by its frame's length and decoded (110 of 110), every run is `Done`
   with no error counted, the outputs are identical, and the top label is `military uniform`
   (class 653) at 0.8867. The first run, which sends the 4 464 000 bytes of parameters, takes
   112 to 113 ms; a run with them cached takes about 10.4 ms.
A third check, run as the load in `MAG-FIELD.md`, did 9000 jobs: `Counters { jobs: 9000, errors: 0 }`,
every output the same, the first in 112.59 ms and the rest about 10.4 ms each.

4. After each check the device is still `18d1:9302` on `1-1`, and the next check opens it from
   there: the release left the chip in a state the open sequence takes back.

## Footprint, for a host smaller than a Linux board

Measured on the PC on 2026-12-09; nothing was built for a microcontroller beyond the framing
library.

- **Firmware** `coral-loader` sends: 10 783 bytes, once per power-up.
- **Code**, release, section sizes of each crate's own objects before the link drops what is not
  used:

  | Crate | Target | `.text` | `.rodata` |
  |---|---|---|---|
  | `coral-edgetpu` | aarch64 | 20 280 | 2 047 |
  | `coral-edgetpu-frame` | aarch64 | 22 708 | 1 036 |
  | `coral-edgetpu-frame` | riscv32imafc, `no_std` | 18 686 | 1 017 |
  | `coral-loader` | aarch64 | 7 684 | 1 415 |

- **Memory beyond the program**: the driver is 5 480 bytes (its session 4 160, the output
  read-ahead 1 040) and holds a 64 KiB staging buffer the stream's bytes pass through. A run
  allocates nothing.
- **A MobileNet v1 1.0 224 run** (`mobilenet_v1_1.0_224_quant_edgetpu.tflite`):
  - the program is 4 697 392 bytes;
  - the driver keeps its 4 697 072-byte body while it is loaded, and a load peaks at 4 697 648
    bytes (one copy; 9 394 592 before this measurement, when it copied twice);
  - the caller's slots are 150 528 bytes of input and 1 008 of output;
  - the 4 464 000 bytes of parameters go to the chip only on a run that finds them not cached;
    every other run sends 225 824 bytes of instructions and the input, and takes the output.

  Total with the program, slots and staging: about 4.9 MB, plus the caller's copy of the program
  until it is loaded.
- **`no_std`**: the framing library is `no_std` with `alloc` now, and builds for
  `riscv32imafc-unknown-none-elf`. The driver uses nothing of `std` in its code; what ties it to a
  Linux host is its manifest (`lemnos-core` and `lemnos-hal` with `std`, not only `alloc`) and its
  `target_os = "linux"` gate. A microcontroller host would also need its USB host stack behind
  `UsbDevice` (control and bulk transfers with timeouts, high speed) and a job stream.
