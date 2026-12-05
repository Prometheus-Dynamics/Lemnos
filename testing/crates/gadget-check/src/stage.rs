//! A host that never ends a control request's data stage, on the dummy controller: the device's
//! consumer answers the request, and its call returns at once; the daemon, the device and the bulk
//! pair go on serving; the device logs the stage once, by its request, after the control timeout;
//! and the host's next request ends it.
//!
//! The consumer is `lemnos-usb-echo` (its library, on a thread here), which answers the vendor
//! request [`lemnos_usb_echo::LATE`] [`lemnos_usb_echo::LATE_BY`] after it came. The host here gives
//! that request [`HOST_GIVES`], less than that, so it has gone by the time the answer is handed to
//! the kernel: the data stage is queued with no host to take it, which is a host that never ends a
//! stage. Before the stage went off the call, the consumer's `control_in` waited on it, ran out the
//! daemon's call deadline and abandoned the driver (`ran past its ... deadline`).
//!
//! The gadget is taken down at the end, so the check after this one starts on a controller with no
//! gadget on it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lemnos_client::Client;
use lemnos_contract_usb_function::UsbFunction;
use lemnos_linux::{Roots, SystemMounts};
use lemnos_linux_sys::usbfs::{ControlSetup, UsbfsFile};

use crate::daemon::{self, Lemnosd};
use crate::{EP_IN, EP_OUT, UDC};

/// The gadget this check makes: the link function alone, a control timeout shorter than the time
/// the check watches, and the data stream the consumer moves the bulk bytes on. No NCM function:
/// the check after this one makes `lemnos0` again, and on the harness's kernel (7.3.5) an NCM
/// function made again after one was removed in the same boot ended in a panic in
/// `register_netdevice`.
const BOARD: &str = r#"
format = "lemnos.board"
schema_version = 1

[board]
id = "lemnos-qemu"

[[devices]]
id = "identity"
driver = "system-identity"
config = { serial = "cmdline", serial_key = "lemnos.serial" }

[[devices]]
id = "gadget"
driver = "usb-gadget"
uses = { function = "udc:dummy_udc.0" }
config = { manufacturer = "Lemnos", product_name = "Stage check", identity = "identity", control_timeout_ms = 300, interfaces = "function ffs\ninterface 0xff 0 0 orion-link\nendpoint in bulk\nendpoint out bulk\n" }

[devices.streams.data]
buffers = 8
buffer_bytes = 8192
job_slots = 16
job_bytes = 22
"#;

const BOARD_PATH: &str = "/run/lemnos-stage-board.toml";
const SOCKET: &str = "/run/lemnos-stage/lemnosd.sock";
const LOG: &str = "/run/lemnos-stage.log";
/// A vendor request to interface 0 whose data goes to the host. bRequest 0x51 is the gadget's
/// Microsoft OS descriptor code, which the kernel answers itself; 0x50 reaches the consumer.
const IN_TO_INTERFACE: u8 = 0xc1;
const PLAIN: u8 = 0x50;
/// The length the host asks for.
const LENGTH: u16 = 6;
/// How long the host gives the late request.
const HOST_GIVES: u32 = 50;
/// How long the check watches after the host gave up: longer than the late answer and the
/// control timeout together.
const WATCH: Duration = Duration::from_millis(1000);
/// What a call to the device may take while the stage is under way. Before, it was the daemon's
/// whole call deadline.
const ANSWERED_WITHIN: Duration = Duration::from_millis(150);
/// How long the check waits, after the host's next request was answered, for the daemon to log
/// how the stage ended. The wait ends as the line comes, or as the daemon ends; this bound is only
/// for a daemon that does neither.
const END_WITHIN: Duration = Duration::from_secs(30);

/// The check. `true` when every line passed.
pub fn run() -> bool {
    let mut failures = 0;
    let mut check = |ok: bool, what: &str| {
        say!("{} stage: {what}", if ok { "ok  " } else { "FAIL" });
        failures += usize::from(!ok);
        ok
    };
    let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/lemnos-gadget-check"));
    if let Err(error) =
        fs::create_dir_all("/run/lemnos-stage").and_then(|()| fs::write(BOARD_PATH, BOARD))
    {
        say!("FAIL stage: the board file is written: {error}");
        return false;
    }
    let _ = fs::remove_file(LOG);
    let mut lemnosd = match Lemnosd::start_logged(
        &me.with_file_name("lemnosd"),
        Path::new(BOARD_PATH),
        Path::new(SOCKET),
        Path::new(LOG),
    ) {
        Ok(lemnosd) => lemnosd,
        Err(error) => {
            say!("FAIL stage: the daemon starts on the board file: {error}");
            return false;
        }
    };
    let echo = std::thread::spawn(|| {
        lemnos_usb_echo::serve(SOCKET, "gadget").map_err(|stop| stop.to_string())
    });
    let ran = watched(&mut check, &mut lemnosd);
    if ran.is_some()
        && let Some(pid) = lemnosd.pid()
    {
        measure(pid);
    }
    lemnosd.kill();
    // The consumer ends with the daemon. It is not waited on past a bound: this process ends after
    // the check, and the consumer's end is not what is checked.
    if daemon::wait_until(Duration::from_secs(5), || echo.is_finished()) {
        say!("     stage: the consumer ended: {:?}", echo.join().ok());
    }
    let log = fs::read_to_string(LOG).unwrap_or_default();
    for line in log.lines().filter(|l| l.contains("gadget")) {
        say!("     stage: lemnosd: {line}");
    }
    if let Some(mut timeline) = ran {
        timeline.read();
        if !lines(&log, &mut check) {
            timeline.say();
        }
    }
    let down = lemnos_linux::teardown_gadget(
        &Roots {
            configfs: Path::new("/sys/kernel/config"),
            mounts: Path::new("/dev/usb-ffs"),
            udc_class: Path::new("/sys/class/udc"),
        },
        UDC,
        &mut SystemMounts,
    );
    // The teardown leaves the gadget's own directory and its strings, which configfs removes
    // only with rmdir; the check after this one starts with no gadget at all.
    let gadget = Path::new(crate::GADGET_DIR);
    let languages: Vec<PathBuf> = fs::read_dir(gadget.join("strings"))
        .map(|dir| dir.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    let removed = languages
        .iter()
        .try_for_each(fs::remove_dir)
        .and_then(|()| fs::remove_dir(gadget));
    if removed.is_err() {
        let left: Vec<_> = fs::read_dir(gadget)
            .map(|dir| dir.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        say!("     stage: the gadget's directory holds {left:?}");
    }
    check(
        down.is_ok() && removed.is_ok() && !gadget.exists(),
        &format!("the gadget is taken down for the next check ({down:?}, {removed:?})"),
    );
    failures == 0
}

/// The host's side, while the daemon and the consumer run. The timeline from the late request on
/// when the host got as far as the stage: the daemon's lines are checked then.
fn watched(check: &mut impl FnMut(bool, &str) -> bool, lemnosd: &mut Lemnosd) -> Option<Timeline> {
    let Some(path) = crate::host::find_device(Duration::from_secs(60)) else {
        check(false, "the host sees the gadget on the bus");
        return None;
    };
    let usb = match UsbfsFile::open(&path) {
        Ok(usb) => usb,
        Err(error) => {
            check(false, &format!("open {}: {error}", path.display()));
            return None;
        }
    };
    // The device is on the bus as soon as it enumerates, a moment before the host sets its
    // configuration: until then usbfs has no interface 0 and a claim gets ENOENT. Only that
    // answer is asked again, for a bounded time; any other is the check's failure at once.
    let configured_by = Instant::now() + Duration::from_secs(10);
    loop {
        match usb.claim_interface(0) {
            Ok(()) => break,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && Instant::now() < configured_by =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                check(false, &format!("claim the vendor interface: {error}"));
                return None;
            }
        }
    }
    let client = match Client::connect(SOCKET, "stage-check") {
        Ok(client) => client,
        Err(error) => {
            check(false, &format!("connect to the daemon: {error:?}"));
            return None;
        }
    };
    let mut device = match client.open::<dyn UsbFunction>("gadget") {
        Ok(device) => device,
        Err(error) => {
            check(
                false,
                &format!("open the gadget through the daemon: {error:?}"),
            );
            return None;
        }
    };
    let setup = |request| ControlSetup {
        request_type: IN_TO_INTERFACE,
        request,
        value: 0,
        index: 0,
    };
    let mut got = [0u8; LENGTH as usize];
    // The consumer serves once the host has configured the device; the first answer says it does.
    let until = Instant::now() + Duration::from_secs(20);
    let first = loop {
        let answer = usb.control_in(setup(PLAIN), &mut got, 1000);
        if answer.is_ok() || Instant::now() >= until {
            break answer;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !check(
        first.as_ref().ok() == Some(&6) && got == *b"lemnos",
        &format!("a vendor request is answered with the consumer's bytes ({first:?}, {got:02x?})"),
    ) {
        return None;
    }

    // The late request: the host gives up on it before the answer comes.
    let mut timeline = Timeline::new();
    let late = usb.control_in(setup(lemnos_usb_echo::LATE), &mut got, HOST_GIVES);
    check(
        late.as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(ETIMEDOUT)),
        &format!("the host gives up on the late request after {HOST_GIVES} ms ({late:?})"),
    );
    let gave_up = Instant::now();
    timeline.mark("the host gave up on the late request");
    let mut slowest = Duration::ZERO;
    let mut calls = 0u32;
    let mut refused = None;
    while gave_up.elapsed() < WATCH {
        let started = Instant::now();
        if let Err(error) = device.state() {
            refused.get_or_insert(error);
        }
        slowest = slowest.max(started.elapsed());
        calls += 1;
        timeline.read();
        std::thread::sleep(Duration::from_millis(10));
    }
    check(
        refused.is_none() && slowest < ANSWERED_WITHIN,
        &format!(
            "while the stage is under way the device answers: {calls} calls, the slowest {slowest:?} (under {ANSWERED_WITHIN:?}), refused {refused:?}"
        ),
    );
    // Fewer bytes than a packet: a short packet ends the consumer's receive.
    let pattern: Vec<u8> = (0..100u32).map(|i| (i * 7) as u8).collect();
    let mut back = vec![0u8; 512];
    let sent = usb.bulk_out(EP_OUT, &pattern, 5000);
    let came = usb.bulk_in(EP_IN, &mut back, 5000);
    check(
        sent.as_ref().ok() == Some(&100)
            && came.as_ref().ok() == Some(&100)
            && back[..100] == pattern[..],
        &format!(
            "the bulk pair echoes while the stage is under way (sent {sent:?}, back {came:?})"
        ),
    );
    // The host's next request ends the stage, and is answered.
    got = [0; LENGTH as usize];
    timeline.mark("the host sends its next request");
    let next = usb.control_in(setup(PLAIN), &mut got, 5000);
    timeline.mark(&format!("the host's next request came back: {next:?}"));
    check(
        next.as_ref().ok() == Some(&6) && got == *b"lemnos",
        &format!("the host's next request is answered ({next:?}, {got:02x?})"),
    );
    // The stage's end is the daemon's to log: waited on until the line is there, or the daemon
    // has ended (its lines are all in the file then: they go to it unbuffered), within a bound
    // only a hang reaches.
    let until = Instant::now() + END_WITHIN;
    loop {
        if timeline.read() {
            break;
        }
        if lemnosd.ended() {
            timeline.mark("the daemon ended");
            timeline.read();
            break;
        }
        if Instant::now() >= until {
            timeline.mark(&format!("no end of the stage logged within {END_WITHIN:?}"));
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Some(timeline)
}

/// The control requests and the echoes the measure times.
const MEASURED: usize = 40;
/// The windows the daemon's wakes are counted over.
const WINDOW: Duration = Duration::from_secs(2);

/// The gadget link's cost and latency, said for the record and never a pass or fail (QEMU's timing
/// is the host's): the daemon's wakes per second (its threads' context switches) while the consumer
/// holds the data stream and nothing moves, and while the host echoes on the bulk pair without a
/// break; a vendor request's round trip; and a short bulk echo's round trip, out, through the
/// consumer's data stream, and back. One line each, `stage: measure: <name> <numbers>`, so two
/// runs compare by name.
fn measure(pid: u32) {
    let Some(path) = crate::host::find_device(Duration::from_secs(5)) else {
        say!("     stage: measure: no device");
        return;
    };
    let Ok(usb) = UsbfsFile::open(&path) else {
        say!("     stage: measure: the device does not open");
        return;
    };
    if usb.claim_interface(0).is_err() {
        say!("     stage: measure: interface 0 is not claimed");
        return;
    }
    let setup = ControlSetup {
        request_type: IN_TO_INTERFACE,
        request: PLAIN,
        value: 0,
        index: 0,
    };
    let mut got = [0u8; LENGTH as usize];
    let pattern: Vec<u8> = (0..100u32).map(|i| (i * 7) as u8).collect();
    let mut back = vec![0u8; 512];
    let echo = |back: &mut [u8]| {
        usb.bulk_out(EP_OUT, &pattern, 5000).ok() == Some(100)
            && usb.bulk_in(EP_IN, back, 5000).ok() == Some(100)
    };
    // Settled first: the stage before this one is over, and nothing moves.
    std::thread::sleep(Duration::from_millis(500));
    let each = threads(pid);
    let before = switches(pid);
    std::thread::sleep(WINDOW);
    let idle = switches(pid).saturating_sub(before);
    say!(
        "     stage: measure: idle-wakes-per-s {:.0} (the consumer holds the data stream, {WINDOW:?})",
        idle as f64 / WINDOW.as_secs_f64()
    );
    say!(
        "     stage: measure: idle-threads {}",
        busiest(pid, &each, WINDOW)
    );
    let mut control = Vec::with_capacity(MEASURED);
    for _ in 0..MEASURED {
        let started = Instant::now();
        if usb.control_in(setup, &mut got, 1000).ok() == Some(6) {
            control.push(started.elapsed());
        }
    }
    say!(
        "     stage: measure: control-round-trip-us {}",
        spread(&mut control)
    );
    let mut bulk = Vec::with_capacity(MEASURED);
    for _ in 0..MEASURED {
        let started = Instant::now();
        if echo(&mut back) {
            bulk.push(started.elapsed());
        }
    }
    say!(
        "     stage: measure: bulk-echo-round-trip-us {}",
        spread(&mut bulk)
    );
    let each = threads(pid);
    let before = switches(pid);
    let started = Instant::now();
    let mut echoes = 0u32;
    while started.elapsed() < WINDOW {
        echoes += u32::from(echo(&mut back));
    }
    let busy = switches(pid).saturating_sub(before);
    say!(
        "     stage: measure: busy-wakes-per-s {:.0} ({echoes} echoes in {:?})",
        busy as f64 / started.elapsed().as_secs_f64(),
        started.elapsed()
    );
    say!(
        "     stage: measure: busy-threads {}",
        busiest(pid, &each, started.elapsed())
    );
}

/// As [`measure`], while a holder has the bulk pair and nobody is served the data stream: the
/// daemon's wakes per second with nothing moving, and the round trip of a vendor request, which
/// nobody answers, so the driver stalls it as it reads it.
pub(crate) fn measure_held(pid: u32) {
    let Some(path) = crate::host::find_device(Duration::from_secs(5)) else {
        say!("     held: measure: no device");
        return;
    };
    let Ok(usb) = UsbfsFile::open(&path) else {
        say!("     held: measure: the device does not open");
        return;
    };
    if usb.claim_interface(0).is_err() {
        say!("     held: measure: interface 0 is not claimed");
        return;
    }
    std::thread::sleep(Duration::from_millis(500));
    let each = threads(pid);
    let before = switches(pid);
    std::thread::sleep(WINDOW);
    let idle = switches(pid).saturating_sub(before);
    say!(
        "     held: measure: idle-wakes-per-s {:.0} (a holder has the pair, {WINDOW:?})",
        idle as f64 / WINDOW.as_secs_f64()
    );
    say!(
        "     held: measure: idle-threads {}",
        busiest(pid, &each, WINDOW)
    );
    // The daemon's files on ep0, and which are open non-blocking: the session's, and the ep0
    // watch's own open without it.
    let ep0: Vec<String> = fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|fd| fs::read_link(fd.path()).is_ok_and(|to| to.ends_with("ep0")))
        .map(|fd| {
            let flags = fs::read_to_string(format!(
                "/proc/{pid}/fdinfo/{}",
                fd.file_name().to_string_lossy()
            ))
            .ok()
            .and_then(|info| {
                info.lines()
                    .find_map(|l| l.strip_prefix("flags:"))
                    .and_then(|f| u32::from_str_radix(f.trim(), 8).ok())
            })
            .unwrap_or(0);
            if flags & 0o4000 != 0 {
                "nonblocking"
            } else {
                "blocking"
            }
            .to_string()
        })
        .collect();
    say!("     held: measure: ep0-files {}", ep0.join(" "));
    let setup = ControlSetup {
        request_type: IN_TO_INTERFACE,
        request: PLAIN,
        value: 0,
        index: 0,
    };
    let mut got = [0u8; LENGTH as usize];
    let mut stalled = Vec::with_capacity(MEASURED);
    for _ in 0..MEASURED {
        let started = Instant::now();
        if usb.control_in(setup, &mut got, 1000).is_err() {
            stalled.push(started.elapsed());
        }
    }
    say!(
        "     held: measure: stall-round-trip-us {}",
        spread(&mut stalled)
    );
}

/// The context switches of every thread of `pid` so far, voluntary and not: a thread's wakes.
fn switches(pid: u32) -> u64 {
    threads(pid).iter().map(|(_, n)| n).sum()
}

/// Each thread of `pid`, by its id and name, with its context switches so far.
fn threads(pid: u32) -> Vec<(String, u64)> {
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|task| {
            let status = fs::read_to_string(task.path().join("status")).ok()?;
            let name = status
                .lines()
                .find_map(|l| l.strip_prefix("Name:"))?
                .trim()
                .to_string();
            let count = status
                .lines()
                .filter(|l| {
                    l.starts_with("voluntary_ctxt_switches:")
                        || l.starts_with("nonvoluntary_ctxt_switches:")
                })
                .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                .sum::<u64>();
            Some((
                format!("{}:{name}", task.file_name().to_string_lossy()),
                count,
            ))
        })
        .collect()
}

/// The threads that woke most between `before` and now, most first: `name=<per s>` each.
fn busiest(pid: u32, before: &[(String, u64)], over: Duration) -> String {
    let mut woke: Vec<(String, u64)> = threads(pid)
        .into_iter()
        .map(|(id, n)| {
            let was = before.iter().find(|(b, _)| *b == id).map_or(0, |(_, n)| *n);
            (id, n.saturating_sub(was))
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    woke.sort_by_key(|w| std::cmp::Reverse(w.1));
    woke.iter()
        .take(8)
        .map(|(id, n)| format!("{id}={:.0}", *n as f64 / over.as_secs_f64()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `n=<count> median=<us> p90=<us> max=<us>` of the times, or `n=0`.
fn spread(times: &mut [Duration]) -> String {
    if times.is_empty() {
        return "n=0".into();
    }
    times.sort();
    let at = |q: usize| times[(times.len() - 1) * q / 100].as_micros();
    format!(
        "n={} median={} p90={} max={}",
        times.len(),
        at(50),
        at(90),
        at(100)
    )
}

/// What the daemon logged and what the host did, each with when the check saw it, from the late
/// request on: said when the stage's lines fail, so a failure shows the window it fell in.
struct Timeline {
    start: Instant,
    /// The daemon's lines read so far.
    seen: usize,
    entries: Vec<(Duration, String)>,
}

impl Timeline {
    fn new() -> Self {
        let mut timeline = Self {
            start: Instant::now(),
            seen: 0,
            entries: Vec::new(),
        };
        timeline.read();
        timeline.mark("the host makes the late request");
        timeline
    }

    fn mark(&mut self, what: &str) {
        self.entries
            .push((self.start.elapsed(), format!("host: {what}")));
    }

    /// Reads the daemon's lines that are new since the last read. Whether its log holds the
    /// stage's end.
    fn read(&mut self) -> bool {
        let log = fs::read_to_string(LOG).unwrap_or_default();
        let at = self.start.elapsed();
        // A line is whole once its newline is written; the rest is read again next time.
        let whole = log.rfind('\n').map_or("", |end| &log[..end]);
        for line in whole.lines().skip(self.seen) {
            self.entries.push((at, format!("lemnosd: {line}")));
            self.seen += 1;
        }
        ended_line(&log).is_some()
    }

    fn say(&self) {
        for (at, what) in &self.entries {
            say!("     stage: +{:>6} ms {what}", at.as_millis());
        }
    }
}

/// The lines the daemon wrote: the stage logged once by its request, its end logged, and no call
/// that ran past its deadline.
fn lines(log: &str, check: &mut impl FnMut(bool, &str) -> bool) -> bool {
    let word = u32::from(IN_TO_INTERFACE) << 24
        | u32::from(lemnos_usb_echo::LATE) << 16
        | u32::from(LENGTH);
    let waiting = format!("lemnosd: gadget: {}: {word}", note::STAGE_WAITING);
    let count = log.lines().filter(|l| unprefixed(l) == waiting).count();
    check(
        count == 1,
        &format!("the stage is logged once by its request, {word:#010x} ({count} lines)"),
    );
    let ended = check(
        ended_line(log).is_some(),
        &format!("the stage's end is logged ({:?})", ended_line(log)),
    );
    let overrun = log.lines().find(|l| l.contains("ran past its"));
    check(
        overrun.is_none(),
        &format!("no call or tick ran past its deadline ({overrun:?})"),
    );
    ended
}

/// The line that says how the stage ended: abandoned by the host's next request, or ended late.
fn ended_line(log: &str) -> Option<&str> {
    log.lines().map(unprefixed).find(|l| {
        l.starts_with("lemnosd: gadget: ")
            && (l.contains(note::STAGE_ABANDONED) || l.contains(note::STAGE_ENDED_LATE))
    })
}

/// A daemon line without its monotonic stamp and its log level (`[   48.885861] <6>`), either of
/// which may be absent: the notes are matched on what follows them.
fn unprefixed(line: &str) -> &str {
    lemnos_linux_sys::stderr::strip_level(lemnos_linux_sys::stderr::unstamped(line))
}

/// `ETIMEDOUT`, which usbfs gives a control transfer that ran out its timeout.
const ETIMEDOUT: i32 = 110;

/// The driver's note texts, written out: the check shares no text with the driver it checks, so a
/// changed note shows up here as a missing line.
mod note {
    pub const STAGE_WAITING: &str = "a control request's data stage has waited the control timeout for the host to end it; it is left to the host, which ends it with a new request or a reset (request as bmRequestType << 24 | bRequest << 16 | wLength)";
    pub const STAGE_ABANDONED: &str = "the host abandoned a control request's data stage";
    pub const STAGE_ENDED_LATE: &str = "the control data stage reported waiting has ended";
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting_line() -> String {
        let word = u32::from(IN_TO_INTERFACE) << 24
            | u32::from(lemnos_usb_echo::LATE) << 16
            | u32::from(LENGTH);
        format!("lemnosd: gadget: {}: {word}", note::STAGE_WAITING)
    }

    /// What `lines` said of the stage's log line count: whether its first check passed.
    fn counted_once(log: &str) -> bool {
        let mut first = None;
        lines(log, &mut |ok, _what| {
            first.get_or_insert(ok);
            ok
        });
        first.unwrap()
    }

    /// The daemon stamps its lines when standard error is not the journal, as in the QEMU guest: the
    /// stage's line is counted with its stamp stripped.
    #[test]
    fn a_stamped_stage_line_is_counted() {
        let line = waiting_line();
        assert!(counted_once(&format!("[   48.885861] {line}\n")));
        assert!(counted_once(&format!("{line}\n")));
        assert!(counted_once(&format!("[   48.885861] <6>{line}\n")));
        assert!(counted_once(&format!("<6>{line}\n")));
        assert!(!counted_once(&format!(
            "[   48.885861] {line}\n[   49.000001] {line}\n"
        )));
        assert!(!counted_once("[   48.885861] lemnosd: gadget: other\n"));
    }
}
