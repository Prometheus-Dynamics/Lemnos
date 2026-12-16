# USB-IN-STALL: the gadget's stall watch on the reference board

Status: untested on board. Step 5, the wedge's capture, ran on Raze #2 on 2026-12-05: no stall in
the 60-minute hold; one stall came 4 minutes before the arm and the board recovered it by itself.
Step 6, the sibling port's trigger, runs in the round 11 slot (both Razes); its results are pending. Step 7, the always-armed register record: item 1 passed on Raze #2 (dev.1156); items 2 and 3 wait for the first stall the board sees. The watch's logic is proved by the driver's unit tests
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
board, and nothing but a normal user's reads on the PC.

## 5. The wedge's capture: dwc2 debugfs and the PC's view (Raze #2)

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
- On the board, as root, `scripts/dwc2-capture.sh` snapshots the controller's debugfs once a second,
  keeping the last 180.
- On the PC, as a normal user, `scripts/pc-usb-watch.sh` reads the gadget's sysfs files and its
  NCM interface's counters once a second, and `journalctl -k` gives the PC kernel's view of the
  device going and coming back. Nothing on the PC needs root.

The stall watch takes the gadget down within seconds of the stall and brings it back, so a single
read after the fact would miss it. The ring keeps the minutes before and after.

### Before

1. On the board, as root, mount debugfs if it is not mounted, and check that the controller's
   directory is there. The round 9 image's kernel has `CONFIG_DEBUG_FS=y` (set by HeliOS for this
   run) and does not mount debugfs at boot.

   ```sh needs:board
   grep -q ' /sys/kernel/debug debugfs ' /proc/mounts || mount -t debugfs debugfs /sys/kernel/debug
   ls /sys/kernel/debug/usb/
   ls /sys/kernel/debug/usb/1000480000.usb/
   ```

   The last listing has `state`, `fifo`, `regdump`, `params`, `hw_params`, `dr_mode`, `testmode`
   and one file per endpoint (`ep0`, `ep1in`, `ep2out` and so on). Never write to `testmode`: it
   puts the port in a USB test mode. If the mount fails or the directory is not there, save the
   output and `grep debugfs /proc/mounts`, and stop: the image is not the one this step needs. The
   mount is left in place after the run; the next boot does not have it.
2. Copy `testing/board-runs/scripts/dwc2-capture.sh` to the board as `/run/dwc2-capture.sh` over the
   board's one SSH connection, and check its sha256 against the repository's copy. It uses only the
   board's applets. Its PC rehearsal (`scripts/rehearse/dwc2-capture-rehearse.sh` with the
   `board-x86` busybox from `build-d12-busybox.sh`) passed at the commit that added it.
3. Note the two clocks, so the board's and the PC's times can be lined up: `date -u` on the board and
   on the PC, one after the other, and `cat /proc/uptime` on the board.
4. On the PC, find the gadget by its serial, and note where it is and the NCM interface it has:

   ```sh needs:board
   for d in /sys/bus/usb/devices/*; do
     grep -qsx a317bcbee5226d57 "$d/serial" && echo "$d device $(cat "$d/devnum") speed $(cat "$d/speed")" && ls "$d"/*/net
   done
   ```

   The device number changes when the gadget enumerates again after the stall, so the watch finds
   it by its serial every second.

### Arm the capture

5. On the PC, as a normal user, into a capture directory on the PC's solid-state disk (never
   `/tmp`):

   ```sh needs:board
   testing/board-runs/scripts/pc-usb-watch.sh a317bcbee5226d57 <capture dir>/pc-usb.log &
   journalctl -k -f -o short-iso > <capture dir>/pc-kernel.log &
   ```

   Each line of `pc-usb.log` has the time to the millisecond, then the gadget's sysfs path,
   `devnum`, `speed` and `urbnum` (every URB the PC has submitted to it), and its NCM interface's
   receive and send counters. A second with no device says `absent`. The rehearsal
   (`scripts/rehearse/pc-usb-watch-rehearse.sh`) checks it against a stand-in sysfs. Check that a line
   comes each second before going on.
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
10. On the PC: stop `pc-usb-watch.sh` and the `journalctl` follower by their PIDs.
11. Save these as one set:
    - the board's capture directory: the snapshots, `params.txt`, `hw_params.txt`, `dr_mode.txt`,
      `regdump-start.txt`, `regdump-end.txt`, `started`, `stopped`, `dmesg-start.txt` and
      `dmesg-end.txt`;
    - lemnosd's log;
    - the PC's `pc-usb.log` and `pc-kernel.log`;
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
  question the stall record's interrupt count asks (step 4 of "What to check").
- **`pc-usb.log`:** whether `urbnum` kept rising while the NCM interface's `rx_bytes` stood still. If
  so, the PC kept asking and the device stopped answering. If both stood still, the PC stopped
  asking. Also the second the device went `absent`, and its new device number when it came back.
- **`pc-kernel.log`:** the PC kernel's lines about the device before it went: resets, `cdc_ncm`
  errors, the disconnect, and the enumeration that followed.

## 6. The sibling port's trigger (Raze #1 and Raze #2)

Approved by the coordinator on 2026-12-05. Atlas runs it with both Razes on the PC's hub 1-4, under
the bench's locks for both boards.

What it is for. Step 5's set put Raze #2's 21:22:30Z stall right after Raze #1, on port 1-4.1 of the
same hub, went off the bus at 21:22:16Z (its reboot into a new slot). Raze #2's transmit count stopped
between about 21:22:15 and 21:22:20Z: the watch needs three standing checks 5 s apart. A second event
on 1-4.1 at 21:24:46Z brought no stall, and the morning's stall came with no event on the hub's
ports. So the sibling lead is 1 of 2. This step asks it 20 more times: Raze #1's device goes off the
bus for 2 s and back for 20 s while Raze #2 carries the preview, with step 5's capture armed. If a
stall follows, the board's snapshots and the PC's `urbnum` say which side stopped (see "What the
capture is read for" above).

### Set up

1. Raze #2: step 5's items 1 to 7, unchanged (the PC watch for `a317bcbee5226d57`, `journalctl -k`,
   the board's capture with `NET_IF`, lemnosd's log, the 640 px preview, the rate checked).
2. The PC: a second watch for Raze #1, into the same capture directory, so its comings and goings are
   timed to the millisecond beside Raze #2's:

   ```sh needs:board
   testing/board-runs/scripts/pc-usb-watch.sh 0708c973b00a37bc <capture dir>/pc-usb-raze1.log &
   ```

3. Raze #1, as root: find its controller's name, then put the script in `/run` and check it:

   ```sh needs:board
   ls /sys/class/udc
   ls -l /sys/class/udc/1000480000.usb/soft_connect
   sha256sum /run/sibling-port-cycle.sh
   ```

   The name is `1000480000.usb` on both Razes; if `ls` shows another, give it as `UDC=` below. The
   `soft_connect` file is write-only (`DEVICE_ATTR_WO` in the UDC core), so it is listed, not read. Compare the
   sha256 with `testing/board-runs/scripts/sibling-port-cycle.sh` at the rev under test.

### The cycles

4. Raze #1, as root, from its Orion root shell. The script runs as a transient unit, because Raze #1's
   Orion link runs over the same USB port and goes down at each disconnect:

   ```sh needs:board
   systemd-run --unit=r10-sibling-cycle /run/sibling-port-cycle.sh
   ```

   It writes, 20 times, `disconnect` to `/sys/class/udc/1000480000.usb/soft_connect`, waits 2 s,
   writes `connect`, and waits 20 s: about 7.5 minutes in all. Each write is logged in
   `/run/sibling-cycle.log` with the UTC time and the uptime. The same writes by hand, if a single
   one is wanted:

   ```sh needs:board
   cat > /sys/class/udc/1000480000.usb/soft_connect <<EOF
   disconnect
   EOF
   sleep 2
   cat > /sys/class/udc/1000480000.usb/soft_connect <<EOF
   connect
   EOF
   ```

   The board's PATH has no `echo`; `cat` with a here-document writes the word and its newline, which
   the kernel accepts. However the unit ends (the last cycle, or `systemctl stop r10-sibling-cycle`,
   which sends TERM), it writes `connect` last, so Raze #1 is never left off the bus. The rehearsal,
   `scripts/rehearse/sibling-port-cycle-rehearse.sh BUSYBOX WORKDIR`, runs it with the board's applets
   only against a stand-in file: the order of the writes, the log lines, `connect` after a TERM while
   off the bus, and exit 2 for a controller that is not there.
5. Touch nothing else on either board, the hub or their power while it runs. When `/run/sibling-cycle.log`
   ends with `done: 20 cycles`, wait 60 s more with the preview still open, then stop Raze #2's
   capture and save as in step 5's items 9 to 11. Add to the set:
   - Raze #1's `/run/sibling-cycle.log` and its lemnosd journal for the run;
   - `pc-usb-raze1.log`;
   - the unit's end: `systemctl status r10-sibling-cycle` (it should have exited 0).

### What the cycles are read for

- For each `disconnect` in `sibling-cycle.log`: whether Raze #2's lemnosd logged an `IN path stall`
  within the next 20 s, and whether Raze #2's `pc-usb.log` shows `rx_bytes` standing still in that
  window. A count of stalls out of 20 is the answer to the sibling question; 0 of 20 makes the lead
  weak.
- For a stall: Raze #2's snapshots from the second before the `disconnect` to the record, read as in
  step 5; and whether Raze #2's `urbnum` kept rising while its `rx_bytes` stood still (the PC kept
  asking) or both stood still (the PC stopped asking).
- `pc-kernel.log`: any line about 1-4.2 while 1-4.1 came and went (resets, errors), and the hub's own
  lines.

## 7. The always-armed record (any reference board with the module loaded)

Untested on board. From this rev each check of the stall watch reads the dwc2 controller's global,
device and endpoint registers through the kernel module's look request (the list is
`[controllers.usb.look]` in `socs/bcm2712-rp1.toml`: never GRXSTSP, never the host-mode window), into
a ring of the last four. At a stall the record has, after the notes of step 3, an `IN path stall:
when a check last saw the sent count move` note (seconds on the monotonic clock) and, before the
gadget's reason, `controller record:` lines:

- `look N of 4, at T s:` then every register as `NAME=0x…`, oldest look first. The look at the
  stall's last check is the last of the four.
- A look refused is `not read:` with why: runtime-suspended or the clock gated (PCGCTL bit 0 or 1
  set), no `CAP_SYS_RAWIO`, or a module without the request.
- `read twice, 1 ms apart, at the stall: DSTS=0x… then 0x…`: the frame number (bits 21:8) moving
  means start-of-frame packets still arrive, so the host is still on the bus; standing still means
  they stopped.

What to check, with the board's next image and nothing else changed:

1. `lemnosd` holds `CAP_SYS_RAWIO`, which every look needs (the unit at this rev keeps it). lemnosd
   prints nothing about looks at start: a refused look shows only inside a record. So read the
   capability itself, as root: `systemctl show -p MainPID lemnosd`, then `cat /proc/<that
   pid>/status`. Its `CapEff` line has bit 17 set (`0000000000020000`, the one capability the
   daemon keeps). Without it every look in a record reads `not read: the daemon lacks
   CAP_SYS_RAWIO`.

   Ran on Raze #2 on 2026-12-05 (image dev.1156, `lemnosd` and `lemnos.ko` at `67152c12`, by
   Atlas): `CapEff` 0x20000, the module loaded with 13 users, the gadget running Ok 107 ms after
   its bind. Item 1 passed.
2. A forced record: none can be made without a stall, so the first stall the board sees is the check.
   Its record has four `look` lines, each with 99 registers, and the `read twice` line.
3. Read it with step 5's questions: DIEPCTL/DIEPINT/DIEPTSIZ of the NCM IN endpoint over the four
   looks (an IN token seen with nothing sent, a transfer size that stays, a NAK set by software),
   GINTSTS and GINTMSK, DTXFSTS of the endpoint (FIFO space that stays full), and DSTS.

The record needs no debugfs and nothing armed by hand, so step 5's capture is no longer needed to
see the controller at a stall.
