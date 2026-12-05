//! A board with no operating system writes its description itself, with
//! `lemnos_core::describe::write_text` (`lemnos_host_static::Table::write_description` calls it).
//! lemnosd sends a device's description on the wire and the bridge renders it with
//! `description::render`. The two texts must be the same, byte for byte, for every built-in
//! driver, running or not, so a reader cannot tell which kind of board answered.

use lemnos_core::describe::{self, Header};
use lemnos_core::{Description, Item, Manifest, MethodId, Reading, Unit};
use lemnos_orion::description::{parse, render};
use lemnos_wire::refusal::Refusal;
use lemnos_wire::{Identity, decode_description, encode_description};

/// The text lemnosd's bridge answers: the wire's encoding, decoded, rendered.
fn bridge_text(manifest: &Manifest, header: &Header<'_>, running: Option<&Description>) -> String {
    let empty = Description::new();
    let identity = Identity {
        label: header.label,
        bus: header.bus,
        state: header.state.expect("the wire always carries a state"),
        reason: header.reason,
        not_live: running.is_none(),
        jobs: "",
        streams: "",
        refusal: Refusal::from_code(header.refusal),
        stream_layouts: "",
        driven_by: "",
    };
    let mut buf = vec![0; 1 << 20];
    let n = encode_description(manifest, running.unwrap_or(&empty), &identity, &mut buf).unwrap();
    let decoded = decode_description(&buf[..n]).unwrap();
    render(&decoded, header.generation, header.lease_seconds).unwrap()
}

/// The text a board with no operating system writes.
fn board_text(manifest: &Manifest, header: &Header<'_>, running: Option<&Description>) -> String {
    let mut text = String::new();
    let written = describe::write_text(&mut text, header, manifest, running).unwrap();
    assert_eq!(written, text.len());
    text
}

fn same(manifest: &Manifest, header: &Header<'_>, running: Option<&Description>) {
    let board = board_text(manifest, header, running);
    let bridge = bridge_text(manifest, header, running);
    assert_eq!(board, bridge, "{}", manifest.name);
    parse(&board).unwrap_or_else(|e| panic!("{}: {e}", manifest.name));
}

/// An item for each method of each contract, up to the most a device describes, with every
/// field a record carries set on some of them and the reading left to the method or the shape on
/// others.
fn items_for(manifest: &Manifest) -> Description {
    let mut description = Description::new();
    description.set_address(0x68);
    description.set_location("/sys/bus/i2c \"0\" \\ spi°");
    let mut n = 0;
    for (contract, info) in manifest.provides.iter().enumerate() {
        for method in info.methods {
            let at = MethodId {
                contract: contract as u8,
                method: method.id,
            };
            let item = match n % 5 {
                0 => Item::value(method.name, at)
                    .unit(Unit::DegreeCelsius, -2)
                    .range(-4000, 12500)
                    .step(1)
                    .warn_above(9000),
                1 => Item::control(method.name, at)
                    .dimensionless()
                    .range(0, 100)
                    .warn_below(5),
                2 => Item::value(method.name, at)
                    .unit(Unit::Volt, 0)
                    .real_range(-0.5, 12.25)
                    .real_step(0.001)
                    .real_warn_below(10.8)
                    .real_warn_above(f64::NAN),
                3 => Item::value(method.name, at)
                    .unit(Unit::MetrePerSecondSquared, 0)
                    .reading(Reading::ThreeAxes)
                    .group("acceleration")
                    .field("x"),
                _ => Item::action(method.name, at).field("none"),
            };
            description.add(item);
            n += 1;
        }
    }
    description
}

#[test]
fn every_built_in_driver_reads_the_same_from_a_board_as_from_lemnosd() {
    let drivers = lemnosd::builtin::drivers();
    assert!(drivers.len() > 20, "{} drivers", drivers.len());
    let mut items = 0;
    for entry in &drivers {
        let manifest = entry.manifest();
        // Switched off, retrying, and running with items.
        same(
            manifest,
            &Header {
                generation: Some(7),
                lease_seconds: None,
                label: "zone",
                bus: "",
                state: Some(2),
                reason: "manual",
                refusal: 0,
            },
            None,
        );
        same(
            manifest,
            &Header {
                generation: None,
                lease_seconds: Some(30),
                label: "n-a733-di",
                bus: "i2c0",
                state: Some(1),
                reason: "bind failed: not found",
                refusal: 1,
            },
            None,
        );
        let running = items_for(manifest);
        items += running.items().count();
        same(
            manifest,
            &Header {
                generation: Some(u64::MAX),
                lease_seconds: Some(0),
                label: "sensor\t\"one\"",
                bus: "i2c0",
                state: Some(0),
                reason: "",
                refusal: 0,
            },
            Some(&running),
        );
    }
    assert!(items > 100, "{items} items described");
}

#[test]
fn a_text_the_format_cannot_hold_is_refused_by_both() {
    let drivers = lemnosd::builtin::drivers();
    let manifest = drivers[0].manifest();
    let header = Header {
        generation: None,
        lease_seconds: None,
        label: "bell\u{7}",
        bus: "",
        state: Some(0),
        reason: "",
        refusal: 0,
    };
    let mut text = String::new();
    let refused = describe::write_text(&mut text, &header, manifest, None).unwrap_err();
    assert_eq!(refused, describe::Refused::Control('\u{7}'));
    let mut buf = vec![0; 1 << 20];
    let identity = Identity {
        label: header.label,
        bus: "",
        state: 0,
        reason: "",
        not_live: true,
        jobs: "",
        streams: "",
        refusal: Refusal::NONE,
        stream_layouts: "",
        driven_by: "",
    };
    let n = encode_description(manifest, &Description::new(), &identity, &mut buf).unwrap();
    let decoded = decode_description(&buf[..n]).unwrap();
    assert_eq!(
        render(&decoded, None, None).unwrap_err(),
        refused.to_string()
    );
}
