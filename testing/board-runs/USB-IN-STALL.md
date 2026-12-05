# USB-IN-STALL: the gadget's stall watch on the reference board

Status: untested on board. Step 5, the wedge's capture, is approved and waits for the round 9
image on Raze #2. The watch's logic is proved by the driver's unit tests
(`drivers/usb-gadget/src/tests.rs`, the `watch` group) and by the QEMU stand-in
(`testing/crates/gadget-check/src/stall.rs`, stanza `in-stall`): a host side that takes the NCM
pair, selects alternate setting 1, sends, and never reads IN. What only the board can show is
whether the real wedge looks to the watch the way the stand-in does.

## What to check

Run on the board with lemnosd on `next` at the rev under test, its gadget with the default
composition (NCM included), the host PC's interface up, and the unit's gadget drop-in at this rev
installed (it adds `AF_INET6` for the probe). Check first that the probe goes out: the log has no
line saying the watch can send no probe.

1. Healthy link, an hour: `lemnosd`'s log has no `IN path stall` line, the gadget's health stays
   `ok`, and `/sys/class/net/<ifname>/statistics/tx_packets` rises by about one every 5 s with the
   link otherwise idle (the probes).
2. Host interface down (`ip link set <host if> down` on the PC, nothing else changed), ten minutes:
   no `IN path stall` line, the gadget is never taken down, the console stays up.
3. The wedge, when it happens (it was seen twice on 2026-11-30 with nothing changed): the log has
   the record (`IN path stall: packets sent N`, `packets received`, `send errors`, `packets dropped
   before sending`, `probes sent`, `controller interrupts between the last two checks`,
   `stalls since the driver started`) followed by the gadget's reason naming the stopped IN path,
   then the PC sees the device go and come back, and the link carries traffic again. No
   `still held` line follows: the gadget is reset with its session kept, so nothing is described
   again. `lemnos-orion` logs that the hold ended and, once configured, offers the link again, and
   Orion's session over the link comes back with no power cycle.
4. Record the interrupt count note from each stall seen: it tells a controller that keeps
   interrupting while nothing moves from one that went silent, which is the next question for the
   wedge's cause.

Steps 1 to 4 need no root on the board beyond what lemnosd already holds. Step 5 needs root on the
board and on the PC.

## 5. The wedge's capture: dwc2 debugfs and usbmon (Raze #2)

Approved by the coordinator on 2026-12-05 as a board item, once the round 9 image (lemnosd at
`ca72f3a4` or later) is on Raze #2. Atlas runs it in its Raze #2 slot, under the bench's locks for
that board, and sends the saved set to the Lemnos session through the coordinator.

What it is for. The board's kernel is raspberrypi/linux `rpi-7.3.y` at `b005af66` (Linux 7.3.5).
No known dwc2 fix or setting for an IN endpoint that stops completing was found for it. The nearest
upstream fix, `644139f8` "usb: dwc2: Fix IN FIFO allocation", is already in that tree:
`dwc2_hsotg_ep_enable` picks IN FIFOs up to `dwc2_hsotg_tx_fifo_count` (gadget.c lines 4163-4168 at
`b005af66`), and GitHub's compare puts `b005af66` 600018 commits ahead of it and 0 behind. So the
cause is still open, and this run captures the controller's own view and the bus's view of one stall.

Two halves run at once:
- On the board, `scripts/dwc2-capture.sh` snapshots the controller's debugfs once a second, keeping
  the last 180.
- On the PC, usbmon records the bus the board's gadget is on.

The stall watch takes the gadget down within seconds of the stall and brings it back, so a single
read after the fact would miss it. The ring keeps the minutes before and after.

### Before

1. On the board, as root, check that the controller's debugfs is there:

   ```sh needs:board
   ls /sys/kernel/debug/usb/
   ls /sys/kernel/debug/usb/1000480000.usb/
   ```

   The second listing has `state`, `fifo`, `regdump`, `params`, `hw_params`, `dr_mode`, `testmode`
   and one file per endpoint (`ep0`, `ep1in`, `ep2out` and so on). Never write to `testmode`: it
   puts the port in a USB test mode. If the directory is not there, save the two listings and
   `grep debugfs /proc/mounts`, and run the PC half only. The image then lacks `CONFIG_DEBUG_FS`.
   Neither our kernel fragments nor the `bcm2712` defconfig set it, and it has no default, so it is
   on only if something selects it. That is a finding for the coordinator.
2. Copy `testing/board-runs/scripts/dwc2-capture.sh` to the board as `/run/dwc2-capture.sh` over the
   board's one SSH connection, and check its sha256 against the repository's copy. It uses only the
   board's applets. Its PC rehearsal (`scripts/rehearse/dwc2-capture-rehearse.sh` with the
   `board-x86` busybox from `build-d12-busybox.sh`) passed at the commit that added it.
3. Note the two clocks, so the board's and the PC's times can be lined up: `date -u` on the board and
   on the PC, one after the other, and `cat /proc/uptime` on the board.
4. Find the bus the board's gadget is on, by its serial, on the PC:

   ```sh needs:board
   for d in /sys/bus/usb/devices/*; do
     grep -qsx a317bcbee5226d57 "$d/serial" && echo "$d bus $(cat "$d/busnum") device $(cat "$d/devnum")"
   done
   ```

   Record the bus and the device number. The device number changes when the gadget enumerates
   again after the stall, so the whole bus is captured.

### Arm the capture

5. On the PC, as root. This is the user's step, since nobody else has root on the PC. It is a module
   load on the PC: report it.

   ```sh needs:root
   modprobe usbmon
   tcpdump -i usbmon<BUS> -s 256 -C 200 -W 10 -w <capture dir>/usbmon.pcap
   ```

   `-s 256` keeps each URB's header and the first 192 bytes of its data, which is enough for the NCM
   block headers. `-C 200 -W 10` keeps a ring of ten 200 MB files. Put the capture directory on the
   PC's solid-state disk, never `/tmp`. In a second root shell, `journalctl -k -f -o short-iso >
   <capture dir>/pc-kernel.log` records the PC's view of the device going and coming back.
6. On the board, as root:

   ```sh needs:board
   NET_IF=<the gadget's NCM interface, as ip link shows it> /run/dwc2-capture.sh &
   journalctl -u lemnosd -f -o short-monotonic > /run/lemnosd-capture.log &
   dmesg > /run/dwc2-capture/dmesg-start.txt
   ```

   The capture writes its PID to `/run/dwc2-capture/pid` and the newest snapshot's name to
   `/run/dwc2-capture/latest`. Check that `latest` changes once a second before going on.

### The load

7. Start Atlas's app's camera preview at 640 px wide over the same path it used when the stall was
   seen, and hold it open: about 1.8 MB/s from the board to the PC. Within the first minute, confirm
   the rate from two snapshots ten seconds apart and record which path carried it:
   - over the Orion link, the `total_data` line in the bulk IN endpoint's file;
   - over the NCM interface, `tx_bytes` in the snapshot's `net` file.
8. Hold the load for up to 60 minutes. Touch nothing else on the board, its USB or its power.
   - If the stall comes, lemnosd's log has the `IN path stall` record. Keep everything running until
     the link is back (the PC sees the device again and the preview or the Orion session resumes), or
     for 120 s if it does not come back. Then stop.
   - If no stall comes in 60 minutes, stop and record "not reproduced in 60 minutes" with the rate
     held. The capture is still worth saving.

### Stop and save

9. On the board, as root:

   ```sh needs:board
   kill -TERM "$(cat /run/dwc2-capture/pid)"
   dmesg > /run/dwc2-capture/dmesg-end.txt
   ```

   Then stop the `journalctl` follower by its PID. The TERM makes the capture take the closing
   `regdump` and remove its PID file. `/run` is RAM: copy `/run/dwc2-capture/` and
   `/run/lemnosd-capture.log` to the PC (`scp -r` over the board's one SSH connection) before
   anything reboots the board.
10. On the PC: stop `tcpdump` and the kernel-log follower, then `modprobe -r usbmon` as root, and
    report the unload.
11. Save these as one set:
    - the board's capture directory: the snapshots, `params.txt`, `hw_params.txt`, `dr_mode.txt`,
      `regdump-start.txt`, `regdump-end.txt`, `started`, `stopped`, `dmesg-start.txt` and
      `dmesg-end.txt`;
    - lemnosd's log;
    - the PC's pcap ring and kernel log;
    - the clock readings from step 3;
    - the path and rate from step 7;
    - a short timeline: the load started; the `IN path stall` record (its monotonic time); the PC
      saw the device go; the device came back; the preview or Orion session resumed.

    Name the snapshot taken just before the record by comparing the record's monotonic time with
    each snapshot's `when` (its second line is the board's uptime). Keep everything; trim nothing.

### What the capture is read for

- **The bulk IN endpoint's file:** `DIEPCTL` (is the endpoint still enabled, is it NAKing),
  `DIEPTSIZ` (packets left in the transfer under way), `DIEPINT`, the requests still queued, and
  whether `total_data` stops while requests wait.
- **`fifo`:** the transmit FIFO sizes and starts, to see whether an IN endpoint was left with a FIFO
  of size 0 or one it shares.
- **`state`:** the global interrupt status and mask, and the non-periodic transmit status.
- **`interrupts`:** whether the controller kept interrupting or went quiet, which is the same
  question step 4 asks.
- **usbmon:** whether the PC kept submitting IN requests to the gadget's bulk IN endpoint and got no
  completions (the device stopped answering), or stopped asking. Also any error completions
  (`-71`, `-32`) or resets before the device went.
