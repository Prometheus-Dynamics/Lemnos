//! The out-buffer methods the simulated board hosts, called through the bridge's `.call` action
//! against a real Orion core and real lemnosd, each reply checked for its content. The devices:
//! the fake accelerometer and gyroscope, the identity and slots drivers, a raw bus on the simulated
//! I2C, SPI and UART, a USB gadget on a mock function with a data stream, and an indicator on a
//! WS2812 strip on a second simulated SPI. The methods none of these can host are named in the
//! bridge's docs as covered by the text path only.
#![allow(clippy::print_stderr)]

use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use lemnos_contract_indicator::STATES;
use lemnos_driver_indicator::Indicator;
use lemnos_driver_raw_bus::RawBus;
use lemnos_driver_system_identity::Identity;
use lemnos_driver_system_slots::SystemSlots;
use lemnos_driver_usb_gadget::UsbGadget;
use lemnos_driver_ws2812::Ws2812;
use lemnos_fake_devices::{FakeAccelerometer, FakeGyroscope};
use lemnos_host::board::parse;
use lemnos_host::entry;
use lemnos_orion::config::Config;
use lemnos_orion::{Shared, calls, publish, source};
use lemnos_sim::{Layout, SimBoard};
use lemnosd::{Config as LemnosdConfig, Service};
use orion::actions::{ActionCall, Finished, Outcome, Target};
use orion::provider::{Found, ResourceState};
use orion::topics::{FieldId, Next, Subscriber};
use orion::types::Error as Refusal;
use orion::{Address, ClientError, Orion};
use orion_node_app::{Node, NodeSettings};
use orion_stubs::Board;
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(20);
/// lemnosd's NO_DEVICE status: the device is not running. The bridge answers a run it refuses with it as
/// `Rejected`, with this as the code (`ending_of_status`).
const NO_DEVICE_CODE: u32 = 19;
/// How long a power-on's changes must stay quiet, and the device must hold its state, before the
/// test reads the generation: longer than a missed bind's first retry (one second).
const SETTLE: Duration = Duration::from_millis(2500);

/// A fresh directory for one test. Unix socket paths are short, so the name is short.
/// A scratch directory under TMPDIR, removed when the test ends, whether it passed or panicked.
struct Scratch(std::path::PathBuf);

impl std::ops::Deref for Scratch {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(_test: &str) -> Scratch {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test directory");
    Scratch(dir)
}

/// Orion node logic in a thread of its own, until dropped.
struct Logic {
    kill: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Logic {
    fn start(dir: &Path) -> Self {
        let mut source = orion_config::Source::parse("", []).expect("no settings");
        let mut settings = NodeSettings::from_source(&mut source).expect("defaults");
        settings.config.socket = lemnos_socket_dir::socket(dir, "orion.sock").unwrap();
        settings.config.state_dir = dir.join("state");
        settings.files_dir = dir.join("files");
        settings.audit = None;
        settings.config.node_name = "board".parse().expect("name");
        let (kill, killed) = oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let mut node = Node::load(settings).expect("node logic starts");
                tokio::select! {
                    () = node.run(std::future::pending()) => {}
                    _ = killed => {}
                }
            });
        });
        Self {
            kill: Some(kill),
            thread: Some(thread),
        }
    }
}

impl Drop for Logic {
    fn drop(&mut self) {
        if let (Some(kill), Some(thread)) = (self.kill.take(), self.thread.take()) {
            let _ = kill.send(());
            let _ = thread.join();
        }
    }
}

/// The service: its three threads.
struct Bridge {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

fn start_bridge(lemnosd: &Path, orion: &Path, node: Option<&str>) -> Bridge {
    let shared = Arc::new(Shared::new().expect("shared"));
    let config = Config {
        lemnosd_socket: lemnosd.to_path_buf(),
        period: lemnos_orion::config::PERIOD,
        samples_period: source::SAMPLES_PERIOD,
        orion: Address::Local(orion.to_path_buf()),
        node_id: node.map(str::to_owned),
        run_as: None,
        files: Vec::new(),
        links: Vec::new(),
        streams: Vec::new(),
        lease: Some(lemnos_orion::config::LEASE),
        stall: lemnos_orion::files::IDLE,
    };
    let (jobs, queue) = mpsc::channel();
    let threads = vec![
        {
            let (socket, shared) = (lemnosd.to_path_buf(), Arc::clone(&shared));
            std::thread::spawn(move || {
                source::run(
                    &socket,
                    &shared,
                    lemnos_orion::config::PERIOD,
                    source::SAMPLES_PERIOD,
                )
            })
        },
        {
            let (socket, shared) = (lemnosd.to_path_buf(), Arc::clone(&shared));
            std::thread::spawn(move || {
                calls::run(&socket, &queue, &shared, Some(lemnos_orion::config::LEASE))
            })
        },
        {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || publish::run(&config, &shared, &jobs))
        },
    ];
    Bridge { shared, threads }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.shared.stop();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Polls `check` until it returns `Some`, or panics.
fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn dashboard(orion: &Path) -> Orion {
    wait_for("a dashboard session", || {
        Orion::connect_once(
            &Address::Local(orion.to_path_buf()),
            "dashboard",
            orion::Options::default(),
        )
        .ok()
    })
}

fn resource(dashboard: &Orion, name: &str) -> Option<Found> {
    dashboard
        .resources(name)
        .ok()?
        .into_iter()
        .find(|found| found.name == name)
}

/// A run of an action, asked again while the comm core does not run it yet. After a comm core
/// restart Orion lists a resource with its actions before it takes the actions back, so until the
/// bridge has said them all a run is refused as not found. Asked again for at most [`WAIT`].
// ORION-R2: Orion restores actions before records at R2, so this retry is removed and every caller
// uses `run`. The bridge no longer waits on Orion's restore order: after a comm core restart it
// opens a new session that registers each device's actions before its resource, so a resource is
// never listed without them (`a_comm_core_restart_gets_every_device_and_value_again` checks this
// with `run`, not this helper).
fn run_once_said(dashboard: &Orion, action: &str, resource: &str, args: &str) -> Finished {
    let deadline = Instant::now() + WAIT;
    loop {
        let mut run = match dashboard.run(&ActionCall {
            name: action,
            target: Target::Resource(resource.parse().expect("name")),
            args: args.as_bytes(),
            deadline_ms: 0,
            detached: false,
        }) {
            Ok(run) => run,
            // No reply in time under load: asked again within the same bound.
            Err(orion::Error::Client(ClientError::Io(error)))
                if error.kind() == std::io::ErrorKind::TimedOut && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(e) => panic!("run {action}: {e:?}"),
        };
        match run.finish(WAIT) {
            Err(ClientError::Refused {
                error: Refusal::NotFound,
                ..
            }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            // No reply in time under load: asked again within the same bound.
            Err(ClientError::Io(error))
                if error.kind() == std::io::ErrorKind::TimedOut && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            // The device is not running (-19): it was refused before the call ran, so it is asked
            // again once it runs, within the same bound. A bind that misses its deadline under
            // load leaves it retrying for a moment.
            Ok(done)
                if done.outcome == Outcome::Rejected
                    && done.code == NO_DEVICE_CODE
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => {
                return other
                    .unwrap_or_else(|error| panic!("{action} {args:?} on {resource}: {error:?}"));
            }
        }
    }
}

const CPUINFO: &str = "Serial\t\t: 0000000000ABCDEF\n";
const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WAIT_NAMES: [&str; 8] = [
    "imu", "gyro", "identity", "slots", "bus", "gadget", "strip", "lights",
];

fn manifest(slot: &str, product: &str, version: &str) -> String {
    format!(
        "{{\"schema\":3,\"id\":\"{slot}\",\"product\":\"{product}\",\"version\":\"{version}\",\"board\":\"walk\",\
         \"image\":{{\"size\":4096,\"sha256\":\"{HASH}\"}},\
         \"verity\":{{\"root_hash\":\"{HASH}\",\"salt\":\"{HASH}\",\"data_blocks\":1,\"hash_offset\":4096}},\
         \"boot\":{{\"files\":{{\"cmdline.txt\":\"{HASH}\"}}}}}}"
    )
}

/// The image of slot `id` under `dir`, 4096 bytes as its manifest says.
fn image(dir: &Path, id: &str) {
    let file =
        std::fs::File::create(dir.join("data/slots").join(format!("{id}.erofs"))).expect("image");
    file.set_len(4096).expect("image size");
}

/// The board: the fakes, the identity and slots drivers on their files, a raw bus, a USB gadget,
/// and an indicator on a strip.
fn board_text(dir: &Path) -> String {
    format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"walk\"\n\
         [[devices]]\nid = \"imu\"\ndriver = \"fake-accelerometer\"\nconfig = {{ x = 0.0, y = 0.0, z = 9.81 }}\n\
         [[devices]]\nid = \"gyro\"\ndriver = \"fake-gyroscope\"\nconfig = {{ x = 0.0, y = 0.0, z = 0.0 }}\n\
         [[devices]]\nid = \"identity\"\ndriver = \"system-identity\"\n\
         config = {{ serial = \"cpuinfo\", serial_path = \"{cpuinfo}\", name = \"Alpha\", revision = \"r2\", data = \"{data}\" }}\n\
         [[devices]]\nid = \"slots\"\ndriver = \"system-slots\"\n\
         config = {{ data = \"{data}\", boot = \"{boot}\", record = \"file\", partuuid = \"abcd-02\", boot_sources = [\"rpi-boot-mode-1=/soc/mmc@7e202000\"], boot_args = \"os\", reserve_mb = 0, running = \"\" }}\n\
         [[devices]]\nid = \"bus\"\ndriver = \"raw-bus\"\nuses = {{ i2c = \"i2c\", spi = \"spi\", uart = \"uart\" }}\n\
         config = {{ writes = true, allow_i2c = 80 }}\n\
         [[devices]]\nid = \"gadget\"\ndriver = \"usb-gadget\"\nuses = {{ function = \"usb\", data = \"data\" }}\n\
         config = {{ vendor = 4617, product = 1, serial = \"S0\", interfaces = \"interface 0xff 0 0 pipe\\nendpoint in bulk\\nendpoint out bulk\\nendpoint in interrupt 16 10\\n\" }}\n\
         [[devices]]\nid = \"strip\"\ndriver = \"ws2812\"\nbus = \"strip-spi\"\nconfig = {{ count = 4 }}\n\
         [[devices]]\nid = \"lights\"\ndriver = \"indicator\"\nuses = {{ pixels = \"strip\" }}\n",
        cpuinfo = dir.join("cpuinfo").display(),
        data = dir.join("data").display(),
        boot = dir.join("boot").display(),
    )
}

/// The walk board, started: lemnosd on it, the bridge, and Orion's dashboard once every device
/// is a resource. `sim` is the simulated board lemnosd runs on, kept by the caller to change it.
struct Walk {
    _board: Board,
    _logic: Logic,
    _service: Service,
    _bridge: Bridge,
    dashboard: Orion,
}

fn start_walk(dir: &Path, sim: SimBoard) -> Walk {
    let lemnosd = lemnos_socket_dir::socket(dir, "lemnosd.sock").unwrap();
    let board = Board::start_for_node(dir);
    let logic = Logic::start(dir);
    let service = Service::start(LemnosdConfig {
        socket: lemnosd.clone(),
        name: "t".to_string(),
        board: parse(&board_text(dir)).expect("board"),
        drivers: vec![
            entry::<FakeAccelerometer>(),
            entry::<FakeGyroscope>(),
            entry::<Identity>(),
            entry::<SystemSlots>(),
            entry::<RawBus>(),
            entry::<UsbGadget>(),
            entry::<Ws2812>(),
            entry::<Indicator>(),
        ],
        backend: Box::new(sim),
        options: lemnos_test_options::options(),
    })
    .expect("lemnosd");
    let bridge = start_bridge(&lemnosd, board.socket(), None);
    let dashboard = dashboard(board.socket());
    // Each device is listed. A device whose bind misses its deadline under load is still retrying
    // for a moment, and a call to it is asked again by `run_once_said` until it runs.
    for device in WAIT_NAMES {
        wait_for(device, || resource(&dashboard, &format!("lemnos.{device}")));
    }
    Walk {
        _board: board,
        _logic: logic,
        _service: service,
        _bridge: bridge,
        dashboard,
    }
}

/// The text of a run that succeeded.
fn said(finished: Finished) -> String {
    assert_eq!(finished.outcome, Outcome::Succeeded, "{finished:?}");
    String::from_utf8(finished.output).expect("text")
}

/// A run that was refused: no output, and the detail names it.
fn refused(finished: Finished) -> String {
    assert_ne!(finished.outcome, Outcome::Succeeded, "{finished:?}");
    assert!(
        finished.output.is_empty(),
        "a refusal carries no output: {finished:?}"
    );
    finished.detail
}

#[test]
fn the_out_buffer_methods_the_simulator_hosts_answer_through_the_bridge() {
    let dir = dir("walk");
    std::fs::write(dir.join("cpuinfo"), CPUINFO).expect("cpuinfo");
    std::fs::create_dir_all(dir.join("data/slots")).expect("slots");
    std::fs::create_dir_all(dir.join("data/board/slots")).expect("marker");
    std::fs::create_dir_all(dir.join("boot/slots")).expect("boot slots");
    std::fs::write(
        dir.join("data/slots/os-2.json"),
        manifest("os-2", "an-os", "2.0"),
    )
    .expect("manifest");
    image(&dir, "os-2");
    std::fs::write(dir.join("data/board/slots/booted"), "os-2\n").expect("booted");

    let sim = SimBoard::new();
    let i2c = sim.add_i2c("i2c");
    i2c.attach(0x50, Layout::Bytes);
    i2c.set_bytes(0x50, 0x10, &[0xaa, 0xbb]);
    let spi = sim.add_spi("spi");
    spi.respond(&[0xef, 0x40, 0x18]);
    sim.add_spi("strip-spi");
    let uart = sim.add_uart("uart");
    uart.receive(b"OK\r\nmore");
    sim.add_usb_function("usb");
    sim.add_stream("data", 8);

    let walk = start_walk(&dir, sim);
    let dashboard = &walk.dashboard;
    let call = |device: &str, words: &str| {
        run_once_said(
            dashboard,
            &format!("lemnos.{device}.call"),
            &format!("lemnos.{device}"),
            words,
        )
    };

    // system-identity: the three facts and the list of them.
    assert_eq!(said(call("identity", "serial")), "0000000000abcdef");
    assert_eq!(said(call("identity", "family")), "walk");
    assert_eq!(said(call("identity", "model")), "Alpha r2");
    let facts = said(call("identity", "facts"));
    for line in ["serial=0000000000abcdef", "family=walk", "model=Alpha r2"] {
        assert!(facts.contains(line), "{facts}");
    }

    // system-slots: the list, with the slot on disk.
    let list = said(call("slots", "list"));
    assert!(list.starts_with("{\"slot_active\":"), "{list}");
    assert!(list.contains("\"id\":\"os-2\""), "{list}");

    // raw-bus: an I2C read of two bytes from register 0x10 of 0x50, an SPI read of three bytes
    // after a command, and a UART read of four bytes.
    assert_eq!(said(call("bus", "i2c_transfer 80 10 2")), "aabb");
    assert_eq!(said(call("bus", "spi_transfer 9f000000 4")), "ef401800");
    // The UART's bytes are bytes (`#[out(bytes)]`): hex, even when they happen to be text.
    assert_eq!(said(call("bus", "uart_read 4 10")), "4f4b0d0a");

    // usb-function: the data stream's name. control_out has no request pending, so it is refused.
    assert_eq!(said(call("gadget", "data_stream")), "data");
    // No request is pending, so the call is INVALID_ARGUMENT (-22).
    let refusal = refused(call("gadget", "control_out"));
    assert!(refusal.contains("(-22)"), "{refusal}");

    // accelerometer and gyroscope: the fakes have no FIFO, so read_batch is NOT_SUPPORTED.
    for device in ["imu", "gyro"] {
        let refusal = refused(call(device, "read_batch"));
        assert!(refusal.contains("(-95)"), "{refusal}");
        assert!(refusal.contains("read_batch"), "{refusal}");
    }

    // indicator: its states, as the contract lists them.
    assert_eq!(said(call("lights", "states")), STATES.join(","));

    // Live LED ring state readback over Orion `lemnos.lights.values`:
    // fields in describe() order:
    // 0: locating (Bool), 1: layer (Text), 2: state (Text), 3: pattern (Text),
    // 4: brightness (Float), 5: progress (Float), 6: progress.present (Bool),
    // 7: pixel_count (Float), 8: frame (Bytes), 9: live (Bool).
    let mut sub = dashboard
        .subscribe("lemnos.lights.values")
        .expect("subscribe to lemnos.lights.values");
    let wait_text = |sub: &mut Subscriber, field: u16, want: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(bytes) = latest(sub, field)
                && bytes == want.as_bytes()
            {
                return;
            }
        }
        panic!(
            "lemnos.lights.values field {field} did not become {want:?} (last: {:?})",
            latest(sub, field).map(|b| String::from_utf8_lossy(&b).into_owned())
        );
    };
    let wait_bytes = |sub: &mut Subscriber, field: u16, check: &dyn Fn(&[u8]) -> bool| -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(bytes) = latest(sub, field)
                && check(&bytes)
            {
                return bytes;
            }
        }
        panic!(
            "lemnos.lights.values field {field} did not satisfy predicate (last: {:?})",
            latest(sub, field)
        );
    };
    wait_text(&mut sub, 1, "idle");
    wait_text(&mut sub, 2, "idle");
    wait_text(&mut sub, 3, "off");
    let _ = wait_bytes(&mut sub, 7, &|b| {
        b.len() == 8 && f64::from_le_bytes(b.try_into().unwrap()) == 4.0
    });
    let _ = wait_bytes(&mut sub, 8, &|b| b == [0u8; 16]);

    // Switch to a named state with progress: live values update immediately.
    let _ = said(call("lights", "indicator/1:set writing 500"));
    wait_text(&mut sub, 1, "state");
    wait_text(&mut sub, 2, "writing");
    let _ = wait_bytes(&mut sub, 5, &|b| {
        b.len() == 8 && f64::from_le_bytes(b.try_into().unwrap()) == 500.0
    });
    let _ = wait_bytes(&mut sub, 6, &|b| b == [1u8]);
    let frame = wait_bytes(&mut sub, 8, &|b| b.len() == 16 && b.iter().any(|&x| x != 0));
    assert_eq!(frame.len(), 16, "4 RGBW LEDs");

    // Locate override: locating=true, layer="locate", and a fresh reconnecting subscriber sees it.
    let _ = said(call("lights", "locate 10"));
    wait_text(&mut sub, 1, "locate");
    let _ = wait_bytes(&mut sub, 0, &|b| b == [1u8]);
    drop(sub);

    // Simulate a UI reload / reconnect: a brand-new subscriber syncs immediately to live state.
    let mut sub2 = dashboard
        .subscribe("lemnos.lights.values")
        .expect("re-subscribe to lemnos.lights.values");
    wait_text(&mut sub2, 1, "locate");
    wait_text(&mut sub2, 2, "writing");
    let _ = wait_bytes(&mut sub2, 0, &|b| b == [1u8]);
    let _ = said(call("lights", "locate 0"));
    wait_text(&mut sub2, 1, "state");
    let _ = wait_bytes(&mut sub2, 0, &|b| b == [0u8]);
}

/// The payload of a topic's newest sample of `field`, if it has one.
fn latest(subscriber: &mut Subscriber, field: u16) -> Option<Vec<u8>> {
    let _ = subscriber.wait(Duration::from_millis(50));
    subscriber
        .latest(FieldId(field))
        .map(|sample| sample.payload.to_vec())
}

/// A generation counter's latest value, once the topic has one.
fn generation(subscriber: &mut Subscriber) -> Option<i64> {
    let bytes = latest(subscriber, 0)?;
    Some(i64::from_le_bytes(bytes.try_into().ok()?))
}

/// The generations the description topic has carried since the last read, in order. Each sample is
/// one change the bridge published. A sample lost before the test read it fails the test: the count
/// would not be exact.
fn published(subscriber: &mut Subscriber) -> Vec<i64> {
    let mut said = Vec::new();
    loop {
        match subscriber.next() {
            Next::Sample(sample) => {
                let bytes: [u8; 8] = sample
                    .payload
                    .try_into()
                    .expect("a generation is eight bytes");
                said.push(i64::from_le_bytes(bytes));
            }
            Next::Empty => return said,
            Next::Skipped(lost) => {
                panic!("{lost} samples of the description were lost before the test read them")
            }
        }
    }
}

/// The description generation of the fake accelerometer moves once for each change the bridge
/// publishes, and holds still while nothing changes. The changes are counted, not assumed: a power-on
/// whose bind misses its deadline is retried, and the retry is a change of its own (`retrying`, then
/// `running`), so one power-on can publish two. The generation must move by exactly the number of
/// samples published, each one step on from the last, and the device must be in the state the
/// power-on asked for once the changes have settled.
#[test]
fn a_description_generation_moves_once_per_change_and_holds_while_nothing_changes() {
    let dir = dir("generation");
    std::fs::write(dir.join("cpuinfo"), CPUINFO).expect("cpuinfo");
    std::fs::create_dir_all(dir.join("data/slots")).expect("slots");
    std::fs::create_dir_all(dir.join("data/board/slots")).expect("marker");
    std::fs::create_dir_all(dir.join("boot/slots")).expect("boot slots");
    let walk = start_walk(&dir, SimBoard::new());
    let dashboard = &walk.dashboard;
    let mut described = dashboard
        .subscribe("lemnos.imu.description")
        .expect("subscribe");
    let mut set = dashboard.subscribe("lemnos.devices").expect("subscribe");
    let first = wait_for("the description generation", || generation(&mut described));
    // The baseline is taken once the device is running, so the set has settled: a device that
    // comes up after its first listing changes its own slot, not the set (mirror.rs).
    let devices = wait_for("the device-set generation, with the device running", || {
        let running = resource(dashboard, "lemnos.imu").map(|found| found.state)
            == Some(ResourceState::Ready);
        if running { generation(&mut set) } else { None }
    });
    assert_eq!(first, 1, "a device's first generation");
    // What the topic has carried so far is the first generation, which is said; from here every
    // sample is a change after it.
    let _ = published(&mut described);

    // Steady: nothing changes, so nothing is published and nothing moves.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        published(&mut described),
        Vec::<i64>::new(),
        "published while steady"
    );
    assert_eq!(
        generation(&mut described),
        Some(first),
        "moved while steady"
    );
    assert_eq!(
        generation(&mut set),
        Some(devices),
        "the device set moved while steady"
    );

    let mut current = first;
    for (word, state) in [
        ("off", ResourceState::Pending),
        ("on", ResourceState::Ready),
    ] {
        let done = run_once_said(dashboard, "lemnos.imu.power", "lemnos.imu", word);
        assert_eq!(done.outcome, Outcome::Succeeded, "{done:?}");
        // Settled: no sample for SETTLE, and the resource in the state the power-on asked for. A
        // missed bind is retried after its first backoff, which is shorter than SETTLE.
        let mut said = Vec::new();
        let mut quiet_since = Instant::now();
        let deadline = Instant::now() + WAIT;
        loop {
            let more = published(&mut described);
            if !more.is_empty() {
                said.extend(more);
                quiet_since = Instant::now();
            }
            let settled = resource(dashboard, "lemnos.imu").map(|found| found.state) == Some(state);
            if settled && quiet_since.elapsed() >= SETTLE {
                break;
            }
            assert!(Instant::now() < deadline, "{word} did not settle");
            std::thread::sleep(Duration::from_millis(20));
        }
        for (step, generation) in said.iter().enumerate() {
            assert_eq!(
                *generation,
                current + step as i64 + 1,
                "a published change moved the generation by other than one"
            );
        }
        let changes = said.len() as i64;
        assert!(changes >= 1, "{word} published no change");
        if word == "off" {
            assert_eq!(changes, 1, "switching off is one change");
        }
        current += changes;
        eprintln!("live_walk: {word}: {changes} change(s) published; generation {current}");
        assert_eq!(
            generation(&mut described),
            Some(current),
            "the generation after {word} is not the changes published"
        );
    }
    assert_eq!(
        generation(&mut set),
        Some(devices),
        "the device set did not change"
    );
}

/// The generation `describe` gives a device is the number its description topic publishes: the two
/// come from one field, so they agree, and a change of the device's state moves both together.
#[test]
fn the_describe_generation_is_the_topic_generation_and_moves_with_it() {
    let dir = dir("describe-generation");
    std::fs::write(dir.join("cpuinfo"), CPUINFO).expect("cpuinfo");
    std::fs::create_dir_all(dir.join("data/slots")).expect("slots");
    std::fs::create_dir_all(dir.join("data/board/slots")).expect("marker");
    std::fs::create_dir_all(dir.join("boot/slots")).expect("boot slots");
    let walk = start_walk(&dir, SimBoard::new());
    let dashboard = &walk.dashboard;
    let mut described = dashboard
        .subscribe("lemnos.imu.description")
        .expect("subscribe");
    // `describe` answers only while the device runs, so each reading is taken while it does.
    let described_generation = |dashboard: &Orion| -> Option<i64> {
        let done = run_once_said(dashboard, "lemnos.imu.call", "lemnos.imu", "describe");
        if done.outcome != Outcome::Succeeded {
            return None;
        }
        let text = String::from_utf8(done.output).expect("text");
        let records = lemnos_orion::description::parse(&text).expect("the reader reads it");
        let device = records.iter().find(|r| r.word == "device").expect("device");
        Some(
            device
                .get("generation")
                .and_then(|g| g.parse().ok())
                .expect("a generation"),
        )
    };
    // Running: the reading is the topic's, and both are the same number.
    let done = run_once_said(dashboard, "lemnos.imu.power", "lemnos.imu", "on");
    assert_eq!(done.outcome, Outcome::Succeeded, "{done:?}");
    let running = wait_for("the imu described", || {
        let reading = described_generation(dashboard)?;
        (generation(&mut described) == Some(reading)).then_some(reading)
    });
    // Off: the topic moves by one, and the device is not described while it is off.
    let done = run_once_said(dashboard, "lemnos.imu.power", "lemnos.imu", "off");
    assert_eq!(done.outcome, Outcome::Succeeded, "{done:?}");
    wait_for("the topic after off", || {
        (generation(&mut described) == Some(running + 1)).then_some(())
    });
    // Off is described, not refused: the device record says so, at the generation the topic shows.
    let done = run_once_said(dashboard, "lemnos.imu.call", "lemnos.imu", "describe");
    assert_eq!(done.outcome, Outcome::Succeeded, "{done:?}");
    let text = String::from_utf8(done.output).expect("text");
    let records = lemnos_orion::description::parse(&text).expect("the reader reads it");
    let device = records.iter().find(|r| r.word == "device").expect("device");
    assert_eq!(device.get("state"), Some("off"), "{text}");
    assert_eq!(device.get("live"), Some("false"), "{text}");
    assert_eq!(
        device.get("generation").and_then(|g| g.parse::<i64>().ok()),
        Some(running + 1),
        "described at the topic's generation"
    );
    // On again: the topic moves by one more, and the description carries the same number.
    let done = run_once_said(dashboard, "lemnos.imu.power", "lemnos.imu", "on");
    assert_eq!(done.outcome, Outcome::Succeeded, "{done:?}");
    wait_for("the topic after on", || {
        (generation(&mut described) == Some(running + 2)).then_some(())
    });
    let again = wait_for("the imu described again", || {
        described_generation(dashboard)
    });
    assert_eq!(
        again,
        running + 2,
        "describe and topic disagree after the change"
    );
}

/// A clock for a host the test runs itself: nanoseconds since it was made.
struct Elapsed(Instant);

impl lemnos_core::HostClock for Elapsed {
    fn now_ns(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
}

/// The size of each device's description on the walk board, as lemnosd frames it: the same
/// `encode_description` of its manifest, description and identity, measured here with the same
/// drivers. A device that is not running has no description to measure (`describe` refuses it),
/// and is printed as such. Every measured description fits the bridge's reply bound.
#[test]
fn the_description_of_each_device_on_the_walk_board_is_measured_against_the_bound() {
    let dir = dir("size");
    std::fs::write(dir.join("cpuinfo"), CPUINFO).expect("cpuinfo");
    std::fs::create_dir_all(dir.join("data/slots")).expect("slots");
    std::fs::create_dir_all(dir.join("data/board/slots")).expect("marker");
    std::fs::create_dir_all(dir.join("boot/slots")).expect("boot slots");
    let sim = SimBoard::new();
    let i2c = sim.add_i2c("i2c");
    i2c.attach(0x50, Layout::Bytes);
    sim.add_spi("spi");
    sim.add_spi("strip-spi");
    sim.add_uart("uart");
    sim.add_usb_function("usb");
    sim.add_stream("data", 8);
    let board = parse(&board_text(&dir)).expect("board");
    let drivers = [
        entry::<FakeAccelerometer>(),
        entry::<FakeGyroscope>(),
        entry::<Identity>(),
        entry::<SystemSlots>(),
        entry::<RawBus>(),
        entry::<UsbGadget>(),
        entry::<Ws2812>(),
        entry::<Indicator>(),
    ];
    let host = lemnos_host::Host::start(
        &board,
        &drivers,
        Box::new(sim),
        Arc::new(Elapsed(Instant::now())),
        lemnos_test_options::options(),
    )
    .expect("host");
    let mut largest = (0usize, String::new());
    for info in host.devices() {
        let Ok(description) = host.describe(info.index) else {
            let _ = writeln!(
                std::io::stderr(),
                "description {}: not running, not measured",
                info.id
            );
            continue;
        };
        let manifest = host.manifest(info.index).expect("manifest");
        // The stream layouts as the daemon sends them, so the size measured is the real one.
        let layouts = lemnos_wire::stream_layout_text(
            &host
                .stream_layouts(info.index)
                .iter()
                .map(|(name, buffers, bytes)| (name.as_str(), *buffers, *bytes))
                .collect::<Vec<_>>(),
        );
        let identity = lemnos_wire::Identity {
            label: &info.label,
            bus: info.bus.as_deref().unwrap_or(""),
            state: 0,
            reason: "",
            not_live: false,
            jobs: "",
            streams: "",
            refusal: lemnos_wire::refusal::Refusal::NONE,
            stream_layouts: &layouts,
            driven_by: "",
        };
        let mut bytes = vec![0; 1 << 20];
        let len = lemnos_wire::encode_description(&manifest, &description, &identity, &mut bytes)
            .expect("encode");
        let _ = writeln!(std::io::stderr(), "description {}: {len} bytes", info.id);
        assert!(len <= calls::ORION_REPLY_MAX as usize, "{}: {len}", info.id);
        if len > largest.0 {
            largest = (len, info.id.clone());
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "largest description: {} at {} bytes",
        largest.1,
        largest.0
    );
    assert!(largest.0 > 0, "no device on the walk board is running");
}
