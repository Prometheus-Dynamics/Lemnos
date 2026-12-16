# Testing

There are four levels of test. Each one reaches something the one before cannot.

| Level | Runs on | Reaches |
|---|---|---|
| The gate | Any Linux PC, and CI | All the Rust code, against simulated and mock hardware |
| The QEMU harness | A PC with QEMU, and CI | The kernel module, in a real kernel |
| The bench | A PC (dry run) or the reference board | The whole daemon, measured |
| A board run | A board | Real hardware. Nothing else does |

## The gate

A change lands when `scripts/gate.sh` passes. CI runs exactly that script.

```sh needs:the-gate-itself
scripts/gate.sh
```

Before a push, `scripts/prepush.sh [CRATE...]` runs the gate's cheap part (`GATE_PART=cheap`: every step the gate
marks `cheap`, the ones that take seconds), then the lint and the tests of the change's crates with a temporary
directory that must be empty afterwards. The change's crates are not chosen by hand: `scripts/prepush-crates.py`
takes every package with a changed file (committed or not, against the merge base with `PREPUSH_BASE`, default
`origin/dev`) and every package that depends on one of those, by any kind of dependency, so a crate whose tests use
a changed one through a dev-dependency is in. A change to the workspace's build files (the root `Cargo.toml`,
`Cargo.lock`, the toolchain file, `.cargo/`) takes every package. Crates named are added. A step the gate adds with `cheap` is in it. What it leaves is what needs the whole gate.
`JOBS` caps every parallel build it starts (the BusyBox builds and cargo); unset, it is half the CPUs the script
may run on, at least 1.

```sh needs:the-gate-itself
scripts/prepush.sh lemnos-orion
```

What it runs, in order:

1. `cargo metadata --locked`: `Cargo.lock` matches the manifests (docs/building.md, "The lock file").
2. `cargo fmt --all --check`.
3. `cargo clippy --workspace --all-targets -- -D warnings`.
4. The workspace tests. With `cargo-nextest` installed they run as `cargo nextest run --workspace` (every test in
   its own process, on two thirds of the cores, since the gate's other lanes build beside them) and then
   `cargo test --workspace --doc`; without it, or with `GATE_TESTS=cargo`, as `cargo test --workspace`. The tests
   are the same either way. `GATE_TEST_JOBS` sets how many run at once. Tests may therefore run as separate
   processes side by side: a test that builds or writes a shared file takes a file lock, not a lock in its own
   process.
5. `cargo check` of the `no_std` crates for three targets: a Cortex-M, a RISC-V microcontroller and
   32-bit ARM Linux.
6. A few feature combinations: the measurement counters, the client on tokio, the C API as a shared
   library.
7. `scripts/check-boundaries.sh`: the layering rules.
8. `scripts/check-docs.py`: the commands and links in these documents, the driver list and the
   board-run list.

The last two also run on their own:

```sh
scripts/check-boundaries.sh
scripts/check-docs.py --list
```

### Pinned sources and the network

No gate step needs an upstream host. The release tarballs the gate builds from or runs (BusyBox 1.37.0 and 1.38.0,
dtc 1.7.2, ShellCheck v0.11.0, U-Boot v2026.10) are listed with their sha256 in `testing/pins/pins.txt`, and every
script that needs one gets it through `scripts/pin-fetch.sh`. Its sources, in order: the file already in place,
`LEMNOS_PINS_DIR` (a cache of the tarballs), the copy vendored in `testing/pins/` (each one under about 5 MB, the
upstream release byte for byte), and the upstream URL last. Every copy is checked against the sha256, wherever it came
from. With `LEMNOS_OFFLINE=1` the last source is never tried: a tarball no cache holds is refused, naming its path.
An upstream fetch that fails is reported as an infrastructure failure, never as a check's result. `testing/pins/check.sh`
(the gate's `pins` step) checks the list against the scripts' own pins and the vendored copies against the list, and
runs those cases. The gate-lanes packaging case runs offline everywhere.

On CI (`.github/workflows/next.yml`) each tarball has an actions cache of its own, keyed by its sha256. The pins step
fills a cold one and is the only step that may reach an upstream host. The `Crates` step does the same for cargo's
crates (`cargo fetch --locked`), and dtmerge is cached on its pinned commit. The gate and every step after the pins
step run with `LEMNOS_OFFLINE=1`, and the gate also runs with `CARGO_NET_OFFLINE`.

The floor: a cold cache needs its upstream host once, in the step that fills it. That is source.denx.de for U-Boot
(35 MB, not vendored), github.com for the aarch64 ShellCheck (6.8 MB, not vendored; CI does not use it), crates.io and
github.com for cargo's crates and the Orion git dependency, and github.com for dtmerge's source. The vendored tarballs
need nothing. Outside the gate, and not vendored: rustup (the toolchain), apt (the packages CI installs), pip (the
ziglang wheel), and cargo's registry. A local gate reaches the network only for a tarball none of its sources holds.
It does not set `LEMNOS_OFFLINE` itself.

One known upstream fetch is left: `testing/qemu/build-kernel.sh` (the QEMU guest kernel, `next-kernel.yml` and the
lander's kernel builds) still fetches its tarball from cdn.kernel.org on a kernel-cache miss. It is not in the Next
gate, and the lander supplies the tarball from its own cache. Moving it to `scripts/pin-fetch.sh` changes the script
and so both kernel cache keys, which forces a full kernel rebuild on CI and on the lander once. It is folded in with
the next change that moves those keys anyway.

### How the Rust tests reach hardware they do not have

- **The simulated board** (`backends/sim`): buses whose chips are register files a test fills in,
  a clock that moves only when the test moves it, and scripted faults. Chip drivers are tested on
  it.
- **Mocks** (`lemnos-hal`, feature `mock`): one in-memory double for each hardware trait.
- **Played-back kernel nodes**: a block driver talks to its node through a small trait, and its
  tests put a model of the kernel behind it. Tests never open a real device node on the machine
  they run on. The few that can are off unless `LEMNOS_TEST_DEVICES=1` is set.
- **The counting allocator** (`lemnos-measure`): a test wraps a steady-state loop and fails if it
  allocated. Calls, values, frames and jobs must allocate nothing.
- **Test vectors**: the frames in [the protocol specification](wire.md#test-vectors) are checked
  against the code in both directions.
- **Planted violations** (`testing/boundary/`): one small tree per layering rule, each breaking it.
  The boundary check must fail on every one.

Two tests run on a real dma-heap when told where one is, and are skipped otherwise:

```sh needs:a-dma-heap-this-account-may-open
LEMNOS_TEST_DMA_HEAP=/dev/dma_heap/system cargo test -p lemnosd --test stream_dma --test stream_fill
```

The camera chain tests (`lemnos-camera-proof`) take the stream buffers the host gives: dma-bufs from
its `system` dma-heap when it has a usable one, sealed memfds when it doesn't. The two hosts run
different paths, and each run says which in its output. With dma-bufs the front end's frames are
lent to the back end. With memfds the kernel refuses to lend them, so the proof copies each frame
through the back end's `input` stream instead, and checks the refusal of one lent job on a memfd
(`bad-config`). `LEMNOS_TEST_NO_DMA_HEAP=1` makes the host look as if it has no usable heap, so a
dma-heap machine runs the memfd path, as a CI runner without a heap does. Nothing else changes.

### The camera simulator

`testing/crates/camera-sim` runs the camera chain on this machine: the real service, sensor and PiSP
drivers over simulated buses, a receiver stand-in, and the PiSP blocks. It has two ways in.

- **An instance** (`lemnos_camera_sim::Sim`, in process): `Sim::builder()` starts the service on a
  socket in a temporary directory, over the sensor, power switch and receiver of the reference board.
  Its state is its own: two instances in one test process share no clock, sensor bus, sensor-start
  queue, switches or frame log. A driver finds its instance by the board's name, which the builder
  makes unique; that name lookup is the only process-wide thing, and it holds no instance state.
  With `SimBuilder::pisp()` the instance has the front end and back end too, on blocks of its own:
  the driver's simulated-block hook is installed once per process and puts each block on the chain of
  the board its driver was bound on, by the board's name. Each synthetic camera gets its own front end
  (`camN-fe`), with its own sensor schedule, and `cam0-fe` links the back end (`cam0-isp`). Each
  front-end job computes `RawStatistics` (32x32 AWB sums/counts, 1024-bin AGC histogram and 512 row
  sums, 8x8 CDAF focus FOMs, and saturating `FE_ENABLE_BLC` subtraction) from the rendered 16-bit
  Bayer frame so statistics follow exposure x gain in the hardware layout. With
  `SimBuilder::shared_back_end()` every camera's front end links it, and the back end lends from each
  (source N is `camN-fe`); more than 4 is refused at bind with that cause, as on a board. A paused
  camera (`sim.camera/1` `pause`) sends its front end nothing: a queued job stays queued and makes no
  frame.
  With `SimBuilder::k230isp()` or `SimBuilder::rkisp(generation)` the instance runs the real
  `k230isp` or `rkisp` driver as `cam0-isp` over a per-instance simulated hardware block (installed
  once per process via each driver's `sim-hardware` hook, routed by board name). With
  `Memory::Memfd` (the default) its streams use shared memory; with `Memory::DmaHeap` they use
  `memory = "dma-buf"` from the host's system dma-heap. Committed jobs are read back per instance via
  `Sim::k230_jobs()` and `Sim::rkisp_jobs()`.
  With `SimBuilder::scaler()` and `SimBuilder::codec()` the instance adds a simulated
  `image.scaler/1` (`scaler0`, `scale` job stream, 7 formats GREY/RG24/BG24/BGRA/NV12/NV21/YU12,
  Area and Bilinear filters) and a simulated `codec.block/1` (`codec`, `"v4l2-stateless"`, `jobs`
  job stream, per-instance `Sim::codec_jobs()` and race/refusal switches), both honoring
  `Memory::Memfd` and `Memory::DmaHeap`.
- **The process's own chain** (the crate's root functions and `offboard-daemon`): one per process,
  with the PiSP blocks. The chain proof uses it.

The frames come in three paces. **Real** frames fall on the sensor's frame period, which is its frame
length times its line time from its registers (`(vts - 1) x hts + global` clocks at 96 MHz for the
reference board's mode, 33 336 333 ns). Each frame is stamped with its grid time: one period after the
sensor starts streaming, then each period, on the host's `CLOCK_MONOTONIC` or on a clock the test
injects. A frame that falls due with no buffer free is dropped and counted; nothing waits for a
consumer, and nothing is queued past the ring. **Lock-step** frames are made one per grant: `Consumer::next`
grants one frame and waits for it, and a control posted for frame `k` (exposure, gain) lands on exactly
frame `k`. A control for a granted frame is refused as late, and an out-of-range value is refused by value.
**Event-driven** (the daemon's default, `offboard-daemon --pace lockstep`) is what the chain proof runs
on: the sim clock moves with the sensor's starts, and a frame is made when a buffer is free.

The scenes are a static ramp with bands every eight rows (lock-step frames: their mean is the black
level 64 plus 400 times the exposure and gain relative to the reference, within rounding), a replay of
given frames (`frames[n % len]`), and paced frames whose bytes are a function of their identity.

The instance's switches: a sensor fault (failed, or gone and spent once seen), the receiver's next
starts refused with `IO`, a silent receiver (no frames, no fault, its first unmade frame recorded), a
receiver gone for good (`Health::Gone`, which under `auto_off_after` ends its stream), and a consumer
fault (ended on the next tick). The table of which test pins which claim is in
`testing/crates/camera-sim/README.md`.

**The synthetic sensor** (`lemnos_camera_sim::synth`). `SimBuilder::synth(SynthSensor)` puts a
synthetic camera on the instance in place of the register sensor and its power switch: a
`synth-sensor` device (`cam0-sensor`, then `cam1-sensor`, ...) linked to its own receiver
(`camN-receiver`), both named by the board's `camera` setting. Its modes, delays, colour response
and scene are data the test sets. The defaults are four modes, delays of 2 / 1 / 2 frames (exposure,
analogue gain, frame length; a delay of 0 is refused), sensitivities R 0.9, G 1.0, B 0.8, and the
pattern scene. The four modes are 320 x 40 at 120 fps, 640 x 40 at 60 and 320 x 40 at 240 (line time
9.1 µs), and 320 x 40 at 259.787 fps (1000 lines of 3.849307 µs).

The driver serves `camera.sensor/1` with the board sensors' rules:
- Exposure is in sixteenths of a line: at least 16, at most the frame length less 25 lines.
- Analogue gain codes run 16 to 255, with 16 for 1x. There is no digital gain.
- Frame length runs from the whole line count nearest the mode's top rate up to 52 000 lines.
- Values outside these limits are clamped, with the `CLAMP_*` bits set.
- Landings are read from the receiver's frame-start count, and `post_values_for` holds posts.

A group written while frame `F` is being made shows on `F + delay`; `set_controls` shows on the next
frame. The period is the frame length in force times the line time.

Each frame is rendered from the codes in force on it, in every pace. The frame is raw10 RGGB, packed
four samples in five bytes, and each row is written straight into its place in the buffer. The code at
a pixel is

```text
clamp(round(64 + light × sensitivity(colour) × 0.5 × (exposure_us / 10000) × (gain_code / 16) × 959), 0, 1023)
```

At 10 ms and 1x, a light of 1.0 at a sensitivity of 1.0 sits halfway between black and full scale.

- **Scenes.** `SynthScene::Flat(light)`, or `Pattern`: a ramp `(x + 0.5) / width` across, times 1.0
  and 0.6 on alternating bands of eight rows.
- **Read-back** (`Sim::synth_frame`, `synth_written`, `synth_writes`). The codes in force on each of
  the last 16 frames, the last code written per lane (landed or not), and the write count.
- **Faults.** `Sim::sensor_fault` makes the driver report `Failed` health on its tick, refuse calls
  with `IO`, and stop its frames, until the fault is cleared. Its stream stays attached. A gone
  fault is reported `Gone` once. The switches are per camera, and the `Sim` methods act on the first
  camera.
- **Settings.** A synthetic camera is also its `synth-sensor` device's settings, so a board file
  alone describes one (the off-board daemon's way). The settings are `camera`, `scene` (`pattern`
  or `flat:<light in thousandths>`), `delays`, `sensitivity` (thousandths) and `modes`
  (`<w>x<h>@<fps in thousandths>`, with `/<line time in ps>` when it is not 9.1 µs). The builder
  writes these settings into the board and makes the camera by reading them back. So both ways read
  the same.
- **Varying lengths.** The receiver setting `vary_bytes` (`SimBuilder::vary_bytes`) makes frame `n`
  carry `height - (n mod 4)` lines, so its bytes differ from the buffer's size three frames in
  four. A reader that takes the buffer's size, not the frame's bytes, is caught.
- **Embedded registers.** `SynthSensor::embedded_registers()` (`embedded = "true"`) sets
  `SensorInfo::embedded_data` to `EmbeddedData::Registers` and adds an `embedded` stream to the
  camera's receiver (`embedded_stream()` returns `"embedded"`). Each non-abandoned frame publishes a
  sequence- and timestamp-matched 32-byte `"LEMB"` `EmbeddedRegisters` record (`decode_embedded`)
  carrying the applied `exposure`, `analogue_gain`, `frame_length`, and `line_time_ps` in force on
  that frame.

**The rendering laws.** A consumer that checks brightness reads the law's number from
`sim.camera/1` `info` and uses that number's formula. A new law takes the next number. A
number's formula never changes.

| Law | Name | Code at a pixel | Black | Span |
|---|---|---|---|---|
| 1 | LEMNOS-BLACK64 | `clamp(round(64 + light × sensitivity × 0.5 × (exposure_us / 10000) × (gain_code / 16) × 959), 0, 1023)` | 64 | 959 |

Worked example: 10 ms at 1x (gain code 16), a light of 1.0 at sensitivity 1.0. LEMNOS-BLACK64
reads 64 + 479.5 = 543.5. A law with no black offset and a span of 1023 (the consumer's own
`light × sens × 0.5 × (exp / 10000) × gain × 1023`) reads 511.5. The difference is the black level
and the narrower span above it. An ISP fed these frames is set to a black level of 64.

**`sim.camera/1`: the switches over the socket** (`contracts/sim-camera`, driver
`camera-sim-control`). Every instance has a `sim-control` device, so a test in another process
drives the switches the way it reaches any device. Only the simulation's builds have the driver.
Camera `n` is `camN`, and a camera the instance lacks is `NOT_FOUND`. Each camera has its own
switches and its own lock-step grants.

| # | Method | What it does |
|---|---|---|
| 1 | `info` | Cameras, pace, clock, memory, the law's number, black, the first camera's sensitivity |
| 2 | `set_pace` | `Lockstep`, `Free` (on demand), `Real`. `BUSY` while a receiver runs |
| 3 | `now` | The instance's clock |
| 4 | `advance_to` | Moves an injected clock. `FAILED_PRECONDITION` on the host's clock |
| 5 | `grant` | Lock-step: grants the camera's next frame, and answers its sequence |
| 6 | `latched` | Waits up to 1000 ms (more is `INVALID_ARGUMENT`: the host's call deadline is 2 s) until a frame has begun, then answers its codes. `TIMED_OUT`: not begun yet, ask again. `NOT_FOUND`: past the last 16 kept, never answerable |
| 7 | `pause` | No frames and no fault. Pausing forgets the last `stalled_from`; resuming keeps it |
| 8 | `stalled_from` | The first frame left unmade since the last pause: the sequence it would have made next. `Free`: the first start taken while paused, which needs a buffer free for it (behind a front end, a queued front-end job), so `None` until a frame is asked for. `Real`: the first frame due after the pause. `Lockstep`: the first grant taken while paused, `None` with no grant. It is kept through a resume, stop or start |
| 9 | `fail_starts` | The receiver's next n starts are `IO` |
| 10 | `receiver_gone` | The receiver reports `Gone` from now on |
| 11 | `sensor_fault` | `None`, `Failed` (health on the tick, `IO`, no frames, stream attached), `Gone` (once, then rebound) |
| 12 | `fault_consumer` | The receiver's next tick ends its consumer |
| 13 | `frame_codes` | The codes in force on one of the last 16 frames |
| 14 | `last_written` | The last code written per lane |
| 15 | `writes` | The sensor driver's write count |
| 16 | `take_log` | The `camera.sensor/1` and `camera.receiver/1` calls in arrival order, as `(camN-sensor` or `camN-receiver, method)` records. The records answered are taken off the log |
| 17 | `hold` | Held (`true`): the receiver makes no frames and reports health `Held`, as one whose consumer holds every buffer, so the host says the stall is the consumer's (`HeldByConsumer`). Let go (`false`): frames go on. `stalled_from` answers the first frame left unmade, as for a pause. In process: `Sim::receiver_held` |

A value set before the stream starts is in force on frame 0, whatever its delay. The tests are in
`testing/crates/camera-sim/tests/control.rs`.

### A consumer's tests: `lemnos-standin`

A program that uses Lemnos tests against a real service with `lemnos-standin`
(`testing/crates/standin`), taken as a dev-dependency at a locked revision. `StandIn::start(devices, sim)`
starts `lemnosd::Service` in-process, with every built-in driver the daemon ships, over a simulated board
the test builds (`SimBoard`: lines, PWM channels, buses, streams). `socket()` is where the test's client
connects. `wait_running` waits for named devices. `restart()` is a lemnosd restart: the same board,
socket and simulated parts, and nothing the service held. `FakeSys` lays out an hwmon fan and thermal
zones for the drivers that read `/sys`. `start_in(dir, ...)` puts the socket in a directory the test made,
next to that tree. What the hardware was told is read back from the simulated parts (`MockLine::level`,
`MockPwm::current`, `FanFiles::pwm1`). A light's colours are read through the service, with `current`.

It is the real service, so it refuses what a board refuses: a claim another client holds is `BUSY`, a line
a board device owns is `bind failed: busy` for any other device the board gives it, and an address the board
file doesn't allow is `NOT_PERMITTED`. `testing/crates/standin/tests/consumer_shapes.rs`
shows each use. The Orion precheck is left out (no Orion in a consumer's test).

### The boundary rules

`scripts/check-boundaries.sh` fails when:

- a crate in `engine/` depends on `contracts/`, `drivers/`, `backends/` or `service/` (except the C
  library on `backends/linux-stream`, the operating system's half of a frame stream, which a client
  program brings);
- a type, module or file in `engine/` or `service/` is named after a kind of hardware;
- `unsafe` appears outside `engine/abi`, `engine/capi`, `engine/measure`, `backends/linux-sys`,
  `drivers/*-sys` and the shared-memory crates in `shm/` that hold it (`sample-time`, `ring`,
  `ring-buffers`, `ring-holds`, `ring-doorbell`, `fdpass`, `measure`), or a crate drops the workspace
  lints that forbid it;
- a product name appears in `engine/` or `service/`, or a home directory or a mount path appears
  anywhere outside `testing/board-runs/`.

### The document check

`scripts/check-docs.py` runs every command block in these documents against the simulated board,
checks that an example shown in a document is the file it names, and checks every relative link.
It also holds [Drivers and contracts](drivers.md) to the code: its driver tables name exactly the
drivers `lemnosd` builds in, each with the contracts it provides; no crate in its library table
has a built-in driver; and no built-in driver's crate documentation says it is not built in. And
it holds [Hardware status](hardware-status.md) to `testing/board-runs/`: every written check is
listed there, and the count it gives is the count of files.
A block marked `slow` runs only with `--slow`. A block marked `needs:` is never run, and the check
lists it with what it needs.

```sh needs:the-document-check-itself
scripts/check-docs.py
scripts/check-docs.py --slow
```

## Fresh worktrees: the seed

A fresh worktree's first gate compiles every dependency. `scripts/seed-target.sh` fills a new
target directory with the third-party build artifacts from a seed instead.

```sh needs:a-seed-directory
LEMNOS_CARGO_SEED_DIR=<seed-dir> scripts/seed-target.sh save <target-dir>
LEMNOS_CARGO_SEED_DIR=<seed-dir> scripts/seed-target.sh load <target-dir>
scripts/seed-target.sh key <target-dir>
```

- `save` runs the workspace's clippy and test builds on `<target-dir>` (it builds only what is
  missing), then writes the seed. `load` fills an empty `<target-dir>/debug` from it. `key` prints
  the key the checkout would use.
- The seed directory has no default: the script writes nowhere unless `LEMNOS_CARGO_SEED_DIR` is
  set. Each seed is one directory named by its key: the hash of `Cargo.lock`, `rustc -vV`,
  `cargo -V`, the profile (`debug`, for dev and test builds) and the host triple. `load` refuses a
  seed whose key does not match, and a target that is not empty.
- A loaded target records its key in `<target-dir>/.lemnos-seed`.
- `save` and `load` hold `flock` on `<seed-dir>/.lock`. Loads share the lock, so worktrees can load
  at once. A save copies into a private directory and holds the lock only for the swap, so a load
  never reads a seed being replaced.
- Copies use `cp --reflink=auto`: a reflink on btrfs and xfs, a plain copy elsewhere.

What a seed holds, and why:

- **Registry and git dependency artifacts only.** A workspace member's artifacts carry the
  checkout's absolute paths (`CARGO_MANIFEST_DIR`, `file!()`, the build script's `OUT_DIR`), so
  cargo would reuse them as fresh while they read another checkout's files. `save` takes an
  artifact only from a unit whose package is registry or git, by the hash in its file names. It
  refuses to write a seed in which a hash also belongs to a path package. `MANIFEST` lists the
  packages seeded, one per line, and none of them is a workspace member.
- **Build-script outputs are re-pointed on load.** cargo replays a build script's `output` into
  rustc, and it names the `OUT_DIR` of the target it was saved from. `load` rewrites that path to
  the new target, keeping each file's mtime.
- **Git dependencies that depend on workspace crates are rebuilt.** A git package that depends on a
  workspace crate (through a `[patch]`) is dirty whenever that crate is rebuilt, and in a fresh
  worktree it always is. The seed still holds its artifacts, and cargo recompiles them. Check which
  crates are rebuilt with `cargo clippy -vv`, which names the dependency that made each unit dirty.

The seed is only useful where the filesystem has reflinks: btrfs and xfs here. On tmpfs
(`/dev/shm`) the copy is a plain one, about 1.5 s for the seed of this lock. Targets need about 15 to
25 GB each; the seed is about 0.7 GB.

## The QEMU harness

The kernel module is tested in a virtual machine. `testing/qemu/run.sh` builds the module, a test
block with nothing behind it, fake blocks for the module's register jobs (a register window of
ordinary memory, simulated interrupts and a counted reset line, one an encoder that finishes each
job and one an ISP that runs continuously) and a stand-in for the RP1 PIO
driver, boots a kernel with them as the
whole image, and runs the guest checks (`testing/crates/*-check`) and `lemnos-module-check`, which drives the real
Linux backend through the module and then through the stock interfaces. It fails unless every
check passed and the kernel reported nothing wrong while they ran.

```sh slow
CC="zig cc -target x86_64-linux-musl" testing/qemu/run.sh
```

It uses this machine's kernel and headers unless `KDIR` and `KERNEL` name another built tree and
its image. `CC` names a compiler that can link static binaries. Left out, it is `gcc`, which needs
the static C library installed; `zig cc` with a musl target needs nothing more. The harness also
needs QEMU, `cpio`, and the Rust target `x86_64-unknown-linux-musl`.

The guest's first process (`testing/crates/init`) runs the checks as a list of stanzas, each one
load of the module with the checks that need it loaded that way, and prints how long each took.
With no argument `run.sh` boots one guest that runs them all in order. That is the whole run, the
one that says a branch is good. Two arguments are for the work before it:

- `testing/qemu/run.sh --only pisp-fe,nand` boots one guest that runs the named stanzas, and the
  ones they start from. It is for a failing check looked at alone, and for showing that a check
  fails without the change it is about. Its last line says it is not the whole run.
- `testing/qemu/run.sh --split orion-link stream gadget,nand` deals the whole list out over guests
  that boot side by side: one per argument, and one more with every stanza no argument names. Every
  stanza runs. What it does not show is the stanzas one after another in one boot.

`LEMNOS_QEMU_MODULES` names a directory that keeps the modules `run.sh` builds, under the hash of
everything they are built from (the module's sources, the harness's, the kernel tree, the
compilers). A run whose hash is there takes them and builds none; a changed source is built. It is
for repeated runs of one tree. Unset, every run builds its modules, and a landing leaves it unset.

CI runs it against a kernel built with lock and memory checking on. That kernel is built by:

```sh needs:a-download-and-a-full-kernel-build
testing/qemu/build-kernel.sh "$TMPDIR/kernel"
```

The first flash on an eMMC runs in an arm64 guest of its own (`testing/flasher/run.sh`): the real lemnosd and the
bridge's stream write an xz disk image to the one whole disk under the eMMC's controller (QEMU's `emmc` on
`sdhci-pci`, with two hardware boot areas, as the reference board's eMMC has), verify it, and check that the boot areas
and every byte after the image are as they were. Its kernel is built from a kernel source tree by
`testing/flasher/build-kernel.sh` (`testing/flasher/kernel.config` on allnoconfig):

```sh needs:an-arm64-guest-kernel
KERNEL=<arm64 Image> testing/flasher/run.sh
```

`testing/bench/module.md` has the module route's software cost against the stock route, measured
in this harness. Those are numbers from a virtual machine with simulated adapters. They say nothing
about a real bus.

## The bench

`testing/bench/bench.sh` measures the whole daemon against a reference set
(`testing/bench/reference.tsv`): sample delivery at 200 Hz, CPU, memory, threads, binary sizes and
more. The design's ["Proof on hardware"](design.md#proof-on-hardware) says what the set is.

A dry run needs no board. It builds the shipped binaries, starts `lemnosd --sim` on the bench board
file, records what a simulation can give, and prints the report:

```sh slow
testing/bench/bench.sh --out "$TMPDIR/bench"
```

A real run goes to the board over ssh and measures the daemon that is already up. It stops, restarts
and masks nothing, and starts no second daemon. Its one board write is a bounded scratch file under
`/data/lemnos-bench`, refused unless half the partition stays free, removed at the end, and checked
by listing `/data` before and after:

```sh needs:the-reference-board
testing/bench/bench.sh --real --board USER@HOST
```

The earlier figures the report prints beside its own come from the `dev` branch's records
(`git show ed43ff3:TODO.md`). Some rows of the reference set still say a measurement has no step in
the harness. The real run has not been done: see [Hardware status](hardware-status.md).

## Board runs

Code written without the hardware is marked **untested on board**, in its crate's documentation
and in a file under `testing/board-runs/`. The file is the check: what the PC tests could not
show, the board-file entry to use, numbered steps with commands, and for each step what counts as
a pass.

A file is named after the change that wrote it. The name is only a label. Find the file for a
crate by searching:

```sh
grep -l 'drivers/bmi088' testing/board-runs/*.md
```

### Doing one

1. **Take the board lock.** One session at a time uses a board. Every command that touches it runs
   under `flock /run/lock/board-gpu.lock`.
2. **Build on a solid-state disk**, for the board:

   ```sh needs:the-board-target-installed
   scripts/service-build.sh -p lemnosd -p lemnos-ctl --target aarch64-unknown-linux-musl
   ```

   Use a glibc target when the run needs driver packages.
3. **Stop whatever else holds the hardware** on the board: an older daemon, a stock driver bound
   to the block. Note what you stopped, and start it again afterwards.
4. **Write the board file** the run's file gives, and check it:

   ```sh needs:a-board
   lemnosd --check --board board.toml
   lemnosd --board board.toml --socket /run/lemnos/lemnosd.sock
   ```

5. **Do the steps in order.** Some are destructive on purpose (arming a watchdog, wedging a
   block) and say so. Those go last.
6. **Record the result in the file**, under its steps: the command output, the timings, and
   anything that did not match. Change its `Status:` line from `untested on board` to what was
   run and when. A step that failed is recorded as failed, with its output.
7. **Report what you changed on the board**: modules loaded, devices unbound, slots changed,
   reboots. All are allowed. None may go unsaid.
8. **Fix the crate's documentation.** When a driver's check passes, its `untested on board` line
   changes to say what ran. Do the same for its row in [Hardware status](hardware-status.md).

Timings are quoted only from the reference board, and always with the board named in the run's
file.

A board run never holds a change back. Code lands marked untested, and the run follows.
