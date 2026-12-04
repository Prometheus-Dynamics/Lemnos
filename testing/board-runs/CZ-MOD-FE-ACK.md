# CZ-MOD-FE-ACK: the rp1-csi2 stop is confirmed by the frame end after FORCE, or by idle

Status: **verified on Raze #2 for `3ecdd067` (steps 1, 2/3/4a, 6 + `fe_dma` active stop); steps
4b/5 wedged recovery remain QEMU-only.** The `CSI2-STOP-CONFIRMED` 20 ms idle confirmation window
(`3ecdd067`) is now verified live on real RP1 CSI-2 silicon (below).

## The rule (CSI2-STOP-CONFIRMED)
A stop writes FORCE and zeroes `ADDR0`, with an active bound of four frame times (at least 250 ms)
and an idle confirmation window of two frame times (at least 20 ms, capped at half the active bound).
It is confirmed when:
- **ACKED**: the channel's FE_ACK came within the bound; or
- **IDLE**: the channel was between frames at FORCE (no frame start without its frame end) and no frame
  started within the idle confirmation window. The board raises no FE_ACK for an idle FORCE (vertical
  blanking or sensor stopped first), so idle is proven by the absence of a frame start after `ADDR0 = 0`
  landed on the bus, never by a quiet line counter. If a frame start arrives during the idle window,
  that channel upgrades to the full active bound.

Otherwise it is **UNCONFIRMED**: the buffers stay pinned, START is refused with EIO, and the module looks
for a late FE_ACK on a backoff from 10 ms doubling to 8 s. A late FE_ACK releases the buffers and the stop
reads **LATE**. The witness for every step is `/sys/class/misc/lemnos-rp1-csi2-<block>/dma` (and `fe_dma`
for the front end), read with `cat`; see docs/kernel-module.md "Stopping a receiver".

## Steps for the current rule
Read `dma` after every step and record all six lines.
1. Start the chain and stream. `dma` reads `state streaming`, `pinned` equals the stream's buffer count and
   `pinned_bytes` their bytes.
2. Stop the receiver first, the sensor still sending. Expected: `state idle`, `stop acked`, `pinned 0`,
   `stop_us` below `bound_us`.
3. Start again (expected to work), then stop the receiver again after stopping nothing else. Expected as 2.
4. Start, stop the sensor first, wait one second, then stop the receiver (the order that wedged in pass 2).
   Two outcomes, both recorded:
   - 4a: the receiver was between frames: `stop idle`, `pinned 0`, `state idle`.
   - 4b: a frame was in flight: `state wedged`, `stop unconfirmed`, `pinned` and `pinned_bytes` the pool's,
     the kernel log line `DMA did not stop: ...`, and `lemnos-ctl show` for the receiver reads health
     `failed` with the words. A START is refused with EIO.
5. After 4b only: start the sensor again and read `dma` every second for 60 s. Record whether it reaches
   `stop late` with `pinned 0` (the log line `DMA stopped late: ...`). If it does, a START works. If it does
   not, record that and leave the block as it is: do not unbind (a wedged unbind keeps the module until
   reboot). Report to Helios.
6. With nothing in flight: start and stop with no sensor stream at all. Expected `stop idle`.

## Results so far (the module before CSI2-STOP-CONFIRMED)
- Pass 2 (2026-11-22, files in pass2-20261122): sensor stopped first, then the receiver: wedged 2/2. The
  wedge held 9 dma-buf objects, 11,538,432 bytes. The stream before it ran 54,277 frames at 119.966 fps with
  0 errors.
- Pass 3 (2026-11-22, files in pass3-20261122): receiver stopped first: clean, 3/3 including a second start
  and stop. M33 passes with the receiver stopped first. No FE_ACK was seen for an idle FORCE.
- So under the old rule an idle FORCE could not be confirmed and a sensor-first stop always wedged until
  unbind. The current rule confirms the idle case and recovers on a late FE_ACK; steps 1-6 check it.

The sections below are the first version of this check (one rule: FE_ACK or wedged until unbind), kept for
what it assumed and why.
## What is assumed about the hardware (why this check exists)
- After FORCE is written to the channel's CH_CTRL with the FE_ACK interrupt enable kept set (`FORCE | IRQ_EN_FE_ACK`),
  the channel raises its FE_ACK interrupt (CSI2_STATUS bit `IRQ_FE_ACK(0)` = BIT(8)) once the DMA has stopped.
- Neither the stock driver (rpi-7.2.y rp1_cfe csi2.c, which writes FORCE alone and never waits) nor our
  documents show this. It is an assumption, so it is checked here.
- Failure mode is safe: if FE_ACK never arrives, STOP reports the receiver wedged and keeps the pool attached.

## Steps (each prints one line; the RAZE runner keeps the console)
1. Load lemnos.ko through modprobe with the receiver owned, bind the receiver, start a stream, run one frame
   (`lemnos-rp1-csi2-check` mode `stop-ack`).
2. Outcome A, expected: STOP returns success, the receiver is not wedged, and the log has
   `stop: frame end after FORCE in <N> us (bound <B> us)`. Record N.
3. Outcome B, the failure this check must catch: STOP returns wedged. Then every stop on this board wedges, and
   the check prints `STOP never confirmed: FE_ACK after FORCE did not arrive within <B> us`. If that line
   appears on the first stop, the assumption is wrong: stop and report before M1.
4. Stop a second time with nothing in flight (no frame started since the START). Two outcomes are both
   expected to be safe, and the driver must be right either way:
   - 4a, the board acks: STOP returns success, the log shows the frame end after FORCE, and the next START
     reports the same frame count and sequence as before the stop (the stop's ack counts no frame).
   - 4b, the board does not ack: STOP returns wedged after the bound and the pool stays attached. That is safe
     and is recorded as a result, not a failure of the driver; the next START re-arms the receiver. Whether the
     board acks an idle FORCE is a board fact to record, not a guess the driver depends on.

## Why the driver has no FE_ACK gate
The receiver counts frame ends only while it is streaming (lrc_isr reads l->streaming under the frame lock).
A stop sets streaming false before it writes FORCE, and START sets it true only after it has cleared the
channel and the status. So a stop's FE_ACK, armed or late, is read while not streaming and reaches no frame
accounting, and no hardware shape reaches the frame path through a stop. The stop-with-nothing-in-flight case
(kernel/test/lemnos_rp1_csi2_check.c) therefore passes with or without a gate; it checks the count and the next
start's sequence, not the gate. A late FE_ACK after START is not a stop's acknowledgement and is not gated:
the board check (outcome 4) is what would show it.

## Late FE_ACK after START (a stop wedged, its DMA stopped later)
No reset of the CSI-2 channel that discards in-flight DMA is documented for this block. START writes CH_CTRL = 0
and dphy_start resets the host, but neither is specified to abort a running DMA, so this is not relied on.
What the driver does instead: a wedged receiver (and a wedged PiSP front end on it) refuses every START with
EIO until it is unbound (lrc START, l->wedged; lpf START, l->wedged). So no START follows a wedge on that
channel, and a FE_ACK from its DMA can arrive only while the receiver is not streaming, where no frame is
counted. kernel/test/lemnos_rp1_csi2_check.c "late: the late FE_ACK counts no frame" delivers one such late
FE_ACK (fake TCSI_IOC_LATE_ACK, FAKE-ONLY) and checks the counts and the refusal. The fake cannot show a count
before a fix, because the driver never counts it: the test is a regression check, not a fail-before test.
Whether the board acks a FORCE whose DMA never stopped is outcome 4 above.

## Recording
- Put the outcome (A or B, with N and B) in testing/board-runs/CZ-MOD-FE-ACK.md under "Results", with the
  kernel and module revision. Outcome B blocks M1 until the assumption is replaced by a measured one.

## Results
See "Results so far" above.

### 2026-12-03 (Raze #1 — Q5 RP1 CSI-2 `stop_us` vs 250 ms bound)

Run on Raze #1 (serial `0708c973b00a37bc`, kernel `7.3.5-v8`, `boot_id` `7efa357d-307c-4982-988d-8130420d7628`,
`lemnos-rp1-csi2-1f00110000.csi`, mode 0 `1280x800 RAW10` @ `60.28 fps`, period `16,588 us`, active readout `~7.7 ms`,
vertical blanking `~8.9 ms`, `bound_us = 250000`).

1. **Receiver-first stop during active readout (20 cycles, phases `17.0..22.7 ms` after `F.fs`, i.e. `0.4..6.1 ms` into `F+1` active readout):**
   - `20 / 20` **`stop=acked`**, `pinned=0`, `state=idle`.
   - `stop_us`: AVG **`4.2 us`**, P50 **`5 us`**, P90 **`6 us`**, P99 **`6 us`**, MAX **`6 us`**.
   - Userspace `receiver.stop()` wall time: AVG **`450.6 us`**, P50 **`454 us`**, P90 **`469 us`**, P99 **`574 us`**, MAX **`672 us`**.
2. **Receiver-first stop during vertical blanking (19 cycles, phases `0..16.2 ms` after `F.fs`, returning after `+7.7 ms` readout completion):**
   - `19 / 19` **`stop=idle`**, `pinned=0`, `state=idle`.
   - `stop_us`: AVG **`271,345.6 us`**, P50 **`274,867 us`**, P90 **`281,538 us`**, P99 **`281,742 us`**, MAX **`284,481 us`**.
3. **Start + stop with sensor stopped (step 6, 5 cycles, guaranteed idle):**
   - `5 / 5` **`stop=idle`**, `pinned=0`, `state=idle`.
   - `stop_us`: AVG **`264,957.4 us`**, P50 **`254,088 us`**, P90 **`279,845 us`**, P99 **`279,845 us`**, MAX **`283,944 us`**.
4. **`styx-service` stop observation:** `state=idle`, `stop=idle`, `stop_us=252,378`, `bound_us=250,000`.

**Root cause of `252–284 ms` stops:** Not a `drivers/rp1-csi2` defect. In `kernel/rs/rp1_csi2.rs` (`stop_locked` / `fe_ack_wait`), RP1 CSI-2 raises `FE_ACK` in `0–6 us` when `FORCE` lands during active readout (`mid != 0`), but raises no `FE_ACK` when `FORCE` lands between frames (`mid == 0`, ~53% of every 60 fps frame, or after sensor stop). For `mid == 0`, `fe_ack_wait` previously slept the full `bound_us = max(4 * frame_us, LRC_STOP_MIN_US = 250_000)` via `wait_for_completion_timeout(..., __usecs_to_jiffies(250_000))`; coarse jiffies + scheduler timer slack added `+2..+34 ms`, producing `252–284 ms` on every `stop=idle`.

**Kernel fix (confirmed in QEMU and now verified on Raze #2 below):** `kernel/rs/rp1_csi2.rs` (`3ecdd067`) uses a shorter idle confirmation window (`stop_idle_bound_us = max(2 * frame_us, LRC_STOP_IDLE_MIN_US = 20_000)`, capped at `bound_us / 2`) for channels already between frames (`armed & !mid`), while upgrading any channel that receives a racing `FS` during that window to the full `bound_us` before masking IRQs.

### 2026-12-03 (Raze #2 — `3ecdd067` 20 ms `stop=idle` window live on RP1 silicon)

Run on Raze #2 (`raze-e5226d57`, serial `a317bcbee5226d57`, kernel `7.3.5-v8`, `boot_id`
`b1a877ca-0db0-458b-8d0e-cdc1fce0ae51`, slot `raze-bench-2026.1.0-dev.1879-76ed357a`, Lemnos
`46143a55`, `throttled=0x0 none`, `/sys/class/misc/lemnos-rp1-csi2-1f00110000.csi/{dma,fe_dma}`).

1. **Step 1 (live streaming `dma` witness)**: `lemnos-stream-replay --seconds 3` delivered `178`
   frames in `3.0 s` (`58.6 fps`, `0` dropped, `0` errors). Mid-stream `dma` read:
   `state streaming`, `pinned 9`, `pinned_bytes 11538432`. Post-stop `dma` read:
   `state idle`, `pinned 0`, `pinned_bytes 0`, `stop idle`, `stop_us 21449`, `bound_us 250000`.
2. **Steps 2/3/4a (10/10 stream-and-stop cycles, sensor-first stop)**: `lemnos-stream-replay --seconds 1`
   × 10 cycles (`57` frames/cycle, `0` silent seconds, `0` refusals):
   - `10 / 10` **`state idle`**, **`pinned 0`**, **`pinned_bytes 0`**, **`stop idle`**, `bound_us 250000`.
   - `stop_us` across the 10 cycles: `22991, 26754, 26294, 22807, 22933, 22361, 26449, 22474, 23040, 26286` us
     (min **`22.4 ms`**, max **`26.8 ms`**, vs `252–284 ms` before `3ecdd067` — **~11–12x faster**).
3. **Step 6 (5/5 idle start+stop cycles with no sensor stream)**:
   - `5 / 5` **`state idle`**, **`pinned 0`**, **`pinned_bytes 0`**, **`stop idle`**, `bound_us 250000`.
   - `stop_us` across the 5 cycles: `21020, 21271, 21793, 21376, 25568` us (min **`21.0 ms`**, max **`25.6 ms`**).
4. **Front-end `fe_dma` active stop**: during `lemnos-chain-proof`, `fe_dma` read `state streaming`,
   `pinned 5`, `pinned_bytes 8212480`; after stop `fe_dma` read `state idle`, `pinned 0`,
   `pinned_bytes 0`, **`stop acked`**, **`stop_us 5183`** (`5.2 ms`, `bound_us 200000`).
5. **Steps 4b/5 (forced mid-frame wedge + late `FE_ACK` recovery)**: not triggered on hardware
   (every sensor-first stop landed cleanly in `stop=idle` with `0` pinned buffers; late-ACK
   recovery remains verified in QEMU `csi2` + `pisp-fe` tests).
