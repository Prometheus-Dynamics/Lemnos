# GROW: the data partition grows on a first boot

Status: **partial on Raze #2** (first-boot auto-grow + watchdog cadence verified on eMMC; offline
`e2fsck -fn` and second-boot no-op wait for a clean power cycle when supply >= 4.7 V; power-cut
mid-resize remains untested on board). The QEMU checks in `testing/qemu/run-grow-live.py` (MBR and
GPT) cover the cut points on NVMe-backed QEMU.

## What the board check must show

A card or eMMC built with the image builder's data partition (4 KiB blocks, `bytes_per_inode` 16384, the
filesystem grown online through meta_bg) is first booted with `grow_data` on (the default) and:

1. the first boot grows partition 2 to the end of the card (MBR or GPT, whichever the card carries), with one
   `grow-init`-style line of `info`: `grow_state` goes `pending`, `resizing`, then `none`;
2. `e2fsck -fn` run on the partition after the boot (a clean power-off first) exits 0;
3. a second boot finds nothing to do: `grow_state` `none`, no baseline record left under `board/slots/grow`;
4. the probe on the watchdog keeps its cadence through the resize (no watchdog reset, the tick never blocks).

Power-cut point: a power cut mid-resize on the card is the one check the QEMU run cannot make on a real
device's write behaviour. The GPT order is safe only if the card writes one sector whole on a cut. That is
not measured, and it is what this board check must confirm before the grow is called safe on hardware.

## Record

Write the result to this file under `## Result` with: the board, the card's size and vendor, the table kind,
`info` before and after, the `e2fsck` exit, the boot count, and the resize time from the driver clock.
Do not record a result that was not run. If it was not run, leave the status line as it is.

## Result

### 2026-12-03 (Raze #2 — first-boot auto-grow on freshly flashed eMMC)

- **Board & image**: Raze #2 (`raze-e5226d57`, serial `a317bcbee5226d57`, kernel `7.3.5-v8`,
  `boot_id` `b1a877ca-0db0-458b-8d0e-cdc1fce0ae51`, slot `raze-bench-2026.1.0-dev.1879-76ed357a`,
  Lemnos `46143a55`, `throttled=0x0 none`).
- **Medium & table**: eMMC `BJTD4R` (`manfid=0x000015`, `oemid=0x0100`, `date=01/2024`,
  `61,071,360` sectors = `29.12 GiB`), **MBR** (`0x55aa` at `0x1fe`; partition 1 type `0x0c`
  start `2048` size `161,792`; partition 2 type `0x83` start `163,840` size `60,907,520`, end
  `61,071,360` == disk size).
- **Step 1 (first-boot grow)**: **PASS.**
  - `[4.734485] localhost slot-init: the data partition's grow: grown`
  - `/data/board/slots/grow-state`: `grown`
  - `df -h /data`: `/dev/mmcblk0p2  28.6G  34.1M  28.5G  0% /data` (`29,970,528` 1K-blocks)
  - `lemnos-ctl call slots info`: `"grow_state":"none"`, `"booted_medium":"emmc"`, `"default_signature":"verified"`
- **Step 4 (watchdog cadence through resize)**: **PASS.**
  - `[4.734278] slot-init: watchdog armed: 15 s (asked for 15 s)`
  - `[4.734546] watchdog: watchdog0: watchdog left running`
  - `[5.989053] lemnosd: root phase: watchdog: /dev/watchdog0: held across the drop and fed`
  - `/sys/class/watchdog/watchdog0/{timeout,timeleft,state}` = `15`, `8`, `active`; 0 resets.
- **Steps 2 & 3 (`e2fsck -fn` after clean power-off, second-boot no-op)**: not run yet (`ina2xx`
  `bus_voltage = 4.503 V < 4.7 V`, so reboot was skipped on this pass). Power-cut mid-resize also
  remains untested.
