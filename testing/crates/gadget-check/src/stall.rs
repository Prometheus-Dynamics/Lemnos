//! A stopped IN path, stood in for on the dummy controller: the board's controller stays configured,
//! no unbind comes, and nothing the board sends reaches the host, while the host goes on sending.
//! On the reference board's controller that is a wedge nothing reports. Here the host side makes
//! it: it takes the NCM pair from the host's `cdc_ncm` driver over usbfs, selects the data
//! interface's alternate setting 1 (the board's interface gets carrier, as with a real host), sends
//! a frame on the bulk OUT endpoint each second, and never reads the bulk IN endpoint. The board's
//! IN transfers then never complete, which is what the board sees on a wedge.
//!
//! Run on the link's daemon (`lemnos-orion-link-check`, which leaves it running, its gadget with
//! the default composition, NCM included). The checks:
//!
//! 1. the board's interface has carrier;
//! 2. the gadget's stall watch takes it down, its reason naming the stopped IN path, with the
//!    record in the daemon's log;
//! 3. the gadget is enabled again with no restart: the host sees the device go and come back
//!    configured;
//! 4. on the new enumeration the host's `cdc_ncm` driver binds again, with its interface down: it
//!    reads nothing and sends nothing, and the gadget stays up (a quiet host is never judged);
//! 5. the Orion link comes back with no restart of anything: the link's bridge held the bulk pair
//!    through the stall, with the comm core holding its copies, as on the board where the stall
//!    left the gadget refused ("the FunctionFS instance is still held") until a power cycle. The
//!    gadget is restarted with its session kept, the hold ends, the bridge offers the pair again
//!    once the host has configured the gadget, and a host session over the link is up with round
//!    trips.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lemnos_client::Session;
use lemnos_linux_sys::usbfs::UsbfsFile;

use crate::{GADGET_DIR, daemon, poison};

const SOCKET: &str = "/run/lemnos-link/lemnosd.sock";
const DEVICE: &str = "/sys/bus/usb/devices/1-1";
const BOARD_IF: &str = "/sys/class/net/lemnos0";
/// Words of the gadget's reason when its IN path stopped, written out here: shared with no driver
/// text.
const STOPPED: &str = "IN path stopped";
/// Words of the stall's record in the daemon's log.
const RECORD_SENT: &str = "IN path stall: packets sent";
const RECORD_COUNT: &str = "IN path stalls since the driver started";
/// How long the watch may take: three checks five seconds apart after the first, and one more.
const TAKEN_DOWN_WITHIN: Duration = Duration::from_secs(45);
/// How long the gadget must stay up under a host whose interface is down: more than three checks.
const QUIET_FOR: Duration = Duration::from_secs(25);

pub fn run() -> bool {
    let mut failures = 0;
    let mut check = |ok: bool, what: &str| {
        say!("{} stall: {what}", if ok { "ok  " } else { "FAIL" });
        failures += usize::from(!ok);
        ok
    };
    let mut session = match Session::connect(Path::new(SOCKET), "stall-check") {
        Ok(session) => session,
        Err(error) => {
            check(false, &format!("connect to the link's daemon: {error:?}"));
            return false;
        }
    };
    let bound = daemon::wait_for_device(
        &mut session,
        "gadget",
        Duration::from_secs(20),
        |_, _, _| daemon::enabled(),
    );
    check(
        bound == Ok(true) && Path::new(GADGET_DIR).join("functions/ncm.usb0").is_dir(),
        &format!("the link's gadget is bound with its network function ({bound:?})"),
    );
    // The board's image brings its network interface up; the link check does too, in a full run.
    // Without it the function queues no OUT transfers and the interface has no carrier to read.
    let up = set_up("lemnos0");
    check(
        up.is_ok(),
        &format!("the board's interface is up, as the board's image sets it ({up:?})"),
    );
    let log = poison::daemon_stderr();
    check(log.is_some(), "the daemon's log is read");
    let log = log.unwrap_or_default();

    // The host enumerates the gadget on its own time after the bind: wait for the pair, bounded.
    daemon::wait_until(Duration::from_secs(20), || NcmPair::find().is_some());
    let Some(pair) = NcmPair::find() else {
        say!(
            "     stall: the host shows {:?}",
            fs::read_dir(DEVICE).map(|d| d
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("1-1:"))
                .map(|n| {
                    let attr = |a: &str| read(&format!("{DEVICE}/{n}/{a}"));
                    format!(
                        "{n} class {} subclass {}",
                        attr("bInterfaceClass"),
                        attr("bInterfaceSubClass")
                    )
                })
                .collect::<Vec<_>>())
        );
        check(false, "the host sees the device's NCM pair");
        return false;
    };
    let devnum = read(&format!("{DEVICE}/devnum"));
    say!("     stall: device {devnum} {pair:?}");
    let host = match pair.take() {
        Ok(host) => host,
        Err(error) => {
            check(
                false,
                &format!("the host takes the NCM pair over usbfs: {error}"),
            );
            return false;
        }
    };
    check(
        true,
        "the host takes the NCM pair from cdc_ncm, selects alternate setting 1, and never reads IN",
    );
    let carrier = daemon::wait_until(Duration::from_secs(10), || {
        read(&format!("{BOARD_IF}/carrier")) == "1"
    });
    check(carrier, "the board's interface has carrier");

    let started = Instant::now();
    let sends = host.send_until(started + TAKEN_DOWN_WITHIN, &devnum);
    let stopped =
        daemon::wait_for_device(&mut session, "gadget", TAKEN_DOWN_WITHIN, |_, _, reason| {
            reason.contains(STOPPED)
        });
    say!(
        "     stall: after {} ms, {} frames sent; board counters {}",
        started.elapsed().as_millis(),
        sends.sent(),
        counters()
    );
    check(
        stopped == Ok(true),
        &format!(
            "the stall watch takes the gadget down, its reason naming the stopped IN path ({stopped:?})"
        ),
    );
    check(
        sends.sent() > 0,
        "the host sent frames on OUT while it never read IN",
    );
    let recorded = daemon::wait_until(Duration::from_secs(5), || {
        let text = text_of(&log);
        text.contains(RECORD_SENT) && text.contains(RECORD_COUNT)
    });
    for line in text_of(&log).lines().filter(|l| l.contains("IN path")) {
        say!("     stall: daemon: {line}");
    }
    check(recorded, "the daemon's log has the stall's record");
    sends.stop();
    drop(host);

    // The gadget is enabled again by the driver's backoff: the host sees the device come back,
    // with a new address, configured.
    let back = daemon::wait_until(Duration::from_secs(30), || {
        let now = read(&format!("{DEVICE}/devnum"));
        !now.is_empty() && now != devnum && read(&format!("{DEVICE}/bConfigurationValue")) == "1"
    });
    let again = read(&format!("{DEVICE}/devnum"));
    check(
        back && daemon::enabled(),
        &format!(
            "the gadget is enabled again with no restart: the host enumerates it again (device {devnum} then {again})"
        ),
    );

    // The host's driver binds the new enumeration, its interface down: nothing read, nothing sent.
    let driver = daemon::wait_until(Duration::from_secs(10), || {
        NcmPair::find().is_some_and(|p| p.driver().as_deref() == Some("cdc_ncm"))
    });
    check(
        driver,
        "the host's cdc_ncm driver binds the new enumeration",
    );
    let stalls_before = text_of(&log).matches(RECORD_COUNT).count();
    let quiet = Instant::now();
    let mut kept = true;
    while quiet.elapsed() < QUIET_FOR {
        std::thread::sleep(Duration::from_millis(200));
        if read(&format!("{DEVICE}/devnum")) != again {
            kept = false;
            break;
        }
    }
    let stalls_after = text_of(&log).matches(RECORD_COUNT).count();
    say!(
        "     stall: board counters {}, host device {}",
        counters(),
        read(&format!("{DEVICE}/devnum"))
    );
    check(
        kept && stalls_after == stalls_before && daemon::enabled(),
        &format!(
            "a host whose interface is down keeps the gadget up for {} s (no stall judged)",
            QUIET_FOR.as_secs()
        ),
    );
    // The Orion link: the bridge's new offer reaches the comm core, and a host session runs over it.
    // A host session started before the offer has no link to find, so a few tries are allowed.
    let until = Instant::now() + LINK_BACK_WITHIN;
    let mut link_back = false;
    while !link_back && Instant::now() < until {
        link_back = std::process::Command::new(LINK_CHECK)
            .args(["host", "3"])
            .status()
            .is_ok_and(|status| status.success());
        if !link_back {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    check(
        link_back,
        "the Orion link is back after the stall with no restart: a host session over it is up, with round trips",
    );
    check(
        session
            .list()
            .is_ok_and(|entries| entries.iter().any(|e| e.name == "identity")),
        "the daemon keeps serving",
    );
    failures == 0
}

/// The link check's binary, whose `host N` role is a host session over the Orion link.
const LINK_CHECK: &str = "/lemnos-orion-link-check";
/// How long the link may take to come back after the gadget is enabled again: the bridge's wait
/// before it takes the pair again, the offer, and the host session's own handshake.
const LINK_BACK_WITHIN: Duration = Duration::from_secs(40);

/// Sets interface `name` up: one routing netlink request, `RTM_NEWLINK` with `IFF_UP`.
fn set_up(name: &str) -> std::io::Result<()> {
    const RTM_NEWLINK: u16 = 16;
    const NLM_F_REQUEST: u16 = 0x1;
    const NLM_F_ACK: u16 = 0x4;
    const NLMSG_ERROR: u16 = 2;
    const IFF_UP: u32 = 1;
    use std::os::fd::AsFd;
    let index = lemnos_linux_sys::tcp::interface_index(name)?;
    let mut message = Vec::with_capacity(32);
    message.extend_from_slice(&32u32.to_ne_bytes());
    message.extend_from_slice(&RTM_NEWLINK.to_ne_bytes());
    message.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    message.extend_from_slice(&1u32.to_ne_bytes());
    message.extend_from_slice(&0u32.to_ne_bytes());
    message.extend_from_slice(&[0, 0, 0, 0]);
    message.extend_from_slice(&index.to_ne_bytes());
    message.extend_from_slice(&IFF_UP.to_ne_bytes());
    message.extend_from_slice(&IFF_UP.to_ne_bytes());
    let socket = lemnos_linux_sys::guest::route_socket()?;
    lemnos_linux_sys::guest::send(socket.as_fd(), &message)?;
    let mut answer = [0u8; 1024];
    let n = lemnos_linux_sys::guest::read(socket.as_fd(), &mut answer)?;
    let kind = u16::from_ne_bytes([answer[4], answer[5]]);
    let error = i32::from_ne_bytes([answer[16], answer[17], answer[18], answer[19]]);
    match (n >= 20, kind, error) {
        (true, NLMSG_ERROR, 0) => Ok(()),
        (true, NLMSG_ERROR, error) => Err(std::io::Error::from_raw_os_error(-error)),
        _ => Err(std::io::Error::other(
            "the kernel's answer is not an acknowledgement",
        )),
    }
}

fn read(path: &str) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn text_of(log: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&log.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
}

/// The board interface's counters, as the daemon's user reads them.
fn counters() -> String {
    let stat = |name: &str| read(&format!("{BOARD_IF}/statistics/{name}"));
    format!(
        "carrier {} tx {} rx {} tx_errors {} tx_dropped {}",
        read(&format!("{BOARD_IF}/carrier")),
        stat("tx_packets"),
        stat("rx_packets"),
        stat("tx_errors"),
        stat("tx_dropped")
    )
}

/// The device's NCM pair as the host sees it in sysfs.
#[derive(Debug)]
struct NcmPair {
    control: u8,
    data: u8,
    control_dir: PathBuf,
    data_dir: PathBuf,
}

impl NcmPair {
    fn find() -> Option<Self> {
        let (mut control, mut data) = (None, None);
        for entry in fs::read_dir(DEVICE).ok()?.flatten() {
            let dir = entry.path();
            let attr = |name: &str| read(&dir.join(name).to_string_lossy());
            if !entry.file_name().to_string_lossy().starts_with("1-1:") {
                continue;
            }
            let number = u8::from_str_radix(&attr("bInterfaceNumber"), 16).ok()?;
            match (
                attr("bInterfaceClass").as_str(),
                attr("bInterfaceSubClass").as_str(),
            ) {
                ("02", "0d") => control = Some((number, dir)),
                ("0a", _) => data = Some((number, dir)),
                _ => {}
            }
        }
        let ((control, control_dir), (data, data_dir)) = (control?, data?);
        Some(Self {
            control,
            data,
            control_dir,
            data_dir,
        })
    }

    fn driver(&self) -> Option<String> {
        fs::read_link(self.control_dir.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    }

    /// Takes the pair from the host's driver, selects the data interface's alternate setting 1, and
    /// finds its bulk OUT endpoint.
    fn take(&self) -> Result<Host, String> {
        let bus: u32 = read(&format!("{DEVICE}/busnum"))
            .parse()
            .map_err(|_| "busnum")?;
        let dev: u32 = read(&format!("{DEVICE}/devnum"))
            .parse()
            .map_err(|_| "devnum")?;
        let usb = UsbfsFile::open(Path::new(&format!("/dev/bus/usb/{bus:03}/{dev:03}")))
            .map_err(|e| format!("open: {e}"))?;
        for number in [self.control, self.data] {
            usb.detach_kernel_driver(number)
                .map_err(|e| format!("detach interface {number}: {e}"))?;
        }
        for number in [self.control, self.data] {
            usb.claim_interface(number)
                .map_err(|e| format!("claim interface {number}: {e}"))?;
        }
        usb.set_interface(self.data, 1)
            .map_err(|e| format!("alternate setting 1: {e}"))?;
        let out = fs::read_dir(&self.data_dir)
            .map_err(|e| format!("endpoints: {e}"))?
            .flatten()
            .find_map(|entry| {
                let dir = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let address = u8::from_str_radix(name.strip_prefix("ep_")?, 16).ok()?;
                (read(&dir.join("type").to_string_lossy()) == "Bulk"
                    && read(&dir.join("direction").to_string_lossy()) == "out")
                    .then_some(address)
            })
            .ok_or("no bulk OUT endpoint on alternate setting 1")?;
        Ok(Host {
            usb: Arc::new(usb),
            out,
        })
    }
}

/// The host side: holds the pair, sends, never reads.
struct Host {
    usb: Arc<UsbfsFile>,
    out: u8,
}

/// The sending thread's handle.
struct Sends {
    sent: Arc<Mutex<(u32, bool)>>,
}

impl Sends {
    fn sent(&self) -> u32 {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    fn stop(&self) {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
    }
}

impl Host {
    /// Sends one NTB with one frame each second on OUT, until `until`, the device goes, or
    /// [`Sends::stop`].
    fn send_until(&self, until: Instant, devnum: &str) -> Sends {
        let sent = Arc::new(Mutex::new((0u32, false)));
        let (usb, out, counted, devnum) = (
            Arc::clone(&self.usb),
            self.out,
            Arc::clone(&sent),
            devnum.to_string(),
        );
        std::thread::spawn(move || {
            let block = ntb();
            let mut sequence = 0u16;
            while Instant::now() < until
                && !counted.lock().unwrap_or_else(PoisonError::into_inner).1
                && read(&format!("{DEVICE}/devnum")) == devnum
            {
                let mut block = block;
                block[6..8].copy_from_slice(&sequence.to_le_bytes());
                sequence = sequence.wrapping_add(1);
                if usb.bulk_out(out, &block, 1000).is_ok() {
                    counted.lock().unwrap_or_else(PoisonError::into_inner).0 += 1;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        Sends { sent }
    }
}

/// One NTB16 with one Ethernet frame: the 12-byte transfer header, the 16-byte datagram pointer
/// table (one entry and the zero entry), and a 60-byte broadcast frame of a local experimental
/// type, which the board's interface counts as received and its stack drops.
fn ntb() -> [u8; 88] {
    let mut b = [0u8; 88];
    b[0..4].copy_from_slice(b"NCMH");
    b[4..6].copy_from_slice(&12u16.to_le_bytes());
    b[8..10].copy_from_slice(&88u16.to_le_bytes());
    b[10..12].copy_from_slice(&12u16.to_le_bytes());
    b[12..16].copy_from_slice(b"NCM0");
    b[16..18].copy_from_slice(&16u16.to_le_bytes());
    b[20..22].copy_from_slice(&28u16.to_le_bytes());
    b[22..24].copy_from_slice(&60u16.to_le_bytes());
    b[28..34].copy_from_slice(&[0xff; 6]);
    b[34..40].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x01]);
    b[40..42].copy_from_slice(&0x88b5u16.to_be_bytes());
    b
}
