# Packaging

How lemnosd and the Orion bridge run on a board: a systemd unit or a BusyBox init script, one privilege
path for both, the device-node rules, and the settings files. This directory ships the files; an OS's
image build installs them where `files.txt` says. Nothing here names a board or an OS.
`scripts/check-packaging.sh` checks every file, and the gate runs it. It installs nothing, enables
nothing, and starts nothing.

**Which source an image carries.** Set `LEMNOS_SOURCE_REV` to the locked commit and `LEMNOS_REQUIRE_SOURCE_REV=1`
when building the programs; `lemnosd --version` and `lemnos-ctl --version` then print that commit. See
[the source revision](../docs/building.md#the-source-revision).

**What an image installs is listed in [`files.txt`](files.txt)**, one line per file under this directory:
its source, the path it installs to, its mode, and when (`always`, `systemd`, `busybox`, `udev`, `orion`,
`gadget`, `kmod`, `uboot`, `ubi`, `soc`), or `never` for the documents and the lists themselves. A packager reads that
list and nothing else for the files. The programs are in [`shipped.txt`](shipped.txt). The gate's
`scripts/check-packaging-files.py` fails when a file under this directory is not listed, when a listed file is
missing, or when a condition is not in the vocabulary, so the list cannot fall behind the files. The SoC maps under `socs/` are listed there too, under `soc`: for each board file on an
image, the map its `[board] soc` names must be at `/usr/share/lemnos/socs/<soc>.toml`, where lemnosd reads it to check
the live device tree. Lemnos's own package installs every map; an image may keep only the ones its board files name.

One file a packager installs is generated rather than copied from here: `lemnos-ctl tree BOARD --udev FILE` writes the
board's own device-node rules, for `/usr/lib/udev/rules.d/71-lemnos-board.rules`, beside `70-lemnos.rules`.
It is not in `files.txt`, because it depends on the board, and it is produced by the tree command, not copied
from here (see [docs/boards.md](../docs/boards.md#the-daemons-device-permissions)).

The mdev counterpart is generated the same way: `lemnos-ctl tree BOARD --mdev FILE` writes the
board's own lines, appended to `/etc/mdev.conf` after `init/mdev.conf.fragment` (the packaged kinds,
which stay in that file). Its lines are run against BusyBox 1.37.0 and 1.38.0 in the gate, which is the
version range they are known to work with. It is not in `files.txt`, for the same reason as the udev file.
See [docs/boards.md](../docs/boards.md#the-daemons-device-permissions).

The OS supplies what is not here: the `lemnosd` and `lemnos-orion` binaries at `/usr/bin`, the board file
at `/etc/lemnos/board.toml` (see [docs/boards.md](../docs/boards.md)), and the Orion node's group name
for `lemnos-orion`. The daemon's unit and script refuse to start without the board file.

## One privilege path

Both init systems start `lemnosd` the same way, and it drops its own privileges. There is no file
capability, no `setcap`, and no `User=` or `AmbientCapabilities=` in the units: a binary needs no xattr,
so a read-only or verity-protected root filesystem works.

`lemnosd --board /etc/lemnos/board.toml --user lemnos --group lemnos` (the unit and the script pass
these; `LEMNOSD_USER` and `LEMNOSD_GROUP` do the same from the environment, and a flag wins) runs as
follows:

1. **The root phase**, while the process is root. The privileged start runs every step of
   `STEPS` in `service/lemnosd/src/privilege.rs`, in order, with the board file. The first step is built
   in: it makes the socket's directory, owned by `lemnos`, mode 0750. A step that fails stops the daemon.
2. **The drop**, in `lemnos_linux_sys::privilege::drop_to`: the bounding set loses every capability the
   daemon does not keep; inheritable and ambient are cleared; `PR_SET_KEEPCAPS` keeps the permitted set
   across the change of ids; the supplementary groups, the group id and the user id are set; then the
   effective and permitted sets are exactly the kept capabilities (`CAP_SYS_RAWIO` today), and
   `no_new_privs` is set.
3. **The verification**, `privilege::verify`: the real and effective ids, the groups, both capability
   sets, the inheritable and ambient sets, the bounding set outside the kept capabilities, and
   `no_new_privs` must be what was asked. Any difference is printed and the daemon refuses to run.

Started as a user that is not root, the daemon runs as it is, with no drop, and says which capabilities it
lacks (`CAP_SYS_RAWIO`: a block's registers mapped through `/dev/lemnos` are refused). Started as root with
no `--user`, it runs as root and says so.

**The privileged-start hook, for board-file-driven setup.** It is `STEPS` in
`service/lemnosd/src/privilege.rs`, a list of `Step { name, run }`. `run` is `fn(&Context) -> io::Result<()>`,
and the `Context` holds `board: &BoardFile`, `socket: &Path`, `uid` and `gid` (the ids the daemon will run as,
so a step can `chown` what it creates). A step runs as root, before the drop, and a failure is an error
that names the step. The USB gadgets are not a step: the root phase forks a small root parent and the
gadget helper under it (`service/lemnosd/src/supervisor.rs`, `helper.rs`, `gadget::spawn`). The parent
(`lemnosd-gsuper` in `ps`) forks the helper again, after 1, 2, 4 and 8 s at most, whenever it dies. The helper
(`lemnosd-gadget`) keeps uid 0 and `CAP_SYS_ADMIN` after the drop, reads the board serial from the source the
board file names, makes each gadget's configfs tree and FunctionFS mount (or adopts the identical tree that is
there), and binds and unbinds each `UDC` on the daemon's request, by index, for that daemon only. A gadget that
cannot be made yet is retried by its driver, not refused. The parent keeps `CAP_SYS_ADMIN` and `CAP_SETPCAP`
(the helper drops `CAP_SETPCAP` at start: it clears the helper's bounding set at every fork; the parent
holds no `CAP_SETGID` or `CAP_SETUID` once started, see `docs/daemon.md`); each runs under its own seccomp
allowlist (`docs/daemon.md`, "Privileged helper"). Do not
add an `ExecStartPre=+` for it: that would be a second privileged path.
The gadget's four unit settings are in an optional drop-in, `packaging/systemd/lemnosd.service.d/gadget.conf`,
not in the base unit. Install it as `/etc/systemd/system/lemnosd.service.d/gadget.conf` on a board whose
board file has a `usb-gadget` device, and only then (its `when` in `files.txt` is `gadget`). The board file is the
source: a `[[devices]]` table with `driver = "usb-gadget"` (see [docs/boards.md](../docs/boards.md)). `lemnos-ctl tree`
does not write this drop-in, and does not say whether a board has a gadget. Its settings: `CAP_SYS_ADMIN` in
`CapabilityBoundingSet` (the gadget helper's mount and unmount need it: the helper keeps it after the drop,
the daemon keeps none of it; the parent's `CAP_SETPCAP` is in the base unit's
set already), `mount umount2` in `SystemCallFilter` (not in `@system-service`; the helper and its parent
inherit the filter, and narrow it with their own seccomp allowlists), and `ReadWritePaths=-/sys/kernel/config/usb_gadget`, which keeps the tree writable
under `ProtectKernelTunables`, and `AF_INET6` in `RestrictAddressFamilies`, for the stall watch's probe (one
datagram to `ff02::1` port 9 out of the gadget's network interface every 5 s while configured; without it the
watch falls back to the weaker sign, packets received with none sent). The `CapabilityBoundingSet` and `SystemCallFilter` values did not change in
V1g: the helper and its parent use what the base unit and the drop-in already give, and nothing else: an
image installs no new file. A board with no BusyBox `S50lemnosd` change needs none either: the script starts
`lemnosd` as root with `--user`, and the parent and helper are its children. The QEMU check (`testing/crates/gadget-check`)
runs the daemon's privileged start and reads the capability sets after it. The sandbox itself has not run
on a board (`testing/board-runs/R1d.md`).

A `tcp:` health source has its own optional drop-in, `packaging/systemd/lemnosd.service.d/health-tcp.conf`.
Install it as `/etc/systemd/system/lemnosd.service.d/health-tcp.conf` on a board whose board file names a
`tcp:<address>:<port>` source in the `system-slots` device's `health` list, and only then (its `when` in
`files.txt` is `health-tcp`). Its one setting, `RestrictAddressFamilies=AF_INET AF_INET6`, is added to the
base unit's two families: the source is a TCP connect the daemon makes to a port on the board at each look
of a trial, and without the families the socket is refused, the source is never good and every trial falls
back at its deadline. The daemon listens on nothing. A BusyBox image has no such limit and installs nothing.
The drop-in under systemd has not run on a board (`testing/board-runs/HEALTH-TCP.md`).

An nt4-imu device has its own optional drop-in, `packaging/systemd/lemnosd.service.d/nt4.conf`. Install it
as `/etc/systemd/system/lemnosd.service.d/nt4.conf` on a board whose board file has a device with
`driver = "nt4-imu"`, and only then (its `when` in `files.txt` is `nt4`). Its one setting,
`RestrictAddressFamilies=AF_INET AF_INET6`, is added to the base unit's two families: the driver is a TCP
connection from the daemon to an NT4 server on the board, and without the families the socket is refused and
the device is never bound. The daemon listens on nothing. A BusyBox image has no such limit and installs
nothing. The drop-in under systemd has not run on a board (`testing/board-runs/NT4-IMU.md`).

A board with slots has its own optional drop-in, `packaging/systemd/lemnosd.service.d/slots.conf`. Install
it as `/etc/systemd/system/lemnosd.service.d/slots.conf` on a board whose board file has a `system-slots`
device, and only then (its `when` in `files.txt` is `slots`). Its one setting,
`ReadWritePaths=-/data/board/slots -/data/slots`, makes the slot driver's state and image dirs (under its
`data`, default `/data`) the writable pieces of the read-only filesystem. Both are optional (`-`): where
slot-init made neither dir (another system's boot records, or another layout version's), systemd leaves
them out and lemnosd still starts; a required missing dir would fail the unit's namespace setup and reset
the board in a loop. Who owns them is slot-init's to
set, not the daemon's: before it starts lemnosd, slot-init (root, in the initramfs) gives both dirs to the
daemon's user and group, read from the new root's `passwd` and `group`, and only when the boot records are
this system's. It changes the dirs alone, never what they hold, never through a link, and nothing when they
are the user's already. On a board whose records are another system's it gives nothing, and the driver
writes nothing there (`docs/slots.md`, "Route A"). A board file with another `data` must change the paths to
match. `scripts/check-packaging-files.py` fails by the board's name when a board file in `testing/boards/`
has a `system-slots` device whose dirs the drop-in does not grant. Without the drop-in, or with the dirs
still root's, the driver's health says `state-unwritable` and no slot is installed, switched or confirmed.

A hwmon fan needs no unit change either. Before the drop, lemnosd's `hwmon fans` step (`lemnos_driver_hwmon_fan::grant_before_drop`,
the fan's directory found as the driver finds it: `hwmon` or `name` under `sys_root`) gives the fan's `pwm1` to root:`lemnos`, mode 0660,
and `pwm1_enable` the same when the kernel has it. A fan whose directory has no `pwm1` yet is refused by name; the daemon keeps running.
Untested on board (`testing/board-runs/UNIT-GRANTS.md`).

A board with a PWM channel needs no unit change. The daemon stays `lemnos` under the base unit, unchanged: its
`ExecStart`, bounding set, capabilities and `ProtectKernelTunables=yes` are as shipped. The PWM channels are granted by
the root phase instead. Before the drop, lemnosd's `pwm channels` step (`service/lemnosd/src/privilege.rs`,
`pwm::grant` in `backends/linux/src/pwm.rs`) takes each channel the non-refused devices name: it exports the channel if
the kernel has not, waits a bounded time for `pwmM`, then gives `period`, `duty_cycle`, `polarity` and `enable` to
root:`lemnos`, mode 0660. `export` and `unexport` stay root's, so the daemon never exports or unexports, and a channel
stays exported for the boot. A channel or chip that cannot be granted refuses its device by name in the state; the
daemon keeps running and the others start. The write that follows is limited by the kernel's permission check on those
four attributes: the daemon has no `CAP_DAC_OVERRIDE`.

Why no `ReadWritePaths=`: the first design added `ReadWritePaths=-/sys/devices/platform`, on the source reading that
`ProtectKernelTunables=yes` makes `/sys` read-only. A real systemd 259.10 unit in a QEMU guest (`testing/board-runs/PWM-SYSFS-UNIT.md`)
mounted `/sys` **rw** with the base unit alone, and the granted write succeeded without any drop-in. The cause is in the
source: the apivfs `/sys MOUNT_BIND_SYSFS` entry wins the duplicate merge and is skipped when `/sys` is already a mount
point, so it is never made read-only (`src/core/namespace.c`: `apivfs_table` line 146, `drop_duplicates` 1047,
`mount_bind_sysfs` 1433, `MOUNT_SKIPPED` 2403, `make_read_only` 2147). systemd 258 has the same code.

The boot partition is reached another way: its node stays root's (group `disk` on a board), and the
daemon's root phase opens it before the drop. It opens it read-only first and reads whose records are on
it; only when they are this system's does it open it read-write and keep that descriptor for the driver.
Another system's or unreadable records leave a read-only descriptor at most. Descriptors are close-on-exec
and are opened after the gadget helper is forked, so no child holds one. The drivers that use it
(`system-slots` with `record = "tryboot"`, `system-security` with `record = "boot"`) say
`record-unreachable` in health when it can't be opened for writing. No unit setting is involved.

A board file with a `[security]` table takes `packaging/systemd/lemnosd.service.d/security.conf`
(`when`: `security`), installed as `/etc/systemd/system/lemnosd.service.d/security.conf`. Its setting,
`ReadWritePaths=-/var/lib/lemnos /run/board`, lets the security switch write its record (`[security] record`,
a file under `/var/lib/lemnos`) and re-render the view in `/run/board`. Both are made before lemnosd starts
by the generated unit `lemnos-board-security.service` (`lemnos-ctl tree --security-unit`), which runs as the
daemon's user: `/run/board` is its `RuntimeDirectory` (mode 0775) and the record's directory its
`StateDirectory` (mode 0750), so the daemon chowns neither. Where `/var` does not outlive a restart, a board
with slots puts the record in `/data/board/slots`, which `slots.conf` grants. A record anywhere else is refused by
name by the generator and by `scripts/check-packaging-files.py`. When the record can't be written, the
change is refused with `missing: the record was not written: <error>`; a view that can't be rendered is
`view pending: <dir>: <error>` in the device's state, and is rendered again before each change and read.

**The grants.** [`systemd/grants.toml`](systemd/grants.toml) is the table of what the unit and the udev rules grant:
each device node, directory, capability, syscall group and address family, the driver that reaches it, and the
line of the unit, drop-in or rule that grants it. `scripts/check-unit-grants.py` (the gate runs it) fails when a
crate the daemon links reaches a path no row covers, when a row no crate needs stays in the table, and when the
packaged files make a grant no row names. A grant the image adds (a vendor node) or the board's generated fragment
is a row too, with its reason, and the gate lists it without checking it. A new device node the daemon opens is a
udev line and a row in the same change.

**The exposure limit.** `scripts/check-packaging.sh` reads each unit's score from `systemd-analyze security`.
The base units stay at 2.5 with nothing added. Each fragment is checked on top of the base unit, and
may add exactly its items in the script's `additions` list, each at the score it has:

| Fragment | Addition | Score | Why |
|---|---|---|---|
| `gadget.conf` | `CapabilityBoundingSet=~CAP_SYS_ADMIN` | 0.3 | the root phase's FunctionFS mount needs it; dropped after the root phase |
| `gadget.conf` | `SystemCallFilter=~@mount` | 0.2 | the mount and its unmount; without the capability they fail with `EPERM` |
| `health-tcp.conf` | `RestrictAddressFamilies=~AF_(INET\|INET6)` | 0.3 | a `tcp:` health source's connect to a port on the board |
| `nt4.conf` | `RestrictAddressFamilies=~AF_(INET\|INET6)` | 0.3 | an nt4-imu device's connection to an NT4 server on the board |

The check fails if a fragment's combined score is above 2.5 plus its listed scores, if a listed addition is
not in its unit (remove it from the list), if a listed score is not what the unit gives, or if a unit
has another unit's addition (a base unit has none). Other exposure is not allowed. Candidate hardenings that are not in the unit are in
`testing/board-runs/R1d.md`.

The bridge uses the same drop, from its environment: `LEMNOS_ORION_USER`, `LEMNOS_ORION_GROUP` and
`LEMNOS_ORION_GROUPS` (`service/orion/src/privilege.rs`). It keeps no capability.

**The USB link needs one line in the bridge's environment.** The bridge offers the gadget's bulk
endpoints to the comm core only when `lemnos-orion.env` has `LEMNOS_ORION_LINKS=<gadget device id>=<link
name>` (`gadget=orion-link` on the default composition); `lemnos-orion.env.example` has it commented, and an
image that serves the link must set it. `lemnos-ctl tree BOARD --bridge-env FILE` writes the line from the board
file, so an image cannot forget it or mistype the link's name; a board with no gadget gets a file with only a
comment. Without it the bridge logs `no USB link is configured (LEMNOS_ORION_LINKS is unset): none is
offered`, once. Everything the image needs for the link at boot is listed in
[docs/boards.md](../docs/boards.md), "Serving the link at boot".

## The daemon under systemd

`lemnosd.service` runs `lemnosd --board /etc/lemnos/board.toml --user lemnos --group lemnos` as root
until the drop, with `Type=notify`, `Restart=always` and a delay of 100 ms that grows to 1 s at the sixth restart. It has no
`StartLimit`, and no `WatchdogSec=` (see "The hardware watchdog").

The hardening that still applies to a daemon that starts as root: `NoNewPrivileges`, `ProtectSystem=strict`
(the root phase writes only its runtime directory, which the unit makes; the drop-ins above add the
slots and security paths), `ProtectHome`, `PrivateTmp`,
`ProtectKernelTunables`, `ProtectKernelModules`, `ProtectKernelLogs`, `ProtectControlGroups`,
`ProtectHostname`, `ProtectClock`, `ProtectProc=invisible`, `LockPersonality`, `MemoryDenyWriteExecute`,
`RestrictRealtime`, `RestrictSUIDSGID`, `RestrictNamespaces`, `SystemCallArchitectures`, and
`RestrictAddressFamilies=AF_UNIX AF_NETLINK`. Two are changed on purpose:

- `CapabilityBoundingSet=` is the five capabilities the root phase needs (`CAP_CHOWN`, `CAP_SETGID`,
  `CAP_SETUID`, `CAP_SETPCAP`, `CAP_SYS_RAWIO`). The daemon removes all but `CAP_SYS_RAWIO` itself after the
  drop, so this list only bounds the root phase. A root-phase step that needs another capability adds it
  here.
- `SystemCallFilter=@system-service @setuid @chown prctl`: `@system-service` lacks the id changes, the
  owner change and `prctl`, which the root phase uses. `capget` and `capset` are already in it.

What no longer applies, and why:

- `User=`, `Group=` and `AmbientCapabilities=` are gone. The daemon's own drop replaces them, and it clears
  the ambient set itself. The daemon keeps `CAP_SYS_RAWIO` by its own `capset`.
- The owner of `/run/lemnos`. systemd still makes the directory (`RuntimeDirectory=`), root-owned, and the
  root phase gives it to `lemnos` before the drop.

`systemd-analyze security --offline=true` now rates `lemnosd.service` 2.5, up from 1.8 before this change.
Systemd scores `User=` and `AmbientCapabilities=` as hardening, and the unit no longer has them. The gate's
limit is still 2.5, so the unit is at the limit, not over it.

## The hardware watchdog

lemnosd must not stay down. A board with a managed hardware watchdog (the `hw-watchdog` driver, on by
default) reboots when the daemon stops feeding it. The daemon feeds it itself, and sets its timeout
(15 s by default). So the watchdog is the escalation on every board, systemd or BusyBox, and the
supervisor's restart is the first step: a restart must come back well inside that bound, which is why
the restart delay is never longer than 1 s.

Three rules follow, and the OS must keep them:

- **Single owner.** On a Lemnos board, Lemnos alone owns the hardware watchdog, in this order: slot-init, then
  lemnosd's root phase, then the daemon through the store. PID 1 never opens it, and nothing it runs does. The image
  must leave `RuntimeWatchdogSec=` and `ShutdownWatchdogSec=` unset for that node whatever the init does; a board
  that sets them is outside the chain. The QEMU modes `pid1-hang`, `pid1-hang-stop` and `pid1-dead` show what PID 1's
  state does to the feed (`docs/slots.md`, "The watchdog chain").
- **Do not give the watchdog to systemd.** The device has exactly two openers, in order: slot-init (the
  initramfs `/init` of a slot, from its open to its `switch_root`) and then lemnosd (its root phase opens
  and feeds it as root, and the `hw-watchdog` driver's bind takes that descriptor). Leave `RuntimeWatchdogSec=` and `ShutdownWatchdogSec=` unset in
  `/etc/systemd/system.conf` (and its drop-ins): either would have systemd open the same device and feed it
  while lemnosd is dead. `scripts/check-packaging.sh` checks the units for these keys, not `system.conf`; the
  `system.conf` rule is checked by hand on the board (the M37 probe read it: `testing/board-runs/M37.md`,
  where systemd fed `/dev/watchdog0` itself with `RuntimeWatchdogUSec=15s`).
- **Do not run a second feeder** on BusyBox: no `watchdog` daemon, and no other init step that opens the
  node. slot-init is the only init step that opens it (`docs/slots.md`, "The watchdog chain").
- **BusyBox limit (documented, not fixed):** BusyBox has no file descriptor store, so a restart of lemnosd opens
  the node by name at its bind, and that open feeds a running watchdog. A lemnosd that dies after its bind and
  before it is healthy is fed by each restart on that init. Its first start holds and feeds as on systemd.
- **The units set no `WatchdogSec=`.** A software timeout that restarts a hung daemon would race the
  hardware reboot with a second, shorter clock. Dropping it keeps one escalation, identical on both
  init systems. `Type=notify` stays, for readiness only.
- **The stop bound is under the watchdog's shortest window.** The daemon feeds every half period
  (7.5 s of 15 s), so after its last feed the watchdog can leave as little as 7.5 s. A stop is for
  shutdown only; a stop that hangs is killed after 5 s (`TimeoutStopSec=5s`, `STOP_TIMEOUT=5` in
  `S50lemnosd`) so the shutdown or power-off goes on. A bound above the window (it was 30 s) let the
  watchdog reboot a board that was powering off, before the stop was even given up. A daemon that hangs
  while the board runs is still the watchdog's to catch: nothing here restarts it sooner. A normal stop
  takes well under that bound (0.4 to 2.5 s for the whole stop and start in the detached board checks'
  rehearsal, `testing/board-runs/scripts`).

lemnosd's root phase opens a keep-alive device's watchdog (the node its `uses` names) as root before the drop
and feeds it at once, so the node's owner does not matter to the watchdog: root 0600 from devtmpfs is enough,
and nothing waits on udev for it (`docs/slots.md`, "The watchdog chain", window 4).

The unit keeps that descriptor in systemd's file descriptor store (`FileDescriptorStoreMax=64`, and lemnosd sends
`FDSTORE=1`). A restart takes it back and feeds nothing, since opening a running watchdog feeds it. The same store
keeps each bound USB gadget's FunctionFS files (`lemnos-ffs.*`), so a restart leaves the gadget bound and its network
link carrying traffic (`docs/daemon.md`, "The USB gadget across a restart"); 64 holds the watchdogs and one gadget's record,
`ep0` and the 30 endpoint files FunctionFS allows, with room to spare. The store is
emptied by a stop, so an operator's `systemctl restart` is a first start, and it is not kept across a failed unit.
Do not set `FileDescriptorStorePreserve=` on the unit: a store kept across a stop would hold a watchdog descriptor
for a daemon that is down. The unit's `RuntimeDirectoryPreserve=restart` keeps `/run/lemnos` across a restart (not a
stop) for one thing only: the slots driver's boot-good mark, keyed by the kernel's boot id (`docs/slots.md`, "Boot good
once a boot"). Nothing reads the directory to tell a restart from a first start.

**Ordering.** `lemnosd.service` has `DefaultDependencies=no`, with `After=systemd-sysusers.service`,
`Before=shutdown.target` and `Conflicts=shutdown.target` in place of the implicit ones. It does not wait for
`local-fs.target`: a filesystem check runs before that target, and a check must never run in the unfed gap between
slot-init's exec and lemnosd's root-phase feed (`docs/slots.md`, "The watchdog chain", window 4). The image mounts
what lemnosd uses before `switch_root` (the slot's data partition, which slot-init mounts), or on a filesystem with no
check pass (`fsck` passno 0), and says so in its own unit contract. The `lemnos` group can
still open the node (`SUBSYSTEM=="watchdog"` in the udev rules, `^watchdog` in the mdev fragment), for a
keep-alive device named by its `device` setting, which the root phase does not hold. Nothing else should.

## The restart helper

The daemon drops to user `lemnos`, and that user cannot restart the board. Under systemd, a reboot request from a
user other than root goes to polkit, which a board image does not have, so it fails with "Access denied". Under
BusyBox init, a user cannot signal process 1. The daemon therefore restarts the board through `lemnos-restart`,
a small root helper on a Unix socket. It answers one line per connection:

- `check <nonce>`: would a restart be accepted? Nothing is started. The daemon asks this before it writes
  anything for a trial (the slot record or the trial's attempts), so a trial is never armed on a board that
  can't restart. The answer is `ok <nonce>` or `refused <nonce> <reason>`.
- `reboot <nonce>`: restart the board. The answer is `accepted <nonce>`, then on the same connection either
  `stopping <nonce>` once the system is stopping, or `failed <nonce> <reason>`. A start the service manager
  refuses is `failed` with its error. So is a start after which the system has not begun stopping within
  20 s; that answer carries the last state read. A trial whose restart fails is disarmed, so the next restart
  boots the default. The slots state then reads `restart-failed` with the reason, and no attempt is spent.

The nonce is 1 to 32 lowercase hex digits, and a request line is at most 48 bytes. Anything else is refused
before the service manager is asked.

**Who can restart the board.** Root, and the one user the helper is started with (`--user lemnos`, the
daemon's). Group `lemnos` may connect to the socket, because program users are in that group to reach the
daemon. The helper answers by the peer's uid, though, so another member of the group is refused by name
("uid N may not restart this board"). Adding a user to group `lemnos` gives them the daemon's devices, not
the restart.

**Under systemd** the helper is `lemnos-restart.socket` (`/run/lemnos-restart.sock`, `root:lemnos`, `0660`) and
`lemnos-restart.service`, which runs as root with no capabilities and only `AF_UNIX`. It talks to the service
manager over `/run/systemd/private` as uid 0, with no D-Bus broker:
- the check loads `reboot.target` and reads its `LoadState`;
- the restart is `StartUnit("reboot.target", "replace-irreversibly")`;
- it watches `SystemState` for `stopping`. The helper's own `SIGTERM`, which the service manager sends as it
  stops the units, also counts as stopping.

`lemnosd.service` has `Wants=` and `After=` on the socket. Enable the socket (`systemctl enable
lemnos-restart.socket`); the service starts on the first connection.

**Under BusyBox init** the script `S49lemnos-restart` runs `lemnos-restart --user lemnos --init --listen
/run/lemnos-restart.sock` under a supervisor, before `S50lemnosd`. The helper makes the socket itself, with
the same owner and mode as above. The check is whether it may signal process 1, and the restart is `SIGTERM`
to process 1, which BusyBox init takes as a reboot. Init then sends `SIGTERM` to every process, the helper
included, and the helper reads that as the system stopping.

**The board file** keeps the default: the slots driver and `system-reboot` ask `/run/lemnos-restart.sock`.
`restart_socket` names another path. The old `systemctl` setting is refused by name.

## Without systemd (BusyBox init)

A small board (64 to 128 MB) runs BusyBox init instead, with the same daemon, the same privilege path,
the same socket, device nodes and watchdog escalation, and `packaging/init/` in place of the units. The
OS installs the files above and does these things, which the units would otherwise do.

**The users and groups** are made by the image builder, not by sysusers. Add these lines (ids are any
free system ids, the same in both files; the example uses 999 for `lemnos` and 998 for `lemnos-orion`):

```text
/etc/group:   lemnos:x:999:
/etc/group:   lemnos-orion:x:998:
/etc/passwd:  lemnos:x:999:999:Lemnos daemon:/nonexistent:/bin/false
/etc/passwd:  lemnos-orion:x:998:998:Lemnos bridge to Orion:/nonexistent:/bin/false
/etc/shadow:  lemnos:!:0:0:99999:7:::
/etc/shadow:  lemnos-orion:!:0:0:99999:7:::
```

The daemon looks the names up when it starts, so the lines must be in place before first boot. Nothing keys
on the ids. The OS adds program users to group `lemnos` as usual.

**The device nodes** are given to group `lemnos` by mdev, not udev. Append `init/mdev.conf.fragment` to
`/etc/mdev.conf`, then the board's own lines, `lemnos-ctl tree BOARD --mdev FILE` (the same permissions as
the generated udev rules, from the same list; see [docs/boards.md](../docs/boards.md)).
Each line of the fragment is the same node as a udev rule: `^lemnos$` is `/dev/lemnos`, `^dma_heap/.*$`
the dma heaps, `^i2c-[0-9]+$` the I2C buses, `^spidev...$` SPI, `^gpiochip[0-9]+$` GPIO, the `ttyS`,
`ttyAMA`, `ttyUSB` and `ttyACM` serial ports, `^video[0-9]+$` and `^media[0-9]+$` for cameras,
`^watchdog[0-9]*$` for the watchdog, and `^bus/usb/.../...$` for usbfs. mdev runs at boot (`mdev -s`) and
on hotplug only if the image sets `/proc/sys/kernel/hotplug` to `/sbin/mdev`.

**The script** (`/etc/init.d/S50lemnosd`) runs with `start`, `status`, `restart` and `stop`. `start` creates
`/run/lemnos` for the pid files, and starts a supervisor as root through `start-stop-daemon`, which it needs. The supervisor runs `lemnosd --board ... --user lemnos --group lemnos`, so the daemon
does its own root phase and drop. A daemon that exits is started again after 1 s, a constant delay, and
never given up on. `stop` is for shutdown: it sends TERM, waits up to 10 s, then KILLs. On a live board it
must not be used, since the hardware watchdog would reboot the board. The script does not feed the
watchdog, and does not depend on systemd-notify: lemnosd sends nothing when `NOTIFY_SOCKET` and
`WATCHDOG_USEC` are absent (`service/lemnosd/src/notify.rs`).

**The bridge's script** (`/etc/init.d/S51lemnos-orion`) runs after lemnosd. `start` waits up to 30 s for
lemnosd's socket, and does not start the bridge without it (it says so and returns 1). The supervisor
then runs `lemnos-orion` as root, which drops to `LEMNOS_ORION_USER` and its groups from
`/etc/lemnos/lemnos-orion.env`. The restart and the bounded stop are the same as the daemon's.

**What is lost without systemd** is the unit's hardening and bookkeeping, and the privilege path is the
same on both:

- Every hardening option listed under "The daemon under systemd": `ProtectSystem=strict`, `ProtectHome`,
  `PrivateTmp`, the `Protect*` set, `LockPersonality`, `MemoryDenyWriteExecute`, `RestrictRealtime`,
  `RestrictSUIDSGID`, `RestrictNamespaces`, `SystemCallArchitectures`, `RestrictAddressFamilies`,
  `SystemCallFilter` and `SystemCallErrorNumber`, and `NoNewPrivileges` from systemd (the daemon sets
  `no_new_privs` itself). The bounding set is the daemon's own, not the unit's.
- `sysusers` (the users are made by the passwd lines above), `tmpfiles` (none needed), and `RuntimeDirectory=`
  (the daemon makes its directory in the root phase, and the script removes the socket at stop).
- Logging to the journal: the daemon's and the bridge's error output go to `/var/log/lemnosd.log` and
  `/var/log/lemnos-orion.log`.
- `ConditionPathExists=` for the board file: `start` checks it instead.

Nothing else changes: the privilege path, the watchdog escalation, the restart and the device groups are
the same on both. The sanity checks in `scripts/check-packaging.sh` run `sh -n` on every init script,
`busybox sh -n` when BusyBox is installed, and `shellcheck` when it is installed. None of them runs a
script. The init scripts and the mdev fragment are untested on board.

## The Orion bridge

`lemnos-orion` is a client of lemnosd and of the Orion node. It starts as root and drops to
`LEMNOS_ORION_USER` (`lemnos-orion`), with the supplementary groups `LEMNOS_ORION_GROUPS` (`lemnos` for
lemnosd's socket and the slot's `.incoming` directory, and the Orion node's group, which the image names).
Its settings are in `/etc/lemnos/lemnos-orion.env`, which both `lemnos-orion.service` and
`S51lemnos-orion` read.

The bridge writes files only into the directories `LEMNOS_ORION_FILES` names (`slots=/data/slots/.incoming`):
files sent through Orion to a device that takes them (see [docs/daemon.md](../docs/daemon.md#lemnos-orion)).
The group `lemnos` gives it a slot device's `.incoming`, which the driver keeps mode 0770. Under systemd,
`ProtectSystem=strict` makes the filesystem read-only, so each directory goes into a drop-in as
`ReadWritePaths=<dir>`. Both come from the board file: `lemnos-ctl tree BOARD --bridge-env FILE` writes a fragment containing only the board-derived lines
(`LEMNOS_ORION_LINKS`, `LEMNOS_ORION_FILES` and `LEMNOS_ORION_STREAMS`), to assemble after
`packaging/systemd/lemnos-orion.env.example` into `/etc/lemnos/lemnos-orion.env`, and `--bridge-dropin FILE` writes
`/etc/systemd/system/lemnos-orion.service.d/files.conf`, granting exactly those directories, each
optional (`-`). `packaging/systemd/lemnos-orion.service.d/files.conf` is that drop-in for the reference
board (a slot device, `/data/slots/.incoming`); its test checks it against the generator. A flash device's
files go to `/run/lemnos-flash`, and its images stream. A board whose bridge has no entry for a device
that takes files gets a refusal on each push to it, naming the missing entry, and a line in the log at
start, never a file kept by the node ([docs/daemon.md](../docs/daemon.md), "A device that takes files and
has no place"). The bridge writes nothing else, and its unit is hardened to `AF_UNIX` only, with no capability. Widen the address families only if the node is reached
over TCP.

## The security view (the image's part)

The security switch's view is `/etc/board/security`, and every reader watches the directory `/etc/board/`
and reads `security` in it (`docs/slots.md`, "The security switch"). The image makes that directory a
symlink to the tmpfs directory `/run/board/`:

    ln -s /run/board /etc/board

The daemon and the bridge never write `/etc/board` itself: they write `/run/board/security`, by a new
file renamed over the old one, so the directory watch sees each render. The view is rendered from the
board's record before the daemon and the comm core start, by the unit that
`lemnos-ctl tree BOARD --security-unit FILE` writes (`lemnos-board-security.service`, from the board
file's `[security]` table). It runs `lemnos-ctl security render`, which needs no daemon. Install the unit
as `/usr/lib/systemd/system/lemnos-board-security.service` and enable it; on a BusyBox init, run the same
command from the early init script, before `S50lemnosd`. On a board with slots the slot tool renders the
same view earlier still; that step is part of the slot image (not built here).

On an image without Lemnos, `/etc/board` is a real directory and Orion owns it: not this packaging's concern.

## Settings

`/etc/lemnos/lemnosd.env` is read by the daemon's unit and script (`EnvironmentFile=-`, so it may be
absent). It takes the `LEMNOSD_*` variables of [docs/daemon.md](../docs/daemon.md), including
`LEMNOSD_USER`, `LEMNOSD_GROUP` and `LEMNOSD_GROUPS`. A flag in the unit's `ExecStart` wins over its variable, so
`LEMNOSD_BOARD` does nothing while `ExecStart` names `--board`.

## Kernel module (optional)

`lemnos-module.conf` loads `lemnos` at boot. The module claims nothing by itself: a claim needs both the
`owned=` option and the device's `driver_override` (see [docs/kernel-module.md](../docs/kernel-module.md)).
`owned=` is set by the image in a `modprobe.d` file, not here, because it names the board's blocks.

## Changing a unit

Use a drop-in (`/etc/systemd/system/<unit>.d/*.conf`), not an edited copy. `systemd-analyze verify`
and `systemd-analyze security --offline=true` run on every file here (`scripts/check-packaging.sh`); the
gate fails above an exposure of 2.5.

## Not verified here

This PC installs nothing, and no board runs these units or scripts yet. The checks above read the files;
they do not start a daemon, except for the user-namespace test described in
[testing/board-runs/L3.md](../testing/board-runs/L3.md). Untested on board: the units, rules, scripts and
sysusers file end to end on a board image, the privilege path as root in the init namespace, and the
`MemoryDenyWriteExecute` setting with the driver packages loaded.
