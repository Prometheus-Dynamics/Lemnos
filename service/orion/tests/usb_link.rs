//! The bridge's endpoint offer against a real lemnosd and a real comm core. lemnosd's USB gadget
//! runs over a mock function whose endpoint files are socket pairs: the bridge takes the pair from
//! lemnosd and offers it to the comm core, and the test plays the host at the far end of each file.
//! The comm core runs its USB link over the offered pair, so Orion protocol frames cross in both
//! directions through it.

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use lemnos_client::{Error as ClientError, Session};
use lemnos_contract_usb_function::{Counters, EndpointInfo, FunctionInfo, State, UsbFunction};
use lemnos_core::{BufferHandle, CallerId, Config as DriverConfig, Lifecycle, Status, driver};
use lemnos_driver_usb_gadget::UsbGadget;
use lemnos_hal::blocks::UsbFunctionEvent;
use lemnos_hal::mock::MockUsbFunction;
use lemnos_host::board::parse;
use lemnos_host::entry;
use lemnos_linux_stream::LinuxStreams;
use lemnos_orion::config::{Config, Link};
use lemnos_orion::links;
use lemnos_sim::SimBoard;
use lemnosd::{Config as LemnosdConfig, Service};
use orion::Address;
use orion_hello::Hello as HelloService;
use orion_keys::{Keys, KeysConfig, SharedKeys};
use orion_link_serial::StreamCarrier;
use orion_link_usb::UsbLinks;
use orion_msg_session::{Hello, Ping, Pong};
use orion_server::{
    Checked, Comm as CommCore, Cx, Error as CommError, Incoming, Limits, Policy, Roles, Security,
    Service as CommService, SessionId, Sessions, What,
};
use orion_unix::UnixCarrier;
use orion_wire::{Body, Decode, FrameView, StreamDecoder, encode_body, encode_frame, kind};

const WAIT: Duration = Duration::from_secs(20);

const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
    [[devices]]\nid = \"gadget\"\ndriver = \"usb-gadget\"\nuses = { function = \"udc0\" }\n\
    config = { vendor = 0x1209, product = 1, interfaces = \"interface 0xff 0 0 pipe\\nendpoint in bulk\\nendpoint out bulk\\n\" }\n";

fn dir(_test: &str) -> PathBuf {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test directory");
    dir
}

/// lemnosd over the simulated board, whose gadget function is `function`.
fn start_lemnosd(socket: &Path, function: &MockUsbFunction) -> Service {
    let sim = SimBoard::new();
    sim.add_usb_function_of("udc0", function.clone());
    Service::start(LemnosdConfig {
        socket: socket.to_path_buf(),
        name: "t".to_string(),
        board: parse(BOARD).expect("board"),
        drivers: vec![entry::<UsbGadget>()],
        backend: Box::new(sim),
        options: lemnos_test_options::options(),
    })
    .expect("lemnosd")
}

/// A comm core in a thread of its own, with a USB link for each of `links` and its board socket.
struct CommThread {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Says each time the comm core finds a local session quiet past its idle time: the milliseconds it
/// was quiet for. A session that is pumped is never quiet, so nothing is sent.
struct QuietProbe(mpsc::Sender<u64>);

impl CommService for QuietProbe {
    fn kinds(&self) -> &'static [u8] {
        &[]
    }

    fn asks<'a>(&self, _frame: &FrameView<'a>) -> Result<(What<'a>, Policy), CommError> {
        Err(CommError::Internal)
    }

    fn handle(
        &mut self,
        _request: Checked<Incoming<'_>>,
        _cx: &mut Cx<'_>,
    ) -> Result<(), CommError> {
        Err(CommError::Internal)
    }

    fn quiet(&mut self, _session: SessionId, quiet_ms: u64, _sessions: &mut Sessions) {
        if quiet_ms > 0 {
            let _ = self.0.send(quiet_ms);
        }
    }
}

fn start_comm(socket: &Path, links: &[&str]) -> CommThread {
    start_comm_with(socket, links, Limits::default(), mpsc::channel().0)
}

/// As [`start_comm`], with the comm core's `limits` and its quiet sessions told to `quiet`.
fn start_comm_with(
    socket: &Path,
    links: &[&str],
    limits: Limits,
    quiet: mpsc::Sender<u64>,
) -> CommThread {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (ready, started) = mpsc::channel();
    let (path, names): (PathBuf, Vec<String>) = (
        socket.to_path_buf(),
        links.iter().map(|name| (*name).to_owned()).collect(),
    );
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        tokio::task::LocalSet::new().block_on(&runtime, async move {
            let node = "board".parse().expect("name");
            let keys = SharedKeys::new(
                Keys::open(KeysConfig::in_memory("lab"), Security::Off).expect("keys"),
            );
            let comm = CommCore::new(node, Security::Off, Some(Rc::new(keys.clone())), limits);
            comm.add_service(QuietProbe(quiet));
            comm.add_service(HelloService::new(
                "board".parse().expect("name"),
                keys.clone(),
                None,
            ));
            let usb = UsbLinks::new();
            comm.add_service(usb.service());
            for name in names {
                let carrier = StreamCarrier::new(name.parse().expect("name"), usb.link(&name));
                let serving = comm.clone();
                tokio::task::spawn_local(async move { serving.serve(carrier).await });
            }
            let unix = UnixCarrier::bind(&path, Some(0o600), &[]).expect("socket");
            let serving = comm.clone();
            tokio::task::spawn_local(async move { serving.serve(unix).await });
            ready.send(()).expect("ready");
            let _ = stopped.await;
        });
    });
    started.recv().expect("the comm core starts");
    CommThread {
        stop: Some(stop),
        thread: Some(thread),
    }
}

impl Drop for CommThread {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The bridge's config for `lemnosd` at `lemnosd_socket` and the comm core at `orion`.
fn bridge_config(lemnosd_socket: &Path, orion: &Path) -> Config {
    Config {
        lemnosd_socket: lemnosd_socket.to_path_buf(),
        period: lemnos_orion::config::PERIOD,
        samples_period: lemnos_orion::source::SAMPLES_PERIOD,
        orion: Address::Local(orion.to_path_buf()),
        node_id: None,
        run_as: None,
        files: Vec::new(),
        links: Vec::new(),
        streams: Vec::new(),
        lease: Some(lemnos_orion::config::LEASE),
        stall: lemnos_orion::files::IDLE,
    }
}

/// Runs the bridge's hold for `link` in a thread: its result comes back on the channel.
fn spawn_hold(config: Config, link: &str) -> mpsc::Receiver<Result<(), String>> {
    let link = Link {
        device: "gadget".to_owned(),
        link: link.to_owned(),
    };
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(links::hold(&config, &link));
    });
    result
}

/// The host keeps the gadget configured: the bridge offers the pair only to a configured host, and a
/// let-go clears what the function knows, so the event is sent again for a while.
fn keep_configured(function: &MockUsbFunction) {
    let function = function.clone();
    std::thread::spawn(move || {
        for _ in 0..200 {
            function.event(UsbFunctionEvent::Configured);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

/// The host's end of the gadget's two endpoint files: what it writes goes to the OUT file, and
/// what it reads comes from the IN file.
struct Host {
    to_device: UnixStream,
    from_device: UnixStream,
    decoder: Box<StreamDecoder<1024>>,
    seq: u16,
}

impl Host {
    fn new(to_device: UnixStream, from_device: UnixStream) -> Self {
        to_device.set_write_timeout(Some(WAIT)).expect("timeout");
        from_device.set_read_timeout(Some(WAIT)).expect("timeout");
        Self {
            to_device,
            from_device,
            decoder: Box::new(StreamDecoder::new()),
            seq: 0,
        }
    }

    fn send<B: Body>(&mut self, body: &B) {
        self.seq += 1;
        let (mut frame, mut wire) = ([0u8; 256], [0u8; 300]);
        let len = encode_body(body, self.seq, &mut frame).expect("encode");
        let len = encode_frame(&frame[..len], &mut wire).expect("cobs");
        self.to_device
            .write_all(&wire[..len])
            .expect("the device takes the bytes");
    }

    /// The kind and payload of the next frame the device sends.
    fn next(&mut self) -> (u8, Vec<u8>) {
        self.next_within().expect("the device answers")
    }

    /// The next frame the device sends, or the read's error (a timeout among them).
    fn next_within(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        let mut chunk = [0u8; 256];
        loop {
            let len = self.from_device.read(&mut chunk)?;
            assert!(len > 0, "the device closed its IN endpoint");
            let mut at = 0;
            while at < len {
                let (used, pushed) = self.decoder.push_slice(&chunk[at..len]);
                at += used;
                if let Ok(Some(frame)) = pushed {
                    return Ok((frame.kind(), frame.payload().to_vec()));
                }
            }
        }
    }
}

#[test]
fn a_link_offered_from_the_gadget_carries_frames_both_ways_until_the_controller_lets_go() {
    let dir = dir("both-ways");
    let (out_device, out_host) = UnixStream::pair().expect("pair");
    let (in_device, in_host) = UnixStream::pair().expect("pair");
    let function =
        MockUsbFunction::with_endpoint_files(OwnedFd::from(out_device), OwnedFd::from(in_device));
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let _service = start_lemnosd(&lemnosd, &function);
    keep_configured(&function);
    let orion = lemnos_socket_dir::socket(&dir, "orion.sock").unwrap();
    let _comm = start_comm(&orion, &["usb0"]);
    let config = bridge_config(&lemnosd, &orion);
    let hold = spawn_hold(config, "usb0");

    // The host says hello on the OUT endpoint; the link answers on the IN endpoint.
    let mut host = Host::new(out_host, in_host);
    host.send(&Hello {
        name: "sensor",
        roles: Roles::DEVICE,
        max_frame: 512,
        revision: 1,
        level: 0,
    });
    assert_eq!(host.next().0, kind::WELCOME);
    for round in 0..20u64 {
        host.send(&Ping { now_ms: round });
        let (kind_seen, payload) = host.next();
        assert_eq!(kind_seen, kind::PONG);
        assert_eq!(Pong::decode(&payload).expect("pong").now_ms, round);
    }

    // The controller lets go: the driver ends its endpoints, so the hold is over at once and the
    // holder closes its files rather than waiting to meet an error on them.
    function.release();
    assert_eq!(
        hold.recv_timeout(WAIT),
        Ok(Ok(())),
        "the hold ends on a controller's let-go"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_link_the_comm_core_does_not_have_is_refused_and_the_pair_is_given_back() {
    let dir = dir("refused");
    let (out_device, _out_host) = UnixStream::pair().expect("pair");
    let (in_device, _in_host) = UnixStream::pair().expect("pair");
    let function =
        MockUsbFunction::with_endpoint_files(OwnedFd::from(out_device), OwnedFd::from(in_device));
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let _service = start_lemnosd(&lemnosd, &function);
    keep_configured(&function);
    let orion = lemnos_socket_dir::socket(&dir, "orion.sock").unwrap();
    let _comm = start_comm(&orion, &["usb0"]);
    let config = bridge_config(&lemnosd, &orion);

    let refused = spawn_hold(config, "nope")
        .recv_timeout(WAIT)
        .expect("the bridge gives up the offer");
    let error = refused.expect_err("the comm core refuses a link it does not have");
    assert!(error.contains("refused"), "{error}");

    // The refusal gave the pair back: lemnosd lends it to the next caller.
    let deadline = Instant::now() + WAIT;
    let mut session = Session::connect(&lemnosd, "after").expect("lemnosd");
    let device = session
        .find("usb.function/1")
        .expect("find")
        .expect("the gadget")
        .index;
    loop {
        match session.usb_endpoints(device, std::sync::Arc::new(LinuxStreams)) {
            Ok(_) => break,
            Err(ClientError::Refused { .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("the pair was not given back: {error:?}"),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_link_comes_back_after_the_controller_lets_go_on_the_same_endpoints() {
    let dir = dir("reconnect");
    let (out_device, out_host) = UnixStream::pair().expect("pair");
    let (in_device, in_host) = UnixStream::pair().expect("pair");
    let function =
        MockUsbFunction::with_endpoint_files(OwnedFd::from(out_device), OwnedFd::from(in_device));
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let _service = start_lemnosd(&lemnosd, &function);
    keep_configured(&function);
    let orion = lemnos_socket_dir::socket(&dir, "orion.sock").unwrap();
    let _comm = start_comm(&orion, &["usb0"]);
    let hold = spawn_hold(bridge_config(&lemnosd, &orion), "usb0");

    let mut host = Host::new(out_host, in_host);
    host.send(&Hello {
        name: "sensor",
        roles: Roles::DEVICE,
        max_frame: 512,
        revision: 1,
        level: 0,
    });
    assert_eq!(host.next().0, kind::WELCOME);

    // The host goes away with the controller's let-go: the hold ends, and the holder lets go at once.
    function.release();
    assert_eq!(
        hold.recv_timeout(WAIT),
        Ok(Ok(())),
        "the hold ends on a controller's let-go"
    );

    // What `links::run` does next: once the gadget is up and configured again, the pair is taken
    // again and offered with a fresh LinkOffer for the same link name, Orion's signal to open it.
    let _again = spawn_hold(bridge_config(&lemnosd, &orion), "usb0");

    // The host is back on the same endpoints, and says hello until it is welcomed, as a host does:
    // a hello sent before the link is offered again may be read by the copies the comm core is
    // still closing. A new session on the link offered again, and frames flow.
    host.from_device
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("timeout");
    let deadline = Instant::now() + WAIT;
    let welcomed = loop {
        host.send(&Hello {
            name: "sensor",
            roles: Roles::DEVICE,
            max_frame: 512,
            revision: 1,
            level: 0,
        });
        match host.next_within() {
            Ok((kind_seen, _)) => break kind_seen,
            Err(_) if Instant::now() < deadline => {}
            Err(error) => panic!("no welcome after the link was offered again: {error}"),
        }
    };
    assert_eq!(
        welcomed,
        kind::WELCOME,
        "a new hello is welcomed on the link offered again"
    );
    host.from_device
        .set_read_timeout(Some(WAIT))
        .expect("timeout");
    for round in 0..5u64 {
        host.send(&Ping { now_ms: round });
        let (kind_seen, payload) = host.next();
        assert_eq!(kind_seen, kind::PONG, "frames flow after the reconnect");
        assert_eq!(Pong::decode(&payload).expect("pong").now_ms, round);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_hold_ends_when_the_device_is_switched_off_and_the_pair_is_offered_again() {
    let dir = dir("switched-off");
    let (out_device, _out_host) = UnixStream::pair().expect("pair");
    let (in_device, _in_host) = UnixStream::pair().expect("pair");
    let function =
        MockUsbFunction::with_endpoint_files(OwnedFd::from(out_device), OwnedFd::from(in_device));
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let _service = start_lemnosd(&lemnosd, &function);
    keep_configured(&function);
    let orion = lemnos_socket_dir::socket(&dir, "orion.sock").unwrap();
    let _comm = start_comm(&orion, &["usb0"]);
    let hold = spawn_hold(bridge_config(&lemnosd, &orion), "usb0");
    std::thread::sleep(Duration::from_millis(300));

    // The device is switched off through the daemon: lemnosd ends the endpoints, END hangs up, and the
    // hold is over for good. The endpoints are new after the next switch-on, so the bridge offers again.
    let mut session = Session::connect(&lemnosd, "switch").expect("lemnosd");
    let device = session
        .find("usb.function/1")
        .expect("find")
        .expect("the gadget")
        .index;
    session.set_power(device, false).expect("switched off");
    assert_eq!(
        hold.recv_timeout(WAIT)
            .expect("the hold is over when the device is switched off"),
        Ok(()),
    );
    session.set_power(device, true).expect("switched on");
    let again = spawn_hold(bridge_config(&lemnosd, &orion), "usb0");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        again.try_recv().is_err(),
        "the pair is offered again, and the second hold stands"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A gadget whose state and whose hold are the test's to say apart: a daemon that has just started
/// reads as down until its gadget takes the link up, while the hold it took up goes on.
#[driver("gadget-standin", provides = [UsbFunction])]
struct Standin {
    pair: [OwnedFd; 2],
    holder: Option<CallerId>,
}

static STANDIN_PAIR: Mutex<Option<[OwnedFd; 2]>> = Mutex::new(None);
static STANDIN_CONFIGURED: AtomicBool = AtomicBool::new(true);
static STANDIN_ENDS: AtomicBool = AtomicBool::new(false);

impl Lifecycle for Standin {
    type Needs = StandinNeeds;
    const TICKS: bool = true;
    const TRACKS_CALLERS: bool = true;

    fn start(_: StandinNeeds, _: &DriverConfig<'_>) -> lemnos_core::Result<Self> {
        let pair = STANDIN_PAIR.lock().unwrap().take();
        Ok(Self {
            pair: pair.ok_or(Status::NOT_FOUND)?,
            holder: None,
        })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        Some(now_ns + 5_000_000)
    }

    fn endpoints(&mut self, caller: CallerId) -> lemnos_core::Result<[BufferHandle<'_>; 2]> {
        if self.holder.is_some_and(|holder| holder != caller) {
            return Err(Status::BUSY);
        }
        self.holder = Some(caller);
        Ok([
            BufferHandle::from(self.pair[0].as_fd()),
            BufferHandle::from(self.pair[1].as_fd()),
        ])
    }

    fn release_endpoints(&mut self, caller: CallerId) -> lemnos_core::Result<()> {
        if self.holder != Some(caller) {
            return Err(Status::NOT_FOUND);
        }
        self.holder = None;
        Ok(())
    }

    fn endpoints_ended(&mut self) -> bool {
        let ended = STANDIN_ENDS.swap(false, Ordering::AcqRel);
        if ended {
            self.holder = None;
        }
        ended
    }
}

impl UsbFunction for Standin {
    fn info(&mut self) -> lemnos_core::Result<FunctionInfo> {
        Err(Status::NOT_SUPPORTED)
    }
    fn endpoint(&mut self, _index: u8) -> lemnos_core::Result<EndpointInfo> {
        Err(Status::NOT_SUPPORTED)
    }
    fn data_stream(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }
    fn state(&mut self) -> lemnos_core::Result<State> {
        Ok(State {
            up: true,
            configured: STANDIN_CONFIGURED.load(Ordering::Acquire),
            suspended: false,
            request_pending: false,
        })
    }
    fn control_in(&mut self, _data: &[u8]) -> lemnos_core::Result<u32> {
        Err(Status::NOT_SUPPORTED)
    }
    fn control_out(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }
    fn control_stall(&mut self) -> lemnos_core::Result<()> {
        Err(Status::NOT_SUPPORTED)
    }
    fn set_halt(&mut self, _endpoint: u8, _halted: bool) -> lemnos_core::Result<()> {
        Err(Status::NOT_SUPPORTED)
    }
    fn cancel(&mut self, _endpoint: u8) -> lemnos_core::Result<u32> {
        Err(Status::NOT_SUPPORTED)
    }
    fn counters(&mut self) -> lemnos_core::Result<Counters> {
        Err(Status::NOT_SUPPORTED)
    }
    fn ifname(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }
    fn pair_lent(&mut self) -> lemnos_core::Result<bool> {
        Ok(self.holder.is_some())
    }
}

/// The board's refused endpoints: after a restart of lemnosd the gadget read as unconfigured for a
/// moment, the bridge let its hold go, and the comm core, which END had told nothing, kept the pair.
/// The pair was then refused as held, every 8 s, until the next boot. Only END ends the hold.
#[test]
fn a_gadget_that_reads_as_unconfigured_while_its_hold_goes_on_keeps_the_hold() {
    let dir = dir("reads-down");
    let (out_device, out_host) = UnixStream::pair().expect("pair");
    let (in_device, in_host) = UnixStream::pair().expect("pair");
    *STANDIN_PAIR.lock().unwrap() = Some([OwnedFd::from(out_device), OwnedFd::from(in_device)]);
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let _service = Service::start(LemnosdConfig {
        socket: lemnosd.clone(),
        name: "t".to_string(),
        board: parse(
            "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
             [[devices]]\nid = \"gadget\"\ndriver = \"gadget-standin\"\n",
        )
        .expect("board"),
        drivers: vec![entry::<Standin>()],
        backend: Box::new(SimBoard::new()),
        options: lemnos_test_options::options(),
    })
    .expect("lemnosd");
    let orion = lemnos_socket_dir::socket(&dir, "orion.sock").unwrap();
    let _comm = start_comm(&orion, &["usb0"]);
    let hold = spawn_hold(bridge_config(&lemnosd, &orion), "usb0");

    let mut host = Host::new(out_host, in_host);
    host.send(&Hello {
        name: "sensor",
        roles: Roles::DEVICE,
        max_frame: 512,
        revision: 1,
        level: 0,
    });
    assert_eq!(host.next().0, kind::WELCOME);

    // Read as unconfigured for five of the bridge's readings (one each 100 ms): the hold stands.
    STANDIN_CONFIGURED.store(false, Ordering::Release);
    assert_eq!(
        hold.recv_timeout(Duration::from_millis(500)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the hold ended, and END never said so"
    );
    STANDIN_CONFIGURED.store(true, Ordering::Release);
    host.send(&Ping { now_ms: 7 });
    let (kind_seen, payload) = host.next();
    assert_eq!(kind_seen, kind::PONG, "the link went on");
    assert_eq!(Pong::decode(&payload).expect("pong").now_ms, 7);

    // END still ends it.
    STANDIN_ENDS.store(true, Ordering::Release);
    assert_eq!(hold.recv_timeout(WAIT), Ok(Ok(())), "END ends the hold");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A held link's comm session is pumped while the hold waits: with the comm core's idle time short,
/// nothing is ever quiet past it. Before the pump the session was quiet from the offer on, so the
/// comm core found it past its idle time and said so. The bounds are the comm core's own: a 400 ms
/// heartbeat gives a 1200 ms idle time (three heartbeats), and the bridge pings every 200 ms, so a
/// session is quiet only if the bridge's thread stops for over a second. The watch is
/// 2.5 s long, twice the idle time, so the failure shows before the end of it.
#[test]
fn a_held_links_comm_session_is_pumped_while_the_hold_waits() {
    let dir = dir("pumped-while-held");
    let (out_device, _out_host) = UnixStream::pair().expect("pair");
    let (in_device, _in_host) = UnixStream::pair().expect("pair");
    let function =
        MockUsbFunction::with_endpoint_files(OwnedFd::from(out_device), OwnedFd::from(in_device));
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let _service = start_lemnosd(&lemnosd, &function);
    keep_configured(&function);
    let orion = lemnos_socket_dir::socket(&dir, "orion.sock").unwrap();
    let (quiet, quiet_seen) = mpsc::channel();
    let limits = Limits {
        heartbeat_ms: 400,
        idle_ms: 0,
        ..Limits::default()
    };
    let _comm = start_comm_with(&orion, &["usb0"], limits, quiet);
    let config = bridge_config(&lemnosd, &orion);
    let hold = spawn_hold(config, "usb0");

    // The hold has offered the pair and waits on it: an offer that failed would have ended the hold.
    assert!(
        hold.recv_timeout(Duration::from_millis(2500)).is_err(),
        "the hold ended before the controller let go: the offer did not stand"
    );
    assert!(
        quiet_seen.try_recv().is_err(),
        "the comm core found the held link's session quiet past its idle time"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
