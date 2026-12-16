# Board files

A board file says which devices a board has and how each is wired. It is data. Nothing in Lemnos
knows a board: change the file and the same daemon runs a different one.

The daemon reads `/etc/lemnos/board.toml` unless `--board` or `LEMNOSD_BOARD` names another file.
Unknown keys are refused by name, so a typing mistake is an error and never a silent default.

```sh
lemnosd --check --board docs/examples/sim-board.toml
lemnosd --check --board docs/examples/full-board.toml
lemnosd --check --board testing/boards/guest.toml
lemnosd --check --board testing/bench/board.toml
lemnos-ctl validate docs/examples/full-board.toml
```

`--check` parses the file and exits, 0 when it is well formed. `lemnos-ctl validate` checks it the
same way with no daemon, and also prints the host settings the file gives, defaults filled in, and
the devices that opted in to auto-off. Both check the keys on this page, and both run every built-in
driver's check of its own `config` keys, with no hardware and no device made. Every board file in the repository is checked by both,
and each one's expected outcome is listed in `service/ctl/tests/board_files.rs`. `lemnos-ctl validate`
refuses a board file with a setting a driver refuses, and names the device and the key:

```
board.toml: device "lights": setting "brightnes" is not a setting this driver reads (did you mean "brightness"?)
board.toml: device "temp": setting "description" is not a chip description: a file's path goes in description_file
```

The daemon does not refuse the whole board for that. It starts without the refused device: the
device is listed as failed, with its key and the reason in its state (`lemnos-ctl list` shows it as
`retrying  failed`, with the reason in brackets), the daemon says so at start, and every other device
runs. A device that uses or is linked to the refused one behaves as it does when that device fails
to bind. `lemnosd --check` refuses the board, as validate does. Only a file that is not a board at all
(not TOML, or no `[board]`) stops the daemon from starting. The same holds for a device whose own
entry is wrong (a duplicate id, a `config` value in no readable form, a stream its driver cannot take)
and for a loop of `uses`, which refuses the device that closes it. The full list of what stops the
daemon at start is in [Start-up](daemon.md#start-up). A check that needs the hardware (a
register the chip answers, a device node that opens, the board's serial) is not made here: it is
checked when the driver binds, and a device that fails to bind is listed with the reason.

**A `uses` or `config` entry nothing consumes is refused by name, on every device.** Each driver
declares what it takes: the need names of its manifest (the keys of `uses`) and the `config` keys it
reads. `lemnos-ctl validate` and the daemon's start refuse, naming the device and the key (the daemon
refuses that device only, as above):

```
board.toml: device "security": `uses` key "zzz" is not a resource this driver takes (it takes: "slots", "flash", "identity", "orion", "operator")
board.toml: device "lease": `uses` key "zzz" is not a resource this driver takes (it takes none)
board.toml: device "security": `uses` key "flash" names device "flash", which the board does not have
board.toml: device "security": `uses` key "flash" names device "lease", which does not serve system.security-precondition/1
board.toml: device "lease": setting "zzz" is not a setting this driver reads
```

A `uses` value for a need that takes a device must be the id of a device the board has (an
`[[each]]` entry's devices count by the id before the `@`), and that device must serve the contract
the need asks for. This holds for an optional need too: to leave an optional stakeholder out, do not
name it. A need that takes a bus or a block names it in the backend's words, which no board file can
check without the hardware, so a wrong name there is reported when the driver binds. A driver with no
settings refuses every `config` key; a driver built outside this tree that reads settings must
declare them in `check_config` ([Settings](writing-a-driver.md#settings-check_config)), or its bind
refuses them. One specific text stays: a gadget's `identity` under `uses` is refused as a setting that
belongs in `config`.

## The keys

At the top:

| Key | Meaning |
|---|---|
| `format` | Always `"lemnos.board"` |
| `schema_version` | `1`. A file with a higher number than the daemon knows is refused |
| `[board]` `id` | The board's name. The daemon gives it to clients as its own name |
| `[host]` | How the host treats every driver (below). Optional |
| `[[devices]]` | One table per device, in any order |
| `[[each]]` | One table per kind of hardware that gets a device of its own wherever it is found. See [One device for each that fits](#one-device-for-each-that-fits) |
| `[meta]` | Image-builder metadata, as string values. The daemon ignores it. See [`[meta]`](#meta) |

In a device:

| Key | Meaning |
|---|---|
| `id` | The device's name. Unique in the file |
| `label` | The name a person reads for the device, shown in place of its id. Optional |
| `driver` | The driver's name, as in [Drivers and contracts](drivers.md). An unknown name leaves the device `retrying` with that as its reason |
| `bus` | The resource this device sits on, by the backend's name for it (below) |
| `uses` | A table from one of the driver's need names to a device `id` or a resource name. A key the driver does not take, or a device id the board does not have or that does not serve the need's contract, is refused by name (above) |
| `link` | The `id` of another device this one is wired to. The host only hands it over, and `lemnos-ctl validate` refuses a `link` to a device the board doesn't have. `lemnos-ctl chain` follows it. A driver that needs the link takes it at bind (a `#[link]` field) and confirms it from the hardware side: see [Drivers and contracts](drivers.md#contracts) |
| `lend` | The stream of the device whose `link` names this one, that this device reads as a lend: each job that names a buffer of it is given that buffer, lent, with no copy. Left out, this device gets no lend. The host resolves that stream on every device linked to this one, in board order: source 0 first, and a job names its source (camera.isp/1 `lent_source`). None, or more than 4, and the lend is refused at bind, the reason naming the devices that link to it. `validate` refuses more than 4 too, and warns when a stream of the reader has fewer than 2 job slots per upstream |
| `config` | The driver's settings: numbers, booleans and strings. Each driver documents its own; a key it does not read is refused by name (above). A device's I2C address is one of these, as `config = { address = 0x40 }`: `address` as a device key of its own is refused, and the refusal says so |
| `disabled` | `true` starts the device off. `lemnos-ctl on` turns it on |
| `auto_off_after` | Opts this device in to being turned off after this many failed binds in a row, at least 1. Left out, it is retried forever. `lemnos-ctl on` brings it back |
| `callers` | `"any"` (the default) or `"users"`. With `"users"` only the devices that name this one in their `uses` may drive it: a call from anyone else (a client, the bridge) reaches the driver only when the method only reads (its contract marks it `#[reads]`, or the device's description names it as a value), and any other is refused `NOT_PERMITTED` with words that name those devices. For a device another one drives on everyone's behalf, such as the LEDs behind an `indicator`, so nothing writes it behind that device's back. A device with `callers = "users"` that no device uses is refused when the file is read. `lemnos-ctl show` says who drives it, and `lemnos-ctl validate` lists each such device and says when it has more than one user |
| `owner` | `"lemnos"` (the default) or `"host"`. With `"host"` the operating system owns the hardware and Lemnos only reads it. See [Concepts](concepts.md#who-owns-the-hardware) |
| `[devices.streams.NAME]` | A frame stream this device offers, by the name its driver needs and a consumer asks for |


In a stream:

| Key | Meaning |
|---|---|
| `buffers` | How many buffers. At most 4096, or 128 with `memory = "dma-buf"` |
| `working` | The producer's working set: the buffers it holds in its own hands when it asks for its next one (a device's queue, `K - 1` for a queue of `K`). Left out, 0. Less than `buffers`. The reader's margin is `buffers - 1 - working` frames: [`streams.md`](streams.md) |
| `kind` | Refused, by name, whatever its value. The driver that serves the stream declares who makes its frames (`#[needs(free)]` or `#[needs(job)]`), and the host takes it from there: [`streams.md`](streams.md), "The kind of stream" |
| `buffer_bytes` | The size of each. At most 256 MiB, and 16 GiB for the whole stream |
| `job_slots` | How many jobs a consumer can have waiting. 4 when left out, at most 64, rounded up to a power of two |
| `job_bytes` | The largest job. 256 when left out, at most 4096 |
| `memory` | `"shared"` (the default): memory shared with the consumer, filled by the driver in software. `"dma-buf"`: one dma-buf per buffer, so hardware can fill it or read it |
| `heap` | Only with `memory = "dma-buf"`: the dma-heap the buffers come from, by its name under `/dev/dma_heap`. `"system"` when left out |
| `planes` | Only with `memory = "dma-buf"`: the lengths of a buffer's memory planes, for hardware that writes one frame into several (a node of the multi-plane V4L2 API). Each plane is its own dma-buf, 1 to 8 of them, and they add up to `buffer_bytes`. `buffers` times the plane count is at most 128. Left out, a buffer is one plane |
| `standby` | `false` (the default): memory is made only for a consumer, and when the last consumer detaches every descriptor of its memory is let go, so the stream holds nothing until the next attach. `true`: the stream keeps memory while no consumer is attached, so hardware keeps filling it and a consumer that attaches is handed the newest frame at once, with nothing copied. It costs `buffers * buffer_bytes` bytes of memory for as long as nobody is attached (the ring, job and ack pages are not counted); a stream with `standby = true` holds that from its first frame to the end of the host. |
| `readers` | How many outside reader processes a consumer may hand a slot of this stream to, 0 to 63 (see [Reader tickets](streams.md#reader-tickets)). 4 for `memory = "shared"` when left out; 0 for `"dma-buf"`, which has readers only with `writer = "hardware"` and `readers` set. 0 refuses every ticket |
| `reader_held_max` | The most buffers one reader may hold at once. 4 when left out, at most `buffers` |
| `reader_hold_ms_max` | The longest one reader may hold one buffer, in milliseconds. 2000 when left out, at most 10000 |
| `reader_import` | Only with `memory = "dma-buf"`: `true` lets a reader be handed the buffers with the import right, which a device can write through. `false` when left out. Under package mode `open` every ticket gets the import right whatever this says |
| `tail_bytes` | Only with `memory = "dma-buf"`: slack after each plane this stream allocates, for a reader that imports the buffer. 0 when left out, at most 4096 |
| `writer` | Only with `memory = "dma-buf"`: `"hardware"` (the default: a device or a driver fills the buffers) or `"consumer"` (the consumer fills them through its own mapping, and such a stream cannot have readers) |

[Frame streams](streams.md) says which to choose.

In `[host]`, every key optional. Each one left out keeps the default:

| Key | Default | Range | Meaning |
|---|---|---|---|
| `call_deadline_ms` | 2000 | 1 to 60000 | How long one driver call may run before it is `TIMED_OUT` and the device is retried once the call lets go. Time the call's thread spent waiting for a CPU does not count, up to 8 times this of wall time (see [Daemon](daemon.md#when-a-command-is-refused), "A deadline on a loaded machine") |
| `retry_first_ms` | 1000 | 1 to the cap | The wait before a device that failed is bound again. It doubles with each failure in a row |
| `retry_cap_ms` | 8000 | 1 to 8000 | The longest wait, and how long a driver must stay up before its wait starts again from the first |
| `read_floor_ms` | 10 | 1 to 60000 | The shortest period at which a polled reading is read for its subscribers. A subscriber that asks for less is granted this, and is told so. Under 1 ms is refused: a subscriber could then make the service read in a loop |
| `restart_warn` | 5 | 1 to 1000 | How many restarts of one running driver within `restart_window_s` are taken as a loop: one more degrades the device, naming the last cause, and says so once in the journal (see [Daemon](daemon.md#when-a-command-is-refused), "A device restarted again and again") |
| `restart_window_s` | 60 | 1 to 3600 | The window restarts are counted in, in seconds. The warning clears once a whole window passes without a restart |
| `dma_heaps` | `["linux,cma"]` | heap names | The dma-heaps the daemon's own drivers allocate from, by name under `/dev/dma_heap`: each is one file name. Each dma-buf stream's heap is added to them. Gives `lemnos-ctl tree --udev` and `--mdev` their lines, and the daemon's start check its nodes. `[]` names none |
| `unit_settings` | none | an absolute path | This unit's own settings file, read when the daemon starts: see [Unit settings](#unit-settings). Missing, it means none |

The cap can be shorter than 8 s but never longer: that is [the failure rule](concepts.md#the-failure-rule),
and a longer value is refused. There is no host-wide auto-off: only a device's own
`auto_off_after` turns a device off.

## Boot sources (`system-slots`)

A board that boots from a disk must give `boot_sources` in its slot device's `config`: one
`source=kernel path` entry per medium the board boots from. The boot disk is the one whole disk under
that controller, and nothing else on the boot chain is read from another disk. `boot_device` is
removed (refused by name). [Slots: the boot source](slots.md#the-boot-source) has the rules and the
U-Boot chain line by line.

| Board | Family | Boot chain | Medium | Entry | Status |
|---|---|---|---|---|---|
| Radxa ZERO 3E | RK35xx (RK3566) | U-Boot | microSD | `/mmc@fe2b0000=/mmc@fe2b0000` | the path is the kernel's; the U-Boot alias number is decided by U-Boot's live tree, not verified on a board |
| Radxa ROCK 5C | RK3588S | U-Boot | microSD | `/mmc@fe2c0000=/mmc@fe2c0000` | kernel path from `rk3588-base.dtsi`; U-Boot path unverified |
| Radxa ROCK 5C | RK3588S | U-Boot | eMMC | `/mmc@fe2e0000=/mmc@fe2e0000` | kernel path; U-Boot path unverified |
| Radxa ROCK 4D | RK3576 | U-Boot | microSD | `/soc/mmc@2a310000=/soc/mmc@2a310000` | the RK3576 node sits under `/soc`; the U-Boot path is unverified |
| Radxa CUBIE A7A, A7S, A7Z | A733 (sun60i) | U-Boot | microSD, eMMC | `/soc@0/mmc@4020000=…`, `/soc@0/mmc@4022000=…` | from the patch series; the Radxa U-Boot tree is not read; UNVERIFIED. The A7A and A7Z boards are in the paragraph below the table |
| Kendryte K230 (K230D board) | K230 | U-Boot | microSD (`mmc1`, SD slot) | `/soc/mmc1@91581000=/soc/mmc@91581000` | U-Boot path from the SDK U-Boot `k230.dtsi` lines 163-172, kernel name the mainline `mmc@` form (`socs/k230.toml`); UNVERIFIED on board, and the K230D boot host is not stated by the board file |
| Kendryte K230 (K230D board) | K230 | U-Boot | the SDIO0/eMMC host (`mmc0`) | `/soc/mmc0@91580000=/soc/mmc@91580000` | U-Boot path from the SDK U-Boot `k230.dtsi` lines 150-161, kernel name the mainline `mmc@` form (`socs/k230.toml`); what sits on the host is a board fact; UNVERIFIED on board |
| Raspberry Pi compute module with the BCM2712 (the reference board) | BCM2712 | Pi firmware, no U-Boot | on-board eMMC | `rpi-boot-mode-1=/soc@107c000000/mmc@fff000` | code 1 is the SD card or the eMMC on the Pi family (measured on the reference board); other codes are from documentation, unverified |

Unsupported: a scsi or UFS boot device on a U-Boot board is refused by name (the path form cannot
name it). A raw NAND board (`record = "ubi"`) has no disk and no `boot_sources`.

**Board facts from PC-side repo and Gaia (BB-FACTS, read only, nothing run on a board).** The PC-side repo is at
`79e0c8ff`, an ancestor of its `next` (checked 2026-11-29, when that `next` was at `85bd7dc`). Gaia is `Gaia-Image-Builder`
at `d1993f1d` (`b8-k230d`, the K230D branch). On 2026-11-29 `d1993f1d` was not found in that repository, so the K230D
lines below are not checked against it. On Gaia's `next` (`31268fa`) the "SD card ONLY" sentence is at
`examples/products/k230d-ai-cam/product.toml:5`.

- **K230D AI-CAM (the Canaan junroc board, Gaia's `k230d-ai-cam`).** The boot source is the microSD only. Gaia's product says so
  (`examples/products/k230d-ai-cam/product.toml:4`, "an SD card ONLY"), the family gives `medium = "sd"` (`examples/boards/k230/family.toml:110-111`),
  and the environment's `bootcmd` is `mmc dev 1 ... ext4load mmc 1:1 /boot/Image` (`examples/boards/k230d-ai-cam/assets/u-boot-env.txt:2`).
  So the boot-source key is `/soc/mmc1@91581000=/soc/mmc@91581000`: U-Boot's `mmc1` is the SD slot (SDIO1), and the kernel node is
  the one Gaia's dts adds, `mmc_sd1: mmc@91581000` (`examples/boards/k230d-ai-cam/assets/dts/canaan/k230d-ai-cam.dts:85-87`, `status = "okay"`).
  The kernel's `mmc0` alias is that node (dts:40), so the root is `/dev/mmcblk0p1` (dts:45).
- **The host at `/soc/mmc0@91580000` is not the AI-CAM's eMMC.** The vendor's junroc patch puts a WiFi module (RTL8189FTV) on
  SDIO0 (dts:12 and :19), and Gaia's first image leaves it off. The eMMC row above is from the SDK's generic K230D (`k230d.dts`), not from this board.
- **USB0 (`/soc/usb@91500000`, UDC `91500000.usb`):** `dr_mode = "peripheral"` by the bench's decision, present and
  `status = "disabled"` in Gaia's first image (dts:69-72). A board that enables it takes the device-mode facts from this node.
- **The K230 environment is raw, not GPT:** copy 1 at 0x300000 (3 MiB) and copy 2 at 0x320000 (3.125 MiB), each in a 128 KiB
  slot, `CONFIG_ENV_SIZE=0x2000`, `CONFIG_SYS_MMC_ENV_DEV=1` (`examples/boards/k230/assets/u-boot.fragment:6-17`; the AI-CAM's
  partitions at `examples/boards/k230d-ai-cam/board.toml:53-69`). A board whose environment is at fixed offsets states the device and the
  offsets (the form in `drivers/slot-store/src/uboot_env.rs`, module comment lines 35-36). No K230 slot file is written here.
- **The rk35xx environment rev (GPT form):** Gaia's PR #150, merge `2f3c7058`, carries `CONFIG_ENV_MMC_DEVICE_INDEX=1`, the GPT
  `uboot-env` and the two copies (`examples/boards/rk35xx/assets/u-boot.fragment:9-13` at `2f3c7058`). It is in `d1993f1d` and in
  `c0d084fa` (Gaia `next` at PR G12, as PC-side repo names it in `devices/README.md:277`). At the time read it was not an ancestor of
  Gaia's local `next` (`b3c3b9ce`). Checked 2026-11-29: `2f3c7058` and `c0d084fa` are both ancestors of Gaia's `next` (`31268fa`), and
  `examples/boards/rk35xx/assets/u-boot.fragment` lines 9-13 at `next` set `CONFIG_ENV_REDUNDANT=y`, `CONFIG_PARTITION_TYPE_GUID=y`,
  `CONFIG_ENV_IS_IN_MMC=y` and `CONFIG_ENV_MMC_DEVICE_INDEX=1`. The two RK slot boards (`testing/boards/rk3566-slots.toml`, `rk3588-slots.toml`) name this rev.
- **Radxa CUBIE A7A and A7Z (PC-side repo, candidate, never booted).** The A7A's board file (`devices/boards/radxa-cubie-a7a/board.toml:22-27`)
  gives one Type-C OTG/power port as the only device-capable port, with its PHY index and VBUS unknown. The A7Z's
  (`devices/boards/radxa-cubie-a7z/board.toml:16-18`) says no dts and no U-Boot defconfig exist in any public source it read. PC-side repo's
  `kernel/post-patch-facts.txt` for each names a Radxa vendor `linux-6.6/board.dts` by sha256 (A7A `633a4e72...`, A7Z `26088e86...`), which
  contradicts the A7Z's "no dts"; not resolved here. Neither board is added to the map or to a board file.
- **Radxa CUBIE A7S** (PC-side repo `devices/boards/radxa-cubie-a7s/board.toml:31-35`): the device port is USB-C 1, on the MUSB controller at PHY 0,
  with no VBUS; see the VBUS note in `socs/sun60i-a733.toml`.
- **Luckfox Aura (RV1126B).** PC-side repo has only the Aura's app record (`devices/boards/waveshare-luckfox-aura/app/app.json`: the maskrom
  USB ID, marked unconfirmed). Its family `devices/families/rv11xx` is not on PC-side repo's `next`. Still blocked: no Aura board facts are
  in either repository's `next`.

## Trials of a slot (`system-slots`)

The `system-slots` driver's `config` (see [Slots](slots.md)) takes these trial settings. Each is
optional and keeps its default when left out:

| Key | Default | Range | Meaning |
|---|---|---|---|
| `auto_confirm` | `true` | `true`, `false` | The board confirms a healthy trial itself. `false`: only a `confirm` call confirms, and nothing restarts the board by itself |
| `confirm_uptime_s` | `30` | 0 up | How long the daemon must have run in the trial before it may confirm |
| `confirm_deadline_s` | `600` | at least `confirm_uptime_s` | The time, from the daemon's start, by which every condition must hold |
| `reboot_at_deadline` | `true` | `true`, `false` | At the deadline with a condition unmet: record why, and restart into the default. Ignored with `auto_confirm = false` |
| `trial_attempts` | `3` | 1 to 3 | Trial boots that may end without a confirm before a trial falls back, whether they reached the daemon or not (a hang or a power cut uses one). A restart the trial asks for through the daemon gives its attempt back, at most this many times |
| `health` | `[]` | a list of strings | Extra conditions for a trial to confirm. Each is `device:<id>` (that device's health is Ok), `file:<path>` (the file exists and was modified since this boot began) `socket:<path>` (the Unix socket accepts a connection, checked without waiting: a full backlog is busy, and busy for 2 s is not good) or `tcp:<address>:<port>` (the TCP port accepts a connection, checked the same way; see below). A checked path must be absolute |

`health` is an array of strings in the device's `config` (`health = ["device:x", "file:/run/y"]`).
Only the built-in drivers see it; other arrays in a device's `config` are refused.

A `tcp:` source names a TCP port by address: an IPv4 address (`tcp:10.55.0.1:22`) or an IPv6 address
in brackets, with the interface's name after a `%` when the address is link-local
(`tcp:[fe80::1%usb0]:22`); the port is 1 to 65535. A host name is refused: no name is looked up. The
interface in a zone need not exist when the board file is checked, since it is looked up at each look.

```toml
health = ["device:imu", "tcp:10.55.0.1:22"]
```

It is good when a connect made on the board to that address and port is taken (the connection is closed
at once, with nothing sent), so it proves that the port answers on the board itself. It does not prove
the route from another machine to the board. A board that runs the packaged systemd unit and names a
`tcp:` source installs the drop-in `lemnosd.service.d/health-tcp.conf` (`packaging/README.md`), which
lets the daemon open a TCP socket; without it the source is never good.
[How a trial resolves](slots.md#how-a-trial-resolves) has the whole rule.

## Boot history (`system-slots`, `system-reboot`)

These keys are optional. [Slots](slots.md#boot-history) says what the history holds.

| Driver | Key | Default | Range | Meaning |
|---|---|---|---|---|
| `system-slots` | `boots_keep` | `20` | 1 to 25 | How many boots the boot history keeps (`lemnos/boots`), newest kept. 25 is the most a board may set: `lemnos/boots` is served within 16 KiB, and a boot entry at its largest is 639 bytes (`docs/slots.md`, "Boot history"). A larger value is refused by the driver's settings check, before any device is made, and the refusal names both limits |
| `system-slots` | `reset_reason` | unset | an absolute path | A file the board writes its reset reason to. Read at each boot for the history; unset, the firmware's reset status on the `tryboot` form, else the first watchdog's `bootstatus` |
| `system-slots` | `hold_after_unclean` | `3` | 0 to 4294967295 | Unclean starts in a row (each after a boot with no clean stop in its first two minutes) that hold the board's heavy work at its start (`system.start/1`, [Slots](slots.md#holding-the-start-after-power-cuts)). 0 never holds |
| `system-slots` | `power_alarm` | unset | a path, or `hwmon:<name>/<file>` | The board's under-voltage alarm: a file that reads `0` when clear. Read each second until first seen set; the boot's history entry then ends in `+uv`. `hwmon:rpi_volt/in0_lcrit_alarm` names the file in the hwmon device called `rpi_volt` |
| `system-slots` | `start_file` | `/run/lemnos/start` | an absolute path | Where the start hold's state is written, the same text `system.start/1` `state` returns |
| `system-reboot` | `data` | `/data` | an absolute path | The data partition: where a restart through `system.reboot` leaves the request the next boot's history names as `requested` |
| `system-slots` | `crash_log` | unset | an absolute path | The pstore mount the board's crash-log region is read from (`/sys/fs/pstore`). Set, the previous boot's crash record is stored in the crash index, and pstore is cleared by the next start's root phase once the index holds the record. The root phase reads pstore before the daemon drops to its user ([Slots: the crash log](slots.md#the-crash-log)). Unset, there is no crash log. Requires the board's kernel to build `CONFIG_PSTORE`, `CONFIG_PSTORE_RAM` and `CONFIG_PSTORE_CONSOLE` in (`docs/kernel-config.md`, "Crash log: built in") |
| `system-slots` | `crash_bytes` | `8192` | 1 to 65536 | The tail of the crash record kept per boot, in bytes. The text's first line says how many bytes before it were cut |

## Crash-log regions

A board with a crash-log region declares it with `crash_log` (above). The region itself is board data, not
driver data: the driver reads only the pstore mount, and the kernel maps the records once the region is
reserved. Where the region is set depends on the boot chain:

- U-Boot boards: a `ramoops` node under `/reserved-memory` in the board's base device tree, with `reg` (the
  region), `console-size`, `record-size` and `ecc-size` (`ecc-size = <16>` on the boards that have it).
- Raspberry Pi firmware boards: a firmware overlay that carries the same node, named in the boot partition's
  `config.txt` (`dtoverlay`) with its parameters. the image builder's tests name a `ramoops-pi5.dtbo` overlay; its
  parameter names are not read here and are not written in this table.

The region must be memory the board does not use, and it must survive a warm reset, which is what the crash
log reads it for.

| Board | Region (`reg`) | `console-size` | `record-size` | `ecc-size` | Source | Status |
|---|---|---|---|---|---|---|
| The A733 boards (sun60i) | `<0x0 0x60000000 0x0 0x100000>` (1 MiB at 0x60000000) | `0x40000` | `0x20000` | 16 | the A733 board's own kernel patch that adds the ramoops node, lines 36 to 42 (checked against the patch) | untested on board |
| The RK3588 boards (RK3588S) | `<0x0 0x110000 0x0 0xe0000>` | `0x20000` | `0x10000` | not given | the board vendor's kernel (radxa/kernel 0eb18670e, `arch/arm64/boot/dts/rockchip/rk3588-linux.dtsi`:92-102); the minidump-smem region sits at 0x1f0000, directly after it. UNVERIFIED: untested on board; read `/proc/iomem` on a board to confirm |
| The RK3566 boards (RK35xx) | `<0x0 0x110000 0x0 0xf0000>` | `0x20000` | `0x10000` | not given | the mainline `rk3566-lckfb-tspi` board tree, as the precedent for this region. UNVERIFIED: untested on board; read `/proc/iomem` on a board to confirm |
| The RK3576 boards | not given | `0x20000` | `0x10000` | not given | UNVERIFIED, no source: no board tree for this SoC was read. The single row this replaces gave `<0x0 0x110000 0x0 0xf0000>` for all RK boards, which the RK3588 source contradicts |

## Boot count (`system-slots`, `record = "tryboot"`)

These keys are optional. [Slots](slots.md#boot-count-the-fallback-on-the-pi-firmware) says what the
count does. They apply only to the `tryboot` record.

| Driver | Key | Default | Range | Meaning |
|---|---|---|---|---|
| `system-slots` | `demote_after_episodes` | `2` | at least 1, at most 255 | The episodes against a default that demote it: an arrival on the previous slot by the boot count, with the boot files matching and a warm reset (`rsts` `0x20` or `0x1020`), counts one. A power-on reset (`0x1000`) and any other `rsts` value count none; an unknown value is recorded in the boot history with its raw value. A value below 1 is refused by name |
| `system-slots` | `boot_good_mark` | `/run/lemnos/boot-good` | a file path | Where a finished boot good leaves its mark, so a restarted daemon of the same boot doesn't verify the boot files and clear the count again (`docs/slots.md`, "Boot good once a boot"). The mark names the kernel's boot id; a mark from another boot is ignored |
| `system-slots` | `device_tree` | `/proc/device-tree` | an absolute path | The device tree directory the count (`chosen/bootloader/count`) and the reset status (`rsts`) are read from |
| `system-slots` | `vcio` | `/dev/vcio` | an absolute path | The firmware mailbox device the boot count is cleared through |

## Good boot and the data partition (`system-slots`)

These keys are optional. [Slots](slots.md#the-good-boot-deadline) says what they do.

| Driver | Key | Default | Range | Meaning |
|---|---|---|---|---|
| `system-slots` | `good_boot_s` | `300` | integer, 30 up to 3600 | The seconds a boot has to be good (lemnosd ready and the booted marker set) before the unit restarts the board. The image's drop-in is written by `lemnos-ctl tree --good-boot-unit FILE` from this value. A value that is not an integer, or outside the range, is refused by name |
| `system-slots` | `grow_data` | `true` | `true`, `false` | Grow the data partition (partition 2) to the end of the boot disk at each start until it is done, by the boot (slot-init), not the daemon. On by default: it acts only on a disk that validates as the Lemnos layout (partition 2 last, type `0x83`, labelled `lemnos-data`), and writes four bytes of the table. `false` opts out in the daemon's report only; the boot's grow reads no board file yet (see slots.md). [Slots](slots.md#growing-the-data-partition-at-first-start) lists the steps and what each refusal leaves |

## Unit settings

The board file describes every board of a kind, and comes with the image. A few values differ
from one unit to the next, because they are measured on the unit: a magnetometer's hard- and
soft-iron fit is one. They go in the unit's own settings file, on its data partition, which
`[host] unit_settings` names. When the daemon starts, each `[devices.ID]` table's keys are put
over that device's `config`; a key the board file also sets takes the unit's value. The drivers
then check the result as they check any config, and refuse a bad value by name.

```toml
format = "lemnos.unit-settings"
schema_version = 1

[devices.orientation]
mode = "9axis"
mag_bias_x_ut = 59.42
mag_bias_y_ut = -23.00
mag_bias_z_ut = -26.31
mag_soft_iron_xx = 0.9556
mag_soft_iron_yy = 1.0323
mag_soft_iron_zz = 1.0152
mag_soft_iron_xy = -0.0316
mag_soft_iron_xz = -0.0001
mag_soft_iron_yz = -0.0208
```

The file holds values only: numbers, booleans and strings. It cannot add, remove or rewire a
device. It is used whole or not at all:
- a file that is not there means no unit settings;
- one that cannot be read, is not TOML, has another `format` or a newer `schema_version`, has a key
  outside these three, or holds another kind of value, is not used.
Either way the board runs as its board file has it, and the daemon's log says which (`... no unit
settings`, `... not used: <reason>`). A table for a device the board does not have is ignored, and
logged. Each device the file changes is logged with the keys it set.

A sensor's calibration (`accel_cal_*`, `gyro_cal_*`, `mag_cal_*`: see
[Sensor calibration](drivers.md#sensor-calibration)) goes in the sensor's own table here, as
`[devices.imu]` or `[devices.magnetometer]`.

A new file takes effect at the daemon's next start. `lemnos-mag-fit` (`drivers/mag-fit`) prints a
magnetometer fit as such a file, with `mode = "9axis"` as in the example: a board file can run
6-axis, name a fixed `unit_settings` path, and turn 9-axis on unit by unit as each is fitted. A
missing file is an unfitted unit, and is logged as information, not as a warning.

## The board overlay file

`lemnos-ctl tree BOARD -o FILE` writes device-tree **source**, not a compiled blob. Its first line is a
`//` comment, then `/dts-v1/;` and `/plugin/;`, and its fragments refer to the base tree by `&label`
and by `target-path`. The image builder compiles it into the slot's `overlays/lemnos-board.dtbo` with
`-@`, because the `&label` references need the base's symbols:

```text
dtc -@ -I dts -O dtb -o slots/<id>/overlays/lemnos-board.dtbo FILE
```

(`FILE` is the `-o` output; the `dtc` of `docs/device-tree.md`, "Built with symbols".) The overlay
marker's digest covers the text of `FILE` before the marker, so the digest in the manifest's
`boot.overlay` is the SHA-256 of that text, not of the `.dtbo`.

The runtime names (`i2c1`, `i2c10`, ...) are written as properties of the base's own `/aliases` node
(`target-path = "/aliases"`), not as an `aliases` node in the overlay. An `aliases` node in an overlay is
checked by dtc against the overlay's own tree, where the controller's path does not exist (dtc's
`alias_paths` warning, reported for the generated overlay by a dtc other than the 1.8.1 on the build PC,
which does not reproduce it). The property form is applied the same way by `fdtoverlay`, and every base
tree has `/aliases`. The apply tests (`service/devtree/tests/apply.rs`) fail on any text dtc prints.

`lemnos-ctl tree BOARD --manifest-boot FILE` writes the `boot` table that the slot's manifest takes for
this board, from the same run as the overlay, as one JSON object with a newline: for a board with the
marker, `{"overlay":{"board":ID,"sha256":DIGEST}}`, where ID and DIGEST are the marker's `lemnos,board` and
`lemnos,overlay-sha256` byte for byte. A board whose overlay has no marker gets `{}`, since `boot.overlay`
is optional. The image builder copies the file verbatim as the manifest's `boot` object, with the build's
`files` beside it; it never parses the overlay source.

`lemnos-ctl tree BOARD --slot ID --cmdline-slot FILE` writes the slot's kernel command-line words as one
line with one trailing LF: `<prefix>.slot=ID <prefix>.roothash=@roothash@ <prefix>.src.<source>=<path> ... panic=5`.
`<prefix>` is the system-slots `boot_args` of this board file (`os` in the reference board, which writes
`os.slot=os-1 os.roothash=@roothash@ os.src.rpi-boot-mode-1=/soc@107c000000/mmc@fff000 os.serial.kind=device-tree panic=5`). There is one
`.src.` word per `boot_sources` entry, in the table's order, with the entry itself after `.src.` (its source keeps
its `/` and `@`); there is no `.disk=` word. After them come the identity device's serial settings as
`<prefix>.serial.<name>=<value>` words (`kind`, and `path`, `offset`, `length`, `byte_order`, `key` as the board
file names them; the serial itself is never written). A board with no `system-identity` device that names a
`serial` writes none. They are checked at build time by the same parse slot-init makes, and `docs/slots.md`
("The machine id") says what slot-init does with them. The install refuses a bundle whose command line lacks one. The words: slot-init takes the prefix from the line, as
whatever stands before `.slot=`; `@roothash@` is the one hole the installer fills with the manifest's root
hash; `panic=5` is required and fixed, because the fallback depends on a panic restarting the board. Word
order is free, unknown words are ignored, and a key given twice takes its last value. The file is refused by
name without `--slot`, for a board with no system-slots device, for a board whose `boot_args` is unset, and for a board whose `boot_sources` is missing (except on raw NAND) or malformed.
The manifest's `cmdline` hash is taken over the bytes of the line as the installer writes it.

The table and the overlay must come from the same run: the marker digest changes whenever the overlay
text does, so a table made by one `tree` run beside an overlay from another (a different tool revision,
or another board file) names a digest the overlay does not carry. Pass `-o` and `--manifest-boot` to one
invocation, and build the image from that invocation's outputs. The test `the_boot_table_is_the_overlay_marker_byte_for_byte`
(`service/ctl/src/boot_dir_tests.rs`) checks that one run's two outputs agree.

## The firmware family and the overlay marker

The Raspberry Pi firmware family (its `config.txt`, `tryboot.txt` and pointer files) is chosen by the
`system-slots` device's `record = "tryboot"`; a board with no `record` key is `tryboot`. The board file
has no `firmware` key. `lemnos-ctl boot-partition` builds the family's boot partition for that record
(`tryboot` or `uboot`) only and refuses any other by name.

The generated overlay (`tree -o`) ends with a marker fragment: `target-path = "/"` and, under `lemnos`,
the properties `lemnos,board` (the board id) and `lemnos,overlay-sha256` (SHA-256 of the overlay's text
before the marker). The firmware drops a missing overlay without a word, so slot-init reads the two
properties from the live device tree after it boots a slot and compares them with the slot's manifest
(`boot.overlay`, see `docs/slots.md`). An absent marker, another board's, or a stale digest fails that
boot by name (`no board overlay marker`, `overlay digest`), and the boot counts as not good.

The Pi firmware's behaviour behind this (`os_prefix` covers kernels, initramfs, cmdline and overlays;
overlays need `overlays/README`; a missing kernel or dtb makes the firmware ignore the prefix) is from the
documentation only until `testing/board-runs/I5i6.md` records a run.

## U-Boot environment (`system-slots`, `record = "uboot"`)

The `uboot` record keeps the trial and the default in U-Boot's own redundant environment, written raw
(see [Slots](slots.md#the-uboot-record)). The environment is found by its GPT partition type GUID
`3de21764-95bd-54bd-a5c3-4abe786f38a8` on the boot disk, the lookup U-Boot v2026.10 does itself
(`env/mmc.c:187-193`): the image has exactly one such partition, and U-Boot places both copies at the
top of it (`env/mmc.c:114-148`). The board file states the size only. `lemnos-ctl tree BOARD
--uboot-config FILE` writes the U-Boot Kconfig fragment the board's U-Boot is built with, so the image
cannot lack an option; `lemnos-ctl boot-partition` writes the locator `uboot-env.txt`, `boot.cmd` and the pre-created
`reason.rec`.

| Driver | Key | Default | Range | Meaning |
|---|---|---|---|---|
| `system-slots` | `uboot_env_size` | required | at least 394 | `CONFIG_ENV_SIZE`, the size of one copy in bytes, header included. Refused below 394: the variables the driver, the preamble and the restart count store take 394 bytes in the worst case (`docs/slots.md`, "What the driver writes into the environment"). Both copies are checked at this size before the first write |
| `system-slots` | `uboot_env_partuuid` | refused | | Not a key. A board file that gives it is refused by name: the environment is found by type, never by a PARTUUID |
| `system-slots` | `uboot_env_device` | unset | an absolute block device path | The explicit form for an environment outside the GPT (fixed `CONFIG_ENV_OFFSET`s): the device, with `uboot_env_offset` and `uboot_env_offset_redund`, all required together, none allowed without it. `/dev/mtd*` and `/dev/ubi*` are refused by name: their writes need an erase the raw writer does not do |
| `system-slots` | `uboot_env_offset`, `uboot_env_offset_redund` | with `uboot_env_device` | multiples of 512, 0 up | The two copies' byte offsets on the device (`CONFIG_ENV_OFFSET`, `CONFIG_ENV_OFFSET_REDUND`). The copies must not overlap |
| `system-slots` | `uboot_env_mmc_index` | `0` | 0 to 99 | The MMC device U-Boot keeps the environment on and flashes in download mode (`CONFIG_ENV_MMC_DEVICE_INDEX`, `CONFIG_FASTBOOT_FLASH_MMC_DEV`; `mmc list`'s number). Read by `--uboot-config` only |
| `system-slots` | `uboot_fastboot_usb` | `0` | 0 to 99 | The USB device controller the download mode uses (`fastboot usb <n>`, `CONFIG_FASTBOOT_USB_DEV`). Read by `--uboot-config` and `lemnos-ctl boot-partition` (it is set before `boot.cmd` in the image) |
| `system-slots` | `boot_label` | `LEMNOS-BOOT` | 1 to 11 characters: upper-case letters, digits, a space (not first), `-_!#$%&'()@^{}~` | The boot partition's FAT volume label, which `boot-partition` writes in the boot sector and as the root's volume-label entry. The OS mounts the partition by it. Read by `lemnos-ctl`, not by the driver (`docs/slots.md`, "The volume label") |
| `system-slots` | `uboot_led` | unset | a U-Boot LED label, at most 32 bytes | The LED that is on while the board waits in download mode (`led <label> on`). `boot-partition` sets it in the image's `boot.cmd`; `--uboot-config` then adds `CONFIG_LED` and `CONFIG_CMD_LED` |
| `system-slots` | `uboot_reset_word` | unset | a 32-bit register address, `0x` and up to eight hex digits | The SoC's reset-status word (the CRU's global reset status). When set, a power-on reset (the word reads 0) sets the U-Boot restart count to 0, and any other reset raises it (see [the U-Boot restart count](slots.md#the-u-boot-restart-count)). Unset, every boot raises the count. No SoC has a cited word yet, so no shipped board sets it: the RK3588 (`0xfd7c0c04`), the RK3566 and RK3568 (`0xfdd200e0`, the CRU at `rk356x-base.dtsi:412`) and the A733 are all counted every boot, because the meaning of the bits is not cited for them |
| `system-slots` | `uboot_usb_vendor`, `uboot_usb_product` | unset | 0 to 65535, given together | The fastboot gadget's VID and PID (`CONFIG_USB_GADGET_VENDOR_NUM`, `CONFIG_USB_GADGET_PRODUCT_NUM`). `1209:0001` is the pid.codes test pair, not registered: `--uboot-config` labels it, and it is replaced before a release. Unset, U-Boot's own default for the SoC stays: a placeholder the project replaces with its own |
| `system-slots` | `uboot_watchdog_ms` | unset | 0 up | `CONFIG_WATCHDOG_TIMEOUT_MSECS`. Unset, U-Boot's default for the SoC stays |

The fragment (`--uboot-config`), for the GPT form with a 8192-byte environment, MMC 0 and USB 0:

```text
CONFIG_ENV_IS_IN_MMC=y
CONFIG_ENV_MMC_DEVICE_INDEX=0
CONFIG_ENV_REDUNDANT=y
CONFIG_ENV_SIZE=0x2000
CONFIG_CMD_SAVEENV=y
CONFIG_EFI_PARTITION=y
CONFIG_PARTITION_TYPE_GUID=y
CONFIG_OF_CONTROL=y
CONFIG_HUSH_PARSER=y
CONFIG_CMD_FDT=y
CONFIG_CMD_SLEEP=y
CONFIG_CMD_SYSBOOT=y
CONFIG_USB_GADGET=y
CONFIG_USB_FUNCTION_FASTBOOT=y
CONFIG_CMD_FASTBOOT=y
CONFIG_FASTBOOT_USB_DEV=0
CONFIG_FASTBOOT_FLASH=y
CONFIG_FASTBOOT_FLASH_MMC=y
CONFIG_FASTBOOT_FLASH_MMC_DEV=0
CONFIG_WDT=y
CONFIG_WATCHDOG=y
CONFIG_WATCHDOG_AUTOSTART=y
```

The device form replaces the three GUID lines with `CONFIG_ENV_OFFSET=0x...` and
`CONFIG_ENV_OFFSET_REDUND=0x...`. The file has a comment above each group naming the U-Boot v2026.10
file and line that define the options. What the fragment leaves to the board's own defconfig: the
storage, USB device-controller, watchdog and LED drivers, and the fastboot buffer
(`CONFIG_FASTBOOT_BUF_ADDR`, `CONFIG_FASTBOOT_BUF_SIZE`: RAM only the board knows).

### What an image builder checks before it builds a slot image

Three checks, in the image builder, before a `uboot` slot image is built. Each is also what
`system-slots` checks at bind and at each trial request, so a failure is named at both ends.

1. **The `uboot-env` partition.** The image's GPT has a partition named `uboot-env` with the environment's
   type GUID, on the device the environment is kept on (`uboot_env_mmc_index`). `sgdisk -p <disk>`
   lists it. `boot.cmd` asks for it by name (`part start mmc <dev> uboot-env`) before it saves.
2. **The marker.** The U-Boot that is built carries `lemnos_env_rev=1` in its default environment:
   `grep -a -c 'lemnos_env_rev=1' u-boot.bin` gives at least 1. The text is set by the patched U-Boot's
   default environment (the image's U-Boot fragment, `CONFIG_EXTRA_ENV_TEXT`); this repository does not
   carry that patch. `packaging/uboot/boot.cmd` names the marker in its header.
3. **No `uboot.env` on the boot partition** (GPT form). `mdir -i <boot partition> ::uboot.env` must
   fail. A FAT `uboot.env` makes U-Boot read that file before the GPT environment, so a GPT write would
   not be read.

A board whose environment was rebuilt by an earlier U-Boot holds no marker until a U-Boot that carries
it rebuilds the environment (see [Slots](slots.md#trial-updates-on-the-uboot-record)). Until then `info`
says `trial_block` `loader-not-updated`, and no trial is recorded.

## `[meta]`

`[meta]` holds what the tool that writes the board file wants to record about it: where it came
from, the package it was built for, a name for a person to read. Every value is a string. The daemon
ignores the table, and `lemnos-ctl validate` accepts it. A value that is not a string (a number, a
boolean, a table or a list) is refused by name.

```toml
[meta]
generated_by = "image-tool tools/gen-board.py"
name = "Example"
```

Metadata is not written at the top level. A top-level `generated_by` or `name` is refused, and the
refusal says to put it in `[meta]`. The same two keys under `[board]` are refused the same way.

## `[board]` identity

`[board] id` is the board's family, and the driver `system-identity` reads the rest of the
identity from its device's `config`: the serial source, the display name and the revision. See
[Identity facts](identity.md#serial-source-settings).

## The device tree

Three keys describe the hardware for the device tree generator (`lemnos-ctl tree`, see
[the device tree](device-tree.md)). The daemon reads them and does not use them. They are optional:
a board that has none runs as before.

| Key | Meaning |
|---|---|
| `[board] soc` | The name of the SoC map the board is built for (`socs/<soc>.toml`) |
| `[board] base` | The base tree the board boots, by its name in that map. It says which holders a `[[lines]]` entry frees, and the VBUS supply of each device port |
| `[[hardware]]` | One piece of hardware a device uses: `controller` (the map's name), `name` (the runtime name a device uses for it, if any), `pins` (the map's pin set, where the controller has several). A device port (a `usb-peripheral` controller) also takes how its VBUS is handled: `vbus` with `vbus_off` (a GPIO line that switches VBUS, and the level that is off), or `vbus_undriven = true` (this port is not driven by the board), each with `vbus_reason` |
| `[[lines]]` | A GPIO line the board gives to Lemnos, as `gpio:LABEL:LINE`. `boot` (`"low"` or `"high"`) holds it from power-on, with the `reason` it is held: in the overlay as a `gpio-hog` unless a device uses the line or a pin set takes its pad, and in the boot and U-Boot fragments (see [Holds from power-on](device-tree.md#holds-from-power-on)) |

## `bus` and `uses`

A driver names what it needs: `bus`, `line`, `accel`, `frames`. The host fills each need in this
order:

1. A stream of that name under the device's `streams`.
2. The entry of that name in `uses`. If it is the `id` of another device, the driver gets that
   device, and that device is bound first. Otherwise it is a resource name for the backend.
3. `bus`, for any need the driver does not mark optional.

So a driver with one need takes `bus`, and a driver with several names each under `uses`. An
optional need is filled only by its own name, under `streams` or `uses`. When nothing names it, the
driver runs without it, whatever `bus` says.

A device that uses another is bound after it, wherever it is in the file, and waits for it to be
running. A device may not use itself.

A device whose `link` names another device is bound after that device too, wherever either is in the
file, so the first bind finds the linked device already running instead of failing once and waiting
for the one-second retry. This is only order: the `link` is still handed over and checked at bind,
and a linked device that is slow or fails leaves the dependent retrying, with the backoff capped at
8 s, as any failed bind does. A loop through `uses` and `link` edges, in any mix, is refused at the
device that closes it, and the refusal names every device of the loop and marks each edge as a `uses`
or a `link`, for example `"a" -link-> "b" -uses-> "a"`. Devices that neither use nor link to one
another keep the order of the file.

## Resource names

A name means what the backend says it means.

On Linux (`lemnosd` with no `--sim`):

| Name | What it is |
|---|---|
| `i2c-N` | The I2C adapter `/dev/i2c-N`. Every device on a bus opens it; the kernel serialises them. With the kernel module, an address has one holder at a time instead (see [Resource](concepts.md#resource)) |
| `pio-i2c:sda=N,scl=N` | An I2C bus made from two GPIO lines by the RP1 PIO block. `,hz=N` sets the clock |
| `pio-out:gpio=N` | One state machine of the RP1 PIO block driving GPIO N, running the program its driver gives (a `ws2812` strip takes this as its `bus`) |
| `spidevB.C` | The SPI device `/dev/spidevB.C` |
| `gpiochipN:LINE` | One line of a GPIO chip |
| `pwmchipN:CHANNEL` | One channel of a PWM chip |
| `watchdog:NODE` | The hardware watchdog whose device-tree node is `NODE`, named in a device's `uses` as `watchdog = "watchdog:NODE"`. The stable form; the generator enables the node |
| `watchdogN` | The hardware watchdog `/dev/watchdogN`, by its number. The number can change on reboot |
| `ttyNAME` | A serial port, such as `ttyAMA0`. No built-in driver takes one yet; a package can |
| `usb:BUS-PORT` | The USB device plugged into a port, such as `usb:1-1.4`. A port comes and goes with what is plugged in, so a device on it is hotplug to a driver that watches the board: absent is not failed |
| `usb:VVVV:PPPP` | The USB device with this vendor and product, in hex. Refused when more than one fits |
| `usb:class:CC`, `usb:class:CC:SS`, `usb:class:CC:SS:PP` | The USB device whose device descriptor or one of whose interfaces has this class, subclass and protocol, two hex digits each. A part left out fits any. Refused when more than one fits |
| `udc:NAME` | This board as a USB device, through the controller of that name under `/sys/class/udc` |
| `dma:BLOCK` | DMA memory for a block bound to the kernel module, by the block's device name |
| `regs:BLOCK` or `regs:BLOCK/N` | Register region `N` (0 when left out) of a block bound to the module, mapped |
| `irq:BLOCK` or `irq:BLOCK/N` | Interrupt `N` (0 when left out) of a block bound to the module |
| `clocks:BLOCK/NAME,NAME` | Clocks of a block bound to the module, by the names its firmware description gives them; index 0 is the first. `clocks:BLOCK` alone is the block's only clock |
| `resets:BLOCK/NAME,NAME` | Reset lines of a block bound to the module, named the same way |

When the [kernel module](kernel-module.md) is loaded, the daemon opens it and reaches I2C adapters,
GPIO lines, PWM channels and the SPI devices bound to the module through it, under claims the
kernel enforces. Without the module the same names go through the stock interfaces.

`lemnos-ctl validate` checks the names it can against the board's SoC map (`socs/<soc>.toml`, or
`--socs`): `i2c-N` and `spidevB.C` against the SoC's I2C and SPI buses, `watchdog:NODE` and
`pwm:NODE:CHANNEL` against its nodes, `gpio:LABEL:LINE` against its GPIO chips and `udc:NAME` against
its USB controllers. A name the map does not have is refused by name, with what the SoC has. A board
that names one of these and a `soc` needs that map; the other forms are checked at bind.

The board's `[[hardware]]` is checked against the same map: an entry whose `controller` the map
does not have is refused by name. A device's `i2c-N`, `spidevB.C` or `udc:` name must be the `name`
of a `[[hardware]]` entry, since the device tree wires only what `[[hardware]]` lists; a device
left on a bus no entry declares (after a rename, say) is refused, with the names the board has.

A block's own resources (`dma:`, `regs:`, `irq:`, `clocks:`, `resets:`) exist only with the module:
there is no other source of them, and nothing stands in. Each is refused with `NOT_SUPPORTED`
without the module and `NO_DEVICE` when the module has no block of that name bound. Register
regions are mapped only when the module says the block's registers may be (its DMA is confined by
an IOMMU); otherwise they are refused with `ACCESS`. A clock or reset name the block doesn't have is
refused when the device binds. Each is held by one device at a time.

A block the module was told to map though no IOMMU confines it (its `unconfined=` parameter, see
[the kernel module](kernel-module.md)) has its registers mapped too: the driver that holds them
then alone keeps the block's DMA inside its own memory. No built-in driver takes such a block now.

A block the module drives through register jobs is named by its platform device in the driver's
`config`, not under `uses`: the module checks every register the driver writes and writes every
address itself. For example, the K230 ISP serving the capture driver's frames and the ISP
driver's configuration at once:

```toml
[[devices]]
id = "capture"
driver = "k230-capture"
config = { block = "90000000.isp", mipi = "/dev/vvcam-mipi.0" }

[devices.streams.frames]
buffers = 4
buffer_bytes = 4147200

[[devices]]
id = "isp"
driver = "k230isp"
config = { block = "90000000.isp" }
# Its `config` and `statistics` streams, as on its vendor's way.
```

On the simulated board (`lemnosd --sim`) there are no buses. A device that needs one is listed as
`retrying`. Tests that need a simulated bus build a `SimBoard` in code and add named resources to
it. On a microcontroller the names are whatever the firmware calls its buses.

## One device for each that fits

A device entry names one piece of hardware. An `[[each]]` entry names a kind: the host makes a
device for each resource the backend finds that fits its `match`, when it starts and whenever
more comes. A USB camera plugged into any port then gets its driver with no entry of its own:

```toml
[[each]]
id = "camera"
driver = "uvc"
match = "usb:class:0e"
need = "usb"
config = { frame_bytes = 1048576 }

[each.streams.frames]
buffers = 4
buffer_bytes = 1048576
```

| Key | Meaning |
|---|---|
| `id` | The entry's name. Each device it makes is `ID@RESOURCE`, such as `camera@usb:1-1.4` |
| `driver` | The driver of each device it makes |
| `match` | What a resource must fit, as a [resource name](#resource-names) says it. On Linux a USB name: `usb:class:...` or `usb:VVVV:PPPP`, which here may fit any number of devices |
| `need` | The need the resource found fills. Left out, it is the device's `bus` |
| `except` | A list of names. A resource any of them reaches is never taken by this entry |
| `uses`, `config`, `owner`, `auto_off_after`, `[each.streams.NAME]` | As in a device, for each device made |

A resource is found by a name that stays the same for as long as it is wired the same way. On
Linux that is the USB port (`usb:1-1.4`). So the device made for it keeps its id, and its index,
when it leaves and comes back to the same port, and two cameras alike are two devices with ids
of their own. A device whose hardware left stays listed, retrying, as any device does; it is not
taken away while the service runs.

What a board entry names is its own. A resource that a `[[devices]]` entry names by any name
(its port, its vendor and product, a class that fits it alone) is never taken by an `[[each]]`
entry, so a device entry pins one device to settings of its own, and a device entry with
`disabled = true` keeps one from being bound at all. A resource is taken by one `[[each]]` entry
only: the first in the file that fits it.

A device made by an entry holds its resource only while the hardware there fits that entry. Some
hardware says it is something else after it starts: a boot ROM that takes its firmware and resets
comes back on the same port with other USB codes. At the next look its device's driver is let go,
and the device waits, absent, with the reason `nothing at RESOURCE fits MATCH`. The resource is
then free for the entry the hardware fits now, which makes or binds its own device there. When the
hardware turns back into the first kind (power off and on, say), the roles swap back. The device that
waits while another has its hardware is not at fault, so its health is ok; when the hardware is gone
altogether it is failed, as any device that is not there. Each device
keeps its id and its index throughout. The waits while nothing fits are not counted as tries: when
hardware that fits is back, a bind refused then (a device node not yet open to the daemon, say) is
tried again after the first step of the backoff, not the cap.

The host looks again whenever the backend hints that hardware came or went, and every retry cap
(8 s unless `[host]` sets it) without a hint. On the simulated board nothing is found.

## A board that runs with no hardware

`docs/examples/sim-board.toml` is the board the other pages run their commands on:

```toml file=docs/examples/sim-board.toml
# A board for `lemnosd --sim`: devices with no hardware behind them. The fake drivers come from
# testing/crates/fake-devices and are in a lemnosd built with `--features fake-devices`.
format = "lemnos.board"
schema_version = 1

[board]
id = "sim"

# Three fakes that each serve one vector, read from `config`.
[[devices]]
id = "accel"
driver = "fake-accelerometer"
config = { x = 0.0, y = 0.0, z = 9.81 }

[[devices]]
id = "gyro"
driver = "fake-gyroscope"
config = { x = 0.0, y = 0.0, z = 0.0 }

[[devices]]
id = "mag"
driver = "fake-magnetometer"
config = { x = 0.00002, y = 0.0, z = 0.00004 }

# A real driver built from other devices: it needs no hardware of its own.
[[devices]]
id = "orientation"
driver = "orientation"
uses = { accel = "accel", gyro = "gyro", mag = "mag" }
config = { sample_rate_hz = 100 }

# A contract the tools have no code for: a value, a control and an action.
[[devices]]
id = "counter"
driver = "fake-counter"
link = "accel"
config = { start = 41 }

# A device whose bus the simulated board does not have. It is listed, retrying, with the reason.
[[devices]]
id = "absent"
driver = "bmm150"
bus = "i2c-9"
```

## A complete example

`docs/examples/full-board.toml` uses every key and every kind of name. The wiring is made up.

```toml file=docs/examples/full-board.toml
# Every key a board file has, on made-up wiring. `lemnosd --check` accepts it, and `lemnosd --sim`
# starts on it. The simulated board has none of these buses, so a device that needs one is listed
# as retrying with its reason, which is also what a real board shows for hardware that is not
# there. (A driver that opens its block only when it is started shows as running until then.)
format = "lemnos.board"        # always this text
schema_version = 1             # a file newer than the service is refused

[board]
id = "example"                 # the name the service gives itself to clients

# `[host]`: how the host treats every driver. Each key may be left out; these are the defaults.
[host]
call_deadline_ms = 2000        # how long one driver call may run: 1 to 60000
retry_first_ms = 1000          # the first wait before a failed device is bound again
retry_cap_ms = 8000            # the longest wait: at most 8000, the failure rule's cap
read_floor_ms = 10             # the fastest a subscribed reading is read: 1 to 60000
restart_warn = 5               # restarts of a running driver in the window before it reads degraded
restart_window_s = 60          # the window restarts are counted in: 1 to 3600
dma_heaps = ["linux,cma"]       # the dma-heaps the drivers allocate from, by name: [] for none
unit_settings = "/data/board/unit-settings.toml"   # this unit's own settings, if it has any

# `[boot]`: the payload bays on the boot partition, for `lemnos-ctl boot-partition`. One size per role
# in bytes, with no default: the largest stored file of that role plus 10 %, rounded up to a whole MiB
# (kernel and initramfs) or a whole 4 KiB (the rest). The values here are made up.
#
# Two optional keys give the firmware what a board needs beyond the image's own text. Neither is in
# this example, and a board with neither is written exactly as before:
# - `config_lines`: verbatim config.txt lines, one per entry, written inside `[all]` of the boot
#   partition's config.txt and tryboot.txt (after the GPIO lines). They are fixed at flash: the
#   bundle carries their digest (`boot.config`) and an install whose lines differ from the boot
#   partition's is refused with both digests named. Changing them needs a new boot partition.
# - `firmware_overlays`: overlay names, without `.dtbo`. Each is a bay member in every bay set
#   (`overlays/<name>.dtbo`, the board overlay's size), copied from `lemnos-ctl boot-partition
#   --firmware DIR` and `lemnos-ctl bundle --firmware DIR`; a missing `<name>.dtbo` is refused by name.
#   Each overlay is hashed in the bay record, compared on reinstall, and must be loaded by a
#   `dtoverlay=<name>` line in `config_lines`; a `dtoverlay=` line naming another overlay, or an
#   overlay no line loads, is refused by both names.
# - `expect_nodes`: device-tree facts the merged tree must hold once the overlays are applied on the host
#   (`lemnos-ctl boot-partition --verify FILE --layout-of BOARD --dtmerge TOOL`). Each entry gives a node's
#   absolute `path` and its `properties`: an integer is one 32-bit cell, a string is a string property, and
#   `"$NAME"` takes the value of parameter NAME on a `dtoverlay=` line (decimal or `0x` hex). Needs
#   `firmware_overlays`. The merge is a host check: it runs on the machine that verifies the image, and
#   nothing it shows is loaded by firmware.
#
# A board whose slot device keeps the "tryboot" record (the Raspberry Pi firmware reads the bay sets)
# states what that firmware reads by itself. These keys are not in this example (it has no slot
# device), and `lemnos-ctl boot-partition` refuses a tryboot board without the required ones by name:
# - `device_tree_names` (required on tryboot): the device tree names the board's firmware loads by
#   default, each with `.dtb`, for example ["bcm2712-rpi-5-b.dtb"]. The bay stores the slot's device tree
#   under each name (copies); no `device_tree=` line names a file. The U-Boot form stores `board.dtb`.
# - `firmware_files` (required on tryboot: `overlay_map.dtb` and `hat_map.dtb`): files the firmware reads
#   from each bay's `overlays/`, copied from `--firmware DIR` like the overlays. Refused on the U-Boot
#   form.
# - `firmware_applied`: overlays the firmware applies by itself (no `dtoverlay=` line loads them); each
#   must be in `firmware_overlays`, and the firmware-layout check applies it to every device tree.
# - `firmware_filters`: the config.txt model section filters the board's firmware matches (for example
#   ["pi5"]), which the firmware-layout check follows.
# - `[boot.eeprom]` (required on a tryboot board whose soc is the Raspberry Pi 5's, allowed on any board
#   of that soc, refused elsewhere): what the board's bootloader EEPROM holds, as read from the board.
#   A description: Lemnos never writes the EEPROM and nothing compares it with the running bootloader.
#   `build` is the bootloader's build date (YYYY-MM-DD); `max_restarts` and `reboot_on_fatal_error` are
#   each the value the EEPROM's configuration holds, or "not set" when it holds none (the bootloader's
#   own default then applies; nothing here assumes it). `lemnos-ctl validate`, `boot-partition`, `bundle` and
#   `data-partition` check the form, and `boot-partition` prints the description with its
#   firmware-layout check, which assumes nothing from it.
#
# [boot] config_lines = ["dtoverlay=test-gpu"]
# [boot] firmware_overlays = ["test-gpu"]
[boot]
bay_kernel_bytes = 11534336      # the kernel's bay
bay_initramfs_bytes = 1048576    # the initramfs's bay
bay_device_tree_bytes = 90112    # the device tree's bay
bay_cmdline_bytes = 4096         # the command line's bay
bay_overlay_bytes = 4096         # the board overlay's bay

# `bus`: the one resource this device sits on. Here an I2C adapter, by its kernel name.
# `[security]`: the board's security switch (docs/slots.md, "The security switch"). The record is the
# switch's truth (a path under /var/lib/lemnos, or in /data/board/slots on a board with slots, or `"boot"` on a slot board: the boot partition's SECURE.REC), `keys` is the
# board's one trust root (the host gives it to the slots, flash and security devices; they name no keys
# of their own), and `orion = true` means Orion ships here and answers before a switch
# goes on. The device below gets these facts as its config; no other device does.
[security]
record = "/var/lib/lemnos/security.rec"
keys = "/etc/lemnos/slot-keys"
orion = false

[[devices]]
id = "power0"
driver = "ina2xx"
bus = "i2c-1"
config = { chip = "ina238", address = 0x40, shunt_ohms = 0.010, max_current_a = 2.0, bus_warn_below_v = 10.8, bus_warn_above_v = 13.5 }

# An I2C bus made from two GPIO lines by the RP1's PIO block. `hz` is optional.
[[devices]]
id = "imu"
driver = "bmi088"
bus = "pio-i2c:sda=8,scl=7,hz=400000"
config = { accel_rate = 200, gyro_rate = 200, fifo = false }

# `disabled`: listed and left alone until someone turns it on.
[[devices]]
id = "mag"
driver = "bmm150"
bus = "i2c-1"
disabled = true

# `uses`: need name to device id. A device built from other devices has no bus.
[[devices]]
id = "orientation"
driver = "orientation"
uses = { accel = "imu", gyro = "imu", mag = "mag" }
config = { sample_rate_hz = 200 }

# `uses` also names a resource for one need, when a driver has more than one.
# A GPIO line is `gpiochipN:LINE`.
[[devices]]
id = "port-power"
driver = "gpio-power-switch"
uses = { line = "gpiochip0:16", fault = "gpiochip0:17" }
config = { default_on = true }

# An SPI device is `spidevBUS.CS`, a PWM channel `pwmchipN:CHANNEL`, a serial port its tty name.
[[devices]]
id = "ring-pixels"
driver = "ws2812"
bus = "spidev0.0"
# Only the devices that use this strip may drive it (the indicator below): a client's `set` or
# `show` here is refused and told to call that device. Left out, anyone may.
callers = "users"
config = { count = 16, wire = "rgb", brightness = 255 }

# The same strip on the RP1 PIO block: a `pio-out` name instead of an SPI device. Needs the PIO
# block's node (and the kernel module, or the stock node).
[[devices]]
id = "ring-pixels-pio"
driver = "ws2812"
bus = "pio-out:gpio=13"
config = { count = 16, wire = "rgb", brightness = 255 }

# `uses` names an `indicator`'s pixels: the indicator shows named states (`receiving`, `failed`, ...)
# on the strip, each drawn with the pattern the board gives it. `brightness` scales every pattern.
# The indicator is the strip's only writer: an application that animates the LEDs sends its frames
# to the indicator (`pixels/1` on this device), never to the strip, and `locate` shows over them.
[[devices]]
id = "status-indicator"
driver = "indicator"
uses = { pixels = "ring-pixels" }
config = { brightness = 128, "state.failed" = "blink #ff0000 period=400" }

# A first-flash target: a flasher's board names its block device here and sets
# `allow_first_flash = true`. A board that is not a flasher leaves it false, and a write is refused.
# `uses` names the indicator that shows the write's states (an optional need).
# A flasher's board file also names, in `proof`, the devices that only its board has (`proof = ["power"]`):
# unless one of them is bound, every write is refused.
[[devices]]
id = "first-flash"
driver = "system-flash"
uses = { indicator = "status-indicator" }
config = { path = "/dev/mmcblk0", allow_first_flash = false, max_dict_mb = 8 }

# `auto_off_after`: this device alone opts in to being turned off after 5 failed binds in a
# row. Every other device is retried forever.
[[devices]]
id = "bench"
driver = "raw-bus"
uses = { i2c = "i2c-1", pwm = "pwmchip0:1" }
auto_off_after = 5

# `owner = "host"`: the operating system's own driver has this hardware. Lemnos reads it and
# changes nothing.
[[devices]]
id = "fan"
driver = "hwmon-fan"
owner = "host"
config = { name = "pwmfan", max_rpm = 3000, warn_below_rpm = 200 }

# The daemon's keep-alive: a hardware watchdog, set to 15 s. The daemon feeds it through its
# start, and after the start only while it is healthy; see docs/daemon.md, "If the daemon dies".
[[devices]]
id = "watchdog"
driver = "hw-watchdog"
keepalive = true
config = { device = "watchdog0", timeout_s = 15 }

# A fan on a PWM channel, driven directly: no kernel fan driver in between. `tach` is optional.
# The duty is 0 to 1000; `min_duty` is the lowest duty the fan turns at. `default_duty` (optional,
# 0 to 1000) is where the fan goes when it is handed back, when its client goes or on `hand_back`;
# left out, it goes to full duty. See drivers.md.
[[devices]]
id = "channel-fan"
driver = "pwm-channel-fan"
uses = { pwm = "pwmchip0:1", tach = "gpiochip0:20" }
config = { frequency_hz = 25000, min_duty = 200, kick_ms = 500, pulses_per_rev = 2, max_rpm = 3000, warn_below_rpm = 200 }

# A USB device by the port it is plugged into, or by vendor and product (`usb:1a2b:3c4d`).
# `[devices.streams.NAME]` gives the device a frame stream of shared memory.
[[devices]]
id = "webcam"
driver = "uvc"
uses = { usb = "usb:1-1.4" }
config = { frame_bytes = 1048576 }

[devices.streams.frames]
buffers = 4                    # how many buffers the stream has
buffer_bytes = 1048576         # the size of each

# This board as a USB device, through the controller `udc:NAME` names. Its `data` stream carries
# jobs: `job_slots` is how many can wait, `job_bytes` the largest one.
[[devices]]
id = "gadget"
driver = "usb-gadget"
uses = { function = "udc:fe980000.usb" }
config = { vendor = 0x1209, product = 0x0001, manufacturer = "Example", product_name = "Example", serial = "0001", interfaces = "function ffs\ninterface 0xff 0 0 example\nendpoint in bulk\nendpoint out bulk\nfunction ncm host=02:00:00:00:00:01 device=02:00:00:00:00:02 ifname=lemnos%d\nfunction acm\n" }

[devices.streams.data]
buffers = 8
buffer_bytes = 69632
job_slots = 16
job_bytes = 18

# A camera: sensor, receiver and ISP are three devices. `link` says what each is wired to.
[[devices]]
id = "cam0-sensor"
driver = "ov9782"
bus = "i2c-10"
link = "cam0-receiver"

# `memory = "dma-buf"`: one dma-buf per buffer, so the block writes straight into the memory the
# consumer reads. `heap` names the dma-heap they come from ("system" when left out).
[[devices]]
id = "cam0-receiver"
driver = "rp1-csi2"
link = "cam0-isp"
config = { device = "1f00110000.csi", embedded_bytes = 256 }

# Six buffers: the consumer declares a hold of 3 (`open_stream_held`), so it keeps 3, one outside
# reader gets the 1 left over, and the producer keeps 2. Readers slower than two frame intervals
# are not cut. See docs/streams.md, "The consumer's declared hold".
[devices.streams.frames]
buffers = 6
buffer_bytes = 2097152
memory = "dma-buf"
heap = "linux,cma"
standby = true                 # capture with nobody attached; a consumer gets the newest frame

# `embedded`: the sensor's embedded data lines, on the same device (a stream of the name the driver
# asks for). One buffer per line, the frame's sequence on it; `embedded_bytes` is a line's length,
# a multiple of 16 from 16 to 65520. Asked for only where the sensor sends embedded lines.
[devices.streams.embedded]
buffers = 4
buffer_bytes = 256
memory = "dma-buf"
heap = "linux,cma"

[[devices]]
id = "cam0-isp"
driver = "pisp-be"
config = { device = "1000880000.pisp_be" }

[devices.streams.config]
buffers = 4
buffer_bytes = 8192

[devices.streams.input]
buffers = 4
buffer_bytes = 2097152
memory = "dma-buf"
heap = "linux,cma"

[devices.streams.output0]
buffers = 4
buffer_bytes = 4194304
memory = "dma-buf"
heap = "linux,cma"

# A receiver whose node writes each frame in two memory planes: one dma-buf per plane.
[[devices]]
id = "cam1-receiver"
driver = "sunxi-vin"
config = { capture = "vin_video0" }

[devices.streams.frames]
buffers = 4
buffer_bytes = 3110400
memory = "dma-buf"
planes = [2073600, 1036800]    # the node's planes, in order: they add up to buffer_bytes

# DMA memory for a block bound to the kernel module: `dma:` and the block's device name.
[[devices]]
id = "capture"
driver = "k230-capture"
uses = { dma = "dma:90009000.isp" }
config = { isp = "/dev/vvcam-isp.0", mipi = "/dev/vvcam-mipi.0" }

[devices.streams.frames]
buffers = 4
buffer_bytes = 4194304

# `[[each]]`: a device for each resource that fits `match`, here each USB camera plugged in that
# no device above names, whatever port it is in. Each is named `camera@` and its port.
[[each]]
id = "camera"
driver = "uvc"
match = "usb:class:0e"
need = "usb"
except = ["usb:1-1.3"]           # never this one
config = { frame_bytes = 1048576 }

[each.streams.frames]
buffers = 4
buffer_bytes = 1048576

# The board's self-test: its members run in the order named. `include_intrusive = false` leaves
# the intrusive tests out of `all`, which runs the rest.
[[devices]]
id = "selftest"
driver = "board-self-test"
config = { members = ["power0", "imu"], include_intrusive = false }

# The security switch: serves system.security/1 and takes its facts from [security] above.
[[devices]]
id = "security"
driver = "system-security"
```


The `ffs` function is the vendor interface a program uses, and its two bulk endpoints can be lent to
one client at a time: the client reads the OUT endpoint and writes the IN endpoint itself, with the
daemon still owning the gadget, its control endpoint and the bus. A function with other than one
bulk OUT and one bulk IN endpoint is not lent (`NOT_SUPPORTED`). See [the wire's Endpoints
section](wire.md#endpoints) for the hand-off, its refusals and what a reconnect or a gadget restart
means for a holder. The Orion bridge offers the pair to the comm core as a link when
`LEMNOS_ORION_LINKS=<gadget device id>=<link name>` is set (see "Serving the link at boot", below).

The gadget's `interfaces` text (`interfaces_file`, a path to a file holding it, is read only by a build with a
filesystem; giving both is refused by name) lists its functions in configfs link order, one per line: `function ffs`
(the FunctionFS link the daemon serves; the default, first, when no line names it), `function ncm
host=MAC device=MAC [ifname=TEMPLATE]` or `function ncm derive [ifname=TEMPLATE]` (a CDC network
function; both MACs unicast and different), and `function acm` (a serial console, `ttyGS0` for the
first). The `interface`, `alternate` and `endpoint` lines describe the FunctionFS function. Each kind
is listed at most once. `host=MAC device=MAC` gives the board's own addresses. `derive` takes both
from the board's identity, so every board of a type gets its own pair (see below).

A board file that gives no `interfaces` setting gets the default composition, the one the managed link is
defined on: the link (FunctionFS, interface 0, class 0xff, interface string `orion-link`), then CDC NCM with
the addresses derived from the board's identity, then one CDC ACM:

```text
function ffs
interface 0xff 0 0 orion-link
endpoint in bulk
endpoint out bulk
function ncm derive ifname=lemnos%d
function acm
```

That text is `DEFAULT_INTERFACES` in `drivers/usb-gadget` and `[composition] default` in
`contracts/usb-link.toml`; a test checks both. A board file that gives `interfaces` deviates from it, and
must keep the link first: its first `interface` line is the vendor-class (0xff) link, interface 0. A text
whose first interface is anything else drops the link or moves it off interface 0, and is refused
(`LinkNotFirst`). A second `function ffs` is refused as a function listed twice. When the SoC map
states `endpoints_in` or `endpoints_out` on a `usb-peripheral` controller, `lemnos-ctl validate`
counts the composition's non-EP0 endpoints (FunctionFS's declared endpoints plus 2 IN / 1 OUT for
NCM and 2 IN / 1 OUT for ACM) against that budget and refuses an over-budget composition by name
instead of dropping functions.

`ifname=TEMPLATE` (optional, once per NCM line) names the network interface the BOARD has: the
gadget function's own netdev (`functions/ncm.usb0/ifname` in configfs), the one an image's address,
DHCP and bridge files name. It is not the interface the host (the PC on the other end of the cable)
sees; the host names that itself. The template is one to 15 bytes of printable ASCII with exactly one `%d`, which the kernel replaces with
the first free number: `lemnos%d` gives `lemnos0`. A fixed name such as `lemnos0`, a template with
two numbers, a `/`, a `:` or a space is refused when the board file is read. The kernel's own rule
is the same (`gether_set_ifname` in `f_ncm`). Without `ifname` the kernel names the interface `usb<N>`,
as it always has. The default composition above gives the board the interface `lemnos0` (the first
gadget's `lemnos%d`); `contracts/usb-link.toml` states it in its `[network]` table, so an image's
files can name it from there. A board file with its own `interfaces` and no `ifname=` gets `usb<N>`
and its image must name that. The name needs Linux 5.12 or later: before it, `ifname` is read-only (3.17 to
5.11) or missing (before 3.17), and the privileged setup fails with `Unsupported` and the reason `this kernel's NCM function can't be given an
interface name`. That is a limit of the kernel, so the gadget is retried under the failure rule with that
reason in the error output; nothing else is set up for it.

Once the gadget is bound the driver reads the name the kernel gave back, and describes it as the
item `ifname` (text), and the `usb.function` contract's method 11, `ifname`, returns the same text. It is absent while the gadget is down, and absent when the gadget has no NCM function.

The gadget also describes whether its bulk pair is lent: the item `pair_lent` (a switch; method 12 of
`usb.function`, an addition after the base shape). It is on from the lend until the holder releases the pair,
goes, or the device is switched off, and says nothing of the bus: a pair stays lent while the gadget is down, and
a gadget can be up with the pair not lent. `lemnos-ctl describe gadget` lists it and `lemnos-ctl read gadget
pair_lent` reads it. It does not say who holds the pair: the driver knows its holder only as a caller number.

### Serving the link at boot

For the USB link to be served when the board starts, an image needs these, and nothing else: the two units
(`lemnosd.service` and `lemnos-orion.service`, or their init scripts); on systemd, the gadget drop-in
`lemnosd.service.d/gadget.conf` (`packaging/README.md`); a `usb-gadget` device in the board file, with the
default composition or an `interfaces` text whose first interface is the link; and one line in
`/etc/lemnos/lemnos-orion.env`, `LEMNOS_ORION_LINKS=<the gadget's device id>=<the link name>`, which is
`LEMNOS_ORION_LINKS=gadget=orion-link` for a gadget called `gadget` on the default composition. The link's name
is the composition's own: the name on its first `interface` line. `lemnos-ctl tree BOARD --bridge-env FILE`
writes a fragment containing only the board-derived settings (`LEMNOS_ORION_LINKS`, `LEMNOS_ORION_FILES` and
`LEMNOS_ORION_STREAMS`), to assemble after `packaging/systemd/lemnos-orion.env.example` when building
`/etc/lemnos/lemnos-orion.env`; a board with no
gadget gets a file holding a comment and no line, and a gadget whose first interface has no name is refused by
device. Without the line the bridge offers nothing and says so once in its log: `no USB link is configured
(LEMNOS_ORION_LINKS is unset): none is offered`. The comm core must know a USB link by the same name, so its
own configuration has a USB link called `orion-link` (or the composition's name); that is Orion's
configuration, and is stated here, not specified or written by Lemnos. The link is a device link
on Orion's side: its far end says hello as a device of the board's comm core. A program that needs
the node's actions and file sinks from the other end of the cable connects to the comm core over tcp
on the NCM function instead (see [the flasher's route](slots.md), "How the PC reaches a flasher's
node"). The QEMU check
`testing/crates/orion-link-check` runs the whole join with the default names.

### The link's identity and its Windows descriptors

Every gadget presents one link: the FunctionFS function, whose first interface (interface 0) is the
vendor link, with the CDC NCM and ACM functions of the setup after it. The link is always in the
function list: `description::functions` adds it when the board file does not name it. So the
descriptors that bind it on Windows are not a board option; the backend writes them for every gadget
it builds, and the same code builds the daemon's gadget, the QEMU harness's and any other.

- **Link GUID.** `{CF13388F-BE34-4A1E-94C2-9AAFEF9A04E9}` is the Lemnos link GUID, the device
  interface GUID the link registers. It is the constant `usb_descriptors::ms_os::LINK_GUID`, the same
  on every product, and it does not change.
- **Microsoft OS 1.0 descriptors.** The kernel sends string 0xEE (`MSFT100`, vendor code `0x51`) and,
  for the device, the extended compatible ID with `WINUSB` for interface 0 and `WINNCM` for the NCM
  control interface. For interface 0 it sends the extended property `DeviceInterfaceGUID` (REG_SZ)
  with the link GUID. The kernel can send only these: MS OS 2.0 and its BOS descriptor are not emitted
  by Linux 7.3, and a REG_MULTI_SZ property (the plural `DeviceInterfaceGUIDs`) has no wire encoding
  in the composite core. Windows applies WinUSB to the link interface only, not to the device, so the
  network and serial functions keep their own drivers.
- **Release (`bcdDevice`).** Windows keeps OS-descriptor state per vendor, product and release, so a
  device that changes its descriptors under the same release keeps the old answer. The release is
  therefore tied to the link: `drivers/usb-gadget/src/revision.rs` lists each release with the
  fingerprint of the link it presented, and the default release is the last entry. A test fails when
  the link changes without a new entry with a higher release. A board that sets `release` keeps its
  own number; a product that does so takes the same care.
- **Composite class.** The default class triple is 0xEF, 0x02, 0x01 (interface association
  descriptors). With class 0 the device has no class, and Windows binds each function of a composite
  only through that triple.
- **Vendor and product.** A board file without `vendor` or `product` gets `LINK_VENDOR` and
  `LINK_PRODUCT` in `drivers/usb-gadget/src/lib.rs`. Both are placeholders: 0x1d6b is the Linux
  Foundation's id, and 0x0104 is its "Multifunction Composite Gadget" entry, which every composite
  gadget built on the Linux framework uses too. Windows keys its OS-descriptor cache, and any INF or
  udev rule, on these numbers, so a product must choose its own pair once, before any image leaves the
  bench. Its choices are a vendor id it owns or a product id from an open allocation (pid.codes assigns
  PIDs only under an open-source licence, and its VID 0x1209 has PID 0x0001 listed as a test id).

Untested on Windows and macOS. The host test to run on real machines, and what it checks per
function, is [the R1h board-run record](../testing/board-runs/R1h.md). The Linux side is checked by
the QEMU harness, which requests the descriptors the way Windows does and compares the bytes.

### The managed identity: reservation, layout, builders and the byte stream

- **Reservation.** The managed identity is vendor 0x1d6b, product 0x0104, with `bcdDevice` reserved
  to 0x0100 through 0x0aff. The release it presents now is 0x0200, and it only ever rises. Another
  team's bring-up images use 0x1d6b:0103 with `bcdDevice` from 0x0b00. The numbers, the reservation
  and the link's identity are in `contracts/usb-link.toml` (`version = 3`). The tests of
  `drivers/usb-gadget` read that file and fail if the code's constants differ from it, and a reader
  refuses an unknown version or key. Other teams' tests and device data read the file rather than
  copying the numbers. The vendor and product numbers stay PLACEHOLDERS until the user settles a
  product id; that choice moves the managed range with it.
- **Interface layout.** The link is the first function of the composite, so its interface is
  interface 0, whatever order the board file lists the functions in
  (`description::functions` always puts `function ffs` first). The NCM and ACM functions follow it.
  The link is its own function: no interface association covers it, and a test checks that no
  descriptor of the link is an association (type 11). The Microsoft OS 1.0 compatible ID section
  names interface 0 (`bFirstInterfaceNumber` 0), and the extended property `DeviceInterfaceGUID` is
  requested for interface 0 (`wValue` 0, `wIndex` 5), which is how the host finds the link child.
- **Who builds a gadget.** A gadget of ours is built through the daemon only: `lemnosd`'s root
  phase (`service/lemnosd/src/gadget.rs`) calls `lemnos_linux::gadget::prepare`, so every gadget
  the daemon makes emits the same descriptors. Flasher and recovery images build theirs the same
  way, through the daemon. In this repository the daemon is the only builder; the flasher and
  recovery images are not in it and were not checked here. A gadget built by hand, outside the
  daemon, must not present the managed identity, because a Windows cache keyed on its numbers would
  then hold descriptors the hand-built gadget does not match.
- **The byte stream.** The peer's team states (not verified by us) that what travels on the link is
  their byte stream: COBS-encoded frames ending in 0x00, with a signed handshake, and that USB packet
  boundaries, short packets and zero-length packets carry no meaning. This driver never generates a
  zero-length packet: the FunctionFS endpoints are opened without `FUNCTIONFS_ENDPOINT_ENABLE_ZLP`
  (the kernel default is off, `f_fs.c` `zlp_enabled`), and a send of no bytes completes without a
  transfer (`drivers/usb-gadget/src/serve.rs`, `send`). A zero-length packet from the host is
  received as an empty read. Nothing here depends on one.
- **The lent endpoints after END.** Once END hangs up, the holder's copies of the endpoints go away
  within the completion of one in-flight read: the codes the gadget documents for a dead function
  (`EIDRM` and `ESRCH`, mapped to `Unavailable`) make that read return; that the read does return
  is to be tested on a board, not verified here. A remount or re-describe
  that still sees the endpoints busy for longer than that is a finding to report, not an expected
  state.

### Identity-derived addresses and the USB serial

The gadget names the identity device whose serial is the board's serial, and the daemon reads that
serial from the source the identity device names (`docs/identity.md`). The daemon reads it once at start,
for its health note, and the privileged helper reads the same source again at every setup, so a serial that is not
readable yet (an nvmem cell that probes late) makes the gadget retry, not stay refused:

```toml
[[devices]]
id = "identity"
driver = "system-identity"
[devices.config]
serial = "device-tree"

[[devices]]
id = "gadget"
driver = "usb-gadget"
uses = { function = "udc:fe800000.usb" }
config = { vendor = 0x1209, product = 0x0001, identity = "identity", interfaces = "function ffs\ninterface 0xff 0 0 pipe\nendpoint in bulk\nendpoint out bulk\nfunction ncm derive\nfunction acm\n" }
```

- `identity` (optional) names the `system-identity` device. Without it, or with a serial that cannot
  be read, the gadget has no board serial. A gadget that derives its NCM addresses (`function ncm
  derive`, which the default composition has) and names no `identity` device is refused by
  `lemnos-ctl validate` by name: the file cannot start its gadget. A board file that names a device that is not there, or
  one that is not a `system-identity` device, is refused: `lemnos-ctl validate` refuses the board, and
  the daemon starts without the gadget, which shows failed with the reason. The board file may not set
  `board_serial` or `board_serial_error` itself: the daemon writes them.
- `serial` (optional string) is the USB serial string the host shows. It defaults to the board
  serial. With neither, the device has no serial string and its health is `Ok`: no serial source is a
  normal state, not a fault. Nothing is invented.
- `function ncm derive` needs the board serial. Without one, the gadget does not set up. A serial that
  cannot be read yet is retried under the failure rule (the gadget's state reads `the board serial the
  gadget's addresses come from is not readable yet: retrying`, with the helper's reason on the daemon's
  error output) until the source can be read, with no restart; a board that names no identity is refused
  by name. There is no fixed fallback address.

The rule. The input is the ASCII bytes of `<family>:<serial>`: `<family>` is the board file's
`[board] id`, `<serial>` is the normalised serial (lowercase hex, 8 to 32 digits, leading zeros
kept). The digest is SHA-256 of the 15 bytes `lemnos-usb-ncm\0` followed by that input. Take the
first 6 bytes and set the first to `(b0 & 0xfc) | 0x02`: unicast, locally administered. The host's
address is those 6 bytes with the lowest bit of the last octet cleared; the device's is the same
with that bit set.

Vectors, to check another implementation against. They are computed with `hashlib`, and the digest
prefixes match `printf 'lemnos-usb-ncm\0%s' 'alpha:00000001' | sha256sum`:

| `[board] id` | serial | host MAC | device MAC |
|---|---|---|---|
| `lemnos-test` | `0123456789abcdef` | `aa:22:75:11:2a:72` | `aa:22:75:11:2a:73` |
| `alpha` | `00000001` | `b2:b5:ba:4c:1e:30` | `b2:b5:ba:4c:1e:31` |

The two addresses differ only in the last bit, and the derived pair is the same wherever it is worked out,
because every reader reads the same settings and the same source.

The gadget's configfs tree and FunctionFS mount are made by the privileged helper, which the daemon's
root phase forks and which keeps root after the drop to user `lemnos` (see [the privileged helper](daemon.md#privileged-helper)).
The daemon then asks the helper to bind the gadget, and serves ep0 itself. A gadget whose controller is not
there yet is retried, not refused.

The gadget's driver retries a failed enable, and a controller's let-go, on its own backoff: the first wait,
doubled after each failure in a row, held to the cap. The gadget stays up for the cap to start again from the
first wait. Two keys of the gadget's `config` set it; each is a whole number of milliseconds:

| Key | Default | Range | Meaning |
|---|---|---|---|
| `retry_first_ms` | 1000 | 1 to the cap | The wait before the first retry. It doubles with each failure in a row |
| `retry_cap_ms` | 8000 | 1 to 8000 | The longest wait, and how long the gadget must stay up before its wait starts again from the first |

Retrying never stops, so neither key has a value that means off. A value out of its range is refused by key,
never clamped: `lemnos-ctl validate` and the daemon say `setting "retry_cap_ms" must be from 1 to 8000: the
failure rule caps the wait at 8 s, and retrying never stops, so 0 does not turn it off`, `setting
"retry_first_ms" must be at least 1: ...`, or `setting "retry_first_ms" must be at most retry_cap_ms (8000 when
retry_cap_ms is not set)`. They are the gadget's own and do not follow `[host] retry_first_ms` and
`retry_cap_ms`, which time the host's binds.

The simulated board accepts it. Devices whose buses it does not have are listed as retrying:

```sh
export LEMNOSD_SOCKET="${TMPDIR:-/tmp}/lemnosd.sock"
lemnosd --sim --board docs/examples/full-board.toml &
```

```sh
lemnos-ctl list
lemnos-ctl chain cam0-sensor
kill %1
wait
```

## Other boards in the repository

- `testing/boards/guest.toml`: a machine whose operating system drives its own hardware. Every
  device is `owner = "host"`.
- `testing/bench/board.toml`: the reference board's bench, used by the measurements in
  [Testing](testing.md).

## The kernel module's configuration

`lemnos-ctl tree BOARD` writes the module's configuration in two forms, from the same data.
`--modprobe FILE` is a modprobe.d fragment (`options lemnos`, and a `blacklist` for each stock
driver the module takes over) for a loadable `lemnos.ko`. `--cmdline FILE` is the same parameters
as one line of `lemnos.<name>=<value>` words, for a module built into the kernel, which takes
them from the kernel command line and has no modprobe. The `blacklist` has no command-line form.
See [kernel-config.md](kernel-config.md#parameters-from-the-command-line) for the length limit.

## The daemon's device permissions

The daemon drops to user `lemnos` after its root phase, so each node it opens must give that group
read and write. `lemnos-ctl tree BOARD --udev FILE` writes the udev rules for the board's own list:
`/dev/lemnos` and `/dev/lemnos-*` (the module's nodes), and each dma-heap the board uses
(`/dev/dma_heap/<name>`, from `[host] dma_heaps` and the dma-buf streams). Install it as
`/usr/lib/udev/rules.d/71-lemnos-board.rules`, beside `70-lemnos.rules`. The daemon checks, after its
drop, each of those nodes that exists. One the group cannot read and write is a line on the error output,
naming it (`/dev/dma_heap/linux,cma: not readable/writable by group lemnos: install the generated udev
fragment`); the devices that open it fail at their bind with their own reason, and the daemon starts. The unit (`packaging/systemd/lemnosd.service`) has no `DeviceAllow=` or `DevicePolicy=`,
so systemd filters no device and the unit names no heap.

`lemnos-ctl tree BOARD --mdev FILE` writes the same permissions for a BusyBox image, as `/etc/mdev.conf`
lines, one per node, in BusyBox's env-match form: `SUBSYSTEM=^misc$;^lemnos$ root:lemnos 0660`, where
`SUBSYSTEM=^misc$;` is the udev `SUBSYSTEM=="misc"` condition and `^lemnos$` is the node's path under
`/dev` (`^dma_heap/linux,cma$` for a heap). Both outputs come from one list of facts in
`service/devtree/src/permissions.rs`, and the tests parse both back and compare them, subsystem included,
for every board file in the repository (`service/devtree/tests/permissions_agree.rs`).

The lines are run by BusyBox 1.37.0 and 1.38.0 in the gate (`testing/mdev/check.sh`): both mdevs are built
from their release tarballs, sha256 pinned in `testing/mdev/build-busybox.sh`, and each runs against the
generated file for every board with a SoC, in a namespace with a fake sysfs. Each node's owner, group and
mode is checked against the udev rule for the same device, and a decoy device in another subsystem must be
left alone. The check reports the one way the heap rule fails: a uevent without `DEVNAME`. mdev matches the
device's `DEVNAME` (the kernel writes `dma_heap/<name>` for a heap; this machine's
`/sys/dev/char/250:0/uevent` says so), and without it falls back to the basename, which the path rule does
not match. The packaged kinds (serial ports, buses, cameras, usbfs, the watchdog) are not generated from
the board file: they are in `packaging/udev/70-lemnos.rules` and `packaging/init/mdev.conf.fragment`, kept
by hand in both forms; they match by name, as before.

## The self-test of a board

`board-self-test` serves [`self-test/1`](drivers.md#self-tests) for the board. It runs the tests that
its members serve and knows no kind of hardware: a member is any device whose driver serves
`self-test/1`.

### The reference board's entry

This is the entry on the reference board, [`testing/boards/reference.toml`](../testing/boards/reference.toml),
verbatim:

```toml
# The board's self-test: the members that serve `self-test/1`, in the order they run. `watchdog`
# answers its timeout, `mag` reads its chip ID and `power` reads its bus voltage (skipped until a
# `self_test_bus_min_mv`/`self_test_bus_max_mv` range is given to `power`). The intrusive tests stay
# out of `all` unless `include_intrusive = true`.
[[devices]]
id = "selftest"
driver = "board-self-test"
config = { members = ["watchdog", "mag", "power"], include_intrusive = false }
```

The reference board's own test (`service/lemnosd/tests/reference_self_test.rs`) binds this entry: a
member the board lacks refuses the bind, so the entry is checked by the daemon's own build.

### Keys

| Key | Type | Default | Meaning |
|---|---|---|---|
| `members` | a list of device ids, or the string `"all"` | none (required) | The members, in the order they run. `"all"` takes every device whose driver serves `self-test/1`, in board order. At most 16 |
| `include_intrusive` | bool | `false` | Whether `all` runs the members' intrusive tests too (a test that changes the device's output while it runs) |

A name in `members` that the board does not have, or a device whose driver serves no `self-test/1`,
refuses the bind: the device does not start, and its state says why. A member that is not running is
not an error: its tests are skipped as `ABSENT`, so the board starts with no member running.

### Test names and what runs

The board lists each member's tests as `member:test`, in member order, then `all`. A name is stable for
a driver version.

- `member:test` runs that one test on that member.
- `all` runs every member's test in member order. Intrusive tests are left out unless
  `include_intrusive = true`. An operator test (one that needs a person to watch the device) is skipped
  as `NEEDS_OPERATOR` until it is run with `confirmed = true`.

On the reference board the tests are:

| Name | Test | Intrusive | Needs |
|---|---|---|---|
| `watchdog:answers` | the device's timeout reads back | no | nothing |
| `mag:identity` | the chip ID reads `0x32` | no | nothing |
| `power:bus_voltage` | the bus voltage is inside the board's range | no | `self_test_bus_min_mv` and `self_test_bus_max_mv` in `power`'s config; without them the test is skipped as `NOT_CONFIGURED` |

The reference board's entry gives no range for `power`, so `power:bus_voltage` is `skipped` until the
board's rail range is written into `power`'s `config` (a board fact, not in this file).

### A board without some member

The board writes only the members it has. A board with no magnetometer writes
`members = ["watchdog", "power"]`; a board whose watchdog is not a `self-test/1` device writes the
members that remain. A board with no member that serves `self-test/1` omits the device entirely.

### Cross-member checks and operator tests

Neither is on the reference board yet. A cross-member check (set an actuator, read an observer, expect
the observer to move) is designed in the self-test brief, and its board-file keys are not built. The
operator tests of the fan (`spin`, on a fan with a tachometer) and the indicator (`lamp`) are served by
drivers that the reference board does not use.

### Over Orion

The board is the device `selftest`, so its resource is `lemnos.selftest`. From an Orion client the calls
are actions on that resource, named `lemnos.selftest.call`, addressed to the resource
(`Target::Resource("lemnos.selftest")`; addressed to the node they are refused "not found"), with the method
and its arguments as the text of the action (`service/orion/tests/orion_bridge.rs` runs these):

| Args | What it does | Reply |
|---|---|---|
| `tests` | lists the tests | the list: a count, then one record per test (binary, not text) |
| `run NAME CONFIRMED`, for example `run mag:identity false` | starts the test as a long job | progress as `done of total` in steps; the end is one 373-byte result record (binary) |
| `last` | the last result of each test that has one | a count, then each test's name and its record (binary) |

A long job can be cancelled from the client, which cancels the member's job it is waiting on.
