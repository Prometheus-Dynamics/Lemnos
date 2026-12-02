//! Board data restore: layout, metadata, status, and the power-cut-safe rename pass `slot-init`
//! runs before `switch_root` (`DATA-RESTORE`).
//!
//! Only `/data/app`, `/data/calibrations` and `/data/orion` are ever restored. Staging (tar
//! reading, SHA-256 verification and unpacking into `<data>/.restore/staged/`) lives in
//! `lemnos-driver-system-slots`, so `lemnos-slot-init` links no tar or hashing code.
//!
//! At boot, `slot-init` only renames directories on the same data filesystem:
//! 1. Write `<data>/.restore/journal` naming the dirs to apply and which ones existed live.
//! 2. Move each live dir to `<data>/.restore/prev/<dir>`.
//! 3. Move each staged dir from `<data>/.restore/staged/<dir>` into `<data>/<dir>`.
//! 4. Write `<data>/.restore/pending-good` and `<data>/.restore/status`, then remove `staged/` and
//!    `journal`.
//!
//! A power cut during steps 1–4 leaves `journal` on disk: the next boot finishes forward from the
//! journal ("applied, finished after a power cut") and never rolls back a power cut. A rename that
//! fails rolls back the moved dirs from `prev/` and keeps the old data. Once applied, `prev/` and
//! `pending-good` stay until the boot is marked good (`commit_good`), which drops them. If the
//! board reboots or falls back before the boot is marked good, the next boot sees `pending-good`
//! without an active `journal` and moves `prev/` back.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::json::quoted;
use crate::store::{env_lines, replace, shell_quoted as env_quote};

/// Directory under `<data>` that holds restore uploads, staging, journal, previous copy and status.
pub const ROOT: &str = ".restore";
/// Where Orion writes the backup tar and `restore.json`.
pub const INCOMING: &str = "incoming";
/// Where `restore_stage` unpacks the verified backup and writes `RESTORE`.
pub const STAGED: &str = "staged";
/// Where `slot-init` moves the previous live directories until the boot is marked good.
pub const PREV: &str = "prev";
/// Upload manifest written last into `incoming/`.
pub const MANIFEST: &str = "restore.json";
/// Staged metadata marker written and fsynced inside `staged/`.
pub const MARKER: &str = "RESTORE";
/// Rename journal written by `slot-init` before and during the apply pass.
pub const JOURNAL: &str = "journal";
/// Marker present while `prev/` awaits a good boot; cleared by [`commit_good`].
pub const PENDING_GOOD: &str = "pending-good";
/// Persisted restore outcome, kept across boots until `restore_ack` clears it.
pub const STATUS: &str = "status";

/// The only top-level directories under `<data>` a restore may replace, in canonical order.
pub const ALLOWED_DIRS: [&str; 3] = ["app", "calibrations", "orion"];

/// Paths under `<data>/.restore`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
}

impl Paths {
    pub fn new(data: impl Into<PathBuf>) -> Self {
        Self { data: data.into() }
    }

    pub fn root(&self) -> PathBuf {
        self.data.join(ROOT)
    }

    pub fn incoming(&self) -> PathBuf {
        self.root().join(INCOMING)
    }

    pub fn incoming_orion(&self) -> PathBuf {
        self.incoming().join(".orion")
    }

    pub fn manifest(&self) -> PathBuf {
        self.incoming().join(MANIFEST)
    }

    pub fn staged(&self) -> PathBuf {
        self.root().join(STAGED)
    }

    pub fn staged_marker(&self) -> PathBuf {
        self.staged().join(MARKER)
    }

    pub fn staged_tmp(&self) -> PathBuf {
        self.root().join("staged-tmp")
    }

    pub fn prev(&self) -> PathBuf {
        self.root().join(PREV)
    }

    pub fn journal(&self) -> PathBuf {
        self.root().join(JOURNAL)
    }

    pub fn pending_good(&self) -> PathBuf {
        self.root().join(PENDING_GOOD)
    }

    pub fn status(&self) -> PathBuf {
        self.root().join(STATUS)
    }

    pub fn live(&self, dir: &str) -> PathBuf {
        self.data.join(dir)
    }
}

/// Whether `name` is one of [`ALLOWED_DIRS`].
pub fn is_allowed_dir(name: &str) -> bool {
    ALLOWED_DIRS.contains(&name)
}

/// Whether a verified restore is currently staged for the next boot.
pub fn has_staged(data: &Path) -> bool {
    Paths::new(data).staged_marker().is_file()
}

/// Metadata written to `<data>/.restore/staged/RESTORE` once staging succeeds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedInfo {
    pub source_serial: String,
    pub sha256: String,
    pub members: u64,
    pub bytes: u64,
    pub has_calibrations: bool,
    pub other_board_calibrations: bool,
    pub dirs: Vec<String>,
}

impl StagedInfo {
    pub fn encode(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "SOURCE_SERIAL={}", env_quote(&self.source_serial));
        let _ = writeln!(out, "SHA256={}", env_quote(&self.sha256));
        let _ = writeln!(out, "MEMBERS={}", self.members);
        let _ = writeln!(out, "BYTES={}", self.bytes);
        let _ = writeln!(
            out,
            "HAS_CALIBRATIONS={}",
            if self.has_calibrations { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD_CALIBRATIONS={}",
            if self.other_board_calibrations {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(out, "DIRS={}", env_quote(&self.dirs.join(",")));
        out
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        let mut info = Self::default();
        let mut saw_sha = false;
        for (key, value) in env_lines(text) {
            match key.as_str() {
                "SOURCE_SERIAL" => info.source_serial = value,
                "SHA256" => {
                    saw_sha = !value.is_empty();
                    info.sha256 = value;
                }
                "MEMBERS" => {
                    info.members = value
                        .parse()
                        .map_err(|_| "RESTORE: invalid MEMBERS".to_string())?;
                }
                "BYTES" => {
                    info.bytes = value
                        .parse()
                        .map_err(|_| "RESTORE: invalid BYTES".to_string())?;
                }
                "HAS_CALIBRATIONS" => info.has_calibrations = value == "yes",
                "OTHER_BOARD_CALIBRATIONS" => info.other_board_calibrations = value == "yes",
                "DIRS" => {
                    info.dirs = value
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                _ => {}
            }
        }
        if !saw_sha {
            return Err("RESTORE: missing SHA256".into());
        }
        for dir in &info.dirs {
            if !is_allowed_dir(dir) {
                return Err(format!("RESTORE: disallowed dir {dir:?}"));
            }
        }
        Ok(info)
    }

    pub fn load(paths: &Paths) -> Result<Self, String> {
        let text = fs::read_to_string(paths.staged_marker())
            .map_err(|e| format!("staged RESTORE marker: {e}"))?;
        Self::decode(&text)
    }

    pub fn save_at(&self, path: &Path) -> io::Result<()> {
        replace(path, self.encode().as_bytes())
    }
}

/// Persisted outcome reported by `restore_status`, kept across boots until `restore_ack` clears it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusRecord {
    /// `none`, `staged`, `applied`, `rolled-back`, or `refused`.
    pub state: String,
    pub detail: String,
    pub source_serial: String,
    pub sha256: String,
    pub members: u64,
    pub bytes: u64,
    pub has_calibrations: bool,
    pub calibrations_applied: bool,
    pub other_board: bool,
    pub other_board_calibrations: bool,
    pub boot_annotated: bool,
}

impl Default for StatusRecord {
    fn default() -> Self {
        Self::none()
    }
}

impl StatusRecord {
    pub fn none() -> Self {
        Self {
            state: "none".into(),
            detail: String::new(),
            source_serial: String::new(),
            sha256: String::new(),
            members: 0,
            bytes: 0,
            has_calibrations: false,
            calibrations_applied: false,
            other_board: false,
            other_board_calibrations: false,
            boot_annotated: true,
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "STATE={}", env_quote(&self.state));
        let _ = writeln!(out, "DETAIL={}", env_quote(&self.detail));
        let _ = writeln!(out, "SOURCE_SERIAL={}", env_quote(&self.source_serial));
        let _ = writeln!(out, "SHA256={}", env_quote(&self.sha256));
        let _ = writeln!(out, "MEMBERS={}", self.members);
        let _ = writeln!(out, "BYTES={}", self.bytes);
        let _ = writeln!(
            out,
            "HAS_CALIBRATIONS={}",
            if self.has_calibrations { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "CALIBRATIONS_APPLIED={}",
            if self.calibrations_applied {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD={}",
            if self.other_board { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD_CALIBRATIONS={}",
            if self.other_board_calibrations {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(
            out,
            "BOOT_ANNOTATED={}",
            if self.boot_annotated { "yes" } else { "no" }
        );
        out
    }

    pub fn decode(text: &str) -> Self {
        let mut status = Self::none();
        status.boot_annotated = false;
        for (key, value) in env_lines(text) {
            match key.as_str() {
                "STATE" => status.state = value,
                "DETAIL" => status.detail = value,
                "SOURCE_SERIAL" => status.source_serial = value,
                "SHA256" => status.sha256 = value,
                "MEMBERS" => status.members = value.parse().unwrap_or(0),
                "BYTES" => status.bytes = value.parse().unwrap_or(0),
                "HAS_CALIBRATIONS" => status.has_calibrations = value == "yes",
                "CALIBRATIONS_APPLIED" => status.calibrations_applied = value == "yes",
                "OTHER_BOARD" => status.other_board = value == "yes",
                "OTHER_BOARD_CALIBRATIONS" => status.other_board_calibrations = value == "yes",
                "BOOT_ANNOTATED" => status.boot_annotated = value == "yes",
                _ => {}
            }
        }
        status
    }

    pub fn load(data: &Path) -> Self {
        let paths = Paths::new(data);
        if let Ok(text) = fs::read_to_string(paths.status()) {
            return Self::decode(&text);
        }
        if let Ok(staged) = StagedInfo::load(&paths) {
            return Self {
                state: "staged".into(),
                detail: "staged for next boot".into(),
                source_serial: staged.source_serial,
                sha256: staged.sha256,
                members: staged.members,
                bytes: staged.bytes,
                has_calibrations: staged.has_calibrations,
                calibrations_applied: false,
                other_board: false,
                other_board_calibrations: staged.other_board_calibrations,
                boot_annotated: true,
            };
        }
        Self::none()
    }

    pub fn save(&self, data: &Path) -> io::Result<()> {
        let paths = Paths::new(data);
        fs::create_dir_all(paths.root())?;
        replace(&paths.status(), self.encode().as_bytes())
    }

    pub fn render_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\"state\":");
        quoted(&self.state, &mut out);
        out.push_str(",\"detail\":");
        quoted(&self.detail, &mut out);
        out.push_str(",\"source_serial\":");
        quoted(&self.source_serial, &mut out);
        out.push_str(",\"sha256\":");
        quoted(&self.sha256, &mut out);
        let _ = write!(
            out,
            ",\"members\":{},\"bytes\":{},\"has_calibrations\":{},\"calibrations_applied\":{},\"other_board\":{},\"other_board_calibrations\":{}",
            self.members,
            self.bytes,
            self.has_calibrations,
            self.calibrations_applied,
            self.other_board,
            self.other_board_calibrations,
        );
        out.push('}');
        out
    }
}

/// Rename journal step recorded in `<data>/.restore/journal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalStep {
    Start,
    MovedLive(usize),
    MovedStaged(usize),
    Done,
}

impl JournalStep {
    fn encode(self) -> String {
        match self {
            Self::Start => "start".into(),
            Self::MovedLive(i) => format!("moved-live:{i}"),
            Self::MovedStaged(i) => format!("moved-staged:{i}"),
            Self::Done => "done".into(),
        }
    }

    fn decode(text: &str) -> Result<Self, String> {
        if text == "start" {
            return Ok(Self::Start);
        }
        if text == "done" {
            return Ok(Self::Done);
        }
        if let Some(rest) = text.strip_prefix("moved-live:") {
            let i = rest
                .parse()
                .map_err(|_| format!("journal: invalid step {text:?}"))?;
            return Ok(Self::MovedLive(i));
        }
        if let Some(rest) = text.strip_prefix("moved-staged:") {
            let i = rest
                .parse()
                .map_err(|_| format!("journal: invalid step {text:?}"))?;
            return Ok(Self::MovedStaged(i));
        }
        Err(format!("journal: unknown step {text:?}"))
    }
}

/// Rename journal persisted to `<data>/.restore/journal`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Journal {
    step: JournalStep,
    dirs: Vec<String>,
    had_live: Vec<String>,
    source_serial: String,
    sha256: String,
    members: u64,
    bytes: u64,
    has_calibrations: bool,
    calibrations_applied: bool,
    other_board: bool,
    other_board_calibrations: bool,
}

impl Journal {
    fn encode(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "STEP={}", env_quote(&self.step.encode()));
        let _ = writeln!(out, "DIRS={}", env_quote(&self.dirs.join(",")));
        let _ = writeln!(out, "HAD_LIVE={}", env_quote(&self.had_live.join(",")));
        let _ = writeln!(out, "SOURCE_SERIAL={}", env_quote(&self.source_serial));
        let _ = writeln!(out, "SHA256={}", env_quote(&self.sha256));
        let _ = writeln!(out, "MEMBERS={}", self.members);
        let _ = writeln!(out, "BYTES={}", self.bytes);
        let _ = writeln!(
            out,
            "HAS_CALIBRATIONS={}",
            if self.has_calibrations { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "CALIBRATIONS_APPLIED={}",
            if self.calibrations_applied {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD={}",
            if self.other_board { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD_CALIBRATIONS={}",
            if self.other_board_calibrations {
                "yes"
            } else {
                "no"
            }
        );
        out
    }

    fn decode(text: &str) -> Result<Self, String> {
        let mut step = None;
        let mut dirs: Vec<String> = Vec::new();
        let mut had_live: Vec<String> = Vec::new();
        let mut source_serial = String::new();
        let mut sha256 = String::new();
        let mut members = 0;
        let mut bytes = 0;
        let mut has_calibrations = false;
        let mut calibrations_applied = false;
        let mut other_board = false;
        let mut other_board_calibrations = false;
        for (key, value) in env_lines(text) {
            match key.as_str() {
                "STEP" => step = Some(JournalStep::decode(&value)?),
                "DIRS" => {
                    dirs = value
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "HAD_LIVE" => {
                    had_live = value
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "SOURCE_SERIAL" => source_serial = value,
                "SHA256" => sha256 = value,
                "MEMBERS" => members = value.parse().unwrap_or(0),
                "BYTES" => bytes = value.parse().unwrap_or(0),
                "HAS_CALIBRATIONS" => has_calibrations = value == "yes",
                "CALIBRATIONS_APPLIED" => calibrations_applied = value == "yes",
                "OTHER_BOARD" => other_board = value == "yes",
                "OTHER_BOARD_CALIBRATIONS" => other_board_calibrations = value == "yes",
                _ => {}
            }
        }
        let step = step.ok_or_else(|| "journal: missing STEP".to_string())?;
        for dir in dirs.iter().chain(had_live.iter()) {
            if !is_allowed_dir(dir) {
                return Err(format!("journal: disallowed dir {dir:?}"));
            }
        }
        Ok(Self {
            step,
            dirs,
            had_live,
            source_serial,
            sha256,
            members,
            bytes,
            has_calibrations,
            calibrations_applied,
            other_board,
            other_board_calibrations,
        })
    }

    fn status(&self, state: &str, detail: String) -> StatusRecord {
        StatusRecord {
            state: state.into(),
            detail,
            source_serial: self.source_serial.clone(),
            sha256: self.sha256.clone(),
            members: self.members,
            bytes: self.bytes,
            has_calibrations: self.has_calibrations,
            calibrations_applied: self.calibrations_applied,
            other_board: self.other_board,
            other_board_calibrations: self.other_board_calibrations,
            boot_annotated: false,
        }
    }
}

/// Marker kept in `<data>/.restore/pending-good` until the boot is marked good.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingGood {
    dirs: Vec<String>,
    had_live: Vec<String>,
    source_serial: String,
    sha256: String,
    members: u64,
    bytes: u64,
    has_calibrations: bool,
    calibrations_applied: bool,
    other_board: bool,
    other_board_calibrations: bool,
}

impl PendingGood {
    fn from_journal(j: &Journal) -> Self {
        Self {
            dirs: j.dirs.clone(),
            had_live: j.had_live.clone(),
            source_serial: j.source_serial.clone(),
            sha256: j.sha256.clone(),
            members: j.members,
            bytes: j.bytes,
            has_calibrations: j.has_calibrations,
            calibrations_applied: j.calibrations_applied,
            other_board: j.other_board,
            other_board_calibrations: j.other_board_calibrations,
        }
    }

    fn encode(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "DIRS={}", env_quote(&self.dirs.join(",")));
        let _ = writeln!(out, "HAD_LIVE={}", env_quote(&self.had_live.join(",")));
        let _ = writeln!(out, "SOURCE_SERIAL={}", env_quote(&self.source_serial));
        let _ = writeln!(out, "SHA256={}", env_quote(&self.sha256));
        let _ = writeln!(out, "MEMBERS={}", self.members);
        let _ = writeln!(out, "BYTES={}", self.bytes);
        let _ = writeln!(
            out,
            "HAS_CALIBRATIONS={}",
            if self.has_calibrations { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "CALIBRATIONS_APPLIED={}",
            if self.calibrations_applied {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD={}",
            if self.other_board { "yes" } else { "no" }
        );
        let _ = writeln!(
            out,
            "OTHER_BOARD_CALIBRATIONS={}",
            if self.other_board_calibrations {
                "yes"
            } else {
                "no"
            }
        );
        out
    }

    fn decode(text: &str) -> Result<Self, String> {
        let mut dirs: Vec<String> = Vec::new();
        let mut had_live: Vec<String> = Vec::new();
        let mut source_serial = String::new();
        let mut sha256 = String::new();
        let mut members = 0;
        let mut bytes = 0;
        let mut has_calibrations = false;
        let mut calibrations_applied = false;
        let mut other_board = false;
        let mut other_board_calibrations = false;
        for (key, value) in env_lines(text) {
            match key.as_str() {
                "DIRS" => {
                    dirs = value
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "HAD_LIVE" => {
                    had_live = value
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                "SOURCE_SERIAL" => source_serial = value,
                "SHA256" => sha256 = value,
                "MEMBERS" => members = value.parse().unwrap_or(0),
                "BYTES" => bytes = value.parse().unwrap_or(0),
                "HAS_CALIBRATIONS" => has_calibrations = value == "yes",
                "CALIBRATIONS_APPLIED" => calibrations_applied = value == "yes",
                "OTHER_BOARD" => other_board = value == "yes",
                "OTHER_BOARD_CALIBRATIONS" => other_board_calibrations = value == "yes",
                _ => {}
            }
        }
        for dir in dirs.iter().chain(had_live.iter()) {
            if !is_allowed_dir(dir) {
                return Err(format!("pending-good: disallowed dir {dir:?}"));
            }
        }
        Ok(Self {
            dirs,
            had_live,
            source_serial,
            sha256,
            members,
            bytes,
            has_calibrations,
            calibrations_applied,
            other_board,
            other_board_calibrations,
        })
    }

    fn status(&self, detail: String) -> StatusRecord {
        StatusRecord {
            state: "rolled-back".into(),
            detail,
            source_serial: self.source_serial.clone(),
            sha256: self.sha256.clone(),
            members: self.members,
            bytes: self.bytes,
            has_calibrations: self.has_calibrations,
            calibrations_applied: false,
            other_board: self.other_board,
            other_board_calibrations: self.other_board_calibrations,
            boot_annotated: false,
        }
    }
}

/// What happened during [`apply_at_boot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootAction {
    /// No restore was staged, in progress, or awaiting rollback.
    Nothing,
    /// Restore applied (or finished after a power cut).
    Applied(StatusRecord),
    /// Restore rolled back (rename failure, or fallback/unconfirmed previous boot).
    RolledBack(StatusRecord),
    /// Staged restore was malformed and refused without touching live directories.
    Refused(StatusRecord),
    /// Simulated power cut in tests: stopped immediately without cleanup.
    PowerCut,
}

/// Filesystem operations for the boot apply pass so tests can inject a power cut after any step
/// or a rename failure on any move.
pub trait BootOps {
    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), OpError>;
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), OpError>;
    fn create_dir_all(&mut self, path: &Path) -> Result<(), OpError>;
    fn remove_file(&mut self, path: &Path) -> Result<(), OpError>;
    fn remove_dir_all(&mut self, path: &Path) -> Result<(), OpError>;
    fn sync_dir(&mut self, path: &Path) -> Result<(), OpError>;
}

/// Error from a [`BootOps`] call: either a real I/O failure or a test-injected power cut.
#[derive(Debug)]
pub enum OpError {
    Io(io::Error),
    PowerCut,
}

impl From<io::Error> for OpError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Real filesystem implementation of [`BootOps`].
pub struct RealBootOps;

impl BootOps for RealBootOps {
    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), OpError> {
        replace(path, bytes).map_err(OpError::Io)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), OpError> {
        fs::rename(from, to).map_err(OpError::Io)
    }

    fn create_dir_all(&mut self, path: &Path) -> Result<(), OpError> {
        fs::create_dir_all(path).map_err(OpError::Io)
    }

    fn remove_file(&mut self, path: &Path) -> Result<(), OpError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(OpError::Io(e)),
        }
    }

    fn remove_dir_all(&mut self, path: &Path) -> Result<(), OpError> {
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(OpError::Io(e)),
        }
    }

    fn sync_dir(&mut self, path: &Path) -> Result<(), OpError> {
        if let Ok(dir) = File::open(path) {
            dir.sync_all().map_err(OpError::Io)?;
        }
        Ok(())
    }
}

/// Runs the restore apply / recovery / fallback-rollback pass at boot in `slot-init`, before
/// `switch_root`. Uses only renames on `<data>`, never reads or unpacks a tar.
///
/// `this_serial`: this board's serial when known (`None` is treated as another board so
/// calibrations are held back unless `other_board_calibrations` was explicitly set).
pub fn apply_at_boot(data: &Path, this_serial: Option<&str>, ops: &mut dyn BootOps) -> BootAction {
    let paths = Paths::new(data);

    // 1. An unfinished journal means a power cut interrupted an earlier apply pass.
    //    A power cut during apply is never a failure: always finish forward from the journal.
    if paths.journal().is_file() {
        let text = match fs::read_to_string(paths.journal()) {
            Ok(text) => text,
            Err(e) => {
                let record = StatusRecord {
                    state: "refused".into(),
                    detail: format!("refused: cannot read restore journal: {e}"),
                    boot_annotated: false,
                    ..StatusRecord::none()
                };
                let _ = record.save(data);
                return BootAction::Refused(record);
            }
        };
        let journal = match Journal::decode(&text) {
            Ok(journal) => journal,
            Err(why) => {
                let record = StatusRecord {
                    state: "refused".into(),
                    detail: format!("refused: malformed restore journal: {why}"),
                    boot_annotated: false,
                    ..StatusRecord::none()
                };
                let _ = record.save(data);
                let _ = ops.remove_file(&paths.journal());
                return BootAction::Refused(record);
            }
        };
        return run_journal(&paths, journal, true, ops);
    }

    // 2. No active journal, but `pending-good` is still present: the previous boot applied a
    //    restore and rebooted or fell back before being marked good. Move `prev/` back.
    if paths.pending_good().is_file() {
        return rollback_unconfirmed(&paths, ops);
    }

    // 3. A newly staged restore waiting in `<data>/.restore/staged/RESTORE`.
    if !paths.staged_marker().is_file() {
        return BootAction::Nothing;
    }

    let staged = match StagedInfo::load(&paths) {
        Ok(staged) => staged,
        Err(why) => {
            let record = StatusRecord {
                state: "refused".into(),
                detail: format!("refused: {why}"),
                boot_annotated: false,
                ..StatusRecord::none()
            };
            let _ = record.save(data);
            let _ = ops.remove_dir_all(&paths.staged());
            return BootAction::Refused(record);
        }
    };

    let other_board = match this_serial {
        Some(serial) if !serial.is_empty() && !staged.source_serial.is_empty() => {
            serial != staged.source_serial
        }
        // When either serial is absent, only treat as same board if both are empty; if a source
        // serial was recorded and this board has none, hold back calibrations conservatively.
        _ => !staged.source_serial.is_empty(),
    };

    let mut dirs = Vec::new();
    let mut calibrations_applied = false;
    for dir in ALLOWED_DIRS {
        if !staged.dirs.iter().any(|d| d == dir) {
            continue;
        }
        if !paths.staged().join(dir).is_dir() {
            let record = StatusRecord {
                state: "refused".into(),
                detail: format!("refused: staged directory {dir:?} is missing"),
                source_serial: staged.source_serial,
                sha256: staged.sha256,
                members: staged.members,
                bytes: staged.bytes,
                has_calibrations: staged.has_calibrations,
                calibrations_applied: false,
                other_board,
                other_board_calibrations: staged.other_board_calibrations,
                boot_annotated: false,
            };
            let _ = record.save(data);
            let _ = ops.remove_dir_all(&paths.staged());
            return BootAction::Refused(record);
        }
        if dir == "calibrations" && other_board && !staged.other_board_calibrations {
            continue;
        }
        if dir == "calibrations" {
            calibrations_applied = true;
        }
        dirs.push(dir.to_string());
    }

    let had_live: Vec<String> = dirs
        .iter()
        .filter(|dir| paths.live(dir).exists())
        .cloned()
        .collect();

    let journal = Journal {
        step: JournalStep::Start,
        dirs,
        had_live,
        source_serial: staged.source_serial,
        sha256: staged.sha256,
        members: staged.members,
        bytes: staged.bytes,
        has_calibrations: staged.has_calibrations,
        calibrations_applied,
        other_board,
        other_board_calibrations: staged.other_board_calibrations,
    };

    if let Err(err) = ops.create_dir_all(&paths.root()) {
        return handle_pre_journal_error(err, &paths, &journal);
    }
    if let Err(err) = ops.write_file(&paths.journal(), journal.encode().as_bytes()) {
        return handle_pre_journal_error(err, &paths, &journal);
    }

    run_journal(&paths, journal, false, ops)
}

fn handle_pre_journal_error(err: OpError, paths: &Paths, journal: &Journal) -> BootAction {
    match err {
        OpError::PowerCut => BootAction::PowerCut,
        OpError::Io(e) => {
            let record = journal.status("rolled-back", format!("rolled back: {e}"));
            let _ = record.save(&paths.data);
            BootAction::RolledBack(record)
        }
    }
}

fn run_journal(
    paths: &Paths,
    mut journal: Journal,
    resumed: bool,
    ops: &mut dyn BootOps,
) -> BootAction {
    if let Err(err) = ops.create_dir_all(&paths.prev()) {
        return match err {
            OpError::PowerCut => BootAction::PowerCut,
            OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
        };
    }

    // Phase 1: move each existing live dir into `prev/<dir>`.
    for (idx, dir) in journal.dirs.clone().iter().enumerate() {
        let live = paths.live(dir);
        let staged = paths.staged().join(dir);
        let prev = paths.prev().join(dir);
        // Only move live -> prev if staged is still waiting to move in AND live still exists.
        // If `staged/<dir>` is already gone, this dir was already moved into place before a power cut.
        if staged.exists() && live.exists() && !prev.exists() {
            if let Err(err) = ops.rename(&live, &prev) {
                return match err {
                    OpError::PowerCut => BootAction::PowerCut,
                    OpError::Io(e) => rollback_during_apply(
                        paths,
                        &journal,
                        &format!("rename {} -> {}: {e}", live.display(), prev.display()),
                        ops,
                    ),
                };
            }
            if let Err(err) = ops.sync_dir(&paths.data) {
                return match err {
                    OpError::PowerCut => BootAction::PowerCut,
                    OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
                };
            }
            journal.step = JournalStep::MovedLive(idx);
            if let Err(err) = ops.write_file(&paths.journal(), journal.encode().as_bytes()) {
                return match err {
                    OpError::PowerCut => BootAction::PowerCut,
                    OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
                };
            }
        }
    }

    // Phase 2: move each staged dir into `<data>/<dir>`.
    for (idx, dir) in journal.dirs.clone().iter().enumerate() {
        let live = paths.live(dir);
        let staged = paths.staged().join(dir);
        if staged.exists() {
            if let Err(err) = ops.rename(&staged, &live) {
                return match err {
                    OpError::PowerCut => BootAction::PowerCut,
                    OpError::Io(e) => rollback_during_apply(
                        paths,
                        &journal,
                        &format!("rename {} -> {}: {e}", staged.display(), live.display()),
                        ops,
                    ),
                };
            }
            if let Err(err) = ops.sync_dir(&paths.data) {
                return match err {
                    OpError::PowerCut => BootAction::PowerCut,
                    OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
                };
            }
            journal.step = JournalStep::MovedStaged(idx);
            if let Err(err) = ops.write_file(&paths.journal(), journal.encode().as_bytes()) {
                return match err {
                    OpError::PowerCut => BootAction::PowerCut,
                    OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
                };
            }
        }
    }

    // Phase 3: mark done, write `pending-good` and `status`, then remove `staged/` and `journal`.
    journal.step = JournalStep::Done;
    if let Err(err) = ops.write_file(&paths.journal(), journal.encode().as_bytes()) {
        return match err {
            OpError::PowerCut => BootAction::PowerCut,
            OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
        };
    }

    let pending = PendingGood::from_journal(&journal);
    if let Err(err) = ops.write_file(&paths.pending_good(), pending.encode().as_bytes()) {
        return match err {
            OpError::PowerCut => BootAction::PowerCut,
            OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
        };
    }

    let detail = applied_detail(&journal, resumed);
    let record = journal.status("applied", detail);
    if let Err(err) = ops.write_file(&paths.status(), record.encode().as_bytes()) {
        return match err {
            OpError::PowerCut => BootAction::PowerCut,
            OpError::Io(e) => rollback_during_apply(paths, &journal, &e.to_string(), ops),
        };
    }

    if let Err(OpError::PowerCut) = ops.remove_dir_all(&paths.staged()) {
        return BootAction::PowerCut;
    }
    if let Err(OpError::PowerCut) = ops.remove_file(&paths.journal()) {
        return BootAction::PowerCut;
    }
    let _ = ops.sync_dir(&paths.root());

    BootAction::Applied(record)
}

fn applied_detail(journal: &Journal, resumed: bool) -> String {
    let mut detail = if resumed {
        "applied, finished after a power cut".to_string()
    } else {
        "applied".to_string()
    };
    if journal.has_calibrations && journal.other_board {
        if journal.calibrations_applied {
            detail.push_str(" (other-board calibrations applied)");
        } else {
            detail.push_str(" (other-board calibrations held back)");
        }
    }
    detail
}

/// Reverts any moves already performed during a failed apply pass, leaving the previous live data
/// intact.
fn rollback_during_apply(
    paths: &Paths,
    journal: &Journal,
    why: &str,
    ops: &mut dyn BootOps,
) -> BootAction {
    for dir in &journal.dirs {
        let live = paths.live(dir);
        let staged = paths.staged().join(dir);
        let prev = paths.prev().join(dir);
        // If staged was already moved to live, move it back to staged (or drop it) so prev can return.
        if !staged.exists()
            && live.exists()
            && (prev.exists() || !journal.had_live.contains(dir))
            && ops.rename(&live, &staged).is_err()
        {
            let _ = ops.remove_dir_all(&live);
        }
        if prev.exists() && !live.exists() {
            let _ = ops.rename(&prev, &live);
        }
    }
    let _ = ops.sync_dir(&paths.data);
    let _ = ops.remove_dir_all(&paths.prev());
    let _ = ops.remove_file(&paths.pending_good());
    let _ = ops.remove_file(&paths.journal());
    let _ = ops.remove_dir_all(&paths.staged());
    let mut record = journal.status("rolled-back", format!("rolled back: {why}"));
    record.calibrations_applied = false;
    let _ = ops.write_file(&paths.status(), record.encode().as_bytes());
    let _ = ops.sync_dir(&paths.root());
    BootAction::RolledBack(record)
}

/// Moves `<data>/.restore/prev/` back into place when the boot that applied the restore did not
/// become good (fallback or unconfirmed reboot).
fn rollback_unconfirmed(paths: &Paths, ops: &mut dyn BootOps) -> BootAction {
    let pending = match fs::read_to_string(paths.pending_good())
        .map_err(|e| e.to_string())
        .and_then(|t| PendingGood::decode(&t))
    {
        Ok(p) => p,
        Err(why) => {
            let record = StatusRecord {
                state: "rolled-back".into(),
                detail: format!("rolled back: unreadable pending-good ({why})"),
                boot_annotated: false,
                ..StatusRecord::none()
            };
            let _ = ops.write_file(&paths.status(), record.encode().as_bytes());
            let _ = ops.remove_file(&paths.pending_good());
            return BootAction::RolledBack(record);
        }
    };

    for dir in &pending.dirs {
        let live = paths.live(dir);
        let prev = paths.prev().join(dir);
        if live.exists() {
            let _ = ops.remove_dir_all(&live);
        }
        if prev.exists() {
            let _ = ops.rename(&prev, &live);
        }
    }
    let _ = ops.sync_dir(&paths.data);
    let _ = ops.remove_dir_all(&paths.prev());
    let _ = ops.remove_file(&paths.pending_good());
    let record = pending.status("rolled back: previous boot did not become good".into());
    let _ = ops.write_file(&paths.status(), record.encode().as_bytes());
    let _ = ops.sync_dir(&paths.root());
    BootAction::RolledBack(record)
}

/// Drops `<data>/.restore/pending-good` and `<data>/.restore/prev/` once the running boot is
/// marked good, committing the applied restore permanently.
pub fn commit_good(data: &Path) -> io::Result<()> {
    let paths = Paths::new(data);
    if paths.pending_good().exists() {
        fs::remove_file(paths.pending_good())?;
    }
    if paths.prev().exists() {
        fs::remove_dir_all(paths.prev())?;
    }
    if let Ok(dir) = File::open(paths.root()) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    /// Injects a power cut after `cut_after` filesystem operations (`RealBootOps` runs every op
    /// before that).
    struct CuttingOps {
        count: usize,
        cut_after: usize,
        cut_hit: bool,
    }

    impl CuttingOps {
        fn new(cut_after: usize) -> Self {
            Self {
                count: 0,
                cut_after,
                cut_hit: false,
            }
        }

        fn tick(&mut self) -> Result<(), OpError> {
            self.count += 1;
            if self.count > self.cut_after {
                self.cut_hit = true;
                return Err(OpError::PowerCut);
            }
            Ok(())
        }
    }

    impl BootOps for CuttingOps {
        fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), OpError> {
            self.tick()?;
            RealBootOps.write_file(path, bytes)
        }
        fn rename(&mut self, from: &Path, to: &Path) -> Result<(), OpError> {
            self.tick()?;
            RealBootOps.rename(from, to)
        }
        fn create_dir_all(&mut self, path: &Path) -> Result<(), OpError> {
            self.tick()?;
            RealBootOps.create_dir_all(path)
        }
        fn remove_file(&mut self, path: &Path) -> Result<(), OpError> {
            self.tick()?;
            RealBootOps.remove_file(path)
        }
        fn remove_dir_all(&mut self, path: &Path) -> Result<(), OpError> {
            self.tick()?;
            RealBootOps.remove_dir_all(path)
        }
        fn sync_dir(&mut self, path: &Path) -> Result<(), OpError> {
            self.tick()?;
            RealBootOps.sync_dir(path)
        }
    }

    /// Fails the Nth rename with `EIO` to test rollback during apply.
    struct FailingRenameOps {
        renames: usize,
        fail_on: usize,
    }

    impl BootOps for FailingRenameOps {
        fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), OpError> {
            RealBootOps.write_file(path, bytes)
        }
        fn rename(&mut self, from: &Path, to: &Path) -> Result<(), OpError> {
            self.renames += 1;
            if self.renames == self.fail_on {
                return Err(OpError::Io(io::Error::other("injected rename failure")));
            }
            RealBootOps.rename(from, to)
        }
        fn create_dir_all(&mut self, path: &Path) -> Result<(), OpError> {
            RealBootOps.create_dir_all(path)
        }
        fn remove_file(&mut self, path: &Path) -> Result<(), OpError> {
            RealBootOps.remove_file(path)
        }
        fn remove_dir_all(&mut self, path: &Path) -> Result<(), OpError> {
            RealBootOps.remove_dir_all(path)
        }
        fn sync_dir(&mut self, path: &Path) -> Result<(), OpError> {
            RealBootOps.sync_dir(path)
        }
    }

    fn seed_fixture(
        root: &Path,
        source_serial: &str,
        other_board_calibrations: bool,
        include_orion: bool,
    ) {
        // Existing live dirs.
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(root.join("app/state.txt"), b"old-app").unwrap();
        fs::create_dir_all(root.join("calibrations")).unwrap();
        fs::write(root.join("calibrations/cam.txt"), b"old-cal").unwrap();
        fs::create_dir_all(root.join("board/slots")).unwrap();
        fs::write(root.join("board/slots/state.env"), b"DEFAULT=a\n").unwrap();

        // Staged dirs.
        let paths = Paths::new(root);
        fs::create_dir_all(paths.staged().join("app")).unwrap();
        fs::write(paths.staged().join("app/state.txt"), b"new-app").unwrap();
        fs::create_dir_all(paths.staged().join("calibrations")).unwrap();
        fs::write(paths.staged().join("calibrations/cam.txt"), b"new-cal").unwrap();
        let mut dirs = vec!["app".to_string(), "calibrations".to_string()];
        if include_orion {
            fs::create_dir_all(paths.staged().join("orion")).unwrap();
            fs::write(paths.staged().join("orion/cfg.txt"), b"new-orion").unwrap();
            dirs.push("orion".to_string());
        }
        StagedInfo {
            source_serial: source_serial.into(),
            sha256: "a".repeat(64),
            members: 4,
            bytes: 32,
            has_calibrations: true,
            other_board_calibrations,
            dirs,
        }
        .save_at(&paths.staged_marker())
        .unwrap();
    }

    #[test]
    fn power_cut_at_every_step_finishes_forward_on_next_boot() {
        // First find total ops for a clean run.
        let probe_dir = TempDir::new("restore-count");
        seed_fixture(&probe_dir.0, "BOARD-1", false, true);
        let mut counter = CuttingOps::new(usize::MAX);
        let action = apply_at_boot(&probe_dir.0, Some("BOARD-1"), &mut counter);
        assert!(matches!(action, BootAction::Applied(_)), "{action:?}");
        let total_ops = counter.count;
        assert!(
            total_ops > 10,
            "expected >10 journaled ops, got {total_ops}"
        );

        // Inject a power cut after every single step up through removing the journal
        // (excluding only the trailing post-cleanup sync_dir) and verify the next boot
        // finishes forward cleanly with all new data in place and slots untouched.
        for cut_after in 0..(total_ops - 1) {
            let dir = TempDir::new(&format!("restore-cut-{cut_after}"));
            seed_fixture(&dir.0, "BOARD-1", false, true);
            let mut cutter = CuttingOps::new(cut_after);
            let first = apply_at_boot(&dir.0, Some("BOARD-1"), &mut cutter);
            assert_eq!(first, BootAction::PowerCut, "cut_after={cut_after}");
            assert!(cutter.cut_hit);

            // Next boot recovers cleanly.
            let second = apply_at_boot(&dir.0, Some("BOARD-1"), &mut RealBootOps);
            match second {
                BootAction::Applied(status) => {
                    assert_eq!(status.state, "applied");
                    assert!(status.calibrations_applied);
                    // Once journal was written (cut_after >= 2), next boot resumes and says so.
                    if cut_after >= 2 {
                        assert!(
                            status.detail.contains("finished after a power cut"),
                            "cut_after={cut_after}: {}",
                            status.detail
                        );
                    }
                }
                other => panic!("cut_after={cut_after}: expected Applied, got {other:?}"),
            }
            assert_eq!(fs::read(dir.0.join("app/state.txt")).unwrap(), b"new-app");
            assert_eq!(
                fs::read(dir.0.join("calibrations/cam.txt")).unwrap(),
                b"new-cal"
            );
            assert_eq!(fs::read(dir.0.join("orion/cfg.txt")).unwrap(), b"new-orion");
            assert_eq!(
                fs::read(dir.0.join("board/slots/state.env")).unwrap(),
                b"DEFAULT=a\n"
            );
            let paths = Paths::new(&dir.0);
            assert!(!paths.journal().exists());
            assert!(!paths.staged().exists());
            assert!(paths.pending_good().is_file());
            assert!(paths.prev().join("app/state.txt").is_file());
        }
    }

    #[test]
    fn fallback_boot_restores_prev_and_drops_new_only_dirs() {
        let dir = TempDir::new("restore-fallback");
        seed_fixture(&dir.0, "BOARD-1", false, true);

        let applied = apply_at_boot(&dir.0, Some("BOARD-1"), &mut RealBootOps);
        assert!(matches!(applied, BootAction::Applied(_)));
        assert_eq!(fs::read(dir.0.join("app/state.txt")).unwrap(), b"new-app");
        assert!(dir.0.join("orion/cfg.txt").is_file());

        // Boot did NOT become good (commit_good was not called). Next boot rolls back!
        let rolled = apply_at_boot(&dir.0, Some("BOARD-1"), &mut RealBootOps);
        match rolled {
            BootAction::RolledBack(status) => {
                assert_eq!(status.state, "rolled-back");
                assert!(
                    status.detail.contains("did not become good"),
                    "{}",
                    status.detail
                );
            }
            other => panic!("expected RolledBack, got {other:?}"),
        }
        assert_eq!(fs::read(dir.0.join("app/state.txt")).unwrap(), b"old-app");
        assert_eq!(
            fs::read(dir.0.join("calibrations/cam.txt")).unwrap(),
            b"old-cal"
        );
        // `orion` did not exist before the restore, so rollback removes it.
        assert!(!dir.0.join("orion").exists());
        assert!(!Paths::new(&dir.0).prev().exists());
        assert!(!Paths::new(&dir.0).pending_good().exists());
    }

    #[test]
    fn commit_good_drops_prev_and_keeps_restored_data_across_reboots() {
        let dir = TempDir::new("restore-good");
        seed_fixture(&dir.0, "BOARD-1", false, true);

        let applied = apply_at_boot(&dir.0, Some("BOARD-1"), &mut RealBootOps);
        assert!(matches!(applied, BootAction::Applied(_)));
        commit_good(&dir.0).unwrap();

        let paths = Paths::new(&dir.0);
        assert!(!paths.prev().exists());
        assert!(!paths.pending_good().exists());

        // Next boot does nothing and keeps the restored data and status.
        assert_eq!(
            apply_at_boot(&dir.0, Some("BOARD-1"), &mut RealBootOps),
            BootAction::Nothing
        );
        assert_eq!(fs::read(dir.0.join("app/state.txt")).unwrap(), b"new-app");
        assert_eq!(StatusRecord::load(&dir.0).state, "applied");
    }

    #[test]
    fn rename_failure_rolls_back_and_preserves_old_data() {
        for fail_on in 1..=5 {
            let dir = TempDir::new(&format!("restore-rename-fail-{fail_on}"));
            seed_fixture(&dir.0, "BOARD-1", false, true);
            let mut ops = FailingRenameOps {
                renames: 0,
                fail_on,
            };
            let action = apply_at_boot(&dir.0, Some("BOARD-1"), &mut ops);
            assert!(
                matches!(action, BootAction::RolledBack(_)),
                "fail_on={fail_on}: {action:?}"
            );
            assert_eq!(fs::read(dir.0.join("app/state.txt")).unwrap(), b"old-app");
            assert_eq!(
                fs::read(dir.0.join("calibrations/cam.txt")).unwrap(),
                b"old-cal"
            );
            assert!(!dir.0.join("orion").exists());
        }
    }

    #[test]
    fn other_board_calibrations_held_back_unless_explicitly_enabled() {
        // Held back by default when serial differs.
        let dir = TempDir::new("restore-other-held");
        seed_fixture(&dir.0, "BOARD-A", false, true);
        let action = apply_at_boot(&dir.0, Some("BOARD-B"), &mut RealBootOps);
        match action {
            BootAction::Applied(status) => {
                assert!(status.other_board);
                assert!(status.has_calibrations);
                assert!(!status.calibrations_applied);
                assert!(status.detail.contains("held back"), "{}", status.detail);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(fs::read(dir.0.join("app/state.txt")).unwrap(), b"new-app");
        assert_eq!(fs::read(dir.0.join("orion/cfg.txt")).unwrap(), b"new-orion");
        // Old calibrations untouched!
        assert_eq!(
            fs::read(dir.0.join("calibrations/cam.txt")).unwrap(),
            b"old-cal"
        );

        // Applied when other_board_calibrations = true.
        let dir2 = TempDir::new("restore-other-allowed");
        seed_fixture(&dir2.0, "BOARD-A", true, true);
        let action2 = apply_at_boot(&dir2.0, Some("BOARD-B"), &mut RealBootOps);
        match action2 {
            BootAction::Applied(status) => {
                assert!(status.other_board);
                assert!(status.has_calibrations);
                assert!(status.calibrations_applied);
                assert!(status.other_board_calibrations);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(
            fs::read(dir2.0.join("calibrations/cam.txt")).unwrap(),
            b"new-cal"
        );
    }
}
