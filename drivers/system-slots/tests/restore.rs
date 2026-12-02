//! End-to-end `DATA-RESTORE` tests through `SystemSlots` (`system.slots/1`) and
//! `lemnos_slot_store::restore::apply_at_boot`.

use std::fs;
use std::path::Path;

use lemnos_contract_system_slots::Slots;
use lemnos_core::{Config, ConfigValue, Driver, Resources, Status};
use lemnos_driver_system_slots::SystemSlots;
use lemnos_scratch::Scratch;
use lemnos_sim::SimBoard;
use lemnos_slot_store::restore::{
    BootAction, Paths, RealBootOps, StatusRecord, apply_at_boot, commit_good,
};
use lemnos_slot_store::store::{Layout, State};
use sha2::{Digest, Sha256};

fn scratch(label: &str) -> Scratch {
    let dir = Scratch::adopt(std::env::temp_dir().join(format!(
        "system-slots-e2e-restore-{label}-{}",
        std::process::id()
    )));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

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
    out.resize(out.len() + 1024, 0);
    out
}

fn write_upload(data: &Path, tar_name: &str, tar_bytes: &[u8], serial: &str) {
    let paths = Paths::new(data);
    fs::create_dir_all(paths.incoming()).unwrap();
    fs::write(paths.incoming().join(tar_name), tar_bytes).unwrap();
    let digest = Sha256::digest(tar_bytes);
    let mut sha = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(sha, "{b:02x}");
    }
    let manifest = format!(
        "{{\"tar\":\"{tar_name}\",\"sha256\":\"{sha}\",\"size\":{},\"source_serial\":\"{serial}\"}}\n",
        tar_bytes.len()
    );
    fs::write(paths.manifest(), manifest).unwrap();
}

fn bind_slots(data: &Path, boot: &Path, serial: &str) -> SystemSlots {
    let data_s = data.display().to_string();
    let boot_s = boot.display().to_string();
    let mark_s = data.join("boot-good-mark").display().to_string();
    let mut board = SimBoard::new();
    let mut resources = Resources::new(&mut board, None);
    let entries = [
        ("data", ConfigValue::Str(&data_s)),
        ("boot", ConfigValue::Str(&boot_s)),
        ("record", ConfigValue::Str("file")),
        ("running", ConfigValue::Str("slot-a")),
        ("boot_args", ConfigValue::Str("lemnos")),
        ("board_serial", ConfigValue::Str(serial)),
        ("boot_good_mark", ConfigValue::Str(&mark_s)),
        ("reserve_mb", ConfigValue::Int(0)),
    ];
    let cfg = Config::new(&entries)
        .with_lists(&[("boot_sources", &["/soc/mmc@7e202000=/soc/mmc@7e202000"])]);
    SystemSlots::bind(&mut resources, &cfg).unwrap()
}

fn setup_slot_dirs(data: &Path, boot: &Path) {
    let layout = Layout::new(data, boot);
    fs::create_dir_all(layout.state_dir()).unwrap();
    fs::create_dir_all(layout.images()).unwrap();
    fs::create_dir_all(layout.bootfiles()).unwrap();
    fs::create_dir_all(boot).unwrap();
    fs::write(boot.join("boot-record"), "default=slot-a\n").unwrap();
    let state = State {
        default: "slot-a".into(),
        state: "idle".into(),
        ..State::default()
    };
    state.save(&layout).unwrap();
}

#[test]
fn mutual_exclusion_between_restore_and_slot_staging() {
    let root = scratch("mutex");
    let data = root.join("data");
    let boot = root.join("boot");
    setup_slot_dirs(&data, &boot);

    let mut slots = bind_slots(&data, &boot, "SER-1");
    let tar = make_tar(&[("app/a.txt", b'0', b"new")]);
    write_upload(&data, "backup.tar", &tar, "SER-1");

    // Stage a restore.
    let mut buf = [0u8; 4096];
    let n = slots.restore_stage(false, &mut buf).unwrap();
    let reply = std::str::from_utf8(&buf[..n]).unwrap();
    assert!(reply.contains("\"has_calibrations\":false"), "{reply}");

    // While a restore is staged, slot install/accept/trial are all refused with BUSY.
    assert_eq!(slots.accept(1024), Err(Status::BUSY));
    assert_eq!(slots.install(1024, false, false), Err(Status::BUSY));
    assert_eq!(
        slots.trial("slot-b", false, false, false),
        Err(Status::BUSY)
    );
    // And restore_ack refuses while actively staged.
    assert_eq!(slots.restore_ack(), Err(Status::BUSY));

    // Cancelling the restore unlocks slot staging.
    slots.restore_cancel().unwrap();
    assert!(slots.accept(1024).is_ok());

    // Conversely, when a slot trial is staged for the next boot, restore_stage refuses with BUSY.
    let layout = Layout::new(&data, &boot);
    let mut state = State::load(&layout);
    state.trial = "slot-b".into();
    state.save(&layout).unwrap();
    write_upload(&data, "backup2.tar", &tar, "SER-1");
    assert_eq!(slots.restore_stage(false, &mut buf), Err(Status::BUSY));
}

#[test]
fn stage_apply_boot_history_status_persistence_and_ack() {
    let root = scratch("lifecycle");
    let data = root.join("data");
    let boot = root.join("boot");
    setup_slot_dirs(&data, &boot);
    fs::create_dir_all(data.join("app")).unwrap();
    fs::write(data.join("app/db"), b"v1").unwrap();
    fs::create_dir_all(data.join("calibrations")).unwrap();
    fs::write(data.join("calibrations/c"), b"board-1-cal").unwrap();

    // Boot 1: stage backup from another board without other_board_calibrations.
    {
        let mut slots = bind_slots(&data, &boot, "BOARD-1");
        let tar = make_tar(&[
            ("app/db", b'0', b"v2"),
            ("calibrations/c", b'0', b"board-2-cal"),
            ("orion/node.conf", b'0', b"ok"),
        ]);
        write_upload(&data, "from-other.tar", &tar, "BOARD-2");
        let mut buf = [0u8; 4096];
        let n = slots.restore_stage(false, &mut buf).unwrap();
        let reply = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(reply.contains("\"has_calibrations\":true"), "{reply}");
        assert!(reply.contains("\"other_board\":true"), "{reply}");
    }

    // Boot 2 initramfs (`slot-init`): apply the staged restore.
    let action = apply_at_boot(&data, Some("BOARD-1"), &mut RealBootOps);
    assert!(matches!(action, BootAction::Applied(_)), "{action:?}");
    assert_eq!(fs::read(data.join("app/db")).unwrap(), b"v2");
    assert_eq!(fs::read(data.join("orion/node.conf")).unwrap(), b"ok");
    // Other-board calibrations were held back!
    assert_eq!(
        fs::read(data.join("calibrations/c")).unwrap(),
        b"board-1-cal"
    );

    // Boot 2 userspace (`lemnosd`): startup annotates boot history and keeps status across boots.
    {
        let mut slots = bind_slots(&data, &boot, "BOARD-1");
        let mut buf = [0u8; 4096];
        let n = slots.restore_status(&mut buf).unwrap();
        let status = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(status.contains("\"state\":\"applied\""), "{status}");
        assert!(
            status.contains("\"calibrations_applied\":false"),
            "{status}"
        );
        assert!(status.contains("held back"), "{status}");

        let bn = slots.boots(&mut buf).unwrap();
        let boots_text = std::str::from_utf8(&buf[..bn]).unwrap();
        assert!(boots_text.contains("restore:"), "{boots_text}");

        // Good boot commits the restore and drops `prev/`.
        commit_good(&data).unwrap();
        assert!(!Paths::new(&data).prev().exists());

        // Without ack, status persists; after ack, status becomes `none`.
        assert_eq!(StatusRecord::load(&data).state, "applied");
        slots.restore_ack().unwrap();
        let n2 = slots.restore_status(&mut buf).unwrap();
        let cleared = std::str::from_utf8(&buf[..n2]).unwrap();
        assert!(cleared.contains("\"state\":\"none\""), "{cleared}");
    }
}
