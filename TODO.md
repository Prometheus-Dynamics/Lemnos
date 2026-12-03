# What is still open

This is what is not done on `next`, code-verified as of 2026-12-02. It is read from the tree, the
lander logs and the board-run records. An entry leaves this file when its work is merged and shown.
Items dropped on purpose are not listed here, except those under **Dropped** below, which say why. Items parked for later are in
[`PARKED.md`](PARKED.md). The IDs in backticks are the planning IDs.

States: **in progress** (a session has it now), **next** (not started, no blocker), **blocked** (the
one thing it needs is named), **parked** (in `PARKED.md`).

## Gadget, bridge and lane (2026-11-23 rulings)

- [x] `SYSTEM-STATS`: added `#![no_std]` `system.stats/1` contract (`contracts/system-stats`) and
      zero-allocation Linux `/proc` driver (`drivers/system-stats`) reading `/proc/stat`,
      `/proc/meminfo`, `/proc/loadavg`, and `/proc/uptime` via pre-opened handles and a fixed
      buffer, with zero-alloc proof (`drivers/system-stats/tests/alloc.rs`), built-in registration,
      `sim-walk` coverage, and `grants.toml` entry.
- [x] `NO-BLOCKING-CALLS`: removed remaining `thread::sleep` polling loops from non-test driver
      paths: `drivers/slot-store/src/bays.rs` (`SetRun::run` waits directly on `Barrier::wait`
      channel recv instead of 1 ms sleep-poll) and `drivers/system-slots/src/boot.rs`
      (`Restarter::run` uses `lemnos_restart::client::Pending::wait_for` socket read timeout
      instead of 10 ms sleep-poll, handing off to `Watch` on tick); added boundary rule in
      `scripts/check-boundaries.sh` (with `testing/boundary/driver-sleep` fixture) forbidding
      non-test `thread::sleep` in `drivers/*/src/` (exempting only hardware DMA quiesce in
      `k230-capture-sys` `Drop`).
- [x] `GADGET-WAIT-NOT-POLL` (`b5201d60`, `8e5c002b`): part 1 (`b5201d60`) moved `usb-gadget` ep0
      onto descriptor waits (no 20 ms poll); part 2 (`8e5c002b`, `JOB-BELL`) removed the 1 ms idle
      data-stream poll.
- [x] `LANE-ONE-WAKE`: targeted condvars (`work_ready`, `done_ready`, `free_ready` with `queued`
      count) in `engine/host/src/contain/lane.rs` keep each call to at most 1 lane-thread wake
      (zero spurious wakes on `busy = false` or queued callers). Release microbenchmark (10,000
      calls, 3 runs each on host): median `12.24 us/call` (`10190..10573` wakes) -> `9.68 us/call`
      (`10000/10000` wakes). The earlier idle lane-call storm while the link pair was lent was
      eliminated by `GADGET-WAIT-NOT-POLL` (`b5201d60`) and `JOB-BELL` (`8e5c002b`), dropping idle
      wakes/s from `218..3490/s` to `11..12/s` (the 100 ms state watch + 1 s backstop).
- [x] `READ-WHEN-WATCHED` (`9640a224`, after Orion pin move to `4d51aa23` in `e2e47717`):
      `lemnos.<device>.values` topics declare `expiry_ms = 5000`, `service/orion` subscribes lazily
      on `lemnosd` only while watched (`Publisher::subscribers() > 0`), refreshes live watched
      topics every 2500 ms, and unsubscribes + clears readings when the last subscriber drops
      (`service/orion/tests/orion_bridge.rs`, `docs/daemon.md`).
- [ ] `USB-LINK-WEDGE` (next, real USB only): the 10-run off-board QEMU reproduction ran with no wedge
      (`notes/USB-LINK-WEDGE.md`). That is `dummy_udc` and an emulated host: QEMU evidence only, not a
      close. Open for real USB, the October hub and supply stall on board #2.
- [x] `FFS-HELD-ERRNO`: case 6 prints the gadget health reason/errno; `docs/wire.md` and `R1f.md`
      note `ESRCH` (seen on active FunctionFS descriptor writes) and `EBADFD`; same-namespace enable
      refusal logs the errno and reports `STILL_HELD` ("still held").
- [x] `HEALTH-UP`: daemon-level liveness and device health summary over `DAEMON_HEALTH` wire
      frames (`Health`/`HealthIs`, feature bit `1 << 11`, no core hash change), `Client::health()`,
      `lemnos-ctl health`, and `lemnos.health` Orion state topic (`alive`, `devices`, `running`,
      `degraded`, `failed`, `retrying`, `off`), with unconditional `lemnosd-liveness` probing
      (`service/lemnosd/tests/health_summary.rs`, `service/ctl/tests/health.rs`,
      `service/orion/tests/orion_bridge.rs`, `docs/wire.md`, `docs/daemon.md`).
- [x] `SAMPLE-RETRY`: failing subscription reads in `service/lemnosd/src/readers.rs` back off
      exponentially via `Scheduler::failed` (`engine/host/src/schedule/plan.rs`), capped at 8 s
      (`SAMPLE_RETRY_CAP_US`, never shorter than the subscription period) and resetting
      immediately on the first successful read (`service/lemnosd/tests/sample_retry.rs`).
- [x] `BRIDGE-ENV-DOC`: `docs/boards.md`, `docs/building.md`, `docs/daemon.md` and `packaging/README.md`
      all state that `lemnos-ctl tree BOARD --bridge-env FILE` writes a fragment (`LEMNOS_ORION_LINKS`,
      `LEMNOS_ORION_FILES`, `LEMNOS_ORION_STREAMS`) to assemble after `lemnos-orion.env.example`.
- [x] `validate --root`: `lemnos-ctl validate` accepts `--root DIR` (tested in
      `service/ctl/tests/validate_root.rs`).
- [x] `LOG-LEVEL`: `lemnos_linux_sys::stderr::LogLevel` (`Error=<3>`, `Warn=<4>`, `Info=<6>`,
      `Debug=<7>`) with `--log-level` / `LEMNOS_LOG` (default `info`, flag overrides env) in both
      `lemnosd` and `lemnos-orion`, emitting systemd `<N>` prefixes on stderr while keeping
      `LogSink` unprefixed (`service/lemnosd/tests/log_level.rs`, `docs/daemon.md`).
- [x] `SIM-CAMERA-CONTRACT` (`d52a7dd1`): `sim.camera/1` (`contracts/sim-camera`, `testing/crates/camera-sim`)
      puts per-camera simulation switches on the socket, documented in `docs/testing.md`.
- [x] `SHARED-BE` (`2e3109d8`): multi-source lend (`MAX_LEND_SOURCES = 4`), `IspJob.lent_source`,
      `lemnos-ctl validate` refusal above 4 sources, and sim test proving cam0 holds full rate when cam1 pauses.
- [x] `JOB-BELL` (`8e5c002b`): `feature::JOB_BELL`, `JobPoster` doorbell, compatibility tests
      (`engine/host/tests/stream_job_bell.rs`, `engine/client/tests/stream.rs`).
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
- [x] `CONTROLLER-RESTART-LOOP`: host half landed in `f5ec6bcc` (`restart_warn`, `restart_window_s`
      in `[host]`, health `Degraded` with count/window/cause, cleared after a quiet window, one
      warning line each way); reference board timing completed (`testing/board-runs/RESTART-LOOP.md`,
      `docs/daemon.md`): against the 2000 ms call deadline, INA238 direct I2C MAX `1.75 ms`
      (`1145.5x` load / `2702.7x` idle), `lemnos-ctl read power` e2e MAX `19.0 ms` (`105.1x` load /
      `113.8x` idle), `cpu_thermal` MAX `189 us` (`10582x` load / `48780x` idle), `rpi_volt` MAX
      `106.6 ms` (`18.8x`), zero deadline/restart journal lines (fan line is currently gpio-hogged
      high with no kernel `pwm1` hwmon device).
- [x] `SIM-STARTS` (`bf64e0c4`): `SimBuilder` frame-start & abandon switches and host `FRAME_STARTS` gating.
- [x] `SIM-BUFFERS` (`96a9d143`): `SimBuilder::receiver_buffers` per camera.
- [x] `SIM-IDENTITY` (`1b01d824`): synth sensor `identity` and receiver `source` (`testing/crates/camera-sim/tests/identity.rs`).
- [x] `SIM-UNLINKED` (`1e308b48`): unlinked sensor and prepended unlinked receiver (`testing/crates/camera-sim/tests/unlinked.rs`).
- [x] `GADGET-ENDPOINT-BUDGET` (`8ee7ba6c`): `usb-gadget` endpoint counting, SoC `endpoints_in`/`endpoints_out`, and `lemnos-ctl validate` refusal by device and controller name.
- [x] `FAKE-CSI2-NO-ADDR`: `testing/qemu/test_block/block_csi2.rs` now masks `TCSI_FS` / `TCSI_EMB_FS`
      when the channel's `ADDR0 == 0` to match RP1 silicon (`testing/board-runs/D5.md`, "Nothing
      armed, nothing seen"). `testing/crates/rp1-csi2-check/src/main.rs` moves both unarmed-start
      cases (no buffer armed, no job armed) to the board's accounting (no drop, no count, no gap in
      the sequence). Hardware question answered: `rp1-csi2` cannot synthesize `dropped_no_buffer`
      from a `> 1.5x` frame-interval gap because the receiver has no sensor frame period (and
      `frame_length` varies dynamically with auto-exposure or triggered modes); `docs/drivers.md` and
      `drivers/rp1-csi2/src/lib.rs` now document that `counters().dropped` undercounts on hardware
      while no buffer is armed.
- [x] `STREAM-DROP-CLOSE` (`2f83c0ec`): `Hold::drop` flushes immediately on free session (`try_lock`),
  blocking waits flush queued closes on every turn wake, documented in `docs/client.md`, tested in
  `service/lemnosd/tests/stream_close.rs`.
- [x] `SIM-MEMORY-ISP`: memory-fed ISP sims for K230 (`SimBuilder::k230isp()`) and RK
  (`SimBuilder::rkisp(RkispGeneration)`) in `lemnos-camera-sim`, running the real `k230isp` and
  `rkisp` drivers as `cam0-isp` over per-instance simulated hardware blocks via each driver's
  `sim-hardware` hook (`testing/crates/camera-sim/src/k230isp.rs`, `src/rkisp.rs`,
  `tests/memory_isp.rs`; read-back via `Sim::k230_jobs()` / `Sim::rkisp_jobs()`, `Memory::Memfd`
  for shared memory streams and `Memory::DmaHeap` for `memory = "dma-buf"`). Consumer tests that
  must tighten to match hardware when retiring `job_isp`:
  - `crates/isp/k230/tests/isp_sim.rs`: open `"cam0-isp"` instead of `"isp0"`, inspect per-instance
    `sim.k230_jobs()` instead of process-global `job_isp::seen()`, expect real `K230Isp` metadata
    (`statistics_layout = LAYOUT_STATISTICS (0x0002)`, `config_bytes = CONFIG_BYTES (8196)`,
    `max_width = max_height = 0`, `set_input` -> `NOT_SUPPORTED`), call `start()` before posting
    jobs (stopped ISP drops nothing and runs nothing), and keep writes within `k230isp-sys`
    `WRITABLE` (disallowed registers drop the whole job).
  - `crates/isp/rkisp/tests/job_sim.rs`: open `"cam0-isp"` instead of `"isp0"`, inspect
    per-instance `sim.rkisp_jobs()` instead of `job_isp::seen()`, expect real `Rkisp` metadata
    (`max_outputs = 2`), configure `set_input(...)` and `set_output(0, ...)` and call `start()`
    before posting jobs (`Rkisp::start()` refuses `INVALID_ARGUMENT` without both), and keep
    parameter module masks within `Generation::module_bits()` (out-of-generation bits are flagged
    bad).
- [x] `COMPAT-PER-METHOD` (`07d6f06b`): per-method compatibility checks at call time, base hash at open.
- [x] `CONTROLLER-FAKES-STARVED` (`94eab68f`, `e3a1b8e3`): `#[needs(may_be_down)]`, full-duty start/slew, release on failed input.
- [x] `INA-BUS-HEALTH` (`3eaf33e0`): required `bus_warn_below_v`, 1 Hz tick watch with 3 s hysteresis, zero-alloc proof (`drivers/ina2xx/tests/watch_alloc.rs`).
- [x] `DATA-RESTORE` (`7c3837f9`): board data restore (`restore_stage`, `restore_cancel`, `restore_status`, `restore_ack` on `system.slots/1`; journaled rename-only `slot-init` apply/rollback; 23-point power-cut sweep; board run in `testing/board-runs/DATA-RESTORE.md`).
- [x] `THROTTLED-READ` (`1683f515`): `system.throttled/1` contract and `rpi-throttled` driver over `/dev/vcio` hold without clearing sticky bits, 0-alloc proof, `lemnos-ctl` test, board run in `testing/board-runs/THROTTLED-READ.md`.
- [ ] `WEDGE-QUIET-HOST` (low): a stalled IN path with a host that is waiting on it. The
  network watch (`USB-IN-STALL`) only judges a stall while the host sends on the NCM link, and
  cannot see a wedge on another function's endpoints: the two seen on 2026-11-30 were on the
  flasher's own bulk protocol during a backup read, with the host reading IN. There the host tool
  is the party that knows it is waiting, so the host detects the stall and asks for the recovery
  (the gadget taken down and enabled again, by a request the board serves on a path that still
  works, or by the host resetting the port); the board never guesses. Agree the host half with the
  flasher's and the link tool's owner before building; the board half is a request the gadget
  driver serves, with the same record the network watch logs.
- [x] `TRIAL-ATTEMPTS`: confirmed already implemented in `drivers/slot-store/src/records.rs`
  (`MAX_ATTEMPTS = 3`, `attempts()` parses `0..=3`), `drivers/slot-store/src/boot_raw.rs`
  (`decode_trial`), and `drivers/slot-store/src/bootimage.rs` (`bays::write_empty_records` creates
  empty `trial.rec` so first flash starts confirmed); explicitly tested in
  `drivers/slot-store/src/bootimage_tests.rs::the_built_image_starts_confirmed_with_no_pending_trial_and_attempts_bounded_0_to_3`.

- [x] `FE-RETURN-RACE` shipped images: closed by ship-ready `pv1513`, which ships Lemnos
  `e37e50c2` (past the `7b68d512` front-end return-race fix).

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
- [ ] `FLAKE-K230-WATCHDOG` (fix confirmed 8/8 after; pre-fix loop not rerun): the fix landed (`bf5b6d17`).
      After-fix loop verified 8/8 runs of `cargo test -p lemnos-k230-usbboot --test b2_card` (56/56 tests
      passed, 0 failed, 99.88–103.18 s/run).
- [ ] `FLAKE-BE-WAIT` (20/20 clean in KVM QEMU; original timeout cause unreproduced): the bounded wait
      landed (`7543ae9d`); the identity fix and diagnostic landed (`a3f6caba`), and its original timeout
      cause did not reproduce in 20/20 KVM QEMU runs of `testing/qemu/run.sh --only pisp-be` (0 failed).
      Reopens with diagnostics if a timeout recurs on a loaded lander run.
- [ ] `FLAKE-FE-START` (fix confirmed 10/10 after; pre-fix loop not rerun): the fix landed (`62c90277`).
      After-fix loop verified 10/10 KVM QEMU runs of `testing/qemu/run.sh --only csi2,pisp-fe` (2,000
      back-to-back START/STOP pairs, 0 failed; also caught and fixed 3 `rp1-csi2-check` unarmed-`ADDR0`
      races exposed by the 20 ms idle-stop window).
- [ ] `M9` (blocked: a recurrence of the four unexplained flakes; 150 plus 150 loops are clean).
- [ ] `FLAKE-CETE` (blocked: a recurrence, so the recording can capture per-tick wall time and wchan).

## Drivers and checks

- [x] `RK3576-BOARD-IDENTITY`: `testing/boards/rk3576.toml` now defines the `system-identity`
  device (`serial = "device-tree"`, matching `rk3566.toml` and `rk3588.toml`) and binds
  `gadget` to `config = { identity = "identity" }`; `lemnos-ctl validate --no-live --socs socs
  testing/boards/rk3576.toml` and `service/ctl/tests/board_files.rs` pass.

- [ ] `GATE-BOUNDS-WARM` (blocked: about 20 warm green trains past `3878b291`; the count is not recorded
      after 2026-11-19). Then recompute every bound from warm greens only.
- [ ] `GAIA-XZ-FIXTURE` (blocked: no Gaia `multi-block-*.img.xz` build artifacts present on disk; the
      Lemnos-made 4-block fixtures from `6e13aa1a` remain in `drivers/system-flash/tests/data/`).
- [ ] `RKJPEGE` (blocked: a board probe for the ECS buffer bound and the hardware reach, on the reference board or a
      ROCK 5C; the PC bound landed in `baeac12a`).
- [ ] `SILENCE` (blocked: the F2i board run, which needs the F2 camera board session; the sim half is in `69615d96`).
- [ ] `G10` (blocked: a ruling on what G10 names; no commit names it).
- [ ] `FLASH-EXTENT` (blocked: the host-side partial-line flush in the console reader, then the approved
      R1 step; held at `57b45592`).
- [x] `CMA-READING`: read on the reference board (`CmaTotal: 65536 kB`; `CmaFree: 35476 kB` under
      live camera streaming = `30060 kB` used; `CmaFree: 57788 kB` idle with camera stopped =
      `7748 kB` used; `22312 kB` cleanly returned on stop).
- [ ] `B8-PHASE-2` (partial on the reference board: `testing/board-runs/B8.md` check 5 end-to-end read
      timing measured at 100/100 `lemnos-ctl read imu` calls in 0.62 s = 6.2 ms mean, `health ok`;
      checks 6 and 7-dev require the legacy `dev` image).
- [x] `WDT-CHAIN`: verified on the reference board (`testing/board-runs/WDT-CHAIN.md`, code in
      `49408740`): probe-to-open `16.68 ms` (`<< 30 s`), period `15 s`, handover gap `1.315 s`
      (`<= 5.0 s`, 3.80x margin), 0 refusals, 60 s steady feed at `7.57 s` mean (`timeleft` floor `8 s`,
      0 resets).
- [ ] `M36-GAP` (UNCLEAR, kept open: no commit, record or note names it; needs its definition).
- [x] `M41b`: verified on the reference board (`testing/board-runs/M41b.md`, code in `3566f592`):
      `magnetometer` 18 ms, `imu` 41 ms, `gadget` 107 ms, camera chain 0 ms — all distinct host
      stamps under 250 ms with no 250 ms look quantization.
- [ ] `SLOT-MACHINE-ID` (partial on the reference board: `testing/board-runs/SLOT-MACHINE-ID.md` steps
      1–5 and 7 passed — `4456397c5ce29f475980ae22a4650679` bound read-only over `/etc/machine-id`,
      matches `identity machine_id`, single `/var/log/journal/<id>` directory, `health ok`; step 6
      reboot did not return on the network and needs bench recovery before retrying).
- [ ] `DTB-NAME-RUN-A` (partial on the reference board: `os_prefix = slots/bay0/`, `overlay_prefix = slots/bay0/overlays/`, `rpi-boardrev-ext = 0x00000040`; `vclog` is not on the image so the exact firmware-selected DTB filename still needs `vclog` or a serial boot log).

## Blocked

- [ ] `GADGET-STUCK-RECONNECT` (parked: reopens only with a real-USB capture of the wedge): the three-part
      witness and one soft reconnect on backoff. No witness exists without a new interface: FunctionFS
      endpoint files have no poll, `FUNCTIONFS_FIFO_STATUS` is the controller's FIFO, and the daemon cannot
      read OUT without taking the holder's bytes. A holder read count on the comm pong would need an Orion
      interface change (not made), and it misses the October shape (board TX dead, RX alive: reads go on).
- [ ] `MR1` (blocked: the flasher session's RK3566 471 sender subcommand; then the coordinator's go for step E, which reboots the ZERO 3E).
- [ ] `K230-USB` (blocked: the other session retiring `crates/flash/k230`).
- [ ] `BENCHREF` (blocked: the user's yes for the write run of `bench.sh --real` on board #2).
- [ ] `GROW` (blocked: the first-boot board run on a fresh image; `GROW-E2FSCK` also needs a ruling).
- [x] `R2-IMG`: superseded by the ship-ready `pv1513` image running `lemnos.ko` and `lemnosd` (`e37e50c2`)
      with the live camera chain on the reference board.
- [x] `M37`: both sensor and camera halves verified on the reference board (`testing/board-runs/M41b.md`,
      `testing/board-runs/RESTART-LOOP.md`): `bmi088`, `bmm150`, `ina238`, `cam0-power` before
      `cam0-sensor` (`ov9782`), `cam0-receiver`, `cam0-fe`, and `cam0-isp` all bind `running ok`.
- [ ] `M34` (blocked: board run slot on the reference board and the M34 CRC).
- [x] `PISP-RUN`: verified live on the reference board (`pv1513` / `e37e50c2`): `cam0-sensor` (`ov9782`) ->
      `cam0-receiver` (`rp1-csi2`, `state streaming`, `pinned 9`, `11,538,432 B`, `stop acked 8 us`) ->
      `cam0-isp` (`pisp-be`) at 16,155 consecutive frames/jobs (+61 in 2 s = 30.5 fps, 0 dropped, 0 errors).
- [ ] `R-PASS` (blocked: board run slot on the reference board).
- [ ] `F2` (blocked: board run slot on the reference board for F2e1/F2f1/F2f2/F2g1/F2g2/F2i).
- [x] `LIT`: verified on a lit scene on the reference board (`testing/board-runs/D10.md`, `f5456366`:
      90/90 posts across `post_values`, `set_controls`, and phase sweep landed on `completed_in + 2`).
- [ ] `F3` (blocked: `F2` first; then the consumer repins).
- [ ] `BR-OPEN` (blocked: board run slot on the reference board and the M34 CRC; dependents `C3`, `C4`, `C6`, `D5` to `D17`, `A35`).
- [ ] `CZ-MOD-FE-ACK` (partial: idle-stop latency measured on the reference board in `f5456366` and
      shortened to 20 ms in `3ecdd067`, 7/7 QEMU stanzas green; remaining board step is deploying the
      updated `lemnos.ko` and running steps 4b/5 wedged recovery to `stop late`).
- [ ] `AFTER-IMAGE` (parked in `PARKED.md`).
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

- [ ] `LAND-LANES`: the lander runs the whole gate for a train of docs and comments (ltrain 35: 237 s). Select
  lanes by the files a train touches.
- [ ] `CTL-DATA-PARTITION-SLOW`: `a0ccdb11` shares the base reference `Slot` via `OnceLock` and patches
  the FAT16 root directory directly via BPB offset (2.06x AVG / 2.15x P50 faster single-threaded and
  >4x less test disk I/O); verify lander timing stays under the one-minute rule before closing.
- [ ] `ORION-OPTIONAL-FIELD`: if Orion gains an optional/absent field type, move `.present` onto it. Not started.

## Dropped

- `G22`, `G23` (dropped from the board #2 completion scope, 2026-11-28): their scope note, `notes/G22-23-scope.md`, was never
  committed and is gone. What git holds of G22 (`287c4d94`) is stand-in and consumer-test work, not board work.

## Recorded, no fix (not open work)

- `DWC2-NPTX-FIFO`: dwc2 on board #2 logs "Invalid parameter g_np_tx_fifo_size=1024". The driver's own
  default is clamped to the hardware's 32 words, which hold ep0's 64-byte packets. Nothing sets it.
  Recorded only.
