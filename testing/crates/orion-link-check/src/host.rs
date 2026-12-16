//! The host side over the emulated USB bus: the role `host`, a child process of the check. It finds
//! the gadget on the bus, claims the link's interface and carries the link's bytes between the bulk
//! endpoints and a socket pair, and a real Orion client session runs over the socket: the handshake
//! (hello and welcome), then ping and pong round trips with the node's comm core.
//!
//! The bytes between the endpoints and the session are not interpreted, only watched: a tap on the
//! IN direction decodes the frames that pass so each pong can be counted (the session answers pings
//! and swallows pongs itself, so it cannot say how many came).

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lemnos_linux_sys::usbfs::{ControlSetup, UsbfsFile};
use orion_connect::{Options, Patience, Roles, Session};
use orion_msg_session::{Ping, Pong};
use orion_wire::{Decode, StreamDecoder, kind};

use crate::{EP_IN, EP_OUT, LINK_INTERFACE};

/// The most one bulk transfer carries in the shim.
const TRANSFER: usize = 16 * 1024;
/// What a paced session says after each round trip, before its number.
pub const ROUND: &str = "host: round trip ";
/// What a paced session says when it sends a ping, before its number (USB-LINK-WEDGE's watch
/// reads the last one for the outgoing age).
pub const PING_SENT: &str = "host: ping sent: ";
/// The first number the pings carry.
const BASE: u64 = 7_000_000;

/// The pongs the tap has seen, by the number their ping carried.
#[derive(Default)]
struct Pongs {
    seen: Mutex<Vec<u64>>,
}

/// When bytes last crossed the link each way, in milliseconds since the session's start (0: not
/// yet): said with a loss, so it tells whether the whole link went quiet or only the node did.
struct Traffic {
    start: Instant,
    last_in_ms: std::sync::atomic::AtomicU64,
    last_out_ms: std::sync::atomic::AtomicU64,
}

impl Traffic {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// How long ago, in milliseconds, a last-crossed time was, or `None` when nothing crossed.
    fn ago(&self, at: &std::sync::atomic::AtomicU64) -> Option<u64> {
        match at.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            at => Some(self.now_ms().saturating_sub(at)),
        }
    }
}

/// The controller's state as the kernel shows it: each UDC's `state`, for a loss's line.
fn udc_states() -> String {
    let Ok(dir) = std::fs::read_dir("/sys/class/udc") else {
        return "no /sys/class/udc".to_string();
    };
    let mut said = Vec::new();
    for entry in dir.flatten() {
        let state = std::fs::read_to_string(entry.path().join("state"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|error| format!("<{error}>"));
        said.push(format!("{}={state}", entry.file_name().to_string_lossy()));
    }
    said.join(" ")
}

/// The host side. `true` when the session came up and every round trip came back.
/// `hello_after` is the time between claiming the link's interface and sending the first HELLO: the
/// test-only knob for the order of the host's hello and the bridge's re-offer after a bounce.
/// `pace`, when not zero, is the time between round trips, each of which is said as `ROUND` and
/// its number: a session that lasts, so the check can stop the daemon's driver while it runs.
/// `rounds` of 0 runs until stdin ends: a session as long as the check needs, ended by it.
pub fn run(rounds: u64, hello_after: Duration, pace: Duration) -> bool {
    let open_ended = rounds == 0;
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if open_ended {
        let ended = Arc::clone(&ended);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            ended.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    let rounds = if open_ended { u64::MAX } else { rounds };
    let (usb, path) = match open_and_claim(Duration::from_secs(60)) {
        Ok(claimed) => claimed,
        Err(error) => {
            say!("FAIL {error}");
            return false;
        }
    };
    let usb = Arc::new(usb);
    say!(
        "ok   host: the link's interface is claimed on {}",
        path.display()
    );

    let (client, shim) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            say!("FAIL host: socket pair: {error}");
            return false;
        }
    };
    let pongs = Arc::new(Pongs::default());
    let traffic = Arc::new(Traffic {
        start: Instant::now(),
        last_in_ms: std::sync::atomic::AtomicU64::new(0),
        last_out_ms: std::sync::atomic::AtomicU64::new(0),
    });
    // The device to the session, through the tap.
    {
        let usb = Arc::clone(&usb);
        let pongs = Arc::clone(&pongs);
        let traffic = Arc::clone(&traffic);
        let mut to_session = match shim.try_clone() {
            Ok(stream) => stream,
            Err(error) => {
                say!("FAIL host: socket: {error}");
                return false;
            }
        };
        std::thread::spawn(move || {
            let mut tap = Tap::new();
            let mut buffer = vec![0u8; TRANSFER];
            while let Ok(len) = usb.bulk_in(EP_IN, &mut buffer, 0) {
                traffic.last_in_ms.store(
                    traffic.now_ms().max(1),
                    std::sync::atomic::Ordering::Relaxed,
                );
                tap.watch(&buffer[..len], &pongs);
                if std::io::Write::write_all(&mut to_session, &buffer[..len]).is_err() {
                    break;
                }
            }
        });
    }
    // The session to the device.
    {
        let usb = Arc::clone(&usb);
        let traffic = Arc::clone(&traffic);
        let mut from_session = shim;
        std::thread::spawn(move || {
            let mut buffer = vec![0u8; TRANSFER];
            while let Ok(len) = std::io::Read::read(&mut from_session, &mut buffer) {
                if len == 0 || usb.bulk_out(EP_OUT, &buffer[..len], 30_000).is_err() {
                    break;
                }
                traffic.last_out_ms.store(
                    traffic.now_ms().max(1),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        });
    }

    let options = Options {
        roles: Roles::DEVICE,
        timeout: Duration::from_secs(30),
        patience: Patience::Within(Duration::from_secs(30)),
        ..Options::default()
    };
    std::thread::sleep(hello_after);
    let mut session = match Session::over_link(OwnedFd::from(client), "usb-host", options) {
        Ok(session) => session,
        Err(error) => {
            say!("FAIL host: the session's handshake: {error:?}");
            return false;
        }
    };
    let welcomed = session.welcomed().clone();
    say!(
        "ok   host session up: welcomed by node {:?}, session {}, heartbeat {:?}",
        welcomed.node.to_string(),
        welcomed.session,
        welcomed.heartbeat
    );

    let mut done = 0;
    // When the last pong came and the last ping went: said with any failure of the session, so
    // a loss tells whether the node went silent or the link refused a write.
    let mut last_pong = Instant::now();
    let mut last_ping = Instant::now();
    // Each round's ping-to-pong time in milliseconds, the last few said with a loss.
    let mut took_ms: Vec<u128> = Vec::new();
    let at_loss = |last_pong: Instant, last_ping: Instant, took_ms: &[u128]| {
        say!(
            "     host: at the loss: the last pong came {} ms before, the last ping went {} ms before, heartbeat {:?}",
            last_pong.elapsed().as_millis(),
            last_ping.elapsed().as_millis(),
            welcomed.heartbeat
        );
        say!(
            "     host: at the loss: bytes last came in {:?} ms before and went out {:?} ms before; the last rounds took {:?} ms; UDC {}",
            traffic.ago(&traffic.last_in_ms),
            traffic.ago(&traffic.last_out_ms),
            &took_ms[took_ms.len().saturating_sub(8)..],
            udc_states()
        );
    };
    for round in 0..rounds {
        if ended.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        done = round + 1;
        let now_ms = BASE + round;
        if let Err(error) = session.send(&Ping { now_ms }) {
            say!("FAIL host: ping {round} not sent: {error:?}");
            at_loss(last_pong, last_ping, &took_ms);
            return false;
        }
        last_ping = Instant::now();
        if !pace.is_zero() {
            say!("     {PING_SENT}{round}");
        }
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            // The session reads the link too: it answers the node's pings and keeps the heartbeat.
            if let Err(error) = session.next(Duration::from_millis(10)) {
                say!("FAIL host: the session failed at round {round}: {error:?}");
                at_loss(last_pong, last_ping, &took_ms);
                return false;
            }
            if pongs
                .seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&now_ms)
            {
                last_pong = Instant::now();
                took_ms.push(last_pong.duration_since(last_ping).as_millis());
                break;
            }
            if Instant::now() >= until {
                say!("FAIL host: no pong for ping {round}");
                at_loss(last_pong, last_ping, &took_ms);
                return false;
            }
        }
        if !pace.is_zero() {
            say!(
                "     {ROUND}{round} (pong after {} ms)",
                took_ms.last().copied().unwrap_or_default()
            );
            let next = Instant::now() + pace;
            while Instant::now() < next {
                if let Err(error) = session.next(Duration::from_millis(10)) {
                    say!("FAIL host: the session failed after round {round}: {error:?}");
                    at_loss(last_pong, last_ping, &took_ms);
                    return false;
                }
            }
        }
    }
    say!("ok   host: {done} ping and pong round trips with the node");
    true
}

/// A vendor control request, IN, to the link's interface (which the function behind it,
/// FunctionFS, hands its daemon as a setup event), sent once: how long the host waited for its
/// end, and what that end was. The interface must not be claimed by another file of the host's.
pub fn control_request(timeout_ms: u32) -> Result<(Duration, std::io::Result<usize>), String> {
    let path = find_device(Duration::from_secs(10)).ok_or("the host sees the gadget on the bus")?;
    let usb =
        UsbfsFile::open(&path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let setup = ControlSetup {
        // IN, vendor, interface.
        request_type: 0xc1,
        request: 0x4c,
        value: 0,
        index: u16::from(LINK_INTERFACE),
    };
    let mut answer = [0u8; 8];
    let sent = Instant::now();
    let got = usb.control_in(setup, &mut answer, timeout_ms);
    Ok((sent.elapsed(), got))
}

/// Decodes the frames of the IN direction as they pass, and notes the pongs.
struct Tap {
    decoder: Box<StreamDecoder<1024>>,
}

impl Tap {
    fn new() -> Self {
        Self {
            decoder: Box::new(StreamDecoder::new()),
        }
    }

    fn watch(&mut self, bytes: &[u8], pongs: &Pongs) {
        let mut at = 0;
        while at < bytes.len() {
            let (used, pushed) = self.decoder.push_slice(&bytes[at..]);
            if used == 0 {
                break;
            }
            at += used;
            if let Ok(Some(frame)) = pushed
                && frame.kind() == kind::PONG
                && let Ok(pong) = Pong::decode(frame.payload())
            {
                pongs
                    .seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(pong.now_ms);
            }
        }
    }
}

/// Linux's `ENODEV`: the device is gone (it re-enumerated, or was unplugged) when it is used.
const ENODEV: i32 = 19;
/// How many times the host finds the gadget again after its path vanished, before it gives up. A
/// bounce re-enumerates the gadget once or twice; a path that keeps vanishing is a fault, not a race.
const REFINDS: u32 = 20;

/// Whether `error`, from opening or claiming a path the host found, means the device went away
/// between the find and the use: the path is gone (`ENOENT`) or the device is (`ENODEV`). Those are the
/// only errors a re-find answers. Any other error (a permission, a busy interface) is a failure.
fn vanished(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(ENODEV)
}

/// Finds the gadget, opens it and claims the link's interface. A bounce re-enumerates the gadget, so a
/// path found a moment ago can vanish before it is opened or claimed: that is waited out by finding
/// the gadget again (the scan waits for the bus to show it), up to [`REFINDS`] times and `within` in
/// all. Anything else fails at once.
fn open_and_claim(within: Duration) -> Result<(UsbfsFile, PathBuf), String> {
    let until = Instant::now() + within;
    claim_with(
        || find_device(until.saturating_duration_since(Instant::now())),
        UsbfsFile::open,
        |usb| usb.claim_interface(LINK_INTERFACE),
    )
}

/// [`open_and_claim`] with the find, open and claim as steps, so the race is tested without a bus.
fn claim_with<T>(
    mut find: impl FnMut() -> Option<PathBuf>,
    mut open: impl FnMut(&std::path::Path) -> std::io::Result<T>,
    mut claim: impl FnMut(&T) -> std::io::Result<()>,
) -> Result<(T, PathBuf), String> {
    let mut refinds = 0;
    loop {
        let path = find().ok_or("the host sees the gadget on the bus")?;
        let attempt = open(&path).and_then(|usb| claim(&usb).map(|()| usb));
        match attempt {
            Ok(usb) => return Ok((usb, path)),
            Err(error) if vanished(&error) => {
                refinds += 1;
                if refinds > REFINDS {
                    return Err(format!(
                        "{} vanished {refinds} times while the host claimed it: giving up",
                        path.display()
                    ));
                }
            }
            Err(error) => {
                return Err(format!(
                    "open {} and claim the link's interface: {error}",
                    path.display()
                ));
            }
        }
    }
}

/// The gadget on the bus by the identity `contracts/usb-link.toml` gives.
fn find_device(within: Duration) -> Option<PathBuf> {
    let (vendor, product) = crate::identity();
    let until = Instant::now() + within;
    loop {
        if let Some(path) = scan(&format!("{vendor:04x}"), &format!("{product:04x}")) {
            return Some(path);
        }
        if Instant::now() >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn scan(vendor: &str, product: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir("/sys/bus/usb/devices").ok()?.flatten() {
        let dir = entry.path();
        let text = |name: &str| {
            std::fs::read_to_string(dir.join(name))
                .ok()
                .map(|s| s.trim().to_string())
        };
        if text("idVendor").as_deref() != Some(vendor)
            || text("idProduct").as_deref() != Some(product)
        {
            continue;
        }
        let bus: u32 = text("busnum")?.parse().ok()?;
        let dev: u32 = text("devnum")?.parse().ok()?;
        let path = PathBuf::from(format!("/dev/bus/usb/{bus:03}/{dev:03}"));
        if path.exists() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Error, ErrorKind};

    fn gone() -> Error {
        Error::from(ErrorKind::NotFound)
    }

    fn unplugged() -> Error {
        Error::from_raw_os_error(ENODEV)
    }

    fn found() -> Option<PathBuf> {
        Some(PathBuf::from("/dev/bus/usb/001/014"))
    }

    /// A race at open: the path vanishes after the find; the host finds it again and claims it.
    #[test]
    fn host_finds_the_gadget_again_when_its_path_vanishes_on_open() {
        let opens = Cell::new(0);
        let finds = Cell::new(0);
        let result = claim_with(
            || {
                finds.set(finds.get() + 1);
                found()
            },
            |_| {
                opens.set(opens.get() + 1);
                if opens.get() == 1 {
                    Err(gone())
                } else {
                    Ok(())
                }
            },
            |()| Ok(()),
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!((finds.get(), opens.get()), (2, 2));
    }

    /// A race at claim: the device re-enumerated (`ENODEV`) after it was opened; the host finds it again.
    #[test]
    fn host_finds_the_gadget_again_when_it_is_gone_at_claim() {
        let claims = Cell::new(0);
        let finds = Cell::new(0);
        let result = claim_with(
            || {
                finds.set(finds.get() + 1);
                found()
            },
            |_| Ok(()),
            |()| {
                claims.set(claims.get() + 1);
                if claims.get() == 1 {
                    Err(unplugged())
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!((finds.get(), claims.get()), (2, 2));
    }

    /// Any other error is the failure it is: no re-find, no retry (a busy interface is not a race).
    #[test]
    fn a_busy_interface_at_claim_fails_at_once() {
        let finds = Cell::new(0);
        let result: Result<((), PathBuf), String> = claim_with(
            || {
                finds.set(finds.get() + 1);
                found()
            },
            |_| Ok(()),
            |()| Err(Error::from_raw_os_error(16)),
        );
        let message = result.expect_err("busy must fail");
        assert!(message.contains("claim the link's interface"), "{message}");
        assert_eq!(finds.get(), 1);
    }

    /// A permission error at open fails at once too.
    #[test]
    fn a_permission_error_at_open_fails_at_once() {
        let finds = Cell::new(0);
        let result: Result<((), PathBuf), String> = claim_with(
            || {
                finds.set(finds.get() + 1);
                found()
            },
            |_| Err(Error::from(ErrorKind::PermissionDenied)),
            |()| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(finds.get(), 1);
    }

    /// A path that never settles is given up after the bound, not looped on for ever.
    #[test]
    fn a_path_that_keeps_vanishing_is_given_up_after_the_bound() {
        let opens = Cell::new(0);
        let result: Result<((), PathBuf), String> = claim_with(
            found,
            |_| {
                opens.set(opens.get() + 1);
                Err(gone())
            },
            |()| Ok(()),
        );
        let message = result.expect_err("must give up");
        assert!(message.contains("giving up"), "{message}");
        assert_eq!(opens.get(), REFINDS + 1);
    }
}
