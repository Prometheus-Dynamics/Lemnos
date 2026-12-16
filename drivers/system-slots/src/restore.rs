//! Board-side staging for `DATA-RESTORE`: checks an upload under `<data>/.restore/incoming/`
//! (`restore.json` + tar), verifies size, SHA-256, member paths/types and free space within the
//! 10 s/GiB (minimum 60 s) bound, unpacks into `<data>/.restore/staged/`, writes and fsyncs
//! `staged/RESTORE`, and clears `incoming/`.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lemnos_core::Status;
use lemnos_slot_store::json::{Json, quoted};
use lemnos_slot_store::restore::{self, ALLOWED_DIRS, Paths, StagedInfo, StatusRecord};
use lemnos_slot_store::tar::{Kind, Sink, Tar};
use sha2::{Digest, Sha256};

/// Minimum staging bound (60 s).
pub const MIN_BOUND: Duration = Duration::from_secs(60);
/// Per-GiB staging bound (10 s / GiB).
pub const SECS_PER_GIB: u64 = 10;
const GIB: u64 = 1 << 30;
const CHUNK: usize = 64 * 1024;

/// Blocking bound for staging a tar of `tar_size` bytes: 10 s per GiB, at least 60 s.
pub fn stage_bound(tar_size: u64) -> Duration {
    let gibs = tar_size.div_ceil(GIB);
    let secs = gibs.saturating_mul(SECS_PER_GIB).max(MIN_BOUND.as_secs());
    Duration::from_secs(secs)
}

/// Parsed `<data>/.restore/incoming/restore.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub tar: String,
    pub sha256: String,
    pub size: u64,
    pub source_serial: String,
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self, String> {
        let json = Json::parse(text).ok_or("restore.json: invalid JSON")?;
        let tar = json
            .get("tar")
            .and_then(Json::text)
            .ok_or("restore.json: missing string \"tar\"")?
            .to_string();
        if !valid_tar_name(&tar) {
            return Err(format!("restore.json: invalid tar filename {tar:?}"));
        }
        let sha256_raw = json
            .get("sha256")
            .and_then(Json::text)
            .ok_or("restore.json: missing string \"sha256\"")?;
        let sha256 = normalise_sha256(sha256_raw)
            .ok_or_else(|| format!("restore.json: invalid sha256 {sha256_raw:?}"))?;
        let size = json
            .get("size")
            .and_then(Json::u64)
            .ok_or("restore.json: missing non-negative integer \"size\"")?;
        let source_serial = json
            .get("source_serial")
            .and_then(Json::text)
            .ok_or("restore.json: missing string \"source_serial\"")?
            .to_string();
        Ok(Self {
            tar,
            sha256,
            size,
            source_serial,
        })
    }
}

fn valid_tar_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != ".orion"
        && name != restore::MANIFEST
        && !name.contains('/')
        && !name.contains('\0')
        && !name.starts_with('.')
}

fn normalise_sha256(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Normalises a cleaned tar member path to a path rooted at one of [`ALLOWED_DIRS`]
/// (`app`, `calibrations`, `orion`), accepting either `<dir>/...` or `data/<dir>/...`.
/// Returns `Ok(None)` for the bare `"data"` directory container itself, `Ok(Some((top, rel)))`
/// for allowed members, or `Err(reason)` naming any member outside the three allowed directories.
fn allowed_member_path(name: &str, kind: Kind) -> Result<Option<(&'static str, String)>, String> {
    if name == "data" && kind == Kind::Dir {
        return Ok(None);
    }
    let stripped = name.strip_prefix("data/").unwrap_or(name);
    let top = stripped.split('/').next().unwrap_or("");
    for allowed in ALLOWED_DIRS {
        if top == allowed {
            return Ok(Some((allowed, stripped.to_string())));
        }
    }
    Err(format!(
        "tar member {name:?} is outside app/, calibrations/ and orion/"
    ))
}

/// Pass 1 sink: validates every member path/kind and sums unpacked bytes with overflow checks.
struct InspectSink {
    members: u64,
    bytes: u64,
    dirs_seen: [bool; 3],
}

impl InspectSink {
    fn new() -> Self {
        Self {
            members: 0,
            bytes: 0,
            dirs_seen: [false; 3],
        }
    }

    fn dirs(&self) -> Vec<String> {
        ALLOWED_DIRS
            .iter()
            .enumerate()
            .filter(|&(i, _)| self.dirs_seen[i])
            .map(|(_, name)| (*name).to_string())
            .collect()
    }

    fn has_calibrations(&self) -> bool {
        self.dirs_seen[1]
    }
}

impl Sink for InspectSink {
    fn begin(&mut self, name: &str, kind: Kind, size: u64) -> Result<(), String> {
        let Some((top, _)) = allowed_member_path(name, kind)? else {
            return Ok(());
        };
        if let Some(idx) = ALLOWED_DIRS.iter().position(|d| *d == top) {
            self.dirs_seen[idx] = true;
        }
        self.members = self
            .members
            .checked_add(1)
            .ok_or("tar member count overflow")?;
        if kind == Kind::File {
            self.bytes = self
                .bytes
                .checked_add(size)
                .ok_or("tar unpacked size overflow")?;
        }
        Ok(())
    }

    fn data(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn end(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// Pass 2 sink: unpacks verified regular files and directories under `dest`, syncing each file.
struct UnpackSink {
    dest: PathBuf,
    current: Option<File>,
}

impl UnpackSink {
    fn new(dest: PathBuf) -> Self {
        Self {
            dest,
            current: None,
        }
    }
}

impl Sink for UnpackSink {
    fn begin(&mut self, name: &str, kind: Kind, _size: u64) -> Result<(), String> {
        let Some((_, rel)) = allowed_member_path(name, kind)? else {
            return Ok(());
        };
        let target = self.dest.join(&rel);
        match kind {
            Kind::Dir => {
                fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
            }
            Kind::File => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
                }
                let file =
                    File::create(&target).map_err(|e| format!("{}: {e}", target.display()))?;
                self.current = Some(file);
            }
        }
        Ok(())
    }

    fn data(&mut self, bytes: &[u8]) -> Result<(), String> {
        if let Some(file) = &mut self.current {
            file.write_all(bytes)
                .map_err(|e| format!("write staged file: {e}"))?;
        }
        Ok(())
    }

    fn end(&mut self) -> Result<(), String> {
        if let Some(file) = self.current.take() {
            file.sync_all()
                .map_err(|e| format!("sync staged file: {e}"))?;
        }
        Ok(())
    }
}

/// Reply returned by [`stage`] and serialized as JSON for `restore_stage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageReply {
    pub info: StagedInfo,
    pub other_board: bool,
}

impl StageReply {
    pub fn render_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\"source_serial\":");
        quoted(&self.info.source_serial, &mut out);
        out.push_str(",\"sha256\":");
        quoted(&self.info.sha256, &mut out);
        let _ = write!(
            out,
            ",\"members\":{},\"bytes\":{},\"has_calibrations\":{},\"other_board\":{},\"other_board_calibrations\":{},\"dirs\":[",
            self.info.members,
            self.info.bytes,
            self.info.has_calibrations,
            self.other_board,
            self.info.other_board_calibrations,
        );
        for (i, dir) in self.info.dirs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            quoted(dir, &mut out);
        }
        out.push_str("]}");
        out
    }
}

/// Refusal from [`stage`]: a wire status and human-readable explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageRefusal {
    pub status: Status,
    pub reason: String,
}

impl StageRefusal {
    fn new(status: Status, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
        }
    }
}

/// Checks whether `<data>/.restore/incoming/.orion/` currently holds any part file.
fn has_orion_part_file(paths: &Paths) -> Result<bool, StageRefusal> {
    let orion_dir = paths.incoming_orion();
    match fs::read_dir(&orion_dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StageRefusal::new(
            Status::IO,
            format!("cannot read {}: {e}", orion_dir.display()),
        )),
    }
}

/// Checks `<data>/.restore/incoming/` for any unexpected entry besides `.orion`, `restore.json`,
/// and the manifest's named `tar`.
fn check_incoming_entries(paths: &Paths, expected_tar: &str) -> Result<(), StageRefusal> {
    let entries = fs::read_dir(paths.incoming()).map_err(|e| {
        StageRefusal::new(
            Status::IO,
            format!("cannot read {}: {e}", paths.incoming().display()),
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| StageRefusal::new(Status::IO, e.to_string()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".orion" || name == restore::MANIFEST || name == expected_tar {
            continue;
        }
        return Err(StageRefusal::new(
            Status::INVALID_ARGUMENT,
            format!("incoming holds unnamed entry {name:?}: manifest names {expected_tar:?}"),
        ));
    }
    Ok(())
}

/// Syncs a directory tree recursively (directories only; files were synced on close).
fn sync_tree_dirs(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            sync_tree_dirs(&path)?;
        }
    }
    if let Ok(d) = File::open(dir) {
        d.sync_all()?;
    }
    Ok(())
}

/// Clears files/dirs inside `<data>/.restore/incoming/` without removing `incoming/` itself
/// (so its `root:orion 2770` ownership and permissions stay intact).
pub fn clear_incoming(paths: &Paths, keep_orion_dir: bool) {
    let Ok(entries) = fs::read_dir(paths.incoming()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        if name == ".orion" {
            if keep_orion_dir {
                continue;
            }
            // Clear contents inside `.orion` without deleting the dir itself.
            if let Ok(sub) = fs::read_dir(&path) {
                for item in sub.flatten() {
                    let p = item.path();
                    if p.is_dir() {
                        let _ = fs::remove_dir_all(&p);
                    } else {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
            continue;
        }
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    if let Ok(d) = File::open(paths.incoming()) {
        let _ = d.sync_all();
    }
}

/// Stages the uploaded backup in `<data>/.restore/incoming/` into `<data>/.restore/staged/`.
///
/// `free_bytes` reports available bytes on `<data>`. `bound_override`, when `Some`, overrides the
/// 10 s/GiB (min 60 s) staging deadline (used by unit tests to prove expiry handling).
pub fn stage(
    data: &Path,
    this_serial: Option<&str>,
    other_board_calibrations: bool,
    free_bytes: u64,
    bound_override: Option<Duration>,
) -> Result<StageReply, StageRefusal> {
    let paths = Paths::new(data);

    // 1. Refuse while Orion has an in-progress or interrupted upload part file.
    if has_orion_part_file(&paths)? {
        return Err(StageRefusal::new(
            Status::BUSY,
            "an upload is still under way or broke off",
        ));
    }

    // 2. Read and validate `incoming/restore.json`.
    let manifest_text = match fs::read_to_string(paths.manifest()) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(StageRefusal::new(
                Status::NOT_FOUND,
                "no manifest: the upload is not finished",
            ));
        }
        Err(e) => {
            return Err(StageRefusal::new(
                Status::IO,
                format!("cannot read restore.json: {e}"),
            ));
        }
    };
    let manifest = Manifest::parse(&manifest_text)
        .map_err(|why| StageRefusal::new(Status::INVALID_ARGUMENT, why))?;

    // 3. Refuse any unexpected/unnamed tar or file in `incoming/`.
    check_incoming_entries(&paths, &manifest.tar)?;

    // 4. Verify named tar exists, is a regular file (never a symlink), and matches manifest size.
    let tar_path = paths.incoming().join(&manifest.tar);
    let meta = match fs::symlink_metadata(&tar_path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(StageRefusal::new(
                Status::NOT_FOUND,
                format!("named tar {:?} is missing from incoming/", manifest.tar),
            ));
        }
        Err(e) => {
            return Err(StageRefusal::new(
                Status::IO,
                format!("cannot stat {:?}: {e}", manifest.tar),
            ));
        }
    };
    if !meta.file_type().is_file() {
        return Err(StageRefusal::new(
            Status::INVALID_ARGUMENT,
            format!("named tar {:?} is not a regular file", manifest.tar),
        ));
    }
    if meta.len() != manifest.size {
        return Err(StageRefusal::new(
            Status::INVALID_ARGUMENT,
            format!(
                "tar size mismatch: {} is {} bytes, manifest says {}",
                manifest.tar,
                meta.len(),
                manifest.size
            ),
        ));
    }

    let bound = bound_override.unwrap_or_else(|| stage_bound(manifest.size));
    let deadline = Instant::now() + bound;

    // 5. Pass 1: hash the tar and inspect every member (types, paths, unpacked bytes).
    let mut inspect = InspectSink::new();
    let mut tar = Tar::default();
    let mut hasher = Sha256::new();
    let mut file = File::open(&tar_path)
        .map_err(|e| StageRefusal::new(Status::IO, format!("cannot open tar: {e}")))?;
    let mut buf = [0u8; CHUNK];
    loop {
        if Instant::now() > deadline {
            return Err(StageRefusal::new(
                Status::TIMED_OUT,
                format!(
                    "restore staging exceeded its {} s time bound",
                    bound.as_secs()
                ),
            ));
        }
        let n = file
            .read(&mut buf)
            .map_err(|e| StageRefusal::new(Status::IO, format!("cannot read tar: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        tar.feed(&buf[..n], &mut inspect)
            .map_err(|why| StageRefusal::new(Status::INVALID_ARGUMENT, why))?;
    }
    if !tar.finished() {
        return Err(StageRefusal::new(
            Status::INVALID_ARGUMENT,
            "tar archive ended early without its end-of-archive blocks",
        ));
    }
    let got_sha = hex_digest(&hasher.finalize());
    if got_sha != manifest.sha256 {
        return Err(StageRefusal::new(
            Status::INVALID_ARGUMENT,
            format!(
                "tar sha256 mismatch: got {got_sha}, manifest says {}",
                manifest.sha256
            ),
        ));
    }
    let dirs = inspect.dirs();
    if dirs.is_empty() {
        return Err(StageRefusal::new(
            Status::INVALID_ARGUMENT,
            "backup tar holds none of app/, calibrations/ or orion/",
        ));
    }

    // 6. Check free space with the current live copy kept on disk.
    if inspect.bytes > free_bytes {
        return Err(StageRefusal::new(
            Status::from_errno(libc::ENOSPC),
            format!(
                "not enough free space to stage restore: need {} bytes, {} bytes free",
                inspect.bytes, free_bytes
            ),
        ));
    }

    // 7. Pass 2: unpack into a fresh temporary staging directory, write & fsync `RESTORE`.
    fs::create_dir_all(paths.root())
        .map_err(|e| StageRefusal::new(Status::IO, format!("cannot create .restore: {e}")))?;
    let tmp = paths.staged_tmp();
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)
        .map_err(|e| StageRefusal::new(Status::IO, format!("cannot create staging dir: {e}")))?;

    let unpack_result: Result<(), StageRefusal> = (|| {
        let mut tar = Tar::default();
        let mut sink = UnpackSink::new(tmp.clone());
        let mut file = File::open(&tar_path)
            .map_err(|e| StageRefusal::new(Status::IO, format!("cannot reopen tar: {e}")))?;
        loop {
            if Instant::now() > deadline {
                return Err(StageRefusal::new(
                    Status::TIMED_OUT,
                    format!(
                        "restore staging exceeded its {} s time bound",
                        bound.as_secs()
                    ),
                ));
            }
            let n = file
                .read(&mut buf)
                .map_err(|e| StageRefusal::new(Status::IO, format!("cannot read tar: {e}")))?;
            if n == 0 {
                break;
            }
            tar.feed(&buf[..n], &mut sink)
                .map_err(|why| StageRefusal::new(Status::IO, why))?;
        }
        // Ensure every declared top-level dir exists even if tar only contained file entries.
        for dir in &dirs {
            fs::create_dir_all(tmp.join(dir))
                .map_err(|e| StageRefusal::new(Status::IO, e.to_string()))?;
        }
        sync_tree_dirs(&tmp).map_err(|e| StageRefusal::new(Status::IO, e.to_string()))?;
        Ok(())
    })();

    if let Err(err) = unpack_result {
        let _ = fs::remove_dir_all(&tmp);
        if err.status == Status::TIMED_OUT {
            let _ = fs::remove_dir_all(paths.staged());
        }
        return Err(err);
    }

    let other_board = match this_serial {
        Some(serial) if !serial.is_empty() && !manifest.source_serial.is_empty() => {
            serial != manifest.source_serial
        }
        _ => !manifest.source_serial.is_empty(),
    };

    let info = StagedInfo {
        source_serial: manifest.source_serial,
        sha256: manifest.sha256,
        members: inspect.members,
        bytes: inspect.bytes,
        has_calibrations: inspect.has_calibrations(),
        other_board_calibrations,
        dirs,
    };

    // Write and fsync `staged-tmp/RESTORE`, then replace any prior `staged/`.
    if let Err(e) = info.save_at(&tmp.join(restore::MARKER)) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(StageRefusal::new(
            Status::IO,
            format!("cannot write RESTORE marker: {e}"),
        ));
    }
    if paths.staged().exists() {
        let _ = fs::remove_dir_all(paths.staged());
    }
    if let Err(e) = fs::rename(&tmp, paths.staged()) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(StageRefusal::new(
            Status::IO,
            format!("cannot publish staged/: {e}"),
        ));
    }
    if let Ok(d) = File::open(paths.root()) {
        let _ = d.sync_all();
    }

    // 8. Clear `incoming/` (tar and manifest) while preserving `incoming/.orion/`.
    clear_incoming(&paths, true);

    // 9. Persist status as `staged`.
    let status = StatusRecord {
        state: "staged".into(),
        detail: "staged for next boot".into(),
        source_serial: info.source_serial.clone(),
        sha256: info.sha256.clone(),
        members: info.members,
        bytes: info.bytes,
        has_calibrations: info.has_calibrations,
        calibrations_applied: false,
        other_board,
        other_board_calibrations,
        boot_annotated: true,
    };
    let _ = status.save(data);

    Ok(StageReply { info, other_board })
}

/// Drops any staged restore and clears `incoming/` (including any abandoned `.orion/` part files).
pub fn cancel(data: &Path) -> io::Result<()> {
    let paths = Paths::new(data);
    if paths.staged().exists() {
        fs::remove_dir_all(paths.staged())?;
    }
    if paths.staged_tmp().exists() {
        fs::remove_dir_all(paths.staged_tmp())?;
    }
    clear_incoming(&paths, false);
    let current = StatusRecord::load(data);
    if current.state == "staged" && paths.status().exists() {
        fs::remove_file(paths.status())?;
    }
    Ok(())
}

/// Clears a terminal persisted restore status (`applied`, `rolled-back`, `refused`).
/// Refuses with `Status::BUSY` while a restore is actively staged.
pub fn ack(data: &Path) -> Result<(), Status> {
    let paths = Paths::new(data);
    if restore::has_staged(data) {
        return Err(Status::BUSY);
    }
    if paths.status().exists() {
        fs::remove_file(paths.status()).map_err(|_| Status::IO)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_scratch::Scratch;

    fn scratch(label: &str) -> Scratch {
        let dir = Scratch::adopt(std::env::temp_dir().join(format!(
            "system-slots-restore-{label}-{}",
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Builds a valid ustar archive from `(path, typeflag, data)` entries.
    fn make_tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, typeflag, data) in entries {
            let mut hdr = [0u8; 512];
            let nb = name.as_bytes();
            hdr[..nb.len()].copy_from_slice(nb);
            hdr[100..108].copy_from_slice(b"0000644\0");
            hdr[108..116].copy_from_slice(b"0000000\0");
            hdr[116..124].copy_from_slice(b"0000000\0");
            let size_str = format!("{:011o}\0", data.len());
            hdr[124..136].copy_from_slice(size_str.as_bytes());
            hdr[136..148].copy_from_slice(b"00000000000\0");
            hdr[148..156].fill(b' ');
            hdr[156] = typeflag;
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[263..265].copy_from_slice(b"00");
            let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
            let sum_str = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(sum_str.as_bytes());
            out.extend_from_slice(&hdr);
            if !data.is_empty() {
                out.extend_from_slice(data);
                let rem = data.len() % 512;
                if rem != 0 {
                    out.resize(out.len() + (512 - rem), 0);
                }
            }
        }
        // Two zero end-of-archive blocks.
        out.resize(out.len() + 1024, 0);
        out
    }

    fn write_upload(data: &Path, tar_name: &str, tar_bytes: &[u8], serial: &str) -> String {
        let paths = Paths::new(data);
        fs::create_dir_all(paths.incoming()).unwrap();
        fs::write(paths.incoming().join(tar_name), tar_bytes).unwrap();
        let sha = hex_digest(&Sha256::digest(tar_bytes));
        let manifest = format!(
            "{{\"tar\":\"{tar_name}\",\"sha256\":\"{sha}\",\"size\":{},\"source_serial\":\"{serial}\"}}\n",
            tar_bytes.len()
        );
        fs::write(paths.manifest(), manifest).unwrap();
        sha
    }

    #[test]
    fn stages_valid_backup_writes_marker_clears_incoming_and_reports_calibrations() {
        let dir = scratch("valid");
        let tar = make_tar(&[
            ("app/", b'5', b""),
            ("app/cfg.toml", b'0', b"mode = 1\n"),
            ("calibrations/", b'5', b""),
            ("calibrations/lens.json", b'0', b"{}"),
            ("orion/peers.txt", b'0', b"p1\n"),
        ]);
        let sha = write_upload(&dir, "backup.tar", &tar, "SER-123");

        let reply = stage(&dir, Some("SER-123"), false, 1024 * 1024, None).unwrap();
        assert_eq!(reply.info.source_serial, "SER-123");
        assert_eq!(reply.info.sha256, sha);
        assert!(reply.info.has_calibrations);
        assert!(!reply.other_board);
        assert_eq!(reply.info.dirs, vec!["app", "calibrations", "orion"]);
        assert_eq!(reply.info.bytes, 14);

        let paths = Paths::new(&*dir);
        assert!(paths.staged_marker().is_file());
        assert_eq!(
            fs::read(paths.staged().join("app/cfg.toml")).unwrap(),
            b"mode = 1\n"
        );
        assert_eq!(
            fs::read(paths.staged().join("orion/peers.txt")).unwrap(),
            b"p1\n"
        );
        // `incoming/` tar and manifest cleared after staging.
        assert!(!paths.manifest().exists());
        assert!(!paths.incoming().join("backup.tar").exists());
        assert!(paths.incoming().is_dir());
    }

    #[test]
    fn refuses_missing_manifest_and_in_progress_orion_part() {
        let dir = scratch("manifest-and-part");
        let paths = Paths::new(&*dir);
        fs::create_dir_all(paths.incoming()).unwrap();

        let err = stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap_err();
        assert_eq!(err.status, Status::NOT_FOUND);
        assert!(err.reason.contains("no manifest"), "{}", err.reason);

        // With `.orion/` part file present, refuse even if manifest exists.
        let tar = make_tar(&[("app/a", b'0', b"x")]);
        write_upload(&dir, "b.tar", &tar, "S1");
        fs::create_dir_all(paths.incoming_orion()).unwrap();
        fs::write(paths.incoming_orion().join("b.tar.part"), b"partial").unwrap();

        let err = stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap_err();
        assert_eq!(err.status, Status::BUSY);
        assert!(
            err.reason.contains("still under way or broke off"),
            "{}",
            err.reason
        );
    }

    #[test]
    fn refuses_unnamed_tar_size_mismatch_and_sha256_mismatch() {
        let dir = scratch("integrity");
        let tar = make_tar(&[("app/a", b'0', b"hello")]);
        write_upload(&dir, "b.tar", &tar, "S1");
        let paths = Paths::new(&*dir);

        // Extra unnamed file in incoming/.
        fs::write(paths.incoming().join("stray.tar"), b"junk").unwrap();
        let err = stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap_err();
        assert_eq!(err.status, Status::INVALID_ARGUMENT);
        assert!(err.reason.contains("stray.tar"), "{}", err.reason);
        fs::remove_file(paths.incoming().join("stray.tar")).unwrap();

        // Wrong size in manifest.
        let bad_size = format!(
            "{{\"tar\":\"b.tar\",\"sha256\":\"{}\",\"size\":999999,\"source_serial\":\"S1\"}}",
            "0".repeat(64)
        );
        fs::write(paths.manifest(), bad_size).unwrap();
        let err = stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap_err();
        assert_eq!(err.status, Status::INVALID_ARGUMENT);
        assert!(err.reason.contains("size mismatch"), "{}", err.reason);

        // Wrong sha256 in manifest.
        let bad_sha = format!(
            "{{\"tar\":\"b.tar\",\"sha256\":\"{}\",\"size\":{},\"source_serial\":\"S1\"}}",
            "f".repeat(64),
            tar.len()
        );
        fs::write(paths.manifest(), bad_sha).unwrap();
        let err = stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap_err();
        assert_eq!(err.status, Status::INVALID_ARGUMENT);
        assert!(err.reason.contains("sha256 mismatch"), "{}", err.reason);
    }

    #[test]
    fn refuses_disallowed_members_links_dotdot_and_absolute_paths() {
        type TarEntry<'a> = (&'a str, u8, &'a [u8]);
        let cases: &[(&str, &[TarEntry<'_>], &str)] = &[
            (
                "outside-dir",
                &[
                    ("app/ok", b'0', b"1"),
                    ("board/slots/state.env", b'0', b"x"),
                ],
                "board/slots/state.env",
            ),
            (
                "slots-dir",
                &[("slots/os-1.erofs", b'0', b"x")],
                "slots/os-1.erofs",
            ),
            (
                "symlink",
                &[("app/link", b'2', b"")],
                "only files and directories",
            ),
            (
                "hardlink",
                &[("app/hard", b'1', b"")],
                "only files and directories",
            ),
            (
                "fifo",
                &[("app/pipe", b'6', b"")],
                "only files and directories",
            ),
            (
                "dotdot",
                &[("app/../etc/passwd", b'0', b"x")],
                "reaches out",
            ),
            ("abs", &[("/data/app/x", b'0', b"x")], "absolute path"),
        ];
        for (label, entries, needle) in cases {
            let dir = scratch(label);
            let tar = make_tar(entries);
            write_upload(&dir, "b.tar", &tar, "S1");
            let err = stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap_err();
            assert_eq!(err.status, Status::INVALID_ARGUMENT, "{label}: {err:?}");
            assert!(
                err.reason.contains(needle),
                "{label}: expected {needle:?} in {:?}",
                err.reason
            );
            assert!(
                !restore::has_staged(&dir),
                "{label}: nothing staged on refusal"
            );
        }
    }

    #[test]
    fn refuses_insufficient_free_space_and_expired_bound() {
        let dir = scratch("space-and-timeout");
        let tar = make_tar(&[("app/big.bin", b'0', &[0x55; 4096])]);
        write_upload(&dir, "b.tar", &tar, "S1");

        let err = stage(&dir, Some("S1"), false, 1024, None).unwrap_err();
        assert_eq!(err.status, Status::from_errno(libc::ENOSPC));
        assert!(err.reason.contains("free space"), "{}", err.reason);

        // Zero-duration bound expires immediately and keeps nothing staged.
        let err = stage(&dir, Some("S1"), false, 1024 * 1024, Some(Duration::ZERO)).unwrap_err();
        assert_eq!(err.status, Status::TIMED_OUT);
        assert!(!restore::has_staged(&dir));
    }

    #[test]
    fn second_stage_replaces_first_and_cancel_clears_staged_and_incoming() {
        let dir = scratch("replace-and-cancel");
        let tar1 = make_tar(&[("app/v", b'0', b"one")]);
        write_upload(&dir, "b1.tar", &tar1, "S1");
        stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap();
        assert_eq!(
            fs::read(Paths::new(&*dir).staged().join("app/v")).unwrap(),
            b"one"
        );

        let tar2 = make_tar(&[("app/v", b'0', b"two")]);
        write_upload(&dir, "b2.tar", &tar2, "S1");
        stage(&dir, Some("S1"), false, 1024 * 1024, None).unwrap();
        assert_eq!(
            fs::read(Paths::new(&*dir).staged().join("app/v")).unwrap(),
            b"two"
        );

        // Put an un-staged upload in incoming/ too, then cancel drops both.
        write_upload(&dir, "b3.tar", &tar1, "S1");
        cancel(&dir).unwrap();
        assert!(!restore::has_staged(&dir));
        assert!(!Paths::new(&*dir).manifest().exists());
        assert!(!Paths::new(&*dir).incoming().join("b3.tar").exists());
        assert_eq!(StatusRecord::load(&dir).state, "none");
    }

    #[test]
    fn stage_bound_is_10s_per_gib_with_60s_floor() {
        assert_eq!(stage_bound(0), Duration::from_secs(60));
        assert_eq!(stage_bound(100), Duration::from_secs(60));
        assert_eq!(stage_bound(6 * GIB), Duration::from_secs(60));
        assert_eq!(stage_bound(6 * GIB + 1), Duration::from_secs(70));
        assert_eq!(stage_bound(10 * GIB), Duration::from_secs(100));
    }
}
