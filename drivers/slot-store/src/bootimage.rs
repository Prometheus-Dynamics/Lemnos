//! The boot partition's image (layout version 6): the whole FAT16 volume a board boots from,
//! made by one function that the tests and `lemnos-ctl boot-partition` both call.
//!
//! The volume holds, at its root: the generated firmware text, the layout copy and the bay member
//! list (the caller's [`Parts::root`]), the pointers `default.txt`, `previous.txt` and `trial.txt`
//! (two sectors each, naming bay set 0), and the record files. Under `slots/` are the three bay
//! sets `bay0` to `bay2`: each a directory sized for its files' entries, with its record
//! (`bayinfo.rec`), its subdirectories, and its region, held whole by `reserve` until an install
//! ([`crate::bays`]). The first slot is installed into `bay0` by [`bays::install`] (the
//! installer's own code path), so the image's default is a committed set whose files sit at their
//! exact sizes.
//!
//! The U-Boot form (`Family::UbootBlock`) has no pointers and no records on the volume but
//! `reason.rec`: its default is the environment's, and each set's `extlinux/extlinux.conf` is
//! composed from the command line ([`extlinux_text`]). A compressed kernel is refused by name there.

use crate::bayfat::{self, Region};
use crate::bays::{self, Done, Form, INFO_BYTES, INFO_NAME, Info, Layout, POINTER_BYTES, SETS};
use crate::bootfat::{self, ReadAt};
use crate::fatimage::{self, Node};
use crate::firmware;
use crate::twocopy::{SECTOR, Sectors};

pub use crate::bays::{EXTLINUX, EXTLINUX_BYTES};

/// The pointers and records at the root of the Pi firmware's volume.
pub const POINTERS: [&str; 3] = ["default.txt", "previous.txt", "trial.txt"];
/// The bay set the first slot is installed into.
pub const FIRST_SET: u8 = 0;
/// The three record files at the root of the Pi firmware's volume, empty.
pub const RECORDS: [&str; 3] = ["trial.rec", "reason.rec", "episodes.rec"];
/// The restart count's baseline record at the boot partition's root (`twocopy::Kind::BASELINE`).
pub const BASELINE_FILE: &str = "count.rec";

/// The switch record a new image holds: one two-copy record, off, at generation 0.
fn switch_off_record() -> Vec<u8> {
    let mut out = Vec::with_capacity(2 * SECTOR);
    for (_, bytes) in
        crate::twocopy::precreate(&[(crate::twocopy::Kind::SECURITY, b"off")]).unwrap_or_default()
    {
        out.extend_from_slice(&bytes);
    }
    out
}

/// The two firmware families the image is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// Raspberry Pi firmware: pointers, records and the firmware's text at the volume's root.
    Tryboot,
    /// U-Boot on block storage: no pointers or records on the volume; `extlinux/extlinux.conf`
    /// in each set.
    UbootBlock,
}

impl Family {
    /// The bay form of the family.
    pub fn form(self) -> Form {
        match self {
            Family::Tryboot => Form::Firmware,
            Family::UbootBlock => Form::Uboot,
        }
    }
}

/// What the image is made of, apart from the payloads and the size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parts {
    /// The family.
    pub family: Family,
    /// The payload bays (its form is the family's).
    pub layout: Layout,
    /// The root files the caller generates: `(name, bytes)`, names without a directory. The bay
    /// member list ([`bays::FIRMWARE_LIST`]) is added by the builder.
    pub root: Vec<(&'static str, Vec<u8>)>,
}

/// An extra caller-supplied file placed on the boot partition outside Lemnos's owned files and
/// `slots/` bays (for example, `pieeprom.upd` and `pieeprom.sig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraFile {
    /// Destination path relative to the volume root (slash-separated, e.g. `"pieeprom.upd"`).
    pub dest: String,
    /// Raw file bytes.
    pub bytes: Vec<u8>,
}

/// One line of a verification: whether it holds, and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// True when the check holds.
    pub ok: bool,
    /// The line.
    pub text: String,
}

/// A whole image in memory, read and written one sector at a time.
pub struct Mem(pub Vec<u8>);

impl ReadAt for Mem {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let at = offset as usize;
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
}

impl Sectors for Mem {
    fn read(&mut self, lba: u64, buf: &mut crate::twocopy::Sector) -> std::io::Result<()> {
        let at = lba as usize * SECTOR;
        buf.copy_from_slice(&self.0[at..at + SECTOR]);
        Ok(())
    }

    fn write(&mut self, lba: u64, buf: &crate::twocopy::Sector) -> std::io::Result<()> {
        let at = lba as usize * SECTOR;
        self.0[at..at + SECTOR].copy_from_slice(buf);
        Ok(())
    }
}

/// The compression magics a kernel can start with. Any of them is refused on the U-Boot form.
const COMPRESSED: [(&str, &[u8]); 6] = [
    ("gzip", &[0x1F, 0x8B]),
    ("bzip2", b"BZh"),
    ("xz", &[0xFD, b'7', b'z', b'X', b'Z', 0x00]),
    ("lzma", &[0x5D, 0x00, 0x00]),
    ("lz4", &[0x02, 0x21, 0x4C, 0x18]),
    ("zstd", &[0x28, 0xB5, 0x2F, 0xFD]),
];

/// Refuses a kernel that is compressed, by name, for the U-Boot form. `booti` decompresses only
/// when `kernel_comp_addr_r` and `kernel_comp_size` are set beforehand, and the size is per slot.
pub fn refuse_compressed_kernel(kernel: &[u8]) -> Result<(), String> {
    for (name, magic) in COMPRESSED {
        if kernel.starts_with(magic) {
            return Err(format!(
                "the kernel is {name}-compressed: the U-Boot block form takes an uncompressed kernel in \
                 I5i8, because booti needs kernel_comp_addr_r and kernel_comp_size set per slot (requirements \
                 section 8.6, item 4); a gzip kernel is for the Pi firmware form only"
            ));
        }
    }
    Ok(())
}

/// The composed `extlinux.conf` of a U-Boot set, from its command line (one line; the trailing
/// newline is not part of the command line, the way the bundle hashes it).
pub fn extlinux_text(cmdline: &[u8]) -> Result<Vec<u8>, String> {
    let line = cmdline.strip_suffix(b"\n").unwrap_or(cmdline);
    if line.contains(&b'\n') || line.contains(&b'\r') {
        return Err("the command line has more than one line".into());
    }
    let mut out = "# Generated by lemnos-ctl boot-partition from the command line of this set. Do not edit.\n\
         DEFAULT lemnos\nTIMEOUT 0\nLABEL lemnos\n    KERNEL ../kernel8.img\n    INITRD ../initramfs.cpio\n    APPEND "
        .as_bytes()
        .to_vec();
    out.extend_from_slice(line);
    out.push(b'\n');
    if out.len() as u64 > EXTLINUX_BYTES {
        return Err(format!(
            "the composed extlinux.conf is {} bytes, more than its bay",
            out.len()
        ));
    }
    Ok(out)
}

/// The volume's tree for `parts`: the root files, and each set's directory with its record, its
/// subdirectories (empty) and its region.
pub(crate) fn tree(parts: &Parts) -> Vec<Node> {
    let mut root: Vec<Node> = parts
        .root
        .iter()
        .map(|(name, bytes)| Node::File {
            name,
            data: bytes.clone(),
        })
        .collect();
    root.push(Node::File {
        name: bays::FIRMWARE_LIST,
        data: bays::firmware_list_text(&parts.layout).into_bytes(),
    });
    if parts.family == Family::Tryboot {
        for name in POINTERS {
            root.push(Node::File {
                name,
                data: firmware::pointer_file(&bays::set_name(FIRST_SET))
                    .unwrap()
                    .to_vec(),
            });
        }
        for name in RECORDS {
            root.push(Node::File {
                name,
                data: vec![0; INFO_BYTES as usize],
            });
        }
        root.push(Node::File {
            name: BASELINE_FILE,
            data: vec![0; INFO_BYTES as usize],
        });
        root.push(Node::File {
            name: crate::security::BOOT_RECORD,
            data: switch_off_record(),
        });
    }
    if parts.family == Family::UbootBlock {
        root.push(Node::File {
            name: "reason.rec",
            data: vec![0; INFO_BYTES as usize],
        });
    }
    let entries = parts.layout.dir_entries();
    let caps = parts.layout.caps();
    let mut sets = Vec::new();
    for set in 0..SETS {
        let mut children = vec![Node::File {
            name: INFO_NAME,
            data: vec![0; INFO_BYTES as usize],
        }];
        for (dir, n) in entries.iter().skip(1) {
            children.push(Node::DirOf {
                name: leak(dir.clone()),
                entries: *n,
                children: Vec::new(),
            });
        }
        children.push(Node::Region {
            name: bayfat::RESERVE,
            caps: caps.clone(),
        });
        sets.push(Node::DirOf {
            name: ["bay0", "bay1", "bay2"][set as usize],
            entries: entries[0].1,
            children,
        });
    }
    root.push(Node::Dir {
        name: "slots",
        children: sets,
    });
    root
}

/// A name the volume's tree holds for the life of the build (the tree's names are `'static`).
fn leak(name: String) -> &'static str {
    Box::leak(name.into_boxed_str())
}

/// Directory entries one file or directory name occupies in FAT16 (short entry plus any LFN
/// entries).
fn fat_entry_slots(name: &str) -> usize {
    if fatimage::is_83(name) {
        1
    } else {
        1 + name.encode_utf16().count().div_ceil(13)
    }
}

/// Every top-level name Lemnos owns on the boot partition for `parts`: root files, pointers,
/// records, the firmware list, and the `slots` directory.
fn owned_root_names(parts: &Parts) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = parts.root.iter().map(|(name, _)| *name).collect();
    names.push(bays::FIRMWARE_LIST);
    if parts.family == Family::Tryboot {
        names.extend_from_slice(&POINTERS);
        names.extend_from_slice(&RECORDS);
        names.push(BASELINE_FILE);
        names.push(crate::security::BOOT_RECORD);
    }
    if parts.family == Family::UbootBlock {
        names.push("reason.rec");
    }
    names.push("slots");
    names
}

/// A validated tree of extra files/directories before converting into `fatimage::Node`.
enum ExtraNode<'a> {
    File {
        name: String,
        bytes: &'a [u8],
    },
    Dir {
        name: String,
        children: std::collections::BTreeMap<String, ExtraNode<'a>>,
    },
}

impl ExtraNode<'_> {
    fn name(&self) -> &str {
        match self {
            ExtraNode::File { name, .. } | ExtraNode::Dir { name, .. } => name,
        }
    }

    fn to_fat_node(&self) -> Node {
        match self {
            ExtraNode::File { name, bytes } => Node::File {
                name: leak(name.clone()),
                data: bytes.to_vec(),
            },
            ExtraNode::Dir { name, children } => {
                let mut entries = 2usize; // `.` and `..`
                let mut fat_children = Vec::with_capacity(children.len());
                for child in children.values() {
                    entries += fat_entry_slots(child.name());
                    fat_children.push(child.to_fat_node());
                }
                Node::DirOf {
                    name: leak(name.clone()),
                    entries,
                    children: fat_children,
                }
            }
        }
    }
}

/// Validates `extra` against `parts` and builds a deterministic directory tree (sorted
/// case-insensitively at every level). Refuses invalid paths, collisions with Lemnos-owned files
/// or `slots/`, duplicates, file-vs-directory conflicts, FAT 8.3 short-name collisions, and root
/// directory overflow.
fn build_extra_tree<'a>(
    parts: &Parts,
    extra: &'a [ExtraFile],
) -> Result<std::collections::BTreeMap<String, ExtraNode<'a>>, String> {
    let owned = owned_root_names(parts);
    let owned_lower: Vec<(&str, String, [u8; 11])> = owned
        .iter()
        .map(|&n| (n, n.to_ascii_lowercase(), fatimage::short_name(n)))
        .collect();
    let mut tree: std::collections::BTreeMap<String, ExtraNode<'a>> =
        std::collections::BTreeMap::new();

    for file in extra {
        let dest = file.dest.as_str();
        if dest.is_empty()
            || dest.starts_with('/')
            || dest.ends_with('/')
            || dest.contains('\\')
            || dest.contains(':')
        {
            return Err(format!(
                "extra file {dest:?} is not a relative boot-partition path"
            ));
        }
        let segments: Vec<&str> = dest.split('/').collect();
        for &seg in &segments {
            if !bays::valid_file_name(seg) {
                return Err(format!(
                    "extra file {dest:?} has an invalid path segment {seg:?} (letters, digits, '-', '_' and '.', at most 64 bytes, not starting with '.')"
                ));
            }
        }
        let top = segments[0];
        let top_lower = top.to_ascii_lowercase();
        let top_sfn = fatimage::short_name(top);
        for (owned_name, owned_key, owned_sfn) in &owned_lower {
            if *owned_key == top_lower {
                if *owned_name == "slots" {
                    return Err(format!(
                        "extra file {dest:?} collides with owned boot partition directory \"slots\""
                    ));
                }
                return Err(format!(
                    "extra file {dest:?} collides with owned boot partition file {owned_name:?}"
                ));
            }
            if *owned_sfn == top_sfn {
                return Err(format!(
                    "extra file {dest:?} has the same FAT 8.3 short name as owned boot partition entry {owned_name:?}"
                ));
            }
        }
        insert_extra(&mut tree, &segments, dest, &file.bytes)?;
    }

    // Check FAT 8.3 short-name uniqueness across siblings in every directory.
    check_sibling_sfns("", &tree)?;

    // Check total root directory entries (1 volume-label entry + owned + extra).
    let mut root_entries = 1usize; // volume label entry
    for &name in &owned {
        root_entries += fat_entry_slots(name);
    }
    for child in tree.values() {
        root_entries += fat_entry_slots(child.name());
    }
    if root_entries > fatimage::ROOT_ENTRIES as usize {
        return Err(format!(
            "extra files exceed the FAT16 root directory limit ({root_entries} entries, max {})",
            fatimage::ROOT_ENTRIES
        ));
    }

    Ok(tree)
}

fn insert_extra<'a>(
    dir: &mut std::collections::BTreeMap<String, ExtraNode<'a>>,
    segments: &[&str],
    full_dest: &str,
    bytes: &'a [u8],
) -> Result<(), String> {
    let seg = segments[0];
    let key = seg.to_ascii_lowercase();
    if segments.len() == 1 {
        if let Some(existing) = dir.get(&key) {
            return match existing {
                ExtraNode::File { .. } => Err(format!("extra file {full_dest:?} is listed twice")),
                ExtraNode::Dir { name, .. } => Err(format!(
                    "extra file {full_dest:?} conflicts with directory {name:?}"
                )),
            };
        }
        dir.insert(
            key,
            ExtraNode::File {
                name: seg.to_string(),
                bytes,
            },
        );
        return Ok(());
    }
    let entry = dir.entry(key).or_insert_with(|| ExtraNode::Dir {
        name: seg.to_string(),
        children: std::collections::BTreeMap::new(),
    });
    match entry {
        ExtraNode::Dir { children, .. } => insert_extra(children, &segments[1..], full_dest, bytes),
        ExtraNode::File { name, .. } => Err(format!(
            "extra file {full_dest:?} conflicts with file {name:?}"
        )),
    }
}

fn check_sibling_sfns(
    prefix: &str,
    dir: &std::collections::BTreeMap<String, ExtraNode<'_>>,
) -> Result<(), String> {
    let mut seen: Vec<([u8; 11], &str)> = Vec::with_capacity(dir.len());
    for node in dir.values() {
        let name = node.name();
        let sfn = fatimage::short_name(name);
        if let Some((_, prev)) = seen.iter().find(|(s, _)| *s == sfn) {
            let loc = if prefix.is_empty() {
                String::new()
            } else {
                format!(" in {prefix:?}")
            };
            return Err(format!(
                "extra files {prev:?} and {name:?}{loc} collide on the same FAT 8.3 short name"
            ));
        }
        seen.push((sfn, name));
        if let ExtraNode::Dir { children, .. } = node {
            let next = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            check_sibling_sfns(&next, children)?;
        }
    }
    Ok(())
}

/// Validates caller-supplied `extra` files against `parts` without building an image.
pub fn check_extra_files(parts: &Parts, extra: &[ExtraFile]) -> Result<(), String> {
    let _ = build_extra_tree(parts, extra)?;
    Ok(())
}

/// The volume's tree for `parts` plus validated caller-supplied `extra` files in deterministic
/// sorted order.
fn tree_with_extra(parts: &Parts, extra: &[ExtraFile]) -> Result<Vec<Node>, String> {
    let extra_tree = build_extra_tree(parts, extra)?;
    let mut root = tree(parts);
    for node in extra_tree.values() {
        root.push(node.to_fat_node());
    }
    Ok(root)
}

/// The smallest partition, in bytes, that holds `parts`' tree: the first size, in whole sectors,
/// whose FAT16 volume has the clusters the tree needs. The tree's sizes do not depend on the
/// payloads, so this is the same for every build of a board.
pub fn min_size(parts: &Parts) -> Result<u64, String> {
    min_size_with_extra(parts, &[])
}

/// [`min_size`], accounting for caller-supplied [`ExtraFile`] entries.
pub fn min_size_with_extra(parts: &Parts, extra: &[ExtraFile]) -> Result<u64, String> {
    let root = tree_with_extra(parts, extra)?;
    let mut total = 4096u64;
    loop {
        if let Some(spc) = fatimage::try_cluster_sectors(total) {
            let (_, clusters, _) = fatimage::geometry(total, spc);
            if fatimage::clusters_needed(&root, spc) <= clusters {
                return Ok(total * SECTOR as u64);
            }
        }
        total += 1;
        if total > 1 << 26 {
            return Err("no FAT16 volume holds this tree".into());
        }
    }
}

/// Builds the image of `size` bytes, with the first slot `slot` installed into bay set 0 from
/// `payloads` (in payload order, [`Layout::paths`]). Refused by name, with nothing built, when the
/// size is not whole sectors, is below [`min_size`], a payload is larger than its bay, the kernel is
/// compressed on the U-Boot form, or the composed image does not verify.
pub fn build(parts: &Parts, size: u64, slot: &str, payloads: &[&[u8]]) -> Result<Vec<u8>, String> {
    let label = fatimage::label(fatimage::DEFAULT_LABEL)?;
    build_labelled(parts, size, slot, payloads, &label)
}

/// [`build`], the volume labelled `label` ([`fatimage::label`]): the board's `[slots] boot_label`.
///
/// # Errors
///
/// As [`build`].
pub fn build_labelled(
    parts: &Parts,
    size: u64,
    slot: &str,
    payloads: &[&[u8]],
    label: &[u8; 11],
) -> Result<Vec<u8>, String> {
    build_labelled_with_extra(parts, size, slot, payloads, label, &[])
}

/// [`build_labelled`], placing caller-supplied [`ExtraFile`] entries on the volume outside Lemnos's
/// owned files and `slots/` bays, with deterministic placement and FAT timestamps.
pub fn build_labelled_with_extra(
    parts: &Parts,
    size: u64,
    slot: &str,
    payloads: &[&[u8]],
    label: &[u8; 11],
    extra: &[ExtraFile],
) -> Result<Vec<u8>, String> {
    if !size.is_multiple_of(SECTOR as u64) {
        return Err(format!(
            "--size {size} is not a whole number of {SECTOR}-byte sectors"
        ));
    }
    if parts.layout.form != parts.family.form() {
        return Err("the layout's form is not the family's".into());
    }
    let min = min_size_with_extra(parts, extra)?;
    if size < min {
        return Err(format!(
            "--size {size} is below the minimum of {min} bytes for this board's bays; \
             the minimum is printed by --min-size"
        ));
    }
    bays::check_install(&parts.layout, 0, slot, payloads).map_err(|e| e.to_string())?;
    if parts.family == Family::UbootBlock {
        refuse_compressed_kernel(payloads[0])?;
    }
    let root = tree_with_extra(parts, extra)?;
    let mut mem = Mem(fatimage::volume_labelled(
        &root,
        size / SECTOR as u64,
        label,
    ));
    bays::write_empty_records(&mut mem)?;
    bays::lay_out_empty_sets(&mut mem, &parts.layout)?;
    install_first(&mut mem, parts, slot, payloads)?;
    let installed = bays::set_of_slot(&mut mem, slot).map_err(|e| e.to_string())?;
    if installed != Some(FIRST_SET) {
        return Err(format!(
            "the first slot {slot} is in {installed:?}, not the bay the pointers name ({})",
            bays::set_name(FIRST_SET)
        ));
    }
    let findings = verify_with_extra(&mut mem, parts, extra);
    if let Some(bad) = findings.iter().find(|f| !f.ok) {
        return Err(format!("the built image does not verify: {}", bad.text));
    }
    Ok(mem.0)
}

/// The installer's code path for the first slot: [`bays::install`] for the Pi firmware form, and for
/// the U-Boot form the same commit, which has no pointers to move.
pub fn install_first<D: Sectors + ReadAt>(
    dev: &mut D,
    parts: &Parts,
    slot: &str,
    payloads: &[&[u8]],
) -> Result<(), String> {
    match parts.family {
        Family::Tryboot => match bays::install(dev, &parts.layout, FIRST_SET, slot, payloads) {
            Ok(Done::Installed) => Ok(()),
            Ok(Done::AlreadyInstalled) => {
                Err("the first install found the slot already there".into())
            }
            Err(e) => Err(e.to_string()),
        },
        Family::UbootBlock => {
            let info = bays::place_sets(dev)?[FIRST_SET as usize];
            bays::commit_set(dev, &parts.layout, FIRST_SET, info, slot, payloads)
                .map_err(|e| e.to_string())
        }
    }
}

/// The region a set's `reserve` and files must lie in, read from its record.
fn region_of<D: Sectors + ReadAt>(dev: &mut D, lba: u64) -> Result<Info, String> {
    bays::record_or_why(dev, lba)?.map_err(|why| {
        format!(
            "{why}: it names no region of layout version {}",
            bays::LAYOUT_VERSION
        )
    })
}

/// Whether the file at `path` (its chain) lies inside `region`; its size for the message.
fn inside<D: ReadAt>(dev: &mut D, path: &str, region: Region) -> Result<u64, String> {
    let size = bootfat::size_of_path(dev, path).map_err(|e| format!("{path}: {e}"))?;
    if size == 0 {
        return Ok(0);
    }
    let found = bootfat::locate_path(dev, path, size).map_err(|e| format!("{path}: {e}"))?;
    let v = bootfat::volume(dev).map_err(|e| e.to_string())?;
    let first = (found.first_lba - v.data_start) / v.spc + 2;
    let n = size.div_ceil(v.spc * SECTOR as u64);
    if first < region.start || first + n > region.start + region.clusters {
        return Err(format!(
            "{path}: clusters {first}..{} lie outside the set's region",
            first + n
        ));
    }
    Ok(size)
}

/// Verifies an image, or a dump of a real partition, read-only. Each finding is one line: each set's
/// record and region (aligned, on the volume, apart from the other sets'), its files and `reserve`
/// inside its region, each committed set's files against its record, the pointers, the records and
/// the firmware's root text.
pub fn verify<D: Sectors + ReadAt>(dev: &mut D, parts: &Parts) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut push = |ok: bool, text: String| out.push(Finding { ok, text });
    let sets = match bays::place_sets(dev) {
        Ok(s) => s,
        Err(e) => {
            push(false, format!("locator: {e}"));
            return out;
        }
    };
    push(true, format!("locator: {} set records placed", sets.len()));
    let v = match bootfat::volume(dev) {
        Ok(v) => v,
        Err(e) => {
            push(false, format!("volume: {e}"));
            return out;
        }
    };
    let mut regions: Vec<(usize, Region)> = Vec::new();
    for (set, lba) in sets.iter().enumerate() {
        let info = match region_of(dev, *lba) {
            Ok(i) => i,
            Err(e) => {
                push(false, format!("bay{set}: {e}"));
                continue;
            }
        };
        let r = info.region;
        if let Err(e) = r.check(&v) {
            push(false, format!("bay{set}: {e}"));
            continue;
        }
        if let Some((other, _)) = regions
            .iter()
            .find(|(_, o)| r.start < o.start + o.clusters && o.start < r.start + r.clusters)
        {
            push(false, format!("bay{set}: its region overlaps bay{other}'s"));
        }
        regions.push((set, r));
        let dir = bays::set_dir(set as u8);
        if info.slot.is_none() {
            // An empty set's region is its record's; what its directory holds is the next
            // install's to lay out (a cut install leaves it half written, and that is no fault).
            push(
                true,
                format!(
                    "bay{set}: region at cluster {}, {} clusters; empty (no committed record)",
                    r.start, r.clusters
                ),
            );
            continue;
        }
        let mut names: Vec<String> = parts.layout.names();
        names.push(bayfat::RESERVE.to_string());
        let mut placed = true;
        for n in &names {
            if let Err(e) = inside(dev, &format!("{dir}/{n}"), r) {
                push(false, format!("bay{set}: {e}"));
                placed = false;
            }
        }
        if placed {
            push(
                true,
                format!(
                    "bay{set}: region at cluster {}, {} clusters, holds its files and reserve",
                    r.start, r.clusters
                ),
            );
        }
        match bays::check_set(dev, &parts.layout, set as u8, &info) {
            Ok(slot) => push(
                true,
                format!(
                    "bay{set} ({slot}): its {} files match their record",
                    info.members.len()
                ),
            ),
            Err(e) => push(false, e),
        }
    }
    if parts.family == Family::Tryboot {
        for name in POINTERS {
            match bootfat::locate_path(dev, name, POINTER_BYTES) {
                Ok(f) => match bays::read_pointer(dev, f.first_lba) {
                    Ok(Some(set)) => push(true, format!("{name}: names bay{set}")),
                    Ok(None) => push(false, format!("{name}: holds no whole line")),
                    Err(e) => push(false, format!("{name}: {e}")),
                },
                Err(e) => push(false, format!("{name}: {e}")),
            }
        }
        for name in RECORDS {
            match bootfat::locate_path(dev, name, INFO_BYTES) {
                Ok(_) => push(true, format!("{name}: placed")),
                Err(e) => push(false, format!("{name}: {e}")),
            }
        }
    }
    if parts.family == Family::UbootBlock {
        match bootfat::locate_path(dev, "reason.rec", INFO_BYTES) {
            Ok(_) => push(true, "reason.rec: placed".to_string()),
            Err(e) => push(false, format!("reason.rec: {e}")),
        }
    }
    for (name, bytes) in &parts.root {
        out.push(exact(dev, name, bytes));
    }
    let list = bays::firmware_list_text(&parts.layout).into_bytes();
    out.push(exact(dev, bays::FIRMWARE_LIST, &list));
    out
}

/// [`verify`], plus exact-byte checks for each caller-supplied [`ExtraFile`] (in deterministic
/// sorted order).
pub fn verify_with_extra<D: Sectors + ReadAt>(
    dev: &mut D,
    parts: &Parts,
    extra: &[ExtraFile],
) -> Vec<Finding> {
    let mut out = verify(dev, parts);
    if extra.is_empty() {
        return out;
    }
    if let Err(e) = check_extra_files(parts, extra) {
        out.push(Finding { ok: false, text: e });
        return out;
    }
    let mut sorted: Vec<&ExtraFile> = extra.iter().collect();
    sorted.sort_by(|a, b| {
        a.dest
            .to_ascii_lowercase()
            .cmp(&b.dest.to_ascii_lowercase())
    });
    for file in sorted {
        out.push(exact_extra(dev, &file.dest, &file.bytes));
    }
    out
}

/// One finding for a caller-supplied extra file that must hold exactly `want`.
fn exact_extra<D: ReadAt>(dev: &mut D, path: &str, want: &[u8]) -> Finding {
    match bootfat::read_file(dev, path, want.len() as u64) {
        Ok(bytes) if bytes == want => Finding {
            ok: true,
            text: format!("{path}: holds its extra file bytes"),
        },
        Ok(_) => Finding {
            ok: false,
            text: format!("{path}: does not hold its extra file bytes"),
        },
        Err(e) => Finding {
            ok: false,
            text: format!("{path}: {e}"),
        },
    }
}

/// A committed bay set read back from the image: its slot, and its files by path, in written order.
/// Read only: the hashes are not checked here (that is [`verify`]'s job).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The bay set's number.
    pub set: usize,
    /// The slot the set's record names.
    pub slot: String,
    /// The files, in order: `(path, bytes)`.
    pub members: Vec<(String, Vec<u8>)>,
}

/// The committed bay sets of an image. A set with no committed slot is left out.
pub fn committed<D: Sectors + ReadAt>(
    dev: &mut D,
    parts: &Parts,
) -> Result<Vec<Committed>, String> {
    let sets = bays::place_sets(dev)?;
    let mut out = Vec::new();
    for (set, lba) in sets.iter().enumerate() {
        let Some(rec) = bays::read_info(dev, *lba).map_err(|e| format!("bay{set}: record: {e}"))?
        else {
            continue;
        };
        let Some(slot) = rec.slot.clone() else {
            continue;
        };
        let mut members = Vec::new();
        for (path, (len, _)) in parts.layout.names().into_iter().zip(&rec.members) {
            let at = format!("{}/{path}", bays::set_dir(set as u8));
            let bytes = bootfat::read_file(dev, &at, *len)
                .map_err(|e| format!("bay{set} ({slot}): {path}: {e}"))?;
            members.push((path, bytes));
        }
        out.push(Committed { set, slot, members });
    }
    Ok(out)
}

/// One finding for a file that must hold exactly `want`.
fn exact<D: Sectors + ReadAt>(dev: &mut D, path: &str, want: &[u8]) -> Finding {
    match bootfat::read_file(dev, path, want.len() as u64) {
        Ok(bytes) if bytes == want => Finding {
            ok: true,
            text: format!("{path}: holds its generated bytes"),
        },
        Ok(_) => Finding {
            ok: false,
            text: format!("{path}: does not hold its generated bytes"),
        },
        Err(e) => Finding {
            ok: false,
            text: format!("{path}: {e}"),
        },
    }
}

#[cfg(test)]
#[path = "bootimage_tests.rs"]
mod tests;
