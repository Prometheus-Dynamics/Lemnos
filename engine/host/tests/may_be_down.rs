//! A device need declared `may_be_down` binds whether or not its device runs: the route is handed
//! over at bind and answers NO_DEVICE until the device runs. The driver carries the absence itself,
//! so a down device degrades it at most, where a plain required need keeps it unbound and failed.

mod test_options;

use std::sync::Arc;

use lemnos_core::{Config, Dev, Health, Lifecycle, MethodId, Result, Status, contract, driver};
use lemnos_host::board::parse;
use lemnos_host::{DeviceState, Host, entry};
use lemnos_sim::SimBoard;

#[contract("test.source", version = 1)]
pub trait Source {
    #[method(1)]
    fn read(&mut self) -> Result<u32>;
}

#[driver("source", provides = [Source])]
pub struct Sourced {
    reads: u32,
}

impl Lifecycle for Sourced {
    type Needs = SourcedNeeds;

    fn start(_: SourcedNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self { reads: 0 })
    }
}

impl Source for Sourced {
    fn read(&mut self) -> Result<u32> {
        self.reads += 1;
        Ok(7)
    }
}

/// Reads its source through, and answers what the source answered.
#[driver("down-ok", provides = [Source])]
pub struct DownOk {
    #[needs(may_be_down)]
    source: Dev<dyn Source>,
}

impl Lifecycle for DownOk {
    type Needs = DownOkNeeds;

    fn start(needs: DownOkNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {
            source: needs.source,
        })
    }
}

impl Source for DownOk {
    fn read(&mut self) -> Result<u32> {
        self.source.read()
    }
}

/// The same with a plain required need.
#[driver("down-not-ok", provides = [Source])]
pub struct DownNotOk {
    #[needs]
    source: Dev<dyn Source>,
}

impl Lifecycle for DownNotOk {
    type Needs = DownNotOkNeeds;

    fn start(needs: DownNotOkNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {
            source: needs.source,
        })
    }
}

impl Source for DownNotOk {
    fn read(&mut self) -> Result<u32> {
        self.source.read()
    }
}

fn host() -> Host {
    let text = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
                [[devices]]\nid = \"src\"\ndriver = \"source\"\ndisabled = true\n\
                [[devices]]\nid = \"ok\"\ndriver = \"down-ok\"\nuses = { source = \"src\" }\n\
                [[devices]]\nid = \"plain\"\ndriver = \"down-not-ok\"\nuses = { source = \"src\" }\n";
    let sim = SimBoard::new();
    let clock = sim.clock();
    Host::start(
        &parse(text).unwrap(),
        &[entry::<Sourced>(), entry::<DownOk>(), entry::<DownNotOk>()],
        Box::new(sim),
        Arc::new(clock),
        test_options::options(),
    )
    .unwrap()
}

fn read(host: &Host, id: &str) -> Result<u32> {
    let device = host.device(id).unwrap().index;
    let mut reply = [0; 4];
    let method = MethodId {
        contract: 0,
        method: 1,
    };
    host.call(device, method, &[], &mut reply)
        .map(|_| u32::from_le_bytes(reply))
}

#[test]
fn a_may_be_down_need_binds_while_its_device_is_off_and_degrades_at_most() {
    let host = host();
    // The source is off: the plain need keeps its driver unbound and failed; the may_be_down need
    // binds, and its calls answer NO_DEVICE.
    let plain = host.device("plain").unwrap();
    assert!(
        matches!(plain.state, DeviceState::Backoff { .. }),
        "{:?}",
        plain.state
    );
    assert!(
        matches!(plain.health, Health::Failed(_)),
        "{:?}",
        plain.health
    );
    let ok = host.device("ok").unwrap();
    assert_eq!(ok.state, DeviceState::Running);
    assert!(matches!(ok.health, Health::Degraded(_)), "{:?}", ok.health);
    assert_eq!(read(&host, "ok"), Err(Status::NO_DEVICE));

    // The source on: the same route now reaches it, and nothing is degraded.
    host.on("src").unwrap();
    host.tick();
    assert_eq!(read(&host, "ok"), Ok(7));
    assert_eq!(host.device("ok").unwrap().health, Health::Ok);

    // The source off again: still bound, degraded, NO_DEVICE; the plain one fails.
    host.off("src").unwrap();
    let ok = host.device("ok").unwrap();
    assert_eq!(ok.state, DeviceState::Running);
    assert!(matches!(ok.health, Health::Degraded(_)), "{:?}", ok.health);
    assert_eq!(read(&host, "ok"), Err(Status::NO_DEVICE));
    assert!(matches!(
        host.device("plain").unwrap().health,
        Health::Failed(_)
    ));
}
