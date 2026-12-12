# Drivers and contracts

Every driver and every contract in the repository, with the state each is in. Three states:

- **Serves its contract**: built into the daemon, and its contract's methods do real work.
- **Refuses to run**: the code is there and checked, but it refuses its main job, and the row says
  why.
- **Library only**: code that other crates build on, or a driver that is not built into the daemon.
  A board file cannot name it.

A state says what the code does. It does not say the driver has run on hardware. The drivers of
the reference board's camera path and chips have run there; most others have not.
[Hardware status](hardware-status.md) says which, driver by driver.

Each driver's own settings are documented at the top of its crate, `drivers/<crate>/src/lib.rs`.
The name in the first column is what a board file writes after `driver =`. The commands below show
that the names are the ones the daemon knows:

```sh
grep -c 'entry::<' service/lemnosd/src/builtin.rs
python3 scripts/generate-builtins.py --check
```

## Chips and small parts

| Driver | Provides | Needs | State |
|---|---|---|---|
| `bmi088` | `accelerometer/1`, `gyroscope/1`, `temperature/1` | `bus`: I2C; `clock`: host clock | Serves its contract. Takes each die's calibration, `accel_cal_*` and `gyro_cal_*` ([Sensor calibration](#sensor-calibration)), which reads and batch records both go through. Optional `mount_roll_deg`, `mount_pitch_deg`, `mount_yaw_deg` (quarter turns) give every sample, read or batch, in the board's axes. A read takes the data registers, one transfer, with the FIFO on or off. Batches only with `fifo = true`; the FIFO is read in bursts of 32 frames. Accelerometer batches are stamped from the chip's sensor time, and gyroscope batches from its FIFO's fill (`clock` reads the bracket around each); every sample is delivered from the first batch: tick-time stamps until the die's clock converges, then the clock's, and tick time again after a re-anchor or a wide bracket (`at_ns` is always a plain time; `read_batch_stamped` says each record's mode). `temperature/1` reads the die temperature from the accelerometer die, one 2-byte transfer; the chip updates it every 1.28 s. A still log that records it can separate thermal drift from bias instability |
| `bmm150` | `magnetometer/1`, `self-test/1` | `bus`: I2C; `clock`: host clock | Serves its contract. Reads only on a host-owned device. Takes the unit's calibration, `mag_cal_*` ([Sensor calibration](#sensor-calibration)); `read_stamped` is the reading at the host clock's time |
| `generic-magnetometer` | `magnetometer/1` | `bus`: I2C; `description`: the chip's text | Serves its contract. The [description form](writing-a-driver.md#the-description-form), as are the four below. Each three-axis description driver takes its own sensor's calibration (`mag_cal_*`, `accel_cal_*`, `gyro_cal_*`, [Sensor calibration](#sensor-calibration)) and refuses another sensor's by name; `read_stamped` answers `NOT_SUPPORTED` |
| `generic-accelerometer` | `accelerometer/1` | `bus`: I2C; `description`: the chip's text | Serves its contract. `read` only: no batches, a description has no FIFO |
| `generic-gyroscope` | `gyroscope/1` | `bus`: I2C; `description`: the chip's text | Serves its contract. `read` only: no batches, a description has no FIFO |
| `generic-temperature` | `temperature/1` | `bus`: I2C; `description`: the chip's text | Serves its contract |
| `generic-power-monitor` | `power-monitor/1` | `bus`: I2C; `description`: the chip's text | Serves its contract. The chip's own registers give all four values |
| `modbus-magnetometer` | `magnetometer/1` | `uart`: a UART; `description`: the chip's text, starting `modbus` | Serves its contract. The description form for a [Modbus RTU device](writing-a-driver.md#a-chip-on-modbus), as are the four below: each read is a request and its checked reply |
| `modbus-accelerometer` | `accelerometer/1` | `uart`: a UART; `description`: the chip's text, starting `modbus` | Serves its contract. `read` only |
| `modbus-gyroscope` | `gyroscope/1` | `uart`: a UART; `description`: the chip's text, starting `modbus` | Serves its contract. `read` only |
| `modbus-temperature` | `temperature/1` | `uart`: a UART; `description`: the chip's text, starting `modbus` | Serves its contract |
| `modbus-power-monitor` | `power-monitor/1` | `uart`: a UART; `description`: the chip's text, starting `modbus` | Serves its contract |
| `ina2xx` | `power-monitor/1`, `self-test/1` | `bus`: I2C; `chip`: `ina226`, `ina238` or `ina260` | Serves its contract |
| `vcm` | `lens/1` | `bus`: I2C; `chip`; optional `direction`, `settle_us` | Serves its contract. The position is unknown until the first move. Direction and settle time are unknown unless the board gives them |
| `ws2812` | `pixels/1` | `bus`: SPI device, or a `pio-out` name (PIO state machine running the strip's 800 kHz program) | Serves its contract. The PIO program's timing is untested on board (`Q1.md`) |
| `gpio-power-switch` | `power-switch/1` | `line`: GPIO; optional `fault`: GPIO | Serves its contract. On and off only |
| `raw-bus` | `raw-bus/1` | any of `i2c`, `spi`, `line`, `pwm`, `uart` | Serves its contract. Closed by default: each bus is allowed only by `config`, and writes only with `writes = true`; reads, including a register read (a pointer, then a read), need no `writes`. A UART's frame is set at bind; reading it needs no `writes`. The transfer lists (`i2c_transactions`, `spi_transfers`) take up to 8 ops or transfers each; a list that writes needs `writes` as a single write does, and an SPI list needs its SPI bus named as `raw_spi` as well as `spi` (the same bus, opened for each transfer's own settings). A client may `claim` the device: while it holds the claim every other caller's driving call is `BUSY` (reading the line and its edges stays open), it alone configures the line (`line_configure`: direction, bias, drive, edges, debounce), and the claim ends with `release` or when the client goes, with the line put in `line_safe` (`input`, `low`, `high` or `keep`; default the bind-time line settings, else an input with no bias) and the PWM channel in `pwm_safe` (`off`, the default, or `keep`). `read_edges` is the line's last 32 edges with sequence numbers, not consumed by a read, and can be subscribed to (reading `events`). Edges come from the kernel's line events (GPIO character device); untested on board |
| `ov4688` | `camera.sensor/1` | `bus`: I2C; optional `values` stream | Serves its contract (4 MP rolling-shutter `BayerOrder::Bggr` RAW10, shared silicon ID `0x4688` with OV4689, 4-lane MIPI CSI-2 at 1008 Mbps/lane, 2 modes: 2688x1520 at 30 fps and 90 fps, piecewise-linear analogue gain mapping, hardware digital gain, inverted HFLIP). Provenance: Linux v7.3.5 `drivers/media/i2c/ov4689.c` and OmniVision OV4688/OV4689 register map. Restarts on bus error and silence past `max(4 frame periods, 250 ms)`; zero-alloc steady state; **untested on hardware** (`OV4688.md`) |
| `ov9282` | `camera.sensor/1` | `bus`: I2C; optional `values` stream | Serves its contract (1 MP monochrome global-shutter, `BayerOrder::Mono`, 6 modes: 1280x800, 1280x720, and 2x2-binned 640x400 at RAW10 and RAW8). Provenance: Linux v7.3.5 `drivers/media/i2c/ov9282.c` and OmniVision OV9282 register map. Restarts on bus error and silence past `max(4 frame periods, 250 ms)`; zero-alloc steady state. Its `no_std` chip core (`chip::Ov9282I2c`) is the one driver for the OV9281 and the OV9282, and also sets the strobe output and the `FSIN` external trigger; **untested on hardware** (`OV9282.md`) |
| `ov9782` | `camera.sensor/1` | `bus`: I2C; optional `values` stream | Serves its contract. Modes 0 and 1 measured on the reference board with both clock-lane settings, the exposure limit and the clamp of a value outside the limits, and a bus trace with no OTP access (`D8.md`). Exposure latch verified on a lit scene on the reference board (`D10.md`, 90/90 posts across `post_values`, `set_controls`, and phase sweep landing on `completed_in + 2`, confirming `exposure_delay = 2`). Restarts itself after a bus error and when its linked receiver's frame-start count stands still past `max(4 frame periods, 250 ms)` (`docs/streams.md`, "The sensor that stops sending"); health is `failed` meanwhile |

## Devices with no bus of their own

| Driver | Provides | Needs | State |
|---|---|---|---|
| `orientation` | `orientation/1` | `accel`, `gyro`, optional `mag`: devices; optional `mode` (`"6axis"` or `"9axis"`), `algorithm`, `kp`, `ki`, `beta`, `mount_*_deg`, `mag_mount_roll_deg`/`_pitch_deg`/`_yaw_deg`, `mag_bias_x_ut`/`_y_ut`/`_z_ut`, `mag_soft_iron_xx`/`_yy`/`_zz`/`_xy`/`_xz`/`_yz`, `gyro_bias_x`/`_y`/`_z`, `auto_gyro_bias`, `declination_deg`, `dip_deg` | Serves its contract. Not a heading source: its 6-axis yaw is the gyroscope summed about the board's z from bind, with no reference; a heading about up is the consumer's own fusion of the IMU's stamped samples. It finds no calibration itself. 9-axis needs the magnetometer's fit, its hard-iron offset in µT and soft-iron matrix, all nine keys as `lemnos-mag-fit` prints them from a rotation capture, kept in the unit's settings ([boards](boards.md#unit-settings)); `mode = "9axis"` without one is refused by the first key missing, and with no `mode` a board without one runs 6-axis. The board file gives the magnetometer's rotation to the IMU and the gyroscope's zero-rate bias in rad/s; `auto_gyro_bias = true` tracks that bias while the board is still, which holds a 6-axis yaw steady at rest. A 6-axis run is the board's choice and reads `Ok`, its yaw relative; `Degraded` means the chosen mode cannot run (9-axis with its magnetometer failing or ignored) |
| `fan-control` | `fan-control/1` | `fan`, `t0` and optional `t1` to `t3`: devices | Serves its contract. A failed fan write asks the fan for full duty (`release`) and is retried with a backoff capped at 8 s. While its writes are refused the duty item is the fan's read-back, and health says whether the safe state is applied. When the host binds the fan out, or its reads fail too, the duty item is absent, and health says the duty is unknown. Stopped or disabled, it hands the fan back to the duty and mode it had before the take-over (`hand_back`) |
| `status-light` | `light/1` | `pixels`: a device | Serves its contract. Each caller that shows is an owner of a layer (a slot it picks, 0 to 3) at a priority. A layer holds one look (`show`, which covers every LED) or one frame (`show_frame`, which sets the LEDs it names). Each LED shows the value of the highest-priority owner that set it, the higher layer on a tie; the highest look is the base, and the default `status.ok` shows where no owner set an LED. Nothing is blended. When a caller goes (its connection closes, or it dies), its layers end and the rest stand. `clear(layer)` and `clear_all` empty only the layers the caller owns. `current` reads the composed ring with no ownership: a generation that goes up with each change, and per LED its colour, owner and priority. Subscribing to `current` is the change feed; the daemon grants at most one value per 20 ms |
| `indicator` | `indicator/1`, `self-test/1`, `pixels/1` | `pixels`: a device (the LED strip, or a GPIO LED driver that provides `pixels/1`); `brightness`, `ceiling`, `state.<name>` patterns, the `locate` pattern and `done_ms` in `config` | The only writer of its LEDs, in layers, the top one shown: the idle pattern; an application's frames, sent to the indicator itself over `pixels/1` (one owner; gone when its owner goes or calls `release`); a named state (the contract's 14: `receiving`, `writing`, `verifying`, `failed`, the flash phases, and `done`, for `done_ms` or until another state when 0; `link_lost` when the caller of a working state goes), each drawn with the pattern the board gives it (`solid`, `blink`, `chase`, `bar`, `breathe`, `fade`, `bloom`, `comet`, `halves`, `off`), a same-state progress update carrying its pattern on; the lamp self-test; and `locate`, for the seconds asked, over everything. A covered layer keeps what it is given and shows again when the one over it ends. Over every layer, a brightness ceiling caps the light sent to each LED (its brightest colour plus its white), keeping its colour: each caller holds at most one (`hold_ceiling`, until `release_ceiling` or the caller goes), the board may set one in `ceiling` that always holds, the lowest is in force, 0 is dark; `ceiling` and `ceiling_holder` read it back. The layers are not changed by it. An unknown state is refused. Allocates nothing once started |
| `pwm-channel-fan` | `fan/1` | `pwm`: a PWM channel, and optional `tach`: a GPIO line | Serves its contract. Drives the PWM directly, with no kernel fan driver between. Full duty at start, on release, and when stopped. On hand-back it goes to the board's `default_duty` (per mille, 0 to 1000) when one is declared, and to full duty when none is: it records no baseline. `override_for(duty, ms)` (1 s to 10 min, else `INVALID_ARGUMENT`) holds the duty for `ms`, and the channel is handed back on the tick at the deadline, as `hand_back` does; the tick after the call arms the deadline, and a new set, release, override or hand-back replaces it. The last caller to `set_duty` or `release` owns the channel: when that caller goes (its connection closes or it dies), the channel is handed back as `hand_back` does, and an older caller going changes nothing |
| `hwmon-fan` | `fan/1`, `self-test/1` | a hwmon node, by `name` or `hwmon` | Serves its contract, for a fan the kernel exposes through hwmon. Takes the fan over at the first `set_duty`, recording `pwm1` and `pwm1_enable` first. `hand_back` puts both back, the value first; `release` puts the fan at full duty (the safe state for a failure), and dropping the driver does the same if it still holds the fan. The last caller to `set_duty` or `release` owns the fan: when that caller goes (its connection closes or it is killed), the driver is told (`caller_gone`) and hands the fan back as `hand_back` does, within the bound of one call to the driver; a hand-back that fails is owed and retried from the tick, after 1, 2 and 4 s, then every 8 s. An older caller going changes nothing. A killed daemon runs no code, so the fan keeps the last duty. `override_for(duty, ms)` (1 s to 10 min, else `INVALID_ARGUMENT`) sets the duty for `ms` and then hands the fan back on the tick at its deadline, as `hand_back` does: the next tick is given the deadline as its due time. A new set, release, override or hand-back replaces the timer, and the owner's going hands the fan back at once. The baseline is the kernel's governor (`pwm1_enable` 2) in the usual case: a fan whose `pwm1_enable` cannot be read is not taken, so there is never a missing mode to fall back from, and the board's `default_duty` does not apply to a hwmon fan |
| `thermal-zone` | `temperature/1` | `path`: a thermal zone | Serves its contract. Run on the reference board (`B13.md`) |
| `hwmon-power` | `power-monitor/1` | a hwmon node by `hwmon` or `name`, optional `voltage_channel` (default 1), `current_channel`, `power_channel`, `sys_root` | Zero-allocation read-only Linux `/sys/class/hwmon` power rail reader (`in*_input` mV, `curr*_input` mA, `power*_input` uW); works on host-owned boards |
| `hwmon-temperature` | `temperature/1` | a hwmon node by `hwmon` or `name`, optional `channel` (default 1), `min_c`, `max_c`, `warn_below_c`, `warn_above_c`, `sys_root` | Zero-allocation read-only Linux `/sys/class/hwmon` temperature reader (`temp*_input` millidegrees C); works on host-owned boards |
| `hwmon-voltage` | `voltage/1` | a hwmon node by `hwmon` or `name`, optional `channel` (default 0), `warn_below_v`, `warn_above_v`, `sys_root` | Zero-allocation read-only Linux `/sys/class/hwmon` voltage rail reader (`in*_input` mV -> V); works on host-owned boards |
| `gpu-lease` | `gpu-lease/1` | nothing | Serves its contract. The lease is advisory: nothing is enforced on the GPU |
| `host-clock` | no contract | nothing | Runs. Shows the kernel's clock source and whether an RTC set the clock, as values |
| `hw-watchdog` | `self-test/1` | `uses = { watchdog = "watchdog:NODE" }` (the watchdog by its device-tree node), or `device`: a numbered watchdog node such as `watchdog0`; and `keepalive = true` on the device | Sets the timeout (`timeout_s`, default 15 s, clamped to the device's range) and reads it back. Feeds the node at half the timeout, only while the daemon is healthy (see [If the daemon dies](daemon.md#if-the-daemon-dies)). Never writes the magic close |

## The board's own system

| Driver | Provides | Needs | State |
|---|---|---|---|
| `system-security` | `system.security/1` | `record` (required), `keys`, `orion` from the board's `[security]` table; `uses = { slots, flash, identity, orion, operator }` for the stakeholders that answer `system.security-precondition/1` and the board's serial (`docs/slots.md`, "The security switch") | Serves the board security switch: `state`, `precheck`, `set` (with the authorization an off needs when the board holds a trust root) and `request_off` (what that authorization signs) and `set_on_with_operator` (enrols the person through the `operator` device, then the precheck, then on: `docs/slots.md`, "Turning it on with an operator"). Turning off is authorized under the board's trust root (`docs/slots.md`, "Turning it off"). Writes the record (two copies, CRC, generation) and renders the view with a rename. Reads absent as off and corrupt as on. Refuses a change by name when a stakeholder says what stops it. Refuses turning on while Orion is on the board unless Orion says yes (refused by name when no `orion` device is bound or Orion does not answer); with `orion = false` it says in `state`, and in a `note:` reply to `set` on, that Orion is not covered. Tested in unit and start tests; untested on board (`S2.md`, `S2b.md`) |
| `system-slots` | `system.slots/1`, `system.security-precondition/1`, `system.start/1` | nothing; `data` and `boot` partitions, `record`, `keys`, `boot_args` in `config` (`docs/slots.md`) | Serves its contract. Installs a slot bundle as a long job, streamed or from a file in `.incoming`, checked against its schema 3 manifest and refused when built for another board (the board file's `[board] id`); a signature is always checked and shown, and the security switch (`docs/slots.md`, "The security switch") refuses bundles no trusted key signed (off by default). Sets the default, boots a slot on trial, confirms, removes and keeps the last few. Keeps the boot history (`boots`, one line per boot, `docs/slots.md`). With an `indicator` need (`uses = { indicator = "<id>" }`) it shows `receiving` (with its progress), `verifying`, `done` or `failed` as an install runs. Never over the running or the default slot. `info` states how the last install attempt ended (`last_attempt`: slot, `installed`, `refused`, `cancelled`, `interrupted` or `failed`, the reason the starter was given, bytes and the monotonic time) for any session, in memory for the daemon's life (`docs/slots.md`, "The last install attempt"). On raw NAND (`ubi`, `record = "ubi"`) the images and the record are UBI volumes, replaced by atomic rename. Untested on board (`I5.md`, `I5c.md`) |
| `system-flash` | `system.flash/1`, `system.security-precondition/1` | `path` or `controller` (the one target: its node, or the device-tree path of the storage controller it is the one whole disk under), `allow_first_flash`, `kind` (`block`, `file`, `mtd`), `image` and `mark_bad` (mtd), `max_dict_mb` (1 to 8), `keys`, `mountinfo`, `proof` (devices of which one must be bound before anything is written) in `config`; an optional `indicator` need (`docs/slots.md`, "First flash") | Serves its contract. Writes a whole first-flash image, streamed through `data` (or from a bridge's stream), decoded on the board (xz with a pure-Rust streaming decoder: one image stream and an optional signature-record stream; or raw), checked against its manifest's SHA-256 and size, its record checked against the one given, and re-read as a partition table. A signed image is verified against the board's keys with the signed message the board rebuilds; the policy (`require_signed`) is in `docs/slots.md`, "First flash". Refused unless `allow_first_flash` is set, on the running system's device, and for an image larger than the target. Raw NAND (`kind = "mtd"`): one driver per partition, bad blocks and erase through `drivers/system-flash-sys`, every block read back, UBI erase counts carried forward (`docs/slots.md`, "Raw NAND"). Untested on board (`W1.md`, `W1b.md`) |
| `orion-precheck` | `system.security-precondition/1`, `system.operator/1` | `address` (an Orion socket or `unix:<path>`; unset, the board's own socket). Holds its own Orion session on a worker thread, reconnects on a backoff (1 s to 8 s), and never gives up. Serves `security_precheck` for the switch (`docs/slots.md`, "The Orion precheck"), and enrols an operator with every right through Orion's `enroll_with_everything` (`system.operator/1`, "Turning it on with an operator") |
| `system-identity` | `system.identity/1` | nothing; `serial` source, `name`, `revision`, `data` in `config`; the family is the board's `[board] id` | Serves the board's identity facts: `serial`, `family`, `model` and the running slot's `version.slot`, `version.product`, `version.os`. Binds fail when a serial source cannot be read, so the host retries. Untested on board (`P1.md`) |
| `system-reboot` | `system.reboot/1` | `data` (the data partition, `/data` by default) | Serves its contract. Leaves the caller's request for the boot history, then asks the restart helper (`restart_socket`, `/run/lemnos-restart.sock` by default; packaging/README.md, "The restart helper"). `reboot_to("rpiboot")` restarts into the board's way back when the board file declares it (`[boot] loop_return`, given by the host): refused by name while the security switch is on, the firmware's one-shot set through the mailbox its root phase holds (`vcio`), then the same restart. See docs/slots.md, "The way back on request" |
| `rpi-throttled` | `system.throttled/1` | nothing; optional `vcio` (default `/dev/vcio`) or `sim_word` in `config` | Reads the firmware's throttled word (mailbox tag `0x00030046` with value 0) over the held `/dev/vcio` mailbox without clearing sticky bits, decoding the four current and four sticky flags. Simulated boards use `sim_word`. Untested on board (`THROTTLED-READ.md`) |
| `system-stats` | `system.stats/1` | nothing; optional `proc_root` (default `/proc`) in `config` | Zero-allocation Linux `/proc` reader serving CPU busy permille and tick counters (`/proc/stat`), total/available/free KiB (`/proc/meminfo`), 1/5/15-minute load averages (`/proc/loadavg`), and uptime milliseconds (`/proc/uptime`) using pre-opened file handles and a fixed buffer; works on host-owned boards |
| `linux-storage` | `system.storage/1` | `path`: a mounted directory; optional `block_device`, `sys_block` (default `/sys/block`), `warn_used_permille` | Zero-allocation Linux `fstatvfs` and `/sys/block/<dev>/stat` reader serving capacity KiB, used permille, inode counts, read-only flag, sector counters, and optional eMMC wear estimates; works on host-owned boards |
| `linux-netdev` | `system.netdev/1` | `interface`: a network or SocketCAN interface name; optional `sys_net` (default `/sys/class/net`) | Zero-allocation Linux `/sys/class/net/<interface>` reader serving `operstate`, `carrier`, `speed_mbps`, `mtu`, `statistics/*`, and, for a CAN controller (`type == 280`, `ARPHRD_CAN`, with CAN data in its link message), its state, error counters and bus-off count, read from the routing socket (`IFLA_LINKINFO` → `IFLA_INFO_DATA`: `IFLA_CAN_STATE`, `IFLA_CAN_BERR_COUNTER`; `IFLA_INFO_XSTATS`: `bus_off`). The `can_*` items are described only for such a controller, not for other interfaces or a virtual CAN interface. A CAN controller's health follows its state: error-active and sleeping are ok; error-warning, error-passive, bus-off and stopped are degraded with the reason in words (error-passive with TX errors at 128 and none received asks whether another node is on the bus). Works on host-owned boards; the CAN state, counters and health rule ran on a board (`testing/board-runs/NETDEV-CAN.md`) |
| `linux-usb` | `system.usb/1` | nothing; optional `sys_usb` (default `/sys/bus/usb/devices`) | Zero-allocation Linux `/sys/bus/usb/devices` scanner (`getdents64` + `openat`) serving attached device/root-hub/speed/configured counts and total declared `bMaxPower` mA; works on host-owned boards |
| `linux-iio-imu` | `accelerometer/1`, `gyroscope/1` | nothing; optional `path`, `name`, or `sys_iio` (default `/sys/bus/iio/devices`) in `config` | Zero-allocation Linux IIO sysfs 6-axis IMU reader (`in_accel_*` in m/s², `in_anglvel_*` in rad/s). Refuses `Absent` when no matching IIO IMU exists rather than reporting fake data; works on host-owned boards. Takes `accel_cal_*` and `gyro_cal_*` ([Sensor calibration](#sensor-calibration)) |
| `nt4-imu` | `accelerometer/1`, `gyroscope/1` | `topic`, `accel_unit` (`g` or `m/s2`) and `gyro_unit` (`deg/s` or `rad/s`) in `config`; optional `server` (default `127.0.0.1:5810`), `accel_field`, `gyro_field`, `period_ms`, `stale_ms` | Subscribes to an IMU that a host daemon publishes as an NT4 struct topic, takes the field layout from the struct's schema, and serves the newest sample in m/s² and rad/s, and batches of every sample stamped with its own NT4 time (synced to the host clock with NT4's time sync). Publishes nothing and opens no device node; works on host-owned boards. Reconnects capped at 8 s. A systemd board installs the drop-in `lemnosd.service.d/nt4.conf` for its TCP connection. Takes `accel_cal_*` and `gyro_cal_*` ([Sensor calibration](#sensor-calibration)), applied as each sample is taken, so reads and batches agree |
| `named-files` | `lemnos.files/1` | `data`, `boot`, `sys_block`, `usb_devices`, `module`, and the image's `tree_overlay`, `tree_boot`, `tree_modprobe` paths (all optional, with the defaults `docs/daemon.md` gives) | Serves the `lemnos/` names (`docs/daemon.md`, "Named files"): each is a snapshot taken when a reader opens it, read in pieces, and closed. Lists what it serves in `lemnos/index`; works on host-owned boards |

## USB

| Driver | Provides | Needs | State |
|---|---|---|---|
| `uvc` | `camera.frames/1` | `usb`: a USB device; `frames` stream | Serves its contract. Keeps 4 isochronous transfers queued while streaming. A frame larger than `frame_bytes` is dropped and counted. An `[[each]]` entry matching `usb:class:0e` binds it to every camera plugged in |
| `coral-loader` | no contract | `usb`: a USB device; `firmware`: a file | Runs. Loads the firmware file the board file names over DFU, then resets the device. It never reads the firmware |
| `usb-gadget` | `usb.function/1` | `function`: `udc:NAME`; optional `data` stream | Serves its contract. A caller serves the endpoints, isochronous ones in alternate settings among them. An NCM function may name its interface (`ifname=`); the kernel's name is described as `ifname` once bound; `pair_lent` says whether a caller holds the bulk pair |

## Camera receivers and ISPs

| Driver | Provides | Needs | State |
|---|---|---|---|
| `rp1-csi2` | `camera.receiver/1` | the kernel module; `frames` stream of dma-bufs | Serves its contract. Run on the reference board at 57 to 145 fps, with 200 stops each by `STOP`, client kill, daemon kill and unbind (`D5.md`). Its `frames` stream takes `buffers` 1 to 64 (`MAX_BUFFERS` in `relay.rs`; 0 or more than 64 is refused at start); the receiver needs one buffer free to receive into and holds one more while a frame is written, so the usable minimum is the number of frames a consumer holds at once plus two; a consumer that holds every buffer stops frames arriving, and the receiver then answers `frame_starts` with "cannot say now", so a sensor's frame watch does not restart the sensor for it. While no buffer is armed (`ADDR0 == 0`), the hardware raises no frame-start interrupt and moves no counter, so `counters().dropped` undercounts on hardware (the receiver does not know the sensor's dynamic or on-demand frame period and does not synthesize drops from timestamp gaps) |
| `pisp-fe` | `camera.isp/1`, `isp.pisp/1` | the kernel module; `config` stream, optional `statistics`, `output0`, `output1` | Serves its contract. Temporal denoise and line events are not supported. Outputs 0 and 1 and statistics run on the reference board, with 200 stops each way (`D7.md`) |
| `pisp-be` | `camera.isp/1`, `isp.pisp/1` | the kernel module; `config`, `input`, `output0` streams, optional `output1` | Serves its contract. No statistics stream, no line events. Run on the reference board: the same output and round trip as the stock driver (`D6.md`) |
| `rkcif` | `camera.receiver/1` | the vendor kernel's media graph; optional `frames` stream | Serves its contract. Routes a MIPI channel and says which ISP it feeds. Frames only on the raw path, when `frames` and `capture` are set |
| `rkisp` | `camera.isp/1` | the vendor kernel's ISP nodes; `config`, `statistics`, `output0` streams | Serves its contract. No input stream: frames come from the receiver |
| `sunxi-vin` | `camera.receiver/1` | the vendor kernel's capture node; `frames` stream | Serves its contract |
| `isp600` | `camera.isp/1`, `isp.isp600/1` | the vendor kernel's nodes; `config`, `statistics`, `output0` streams | Serves its contract. No input stream. Tuning is the caller's: only the blocks in [ISP600 tuning](#isp600-tuning-what-is-public) are encoded, and the rest are unsupported |
| `k230-capture` | `camera.receiver/1` | `lemnos.ko` (`k230_isp`), or the vendor node with `dma`: `dma:BLOCK` from the kernel module; `frames` stream | Serves its contract. On the module's way it holds the ISP's frames role, so `k230isp` can configure the same ISP and read its statistics at once. The register facts it relies on are unconfirmed |
| `k230isp` | `camera.isp/1` | the vendor node, or `lemnos.ko` (`k230_isp`); `config`, `statistics` streams | Configuration and statistics only: inputs and outputs are refused, and no register that takes an address can be written. On the module's way it holds the ISP's configuration role, beside `k230-capture`'s frames. Frames through one driver go through `k230isp-frames` |
| `k230isp-frames` | `camera.isp/1` | `lemnos.ko` (`k230_isp`); `config`, `statistics`, `output0` streams | Frames from the sensor into the caller's dma-bufs, NV12 or NV16 at the input's size, with the configuration and statistics of `k230isp`. The module writes every plane's address and the size the block wraps within, and switches buffers only at a frame's end. A frame comes out when the next job takes the path. No input stream. The register facts it relies on are unconfirmed |

### ISP600 tuning: what is public

The ISP600 is `isp600` (`camera.isp/1`, `isp.isp600/1`), with its library in `lemnos-driver-isp600`.
Its load image is the caller's: the library encodes only the blocks below whose register encodings a
public source defines (`drivers/isp600/src/tuning.rs`), and refuses the words that name memory or set
how far the block reads or writes. Nothing here has run on a board (`testing/board-runs/U3.md`,
`testing/board-runs/U4.md`).

| Block | Encoding | Where it is defined |
|---|---|---|
| Channel black level and bit depths (`CH0` to `CH2` expand) | Encoded (`tuning::expand`); the setter keeps the word's other bits. Black level's value is not | `isp600_reg.h` in `radxa/allwinner-bsp` at `2045a3ca`, GPL-2.0. The library's default word is 12 bits in and out (`library_tests`) |
| Module enables | Encoded (`tuning::Image::set_modules`); reserved bits refused | `isp600_reg_cfg.h`, `isp600_reg.h`, same source, GPL-2.0 |
| Temporal denoise record enable | Encoded (`tuning::Image::set_temporal_record`), keeping the word's other bits, which the library's default sets (`library_tests`). Its buffers and the lossless group are kernel-owned | `isp600_reg.h`, same source, GPL-2.0 |
| Temporal denoise lossless group (`D3D_LBC_CFG0` to `CFG5`) | Not settable: refused as an extent word | `isp600_reg_cfg.c`, `sunxi_isp.c`, same source: derived from frame width |
| White balance gains, colour correction matrix, gamma, tone, lens shading, DRC, CEM, spatial denoise, sharpen | No encoding. The table places and sizes are public; the register words are not | Places and sizes: both sources. The register writers are only in `libisp_algo.so` of the library (below), which is not read |
| Statistics windows (AE, AF, AWB, histogram, flicker) and every statistics decode | No decode. The part sizes and offsets are public; the decode is not | Sizes and offsets: both sources. The decode (`isp_handle_stats`) is declared in the library but defined only in `libisp_algo.so`. The kernel copies the statistics as bytes (`vin_h3a.c`) |

Sources checked:

- `radxa/allwinner-bsp` at `2045a3ca2a01f088c0314dc924bda59d154e363e` (GPL-2.0 kernel). The ISP600 headers
  and `isp600_reg_cfg.c`, `sunxi_isp.c`, `vin_h3a.c`, `isp_tuning_priv.h`, `isp_comm.h`. Every usable fact above
  comes from here, and the rest of the table from the library. Its `drivers/vfe/lib/libisp_32` and `libisp_64` are
  binaries and are not read.
- `radxa/allwinner-isp6xx` at `516fd7443810e0807b289829dbae1ae5a62e0cb5` (the `main` branch, 2026-11-05), the
  vendor user-space ISP library. Used for these facts, for ISP 602, the version `scripts/mksetup.sh` gives the
  A733: `isp6xx/libisp/include/isp_comm.h` (every load, table and statistics size and offset), and
  `isp6xx/libisp/isp_manage/isp_manage.c` (`__isp_alloc_reg_tbl`, the default register words; the vectors are
  in `drivers/isp600/src/library_tests.rs`). Its register writers, its statistics decode and `isp_map_addr`
  are declared in its headers but defined only in prebuilt `out/isp602/.../libisp_algo.so`, which is not read.
  Its `out/` directories hold other prebuilt binaries too, also not read.
- `radxa/allwinner-isp6xx` `isp520/`, `isp522/` (other chips): not read for the ISP600.
- `hutchx86/freewinner` (AGPL-3.0) and other clean-room projects: not vendor sources, so not used as facts.

Licence: the library carries no open licence (its only `LICENSE` is the MIT licence of the bundled
iniparser, under `isp6xx/libisp/iniparser/`, which does not cover the library). On 2026-11-13 the owner ruled
that its facts may be transcribed here, as for every other layout library in the tree, with nothing copied
and nothing linked or vendored. The owner will revisit this before anything is distributed.


## Image blocks

| Driver | Provides | Needs | State |
|---|---|---|---|
| `rga` | `image.scaler/1`, `image.convert/1`, `image.blend/1` | optional `scale`, `convert`, `blend` streams; `soc` | Serves its contract. Nothing is computed in software: an operation the hardware route lacks is `NOT_SUPPORTED` |
| `g2d` | `image.convert/1` | `jobs` stream of dma-bufs | Serves its contract |
| `rkvpss` | `image.scaler/1` | `jobs` stream of dma-bufs | Serves its contract |
| `nonai2d` | `image.convert/1` | `jobs` stream of dma-bufs; optional `device` | Serves its contract. One size, one plane: no scaling, and the 4:2:0 formats only through the library with a dma-buf per plane |
| `vglite` | `image.scaler/1`, `image.convert/1` | optional `scale`, `convert` streams of dma-bufs, at least one | Serves its contract. Every image is copied through the GPU's own staging memory, since its kernel can't be trusted with a dma-buf in pieces. The area filter only halves. Not `image.blend/1`: its blend is straight alpha only |

## Codec blocks

| Driver | Provides | Needs | State |
|---|---|---|---|
| `rk-mpp` (crate `rk-mpp-codec`) | `codec.block/1` | `jobs` stream of dma-bufs | Serves its contract. The caller writes the register set; the driver checks every descriptor, offset and length. JPEG blocks included |
| `rk-iep` | `codec.block/1` | `jobs` stream of dma-bufs | Serves its contract |
| `v4l2-stateless` (crate `m2m-decode`) | `codec.block/1` | `jobs` stream of dma-bufs | Serves its contract. One media request per job, with the caller's controls as bytes. H.264 (`S264`) and HEVC (`S265`) take the same job shape. Slots: 0 is the bitstream, 1 and up the picture's planes; a reference is named by its stamp in the controls, not by a slot, and a stamp is a whole number of microseconds (see the crate's `stateless` module, "References") |
| `a733-di` | `codec.block/1` | `jobs` stream of dma-bufs | Serves its contract |
| `k230-vpu` | `codec.block/1` | `jobs` stream of dma-bufs | Serves its contract. Some of the node's private requests are refused |
| `a733-video` | `codec.block/1` | `jobs` stream | With `route = "module"`, encode jobs as register writes and dma-bufs, which `lemnos.ko` checks and runs: it writes every address register itself and refuses a range that doesn't cover what the job's own geometry makes the engine reach. On the vendor route (the default) register reads only, because an address written into a register cannot be bounded from user space. A decode job is refused: the module allows the H.264 encoder's registers only |

The A733 encoder's records and values (`drivers/a733-video/src/encoder`, `lemnos-
driver-a733-video`'s `encoder` module) are the per-macroblock QP map, the per-CTU info word and the
codec, rate-control, pixel, H.264 profile and level, buffer flag and slice values, from the header
files of `mashiqi/A733-Cedarc` at `2e07a43cff96903e962e6ff2f83da6def6cb3d9c` (`vendor/headers/`).
The headers define no register offset or bit position for the encoder, so the encoder builds no job
from them. The H.264 register facts the kernel module uses come from the open sources
`kernel/README.md` names. Those files carry no open licence (that repository's `vendor/README.md`
states it has no written redistribution grant), and the user will revisit that before anything is
distributed. This note is the only place it is recorded, and it is not a gate.

## Neural accelerators

| Driver | Provides | Needs | State |
|---|---|---|---|
| `rknpu` | `npu/1` | the vendor kernel's NPU render node (`node`, or found by its driver); `jobs` stream | Serves its contract. Each program runs in an IOMMU domain of its own that holds only its objects, checked before every run. A program belongs to the caller that loaded it and is unloaded when that caller goes. Confinement holds only while the daemon is the node's sole opener, and whether a program can reach the IOMMU's own registers is not known |
| `vip9000` | `npu/1` | the block driven by `lemnos.ko` (`route = "lemnos"`, its `device` name and a dma-`heap`); `jobs` stream | Serves its contract through the module. While a job runs, the block's MMU maps the module's copy of its program (read-only) and its slots, and nothing else; every program is checked once in the kernel; a fault or a run out of time resets the block and fails the run. Buffers are copied to and from the slots. `route = "vipcore"`, the vendor's node, binds only to refuse every load. Untested on board |
| `coral-edgetpu` | `npu/1` | `usb`: the USB accelerator after its firmware load; `jobs` stream | Serves its contract. The caller's program names every transfer the chip gets; the chip reaches no host memory over USB, so each send and receive is checked against the program's body, its scratch, or the buffer attached at a slot, before the run starts. Parameters kept on the chip are sent again only when another program's are there. A failed transfer fails the run and the chip is brought up again from reset. Ran on a board: firmware load, bring-up and a MobileNet inference with its known answer (`CORAL-EDGETPU.md`) |

## Library crates

A board file cannot name these.

| Crate | What it is | Why it is not a driver |
|---|---|---|
| `k230-kpu` | `npu/1`'s methods over a device trait, with the checks | No Linux device is built, and `load` answers `NOT_SUPPORTED`. The block has no IOMMU and no bus protection, so a job cannot be confined at all without reading the program |
| `k230-ai2d` | The AI2D block's kernel interface, and checked job logic over a device trait | No hardware path: nothing implements the device trait on Linux, because the block's register map is not in the public sources. It serves no contract |
| `k230-gsdma` | Job checks, descriptors, and a Linux device on the engine's node in `lemnos.ko` | No contract driver wraps it. Untested on board |
| `rkaiisp` | The AI-ISP's layouts, parameter checks and ring | Never run on the block. No contract |
| `rk-jpeg` | The JPEG block's register and address model, the decoder's and the encoder's (the encoder's job is built by `lemnos-driver-rkjpege`, re-exported as `encoder`) | The decoder builds no job: no public source says how far its block reaches from each address. JPEG decodes go through `rk-mpp` with the caller's registers. Its tests run the encoder's job on the played kernel |
| `rk-mpp` | The MPP service's checked jobs: a job writes up to 8 runs, each inside one register window of the block. The first-generation encoder has two windows (780 words translated, and 320 raw at word 0x4000). The second-generation encoder (`rk-mpp:rkvenc2`) has its register classes, with only the picture class translated and its OSD class not a window (a job may not name it) | Used by `rk-mpp-codec` and `rk-iep` |
| `codec-jobs` | The job server every `codec.block/1` driver shares | A building block |
| `v4l2-capture` | A capture node that fills a stream's own buffers | Used by `rkcif` and `sunxi-vin` |
| `soc` | Chip description tables | Data |
| `axis-cal` | A three-axis sensor's calibration: its twelve keys, their checks, the correction, its inverse and its id ([Sensor calibration](#sensor-calibration)) | Used by the sensor drivers and by firmware |

## Chip libraries for microcontrollers

About a hundred crates under `drivers/` are chip libraries, not daemon drivers. A board file cannot
name one. Firmware builds one directly on a bus of its own HAL
([The microcontroller host](mcu.md#the-chip-library)).

Each is `#![no_std]`, has no `unsafe`, allocates nothing and uses no floating point. It owns its
bus through the embedded-hal 1.0 traits that `lemnos-hal` re-exports (`lemnos_hal::i2c`, `spi`,
`digital`, `delay`), and with the `async` feature every call has an async twin over
`embedded-hal-async`. Each implements a trait contract: a crate under `contracts/` that holds a
trait and its async twin, with no methods on the wire. Each crate's own text says whether it has
run on its chip.

| Kind | Trait contract (`contracts/`) | Crates |
|---|---|---|
| Accelerometers | `accel` | `adxl345`, `lis2dh12` |
| IMUs | `imu`, `temp-sensor` | `icm42688`, `lsm6dso`, `qmi8658` |
| Magnetometers | `mag`, `temp-sensor` | `lis3mdl`, `mmc5603` |
| Temperature, humidity, pressure | `temp-sensor`, `humidity`, `barometer` | `lm75`, `tmp117`, `sht3x`, `sht4x`, `bme280`, `bmp390`, `lps22hb`, `ms5611` |
| Light, distance, rotation | `ambient-light`, `rangefinder`, `encoder` | `tcs3472`, `veml7700`, `vl53l1x`, `as5600` |
| Power and battery | `power`, `battery` | `ina3221`, `max17048` |
| Converters | `adc`, `dac` | `ads1115`, `mcp4725` |
| Clocks and memory | `rtc`, `eeprom` | `ds3231`, `pcf85063`, `at24c` |
| I/O expanders, PWM, bus switch | `io-expander`, `backlight` | `aw9523`, `mcp23017`, `pcf8574`, `tca9554`, `ch32v003-exio`, `pca9685`, `tca9548a` |
| Fan control | `pwm-fan`, `temp-sensor` | `emc2101` |
| Displays and panels | `display`, `backlight` | `ek79007`, `ili9881c`, `jd9365`, `st7701`, `st7789`, `ssd1306`, `dsi-panel-mcu` |
| Touch | `touch` | `cst816`, `ft5x06`, `gt911` |
| Audio | `audio-codec` | `es8311` |
| Lens focus | `focus` | `dw9807` |
| Ethernet PHYs on MDIO | `net-phy`, `net-link` | `dp83848`, `ip101`, `ksz8081`, `lan8720`, `rtl8201`, `mdio-phy` |
| Ethernet MAC and PHY on SPI | `net-link` | `dm9051`, `enc28j60`, `ksz8851`, `w5500` |
| Ethernet MAC with descriptor DMA | `net-link` (`EthernetFrames`, `NetLink`), PHYs over `MdioBus` | `dw-gmac` |
| USB device controller | the backend's USB port (`lemnos-mcu`) | `dwc2-device` |
| USB serial port and network link | `net-link` (`EthernetFrames`, `NetLink`) | `usb-cdc` |
| Camera sensors | `camera-sensor` (`CameraControl`) | `ar0144`, `ar0234`, `gc0308`, `gc032a`, `gc2053`, `gc2145`, `hm01b0`, `imx219`, `imx258`, `imx290`, `imx296`, `imx327`, `imx335`, `imx415`, `imx462`, `imx477`, `imx519`, `imx585`, `imx662`, `imx678`, `imx708`, `mt9v034`, `nt99141`, `ov13850`, `ov2311`, `ov2640`, `ov2710`, `ov2735`, `ov3660`, `ov5640`, `ov5647`, `ov5693`, `ov7251`, `ov7670`, `ov7725`, `ov8856`, `sc035hgs`, `sc202cs`, `sc2210`, `sc2310`, `sc2336`, `sc3336`, `sc4336` |

`dwc2-device` drives the Synopsys DWC2 USB core in device mode, at full or high speed, as the
microcontroller backend's USB port: with `lemnos_mcu::usb::Function` over it, any USB function
runs on the chip. `usb-cdc` is one such function: a serial port (CDC-ACM) and an Ethernet link
(CDC-NCM) at once, which `net-link`'s USB-NCM link manager turns into a link that gives the host an
address with no setup on the host.

`dw-gmac` drives the Synopsys DesignWare Ethernet MAC and its descriptor DMA through two register
windows and the hal's DMA memory. Its MDIO master is an `MdioBus`, so the PHY drivers (`ip101`,
`lan8720`, `mdio-phy`) run on it, and it owns the PHY's driver and follows its link.

The daemon's own sensor drivers `ov9782`, `ov9282` and `ov4688` each keep their chip in a `chip`
module written the same way, so firmware can use it too. `ov9282`'s is the driver for the OV9281
as well, with the strobe output and the `FSIN` external trigger.

Two more crates under `contracts/` are for firmware, not for the wire:

- `mcu-registry`: a fixed-size table of the firmware's devices, their health, their readings and
  their writable controls. It is the firmware's counterpart of the daemon's device table.
- `net-link`: the `NetLink` trait (link state, IPv4 address, traffic counters), the
  `EthernetFrames` trait that moves a link's frames, the `RadioLink` trait a radio adds (join or
  start a network, leave it, signal, why it went away, and `Rejoin`, the failure rule's schedule
  for joining again), and the network pieces a small node needs, each a state machine over raw frames with no allocation: Ethernet,
  IPv4 and UDP framing, ARP, address conflict detection, link-local and DHCPv4 addresses, DNS and
  mDNS/DNS-SD, ICMP echo, IGMP, LLDP, SNTP and PTP clients, syslog, UDP telemetry, beacons and
  diagnostics, Wake-on-LAN, an access filter, and a USB CDC-NCM link manager. `lan_stack` puts
  them together for a node on Ethernet or USB-NCM.

## Which drivers take a block's own resources

A driver that programs a block itself (writes its registers, takes its interrupt, turns its
clocks on) could take those from the host by the board file's names `regs:`, `irq:`, `clocks:` and
`resets:` (see [Board files](boards.md#resource-names)). On Linux they are the
[kernel module](kernel-module.md)'s, with the block bound to it. No built-in driver takes them
now.

The K230 ISP's drivers reach the ISP through the module's register jobs instead, when the board
file gives them the ISP's platform device as `block` in `config`: the module checks every write
in the kernel and writes every address itself. One ISP serves two roles at once there.
`k230-capture` holds its frames, and `k230isp` its configuration and statistics; the module
merges the bits of the register both write (`isp_ctrl`) and hands each its own interrupt causes.
`k230isp-frames` holds both roles itself. Without `block` each takes its vendor node, and giving
`block` with a vendor setting is refused when the device binds. None falls back from one way to
the other.

The other block drivers keep the kernel driver's own interface, because there the kernel driver
programs the block and Lemnos carries the caller's work to it: the V4L2 and media-graph drivers,
the codec and NPU command services, and `a733-video`, which only reads registers through its
vendor node and writes none. `rp1-csi2`, `pisp-fe`, `pisp-be` and the graphics DMA engine under
`k230-gsdma` are driven inside the module, because their DMA must be checked there, so their
registers never reach user space.

Crates named `drivers/<name>-sys` hold a driver's kernel interface: structures, request numbers
and the `unsafe` that issues them. They are not drivers.

## Used as libraries

Other programs take these crates as plain libraries, with no `lemnosd`, no host and no driver
runtime. Each builds and tests with its default features off, and then its dependency tree
holds no part of the engine: not `lemnos-core`, its macros, `lemnos-hal`, a contract, the client
or the host. `scripts/check-libraries.sh`, a step of the gate, builds, lints and tests each one
that way and checks its tree with `cargo tree -e normal`. The crates whose features stay the same
beside each other are linted and tested in one call, the rest one by one (`scripts/merged-sets.sh`),
and `scripts/check-merged-sets.sh` fails the gate, naming the crate, if one in the merged call gets
features there that it does not have alone.

| Crate | What it is | With no default features |
|---|---|---|
| `lemnos-v4l2` (`backends/v4l2`) | V4L2 video nodes, subdevices, the media controller and events | Everything; it has no driver half |
| `lemnos-driver-pisp` | The PiSP's uAPI layouts, front and back end builders, tiling and statistics decoding | No driver: the front and back end drivers are behind `device` |
| `lemnos-driver-pisp-sys`, `lemnos-driver-pisp-fe-sys` | The PiSP back and front end kernel interfaces | Everything |
| `lemnos-driver-rkisp` | The rkisp parameter and statistics layouts (as `uapi`), the generation table and the ISP path in the media graph (`graph`) | No driver and no job checks: `device` adds them |
| `lemnos-driver-rkisp-sys` | The ISP21, ISP30 and ISP35 layouts | Everything |
| `lemnos-driver-k230isp` | The configuration layout (register writes) and its check, the statistics layout and its decoder, the register map | No driver and no `hw` layer: `device` adds them |
| `lemnos-driver-k230isp-sys` | The vvcam-isp device's register requests, bounded to the registers that carry no address | Everything |
| `lemnos-driver-isp600` | The load image's and statistics buffer's layouts, and the load image's check | No driver and no job checks: `device` adds them |
| `lemnos-driver-isp600-sys` | The ISP and statistics subdevice requests | Everything |
| `lemnos-driver-rk-mpp` (`drivers/rk-mpp`) | The `/dev/mpp_service` uAPI, the message and job layouts and their checks: `Job`, `Address`, `BufferId`, the request numbers and client types | The uAPI and the job checks. `device` (on by default) adds the claim on the service and the `codec.block/1` block |
| `lemnos-driver-rkvenc` (`drivers/rkvenc`) | The Rockchip H.264 and H.265 encoder register layouts: the VEPU541 H.264 and H.265 write sides, read-backs and second windows, and the VEPU580 H.264 register classes (`vepu580_h264`, nine classes; the OSD class is left out, see its module doc), and a builder that makes rk-mpp's `Job` from the caller's values, with each address register checked for the header's alignment. The second window (L2, word 0x4000, 320 words) is set with `set_l2` and goes out as its own write run | Everything; the builder takes rk-mpp's job types, and nothing else is linked |
| `lemnos-driver-rkvenc` (`drivers/rkvenc`) | The Rockchip H.264 and H.265 encoder register layouts: the VEPU541 H.264 write side, read-back and second window, and the VEPU580 H.264 register classes (`vepu580_h264`, nine classes; the OSD class is left out, see its module doc), and a builder that makes rk-mpp's `Job` from the caller's values, with each address register checked for the header's alignment. The second window (L2, word 0x4000, 320 words) is set with `set_l2` and goes out as its own write run | Everything; the builder takes rk-mpp's job types, and nothing else is linked |
| `lemnos-driver-rkjpege` (`drivers/rkjpege`) | The Rockchip JPEG encoder register file (the VPU720 class, `rk-mpp:jpeg-encoder`, 79 words) pinned to the vendor header by gcc and clang, and a builder that makes rk-mpp's `Job`: the picture and its planes checked against the buffers the caller holds, the bitstream pointers checked for order, and each address register checked for the header's alignment. The ECS length buffer is not placed | Everything; the builder takes rk-mpp's job types, and nothing else is linked |
| `lemnos-linux-hotplug` (`backends/linux-hotplug`) | Devices appearing and going away: netlink uevents, inotify or rescans, in the kernel's uevent shape | Everything. `lemnos-linux` re-exports it as `hotplug` and adds the host's board hints |
| `lemnos-linux-stream` (`backends/linux-stream`) | A frame stream's descriptors received over `SCM_RIGHTS`, and `DMA_BUF_IOCTL_SYNC` around each access to a dma-buf | The `StreamPlatform` `lemnos-client` takes. The rings and buffers are mapped by the shm crates, which need no platform |
| `lemnos-wire` (`engine/wire`) | The frame stream's shared ring | Only `ring`. `protocol` (on by default) adds the socket protocol |

Every driver half is on by default, so the workspace, `lemnosd` and a plain dependency get the
drivers as before. A program that wants the library alone names the crate with
`default-features = false`.

## Contracts

One crate each under `contracts/`. The numbers are the method numbers on the wire.

| Tag | Methods | Served by |
|---|---|---|
| `accelerometer/1` | 1 read, 2 read_batch, 3 read_batch_stamped (added), 4 calibration (added) | `bmi088`, `generic-accelerometer`, `modbus-accelerometer`, `linux-iio-imu`, `nt4-imu` |
| `gyroscope/1` | 1 read, 2 read_batch, 3 read_batch_stamped (added), 4 calibration (added) | `bmi088`, `generic-gyroscope`, `modbus-gyroscope`, `linux-iio-imu`, `nt4-imu` |
| `magnetometer/1` | 1 read, 2 read_stamped (added), 3 calibration (added) | `bmm150`, `generic-magnetometer`, `modbus-magnetometer` |
| `orientation/1` | 1 read | `orientation` |
| `temperature/1` | 1 read | `bmi088`, `thermal-zone`, `generic-temperature`, `modbus-temperature`, `hwmon-temperature` |
| `power-monitor/1` | 1 read | `ina2xx`, `generic-power-monitor`, `modbus-power-monitor` |
| `power-switch/1` | 1 set, 2 is_on, 3 fault | `gpio-power-switch` |
| `fan/1` | 1 set_duty, 2 duty, 3 rpm, 4 release, 5 hand_back (added), 6 override_for (added) | `hwmon-fan`, `pwm-channel-fan` |
| `fan-control/1` | 1 state, 2 settings, 3 set_settings, 4 curve, 5 set_curve, 6 hold, 7 release_hold, 8 set_enabled | `fan-control` |
| `pixels/1` | 1 pixel_count, 2 set, 3 show | `ws2812`, `indicator` (its application layer) |
| `light/1` | 1 layout, 2 show, 3 clear, 4 clear_all, 5 set_brightness, 6 show_frame, 7 current | `status-light` |
| `indicator/1` | 1 set, 2 states, 3 locate, 4 locating, 5 release, 6 layer, 7 state, 8 pattern, 9 brightness, 10 progress, 11 frame, 12 hold_ceiling, 13 release_ceiling, 14 ceiling, 15 ceiling_holder | `indicator` |
| `self-test/1` | 1 tests, 2 run (job), 3 last | `hwmon-fan`, `bmm150`, `ina2xx`, `indicator`, `hw-watchdog`, `board-self-test` (add-on: see [Self-tests](#self-tests)) |
| `lens/1` | 1 range, 2 set_position, 3 position, 4 direction, 5 settle_us | `vcm` |
| `raw-bus/1` | 1 i2c_transfer, 2 spi_transfer, 3 line_get, 4 line_set, 5 pwm_set, 6 uart_write, 7 uart_read, 8 i2c_transactions (added), 9 spi_transfers (added), 10 claim (added), 11 release (added), 12 line_configure (added), 13 read_edges (added) | `raw-bus` |
| `gpu-lease/1` | 1 acquire, 2 poll, 3 release, 4 hang, 5 state, 6 last_hang | `gpu-lease` |
| `camera.sensor/1` | 1 info, 2 mode, 3 select_mode, 4 selected, 5 start, 6 stop, 7 set_controls, 8 post_values, 9 applied, 10 set_flips, 11 set_test_pattern, 12 identity, 13 post_values_at, 14 applied_landing, 15 in_force, 16 set_exposure, 17 set_analogue_gain, 18 set_frame_length, 19 post_values_for | `ov4688`, `ov9282`, `ov9782` |
| `camera.receiver/1` | 1 limits, 2 configure, 3 link, 4 frame_stream, 5 start, 6 stop, 7 counters, 8 feeds, 9 embedded_stream, 10 source, 11 layout, 12 frame_starts, 13 inputs, 14 input | `rp1-csi2`, `rkcif`, `sunxi-vin`, `k230-capture` |
| `camera.isp/1` | 1 info, 2 config_layout, 3 set_input, 4 set_output, 5 clear_output, 6 config_stream, 7 statistics_stream, 8 input_stream, 9 output_stream, 10 start, 11 stop, 12 counters, 13 input_layout, 14 output_layout | `pisp-be`, `pisp-fe`, `rkisp`, `isp600`, `k230isp`, `k230isp-frames` |
| `isp.pisp/1` | 1 info, 2 set_front_end_compression, 3 enable_temporal_denoise, 4 reset_temporal_denoise, 5 set_line_event | `pisp-be`, `pisp-fe` |
| `isp.isp600/1` | 1 info, 2 load_region, 3 statistics_region | `isp600` |
| `camera.frames/1` | 1 format_count, 2 format, 3 select_format, 4 selected, 5 frame_stream, 6 start, 7 stop, 8 counters | `uvc` |
| `image.scaler/1` | 1 info, 2 format_count, 3 format, 4 job_stream, 5 counters | `rga`, `rkvpss`, `vglite` |
| `image.convert/1` | 1 info, 2 conversion_count, 3 conversion, 4 job_stream, 5 counters | `rga`, `g2d`, `nonai2d`, `vglite` |
| `image.blend/1` | 1 info, 2 format_count, 3 format, 4 job_stream, 5 counters | `rga` |
| `codec.block/1` | 1 info, 2 block, 3 job_stream, 4 counters | `rk-mpp`, `rk-iep`, `v4l2-stateless`, `a733-di`, `k230-vpu`, `a733-video` |
| `npu/1` | 1 info, 2 job_stream, 3 load, 4 unload, 5 attach, 6 detach, 7 counters, 8 load_begin, 9 load_part, 10 load_end (added: a program larger than a buffer, in parts) | `rknpu`, `vip9000`, `coral-edgetpu` |
| `usb.function/1` | 1 info, 2 endpoint, 3 data_stream, 4 state, 5 control_in, 6 control_out, 7 control_stall, 8 set_halt, 9 cancel, 10 counters, 11 ifname, 12 pair_lent | `usb-gadget` |
| `system.flash/1` | 1 info, 2 manifest, 3 write (a long job), 4 data, 5 verify (a long job) | `system-flash` |
| `system.slots/1` | 1 list, 2 install (a long job), 3 write, 4 set_default, 5 trial, 6 confirm, 7 remove, 8 pin, 9 set_keep, 10 accept, 11 install_file (a long job), 12 boots (the boot history), 13 list_page, 14 info | `system-slots` |
| `system.start/1` | 1 state, 2 release | `system-slots` |
| `system.security/1` | 1 state, 2 precheck, 3 set, 4 request_off, 5 set_on_with_operator (added) | `system-security` |
| `system.operator/1` | 1 enroll_everything | `orion-precheck` |
| `system.security-precondition/1` | 1 precondition, 2 apply (the boot mark) | `system-slots`, `system-flash` |
| `system.reboot/1` | 1 reboot, 2 reboot_to (added) | `system-reboot` |
| `system.stats/1` | 1 read | `system-stats` |
| `system.throttled/1` | 1 read | `rpi-throttled` |
| `lemnos.files/1` | 1 index, 2 open, 3 size, 4 read, 5 close | `named-files` |
| `sim.camera/1` | 1 info, 2 set_pace, 3 now, 4 advance_to, 5 grant, 6 latched, 7 pause, 8 stalled_from, 9 fail_starts, 10 receiver_gone, 11 sensor_fault, 12 fault_consumer, 13 frame_codes, 14 last_written, 15 writes, 16 take_log, 17 hold | `camera-sim-control` (the camera simulation only; see `docs/testing.md`) |

A camera is not one contract. A consumer finds a `camera.sensor/1` device and follows the board
file's `link` to its receiver and from there to its ISP. A USB camera is one device with
`camera.frames/1`.

The sensor contract's timing, gain law and read-back rules are in
[`contracts/camera-sensor`](../contracts/camera-sensor/src/lib.rs). In short: a post's controls
show on the frame `F + delay` for each control, where `F` is the frame in progress when its group
launches. Frames are named by sequence (receivers publish identity 0). `ov9782` has no embedded
data, so a caller checks its posts from the timing rule. The simulated sensor in the camera proof
has configurable delays, masked frames and embedded data, and its schedule test checks a 1,000-step
run with unequal delays. Its frames last one period of the frame length in force (`Mode::period_ps`, the mode's line time
times the frame length plus its `frame_offset_ps`), so a frame length that is programmed shows in the timestamps:
the rate tests check the measured rate against the computed one at 30, 60, 120 and an out-of-range ask.

The frame period. A frame `N` lines long lasts `N x line_time_ps + frame_offset_ps` (`frame_period_ps`; the
rates are `1e15 / period`, `fps_milli_of` and `frame_length_for_fps_milli` take the offset). For `ov9782` that is
`(N - 1) x HTS + G` system clocks: the sensor spends one line of its own length `G` in every frame, the registers
0x382C/D, left at their reset value 1456 (the driver never writes them; the sensor uses them whatever bit 2 of
0x382E reads). The offset is `G - HTS` in picoseconds: 7 197 916 ps gated at HTS 765 on the 96 MHz clock (8 637 500
ps at 80 MHz, the 10-bit modes), 7 583 333 ps continuous at HTS 728 (there `G = 2 x HTS`, the frame is `N + 1`
lines). So 2092 lines gated last 16 677 822.9 ns, not 16 670 625.0 ns (the lines alone, `N x HTS`), and 60 fps asks for
2091 lines (59 989 milli-fps), not 2092. Measured at seven frame lengths on a board
(`testing/board-runs/F2h3.md`): every mean is 7.5 to 8.1 ppm above the period, the crystal, which is not modelled.
`Mode.frame_offset_ps` is an added field (absent means 0, the period of the lines alone), so the contract's base
hash does not move. A reader that leaves it at 0 computes periods 440 to 460 ppm short (at 60 fps; 830 ppm at 1100
lines). Rust callers are forced to pass it by the helper signatures. The C API (`include/lemnos.h`) has no period or
rate helper: `lemnos_call` returns the encoded `mode` result and a C caller does its own arithmetic, so the formula
is stated in the header at `lemnos_call` and here: `period_ps = N * line_time_ps + frame_offset_ps`.
The 10-bit modes and the other windows (720, 400) are not measured on a board: their offset is the same arithmetic on the
mode's own clock.

Confirming a link. `camera.receiver/1` `source` says which sensor its input is wired to, as the
kernel names it; `camera.sensor/1` `identity` says what the kernel calls that sensor. The sensor
driver asks the receiver its `source` at bind (its board `link` is the receiver) and compares the
answer with its `identity`: a receiver with nothing wired to its input fails the sensor (`Failed`),
and an answer the sensor can't match, or none, leaves it `Degraded` with the reason. A receiver that
answers unknown (`NOT_SUPPORTED`) cannot contradict the link the board states, so the stated link
stands and the sensor is `ok`: that is the case where the receiver's kernel does not describe its
input (`rp1-csi2`, `k230-capture`). Receivers answer `source` from the media graph (`sunxi-vin`,
`rkcif`). The `ov9782` sensor has no kernel name, so where a receiver names the input's sensor its
link is `Degraded` (it cannot match); where the receiver cannot say, its link is `ok` on the board's
stated wiring.

Exposure, white balance, tuning and the rest of a camera pipeline are the caller's. So is every
codec's bitstream work and every model: the contracts carry the caller's bytes to the block.

## Sensor calibration

A three-axis sensor's readings are corrected on the device, so every client reads the same
calibrated values. A unit's calibration of one sensor is twelve numbers: an offset `o` and a 3×3
matrix `M`, and a reading is `M · (raw − o)`, in the contract's unit (m/s², rad/s, T). The keys carry
the sensor's prefix, because one device can hold two sensors:

- `accel_cal_offset_x`, `_y`, `_z`, then `accel_cal_matrix_xx`, `_xy`, `_xz`, `_yx`, … `_zz` (row by row);
- `gyro_cal_…` and `mag_cal_…` the same way.

All twelve or none: a device given some of them is refused by the first one missing. A value that is
not finite is refused, and so is a matrix whose determinant is outside 0.5 to 2. The numbers are
measured on the unit, so they belong in its [unit settings](boards.md#unit-settings), not in the
board file.

Each contract's `calibration()` method gives the id of the calibration in force: 0 when the sensor
reads uncalibrated, otherwise an FNV-1a hash of the twelve values as stored (32-bit floats, offset
then matrix, little-endian), never 0. A client that wants the raw reading back inverts the matrix
with `Correction::raw_of`, after checking that the id it read with the batch is the id of the
values it holds. A driver that turns its chip's axes into the board's (`bmi088`'s `mount_*_deg`)
does so before the calibration: the calibration is in the board's axes, as a capture through the
driver sees them, and `raw_of` gives the reading before calibration in those axes. The keys, the checks, the correction and the id are in `lemnos-axis-cal`
(`drivers/axis-cal`), which is `no_std` and is used as it is on microcontrollers: the `qmi8658`
chip library takes a calibration through `set_calibration`.

On the reference board, reads through `lemnosd` took the same time with and without a calibration
(imu read median 360–366 µs, magnetometer 1.18–1.19 ms; `testing/board-runs/IMU-CAL-READ.md`).

## Ranges, steps and limits of the built-in items

Every item a built-in driver describes, with what it knows of its unit, range, step and warning
limits, and where each figure comes from. A figure is one of:

- **chip**: a constant of the chip or of the driver's scale (a register's full scale, a per-mille
  duty, a code table), in the driver;
- **board**: a key of the device's `config` in the board file (named in the row), which the board
  states once and the description carries;
- **bind**: read from the device or its sysfs when the driver binds (named in the row);
- **unknown**: no source. The reason is in the row. An unknown figure is left out, never guessed.

A value that the driver reads as a float (`f32`) has no integer raw scale. Its range is a real
number in the unit (`real_range` and `real_step` in the description, appended to the item trailer
on the wire), so a float value is not left unknown for lack of a format: `bmm150`, the generic
sensors' channels and the orientation angles give theirs that way. A package carries no real range
yet: a packaged float item keeps the integer ones only. A float value's warning limits are real too
(`real_warn_below` and `real_warn_above`), and a float item has exponent 0 (see
[the scale rule](writing-a-driver.md#the-scale-rule)).

**Unit state** is one of three, and every item of a built-in driver is set (none is left unknown
by omission):

- **known**: the unit is the string in the table (`V`, `A`, `W`, `m/s²`, `rad`, `rad/s`, `T`, `°C`,
  `rpm`, `s`, `line`).
- **dimensionless**: no unit applies: a per-mille duty, a register code, a count, a switch, a text or
  an action with no value. The ov9782's `analogue_gain` is dimensionless: the value is a register
  code where 16 is one times, a ratio.
- **unknown**: the driver truly cannot say what the unit is. No built-in item is in this state.

| Driver | Item | Unit | Unit state | Range | Step | Warning limits | Source |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `ina2xx` | `bus_voltage` | V (nano) | known | 0 to the chip's bus full scale | the bus LSB | `bus_warn_below_v`, `bus_warn_above_v` (board) | chip for the range and step (`chip.rs`); board for the limits |
| `ina2xx` | `shunt_voltage` | V (nano) | known | ±the shunt full scale; absent for `ina260` and for an attached chip | the shunt LSB | none | chip, from board `shunt_ohms`/`shunt_micro_ohms` and `max_current_a` |
| `ina2xx` | `current` | A (nano) | known | ±the current full scale | the current LSB | `current_warn_above_a` (board) | chip, from board `max_current_a` (`ina260`: fixed 1.25 mA) |
| `ina2xx` | `power` | W (nano) | known | 0 to the power full scale | the power LSB | none | chip, from the current LSB (`ina260`: fixed 10 mW) |
| `bmi088` | `acceleration.x/y/z` | m/s² | known | ±the full scale of `accel_range` (default 6 g) | the scale per count, rounded | none | chip (`chip.rs`), range from board `accel_range` |
| `bmi088` | `angular_rate.x/y/z` | rad/s | known | ±the full scale of `gyro_range` (default 2000 dps) | the scale per count, rounded | none | chip (`chip.rs`), range from board `gyro_range` |
| `bmi088` | `temperature` | °C | known | -105 to 150.875, the 11-bit register | 0.125 | none | chip (`chip.rs`): the accelerometer die's sensor, updated by the chip every 1.28 s |
| `bmm150` | `magnetic_field.x/y/z` | T | known | ±1300 µT on x and y, ±2500 µT on z: the chip's full scale, as real numbers in tesla | none | none | chip: the datasheet's measurement range (`drivers/bmm150`); a real-valued range, so the item is not left unknown |
| `generic-sensor` (every kind, I2C and Modbus) | the kind's items (`acceleration`, `angular_rate`, `magnetic_field`, `temperature`, `bus_voltage`, `shunt_voltage`, `current`, `power`) | the SI unit | known | each channel's span: its bits counted (signed or unsigned), scaled and offset as the description says; real-valued | one count: the channel's scale | none | the description file: the channel's `bits`, `signed`, `scale` and `offset` |
| `orientation` | `roll`, `pitch`, `yaw` | rad | known | roll and yaw ±π; pitch ±π/2 (principal ranges of the angles); real-valued | none | none | the angles' own formulas (atan2, and a root that is never negative for pitch) |
| `fan-control` | `duty`, `demand` | per mille | dimensionless | 0 to 1000 | 1 | none | chip: the per-mille scale of the fan law (`law::FULL`). `duty` is the fan's read-back while its writes are refused, and absent while its duty is unknown (bound out, or its reads fail) |
| `hwmon-fan` | `rpm` | rpm | known | 0 to `max_rpm` (board) | 1 | `warn_below_rpm` (board, a stall) | board for the range and the limit; the tachometer counts whole rpm |
| `hwmon-fan` | `duty` | per mille | dimensionless | 0 to 1000 | 1 | none | chip: the per-mille scale (`MAX_DUTY`) |
| `pwm-channel-fan` | `rpm` (with a tachometer) | rpm | known | 0 to `max_rpm` (board) | 1 | `warn_below_rpm` (board, a stall) | board, as for `hwmon-fan` |
| `pwm-channel-fan` | `duty` | per mille | dimensionless | 0 to 1000 | 1 | none | chip: the per-mille scale (`FULL`) |
| `thermal-zone` | `temperature` | °C | known | `min_c` to `max_c` (board) | none | `warn_below_c`, `warn_above_c` (board) | board: the zone's trusted range and the limits; the zone's own trip points are not read |
| `hw-watchdog` | `timeout` | s | known | the device's `min_timeout` to `max_timeout` (no range when `max_timeout` reads 0, the kernel's "no maximum") | 1 | none | bind: read from sysfs when the driver binds |
| `hw-watchdog` | `timeleft` | s | known | 0 to the device's `max_timeout` | 1 | none | bind: read from sysfs when the driver binds |
| `hw-watchdog` | `identity` | (none) | dimensionless | (none) | none | none | bind: read from sysfs when the driver binds (the chip's identity text; no figure) |
| `hw-watchdog` | `bootstatus` | (none) | dimensionless | (none) | none | none | bind: read from sysfs when the driver binds (the boot status (0 or 1); no figure) |
| `hw-watchdog` | `state` | (none) | dimensionless | (none) | none | none | bind: read from sysfs when the driver binds (the device state text; no figure) |
| `ov9782` | `exposure` (value and control) | line | known | 1 line to the selected mode's frame length less 25 lines; before a mode is selected, the envelope over every mode (up to the greatest frame length's maximum less 25 lines) | 1 | none | chip: the mode table (`MODES`) and `EXPOSURE_MARGIN` |
| `ov9782` | `frame_length` (value and control) | line | known | the selected mode's frame length min to max; before a mode is selected, the envelope over every mode (least minimum to greatest maximum) | 1 | none | chip: the mode table |
| `ov9782` | `analogue_gain` (value and control) | (none): a ratio, 16 is one times | dimensionless | `0x10` to `0xff` (16 to 255), the codes in every mode | 1 | none | chip: `ANALOGUE_GAIN_RANGE` |
| `vcm` | `position` | (none) | dimensionless | `min` (board, default 0) to `max` (board, default 2^bits − 1 of the chip) | 1 | none | board for `min` and `max`; chip for the default (1023 or 4095) |
| `gpio-power-switch` | `power.on`, `power.fault` | switch | dimensionless | (none) | none | none | a switch: no figure |
| `host-clock` | `clock_source`, `rtc`, `rtc_hctosys` | switch or text | dimensionless | (none) | none | none | bind: kernel attributes (no figure) |
| `system-identity` | `serial`, `family`, `model`, `facts` | text | dimensionless | (none) | none | none | bind and board: the serial and the board's name (no figure) |
| `ws2812` | `pixels` | (none) | dimensionless | (none) | none | none | a count of pixels (board `count`); the item has no range and no step, and its reading is the number of pixels |
| `status-light` | `layout` | (none) | dimensionless | (none) | none | none | a structure of `pixels` (board `count`) and a constant of four layers; no figure of its own |
| `uvc` | `frames`, `dropped`, `errors` | (none) | dimensionless | unknown: the counters have no bound | 1 | none | unknown: counted by the driver since the stream started |
| `gpu-lease` | `state` | (none) | dimensionless | (none) | none | none | the driver's own state (no figure) |
| `indicator` | `locating` | switch | dimensionless | (none) | none | none | the driver's own state: whether locate is showing (no figure) |

The drivers whose items are only `start` and `stop` (actions) carry no figure: `isp600`,
`k230-capture`, `k230isp` (both items), `ov9782` (its actions), `pisp` (both blocks), `rkcif`,
`rkisp`, `rp1-csi2`, `sunxi-vin`. The drivers that describe no item at all are the
image and codec blocks (`a733-di`, `a733-video`, `g2d`, `m2m-decode`, `rga`, `rk-iep`, `rk-mpp-codec`,
`rknpu`, `rkvpss`, `nonai2d`, `vglite`, `vip9000`, `k230-vpu`, `coral-edgetpu`), `coral-loader`, `raw-bus`,
`system-slots` (its two drivers) and `usb-gadget`. Their figures are the caller's, or the devices'
configuration, not an item.

Limits without a board key, by design: no built-in driver gives a warning limit unless the board
says so. The board keys are `max_rpm` and `warn_below_rpm` (`hwmon-fan`, `pwm-channel-fan`),
`min_c`, `max_c`, `warn_below_c` and `warn_above_c` (`thermal-zone`), and `bus_warn_below_v`
(required on `ina2xx`), `bus_warn_above_v` and `current_warn_above_a` (`ina2xx`). Every other key
is optional; an absent optional key is no figure.
## Self-tests

`self-test/1` (`contracts/self-test`) names checks a device runs on itself. A driver serves it beside
its own contract, and the built-in `board-self-test` serves it for a whole board. A UI lists the
tests, starts one, and reads what each last found, without knowing the driver. Nothing persists
across a restart. The contract carries no `kind`: it is an add-on, and the device keeps its own kind.

| # | Method | Arguments | Result |
|---|---|---|---|
| 1 | `tests` | an out buffer | a count, then one test record each |
| 2 | `run` (long job) | `name: &str`, `confirmed: bool` | a job; its progress is milliseconds of the test's `expect_ms`; its result is one result record |
| 3 | `last` | an out buffer | a count, then each test that has a result: its name and that result |

`run` answers `INVALID_ARGUMENT` for a name the device does not list, and `BUSY` while another test
runs, or for an intrusive test while another caller uses the device (refused before anything runs).
`confirmed` is the operator's word for a test that needs one. A cancelled test ends `CANCELLED`, and
`last` keeps the result it had. A job the driver loses ends `INTERRUPTED`.

**Names.** A test name is `[a-z0-9_]`, 1 to 32 bytes, and never `all` (the board's). The set and the
names are stable for a driver version, so a manufacturing flow may store them.

**Layouts.** Little-endian, fixed width, no padding. Text is a length byte then its field, zero padded.

| Record | Bytes | Fields |
|---|---|---|
| test (in `tests`) | 249 | name (80), description (96), intrusive (u8: 1 changes what the device does while it runs), operator (u8: 1 needs an operator to confirm), fixture (64), `expect_ms` (u32, a bound for a UI, not a promise) |
| result (`run`'s result, and the body of each `last` entry) | 373 | outcome (u8: 0 pass, 1 fail, 2 skipped, 3 not-supported), reason (u16), detail (96), measure count (u8, 0 to 4), four measure slots of 68 bytes |
| measure | 68 | name (32), value (i64), exponent (i8: the value is `value * 10^exponent` in the unit), unit (8), low and high limits (i64 each), flags (u8: bit 0 low is set, bit 1 high is set) |
| `last` entry | 454 | name (80), then a result |

A list is a count (u8), then its entries. A device lists at most 8 tests (`MAX_TESTS`). A board's
list names up to 16 members' tests and `all`, so at most 129 entries (`MAX_LISTED`). The sizes are
pinned by the contract's tests. The largest reply of each method is in the bridge's table in [`daemon.md`](daemon.md).

**Reasons.** The codes are numbered and never reused.

| Code | Name | Outcome | Meaning |
|---|---|---|---|
| 0 | `OK` | pass | within limits, or answered as expected |
| 1 | `OPERATOR_CONFIRMED` | pass | an operator confirmed what the test shows |
| 2 | `NEEDS_OPERATOR` | skipped | run it again with `confirmed = true` |
| 3 | `NOT_CONFIGURED` | skipped | the board file gives no setting the test needs |
| 4 | `ABSENT` | skipped | the hardware the test needs is not there, or the member is not running |
| 5 | `IN_USE` | skipped | (a board only) a member refused its start because another caller uses it |
| 6 | `NO_RESPONSE` | fail | a read or write of the device failed |
| 7 | `IDENTITY` | fail | the chip answered with another identity |
| 8 | `OUT_OF_RANGE` | fail | a measured value is outside its limits |
| 9 | `RESTORE_FAILED` | fail | the device could not be put back as found; retried |
| 10 | `UNKNOWN_TEST` | not-supported | the device does not offer that test |
| 11 | `READ_ONLY` | skipped | the device is the operating system's, and the test would write |

**The rules.** `lemnos-contract-self-test` keeps them in one place (`Runner`), and each driver's tests
show them on the simulator.

- A test leaves the device as it found it. It reads what it will change first, and puts it back on
  every end: pass, fail, skip and cancel. A put-back that fails is retried on the ticks with backoff
  capped at 8 s, the device reports `Degraded` meanwhile, and the answer is a fail with
  `RESTORE_FAILED` (a test's own failure keeps its reason).
- Cancelling stops the test and starts the put-back at once; the job answers `CANCELLED` from then.
- An intrusive test is refused with `BUSY` while another caller uses the device. A caller counts as
  using it once it has called the device and until it goes; a driver it drives (a fan under a
  controller) counts too. A read-only test is never refused for use.
- While an intrusive test runs, the driver refuses its own normal changes with `BUSY` (a fan's duty,
  an indicator's state), so no write is overwritten by a put-back.
- A missing fixture, setting, sensor or operator is `skipped`, with its reason. A `fail` means the
  device was reached and was wrong, or a read failed.
- A tick before a step is due takes no step. With no test running a tick costs nothing and allocates
  nothing.

**Driver-to-driver jobs.** A driver may start a long job on a device it uses: `LocalCaller` routes
`start_job`, `poll` and `cancel` through the host's router. The job belongs to the starter (its
device-owned caller number, `CallerId::device`), and only it polls or cancels it. Its progress and
result go to the starter, never to a client. When the starter's slot ends, its jobs are cancelled on
the device they run on. A package driver is given `NOT_SUPPORTED` for these calls.

**Served by.** Each test's cost is its `expect_ms` bound on the simulator; the fan's settle is fixed
at 3 s.

| Driver | Tests | Board-file keys |
|---|---|---|
| `bmm150` | `identity`: the chip ID register reads `0x32` (non-intrusive) | none |
| `ina2xx` | `bus_voltage`: the bus voltage is in the range (non-intrusive) | `self_test_bus_min_mv`, `self_test_bus_max_mv` (both, or the test is skipped `NOT_CONFIGURED`) |
| `hwmon-fan` | `spin` (intrusive): sets the test duty, waits 3 s, reads the tachometer, puts back the duty and the `pwm1_enable` mode it found. A fan with no tachometer is skipped `ABSENT` | `self_test_duty` (per mille, 1 to 1000, default 500), `self_test_rpm_min`, `self_test_rpm_max` (both, or skipped `NOT_CONFIGURED`) |
| `indicator` | `lamp` (intrusive, operator): shows `receiving` for 2 s, then puts back the state it had | none; `confirmed = true` runs it, else skipped `NEEDS_OPERATOR` |
| `hw-watchdog` | `answers` (non-intrusive): reads the device's timeout; feeds and changes nothing | none |
| `board-self-test` | the members' tests as `member:test`, and `all` | `members`, `include_intrusive` (see [Boards](boards.md#the-self-test-of-a-board)) |

The camera sensor (`ov9782`) serves no self-test yet: its identity and test-pattern checks need its
streaming state, which this change does not touch.

