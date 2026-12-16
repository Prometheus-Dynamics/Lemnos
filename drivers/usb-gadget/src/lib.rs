//! Brings this board up as a USB device and keeps it up.
//!
//! Untested on board: the checks are `testing/board-runs/E36.md`.
//!
//! The driver takes a [`UsbFunction`](lemnos_hal::UsbFunction) (the board file's `function`
//! need: on Linux a controller, `udc:NAME`) and a description of the gadget, builds the
//! descriptor set once at bind, enables the function with it, and enables it again whenever
//! that fails or the controller lets go.
//!
//! It owns bring-up and health, and it carries the device's traffic for whoever serves it,
//! through `usb.function/1` (`lemnos-contract-usb-function`): the bytes of every endpoint as
//! jobs on a data stream, control requests delivered as events and answered or stalled by
//! calls, endpoint halts, and the bus events. What the interfaces are for, and what any byte
//! means, is the caller's business, and the driver never looks.
//!
//! The data stream is the optional need `data` in the board file (`[devices.streams.data]`,
//! `job_bytes` at least the contract's `JOB_BYTES`, buffers of the contract's `DATA_OFFSET`
//! plus the longest transfer wanted). Name the controller under `uses`
//! (`uses = { function = "udc:NAME" }`), not as the device's `bus`: a `bus` stands in for
//! every need a board file doesn't name, the data stream included. Without the stream, and whenever no consumer has
//! the stream open, the device is on the bus with the identity and interfaces described,
//! every control request sent to the function is refused with a stall, and the endpoints
//! carry nothing: a device nobody serves refuses what it is asked. How jobs are checked and
//! buffers held is in [`serve`].
//!
//! Settings come from the device's `config` in the board file:
//!
//! - `vendor`, `product` (integers, default [`LINK_VENDOR`] and [`LINK_PRODUCT`]): the USB vendor
//!   and product numbers, 0 to 0xffff. See "The link's identity" below.
//! - `interfaces` (string, default [`DEFAULT_INTERFACES`] when neither key is given): the interfaces
//!   and their endpoints, as [`description`] sets out: the text itself, in every build. Given text
//!   must put the link first (its first interface is the vendor-class link, interface 0), or it is
//!   refused ([`description::check_link`]).
//! - `interfaces_file` (string, optional, `std` builds only): a path to a file holding that text,
//!   read once at bind. A build without a filesystem refuses it by name ([`check`]). Giving both
//!   `interfaces` and `interfaces_file` is refused by name too.
//! - `release` (integer, default [`revision::RELEASE`]): the device's release number
//!   (`bcdDevice`). See [`revision`].
//! - `class`, `subclass`, `protocol` (integers, default 0xef, 0x02, 0x01): the device's class
//!   triple, the composite device with interface association descriptors. 0 leaves the class to
//!   each interface, which a device with the CDC functions must not do: Windows binds each
//!   function of a composite device only through that triple.
//! - `manufacturer`, `product_name`, `serial` (strings, optional): what the host shows. `serial`
//!   defaults to the board's serial fact (`board_serial`, below); with neither, the device has no
//!   serial string and health says so.
//! - `board_serial` (string, optional, set by the daemon, never by the board file): the board's
//!   normalised serial, read from the identity device the gadget names as `identity` (see
//!   `docs/identity.md`). The daemon refuses a board file that sets it. With `function ncm derive`
//!   it is what the NCM addresses come from ([`derive`]); the family is the board's `[board] id`.
//! - `max_power_ma` (integer, default 100): the most the device draws from the bus, up to 500.
//! - `self_powered` (boolean, default false).
//! - `control_timeout_ms` (integer, default 1000, 1 to 60000): how long a control request
//!   waits for the caller's answer before it is stalled, and how long an answered request's data
//!   stage waits for the host before it is logged ([`STAGE_WAITING`]; the stage is left to the
//!   host, and no call or tick waits on it).
//!
//! A setting that is missing, out of range or malformed fails the bind with
//! `INVALID_ARGUMENT`. Binding does not touch the function.
//!
//! # The link's identity
//!
//! Every gadget of ours presents the same link: the FunctionFS function (the first interface of
//! it is the link, WinUSB on Windows), with the Microsoft OS 1.0 descriptors that bind it, and the
//! NCM and ACM functions of the setup. Those descriptors are not a board option: the backend
//! writes them for every gadget, because `description::functions` always lists the FunctionFS
//! function. Their constants are in [`usb_descriptors::ms_os`](lemnos_hal::usb_descriptors::ms_os).
//! The vendor and product numbers of a board that gives none are [`LINK_VENDOR`] and
//! [`LINK_PRODUCT`]. A board file that gives its own numbers keeps them; Windows caches the OS
//! descriptor state per number pair, so one product should use one pair throughout.
//!
//! # Failure
//!
//! The work is done in [`Lifecycle::tick`], which never waits: endpoint transfers are asked
//! for with no timeout, so one that can't move yet is tried again by the next tick, and the
//! function loses nothing meanwhile. A function that wakes the driver
//! ([`UsbFunction::wait_handle`](lemnos_hal::UsbFunction::wait_handle), the Linux backend's) is
//! not polled: its descriptor is the driver's [`Lifecycle::wait_fd`], and an event, a data stage
//! that ended or a transfer that completed ticks the driver at once. Its own ticks come only when
//! something is due (a data stage reaching the control timeout) or at [`BACKSTOP_NS`], which
//! catches a wake that was lost. A function without one is looked at every [`POLL_NS`]. Either
//! way the data stream is served at once while bytes moved and more wait. Otherwise, while a
//! consumer has it open: a consumer that rings the job bell
//! ([`StreamEndpoint::jobs_wake`](lemnos_hal::StreamEndpoint::jobs_wake)) wakes the driver when it
//! posts, so a function that wakes the driver is then not polled at all; any other consumer's
//! stream, or any stream of a function that doesn't wake it, is served every [`SERVE_NS`].
//! When enabling fails, or the function reports
//! that its controller let go, the driver disables the function and enables it again after a
//! backoff that starts at `retry_first_ms` (1 s when not set), doubles, and stops at
//! `retry_cap_ms` (8 s when not set). The backoff clears once the gadget has stayed up for the cap.
//! It never gives up and never switches itself off. Both settings are in the device's `config`
//! table; [`check`] refuses, by key, a cap above 8 s (the failure rule's cap), a value below 1 ms
//! (retrying never stops, so nothing means off), and a first wait longer than the cap.
//!
//! A controller can also stop completing IN transfers with nothing said: it stays configured, no
//! unbind comes, and nothing the board sends reaches the host. The stall watch catches it through
//! the network function, which the host's driver reads all the time: while the host has the
//! device configured, the bus is awake and the interface has carrier, every [`WATCH_NS`] the
//! driver reads the interface's counts and sends a probe
//! ([`UsbFunction::net_probe`](lemnos_hal::UsbFunction::net_probe)). A check that finds the
//! transmit count where it was, with a probe sent (or, when none can be sent, with packets
//! received), is a strike. [`STALL_STRIKES`] in a row, with the host heard since the strikes
//! began, log the record ([`STALL_TX`] and the notes after it: the counts, the probes, when a check
//! last saw the transmit count move ([`STALL_LAST_MOVED`]), and the controller's interrupts between
//! the last two checks) and take the gadget down with [`STALLED`], to be enabled again by the same
//! backoff. Each check also takes a look at the controller's registers
//! ([`UsbFunction::controller_look`](lemnos_hal::UsbFunction::controller_look)), which the
//! backend keeps in a ring, and at the stall the backend writes the ring to the log, with the
//! frame number read twice, before the take-down
//! ([`UsbFunction::controller_record`](lemnos_hal::UsbFunction::controller_record)). The take-down is a restart
//! ([`UsbFunction::restart`](lemnos_hal::UsbFunction::restart)): the controller is unbound and
//! bound again on the same descriptors, off the bus for the rebind gap, and a holder's endpoints
//! stay valid through it. Writing the descriptors afresh would need every holder to close its
//! endpoint files first, which a holder in another process may never do.
//!
//! A caller holding the bulk pair (see `endpoints`) has its hold ended whenever the gadget comes
//! down, by the stall watch, a let-go or a failure, and whenever the host lets the configuration
//! go: the host closes the holder's END after that tick, so the holder lets go of its copies at once
//! and takes the pair again, with a new offer of its own, once the host has the device configured
//! again. While a hold may still have copies open, a take-down is a restart too, so the gadget
//! comes back whether or not the holder has let go yet.
//!
//! There is no cap on how often: a path that
//! stays stopped is enabled again and again. A host whose interface is down (its driver bound, so
//! carrier, but nothing read and nothing sent) is never judged while it stays quiet: taking the
//! gadget down would cost its console and link for nothing. The watch reads only what the
//! daemon's user can (the interface's counters, `/proc/interrupts`), and allocates nothing.
//!
//! A host that is not there is not a failure: the gadget is up, waiting for it, and health is
//! `Ok`. A reset or a pulled cable needs nothing from the driver: the function stays enabled
//! and the host finds it again. While the gadget is down, health is `Failed` with the reason.
//! Health is never `Gone`: a function handle is never dead for good (see
//! [`UsbFunction`](lemnos_hal::UsbFunction)), so there is nothing a new bind could mend that a
//! new enable can't.

#![no_std]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod derive;
pub mod description;
pub mod revision;
pub mod serve;
#[cfg(test)]
mod serve_tests;
#[cfg(test)]
mod tests;

use core::time::Duration;

use description::{Fault, Identity, Set};

/// The vendor number of a gadget whose board gives none. PLACEHOLDER: 0x1d6b is the Linux
/// Foundation's id, shared with every composite gadget built on the Linux framework, and the
/// choice of a product id is open (see `docs/boards.md`, "The link's identity"). Change it here.
pub const LINK_VENDOR: u16 = 0x1d6b;
/// The product number of a gadget whose board gives none. PLACEHOLDER, as [`LINK_VENDOR`]:
/// 0x0104 is the "Multifunction Composite Gadget" id under 0x1d6b.
pub const LINK_PRODUCT: u16 = 0x0104;
/// The class triple of the composite device: class 0xEF, subclass 0x02, protocol 0x01 (the
/// interface association descriptor), what the CDC functions need.
pub const COMPOSITE_CLASS: (i64, i64, i64) = (0xef, 0x02, 0x01);
/// The interface string of the managed link: what the host program matches the vendor interface
/// by, with the vendor and product numbers (never by GUID or tty number). It is named in
/// `contracts/usb-link.toml`, which a test checks against this.
pub const LINK_INTERFACE_NAME: &str = "orion-link";
/// The composition of a gadget whose board file gives neither `interfaces` nor `interfaces_file`:
/// the link (FunctionFS, class 0xff, interface string [`LINK_INTERFACE_NAME`], interface 0), then
/// CDC NCM with the addresses derived from the board identity, then one CDC ACM. The same text is
/// `[composition] default` in `contracts/usb-link.toml`, which a test checks against this.
pub const DEFAULT_INTERFACES: &str = "function ffs\ninterface 0xff 0 0 orion-link\nendpoint in bulk\nendpoint out bulk\nfunction ncm derive ifname=lemnos%d\nfunction acm\n";
use lemnos_contract_usb_function::{
    Counters, EndpointInfo, Event, EventKind, FunctionInfo, JobStatus, MAX_IFNAME_TEXT, Request,
    State, UsbFunction,
};
use lemnos_core::{
    BufferHandle, CallerId, Config, ConfigError, Description, Health, Item, Key, Kind as KeyKind,
    Lifecycle, MethodId, Note, Notes, RefusalKind, Result, Retry, Status, StreamHandle,
    UsbFunctionHandle, driver, status_of,
};
use lemnos_hal::blocks::{TookUp, UsbFunctionEvent};
use lemnos_hal::usb_descriptors::{self, UsbDescriptors};
use lemnos_hal::{ErrorKind, StreamEndpoint};
use serve::Serve;

const NS_PER_MS: u64 = 1_000_000;
/// How often an enabled function is asked for events.
pub const POLL_NS: u64 = 20 * NS_PER_MS;
/// How often a function whose enable is under way off the tick is asked whether it is done
/// ([`UsbFunction::enable_pending`](lemnos_hal::UsbFunction::enable_pending)).
pub const PENDING_POLL_NS: u64 = 100 * NS_PER_MS;
/// The first wait after a failure when the board file gives no `retry_first_ms`. Each further
/// failure doubles it.
pub const BACKOFF_FIRST_NS: u64 = 1_000 * NS_PER_MS;
/// The longest wait after a failure when the board file gives no `retry_cap_ms`, and how long the
/// gadget must stay up to clear the backoff. It is also the most `retry_cap_ms` may be: the
/// failure rule caps the wait at 8 s.
pub const BACKOFF_CAP_NS: u64 = 8_000 * NS_PER_MS;
/// The most `retry_cap_ms` may be, in milliseconds: [`BACKOFF_CAP_NS`].
pub const MAX_RETRY_CAP_MS: i64 = (BACKOFF_CAP_NS / NS_PER_MS) as i64;
/// Why `retry_cap_ms` is refused when it is not from 1 to [`MAX_RETRY_CAP_MS`].
pub const RETRY_CAP_RANGE: &str = "must be from 1 to 8000: the failure rule caps the wait at 8 s, \
                                   and retrying never stops, so 0 does not turn it off";
/// Why `retry_first_ms` is refused when it is below 1.
pub const RETRY_FIRST_ZERO: &str =
    "must be at least 1: retrying never stops, so 0 does not turn it off";
/// Why `retry_first_ms` is refused when it is longer than the cap it doubles to.
pub const RETRY_FIRST_OVER_CAP: &str =
    "must be at most retry_cap_ms (8000 when retry_cap_ms is not set)";
/// How often the data stream is served while a consumer that doesn't ring the job bell has it
/// open, or the function doesn't wake the driver.
pub const SERVE_NS: u64 = NS_PER_MS;
/// The longest an enabled function that wakes the driver
/// ([`UsbFunction::wait_handle`](lemnos_hal::UsbFunction::wait_handle)) goes without a tick when
/// nothing is due: the backstop, which catches a wake that was lost. Such a function is not
/// polled at [`POLL_NS`]: its events, stages and transfers wake the driver.
pub const BACKSTOP_NS: u64 = 1_000 * NS_PER_MS;
/// The most events dealt with in one tick, so a host that floods requests can't hold the
/// lane.
const EVENTS_PER_TICK: usize = 16;
/// How long a call waits for the data stage of a request it answers: not at all. The function
/// begins the stage and the call returns; the tick, or the caller's next `control_out`, learns how
/// it ended. A host that never ends a stage costs that one transfer, never a call or a tick.
const CONTROL_STAGE: Duration = Duration::ZERO;
/// Logged once when a data stage has waited the control timeout for the host, with the request as
/// one number: bmRequestType in the top byte, bRequest next, then wLength.
pub const STAGE_WAITING: &str = "a control request's data stage has waited the control timeout \
                                 for the host to end it; it is left to the host, which ends it \
                                 with a new request or a reset (request as bmRequestType << 24 | \
                                 bRequest << 16 | wLength)";
/// Logged when a data stage that was reported waiting ends, with how long it took in ms.
pub const STAGE_ENDED_LATE: &str = "the control data stage reported waiting has ended, after ms";
/// The note when the new instance took up the session the instance before it parked at a rebind:
/// the gadget never left the bus, and the holder's endpoints go on.
pub const LINK_TAKEN_UP: &str = "the gadget's session was taken up across the rebind: the link \
     and its holder's endpoints go on";
/// Why the link kept across a rebind is dropped when the session the instance before parked
/// described other descriptors: it was taken down. The host's one line about the dropped hold
/// carries it ([`Lifecycle::took_up_link`]).
pub const LINK_DROPPED_CHANGED: &str = "the function changed: the session the instance before \
     kept had other descriptors, and it was taken down";
/// Why the link kept across a rebind is dropped when the new instance's gadget is not up.
pub const LINK_NOT_UP: &str = "the gadget did not come up again";
/// Logged when a data stage ends with the host abandoning it, with the request as
/// [`STAGE_WAITING`] gives it.
pub const STAGE_ABANDONED: &str = "the host abandoned a control request's data stage (request \
                                   as bmRequestType << 24 | bRequest << 16 | wLength)";
/// Logged when a data stage from the host ends with the host's next request before its caller
/// took the bytes (`control_out`), with the request as [`STAGE_WAITING`] gives it. Whether the
/// host had sent them, the caller never has them.
pub const STAGE_NOT_TAKEN: &str = "a control request's data stage from the host ended with the \
                                   host's next request before its bytes were taken (request as \
                                   bmRequestType << 24 | bRequest << 16 | wLength)";
/// The name the data stream is opened by: its need's.
const DATA_STREAM: &str = "data";

pub const STARTING: &str = "not enabled yet";
pub const NOT_THERE: &str = "the USB device controller, or what the board sets up for it, is \
                             not there: retrying";
pub const REFUSED: &str = "the controller can't carry this gadget's descriptors: retrying";
pub const SERIAL_WAIT: &str = "the board serial the gadget's addresses come from is not readable \
                               yet: retrying";
pub const DENIED: &str = "not allowed to set the gadget up: retrying";
pub const IN_USE: &str = "something else holds the controller: retrying";
pub const ENABLE_FAILED: &str = "the gadget could not be enabled: retrying";
pub const LET_GO: &str = "the controller let go of the gadget: enabling it again";
/// How often the stall watch looks at the network interface while the host has the device
/// configured: once a check, a probe goes out and the next check sees whether it was sent.
pub const WATCH_NS: u64 = 5_000 * NS_PER_MS;
/// Checks in a row whose sending stood still before the gadget is enabled again: a stall costs the
/// link about 15 s.
pub const STALL_STRIKES: u8 = 3;
/// Why the gadget is down after its IN path stopped.
pub const STALLED: &str = "the gadget's IN path stopped: nothing it sent reached the host for 3 \
                           checks while configured with carrier, and the host was sending: \
                           enabling it again";
/// The stall's record, one note each, logged before the gadget is taken down.
pub const STALL_TX: &str = "IN path stall: packets sent, the count that stood still";
pub const STALL_RX: &str = "IN path stall: packets received";
pub const STALL_TX_ERRORS: &str = "IN path stall: send errors";
pub const STALL_TX_DROPPED: &str = "IN path stall: packets dropped before sending";
pub const STALL_IRQS: &str = "IN path stall: controller interrupts between the last two checks";
pub const STALL_PROBE: &str = "IN path stall: probes sent (0: no probe could be sent; received \
                               packets with none sent were the sign)";
pub const STALL_COUNT: &str = "IN path stalls since the driver started";
pub const STALL_LAST_MOVED: &str = "IN path stall: when a check last saw the sent count move, \
                                    seconds on the monotonic clock (0: not since the driver started)";
/// Logged once when the interface takes no probe: the watch then counts a check whose received
/// count moved and whose sent count did not.
pub const NO_PROBE: &str = "the stall watch can send no probe on the network interface (no \
                            link-local address?): it watches for packets received with none sent";
/// The description item for the NCM interface's name, read by the `ifname` method.
const IFNAME: MethodId = MethodId {
    contract: 0,
    method: 11,
};
/// The description item for whether the bulk pair is lent, read by the `pair_lent` method.
const PAIR_LENT: MethodId = MethodId {
    contract: 0,
    method: 12,
};
/// Refused when a gadget derives its NCM addresses and names no `identity` device.
pub const NO_IDENTITY_FOR_DERIVE: &str = "is required with `function ncm derive`: the NCM addresses come from the board serial, so name the system-identity device";
/// Health while up, when the gadget has no serial string: the board names no serial source.
pub const NO_SERIAL: &str = "no USB serial string: the board names no readable serial";
/// Health while up, when the gadget has no serial string although the board names one that
/// could not be read.
pub const NO_SERIAL_READ: &str = "no USB serial string: the board serial could not be read";

/// A data stage the host has not ended yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stage {
    /// Its data goes to the host.
    to_host: bool,
    /// When a tick first saw it under way (`None` until one has).
    seen_ns: Option<u64>,
    /// [`STAGE_WAITING`] has been logged for it.
    reported: bool,
}

/// A request as one number, for a note: bmRequestType, bRequest, wLength.
fn request_word(request: &Request) -> u32 {
    (u32::from(request.request_type) << 24)
        | (u32::from(request.request) << 16)
        | u32::from(request.length)
}

/// The name the kernel gave the NCM interface, as the bound gadget reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InterfaceName {
    bytes: [u8; MAX_IFNAME_TEXT],
    len: usize,
}

fn enable_fault(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::NotFound | ErrorKind::Unavailable => NOT_THERE,
        ErrorKind::InvalidInput | ErrorKind::Unsupported => REFUSED,
        ErrorKind::PermissionDenied => DENIED,
        ErrorKind::Busy => IN_USE,
        ErrorKind::Configuration => SERIAL_WAIT,
        _ => ENABLE_FAILED,
    }
}

#[driver("usb-gadget", provides = [UsbFunction])]
pub struct UsbGadget {
    #[needs]
    function: UsbFunctionHandle,
    /// `usb.function/1` jobs and their completions.
    #[needs(optional, job)]
    data: Option<StreamHandle>,
    set: Set,
    /// Whether the function is enabled.
    up: bool,
    /// The NCM interface's name, read back once the gadget is bound; `None` while it is down or
    /// the gadget has no NCM function.
    ifname: Option<InterfaceName>,
    /// Why the gadget is up but missing something: its health while up.
    note: Option<&'static str>,
    /// What the backend said the gadget it enabled lacks ([`UsbFunction::enable_note`]): its
    /// health while up, before [`note`](Self::note).
    enabled_without: Option<&'static str>,
    /// The note the settings gave at start (the daemon's own read of the serial), kept as the
    /// reason for a gadget whose setup reports it has no serial string.
    start_note: Option<&'static str>,
    /// Whether the host has the device configured.
    configured: bool,
    /// Whether the bus is idle.
    suspended: bool,
    /// How long a control request waits for the caller's answer.
    control_timeout_ns: u64,
    /// The first wait after a failure (`retry_first_ms`).
    retry_first_ns: u64,
    /// The longest wait, and how long the gadget must stay up to clear the backoff
    /// (`retry_cap_ms`).
    retry_cap_ns: u64,
    /// How many consumers had gone when the request that waits was reported: one more since
    /// means whoever was told of it is no longer there.
    request_gone: u32,
    /// The length of the pending request when its data comes from the host, else `None`: the
    /// bytes `control_out` must be able to hold.
    request_out: Option<u16>,
    /// The pending request (or the one whose data stage is under way), for its length and the
    /// note about a stage the host is slow to end.
    request: Request,
    /// The data stage under way: begun, and the host has not ended it.
    stage: Option<Stage>,
    notes: Notes,
    /// The caller holding the bulk endpoints, if one does: see [`Lifecycle::endpoints`].
    holder: Option<CallerId>,
    /// A hold ended by the gadget coming down or the host letting the configuration go, not yet
    /// told to the host ([`Lifecycle::endpoints_ended`]), which then closes the holder's END.
    hold_ended: bool,
    serve: Serve,
    /// When the next step is due. A tick can come early.
    next_ns: u64,
    /// When the gadget came up.
    up_since_ns: u64,
    /// Failures since the gadget last stayed up.
    attempts: u32,
    /// The function's enable is under way off the tick.
    pending: bool,
    fault: &'static str,
    /// The IN path's stall watch.
    watch: Watch,
}

/// The stall watch: what the last check saw. See [`UsbGadget::watch`].
#[derive(Debug, Clone, Copy, Default)]
struct Watch {
    /// When the next check is due; 0 when none is under way.
    next_ns: u64,
    /// The counts the last check read.
    last: Option<lemnos_hal::NetCounters>,
    /// Whether the last check sent a probe.
    probed: bool,
    /// The controller's interrupt count at the last check and the one before it.
    irqs: [Option<u64>; 2],
    /// Checks in a row that saw the sending stand still.
    strikes: u8,
    /// Whether the host sent anything (the received count moved) since the strikes began.
    heard: bool,
    /// Probes sent since the strikes began.
    probes: u32,
    /// Whether the interface took no probe was logged.
    told_no_probe: bool,
    /// Stalls since the driver started.
    stalls: u32,
    /// When a check last saw the sent count move; 0 when none has. Kept through everything, as it
    /// is a time, not a judgement.
    last_moved_ns: u64,
}

impl Watch {
    /// Forgets what the checks saw: a new configuration, a bus that slept, a gadget taken down.
    fn restart(&mut self) {
        self.next_ns = 0;
        self.restart_keep_next();
    }

    fn restart_keep_next(&mut self) {
        self.last = None;
        self.probed = false;
        self.strikes = 0;
        self.heard = false;
        self.probes = 0;
        self.irqs = [None, None];
    }
}

impl UsbGadget {
    /// Whether the host has chosen the device's configuration.
    pub fn configured(&self) -> bool {
        self.configured
    }

    /// The wait after one more failure: the first wait, doubled for each failure before it, held
    /// to the cap (1, 2, 4, 8, 8... s by default).
    fn backoff(&mut self, fault: &'static str, now_ns: u64) -> u64 {
        self.fault = fault;
        let wait = backoff_wait(self.retry_first_ns, self.retry_cap_ns, self.attempts);
        self.attempts = self.attempts.saturating_add(1);
        self.next_ns = now_ns.saturating_add(wait);
        self.next_ns
    }

    /// The note about the serial string, from what the setup that just bound the gadget made:
    /// cleared when the gadget carries the serial (the privileged helper reads the serial itself
    /// at each setup, so a gadget that came up by retry may have one the daemon's read at start
    /// did not), and the start's reason (or a read one) when it has none. A backend that cannot say
    /// leaves the note as it was.
    fn read_serial_note(&mut self) {
        match self.function.serial_string_set() {
            Ok(Some(true)) => self.note = None,
            Ok(Some(false)) => self.note = Some(self.start_note.unwrap_or(NO_SERIAL_READ)),
            _ => {}
        }
    }

    /// The name the kernel gave the NCM interface, read after the bind. `None` when the function
    /// has no NCM function or the backend cannot say.
    fn read_interface_name(&mut self) -> Option<InterfaceName> {
        let mut bytes = [0u8; MAX_IFNAME_TEXT];
        match self.function.interface_name(&mut bytes) {
            Ok(Some(len)) if len <= MAX_IFNAME_TEXT => Some(InterfaceName { bytes, len }),
            _ => None,
        }
    }

    fn bring_up(&mut self, now_ns: u64) -> u64 {
        match self.function.enable(self.set.bytes()) {
            Ok(()) => {
                self.up = true;
                self.pending = false;
                self.enabled_without = self.function.enable_note();
                if self.function.took_up() == Some(TookUp::Adopted) {
                    self.notes.push(Note::new(LINK_TAKEN_UP));
                }
                self.read_serial_note();
                self.ifname = self.read_interface_name();
                self.up_since_ns = now_ns;
                // A function that wakes the driver rings for what it has from now on.
                self.next_ns = if self.function.wait_handle().is_some() {
                    self.due(now_ns)
                } else {
                    now_ns.saturating_add(POLL_NS)
                };
                self.next_ns
            }
            Err(_) if self.function.enable_pending() => {
                // Under way off the tick (the helper's answer, the bind, the gap): asked again
                // soon, neither a failure nor a reason to take anything down.
                self.pending = true;
                self.fault = self.function.enable_note().unwrap_or(STARTING);
                self.next_ns = now_ns.saturating_add(PENDING_POLL_NS);
                self.next_ns
            }
            Err(kind) => {
                self.pending = false;
                // After a failed enable nothing is left, but a function that says it is
                // already enabled is: take it down so the next attempt starts clean.
                let reason = self
                    .function
                    .enable_note()
                    .unwrap_or_else(|| enable_fault(kind));
                let _ = self.function.disable();
                self.backoff(reason, now_ns)
            }
        }
    }

    /// The controller let go, or the function failed: the gadget comes down, and what waited
    /// on it ends.
    fn let_go(&mut self, now_ns: u64) -> u64 {
        self.take_down(LET_GO, now_ns, false)
    }

    /// The gadget comes down for `fault`, and is enabled again after the backoff. With `restart`
    /// the function keeps what it was enabled with ([`UsbFunction::restart`]): the controller is
    /// reset by an unbind and a bind again on the same descriptors, and a holder's endpoints stay
    /// valid through it, so nothing waits on the holder letting go.
    fn take_down(&mut self, fault: &'static str, now_ns: u64, restart: bool) -> u64 {
        self.up = false;
        self.watch.restart();
        self.ifname = None;
        self.suspended = false;
        self.serve.request_deadline_ns = None;
        self.stage = None;
        // The hold ends: its END closes after this tick, so the holder lets go of its copies at
        // once instead of waiting to hit an error, and takes the endpoints again, with a new
        // offer of its own, once the host has the device configured again. The function is
        // restarted rather than disabled while copies may still be open: it keeps its session,
        // and the bind again needs nothing from the holder.
        let held = self.end_hold();
        if core::mem::take(&mut self.configured) {
            self.serve.note(serve::plain(EventKind::Deconfigured));
        }
        if let Some(stream) = self.data.as_deref_mut() {
            // A stream that fails here leaves the jobs for the function to fail one by one.
            let _ = self
                .serve
                .end(stream, JobStatus::NotConfigured, now_ns, |job| {
                    job.kind != lemnos_contract_usb_function::JobKind::Event
                });
        }
        let _ = if restart || held {
            self.function.restart()
        } else {
            self.function.disable()
        };
        self.backoff(fault, now_ns)
    }

    /// Ends the hold on the bulk pair, if a caller has one: the host closes its END after the
    /// tick ([`Lifecycle::endpoints_ended`]). Whether there was one.
    fn end_hold(&mut self) -> bool {
        if self.holder.take().is_some() {
            self.hold_ended = true;
            true
        } else {
            false
        }
    }

    /// The IN path's stall watch, while the host has the device configured and the bus is not
    /// suspended. A controller can stop completing IN transfers with nothing said: it stays
    /// configured, no unbind comes, and nothing the board sends reaches the host. The network
    /// function shows it, because the host's network driver keeps reading from it: every
    /// [`WATCH_NS`] a probe goes out ([`UsbFunction::net_probe`]), and the next check sees
    /// whether the transmit count moved. With carrier and a probe sent, a count that stood still
    /// is a strike. An interface that takes no probe is judged on its own traffic: packets came in
    /// and none went out. [`STALL_STRIKES`] in a row, with the host heard (its packets received)
    /// since the strikes began, log the record (counts, when the sent count last moved, the
    /// controller's registers over the last checks, the controller's interrupts between the
    /// last two checks) and take the gadget down, to be enabled again after the backoff. Never
    /// gives up. A host that has its interface down (its driver bound, so carrier, but nothing
    /// read and nothing sent) looks the same from here as a stopped IN path while it stays quiet,
    /// and taking the gadget down would cost its console and link for nothing: it is never
    /// judged until it sends. Without carrier, or with no network function, nothing is judged.
    /// Returns `Some(next)` when the gadget was taken down.
    fn watch(&mut self, now_ns: u64) -> Option<u64> {
        if !self.configured || self.suspended {
            self.watch.restart();
            return None;
        }
        if self.watch.next_ns == 0 {
            self.watch.next_ns = now_ns.saturating_add(WATCH_NS);
            return None;
        }
        if now_ns < self.watch.next_ns {
            return None;
        }
        self.watch.next_ns = now_ns.saturating_add(WATCH_NS);
        self.watch.irqs = [
            self.function.controller_interrupts().ok().flatten(),
            self.watch.irqs[0],
        ];
        // A look at the controller's registers into the backend's ring, read at a stall.
        let _ = self.function.controller_look();
        let Ok(Some(now)) = self.function.net_counters() else {
            self.watch.restart_keep_next();
            return None;
        };
        if !now.carrier {
            self.watch.strikes = 0;
            self.watch.heard = false;
            self.watch.probes = 0;
            self.watch.last = Some(now);
            self.watch.probed = false;
            return None;
        }
        let (stood, heard) = match self.watch.last {
            Some(last) if last.carrier => {
                let sent = now.tx_packets != last.tx_packets;
                if sent {
                    self.watch.last_moved_ns = now_ns;
                }
                let heard = now.rx_packets != last.rx_packets;
                (!sent && (self.watch.probed || heard), heard)
            }
            _ => (false, false),
        };
        if stood {
            self.watch.strikes = self.watch.strikes.saturating_add(1);
            self.watch.heard |= heard;
        } else {
            self.watch.strikes = 0;
            self.watch.heard = false;
            self.watch.probes = 0;
        }
        if self.watch.strikes >= STALL_STRIKES && self.watch.heard {
            self.watch.stalls = self.watch.stalls.saturating_add(1);
            let count = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
            for note in [
                Note::with_value(STALL_TX, count(now.tx_packets)),
                Note::with_value(STALL_RX, count(now.rx_packets)),
                Note::with_value(STALL_TX_ERRORS, count(now.tx_errors)),
                Note::with_value(STALL_TX_DROPPED, count(now.tx_dropped)),
                Note::with_value(STALL_PROBE, self.watch.probes),
                Note::with_value(STALL_COUNT, self.watch.stalls),
                Note::with_value(
                    STALL_LAST_MOVED,
                    count(self.watch.last_moved_ns / 1_000_000_000),
                ),
            ] {
                self.notes.push(note);
            }
            if let [Some(now_irqs), Some(before)] = self.watch.irqs {
                self.notes.push(Note::with_value(
                    STALL_IRQS,
                    count(now_irqs.saturating_sub(before)),
                ));
            }
            // The controller's registers over the last checks, and the frame number read twice, to
            // the log before the gadget is restarted.
            let _ = self.function.controller_record();
            return Some(self.take_down(STALLED, now_ns, true));
        }
        self.watch.last = Some(now);
        self.watch.probed = matches!(self.function.net_probe(), Ok(true));
        if self.watch.probed {
            self.watch.probes = self.watch.probes.saturating_add(1);
        } else if !self.watch.told_no_probe {
            self.watch.told_no_probe = true;
            self.notes.push(Note::new(NO_PROBE));
        }
        None
    }

    /// Refuses the control request that waits, if one does, and counts it.
    fn refuse_request(&mut self) {
        if self.serve.request_deadline_ns.take().is_some() {
            // A host that already let it go is no fault.
            let _ = self.function.control_stall();
            self.serve.counters.requests_unanswered += 1;
        }
    }

    /// Learns how the data stage under way ended, if it has: an IN stage here, an OUT stage
    /// only when its bytes are taken by the caller's `control_out`. A stage that has waited the
    /// control timeout is logged once by its request; nothing waits for it.
    fn watch_stage(&mut self, now_ns: u64) {
        let Some(stage) = self.stage.as_mut() else {
            return;
        };
        let seen = *stage.seen_ns.get_or_insert(now_ns);
        if stage.to_host {
            match self.function.control_end(&mut []) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    self.ended_stage(now_ns, seen, true);
                    return;
                }
                Err(_) => {
                    self.ended_stage(now_ns, seen, false);
                    return;
                }
            }
        }
        let Some(stage) = self.stage.as_mut() else {
            return;
        };
        if !stage.reported && now_ns.saturating_sub(seen) >= self.control_timeout_ns {
            stage.reported = true;
            self.notes
                .push(Note::with_value(STAGE_WAITING, request_word(&self.request)));
        }
    }

    /// The stage under way ended: taken (`taken`) or abandoned by the host.
    fn ended_stage(&mut self, now_ns: u64, seen_ns: u64, taken: bool) {
        let Some(stage) = self.stage.take() else {
            return;
        };
        if !taken {
            self.serve.counters.errors += 1;
            self.notes.push(Note::with_value(
                STAGE_ABANDONED,
                request_word(&self.request),
            ));
        } else if stage.reported {
            let ms = now_ns.saturating_sub(seen_ns) / NS_PER_MS;
            self.notes.push(Note::with_value(
                STAGE_ENDED_LATE,
                u32::try_from(ms).unwrap_or(u32::MAX),
            ));
        }
    }

    /// The host made a new request while a data stage was under way: that stage has ended. The
    /// function holds events back while a stage runs, so it ended after this tick's
    /// [`watch_stage`](Self::watch_stage) looked and before the request was read; its end is
    /// learned and logged here as `watch_stage` would have, or it would go unlogged. A stage to
    /// the host says how it ended. A stage from the host ends with its caller's `control_out`
    /// taking its bytes; a new request before that call ends it with them not taken, whatever
    /// the host did, so the note is that ([`STAGE_NOT_TAKEN`]) by its request, and no bytes are
    /// read for it.
    fn stage_ended_by_request(&mut self, now_ns: u64) {
        let Some(stage) = self.stage else {
            return;
        };
        if !stage.to_host {
            self.stage = None;
            self.notes.push(Note::with_value(
                STAGE_NOT_TAKEN,
                request_word(&self.request),
            ));
            return;
        }
        let seen = stage.seen_ns.unwrap_or(now_ns);
        let taken = matches!(self.function.control_end(&mut []), Ok(Some(_)));
        self.ended_stage(now_ns, seen, taken);
    }

    fn keep_up(&mut self, now_ns: u64) -> u64 {
        if now_ns.saturating_sub(self.up_since_ns) >= self.retry_cap_ns {
            self.attempts = 0;
        }
        self.watch_stage(now_ns);
        // Whether a consumer has the data stream open. A stream that fails counts as nobody
        // there for this tick. Nobody is served while a caller holds the bulk endpoints: the
        // bytes on them are that caller's, and this driver's reads would race it.
        let serving = match self.data.as_deref_mut() {
            Some(stream) => self.serve.refresh(stream).unwrap_or(false),
            None => false,
        } && self.holder.is_none();
        // A request waits for its answer only while the consumer that was told of it is there
        // to give it, and only so long.
        if !serving
            || self.serve.gone != self.request_gone
            || self
                .serve
                .request_deadline_ns
                .is_some_and(|deadline| now_ns >= deadline)
        {
            self.refuse_request();
        }
        // Reading on would stall a request that waits, so nothing is read until it is answered.
        let mut events = EVENTS_PER_TICK;
        // Whether the last read found nothing left: a function that wakes the driver rings for
        // the next event only once its reader has seen that.
        let mut drained = false;
        while events > 0 && self.serve.request_deadline_ns.is_none() {
            events -= 1;
            match self.function.next_event() {
                Ok(None) => {
                    drained = true;
                    break;
                }
                Ok(Some(UsbFunctionEvent::Configured)) => {
                    self.configured = true;
                    self.suspended = false;
                    self.serve.note(serve::plain(EventKind::Configured));
                }
                Ok(Some(UsbFunctionEvent::Deconfigured)) => {
                    self.configured = false;
                    self.suspended = false;
                    // The host let the configuration go: the endpoints are down until it
                    // configures again, and the holder is told now (see `take_down`).
                    self.end_hold();
                    self.serve.note(serve::plain(EventKind::Deconfigured));
                    if let Some(stream) = self.data.as_deref_mut() {
                        let _ = self
                            .serve
                            .end(stream, JobStatus::NotConfigured, now_ns, |job| {
                                job.kind != lemnos_contract_usb_function::JobKind::Event
                            });
                    }
                }
                Ok(Some(UsbFunctionEvent::Suspended)) => {
                    self.suspended = true;
                    self.serve.note(serve::plain(EventKind::Suspended));
                }
                Ok(Some(UsbFunctionEvent::Resumed)) => {
                    self.suspended = false;
                    self.serve.note(serve::plain(EventKind::Resumed));
                }
                Ok(Some(UsbFunctionEvent::Setup { setup, length })) => {
                    // A new request: whatever stage was under way has ended with the old one.
                    self.stage_ended_by_request(now_ns);
                    self.request = Request {
                        request_type: setup.request_type,
                        request: setup.request,
                        value: setup.value,
                        index: setup.index,
                        length,
                    };
                    if serving {
                        self.serve.note(Event {
                            kind: EventKind::Setup,
                            request: self.request,
                        });
                        self.serve.request_deadline_ns =
                            Some(now_ns.saturating_add(self.control_timeout_ns));
                        self.request_gone = self.serve.gone;
                        self.request_out = (setup.request_type & 0x80 == 0).then_some(length);
                    } else {
                        // Nobody here answers requests. A host that already let it go is no
                        // fault.
                        let _ = self.function.control_stall();
                        self.serve.counters.requests_unanswered += 1;
                    }
                }
                Err(_) => return self.let_go(now_ns),
            }
        }
        if let Some(next) = self.watch(now_ns) {
            return next;
        }
        let mut again = false;
        if serving && let Some(stream) = self.data.as_deref_mut() {
            // A stream that fails leaves its jobs where they are, for the next tick.
            again = self
                .serve
                .run(stream, &mut *self.function, now_ns)
                .unwrap_or(false);
        }
        // Events left unread with nobody's answer awaited: the next tick reads on at once.
        let unread = !drained && self.serve.request_deadline_ns.is_none();
        let wakes = self.function.wait_handle().is_some();
        // A consumer that rings the job bell wakes the driver when it posts, as the function does
        // when transfers move: neither is polled, and the backstop catches a lost wake.
        let rings = self.data.as_deref().is_some_and(StreamEndpoint::jobs_wake);
        self.next_ns = match (serving, again) {
            (true, true) => now_ns,
            (_, false) if unread && wakes => now_ns,
            (true, false) if wakes && rings => self.due(now_ns),
            // Nothing tells the driver a consumer has posted a job, so the stream is polled.
            (true, false) => now_ns.saturating_add(SERVE_NS),
            (false, _) if wakes => self.due(now_ns),
            (false, _) => now_ns.saturating_add(POLL_NS),
        };
        if self.watch.next_ns != 0 {
            self.next_ns = self.next_ns.min(self.watch.next_ns);
        }
        self.next_ns
    }

    /// When a function that wakes the driver next needs a tick of its own: when a data stage
    /// under way reaches the control timeout (to be logged), or else at the backstop.
    fn due(&self, now_ns: u64) -> u64 {
        let backstop = now_ns.saturating_add(BACKSTOP_NS);
        let stage = self
            .stage
            .as_ref()
            .filter(|stage| !stage.reported)
            .map(|stage| {
                stage
                    .seen_ns
                    .unwrap_or(now_ns)
                    .saturating_add(self.control_timeout_ns)
            });
        stage.map_or(backstop, |at| at.min(backstop))
    }

    /// A data stage the function began and the host has not ended.
    fn begin_stage(&mut self, to_host: bool) {
        self.stage = Some(Stage {
            to_host,
            seen_ns: None,
            reported: false,
        });
    }

    /// What an answer to the pending request came to. Nothing is pending afterwards, unless
    /// the function said the answer did not fit the request.
    fn answered<T>(&mut self, answer: core::result::Result<T, ErrorKind>) -> Result<T> {
        if !matches!(answer, Err(ErrorKind::InvalidInput)) {
            self.serve.request_deadline_ns = None;
        }
        answer.map_err(status_of)
    }
}

impl UsbFunction for UsbGadget {
    /// The NCM interface's name, as the kernel gave it. `NOT_FOUND` while there is none.
    fn ifname(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = self.ifname.ok_or(Status::NOT_FOUND)?;
        into.get_mut(..name.len)
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(&name.bytes[..name.len]);
        Ok(name.len)
    }

    fn info(&mut self) -> Result<FunctionInfo> {
        Ok(FunctionInfo {
            endpoints: self.serve.endpoints().len() as u8,
            max_transfer: self.serve.max_transfer() as u32,
            max_pending: serve::MAX_PENDING as u16,
            max_events: serve::MAX_EVENTS as u16,
            control_timeout_ms: (self.control_timeout_ns / NS_PER_MS) as u32,
        })
    }

    fn endpoint(&mut self, index: u8) -> Result<EndpointInfo> {
        self.serve
            .endpoints()
            .get(usize::from(index))
            .copied()
            .ok_or(Status::NOT_FOUND)
    }

    fn pair_lent(&mut self) -> Result<bool> {
        Ok(self.holder.is_some())
    }

    fn data_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        if self.data.is_none() {
            return Err(Status::NOT_SUPPORTED);
        }
        into.get_mut(..DATA_STREAM.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(DATA_STREAM.as_bytes());
        Ok(DATA_STREAM.len())
    }

    fn state(&mut self) -> Result<State> {
        Ok(State {
            up: self.up,
            configured: self.configured,
            suspended: self.suspended,
            request_pending: self.serve.request_deadline_ns.is_some(),
        })
    }

    fn control_in(&mut self, data: &[u8]) -> Result<u32> {
        let handed = data.len().min(usize::from(self.request.length));
        let sent = match self.function.control_in(data, CONTROL_STAGE) {
            // Begun: the host takes it when it takes it, and the tick learns how it ended.
            Err(ErrorKind::Timeout) => {
                self.begin_stage(true);
                Ok(handed)
            }
            sent => sent,
        };
        self.answered(sent).map(|sent| sent as u32)
    }

    fn control_out(&mut self, into: &mut [u8]) -> Result<usize> {
        // A stage under way: its bytes, once the host has sent them.
        if self.stage.is_some_and(|stage| !stage.to_host) {
            if into.len() < usize::from(self.request.length) {
                return Err(Status::BUFFER_TOO_SMALL);
            }
            return match self.function.control_end(into) {
                Ok(None) => Err(Status::AGAIN),
                Ok(Some(n)) => {
                    self.stage = None;
                    Ok(n)
                }
                Err(kind) => {
                    self.stage = None;
                    self.serve.counters.errors += 1;
                    Err(status_of(kind))
                }
            };
        }
        // The data stage is taken whole or not at all: a buffer that cannot hold the pending
        // request's data is refused before the function is asked, so nothing is transferred
        // and the request stays pending.
        if self.serve.request_deadline_ns.is_some()
            && self
                .request_out
                .is_some_and(|length| into.len() < usize::from(length))
        {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        match self.function.control_out(into, CONTROL_STAGE) {
            // Accepted, and the host has not sent its bytes yet: the next call takes them.
            Err(ErrorKind::Timeout) => {
                self.serve.request_deadline_ns = None;
                self.begin_stage(false);
                Err(Status::AGAIN)
            }
            came => self.answered(came),
        }
    }

    fn control_stall(&mut self) -> Result<()> {
        let stalled = self.function.control_stall();
        self.answered(stalled)
    }

    fn set_halt(&mut self, endpoint: u8, halted: bool) -> Result<()> {
        self.function.set_halt(endpoint, halted).map_err(status_of)
    }

    fn cancel(&mut self, endpoint: u8) -> Result<u32> {
        let Some(stream) = self.data.as_deref_mut() else {
            return Ok(0);
        };
        // The stream's clock is the tick's: a cancelled job is stamped with the last one.
        let now_ns = self.next_ns;
        self.serve
            .end(stream, JobStatus::Cancelled, now_ns, |job| {
                use lemnos_contract_usb_function::JobKind;
                match job.kind {
                    JobKind::Event => endpoint == 0,
                    JobKind::Send | JobKind::Receive => endpoint != 0 && job.endpoint == endpoint,
                }
            })
            .map_err(status_of)
    }

    fn counters(&mut self) -> Result<Counters> {
        Ok(self.serve.counters)
    }
}

impl Lifecycle for UsbGadget {
    type Needs = UsbGadgetNeeds;

    const TICKS: bool = true;
    /// The holder of the bulk endpoints is told when it goes, so its hold ends with it.
    const TRACKS_CALLERS: bool = true;

    /// The NCM interface's name, once the gadget is bound and the kernel has named it (absent
    /// otherwise, and while the gadget is down), and whether a caller holds the bulk pair (always
    /// there).
    /// The function's wake, when it has one: its events, data stages and transfers wake the
    /// driver, which then polls neither events nor stages.
    fn wait_fd(&self) -> Option<BufferHandle<'_>> {
        self.function.wait_handle()
    }

    fn describe(&self, out: &mut Description) {
        if self.ifname.is_some() {
            out.add(Item::value("ifname", IFNAME));
        }
        out.add(Item::value("pair_lent", PAIR_LENT));
    }

    /// Lends the bulk pair to `caller`, which holds it until it releases it or goes. One holder
    /// at a time: another caller gets `BUSY`, and the same caller asking again gets fresh
    /// descriptors for the same hold. Everything comes from the function's endpoint files, which
    /// the function keeps open while enabled; nothing is opened here.
    fn endpoints(&mut self, caller: CallerId) -> Result<[BufferHandle<'_>; 2]> {
        if self.holder.is_some_and(|holder| holder != caller) {
            return Err(Status::BUSY);
        }
        let handles = self.function.endpoint_handles().map_err(status_of)?;
        self.holder = Some(caller);
        Ok(handles)
    }

    /// A rebind while a caller holds the bulk pair: the live session is parked for the next
    /// instance, which takes it up with the same descriptors, so the gadget never leaves the bus
    /// and the holder's copies keep working. Nothing is parked while the gadget is down or nobody
    /// holds the pair: the rebind is the plain one then.
    fn rebinding(&mut self) -> bool {
        self.up && self.holder.is_some() && self.function.park()
    }

    /// The new instance took the link up when its enable adopted the parked session.
    fn took_up_link(&self) -> core::result::Result<(), &'static str> {
        match self.function.took_up() {
            Some(TookUp::Adopted) if self.up => Ok(()),
            Some(TookUp::Replaced) => Err(LINK_DROPPED_CHANGED),
            _ => Err(LINK_NOT_UP),
        }
    }

    /// Gives up the hold `caller` has. `NOT_FOUND` when it holds none.
    fn release_endpoints(&mut self, caller: CallerId) -> Result<()> {
        if self.holder != Some(caller) {
            return Err(Status::NOT_FOUND);
        }
        self.holder = None;
        Ok(())
    }

    fn caller_gone(&mut self, caller: CallerId) {
        if self.holder == Some(caller) {
            self.holder = None;
        }
    }

    /// A hold the gadget ended (it came down, or the host let its configuration go): the host
    /// closes the holder's END, which tells it to let go of its copies and offer again later.
    fn endpoints_ended(&mut self) -> bool {
        core::mem::take(&mut self.hold_ended)
    }

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        check(cfg)
    }

    fn start(needs: UsbGadgetNeeds, cfg: &Config<'_>) -> Result<Self> {
        let set = descriptor_set(cfg).map_err(|status| refused_settings(cfg, status))?;
        let note = if cfg.str("serial").is_some() || cfg.str("board_serial").is_some() {
            None
        } else if cfg.str("board_serial_error").is_some() {
            Some(NO_SERIAL_READ)
        } else {
            Some(NO_SERIAL)
        };
        let control_timeout_ms = integer(cfg, "control_timeout_ms", 60_000, Some(1_000))
            .map_err(|_| Status::INVALID_ARGUMENT)?;
        if control_timeout_ms == 0 {
            return Err(cfg.refuse(
                Status::INVALID_ARGUMENT,
                RefusalKind::Failed,
                format_args!("the setting control_timeout_ms must be at least 1 millisecond"),
            ));
        }
        let (retry_first_ns, retry_cap_ns) = retry(cfg).map_err(|error| {
            cfg.refuse(
                Status::INVALID_ARGUMENT,
                RefusalKind::Failed,
                format_args!("{error}"),
            )
        })?;
        // The set was built here, so it parses; one that didn't would name no endpoints.
        let serve = {
            let parsed = UsbDescriptors::parse(set.bytes()).ok();
            let named = parsed
                .iter()
                .flat_map(|set| usb_descriptors::endpoints(set.full_speed()))
                .map(|e| EndpointInfo {
                    address: e.address,
                    attributes: e.attributes,
                    max_packet: e.max_packet,
                });
            Serve::new(named, needs.data.is_some())
        };
        Ok(Self {
            function: needs.function,
            data: needs.data,
            set,
            up: false,
            ifname: None,
            note,
            enabled_without: None,
            start_note: note,
            configured: false,
            suspended: false,
            control_timeout_ns: control_timeout_ms as u64 * NS_PER_MS,
            retry_first_ns,
            retry_cap_ns,
            request_gone: 0,
            request_out: None,
            request: Request::default(),
            stage: None,
            notes: Notes::default(),
            serve,
            holder: None,
            hold_ended: false,
            next_ns: 0,
            up_since_ns: 0,
            attempts: 0,
            fault: STARTING,
            pending: false,
            watch: Watch::default(),
        })
    }

    fn notes(&mut self) -> Option<&mut Notes> {
        Some(&mut self.notes)
    }

    fn health(&self) -> Health {
        match (self.up, self.fault) {
            (true, _) => self
                .enabled_without
                .or(self.note)
                .map_or(Health::Ok, Health::Degraded),
            (false, STARTING) => Health::Degraded(STARTING),
            (false, fault) if self.pending => Health::Degraded(fault),
            (false, fault) => Health::Failed(fault),
        }
    }

    /// Down after at least one failed attempt: how many failed in a row, the last reason without
    /// its `: retrying` (the host adds that word), and when the next attempt is due.
    fn retrying(&self) -> Option<Retry> {
        if self.up || self.attempts == 0 {
            return None;
        }
        Some(Retry {
            attempts: self.attempts,
            next_ns: self.next_ns,
            reason: self.fault.strip_suffix(": retrying").unwrap_or(self.fault),
        })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        // A tick before its time is a wake (or a method call): an enabled function that wakes
        // the driver has something to look at, and nothing else does.
        let woken = self.up && self.function.wait_handle().is_some();
        if now_ns < self.next_ns && !woken {
            return Some(self.next_ns);
        }
        Some(if self.up {
            self.keep_up(now_ns)
        } else {
            self.bring_up(now_ns)
        })
    }
}

impl Drop for UsbGadget {
    /// A driver that goes takes its gadget off the bus.
    fn drop(&mut self) {
        let _ = self.function.disable();
    }
}

/// The settings this driver takes, by key and kind. `board_serial` and `board_serial_error` are
/// written by the daemon from the board's identity device, and `identity` names that device: the
/// daemon reads them, and a board file that sets the first two is refused by the daemon.
const KEYS: &[Key] = &[
    Key::optional("vendor", KeyKind::Int),
    Key::optional("product", KeyKind::Int),
    Key::optional("release", KeyKind::Int),
    Key::optional("class", KeyKind::Int),
    Key::optional("subclass", KeyKind::Int),
    Key::optional("protocol", KeyKind::Int),
    Key::optional("manufacturer", KeyKind::Str),
    Key::optional("product_name", KeyKind::Str),
    Key::optional("serial", KeyKind::Str),
    Key::optional("max_power_ma", KeyKind::Int),
    Key::optional("self_powered", KeyKind::Bool),
    Key::optional("control_timeout_ms", KeyKind::Int),
    Key::optional("retry_first_ms", KeyKind::Int),
    Key::optional("retry_cap_ms", KeyKind::Int),
    Key::optional("interfaces", KeyKind::Str),
    Key::optional("interfaces_file", KeyKind::Str),
    Key::optional("identity", KeyKind::Str),
    Key::optional("board_serial", KeyKind::Str),
    Key::optional("board_serial_error", KeyKind::Str),
];

/// An integer setting within `0..=max`, or `default` when it is not given.
fn integer<'a>(
    cfg: &Config<'a>,
    key: &'static str,
    max: i64,
    default: Option<i64>,
) -> core::result::Result<i64, ConfigError<'a>> {
    let range = || ConfigError::new(key, "is out of range");
    match (cfg.get(key), default) {
        (None, Some(default)) => Ok(default),
        (None, None) => Err(ConfigError::new(key, "is required")),
        (Some(_), _) => cfg
            .int(key)
            .filter(|value| (0..=max).contains(value))
            .ok_or_else(range),
    }
}

/// The wait after a failure when `attempts` failed before it: `first` doubled that many times, held
/// to `cap`. Never zero for a `first` of at least 1 ns, and never more than `cap`.
pub const fn backoff_wait(first_ns: u64, cap_ns: u64, attempts: u32) -> u64 {
    // 2^32 times the shortest first wait (1 ms) is past any cap, so the shift stops there.
    let shift = if attempts < 32 { attempts } else { 32 };
    let wait = first_ns.saturating_mul(1 << shift);
    if wait < cap_ns { wait } else { cap_ns }
}

/// The backoff's first wait and cap in nanoseconds, from `retry_first_ms` and `retry_cap_ms`
/// (1000 and 8000 when not given). Each is refused by key when it is out of its bounds: the cap
/// from 1 to [`MAX_RETRY_CAP_MS`], the first wait from 1 to the cap. Nothing is clamped.
///
/// # Errors
///
/// The first of the two settings that is out of its bounds, by key.
pub fn retry<'a>(cfg: &Config<'a>) -> core::result::Result<(u64, u64), ConfigError<'a>> {
    let read = |key: &'static str, default: u64| -> core::result::Result<i64, ConfigError<'a>> {
        match cfg.get(key) {
            None => Ok((default / NS_PER_MS) as i64),
            Some(_) => cfg
                .int(key)
                .ok_or_else(|| ConfigError::new(key, "must be a whole number")),
        }
    };
    let cap = read("retry_cap_ms", BACKOFF_CAP_NS)?;
    if !(1..=MAX_RETRY_CAP_MS).contains(&cap) {
        return Err(ConfigError::new("retry_cap_ms", RETRY_CAP_RANGE));
    }
    let first = read("retry_first_ms", BACKOFF_FIRST_NS)?;
    if first < 1 {
        return Err(ConfigError::new("retry_first_ms", RETRY_FIRST_ZERO));
    }
    if first > cap {
        return Err(ConfigError::new("retry_first_ms", RETRY_FIRST_OVER_CAP));
    }
    Ok((first as u64 * NS_PER_MS, cap as u64 * NS_PER_MS))
}

/// A string setting, if given.
fn string<'a>(
    cfg: &Config<'a>,
    key: &'static str,
) -> core::result::Result<Option<&'a str>, ConfigError<'a>> {
    match (cfg.get(key), cfg.str(key)) {
        (None, _) => Ok(None),
        (Some(_), Some(text)) => Ok(Some(text)),
        (Some(_), None) => Err(ConfigError::new(key, "must be text")),
    }
}

/// The identity the descriptors carry, from the settings. Checked by [`check`].
fn identity<'a>(cfg: &Config<'a>) -> core::result::Result<Identity<'a>, ConfigError<'a>> {
    let self_powered = match (cfg.get("self_powered"), cfg.bool("self_powered")) {
        (None, _) => false,
        (Some(_), Some(value)) => value,
        (Some(_), None) => return Err(ConfigError::new("self_powered", "must be true or false")),
    };
    Ok(Identity {
        vendor: integer(cfg, "vendor", 0xffff, Some(i64::from(LINK_VENDOR)))? as u16,
        product: integer(cfg, "product", 0xffff, Some(i64::from(LINK_PRODUCT)))? as u16,
        release: integer(cfg, "release", 0xffff, Some(i64::from(revision::RELEASE)))? as u16,
        class: integer(cfg, "class", 0xff, Some(COMPOSITE_CLASS.0))? as u8,
        subclass: integer(cfg, "subclass", 0xff, Some(COMPOSITE_CLASS.1))? as u8,
        protocol: integer(cfg, "protocol", 0xff, Some(COMPOSITE_CLASS.2))? as u8,
        manufacturer: string(cfg, "manufacturer")?,
        product_name: string(cfg, "product_name")?,
        serial: string(cfg, "serial")?.or(cfg.str("board_serial")),
        max_power_ma: integer(cfg, "max_power_ma", 500, Some(100))? as u16,
        self_powered,
    })
}

/// The reason both `interfaces` and `interfaces_file` are given, and the one a build without a
/// filesystem gives `interfaces_file`.
const BOTH_INTERFACES: &str = "is given with interfaces: give one of them, not both";
#[cfg(not(feature = "std"))]
const NO_FILESYSTEM: &str = "needs a build with a filesystem: give the interfaces as interfaces";

/// The interfaces text the settings name: the `interfaces` setting, or the file it names. A file
/// that cannot be read is refused by name; a build without a filesystem refuses the file.
#[cfg(feature = "std")]
fn interfaces_text<'a>(
    cfg: &Config<'a>,
) -> core::result::Result<alloc_or_str::Text<'a>, ConfigError<'a>> {
    match (cfg.get("interfaces"), cfg.str("interfaces_file")) {
        (Some(_), Some(_)) => Err(ConfigError::new("interfaces_file", BOTH_INTERFACES)),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map(alloc_or_str::Text::Owned)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => {
                    ConfigError::new("interfaces_file", "names no file: check the path")
                }
                _ => ConfigError::new("interfaces_file", "cannot be read"),
            }),
        _ => Ok(alloc_or_str::Text::Borrowed(
            string(cfg, "interfaces")?.unwrap_or(DEFAULT_INTERFACES),
        )),
    }
}

#[cfg(not(feature = "std"))]
fn interfaces_text<'a>(
    cfg: &Config<'a>,
) -> core::result::Result<alloc_or_str::Text<'a>, ConfigError<'a>> {
    match (cfg.get("interfaces"), cfg.get("interfaces_file")) {
        (Some(_), Some(_)) => Err(ConfigError::new("interfaces_file", BOTH_INTERFACES)),
        (None, Some(_)) => Err(ConfigError::new("interfaces_file", NO_FILESYSTEM)),
        _ => Ok(alloc_or_str::Text::Borrowed(
            string(cfg, "interfaces")?.unwrap_or(DEFAULT_INTERFACES),
        )),
    }
}

/// The interfaces text, borrowed from the settings or read from the file.
mod alloc_or_str {
    pub enum Text<'a> {
        Borrowed(&'a str),
        #[cfg(feature = "std")]
        Owned(std::string::String),
    }

    impl Text<'_> {
        pub fn as_str(&self) -> &str {
            match self {
                Self::Borrowed(text) => text,
                #[cfg(feature = "std")]
                Self::Owned(text) => text,
            }
        }
    }
}

/// Checks the settings this driver takes, with no hardware: the key names and kinds, the identity,
/// the control timeout, the backoff's first wait and cap ([`retry`]), and the interfaces text, which must parse. What the board's serial gives
/// (the addresses of a derived NCM function) is not known until the daemon reads it, so it is not
/// checked here. The host runs this before it makes the device; the daemon runs it before the root
/// phase makes the gadget.
///
/// # Errors
///
/// The first setting this driver refuses, by key.
pub fn check<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
    cfg.check_keys(KEYS)?;
    identity(cfg)?;
    if integer(cfg, "control_timeout_ms", 60_000, Some(1_000))? == 0 {
        return Err(ConfigError::new("control_timeout_ms", "must be 1 to 60000"));
    }
    retry(cfg)?;
    let text = interfaces_text(cfg)?;
    description::build(&identity(cfg)?, text.as_str())
        .map(drop)
        .map_err(|_| ConfigError::new("interfaces", "is not an interfaces description"))?;
    description::check_link(text.as_str()).map_err(|_| {
        ConfigError::new(
            "interfaces",
            "the first interface must be the vendor-class link (class 0xff): the link is interface 0",
        )
    })?;
    // A `function ncm derive` line takes its addresses from the board serial, which only the
    // identity device gives. A gadget that names no identity device can never set it up, so the
    // file is refused here rather than at the daemon's start.
    if cfg.get("identity").is_none()
        && cfg.get("board_serial").is_none()
        && matches!(
            description::functions(text.as_str(), None),
            Err(description::Fault::NoIdentity(_))
        )
    {
        return Err(ConfigError::new("identity", NO_IDENTITY_FOR_DERIVE));
    }
    Ok(())
}

/// The descriptor set the settings describe, with no functions: what the driver writes to ep0. It
/// does not need the board serial that a derived NCM address needs, so a gadget whose serial cannot
/// be read yet still starts (the privileged helper, which makes the tree and reads the serial at
/// each setup, is what waits for it).
///
/// # Errors
///
/// The settings [`check`] refuses.
/// The refusal for settings the descriptor set cannot be built from: the first one [`check`] names,
/// or the status alone when only the descriptors fail.
fn refused_settings(cfg: &Config<'_>, status: Status) -> Status {
    match check(cfg) {
        Err(error) => cfg.refuse(status, RefusalKind::Failed, format_args!("{error}")),
        Ok(()) => cfg.refuse(
            status,
            RefusalKind::Failed,
            format_args!("the USB descriptors cannot be built from the gadget's settings"),
        ),
    }
}

pub fn descriptor_set(cfg: &Config<'_>) -> Result<Set> {
    check(cfg).map_err(|_| Status::INVALID_ARGUMENT)?;
    let identity = identity(cfg).map_err(|_| Status::INVALID_ARGUMENT)?;
    let text = interfaces_text(cfg).map_err(|_| Status::INVALID_ARGUMENT)?;
    description::build(&identity, text.as_str()).map_err(|_: Fault| Status::INVALID_ARGUMENT)
}

/// The descriptor set and the functions the settings describe. The setup that makes the
/// gadget's configfs tree reads the same settings through this, so the two agree.
///
/// # Errors
///
/// The settings [`check`] refuses, and an interfaces description whose derived addresses have no
/// board serial to come from.
pub fn settings(cfg: &Config<'_>) -> Result<(Set, description::Functions)> {
    let set = descriptor_set(cfg)?;
    let text = interfaces_text(cfg).map_err(|_| Status::INVALID_ARGUMENT)?;
    let interfaces = text.as_str();
    // The addresses come from the board's serial fact, and only when there is one in the format.
    let macs = cfg
        .str("board_serial")
        .and_then(|serial| derive::macs(cfg.board(), serial));
    let functions =
        description::functions(interfaces, macs).map_err(|_: Fault| Status::INVALID_ARGUMENT)?;
    Ok((set, functions))
}
