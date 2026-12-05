# The kernel module

`lemnos.ko` is optional. Without it the daemon reaches hardware through the kernel's stock
interfaces (`i2c-dev`, `spidev`, the GPIO character device, sysfs PWM, `usbfs`, V4L2). With it, the
daemon gets what user space cannot do safely by itself.

This page says what the module is for and how to use it. [`kernel/README.md`](../kernel/README.md)
is the reference for every part, and [`kernel/lemnos.h`](../kernel/lemnos.h) is the interface.

## What it gives

Through one node, `/dev/lemnos`, with one opener at a time:

- **Claims the kernel enforces.** A resource is taken by name and held by a file. A second claim on
  the name gets `EBUSY`. The claim ends when the file closes, however its holder ended, so a killed
  daemon leaves nothing held.
- **Buses through the kernel's own cores.** I2C and SPI transfer lists, GPIO lines with their
  edges, and PWM channels, each under a claim.
- **DMA memory for a block**, as dma-bufs, and dma-bufs mapped to a block's device addresses.
- **Register regions and interrupts of a block**, for a driver in user space. Registers can be
  mapped only for a block whose IOMMU really confines its DMA, or one the module is told to map
  though nothing confines it (`unconfined`, below).
- **Clocks, supplies and resets** of a block, by the names its firmware description gives them.
- **One event stream**: interrupts, blocks bound and unbound, supply faults, temperature limits.
- **Frame streams** with the module as the producer, for blocks whose DMA must be checked in the
  kernel. Every address a job names is checked against memory the module has pinned.
- **Five blocks driven inside the module**, because their DMA cannot be left to user space: the
  CSI-2 receiver and both halves of the ISP on the BCM2712 with RP1, the K230's graphics DMA
  engine, which takes bus addresses with no MMU in front of it, and the VIP9000 neural
  accelerator, whose own MMU the module keeps, giving each job tables that map only that job's
  memory.
- **Register jobs** for blocks programmed by writing registers that take bus addresses: the
  caller gives the values and its dma-bufs, and the module writes every address itself, refuses a
  range shorter than what the job's own geometry makes the block reach, runs the job and resets
  the block if it hangs. A block that runs continuously, like an ISP writing every frame, switches
  to a job's buffers at a frame's end, in the module's interrupt handler. A second session in a
  configuration role can write the same block's other registers and take its events while frames
  run, with the registers both write merged bit by bit under the module's lock. The A733 video
  engine's encoder and the K230 ISP run this way.
- **PIO state machines** on the RP1, through a table of allowed operations.
- **A look at a device it does not own** (`LEMNOS_IOC_LOOK`): a read of up to 128 listed registers
  of a platform device a stock driver drives, for the daemon's records. It needs `CAP_SYS_RAWIO`.
  The device's memory is mapped for the call alone and only read. Every offset is checked against
  the memory resource first. A device that is runtime-suspended is refused (`EAGAIN`), and so is
  one whose guard register, named by the caller, has a bit of the caller's mask set: that is how the
  caller says the device's own driver has gated its clock.

## What the daemon uses today

Loaded, the module is opened by `lemnosd` at start. The Linux backend then takes these through it,
and everything else stays on the stock path:

| Board-file name | Through the module |
|---|---|
| `i2c-N` | Yes, when the adapter exists |
| `spidevB.C` | Yes, when that SPI device is bound to the module |
| `gpiochipN:LINE` | Yes, when the module can take the line |
| `pwmchipN:CHANNEL` | Yes, when the module can take the channel |
| `pio-i2c:sda=N,scl=N` | Yes, when the module was built with PIO: a claim on `pio-0`. The stock PIO node must exist either way |
| `dma:BLOCK` | Only through the module. There is no stock path |
| `regs:BLOCK/N` | Only through the module, and only when it says the block's registers may be mapped |
| `irq:BLOCK/N` | Only through the module |
| `clocks:BLOCK/NAME,...`, `resets:BLOCK/NAME,...` | Only through the module |

The receiver and ISP drivers (`rp1-csi2`, `pisp-be`, `pisp-fe`), the graphics DMA library
(`k230-gsdma`), `a733-video` with `route = "module"` and the `vip9000` driver open the module's
nodes themselves. The K230 ISP's drivers (`k230isp`, `k230-capture`, `k230isp-frames`) reach
the ISP through its register jobs, when the board file gives them the block (see
[Drivers and contracts](drivers.md#which-drivers-take-a-blocks-own-resources)).

The USB gadget's stall watch takes a look at its controller at each check, when the SoC map lists
the controller's registers (`look` in [Device trees](device-tree.md#a-controllers-look)), and logs
the last four looks when the IN path stops (see [the daemon](daemon.md)).

Interrupts reach the backend on the module's one event stream, which it reads for every interrupt
a process holds and files each event under its own. Supplies, thermal watches and PIO are complete
in the module and tested in QEMU; the driver interface has no supply or thermal resource, so the
backend hands those two to no driver.

## The module's own streams

A stream the module makes (`LEMNOS_STREAM_*`) has one ring form: the frame ring is the shared-memory
ring of [`shm/README.md`](../shm/README.md), one field, one sample per frame, each sample's entry
naming its buffer and ticket, and the pool page after the ring. A reader maps it read-only and reads
it with the shm crates alone (`testing/crates/shm-ring-check` does, in the QEMU harness). There is no
other form: the earlier `LEMNOS_RING_*` words (frame and return queues, a magic and a version of their
own) are gone, and `LEMNOS_STREAM_CREATE_SHM` is no longer a flag. A create with any flag but
`LEMNOS_STREAM_CREATE_BUFFERS` is `EINVAL`, and so is a frame ring of fewer than two slots. A buffer is
not returned through a words queue: a consumer gives the module its marks page
(`shm-ring-holds`) with `LEMNOS_STREAM_IOC_READER`, and the module pins that page read-only. A buffer
goes back to the frame path only when no reader marks it, and the module checks that when it needs the
buffer, so a held buffer is never reused. `LEMNOS_STREAM_IOC_READER` also returns `reader_fd`, a file that
holds the registration: when it closes (a reader that exits closes it), the reader's slot is freed and its
marks stop holding at that moment, so the next frame that needs the buffer can take it. `LEMNOS_READER_IOC_UNREGISTER`
on that file does the same at once, and a second one fails with `ENOENT`. The table has 64 slots, so a
reader must not leak its registration. `testing/crates/shm-holds-check` `release` proves the release
on the pinned kernel: a reader that holds and exits without unregistering has its buffer reused and its
slot free, 200 arrive-and-leave cycles all register, and the release hook disabled makes it fail.

A marks page of another layout is refused with `EPROTO`, and the module says which layout and both
values in the argument (`struct lemnos_stream_reader`, 48 bytes: the first 24 are the old structure at
the same offsets, then `refused` (`LEMNOS_REFUSED_LAYOUT` = 1, or 0 for no such refusal), `layout`
(`LEMNOS_LAYOUT_MARKS` = 1; `LEMNOS_LAYOUT_RING` = 0 is the user-space ring's value and is never sent
by the module), `found` (1 for a page that never wrote its layout) and `expected` (2)). The module
writes them only for this refusal and writes them zero otherwise; what the caller puts there is
ignored. The layout is checked before the page's size, so a layout 1 page, which is smaller, is
refused as a layout, and a page of layout 2 that is too small is still `EINVAL`. The two sizes are two
request numbers of one request: `LEMNOS_STREAM_IOC_READER` (48 bytes) and `LEMNOS_STREAM_IOC_READER_V0`
(24 bytes, the structure before the fields). Directions: a caller built against the old header uses
the 24-byte number against a new module, which reads and writes only 24 bytes and answers a refused
layout with a bare `EPROTO`; a caller built against the new header against an old module gets
`ENOTTY` for the 48-byte number, and `lemnos_linux_sys::stream::add_reader` then asks again with the
24-byte number (a refused layout is then a bare `EPROTO`, as that module always gave). So neither pair
breaks, and the typed refusal needs both sides new. `testing/crates/shm-holds-check` `layout` proves
the refusal (layout 1 at two sizes, layout 3, layout 255), the size order, the 24-byte request
(bare `EPROTO`, nothing written past 24 bytes, a good page still registers) and that a refusal
leaves no slot behind.

The consumer's doorbell (`LEMNOS_STREAM_IOC_BELL`, shm form only) is the shm ring's doorbell
(`shm/ring-doorbell`): the consumer gives the module an eventfd it sleeps on and its doorbell page,
read-only (`Doorbell::bell_fds`). The page's word 0 is `sleeps << 1 | asleep`, written only by the
consumer. After each publish the module reads it, and when the consumer is asleep it signals the
eventfd once for that sleep. A sleeping consumer arms the page, looks for samples, and only then
sleeps, so a frame published before its wait is still read without a sleep, and a frame published
during the arm is seen by the look. `testing/crates/shm-bell-check` proves both on the pinned kernel:
the first wait returns at once with frames published before it, and a consumer that sleeps on the
bell follows 2000 frames at a 2 ms period with no wait timing out (a lost bell), with the bell's
median latency below a 1 ms poll's (QEMU numbers; the regression check only). The bell promises a
wake, not that the woken consumer is run: a consumer not run for longer than the ring's window (16
frames there) loses the oldest frames, and the check holds the ring to its count of them instead
(docs/streams.md, "Waiting on the doorbell"): each frame is read or reported skipped, the count is
exactly the frames missing from the sequence, and a skip comes only once the ring has run its
window past the reader. A QEMU guest's vCPU can be left unrun that long on a loaded host.

The job block follows the pool page, from its control words (`control` = the pool page's start + 8 +
buffers + 64 reader cut-off words): word `control + 2` the jobs posted (the consumer's), `control + 3`
the jobs taken (the module's), then the job slots from `control + 4`, each `1 + job_bytes / 8` words,
its length first. The return queue that sat between the frame ring and the jobs is gone, so the job
slots sit `frame_slots` words earlier than in the old form. [`docs/streams.md`](streams.md#streams-made-by-the-kernel-module) says how it fits.

## What it never does

- It has no match table. It binds nothing unless told to, device by device.
- It never replaces or patches a stock driver.
- It never takes an address from user space on trust. A job names a buffer and a range, and the
  module resolves and checks them against memory it has pinned. The receiver has no request that
  carries an address at all.
- It never clamps a bad request into a good one. A request that fails a check is refused, and a
  stream that is given one ends with an error. Only that stream ends.
- It never interprets a claim's name.
- It never drives a sensor, the GPU, USB, the network or storage. A look reads registers of a
  device it does not own, and nothing else: no write, no register whose read changes the device
  (the SoC map's list leaves those out), and nothing while the device is runtime-suspended.
- It never frees memory a block may still be writing. If a block's DMA cannot be shown to have
  stopped, the module keeps every pin until reboot and refuses to start that block again.

## Building

The module builds out of tree against a built kernel tree. Building a copy keeps the source tree
clean:

```sh slow
cp -r kernel "$TMPDIR/kernel"
make -C "$TMPDIR/kernel" KDIR="/lib/modules/$(uname -r)/build"
ls "$TMPDIR/kernel/lemnos.ko"
```

For a board, give `KDIR` the board kernel's build tree, and `ARCH` and `CROSS_COMPILE` when
building on another machine. `make modules_install` installs it stripped. The PIO part is built
only for a kernel that has the RP1 PIO driver.

### For an image builder

What an image builder needs to build `lemnos.ko` against a board kernel's build tree (`KDIR`):

- **Invocation.** The module's `Makefile` wraps the kernel's module build. Run it from a copy of
  `kernel/` or from the checkout, with the board kernel's built tree:

  ```text
  make -C kernel KDIR=/path/to/board-kernel-build ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-
  ```

  `ARCH` and `CROSS_COMPILE` are passed to the kernel's build system. Use the values that tree was
  built with: `ARCH=arm64` (or `arm`, `riscv`), and the cross prefix of its toolchain. The tree must
  be a built one, with `Module.symvers`, `.config` and `include/generated`. Its `.config` decides
  the Kconfig rules below.
- **Output.** `lemnos.ko`, in the directory the make ran in. `make modules_install` installs it
  stripped (`INSTALL_MOD_STRIP=1`, the default).
- **Make variables.** `KDIR` (required, the built tree; defaults to this machine's headers).
  `ARCH`, `CROSS_COMPILE`, `INSTALL_MOD_STRIP` (default 1), and `CONFIG_RP1_PIO` (set to `m` or `y`
  to build the RP1 PIO part, see below). `KBUILD_EXTRA_SYMBOLS` names the `Module.symvers` of an
  out-of-tree module the PIO part links against, when the board kernel builds the RP1 PIO driver
  as a module. `LEMNOS_EXTRA_CFLAGS` is for the test harness only; leave it unset.
- **Warnings.** The module is built with `-Werror`. A kernel that warns about the module's code
  fails the build.

Kconfig the board kernel must have is in [Kernel configuration](kernel-config.md): every symbol the
module links against with the option that provides it, the stock interfaces the daemon uses
without the module (I2C, SPI, GPIO, PWM, USB, V4L2, dma-heaps, the slot path and the rest), and the
SoC driver for each. Its `lemnos.ko` table is checked against the sources by
`scripts/check-kernel-config.py`, which the gate runs.

A kernel with no loadable modules needs the module built in: `CONFIG_LEMNOS=y` with the kernel tree
described in that page, not `make -C kernel`.

Module parameters (`modinfo lemnos.ko`; set at load by `modprobe lemnos name=value`, or from the
image's modprobe.d with `options lemnos`; not by `insmod`, which reads no modprobe.d file). All are read-only at runtime (mode 0444). Empty means none:

- `owned=` (compatibles the module may claim; required for any binding)
- `confined=` (compatibles whose IOMMU really confines their DMA)
- `unconfined=` (compatibles whose registers may be mapped with no IOMMU confinement)
- `pisp_be=`, `gsdma=`, `vip9000=`, `a733_ve=`, `k230_isp=` (compatibles driven by the module, each
  also listed in `owned=`)
- `bus_buffer=` (largest bus transfer, bytes each way; default 4096)
- Test only, never set on a board: `test_irq_inject`, `test_pb_fake_regs`, `test_stream_source`,
  `test_pisp_fe`, `test_gsdma_fake_regs`, `test_gsdma_reach`, `test_rj_fake_regs`,
  `test_vip_fake_regs`, `test_vip_timeout_ms`.

Verified here: a native build against this machine's kernel tree (`7.2.9-200.nobara.fc44.x86_64`)
with `make -C <copy of kernel> KDIR=/lib/modules/$(uname -r)/build modules` exits 0 and produces
`lemnos.ko` (GPL, the parameter list above), and it still does after the in-tree switch was added.
A cross build, the in-tree build and a board kernel have not been built here: they are untested.

## Loading and claiming

The module claims a platform device only when two things agree: the module was loaded with the
device's compatible in `owned`, and the device's `driver_override` names `lemnos`.

```sh needs:root-and-a-board
modprobe lemnos owned=vendor,block
echo lemnos > /sys/bus/platform/devices/$DEVICE/driver_override
echo $DEVICE > /sys/bus/platform/drivers/lemnos/bind
```

`owned` is a list of `vendor,name` pairs separated by commas. On a board, lemnosd's root phase does this for every node the board file gives to the module, unbinding the stock driver the SoC map names first (`docs/device-tree.md`, "Whether the stock driver binds"). The image contract: a stock driver for a node the module owns may be built in or a module, but it must not be built with `suppress_bind_attrs` (no `unbind` file), which the kernel never lets go at run time; the root phase refuses such a node by name, before it writes anything. If a stock driver holds the device,
unbind it from that driver first. An override stays set after an unbind, so clear it before
loading the module again, or the device binds as soon as the module loads.

Other parameters:

| Parameter | Meaning |
|---|---|
| `confined` | Compatibles whose IOMMU really confines their DMA. Their registers can be mapped |
| `unconfined` | Compatibles whose registers can be mapped though no IOMMU confines their DMA. The driver in user space alone then keeps that DMA inside the block's memory, so list only a block whose driver checks every register it writes and points every address register only at memory the module allocated for that block, and whose stock driver already gives user space the same access. The kernel log says so when such a block binds |
| `pisp_be` | Compatibles driven as the ISP back end. Must also be in `owned` |
| `gsdma` | Compatibles driven as the graphics DMA engine. Must also be in `owned` |
| `a733_ve` | Compatibles driven as the A733 video engine's encoder through register jobs. Must also be in `owned` |
| `vip9000` | Compatibles driven as the VIP9000 neural accelerator. Must also be in `owned` |
| `k230_isp` | Compatibles driven as the K230 ISP through register jobs: frames in one session, configuration and statistics in another beside it. Must also be in `owned` |
| `bus_buffer` | The largest I2C or SPI transfer, in bytes each way. 4096 by default |

The parameters whose names start with `test_` are for the QEMU harness. Leave them unset.

With no parameters the module claims no block. Loading it still gives the daemon kernel-enforced
claims on I2C, GPIO and PWM.

## Claim names

A claim is a name. The module refuses a bus request that does not come with the claim on its
target:

| Claim | Covers |
|---|---|
| `i2c-<bus>:0x<addr>` | One address on one I2C adapter. An address a kernel driver holds is refused |
| `spi-<bus>.<cs>` | One SPI device |
| `gpio-<chip>:<offset>` | One GPIO line. Closing the claim leaves the output as it was |
| `pwm-<provider>:<channel>` | One PWM channel, by the chip's parent platform device |
| `pio-0` | The PIO block |

At most 4096 claims exist at once. The Linux backend builds these names from the board file's
names. A board file never spells them.

## Stopping a receiver

A CSI-2 receiver's stop writes FORCE and zeroes `ADDR0` on each channel, then waits up to a bound:
four frame times at the configured link, and at least 250 ms. The stop is confirmed in one of two
ways:

- **Acked**: the channel raised its frame end after FORCE within the bound.
- **Idle**: the channel was between frames when FORCE was written, and no frame started within the
  idle confirmation window (two frame times, at least 20 ms, capped at half the bound). The block
  raises no frame end for an idle FORCE (including vertical blanking), so this proves no frame
  raced with `ADDR0 = 0` without waiting the full 250 ms bound; if a frame start does arrive during
  the idle window, the stop upgrades that channel to the full bound so its frame end can still
  confirm it (or wedge safely if none comes).

Either way the buffers go back to their streams. Otherwise the stop is **unconfirmed**: a frame was
in flight and no frame end came, so the DMA may still write. The receiver is then *wedged*:

- Its buffers stay pinned (the streams' dma-bufs are kept, even when their consumer closes), and
  `START` is refused with `EIO`.
- The module keeps looking for the late frame end, on a backoff from 10 ms that doubles to 8 s,
  for as long as the block is bound. When it comes, the buffers are released, the wedge is
  cleared, and the stop reads **late**. The kernel log says both.
- A PiSP front end on the receiver is the same: a stop that does not find it idle keeps its
  buffers pinned and refuses `START` until the module sees it idle.

The order of a stop matters. A receiver stopped while its sensor still sends frames ends cleanly:
the next frame end acks the FORCE. A sensor stopped first, with the receiver part-way through a
frame, leaves the receiver waiting for a frame end that never comes: that stop is unconfirmed.
Stop the receiver before the sensor. A sensor that dies mid-frame on its own wedges the receiver
the same way; the module keeps looking. Whether a sensor that comes back ends the frame and
releases it is untested on board; if no frame end ever comes, the buffers stay pinned until the
block is unbound, and then until reboot.

The receiver's state is readable two ways, neither of which changes anything:

- `LEMNOS_RP1_CSI2_IOC_DMA` fills `struct lemnos_rp1_csi2_dma`: a part for the receiver and one for
  its front end, each with its state (`IDLE`, `STREAMING`, `WEDGED`), its last stop (`NONE`,
  `ACKED`, `IDLE`, `UNCONFIRMED`, `LATE`), how long that stop took or waited (`LATE`: from the stop
  to the late frame end), its bound, and the buffers and bytes its DMA can write.
- `/sys/class/misc/lemnos-rp1-csi2-<block>/dma` and `fe_dma` give the same, one figure a line:

```text
state wedged
pinned 9
pinned_bytes 11538432
stop unconfirmed
stop_us 266000
bound_us 266000
```

`fe_dma` reads `none` when the receiver has no front end. The daemon's driver reads the same
figures: while the block is wedged its health is failed, and a refused start says why with the
counts.

## Unbinding and unloading

Requests for a block fail with `ENODEV` from the moment its unbind starts, and its register
mappings fault. The unbind waits until every DMA buffer made for the block is closed, so stop the
daemon first. A block still wedged at unbind (its DMA was never seen to stop) keeps the module
loaded until reboot, and the kernel log says so.

## Testing

The module is tested in a virtual machine, on blocks with nothing behind them, with the kernel's
lock and memory checking on. The look is tested there on two devices of the test block module that
the module does not own, one of them with runtime PM, which the check suspends and wakes. See [Testing](testing.md#the-qemu-harness). It has not been loaded on
a board in this form: see [Hardware status](hardware-status.md).

The module is GPL-2.0-only. The rest of the repository is GPL-2.0-or-later.
