//! A bus transfer that does not complete: the call that made it answers `TIMED_OUT` within its
//! deadline, the device is reported failed, a neighbour on the same bus answers through a new lane
//! while the transfer is still stuck, and once the transfer ends (as a kernel transfer does, at
//! its adapter's timeout) the device is bound again and answers, all with no restart of the host.
//! Nothing here is real hardware.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_core::{
    Config, ConfigError, Health, I2c, Key, Kind, Lifecycle, MethodId, Result, Status, contract,
    driver, status_of,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::{I2c as _, Operation};
use lemnos_host::board::parse;
use lemnos_host::{DeviceState, Host, Options, entry};
use lemnos_sim::{Layout, SimBoard, SimClock};

const HEADER: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n";
const DEADLINE: Duration = Duration::from_millis(500);
const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

#[contract("example.register", version = 1)]
pub trait Register {
    /// Reads the chip's register 0.
    #[method(1)]
    fn read(&mut self) -> Result<u8>;
}

#[driver("register-reader", provides = [Register])]
pub struct Reader {
    #[needs]
    bus: I2c,
    address: u8,
}

impl Lifecycle for Reader {
    type Needs = ReaderNeeds;
    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[Key::required("address", Kind::Int)])
    }
    fn start(needs: ReaderNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            bus: needs.bus,
            address: cfg.int("address").unwrap_or(0) as u8,
        })
    }
}

impl Register for Reader {
    fn read(&mut self) -> Result<u8> {
        let mut byte = [0u8];
        self.bus
            .transaction(
                self.address,
                &mut [Operation::Write(&[0]), Operation::Read(&mut byte)],
            )
            .map_err(status_of)?;
        Ok(byte[0])
    }
}

fn board() -> (Arc<Host>, SimClock, SimBoard) {
    let sim = SimBoard::new();
    let bus = sim.add_i2c("i2c");
    bus.attach(0x20, Layout::Bytes).attach(0x21, Layout::Bytes);
    bus.set_bytes(0x20, 0, &[0x5a]);
    bus.set_bytes(0x21, 0, &[0xa5]);
    let text = format!(
        "{HEADER}\
         [[devices]]\nid = \"stuck\"\ndriver = \"register-reader\"\nbus = \"i2c\"\nconfig = {{ address = 0x20 }}\n\
         [[devices]]\nid = \"neighbour\"\ndriver = \"register-reader\"\nbus = \"i2c\"\nconfig = {{ address = 0x21 }}\n"
    );
    let clock = sim.clock();
    let host = Host::start(
        &parse(&text).unwrap(),
        &[entry::<Reader>()],
        Box::new(sim.clone()),
        Arc::new(clock.clone()),
        Options {
            call_deadline: DEADLINE,
            ..Options::default()
        },
    )
    .unwrap();
    (Arc::new(host), clock, sim)
}

fn read(host: &Host, id: &str) -> Result<u8> {
    let mut reply = [0u8; 8];
    let device = host.device(id).unwrap().index;
    let n = host.call(device, READ, &[], &mut reply)?;
    assert_eq!(n, 1);
    Ok(reply[0])
}

#[test]
fn a_transfer_that_never_completes_times_out_and_the_device_recovers_on_a_new_lane() {
    let (host, clock, sim) = board();
    assert_eq!(read(&host, "stuck"), Ok(0x5a));
    assert_eq!(read(&host, "neighbour"), Ok(0xa5));

    let stall = sim
        .faults("i2c")
        .unwrap()
        .stall_next(Some("transaction"), ErrorKind::Timeout);
    let started = Instant::now();
    assert_eq!(read(&host, "stuck"), Err(Status::TIMED_OUT));
    let took = started.elapsed();
    assert!(stall.entered(), "the call reached the bus");
    assert!(took >= DEADLINE, "answered at {took:?}");
    assert!(
        took < DEADLINE + DEADLINE / 8 + Duration::from_millis(400),
        "answered only after {took:?}"
    );

    // Reported failed, and refused at once while its driver is stuck.
    let stuck = host.device("stuck").unwrap();
    assert!(
        matches!(stuck.health, Health::Failed(_)),
        "{:?}",
        stuck.health
    );
    assert!(
        matches!(stuck.state, DeviceState::Backoff { .. }),
        "{:?}",
        stuck.state
    );
    assert_eq!(read(&host, "stuck"), Err(Status::NO_DEVICE));
    // The bus's lane was abandoned with the stuck thread: the neighbour answers on a new one.
    let started = Instant::now();
    assert_eq!(read(&host, "neighbour"), Ok(0xa5));
    assert!(started.elapsed() < DEADLINE, "{:?}", started.elapsed());

    // The transfer ends with the adapter's timeout; the device is bound again and answers.
    stall.release();
    let until = Instant::now() + Duration::from_secs(10);
    while host.device("stuck").unwrap().state != DeviceState::Running {
        assert!(
            Instant::now() < until,
            "{:?}",
            host.device("stuck").unwrap().state
        );
        std::thread::sleep(Duration::from_millis(20));
        clock.advance(Duration::from_secs(1));
        host.tick();
    }
    assert_eq!(read(&host, "stuck"), Ok(0x5a));
    assert_eq!(read(&host, "neighbour"), Ok(0xa5));
}
