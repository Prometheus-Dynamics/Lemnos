//! A value item must name a method its contract gives. One that names none is answered by nothing,
//! so the bind refuses the driver by name, as it refuses any other bad description. Lemnosd and
//! the other devices keep running.

mod test_options;

use std::sync::Arc;

use lemnos_core::{
    Config, ContractInfo, Description, Driver, Item, Manifest, MethodId, MethodInfo, Reply,
    Resources, Result, Shape, Status, Tag, Unit,
};
use lemnos_host::board::parse;
use lemnos_host::{DeviceState, Host, entry};
use lemnos_sim::SimBoard;

/// A driver that provides `probe/1` with one method (id 1, a float) and declares one value item
/// naming `method`, so the bind refuses it when `method` is not 1.
macro_rules! declaring {
    ($ty:ident, $name:literal, $method:expr) => {
        struct $ty;

        impl Driver for $ty {
            const MANIFEST: Manifest = Manifest {
                name: $name,
                needs: &[],
                provides: &[ContractInfo {
                    tag: Tag::new("probe/1"),
                    kind: "sensor",
                    methods: &[MethodInfo {
                        id: 1,
                        name: "read",
                        params: &[],
                        returns: Shape::F32,
                        has_out_buffer: false,
                        job: false,
                        stall_secs: 0,
                        reads: false,
                        reading: None,
                        added: false,
                        samples: false,
                    }],
                }],
            };

            fn bind(_: &mut Resources<'_>, _: &Config<'_>) -> Result<Self> {
                Ok(Self)
            }

            fn describe(&self, out: &mut Description) {
                out.add(Item::value("volts", $method).unit(Unit::Volt, 0));
            }

            fn dispatch(&mut self, _: MethodId, _: &[u8], _: &mut Reply<'_>) -> Status {
                Status::NOT_SUPPORTED
            }
        }
    };
}

declaring!(
    Answered,
    "answered",
    MethodId {
        contract: 0,
        method: 1
    }
);
declaring!(
    Unanswered,
    "unanswered",
    MethodId {
        contract: 0,
        method: 9
    }
);

fn bind_one(driver: &str, entry_of: &[lemnos_host::DriverEntry]) -> Host {
    let text = format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"a\"\ndriver = \"{driver}\"\n"
    );
    let sim = SimBoard::new();
    let clock = sim.clock();
    Host::start(
        &parse(&text).unwrap(),
        entry_of,
        Box::new(sim),
        Arc::new(clock),
        test_options::options(),
    )
    .unwrap()
}

fn reason_of(host: &Host) -> Option<String> {
    match host.device("a")?.state {
        DeviceState::Backoff { reason, .. } => Some(reason),
        _ => None,
    }
}

/// A value item whose method the contract gives binds.
#[test]
fn a_value_item_with_a_method_the_contract_gives_binds() {
    let host = bind_one("answered", &[entry::<Answered>()]);
    assert_eq!(reason_of(&host), None);
    assert_eq!(host.device("a").unwrap().state, DeviceState::Running);
}

/// A value item whose method no contract method answers is refused by name, with the contract
/// and method it names. Fails before the change: the bind was accepted, and the item could never
/// be read.
#[test]
fn a_value_item_no_method_answers_is_refused_by_name() {
    let host = bind_one("unanswered", &[entry::<Unanswered>()]);
    let reason = reason_of(&host).expect("the bind is refused");
    assert!(
        reason.contains("item volts: no method answers probe/1/9"),
        "{reason}"
    );
    assert_ne!(host.device("a").unwrap().state, DeviceState::Running);
}
