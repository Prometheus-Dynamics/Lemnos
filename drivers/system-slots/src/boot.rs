//! The boot side: which slot the firmware starts, and each slot's files on the boot partition.
//!
//! What tells the boot loader which slot to start is behind [`BootRecord`]. [`Tryboot`] is the
//! Raspberry Pi firmware's form, which the board's boot chain uses: `config.txt` includes
//! `default.txt` and `tryboot.txt` includes `trial.txt`, each one line `os_prefix=slots/<id>/`,
//! and a restart with the argument `0 tryboot` reads `tryboot.txt` once. [`FileRecord`] is one
//! file, `boot-record`, with a `default=` and a `trial=` line, for a boot loader that reads it.
//!
//! A slot's boot directory (`slots/<id>/` on the boot partition) is kept on the data partition
//! too, by content ([`put`]). Only the slots that may be booted next keep a directory on the
//! boot partition: the running, default, previous and trial ones ([`evict`]). A directory goes
//! onto the boot partition ([`stage`]) before a pointer names it, and others come off only after
//! the pointers are written, so a power cut at any point leaves the old pointers with their
//! directories or the new ones with theirs.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lemnos_restart::client::{Client, Pending, Progress};

use sha2::{Digest, Sha256};

use lemnos_slot_store::boot_raw::{Boot, BootRaw, Ownership, Pointer};
use lemnos_slot_store::records;

use crate::store::{Layout, replace, sync_dir};

/// Tells the boot loader which slot to start.
///
/// A trial is a slot the loader starts for the boots its attempts allow ([`BootRecord::set_trial`]).
/// Each trial boot takes one attempt before the trial starts (the loader does it: the script, or
/// `lemnos-slot-init` for the other forms), so a boot that never reaches the daemon uses one up.
/// The refusal for an operation whose effect is the boot loader reading the record (a switch, a trial,
/// an attempt that must be counted, a demotion): `Unsupported`, with the reason's sentence, when trial
/// updates are unavailable on `record`. Checked before anything is written. Operations that only remove
/// what the driver recorded (clearing a trial, stopping one) and the install (bays only) don't call it.
pub(crate) fn loader_reads_record(record: &dyn BootRecord) -> io::Result<()> {
    match record.trial_updates() {
        crate::uboot::TrialUpdates::Available => Ok(()),
        crate::uboot::TrialUpdates::Unavailable(why) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            why.reason.sentence(),
        )),
    }
}

/// One install's payload write, stepped a call per tick by the driver (see
/// [`BootRecord::payload_begin`]). `step` returns `Ok(true)` once the payloads are committed; until
/// then the install is still in progress and nothing is a pointer's yet.
pub trait PayloadRun: Send {
    /// Writes in pieces until the tick's budget is spent (one piece at least). `Ok(true)` once the
    /// payloads are committed.
    fn step(&mut self, budget: &mut crate::budget::Budget<'_>) -> io::Result<bool>;
}

/// A payload write that finished when it began (see [`BootRecord::payload_begin`]).
struct Written;

impl PayloadRun for Written {
    fn step(&mut self, _budget: &mut crate::budget::Budget<'_>) -> io::Result<bool> {
        Ok(true)
    }
}

/// A bay writer, stepped (see [`lemnos_slot_store::boot_raw::Payloads`]): the `tryboot` form's and
/// the U-Boot environment form's.
pub(crate) struct Stepped(pub(crate) lemnos_slot_store::boot_raw::Payloads);

impl PayloadRun for Stepped {
    fn step(&mut self, budget: &mut crate::budget::Budget<'_>) -> io::Result<bool> {
        loop {
            let piece = budget.piece();
            let sectors = (piece / 512).max(1) as u64;
            let step = self.0.step_sectors(sectors).map_err(io::Error::other)?;
            budget.spend(piece);
            match step {
                lemnos_slot_store::bays::Step::Done => return Ok(true),
                lemnos_slot_store::bays::Step::Wait => return Ok(false),
                lemnos_slot_store::bays::Step::More if budget.spent() => return Ok(false),
                lemnos_slot_store::bays::Step::More => {}
            }
        }
    }
}

pub trait BootRecord: Send {
    /// The slot every ordinary boot starts.
    fn set_default(&mut self, id: &str) -> io::Result<()>;
    /// Makes `id` the trial, with `attempts` boots allowed to start it, from the next boot.
    fn set_trial(&mut self, id: &str, attempts: u8) -> io::Result<()>;
    /// The pending trial and its attempts left, `None` when the loader holds no trial.
    fn pending(&self) -> io::Result<Option<(String, u8)>>;
    /// Sets the pending trial's attempts left (nothing when none is pending).
    fn set_attempts(&mut self, attempts: u8) -> io::Result<()>;
    /// Takes the trial out: the next boot is the default's.
    fn clear_trial(&mut self) -> io::Result<()>;
    /// Restarts the board, into whatever the loader starts first.
    fn restart(&mut self) -> io::Result<()>;
    /// Why the boot partition's `config.txt` cannot select the default, `None` when it can (or the record
    /// keeps none). Read only: the driver shows it in its health and `list`.
    fn config_refusal(&self) -> Option<&'static str> {
        None
    }
    /// Whether the boot records are this system's (see [`Ownership`]). Read only. Only the `tryboot`
    /// form can find another system's: its records are files the image builder places, and a
    /// partition without them at their sizes is another system's. The other forms keep their record
    /// where only this system writes it, so they are always ours.
    fn ownership(&self) -> Ownership {
        Ownership::Ours
    }
    /// Whether a trial can be recorded and started on this board (see [`crate::uboot::TrialUpdates`]).
    /// Only the `uboot` record can say no; the others always can.
    fn trial_updates(&self) -> crate::uboot::TrialUpdates {
        crate::uboot::TrialUpdates::Available
    }
    /// Writes a slot's five payloads (`ROLES` order) into a free bay set and commits its record. No
    /// pointer moves: the default and trial switches are separate calls. Nothing on the boot partition
    /// is written at file level.
    /// The files the boot partition declares beyond the five roles (firmware overlays and firmware
    /// files, their paths under a set, in the layout's order) and its firmware config digest: what a bundle's boot files and `boot.config` must match.
    /// A form with no bays declares none.
    fn declared(&self) -> io::Result<(Vec<String>, Option<String>)> {
        Ok((Vec::new(), None))
    }
    fn install(&self, slot: &str, payloads: &[&[u8]]) -> io::Result<()>;
    /// Starts writing a slot's payloads (the five roles, then the overlays) into a bay, to be stepped by
    /// the driver's ticks. A form with bays it can step overrides this; the default writes them in this
    /// one call with [`BootRecord::install`]. Refusals come here, before any write.
    fn payload_begin(&self, slot: &str, payloads: Vec<Vec<u8>>) -> io::Result<Box<dyn PayloadRun>> {
        let refs: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
        self.install(slot, &refs)?;
        Ok(Box::new(Written))
    }
    /// Frees the slot's bay by its record alone. A bay a pointer names is refused.
    fn free(&self, slot: &str) -> io::Result<()>;
    /// The episodes recorded against a slot: kept on the raw boot records, so only the `tryboot`
    /// form has them. The other forms refuse by name.
    fn episodes(&self) -> io::Result<Option<(String, u8)>> {
        Err(no_episodes())
    }
    /// Records `episodes` against `slot`.
    fn set_episodes(&mut self, _slot: &str, _episodes: u8) -> io::Result<()> {
        Err(no_episodes())
    }
    /// Clears the episodes record.
    fn clear_episodes(&mut self) -> io::Result<()> {
        Err(no_episodes())
    }
    /// The restart count of the U-Boot form (`lemnos_restarts`, the boots attempted since the last good
    /// boot): kept in U-Boot's environment, so only that form has one. `None` when unset.
    fn restarts(&self) -> io::Result<Option<u8>> {
        Err(no_restarts())
    }
    /// Keeps the restart count (`lemnos_restarts`).
    fn set_restarts(&mut self, _restarts: u8) -> io::Result<()> {
        Err(no_restarts())
    }
    /// The restart baseline (M36b): the firmware count the last good boot started from, `None` when
    /// unknown. Only the `tryboot` form keeps one; the others refuse by name.
    fn baseline(&self) -> io::Result<Option<u32>> {
        Err(no_baseline())
    }
    /// Keeps `count` as the restart baseline, written before the good boot's count clear.
    fn set_baseline(&mut self, _count: u32) -> io::Result<()> {
        Err(no_baseline())
    }
    /// Adds what this boot loader needs to a slot's boot directory `dir` at install, before it
    /// is kept: `cmdline` is the slot's kernel command line.
    fn prepare(&self, _dir: &Path, _id: &str, _cmdline: &str) -> io::Result<()> {
        Ok(())
    }
    /// Keeps the default slot's boot files where the boot loader looks when it can't read the
    /// record: at the boot partition's root.
    fn fallback_copy(&self, _layout: &Layout, _id: &str) -> io::Result<()> {
        Ok(())
    }
    /// The bay of a slot's boot files: the set's directory and each payload's stored length, from
    /// the set's record (the every-boot check). A form with no bays yet (the NAND volume and the file
    /// form: NAND/UBI bays are parked) reads the files under `slots/<id>`, with no stored lengths.
    fn slot_bay(&self, id: &str) -> io::Result<(String, Vec<(String, u64)>)> {
        Ok((format!("slots/{id}"), Vec::new()))
    }
}

fn no_restarts() -> io::Error {
    io::Error::other(
        "the restart count is kept in U-Boot's environment, which this boot record form doesn't have",
    )
}

fn no_episodes() -> io::Error {
    io::Error::other(
        "the episodes are kept on the boot partition's raw records, which this boot record form doesn't have",
    )
}

/// The boot loader keeps no restart baseline (only the `tryboot` form does, on its boot records).
fn no_baseline() -> io::Error {
    io::Error::other("this boot loader keeps no restart baseline")
}

/// The boot partition's copy of a trial's reason: the pre-created reason record (`reason.rec`),
/// one raw sector write on the partition's node. The driver writes it when the state directory
/// can't hold the reason at a deadline restart, and reads it at the next start, when the state has
/// no reason of its own. The loader never reads it, so it can't change what boots. Nothing mounts
/// the partition for it, and a missing record refuses the write by name.
pub fn write_reason(node: &Result<PathBuf, String>, reason: &str) -> io::Result<()> {
    let node = node.as_ref().map_err(|why| io::Error::other(why.clone()))?;
    let text = reason.replace(['\n', '\r'], " ");
    lemnos_slot_store::boot_raw::open_records(node)
        .and_then(|mut raw| raw.set_reason(&text))
        .map_err(io::Error::other)
}

/// The reason kept on the boot partition, if there is one.
pub fn read_reason(node: &Result<PathBuf, String>) -> Option<String> {
    let node = node.as_ref().ok()?;
    let mut raw = lemnos_slot_store::boot_raw::open_records(node).ok()?;
    raw.reason()
        .ok()
        .flatten()
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
}

/// Forgets the reason kept on the boot partition. Never fails: a stale copy is only ever read
/// when the state has no reason, and it is cleared again at each resolution.
pub fn clear_reason(node: &Result<PathBuf, String>) {
    let _ = write_reason(node, "");
}

/// The check lemnosd makes before its own restarts, and on a slow period (see
/// [`crate::boot_guard`]). Called with `true` before a restart: an `Err` refuses the restart. With
/// `false` on a slow period, its `Ok` carries a note of what it did.
#[derive(Clone)]
pub struct Check(pub Arc<dyn Fn(bool) -> Result<Option<String>, String> + Send + Sync>);

impl fmt::Debug for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Check")
    }
}

/// The slow period's look at the boot files ([`crate::boot_guard::look`]), over a record of its own:
/// it reads every boot file of the default, so the driver runs it on a thread of its own and the tick
/// only takes its answer.
#[derive(Clone)]
pub struct Look(pub Arc<dyn Fn() -> crate::boot_guard::Seen + Send + Sync>);

impl fmt::Debug for Look {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Look")
    }
}

/// How long a restart's call waits for the helper to say the system is stopping before it
/// returns, leaving the rest to the tick (see [`Watch`]).
const SETTLE: Duration = Duration::from_millis(300);

/// A restart the helper accepted whose outcome had not come when its call returned. The driver's
/// tick reads it: a restart that failed after all disarms the trial and says why.
#[derive(Clone, Default)]
pub struct Watch(Arc<Mutex<Option<Pending>>>);

impl fmt::Debug for Watch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Watch")
    }
}

impl Watch {
    /// Whether an outcome is still to come.
    pub fn waiting(&self) -> bool {
        self.0.lock().map(|p| p.is_some()).unwrap_or(false)
    }

    /// What came of the restart, read without waiting: `None` while nothing is pending or nothing
    /// has been said yet; `Some(Err)` with the reason when it failed after all.
    pub fn outcome(&self) -> Option<Result<(), String>> {
        let mut slot = self.0.lock().ok()?;
        let progress = slot.as_mut()?.poll();
        match progress {
            Progress::Waiting => None,
            Progress::Stopping => {
                *slot = None;
                Some(Ok(()))
            }
            Progress::Failed(why) => {
                *slot = None;
                Some(Err(why))
            }
        }
    }

    fn keep(&self, pending: Pending) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(pending);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Restarter {
    /// The restart helper's socket (`restart_socket`): a root service beside the daemon that
    /// restarts the board through the service manager, or through BusyBox's init (see
    /// `packaging/README.md`, "The restart helper").
    pub socket: PathBuf,
    /// Checked before the restart runs: a refused check means no restart.
    pub check: Option<Check>,
    /// The outcome of an accepted restart, when it came after the call.
    pub watch: Watch,
    /// A test's stand-in, kept with the restarter: a stand-in removes its own socket directory when it drops.
    #[cfg(test)]
    pub(crate) keep: Option<test_restart::Keep>,
}

impl Restarter {
    /// Restarts through the helper at `socket`, with no check of the boot files.
    pub fn helper(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            check: None,
            watch: Watch::default(),
            #[cfg(test)]
            keep: None,
        }
    }

    /// Whether a restart would be accepted, before anything is written: the helper answers a
    /// check through the same socket and the same service manager (or init) as the restart. `Err`
    /// says why not.
    pub fn ready(&self) -> Result<(), String> {
        self.client().check()
    }

    fn client(&self) -> Client {
        Client {
            socket: self.socket.clone(),
        }
    }

    /// Runs the restart, after the boot-file check. `Ok` once the restart is under way or was
    /// accepted and is still to say more (read through [`Restarter::watch`]); `Err` with the reason
    /// when it was refused or failed.
    pub fn run(&self) -> io::Result<()> {
        if let Some(check) = &self.check {
            (check.0)(true).map_err(io::Error::other)?;
        }
        let mut pending = self.client().reboot().map_err(io::Error::other)?;
        match pending.wait_for(SETTLE) {
            Progress::Stopping => Ok(()),
            Progress::Failed(why) => Err(io::Error::other(why)),
            Progress::Waiting => {
                self.watch.keep(pending);
                Ok(())
            }
        }
    }
}

/// Restarters for tests, through the helper's real protocol on a real socket.
#[cfg(test)]
pub(crate) mod test_restart {
    use super::{Restarter, Watch};
    use lemnos_restart::stand_in::{Manager, StandIn};
    use std::sync::Arc;
    use std::time::Duration;

    /// A stand-in that a restarter keeps alive. The stand-in removes its socket directory when it drops, so a
    /// restarter that outlives its helper's owner would find no socket.
    #[derive(Clone)]
    pub(crate) struct Keep(#[allow(dead_code)] Arc<StandIn>);

    impl std::fmt::Debug for Keep {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Keep(..)")
        }
    }

    /// A helper in its own short scratch directory (removed when the stand-in drops) whose service
    /// manager answers as `manager`.
    pub(crate) fn helper(manager: Manager) -> (Restarter, StandIn) {
        let place = lemnos_socket_dir::scratch_dir().unwrap();
        let stand = StandIn::start_owned(place, manager, Duration::from_millis(200)).unwrap();
        let restarter = Restarter {
            socket: stand.socket.clone(),
            check: None,
            watch: Watch::default(),
            keep: None,
        };
        (restarter, stand)
    }

    /// A restarter whose restart is under way at once. Its helper lives as long as the restarter does.
    pub(crate) fn stops() -> Restarter {
        let (mut restarter, stand) = helper(Manager::Stops);
        restarter.keep = Some(Keep(Arc::new(stand)));
        restarter
    }

    /// A restarter with no helper behind it: the socket is not there.
    pub(crate) fn absent() -> Restarter {
        Restarter::helper("/nonexistent/lemnos-restart.sock")
    }
}

/// The Raspberry Pi firmware's `os_prefix` files. A trial is `trial.txt` with its attempts in
/// `trial-attempts` beside it: the firmware has no counter of its own, so the default slot's
/// `lemnos-slot-init` takes one from it before each trial boot (see `docs/slots.md`).
#[derive(Debug, Clone)]
pub struct Tryboot {
    /// The board file's `boot` setting. The tryboot record never reads or writes through a mount:
    /// its pointers and records are raw sectors on `node`, so the boot partition need not be mounted.
    pub boot: PathBuf,
    /// The boot partition's block node, where the pointers and the trial record are written, one
    /// raw sector at a time: found from the boot chain's source and the board's `boot_sources`
    /// (see `lemnos_slot_store::disk`). The reason it is not known is kept, and its writes are
    /// refused by that reason.
    pub node: Result<PathBuf, String>,
    pub restarter: Restarter,
}

impl Tryboot {
    /// The boot partition's raw records and pointers, opened on its node. Refused by name when the
    /// node is not known.
    fn raw(&self) -> io::Result<Boot> {
        let node = self.node.as_ref().map_err(|why| {
            io::Error::other(format!(
                "the boot partition's device isn't known ({why}): its pointers can't be written"
            ))
        })?;
        Boot::open(node).map_err(io::Error::other)
    }
}

impl Tryboot {
    /// Refuses slot setup on a boot partition whose `config.txt` lacks the select lines (see
    /// `firmware::check_config_text`). Read only: a board's config.txt is never edited here.
    fn config_refusal_now(&self) -> Option<&'static str> {
        // Another system's records, or ones that can't be read to say whose: `foreign` says so, and
        // nothing here is ours to open for writing.
        if !matches!(self.ownership(), Ownership::Ours) {
            return None;
        }
        // A record that can't be opened is said, never passed over: nothing on it can be written.
        let Ok(mut raw) = self.raw() else {
            return Some(RECORD_UNREACHABLE);
        };
        match raw.config_text() {
            Ok(text) => lemnos_slot_store::firmware::config_refusal(&text),
            Err(_) => Some(CONFIG_UNREADABLE),
        }
    }

    fn config_ready(&self) -> io::Result<()> {
        let text = self.raw()?.config_text().map_err(io::Error::other)?;
        lemnos_slot_store::firmware::check_config_text(&text).map_err(io::Error::other)
    }
}

/// Why the boot partition's records can't be opened (the node isn't known, the daemon's user can't
/// open it and the root phase handed nothing over, or it was handed over read only): static, for the
/// driver's health; `info` and the refused call's error carry the detail.
pub const RECORD_UNREACHABLE: &str = "record-unreachable: the boot partition's records can't be opened for writing, so no slot can be switched, tried or confirmed";

/// Why `config.txt` cannot be read from the boot partition (static: the driver's health carries it).
const CONFIG_UNREADABLE: &str = "config.txt cannot be read from the boot partition: Lemnos never edits it, so no slot is set up until it can be read";

impl BootRecord for Tryboot {
    fn config_refusal(&self) -> Option<&'static str> {
        self.config_refusal_now()
    }

    fn ownership(&self) -> Ownership {
        match &self.node {
            Ok(node) => lemnos_slot_store::boot_raw::ownership_of(node),
            Err(why) => {
                Ownership::Unknown(format!("the boot partition's device isn't known ({why})"))
            }
        }
    }

    fn set_default(&mut self, id: &str) -> io::Result<()> {
        self.config_ready()?;
        self.raw()?
            .set_pointer(Pointer::Default, id)
            .map_err(io::Error::other)
    }

    fn set_trial(&mut self, id: &str, attempts: u8) -> io::Result<()> {
        self.config_ready()?;
        // The record first, then the trial pointer: a trial never names a slot without its attempts.
        self.raw()?
            .arm_trial(id, attempts)
            .map_err(io::Error::other)
    }

    fn pending(&self) -> io::Result<Option<(String, u8)>> {
        let trial = self.raw()?.trial().map_err(io::Error::other)?;
        Ok(trial.map(|t| (t.slot, t.attempts)))
    }

    fn set_attempts(&mut self, attempts: u8) -> io::Result<()> {
        let mut raw = self.raw()?;
        if let Some(trial) = raw.trial().map_err(io::Error::other)? {
            raw.set_trial(&trial.slot, attempts)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn clear_trial(&mut self) -> io::Result<()> {
        self.raw()?.clear_trial().map_err(io::Error::other)
    }

    fn episodes(&self) -> io::Result<Option<(String, u8)>> {
        self.raw()?.episodes().map_err(io::Error::other)
    }

    fn set_episodes(&mut self, slot: &str, episodes: u8) -> io::Result<()> {
        self.raw()?
            .set_episodes(slot, episodes)
            .map_err(io::Error::other)
    }

    fn clear_episodes(&mut self) -> io::Result<()> {
        self.raw()?.clear_episodes().map_err(io::Error::other)
    }

    fn baseline(&self) -> io::Result<Option<u32>> {
        self.raw()?.baseline().map_err(io::Error::other)
    }

    fn set_baseline(&mut self, count: u32) -> io::Result<()> {
        self.raw()?.set_baseline(count).map_err(io::Error::other)
    }

    fn restart(&mut self) -> io::Result<()> {
        self.restarter.run()
    }

    fn declared(&self) -> io::Result<(Vec<String>, Option<String>)> {
        let layout = self.raw()?.bay_layout().map_err(io::Error::other)?;
        Ok(declared_of(&layout))
    }

    fn install(&self, slot: &str, payloads: &[&[u8]]) -> io::Result<()> {
        self.config_ready()?;
        self.raw()?
            .install_slot(slot, payloads)
            .map(|_| ())
            .map_err(io::Error::other)
    }

    fn payload_begin(&self, slot: &str, payloads: Vec<Vec<u8>>) -> io::Result<Box<dyn PayloadRun>> {
        self.config_ready()?;
        let run = self
            .raw()?
            .into_payloads(slot, &payloads)
            .map_err(io::Error::other)?;
        Ok(Box::new(Stepped(run)))
    }

    fn free(&self, slot: &str) -> io::Result<()> {
        self.raw()?.free_slot(slot).map_err(io::Error::other)
    }

    fn slot_bay(&self, id: &str) -> io::Result<(String, Vec<(String, u64)>)> {
        self.raw()?.slot_bay(id).map_err(io::Error::other)
    }

    /// The Pi firmware reads its slot from the pointer files; the boot partition's root holds no
    /// copy of the slot's files, so nothing is copied there (a copy of kernels is a file write this
    /// form does not make).
    fn fallback_copy(&self, _layout: &Layout, _id: &str) -> io::Result<()> {
        Ok(())
    }
}

/// The bundle paths a bay layout takes beyond the five roles (its firmware overlays, then its
/// firmware files) and its config digest, as [`BootRecord::declared`] gives them.
pub(crate) fn declared_of(
    layout: &lemnos_slot_store::bays::Layout,
) -> (Vec<String>, Option<String>) {
    (
        layout.paths()[lemnos_slot_store::bays::ROLES.len()..].to_vec(),
        layout.config.clone(),
    )
}

/// One `boot-record` file on the boot partition: `default=<id>` and `trial=<id>` lines. The boot
/// loader that reads it clears the trial line when it starts that slot.
#[derive(Debug, Clone)]
pub struct FileRecord {
    pub boot: PathBuf,
    pub restarter: Restarter,
}

impl FileRecord {
    fn path(&self) -> PathBuf {
        self.boot.join(records::file::FILE)
    }

    fn write(&self, default: &str, trial: &str, attempts: u8) -> io::Result<()> {
        replace(
            &self.path(),
            records::file::text(default, trial, attempts).as_bytes(),
        )
    }

    /// The record as it reads: default, trial and the trial's attempts.
    fn read(&self) -> (String, String, u8) {
        records::file::parse(&fs::read_to_string(self.path()).unwrap_or_default())
    }
}

impl BootRecord for FileRecord {
    fn set_default(&mut self, id: &str) -> io::Result<()> {
        let (_, trial, attempts) = self.read();
        self.write(id, &trial, attempts)
    }

    fn set_trial(&mut self, id: &str, attempts: u8) -> io::Result<()> {
        let (default, _, _) = self.read();
        self.write(&default, id, attempts)
    }

    fn pending(&self) -> io::Result<Option<(String, u8)>> {
        let (_, trial, attempts) = self.read();
        Ok((!trial.is_empty()).then_some((trial, attempts)))
    }

    fn set_attempts(&mut self, attempts: u8) -> io::Result<()> {
        let (default, trial, _) = self.read();
        if trial.is_empty() {
            return Ok(());
        }
        self.write(&default, &trial, attempts)
    }

    fn clear_trial(&mut self) -> io::Result<()> {
        let (default, _, _) = self.read();
        self.write(&default, "", 0)
    }

    fn restart(&mut self) -> io::Result<()> {
        self.restarter.run()
    }

    /// The file form keeps no boot files of its own: its loader reads one fixed kernel, and Lemnos
    /// writes only the `boot-record` file. Nothing is written to the boot partition for an install, so
    /// nothing is claimed about the slot's files there (no bay, so the every-boot check finds none).
    fn install(&self, _slot: &str, _payloads: &[&[u8]]) -> io::Result<()> {
        Ok(())
    }

    fn free(&self, _slot: &str) -> io::Result<()> {
        Ok(())
    }
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut file = fs::File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let got = io::Read::read(&mut file, &mut buf)?;
        if got == 0 {
            break;
        }
        hasher.update(&buf[..got]);
    }
    Ok(hex(&hasher.finalize()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every file under `dir`, as sorted relative paths.
fn files_under(dir: &Path) -> io::Result<Vec<String>> {
    fn walk(root: &Path, at: &Path, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(at)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(root, &entry.path(), out)?;
            } else if kind.is_file() {
                let path = entry.path();
                let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                out.push(relative.to_string_lossy().into_owned());
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// A slot's kept boot files: `(sha256, path)` from `<id>.boot`.
pub fn kept(layout: &Layout, id: &str) -> Option<Vec<(String, String)>> {
    let text = fs::read_to_string(layout.boot_list(id)).ok()?;
    Some(
        text.lines()
            .filter_map(|line| {
                let (sha, path) = line.split_once("  ")?;
                Some((sha.to_string(), path.to_string()))
            })
            .collect(),
    )
}

/// A slot's boot directory (as it goes on the boot partition) kept on the data partition: each file
/// by content, and `<id>.boot` listing them. It goes in pieces, a tick's [`Budget`] at a time: each
/// file is hashed, then copied beside the store's entry unless the store has its content already;
/// the copy is flushed on the flush worker (never on a tick) and renamed into place; the slot's list
/// is written last. No tick hashes, copies or waits on more than its budget, whatever the file's size
/// and however slow the board.
///
/// [`Budget`]: crate::budget::Budget
pub struct Put {
    dir: PathBuf,
    store: PathBuf,
    list_path: PathBuf,
    names: Vec<String>,
    at: usize,
    list: String,
    stage: Option<Stage>,
    buf: Vec<u8>,
}

/// Where the current file is.
enum Stage {
    /// Being read and hashed.
    Hash { from: fs::File, hasher: Sha256 },
    /// Its content is not in the store: being copied beside its entry.
    Copy {
        sha: String,
        from: fs::File,
        to: fs::File,
        beside: PathBuf,
    },
    /// Copied; its flush runs on the flush worker.
    Flush {
        sha: String,
        beside: PathBuf,
        barrier: lemnos_slot_store::flush::Barrier,
    },
}

impl Put {
    /// Starts putting `dir` (the slot `id`'s boot directory) into the store.
    pub fn begin(layout: &Layout, id: &str, dir: &Path) -> io::Result<Self> {
        let store = layout.bootfiles();
        fs::create_dir_all(&store)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            store,
            list_path: layout.boot_list(id),
            names: files_under(dir)?,
            at: 0,
            list: String::new(),
            stage: None,
            buf: vec![0; crate::budget::PIECE],
        })
    }

    /// Runs pieces until the tick's budget is spent (one at least). `true` once the directory is in.
    pub fn step(&mut self, budget: &mut crate::budget::Budget<'_>) -> io::Result<bool> {
        loop {
            if self.piece(budget)? {
                return Ok(true);
            }
            if budget.spent() || matches!(self.stage, Some(Stage::Flush { .. })) {
                return Ok(false);
            }
        }
    }

    /// One piece of the current file, or the next file's start, or the list once every file is in.
    fn piece(&mut self, budget: &mut crate::budget::Budget<'_>) -> io::Result<bool> {
        let Some(stage) = self.stage.take() else {
            let Some(name) = self.names.get(self.at) else {
                sync_dir(&self.store)?;
                replace(&self.list_path, self.list.as_bytes())?;
                return Ok(true);
            };
            self.stage = Some(Stage::Hash {
                from: fs::File::open(self.dir.join(name))?,
                hasher: Sha256::new(),
            });
            return Ok(false);
        };
        let want = budget.piece();
        match stage {
            Stage::Hash {
                mut from,
                mut hasher,
            } => {
                let got = read_some(&mut from, &mut self.buf[..want])?;
                budget.spend(got);
                if got > 0 {
                    hasher.update(&self.buf[..got]);
                    self.stage = Some(Stage::Hash { from, hasher });
                    return Ok(false);
                }
                let sha = hex(&hasher.finalize());
                if self.store.join(&sha).exists() {
                    self.next(&sha);
                    return Ok(false);
                }
                let name = &self.names[self.at];
                let beside = self.store.join(format!(".{sha}.tmp"));
                self.stage = Some(Stage::Copy {
                    from: fs::File::open(self.dir.join(name))?,
                    to: fs::File::create(&beside)?,
                    sha,
                    beside,
                });
            }
            Stage::Copy {
                sha,
                mut from,
                mut to,
                beside,
            } => {
                let got = read_some(&mut from, &mut self.buf[..want])?;
                budget.spend(got);
                if got > 0 {
                    io::Write::write_all(&mut to, &self.buf[..got])?;
                    self.stage = Some(Stage::Copy {
                        sha,
                        from,
                        to,
                        beside,
                    });
                    return Ok(false);
                }
                let barrier =
                    lemnos_slot_store::flush::Barrier::start(Box::new(move || to.sync_all()))?;
                self.stage = Some(Stage::Flush {
                    sha,
                    beside,
                    barrier,
                });
            }
            Stage::Flush {
                sha,
                beside,
                mut barrier,
            } => {
                if !barrier.poll()? {
                    self.stage = Some(Stage::Flush {
                        sha,
                        beside,
                        barrier,
                    });
                    return Ok(false);
                }
                fs::rename(&beside, self.store.join(&sha))?;
                self.next(&sha);
            }
        }
        Ok(false)
    }

    /// The current file is in the store as `sha`: it goes on the list, and the next file is up.
    fn next(&mut self, sha: &str) {
        self.list
            .push_str(&format!("{sha}  {}\n", self.names[self.at]));
        self.at += 1;
    }
}

/// One read into `buf`, retried when interrupted: the bytes read, 0 at the file's end.
fn read_some(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match io::Read::read(file, buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// A removed slot's kept files, and then the files no slot lists any more.
pub fn drop_kept(layout: &Layout, id: &str) -> io::Result<()> {
    let _ = fs::remove_file(layout.boot_list(id));
    let mut used = std::collections::BTreeSet::new();
    for entry in fs::read_dir(layout.images())?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(other) = name.strip_suffix(".boot")
            && let Some(files) = kept(layout, other)
        {
            used.extend(files.into_iter().map(|(sha, _)| sha));
        }
    }
    let Ok(entries) = fs::read_dir(layout.bootfiles()) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !used.contains(&name) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The reboot request `system.reboot` leaves in the state directory before it restarts, for the
/// next boot's history (`requested` in `lemnos/boots`), and which that boot takes and removes.
pub const REQUEST_FILE: &str = "reboot-request";

/// Records that `caller` asked for the restart through `system.reboot`. The restart goes on
/// whether or not this can be written: the history then says `-`.
pub fn note_request(state_dir: &Path, caller: u64) {
    let _ = fs::create_dir_all(state_dir);
    let _ = replace(
        &state_dir.join(REQUEST_FILE),
        format!("by:{caller}\n").as_bytes(),
    );
}

/// The request the previous run left, `by:<caller>`, or `-` when there is none.
pub fn read_request(state_dir: &Path) -> String {
    fs::read_to_string(state_dir.join(REQUEST_FILE))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "-".to_string())
}

/// The id of the boot a daemon stopped cleanly in, left in the state directory as the driver goes: a
/// board shut down and unplugged has not lost its power, though its next reset reads the same.
pub const CLEAN_STOP_FILE: &str = "clean-stop";

/// Where the boot's clock is looked at: the RTC class (`/sys/class/rtc`) and the file time sync
/// writes once the clock is synchronised. A test stands in its own.
#[derive(Debug, Clone)]
pub struct ClockSources {
    pub rtc_class: PathBuf,
    pub synced: PathBuf,
}

impl ClockSources {
    /// The board's own paths.
    pub fn board() -> Self {
        Self {
            rtc_class: PathBuf::from("/sys/class/rtc"),
            synced: PathBuf::from("/run/systemd/timesync/synchronized"),
        }
    }
}

/// Whether the board's clock was known when the boot began: an RTC had set the system clock
/// (`hctosys` reads 1), or time sync had already synchronised. A board with neither (no RTC, and
/// the network clock not yet read) has a clock that reads whatever it was last given, so its
/// boots are recorded as unknown.
pub fn utc_known(sources: &ClockSources) -> bool {
    if sources.synced.exists() {
        return true;
    }
    let Ok(dirs) = fs::read_dir(&sources.rtc_class) else {
        return false;
    };
    dirs.flatten().any(|entry| {
        fs::read_to_string(entry.path().join("hctosys")).is_ok_and(|text| text.trim() == "1")
    })
}

/// The reset reason, as the board reports it: the file the board file's `reset_reason` names, else
/// the firmware's reset status (`rsts=0x1000`), else the first watchdog's `bootstatus`. The raw
/// text; `none` when nothing reads.
pub fn reset_reason(path: Option<&Path>, rsts: Option<u32>) -> String {
    if let Some(path) = path {
        return fs::read_to_string(path)
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "none".to_string());
    }
    if let Some(rsts) = rsts {
        return format!("rsts={rsts:#x}");
    }
    let Ok(dirs) = fs::read_dir("/sys/class/watchdog") else {
        return "none".to_string();
    };
    let mut files: Vec<PathBuf> = dirs
        .flatten()
        .map(|entry| entry.path().join("bootstatus"))
        .collect();
    files.sort();
    for file in files {
        if let Ok(text) = fs::read_to_string(&file) {
            let text = text.trim();
            if !text.is_empty() {
                return text.to_string();
            }
        }
    }
    "none".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;
    use lemnos_slot_store::boot_raw::{Boot as RawBoot, BootRaw, Pointer, Trial};

    /// A boot partition image in `dir`, built by the image builder: slot `a-1` in bay 0, the three
    /// pointers naming it, the records pre-created. Returns its node.
    fn fat_boot(dir: &TempDir) -> std::path::PathBuf {
        let node = dir.0.join("boot.img");
        fs::write(&node, crate::bay_fixture::tryboot_image("a-1")).unwrap();
        node
    }

    /// Installs `id` into a free bay of the image, as the driver's install does.
    fn install(record: &Tryboot, id: &str) {
        let p = crate::bay_fixture::payloads(id);
        record.install(id, &crate::bay_fixture::refs(&p)).unwrap();
    }

    fn tryboot(dir: &TempDir, node: Result<std::path::PathBuf, String>) -> Tryboot {
        Tryboot {
            boot: dir.0.clone(),
            node,
            restarter: crate::boot::test_restart::absent(),
        }
    }

    #[test]
    fn the_tryboot_record_writes_the_pointers_the_firmware_reads_one_sector_each() {
        let dir = TempDir::new("tryboot");
        let node = fat_boot(&dir);
        let mut record = tryboot(&dir, Ok(node.clone()));
        install(&record, "b-2");
        record.set_default("a-1").unwrap();
        record.set_trial("b-2", 3).unwrap();
        let mut raw = RawBoot::open(&node).unwrap();
        assert_eq!(
            raw.pointer(Pointer::Default).unwrap().as_deref(),
            Some("a-1")
        );
        assert_eq!(raw.pointer(Pointer::Trial).unwrap().as_deref(), Some("b-2"));
        assert_eq!(
            raw.trial().unwrap(),
            Some(Trial {
                slot: "b-2".into(),
                attempts: 3
            })
        );
        // No file is created, renamed or removed on the boot partition: the boot directory is untouched.
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        assert!(record.restart().is_err());
    }

    #[test]
    fn the_tryboot_trial_has_its_attempts_beside_it_and_goes_with_it() {
        let dir = TempDir::new("tryboot-attempts");
        let node = fat_boot(&dir);
        let mut record = tryboot(&dir, Ok(node.clone()));
        install(&record, "b-2");
        assert_eq!(record.pending().unwrap(), None);
        record.set_trial("b-2", 2).unwrap();
        assert_eq!(record.pending().unwrap(), Some(("b-2".into(), 2)));
        record.set_attempts(1).unwrap();
        assert_eq!(record.pending().unwrap(), Some(("b-2".into(), 1)));
        record.clear_trial().unwrap();
        assert_eq!(record.pending().unwrap(), None);
        // Setting attempts with no trial pending writes nothing.
        record.set_attempts(2).unwrap();
        assert_eq!(record.pending().unwrap(), None);
    }

    #[test]
    fn a_config_txt_without_the_select_lines_refuses_slot_setup_and_is_never_edited() {
        let dir = TempDir::new("tryboot-config");
        let node = dir.0.join("boot.img");
        // A board's own config.txt, with no include lines: no slot can be selected through it.
        let own: &[u8] = b"# the board's own config.txt\nkernel=board.img\n";
        fs::write(
            &node,
            crate::bay_fixture::tryboot_image_with_config("a-1", own),
        )
        .unwrap();
        let mut record = tryboot(&dir, Ok(node.clone()));
        let p = crate::bay_fixture::payloads("b-2");
        let why = record
            .install("b-2", &crate::bay_fixture::refs(&p))
            .unwrap_err()
            .to_string();
        assert!(why.contains("no `include default.txt` line"), "{why}");
        let why = record.set_default("a-1").unwrap_err().to_string();
        assert!(why.contains("Lemnos never edits config.txt"), "{why}");
        let why = record.set_trial("a-1", 2).unwrap_err().to_string();
        assert!(why.contains("config.txt"), "{why}");
        // Nothing was written: the file is the board's, and the pointers are the image's.
        let mut raw = RawBoot::open(&node).unwrap();
        assert_eq!(raw.config_text().unwrap(), own);
        assert_eq!(
            raw.pointer(Pointer::Default).unwrap().as_deref(),
            Some("a-1")
        );
        assert_eq!(raw.trial().unwrap(), None);
    }

    #[test]
    fn a_config_txt_with_the_old_mask_filter_is_degraded_and_refuses_a_trial() {
        let dir = TempDir::new("tryboot-old-filter");
        let node = dir.0.join("boot.img");
        let old: &[u8] = b"kernel_watchdog_timeout=15\ninclude default.txt\n[boot_count&4]\ninclude previous.txt\n[all]\nkernel=kernel8.img\n";
        fs::write(
            &node,
            crate::bay_fixture::tryboot_image_with_config("a-1", old),
        )
        .unwrap();
        let mut record = tryboot(&dir, Ok(node.clone()));
        // The driver reads the reason at start: degraded, naming the old filter.
        let why = record
            .config_refusal()
            .expect("the old filter is a refusal");
        assert!(why.contains("`[boot_count&4]`"), "{why}");
        // A trial is refused by name, and nothing is written.
        let why = record.set_trial("a-1", 2).unwrap_err().to_string();
        assert!(why.contains("`[boot_count&4]`"), "{why}");
        let mut raw = RawBoot::open(&node).unwrap();
        assert_eq!(raw.config_text().unwrap(), old);
        assert_eq!(raw.trial().unwrap(), None);
    }

    #[test]
    fn lemnosd_never_mounts_the_boot_partition() {
        // Grep proof: this file calls no mount. The node is found from the disk's sysfs, never mounted.
        let src = include_str!("boot.rs");
        // The needles are split so that this test's own text does not match them.
        assert!(!src.contains(concat!("Command::new(\"", "mount", "\")")));
        assert!(!src.contains(concat!("rootfs", "::mount")));
        assert!(!src.contains(concat!("libc", "::mount")));
    }

    #[test]
    fn a_tryboot_record_with_no_known_device_or_no_boot_volume_refuses() {
        let dir = TempDir::new("tryboot-refused");
        let mut record = tryboot(
            &dir,
            Err("no boot_sources entry names the controller".into()),
        );
        let why = record.set_default("a-1").unwrap_err().to_string();
        assert!(why.contains("device isn't known"), "{why}");
        // A partition that is not a boot volume of bays is refused too, and nothing is written to it.
        let node = dir.0.join("bare.img");
        fs::write(&node, vec![0u8; 1 << 20]).unwrap();
        let mut record = tryboot(&dir, Ok(node.clone()));
        assert!(record.set_default("a-1").is_err());
        assert!(fs::read(&node).unwrap().iter().all(|b| *b == 0));
    }

    #[test]
    fn the_file_record_keeps_both_lines() {
        let dir = TempDir::new("record");
        let mut record = FileRecord {
            boot: dir.0.clone(),
            restarter: crate::boot::test_restart::absent(),
        };
        record.set_trial("b", 2).unwrap();
        record.set_default("a").unwrap();
        assert_eq!(
            fs::read_to_string(dir.0.join("boot-record")).unwrap(),
            "default=a\ntrial=b\ntrial_attempts=2\n"
        );
        assert_eq!(record.pending().unwrap(), Some(("b".into(), 2)));
        record.set_attempts(0).unwrap();
        assert_eq!(record.pending().unwrap(), Some(("b".into(), 0)));
        record.clear_trial().unwrap();
        assert_eq!(
            fs::read_to_string(dir.0.join("boot-record")).unwrap(),
            "default=a\n"
        );
        assert_eq!(record.pending().unwrap(), None);
    }
}
