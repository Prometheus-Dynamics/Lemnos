//! The first slot of a data partition, written offline (M36): what one install, one trial and one
//! confirm of that slot as the default leave on the data partition, with no daemon running.
//!
//! There is no second writer. The bundle goes through the daemon's own install, its trial and its
//! confirm, the same driver methods a board runs. The boot partition is the daemon's own record
//! code, run over an in-memory copy of the image that is never written back ([`OfflineRecord`]).
//! What differs from a board is only what the host would otherwise supply: the security switch,
//! the clock, the free space, and the boot record's restart (there is no board to restart). Each
//! is a parameter here.
//!
//! The boot image is read and checked, never changed: its default pointer and its bay for the
//! slot are compared with what the writer produced, and a difference refuses the whole output.
//!
//! Free space: the writer applies no reserve. The output (the slot and its records, the sum of
//! their file bytes) must fit in `--data-size`, and nothing more is asked. The reserve a live
//! install keeps back (`reserve_mb` in the board file) is not the writer's to apply: `--verify`
//! prints it so the operator sees what the board will keep once it boots.

use super::*;
// The driver's own `Result` takes a status; the writer's errors are words.
use core::result::Result;
use lemnos_slot_store::bays;
use lemnos_slot_store::boot_raw::{BayVolume, Boot, BootRaw, Pointer, Trial};
use lemnos_slot_store::bootimage::{FIRST_SET, Mem};
use lemnos_slot_store::bundle;
use std::sync::Arc;

/// The bundle is handed to the installer in pieces of this size, as a sender would stream it.
const STREAM: usize = 64 * 1024;

/// The board facts the writer checks the bundle against. The board file gives them; the offline
/// writer never reads the host.
#[derive(Debug, Clone)]
pub struct OfflineBoard {
    /// The board's id (`[board] id`): the bundle must be built for it.
    pub id: String,
    /// The prefix of a slot's kernel arguments (`boot_args`).
    pub boot_args: String,
    /// The board's `boot_sources` entries, each `source=path`.
    pub boot_sources: Vec<String>,
    /// The bay sizes the board file names (`[boot] bay_*`).
    pub layout: bays::Layout,
    /// Whether the board requires its bundles to be signed (`signature = "required"`, the default).
    /// An unsigned bundle is refused when it is; an unknown key is refused either way.
    pub signature_required: bool,
    /// The free space live installs keep back (`reserve_mb` on the board's system-slots device,
    /// else [`crate::DEFAULT_RESERVE`]). Reported by `--verify`; the offline writer never applies it.
    pub reserve: u64,
}

/// Everything the writer is given. Its output is a function of these fields alone.
pub struct FirstSlot<'a> {
    /// The directory the data partition's tree is written to. It must not exist; it is created
    /// here and removed again when the write is refused.
    pub out: &'a Path,
    /// The slot bundle's bytes.
    pub bundle: &'a [u8],
    /// The boot partition's image, as it is on the board's boot disk.
    pub boot_image: Vec<u8>,
    /// The trust root: the keys a signed bundle is checked against.
    pub keys: Vec<TrustedKey>,
    /// The keys file's name as the refusals give it (the path the caller was given).
    pub keys_name: &'a str,
    /// The board the bundle must be for.
    pub board: OfflineBoard,
    /// The time every stamp in the output carries, `YYYY-MM-DDTHH:MM:SSZ`.
    pub time: &'a str,
    /// The bytes the data partition has for the tree: the slot and its records must fit in it.
    pub free: u64,
}

/// The slot and the five payloads its install wrote, shared between the record and the writer.
type Installed = Arc<Mutex<Option<(String, Vec<Vec<u8>>)>>>;

/// A read-only or in-memory boot partition image, in either the Raspberry Pi firmware form
/// (`record = "tryboot"`) or the U-Boot block form (`record = "uboot"`).
pub enum BootImage {
    /// Raspberry Pi firmware volume (`config.txt`, `default.txt`, `trial.rec`, `slots/bay0..2`).
    Firmware(Boot<Mem>),
    /// U-Boot block volume (`slot-layout.toml`, `uboot-env.txt`, `boot.cmd`, `reason.rec`,
    /// `slots/bay0..2`). Its pointers live in the U-Boot environment partition, not on FAT.
    Uboot(BayVolume<Mem>),
}

impl BootImage {
    /// The bay form of this image.
    pub fn form(&self) -> bays::Form {
        match self {
            BootImage::Firmware(_) => bays::Form::Firmware,
            BootImage::Uboot(_) => bays::Form::Uboot,
        }
    }

    /// The bay layout discovered from the image.
    pub fn bay_layout(&mut self) -> Result<bays::Layout, String> {
        match self {
            BootImage::Firmware(boot) => boot.bay_layout(),
            BootImage::Uboot(vol) => Ok(vol.bay_layout()),
        }
    }

    /// The bay set and stored record holding `slot`.
    pub fn bay_record(&mut self, slot: &str) -> Result<(u8, bays::Info), String> {
        match self {
            BootImage::Firmware(boot) => boot.bay_record(slot),
            BootImage::Uboot(vol) => vol.bay_record(slot),
        }
    }
}

/// In-memory copy of a U-Boot boot volume plus the environment pointers that live in the GPT
/// `uboot-env` partition on a board.
struct UbootCopy {
    volume: BayVolume<Mem>,
    default: Option<String>,
    trial: Option<(String, u8)>,
}

impl UbootCopy {
    fn protected(&mut self) -> Result<bays::Protected, String> {
        let default = match self.default.as_deref() {
            Some(slot) => self.volume.set_of_slot(slot)?,
            None => None,
        };
        let trial = match self.trial.as_ref() {
            Some((slot, _)) => self.volume.set_of_slot(slot)?,
            None => None,
        };
        let pending = self.trial.as_ref().map(|(slot, attempts)| Trial {
            slot: slot.clone(),
            attempts: *attempts,
        });
        Ok(bays::Protected {
            default,
            previous: default,
            trial,
            pending,
        })
    }
}

enum OfflineBoot {
    Firmware(Arc<Mutex<Boot<Mem>>>),
    Uboot(Arc<Mutex<UbootCopy>>),
}

/// The boot record of the offline writer: the daemon's raw boot-partition writers, run over an
/// in-memory copy of the image that is never written back. A write changes the copy and nothing
/// else, so the boot partition is never touched. A restart has no board to restart, so it does
/// nothing; the trial is armed in the copy, then confirmed.
pub struct OfflineRecord {
    boot: OfflineBoot,
    /// The slot and the five payloads its install wrote: the bundle's boot files, for the bay check.
    installed: Installed,
}

fn io_of(message: String) -> std::io::Error {
    std::io::Error::other(message)
}

impl BootRecord for OfflineRecord {
    fn set_default(&mut self, id: &str) -> std::io::Result<()> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_pointer(Pointer::Default, id)
                .map_err(io_of),
            OfflineBoot::Uboot(uboot) => {
                let mut u = uboot.lock().unwrap_or_else(|p| p.into_inner());
                let Some(_) = u.volume.set_of_slot(id).map_err(io_of)? else {
                    return Err(io_of(format!("no bay holds {id}")));
                };
                u.default = Some(id.to_string());
                Ok(())
            }
        }
    }

    fn set_trial(&mut self, id: &str, attempts: u8) -> std::io::Result<()> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_trial(id, attempts)
                .map_err(io_of),
            OfflineBoot::Uboot(uboot) => {
                let mut u = uboot.lock().unwrap_or_else(|p| p.into_inner());
                let Some(_) = u.volume.set_of_slot(id).map_err(io_of)? else {
                    return Err(io_of(format!("no bay holds {id}")));
                };
                u.trial = Some((id.to_string(), attempts));
                Ok(())
            }
        }
    }

    fn pending(&self) -> std::io::Result<Option<(String, u8)>> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => {
                let trial = boot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .trial()
                    .map_err(io_of)?;
                Ok(trial.map(|t| (t.slot, t.attempts)))
            }
            OfflineBoot::Uboot(uboot) => Ok(uboot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .trial
                .clone()),
        }
    }

    fn set_attempts(&mut self, attempts: u8) -> std::io::Result<()> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => {
                let mut boot = boot.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(trial) = boot.trial().map_err(io_of)? {
                    boot.set_trial(&trial.slot, attempts).map_err(io_of)?;
                }
                Ok(())
            }
            OfflineBoot::Uboot(uboot) => {
                let mut u = uboot.lock().unwrap_or_else(|p| p.into_inner());
                if let Some((_, a)) = u.trial.as_mut() {
                    *a = attempts;
                }
                Ok(())
            }
        }
    }

    fn clear_trial(&mut self) -> std::io::Result<()> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_trial()
                .map_err(io_of),
            OfflineBoot::Uboot(uboot) => {
                uboot.lock().unwrap_or_else(|p| p.into_inner()).trial = None;
                Ok(())
            }
        }
    }

    fn restart(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn declared(&self) -> std::io::Result<(Vec<String>, Option<String>)> {
        let layout = match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .bay_layout()
                .map_err(std::io::Error::other)?,
            OfflineBoot::Uboot(uboot) => uboot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .volume
                .bay_layout(),
        };
        Ok(crate::boot::declared_of(&layout))
    }

    fn install(&self, slot: &str, payloads: &[&[u8]]) -> std::io::Result<()> {
        let kept: Vec<Vec<u8>> = payloads.iter().map(|p| p.to_vec()).collect();
        *self.installed.lock().unwrap_or_else(|p| p.into_inner()) = Some((slot.to_string(), kept));
        match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .install_slot(slot, payloads)
                .map(|_| ())
                .map_err(io_of),
            OfflineBoot::Uboot(uboot) => {
                let mut u = uboot.lock().unwrap_or_else(|p| p.into_inner());
                let protected = u.protected().map_err(io_of)?;
                u.volume
                    .install_slot_with(slot, payloads, &protected)
                    .map(|_| ())
                    .map_err(io_of)
            }
        }
    }

    fn free(&self, slot: &str) -> std::io::Result<()> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .free_slot(slot)
                .map_err(io_of),
            OfflineBoot::Uboot(uboot) => {
                let mut u = uboot.lock().unwrap_or_else(|p| p.into_inner());
                let protected = u.protected().map_err(io_of)?;
                u.volume.free_slot(slot, &protected).map_err(io_of)
            }
        }
    }

    fn slot_bay(&self, id: &str) -> std::io::Result<(String, Vec<(String, u64)>)> {
        match &self.boot {
            OfflineBoot::Firmware(boot) => boot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .slot_bay(id)
                .map_err(io_of),
            OfflineBoot::Uboot(uboot) => uboot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .volume
                .slot_bay(id)
                .map_err(io_of),
        }
    }
}

/// Writes the data partition's tree for the first slot of a board into `input.out`, and returns
/// the slot's id. Refusals are returned by name, and leave no `out` behind.
///
/// # Errors
///
/// The reason the bundle, the boot image or the free space refuses; `out` exists before the call.
pub fn write_first_slot(input: FirstSlot<'_>) -> Result<String, String> {
    if input.out.exists() {
        return Err(format!(
            "{} exists: the data partition is written to a new directory only",
            input.out.display()
        ));
    }
    // The signing policy is decided before the output directory is made, so a refusal writes nothing.
    check_signing(&input)?;
    // The boot image as the board has it. The writer's copy is the one its record writes into;
    // this one is the reference the result is compared with.
    let mut reference = open_boot_image_for(&input.boot_image, Some(input.board.layout.form))?;
    if let BootImage::Firmware(ref mut boot) = reference {
        // The image's config.txt must carry the select lines: Lemnos never edits it, so a file
        // without them would leave the default unselectable. Refused before anything is written.
        let config = boot
            .config_text()
            .map_err(|e| format!("the boot image: {e}"))?;
        lemnos_slot_store::firmware::check_config_text(&config)
            .map_err(|e| format!("the boot image: {e}"))?;
    }
    let image_layout = reference
        .bay_layout()
        .map_err(|e| format!("the boot image's bays: {e}"))?;
    // Sectors per cluster, boot sector byte 13: opening the image has read the volume already.
    let cluster_bytes = u64::from(input.boot_image[13]) * 512;
    check_layout(&image_layout, &input.board.layout, cluster_bytes)?;
    let (copy_boot, copy_pair) = match &mut reference {
        BootImage::Firmware(_) => {
            let boot = Arc::new(Mutex::new(
                Boot::on(Mem(input.boot_image.clone()))
                    .map_err(|e| format!("the boot image: {e}"))?,
            ));
            (
                OfflineBoot::Firmware(boot.clone()),
                OfflineBoot::Firmware(boot),
            )
        }
        BootImage::Uboot(ref_vol) => {
            let initial_default = ref_vol
                .slot_in_set(FIRST_SET)
                .map_err(|e| format!("the boot image's bay{FIRST_SET}: {e}"))?;
            let vol = BayVolume::on(Mem(input.boot_image.clone()))
                .map_err(|e| format!("the boot image: {e}"))?;
            let copy = Arc::new(Mutex::new(UbootCopy {
                volume: vol,
                default: initial_default,
                trial: None,
            }));
            (OfflineBoot::Uboot(copy.clone()), OfflineBoot::Uboot(copy))
        }
    };
    let installed = Arc::new(Mutex::new(None));
    let record = OfflineRecord {
        boot: copy_boot,
        installed: installed.clone(),
    };

    fs::create_dir(input.out).map_err(|e| format!("{}: {e}", input.out.display()))?;
    let mut pair = Pair {
        reference,
        copy: copy_pair,
        installed,
    };
    let result = write_into(&input, record, &mut pair)
        .and_then(|id| fix_modes(input.out).map(|()| id))
        .and_then(|id| fit(input.out, input.free, id));
    if result.is_err() {
        // The directory this call created, with nothing in it that is kept.
        let _ = fs::remove_dir_all(input.out);
    }
    result
}

/// The written tree's bytes, checked against the data partition's free bytes: the slot and its
/// records together, no reserve. Refused with both sizes named.
fn fit(out: &Path, free: u64, id: String) -> Result<String, String> {
    let need = tree_bytes(out);
    if need > free {
        return Err(format!(
            "no room for this slot: the slot and its records need {need} bytes, --data-size gives {free} bytes: give the data partition more room"
        ));
    }
    Ok(id)
}

/// The bytes of every file under `root`: the sum of their lengths, directories not counted.
pub fn tree_bytes(root: &Path) -> u64 {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// The signature policy of the offline writer, on the outcome word the install recorded. An unknown
/// key is refused for every board; an unsigned bundle only when the board requires signing.
fn signature_policy(word: &str, bundle: &[u8], input: &FirstSlot<'_>) -> Result<(), String> {
    use lemnos_slot_store::signing::{NOT_CHECKED_UNKNOWN_KEY, NOT_CHECKED_UNSIGNED};
    match word {
        NOT_CHECKED_UNKNOWN_KEY => {
            let key = bundle_key_id(bundle).unwrap_or_else(|| "(unreadable)".into());
            Err(unknown_key_refusal(&key, input.keys_name))
        }
        NOT_CHECKED_UNSIGNED if input.board.signature_required => Err(UNSIGNED_REFUSAL.into()),
        _ => Ok(()),
    }
}

/// The key id the bundle's `slot.sig` names, in hex. `None` when the bundle has no such member or
/// the record does not parse.
pub fn bundle_key_id(bundle: &[u8]) -> Option<String> {
    use lemnos_slot_store::bundle::hex;
    let record = lemnos_slot_store::signing::parse_record(&bundle_sig(bundle)?).ok()?;
    Some(hex(&record.key_id))
}

/// The bundle's `slot.sig` member's bytes. `None` when the bundle has no such member.
fn bundle_sig(bundle: &[u8]) -> Option<Vec<u8>> {
    use lemnos_slot_store::tar::{Kind, Sink, Tar};
    #[derive(Default)]
    struct SlotSig {
        inside: bool,
        found: Option<Vec<u8>>,
    }
    impl Sink for SlotSig {
        fn begin(&mut self, name: &str, kind: Kind, _size: u64) -> Result<(), String> {
            self.inside = kind == Kind::File && name == "slot.sig";
            if self.inside {
                self.found = Some(Vec::new());
            }
            Ok(())
        }
        fn data(&mut self, bytes: &[u8]) -> Result<(), String> {
            if let Some(buf) = self.found.as_mut().filter(|_| self.inside) {
                buf.extend_from_slice(bytes);
            }
            Ok(())
        }
        fn end(&mut self) -> Result<(), String> {
            self.inside = false;
            Ok(())
        }
    }
    let mut sink = SlotSig::default();
    Tar::default().feed(bundle, &mut sink).ok()?;
    sink.found
}

/// The signing policy before anything is written: a bundle signed by a key the keys list does not
/// hold, or unsigned on a board that requires signing, is refused. A malformed record is left to the
/// install, which names it.
fn check_signing(input: &FirstSlot<'_>) -> Result<(), String> {
    use lemnos_slot_store::bundle::hex;
    use lemnos_slot_store::signing;
    let Some(sig) = bundle_sig(input.bundle) else {
        return if input.board.signature_required {
            Err(UNSIGNED_REFUSAL.into())
        } else {
            Ok(())
        };
    };
    let Ok(record) = signing::parse_record(&sig) else {
        return Ok(());
    };
    let held = input
        .keys
        .iter()
        .any(|k| signing::key_id(k.key.as_bytes()) == record.key_id);
    if held {
        Ok(())
    } else {
        Err(unknown_key_refusal(&hex(&record.key_id), input.keys_name))
    }
}

const UNSIGNED_REFUSAL: &str = "the bundle is unsigned, and this board requires signed bundles: sign it, or set signature = \"not-required\" on the board's system-slots device";

fn unknown_key_refusal(key: &str, keys_name: &str) -> String {
    format!(
        "the bundle is signed by key id {key}, which {keys_name} does not hold: a bundle this board cannot check is refused"
    )
}

/// The modes the output carries whatever the umask of the process: 0644 for files, 0755 for
/// directories, the output directory included. The daemon's own writes take the umask they run
/// under, so the writer sets them after the fact, and the bytes of the tree do not depend on it.
fn fix_modes(root: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let set = |path: &Path, mode: u32| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("{}: {e}", path.display()))
    };
    set(root, 0o755)?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|e| format!("{}: {e}", path.display()))?
                .is_dir()
            {
                set(&path, 0o755)?;
                stack.push(path);
            } else {
                set(&path, 0o644)?;
            }
        }
    }
    Ok(())
}

/// The reference boot image and the writer's copy, as one value for the final checks.
struct Pair {
    reference: BootImage,
    copy: OfflineBoot,
    /// The slot and payloads the install wrote (see [`OfflineRecord`]).
    installed: Installed,
}

fn write_into(
    input: &FirstSlot<'_>,
    record: OfflineRecord,
    pair: &mut Pair,
) -> Result<String, String> {
    let layout = Layout::new(input.out, input.out.join(".boot-not-mounted"));
    let mut slots =
        SystemSlots::with_volumes(layout.clone(), Box::new(record), input.keys.clone(), None);
    slots.boot_args = input.board.boot_args.clone();
    slots.boot_sources = input.board.boot_sources.clone();
    slots.board_id = input.board.id.clone();
    // The install's own room check does not apply here: the bundle is not the tree (the tree is what
    // the install keeps), and the tree is checked against --data-size once it is written (`fit`).
    slots.offline_free = Some(u64::MAX);
    // The offline writer applies no reserve.
    slots.reserve = 0;
    // Nothing is running yet: the first slot is tried, then the board boots into it.
    slots.running = Some(String::new());
    let id = security::with_enforced(false, || {
        store::with_clock(input.time, || drive(&mut slots, input.bundle, &layout))
    })?;
    // The signature policy: decided on the outcome the install recorded, before anything is kept.
    let word = store::Meta::load(&layout, &id).get("SIGNATURE").to_string();
    signature_policy(&word, input.bundle, input)?;
    // The boot image: the slot's bay must hold this bundle's build of the slot, and the default must
    // name a bay that holds it. The bay check is `check_bay`, the one call site of it.
    let (_, files) = pair
        .installed
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
        .ok_or_else(|| "the install wrote no boot files".to_string())?;
    let payloads: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
    check_bay(&mut pair.reference, &id, &payloads)?;
    match (&mut pair.reference, &pair.copy) {
        (BootImage::Firmware(ref_boot), OfflineBoot::Firmware(copy_boot)) => {
            let mut copy = copy_boot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let default = copy
                .pointer(Pointer::Default)
                .map_err(|e| format!("the boot image's default.txt: {e}"))?;
            let expected = ref_boot.pointer(Pointer::Default).ok().flatten();
            if default != expected || copy.trial().map_err(|e| e.to_string())?.is_some() {
                // The pointer names the slot in the default's bay; the words name the bay.
                let slot = expected.unwrap_or_default();
                let bay = ref_boot.bay_of(&slot).map(bays::set_name).unwrap_or(slot);
                return Err(format!(
                    "the boot image's default.txt names {bay}, which does not hold {id}"
                ));
            }
        }
        (BootImage::Uboot(ref_vol), OfflineBoot::Uboot(copy_uboot)) => {
            let copy = copy_uboot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let expected = ref_vol
                .slot_in_set(FIRST_SET)
                .map_err(|e| format!("the boot image's bay{FIRST_SET}: {e}"))?;
            if copy.default.as_deref() != Some(id.as_str())
                || expected.as_deref() != Some(id.as_str())
                || copy.trial.is_some()
            {
                let held = expected.unwrap_or_else(|| "nothing".to_string());
                return Err(format!(
                    "the boot image's {} holds {held}, not {id}",
                    bays::set_name(FIRST_SET)
                ));
            }
        }
        _ => unreachable!("reference and copy always share the same boot form"),
    }
    // The installer's staging directory is not part of the partition.
    let _ = fs::remove_dir(layout.images().join(install::INCOMING));
    Ok(id)
}

/// Check 11: the boot image's bay for `id` holds this bundle's build of the slot. The bay's stored
/// record names the slot, and each of its five boot files hashes the same as the bundle's payload
/// for that role (`bays::compare_hashes`): a bay of another build of the same slot id is refused.
/// The bay sizes are checked by [`check_layout`].
///
/// # Errors
///
/// The reason the bay does not hold this build of `id`.
pub fn check_bay(boot: &mut BootImage, id: &str, payloads: &[&[u8]]) -> Result<(), String> {
    let (set, info) = boot.bay_record(id).map_err(|_| {
        format!("the boot image holds no bay for slot {id}: build the image from this bundle")
    })?;
    let layout = boot.bay_layout()?;
    bays::compare_hashes(&layout, set, &info, payloads)
        .map_err(|why| format!("{why}: build the image from this bundle"))
}

/// Check 11 for a tree with no bundle (`--verify`): the bay's stored hashes are the ones the tree's
/// `slot.json` lists for the same boot files, so the bay holds this tree's build of the slot.
///
/// # Errors
///
/// The reason the bay does not hold this build of `id`.
pub fn check_bay_manifest(
    boot: &mut BootImage,
    id: &str,
    boot_files: &[(String, String)],
) -> Result<(), String> {
    let (set, info) = boot.bay_record(id).map_err(|_| {
        format!("the boot image holds no bay for slot {id}: build the image from this bundle")
    })?;
    let layout = boot.bay_layout()?;
    let sources = layout.sources();
    if info.members.len() != sources.len() {
        return Err(format!(
            "bay{set} holds {} files and the board's layout makes {}: build the image from this tree",
            info.members.len(),
            sources.len()
        ));
    }
    let names = layout.names();
    // The record keeps each file's length and the first eight bytes of its SHA-256; slot.json lists
    // each payload's full SHA-256. The generated file is not in slot.json: the bay's read check
    // holds it to the record.
    for ((name, source), (_, held)) in names.iter().zip(&sources).zip(&info.members) {
        let Some(i) = *source else { continue };
        let path = layout.member_path(i);
        let want = boot_files
            .iter()
            .find(|(listed, _)| *listed == path)
            .map(|(_, sha)| sha.as_str())
            .ok_or_else(|| format!("slot.json lists no hash for boot file {path}"))?;
        let held = bundle::hex(held);
        if want.len() < held.len() || !want[..held.len()].eq_ignore_ascii_case(&held) {
            let copy = if *name == path {
                String::new()
            } else {
                format!(" (a copy of {path})")
            };
            return Err(format!(
                "bay{set} holds boot file {name}{copy} with a different hash than slot.json says: build the image from this tree"
            ));
        }
    }
    Ok(())
}

/// Opens a boot partition image for [`check_bay`] and [`check_bay_manifest`], auto-detecting the
/// Raspberry Pi firmware form (`tryboot`) or U-Boot block form (`uboot`).
///
/// # Errors
///
/// The reason the image cannot be read as a Lemnos boot partition.
pub fn open_boot_image(image: &[u8]) -> Result<BootImage, String> {
    open_boot_image_for(image, None)
}

/// Opens a boot partition image expecting `form`, or auto-detecting when `form` is `None`.
///
/// For `Form::Firmware` (`record = "tryboot"`), opens via [`Boot::on`] (requiring `TRIAL   REC`,
/// pointers, and bay layout). For `Form::Uboot` (`record = "uboot"`), opens via [`BayVolume::on`]
/// and verifies the U-Boot root markers (`slot-layout.toml`, `uboot-env.txt`, `boot.cmd`,
/// `reason.rec`) without requiring Raspberry Pi `TRIAL   REC`.
///
/// # Errors
///
/// The reason the image cannot be read or fails its form's marker checks.
pub fn open_boot_image_for(image: &[u8], form: Option<bays::Form>) -> Result<BootImage, String> {
    let open_uboot = || -> Result<BootImage, String> {
        let mut vol =
            BayVolume::on(Mem(image.to_vec())).map_err(|e| format!("the boot image: {e}"))?;
        vol.check_uboot_markers()
            .map_err(|e| format!("the boot image: {e}"))?;
        Ok(BootImage::Uboot(vol))
    };
    match form {
        Some(bays::Form::Firmware) => Boot::on(Mem(image.to_vec()))
            .map(BootImage::Firmware)
            .map_err(|e| format!("the boot image: {e}")),
        Some(bays::Form::Uboot) => open_uboot(),
        None => match Boot::on(Mem(image.to_vec())) {
            Ok(boot) => Ok(BootImage::Firmware(boot)),
            Err(fw_err) => open_uboot().map_err(|_| format!("the boot image: {fw_err}")),
        },
    }
}

/// The boot image's bays are the board file's: the same files under the same names in the same
/// form, the same firmware config digest, and each set's region big enough for the board's largest
/// files. The image keeps no per-file sizes (each set owns one region, `docs/slots.md`), so the
/// region is held to what the board's `[boot]` sizes need at the image's `cluster_bytes`.
pub fn check_layout(
    image: &bays::Layout,
    board: &bays::Layout,
    cluster_bytes: u64,
) -> Result<(), String> {
    if image.form != board.form {
        return Err(format!(
            "the boot image's bays are in the {:?} form; the board file's record is the {:?} form: the image was built for another board",
            image.form, board.form
        ));
    }
    let (have, want) = (image.names(), board.names());
    if have != want {
        return Err(format!(
            "the boot image's bays hold {have:?}; the board file's [boot] makes {want:?}: the image was built for another layout"
        ));
    }
    if image.config != board.config {
        return Err(format!(
            "the boot image's firmware config lines are {}; the board file's [boot] config_lines are {}: the image was built for other lines",
            image.config.as_deref().unwrap_or("none"),
            board.config.as_deref().unwrap_or("none")
        ));
    }
    let need = lemnos_slot_store::fatimage::region_clusters(&board.caps(), cluster_bytes / 512)
        * cluster_bytes;
    // Every role of a discovered layout carries the smallest region of the image.
    let region = image.bytes[0];
    if region < need {
        return Err(format!(
            "the boot image's bay regions are {region} bytes; the board file's [boot] sizes need {need}: the image was built for another layout"
        ));
    }
    Ok(())
}

/// The install, the trial and the confirm, through the driver's own methods.
fn drive(slots: &mut SystemSlots, bundle: &[u8], layout: &Layout) -> Result<String, String> {
    let job = slots
        .install(bundle.len() as u64, false, false)
        .map_err(|status| refusal(layout, status))?;
    for (i, piece) in bundle.chunks(STREAM).enumerate() {
        slots
            .write((i * STREAM) as u64, piece)
            .map_err(|status| refusal(layout, status))?;
    }
    slots.finish_all();
    let mut out = [0u8; 256];
    let mut reply = Reply::new(&mut out);
    let id = match slots.job(job, &mut reply) {
        JobState::Finished(Status::OK) => {
            let len = reply.len();
            String::from_utf8_lossy(&out[..len]).into_owned()
        }
        JobState::Finished(status) => return Err(refusal(layout, status)),
        JobState::Running { .. } => {
            return Err("the install did not finish: the bundle is short".into());
        }
    };
    slots
        .trial(&id, false, false, false)
        .map_err(|status| refusal(layout, status))?;
    // The board boots into the trial, and the trial works: the same as a restart would do.
    slots.running = Some(id.clone());
    slots
        .confirm_as(resolve::By::Auto)
        .map_err(|status| refusal(layout, status))?;
    Ok(id)
}

/// The reason a step refused: the state's words when the driver gave some, else the status.
fn refusal(layout: &Layout, status: Status) -> String {
    let state = State::load(layout);
    if state.error.is_empty() {
        format!("the driver refused the step: {status:?}")
    } else {
        state.error
    }
}
