//! The checks of `testing/board-runs/D11.md`, one line each. Nothing here prints. The checks never
//! unbind a kernel driver and never reset the device: a claim on an interface a driver holds is
//! refused by the kernel, and that refusal is what check 3 looks for.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lemnos_hal::blocks::{ControlSetup, IsoPacket, UsbDeviceId, UsbDeviceInfo, UsbSpeed};
use lemnos_hal::{ErrorKind, UsbDevice, UsbHost};
use lemnos_measure::test_alloc::allocations;

use crate::descr::{self, Configuration, Endpoint, Interface};

/// Packets per isochronous call (check 6).
const ISO_PACKETS: u16 = 32;
/// Transfers the isochronous ring queues.
const ISO_TRANSFERS: u8 = 8;
/// The wait for an ordinary transfer.
const WAIT: Duration = Duration::from_millis(500);
/// A call given a zero or sub-millisecond timeout must return within this (check 8).
const PROMPT: Duration = Duration::from_millis(20);
/// How long check 7a waits for the device to be pulled.
const UNPLUG_WAIT: Duration = Duration::from_secs(30);
/// Timeouts in a row that mean the stream has stopped.
const STOPPED_AFTER: u32 = 3;

const HEAD_1: &str = "check 1 enumerate";
const HEAD_2: &str = "check 2 descriptors";
const HEAD_3: &str = "check 3 claims";
const HEAD_4A: &str = "check 4a control-in";
const HEAD_4B: &str = "check 4b control-out refusal";
const HEAD_5: &str = "check 5 bulk and interrupt";
const HEAD_6: &str = "check 6 isochronous";
const HEAD_7B: &str = "check 7b short timeout";
const HEAD_8: &str = "check 8 timeouts";
const HEAD_7A: &str = "check 7a unplug";
const HEAD_7C: &str = "check 7c URB held past grace";

/// What one check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Fail,
    Skip,
}

/// One check's line: its head, its status and the evidence (or the reason for a skip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub head: &'static str,
    pub status: Status,
    pub text: String,
}

impl Line {
    fn ok(head: &'static str, text: impl Into<String>) -> Self {
        Self {
            head,
            status: Status::Ok,
            text: text.into(),
        }
    }

    fn fail(head: &'static str, text: impl Into<String>) -> Self {
        Self {
            head,
            status: Status::Fail,
            text: text.into(),
        }
    }

    fn skip(head: &'static str, text: impl Into<String>) -> Self {
        Self {
            head,
            status: Status::Skip,
            text: text.into(),
        }
    }

    fn verdict(head: &'static str, failed: bool, text: String) -> Self {
        if failed {
            Self::fail(head, text)
        } else {
            Self::ok(head, text)
        }
    }
}

/// What to run, and against which device.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The device's bus-port name in sysfs, such as `1-4` or `1-1.2`.
    pub busport: String,
    /// The sysfs root (`/sys/bus/usb/devices`, or a fixture).
    pub sys_root: PathBuf,
    /// Enumeration, descriptors and control-in only: no claim, no bulk, no stream, no timeout run.
    pub read_only: bool,
    /// The isochronous IN endpoint to stream from, when the device has more than one.
    pub iso_endpoint: Option<u8>,
    /// Calls of check 6's sustained run.
    pub iso_calls: u32,
    /// `(bulk OUT, bulk IN)` of a loopback device: check 5 sends a pattern and reads it back.
    pub loopback: Option<(u8, u8)>,
    /// Check 7a: the operator pulls the device while the stream runs.
    pub unplug: bool,
}

impl Plan {
    fn device_dir(&self) -> PathBuf {
        self.sys_root.join(&self.busport)
    }
}

/// The timing findings check 8 reports, kept from the checks that made the calls.
#[derive(Debug, Default)]
struct Timing {
    notes: Vec<String>,
    failed: bool,
    ran: bool,
}

impl Timing {
    fn record(&mut self, what: &str, result: &str, took: Duration, good: bool) {
        self.ran = true;
        self.failed |= !good || took > PROMPT;
        self.notes.push(format!(
            "{what}: {result} in {:.2} ms",
            took.as_secs_f64() * 1e3
        ));
    }
}

/// Runs every check against the device in `host`. `unplug` is what check 7a calls to ask for the
/// device to be pulled: it prints the request on the board, and the rehearsal pulls it itself.
pub fn run<H>(
    host: &mut H,
    plan: &Plan,
    unplug: &mut dyn FnMut(),
    stream_started: &mut dyn FnMut(),
) -> Vec<Line>
where
    H: UsbHost<Error = ErrorKind>,
{
    let mut lines = Vec::new();
    let id = match target_id(&plan.device_dir()) {
        Ok(id) => id,
        Err(reason) => {
            lines.push(Line::fail(HEAD_1, reason));
            skip_from(&mut lines, 1, "the device is not readable in sysfs");
            return lines;
        }
    };
    let (line, info) = enumerate(host, plan, id);
    lines.push(line);
    let Some(info) = info else {
        skip_from(&mut lines, 2, "the device is not listed");
        return lines;
    };
    let mut device = match host.open(id) {
        Ok(device) => device,
        Err(error) => {
            lines.push(Line::fail(
                HEAD_2,
                format!("open {}: {error:?}", plan.busport),
            ));
            skip_from(&mut lines, 3, "the device did not open");
            return lines;
        }
    };
    let (line, active) = descriptors(&mut device, plan);
    lines.push(line);
    let Some(config) = active else {
        skip_from(&mut lines, 3, "no active configuration to act on");
        return lines;
    };
    let mut timing = Timing::default();
    let (line, free) = claims(&mut device, plan, &config);
    lines.push(line);
    lines.push(control_in(&mut device, info));
    lines.push(control_out_refused(&mut device, plan));
    lines.push(bulk_and_interrupt(
        &mut device,
        plan,
        &config,
        &free,
        &mut timing,
    ));
    let (iso_lines, stream) = isochronous(&mut device, plan, &config, &mut timing, stream_started);
    lines.extend(iso_lines);
    lines.push(short_timeout(&mut device, plan, stream.as_ref()));
    lines.push(timing_line(&mut device, plan, &mut timing));
    lines.push(unplug_check(&mut device, plan, unplug, stream));
    lines.push(grace_skip());
    lines
}

/// Skips every check from `first` (by number) on, with `reason`.
fn skip_from(lines: &mut Vec<Line>, first: u8, reason: &str) {
    let heads = [
        (1, HEAD_1),
        (2, HEAD_2),
        (3, HEAD_3),
        (4, HEAD_4A),
        (5, HEAD_5),
        (6, HEAD_6),
        (7, HEAD_7B),
        (8, HEAD_8),
        (9, HEAD_7A),
        (10, HEAD_7C),
    ];
    for (number, head) in heads {
        if number >= first && !lines.iter().any(|l| l.head == head) {
            lines.push(Line::skip(head, reason));
        }
    }
}

fn attr(dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(dir.join(name))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// The device's bus and address, from its sysfs directory.
fn target_id(dir: &Path) -> Result<UsbDeviceId, String> {
    let number = |name: &str| -> Result<u8, String> {
        attr(dir, name)
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|&n| n != 0)
            .ok_or_else(|| {
                format!(
                    "{}: {name} is missing or not a usable number",
                    dir.display()
                )
            })
    };
    Ok(UsbDeviceId {
        bus: number("busnum")?,
        address: number("devnum")?,
    })
}

/// How many entries of the sysfs root are root hubs (`usbN`).
fn root_hubs(sys_root: &Path) -> usize {
    fs::read_dir(sys_root).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|e| e.file_name().as_encoded_bytes().starts_with(b"usb"))
            .count()
    })
}

fn enumerate<H: UsbHost<Error = ErrorKind>>(
    host: &mut H,
    plan: &Plan,
    id: UsbDeviceId,
) -> (Line, Option<UsbDeviceInfo>) {
    let blank = UsbDeviceInfo {
        id,
        vendor: 0,
        product: 0,
        class: 0,
        speed: UsbSpeed::Unknown,
    };
    let mut out = vec![blank; 256];
    let total = match host.enumerate(&mut out) {
        Ok(total) => total,
        Err(error) => return (Line::fail(HEAD_1, format!("enumerate: {error:?}")), None),
    };
    let listed = &out[..total.min(out.len())];
    let hubs = root_hubs(&plan.sys_root);
    let root_entries = listed.iter().filter(|d| d.id.address == 1).count();
    let target = listed
        .iter()
        .copied()
        .find(|d| d.id.bus == id.bus && d.id.address == id.address);
    let mut problems = Vec::new();
    if total > out.len() {
        problems.push(format!("{total} listed, more than the {} held", out.len()));
    }
    if root_entries > 0 {
        problems.push(format!("{root_entries} root hub entr(ies) listed"));
    }
    let Some(found) = target else {
        problems.push(format!("{} is not among them", plan.busport));
        return (Line::fail(HEAD_1, problems.join("; ")), None);
    };
    let text = format!(
        "{total} listed, {hubs} root hub(s) left out; {} is {:04x}:{:04x} class {:02x} {:?} bus {} address {}",
        plan.busport,
        found.vendor,
        found.product,
        found.class,
        found.speed,
        found.id.bus,
        found.id.address
    );
    (
        Line::verdict(
            HEAD_1,
            !problems.is_empty(),
            if problems.is_empty() {
                text
            } else {
                problems.join("; ")
            },
        ),
        Some(found),
    )
}

/// Check 2: the configurations the device serves, against sysfs's raw `descriptors`, and the index
/// past the last one. Returns the active configuration, parsed.
fn descriptors<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
) -> (Line, Option<Configuration>) {
    let raw = match fs::read(plan.device_dir().join("descriptors")) {
        Ok(raw) if raw.len() >= 18 => raw,
        Ok(_) => {
            return (
                Line::fail(
                    HEAD_2,
                    "sysfs descriptors is shorter than a device descriptor",
                ),
                None,
            );
        }
        Err(error) => {
            return (
                Line::fail(HEAD_2, format!("sysfs descriptors: {error}")),
                None,
            );
        }
    };
    let configs = raw[17];
    let active_value =
        attr(&plan.device_dir(), "bConfigurationValue").and_then(|v| v.parse::<u8>().ok());
    let mut buf = vec![0u8; usize::from(u16::MAX)];
    let mut problems = Vec::new();
    let mut active = None;
    let mut lengths = Vec::new();
    for index in 0..configs {
        let n = match device.config_descriptor(index, &mut buf) {
            Ok(n) => n,
            Err(error) => {
                return (
                    Line::fail(HEAD_2, format!("config_descriptor({index}): {error:?}")),
                    None,
                );
            }
        };
        lengths.push(n);
        let Some((start, total)) = descr::config_span(&raw, index) else {
            return (
                Line::fail(HEAD_2, format!("sysfs has no configuration {index}")),
                None,
            );
        };
        let expected = &raw[start..start + total];
        let got = &buf[..n];
        if got != expected {
            let at = got
                .iter()
                .zip(expected)
                .position(|(a, b)| a != b)
                .unwrap_or(got.len().min(expected.len()));
            problems.push(format!("config {index} differs from sysfs at byte {at}"));
        }
        match descr::parse(got) {
            Ok(config) if Some(config.value) == active_value => active = Some(config),
            Ok(_) => {}
            Err(reason) => problems.push(format!("config {index}: {reason}")),
        }
    }
    match device.config_descriptor(configs, &mut buf) {
        Err(ErrorKind::NotFound) => {}
        other => problems.push(format!("index {configs} gave {other:?}, not NotFound")),
    }
    if active_value.is_some() && active.is_none() {
        problems.push("the active configuration is not among those served".to_owned());
    }
    let head_bytes: Vec<String> = raw[18..raw.len().min(26)]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let text = format!(
        "{configs} configuration(s), config 0 {} bytes, equal to sysfs descriptors: {}; index {configs} NotFound; active configuration {active_value:?}; config 0 starts {}",
        lengths.first().copied().unwrap_or(0),
        !problems.iter().any(|p| p.starts_with("config 0 differs")),
        head_bytes.join(" ")
    );
    (
        Line::verdict(
            HEAD_2,
            !problems.is_empty(),
            if problems.is_empty() {
                text
            } else {
                problems.join("; ")
            },
        ),
        active,
    )
}

/// The interface numbers of a configuration, each once, in order.
fn interface_numbers(config: &Configuration) -> Vec<u8> {
    let mut numbers: Vec<u8> = Vec::new();
    for interface in &config.interfaces {
        if !numbers.contains(&interface.number) {
            numbers.push(interface.number);
        }
    }
    numbers
}

/// The kernel driver bound to an interface, from its sysfs entry, if one is.
fn driver_of(plan: &Plan, config: &Configuration, number: u8) -> Option<String> {
    let dir = plan
        .sys_root
        .join(format!("{}:{}.{}", plan.busport, config.value, number));
    if !dir.join("driver").exists() {
        return None;
    }
    let name = fs::read_link(dir.join("driver"))
        .ok()
        .and_then(|target| target.file_name().map(|n| n.to_string_lossy().into_owned()));
    Some(name.unwrap_or_else(|| "a driver".to_owned()))
}

/// Check 3: claim each interface. One a kernel driver holds must refuse with `Busy`, and one with
/// no driver must be claimed and released. Returns the interfaces with no driver.
fn claims<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
    config: &Configuration,
) -> (Line, Vec<u8>) {
    if plan.read_only {
        return (
            Line::skip(HEAD_3, "--read-only: no claims are made"),
            Vec::new(),
        );
    }
    let mut parts = Vec::new();
    let mut problems = 0;
    let mut free = Vec::new();
    for number in interface_numbers(config) {
        let driver = driver_of(plan, config, number);
        let claim = device.claim_interface(number);
        match (driver, claim) {
            (Some(name), Err(ErrorKind::Busy)) => {
                parts.push(format!("if{number} held by {name}: Busy"))
            }
            (Some(name), Ok(())) => {
                problems += 1;
                let _ = device.release_interface(number);
                parts.push(format!("if{number} held by {name} but the claim succeeded"));
            }
            (Some(name), Err(error)) => {
                problems += 1;
                parts.push(format!(
                    "if{number} held by {name}: claim gave {error:?}, not Busy"
                ));
            }
            (None, Ok(())) => match device.release_interface(number) {
                Ok(()) => {
                    free.push(number);
                    parts.push(format!("if{number} free: claimed and released"));
                }
                Err(error) => {
                    problems += 1;
                    parts.push(format!("if{number} claimed, release gave {error:?}"));
                }
            },
            (None, Err(error)) => {
                problems += 1;
                parts.push(format!(
                    "if{number} has no driver but the claim gave {error:?}"
                ));
            }
        }
    }
    if parts.is_empty() {
        return (
            Line::skip(HEAD_3, "the active configuration has no interfaces"),
            free,
        );
    }
    (Line::verdict(HEAD_3, problems > 0, parts.join("; ")), free)
}

/// Check 4a: `GET_DESCRIPTOR(device)` on control-in, 18 bytes with the IDs enumeration reported.
fn control_in<D: UsbDevice<Error = ErrorKind>>(device: &mut D, info: UsbDeviceInfo) -> Line {
    let mut buf = [0u8; 18];
    let setup = ControlSetup {
        request_type: ControlSetup::DIRECTION_IN,
        request: 6,
        value: 0x0100,
        index: 0,
    };
    match device.control_in(setup, &mut buf, WAIT) {
        Ok(18) => {
            let vendor = u16::from_le_bytes([buf[8], buf[9]]);
            let product = u16::from_le_bytes([buf[10], buf[11]]);
            let good =
                buf[0] == 18 && buf[1] == 1 && vendor == info.vendor && product == info.product;
            Line::verdict(
                HEAD_4A,
                !good,
                format!(
                    "GET_DESCRIPTOR(device) gave 18 bytes, IDs {vendor:04x}:{product:04x} ({}enumeration said {:04x}:{:04x})",
                    if good { "same as " } else { "not the same as " },
                    info.vendor,
                    info.product
                ),
            )
        }
        Ok(n) => Line::fail(
            HEAD_4A,
            format!("GET_DESCRIPTOR(device) gave {n} bytes, not 18"),
        ),
        Err(error) => Line::fail(HEAD_4A, format!("GET_DESCRIPTOR(device): {error:?}")),
    }
}

/// Check 4b: a control-out with the IN bit set is refused before the device is reached. Not run
/// by `--read-only`, though the refusal itself never reaches the device.
fn control_out_refused<D: UsbDevice<Error = ErrorKind>>(device: &mut D, plan: &Plan) -> Line {
    if plan.read_only {
        return Line::skip(HEAD_4B, "--read-only");
    }
    let setup = ControlSetup {
        request_type: ControlSetup::DIRECTION_IN,
        request: 6,
        value: 0x0100,
        index: 0,
    };
    match device.control_out(setup, &[], WAIT) {
        Err(ErrorKind::InvalidInput) => Line::ok(
            HEAD_4B,
            "refused with InvalidInput: the IN bit is checked before any ioctl is issued",
        ),
        other => Line::fail(
            HEAD_4B,
            format!("control_out with the IN bit gave {other:?}, not InvalidInput"),
        ),
    }
}

/// Check 5: bulk and interrupt IN endpoints of an interface with no driver, claimed for the
/// check; and the loopback pattern when the device is one (`--loopback`).
fn bulk_and_interrupt<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
    config: &Configuration,
    free: &[u8],
    timing: &mut Timing,
) -> Line {
    if plan.read_only {
        return Line::skip(HEAD_5, "--read-only");
    }
    let carries = |e: &Endpoint| e.is_in() && matches!(e.transfer(), "bulk" | "interrupt");
    let Some(interface) = config
        .interfaces
        .iter()
        .find(|i| i.alternate == 0 && free.contains(&i.number) && i.endpoints.iter().any(carries))
    else {
        return Line::skip(
            HEAD_5,
            "no interface without a kernel driver has a bulk or interrupt IN endpoint: the device's are held by its drivers",
        );
    };
    if let Err(error) = device.claim_interface(interface.number) {
        return Line::fail(HEAD_5, format!("claim if{}: {error:?}", interface.number));
    }
    let mut parts = Vec::new();
    let mut failed = false;
    for endpoint in interface.endpoints.iter().copied().filter(carries) {
        let mut buf = [0u8; 512];
        let (result, _) = timed(|| {
            if endpoint.transfer() == "bulk" {
                device.bulk_in(endpoint.address, &mut buf, WAIT)
            } else {
                device.interrupt_in(endpoint.address, &mut buf, WAIT)
            }
        });
        let kind = endpoint.transfer();
        match result {
            Ok(n) => parts.push(format!("{:#04x} {kind}_in: {n} bytes", endpoint.address)),
            Err(ErrorKind::Timeout) => parts.push(format!(
                "{:#04x} {kind}_in: Timeout (nothing sent)",
                endpoint.address
            )),
            Err(error) => {
                failed = true;
                parts.push(format!("{:#04x} {kind}_in: {error:?}", endpoint.address));
            }
        }
        if endpoint.transfer() == "bulk" {
            for (label, wait) in [
                ("0 s", Duration::ZERO),
                ("100 us", Duration::from_micros(100)),
            ] {
                let mut small = [0u8; 512];
                let (r, took) = timed(|| device.bulk_in(endpoint.address, &mut small, wait));
                let good = matches!(r, Ok(_) | Err(ErrorKind::Timeout));
                timing.record(
                    &format!("bulk_in {:#04x} wait {label}", endpoint.address),
                    &format!("{r:?}"),
                    took,
                    good,
                );
            }
        }
    }
    if let Some((out_ep, in_ep)) = plan.loopback {
        match loopback(device, out_ep, in_ep) {
            Ok(text) => parts.push(text),
            Err(text) => {
                failed = true;
                parts.push(text);
            }
        }
    } else {
        parts.push("loopback not asked (--loopback OUT,IN)".to_owned());
    }
    let _ = device.release_interface(interface.number);
    Line::verdict(
        HEAD_5,
        failed,
        format!("if{} claimed: {}", interface.number, parts.join("; ")),
    )
}

/// Sends a 512-byte pattern out of `out_ep` and reads it back from `in_ep`: equal, or a failure.
fn loopback<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    out_ep: u8,
    in_ep: u8,
) -> Result<String, String> {
    let pattern: Vec<u8> = (0..512u32).map(|i| (i * 7 + 3) as u8).collect();
    match device.bulk_out(out_ep, &pattern, WAIT) {
        Ok(512) => {}
        other => {
            return Err(format!(
                "loopback send on {out_ep:#04x} gave {other:?}, not 512 bytes"
            ));
        }
    }
    let mut back = vec![0u8; 512];
    let mut got = 0;
    for _ in 0..8 {
        if got == 512 {
            break;
        }
        match device.bulk_in(in_ep, &mut back[got..], WAIT) {
            Ok(n) => got += n,
            Err(ErrorKind::Timeout) => break,
            Err(error) => return Err(format!("loopback read on {in_ep:#04x}: {error:?}")),
        }
    }
    if got == 512 && back == pattern {
        Ok(format!(
            "loopback 512 bytes out {out_ep:#04x}, back on {in_ep:#04x}, equal"
        ))
    } else {
        Err(format!(
            "loopback: {got} of 512 bytes back on {in_ep:#04x}, not the pattern"
        ))
    }
}

/// The stream check 6 runs: its interface, alternate and endpoint, and the started stream.
struct Stream {
    data: Vec<u8>,
    packets: Vec<IsoPacket>,
    packet_bytes: u32,
}

/// Check 6: claim the streaming interface, select its alternate, and run `ISO_PACKETS` packets a
/// call for `plan.iso_calls` calls. The first call is a warm-up; the allocations after it are the
/// check's count. Returns check 6's line, check 7b and 8's isochronous notes are kept in `timing`.
fn isochronous<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
    config: &Configuration,
    timing: &mut Timing,
    stream_started: &mut dyn FnMut(),
) -> (Vec<Line>, Option<Stream>) {
    let wanted = plan.iso_endpoint;
    let found = config.interfaces.iter().find_map(|i: &Interface| {
        i.endpoints
            .iter()
            .find(|e| {
                e.is_in()
                    && e.transfer() == "isochronous"
                    && e.packet_bytes() > 0
                    && wanted.is_none_or(|w| e.address == w)
            })
            .map(|e| (i.number, i.alternate, *e))
    });
    let Some((number, alternate, endpoint)) = found else {
        let text = match wanted {
            Some(address) => {
                format!("no isochronous IN endpoint {address:#04x} in the active configuration")
            }
            None => "no isochronous IN endpoint in the active configuration".to_owned(),
        };
        return (vec![Line::skip(HEAD_6, text)], None);
    };
    if plan.read_only {
        return (vec![Line::skip(HEAD_6, "--read-only")], None);
    }
    match device.claim_interface(number) {
        Ok(()) => {}
        Err(ErrorKind::Busy) => {
            return (
                vec![Line::skip(
                    HEAD_6,
                    format!(
                        "if{number} is held by a kernel driver (Busy): the stream needs that driver unbound, which is the D12 run"
                    ),
                )],
                None,
            );
        }
        Err(error) => {
            return (
                vec![Line::fail(HEAD_6, format!("claim if{number}: {error:?}"))],
                None,
            );
        }
    }
    let packet_bytes = endpoint.packet_bytes();
    let started = device
        .set_alternate(number, alternate)
        .map_err(|e| format!("set_alternate {number}/{alternate}: {e:?}"))
        .and_then(|()| {
            device
                .iso_in_start(endpoint.address, ISO_TRANSFERS, ISO_PACKETS, packet_bytes)
                .map_err(|e| format!("iso_in_start: {e:?}"))
        });
    if let Err(reason) = started {
        let _ = device.release_interface(number);
        return (vec![Line::fail(HEAD_6, reason)], None);
    }
    let mut stream = Stream {
        data: vec![0u8; usize::from(ISO_PACKETS) * packet_bytes as usize],
        packets: vec![IsoPacket::default(); usize::from(ISO_PACKETS)],
        packet_bytes,
    };
    stream_started();
    let warm = device.iso_in_next(&mut stream.data, &mut stream.packets, WAIT);
    let calls = plan.iso_calls;
    let (stats, allocs) = allocations(|| sustained(device, &mut stream, calls));
    let mut reasons = Vec::new();
    if let Err(error) = warm
        && error != ErrorKind::Timeout
    {
        reasons.push(format!("first call {error:?}"));
    }
    if let Some(error) = stats.error {
        reasons.push(format!(
            "sustained run ended by {error:?} after {} calls",
            stats.calls
        ));
    }
    if stats.stopped {
        reasons.push(format!(
            "stream stopped after {STOPPED_AFTER} timeouts in a row"
        ));
    }
    if allocs != 0 {
        reasons.push("allocations after the first call are not zero".to_owned());
    }
    let rate = stats.bytes as f64 / stats.elapsed.as_secs_f64().max(f64::EPSILON) / 1e6;
    let mut text = format!(
        "{:#04x} alt {alternate} of if{number}, {packet_bytes} bytes a packet: {} calls, {} ok, {} timeout, {} packet(s) not ok, {} short; {rate:.1} MB/s; {allocs} allocations after the first call; longest call {:.2} ms (packet errors to compare with the reference run)",
        endpoint.address,
        stats.calls,
        stats.ok_calls,
        stats.timeouts,
        stats.packets_bad,
        stats.packets_short,
        stats.longest.as_secs_f64() * 1e3,
    );
    if !reasons.is_empty() {
        text = format!("{text}; {}", reasons.join("; "));
    }
    let failed = !reasons.is_empty();
    let lines = vec![Line::verdict(HEAD_6, failed, text)];
    if failed {
        let _ = device.iso_in_stop();
        let _ = device.release_interface(number);
        return (lines, None);
    }
    // Check 8's isochronous timings, with the stream running.
    for (label, wait) in [
        ("0 s", Duration::ZERO),
        ("100 us", Duration::from_micros(100)),
    ] {
        let (r, took) = timed(|| device.iso_in_next(&mut stream.data, &mut stream.packets, wait));
        let good = matches!(r, Ok(()) | Err(ErrorKind::Timeout));
        timing.record(
            &format!("iso_in_next wait {label}"),
            &format!("{r:?}"),
            took,
            good,
        );
    }
    (lines, Some(stream))
}

#[derive(Default)]
struct Sustained {
    calls: u32,
    ok_calls: u32,
    timeouts: u32,
    packets_bad: u32,
    packets_short: u32,
    bytes: u64,
    error: Option<ErrorKind>,
    stopped: bool,
    longest: Duration,
    elapsed: Duration,
}

/// The sustained run: `calls` calls, every packet looked at. Stops at the first error, or after
/// `STOPPED_AFTER` timeouts in a row.
fn sustained<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    stream: &mut Stream,
    calls: u32,
) -> Sustained {
    let mut s = Sustained::default();
    let started = Instant::now();
    let mut streak = 0;
    while s.calls < calls {
        let (result, took) =
            timed(|| device.iso_in_next(&mut stream.data, &mut stream.packets, WAIT));
        s.calls += 1;
        s.longest = s.longest.max(took);
        match result {
            Ok(()) => {
                s.ok_calls += 1;
                streak = 0;
                for packet in &stream.packets {
                    if !packet.ok || packet.capacity != stream.packet_bytes {
                        s.packets_bad += 1;
                    }
                    if packet.received < packet.capacity {
                        s.packets_short += 1;
                    }
                    s.bytes += u64::from(packet.received);
                }
            }
            Err(ErrorKind::Timeout) => {
                s.timeouts += 1;
                streak += 1;
                if streak >= STOPPED_AFTER {
                    s.stopped = true;
                    break;
                }
            }
            Err(error) => {
                s.error = Some(error);
                break;
            }
        }
    }
    s.elapsed = started.elapsed();
    s
}

/// Check 7b: a call with a one-microsecond timeout returns `Ok` or `Timeout`, and the call after
/// it works.
fn short_timeout<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
    stream: Option<&Stream>,
) -> Line {
    if plan.read_only {
        return Line::skip(HEAD_7B, "--read-only");
    }
    let Some(stream) = stream else {
        return Line::skip(HEAD_7B, "no running stream: check 6 did not start one");
    };
    let mut data = vec![0u8; stream.data.len()];
    let mut packets = stream.packets.clone();
    let (short, took) =
        timed(|| device.iso_in_next(&mut data, &mut packets, Duration::from_micros(1)));
    let after = device.iso_in_next(&mut data, &mut packets, WAIT);
    let short_good = matches!(short, Ok(()) | Err(ErrorKind::Timeout));
    Line::verdict(
        HEAD_7B,
        !(short_good && after.is_ok()),
        format!(
            "1 us call gave {short:?} in {:.2} ms; the call after gave {after:?}",
            took.as_secs_f64() * 1e3
        ),
    )
}

/// Check 8, for the control and bulk calls: a zero and a 100 us timeout return promptly.
fn timing_line<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
    timing: &mut Timing,
) -> Line {
    if plan.read_only {
        return Line::skip(HEAD_8, "--read-only");
    }
    let setup = ControlSetup {
        request_type: ControlSetup::DIRECTION_IN,
        request: 6,
        value: 0x0100,
        index: 0,
    };
    for (label, wait) in [
        ("0 s", Duration::ZERO),
        ("100 us", Duration::from_micros(100)),
    ] {
        let mut buf = [0u8; 18];
        let (r, took) = timed(|| device.control_in(setup, &mut buf, wait));
        let good = matches!(r, Ok(_) | Err(ErrorKind::Timeout));
        timing.record(
            &format!("control_in wait {label}"),
            &format!("{r:?}"),
            took,
            good,
        );
    }
    if timing.ran {
        Line::verdict(
            HEAD_8,
            timing.failed,
            format!(
                "{} (over {PROMPT:?} or not Ok/Timeout is a failure)",
                timing.notes.join("; ")
            ),
        )
    } else {
        Line::skip(HEAD_8, "nothing timed")
    }
}

/// Check 7a: the operator pulls the device while the stream runs. `Unavailable` must come within
/// `UNPLUG_WAIT`, with no panic and no hang.
fn unplug_check<D: UsbDevice<Error = ErrorKind>>(
    device: &mut D,
    plan: &Plan,
    unplug: &mut dyn FnMut(),
    stream: Option<Stream>,
) -> Line {
    if !plan.unplug {
        if let Some(stream) = stream {
            let _ = device.iso_in_stop();
            drop(stream);
        }
        return Line::skip(
            HEAD_7A,
            "needs --unplug: the operator pulls the device during the run",
        );
    }
    let Some(mut stream) = stream else {
        return Line::skip(HEAD_7A, "no running stream: check 6 did not start one");
    };
    unplug();
    let started = Instant::now();
    let mut calls = 0u32;
    let line = loop {
        if started.elapsed() > UNPLUG_WAIT {
            break Line::fail(
                HEAD_7A,
                format!(
                    "no Unavailable within {} s after {calls} calls",
                    UNPLUG_WAIT.as_secs()
                ),
            );
        }
        match device.iso_in_next(
            &mut stream.data,
            &mut stream.packets,
            Duration::from_millis(500),
        ) {
            Err(ErrorKind::Unavailable) => {
                break Line::ok(
                    HEAD_7A,
                    format!(
                        "Unavailable after {calls} calls in {:.2} s; no panic, no hang",
                        started.elapsed().as_secs_f64()
                    ),
                );
            }
            Ok(()) | Err(ErrorKind::Timeout) => calls += 1,
            Err(error) => {
                break Line::fail(HEAD_7A, format!("unplugged: {error:?}, not Unavailable"));
            }
        }
    };
    let _ = device.iso_in_stop();
    line
}

/// Check 7c: a URB the kernel keeps past the cancel grace must make the next call `Busy` until it
/// comes back. Not provoked by a board run.
fn grace_skip() -> Line {
    Line::skip(
        HEAD_7C,
        "needs a kernel that holds a URB past the cancel grace, which a board run does not provoke; the rehearsal does not reach it either (the linux-sys stand-in's stuck mode is the only producer, in its ring tests)",
    )
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    let value = f();
    (value, started.elapsed())
}
