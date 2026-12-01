# What is still open

This is what is not done on `next`, as of tip afdfc0af (2026-11-30). It is read from the tree, the
lander logs and the board-run records. An entry leaves this file when its work is merged and shown.
Items dropped on purpose are not listed here, except those under **Dropped** below, which say why. Items parked for later are in
[`PARKED.md`](PARKED.md). The IDs in backticks are the planning IDs.

States: **in progress** (a session has it now), **next** (not started, no blocker), **blocked** (the
one thing it needs is named), **parked** (in `PARKED.md`).

## Gadget, bridge and lane (2026-11-23 rulings)

- [ ] `SYSTEM-STATS` (next): the scope is not written down; name it when it is picked up.
- [ ] `NO-BLOCKING-CALLS` (a) (next): the scope is not written down; name it when it is picked up.
- [ ] `GADGET-WAIT-NOT-POLL` (in progress): usb-gadget waits on the function's descriptor, not its 20 ms ep0
      poll and 1 ms idle data-stream poll. Then say what a camera stream costs in wakes per second.
- [ ] `LANE-ONE-WAKE` (next): one lane-thread wake per call (`engine/host/src/lane.rs`). Land it apart
      from the other rows and report the per-call cost before and after. Also find the caller of the
      ~297,000 lane calls seen between rounds while the link pair was lent (open, unexplained).
- [ ] `READ-WHEN-WATCHED` (blocked: the Orion pin move to `a3e42986` (I99); `origin/next` pins Orion at
      `172054f4`): a device's values are read only while its Orion topic has a subscriber. Give values
      topics an `expiry_ms`.
- [ ] `USB-LINK-WEDGE` (next, real USB only): the 10-run off-board QEMU reproduction ran with no wedge
      (`notes/USB-LINK-WEDGE.md`). That is `dummy_udc` and an emulated host: QEMU evidence only, not a
      close. Open for real USB, the October hub and supply stall on board #2.
- [ ] `FFS-HELD-ERRNO` (next): case 6 prints the errno; `docs/wire.md` and `R1f.md` name EBADFD where
      `ESRCH` was seen; a same-namespace enable refusal says "still held".
- [ ] `HEALTH-UP` (next): the scope is not written down; name it when it is picked up.
- [ ] `SAMPLE-RETRY` (next): the scope is not written down; name it when it is picked up.
- [ ] `BRIDGE-ENV-DOC` (next): `lemnos-ctl --bridge-env` writes only LINKS, FILES and STREAMS. The docs
      say it is a fragment to assemble after the env example, or the tool writes the whole file.
- [ ] `validate --root` (next): the validate step gains a root option.
- [ ] `LOG-LEVEL` (next).
- [ ] `SIM-CAMERA-CONTRACT` (in progress): `sim.camera/1` puts the camera simulation's switches on
  the socket. The switches are per camera. The law table goes in `docs/testing.md`.
- [ ] `SHARED-BE` (next, after `SIM-CAMERA-CONTRACT`): two cameras' jobs through one PiSP back end.
  The lend takes more than one source, and `IspJob` gains `lent_source` (added). validate refuses
  more than 4 devices linking one back end. A sim test pauses cam1 and cam0 holds its full rate.
- [ ] `JOB-BELL` (next, after `SHARED-BE`; part 2 of `GADGET-WAIT-NOT-POLL`): a new wire part with a
  feature bit, and a new open frame. JobPoster rings the host doorbell. It is tested old consumer
  with new host and new consumer with old host, and lands on its own.
- [x] `USB-IN-STALL` (now; the 2026-11-30 reorder puts flashing first): the gadget's IN path can
  wedge with nothing said. The controller stays configured, no unbind comes, and nothing the board
  sends reaches the host. Seen twice on the reference board's dwc2 on 2026-11-30, and in the earlier
  image's stall watch. Today the driver re-enables only when an enable fails or the controller lets
  go (`drivers/usb-gadget`). The fix:
  - While configured and with carrier, the driver checks the NCM interface. Output is waiting or a
    probe was sent, and its transmit count does not move: that is a strike. Three strikes in a row
    disable and enable the gadget under the existing backoff (8 s cap, never gives up; no per-boot
    cap).
  - The evidence the daemon's user can read is logged and named in health: the interface counters,
    the controller's state, and its interrupt line from two checks apart. The root-only dwc2
    debugfs stays out.
  - Proof: unit tests on the driver's fake function, and a QEMU stand-in that fails like dwc2 (a host
    side that claims the interface and never reads, so IN never completes while configured). Board
    check in `testing/board-runs/`.
- [x] `FLASH-INDICATOR` (after `USB-IN-STALL`): the ring shows the flash phases the PC side sends
  over the link, with phase and percent, using the approved table. Waiting, connected, backing up,
  erasing, writing (the breathing rate rises with %), verifying, done, and the error looks (link
  lost, write failed, verify mismatch, image refused). Never off, no hard blinks. Size and the call
  shape go to the coordinator first.
- [ ] `CONTROLLER-RESTART-LOOP` (after `FLASH-INDICATOR`; from t86's red on 2026-12-01): a driver the
  host restarts again and again (a call past its deadline taken as hung, a bind refused, a panic) logs
  "running ok" each time and nothing flags it. In t86 the fan controller was restarted every few
  seconds and never reached its curve, and nothing said so. A slow I2C hwmon write on a board could do
  the same.
  - In the host, for every device (the engine knows no kinds): count restarts per device in a
    window. More than `restart_warn` in `restart_window_s` (defaults 5 in 60 s, board-file `[host]`
    keys) sets the device's health `Degraded`, naming the count, the window and the last cause
    ("restarted 6 times in 60 s: a call ran past its 1000 ms deadline"). The warning clears once a
    whole window passes without a restart.
  - The same line goes to the journal once at warning level when the count crosses, and once when it
    clears, not per restart. Health already rolls up to the devices that use it and to the board
    check, which reads `list`. Tests on the sim with a driver that blocks past the deadline:
    degraded with the reason, cleared after a quiet window, one warning line each way.
  - Measure, do not guess: on the board, time the fan chip's and the INA238's hwmon writes and reads
    over I2C (p50, p99, max over a few minutes, idle and under load). Check the call deadline against
    the max with at least 4x margin, and write the numbers and the margin in `docs/daemon.md`. A
    board run under `testing/board-runs/RESTART-LOOP.md`. Until it runs, this part is "untested on
    board".
- [ ] `SIM-STARTS` (after `FLASH-INDICATOR`; first of the four sim rows, then `SIM-BUFFERS`,
  `SIM-IDENTITY`, `SIM-UNLINKED`, each its own small landing; a consumer's move off its own sim
  waits on all four): `lemnos-camera-sim`'s receiver stand-in never calls
  `StreamEndpoint::publish_start`. A real receiver raises a frame start (rp1-csi2's FRAME_SYNC) and
  then the frame or its failure. Add a `SimBuilder` switch, per camera, that publishes a start at each
  frame's start and the frame one interval later, and an abandon switch (`n`: sequences `n-1`,
  `2n-1`, ... fail after their start). Consumer test: `crates/core/lemnos/tests/starts.rs` at its
  `d90b1e47`. Same landing, the host side: `publish_start` (engine/host stream endpoint) writes start
  records and rings the doorbell whether or not the attached client negotiated `FRAME_STARTS`.
  Gate both on the negotiated bit: a client that didn't ask gets no start records and no extra
  wake. Test: a client without the bit wakes once per frame.
- [ ] `SIM-BUFFERS` (after `SIM-STARTS`): the receiver's frame stream buffer count per instance
  (`SimBuilder::receiver_buffers(n)` or per camera), as a board's stream `buffers` setting is.
  Consumer tests use 12 to check hold limits (`crates/core/lemnos/tests/hold.rs`).
- [ ] `SIM-IDENTITY` (after `SIM-BUFFERS`): the synth sensor's `identity` (the name the kernel gives
  it) and the receiver's `source` (the sensor wired to it; empty: nothing wired), both optional and
  `NOT_SUPPORTED` when not set, as rp1-csi2 answers `source`. Consumer test:
  `crates/camera/native/tests/discovery.rs` (match, mismatch, empty source, identity not supported).
- [ ] `SIM-UNLINKED` (after `SIM-IDENTITY`): a camera's sensor left unlinked (it gives no chain),
  and an extra unlinked receiver listed before the linked one, so a tool that takes the first
  receiver is caught. Consumer tests: `discovery.rs` and the native tests.
- [ ] `GADGET-ENDPOINT-BUDGET` (after `FAKE-CSI2-NO-ADDR`): the composition's endpoints are counted
  against the controller's when the board file is read, and an over-budget composition is refused by
  name. The earlier image instead fell back to a composition without its second ACM; here the board
  file stays the authority.
- [ ] `FAKE-CSI2-NO-ADDR` (after `SIM-UNLINKED`; ahead of `GADGET-ENDPOINT-BUDGET`): the QEMU fake receiver
  (`testing/qemu/test_block/block_csi2.rs`) raises a frame start whatever ADDR0 holds. The board raises
  none while ADDR0 is 0, and its frame counter does not move (`testing/board-runs/D5.md`, "Nothing armed,
  nothing seen"). So the fake shows a dropped start (the driver counts `dropped` and `frames`, and the
  sequence skips one) where the board shows nothing. Make the fake match the board. Move
  `rp1-csi2-check`'s two drop cases ("a frame start with no buffer armed is dropped", "a frame start
  with no job is dropped") to the board's accounting: no start, no count, no gap in the sequence.
  Question to answer in this row, with what the hardware allows: on the board a frame lost for want of
  a buffer shows in no counter, so a consumer cannot tell the sensor's frames were lost. Can the driver
  see it another way, for example a gap between frame-start times of more than 1.5 frame intervals,
  and count it as `dropped_no_buffer`? If it can, that goes in with the fake fix. If it cannot, the
  documents say that `dropped` undercounts on hardware.
- [ ] `STREAM-DROP-CLOSE` (after `GADGET-ENDPOINT-BUDGET`; then G3/G6/G7/G8, G5, G4): a `FrameStream` that is dropped and
  not closed is closed only with its client's next write (`engine/client/src/holds.rs`). A client
  that drops a stream and goes quiet holds it BUSY for as long as it stays connected, and a second
  client's open is refused. The drop sends the close at once when the client's session is free
  (try-lock, never blocking). A call that waits while it holds the session sends queued closes each
  time it wakes. A test against an in-process lemnosd: client A drops a stream and stays connected
  and idle, client B opens it (BUSY before the fix, granted after). Also the drop while another
  thread waits on client A. Size: small, client-only, no wire change. Risk: lock ordering and
  re-entry from a callback. Approved with conditions, all part of this landing:
  (1) a test that drops a stream inside a callback the session calls, or, if there is no such
  callback, the commit says so;
  (2) a wait path that holds the session across its sleep is fixed here, covered by the second case;
  (3) `docs/client.md` says a bare `Session`'s owner is its only writer, so it closes explicitly.
- [ ] `SIM-MEMORY-ISP` (low; after the current list, G4 last): memory-fed ISP sims for K230 and
  RK (rkisp) in `lemnos-camera-sim`, built like `SimBuilder::pisp()`. A consumer's camera tests move
  onto `lemnos-camera-sim`; its own `job_isp` (memory-fed ISP sims for those two) has no Lemnos
  counterpart yet and stays on the consumer's side until this lands, then is deleted there.
  Simulated silicon is Lemnos's. The consumer's sim and tests, at its `d90b1e47`:
  `crates/camera/sim/src/job_isp.rs` (`SimJobIsp`; its `memory.rs` helper stays there),
  `crates/isp/k230/tests/isp_sim.rs`, `crates/isp/rkisp/tests/job_sim.rs` (four call sites, all in
  those two). `job_isp` was written before either block's memory-fed path ran on a board: where it is
  looser than the hardware, match the hardware; the consumer's tests follow. On landing, name the
  tests that must change.
- [ ] `COMPAT-PER-METHOD` (next after `TRIAL-GIVE-BACK`, ahead of `CONTROLLER-FAKES-STARVED`; found
  on a board run 2026-12-01): the client's bind check (`engine/client/src/bind.rs`) refuses the whole
  contract when one method, or one added field of one method, is missing on the device, so a newer
  client cannot open a device on an older daemon even for the methods both have (the stream replay's
  open of `camera.isp/1` was refused for `lent_sources` of `info`, which it never calls). Keep the
  base hash check at open; record per method whether it is there with the same shape and every added
  field, and refuse only a call to a method that is not, with the same named error
  (`MethodMissing`, `MethodShape`, `FieldMissing`) at the call. Blocking, async and polled clients
  alike, and the generated stubs. Tests: a client with a method and a field the device lacks opens
  it, calls the shared methods, and gets the named refusal on the others; docs/writing-a-driver.md's
  compatibility section says so.
- [ ] `CONTROLLER-FAKES-STARVED` (after `COMPAT-PER-METHOD`): a fan controller rebound while a
  temperature input is off did not bind (a need whose device is not running refuses the bind) and
  the drop had handed the fan back to its baseline, a fixed duty on the board (pwm1 255 manual on
  B12); a rebind at 70 C dropped the duty to the curve at once. Approved: `#[needs(may_be_down)]`
  (the route is handed over at bind, calls answer `NO_DEVICE` until the device runs; not carried in
  a package's table), the controller's inputs marked so; a controller starts at full duty and slews
  down; a drop with an input failed releases the fan (full duty) instead of handing it back. Tests in
  `service/lemnosd/tests/controller_on_fakes.rs` that fail before.
- [ ] `INA-BUS-HEALTH` (after `CONTROLLER-FAKES-STARVED`; from a board's supply sagging to a reset
  under load on 2026-12-01): the ina2xx driver's `bus_warn_below_v`, `bus_warn_above_v` and
  `current_warn_above_a` only set the items' warning limits, and the chip is read only when asked.
  Sample the bus and current once a second on the host's tick; health `Degraded` while a reading is
  past its limit, naming the reading and the limit ("bus 4.34 V, under its warning of 4.60 V"),
  cleared after a few seconds back inside so it does not flap. A warning only: nothing is switched or
  throttled. Same keys, so a board file that sets them now needs no change. Tests on the sim chip.
- [ ] `DATA-RESTORE` (after `CONTROLLER-FAKES-STARVED`; the PC side drives it, the board side is
  ours): put a backup of the board's app data back, taken earlier as a tar of `data/` through
  Orion's `offers.file` and kept on the PC. Only on a user's ask.
  - **What is restored:** `/data/app`, `/data/calibrations`, and `/data/orion` when the backup has
    it. Never the slots state, boot history, boot dirs or machine identity: a tar member outside
    the three is refused, not skipped, and the refusal names it.
  - **Stage (board running, its slot unchanged):** Orion writes the tar into
    `/data/.restore/incoming/` (a dir the unit grants it). A `system.slots` call `restore_stage`
    checks it and unpacks it to `/data/.restore/staged/`. The check covers: regular files and dirs
    only (no links, devices or fifos), no `..` or absolute paths, its size against the free space
    with the current copy kept, and the tar's sha256 against the one the call names. It then writes
    `staged/RESTORE` (source board serial, sha256, member count, bytes) and fsyncs it. A second
    stage replaces the first; `restore_cancel` drops it. Nothing under the live dirs is touched.
  - **Apply (next boot, in slot-init, before `switch_root`):** nothing else runs yet, so no app
    writes during it. slot-init only renames, all on the one ext4. It writes a journal
    `/data/.restore/journal`, moves each live dir to `/data/.restore/prev/`, moves each staged dir
    into place, then marks the journal done. A power loss mid-way is finished or rolled back from
    the journal at the next boot, so the set lands whole or not at all. No tar code goes in the
    initramfs. lemnosd with apps stopped was the alternative. It is not cleaner: lemnosd does not
    own the apps' lifecycle, and slot-init already mounts the data partition first.
  - **Kept or dropped as one unit:** `prev/` is kept until the boot is marked good. A boot that
    falls back drops the restore: slot-init moves `prev/` back. The outcome (applied, rolled back,
    refused and why) goes in the boot's history, and `restore_status` reports it.
  - **Another board's backup:** the serial in `RESTORE` differs from this board's. `/data/app` and
    `/data/orion` are applied. `/data/calibrations` is per board (its sensors, its optics), so it
    is staged but not applied unless the call names `other_board_calibrations = true`. The status
    says which was done.
  - **Tests:** stage refusals for each check; apply and rollback on a fixture data dir in the sim,
    with a power loss injected after each journal step; a fallback boot restores `prev/`; another
    board's calibrations held back. A board run under `testing/board-runs/DATA-RESTORE.md`.
  - **Agreed with the PC side:**
    - Orion writes only into a root the image names, so the image adds two lines:
      `files.root.restore = /data/.restore/incoming rw` in orion.conf, and the dir as
      `root:orion 2770`. `restore_stage` ignores the root's `.orion/` dir, where unfinished pushes
      wait.
    - The upload is two pushes to `roots/restore/`: the tar, then last `restore.json` (tar name,
      sha256, size, source board serial). `restore_stage` takes no hash of its own. It refuses
      ("no manifest: the upload is not finished") until `restore.json` is there, and refuses a tar
      whose size or sha256 differs from it. After staging it clears `incoming/`, tar and manifest,
      so a partial or stale upload can never be staged. It also refuses ("an upload is still under
      way or broke off") while `incoming/.orion/` holds a part file, and refuses a tar it does not
      name. `restore_cancel` clears `incoming/` too, so no upload is kept that nobody staged. The
      PC side removes `restore.json` before each upload.
    - `restore_stage` is one blocking call with a 10 s per GiB bound, at least 60 s. On expiry it
      refuses, saying so, and keeps nothing staged. No progress reports unless a board run measures
      over 30 s.
    - Its reply says whether the tar holds `calibrations/`, so the app asks about another board's
      calibrations only when there are some.
    - One change per boot: `restore_stage` refuses while a slot install or trial is staged for the
      next boot, and staging a slot refuses while a restore is staged.
    - `restore_status` keeps the last outcome across boots until `restore_ack` clears it.
    - A power cut during the apply is never a failure: the journal is renames of complete, checked
      dirs, so the next boot finishes it ("applied, finished after a power cut"). It rolls back only
      when a rename cannot be done, and then keeps the old data.
- [ ] `THROTTLED-READ` (after the queue; asked for on 2026-11-30): a lemnosd method that
  reads the firmware's throttled word (mailbox tag `0x00030046`, through the `/dev/vcio` hold the
  firmware driver already has), so a program on an image with no hwmon can see
  under-voltage, frequency capping and throttling, now and since boot. Read with 0 so the sticky bits
  stay (hwmon asks with `0xffff`, which clears them); say in the contract that a reader never
  clears them. A contract with the word and its named bits, the driver over the hold, a sim with a
  settable word, `lemnos-ctl` printing it. The bit names and the read are in
  `drivers/rpi-firmware-sys` (`Throttled`, `Mailbox::throttled`) from STREAM-HANG-RUN.
- [ ] `WEDGE-QUIET-HOST` (low): a stalled IN path with a host that is waiting on it. The
  network watch (`USB-IN-STALL`) only judges a stall while the host sends on the NCM link, and
  cannot see a wedge on another function's endpoints: the two seen on 2026-11-30 were on the
  flasher's own bulk protocol during a backup read, with the host reading IN. There the host tool
  is the party that knows it is waiting, so the host detects the stall and asks for the recovery
  (the gadget taken down and enabled again, by a request the board serves on a path that still
  works, or by the host resetting the port); the board never guesses. Agree the host half with the
  flasher's and the link tool's owner before building; the board half is a request the gadget
  driver serves, with the same record the network watch logs.
- [ ] `TRIAL-ATTEMPTS` (next, after `JOB-BELL`; from Gaia's F15): the slot record is a generated
  `[[record]]` (layout v3), so these are the generator's: a trial-attempts counter, 0 to 3, and a
  first flash that writes no trial pending (the image comes up confirmed). Check first whether the
  generator does both already. If it does, name where and the test, and close the row.

- [ ] `FE-RETURN-RACE` shipped images (open until an image built at or after `7b68d512` replaces
  them): images built before the fix carry the front-end race (a job naming an output 0 buffer given
  back within one pump is dropped). pv1494 carries it: Lemnos `dd0bc420` on the board, `1a89c101` in
  the app. The consumer at `48186131` never reaches it: its PiSP consumer posts back-end jobs only. The coordinator
  ruled no rebuild. The fix reaches the image at its next rebuild.

## Flakes and their confirmation

- [ ] `FLAKE-COMPOSE-START0` (likely cause fixed, diagnostics in): the QEMU composition check
      (`testing/crates/stream-compose-check`, guest 3) failed once, in ltrain 75 (SIM-FAULTS candidate
      `295adaca`, 2026-11-30, load about 115, run_delay up to 3.4 s, beside another repository's gate
      running about 20 QEMU guests). The failure was "frame start 0 named the buffer, sequence and time
      its frame came with (start None, frame None)". Starts 1 and 2 matched. The loop fired its first
      start straight after releasing the warm-up frame, likely before the driver had armed a buffer.
      Each start now waits for a nonzero ADDR0 (the board shows no start without one). On a miss the
      check prints the warm-up sequence, ADDR0 at the fire, and the receiver's counters before and
      after. Not reproduced. If it shows again, the next landing carries a fix from that record. No
      reruns.
- [ ] `FLAKE-QEMU-SEEN-FAKES` (unreproduced, diagnostics in): the lander's census self-test
      (`scripts/land/qemu-seen-test.sh`, gate step `qemu-seen`) failed once, in ltrain 73 (SIM-FAULTS
      candidate `9a125368`, 2026-11-30, about 19:15). Neither of its two qemu-named fakes came out of
      the census ("outside process came out 0 times", "other process came out 0 times"), though the
      start check had just seen both named. Load at the end was 92 / 116 / 108, and the longest
      scheduling delay 4.2 s. Another repository's gate was starting about ten QEMU processes beside
      it. Not reproduced: 20 of 20 at load 104 with that gate still running. Neither the fakes'
      lifetime nor the selection explains it. The fixed 60 s lifetime was removed anyway (`ead64054`):
      the fakes live until killed and die with the test. On a missing fake the test now prints each
      fake's liveness, comm, state, parent, cgroup, ps line and exit status, plus the time from the
      start check to the census. It is not the gate's status-file race found at t74 (`31ba19d6`):
      the census reads `ps` through a pipe and `/proc` files the kernel fills in one piece, and writes
      no file that it reads back. If it shows again, the next landing carries a fix from that record.
      No reruns.
- [ ] `FLAKE-CONTROLLER-CASE3` (unreproduced): `service/lemnosd/tests/controller_on_fakes.rs`
      `case_3_writes_and_reads_both_fail_the_duty_is_absent_and_control_resumes_when_bound_again`
      failed once with "timed out waiting for: the controller's write takes, and control is back"
      (line 304). That was in a prepush test run at `e3e9082e` (2026-11-30, about 18:27), at load
      about 26 (1-min 23, 5-min 19, 15-min 27), shortly after the build disk filled (ENOSPC, 64 KiB
      free, at about 18:20), freed before the run. Not reproduced: 3 of 3 alone, 24 of 24 under 12
      parallel copies at CPUQuota 300 %, then the full prepush green. If it shows again, the next
      landing carries a fix plus diagnostics. No reruns.
- [ ] `FLAKE-HEALTH-DEGRADED-1S` (unreproduced): `service/lemnosd/tests/health_events.rs`
      `a_health_change_with_no_state_change_reaches_the_subscriber_and_its_recovery_does_too` failed
      once with "no Degraded event within 1s of the health change" (line 148). Same run, rev, time,
      load and disk context as `FLAKE-CONTROLLER-CASE3`. Not reproduced: 3 of 3 alone, 96 of 96
      under 24 parallel copies at CPUQuota 300 %, then the full prepush green. If it shows again,
      the next landing carries a fix plus diagnostics. No reruns.
- [ ] `FLAKE-K230-WATCHDOG` (next): the fix landed (`bf5b6d17`). The before and after loops, eight times
      over, are not recorded. Run them and record the result.
- [ ] `FLAKE-BE-WAIT` (next): the bounded wait landed (`7543ae9d`); the identity fix and diagnostic
      landed (`a3f6caba`), and its timeout cause is still open. Run the 200-run loop and record the cause.
- [ ] `FLAKE-FE-START` (next): the fix landed (`62c90277`). The 200 and 200 fail-before and fail-after
      loops are not recorded. Run them and record the result.
- [ ] `M9` (blocked: a recurrence of the four unexplained flakes; 150 plus 150 loops are clean).
- [ ] `FLAKE-CETE` (blocked: a recurrence, so the recording can capture per-tick wall time and wchan).

## Drivers and checks

- [ ] `RK3576-BOARD-IDENTITY` (next, batched): `lemnos-ctl validate --no-live --socs socs
  testing/boards/rk3576.toml` refuses the board: its `gadget` device runs `function ncm derive`, which
  needs the `identity` setting naming the system-identity device. Found while landing `8df30737`; it
  failed before that change too.

- [ ] `GATE-BOUNDS-WARM` (blocked: about 20 warm green trains past `3878b291`; the count is not recorded
      after 2026-11-19). Then recompute every bound from warm greens only.
- [ ] `GAIA-XZ-FIXTURE` (next, low): copy Gaia's `multi-block-unsigned.img.xz` and
      `multi-block-signed.img.xz` into the system-flash tests, verify the hashes, and record the source.
      The Lemnos-made fixtures (`6e13aa1a`) are in.
- [ ] `RKJPEGE` (blocked: a board probe for the ECS buffer bound and the hardware reach, on the reference board or a
      ROCK 5C; the PC bound landed in `baeac12a`).
- [ ] `SILENCE` (blocked: the F2i board run, which needs the F2 camera board session; the sim half is in `69615d96`).
- [ ] `G10` (blocked: a ruling on what G10 names; no commit names it).
- [ ] `FLASH-EXTENT` (blocked: the host-side partial-line flush in the console reader, then the approved
      R1 step; held at `57b45592`).
- [ ] `CMA-READING` (blocked: a read-only board #2 session; the board was handed to another session on
      2026-11-21).
- [ ] `B8-PHASE-2` (blocked: a read-only board #2 session; the variants that need a reboot need the board back).
- [ ] `WDT-CHAIN` (blocked: a board #2 board run for the stamps; code is in `49408740`).
- [ ] `M36-GAP` (UNCLEAR, kept open: no commit, record or note names it; needs its definition).
- [ ] `M41b` (blocked: the next board #2 board run, to measure the 250 ms limit; code is in `3566f592`).
- [ ] `SLOT-MACHINE-ID` (blocked: a board #2 board run for steps 4, 6 and 7; code is in `e0da1dc3`).
- [ ] `DTB-NAME-RUN-A` (blocked: a read-only board #2 session that can read the firmware DTB file name;
      `vclog` is not on the image).

## Blocked

- [ ] `GADGET-STUCK-RECONNECT` (parked: reopens only with a real-USB capture of the wedge): the three-part
      witness and one soft reconnect on backoff. No witness exists without a new interface: FunctionFS
      endpoint files have no poll, `FUNCTIONFS_FIFO_STATUS` is the controller's FIFO, and the daemon cannot
      read OUT without taking the holder's bytes. A holder read count on the comm pong would need an Orion
      interface change (not made), and it misses the October shape (board TX dead, RX alive: reads go on).
- [ ] `MR1` (blocked: the flasher session's RK3566 471 sender subcommand; then the coordinator's go for step E, which reboots the ZERO 3E).
- [ ] `K230-USB` (blocked: the other session retiring `crates/flash/k230`).
- [ ] `BENCHREF` (blocked: the user's yes for the write run of `bench.sh --real` on board #2).
- [ ] `GROW` (blocked: the first-boot board run on `R2-IMG`; `GROW-E2FSCK` also needs a ruling).
- [ ] `R2-IMG` (blocked: the D1 image, built by Gaia in another session).
- [ ] `M37` (blocked: a camera on a reference board for the camera half).
- [ ] `M34` (blocked: a camera on a reference board, then `R2-IMG` and the M34 CRC).
- [ ] `PISP-RUN` (blocked: a camera on a reference board).
- [ ] `R-PASS` (blocked: a camera on a reference board).
- [ ] `F2` (blocked: `R2-IMG`; a camera on a reference board also needed).
- [ ] `LIT` (blocked: a camera on a board and a lit scene, by hand).
- [ ] `F3` (blocked: `F2` first; then the consumer repins).
- [ ] `BR-OPEN` (blocked: `R2-IMG` and the M34 CRC; dependents `C3`, `C4`, `C6`, `D5` to `D17`, `A35`).
- [ ] `CZ-MOD-FE-ACK` (blocked: `R2-IMG` with `lemnos.ko` loaded).
- [ ] `AFTER-IMAGE` (blocked: `R2-IMG`; parked in `PARKED.md`).
- [ ] `BB-GAIA` (blocked: the K230D boot-source key fact move to `8e05f304`, which is not in this clone; verify on origin).
- [ ] `BB-IMG` (blocked: `BB-GAIA` and `BB-OTHER`).
- [ ] `BB-FLASH` (blocked: `BB-IMG`).
- [ ] `UB-RUNS` (blocked: `BB-FLASH`, then a board run).
- [ ] `BB-OTA` (blocked: `BB-FLASH`).
- [ ] `BB-OTHER` (blocked: the other session's board facts for the Aura, the K230D and the A7A and A7Z, and the
      A733 watchdog path).
- [ ] `FEL` (blocked: an Allwinner FEL-class board, which is not on the bench).
- [ ] `RKNPU-E32` (blocked: a ROCK 5C, which is not on the bench).
- [ ] `RKJPEG-DEC` (blocked: a ROCK 5C for the board probe; the probe code is in `4e1aac80`).
- [ ] `A733ENC` (blocked: the C1b proof from the other session, and an A7S, which is not on the bench).
- [ ] `AI2D` (blocked: the K1 proof from the other session).
- [ ] `RKAIISP` (blocked: the AU1 proof from the other session, and an Aura, which is not on the bench).
- [ ] `GAIA-SLOT-FIELD` (UNCLEAR, kept open: Gaia's ask is not in any note read here).
- [ ] `V1G-BOARD` (blocked: the user's hands; a second route to board #2, and a redesign of check 6 so
      `lemnosd` never stops).
- [ ] `BAY-FIRST-BOOT` (blocked: the user at the board for step 0, and a reboot of board #2).
- [ ] `B8` (blocked: the user's hands; settings 2 and 8, tilt rig and compass).
- [ ] `B9` (blocked: the user's hands; move the board away from the fan and steel for the y-axis check).
- [ ] `B10` (blocked: the user's hands; orientation tilt rig and the two-rate compass check).
- [ ] `B11` (blocked: the user's hands; checks 3, 5 to 8 and the -0.369 A current read, with a meter).
- [ ] `B15` (blocked: the user's hands; logic probe for check 2 and the second GPIO holder for check 6).
- [ ] USB VBUS physical check (blocked: the user's hands; optional, since `off` now cuts the port).
- [ ] `EEPROM-COMPARE` (blocked: the coordinator's approval; a candidate, not approved).

## Later

- `LAND-LANES`: the lander runs the whole gate for a train of docs and comments (ltrain 35: 237 s). Select
  lanes by the files a train touches.
- `CTL-DATA-PARTITION-SLOW`: the `lemnos-ctl` `data_partition` test binary takes about 143 s alone, over the
  one-minute rule.

## Dropped

- `G22`, `G23` (dropped from the board #2 completion scope, 2026-11-28): their scope note, `notes/G22-23-scope.md`, was never
  committed and is gone. What git holds of G22 (`287c4d94`) is stand-in and consumer-test work, not board work.

## Recorded, no fix (not open work)

- `DWC2-NPTX-FIFO`: dwc2 on board #2 logs "Invalid parameter g_np_tx_fifo_size=1024". The driver's own
  default is clamped to the hardware's 32 words, which hold ep0's 64-byte packets. Nothing sets it.
  Recorded only.

## Later

- [ ] `ORION-OPTIONAL-FIELD`: if Orion gains an optional/absent field type, move `.present` onto it. Not started.
