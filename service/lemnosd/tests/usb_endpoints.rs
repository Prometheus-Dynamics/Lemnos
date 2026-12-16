//! A USB function's bulk endpoints lent to a client through the service's socket: the two
//! descriptors come over `SCM_RIGHTS`, one connection holds them at a time, they are freed when the
//! holder goes, and the bus is reported as the host drives it. The simulated board's function
//! stands in for the controller, with a socket pair for each endpoint file: the test plays the
//! host at the far end of each.

mod common;

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use common::start_board;
use lemnos_client::{Error, Session};
use lemnos_core::Status;
use lemnos_driver_usb_gadget::UsbGadget;
use lemnos_hal::blocks::UsbFunctionEvent;
use lemnos_hal::mock::MockUsbFunction;
use lemnos_host::entry;
use lemnos_linux_stream::LinuxStreams;
use lemnos_sim::SimBoard;

const WAIT: Duration = Duration::from_secs(5);
/// The `state` method of `usb.function/1`: `up`, `configured`, `suspended`, `request_pending`.
const STATE: u16 = 4;

const DEVICES: &str = r#"
[[devices]]
id = "gadget"
driver = "usb-gadget"
uses = { function = "udc0" }
config = { vendor = 0x1209, product = 1, interfaces = "interface 0xff 0 0 pipe\nendpoint in bulk\nendpoint out bulk\n" }
"#;

/// The test's ends: what it writes to the OUT endpoint's far side, and what it reads from the IN
/// endpoint's far side. The service's sim function holds the other ends.
struct Host {
    to_device: UnixStream,
    from_device: UnixStream,
    function: MockUsbFunction,
}

fn start() -> (common::Running, Host) {
    let (out_device, out_host) = UnixStream::pair().unwrap();
    let (in_device, in_host) = UnixStream::pair().unwrap();
    let function =
        MockUsbFunction::with_endpoint_files(OwnedFd::from(out_device), OwnedFd::from(in_device));
    let sim = SimBoard::new();
    sim.add_usb_function_of("udc0", function.clone());
    let running = start_board(DEVICES, vec![entry::<UsbGadget>()], sim, None);
    let host = Host {
        to_device: out_host,
        from_device: in_host,
        function,
    };
    (running, host)
}

fn connect(socket: &std::path::Path, name: &str) -> Session {
    Session::connect(socket, name).unwrap()
}

fn device_index(session: &mut Session) -> u32 {
    session
        .find("usb.function/1")
        .unwrap()
        .expect("the gadget")
        .index
}

/// Asks until the pair is lent: the gadget may still be coming up, and a holder that just went
/// may not have been noticed yet.
fn take_pair(session: &mut Session, device: u32) -> Result<(UnixStream, UnixStream), Error> {
    let deadline = Instant::now() + WAIT;
    loop {
        match session.usb_endpoints(device, std::sync::Arc::new(LinuxStreams)) {
            Ok(pair) => return Ok((UnixStream::from(pair.out), UnixStream::from(pair.input))),
            Err(Error::Refused { status, .. })
                if matches!(status, Status::NO_DEVICE | Status::BUSY)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error),
        }
    }
}

fn refused(error: Error) -> Status {
    match error {
        Error::Refused { status, .. } => status,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn read_exact(stream: &mut UnixStream, len: usize) -> Vec<u8> {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut buf = vec![0; len];
    stream.read_exact(&mut buf).unwrap();
    buf
}

/// The next state value a subscriber gets, as its four bools.
fn next_state(session: &mut Session) -> [bool; 4] {
    // The state record is a block: its length (4 bytes, 4), then its four bools.
    let mut buf = [0u8; 64];
    let info = session
        .next_value(&mut buf, WAIT)
        .unwrap()
        .expect("a state value");
    assert_eq!(info.len, 8);
    assert_eq!(buf[..4], [4, 0, 0, 0]);
    [buf[4], buf[5], buf[6], buf[7]].map(|byte| byte != 0)
}

#[test]
fn a_client_gets_the_pair_and_bytes_flow_both_ways() {
    let (running, mut host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    let (out, input) = take_pair(&mut one, device).unwrap();

    // The host sends to the OUT endpoint; the client reads it from its own copy.
    let mut out = out;
    host.to_device.write_all(b"from the host").unwrap();
    assert_eq!(read_exact(&mut out, 13), b"from the host");

    // The client writes the IN endpoint; the host reads it at the far end.
    let mut input = input;
    input.write_all(b"from the client").unwrap();
    assert_eq!(read_exact(&mut host.from_device, 15), b"from the client");
}

#[test]
fn one_connection_holds_the_pair_and_a_second_is_refused_busy() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    take_pair(&mut one, device).unwrap();

    let mut two = connect(&running.socket, "two");
    let status = refused(
        two.usb_endpoints(device, std::sync::Arc::new(LinuxStreams))
            .err()
            .unwrap(),
    );
    assert_eq!(status, Status::BUSY);

    // The holder asking again gets its own hold back, not a refusal.
    take_pair(&mut one, device).unwrap();

    // Released: the second connection gets it.
    one.usb_endpoints_release(device).unwrap();
    take_pair(&mut two, device).unwrap();
}

#[test]
fn a_holder_that_goes_frees_the_pair() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    take_pair(&mut one, device).unwrap();
    drop(one);

    let mut two = connect(&running.socket, "two");
    take_pair(&mut two, device).unwrap();
}

#[test]
fn giving_up_with_no_hold_is_refused() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    take_pair(&mut one, device).unwrap();
    one.usb_endpoints_release(device).unwrap();
    let status = refused(one.usb_endpoints_release(device).err().unwrap());
    assert_eq!(status, Status::NOT_FOUND);
}

#[test]
fn the_bus_is_reported_to_a_subscriber_and_the_pair_outlives_a_reconnect() {
    let (running, mut host) = start();
    let mut watch = connect(&running.socket, "watch");
    let device = device_index(&mut watch);
    let mut handle = watch.open("gadget", "usb.function/1").unwrap();
    watch.subscribe(&mut handle, STATE, 10_000, true).unwrap();
    // Up, and not configured yet: the first value that says so.
    assert_eq!(
        until(&mut watch, |state| state[0]),
        [true, false, false, false]
    );

    let mut holder = connect(&running.socket, "holder");
    let (mut out, _input) = take_pair(&mut holder, device).unwrap();

    host.function.event(UsbFunctionEvent::Configured);
    assert_eq!(next_state(&mut watch), [true, true, false, false]);
    host.function.event(UsbFunctionEvent::Suspended);
    assert_eq!(next_state(&mut watch), [true, true, true, false]);
    host.function.event(UsbFunctionEvent::Resumed);
    assert_eq!(next_state(&mut watch), [true, true, false, false]);
    host.function.event(UsbFunctionEvent::Deconfigured);
    assert_eq!(next_state(&mut watch), [true, false, false, false]);

    // The host comes back: the same descriptors carry bytes again, with no new hand-off.
    host.function.event(UsbFunctionEvent::Configured);
    assert_eq!(next_state(&mut watch), [true, true, false, false]);
    host.to_device.write_all(b"again").unwrap();
    assert_eq!(read_exact(&mut out, 5), b"again");
}

/// Reads the state values until one satisfies `want`, and returns it.
fn until(session: &mut Session, want: impl Fn([bool; 4]) -> bool) -> [bool; 4] {
    let deadline = Instant::now() + WAIT;
    loop {
        let state = next_state(session);
        if want(state) {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "the gadget never reached {state:?}"
        );
    }
}

#[test]
fn the_hold_ends_when_the_gadget_goes_down_and_a_new_hand_off_comes_once_it_is_up() {
    let (running, mut host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    let mut watch = connect(&running.socket, "watch");
    let mut handle = watch.open("gadget", "usb.function/1").unwrap();
    watch.subscribe(&mut handle, STATE, 10_000, true).unwrap();
    until(&mut watch, |state| state[0]);
    take_pair(&mut one, device).unwrap();

    // The controller lets go: the gadget comes down, and the driver ends the hold, so its holder
    // lets go at once. Nothing is lent while the gadget is down.
    host.function.release();
    until(&mut watch, |state| !state[0]);
    let mut two = connect(&running.socket, "two");
    let status = refused(
        two.usb_endpoints(device, std::sync::Arc::new(LinuxStreams))
            .err()
            .unwrap(),
    );
    assert_eq!(status, Status::NO_DEVICE, "nothing lent while down");

    // Once it is up again, another connection gets a fresh pair with no release by the first: the
    // hold was over with the let-go.
    until(&mut watch, |state| state[0]);
    let (mut out, _input) = take_pair(&mut two, device).unwrap();
    host.to_device.write_all(b"back").unwrap();
    assert_eq!(read_exact(&mut out, 4), b"back");
}

/// Asks until the pair and END are lent, as [`take_pair`] does.
fn take_end(session: &mut Session, device: u32) -> Result<lemnos_client::UsbEndpointsEnd, Error> {
    let deadline = Instant::now() + WAIT;
    loop {
        match session.usb_endpoints_end(device, std::sync::Arc::new(LinuxStreams)) {
            Ok(lent) => return Ok(lent),
            Err(Error::Refused { status, .. })
                if matches!(status, Status::NO_DEVICE | Status::BUSY)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Reads END on a thread, and gives what it read once it has: `Some(0)` is EOF.
fn end_watch(end: OwnedFd) -> std::sync::mpsc::Receiver<Option<usize>> {
    let (sent, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut file = std::fs::File::from(end);
        let mut byte = [0u8; 1];
        let _ = sent.send(file.read(&mut byte).ok());
    });
    got
}

/// Reads END on a thread, so the test can wait for it without blocking itself: `Some(0)` is EOF,
/// the hold is over for good. `None` when nothing came within `within`.
fn end_reads(end: OwnedFd, within: Duration) -> Option<usize> {
    let (sent, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut file = std::fs::File::from(end);
        let mut byte = [0u8; 1];
        let _ = sent.send(file.read(&mut byte).ok());
    });
    got.recv_timeout(within).ok().flatten()
}

#[test]
fn the_end_descriptor_stays_open_while_the_hold_stands() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    let lent = take_end(&mut one, device).unwrap();
    assert_eq!(end_reads(lent.end, Duration::from_millis(300)), None);
}

#[test]
fn the_end_hangs_up_when_the_holder_releases() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    let lent = take_end(&mut one, device).unwrap();
    one.usb_endpoints_release(device).unwrap();
    assert_eq!(end_reads(lent.end, WAIT), Some(0));
}

#[test]
fn the_end_hangs_up_when_the_holder_goes() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    let lent = take_end(&mut one, device).unwrap();
    drop(one);
    assert_eq!(end_reads(lent.end, WAIT), Some(0));
}

#[test]
fn the_end_hangs_up_when_the_device_is_switched_off() {
    let (running, _host) = start();
    let mut one = connect(&running.socket, "one");
    let device = device_index(&mut one);
    let lent = take_end(&mut one, device).unwrap();
    one.set_power(device, false).unwrap();
    assert_eq!(end_reads(lent.end, WAIT), Some(0));
}

/// The `pair_lent` method of `usb.function/1`, an addition after the base shape.
const PAIR_LENT: u16 = 12;

/// What the gadget says of its pair through its description and the item's method: `pair_lent`.
fn pair_lent(session: &mut Session, device: u32) -> bool {
    let description = session.describe(device).unwrap();
    let item = lemnos_wire::text::find_item(&description, "pair_lent").expect("the item");
    assert_eq!(item.method, PAIR_LENT);
    assert_eq!(item.reading, Some(lemnos_core::Reading::Switch));
    let mut handle = session.open("gadget", "usb.function/1").unwrap();
    let mut reply = [0u8; 8];
    let len = session
        .call(&mut handle, PAIR_LENT, &[], &mut reply)
        .unwrap();
    assert_eq!(len, 1);
    reply[0] != 0
}

#[test]
fn the_description_says_when_the_pair_is_lent_and_when_it_is_not_any_more() {
    let (running, _host) = start();
    let mut watcher = connect(&running.socket, "watcher");
    let device = device_index(&mut watcher);
    let mut one = connect(&running.socket, "one");
    assert!(!pair_lent(&mut watcher, device), "nobody holds it yet");

    take_pair(&mut one, device).unwrap();
    assert!(pair_lent(&mut watcher, device), "lent to one");

    one.usb_endpoints_release(device).unwrap();
    assert!(!pair_lent(&mut watcher, device), "released");

    take_pair(&mut one, device).unwrap();
    assert!(pair_lent(&mut watcher, device));
    drop(one);
    let deadline = Instant::now() + WAIT;
    while pair_lent(&mut watcher, device) {
        assert!(
            Instant::now() < deadline,
            "a holder that goes frees the pair"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A watch of the gadget's state on its own connection, the first value read.
fn watch(socket: &std::path::Path) -> (Session, [bool; 4]) {
    let mut watch = connect(socket, "watch");
    let mut handle = watch.open("gadget", "usb.function/1").unwrap();
    watch.subscribe(&mut handle, STATE, 10_000, true).unwrap();
    let first = next_state(&mut watch);
    (watch, first)
}

#[test]
fn a_tick_that_overruns_keeps_the_holders_pair_and_the_gadget_on_the_bus() {
    let (running, mut host) = start();
    let mut holder = connect(&running.socket, "holder");
    let device = device_index(&mut holder);
    let lent = take_end(&mut holder, device).unwrap();
    host.function.event(UsbFunctionEvent::Configured);
    // The subscription gives changes only: when the driver's tick took the host's `Configured`
    // before the subscription began, its first value already says so and no other comes.
    let (mut seen, first) = watch(&running.socket);
    if !first[1] {
        until(&mut seen, |state| state[1]);
    }
    assert_eq!(host.function.enables(), 1);

    // The driver's tick is stuck past the call deadline: the host abandons it, and binds the
    // device again once it returns. The old instance parks its session; the new one takes it up.
    host.function.stall_next_event(Duration::from_millis(1500));
    let mut other = connect(&running.socket, "other");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        // The new instance knows its holder once it has the pair lent again: another is refused.
        let refused_busy = host.function.parks() == (1, 0)
            && matches!(
                other.usb_endpoints(device, std::sync::Arc::new(LinuxStreams)),
                Err(Error::Refused {
                    status: Status::BUSY,
                    ..
                })
            );
        // The new instance took the function up as the host left it: configured again once its
        // tick has had the replayed `Configured`, which may come after the refusal above.
        if refused_busy && host.function.is_configured() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no rebind that kept the hold and the configuration: parks {:?}, configured {}",
            host.function.parks(),
            host.function.is_configured()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        host.function.enables(),
        1,
        "never enabled again: never off the bus"
    );

    // The holder's copies carry bytes both ways, as before.
    let (mut out, mut input) = (UnixStream::from(lent.out), UnixStream::from(lent.input));
    host.to_device.write_all(b"after").unwrap();
    assert_eq!(read_exact(&mut out, 5), b"after");
    input.write_all(b"still").unwrap();
    assert_eq!(read_exact(&mut host.from_device, 5), b"still");

    // The new instance's state is the session's: configured, as the host left it.
    let (mut seen, first) = watch(&running.socket);
    let state = if first[1] {
        first
    } else {
        until(&mut seen, |state| state[1])
    };
    assert_eq!(state, [true, true, false, false]);
    // The hold stood through the rebind.
    let end = end_watch(lent.end);
    assert!(
        end.recv_timeout(Duration::from_millis(300)).is_err(),
        "END still open"
    );
    // And the host going away is seen by the new instance, which ends the hold so the holder
    // lets go at once and takes the pair again once the host is back.
    host.function.event(UsbFunctionEvent::Deconfigured);
    assert_eq!(
        until(&mut seen, |state| !state[1]),
        [true, false, false, false]
    );
    assert_eq!(
        end.recv_timeout(WAIT).ok().flatten(),
        Some(0),
        "END hangs up"
    );
}
