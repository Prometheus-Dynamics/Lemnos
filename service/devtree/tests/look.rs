//! A controller's `look` table in an SoC map: the registers the daemon reads, read only, for the
//! record of a stall. The shipped map's list parses and keeps out what must never be read; each rule
//! of the check refuses a table that breaks it.

use lemnos_devtree::{LOOK_MAX, SocMap};

const RP1: &str = include_str!("../../../socs/bcm2712-rp1.toml");

/// The shipped map's `[controllers.usb.look]`, with `from` replaced by `to`: the check's answer.
fn with(from: &str, to: &str) -> Result<SocMap, String> {
    assert_eq!(RP1.matches(from).count(), 1, "{from:?} is in the map once");
    SocMap::parse(&RP1.replace(from, to))
}

#[test]
fn the_shipped_device_controller_look_reads_neither_the_popping_fifo_nor_the_host_window() {
    let map = SocMap::parse(RP1).unwrap();
    let usb = &map.controllers["usb"];
    let look = usb.look.as_ref().expect("the usb controller has a look");
    assert_eq!(usb.sysfs.as_deref(), Some("1000480000.usb"));
    assert!(look.registers.len() <= LOOK_MAX);
    assert_eq!(look.registers.len(), 99);
    for (name, offset) in &look.registers {
        assert_ne!(*offset, 0x020, "{name}: GRXSTSP pops the receive FIFO");
        assert!(
            !(0x400..0x800).contains(offset),
            "{name}: {offset:#x} is in the host-mode window"
        );
    }
    assert_eq!(look.offset("DSTS"), Some(0x808));
    assert_eq!(look.twice, ["DSTS"]);
    assert_eq!(look.guard.as_deref(), Some("PCGCTL"));
    assert_eq!(look.offset("PCGCTL"), Some(0xe00));
    assert_eq!(look.guard_mask, Some(0x3));
}

#[test]
fn a_look_that_breaks_a_rule_is_refused() {
    for (from, to, says) in [
        (
            "[\"GRXFSIZ\", 0x024]",
            "[\"GRXFSIZ\", 0x026]",
            "not a multiple of 4",
        ),
        (
            "[\"DCTL\", 0x804]",
            "[\"DCFG\", 0x804]",
            "register DCFG twice",
        ),
        ("[\"DCTL\", 0x804]", "[\"D CTL\", 0x804]", "letters, digits"),
        ("twice = [\"DSTS\"]", "twice = [\"DSTSX\"]", "no DSTSX"),
        (
            "guard = \"PCGCTL\"",
            "guard = \"PCGCTLX\"",
            "not one of its registers",
        ),
        ("guard_mask = 0x3", "guard_mask = 0", "nonzero"),
        ("guard_mask = 0x3\n", "", "together, or neither"),
        ("guard = \"PCGCTL\"\n", "", "together, or neither"),
    ] {
        let error = with(from, to).unwrap_err();
        assert!(error.contains(says), "{from} -> {to}: {error}");
        assert!(error.contains("controller \"usb\""), "{error}");
    }
}

#[test]
fn a_look_lists_1_to_128_registers() {
    let many: String = (0..=LOOK_MAX)
        .map(|i| format!("[\"R{i}\", {}], ", i * 4))
        .collect();
    let start = RP1.find("registers = [\n").unwrap();
    let end = start + RP1[start..].find("\n]\n").unwrap() + 3;
    let table = &RP1[start..end];
    let error = with(table, &format!("registers = [{many}]\n")).unwrap_err();
    assert!(error.contains("1 to 128"), "{error}");
    let error = with(table, "registers = []\n").unwrap_err();
    assert!(error.contains("1 to 128"), "{error}");
}

#[test]
fn a_look_needs_the_platform_device_it_reads() {
    let map = RP1.replace(
        "kind = \"block\"\npath = \"/axi/pisp_be@880000\"\nsysfs = \"1000880000.pisp_be\"\n",
        "kind = \"block\"\npath = \"/axi/pisp_be@880000\"\n",
    );
    let map = map.replace(
        "reason = \"the PiSP back end, the ISP's processing block; the module drives it\"\n",
        "reason = \"the PiSP back end, the ISP's processing block; the module drives it\"\n\
         [controllers.pisp-be.look]\nregisters = [[\"VERSION\", 0]]\nreason = \"a test\"\n",
    );
    let error = SocMap::parse(&map).unwrap_err();
    assert!(error.contains("`look` needs `sysfs`"), "{error}");
}
