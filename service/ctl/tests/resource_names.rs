//! `lemnos-ctl validate` refuses a backend resource name the board's SoC map does not have, by
//! name, before any device is made. A board with no SoC has no map and is not checked here.

use std::sync::atomic::{AtomicU32, Ordering};

const RK3588_SOCS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../socs");

fn validate(text: &str) -> Result<(), String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = lemnos_scratch::Scratch::adopt(std::env::temp_dir().join(format!(
        "lemnos-ctl-resources-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("board.toml");
    std::fs::write(&path, text).unwrap();
    let mut out = Vec::new();
    let args = [
        "validate".to_string(),
        "--no-live".to_string(),
        "--socs".to_string(),
        RK3588_SOCS.to_string(),
        path.display().to_string(),
    ];
    lemnos_ctl::run(&args, &mut out).map_err(|error| {
        let prefix = format!("{}: ", path.display());
        error.strip_prefix(&prefix).unwrap_or(&error).to_string()
    })
}

fn board(soc: &str, bus: &str) -> String {
    board_with(soc, "", bus)
}

/// A board with `hardware` (whole `[[hardware]]` tables) and one device on `bus`.
fn board_with(soc: &str, hardware: &str, bus: &str) -> String {
    format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\nsoc = \"{soc}\"\n\
         [security]\nrecord = \"/nonexistent/lemnos-resources-test/record\"\n\
         {hardware}\
         [[devices]]\nid = \"imu\"\ndriver = \"bmi088\"\nbus = \"{bus}\"\n"
    )
}

fn i2c(name: &str, controller: &str) -> String {
    format!("[[hardware]]\nname = \"{name}\"\ncontroller = \"{controller}\"\npins = \"m0\"\n")
}

#[test]
fn validate_resource_names_refuses_an_i2c_bus_the_soc_lacks_by_name() {
    let reason = validate(&board("rk3588", "i2c-10")).unwrap_err();
    assert_eq!(
        reason,
        "device \"imu\": i2c-10: the rk3588 SoC has no I2C bus i2c-10 (it has: i2c0, i2c1, i2c2, i2c3)"
    );
}

#[test]
fn validate_resource_names_accepts_a_bus_the_soc_has() {
    validate(&board_with("rk3588", &i2c("i2c-0", "i2c0"), "i2c-0"))
        .expect("i2c-0 is on the RK3588");
}

#[test]
fn validate_hardware_refuses_a_controller_the_soc_lacks_by_name() {
    let reason = validate(&board_with("rk3588", &i2c("i2c-1", "i2c97"), "i2c-1")).unwrap_err();
    assert!(
        reason.starts_with("[[hardware]] controller \"i2c97\" is not in the rk3588 map; it has: "),
        "{reason}"
    );
    assert!(reason.contains("i2c1"), "{reason}");
}

#[test]
fn validate_hardware_refuses_a_device_bus_no_entry_declares() {
    // The entry was renamed; the device still names the old bus, which the SoC does have.
    let reason = validate(&board_with("rk3588", &i2c("i2c-97", "i2c1"), "i2c-1")).unwrap_err();
    assert!(
        reason.contains("i2c-1: no [[hardware]] entry is named \"i2c-1\""),
        "{reason}"
    );
    assert!(reason.contains("i2c-97"), "{reason}");
}

#[test]
fn validate_hardware_refuses_a_bus_the_board_never_declares() {
    let reason = validate(&board("rk3588", "i2c-0")).unwrap_err();
    assert!(
        reason.contains("i2c-0: no [[hardware]] entry is named \"i2c-0\""),
        "{reason}"
    );
}

#[test]
fn validate_resource_names_needs_the_soc_map_for_a_board_that_names_a_soc() {
    let text = board("no-such-soc", "i2c-0");
    let reason = validate(&text).unwrap_err();
    assert!(reason.contains("no-such-soc.toml"), "{reason}");
}

/// A board with no `soc`: its names are checked as forms only, never against a SoC map.
fn plain(bus: &str) -> String {
    format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [security]\nrecord = \"/nonexistent/lemnos-resources-test/record\"\n\
         [[devices]]\nid = \"imu\"\ndriver = \"bmi088\"\nbus = \"{bus}\"\n"
    )
}

#[test]
fn validate_resource_names_refuses_an_unknown_form_on_a_board_with_no_soc_by_name() {
    let reason = validate(&plain("bogus:thing")).unwrap_err();
    assert!(reason.contains("\"bogus:thing\""), "{reason}");
    assert!(
        reason.contains("i2c-N"),
        "the known forms are listed: {reason}"
    );
}

#[test]
fn validate_resource_names_refuses_a_misspelt_prefix_on_a_soc_board_by_name() {
    let reason = validate(&board("rk3588", "i2cc-0")).unwrap_err();
    assert!(reason.contains("\"i2cc-0\""), "{reason}");
}

#[test]
fn validate_resource_names_checks_i2c_of_against_the_soc_nodes() {
    let node = "/axi/pcie@1000120000/rp1/i2c@74000";
    validate(&board("bcm2712-rp1", &format!("i2c:of={node}"))).expect("the RP1 has that node");
    let reason = validate(&board("rk3588", &format!("i2c:of={node}"))).unwrap_err();
    assert!(
        reason.contains(&format!("no I2C bus at {node}")),
        "{reason}"
    );
}

#[test]
fn validate_resource_names_checks_i2c_of_as_a_form_when_there_is_no_soc() {
    validate(&plain("i2c:of=/axi/pcie@1000120000/rp1/i2c@74000")).expect("a form, well formed");
    let reason = validate(&plain("i2c:of=axi/i2c")).unwrap_err();
    assert!(reason.contains("i2c:of="), "{reason}");
}

#[test]
fn validate_resource_names_checks_pio_names_against_the_soc_having_a_pio_block() {
    validate(&board("bcm2712-rp1", "pio-i2c:sda=8,scl=7")).expect("the RP1 has a PIO block");
    let reason = validate(&board("rk3588", "pio-i2c:sda=8,scl=7")).unwrap_err();
    assert!(reason.contains("PIO"), "{reason}");
}

#[test]
fn validate_resource_names_checks_the_grammar_of_bind_only_forms_without_a_soc_map() {
    validate(&board("rk3588", "gpiochip0:17")).expect("a numbered line is a form");
    validate(&plain("pwmchip0:1")).expect("a numbered channel is a form");
    let reason = validate(&plain("gpiochip0:x")).unwrap_err();
    assert!(reason.contains("\"gpiochip0:x\""), "{reason}");
}

fn gadget_board(interfaces: &str) -> String {
    format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\nsoc = \"bcm2712-rp1\"\n\
         [security]\nrecord = \"/nonexistent/lemnos-resources-test/record\"\n\
         [[hardware]]\ncontroller = \"usb\"\nname = \"udc:1000480000.usb\"\nrole = \"peripheral\"\n\
         [[devices]]\nid = \"identity\"\ndriver = \"system-identity\"\n\
         [[devices]]\nid = \"gadget\"\ndriver = \"usb-gadget\"\n\
         uses = {{ function = \"udc:1000480000.usb\" }}\n\
         config = {{ identity = \"identity\", interfaces = {interfaces:?} }}\n"
    )
}

#[test]
fn validate_refuses_usb_gadget_composition_over_controller_endpoint_budget() {
    // Default composition (5 IN, 3 OUT) fits bcm2712-rp1 dwc2's 7 IN / 7 OUT budget.
    let fits = "function ffs\ninterface 0xff 0 0 link\nendpoint in bulk\nendpoint out bulk\n\
                function ncm derive\nfunction acm\n";
    validate(&gadget_board(fits)).expect("5 IN / 3 OUT fits inside 7 IN / 7 OUT");

    // 4 IN in FunctionFS + 2 IN (NCM) + 2 IN (ACM) = 8 IN > 7 IN budget -> refused by name.
    let over_in = "function ffs\ninterface 0xff 0 0 link\n\
                   endpoint in bulk\nendpoint in bulk\nendpoint in bulk\nendpoint in bulk\n\
                   endpoint out bulk\nfunction ncm derive\nfunction acm\n";
    let reason = validate(&gadget_board(over_in)).unwrap_err();
    assert!(reason.contains("\"gadget\""), "{reason}");
    assert!(reason.contains("8 IN endpoints"), "{reason}");
    assert!(reason.contains("budget of 7 IN endpoints"), "{reason}");

    // 6 OUT in FunctionFS + 1 OUT (NCM) + 1 OUT (ACM) = 8 OUT > 7 OUT budget -> refused by name.
    let over_out = "function ffs\ninterface 0xff 0 0 link\nendpoint in bulk\n\
                    endpoint out bulk\nendpoint out bulk\nendpoint out bulk\n\
                    endpoint out bulk\nendpoint out bulk\nendpoint out bulk\n\
                    function ncm derive\nfunction acm\n";
    let reason = validate(&gadget_board(over_out)).unwrap_err();
    assert!(reason.contains("\"gadget\""), "{reason}");
    assert!(reason.contains("8 OUT endpoints"), "{reason}");
    assert!(reason.contains("budget of 7 OUT endpoints"), "{reason}");
}
