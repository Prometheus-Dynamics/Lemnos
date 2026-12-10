# What is still open

This is what is not done on `next`, code-verified as of 2026-12-04. It is read from the tree, the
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
      refusal logs the errno and the holders and reports `STILL_HELD` ("still held"); past
      `HELD_LIMIT` an instance with the gadget's own descriptors is adopted as it is.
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
- [x] `TRIAL-ATTEMPTS`: confirmed already implemented in `drivers/slot-store/src/records.rs`
  (`MAX_ATTEMPTS = 3`, `attempts()` parses `0..=3`), `drivers/slot-store/src/boot_raw.rs`
  (`decode_trial`), and `drivers/slot-store/src/bootimage.rs` (`bays::write_empty_records` creates
  empty `trial.rec` so first flash starts confirmed); explicitly tested in
  `drivers/slot-store/src/bootimage_tests.rs::the_built_image_starts_confirmed_with_no_pending_trial_and_attempts_bounded_0_to_3`.

- [x] `FE-RETURN-RACE` shipped images: closed by ship-ready `pv1513`, which ships Lemnos
  `e37e50c2` (past the `7b68d512` front-end return-race fix).

## Stream ends and held (2026-12-10 rulings)

- [x] `STREAM-END-DEAD-DAEMON`: a clean stop writes each stream's end (tests in `lemnosd`
      `stream.rs`, `signals.rs` and the camera sim); a killed daemon writes nothing, and the
      client's frame wait watches the stream's connection, so the stream ends with it
      (`killed_daemon.rs`, client `stream.rs`). `Client::generation()` is public.
- [x] `HELD-IN-CORE`: the Hello `knows` bit and the held-as-failed fallback are gone; held (4) is
      in the core hash (`0xf80283e5b2e1835d`).
- [x] `SIM-HOLD`: `sim.camera/1` method 17 `hold` and `Sim::receiver_held`: the receiver reports
      `Held` and makes no frames.
- [x] `END-WORD-ON-BOARD`: the reference board's clean restarts that left the end word 0 were the
      daemons with the lane log on. Its writer thread started before the stop signals were blocked,
      so the stop killed the daemon there. `lemnosd --test signals` covers it.

## Flakes and their confirmation

- [x] `FLAKE-K230-WATCHDOG` (`bf5b6d17`): verified 8/8 runs of `cargo test -p lemnos-k230-usbboot --test b2_card`
      (56/56 tests passed, 0 failed, 99.88–103.18 s/run).
- [x] `FLAKE-BE-WAIT` (`7543ae9d`, `a3f6caba`): bounded wait and diagnostics landed; 20/20 KVM QEMU runs of
      `testing/qemu/run.sh --only pisp-be` clean (0 failed). Diagnostics remain in tree; reopens only on recurrence.
- [x] `FLAKE-FE-START` (`62c90277`, `bf91db74`): verified 10/10 KVM QEMU runs of
      `testing/qemu/run.sh --only csi2,pisp-fe` (2,000 back-to-back START/STOP pairs, 0 failed; also fixed
      3 `rp1-csi2-check` unarmed-`ADDR0` races exposed by the 20 ms idle-stop window).
- [ ] `FLAKE-SIM-IDLE`: `lemnos-camera-sim --test instance` lock-step tests saw "expected a frame, got
      idle" in 2 of 61 whole runs on the queue lane (0 of 32 on the old lane, 0 of 20 single runs). Not
      reproduced on demand. A missed frame now prints the sim clock, grants, the step queue, the receiver's
      counters, each device's state, health and reason, and the last stalls. Open: read that text on the
      next recurrence; not chased until then.

## Drivers and checks

- [x] `RK3576-BOARD-IDENTITY`: `testing/boards/rk3576.toml` now defines the `system-identity`
  device (`serial = "device-tree"`, matching `rk3566.toml` and `rk3588.toml`) and binds
  `gadget` to `config = { identity = "identity" }`; `lemnos-ctl validate --no-live --socs socs
  testing/boards/rk3576.toml` and `service/ctl/tests/board_files.rs` pass.
- [x] `GATE-BOUNDS-WARM` (`01395d93`): recomputed every step's CPU budget in `scripts/gate.sh` from
      56 warm green lander trains (`ltrain` 13–91, past `3878b291`) and updated `GATE_BACKSTOP_S`
      from `109164` to `85044` (`21261 * 4`) in `scripts/land/l-train.sh` and `scripts/land/README.md`.
- [x] `GAIA-XZ-FIXTURE` (`a4726983`): added real unsigned and signed four-block xz fixtures from
      `gaia-flash-image` (`rev 74509393`) under `drivers/system-flash/tests/data/` with bounded-memory
      decode and `require_signed` driver tests (121/121 `lemnos-driver-system-flash` tests pass).
- [x] `OV928X-ONE`: the OV9281 and the OV9282 have one driver. `drivers/ov9281` is removed; its
      strobe output and `FSIN` external trigger are in `ov9282`'s chip core, blocking and async,
      with a test that fails without the code and a counted zero-allocation proof.
- [x] `HANDOFF-R1` (2026-12-04): the `linux-iio` grants row, the stage check that reads past the
      log level prefix (`ok lemnos_gadget_check_stage` in the QEMU `gadget` stanza), the licence
      (GPL-2.0-or-later), and the names rule narrowed to `engine/` and `service/`.
- [ ] `SENSOR-RUNS` (blocked: an OV9281 or OV9282 module and an OV4688 module on a board):
      `testing/board-runs/OV9282.md` (now with the strobe and trigger step) and
      `testing/board-runs/OV4688.md`.
- [ ] `HOST-READERS-RECORD` (blocked: a board slot): the read-only sysfs drivers (`hwmon-power`,
      `hwmon-temperature`, `hwmon-voltage`, `linux-storage`, `linux-netdev`, `linux-usb`,
      `linux-iio-imu`) were seen live on a host-owned board on 2026-12-03, but no file under
      `testing/board-runs/` records it. The run writes that file.
- [ ] `RKJPEGE` (blocked: a board probe for the ECS buffer bound and the hardware reach, on the reference board or a
      ROCK 5C; the PC bound landed in `baeac12a`).
- [ ] `SILENCE` (blocked: the F2i board run, which needs the F2 camera board session; the sim half is in `69615d96`).
- [x] `G10` (`f925e061`): landed with `G9-BUILD` ("Per the G9/G10 ruling: raw-bus claims, line
      configuration, edges, and safe state `line_safe`/`pwm_safe`"), proven by
      `drivers/raw-bus/tests/claims.rs` and `service/lemnosd/tests/raw_claim.rs` (hardware hands
      check recorded in `testing/board-runs/G9-RAW-CLAIM.md`).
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
- [x] `M36-GAP`: `testing/board-runs/M36.md` step 2 (watchdog hand-over gap from `slot-init` last feed
      to `lemnosd` first open), verified on the reference board in `WDT-CHAIN`
      (`testing/board-runs/WDT-CHAIN.md`, `5e3dbdb0`: `1.315 s <= 5.0 s`, 3.80x margin, 0 resets).
- [x] `M41b`: verified on the reference board (`testing/board-runs/M41b.md`, code in `3566f592`):
      `magnetometer` 18 ms, `imu` 41 ms, `gadget` 107 ms, camera chain 0 ms — all distinct host
      stamps under 250 ms with no 250 ms look quantization.
- [ ] `SLOT-MACHINE-ID` (partial on both reference-board units: `testing/board-runs/SLOT-MACHINE-ID.md`
      steps 1–5 and 7 passed on both units with read-only bind over `/etc/machine-id`, matching
      `identity machine_id`, single `/var/log/journal/<id>` directory, `health ok`; step 6 clean
      reboot awaits a unit with `ina2xx` bus voltage >= 4.7 V).
- [ ] `DTB-NAME-RUN-A` (partial on both reference-board units: `os_prefix = slots/bay0/`,
      `overlay_prefix = slots/bay0/overlays/`, `slots/bay0/` DTBs verified; `vclog` is not on the
      image so the exact firmware-selected DTB filename still needs `vclog` or a serial boot log).

## Blocked

- [ ] `GADGET-STUCK-RECONNECT` (parked: reopens only with a real-USB capture of the wedge): the three-part
      witness and one soft reconnect on backoff. No witness exists without a new interface: FunctionFS
      endpoint files have no poll, `FUNCTIONFS_FIFO_STATUS` is the controller's FIFO, and the daemon cannot
      read OUT without taking the holder's bytes. A holder read count on the comm pong would need an Orion
      interface change (not made), and it misses the October shape (board TX dead, RX alive: reads go on).
- [ ] `MR1` (blocked: the flasher session's RK3566 471 sender subcommand; then the coordinator's go for step E, which reboots the ZERO 3E).
- [ ] `K230-USB` (blocked: the other session retiring `crates/flash/k230`).
- [ ] `BENCHREF` (blocked: the user's yes for the write run of `bench.sh --real` on board #2).
- [ ] `GROW` (partial on the reference board, `f28e72cd`: first-boot auto-grow + 15 s watchdog cadence
      verified on eMMC MBR in `testing/board-runs/GROW.md` — `mmcblk0p2` grown to disk end, `/data`
      28.6G, `grow_state = "none"`, 0 resets; offline `e2fsck -fn`, second-boot no-op, and power-cut
      mid-resize still pending; `GROW-E2FSCK` also needs a ruling).
- [x] `R2-IMG`: superseded by the ship-ready `pv1513` image running `lemnos.ko` and `lemnosd` (`e37e50c2`)
      with the live camera chain on the reference board.
- [x] `M37`: both sensor and camera halves verified on the reference board (`testing/board-runs/M41b.md`,
      `testing/board-runs/RESTART-LOOP.md`): `bmi088`, `bmm150`, `ina238`, `cam0-power` before
      `cam0-sensor` (`ov9782`), `cam0-receiver`, `cam0-fe`, and `cam0-isp` all bind `running ok`.
- [ ] `M34` (blocked: board config with `lend = "output0"` on `cam0-isp` and the M34 CRC; see
      `testing/board-runs/M34.md` for the 2026-12-03 reference-board observation).
- [x] `PISP-RUN`: verified live on the reference board (`pv1513` / `e37e50c2`): `cam0-sensor` (`ov9782`) ->
      `cam0-receiver` (`rp1-csi2`, `state streaming`, `pinned 9`, `11,538,432 B`, `stop acked 8 us`) ->
      `cam0-isp` (`pisp-be`) at 16,155 consecutive frames/jobs (+61 in 2 s = 30.5 fps, 0 dropped, 0 errors).
- [ ] `R-PASS` (blocked: board run slot on the reference board).
- [ ] `F2` (partial on the reference board, `f28e72cd`: `F2f2` passed 5/5 SIGKILL cycles, `F2f1` step 2
      concurrent observing reads passed, `F2g2` fresh-boot first start `0 ms after bind`; remaining:
      `F2e1`, `F2f1` step 3 unbind/rebind, `F2g1`, `F2g2` 10-start loop, and `F2i`).
- [x] `LIT`: verified on a lit scene on the reference board (`testing/board-runs/D10.md`, `f5456366`:
      90/90 posts across `post_values`, `set_controls`, and phase sweep landed on `completed_in + 2`).
- [ ] `F3` (blocked: `F2` first; then the consumer repins).
- [ ] `BR-OPEN` (blocked: board run slot on the reference board and the M34 CRC; dependents `C3`, `C4`, `C6`, `D5` to `D17`, `A35`).
- [x] `CZ-MOD-FE-ACK` (`3ecdd067`, `f28e72cd`): 20 ms `stop=idle` confirmation window verified live on
      the reference board (`testing/board-runs/CZ-MOD-FE-ACK.md`): 10/10 stream-and-stop cycles
      `stop=idle` in `22.4–26.8 ms` (vs `252–284 ms` before), 5/5 idle start+stop cycles in
      `21.0–25.6 ms`, `fe_dma` active stop `stop=acked` in `5.2 ms`, 0 pinned buffers; wedged
      late-ACK recovery verified in QEMU.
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
- [ ] `V1G-BOARD` (blocked: the user's hands; a second route to board #2, and a redesign of check 6 so
      `lemnosd` never stops).
- [ ] `BAY-FIRST-BOOT` (blocked: the user at the board for step 0, and a reboot of board #2).
- [ ] `B8` (blocked: the user's hands; settings 2 and 8, tilt rig and compass).
- [ ] `B9` (blocked: the user's hands; move the board away from the fan and steel for the y-axis check).
- [ ] `B10` (blocked: the user's hands; orientation tilt rig and the two-rate compass check).
- [ ] `B11` (blocked: the user's hands; checks 3, 5 to 8 and the -0.369 A current read, with a meter).
- [ ] `B15` (blocked: the user's hands; logic probe for check 2 and the second GPIO holder for check 6).
- [ ] USB VBUS physical check (blocked: the user's hands; optional, since `off` now cuts the port).

## Later

- [x] `LAND-LANES` (`01395d93`): added `GATE_PART=docs` to `scripts/gate.sh` (warm 52 s vs 237 s full
      gate) and `$T/green/$code_key.code-gate` lane selection in `scripts/land/l-train.sh` for docs-
      and board-runs-only trains.
- [x] `CTL-DATA-PARTITION-SLOW` (`a0ccdb11`, verified 2026-12-03): `cargo test -q -p lemnos-ctl --test
      data_partition` runs 25/25 tests in `1.28 s` (full `lemnos-ctl` crate `27.42 s` wall, well under
      the 60 s one-minute rule).

## Dropped

- `G22`, `G23` (dropped from the board #2 completion scope, 2026-11-28): their scope note, `notes/G22-23-scope.md`, was never
  committed and is gone. What git holds of G22 (`287c4d94`) is stand-in and consumer-test work, not board work.
- `GAIA-SLOT-FIELD` (dropped, 2026-12-03): introduced in `3e4d0659` as an external ask without a spec;
  no commit, note, test, or file in Lemnos or the image builder defines or requests it.

## Recorded, no fix (not open work)

- `DWC2-NPTX-FIFO`: dwc2 on board #2 logs "Invalid parameter g_np_tx_fifo_size=1024". The driver's own
  default is clamped to the hardware's 32 words, which hold ep0's 64-byte packets. Nothing sets it.
  Recorded only.
- Unreproduced one-off flakes (diagnostics remain in tree; reopen only on recurrence, no reruns):
  - `FLAKE-COMPOSE-START0` (ltrain 75 at load ~115): `stream-compose-check` now waits for nonzero `ADDR0`
    and logs warm-up sequence, `ADDR0`, and receiver counters on miss.
  - `FLAKE-QEMU-SEEN-FAKES` (ltrain 73 at load 92/116/108; 20/20 clean at load 104): fixed 60 s fake
    lifetime removed (`ead64054`); diagnostics log liveness/comm/state/parent/cgroup/ps on miss.
  - `FLAKE-CONTROLLER-CASE3` (`e3e9082e` post-ENOSPC; 3/3 + 24/24 clean under 12x parallel CPUQuota 300%).
  - `FLAKE-HEALTH-DEGRADED-1S` (`e3e9082e` post-ENOSPC; 3/3 + 96/96 clean under 24x parallel CPUQuota 300%).
  - `M9` (four unexplained flakes; 150 + 150 loops clean).
  - `FLAKE-CETE` (single stall; per-tick wall time and wchan diagnostics in tree).
