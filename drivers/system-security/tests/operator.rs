//! `set_on_with_operator`: the person is enrolled first, then the precheck for on, then the switch.
//! Each refusal says which step stopped it. The Orion side is a stand-in that says what Orion says:
//! no to on while nobody but root could get in, yes once an operator is enrolled.

use std::sync::Arc;

use lemnos_contract_security_precondition::SecurityPrecondition;
use lemnos_contract_system_operator::Operator;
use lemnos_core::{
    CallerId, Config, ConfigError, Encode, Key, Kind, Lifecycle, MethodId, Result, Status, Writer,
    driver,
};
use lemnos_driver_system_security::SystemSecurity;
use lemnos_host::board::parse;
use lemnos_host::{Host, entry};

const NOBODY: &str = "missing: orion: nobody but root could get in once it is on\n";
const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// Orion as the switch sees it: its precheck says no to on until an operator is enrolled. With
/// `enroll` set, the enrolment answers that text instead.
#[driver("orion-stand-in", provides = [SecurityPrecondition, Operator])]
pub struct OrionStandIn {
    enrolled: bool,
    enroll: Option<String>,
}

impl Lifecycle for OrionStandIn {
    type Needs = OrionStandInNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[Key::optional("enroll", Kind::Str)])
    }

    fn start(_: OrionStandInNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            enrolled: false,
            enroll: cfg.str("enroll").map(str::to_string),
        })
    }
}

fn put(text: &str, into: &mut [u8]) -> Result<usize> {
    into.get_mut(..text.len())
        .ok_or(Status::BUFFER_TOO_SMALL)?
        .copy_from_slice(text.as_bytes());
    Ok(text.len())
}

impl SecurityPrecondition for OrionStandIn {
    fn precondition(&mut self, on: bool, into: &mut [u8]) -> Result<usize> {
        if on && !self.enrolled {
            return put(NOBODY, into);
        }
        Ok(0)
    }

    fn apply(&mut self, _on: bool) -> Result<()> {
        Ok(())
    }
}

impl Operator for OrionStandIn {
    fn enroll_everything(&mut self, _key: &[u8], name: &str, into: &mut [u8]) -> Result<usize> {
        if let Some(text) = &self.enroll {
            return put(text, into);
        }
        self.enrolled = true;
        put(
            &format!("operator {name} sha256:00112233445566778899aabbccddeeff enrolled everything"),
            into,
        )
    }
}

/// Slots that are fine with any change, or busy with an install (`busy = true`).
#[driver("slots-stand-in", provides = [SecurityPrecondition])]
pub struct SlotsStandIn {
    busy: bool,
}

impl Lifecycle for SlotsStandIn {
    type Needs = SlotsStandInNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[Key::optional("busy", Kind::Bool)])
    }

    fn start(_: SlotsStandInNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            busy: cfg.bool("busy").unwrap_or(false),
        })
    }
}

impl SecurityPrecondition for SlotsStandIn {
    fn precondition(&mut self, _on: bool, into: &mut [u8]) -> Result<usize> {
        if self.busy {
            return put("busy: an install is running\n", into);
        }
        Ok(0)
    }

    fn apply(&mut self, _on: bool) -> Result<()> {
        Ok(())
    }
}

/// A board with Orion, its stand-in bound as `orion` and as `operator` (unless `operator` is
/// false), and `orion_config` and `slots_config` as those devices' config lines.
fn start(dir: &std::path::Path, operator: bool, orion_config: &str, slots_config: &str) -> Host {
    let uses = if operator {
        "uses = { slots = \"slots\", orion = \"orion\", operator = \"orion\" }"
    } else {
        "uses = { slots = \"slots\", orion = \"orion\" }"
    };
    let text = format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [security]\nrecord = \"{}\"\norion = true\n\
         [[devices]]\nid = \"slots\"\ndriver = \"slots-stand-in\"\n{slots_config}\n\
         [[devices]]\nid = \"orion\"\ndriver = \"orion-stand-in\"\n{orion_config}\n\
         [[devices]]\nid = \"security\"\ndriver = \"system-security\"\n{uses}\n",
        dir.join("security.rec").display()
    );
    let sim = lemnos_sim::SimBoard::new();
    let clock = sim.clock();
    Host::start(
        &parse(&text).unwrap(),
        &[
            entry::<OrionStandIn>(),
            entry::<SlotsStandIn>(),
            entry::<SystemSecurity>(),
        ],
        Box::new(sim),
        Arc::new(clock),
        lemnos_test_options::options(),
    )
    .unwrap()
}

fn call(host: &Host, method: u16, args: impl FnOnce(&mut Writer<'_>)) -> Result<String> {
    let index = host.device("security").unwrap().index;
    let mut buffer = [0u8; 256];
    let len = {
        let mut w = Writer::new(&mut buffer);
        args(&mut w);
        1024u32.encode(&mut w).unwrap();
        w.len()
    };
    let mut reply = [0u8; 1024];
    let n = host.call(
        index,
        MethodId {
            contract: 0,
            method,
        },
        &buffer[..len],
        &mut reply,
    )?;
    Ok(String::from_utf8(reply[..n].to_vec()).unwrap())
}

/// Method 5, and the refusal's words when it is refused.
fn set_on_with_operator(
    host: &Host,
    key: &str,
    name: &str,
) -> std::result::Result<String, (Status, String)> {
    call(host, 5, |w| {
        key.encode(w).unwrap();
        name.encode(w).unwrap();
    })
    .map_err(|status| {
        let index = host.device("security").unwrap().index;
        let words = host
            .take_refusal(index, CallerId::LOCAL)
            .unwrap_or_default();
        (status, words)
    })
}

fn switch_line(host: &Host) -> String {
    let state = call(host, 1, |_| {}).unwrap();
    state.lines().next().unwrap_or_default().to_string()
}

fn dir(name: &str) -> lemnos_scratch::Scratch {
    let dir = lemnos_scratch::Scratch::adopt(
        std::env::temp_dir().join(format!("lemnos-sec-op-{name}-{}", std::process::id())),
    );
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The operator is enrolled before the precheck asks Orion, so Orion's "nobody but root" is
/// answered, and the switch turns on.
#[test]
fn the_operator_is_enrolled_first_and_the_switch_turns_on() {
    let dir = dir("on");
    let host = start(&dir, true, "", "");
    let answer = set_on_with_operator(&host, KEY, "pc").unwrap();
    assert_eq!(
        answer,
        "security on\noperator pc sha256:00112233445566778899aabbccddeeff enrolled everything\n"
    );
    assert_eq!(switch_line(&host), "switch on");
}

/// An enrolment Orion refuses changes nothing: the switch is not asked.
#[test]
fn an_enrolment_orion_refuses_changes_nothing() {
    let dir = dir("denied");
    let host = start(
        &dir,
        true,
        "config = { enroll = \"refused: orion: denied: not root\" }",
        "",
    );
    let (status, words) = set_on_with_operator(&host, KEY, "pc").unwrap_err();
    assert_eq!(status, Status::NOT_PERMITTED);
    assert_eq!(words, "enroll: orion: denied: not root; nothing changed");
    assert_eq!(switch_line(&host), "switch off");
}

/// An answer that is not "enrolled with everything" is not the way in the switch needs.
#[test]
fn an_operator_left_pending_is_not_a_way_in() {
    let dir = dir("pending");
    let host = start(
        &dir,
        true,
        "config = { enroll = \"operator pc sha256:00 pending nothing\" }",
        "",
    );
    let (_, words) = set_on_with_operator(&host, KEY, "pc").unwrap_err();
    assert!(
        words.starts_with("enroll: not enrolled with everything"),
        "{words}"
    );
    assert_eq!(switch_line(&host), "switch off");
}

/// A precheck that stops the change names its lines, and says the operator stays enrolled.
#[test]
fn a_precheck_refusal_says_the_operator_stays_enrolled() {
    let dir = dir("busy");
    let host = start(&dir, true, "", "config = { busy = true }");
    let (status, words) = set_on_with_operator(&host, KEY, "pc").unwrap_err();
    assert_eq!(status, Status::BUSY, "{words}");
    assert!(words.starts_with("precheck: "), "{words}");
    assert!(words.contains("busy: an install is running"), "{words}");
    assert!(words.ends_with("; the operator stays enrolled"), "{words}");
    assert_eq!(switch_line(&host), "switch off");
}

/// A board with no `operator` device can't let anyone in: refused before anything is asked.
#[test]
fn no_operator_device_is_refused_by_name() {
    let dir = dir("none");
    let host = start(&dir, false, "", "");
    let (status, words) = set_on_with_operator(&host, KEY, "pc").unwrap_err();
    assert_eq!(status, Status::NOT_SUPPORTED);
    assert!(
        words.starts_with("enroll: no operator device is bound"),
        "{words}"
    );
}

/// With the switch on already, nobody is enrolled.
#[test]
fn a_switch_that_is_on_already_enrols_nobody() {
    let dir = dir("twice");
    let host = start(&dir, true, "", "");
    set_on_with_operator(&host, KEY, "pc").unwrap();
    let (_, words) = set_on_with_operator(&host, KEY, "pc").unwrap_err();
    assert_eq!(words, "switch: it is on already; nothing was enrolled");
}

/// A key or a name that is not one is refused before anything is asked.
#[test]
fn a_key_or_a_name_that_is_not_one_is_refused_and_nothing_changes() {
    let dir = dir("args");
    let host = start(&dir, true, "", "");
    let (status, words) = set_on_with_operator(&host, "abc", "pc").unwrap_err();
    assert_eq!(status, Status::INVALID_ARGUMENT);
    assert_eq!(
        words,
        "enroll: the public key is not 64 hex digits; nothing changed"
    );
    let (_, words) = set_on_with_operator(&host, KEY, "a name of 21 bytes...").unwrap_err();
    assert_eq!(
        words,
        "enroll: the name must be 1 to 20 bytes; nothing changed"
    );
    assert_eq!(switch_line(&host), "switch off");
}
