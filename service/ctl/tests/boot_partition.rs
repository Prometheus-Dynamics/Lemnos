//! `lemnos-ctl boot-partition` against the repository's own board files: every board with a slot
//! device builds a real-size image, verifies it, and passes the run-time locator. Image files are
//! written under the test target directory only; nothing here touches a block device.

use std::path::{Path, PathBuf};

#[path = "support/pi.rs"]
mod pi;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn socs() -> String {
    repo().join("socs").display().to_string()
}

/// The board files of `testing/boards` that name a `system-slots` device.
/// Slot board files whose `[boot]` bay sizes are not stated yet. A size has no default: it is the built
/// image's (the largest stored file plus 10 %), which the image builder measures and no file in this repository
/// holds. Each file here is a board file for an image still to be built; the list shrinks as each is stated.
const BAY_SIZES_PENDING: &[&str] = &[
    "rk3566-slots.toml",
    "rk3588-slots.toml",
    "sun60i-a733-slots.toml",
];

fn slot_boards() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(repo().join("testing/boards"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .filter(|p| !BAY_SIZES_PENDING.iter().any(|name| p.ends_with(name)))
        .filter(|p| {
            let text = std::fs::read_to_string(p).unwrap();
            lemnos_host::board::parse(&text)
                .map(|b| b.devices.iter().any(|d| d.driver == "system-slots"))
                .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}

fn run(args: &[&str]) -> (Result<(), String>, String) {
    let args = pi::with_firmware(args);
    let mut out = Vec::new();
    let r = lemnos_ctl::run(&args, &mut out);
    (r, String::from_utf8(out).unwrap())
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The five payloads of a board, shaped as the firmware reads them (`support/pi.rs`), with the
/// board's firmware files in `<dir>/firmware`, which [`run`] passes as `--firmware`.
fn payloads(dir: &Path, board: &lemnos_host::board::BoardFile) -> PathBuf {
    let payload = dir.join("payload");
    pi::write_payload(&payload, pi::CMDLINE, 4096);
    pi::write_firmware(
        &pi::firmware_beside(&payload),
        &board.boot.firmware_overlays,
    );
    payload
}

fn board_of(path: &Path) -> lemnos_host::board::BoardFile {
    lemnos_host::board::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The minimum for a board, through the tool.
fn minimum(board: &Path) -> u64 {
    let (r, out) = run(&[
        "boot-partition",
        "--layout-of",
        board.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
    ]);
    r.unwrap();
    out.trim().parse().unwrap()
}

#[test]
fn every_board_with_a_slot_device_builds_a_real_size_image_that_verifies_and_locates() {
    let boards = slot_boards();
    assert!(
        !boards.is_empty(),
        "the repository has a board with a slot device"
    );
    for board_path in boards {
        let name = board_path
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let board = board_of(&board_path);
        let min = minimum(&board_path);
        // A real size: the minimum, rounded up to a whole MiB, as the image builder would be given.
        let size = min.div_ceil(1024 * 1024) * 1024 * 1024;
        let dir = scratch(&format!("gate-{name}"));
        let payload = payloads(&dir, &board);
        let image = dir.join("boot.img");
        let (r, out) = run(&[
            "boot-partition",
            "--layout-of",
            board_path.to_str().unwrap(),
            "--socs",
            &socs(),
            "--slot",
            "a",
            "--payload",
            payload.to_str().unwrap(),
            "--size",
            &size.to_string(),
            "--out",
            image.to_str().unwrap(),
        ]);
        r.unwrap_or_else(|e| panic!("{name}: build at {size} bytes: {e}"));
        assert!(out.contains(&format!("{} bytes", size)), "{out}");
        assert!(out.contains("label \"LEMNOS-BOOT\""), "{out}");
        assert_labelled(&std::fs::read(&image).unwrap(), b"LEMNOS-BOOT", &name);
        let (r, report) = run(&[
            "boot-partition",
            "--layout-of",
            board_path.to_str().unwrap(),
            "--socs",
            &socs(),
            "--verify",
            image.to_str().unwrap(),
        ]);
        assert!(r.is_ok(), "{name}: verify failed:\n{report}");
        assert!(
            report.lines().all(|l| l.starts_with("ok ")),
            "{name}: {report}"
        );
        assert!(
            report.contains("locator:") && report.contains("bay0 (a): its "),
            "{name}: {report}"
        );
        assert!(
            report.contains("default.txt: names bay0"),
            "{name}: {report}"
        );
    }
}

/// The volume label in both places a reader looks: the boot sector's label field (bytes 43 to 53, after
/// the extended signature 0x29) and the root directory's first entry, a volume-label entry
/// (attribute 0x08, no cluster, no size).
fn assert_labelled(image: &[u8], label: &[u8; 11], name: &str) {
    assert_eq!(image[38], 0x29, "{name}: the extended boot signature");
    assert_eq!(&image[43..54], label, "{name}: the boot sector's label");
    let sector = |at: usize| u64::from(u16::from_le_bytes([image[at], image[at + 1]]));
    let reserved = sector(14);
    let fats = u64::from(image[16]);
    let fat_sectors = sector(22);
    let root = ((reserved + fats * fat_sectors) * 512) as usize;
    let entry = &image[root..root + 32];
    assert_eq!(
        &entry[0..11],
        label,
        "{name}: the root's volume-label entry"
    );
    assert_eq!(entry[11], 0x08, "{name}: the entry is a volume label");
    assert_eq!(&entry[26..32], &[0u8; 6], "{name}: no cluster and no size");
}

/// The board names its boot partition's label (`[slots] boot_label`): the image carries it, and a
/// label that is not a FAT label (lower case, too long) is refused by name with nothing written.
#[test]
fn the_boot_label_of_the_board_file_is_the_volumes_label_and_a_bad_one_is_refused() {
    let board_path = slot_boards()
        .into_iter()
        .find(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .contains("record = \"tryboot\"")
        })
        .expect("a tryboot board");
    let text = std::fs::read_to_string(&board_path).unwrap();
    let dir = scratch("boot-label");
    let labelled = |label: &str| {
        let path = dir.join(format!("board-{}.toml", label.len()));
        let edited = text.replacen(
            "driver = \"system-slots\"\nconfig = { ",
            &format!("driver = \"system-slots\"\nconfig = {{ boot_label = \"{label}\", "),
            1,
        );
        assert_ne!(edited, text, "the board's slot device has an inline config");
        std::fs::write(&path, edited).unwrap();
        path
    };
    let board = board_of(&board_path);
    let payload = payloads(&dir, &board);
    let size = minimum(&board_path).div_ceil(1024 * 1024) * 1024 * 1024;
    let build = |path: &Path, image: &Path| {
        run(&[
            "boot-partition",
            "--layout-of",
            path.to_str().unwrap(),
            "--socs",
            &socs(),
            "--slot",
            "a",
            "--payload",
            payload.to_str().unwrap(),
            "--size",
            &size.to_string(),
            "--out",
            image.to_str().unwrap(),
        ])
    };

    let good = labelled("OS-BOOT");
    let image = dir.join("labelled.img");
    let (r, out) = build(&good, &image);
    let _ = std::fs::remove_file(&good);
    r.unwrap_or_else(|e| panic!("build: {e}"));
    assert!(out.contains("label \"OS-BOOT\""), "{out}");
    assert_labelled(&std::fs::read(&image).unwrap(), b"OS-BOOT    ", "OS-BOOT");

    for (bad, words) in [
        ("os-boot", "holds 'o'"),
        ("TWELVE-CHARS", "not 1 to 11 characters"),
        (" BOOT", "starts with a space"),
    ] {
        let path = labelled(bad);
        let image = dir.join(format!("bad-{}.img", bad.len()));
        let (r, _) = build(&path, &image);
        let _ = std::fs::remove_file(&path);
        let error = r.expect_err(bad);
        assert!(
            error.contains("system-slots") && error.contains("boot label") && error.contains(words),
            "{bad}: {error}"
        );
        assert!(!image.exists(), "{bad}: nothing is written");
    }
}

#[test]
fn the_image_of_a_board_is_byte_identical_for_the_same_inputs() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("identical");
    let payload = payloads(&dir, &board);
    let size = minimum(&board_path).div_ceil(1024 * 1024) * 1024 * 1024;
    let mut images = Vec::new();
    for name in ["one.img", "two.img"] {
        let image = dir.join(name);
        let (r, _) = run(&[
            "boot-partition",
            "--layout-of",
            board_path.to_str().unwrap(),
            "--socs",
            &socs(),
            "--slot",
            "a",
            "--payload",
            payload.to_str().unwrap(),
            "--size",
            &size.to_string(),
            "--out",
            image.to_str().unwrap(),
        ]);
        r.unwrap();
        images.push(std::fs::read(&image).unwrap());
    }
    assert!(
        images[0] == images[1],
        "the same inputs give the same bytes"
    );
}

#[test]
fn the_firmware_text_carries_the_gpio_lines_of_the_board_file_and_nothing_else() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("gpio");
    let payload = payloads(&dir, &board);
    let size = minimum(&board_path).div_ceil(1024 * 1024) * 1024 * 1024;
    let image = dir.join("boot.img");
    run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--slot",
        "a",
        "--payload",
        payload.to_str().unwrap(),
        "--size",
        &size.to_string(),
        "--out",
        image.to_str().unwrap(),
    ])
    .0
    .unwrap();
    let bytes = std::fs::read(&image).unwrap();
    let mut mem = lemnos_slot_store::bootimage::Mem(bytes);
    let config = lemnos_slot_store::bootfat::read_file(&mut mem, "config.txt", 64 * 1024).unwrap();
    let text = String::from_utf8(config).unwrap();
    // reference.toml holds gpio:pinctrl-rp1:45 high from power-on: one gpio line in the fragment.
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("gpio=")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].ends_with("=op,dh"), "{lines:?}");
}

#[test]
fn a_size_below_the_minimum_is_refused_with_the_minimum_printed() {
    let board_path = repo().join("testing/boards/reference.toml");
    let min = minimum(&board_path);
    let dir = scratch("below");
    let board = board_of(&board_path);
    let payload = payloads(&dir, &board);
    let image = dir.join("boot.img");
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--slot",
        "a",
        "--payload",
        payload.to_str().unwrap(),
        "--size",
        &(min - 512).to_string(),
        "--out",
        image.to_str().unwrap(),
    ]);
    let err = r.unwrap_err();
    assert!(
        err.contains("below the minimum") && err.contains(&min.to_string()),
        "{err}"
    );
    assert!(!image.exists(), "nothing is written");
}

#[test]
fn a_board_without_a_bay_size_is_refused_by_name() {
    let text = std::fs::read_to_string(repo().join("testing/boards/reference.toml")).unwrap();
    let dir = scratch("nobay");
    let cut = text.replace("bay_kernel_bytes = 11534336\n", "");
    let path = dir.join("board.toml");
    std::fs::write(&path, cut).unwrap();
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
    ]);
    let err = r.unwrap_err();
    assert!(err.contains("[boot] bay_kernel_bytes is not set"), "{err}");
}

#[test]
fn a_payload_directory_with_a_wrong_or_missing_role_is_refused_by_name() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("roles");
    let payload = payloads(&dir, &board);
    std::fs::write(payload.join("kernel8.img"), b"x").unwrap();
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
        "--payload",
        payload.to_str().unwrap(),
    ]);
    let err = r.unwrap_err();
    assert!(
        err.ends_with(
            "the payload directory holds \"kernel8.img\", which this board's boot partition does not store (it stores: kernel, initramfs, device-tree, cmdline, board-overlay): nothing was written"
        ),
        "{err}"
    );
    // The image build refuses the same way and writes no file.
    let out = dir.join("refused.img");
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--slot",
        "a1",
        "--payload",
        payload.to_str().unwrap(),
        "--size",
        "100000000",
        "--out",
        out.to_str().unwrap(),
    ]);
    assert!(
        r.unwrap_err()
            .contains("which this board's boot partition does not store")
    );
    assert!(!out.exists());
    std::fs::remove_file(payload.join("kernel8.img")).unwrap();
    std::fs::remove_file(payload.join("cmdline")).unwrap();
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
        "--payload",
        payload.to_str().unwrap(),
    ]);
    assert!(r.unwrap_err().contains("the cmdline payload is missing"));
}

#[test]
fn a_payload_bigger_than_its_bay_is_named_by_min_size_with_a_line_per_role() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("bigbay");
    let payload = payloads(&dir, &board);
    std::fs::write(
        payload.join("initramfs"),
        vec![1u8; board.boot.bay_initramfs_bytes.unwrap() as usize + 1],
    )
    .unwrap();
    let (r, out) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
        "--payload",
        payload.to_str().unwrap(),
    ]);
    let err = r.unwrap_err();
    assert!(err.contains("initramfs"), "{err}");
    // The minimum, then a line per role.
    assert_eq!(out.lines().count(), 6, "{out}");
    assert!(out.lines().next().unwrap().parse::<u64>().is_ok(), "{out}");
    assert!(out.lines().any(|l| l.starts_with("kernel ")), "{out}");
}

/// `--min-size --payload DIR` prints the minimum first, on one line of digits (the line `--min-size`
/// alone prints), then `role stored_bytes bay_bytes` for the five roles in order.
#[test]
fn min_size_with_a_payload_prints_the_minimum_then_a_line_per_role() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("minline");
    let payload = payloads(&dir, &board);
    let (r, out) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
        "--payload",
        payload.to_str().unwrap(),
    ]);
    r.unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 6, "{out}");
    assert_eq!(lines[0].parse::<u64>().unwrap(), minimum(&board_path));
    let roles: Vec<&str> = lines[1..]
        .iter()
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    assert_eq!(
        roles,
        [
            "kernel",
            "initramfs",
            "device-tree",
            "cmdline",
            "board-overlay"
        ]
    );
    for line in &lines[1..] {
        let parts: Vec<&str> = line.split(' ').collect();
        assert_eq!(parts.len(), 3, "{line}");
        assert!(parts[1].parse::<u64>().is_ok() && parts[2].parse::<u64>().is_ok());
    }
}

/// A U-Boot board without `uboot_env_size` is refused naming the file, the device and the key.
#[test]
fn a_uboot_board_without_its_environment_size_names_the_file_the_device_and_the_key() {
    let text = std::fs::read_to_string(repo().join("testing/boards/reference.toml")).unwrap();
    let dir = scratch("noenv");
    let path = dir.join("board.toml");
    std::fs::write(
        &path,
        text.replace("record = \"tryboot\"", "record = \"uboot\"")
            .replace(
                "firmware_files = [\"overlay_map.dtb\", \"hat_map.dtb\"]\n",
                "",
            ),
    )
    .unwrap();
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--min-size",
    ]);
    assert_eq!(
        r.unwrap_err(),
        format!(
            "{}: system-slots device \"slots\": uboot_env_size is needed for the \"uboot\" record (an integer)",
            path.display()
        )
    );
}

#[test]
fn a_flipped_byte_in_a_bay_is_named_by_verify_and_fails_it() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("flip");
    let payload = payloads(&dir, &board);
    let size = minimum(&board_path).div_ceil(1024 * 1024) * 1024 * 1024;
    let image = dir.join("boot.img");
    run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--slot",
        "a",
        "--payload",
        payload.to_str().unwrap(),
        "--size",
        &size.to_string(),
        "--out",
        image.to_str().unwrap(),
    ])
    .0
    .unwrap();
    let mut bytes = std::fs::read(&image).unwrap();
    let mut mem = lemnos_slot_store::bootimage::Mem(bytes.clone());
    let lba = lemnos_slot_store::bootfat::locate_path(
        &mut mem,
        "slots/bay0/kernel8.img",
        std::fs::metadata(payload.join("kernel")).unwrap().len(),
    )
    .unwrap()
    .first_lba;
    bytes[lba as usize * 512 + 100] ^= 0x40;
    let damaged = dir.join("damaged.img");
    std::fs::write(&damaged, &bytes).unwrap();
    let (r, out) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--verify",
        damaged.to_str().unwrap(),
    ]);
    assert!(r.is_err(), "{out}");
    assert!(
        out.lines()
            .any(|l| l.starts_with("BAD") && l.contains("kernel")),
        "{out}"
    );
}

#[test]
fn an_image_is_never_written_over_an_existing_file() {
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let dir = scratch("exists");
    let payload = payloads(&dir, &board);
    let image = dir.join("boot.img");
    std::fs::write(&image, b"someone else's file").unwrap();
    let size = minimum(&board_path).div_ceil(1024 * 1024) * 1024 * 1024;
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs(),
        "--slot",
        "a",
        "--payload",
        payload.to_str().unwrap(),
        "--size",
        &size.to_string(),
        "--out",
        image.to_str().unwrap(),
    ]);
    assert!(r.unwrap_err().contains("exists"));
    assert_eq!(std::fs::read(&image).unwrap(), b"someone else's file");
}

/// A `record = "uboot"` board builds an image that carries the environment locator slot-init finds
/// the environment through (`uboot-env.txt` at the root), and `--verify` holds it to its bytes.
#[test]
fn a_uboot_board_builds_an_image_with_its_environment_locator() {
    let dir = scratch("uboot-locator");
    let text = std::fs::read_to_string(repo().join("testing/boards/reference.toml")).unwrap();
    let keys = "record = \"uboot\", uboot_env_size = 8192";
    let board_path = dir.join("uboot.toml");
    std::fs::write(
        &board_path,
        text.replace("record = \"tryboot\"", keys).replace(
            "firmware_files = [\"overlay_map.dtb\", \"hat_map.dtb\"]\n",
            "",
        ),
    )
    .unwrap();
    let board = board_of(&board_path);
    let payload = payloads(&dir, &board);
    // The U-Boot form refuses a compressed kernel: an uncompressed one.
    let kernel = payload.join("kernel");
    let mut bytes = std::fs::read(&kernel).unwrap();
    bytes[0] = 0;
    bytes[1] = 0;
    std::fs::write(&kernel, bytes).unwrap();
    let size = minimum(&board_path).div_ceil(1024 * 1024) * 1024 * 1024;
    let image = dir.join("boot.img");
    let socs = socs();
    let (r, _) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs,
        "--slot",
        "a",
        "--payload",
        payload.to_str().unwrap(),
        "--size",
        &size.to_string(),
        "--out",
        image.to_str().unwrap(),
    ]);
    r.unwrap();
    let mut file = std::fs::File::open(&image).unwrap();
    let locator = lemnos_slot_store::bootcheck::fat_read(&mut file, "uboot-env.txt")
        .unwrap()
        .expect("uboot-env.txt is in the image");
    let parsed =
        lemnos_slot_store::uboot_env::Place::parse(std::str::from_utf8(&locator).unwrap()).unwrap();
    assert_eq!(
        parsed,
        lemnos_slot_store::uboot_env::Place::Gpt { size: 8192 }
    );
    let (r, report) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs,
        "--verify",
        image.to_str().unwrap(),
    ]);
    assert!(r.is_ok(), "{report}");
    assert!(
        report.contains("uboot-env.txt: holds its generated bytes"),
        "{report}"
    );
    assert!(report.lines().all(|l| l.starts_with("ok ")), "{report}");
}

#[test]
fn extra_file_places_eeprom_update_deterministically_verifies_and_refuses_collisions() {
    let dir = scratch("extra-file");
    let board_path = repo().join("testing/boards/reference.toml");
    let board = board_of(&board_path);
    let payload = payloads(&dir, &board);
    let socs = socs();

    let upd_src = dir.join("pieeprom-2025-12-08.bin");
    let sig_src = dir.join("pieeprom.sig");
    let upd_bytes = vec![0xA5u8; 8192 + 33];
    let sig_bytes =
        b"deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb\nts: 1765152000\n";
    std::fs::write(&upd_src, &upd_bytes).unwrap();
    std::fs::write(&sig_src, sig_bytes).unwrap();

    let spec_upd = format!("{}:pieeprom.upd", upd_src.display());
    let spec_sig = format!("{}:pieeprom.sig", sig_src.display());

    // --min-size accepts --extra-file.
    let (r, min_out) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs,
        "--min-size",
        "--extra-file",
        &spec_upd,
        "--extra-file",
        &spec_sig,
    ]);
    r.unwrap();
    let min_bytes: u64 = min_out.trim().parse().unwrap();
    let size = min_bytes.div_ceil(1024 * 1024) * 1024 * 1024;

    // Build two images with reversed --extra-file flag order: must be byte-for-byte identical.
    let img1 = dir.join("boot1.img");
    let img2 = dir.join("boot2.img");
    let build = |out: &std::path::Path, first: &str, second: &str| {
        run(&[
            "boot-partition",
            "--layout-of",
            board_path.to_str().unwrap(),
            "--socs",
            &socs,
            "--slot",
            "a1",
            "--payload",
            payload.to_str().unwrap(),
            "--extra-file",
            first,
            "--extra-file",
            second,
            "--size",
            &size.to_string(),
            "--out",
            out.to_str().unwrap(),
        ])
    };
    let (r1, out1) = build(&img1, &spec_upd, &spec_sig);
    assert!(r1.is_ok(), "{out1}");
    let (r2, out2) = build(&img2, &spec_sig, &spec_upd);
    assert!(r2.is_ok(), "{out2}");
    assert_eq!(
        std::fs::read(&img1).unwrap(),
        std::fs::read(&img2).unwrap(),
        "images with reversed --extra-file order must be identical"
    );

    // Extra files are readable from the built FAT16 volume with exact bytes.
    let mut f = std::fs::File::open(&img1).unwrap();
    assert_eq!(
        lemnos_slot_store::bootcheck::fat_read(&mut f, "pieeprom.upd")
            .unwrap()
            .as_deref(),
        Some(upd_bytes.as_slice())
    );
    assert_eq!(
        lemnos_slot_store::bootcheck::fat_read(&mut f, "pieeprom.sig")
            .unwrap()
            .as_deref(),
        Some(sig_bytes.as_slice())
    );

    // Standard --verify (without --extra-file) passes all Lemnos findings.
    let (rv, report) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs,
        "--verify",
        img1.to_str().unwrap(),
    ]);
    assert!(rv.is_ok(), "{report}");
    assert!(report.lines().all(|l| l.starts_with("ok ")), "{report}");

    // --verify with --extra-file verifies exact bytes of each extra file too.
    let (rv2, report2) = run(&[
        "boot-partition",
        "--layout-of",
        board_path.to_str().unwrap(),
        "--socs",
        &socs,
        "--verify",
        img1.to_str().unwrap(),
        "--extra-file",
        &spec_upd,
        "--extra-file",
        &spec_sig,
    ]);
    assert!(rv2.is_ok(), "{report2}");
    assert!(
        report2.contains("ok  pieeprom.upd: holds its extra file bytes")
            && report2.contains("ok  pieeprom.sig: holds its extra file bytes"),
        "{report2}"
    );

    // Colliding with an owned root file or slots/ is refused before writing the image.
    for owned in ["config.txt", "DEFAULT.TXT", "trial.rec", "slots/foo.bin"] {
        let bad_out = dir.join("should-not-exist.img");
        let bad_spec = format!("{}:{owned}", sig_src.display());
        let (rb, _) = run(&[
            "boot-partition",
            "--layout-of",
            board_path.to_str().unwrap(),
            "--socs",
            &socs,
            "--slot",
            "a1",
            "--payload",
            payload.to_str().unwrap(),
            "--extra-file",
            &bad_spec,
            "--size",
            &size.to_string(),
            "--out",
            bad_out.to_str().unwrap(),
        ]);
        let err = rb.unwrap_err();
        assert!(err.contains("collides with owned"), "{owned}: {err}");
        assert!(
            !bad_out.exists(),
            "refused build must not create output file"
        );
    }
}
