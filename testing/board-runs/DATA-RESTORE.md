# DATA-RESTORE — Board data restore (`system.slots/1` + `slot-init`)

Status: **untested on board** (host, simulated fixture, and 23-point power-cut sweep tests pass).

## What to verify on the reference board

1. Confirm image setup:
   - `orion.conf` declares `files.root.restore = /data/.restore/incoming rw`.
   - `/data/.restore/incoming` exists with ownership `root:orion` and mode `2770`.
   - `lemnosd.service.d/slots.conf` includes `-/data/.restore` in `ReadWritePaths=`.
2. Backup `/data/app`, `/data/calibrations`, and `/data/orion` to a tar on the host PC, compute its
   SHA-256 and size, and write `restore.json` (`{"tar":"...","sha256":"...","size":N,"source_serial":"<serial>"}`).
3. Upload the tar and then `restore.json` to `roots/restore/` via Orion file delivery.
4. Call `lemnos-ctl call slots restore_stage false`:
   - Confirm JSON reply reports `has_calibrations`, `other_board`, `members`, `bytes`, `dirs`.
   - Confirm `/data/.restore/incoming/` is cleared (tar and `restore.json` removed; `.orion/` intact).
   - Confirm `/data/.restore/staged/RESTORE` is present and `/data/app`, `/data/calibrations`, `/data/orion`
     are untouched.
   - Confirm `lemnos-ctl call slots accept 1024` is refused (`BUSY`, one change per boot).
5. Reboot (`lemnos-ctl call reboot reboot`):
   - Confirm `slot-init` logs `slot-init: data restore: applied` before `switch_root`.
   - Confirm live `/data/app`, `/data/calibrations`, `/data/orion` hold the restored files and
     `/data/board/slots/` is untouched.
   - Confirm `/data/.restore/prev/` exists before boot-good and is removed once the boot is marked good.
   - Confirm `lemnos-ctl call slots restore_status` reports `state: "applied"` across reboots until
     `lemnos-ctl call slots restore_ack` clears it.
   - Confirm `lemnos-ctl call slots boots` records the restore outcome in the boot history.
6. Repeat with a backup carrying a different `source_serial`:
   - Verify `/data/calibrations` is held back when `other_board_calibrations = false`, and applied
     when `other_board_calibrations = true`.
7. Simulate an unconfirmed boot (reboot before boot-good):
   - Verify the next boot moves `/data/.restore/prev/` back into place and reports `rolled-back`.
