# USB-LINK-WEDGE: the off-board reproduction, 10 runs

The board's wedge (image e199fcb9): a daemon restart while the comm core held the gadget's FunctionFS
endpoint pair, then about 38 s later the host's NCM transmit timed out and ACM went silent, the device still
enumerated, and a power cycle was needed. This record is the QEMU reproduction: the harness
(`testing/qemu/run.sh --only orion-link`, `testing/crates/orion-link-check`) on a stand-in service manager with
`dummy_udc`, not a board and not real USB. Not a board run: no hardware was touched.

## The harness for these runs

Step 7 of the check restarts the daemon ten times with a TCP connection over the link and a paced Orion session
through the comm core (which holds the pair). USB-LINK-WEDGE adds one more restart after them, the held-pair
restart, and then a 90 s watch (`held_restart_tail`, `testing/crates/orion-link-check/src/main.rs`):

- the start: UDC state, whether the daemon's description says the pair is lent, and the bridge's offer count;
- the restart: UDC state at the moment the restart begins;
- each second for 90 s: the age of the last Orion pong, of the last Orion ping sent, and of the last TCP echo
  (the TCP echo goes every 50 ms over the link; the Orion ping every 100 ms);
- the first second with a silence over 2 s on either channel (the first silence, recorded, and a failed check);
- UDC at +30, +60 and +90 s;
- after the watch: the pair is lent again, and the offer count did not change.

The Orion pong and ping lines come from the host session (`host: round trip`, `host: ping sent:`); the ping line is
new in `host.rs`, the echo accessor is `Stream::last_echo` in `net.rs`. Each run also had `LINK_CHECK_TRACE=1`.

Two earlier attempts did not reach the guest (a missing `bindgen` on the unit's PATH, then the copied kernel's
build stub); they are not counted. Runs made before the tail was added (the first loop) are not counted, and none is
in the table. Runs 1 and 2 of the table are the first two tail-enabled runs; run 2 was stopped only at the loop, not
the unit, and finished with rc 0. Runs 3 to 10 were started through `wrun.sh`, 60 s apart; run 4 waited about 20 min
for a landing train to end.

## The 10 runs

Kernel: the lander's cached QEMU kernel for `testing/qemu/kernel.config` (key `0ad28052acee0b24`), copied under
the cache (`/mnt/nvme-wd/lemnos/cache/usb-wedge-qk`), its modules kept under
`/mnt/nvme-wd/lemnos/cache/usb-wedge-modules`. Lander cache read-only (lock held shared on the copy).

Every run: the `--only orion-link` stanza passed (rc 0), including step 7's ten restarts and step 8's kills, and the
tail's checks passed (no silence, the pair lent again, no second offer, the daemon stopped on SIGTERM).

| Run | Result | Wall | First silence over 2 s | UDC at start / restart / +30 / +60 / +90 s | Pair lent before / after | Offers before / after | Max orion pong / ping sent / TCP echo age in the tail (ms) |
|---|---|---|---|---|---|---|---|
| 1 | pass | 324 s | none | set / set / set / set / set | true / true | 1 / 1 | 123 / 121 / 83 |
| 2 | pass | about 5 min | none | set / set / set / set / set | true / true | 1 / 1 | 117 / 152 / 55 |
| 3 | pass | 190 s | none | set / set / set / set / set | true / true | 1 / 1 | 116 / 124 / 58 |
| 4 | pass | 1324 s (waited for a landing train) | none | set / set / set / set / set | true / true | 1 / 1 | 143 / 122 / 65 |
| 5 | pass | 220 s | none | set / set / set / set / set | true / true | 1 / 1 | 172 / 194 / 106 |
| 6 | pass | 217 s | none | set / set / set / set / set | true / true | 1 / 1 | 130 / 122 / 59 |
| 7 | pass | 201 s | none | set / set / set / set / set | true / true | 1 / 1 | 135 / 132 / 72 |
| 8 | pass | 210 s | none | set / set / set / set / set | true / true | 1 / 1 | 136 / 126 / 74 |
| 9 | pass | 201 s | none | set / set / set / set / set | true / true | 1 / 1 | 135 / 115 / 58 |
| 10 | pass | 202 s | none | set / set / set / set / set | true / true | 1 / 1 | 154 / 122 / 56 |

The ages are the per-second samples (90 per run). Run 1 is the first run of the tail build; its restarts and
checks match the others.

## What was seen

- No silence over 2 s on either channel in any of the 10 runs, in the 90 s after the held-pair restart.
- UDC stayed set (bound to `dummy_udc.0`) at the start, at the restart and at +30, +60 and +90 s in every run.
- The comm core's pair stayed lent across the restart (true before and after) and the bridge's offer count did
  not change (one offer, none after), so the endpoints were not re-offered.
- No `ran past` line and no FAIL line inside any tail window in any run (checked between `tail: restart at` and
  `tail: no silence`). Step 5's stuck call prints `ran past` lines earlier in each run, by design.
- Every per-second age stayed under 200 ms; the largest was 194 ms (run 5, ping).

## Not reproduced

Ten runs, no reproduction. The board wedged about 38 s after a restart; the watch covers 90 s, so a wedge at that
point would have shown as a silence in the tail. None did. This is a valid result, and it does not clear the board:
the QEMU path is `dummy_udc` on `dummy_hcd`, the host is an emulated session in the same guest, and there is no real
host controller, no NCM driver on a real bus, and no hub or supply. The October stall (board TX dead, RX alive,
host not issuing IN tokens) and its suspected bench hub/supply cause are not reproduced here.

GADGET-STUCK-RECONNECT is blocked on the cause or its reproduction attempt (TODO.md). This record is the attempt;
its cause is not found in QEMU.
