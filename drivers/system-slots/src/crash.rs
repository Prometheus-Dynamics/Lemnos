//! The crash log (`docs/slots.md`, "The crash log"): the previous boot's pstore record, put in the
//! boot history's crash index.
//!
//! A board declares the log with `crash_log` (the pstore mount, `/sys/fs/pstore` on a systemd image).
//! Unset, nothing here runs and the boot history is what it was. The driver never mounts pstore: a
//! declared log whose mount is missing is reported in `info` and the boot goes on.
//!
//! pstore is root's (mode 0750), and the daemon has dropped to its own user when the record step runs.
//! So the two root-only steps run in the root phase, before the drop: [`hold`] lists the records and
//! opens the one the log keeps, and clears records the index already holds. The record step, after the
//! drop, reads the held listing and the held record, stores it (`replace`, fsynced) and leaves pstore
//! as it is. The next start's root phase finds the record in the index and clears it. A failure before
//! the index row keeps every record on pstore, and the index's key keeps a second copy from being stored.

use std::fs;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lemnos_slot_store::boots;
use lemnos_slot_store::store::{Layout, replace};

/// The state directory's folder of record texts, one file per boot: `crash/<n>`.
pub const TEXTS: &str = "crash";
/// The state directory's index: one line per stored record.
pub const INDEX: &str = "crashes";
/// The tail kept when `crash_bytes` is not given, in bytes.
pub const DEFAULT_BYTES: usize = 8192;
/// The largest `crash_bytes` a board may give.
pub const MAX_BYTES: usize = 65536;

/// One pstore record, as the kernel lists it. Its key for the index is all three fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: String,
    pub size: u64,
    pub mtime: u64,
}

/// The pstore records a board's crash log reads and clears. The driver's one implementation reads a
/// directory (or, after the root phase, what it held); the tests give a fake.
pub trait Pstore: Send {
    /// The directory the records are in, for the words `info` shows.
    fn dir(&self) -> PathBuf;
    /// Whether the directory is a mount of its own (pstore is mounted there).
    fn mounted(&self) -> bool;
    /// Every record in the directory.
    fn records(&self) -> io::Result<Vec<Record>>;
    /// The last `bytes` bytes of `record` (all of it when it is shorter).
    fn tail(&self, record: &Record, bytes: usize) -> io::Result<Vec<u8>>;
    /// Removes `record`. Only the root phase removes records: the record step never does.
    fn remove(&self, record: &Record) -> io::Result<()>;
}

/// The pstore directory on the running kernel.
pub struct FsPstore {
    dir: PathBuf,
}

impl FsPstore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
}

/// What the root phase could not do with the directory: the error, kept so it can be said again.
#[derive(Debug, Clone)]
struct Failure {
    raw: Option<i32>,
    kind: io::ErrorKind,
    text: String,
}

impl Failure {
    fn of(err: &io::Error) -> Self {
        Self {
            raw: err.raw_os_error(),
            kind: err.kind(),
            text: err.to_string(),
        }
    }

    fn error(&self) -> io::Error {
        match self.raw {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::new(self.kind, self.text.clone()),
        }
    }
}

/// What the root phase held for one pstore directory, read before the drop.
struct Hold {
    dir: PathBuf,
    /// The listing as root read it, after the records the index holds were cleared; or why it failed.
    listing: Result<Vec<Record>, Failure>,
    /// The record the log keeps, opened as root: its name and the open file.
    open: Option<(String, fs::File)>,
    /// The words the root phase settled, when it cleared pstore: the record step then stores nothing.
    note: Option<String>,
}

/// The holds of the running daemon, one per declared pstore directory.
static HELD: Mutex<Vec<Hold>> = Mutex::new(Vec::new());

/// Runs `f` on the hold for `dir`, when the root phase made one.
fn with_hold<T>(dir: &Path, f: impl FnOnce(&Hold) -> T) -> Option<T> {
    let held = HELD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    held.iter().find(|hold| hold.dir == dir).map(f)
}

impl Pstore for FsPstore {
    fn dir(&self) -> PathBuf {
        self.dir.clone()
    }

    fn mounted(&self) -> bool {
        is_mounted(&self.dir)
    }

    fn records(&self) -> io::Result<Vec<Record>> {
        match with_hold(&self.dir, |hold| hold.listing.clone()) {
            Some(listing) => listing.map_err(|failure| failure.error()),
            None => list(&self.dir),
        }
    }

    fn tail(&self, record: &Record, bytes: usize) -> io::Result<Vec<u8>> {
        let held = with_hold(&self.dir, |hold| {
            hold.open
                .as_ref()
                .filter(|(name, _)| name == &record.name)
                .map(|(_, file)| read_tail(file, bytes))
        })
        .flatten();
        match held {
            Some(tail) => tail,
            None => read_tail(&fs::File::open(self.dir.join(&record.name))?, bytes),
        }
    }

    fn remove(&self, record: &Record) -> io::Result<()> {
        fs::remove_file(self.dir.join(&record.name))
    }
}

/// A mount has its own device number: a directory that shares its parent's is not one.
/// Whether `dir` is a mount of its own: pstore's mount, as the root phase and the record step see it.
pub fn is_mounted(dir: &Path) -> bool {
    let Some(parent) = dir.parent() else {
        return false;
    };
    match (fs::metadata(dir), fs::metadata(parent)) {
        (Ok(dir), Ok(parent)) => dir.is_dir() && dir.dev() != parent.dev(),
        _ => false,
    }
}

/// Every regular file in `dir`, with its size and modification time.
fn list(dir: &Path) -> io::Result<Vec<Record>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        out.push(Record {
            name: entry.file_name().to_string_lossy().into_owned(),
            size: meta.len(),
            mtime: u64::try_from(meta.mtime()).unwrap_or(0),
        });
    }
    Ok(out)
}

/// The last `bytes` bytes of an open record, read at their offset (the file's position is not used).
fn read_tail(file: &fs::File, bytes: usize) -> io::Result<Vec<u8>> {
    let len = file.metadata()?.len();
    let keep = u64::try_from(bytes).unwrap_or(u64::MAX).min(len);
    let mut buf = vec![0u8; usize::try_from(keep).unwrap_or(0)];
    file.read_exact_at(&mut buf, len - keep)?;
    Ok(buf)
}

/// The boot whose entry the record goes in: this boot's own, as the history writes it.
pub struct Start<'a> {
    pub boot: &'a str,
    pub slot: &'a str,
    pub outcome: &'a str,
    pub reset: &'a str,
    pub requested: &'a str,
    /// Whether the board's clock was unknown when the boot began (the history's `utc-unknown`).
    pub utc_unknown: bool,
    pub keep: usize,
}

/// What [`record`] did: whether the boot's history entry was written (`appended`, as the caller
/// takes the boot's request away on that), and the words `info` shows for the crash log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub appended: bool,
    pub note: String,
}

/// The root phase's part of the crash log, run as root before the drop for a declared `dir`. It
/// lists the records and, when the index already holds the newest dmesg (else console) record, clears
/// pstore: that record was stored by an earlier boot. Otherwise it opens that record and leaves every
/// record on pstore for the record step after the drop, which stores it. Returns one line for the
/// daemon's log.
///
/// `mounted` is whether `dir` is pstore's own mount: the caller says so, and a directory that is not
/// one is never listed, let alone cleared.
pub fn hold(dir: &Path, layout: &Layout, mounted: bool) -> String {
    if !mounted {
        return format!("crash log: {} is not mounted", dir.display());
    }
    let mut hold = Hold {
        dir: dir.to_path_buf(),
        listing: Ok(Vec::new()),
        open: None,
        note: None,
    };
    let line = match list(dir) {
        Err(err) => {
            let note = unreadable(dir, &err);
            hold.listing = Err(Failure::of(&err));
            hold.note = Some(note.clone());
            note
        }
        Ok(records) => match pick(&records).cloned() {
            Some(record) if !stored(layout, &record) => {
                hold.open = fs::File::open(dir.join(&record.name))
                    .ok()
                    .map(|file| (record.name.clone(), file));
                hold.listing = Ok(records);
                format!("crash log: {} kept for the record step", record.name)
            }
            chosen => {
                let empty = records.is_empty();
                let (remaining, first) = clear_all(dir, records);
                let done = match &chosen {
                    None if empty => None,
                    None => Some(
                        "crash log: no dmesg or console record from the last boot; pstore cleared"
                            .to_string(),
                    ),
                    Some(record) => Some(format!(
                        "crash log: {} was stored by an earlier run; pstore cleared",
                        record.name
                    )),
                };
                let note = match (done, first) {
                    (None, _) => "crash log: no record from the last boot".to_string(),
                    (Some(done), None) => done,
                    (Some(done), Some(err)) => {
                        format!("{done}; clearing pstore failed: {err}")
                    }
                };
                hold.listing = Ok(remaining);
                hold.note = Some(note.clone());
                note
            }
        },
    };
    let mut held = HELD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    held.retain(|old| old.dir != dir);
    held.push(hold);
    line
}

/// The record step's note, as the root phase settled it when it cleared pstore. Taken: one record step
/// reports it, and a later one (in this process) reads what is held then.
fn held_note(dir: &Path) -> Option<String> {
    let mut held = HELD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    held.iter_mut()
        .find(|hold| hold.dir == dir)
        .and_then(|hold| hold.note.take())
}

/// Records this boot in the history and, when the board declares a crash log, stores the previous
/// boot's record (see the module's order). `pstore` is the declared log and the tail size in bytes;
/// `None` is no crash log: the history is written as it always was. Nothing is removed here.
pub fn record(layout: &Layout, start: Start, pstore: Option<(&dyn Pstore, usize)>) -> Recorded {
    let Some((pstore, bytes)) = pstore else {
        return Recorded {
            appended: append(layout, &start).is_ok(),
            note: String::new(),
        };
    };
    let dir = pstore.dir();
    if !pstore.mounted() {
        return Recorded {
            appended: append(layout, &start).is_ok(),
            note: format!("crash log: {} is not mounted", dir.display()),
        };
    }
    // The records are read before anything is written. A root phase's note for this boot wins: it
    // says what the root phase did with pstore, and nothing is stored after it.
    let listed = pstore.records();
    let root_note = held_note(&dir);
    let chosen = listed
        .as_ref()
        .ok()
        .and_then(|records| pick(records))
        .cloned();
    let tail = match &chosen {
        Some(record) if root_note.is_none() && !stored(layout, record) => {
            Some(pstore.tail(record, bytes))
        }
        _ => None,
    };
    let appended = append(layout, &start);
    let note = match (root_note, listed) {
        (Some(note), _) => note,
        (None, Err(err)) => unreadable(&dir, &err),
        (None, Ok(records)) => match (chosen, tail) {
            (None, _) if records.is_empty() => "crash log: no record from the last boot".into(),
            (None, _) => {
                "crash log: no dmesg or console record from the last boot; pstore kept".into()
            }
            (Some(record), None) => format!(
                "crash log: {} was stored by an earlier run; pstore kept until the next start",
                record.name
            ),
            (Some(record), Some(Err(err))) => format!(
                "crash log: unreadable: {}: {err}: the record is not stored",
                record.name
            ),
            (Some(record), Some(Ok(tail))) => match entry_for(layout, start.boot) {
                None => format!(
                    "crash log: {} kept on pstore: this boot has no history entry",
                    record.name
                ),
                Some(n) => match store(layout, n, start.boot, &record, &tail) {
                    Err(err) => format!("crash log: {} kept on pstore: {err}", record.name),
                    Ok(cut) => format!(
                        "crash log: stored {} ({} bytes, kept {}, cut {cut}) as boot {n}; pstore is cleared at the next start",
                        record.name,
                        record.size,
                        tail.len()
                    ),
                },
            },
        },
    };
    Recorded {
        appended: appended.is_ok(),
        note,
    }
}

/// The words for a pstore directory that cannot be read: a permission refusal is its own state.
fn unreadable(dir: &Path, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::PermissionDenied {
        format!(
            "crash log: unreadable: permission denied on {}: the record is not stored",
            dir.display()
        )
    } else {
        format!(
            "crash log: unreadable: {}: {err}: the record is not stored",
            dir.display()
        )
    }
}

/// The record `info` and the index name first: the newest `dmesg-*`, else the newest `console-*`.
fn pick(records: &[Record]) -> Option<&Record> {
    let newest = |prefix: &str| {
        records
            .iter()
            .filter(|record| record.name.starts_with(prefix))
            .max_by(|a, b| (a.mtime, &a.name).cmp(&(b.mtime, &b.name)))
    };
    newest("dmesg-").or_else(|| newest("console-"))
}

/// Removes every record (root only). Returns the records that stayed and the first error.
fn clear_all(dir: &Path, records: Vec<Record>) -> (Vec<Record>, Option<io::Error>) {
    let mut first = None;
    let mut remaining = Vec::new();
    for record in records {
        if let Err(err) = fs::remove_file(dir.join(&record.name)) {
            first.get_or_insert(err);
            remaining.push(record);
        }
    }
    (remaining, first)
}

fn append(layout: &Layout, start: &Start) -> io::Result<bool> {
    boots::append(
        layout,
        start.boot,
        start.slot,
        start.outcome,
        start.reset,
        start.requested,
        start.utc_unknown,
        start.keep,
    )
}

/// This boot's history entry number, when it has one.
fn entry_for(layout: &Layout, boot: &str) -> Option<u64> {
    let boot = boots::field(boot);
    boots::load(layout)
        .iter()
        .rev()
        .find(|entry| entry.boot == boot)
        .map(|entry| entry.n)
}

/// One index row: the boot it was stored for, the record's key, what was kept, and its status.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    n: u64,
    boot: String,
    record: Record,
    kept: u64,
}

impl Row {
    fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {} stored\n",
            self.n,
            boots::field(&self.boot),
            boots::field(&self.record.name),
            self.record.size,
            self.record.mtime,
            self.kept
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split_whitespace();
        let row = Self {
            n: parts.next()?.parse().ok()?,
            boot: parts.next()?.to_string(),
            record: Record {
                name: parts.next()?.to_string(),
                size: parts.next()?.parse().ok()?,
                mtime: parts.next()?.parse().ok()?,
            },
            kept: parts.next()?.parse().ok()?,
        };
        (parts.next()? == "stored" && parts.next().is_none()).then_some(row)
    }
}

fn index(layout: &Layout) -> Vec<Row> {
    fs::read_to_string(layout.marker(INDEX))
        .map(|text| text.lines().filter_map(Row::parse).collect())
        .unwrap_or_default()
}

/// Whether the index already holds this record (its name, size and mtime).
fn stored(layout: &Layout, record: &Record) -> bool {
    index(layout).iter().any(|row| &row.record == record)
}

/// Writes the record's text and its index row for boot `n`, both fsynced, then drops the rows and
/// texts of boots the history no longer keeps. Returns the bytes cut before the tail.
fn store(layout: &Layout, n: u64, boot: &str, record: &Record, tail: &[u8]) -> io::Result<u64> {
    let cut = record.size.saturating_sub(tail.len() as u64);
    let mut text = Vec::with_capacity(tail.len() + 64);
    if cut > 0 {
        text.extend_from_slice(format!("cut: {cut} bytes before this not kept\n").as_bytes());
    }
    text.extend_from_slice(tail);
    let texts = layout.state_dir().join(TEXTS);
    fs::create_dir_all(&texts)?;
    replace(&texts.join(n.to_string()), &text)?;

    let mut rows = index(layout);
    rows.push(Row {
        n,
        boot: boot.to_string(),
        record: record.clone(),
        kept: tail.len() as u64,
    });
    let kept_boots: Vec<u64> = boots::load(layout).iter().map(|entry| entry.n).collect();
    rows.retain(|row| kept_boots.contains(&row.n));
    let mut body = String::new();
    for row in &rows {
        body.push_str(&row.line());
    }
    replace(&layout.marker(INDEX), body.as_bytes())?;
    // The texts of the boots the index no longer holds go too; a failure to remove one is harmless.
    if let Ok(entries) = fs::read_dir(&texts) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let held = name
                .parse::<u64>()
                .is_ok_and(|held| rows.iter().any(|row| row.n == held));
            if !held {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(cut)
}
