//! The first-flash driver on temp files: a target file stands in for the disk, and a fake mount
//! table stands in for `/proc/self/mountinfo`. Nothing here touches a real device or mount.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use ed25519_dalek::{Signer, SigningKey};
use lemnos_contract_indicator::{Indicator as IndicatorContract, NO_PROGRESS};
use lemnos_contract_system_flash::{FORMAT_RAW, FORMAT_XZ, Flash};
use lemnos_core::{
    BoardDevice, BoardView, CallerId, Config, ConfigValue, Decode, Dev, Health, JobId, JobState,
    Lifecycle, LocalCaller, MethodId, Origin, Reader, Reply, Result, Router, Status,
};
use lemnos_driver_system_flash::SystemFlash;
use lemnos_driver_system_flash::manifest::{self, DISK};
use lemnos_driver_system_flash::target::major_minor;
use lemnos_measure::test_alloc::{Counting, peak_bytes};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const BOARD: &str = "flash-test";
const SMALL_SHA: &str = "f30a82fe97de9b784dd7b5735958b28dbfa95f94c0ba6d4834b441ab78b65c58";
const BIG_SHA: &str = "12909e5cc5d1435045c74802b576d464d7de0f020b192235a415030e642eccfd";
const SMALL: u64 = 16 * 1024;
const EIGHT_MIB: u64 = 8 << 20;
const SIGNED: &str = "signed.img.xz";

fn fixture(name: &str) -> Vec<u8> {
    let path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "data", name]
        .iter()
        .collect();
    fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A scratch directory, removed when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lemnos-flash-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The settings a test driver is started with.
struct Rig {
    dir: Dir,
    target: PathBuf,
    mountinfo: PathBuf,
    keys: Option<PathBuf>,
    allow: bool,
    require_signed: bool,
    /// The removed per-device key, as an old board file still has it.
    legacy_key: bool,
    board: &'static str,
    max_dict_mb: Option<i64>,
    /// The NAND settings, when the target is a `mtd` partition (a temp file standing in for it).
    mtd: Option<MtdRig>,
    /// The devices that prove the board, when its file names any.
    proof: Option<&'static [&'static str]>,
}

/// The NAND settings of a test target: its geometry, bad blocks and image kind.
#[derive(Clone)]
struct MtdRig {
    image: &'static str,
    erase: i64,
    write: i64,
    bad: Vec<u64>,
    index: Option<i64>,
    sysfs: Option<PathBuf>,
}

impl Rig {
    fn new(label: &str, target_bytes: u64) -> Self {
        let dir = Dir::new(label);
        let target = dir.path("disk.img");
        File::create(&target)
            .unwrap()
            .set_len(target_bytes)
            .unwrap();
        let mountinfo = dir.path("mountinfo");
        // A table with nothing on the target: a RAM-only flasher's root.
        fs::write(&mountinfo, "1 0 0:1 / / rw - rootfs rootfs rw\n").unwrap();
        Self {
            dir,
            target,
            mountinfo,
            keys: None,
            allow: true,
            require_signed: false,
            legacy_key: false,
            board: BOARD,
            max_dict_mb: None,
            mtd: None,
            proof: None,
        }
    }

    /// Writes the key file the board trusts: `keys` lines, one per key given.
    fn trust(&mut self, keys: &[SigningKey]) {
        let mut text = String::new();
        for key in keys {
            text.push_str(&format!(
                "{} the flash test key\n",
                hex(key.verifying_key().as_bytes())
            ));
        }
        let path = self.dir.path("keys");
        fs::write(&path, text).unwrap();
        self.keys = Some(path);
    }

    /// The driver, started as the board file would start it, with no indicator.
    fn start(&self) -> SystemFlash {
        self.start_with(None)
    }

    /// The driver, started with `indicator` as its indicator need.
    fn start_with(&self, indicator: Option<Dev<dyn IndicatorContract>>) -> SystemFlash {
        self.try_start_with(indicator)
            .expect("the flash driver starts")
    }

    /// The driver's start, as the board file's settings give it.
    fn try_start_with(&self, indicator: Option<Dev<dyn IndicatorContract>>) -> Result<SystemFlash> {
        let target = self.target.to_str().unwrap().to_string();
        let mountinfo = self.mountinfo.to_str().unwrap().to_string();
        let keys = self.keys.as_ref().map(|k| k.to_str().unwrap().to_string());
        // The security switch's view: `require_signed` on this rig means the switch is on.
        let view_path = self.dir.path("security");
        fs::write(
            &view_path,
            format!(
                "{}\ngeneration 1\n",
                if self.require_signed { "on" } else { "off" }
            ),
        )
        .unwrap();
        lemnos_slot_store::security::set_view_for_thread(Some(view_path));
        let mut entries: Vec<(&str, ConfigValue<'_>)> = vec![
            ("path", ConfigValue::Str(&target)),
            ("kind", ConfigValue::Str("file")),
            ("allow_first_flash", ConfigValue::Bool(self.allow)),
            ("mountinfo", ConfigValue::Str(&mountinfo)),
        ];
        if let Some(keys) = keys.as_ref() {
            entries.push(("keys", ConfigValue::Str(keys)));
        }
        if self.legacy_key {
            entries.push(("require_signed", ConfigValue::Bool(true)));
        }
        if let Some(mb) = self.max_dict_mb {
            entries.push(("max_dict_mb", ConfigValue::Int(mb)));
        }
        let bad_file = self.mtd.as_ref().map(|m| {
            let path = self.dir.path("bad_blocks");
            let text: String = m.bad.iter().map(|b| format!("{b}\n")).collect();
            fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        });
        let sysfs = self
            .mtd
            .as_ref()
            .and_then(|m| m.sysfs.as_ref())
            .map(|p| p.to_str().unwrap().to_string());
        if let Some(m) = self.mtd.as_ref() {
            entries[1].1 = ConfigValue::Str("mtd");
            entries.push(("image", ConfigValue::Str(m.image)));
            entries.push(("erase_size", ConfigValue::Int(m.erase)));
            entries.push(("write_size", ConfigValue::Int(m.write)));
            if let Some(bad) = bad_file.as_ref() {
                entries.push(("bad_blocks", ConfigValue::Str(bad)));
            }
            if let Some(index) = m.index {
                entries.push(("mtd_index", ConfigValue::Int(index)));
            }
            if let Some(sysfs) = sysfs.as_ref() {
                entries.push(("sysfs", ConfigValue::Str(sysfs)));
            }
        }
        let lists: Vec<(&str, &[&str])> = self.proof.iter().map(|ids| ("proof", *ids)).collect();
        let cfg = Config::new(&entries)
            .with_lists(&lists)
            .on_board(self.board);
        let needs = lemnos_driver_system_flash::SystemFlashNeeds { indicator };
        <SystemFlash as Lifecycle>::start(needs, &cfg)
    }

    fn file_bytes(&self) -> Vec<u8> {
        fs::read(&self.target).unwrap()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The transport manifest for an image of `size` bytes with `sha`, for `board`. `signature` is
/// the record's hex, when the sender puts it in the JSON.
fn manifest_json(board: &str, size: u64, sha: &str, signature: Option<&str>) -> Vec<u8> {
    let sig = signature.map_or(String::new(), |s| format!(r#","signature":"{s}""#));
    format!(
        r#"{{"schema":1,"board":"{board}","format":"{DISK}","image":{{"size":{size},"sha256":"{sha}"}}{sig}}}"#
    )
    .into_bytes()
}

/// The vector's key: the test seed (the byte 0x07 repeated 32 times).
fn vector_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

/// The record the vector's key signs for the small image (the brief's test vector).
fn vector_record() -> Vec<u8> {
    fixture("vector-record.bin")
}

/// A record signed by `key` for the given image, built by the same rules the board uses.
fn record_by(key: &SigningKey, board: &str, size: u64, sha: &str) -> Vec<u8> {
    let sha: [u8; 32] = hex_to(sha);
    let message = manifest::signed_message(board, DISK, size, &sha);
    let signature = key.sign(&message).to_bytes();
    manifest::record_bytes(&manifest::key_id(&key.verifying_key()), &signature)
}

fn hex_to(text: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, pair) in text.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    }
    out
}

/// The job's status and its reply: its result's fields (see [`written`] and [`checked`]).
/// The job's end, ticking the driver while the write's thread finishes it.
fn job_result(driver: &mut SystemFlash, job: JobId) -> (Status, Vec<u8>) {
    let (status, reply, _) = run_to_end(driver, job);
    (status, reply)
}

/// A stream whose image fails in the writer: the failure is the writer's, so it is answered at a later
/// piece (the first after the writer met it) or not until the job ends. Either is `want`; no piece is
/// answered with anything else.
fn assert_fails(streamed: std::result::Result<(), Status>, want: Status) {
    assert!(
        streamed == Ok(()) || streamed == Err(want),
        "a piece was answered {streamed:?}, not {want:?} or taken"
    );
}

/// A write started once the last write's thread has ended (a cancelled one ends after its last piece).
fn write_when_free(driver: &mut SystemFlash, size: u64, format: u8) -> JobId {
    loop {
        match driver.write(size, format) {
            Err(Status::BUSY) => std::thread::sleep(std::time::Duration::from_millis(1)),
            other => return other.expect("the write starts"),
        }
    }
}

/// Runs a job to its end, ticking it while it runs; the job's status and its reply. The job is
/// read once to the end, so this is the only read of its result.
fn run_to_end(driver: &mut SystemFlash, job: JobId) -> (Status, Vec<u8>, u64) {
    let mut ticks = 0u64;
    loop {
        let mut out = [0u8; 64];
        let (state, n) = {
            let mut reply = Reply::new(&mut out);
            let state = driver.job(job, &mut reply);
            (state, reply.len())
        };
        match state {
            JobState::Running { .. } => {
                ticks += 1;
                lemnos_core::Lifecycle::tick(driver, 0);
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            JobState::Finished(status) => return (status, out[..n].to_vec(), ticks),
        }
    }
}

/// A write's result: its fields, the image's byte count and the outcome code.
fn written(count: u64, code: u8) -> Vec<u8> {
    format!("raw_bytes={count} outcome={code}").into_bytes()
}

/// A verify's result: its one field, the byte count checked.
fn checked(count: u64) -> Vec<u8> {
    format!("raw_bytes={count}").into_bytes()
}

fn info(driver: &mut SystemFlash) -> String {
    let mut out = vec![0u8; 4096];
    let n = driver.info(&mut out).unwrap();
    String::from_utf8(out[..n].to_vec()).unwrap()
}

/// Streams `bytes` into the write job in pieces of `piece`, from offset 0, as the starter. A piece answered
/// `BUSY` (the writer behind) is offered again, as the bridge does.
fn stream(driver: &mut SystemFlash, bytes: &[u8], piece: usize) -> std::result::Result<(), Status> {
    let mut at = 0;
    for chunk in bytes.chunks(piece) {
        offer(driver, at, chunk)?;
        at += chunk.len() as u64;
    }
    Ok(())
}

/// One piece, offered again while the writer is behind (`BUSY`).
fn offer(driver: &mut SystemFlash, at: u64, chunk: &[u8]) -> std::result::Result<(), Status> {
    loop {
        match driver.data(at, chunk) {
            Err(Status::BUSY) => std::thread::sleep(std::time::Duration::from_millis(1)),
            other => return other,
        }
    }
}

/// A started driver whose manifest is accepted (unsigned) for `image`.
fn ready(rig: &Rig, image_sha: &str, image_size: u64) -> SystemFlash {
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(&manifest_json(rig.board, image_size, image_sha, None), &[])
        .expect("the manifest is accepted");
    driver
}

#[test]
fn an_xz_stream_is_written_verified_and_its_result_is_the_raw_count() {
    let rig = Rig::new("xz", SMALL + 4096);
    let stream_bytes = fixture("crc64.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 1))
    );
    assert_eq!(
        &rig.file_bytes()[..SMALL as usize],
        fixture("small.img").as_slice()
    );
    assert!(info(&mut driver).contains("\"state\":\"written\""));

    let check = driver.verify().unwrap();
    let (status, reply, ticks) = run_to_end(&mut driver, check);
    assert!(ticks >= 1, "a verify ticks while it reads");
    assert_eq!((status, reply), (Status::OK, checked(SMALL)));
    assert!(info(&mut driver).contains("\"state\":\"verified\""));
}

#[test]
fn a_raw_image_is_written_as_it_comes() {
    let rig = Rig::new("raw", SMALL);
    let image = fixture("small.img");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    stream(&mut driver, &image, 1000).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 1))
    );
    assert_eq!(rig.file_bytes(), image);
}

#[test]
fn a_wrong_hash_fails_the_job_and_says_so() {
    let rig = Rig::new("hash", SMALL);
    let mut driver = ready(&rig, &"0".repeat(64), SMALL);
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    assert_fails(
        stream(&mut driver, &fixture("small.img"), 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("SHA-256"));
}

#[test]
fn a_truncated_stream_fails_at_its_end() {
    let rig = Rig::new("truncated", SMALL + 4096);
    let stream_bytes = fixture("truncated.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("cut short"));
}

#[test]
fn a_cancel_mid_way_leaves_the_target_partial_and_a_rerun_writes_it_again() {
    let rig = Rig::new("cancel", SMALL + 4096);
    let stream_bytes = fixture("crc64.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    driver
        .data(0, &stream_bytes[..stream_bytes.len() / 2])
        .unwrap();
    driver.job_cancel(job);
    assert_eq!(job_result(&mut driver, job).0, Status::CANCELLED);
    let text = info(&mut driver);
    assert!(text.contains("\"state\":\"cancelled\""));
    assert!(text.contains("partial image"));
    assert_eq!(
        driver.verify(),
        Err(Status::NOT_FOUND),
        "a cancelled write is no finished image"
    );

    // Nothing is kept: the next write starts again from byte 0.
    let job = write_when_free(&mut driver, stream_bytes.len() as u64, FORMAT_XZ);
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(job_result(&mut driver, job).0, Status::OK);
    assert_eq!(
        &rig.file_bytes()[..SMALL as usize],
        fixture("small.img").as_slice()
    );
}

#[test]
fn an_out_of_order_chunk_changes_nothing_and_the_stream_goes_on() {
    let rig = Rig::new("order", SMALL);
    let image = fixture("small.img");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    assert_eq!(
        driver.data(4096, &image[4096..8192]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(info(&mut driver).contains("\"state\":\"writing\""));
    stream(&mut driver, &image, 4096).unwrap();
    assert_eq!(job_result(&mut driver, job).0, Status::OK);
}

#[test]
fn only_the_starter_may_send_the_stream() {
    let rig = Rig::new("starter", SMALL);
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    driver.write(SMALL, FORMAT_RAW).unwrap();
    driver.caller(CallerId(2));
    assert_eq!(driver.data(0, &[0u8; 16]), Err(Status::NOT_PERMITTED));
}

#[test]
fn an_image_larger_than_the_target_is_refused_before_anything_is_written() {
    let rig = Rig::new("small-target", SMALL / 2);
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    assert_eq!(driver.write(SMALL, FORMAT_RAW), Err(Status::from_errno(28)));
    assert!(
        rig.file_bytes().iter().all(|&b| b == 0),
        "nothing was written"
    );
}

#[test]
fn an_xz_dictionary_over_the_limit_is_refused_when_the_block_starts() {
    let rig = Rig::new("dict", SMALL + 4096);
    let stream_bytes = fixture("dict16.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes[..100], 100),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("dictionary is 16 MiB"));
}

#[test]
fn a_board_may_lower_the_dictionary_limit_but_never_raise_it() {
    let mut rig = Rig::new("dict-raise", SMALL);
    rig.max_dict_mb = Some(16);
    assert!(
        rig.try_start_with(None).is_err(),
        "16 MiB is over the 8 MiB ceiling"
    );
    rig.max_dict_mb = Some(0);
    assert!(
        rig.try_start_with(None).is_err(),
        "0 is under the 1 MiB floor"
    );
    rig.max_dict_mb = Some(8);
    let mut driver = rig.start();
    assert!(info(&mut driver).contains("\"max_dict_mb\":8"));
}

#[test]
fn a_board_limit_below_the_stream_refuses_the_stream_at_its_block() {
    let mut rig = Rig::new("dict-low", SMALL + 4096);
    rig.max_dict_mb = Some(1);
    let stream_bytes = fixture("dict16.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("over the board's limit of 1 MiB"));
}

#[test]
fn a_target_that_holds_the_running_system_is_refused() {
    let rig = Rig::new("running", SMALL);
    let meta = fs::metadata(&rig.target).unwrap();
    let (major, minor) = major_minor(meta.dev());
    fs::write(
        &rig.mountinfo,
        format!("1 0 0:1 / / rw - rootfs rootfs rw\n2 1 {major}:{minor} / /run/root rw - ext4 /dev/x rw\n"),
    )
    .unwrap();
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    assert!(info(&mut driver).contains("\"writable\":false"));
    assert_eq!(driver.write(SMALL, FORMAT_RAW), Err(Status::NOT_PERMITTED));
    assert!(info(&mut driver).contains("running system"));
    assert!(rig.file_bytes().iter().all(|&b| b == 0));
}

#[test]
fn without_allow_first_flash_nothing_is_written() {
    let mut rig = Rig::new("allow", SMALL);
    rig.allow = false;
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    assert!(info(&mut driver).contains("allow_first_flash is not set"));
    assert_eq!(driver.write(SMALL, FORMAT_RAW), Err(Status::NOT_PERMITTED));
}

/// A manifest pushed again while its write runs: the same manifest is the job's own, so it is answered
/// OK and changes nothing (the write goes on and ends with its own result); a different manifest is
/// `BUSY` until the job ends. The job is still running when each push is made: it ends only after the
/// image's last piece, so nothing here depends on timing.
#[test]
fn a_manifest_pushed_again_while_its_write_runs_is_ok_and_a_different_one_is_busy() {
    let rig = Rig::new("samepush", SMALL);
    let image = fixture("small.img");
    let same = manifest_json(rig.board, SMALL, SMALL_SHA, None);
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    assert_eq!(
        driver.manifest(&same, &[]),
        Ok(()),
        "the job's own manifest, pushed again, is OK"
    );
    let other = manifest_json(rig.board, SMALL, &"0".repeat(64), None);
    assert_eq!(
        driver.manifest(&other, &[]),
        Err(Status::BUSY),
        "a different manifest is refused while the write runs"
    );
    assert_eq!(
        driver.manifest(&same, &[]),
        Ok(()),
        "and the job's manifest is still OK after that refusal"
    );
    stream(&mut driver, &image, 1000).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 1)),
        "the write ends with its own result"
    );
    assert_eq!(rig.file_bytes(), image);
}

#[test]
fn a_write_needs_a_manifest_first() {
    let rig = Rig::new("nomanifest", SMALL);
    let mut driver = rig.start();
    assert_eq!(driver.write(SMALL, FORMAT_RAW), Err(Status::NOT_FOUND));
}

#[test]
fn the_decoder_stays_bounded_over_a_multi_megabyte_stream() {
    let rig = Rig::new("memory", EIGHT_MIB);
    let stream_bytes = fixture("big.img.xz");
    let mut driver = ready(&rig, BIG_SHA, EIGHT_MIB);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    let (result, peak) = peak_bytes(|| stream(&mut driver, &stream_bytes, 4096));
    assert_eq!(result, Ok(()));
    assert_eq!(job_result(&mut driver, job).0, Status::OK);
    // The dictionary (8 MiB) and a chunk or two of buffering; nothing that grows with the image.
    assert!(peak <= (8 << 20) + (256 << 10), "peak {peak} bytes");
}

/// The eight rows of the signature table, through the manifest call (the record is the argument)
/// and, where the file matters, through a whole write.
#[test]
fn an_unsigned_image_is_accepted_and_not_checked_when_signing_is_off() {
    let rig = Rig::new("row1", SMALL);
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    assert!(info(&mut driver).contains("\"signed\":\"not_checked_unsigned\""));
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    stream(&mut driver, &fixture("small.img"), 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 1))
    );
}

#[test]
fn a_signed_image_under_a_known_key_verifies_and_is_written_with_its_record() {
    let mut rig = Rig::new("row2", SMALL + 4096);
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &manifest_json(rig.board, SMALL, SMALL_SHA, None),
            &vector_record(),
        )
        .unwrap();
    let report = info(&mut driver);
    assert!(report.contains("\"signed\":\"verified\""), "{report}");
    assert!(
        report.contains("\"signer\":\"the flash test key\""),
        "{report}"
    );
    let stream_bytes = fixture(SIGNED);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 0))
    );
    assert_eq!(
        &rig.file_bytes()[..SMALL as usize],
        fixture("small.img").as_slice()
    );
}

#[test]
fn a_known_key_with_a_bad_signature_is_refused_when_signing_is_off() {
    let mut rig = Rig::new("row3", SMALL);
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let mut bad = vector_record();
    bad[60] ^= 0x10;
    assert_eq!(
        driver.manifest(&manifest_json(rig.board, SMALL, SMALL_SHA, None), &bad),
        Err(Status::NOT_PERMITTED)
    );
    assert!(info(&mut driver).contains("\"signed\":\"refused\""));
    assert_eq!(driver.write(SMALL, FORMAT_RAW), Err(Status::NOT_FOUND));
}

#[test]
fn an_unknown_key_is_accepted_and_not_checked_when_signing_is_off() {
    // The vector's key is not on the list: the signature can't be checked, and it is said so.
    let other = SigningKey::from_bytes(&[9; 32]);
    let mut rig = Rig::new("row4", SMALL);
    rig.trust(&[other]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &manifest_json(rig.board, SMALL, SMALL_SHA, None),
            &vector_record(),
        )
        .unwrap();
    assert!(info(&mut driver).contains("\"signed\":\"not_checked_unknown_key\""));
    // A board with no key list at all: every signed image is from an unknown key.
    let bare = Rig::new("row4-bare", SMALL);
    let mut driver = bare.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &manifest_json(bare.board, SMALL, SMALL_SHA, None),
            &vector_record(),
        )
        .unwrap();
    assert!(info(&mut driver).contains("\"signed\":\"not_checked_unknown_key\""));
}

#[test]
fn a_signed_image_under_an_unknown_key_is_accepted_and_reported_not_checked() {
    let other = SigningKey::from_bytes(&[9; 32]);
    let mut rig = Rig::new("row4b", SMALL + 4096);
    rig.trust(&[other]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &manifest_json(rig.board, SMALL, SMALL_SHA, None),
            &vector_record(),
        )
        .unwrap();
    let report = info(&mut driver);
    assert!(
        report.contains("\"signed\":\"not_checked_unknown_key\""),
        "{report}"
    );
    let stream_bytes = fixture(SIGNED);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 2))
    );
}

#[test]
fn an_unsigned_image_is_refused_before_any_write_when_signing_is_required() {
    let mut rig = Rig::new("row5", SMALL);
    rig.require_signed = true;
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    assert_eq!(
        driver.manifest(&manifest_json(rig.board, SMALL, SMALL_SHA, None), &[]),
        Err(Status::NOT_PERMITTED)
    );
    assert!(info(&mut driver).contains("takes only signed ones"));
    assert_eq!(driver.write(SMALL, FORMAT_RAW), Err(Status::NOT_FOUND));
    assert!(rig.file_bytes().iter().all(|&b| b == 0));
}

#[test]
fn an_unknown_key_is_refused_before_any_write_when_signing_is_required() {
    let other = SigningKey::from_bytes(&[9; 32]);
    let mut rig = Rig::new("row6", SMALL);
    rig.require_signed = true;
    rig.trust(&[other]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let refused = driver.manifest(
        &manifest_json(rig.board, SMALL, SMALL_SHA, None),
        &vector_record(),
    );
    assert_eq!(refused, Err(Status::NOT_PERMITTED));
    assert!(info(&mut driver).contains("does not trust"));
    // With no key list at all, every signed image is an unknown key.
    let mut bare = Rig::new("row6b", SMALL);
    bare.require_signed = true;
    let mut driver = bare.start();
    driver.caller(CallerId(1));
    assert_eq!(
        driver.manifest(
            &manifest_json(bare.board, SMALL, SMALL_SHA, None),
            &vector_record()
        ),
        Err(Status::NOT_PERMITTED)
    );
}

#[test]
fn a_known_key_with_a_bad_signature_is_refused_when_signing_is_required() {
    let mut rig = Rig::new("row7", SMALL);
    rig.require_signed = true;
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let mut bad = vector_record();
    bad[100] ^= 0x01;
    assert_eq!(
        driver.manifest(&manifest_json(rig.board, SMALL, SMALL_SHA, None), &bad),
        Err(Status::NOT_PERMITTED)
    );
    assert!(info(&mut driver).contains("does not verify"));
}

#[test]
fn a_known_key_that_verifies_is_accepted_when_signing_is_required() {
    let mut rig = Rig::new("row8", SMALL + 4096);
    rig.require_signed = true;
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &manifest_json(rig.board, SMALL, SMALL_SHA, None),
            &vector_record(),
        )
        .unwrap();
    assert!(info(&mut driver).contains("\"signed\":\"verified\""));
    let stream_bytes = fixture(SIGNED);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(SMALL, 0))
    );
}

#[test]
fn a_malformed_record_is_refused_in_every_row() {
    for require in [false, true] {
        let mut rig = Rig::new("malformed", SMALL);
        rig.require_signed = require;
        rig.trust(&[vector_key()]);
        let mut driver = rig.start();
        driver.caller(CallerId(1));
        let record = vector_record();
        let mut magic = record.clone();
        magic[0] = b'X';
        let mut alg = record.clone();
        alg[8] = 2;
        for bad in [&record[..107], &magic[..], &alg[..]] {
            assert_eq!(
                driver.manifest(&manifest_json(rig.board, SMALL, SMALL_SHA, None), bad),
                Err(Status::INVALID_ARGUMENT),
                "require_signed {require}"
            );
        }
        assert!(info(&mut driver).contains("malformed signature record"));
    }
}

#[test]
fn a_trailing_record_that_differs_from_the_argument_fails_the_job() {
    // The file carries the vector's record; the manifest was given an unknown key's record instead.
    let other = SigningKey::from_bytes(&[9; 32]);
    let rig = Rig::new("differs", SMALL + 4096);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let other_record = record_by(&other, rig.board, SMALL, SMALL_SHA);
    driver
        .manifest(
            &manifest_json(rig.board, SMALL, SMALL_SHA, None),
            &other_record,
        )
        .unwrap();
    let stream_bytes = fixture(SIGNED);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("the image's trailing signature is not the one given"));
}

#[test]
fn a_record_given_for_a_file_with_none_fails_the_job() {
    // The manifest signs the image, but the file it comes in carries no record: they must agree.
    let mut rig = Rig::new("given-none", SMALL + 4096);
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &manifest_json(rig.board, SMALL, SMALL_SHA, None),
            &vector_record(),
        )
        .unwrap();
    let stream_bytes = fixture("crc64.img.xz");
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("the image's trailing signature is not the one given"));
}

#[test]
fn a_file_with_a_record_given_no_record_fails_the_job() {
    let rig = Rig::new("nogiven", SMALL + 4096);
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let stream_bytes = fixture(SIGNED);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
}

#[test]
fn a_junk_second_stream_is_refused_by_name() {
    let rig = Rig::new("junk", SMALL + 4096);
    let stream_bytes = fixture("junk-second.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("not a first-flash image"));
}

#[test]
fn a_third_stream_is_refused_by_name() {
    let rig = Rig::new("third", SMALL + 4096);
    let stream_bytes = fixture("third.img.xz");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("not a first-flash image"));
}

#[test]
fn a_manifest_for_another_board_is_refused_before_any_signature_is_checked() {
    let mut rig = Rig::new("board", SMALL);
    rig.require_signed = true;
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let bad = vec![0u8; 3];
    assert_eq!(
        driver.manifest(
            &manifest_json("another-board", SMALL, SMALL_SHA, None),
            &bad
        ),
        Err(Status::NOT_SUPPORTED)
    );
    assert!(info(&mut driver).contains("this image is for board another-board"));
}

/// The board as the host has it: each device's id, and whether its driver is bound.
struct View(&'static [(&'static str, bool)]);

impl BoardView for View {
    fn each(&self, f: &mut dyn FnMut(BoardDevice<'_>)) {
        for &(id, bound) in self.0 {
            f(BoardDevice {
                id,
                origin: Origin::BuiltIn,
                bound,
                health: Health::Ok,
            });
        }
    }
}

/// The flasher for one board, started on another with the same chip: its board file's id agrees with
/// the manifest, and only the hardware itself says no.
#[test]
fn hardware_that_does_not_prove_its_board_is_never_written() {
    let mut rig = Rig::new("proof", SMALL);
    rig.proof = Some(&["power", "imu"]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let manifest = manifest_json(BOARD, SMALL, SMALL_SHA, None);
    for view in [
        &[][..],
        &[("power", false), ("imu", false)],
        &[("power", false), ("imu", false), ("other", true)],
    ] {
        driver.board(&View(view));
        assert!(
            driver.tick(1).is_some(),
            "the devices are looked at again by themselves"
        );
        assert_eq!(
            driver.manifest(&manifest, &[]),
            Err(Status::NOT_PERMITTED),
            "{view:?}"
        );
        assert!(
            info(&mut driver)
                .contains("none of the devices that would prove it has answered (power, imu)"),
            "{}",
            info(&mut driver)
        );
        assert!(driver.write(SMALL, FORMAT_RAW).is_err());
    }
    assert_eq!(fs::read(&rig.target).unwrap(), vec![0; SMALL as usize]);
}

/// One of them is enough, so a board with a dead part can still be flashed; and once one has answered
/// the board stays proven, for hardware does not change under a running daemon.
#[test]
fn any_one_device_that_proves_the_board_is_enough_from_then_on() {
    let mut rig = Rig::new("proof-one", SMALL);
    rig.proof = Some(&["power", "imu"]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver.board(&View(&[("power", false), ("imu", true)]));
    driver.board(&View(&[("power", false), ("imu", false)]));
    assert_eq!(driver.tick(1), None, "there is nothing more to look for");
    driver
        .manifest(&manifest_json(BOARD, SMALL, SMALL_SHA, None), &[])
        .expect("the manifest is accepted");
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    stream(&mut driver, &fixture("small.img"), 4096).unwrap();
    assert_eq!(job_result(&mut driver, job).0, Status::OK);
}

#[test]
fn a_proof_that_names_no_device_is_refused() {
    for proof in [&[][..], &[""], &["power", ""]] {
        let entries = [("path", ConfigValue::Str("/dev/null"))];
        let lists = [("proof", proof)];
        let cfg = Config::new(&entries).with_lists(&lists);
        let refused = <SystemFlash as Lifecycle>::check_config(&cfg);
        assert!(refused.is_err(), "{proof:?}");
    }
}

#[test]
fn a_verify_finds_a_target_changed_after_the_write() {
    let rig = Rig::new("verify", SMALL);
    let image = fixture("small.img");
    let mut driver = ready(&rig, SMALL_SHA, SMALL);
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    stream(&mut driver, &image, 4096).unwrap();
    assert_eq!(job_result(&mut driver, job).0, Status::OK);
    let mut bytes = rig.file_bytes();
    bytes[100] ^= 1;
    fs::write(&rig.target, &bytes).unwrap();
    let check = driver.verify().unwrap();
    assert_eq!(run_to_end(&mut driver, check).0, Status::INVALID_ARGUMENT);
}

/// An indicator that records each state it is set to.
struct Recorder(std::sync::Mutex<Vec<(String, u16)>>);

impl Router for Recorder {
    fn call(
        &self,
        _device: u32,
        method: MethodId,
        args: &[u8],
        _reply: &mut [u8],
    ) -> Result<usize> {
        assert_eq!(method.method, 1, "only set is called");
        let mut from = Reader::new(args);
        let state = <&str>::decode(&mut from)?.to_string();
        let progress = u16::decode(&mut from)?;
        self.0.lock().unwrap().push((state, progress));
        Ok(0)
    }

    fn health(&self, _device: u32) -> Health {
        Health::Ok
    }
}

fn recorded(recorder: &Recorder) -> Vec<String> {
    recorder
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|(s, _)| s.clone())
        .collect()
}

#[test]
fn a_write_shows_receiving_then_writing_then_verifying_and_ends_done() {
    // Several LZMA2 chunks, so writing is shown before the stream is over: a chunk is written as it
    // is decoded, and the last piece shows verifying.
    let recorder: &'static Recorder = Box::leak(Box::new(Recorder(Default::default())));
    let rig = Rig::new("indicator-ok", EIGHT_MIB);
    let stream_bytes = fixture("big.img.xz");
    let indicator = Dev::new(LocalCaller::new(recorder, 0, 0));
    let mut driver = rig.start_with(Some(indicator));
    driver.caller(CallerId(1));
    driver
        .manifest(&manifest_json(rig.board, EIGHT_MIB, BIG_SHA, None), &[])
        .unwrap();
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    // Small pieces: the stream is 1.6 KB, so a piece of 4 KB would be the whole of it.
    stream(&mut driver, &stream_bytes, 128).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(EIGHT_MIB, 1))
    );
    let states = recorded(recorder);
    assert_eq!(
        states.first().map(String::as_str),
        Some("receiving"),
        "{states:?}"
    );
    let writing = states
        .iter()
        .position(|s| s == "writing")
        .expect("writing is shown");
    let verifying = states
        .iter()
        .position(|s| s == "verifying")
        .expect("verifying is shown");
    assert!(writing < verifying, "{states:?}");
    assert_eq!(states.last().map(String::as_str), Some("done"));
    assert_eq!(states.iter().filter(|s| *s == "done").count(), 1);
    let _ = NO_PROGRESS;
}

#[test]
fn a_refused_image_ends_on_failed() {
    let recorder: &'static Recorder = Box::leak(Box::new(Recorder(Default::default())));
    let rig = Rig::new("indicator-bad", SMALL);
    let mut driver = rig.start_with(Some(Dev::new(LocalCaller::new(recorder, 0, 0))));
    driver.caller(CallerId(1));
    driver
        .manifest(&manifest_json(rig.board, SMALL, &"0".repeat(64), None), &[])
        .unwrap();
    let job = driver.write(SMALL, FORMAT_RAW).unwrap();
    let _ = stream(&mut driver, &fixture("small.img"), 4096);
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    let states = recorded(recorder);
    assert_eq!(
        states.last().map(String::as_str),
        Some("failed"),
        "{states:?}"
    );
}

// ---- Raw NAND (kind = "mtd"): a temp file stands in for the partition, 8 erase blocks of 4 KiB ----

const NAND_ERASE: u64 = 4096;
const NAND_WRITE: u64 = 512;
const NAND_BLOCKS: u64 = 8;

fn nand_rig(label: &str, image: &'static str, bad: Vec<u64>) -> Rig {
    let mut rig = Rig::new(label, NAND_ERASE * NAND_BLOCKS);
    rig.mtd = Some(MtdRig {
        image,
        erase: NAND_ERASE as i64,
        write: NAND_WRITE as i64,
        bad,
        index: Some(0),
        sysfs: None,
    });
    rig
}

/// A UBI erase block with its header (`ec`, VID at 512, data at 1024, CRC over the first 60 bytes)
/// and a pattern after it.
fn ubi_block(ec: u64, fill: u8) -> Vec<u8> {
    let mut block: Vec<u8> = (0..NAND_ERASE as usize)
        .map(|i| fill.wrapping_add(i as u8))
        .collect();
    block[..4].copy_from_slice(b"UBI#");
    block[4] = 1;
    block[8..16].copy_from_slice(&ec.to_be_bytes());
    block[16..20].copy_from_slice(&512u32.to_be_bytes());
    block[20..24].copy_from_slice(&1024u32.to_be_bytes());
    let crc = manifest_crc(&block[..60]);
    block[60..64].copy_from_slice(&crc.to_be_bytes());
    block
}

fn manifest_crc(bytes: &[u8]) -> u32 {
    lemnos_driver_system_flash::nand::crc32_le(0xFFFF_FFFF, bytes)
}

fn sha_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(bytes))
}

/// A transport manifest with the board's own format string.
fn nand_manifest(board: &str, format: &str, size: u64, sha: &str) -> Vec<u8> {
    format!(
        r#"{{"schema":1,"board":"{board}","format":"{format}","image":{{"size":{size},"sha256":"{sha}"}}}}"#
    )
    .into_bytes()
}

/// Writes and verifies `image` through the job path, the way the bridge does.
fn nand_flash(driver: &mut SystemFlash, image: &[u8]) -> (Status, Vec<u8>) {
    driver
        .write(image.len() as u64, FORMAT_RAW)
        .map(|job| {
            let streamed = stream(driver, image, 1000);
            assert_eq!(streamed, Ok(()));
            let (status, reply, _) = run_to_end(driver, job);
            (status, reply)
        })
        .expect("the write starts")
}

#[test]
fn a_ubi_image_is_written_to_a_nand_target_past_its_bad_block_and_verifies() {
    let rig = nand_rig("nand-ubi", "ubi", vec![1]);
    let image: Vec<u8> = [ubi_block(3, 1), ubi_block(4, 2), ubi_block(5, 3)].concat();
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &nand_manifest(BOARD, "mtd-ubi", image.len() as u64, &sha_hex(&image)),
            &[],
        )
        .expect("the manifest is accepted");
    let text = info(&mut driver);
    for want in [
        "\"kind\":\"mtd\"",
        "\"image\":\"ubi\"",
        "\"erase_size\":4096",
        "\"bad_blocks\":1",
        "\"needed\":3",
        "\"available\":7",
    ] {
        assert!(text.contains(want), "{want} in {text}");
    }
    let (status, reply) = nand_flash(&mut driver, &image);
    assert_eq!(status, Status::OK, "{}", info(&mut driver));
    assert_eq!(reply, written(image.len() as u64, 1));
    let file = rig.file_bytes();
    // Image block 0 is good block 0; image block 1 is good block 2, past the bad block 1.
    assert_eq!(file[64..4096], image[64..4096]);
    assert!(
        file[4096..8192].iter().all(|&b| b == 0),
        "the bad block is never touched"
    );
    assert_eq!(file[8192 + 64..8192 + 4096], image[4096 + 64..8192]);
    let verify = driver.verify().expect("verify starts");
    assert_eq!(run_to_end(&mut driver, verify).0, Status::OK);
    assert!(info(&mut driver).contains("\"state\":\"verified\""));
}

#[test]
fn a_raw_image_is_written_to_a_nand_partition_and_verifies() {
    let rig = nand_rig("nand-raw", "raw", vec![]);
    let image: Vec<u8> = (0..(2 * NAND_ERASE + 700))
        .map(|i| (i % 251) as u8)
        .collect();
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &nand_manifest(BOARD, "mtd-raw", image.len() as u64, &sha_hex(&image)),
            &[],
        )
        .expect("the manifest is accepted");
    let (status, reply) = nand_flash(&mut driver, &image);
    assert_eq!(status, Status::OK, "{}", info(&mut driver));
    assert_eq!(reply, written(image.len() as u64, 1));
    assert_eq!(rig.file_bytes()[..image.len()], image[..]);
    let verify = driver.verify().expect("verify starts");
    assert_eq!(run_to_end(&mut driver, verify).0, Status::OK);
}

#[test]
fn a_manifest_for_another_format_is_refused_by_name_on_a_nand_board() {
    let rig = nand_rig("nand-format", "ubi", vec![]);
    let mut driver = rig.start();
    let refused = driver
        .manifest(&nand_manifest(BOARD, "disk", 4096, SMALL_SHA), &[])
        .unwrap_err();
    assert_eq!(refused, Status::NOT_SUPPORTED);
    assert!(info(&mut driver).contains("this board takes mtd-ubi"));
}

#[test]
fn a_ubi_image_built_for_another_page_size_fails_at_its_first_block_and_the_target_is_untouched() {
    let rig = nand_rig("nand-layout", "ubi", vec![]);
    let mut other = ubi_block(3, 1);
    other[16..20].copy_from_slice(&2048u32.to_be_bytes());
    other[20..24].copy_from_slice(&4096u32.to_be_bytes());
    let crc = manifest_crc(&other[..60]);
    other[60..64].copy_from_slice(&crc.to_be_bytes());
    let image = other;
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &nand_manifest(BOARD, "mtd-ubi", image.len() as u64, &sha_hex(&image)),
            &[],
        )
        .unwrap();
    let job = driver.write(image.len() as u64, FORMAT_RAW).unwrap();
    assert_fails(stream(&mut driver, &image, 1000), Status::INVALID_ARGUMENT);
    assert_eq!(run_to_end(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("another page or sub-page size"));
    assert!(
        rig.file_bytes().iter().all(|&b| b == 0),
        "refused before any erase"
    );
}

#[test]
fn an_image_too_large_after_the_bad_blocks_is_refused_before_anything_is_written() {
    let rig = nand_rig("nand-full", "ubi", vec![0, 1, 2, 3, 4, 5]);
    let image: Vec<u8> = [ubi_block(1, 1), ubi_block(1, 2), ubi_block(1, 3)].concat();
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &nand_manifest(BOARD, "mtd-ubi", image.len() as u64, &sha_hex(&image)),
            &[],
        )
        .unwrap();
    assert_eq!(
        driver.write(image.len() as u64, FORMAT_RAW),
        Err(Status::from_errno(28))
    );
    assert!(info(&mut driver).contains("needs 3 good erase blocks and the target has 2"));
    assert!(rig.file_bytes().iter().all(|&b| b == 0));
}

#[test]
fn a_nand_target_holding_a_ubi_volume_of_the_running_root_is_refused() {
    let mut rig = nand_rig("nand-root", "ubi", vec![]);
    let sysfs = rig.dir.path("sys");
    fs::create_dir_all(sysfs.join("class/ubi/ubi0")).unwrap();
    fs::create_dir_all(sysfs.join("class/ubi/ubi0_0")).unwrap();
    fs::write(sysfs.join("class/ubi/ubi0/mtd_num"), "0\n").unwrap();
    fs::write(sysfs.join("class/ubi/ubi0_0/dev"), "254:7\n").unwrap();
    fs::write(
        &rig.mountinfo,
        "1 0 0:1 / / rw - rootfs rootfs rw\n2 1 254:7 / /srv/volume rw - ubifs ubi0_0 rw\n",
    )
    .unwrap();
    rig.mtd.as_mut().unwrap().sysfs = Some(sysfs);
    let image = ubi_block(3, 1);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &nand_manifest(BOARD, "mtd-ubi", image.len() as u64, &sha_hex(&image)),
            &[],
        )
        .unwrap();
    assert_eq!(
        driver.write(image.len() as u64, FORMAT_RAW),
        Err(Status::NOT_PERMITTED)
    );
    assert!(info(&mut driver).contains("/srv/volume is mounted from it"));
    assert!(rig.file_bytes().iter().all(|&b| b == 0));
}

#[test]
fn the_nand_write_holds_one_erase_block_and_one_page_beyond_what_it_writes() {
    let rig = nand_rig("nand-alloc", "ubi", vec![]);
    let image: Vec<u8> = [
        ubi_block(3, 1),
        ubi_block(4, 2),
        ubi_block(5, 3),
        ubi_block(6, 4),
    ]
    .concat();
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    driver
        .manifest(
            &nand_manifest(BOARD, "mtd-ubi", image.len() as u64, &sha_hex(&image)),
            &[],
        )
        .unwrap();
    let (status, peak) = peak_bytes(|| {
        let job = driver.write(image.len() as u64, FORMAT_RAW).unwrap();
        stream(&mut driver, &image, 1000).unwrap();
        run_to_end(&mut driver, job).0
    });
    assert_eq!(status, Status::OK);
    // The sink's buffers (one erase block, one page), the plan's block list and the job's state.
    assert!(
        peak <= NAND_ERASE as usize + NAND_WRITE as usize + 16 * 1024,
        "peak {peak} bytes"
    );
}

#[test]
fn the_per_device_require_signed_key_is_refused_by_the_driver_start() {
    let mut rig = Rig::new("legacy-key", 4096);
    rig.legacy_key = true;
    assert!(
        rig.try_start_with(None).is_err(),
        "a board file with require_signed does not start the driver"
    );
}

/// The builder's threaded stream (`threaded-64m.img.xz`) decodes to this 160 MiB image.
const THREADED_LEN: u64 = 167_772_160;
const THREADED_SHA: &str = "326c678268e0a2ca05ce03d3c5cc2b0737f6137bb484a53017a998cfd507a16f";

#[test]
fn a_threaded_xz_image_is_written_and_verified_against_the_builders_hash() {
    let rig = Rig::new("threaded", THREADED_LEN + 4096);
    let stream_bytes = fixture("threaded-64m.img.xz");
    let mut driver = ready(&rig, THREADED_SHA, THREADED_LEN);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(THREADED_LEN, 1))
    );
    assert_eq!(
        sha_hex(&rig.file_bytes()[..THREADED_LEN as usize]),
        THREADED_SHA
    );

    let check = driver.verify().unwrap();
    let (status, reply, _) = run_to_end(&mut driver, check);
    assert_eq!((status, reply), (Status::OK, checked(THREADED_LEN)));
    assert!(info(&mut driver).contains("\"state\":\"verified\""));
}

#[test]
fn a_threaded_signed_image_verifies_and_is_written_with_its_record() {
    let mut rig = Rig::new("threaded-signed", THREADED_LEN + 4096);
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let record = record_by(&vector_key(), rig.board, THREADED_LEN, THREADED_SHA);
    driver
        .manifest(
            &manifest_json(rig.board, THREADED_LEN, THREADED_SHA, None),
            &record,
        )
        .unwrap();
    assert!(info(&mut driver).contains("\"signed\":\"verified\""));

    // The builder's image, then the record as its second stream (threaded-record.xz).
    let mut stream_bytes = fixture("threaded-64m.img.xz");
    stream_bytes.extend_from_slice(&fixture("threaded-record.xz"));
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(THREADED_LEN, 0))
    );
    assert_eq!(
        sha_hex(&rig.file_bytes()[..THREADED_LEN as usize]),
        THREADED_SHA
    );
}

#[test]
fn a_stream_of_exactly_8192_blocks_is_written() {
    let size = 8192u64 * 64;
    let rig = Rig::new("blocks-8192", size + 4096);
    let stream_bytes = fixture("blocks-8192.img.xz");
    let mut driver = ready(&rig, &sha_hex(&vec![0u8; size as usize]), size);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(job_result(&mut driver, job), (Status::OK, written(size, 1)));
}

#[test]
fn a_stream_of_8193_blocks_is_refused_by_name() {
    let size = 8193u64 * 64;
    let rig = Rig::new("blocks-8193", size + 4096);
    let stream_bytes = fixture("blocks-8193.img.xz");
    let mut driver = ready(&rig, &sha_hex(&vec![0u8; size as usize]), size);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    assert_fails(
        stream(&mut driver, &stream_bytes, 4096),
        Status::INVALID_ARGUMENT,
    );
    assert_eq!(job_result(&mut driver, job).0, Status::INVALID_ARGUMENT);
    assert!(info(&mut driver).contains("more blocks than the board takes"));
}

/// The four-block stream's image (`multi-block.img.xz`, from `make-fixtures.sh`).
const MULTI_LEN: u64 = 203_424_257;
const MULTI_SHA: &str = "d452e842e04ae0d07d79907d5ee388c552cf7de3e97ea9519d7a8519cbe636f6";

#[test]
fn a_four_block_xz_image_is_written_block_by_block_and_verified() {
    let rig = Rig::new("multi-block", MULTI_LEN + 4096);
    let stream_bytes = fixture("multi-block.img.xz");
    let mut driver = ready(&rig, MULTI_SHA, MULTI_LEN);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(MULTI_LEN, 1))
    );
    assert_eq!(sha_hex(&rig.file_bytes()[..MULTI_LEN as usize]), MULTI_SHA);

    let check = driver.verify().unwrap();
    let (status, reply, _) = run_to_end(&mut driver, check);
    assert_eq!((status, reply), (Status::OK, checked(MULTI_LEN)));
    assert!(info(&mut driver).contains("\"state\":\"verified\""));
}

#[test]
fn a_four_block_signed_image_verifies_and_is_written_with_its_record() {
    let mut rig = Rig::new("multi-block-signed", MULTI_LEN + 4096);
    rig.trust(&[vector_key()]);
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let record = record_by(&vector_key(), rig.board, MULTI_LEN, MULTI_SHA);
    driver
        .manifest(
            &manifest_json(rig.board, MULTI_LEN, MULTI_SHA, None),
            &record,
        )
        .unwrap();
    assert!(info(&mut driver).contains("\"signed\":\"verified\""));

    let stream_bytes = fixture("multi-block-signed.img.xz");
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(MULTI_LEN, 0))
    );
    assert_eq!(sha_hex(&rig.file_bytes()[..MULTI_LEN as usize]), MULTI_SHA);
}

/// FLASH-DATA-OFF-CALL: the writer fails part-way (the last block of a four-block image is damaged, so its
/// check fails after the first blocks are on the target). The job ends failed with a sentence naming the
/// image byte the write failed at and that the target holds a partial image; nothing reports success: the
/// job's status is not OK, `info` reads `failed`, and there is no finished image to verify. The bytes before
/// the failure are on the target, and none after it.
#[test]
fn a_writer_that_fails_part_way_ends_the_job_naming_the_byte_and_nothing_reports_success() {
    let rig = Rig::new("writer-fails", MULTI_LEN + 4096);
    let mut stream_bytes = fixture("multi-block.img.xz");
    let damaged = stream_bytes.len() * 3 / 4;
    stream_bytes[damaged] ^= 0x55;
    let mut driver = ready(&rig, MULTI_SHA, MULTI_LEN);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    let streamed = stream(&mut driver, &stream_bytes, 4096);
    let (status, reply, _) = run_to_end(&mut driver, job);
    assert_ne!(status, Status::OK, "a damaged image reported success");
    assert!(
        !String::from_utf8_lossy(&reply).contains("raw_bytes="),
        "a failed write gave a write's result: {reply:?}"
    );
    assert!(
        streamed.is_ok() || streamed == Err(status),
        "a piece was answered {streamed:?}, not the job's {status:?}"
    );
    let text = info(&mut driver);
    assert!(text.contains("\"state\":\"failed\""), "{text}");
    let at: u64 = text
        .split("the write failed at byte ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the failure names no byte: {text}"));
    assert!(
        at > 0 && at < MULTI_LEN,
        "failed at byte {at} of {MULTI_LEN}"
    );
    assert!(text.contains("partial image"), "{text}");
    assert_eq!(
        driver.verify(),
        Err(Status::NOT_FOUND),
        "a failed write is no finished image"
    );
    let target = rig.file_bytes();
    let image = {
        let whole = Rig::new("writer-fails-whole", MULTI_LEN + 4096);
        let mut good = ready(&whole, MULTI_SHA, MULTI_LEN);
        let job = good
            .write(fixture("multi-block.img.xz").len() as u64, FORMAT_XZ)
            .unwrap();
        stream(&mut good, &fixture("multi-block.img.xz"), 4096).unwrap();
        assert_eq!(job_result(&mut good, job).0, Status::OK);
        whole.file_bytes()
    };
    let at = at as usize;
    assert_eq!(&target[..at], &image[..at], "the bytes before the failure");
    assert!(
        target[at..MULTI_LEN as usize].iter().all(|&b| b == 0),
        "bytes after the failure were written"
    );
}

/// The image builder's four-block stream (`gaia-multi-block-*.img.xz`, rev `74509393`).
const GAIA_MULTI_LEN: u64 = 202_375_175;
const GAIA_MULTI_SHA: &str = "1930cb1b01d0e4ba608a743e78cd123ef516d415502bf1a7907bfc1d2aeef4e9";

#[test]
fn the_builder_four_block_unsigned_image_is_written_and_verified() {
    let rig = Rig::new("gaia-multi-block", GAIA_MULTI_LEN + 4096);
    let stream_bytes = fixture("gaia-multi-block-unsigned.img.xz");
    let mut driver = ready(&rig, GAIA_MULTI_SHA, GAIA_MULTI_LEN);
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(GAIA_MULTI_LEN, 1))
    );
    assert_eq!(
        sha_hex(&rig.file_bytes()[..GAIA_MULTI_LEN as usize]),
        GAIA_MULTI_SHA
    );

    let check = driver.verify().unwrap();
    let (status, reply, _) = run_to_end(&mut driver, check);
    assert_eq!((status, reply), (Status::OK, checked(GAIA_MULTI_LEN)));
    assert!(info(&mut driver).contains("\"state\":\"verified\""));
}

#[test]
fn the_builder_four_block_signed_image_verifies_and_is_written_under_require_signed() {
    let mut rig = Rig::new("gaia-multi-block-signed", GAIA_MULTI_LEN + 4096);
    rig.trust(&[vector_key()]);
    rig.require_signed = true;
    let mut driver = rig.start();
    driver.caller(CallerId(1));
    let record = record_by(&vector_key(), rig.board, GAIA_MULTI_LEN, GAIA_MULTI_SHA);
    driver
        .manifest(
            &manifest_json(rig.board, GAIA_MULTI_LEN, GAIA_MULTI_SHA, None),
            &record,
        )
        .unwrap();
    assert!(info(&mut driver).contains("\"signed\":\"verified\""));

    let stream_bytes = fixture("gaia-multi-block-signed.img.xz");
    let job = driver.write(stream_bytes.len() as u64, FORMAT_XZ).unwrap();
    stream(&mut driver, &stream_bytes, 4096).unwrap();
    assert_eq!(
        job_result(&mut driver, job),
        (Status::OK, written(GAIA_MULTI_LEN, 0))
    );
    assert_eq!(
        sha_hex(&rig.file_bytes()[..GAIA_MULTI_LEN as usize]),
        GAIA_MULTI_SHA
    );
}
