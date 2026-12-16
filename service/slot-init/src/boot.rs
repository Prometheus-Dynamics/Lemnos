//! The boot: from the kernel command line to `switch_root` into the slot, and what happens when
//! the slot can't come up.
//!
//! 1. Mount `/proc`, `/sys` and `/dev`, and read the slot arguments ([`crate::cmdline`]).
//! 2. Find the data partition ([`crate::partition`]), waiting for it a while, and mount it. An
//!    ext4 filesystem whose superblock records errors is mounted read-only: there is no fsck
//!    here, and the kernel replays the journal itself.
//! 3. Read the boot partition beside it, read-only. With a `boot-record` file there (the `file`
//!    record), the record picks the slot: its trial, which is cleared before it starts, else its
//!    default. The root hash is then the one on that slot's own `cmdline.txt`.
//! 4. Tell a trial: the firmware's tryboot flag, the `file` record's trial, or a slot that isn't
//!    the board's default. A trial writes `trial-init`. A slot started by the U-Boot script's third
//!    step (the previous slot, because the loader could not start the default) arrives with
//!    the device-tree property `lemnos,default-failed`: it is a trial, and the default is marked
//!    failed with the loader's reason ([`Boot::loader_fell_back`]).
//! 5. Read `slots/<id>.json` and refuse it when its id isn't the slot, its root hash isn't the
//!    command line's, the image isn't `image.size` bytes, or `kernel` names another kernel. Then
//!    every boot file of the slot (kernel, DTBs, overlays, `cmdline.txt`, initramfs) is read from
//!    its payload bay, the set its record holds (`slots/bayN/`), raw
//!    ([`lemnos_slot_store::bootcheck`], no mount), each cut to the length its record stores, and
//!    hashed against the manifest. A mismatch goes to [`Boot::fail`].
//! 6. Load the device-mapper modules, open the image through dm-verity, mount it read-only.
//!
//! The data partition is found by a fixed rule, not from the command line (the command line is
//! the bundle's, and it is the same on every board): the ext4 partition labelled [`DATA_LABEL`],
//! which the image builder sets, and exactly one must carry it. On raw NAND, when the UBI device
//! [`UBI_DEVICE`] is attached, the data and boot partitions are the UBIFS volumes `data` and
//! `boot` on that device, the image is the static volume `slot-<id>` opened through a `ubiblock`
//! device, and the U-Boot record is the volume `boot-record` ([`lemnos_slot_store::ubi`]).
//! 7. Move `/data` into it, write `booted` (and `trial-started` for a trial), and
//!    `switch_root` into `/sbin/init`.
//!
//! When any of that fails, [`Boot::fail`] keeps the kernel log, records the failure in the
//! slot's `.meta` (`FAILED`, `FAILURES`, `FAIL_REASON`) and asks [`crate::decide`] what next. It
//! never writes the default: the worst it does is start another slot once, on trial, so the
//! next plain restart is the default again.

use std::cell::{Cell, OnceCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lemnos_slot_store::boot_raw::{BootRaw, Pointer};
use lemnos_slot_store::bootcheck;
use lemnos_slot_store::disk::{self, Table};
use lemnos_slot_store::firmware::{Since, since_good};
use lemnos_slot_store::grow;
use lemnos_slot_store::manifest::Manifest;
use lemnos_slot_store::records::{KERNEL_GAP, MAX_ATTEMPTS, attempts, file, tryboot, uboot};
use lemnos_slot_store::restore;
use lemnos_slot_store::signing::{self, BOOT_UNVERIFIED};
use lemnos_slot_store::store::{self, Layout, Meta, State, read_line, valid_id};
use lemnos_slot_store::ubi::{self, Ubi};
use lemnos_slot_store::uboot_env::{self, EnvDev, Geometry, Place};

use crate::cmdline::Args;
use crate::decide::{
    Candidate, Failure, FilePick, Next, TryPass, after_failure, file_pick, tryboot_pass,
};
use crate::kernel::{self, Route};
use crate::machine_id;
use crate::ops::Ops;
use crate::partition::{self, Part};
use crate::root_check;

/// The program the slot's own system starts with.
pub const INIT: &str = "/sbin/init";
/// The ext4 label of the data partition the image builder sets (it is not on the command line).
pub const DATA_LABEL: &str = "lemnos-data";
/// The UBI device of a raw NAND board, when attached: its volume `data` is the data partition.
pub const UBI_DEVICE: &str = "ubi0";
/// The kernel log kept on the data partition after a failure.
pub const DATA_LOG: &str = "last-failure.log";

/// Where the Pi firmware states its boot count, in the device tree (a big-endian word). The count
/// is the number of restarts since the last power loss or clear: the daemon clears it when a boot
/// is good, so it counts every restart of a run of failures, and it needs no write here. Absent on
/// every other board.
pub const BOOT_COUNT: &str = "proc/device-tree/chosen/bootloader/count";
/// The property U-Boot's `boot.cmd` sets in `/chosen` when it started the previous slot because it
/// could not start the default from its files (the script's third step). Its value is
/// [`LOADER_FILES`]. Nothing else sets it.
pub const DEFAULT_FAILED: &str = "proc/device-tree/chosen/lemnos,default-failed";
/// The value of [`DEFAULT_FAILED`] the script writes.
pub const LOADER_FILES: &str = "files";
/// What the default's `FAIL_REASON` says when the property is set.
pub const LOADER_FILES_REASON: &str = "the boot loader could not load the default's files";
/// Restarts without a good boot after which a refusal no slot can answer goes to the firmware's
/// flashing mode instead of restarting again. Eight rides out a transient (a slow card, a late
/// device) and, at the rescue wait (30 s) plus a boot each, is a few minutes. A board sent there
/// waits until it is flashed or power-cycled: RPIBOOT has no timeout.
pub const FLASH_AFTER: u32 = 8;

/// How long `/init` waits for the boot disk to show up under the controller the boot chain names.
/// The controller's driver registers the disk some time after `/init` starts, and nothing tells
/// `/init` when: an eMMC or SD card is initialised first (JEDEC lets an eMMC take up to 1 s to
/// report ready after its first CMD1, an SD card up to 1 s for ACMD41, and the kernel retries a
/// failed initialisation at lower clocks); a USB disk is enumerated and then held for
/// usb-storage's `delay_use` (1 s by default); a controller whose clock or regulator comes from the
/// firmware can be probed late. 10 s is ten times the slowest of those spec figures and the same as
/// the data partition's wait; past it the board's disk is not coming, and the rescue names what was
/// seen. The wait feeds the watchdog (every wait does, see `sys::System::sleep`).
pub const BOOT_DISK_WAIT: Duration = Duration::from_secs(10);

/// Why the data partition was not found.
enum DataRefusal {
    /// The disk has partitions and none is labelled `lemnos-data`: a foreign disk.
    Foreign(String),
    /// Any other reason: no disk, or two partitions with the label.
    Other(String),
}

/// Where things are: `/` and its usual places on a board, a temporary directory in the tests.
#[derive(Debug, Clone)]
pub struct Env {
    pub root: PathBuf,
    pub sys: PathBuf,
    pub dev: PathBuf,
    /// How long to wait for the data partition to show up.
    pub wait: Duration,
    /// How long to wait for the boot disk to show up under its controller (see [`BOOT_DISK_WAIT`]).
    pub disk_wait: Duration,
    /// How long the reason stays on the console before a restart when no slot can start.
    pub rescue_wait: Duration,
}

impl Env {
    /// A board's.
    pub fn board() -> Self {
        Self {
            root: PathBuf::from("/"),
            sys: PathBuf::from("/sys"),
            dev: PathBuf::from("/dev"),
            wait: Duration::from_secs(10),
            disk_wait: BOOT_DISK_WAIT,
            rescue_wait: Duration::from_secs(30),
        }
    }

    pub fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
}

/// Which boot record the board holds: what a fallback writes its trial into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    Tryboot,
    File,
    /// The U-Boot environment on its own raw partition, named by the boot partition's locator.
    UbootEnv,
    Uboot,
    /// The U-Boot record as a UBI volume, on raw NAND.
    UbiVolume,
}

struct Boot<'a> {
    ops: &'a dyn Ops,
    env: &'a Env,
    layout: Layout,
    slot: String,
    trial: bool,
    /// The boot disk, once found: the boot partition and the data partition are on it, and no other.
    disk: OnceCell<String>,
    data: Option<Part>,
    data_mounted: Cell<bool>,
    data_writable: Cell<bool>,
    /// The firmware started a trial and the boot records can't be read (route A: a slot of ours on
    /// another system's disk, whose pointers are that system's). Nothing is written under
    /// `board/slots` this boot: the state there is that system's (see [`Boot::state_writable`]).
    foreign: Cell<bool>,
    boot_mounted: Cell<bool>,
    log_saved: Cell<bool>,
    /// The board serial the command line names, read once in `run` (see [`crate::machine_id`]).
    serial: OnceCell<Result<String, String>>,
}

/// A file of the mounted boot volume: `None` when it is not there. Only the raw NAND reads use it.
fn read_mounted(root: &Path, path: &str) -> Result<Option<Vec<u8>>, String> {
    match fs::read(root.join(path)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Refused by name: an image with no pre-created file for this record cannot change it at run time.
fn refused(what: &str) -> String {
    format!("{what} is not written at run time: this image has no pre-created file for it")
}

/// Boots the slot. On a board it returns only when it couldn't (the reason, after a restart
/// that didn't happen); with a fake [`Ops`], `""` when it got to `switch_root`.
pub fn boot(ops: &dyn Ops, env: &Env) -> String {
    for dir in ["proc", "data", "boot", "newroot"] {
        let _ = fs::create_dir_all(env.at(dir));
    }
    let _ = fs::create_dir_all(&env.sys);
    let _ = fs::create_dir_all(&env.dev);
    for (fstype, target) in [
        ("proc", env.at("proc")),
        ("sysfs", env.sys.clone()),
        ("devtmpfs", env.dev.clone()),
    ] {
        if let Err(error) = ops.mount(fstype, "", Path::new(fstype), &target) {
            ops.log(&format!("{fstype} at {}: {error}", target.display()));
        }
    }
    // Armed as soon as /dev exists: from here on a hang in this program resets the board.
    ops.arm_watchdog();
    let mut boot = Boot {
        ops,
        env,
        layout: Layout::new(env.at("data"), env.at("boot")),
        slot: String::new(),
        trial: false,
        disk: OnceCell::new(),
        data: None,
        data_mounted: Cell::new(false),
        data_writable: Cell::new(false),
        foreign: Cell::new(false),
        boot_mounted: Cell::new(false),
        log_saved: Cell::new(false),
        serial: OnceCell::new(),
    };
    let cmdline = fs::read_to_string(env.at("proc/cmdline")).unwrap_or_default();
    boot.run(&cmdline)
}

/// The end of the route-A line: nothing under `board/slots` is written this boot, since the state
/// there is another system's. Stable: an operator's tooling matches it (`docs/slots.md`).
pub const STATE_UNTOUCHED: &str =
    "state dir left untouched: nothing is written under board/slots this boot";

/// The line for trial records that can't be read. Before the firmware starts a trial nothing is lost:
/// the default boots. Once it has started one (its tryboot flag is set), this boot is that trial: no
/// attempt can be taken, and a confirm writes the same records, so the trial can't be confirmed; the
/// flag lasts one boot, so the next restart starts the default.
fn unreadable(what: &str, error: &dyn core::fmt::Display, started: bool) -> String {
    if started {
        format!(
            "the firmware started a trial, and {what} can't be read: {error}; it runs with no attempt \
             taken and can't be confirmed (confirming writes those records); the next restart starts \
             the default; {STATE_UNTOUCHED}"
        )
    } else {
        format!("{what} can't be read: {error}; booting the default")
    }
}

impl Boot<'_> {
    fn log(&self, message: &str) {
        self.ops.log(&format!("slot-init: {message}"));
    }

    /// A line that says why the boot stops, at the kernel log's error level (see [`Ops::alert`]).
    fn alert(&self, message: &str) {
        self.ops.alert(&format!("slot-init: {message}"));
    }

    /// The boot partition and its filesystem: partition 1 of the boot disk, or on raw NAND the
    /// UBIFS volume `boot`.
    fn boot_dev(&self) -> Option<(&'static str, PathBuf)> {
        if let Some(ubi) = &self.layout.ubi {
            return Some((
                "ubifs",
                PathBuf::from(format!("{}:{}", ubi.device, ubi::BOOT_VOLUME)),
            ));
        }
        disk::boot_partition(&self.env.sys, &self.env.dev, self.disk.get()?)
            .map(|dev| ("vfat", dev))
    }

    /// The boot disk: the one whole disk under the controller the boot chain's source names,
    /// through the board's `boot_sources` table on the command line. Every refusal here is a fact
    /// of the board (its chain states no source, the table does not list it, no disk or several
    /// sit under its controller), so the boot stops without any slot record changing.
    ///
    /// Only "no disk under the controller yet" is waited on, for up to `disk_wait` (see
    /// [`BOOT_DISK_WAIT`]): a board's controller registers its disk some time after `/init` starts. A
    /// chain that states no source, a source the table does not list and two disks are refused at once.
    fn boot_disk(&self, args: &Args) -> Result<String, (String, bool)> {
        let source = disk::boot_source(&self.env.at("proc/device-tree/chosen"))
            .map_err(|why| (why, false))?;
        let words: Vec<&str> = args.sources.iter().map(String::as_str).collect();
        let table = Table::parse(&words).map_err(|why| (why, false))?;
        let step = Duration::from_millis(100);
        let tries = (self.env.disk_wait.as_millis() / step.as_millis()).max(1);
        let mut waited = 0u128;
        let mut seen: Option<String> = None;
        loop {
            match disk::find_boot_disk(&self.env.sys, &table, &source) {
                // The kernel lists a disk before it has read the disk's partition table: the
                // partitions come a moment later, so the boot partition is waited for too, within
                // the same bound. A disk that still has no partition 1 at the bound goes on as it
                // is (a blank disk; the steps after it name what it lacks).
                disk::BootDisk::One(found)
                    if disk::partition_of(&self.env.sys, &found, 1).is_none() && waited < tries =>
                {
                    if seen.as_deref() != Some(found.as_str()) {
                        self.log(&format!(
                            "the boot disk {found} is listed after {} ms; waiting for its partitions",
                            waited * step.as_millis()
                        ));
                        seen = Some(found);
                    }
                }
                disk::BootDisk::One(found) => {
                    if waited > 0 {
                        self.log(&format!(
                            "the boot disk {found} showed up after {} ms",
                            waited * step.as_millis()
                        ));
                    }
                    return Ok(found);
                }
                disk::BootDisk::Refused(why) => return Err((why, false)),
                disk::BootDisk::NoneYet(why) if waited >= tries => {
                    return Err((
                        format!(
                            "{why} (waited {} s for it; the bound is BOOT_DISK_WAIT)",
                            self.env.disk_wait.as_secs()
                        ),
                        true,
                    ));
                }
                disk::BootDisk::NoneYet(why) => {
                    if waited == 0 {
                        self.log(&format!(
                            "waiting up to {} s for the boot disk: {why}",
                            self.env.disk_wait.as_secs()
                        ));
                    }
                }
            }
            self.ops.sleep(step);
            waited += 1;
        }
    }

    /// Mounts the boot partition at `boot`, read-write or not.
    fn mount_boot(&self, writable: bool) -> Result<(), String> {
        if self.boot_mounted.get() {
            self.unmount_boot();
        }
        let (fstype, dev) = self.boot_dev().ok_or("no partition 1 on the boot disk")?;
        let opts = if writable { "rw" } else { "ro" };
        self.ops
            .mount(fstype, opts, &dev, &self.layout.boot)
            .map_err(|error| format!("{}: {error}", dev.display()))?;
        self.boot_mounted.set(true);
        Ok(())
    }

    fn unmount_boot(&self) {
        if self.boot_mounted.replace(false) {
            self.ops.sync();
            self.ops.umount(&self.layout.boot);
        }
    }

    /// Whether the slots state under `board/slots` may be written: the data partition is writable,
    /// and the boot records are ours (see [`Boot::foreign`]).
    fn state_writable(&self) -> bool {
        self.data_writable.get() && !self.foreign.get()
    }

    /// Gives the daemon's dirs on the data partition (the state dir, the image dir and the boot-file store,
    /// `Layout::daemon_dirs`) to the user lemnosd drops to (its ids from the slot's own root), so the daemon
    /// writes them after its drop without any grant of its own. Only when the
    /// state is ours to write ([`Boot::state_writable`]): another system's dirs are never touched. The
    /// dirs themselves only, never what they hold (the daemon replaces a file by renaming over it, which
    /// needs the dir alone), and never through a link: a path that is not a plain directory is refused
    /// by name. A dir already the user's is left as it is.
    fn give_state_dirs(&self, new_root: &Path) {
        if !self.state_writable() {
            return;
        }
        let Some((uid, gid)) = root_check::ids(new_root) else {
            self.log(&format!(
                "the slot's root names no {} uid or {} gid: the slots dirs are left as they are, and lemnosd can't write them",
                root_check::USER,
                root_check::GROUP
            ));
            return;
        };
        let given =
            lemnos_slot_store::owner::give_daemon_dirs(&self.layout, uid, gid, |d, u, g| {
                self.ops.chown_dir(d, u, g)
            });
        for (dir, given) in given {
            match given {
                Ok(lemnos_slot_store::owner::Given::Already) => {}
                Ok(lemnos_slot_store::owner::Given::Given) => self.log(&format!(
                    "{} is given to {} ({uid}:{gid})",
                    dir.display(),
                    root_check::USER
                )),
                Err(error) => self.log(&format!(
                    "couldn't give {} to {} ({uid}:{gid}): {error}; lemnosd can't write it",
                    dir.display(),
                    root_check::USER
                )),
            }
        }
        // If `.restore` is present on `<data>`, give `.restore` itself to lemnos so the daemon
        // can manage `staged/`, `status` and `prev/`, leaving `incoming/` untouched (`root:orion`).
        let restore_root = restore::Paths::new(&self.layout.data).root();
        if restore_root.is_dir()
            && let Err(error) =
                lemnos_slot_store::owner::give_dir(&restore_root, uid, gid, |d, u, g| {
                    self.ops.chown_dir(d, u, g)
                })
        {
            self.log(&format!(
                "couldn't give {} to {} ({uid}:{gid}): {error}",
                restore_root.display(),
                root_check::USER
            ));
        }
    }

    /// Runs the staged data restore / journal recovery / fallback rollback pass before
    /// `switch_root` (`DATA-RESTORE`). Only renames directories on `<data>`; links no tar code.
    fn apply_data_restore(&self) {
        if !self.state_writable() {
            return;
        }
        let this_serial = self.serial.get().and_then(|r| r.as_deref().ok());
        match restore::apply_at_boot(&self.layout.data, this_serial, &mut restore::RealBootOps) {
            restore::BootAction::Nothing | restore::BootAction::PowerCut => {}
            restore::BootAction::Applied(status) => {
                self.log(&format!("data restore: {}", status.detail));
            }
            restore::BootAction::RolledBack(status) => {
                self.log(&format!("data restore: {}", status.detail));
            }
            restore::BootAction::Refused(status) => {
                self.log(&format!("data restore: {}", status.detail));
            }
        }
    }

    /// The data partition's grow, run here and not by the daemon: the daemon's user can't write the
    /// boot disk, and its `/data` is read-only. The pass runs with the data partition still mounted
    /// where the boot put it, and its state is left in `board/slots/grow-state` for the daemon to
    /// report (see `lemnos_slot_store::grow::run_boot`). Only when the state is ours to write.
    ///
    /// The board file's opt-out arrives as `<prefix>.grow=0` ([`Args::grow_off`]): the state is then
    /// `not-needed off in the board file` and no disk is opened. An attempt that an earlier boot started
    /// and did not finish is refused by name, and not tried again on its own (`grow-stalled`); a
    /// `lemnos-ctl grow-retry` removes that refusal for one more try.
    fn grow_data(&self, args: &Args) {
        if !args.grow_off && self.disk.get().is_none() {
            self.write_grow_state(&grow::State::Refused {
                state: "no-disk".into(),
                reason: "no-disk: the boot disk is not known, so the data partition can't be grown"
                    .into(),
            });
            return;
        }
        self.grow_data_with(args, &|| self.real_disk());
    }

    /// The boot's disk for the grow: the real one, on the boot disk's node, with the data partition's mount.
    fn real_disk(&self) -> Result<Box<dyn grow::Disk + Send>, String> {
        let name = self.disk.get().ok_or("the boot disk is not known")?;
        Ok(Box::new(grow::Real::new(
            &self.env.dev.join(name),
            &self.layout.data,
        )))
    }

    /// Leaves the grow's state in `board/slots/grow-state`, durably: synced, renamed and the directory
    /// synced before the pass goes on, so the attempt's marker is on the media before the pass's first
    /// write and a reset inside the pass leaves it for the next boot. A write that fails is logged, and
    /// the boot goes on.
    fn write_grow_state(&self, state: &grow::State) {
        let path = self.layout.state_dir().join(grow::STATE_FILE);
        if let Err(error) =
            lemnos_slot_store::store::replace(&path, grow::encode_state(state).as_bytes())
        {
            self.log(&format!(
                "the grow's state can't be written to {}: {error}",
                path.display()
            ));
        }
    }

    /// [`Boot::grow_data`] with the disk it opens for the pass given: the boot's own, or a test's stand-in.
    fn grow_data_with(
        &self,
        args: &Args,
        open: &dyn Fn() -> Result<Box<dyn grow::Disk + Send>, String>,
    ) {
        let state_dir = self.layout.state_dir();
        if !self.state_writable() {
            self.log("the data partition's grow is not run: the slots state is not ours to write");
            return;
        }
        let path = state_dir.join(grow::STATE_FILE);
        let report = |state: &grow::State| self.write_grow_state(state);
        if args.grow_off {
            report(&grow::State::NotNeeded {
                reason: "off in the board file".into(),
            });
            return;
        }
        let boot_id = fs::read_to_string(self.env.at("proc/sys/kernel/random/boot_id"))
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let Some(boot_id) = boot_id else {
            report(&grow::State::Refused {
                state: "no-boot-id".into(),
                reason: "no-boot-id: the boot id can't be read, so the grow can't record its attempt: nothing was done".into(),
            });
            return;
        };
        let previous = fs::read_to_string(&path)
            .ok()
            .and_then(|text| grow::decode_state(&text));
        match grow::before_pass(previous.as_ref(), &boot_id) {
            grow::Before::Run => {}
            grow::Before::Refuse(state) => {
                report(&state);
                if let Some(grow::State::Running {
                    boot_id: earlier, ..
                }) = &previous
                {
                    self.log(&format!("the data partition's grow is refused: its last attempt (boot {earlier}) did not return"));
                }
                return;
            }
            grow::Before::Keep => {
                self.log("the data partition's grow stays refused: its last attempt did not return (lemnos-ctl grow-retry clears it)");
                return;
            }
        }
        let wait = |time: Duration| self.ops.sleep(time);
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        };
        match grow::run_boot(&boot_id, open, &wait, &now_ms, &report, &|words| {
            self.log(words)
        }) {
            Some(state) => self.log(&format!(
                "the data partition's grow: {}",
                grow::encode_state(&state).trim_end()
            )),
            None => {
                // The hard bound passed with the call still out: stop feeding, so the watchdog resets the board.
                self.ops.stop_feeding();
                self.log("the data partition's grow did not return within its hard bound: feeding stops, the watchdog resets the board");
                self.ops.hold_for_reset();
            }
        }
    }

    /// Writes a marker under `board/slots`; a read-only data partition just logs it.
    fn mark(&self, name: &str, text: &str) {
        if !self.state_writable() {
            return;
        }
        let _ = fs::create_dir_all(self.layout.state_dir());
        if let Err(error) = store::replace(&self.layout.marker(name), text.as_bytes()) {
            self.log(&format!("couldn't write {name}: {error}"));
        }
    }

    fn save_log(&self) {
        if self.log_saved.replace(true) {
            return;
        }
        let text = self.ops.kernel_log();
        if self.data_mounted.get() && self.state_writable() {
            let path = self.layout.marker(DATA_LOG);
            let _ = fs::create_dir_all(self.layout.state_dir());
            match store::replace(&path, text.as_bytes()) {
                Ok(()) => self.log(&format!("kept the kernel log in {}", path.display())),
                Err(error) => self.log(&format!("couldn't keep the kernel log: {error}")),
            }
        }
        self.ops.sync();
    }

    /// Binds the machine id over the new root's `/etc/machine-id`, read-only, before `switch_root`.
    /// A refusal never blocks the boot: it is named in the kernel log, and the boot goes on without
    /// an id (journald then keeps a transient one this boot).
    fn bind_machine_id(&self, new_root: &Path) {
        let serial = self
            .serial
            .get()
            .cloned()
            .unwrap_or_else(|| Err("the serial was not read".into()));
        let staged = self.env.at(machine_id::STAGED);
        let target = new_root.join(machine_id::TARGET);
        match machine_id::bind(&staged, &target, &serial, |source, target| {
            self.ops.bind_read_only(source, target)
        }) {
            Ok(()) => self.log("machine id bound read-only over /etc/machine-id"),
            Err(refusal) => self.ops.log(&format!(
                "slot-init: MACHINE-ID REFUSED {refusal}: the boot goes on with no machine id, so journald keeps a transient id this boot; this line stays in the kernel log (journalctl -k) after boot"
            )),
        }
    }

    /// Before the restart into a trial: the firmware's count is cleared, and the restart baseline with
    /// it, so an attempt never counts toward `config.txt`'s `[boot_count>3]` (the restarts into the
    /// trial and its failures would otherwise carry the board to `previous.txt`, away from the default
    /// the trial was taken from). Only on a board whose firmware has the count. A clear the firmware
    /// refuses does not stop the attempt: the log says this restart is counted.
    fn clear_count_before_own_restart(&self) {
        if self.boot_count().is_none() {
            return;
        }
        if let Err(error) = self.ops.clear_boot_count() {
            self.log(&format!(
                "the firmware's boot count couldn't be cleared before the restart into the trial ({error}): this restart is counted"
            ));
            return;
        }
        match self.open_raw().and_then(|mut raw| {
            if raw.baseline()?.is_some_and(|b| b != 0) {
                raw.set_baseline(0)?;
            }
            Ok(())
        }) {
            Ok(()) => self.log("the firmware's boot count is cleared before the restart into the trial"),
            Err(error) => self.log(&format!(
                "the firmware's boot count is cleared; the restart baseline couldn't be set to 0 ({error}): the next boot reads it as a power loss"
            )),
        }
    }

    /// Unmounts both partitions, syncs, and restarts.
    fn restart(&self, argument: Option<&str>) {
        self.unmount_boot();
        self.ops.sync();
        if self.data_mounted.replace(false) {
            self.ops.umount(&self.layout.data);
        }
        self.ops.sync();
        self.ops.restart(argument);
    }

    /// The restarts since the last good boot (M36b). The raw count is the restarts since power loss,
    /// or the last clear (lemnosd's, or this program's before its restart into a trial, which also sets
    /// the baseline to 0); the baseline record (`count.rec`) is the count the last good boot,
    /// or the first boot, started from. A first boot keeps the count as its baseline; a count below
    /// the baseline is a power loss and the baseline goes to zero. Each change is written and said in
    /// the log. `Ok(None)`: no firmware count on this board. `Err`: the restarts can't be known, so
    /// the caller takes no flashing decision.
    fn since_good(&self) -> Result<Option<Since>, String> {
        let Some(count) = self.boot_count() else {
            return Ok(None);
        };
        let mut raw = self.open_raw()?;
        let baseline = raw.baseline()?;
        let since = since_good(count, baseline);
        match since {
            Since::First(count) => self.log(&format!(
                "first boot after a flash, or the baseline is unknown: the firmware's count {count} is the baseline; the restarts are counted from here"
            )),
            Since::PowerLoss(count) => self.log(&format!(
                "the firmware's count {count} is below the baseline {}: a power loss reset it; the baseline is 0",
                baseline.unwrap_or(0)
            )),
            Since::Counted { .. } => {}
        }
        if baseline != Some(since.baseline()) {
            raw.set_baseline(since.baseline())?;
        }
        Ok(Some(since))
    }

    /// The firmware's boot count, when this board has one.
    fn boot_count(&self) -> Option<u32> {
        let bytes = fs::read(self.env.at(BOOT_COUNT)).ok()?;
        Some(u32::from_be_bytes(<[u8; 4]>::try_from(bytes).ok()?))
    }

    /// The restarts have run out: when the count says [`FLASH_AFTER`] restarts went by without a
    /// good boot, asks the firmware for its flashing mode and restarts into it. Writes nothing to
    /// the boot partition and changes no slot's record; the reason is in the kernel log and the
    /// saved log. Returns whether the request was made (the restart was then issued).
    fn flash_mode(&self, why: &str) -> bool {
        let since = match self.since_good() {
            Ok(Some(since)) => since,
            Ok(None) => return false,
            Err(error) => {
                self.log(&format!(
                    "the restarts since the last good boot can't be read ({error}): no flashing mode is asked"
                ));
                return false;
            }
        };
        if since.restarts() < FLASH_AFTER {
            return false;
        }
        self.log(&format!(
            "{} restarts without a good boot (the firmware's count less the baseline {}), the last refused with: {why}; asking the firmware for its flashing mode (RPIBOOT): this board waits until it is flashed or power-cycled",
            since.restarts(),
            since.baseline()
        ));
        match self.ops.request_flash_mode() {
            Ok(()) => {
                self.restart(None);
                true
            }
            Err(error) => {
                self.log(&format!(
                    "the firmware's flashing mode was not taken: {error}"
                ));
                false
            }
        }
    }

    /// The board's way back from boots that never become good (`<prefix>.loop_return=rpiboot`). A boot
    /// can pass this program and die after it (a reset after the switch to the slot's root, a daemon
    /// that never feeds the watchdog): no refusal is made, so the rescue never sees it, and on a fresh
    /// disk the firmware's count fallback starts the same bay. The count still climbs, because only a
    /// good boot moves the baseline. So once [`FLASH_AFTER`] restarts have gone by without a good boot,
    /// wherever they ended, this asks the firmware for its flashing mode before any slot is started,
    /// says so at the kernel log's error level with the count, and restarts into it. Called on a
    /// Lemnos disk only (the data partition is found). A request the firmware does not take is said,
    /// and the boot goes on. `Some`: the restart was issued.
    fn loop_return(&self, since: Since) -> Option<String> {
        if since.restarts() < FLASH_AFTER {
            return None;
        }
        let why = format!(
            "{} restarts without a good boot (the firmware's count less the baseline {}), wherever they ended: this board's way back is the firmware's flashing mode (RPIBOOT); asking for it before any slot starts: this board waits until it is flashed or power-cycled",
            since.restarts(),
            since.baseline()
        );
        self.alert(&why);
        match self.ops.request_flash_mode() {
            Ok(()) => {
                self.restart(None);
                Some(why)
            }
            Err(error) => {
                self.alert(&format!(
                    "the firmware's flashing mode was not taken: {error}; the boot goes on"
                ));
                None
            }
        }
    }

    /// Whether this is a Lemnos disk: the data partition is found, or the boot disk has exactly one
    /// partition labelled [`DATA_LABEL`]. One read, with no wait. A disk that can't be read, has no
    /// such label or has two is not a Lemnos disk, and no firmware request is made for it (M36c).
    fn lemnos_disk(&self) -> bool {
        if self.data.is_some() {
            return true;
        }
        let Some(disk) = self.disk.get() else {
            return false;
        };
        let (hits, _) = partition::labelled(DATA_LABEL, &self.env.sys, &self.env.dev, disk);
        hits.len() == 1
    }

    /// Every refusal that reaches the rescue goes here. The firmware's flashing mode is asked only
    /// on a Lemnos disk, and only after [`FLASH_AFTER`] restarts without a good boot (see
    /// [`Boot::flash_mode`]). Any other refusal restarts into the board's own boot order, after the
    /// rescue wait, as [`Boot::refuse_foreign`] does.
    fn rescue(&self, why: &str) -> String {
        self.alert(&format!("no slot can start: {why}"));
        self.save_log();
        if self.lemnos_disk() {
            if self.flash_mode(why) {
                return format!("no slot can start: {why}");
            }
        } else {
            self.log("not a Lemnos disk: no flashing mode is asked; restarting to the board's own boot order");
        }
        self.log(&format!(
            "restarting in {} s",
            self.env.rescue_wait.as_secs()
        ));
        self.ops.sleep(self.env.rescue_wait);
        self.restart(None);
        format!("no slot can start: {why}")
    }

    /// A disk that is not a Lemnos disk: its partitions are there, and none is labelled
    /// `lemnos-data`. It is never written to and never the subject of a firmware request. The boot
    /// restarts into the board's own boot order (a plain restart: the firmware's `BOOT_ORDER`
    /// decides, and Lemnos never writes it), after the same wait a rescue takes.
    fn refuse_foreign(&self, disk: &str) -> String {
        let why = format!(
            "no partition labelled {DATA_LABEL} on {disk}: this is not a Lemnos disk; nothing written; restarting to the board's own boot order"
        );
        self.alert(&why);
        self.ops.sleep(self.env.rescue_wait);
        self.restart(None);
        why
    }

    /// The slot didn't come up: keep the log, record it, and fall back as [`after_failure`]
    /// says.
    fn fail(&self, why: &str) -> String {
        let slot = self.slot.as_str();
        self.log(&format!("slot {slot} can't start: {why}"));
        if !self.data_mounted.get() || !valid_id(slot) {
            return self.rescue(why);
        }
        if self.state_writable() {
            let mut meta = Meta::load(&self.layout, slot);
            let failures = meta.get("FAILURES").parse::<u32>().unwrap_or(0) + 1;
            meta.set("FAILED", "yes");
            meta.set("FAILURES", &failures.to_string());
            meta.set("FAIL_REASON", why);
            if let Err(error) = meta.save(&self.layout, slot) {
                self.log(&format!("couldn't record the failure: {error}"));
            }
        }
        self.save_log();
        let mut state = State::load(&self.layout);
        let fallbacks = read_line(&self.layout.marker("fallbacks"))
            .parse()
            .unwrap_or(0);
        let slots: Vec<Candidate> = self
            .layout
            .slots()
            .into_iter()
            .map(|id| {
                let meta = Meta::load(&self.layout, &id);
                Candidate {
                    good: meta.get("GOOD") == "yes",
                    failed: meta.failed(),
                    // A slot's boot files are resident when a bay holds it (raw NAND still keeps
                    // them under `slots/<id>`).
                    resident: if self.layout.ubi.is_some() {
                        self.layout.boot_dir(&id).is_dir()
                    } else {
                        self.slot_bay(&id).is_ok()
                    },
                    signed: self.may_start(&meta),
                    seq: meta.seq(),
                    id,
                }
            })
            .collect();
        let next = after_failure(&Failure {
            slot,
            trial: self.trial,
            previous: &state.previous,
            fallbacks,
            slots: &slots,
        });
        match next {
            Next::Restart => {
                self.log("it was a trial; restarting into the default slot");
                self.restart(None);
                why.to_string()
            }
            Next::Wait(reason) => self.rescue(&format!("{why}; {reason}")),
            Next::Trial(id) => {
                let record = self.record_form();
                if let Err(error) = self.write_trial(record, &id, self.trial_attempts()) {
                    return self.rescue(&format!("{why}; couldn't write the trial: {error}"));
                }
                self.mark("fallbacks", &format!("{}\n", fallbacks + 1));
                if self.state_writable() {
                    state.trial = id.clone();
                    state.error = format!("slot {slot} can't start: {why}");
                    let _ = fs::remove_file(self.layout.marker("trial-keeps-default"));
                    let _ = state.save(&self.layout);
                }
                self.log(&format!("falling back: restarting into slot {id} on trial"));
                // A plain restart: the loader takes the trial's attempt, as it does for any trial.
                self.restart(None);
                why.to_string()
            }
        }
    }

    /// The boot loader started this slot, the board's previous, because it could not start the
    /// default from its files (`boot.cmd`'s third step names that in [`DEFAULT_FAILED`]). The loader
    /// repointed nothing, so this boot is the trial the daemon judges: the state's trial is this slot
    /// (as a fallback from a running default arms it), and the default is marked failed with the
    /// loader's reason. A trial the board already holds is left as it is, and the default's failure
    /// is still recorded. Nothing here writes a boot record.
    fn loader_fell_back(&self, slot: &str, state: &State) {
        let named = fs::read(self.env.at(DEFAULT_FAILED))
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .trim_end_matches('\0')
                    .to_string()
            })
            .unwrap_or_default();
        let default = state.default.as_str();
        if named != LOADER_FILES || !valid_id(default) || default == slot {
            return;
        }
        self.log(&format!(
            "{LOADER_FILES_REASON}: slot {default}; this is slot {slot}, on trial"
        ));
        if !self.state_writable() {
            return;
        }
        if self.layout.installed(default) {
            let mut meta = Meta::load(&self.layout, default);
            let failures = meta.get("FAILURES").parse::<u32>().unwrap_or(0) + 1;
            meta.set("FAILED", "yes");
            meta.set("FAILURES", &failures.to_string());
            meta.set("FAIL_REASON", LOADER_FILES_REASON);
            if let Err(error) = meta.save(&self.layout, default) {
                self.log(&format!(
                    "couldn't record the failure of {default}: {error}"
                ));
            }
        }
        if state.trial.is_empty() {
            let mut next = state.clone();
            next.trial = slot.to_string();
            next.error = format!("slot {default} can't start: {LOADER_FILES_REASON}");
            let _ = fs::remove_file(self.layout.marker("trial-keeps-default"));
            if let Err(error) = next.save(&self.layout) {
                self.log(&format!("couldn't save the state: {error}"));
            }
        }
    }

    /// The attempts a trial gets: the board's `trial_attempts`, as the driver wrote it.
    /// Whether the policy lets `meta`'s slot be a fallback: always, unless signing is required and
    /// its signature did not verify. (The default may still start: see `run`.)
    fn may_start(&self, meta: &Meta) -> bool {
        !signing::security_on(&self.layout)
            || signing::recorded(meta.get("SIGNATURE"), meta.get("SIGNED")) == signing::VERIFIED
    }

    fn trial_attempts(&self) -> u8 {
        store::setting(&self.layout, "TRIAL_ATTEMPTS")
            .and_then(|text| attempts(&text))
            .filter(|n| *n >= 1)
            .unwrap_or(MAX_ATTEMPTS)
    }

    fn write_trial(&self, record: Record, id: &str, left: u8) -> Result<(), String> {
        match record {
            Record::Tryboot => self.open_raw()?.arm_trial(id, left),
            Record::File => Err(refused(file::FILE)),
            Record::UbootEnv => {
                let left = left.to_string();
                self.uboot_env_set(&[("trial", Some(id)), ("trial_attempts", Some(left.as_str()))])
            }
            Record::Uboot => Err(refused(uboot::RECORD_FILE)),
            Record::UbiVolume => {
                let Some(device) = &self.layout.ubi else {
                    return Err("no UBI device for the record volume".into());
                };
                let bytes = device.read(ubi::RECORD_VOLUME).map_err(|e| e.to_string())?;
                let mut record = uboot::Record::parse(&String::from_utf8_lossy(&bytes));
                record.trial = id.to_string();
                record.attempts = left;
                self.ops
                    .ubi_replace(device, ubi::RECORD_VOLUME, record.text().as_bytes())
            }
        }
    }

    /// The data partition, by `spec`, else the one labelled `data`, for up to `wait`: the card
    /// or eMMC can take a moment to show up.
    fn find_data(&self) -> Result<Part, DataRefusal> {
        let tries = (self.env.wait.as_millis() / 100).max(1);
        let mut last = String::new();
        // A disk with partitions on it and none labelled `lemnos-data` is a foreign disk: nothing
        // is written to it, and no firmware request is made for it (see `refuse_foreign`).
        let mut foreign = false;
        for _ in 0..tries {
            let Some(disk) = self.disk.get() else {
                return Err(DataRefusal::Other("no boot disk is known".into()));
            };
            let (mut hits, seen) =
                partition::labelled(DATA_LABEL, &self.env.sys, &self.env.dev, disk);
            match hits.len() {
                1 => return Ok(hits.remove(0)),
                0 => {
                    foreign = !seen.is_empty();
                    last = format!(
                        "no partition on {disk} is labelled {DATA_LABEL}; saw {}",
                        seen.join("; ")
                    );
                }
                n => {
                    // Two of them is a board that can't say which is its data: refused now, not waited on.
                    let names: Vec<&str> = hits.iter().map(|p| p.name.as_str()).collect();
                    return Err(DataRefusal::Other(format!(
                        "{n} partitions on {disk} are labelled {DATA_LABEL} ({}): refusing to guess",
                        names.join(", ")
                    )));
                }
            }
            self.ops.sleep(Duration::from_millis(100));
        }
        Err(if foreign {
            DataRefusal::Foreign(last)
        } else {
            DataRefusal::Other(last)
        })
    }

    /// The board overlay's marker in the live device tree: `(board, digest)`, or `None` when either
    /// property is missing. The tree is under `/proc`, which the boot mounted before this.
    fn live_overlay(&self) -> Option<(String, String)> {
        let read = |name: &str| {
            fs::read(self.env.at(&format!("proc/device-tree/lemnos/{name}")))
                .ok()
                .map(|bytes| {
                    String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\0')
                        .to_string()
                })
        };
        Some((read("lemnos,board")?, read("lemnos,overlay-sha256")?))
    }

    fn verify_boot_files(&self, slot: &str, manifest: &Manifest) -> Result<(), String> {
        // The slot's bay: the set its record is in, and each payload's stored length (the bay files
        // are padded to their fixed size, so only the stored bytes are hashed).
        // On raw NAND the files are still under `slots/<id>` (NAND/UBI bays are parked: the UBI
        // volume form is not on the bay layout), and no stored lengths are known there.
        let (dir, lengths) = if self.layout.ubi.is_some() {
            (format!("slots/{slot}"), Vec::new())
        } else {
            self.slot_bay(slot)
                .map_err(|e| format!("its boot files have no bay: {e}"))?
        };
        let (found, uboot) = self.with_boot_files(|read| {
            let found = bootcheck::check(&dir, &manifest.boot_files, &lengths, |path| read(path));
            let uboot =
                bootcheck::uboot_check(&dir, &manifest.boot_files, &lengths, |path| read(path));
            (found, uboot)
        })?;
        if found.is_empty() && uboot.is_none() {
            return Ok(());
        }
        let mut list: Vec<String> = found.iter().map(|m| m.to_string()).collect();
        list.extend(uboot);
        Err(format!(
            "its boot files don't match its manifest: {}",
            list.join("; ")
        ))
    }

    /// The boot partition's files, read through `f`: raw on a FAT boot partition (no mount). On raw
    /// NAND the UBIFS volume has no raw reader here, so it is read through its read-only mount:
    /// the one mount of the boot partition, and it is only read (see `docs/slots.md`).
    fn with_boot_files<T>(
        &self,
        f: impl FnOnce(&dyn Fn(&str) -> Result<Option<Vec<u8>>, String>) -> T,
    ) -> Result<T, String> {
        if self.layout.ubi.is_some() {
            self.mount_boot(false)?;
            let root = self.layout.boot.clone();
            let out = f(&|path| read_mounted(&root, path));
            self.unmount_boot();
            return Ok(out);
        }
        let (_, dev) = self.boot_dev().ok_or("no partition 1 on the boot disk")?;
        Ok(f(&|path| self.ops.read_boot_file(&dev, path)))
    }

    /// One boot file's bytes, `None` when it is not there or cannot be read.
    fn boot_text(&self, path: &str) -> Option<Vec<u8>> {
        match self.with_boot_files(|read| read(path)) {
            Ok(Ok(Some(bytes))) => Some(bytes),
            _ => None,
        }
    }

    /// Which boot record the partition holds: the NAND volume, the U-Boot file, the `file` record,
    /// else the Pi firmware's pointer files.
    fn record_form(&self) -> Record {
        if self
            .layout
            .ubi
            .as_ref()
            .is_some_and(|ubi| ubi.volume(ubi::RECORD_VOLUME).is_some())
        {
            Record::UbiVolume
        } else if self.boot_text(uboot_env::LOCATOR).is_some() {
            Record::UbootEnv
        } else if self.boot_text(uboot::RECORD_FILE).is_some() {
            Record::Uboot
        } else if self.boot_text(file::FILE).is_some() {
            Record::File
        } else {
            Record::Tryboot
        }
    }

    /// The U-Boot environment the boot record is in, and where the locator puts it. The locator is
    /// read raw from the boot partition (no mount). The GPT form finds the partition of the
    /// environment's type GUID on the boot disk; the device form opens the device it names. The two
    /// copies' geometry must fit the node. Refused by name otherwise, and nothing is written.
    fn uboot_env(&self) -> Result<(Box<dyn EnvDev>, Geometry), String> {
        let bytes = self.boot_text(uboot_env::LOCATOR).ok_or_else(|| {
            format!(
                "{} is not readable on the boot partition: this image has no U-Boot environment locator",
                uboot_env::LOCATOR
            )
        })?;
        let text =
            String::from_utf8(bytes).map_err(|_| format!("{} isn't text", uboot_env::LOCATOR))?;
        let place = Place::parse(&text)?;
        let node = match &place {
            Place::Gpt { .. } => {
                let disk = self.disk.get().ok_or("the boot disk isn't known")?;
                place.node(&self.env.dev.join(disk))
            }
            Place::Device { .. } => place.node(Path::new("")),
        };
        let (mut dev, bytes) = self
            .ops
            .open_uboot_env(&node)
            .map_err(|error| format!("the U-Boot environment's device: {error}"))?;
        let geometry = place.geometry(&mut *dev, bytes)?;
        Ok((dev, geometry))
    }

    /// Sets U-Boot environment variables, in one write of the inactive copy (`uboot_env::set`).
    fn uboot_env_set(&self, updates: &[(&str, Option<&str>)]) -> Result<(), String> {
        self.refuse_fat_env_on_gpt()?;
        let (mut dev, geometry) = self.uboot_env()?;
        uboot_env::set(&mut *dev, &geometry, updates)
    }

    /// Refuses a write of the GPT environment while the boot partition holds the FAT environment file
    /// U-Boot reads first (`uboot_env::refuse_if_fat_env`). The device form is not checked here.
    fn refuse_fat_env_on_gpt(&self) -> Result<(), String> {
        let bytes = self.boot_text(uboot_env::LOCATOR).ok_or_else(|| {
            format!(
                "{} is not readable on the boot partition",
                uboot_env::LOCATOR
            )
        })?;
        let text =
            String::from_utf8(bytes).map_err(|_| format!("{} isn't text", uboot_env::LOCATOR))?;
        if let Place::Gpt { .. } = Place::parse(&text)? {
            let (_, boot) = self.boot_dev().ok_or(
                "refusing to write the U-Boot environment on the GPT partition: the boot partition isn't known, so uboot.env can't be ruled out; nothing was written",
            )?;
            uboot_env::refuse_if_fat_env(&boot)?;
        }
        Ok(())
    }

    /// The bay of a slot on the boot partition (see [`Ops::slot_bay`]). Refused by name when the boot
    /// partition is not known.
    fn slot_bay(&self, slot: &str) -> Result<(String, Vec<(String, u64)>), String> {
        let (_, dev) = self
            .boot_dev()
            .ok_or("no partition 1 beside the data partition")?;
        self.ops.slot_bay(&dev, slot)
    }

    /// The boot partition's raw records and pointers, opened on its block node.
    fn open_raw(&self) -> Result<Box<dyn BootRaw>, String> {
        let (_, dev) = self.boot_dev().ok_or("no partition 1 on the boot disk")?;
        self.ops.open_boot(&dev)
    }

    /// The default slot's boot files do not match its manifest. When the default is the boot's own
    /// slot (not a trial), the previous slot's files match, and the Pi firmware's pointer files are
    /// there, the default pointer is moved to the previous by one raw sector write and the board
    /// restarts: the next boot starts the previous directly. A previous that does not match too
    /// means nothing can start: the board stays, reports both, and waits (no pointer is moved).
    fn boot_files_mismatch(&self, slot: &str, why: &str) -> String {
        let state = State::load(&self.layout);
        let previous = state.previous.clone();
        let form = self.record_form();
        if self.trial
            || slot != state.default
            || !valid_id(&previous)
            || previous == slot
            || !matches!(form, Record::Tryboot | Record::UbootEnv)
        {
            return self.fail(why);
        }
        let manifest = match fs::read_to_string(self.layout.manifest(&previous))
            .map_err(|e| e.to_string())
            .and_then(|text| Manifest::parse(&text).map_err(|e| e.to_string()))
        {
            Ok(manifest) => manifest,
            Err(error) => {
                return self.rescue(&format!(
                    "{why}; its previous {previous} has no readable manifest: {error}"
                ));
            }
        };
        if let Err(prev_why) = self.verify_boot_files(&previous, &manifest) {
            return self.rescue(&format!(
                "{why}; its previous {previous} doesn't match its manifest either: {prev_why}"
            ));
        }
        // The default moves by the form's own write: the Pi firmware's pointer sector, or the U-Boot
        // environment's `default` variable (one write of the inactive copy).
        let moved = match form {
            Record::UbootEnv => {
                // The environment names the default's bay too (`boot.cmd` reads only the environment).
                // The failed default's bay becomes `previous_bay`, as the Pi form's pointer switch
                // writes `previous.txt` (the driver's `set_default` does the same): both writers keep
                // default and previous consistent, and the failed slot's bay is protected only until
                // the next default switch replaces it.
                let bay_of = |dir: String| dir.rsplit('/').next().unwrap_or_default().to_string();
                match (self.slot_bay(&previous), self.slot_bay(slot)) {
                    (Ok((dir, _)), Ok((failed, _))) => {
                        let bay = bay_of(dir);
                        let failed = bay_of(failed);
                        if failed == bay {
                            self.uboot_env_set(&[
                                ("default", Some(previous.as_str())),
                                ("default_bay", Some(bay.as_str())),
                            ])
                        } else {
                            self.uboot_env_set(&[
                                ("previous_bay", Some(failed.as_str())),
                                ("default", Some(previous.as_str())),
                                ("default_bay", Some(bay.as_str())),
                            ])
                        }
                    }
                    (Err(error), _) | (_, Err(error)) => Err(error),
                }
            }
            _ => match self.open_raw() {
                Ok(mut raw) => raw.set_pointer(Pointer::Default, &previous),
                Err(error) => {
                    return self.rescue(&format!("{why}; the boot partition: {error}"));
                }
            },
        };
        if let Err(error) = moved {
            return self.rescue(&format!(
                "{why}; couldn't point the default at {previous}: {error}"
            ));
        }
        if self.state_writable() {
            let mut meta = Meta::load(&self.layout, slot);
            meta.set("FAILED", "yes");
            meta.set(
                "FAIL_REASON",
                &format!("its boot files don't match its manifest: {why}"),
            );
            if let Err(error) = meta.save(&self.layout, slot) {
                self.log(&format!("couldn't record the failure of {slot}: {error}"));
            }
            let mut next = state.clone();
            next.previous = slot.to_string();
            next.default = previous.clone();
            if let Err(error) = next.save(&self.layout) {
                self.log(&format!("couldn't save the state: {error}"));
            }
        }
        self.log(&format!(
            "slot {slot}'s boot files don't match its manifest: {why}; {previous} is the default now, restarting into it"
        ));
        self.restart(None);
        why.to_string()
    }
    /// On raw NAND: the UBI device once its volume `volume` shows up, for up to `wait`.
    fn find_volume(&self, device: &str, volume: &str) -> Result<Ubi, String> {
        let ubi = Ubi {
            sys: self.env.sys.clone(),
            dev: self.env.dev.clone(),
            device: device.to_string(),
        };
        let tries = (self.env.wait.as_millis() / 100).max(1);
        for _ in 0..tries {
            if ubi.volume(volume).is_some() {
                return Ok(ubi);
            }
            self.ops.sleep(Duration::from_millis(100));
        }
        Err(if ubi.present() {
            let names: Vec<String> = ubi.volumes().into_iter().map(|v| v.name).collect();
            format!(
                "{device} has no volume {volume}; it has {}",
                names.join(", ")
            )
        } else {
            format!("no UBI device {device}: is ubi.mtd= on the command line?")
        })
    }

    fn file_record(&self, args: &Args) -> Option<(String, bool, String)> {
        let (default, trial, left) =
            file::parse(&String::from_utf8_lossy(&self.boot_text(file::FILE)?));
        // A trial from this record needs its attempt written back before it boots, and this image
        // has no pre-created file to write it to: the trial never starts, and the default does.
        // A trial held back for a kernel gap takes no attempt until the daemon resolves it.
        let pick = if self.held() {
            FilePick::Default { clear: false }
        } else {
            file_pick(&trial, left)
        };
        match pick {
            FilePick::Trial { slot, .. } => self.log(&format!(
                "trial {slot} can't take an attempt: {}; booting the default",
                refused(file::FILE)
            )),
            FilePick::Default { clear } => {
                if clear {
                    self.log(&format!(
                        "the trial has no attempts left; {}",
                        refused(file::FILE)
                    ));
                }
            }
        }
        let slot = if default.is_empty() {
            args.slot.clone()
        } else {
            default.clone()
        };
        let roothash = if slot == args.slot {
            args.roothash.clone()
        } else {
            let cmdline = self
                .slot_bay(&slot)
                .ok()
                .and_then(|(dir, _)| self.boot_text(&format!("{dir}/cmdline.txt")))
                .unwrap_or_default();
            args.roothash_in(&String::from_utf8_lossy(&cmdline))
        };
        Some((slot, false, roothash))
    }

    fn tryboot_pass(&self) -> Option<String> {
        // A trial held back for a kernel gap takes no attempt until the daemon resolves it.
        if self.layout.ubi.is_some() || self.record_form() != Record::Tryboot || self.held() {
            return None;
        }
        let flag = fs::read(self.env.at(tryboot::TRIAL_FLAG)).unwrap_or_default();
        let started = flag == [0, 0, 0, 1];
        let mut raw = match self.open_raw() {
            Ok(raw) => raw,
            Err(error) => {
                self.foreign.set(started);
                self.log(&unreadable("the trial records", &error, started));
                return None;
            }
        };
        let trial = match raw.trial() {
            Ok(trial) => trial,
            Err(error) => {
                self.foreign.set(started);
                self.log(&unreadable("the trial", &error, started));
                return None;
            }
        };
        let counter = trial.as_ref().map(|t| t.attempts);
        match tryboot_pass(trial.is_some(), flag == [0, 0, 0, 1], counter) {
            TryPass::Boot => None,
            TryPass::Spend { left } => {
                let slot = trial.map(|t| t.slot).unwrap_or_default();
                match raw.set_trial(&slot, left) {
                    Ok(()) => {
                        self.log(&format!(
                            "trial {slot} takes an attempt, {left} left; restarting into it"
                        ));
                        self.clear_count_before_own_restart();
                        self.restart(Some(tryboot::RESTART_ARG));
                        Some(format!("restarting into trial {slot}"))
                    }
                    Err(error) => {
                        self.log(&format!(
                            "couldn't take an attempt from the trial: {error}; booting the default"
                        ));
                        None
                    }
                }
            }
            TryPass::Out => {
                self.log("the trial has no attempts left; booting the default");
                if let Err(error) = raw.clear_trial() {
                    self.log(&format!("couldn't clear the trial: {error}"));
                }
                None
            }
        }
    }

    /// The kernel's release, from `/proc`.
    fn release(&self) -> String {
        fs::read_to_string(self.env.at("proc/sys/kernel/osrelease"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    /// Whether sysfs shows a block device that is not a loop, RAM, UBI or device-mapper one: the
    /// storage the data partition is on.
    fn storage_present(&self) -> bool {
        fs::read_dir(self.env.sys.join("class/block")).is_ok_and(|dir| {
            dir.flatten().any(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                !["loop", "ram", "zram", "ubiblock", "dm-", "mtd"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            })
        })
    }

    /// What the kernel offers, read now.
    fn facts(&self, route: Route) -> kernel::Facts {
        let read = |path: &str| fs::read_to_string(self.env.at(path)).unwrap_or_default();
        let misc = kernel::misc(&read("proc/misc"));
        let dm_targets = if misc.iter().any(|name| name == "device-mapper") {
            match self.ops.dm_targets() {
                Ok(targets) => Some(targets),
                Err(error) => {
                    self.log(&format!("device-mapper's targets: {error}"));
                    None
                }
            }
        } else {
            None
        };
        kernel::Facts {
            filesystems: kernel::filesystems(&read("proc/filesystems")),
            misc,
            drivers: kernel::drivers(&read("proc/devices")),
            crypto: kernel::crypto(&read("proc/crypto")),
            dm_targets,
            ubi: route == Route::Nand && self.layout.ubi.as_ref().is_some_and(|ubi| ubi.present()),
        }
    }

    /// The kernel check, before any attempt is taken or any record written. Every absent piece
    /// is named on the console. When a required one is absent the boot can't carry on, and the
    /// reason is returned: see [`Boot::kernel_gap`].
    fn check_kernel(&self, route: Route) -> Option<String> {
        let gaps = kernel::missing(route, &self.facts(route));
        for piece in &gaps {
            self.log(&piece.message());
        }
        let why: Vec<String> = gaps
            .iter()
            .filter(|piece| piece.required)
            .map(|piece| piece.message())
            .collect();
        if why.is_empty() {
            None
        } else {
            Some(self.kernel_gap(&why.join("; ")))
        }
    }

    /// The boot can't carry on for the kernel. Nothing is spent and no slot is failed: the kernel
    /// is the board's, and the slot isn't at fault. A trial's boot gives back the attempt the
    /// boot that started it took, and holds the trial (its reason is kept on the boot partition,
    /// where the daemon reads it). The default slot is opened through the same chain, so the
    /// boot waits and restarts as it does when nothing can start.
    fn kernel_gap(&self, why: &str) -> String {
        let Some(form) = self.trial_in_effect() else {
            return self.rescue(why);
        };
        self.hold_trial(form, why);
        self.save_log();
        self.log("the trial can't start on this kernel; restarting into the default slot");
        self.restart(None);
        why.to_string()
    }

    /// The trial this boot is, and which boot record holds it, when there is one: the firmware's
    /// tryboot flag, a `file` record's trial with attempts left, or a U-Boot or UBI record's trial
    /// with attempts.
    fn trial_in_effect(&self) -> Option<Record> {
        let flag = fs::read(self.env.at(tryboot::TRIAL_FLAG)).unwrap_or_default();
        if flag == [0, 0, 0, 1] {
            return Some(Record::Tryboot);
        }
        let form = self.record_form();
        match form {
            Record::File => {
                let text = self.boot_text(file::FILE).unwrap_or_default();
                let (_, trial, left) = file::parse(&String::from_utf8_lossy(&text));
                (!trial.is_empty() && left > 0).then_some(Record::File)
            }
            Record::UbootEnv | Record::Uboot | Record::UbiVolume => self
                .record_now(form)
                .filter(|(trial, left)| !trial.is_empty() && *left > 0)
                .map(|_| form),
            Record::Tryboot => None,
        }
    }

    /// The trial and attempts a U-Boot or UBI record holds now.
    fn record_now(&self, form: Record) -> Option<(String, u8)> {
        let text = match form {
            Record::UbootEnv => {
                let (mut dev, geometry) = self.uboot_env().ok()?;
                let (_, vars) = uboot_env::load(&mut *dev, &geometry).ok()??;
                let get = |name: &str| {
                    vars.iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.clone())
                        .unwrap_or_default()
                };
                let left = get("trial_attempts").parse::<u8>().unwrap_or(0);
                return Some((get("trial"), left.min(MAX_ATTEMPTS)));
            }
            Record::Uboot => {
                String::from_utf8_lossy(&self.boot_text(uboot::RECORD_FILE)?).into_owned()
            }
            Record::UbiVolume => {
                let device = self.layout.ubi.as_ref()?;
                String::from_utf8_lossy(&device.read(ubi::RECORD_VOLUME).ok()?).into_owned()
            }
            Record::Tryboot | Record::File => return None,
        };
        let record = uboot::Record::parse(&text);
        Some((record.trial, record.attempts))
    }

    /// Gives back the attempt a trial's boot took and keeps the reason on the boot partition. A
    /// `tryboot` or `file` trial stays in its record, held. A U-Boot or UBI record is withdrawn
    /// instead (its trial cleared): the loader takes an attempt for every trial start, and can't
    /// be told to wait.
    fn hold_trial(&self, form: Record, why: &str) {
        match form {
            Record::Tryboot => {
                let result = self.open_raw().and_then(|mut raw| {
                    let trial = raw.trial().map_err(|e| e.to_string())?;
                    let Some(trial) = trial else {
                        return Ok(());
                    };
                    let left = (trial.attempts + 1).min(self.trial_attempts());
                    raw.set_trial(&trial.slot, left).map_err(|e| e.to_string())
                });
                if let Err(error) = result {
                    self.log(&format!("couldn't give the attempt back: {error}"));
                }
            }
            Record::File => {}
            // The loader takes an attempt for every trial start and can't be told to wait, so the
            // trial is withdrawn from U-Boot's environment (one write of the inactive copy).
            Record::UbootEnv => {
                if let Err(error) = self.uboot_env_set(&[("trial", None), ("trial_attempts", None)])
                {
                    self.log(&format!("the trial is not withdrawn: {error}"));
                }
            }
            Record::Uboot | Record::UbiVolume => {
                self.log(&format!(
                    "the trial is not withdrawn: {}",
                    refused(uboot::RECORD_FILE)
                ));
            }
        }
        self.keep_reason(why);
        self.log(&format!("held: {why}"));
    }

    /// Keeps the held trial's reason in the pre-created reason record, raw. A missing record or a
    /// failed write is named on the kernel log: the boot goes on, and the next boot finds no hold.
    fn keep_reason(&self, why: &str) {
        let result = self.open_raw().and_then(|mut raw| raw.set_reason(why));
        if let Err(error) = result {
            self.log(&format!("the reason isn't kept: {error}"));
        }
    }

    /// Whether the boot partition holds a kernel-gap reason: a held trial takes no attempt.
    fn held(&self) -> bool {
        self.open_raw()
            .and_then(|mut raw| raw.reason())
            .ok()
            .flatten()
            .is_some_and(|reason| reason.trim_start().starts_with(KERNEL_GAP))
    }

    fn run(&mut self, cmdline: &str) -> String {
        let args = match Args::parse(cmdline) {
            Ok(args) => args,
            Err(error) => return self.rescue(&error),
        };
        self.slot = args.slot.clone();
        let _ = self
            .serial
            .set(machine_id::serial_from_cmdline(cmdline, &args.prefix));
        let on_nand = Ubi {
            sys: self.env.sys.clone(),
            dev: self.env.dev.clone(),
            device: UBI_DEVICE.into(),
        }
        .present();
        let (fstype, opts, data_dev) = if on_nand {
            match self.find_volume(UBI_DEVICE, ubi::DATA_VOLUME) {
                Ok(ubi) => {
                    self.layout.ubi = Some(ubi);
                    if let Some(why) = self.check_kernel(Route::Nand) {
                        return why;
                    }
                    (
                        "ubifs",
                        "noatime",
                        PathBuf::from(format!("{UBI_DEVICE}:{}", ubi::DATA_VOLUME)),
                    )
                }
                Err(seen) => {
                    self.log(&seen);
                    return self
                        .rescue(&format!("no data volume {UBI_DEVICE}:{}", ubi::DATA_VOLUME));
                }
            }
        } else {
            // The boot disk is found first, so a kernel gap held as a trial can reach the boot
            // partition's record; the kernel gap is still named before any slot is opened.
            let disk = self.boot_disk(&args);
            if let Ok(disk) = &disk {
                let _ = self.disk.set(disk.clone());
            }
            if let Some(why) = self.check_kernel(Route::Stock) {
                return why;
            }
            let disk = match disk {
                Ok(disk) => disk,
                Err((why, waited)) => {
                    self.log(&why);
                    // No block device at all is the kernel's gap, named as one; after the wait it
                    // may as well be a disk slower than the bound, and the line says both.
                    if !self.storage_present() {
                        if waited {
                            return self.rescue(&format!(
                                "no block device came up in {} s: the kernel lacks CONFIG_MMC_BLOCK \
                                 (or CONFIG_BLK_DEV_NVME), or the disk is slower than BOOT_DISK_WAIT",
                                self.env.disk_wait.as_secs()
                            ));
                        }
                        return self.rescue(&kernel::storage_message());
                    }
                    return self.rescue(&format!("the boot disk: {why}"));
                }
            };
            self.log(&format!("the boot disk is {disk}"));
            let data = match self.find_data() {
                Ok(part) => {
                    // The baseline is set here, on the first boot of a Lemnos disk, before anything can fail.
                    match self.since_good() {
                        Err(error) => {
                            self.log(&format!("the restart baseline can't be kept: {error}"));
                        }
                        Ok(Some(since)) if args.loop_return => {
                            if let Some(why) = self.loop_return(since) {
                                return why;
                            }
                        }
                        Ok(_) => {}
                    }
                    part
                }
                Err(DataRefusal::Foreign(seen)) => {
                    self.log(&seen);
                    return self.refuse_foreign(&disk);
                }
                Err(DataRefusal::Other(seen)) => {
                    let seen = if self.storage_present() {
                        seen
                    } else {
                        kernel::storage_message()
                    };
                    self.log(&seen);
                    return self.rescue(&format!("no data partition: {seen}"));
                }
            };
            let data_dev = self.env.dev.join(&data.name);
            self.data = Some(data);
            if let Some(why) = self.tryboot_pass() {
                return why;
            }
            let mut opts = "noatime,errors=remount-ro";
            if partition::head(&data_dev).is_some_and(|head| partition::ext_has_errors(&head)) {
                self.log("the data partition's filesystem records errors; mounting it read-only: repair it off the board");
                opts = "ro,noatime";
            }
            ("ext4", opts, data_dev)
        };
        if let Err(error) = self.ops.mount(fstype, opts, &data_dev, &self.layout.data) {
            return self.rescue(&format!(
                "can't mount the data partition {}: {error}",
                data_dev.display()
            ));
        }
        self.data_mounted.set(true);
        self.data_writable.set(!opts.starts_with("ro"));

        let mut roothash = args.roothash.clone();
        let mut file_trial = false;
        if let Some((slot, trial, hash)) = self.file_record(&args) {
            self.slot = slot;
            file_trial = trial;
            roothash = hash;
        }
        if !valid_id(&self.slot) {
            let slot = core::mem::take(&mut self.slot);
            return self.rescue(&format!("{slot:?} isn't a slot id"));
        }
        let slot = self.slot.clone();
        let state = State::load(&self.layout);
        let flag = fs::read(self.env.at(tryboot::TRIAL_FLAG)).unwrap_or_default();
        self.trial = flag == [0, 0, 0, 1]
            || file_trial
            || (!state.default.is_empty() && slot != state.default);
        if self.trial {
            self.mark("trial-init", &format!("{slot}\n"));
            self.loader_fell_back(&slot, &state);
        }

        // The switch's policy, as the boot side applies it. An unverified trial is refused (the
        // default starts instead). The default always starts: a board must come up. When it is
        // unverified the start is recorded, so the driver reports it.
        let meta = Meta::load(&self.layout, &slot);
        let verified =
            signing::recorded(meta.get("SIGNATURE"), meta.get("SIGNED")) == signing::VERIFIED;
        if signing::security_on(&self.layout) && !verified {
            if self.trial {
                return self.fail(&format!(
                    "{slot} is not signed by a key this board trusts, and this board takes only those"
                ));
            }
            self.log(&format!("starting the default slot {slot} although it is not signed by a key this board trusts"));
            if self.state_writable() {
                let _ = store::replace(
                    &self.layout.marker(BOOT_UNVERIFIED),
                    format!("{slot}\n").as_bytes(),
                );
            }
        } else if self.state_writable() {
            let _ = fs::remove_file(self.layout.marker(BOOT_UNVERIFIED));
        }
        let manifest_path = self.layout.manifest(&slot);
        let manifest = match fs::read_to_string(&manifest_path) {
            Ok(text) => match Manifest::parse(&text) {
                Ok(manifest) => manifest,
                Err(error) => return self.fail(&format!("its manifest: {error}")),
            },
            Err(_) => return self.fail(&format!("no manifest {}", manifest_path.display())),
        };
        if manifest.id != slot {
            return self.fail(&format!("its manifest is for slot {}", manifest.id));
        }
        if roothash.is_empty() {
            return self.fail(&format!("no {}.roothash on its command line", args.prefix));
        }
        if manifest.verity.root_hash != roothash {
            return self.fail("its manifest's root hash isn't the one on its command line");
        }
        let image = match &self.layout.ubi {
            Some(ubi) => PathBuf::from(format!("{}:{}", ubi.device, ubi::image_volume(&slot))),
            None => self.layout.image(&slot),
        };
        match self.layout.image_size(&slot) {
            None => return self.fail(&format!("no image {}", image.display())),
            Some(size) if size != manifest.image_size => {
                return self.fail(&format!(
                    "the image is {size} bytes, its manifest says {}: damaged or cut short",
                    manifest.image_size
                ));
            }
            Some(_) => {}
        }
        if let Err(why) = self.verify_boot_files(&slot, &manifest) {
            return self.boot_files_mismatch(&slot, &why);
        }
        // The board overlay the firmware should have loaded: its marker is in the live tree. The
        // firmware drops a missing overlay without a word, so an absent or foreign marker is a
        // named failure of this boot, not a silent boot of the base tree.
        if let Some(overlay) = &manifest.overlay {
            let live = self.live_overlay();
            let live = live.as_ref().map(|(b, d)| (b.as_str(), d.as_str()));
            if let Some(why) = bootcheck::overlay_mismatch(overlay, live) {
                return self.fail(&why);
            }
        }
        let release = self.release();
        if !manifest.kernel.is_empty() && manifest.kernel != release {
            return self.fail(&format!(
                "it was built for kernel {}, and this is {release}",
                manifest.kernel
            ));
        }
        let image = match &self.layout.ubi {
            Some(ubi) => match self.ops.ubi_block(ubi, &ubi::image_volume(&slot)) {
                Ok(node) => node,
                Err(error) => {
                    return self.fail(&format!(
                        "no block device over {}: {error}",
                        image.display()
                    ));
                }
            },
            None => image,
        };
        let dm = match self.ops.open_verity(&image, "slot", &manifest.verity) {
            Ok(dm) => dm,
            Err(error) => return self.fail(&format!("dm-verity refused the image: {error}")),
        };
        let new_root = self.env.at("newroot");
        if let Err(error) = self.ops.mount("erofs", "ro", Path::new(&dm), &new_root) {
            // The step and the kernel's own answer (`<text> (os error N)`: EINVAL or EOPNOTSUPP when the
            // kernel lacks the image's decompressor).
            return self.fail(&format!(
                "can't mount the root image {dm} as erofs, read-only: {error}"
            ));
        }
        // lemnosd is the watchdog's next feeder: a root that can't start it would end in a silent
        // watchdog reset, so it is refused here, by name, like any other bad slot.
        match root_check::check(&new_root) {
            Ok(how) => self.log(&format!("the slot's root can start lemnosd ({how})")),
            Err(missing) => {
                self.ops.umount(&new_root);
                return self.fail(&format!(
                    "the slot's root can't start lemnosd, which feeds the watchdog after this: {missing}"
                ));
            }
        }
        self.grow_data(&args);
        self.apply_data_restore();
        self.give_state_dirs(&new_root);
        let moved_data = new_root.join("data");
        if let Err(error) = self.ops.move_mount(&self.layout.data, &moved_data) {
            self.ops.umount(&new_root);
            return self.fail(&format!(
                "can't move the data partition into the slot (no /data in the image?): {error}"
            ));
        }
        self.data_mounted.set(false);
        // From here the data partition is inside the new root.
        self.layout.data = moved_data;
        self.mark("booted", &format!("{slot}\n"));
        if let Some(Ok(serial)) = self.serial.get()
            && !serial.is_empty()
        {
            self.mark("board-serial", &format!("{serial}\n"));
        }
        if self.trial {
            self.mark("trial-started", &format!("{slot}\n"));
        }
        self.log(&format!(
            "starting slot {slot} ({} {}{})",
            manifest.product,
            manifest.version,
            if self.trial { ", on trial" } else { "" }
        ));
        self.bind_machine_id(&new_root);
        match self.ops.switch_root(&new_root) {
            Ok(()) => String::new(),
            Err(error) => self.rescue(&format!("switch_root: {error}")),
        }
    }
}

#[cfg(test)]
mod tests;
