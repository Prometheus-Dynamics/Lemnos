# The Lemnos kernel module

`lemnos.ko` gives one process, through `/dev/lemnos`, what a driver in user space needs from a
platform block: register regions, DMA buffers as dma-bufs, dma-bufs mapped to device addresses, and
interrupts as reads. The interface is `lemnos.h`.

## Requirements

The module is Rust. It builds only against a kernel with `CONFIG_RUST=y`; there is no C fallback.
Its only C is `lemnos_helpers.c`, one-line shims for static inline kernel APIs with no Rust path; the
QEMU fixtures link the same file (`kernel/lemnos_helpers.c`); its shims each make one call
with nothing else. `scripts/check-kernel-helpers.py` holds both to that form and a cap. The headers here
are the uAPI and bindgen input.

- Kernel: 7.3.5 with `CONFIG_RUST=y`, built with clang and `LLVM=1` (`ld.lld` as the linker). KASAN, if
  wanted, needs clang too.
- Toolchain: rustc 1.100.1 with `rust-src` (`rust-toolchain.toml`), bindgen-cli 0.73.2 (the kernel needs
  0.71.1 or later).
- The module build runs bindgen itself: `rs/bindings.h` names the kernel headers the kernel crate's bindings
  leave out (the SPI core) and the module's own uAPI structs. The Kbuild generates
  `lemnos_bindings_generated.rs` from it with the kernel's `BINDGEN` and this directory's C flags, as
  `rust/Makefile` makes the kernel's own, so no layout is written by hand. `rs/bindings.rs` includes it.
- Build: `make -C <kernel build> M=<this directory> LLVM=1 modules`.
- Arch: x86_64 is built and tested in QEMU. arm64 and riscv64 are cross-built (see the PR that states
  it); riscv64 needs clang, and a riscv64 kernel with Rust is a named limit until it is booted on a board.

The node has one opener at a time. Closing it, however the process ended, masks every interrupt and
releases every import.

## Claiming a block

The module has no match table. It binds a device only when `driver_override` names it and one of
the device's compatibles is in the `owned` parameter. It never replaces or patches a stock driver.

```sh needs:root-and-a-board
insmod lemnos.ko owned=vendor,block
echo lemnos > /sys/bus/platform/devices/$DEVICE/driver_override
echo $DEVICE > /sys/bus/platform/drivers/lemnos/bind
```

An override stays set after an unbind, so clear it before reloading the module, or the device binds
as soon as the module loads.

## Parameters

| Parameter | Meaning |
| --- | --- |
| `owned` | Compatibles the module may claim, as comma-separated `vendor,name` pairs. Empty by default: nothing is claimed. |
| `confined` | Compatibles whose DMA their IOMMU really confines. Registers of any other block can't be mapped, unless it is in `unconfined`. Empty by default. |
| `unconfined` | Compatibles whose registers may be mapped though no IOMMU confines their DMA. The driver in user space alone then keeps the block's DMA inside its own memory, so list only a block whose driver points every address register only at memory the module allocated for it, and whose stock driver already gives user space the same access. `LEMNOS_IOC_INFO` reports such a block with `LEMNOS_INFO_MMIO_UNCONFINED`, and the kernel log says so when it binds. Empty by default. |
| `test_irq_inject` | Test only. Enables `LEMNOS_IOC_TEST_IRQ`. |
| `pisp_be` | Compatibles driven as the PiSP back end (`rs/pisp_be.rs`), as comma-separated `vendor,name` pairs. Must also be in `owned`. Empty by default. |
| `test_pb_fake_regs` | Test only. The back end's register window is ordinary memory, for the fake block in QEMU, which finishes each job it is given and raises its interrupt. Its control word (`LPB_FAKE_CTL`, `rs/pisp_be.rs`) holds a job on the block or finishes it without the interrupt, for the wedge checks. |
| `test_stream_source` | Test only. Enables `LEMNOS_STREAM_IOC_TEST_SOURCE`, a source that fills frames through a kernel mapping. |
| `test_pisp_fe` | Test only. Enables the PiSP front end's write log and post-copy overwrite ioctls. |
| `gsdma` | Compatibles driven as the graphics DMA engine (`rs/gsdma.rs`), as comma-separated `vendor,name` pairs. Must also be in `owned`. Empty by default. |
| `test_gsdma_fake_regs` | Test only. The graphics DMA engine's register window is ordinary memory, for the fake engine in QEMU. |
| `test_gsdma_reach` | Test only. Lowers the device address the graphics DMA engine is said to reach, for the reach check in QEMU. |
| `a733_ve` | Compatibles driven as the A733 video engine's encoder through register jobs (`rs/regjob_ve.rs`). Must also be in `owned`. Empty by default. |
| `k230_isp` | Compatibles driven as the K230 ISP through register jobs (`rs/regjob_isp.rs`): its main path's frames, and its configuration and statistics beside them. Must also be in `owned`. Empty by default. |
| `test_rj_fake_regs` | Test only. A register-job block's window is ordinary memory, for the fake blocks in QEMU. |
| `vip9000` | Compatibles driven as the VIP9000 neural accelerator (`rs/vip.rs`), as comma-separated `vendor,name` pairs. Must also be in `owned`. Empty by default. |
| `test_vip_fake_regs` | Test only. The VIP9000's register window is ordinary memory, for the fake block in QEMU. |
| `test_vip_timeout_ms` | Test only. A job's time on the VIP9000 before it is stopped, in ms (5000 when unset), for the hang check in QEMU. |

## Claims

`LEMNOS_IOC_CLAIM` takes a resource by name and returns a file. The claim lasts as long as that file:
a second claim on the name gets `EBUSY`, and closing the file, or the process dying, releases it. The
module doesn't interpret names. At most 4096 claims exist at once.

## Frame streams

`LEMNOS_IOC_STREAM_CREATE` returns a file for one stream of a block, with its pool of frame buffers
named by a dma-buf the module maps and pins for the block. `mmap` it for the ring, the same ring
the socket protocol's streams use (`docs/wire.md`, `lemnos.h`), with the module as its producer. The
consumer reads frames from the pool and posts jobs on the ring; the module publishes frames, marks
them and rings the eventfd given at creation (`poll` on the file also waits). Frame buffers and every
device-address range a job names are checked against what the module holds, with `check_add_overflow`
and a state for each buffer that lives only in the kernel. Anything else ends the stream with an
errno, and only that stream. Closing the file, or unbinding the block, stops the frame path and
releases every dma-buf it held; at most 64 streams exist at once, with up to 16 dma-bufs each
(the pool and 15 registered).

A stream made with `LEMNOS_STREAM_CREATE_BUFFERS` has no pool. It is for frame memory that already
exists as one dma-buf per buffer, which is what `lemnosd` hands a stream's consumer: the block then
writes straight into the memory that consumer reads. `LEMNOS_STREAM_IOC_BUFFER` gives buffer *n* a
dma-buf, pinned and mapped for the block exactly as a pool is, and from then on buffer *n*'s device
address is that dma-buf's start, with only `buffer_bytes` of it reachable. The rules:

- A buffer with no memory is never filled: no frame takes it, and a job naming it is refused.
- Giving a buffer that has memory another dma-buf swaps it: the old one is unpinned, the buffer's
  state and fence stay. That is refused (`EBUSY`) while a job names the buffer or the block is
  filling it, so a block is never left pointed at memory the module has let go of; it is allowed
  while the buffer is free or with the consumer.
- Naming the dma-buf the buffer already has changes nothing and succeeds, which is how the consumer
  checks that buffer *n* is still the memory it thinks it is.
- A dma-buf that is another buffer's or registered, or overlaps one, is refused (`EBUSY`); one
  smaller than a buffer, not contiguous for the block or not aligned for it, `EINVAL`.
- Once a block's DMA could not be seen to stop, no buffer's memory changes (`EIO`), and every pin
  is kept as for a pool. Otherwise the end of the stream unpins every buffer.
- At most 64 buffers. Everything else is the same: the ring, buffer states, jobs (a range may lie
  in the job's own buffer or a registered dma-buf, never in another buffer's), and registration.

A job names a buffer and up to four device-address ranges (`struct lemnos_stream_job`). A range must
lie wholly in that buffer's bytes, or wholly in a dma-buf registered on the stream with
`LEMNOS_STREAM_IOC_REGISTER`, for the full length. The test source (`test_stream_source`, test only)
fills frames from a kernel mapping and writes each range, so the checks are observable from user
space. A block's interrupt path calls the same frame-path functions (`lem_stream_next`,
`lem_stream_complete`).

Refusals and what they mean are listed in `lemnos.h`.

The stream is Rust: `rs/stream_file.rs` (the stream, its file and its ioctls), `rs/stream_ring.rs`
(the frame ring and the readers' holds), `rs/stream_frame.rs` (jobs and buffers), `rs/stream_producer.rs`
(the calls a block makes; the blocks are Rust and call them there),
`rs/stream_region.rs` (dma-bufs on the block, and the lend) and `rs/stream_reader.rs` (a reader's
marks page and the doorbell). The frame path, the ring publish, the lend and its release allocate
nothing.

## The rp1-csi2 receiver

`rs/rp1_csi2.rs` is the camera receiver: the block's D-PHY, CSI-2 host and one DMA channel,
delivering into a frame stream. It's a second platform driver in this module, `lemnos-rp1-csi2`,
bound the same way as a block (`driver_override`, and a compatible in `owned`). It has its own node
for each bound device, `/dev/lemnos-rp1-csi2-<device>`. Several files may open it; each drives one
part of the block (the receiver, or the front end on the same block) by claiming it, one claimant per
part, and observes freely; interface in `lemnos_rp1_csi2.h`. Sensor bring-up is the sensor driver's: nothing here touches a sensor.

`LEMNOS_RP1_CSI2_IOC_START` names the link, the layout and a stream made on this node. There is no
ioctl carrying an address and no access to the registers. The receiver only arms buffers it gets
from `lem_stream_next()`: a device address computed in the stream code from the memory it mapped
(the pool, or the buffer's own dma-buf on a stream made with `LEMNOS_STREAM_CREATE_BUFFERS`), the
end address checked against the buffer with overflow-safe arithmetic, the frame's stride, height and
size checked against the buffer at `START`, and the buffer held as the block's until the frame
completes or the channel is stopped.

Embedded data (`LEMNOS_RP1_CSI2_IOC_EMBEDDED`, after the stream is made and before `START`): the
block's second DMA channel takes CSI-2 data type 0x12 on the image's virtual channel, as the stock
driver's meta node does (`cfe.c`, `csi2.c`), into a stream of its own. Each embedded line is one
buffer, published with the sequence of the frame it came with; a frame with no line publishes
nothing, so the sequence skips it. Nothing is written into a buffer that has been given away: the
channel's address is the next buffer's or zero. Off unless asked for. Untested on the board.

The channel makes no frame start while it has no address, and doesn't count the frame either: a
frame that starts with nothing armed is never seen, by this module or by the stock driver. Arming
happens at start and at each frame start and end; when it finds no buffer free (no consumer yet, or
every buffer held), it tries again 1 ms later from a high-priority work item, so a consumer that
attaches late or gives buffers back late gets frames within a frame or two. At frame end the
channel's line count since the last frame end must equal the frame's height: a short frame (on the
board, the first frame after a quick restart can arrive with frame start and end together and one
line written) is counted as an error and never published.

Stopping is one path, whichever of `STOP`, closing the stream's file, closing this node or unbinding
gets there first. It writes FORCE with the frame-end and frame-start interrupts kept on, zeroes
`ADDR0`, flushes with a read, and waits for confirmation: a channel in a frame waits for its frame
end up to the bound (four frame periods of the layout `START` was given, 250 ms at least), while a
channel already between frames waits a shorter idle window (two frame periods, 20 ms at least,
capped at half the bound) for any racing frame start (which upgrades that channel to the full bound).
Only when every channel is confirmed do the buffers go back. If a frame end never comes, the DMA
can't be shown to have stopped: nothing is released, every pin the stream holds is kept until a late
frame end is seen or reboot, and the receiver refuses `START` until then
(`LEMNOS_RP1_CSI2_INFO_WEDGED`). A frame end seen while the receiver is not streaming counts no frame.

Interrupt status bits are only tested, never trusted as counts or lengths: a frame's bytes on the
ring are what `START` fixed, and a frame the block didn't finish (a frame start with no frame end
before it) is flagged bad and, on a job-driven stream, comes back with 0 bytes.

GPL-2.0-only. The D-PHY bring-up, the channel's registers and the frame start and end accounting
are ported from the stock `rp1_cfe` driver, Copyright (C) 2021-2024 Raspberry Pi Ltd., through the
dev branch's receiver; the notice is kept in the file header. See `drivers/rp1-csi2/` for the driver
that uses this.

## The PiSP back end

A block listed in `pisp_be` is driven by the module: its registers can't be mapped and its
interrupts aren't forwarded. `LEMNOS_IOC_PISP_BE_CREATE` makes a frame stream whose jobs are
`struct lemnos_pisp_be_job` (`lemnos_pisp_be.h`), one stream at a time, with one configuration slot
per job slot, mapped shared at `config_mmap_offset`. It is a producer on the stream like the
receiver above, attached before the stream's fd exists, and reads its own jobs from the ring with
`lem_stream_job_peek()` and `lem_stream_job_take()`.

Each job and its configuration are read once from memory userspace can write, into memory it
can't. That copy is what's checked and what the block runs. Every address is proved against the
job's pool buffer or a registered dma-buf for the bytes the block touches, or the job is refused
and the stream ends; `validate` (`rs/pisp_be.rs`) lists each address the configuration can name. Nothing is
clamped.

A job that doesn't finish within a second ends the stream. A block that can't then be shown idle,
or whose counters say more than its jobs explain, is wedged: its buffers and the stream's memory
are held until a reboot, `lemnos.ko` can't be unloaded, new streams are refused with `EIO`, and the
kernel log says so. Closing a stream or unbinding waits for what's on the block first.

`rs/pisp_be.rs` keeps the stock driver's copyright for its register sequence and job
accounting; see its header.

## The graphics DMA engine

A block listed in `gsdma` (a memory-to-memory engine that copies up to three image planes, turned
by quarter turns and mirrored, walking a chain of 24-byte descriptors with 32-bit bus addresses and
no MMU in front of it) is driven by the module: its registers can't be mapped and its interrupt
isn't forwarded. `LEMNOS_IOC_GSDMA_CREATE` makes a frame stream whose jobs are
`struct lemnos_gsdma_job` (`lemnos_gsdma.h`), one stream at a time. A pool buffer holds no image;
it only counts a job and publishes its end. Images are dma-bufs registered on the stream, and a job
names them by device address.

Each job is read once into kernel memory. From its format, size and rotation `lgd_validate` works
out, plane by plane and side by side, the exact span the engine reads or writes (`pitch * (rows -
1) + row`, rows and row turned on the destination for a quarter turn), and refuses a pitch outside
1 to 65535 or shorter than a row (`EINVAL`), a span whose end wraps (`EOVERFLOW`), one past the
memory the engine addresses (`ENXIO`), and a destination over a source or another destination
(`ENOTUNIQ`). `lem_stream_job_take()` then proves every span inside one registered dma-buf
(`EFAULT`) and not in the pool (`EACCES`). Only then does `lgd_build` write the descriptors into
coherent memory of the module's own, from the pinned buffers' device addresses, checking each end
against the reach once more. Any refusal ends the stream; nothing is clamped.

A job that outlives its timeout (100 ms plus 1 ms per 256 KiB it writes) is stopped: the channel
is turned off and on, as the vendor driver does, once the engine's progress registers have held
still for 10 ms. Its frame is published with 0 bytes, `timeouts` counts it, and the stream goes
on. An engine whose progress doesn't stop within 100 ms is wedged: the job's buffers and the
descriptors are held until a reboot, `lemnos.ko` can't be unloaded, new streams are refused with
`EIO`, and the kernel log says so. `LEMNOS_GSDMA_IOC_STATUS` on the stream reports `wedged`,
`finished`, `refused` and `timeouts`.

`rs/gsdma.rs` holds no vendor code; the register map, descriptor layout, probe values and
formats it uses are facts, with their source in its header.

## The VIP9000 neural accelerator

A block listed in `vip9000` (a neural accelerator that runs a program of command words through an
MMU of its own) is driven by the module: its registers can't be mapped, its interrupt isn't
forwarded, and its MMU is the module's. At bind the module reads the chip's customer id and takes
only chips the vendor's feature table lists with an MMU, each set up the way that table says (the
page directory register, or a page table array selected by a command); any other chip is refused
with `ENODEV`. `LEMNOS_IOC_VIP_CREATE` makes a frame stream whose jobs are
`struct lemnos_vip_job` (`lemnos_vip.h`), one stream at a time. A pool buffer holds no data; it
only counts a job and publishes its end.

Programs. `LEMNOS_VIP_IOC_LOAD` copies a program into kernel memory and `lvip_scan` checks that
copy once: whole commands to its end (`EINVAL` and the offset otherwise), and only state loads
outside the block's control registers (below 0x400: clocks, interrupts, the MMU, the command
fetcher), the completion event and the MMU's set-up state, plus NOP and STALL (`EPERM` and the
offset otherwise). LINK, CALL, RETURN, WAIT and END are refused: the block would leave the
module's copy, or end before the module's own event. At most eight programs per stream.

Jobs. A job names a loaded program and up to 13 slots, each whole pages of a dma-buf registered on
the stream. It is read once into kernel memory and checked: the program loaded, every slot
page-aligned, whole pages, at most 256 MiB, unused slots and reserved fields zero (`EINVAL`).
`lem_stream_job_take()` proves every slot inside one registered dma-buf (`EFAULT`, `EOVERFLOW`) and
not in the pool (`EACCES`). Only then are the tables written, from the pinned buffers' device
addresses: one root table per block, whose first entry maps the module's command buffer read-only
at `0x00100000`, and slot `n` page by page at `(n + 1) << 28`, its pages and no more, writable.
Nothing else is mapped: no heap of the module's, no on-chip memory, nothing of another job. The
program is copied into the command buffer between a preamble that flushes the MMU's TLB and a tail
that raises the module's event and ends, and the block is started there. Any refusal ends the
stream; nothing is clamped.

The end of a job. The event with the block idle is a finished job: every slot entry is cleared
before anything else runs, and the frame is published with the pool buffer's bytes. An MMU
exception or bus error from the interrupt, or a job still running after 5 s, is answered by the
vendor's software reset, seen to take twice in a row, and the block set up again: the frame is
published with 0 bytes, `faults` or `timeouts` counts it, and the stream goes on. A block that
can't be shown reset is wedged: the job's buffers, the tables and the command buffer are held until
a reboot, `lemnos.ko` can't be unloaded, new streams are refused with `EIO`, and the kernel log
says so. `LEMNOS_VIP_IOC_STATUS` on the stream reports `wedged`, the chip, `finished`, `refused`,
`faults`, `timeouts`, the last fault's interrupt status and the resets.

`rs/vip.rs` holds no vendor code; the register offsets and values, the reset, set-up and trigger
sequences, the command encodings, the table entry formats and the chips it uses are facts, with
their source in its header.

## The PiSP front end

`rs/pisp_fe.rs` drives the PiSP front end, the block's other half. It has no device of its own:
it shares the receiver's platform device, node and interrupt, and adds `LEMNOS_PISP_FE_IOC_*`
(`lemnos_pisp_fe.h`). A stream is made on the node as for the receiver and handed to `START` along
with the receiver's link and frame; the channel then feeds the front end instead of memory, so the
receiver's own `START` is refused with `EBUSY` while the front end runs.

A job is one frame on the stream's ring. Its buffer is output 0 (a pool buffer, or the buffer's own
dma-buf on a stream made with `LEMNOS_STREAM_CREATE_BUFFERS`), and its ranges name, in order,
a configuration in a registered dma-buf, the statistics buffer when a statistics block is on, and
output 1 when it is on. The configuration is copied once, from a kernel mapping of the dma-buf, into
kernel memory; only that copy is checked and only that copy is written to the registers. Every
address field and `ilines` must be zero in it: the module fills them in from the frame's slot and
the job's ranges, which the stream resolved to its pinned dma-bufs. Sizes are the ones the block
will use, derived from the crop, downscale and format. An output line is 16 bits a sample, or a
compressed mode at 8 bits with its compress block on in that mode; every other format bit, and the
decompress block (`EOPNOTSUPP`; the input is always 16 bits), is refused. Statistics crops and grids
the block could lock up on are refused, and what's disabled inside a branch is blanked in the copy.
A refusal, of any kind, leaves the registers alone and ends the stream with its errno.

Sequence, from the stock driver: at `START` the first job is taken and checked before any register
is written. Then the channel in front end mode, the front end's reset and interrupts, the first job
and `QUEUE`, and the link last. Each frame's interrupt programs the next job when the block isn't
holding one. When the stream has no job ready, it tries again 1 ms later, as the receiver does. Stopping (`STOP`, closing the stream or node, unbinding) is one path: channel force,
interrupts off, `ABORT`, waits out any running handler, then `STATUS` must read zero eight times in
a row. If it doesn't within a bounded time, nothing is released, every pin stays until reboot, and
`START` is refused until the block is bound again (`LEMNOS_PISP_FE_INFO_WEDGED`).

GPL-2.0-only. Register offsets and the start, submit, interrupt and stop sequences are ported from
the stock `rp1_cfe` driver's `pisp-fe.c` and `cfe.c`, Copyright (C) 2021-2024 Raspberry Pi Ltd.; the
notice is kept in the file header. The driver is `drivers/pisp/` (`PispFe`, the `device` feature).

## Register jobs

Some blocks are programmed by writing registers, and some of those registers take bus addresses or
decide how far past one the block reaches. A block listed in a register-job parameter (`a733_ve`
or `k230_isp`) is driven that way by the module (`rs/regjob.rs`), with a profile per block that says which
registers a caller may write, which take addresses, and what a job's geometry makes the block
reach. Its registers can't be mapped, its interrupt isn't forwarded and its power isn't the
caller's (`LEMNOS_IOC_POWER` gets `ENOTTY`).

`LEMNOS_IOC_REGJOB_OPEN` opens a session on the block as a file, in one of two roles, one session
in each at a time (`EBUSY` for a second): the frames role (no flags), which runs jobs, and, on a
profile that has one, the configuration role (`LEMNOS_REGJOB_OPEN_CONFIG`; `EINVAL` on the A733
profile), described below. On a frames session (`lemnos_regjob.h`):

- `LEMNOS_IOC_REGJOB_IMPORT` attaches and maps a dma-buf for the block and answers its index and
  bus address. A buffer whose mapping isn't one contiguous range of bus addresses is refused
  (`EINVAL`). At most 64 per session (`ENOSPC`).
- `LEMNOS_IOC_REGJOB_RUN` runs one job and waits for it: up to 1024 plain writes, written in order,
  up to 16 addresses, each a register, an imported buffer, an offset and a length, a start value,
  a timeout of 1 ms to 10 s, and up to 64 registers read back. The module copies the job once,
  checks all of it before writing anything, writes the plain values, writes every address
  register itself (the buffer's bus address plus the offset) and the registers the profile derives
  from a buffer (an end address, a size), enables the interrupt and writes the start value.
- With `LEMNOS_REGJOB_RUN_NOWAIT` in the job's flags, `LEMNOS_IOC_REGJOB_RUN` returns once the
  job is started, and `LEMNOS_IOC_REGJOB_WAIT` collects it without sleeping: `EAGAIN` while it
  runs, its status and reads when it has ended, `ETIMEDOUT` once its time is past (after the reset
  below). One job at a time: a run while one is not collected gets `EBUSY`. Reads are taken in the
  interrupt handler, at the job's end.
- `LEMNOS_IOC_REGJOB_RELEASE` lets a buffer go, refused with `EBUSY` while the block may use it.
- `LEMNOS_IOC_REGJOB_INFO` answers the profile, the window and the counters.

A job is refused with nothing written: `EPERM` for a write to a register the profile doesn't let a
caller write, a bit it doesn't let one set, or any write to an address register or a register the
module derives; `EINVAL` for a register outside the window or off its boundary, an address
register named twice or left out, a geometry register missing or written twice, a geometry the
profile doesn't size, an unaligned address or one past what the register can hold, a length of
0, or counts or a timeout out of range;
`ENOENT` for a buffer the session doesn't hold; `EFAULT` for a range outside its buffer, an offset
and length that overflow, or a range shorter than what the job's geometry makes the block reach.
Nothing is clamped.

A job that doesn't finish in its time is answered `ETIMEDOUT` after the module pulses the block's
reset line and puts its registers back to rest; the session goes on. A block with no reset line
that times out is wedged: its buffers are held until a reboot, `lemnos.ko` can't be unloaded, and
later jobs get `EIO`. An unbind stops the block, ends the session's jobs with `ENODEV`, and keeps
the buffers pinned until the session closes.

A block that runs continuously (the K230 ISP's main path, which writes every frame the sensor
sends) takes a job's addresses at the end of a frame. The module writes the job's plain values and
starts it at once; if the path is idle it also switches it to the job's buffers then, and otherwise
it does so in its interrupt handler at the next frame's end, then reads the block's shadow
registers back. The job completes at that frame end: the frame just finished is in the previous
job's buffer, which the block has left and the module lets go. A block whose shadow registers don't
show the job's buffers is answered `LEMNOS_REGJOB_STATUS_UNLATCHED` and keeps both jobs' buffers
held until the session closes, which resets it. The K230 profile denies the main path's automatic
update and ping-pong modes, so the block changes buffers only when the module says so, and it writes
the size the block wraps within itself, from the buffer's range.

The configuration role lets a second process program the same block while the first runs frames
through it, as the K230 ISP's tuning and statistics driver does beside its capture driver. It has
its own table of registers it may write, and no address register is in it.
`LEMNOS_IOC_REGJOB_WRITE` (on either role, each against its own table) checks every write and
read it is given, refuses all of them if one fails (as a job is refused), then writes them in
order and reads the registers back, at once, without a job. A register both roles may write has
a profile mask of the bits each sets: the module writes `(current & ~mask) | value` under the
block's lock, so neither role's write undoes the other's bits. `LEMNOS_IOC_REGJOB_EVENT` (the
configuration role only) takes the oldest of the block's events: the module's interrupt handler
reads and clears the profile's event causes (on the K230 ISP, the core's frame-out in `ISP_MIS`,
cleared through `ISP_ICR`) and queues up to 64 with their time, counting what it drops in `lost`;
`EAGAIN` when there is none. If the events come on the same interrupt line as the frame ends, one
handler serves both. A reset after a job's timeout is queued as an event with
`LEMNOS_REGJOB_EVENT_RESET` set, and the events are enabled again, so the configuration driver
knows to write its registers again. Closing one role leaves the other's session as it was; closing
a frames session that was running resets the block, and the configuration session gets the reset
event.

The A733 profile's register facts come from the vendor kernel (window, top register, reset bits,
interrupt registers) and from the mainline Cedrus register list and a public reverse-engineered
H.264 encoder (the encoder's address and geometry registers); `rs/regjob_ve.rs` names each
source. The K230 profile's come from the VeriSilicon ISP register headers published under the MIT
licence in `nxp-imx/isp-vvcam` and from the K230 SDK's device tree (`k230_linux_sdk` at
`fc6cc21`); `rs/regjob_isp.rs` names each. No code of theirs is copied.

## Buses

I2C and SPI transfers go through the kernel's own cores. Every transfer names a claim on its target,
`i2c-<bus>:0x<addr>` or `spi-<bus>.<cs>`, and is refused without it. An I2C address a kernel driver
holds gets `EBUSY`. SPI devices are bound like blocks, through `driver_override` and `owned`. The
`bus_buffer` parameter sets the largest transfer, in bytes each way (default 4096).

## GPIO and PWM

Lines and channels go through gpiolib and the PWM core. Each belongs to a claim, `gpio-<chip>:<offset>`
or `pwm-<provider>:<channel>`, where the provider is the PWM chip's parent platform device. Closing
the claim lets go and leaves the output as it was. A line's edges arrive through `read()` and `poll()`
on the claim's file. Each carries a sequence number, so a gap shows a lost edge.

## Clocks, supplies, resets

`LEMNOS_IOC_POWER` reaches a block's clocks, supplies and resets by the names its firmware description
gives them. A handle is taken on first use and kept until the block is unbound. An enabled clock or
supply stays on when the file closes, and a later `enable` doesn't enable it again; unbinding turns
off only what the module turned on.

## Events

`read()` and `poll()` on `/dev/lemnos` are one stream of `struct lemnos_event`: interrupts, blocks
bound and unbound, supply faults, and temperature limits crossed. Interrupts can't be lost, and the
other kinds carry a sequence number, so a gap shows a loss from a full queue. The stream starts
empty at open, and watches end on close.

## PIO

On a kernel with the RP1 PIO driver, a claim on `pio-0` carries a driver client and a table of allowed
operations. The driver's raw register calls aren't in the table. DMA data goes through kernel
buffers, so no caller names an address. Closing the claim ends the client, which frees its state
machines and programs. A transfer waits killably: a holder killed mid-transfer ends at once and its
state machines and programs are free again (on the reference board the waits were uninterruptible
and a killed holder lived for a minute).

## A look at a device the module does not own

`LEMNOS_IOC_LOOK` reads up to `LEMNOS_LOOK_MAX` (128) registers of a platform device, found by name
on the platform bus, whatever driver it has: the daemon's record of what a controller a stock driver
drives showed when a stall watch fired. The caller needs `CAP_SYS_RAWIO`. It names the memory
resource, a list of offsets (the values replace them), and optionally a guard register and mask.
Every offset and the guard are checked to be whole 32-bit registers inside the resource, with
arithmetic that cannot overflow, before anything is mapped (`EINVAL`). The span from the lowest
offset to the highest is mapped with plain `ioremap` (the resource is the stock driver's, so it is
not requested), read with `readl`, and unmapped. A device that is runtime-suspended is refused
(`EAGAIN`); the reference taken on an active one for the reads is given back after them, and a device
whose driver does not use runtime PM is read. A guard whose value has a bit of the mask set refuses
the look (`EAGAIN`) and nothing else is read. A device that is not there is `ENODEV`, a resource it
lacks `ENXIO`. The look only reads, so a register whose read changes the device must never be
listed: the SoC map's list is where that is kept out.

## Unbinding

Requests for a block fail with `ENODEV` from the moment its unbind starts, its register mappings
fault, and its imports are released. The unbind then waits until every DMA buffer made for the block
is closed, because a buffer can only be freed while the device still has its DMA setup. Killing the
holder ends the wait. Block numbers aren't reused while the module is loaded.

## Building and testing

```sh needs:a-built-kernel-tree
make KDIR=<a built kernel tree>
```

`testing/qemu/run.sh` builds the module and boots a kernel in QEMU with it loaded, then runs
every check in `test/` on blocks with nothing behind them, and `lemnos-module-check`, which drives
the Linux backend through the module and through the stock interfaces. CI runs this against the kernel `testing/qemu/build-kernel.sh` builds, with lock
and memory checking on.
