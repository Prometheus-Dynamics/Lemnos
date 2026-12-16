//! `lemnosd [--version] [--sim] [--board PATH] [--socket PATH] [--check]
//!          [--packages DIR] [--package-keys FILE] [--package-mode signed|open]
//!          [--log-level error|warn|info|debug]`
//!
//! `--version` prints `lemnosd <version> (<commit>)` and exits. Every start writes that same line
//! first on the error output, before anything else.
//!
//! Driver packages are off unless `--packages` (or `LEMNOSD_PACKAGES`) names a directory. They
//! then load in signed mode, against the keys in `--package-keys` (`LEMNOSD_PACKAGE_KEYS`),
//! unless `--package-mode open` (`LEMNOSD_PACKAGE_MODE`) says any package may run. What was
//! loaded and what was refused goes to the error output, and to `lemnos-ctl packages`. A
//! statically linked build loads none, and says so.

use std::io::Write;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use lemnos_host::Options;
use lemnos_host::board::parse_lenient;
use lemnos_linux::LinuxBoard;
use lemnos_linux::SharedHelper;
use lemnos_linux::hotplug::BoardHints;
use lemnos_linux_sys::poll::{POLLIN, poll_one};
use lemnos_linux_sys::signal::{SIGINT, SIGTERM, SignalFd};
use lemnos_sim::SimBoard;
use lemnosd::gadget;
use lemnosd::helper;
use lemnosd::packages::{PackageConfig, add_packages};
use lemnosd::privilege;
use lemnosd::{Config, DEFAULT_BOARD, DEFAULT_SOCKET, Service};

/// The version line: the package version and the Lemnos source commit this binary was built from.
const VERSION_LINE: &str = env!("LEMNOS_VERSION_LINE");

const USAGE: &str = "lemnosd [--version] [--sim] [--board PATH] [--socket PATH] [--check] \
     [--packages DIR] [--package-keys FILE] [--package-mode signed|open] \
     [--log-level error|warn|info|debug]";

/// Prints each way the live device tree differs from the board file, from the SoC map the board
/// names (read from `$LEMNOS_SOCS`, `/usr/share/lemnos/socs` by default). Reports only.
fn soc_map(board: &lemnos_host::board::BoardFile) -> Option<lemnos_devtree::SocMap> {
    let dir = std::env::var("LEMNOS_SOCS").unwrap_or_else(|_| "/usr/share/lemnos/socs".into());
    let soc = board.board.soc.as_deref()?;
    let path = format!("{dir}/{soc}.toml");
    match std::fs::read_to_string(&path)
        .map_err(|e| format!("{path}: {e}"))
        .and_then(|text| lemnos_devtree::SocMap::parse(&text))
    {
        Ok(map) => Some(map),
        Err(error) => {
            log_warn(&format!("live tree not checked: {error}"));
            None
        }
    }
}

/// The registers each controller with a `look` table in the SoC map is read at, for the record of a
/// stall, by its platform device name: what [`LinuxBoard::look_at_controllers`] takes.
fn controller_looks(map: Option<&lemnos_devtree::SocMap>) -> Vec<(String, lemnos_linux::LookSpec)> {
    let Some(map) = map else {
        return Vec::new();
    };
    map.controllers
        .values()
        .filter_map(|controller| {
            let look = controller.look.as_ref()?;
            let device = controller.sysfs.clone()?;
            let index = |name: &str| look.registers.iter().position(|(n, _)| n == name);
            let guard = look
                .guard
                .as_deref()
                .and_then(|name| look.offset(name))
                .zip(look.guard_mask)
                .map(|(offset, mask)| lemnos_linux::LookGuard { offset, mask });
            let spec = lemnos_linux::LookSpec {
                resource: look.resource,
                registers: look.registers.clone(),
                twice: look.twice.iter().filter_map(|name| index(name)).collect(),
                guard,
            };
            Some((device, spec))
        })
        .collect()
}

/// Prints each way the live device tree differs from the board file, from its SoC map. Run in the root
/// phase after its claim and before the drop, so a node the root phase gave to the module is checked
/// as it now is. GPIO lines are read through the GPIO character device, never debugfs. Runs once, at
/// the start.
fn report_live_tree(board: &lemnos_host::board::BoardFile, map: Option<&lemnos_devtree::SocMap>) {
    let Some(map) = map else {
        return;
    };
    let chips: Vec<(String, u32)> = lemnos_linux::gpio_chips(std::path::Path::new("/dev"))
        .into_iter()
        .map(|chip| (chip.label, chip.lines))
        .collect();
    let live = lemnos_devtree::check::Live {
        tree: std::path::Path::new("/proc/device-tree"),
        sys: std::path::Path::new("/sys/bus/platform/devices"),
        gpio_chips: &chips,
        udc: std::path::Path::new("/sys/class/udc"),
        gpio_line: &|label, line| look_at_gpio(std::path::Path::new("/dev"), label, line),
        regulators: std::path::Path::new("/sys/class/regulator"),
    };
    let findings = lemnos_devtree::check(board, map, &live);
    for problem in &findings.problems {
        log_warn(&format!("live tree: {problem}"));
    }
    for note in &findings.notes {
        log_info(&format!("live tree note: {note}"));
    }
}

/// A GPIO line, as the backend sees it through the character device, in the check's terms.
fn look_at_gpio(
    dev: &std::path::Path,
    label: &str,
    line: u32,
) -> Result<lemnos_devtree::check::GpioLook, String> {
    use lemnos_devtree::check::GpioLook;
    lemnos_linux::look_at_gpio(dev, label, line).map(|look| match look {
        lemnos_linux::LineLook::Held { consumer, output } => GpioLook::Held { consumer, output },
        lemnos_linux::LineLook::Free { high } => GpioLook::Free { high },
    })
}

fn complain(text: &str) -> ExitCode {
    lemnos_linux_sys::stderr::log(lemnosd::LogLevel::Error, &format!("lemnosd: {text}"));
    ExitCode::FAILURE
}

fn log_warn(text: &str) {
    lemnos_linux_sys::stderr::log(lemnosd::LogLevel::Warn, &format!("lemnosd: {text}"));
}

fn log_info(text: &str) {
    lemnos_linux_sys::stderr::log(lemnosd::LogLevel::Info, &format!("lemnosd: {text}"));
}

fn drivers() -> Vec<lemnos_host::DriverEntry> {
    #[allow(unused_mut)]
    let mut drivers = lemnosd::builtin::drivers();
    #[cfg(feature = "fake-devices")]
    {
        use lemnos_fake_devices::{
            FakeAccelerometer, FakeCounter, FakeFan, FakeFifoAccelerometer, FakeFifoGyroscope,
            FakeGyroscope, FakeMagnetometer, FakeSampledAccelerometer, FakeThermalZone,
        };
        use lemnos_host::entry;
        drivers.extend([
            entry::<FakeAccelerometer>(),
            entry::<FakeGyroscope>(),
            entry::<FakeMagnetometer>(),
            entry::<FakeCounter>(),
            entry::<FakeFifoAccelerometer>(),
            entry::<FakeFifoGyroscope>(),
            entry::<FakeSampledAccelerometer>(),
            entry::<FakeFan>(),
            entry::<FakeThermalZone>(),
        ]);
    }
    drivers
}

fn wait_for_signal(signals: &SignalFd) -> std::io::Result<()> {
    loop {
        poll_one(signals.as_fd(), POLLIN, None)?;
        if signals.read()?.is_some() {
            return Ok(());
        }
    }
}

/// The gadget helper's daemon end, shared by the USB gadgets, with each gadget's controller name
/// and index in the helper.
type GadgetHelper = (Arc<Mutex<helper::Client>>, Vec<(String, u32)>);

/// The machine's hardware, through the kernel module where it's loaded, and the USB gadgets through
/// the gadget helper when the root phase started one.
fn linux_board(gadget_helper: Option<&GadgetHelper>) -> LinuxBoard {
    let mut board = LinuxBoard::new();
    if let Some((client, gadgets)) = gadget_helper {
        let shared: SharedHelper = client.clone();
        board.use_gadget_helper(shared, gadgets.clone());
    }
    if let Err(error) = board.open_module()
        && error.kind() != std::io::ErrorKind::NotFound
    {
        let _ = complain(&format!("not using the kernel module: {error}"));
    }
    board
}

/// The route-A check's seam (feature `testing-boot-roots`, never shipped): the boot chain from
/// `LEMNOSD_TEST_BOOT_ROOTS=CHOSEN:SYS:DEV`, set before the root phase, which reads it first.
#[cfg(feature = "testing-boot-roots")]
fn test_boot_roots() {
    let Some(value) = std::env::var_os("LEMNOSD_TEST_BOOT_ROOTS") else {
        return;
    };
    let value = value.to_string_lossy().into_owned();
    let parts: Vec<&str> = value.split(':').collect();
    if let [chosen, sys, dev] = parts[..] {
        let roots = lemnos_slot_store::boot_node::BootRoots {
            chosen: PathBuf::from(chosen),
            sys: PathBuf::from(sys),
            dev: PathBuf::from(dev),
        };
        if let Ok(mut held) = lemnos_slot_store::boot_node::TEST_ROOTS.lock() {
            *held = Some(roots);
        }
        lemnos_linux_sys::stderr::line(&format!("lemnosd: test boot roots {value}"));
    } else {
        lemnos_linux_sys::stderr::line(&format!(
            "lemnosd: LEMNOSD_TEST_BOOT_ROOTS is not CHOSEN:SYS:DEV: {value}"
        ));
    }
}

fn main() -> ExitCode {
    // The version line comes first: `--version` prints it and stops; a start writes it as its first
    // line, before the trace, the signals or anything else.
    if std::env::args().skip(1).any(|arg| arg == "--version") {
        let _ = writeln!(std::io::stdout(), "{VERSION_LINE}");
        return ExitCode::SUCCESS;
    }
    // Lines are stamped with CLOCK_MONOTONIC unless standard error is the journal, which times each
    // line itself: decided once, here, before the first line and before any helper is forked.
    lemnos_linux_sys::stderr::stamp_unless_journal();
    // Resolve the log level before writing any line: `--log-level` wins over `LEMNOS_LOG`, default
    // `info`.
    let var = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
    let mut board = var("LEMNOSD_BOARD", DEFAULT_BOARD);
    let mut socket = var("LEMNOSD_SOCKET", DEFAULT_SOCKET);
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let mut packages = set("LEMNOSD_PACKAGES").map(PathBuf::from);
    let mut package_keys = set("LEMNOSD_PACKAGE_KEYS").map(PathBuf::from);
    let mut package_mode = var("LEMNOSD_PACKAGE_MODE", "signed");
    let mut user = set("LEMNOSD_USER").and_then(|value| value.into_string().ok());
    let mut group = set("LEMNOSD_GROUP").and_then(|value| value.into_string().ok());
    let mut groups = set("LEMNOSD_GROUPS").and_then(|value| value.into_string().ok());
    let mut log_level_arg = set("LEMNOS_LOG").and_then(|value| value.into_string().ok());
    let mut sim = false;
    let mut check = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--board" => board = args.next().unwrap_or_default(),
            "--socket" => socket = args.next().unwrap_or_default(),
            "--packages" => packages = args.next().map(PathBuf::from),
            "--package-keys" => package_keys = args.next().map(PathBuf::from),
            "--package-mode" => package_mode = args.next().unwrap_or_default(),
            "--user" => user = args.next(),
            "--group" => group = args.next(),
            "--groups" => groups = args.next(),
            "--log-level" => log_level_arg = Some(args.next().unwrap_or_default()),
            "--sim" => sim = true,
            "--check" => check = true,
            _ => return complain(USAGE),
        }
    }
    if let Some(level_str) = &log_level_arg {
        let Some(level) = lemnosd::LogLevel::parse(level_str) else {
            return complain(&format!(
                "invalid log level {level_str:?}: expected error, warn, info or debug"
            ));
        };
        lemnosd::set_log_level(level);
    }
    lemnos_linux_sys::stderr::log(lemnosd::LogLevel::Info, VERSION_LINE);
    // The start trace (`LEMNOSD_START_TRACE=1`): the start's steps and each device's bind and first
    // tick, stamped, for the watchdog hand-over's gap to be measured in its pieces.
    let tracing = std::env::var_os("LEMNOSD_START_TRACE").is_some_and(|v| !v.is_empty());
    // The stop point (`LEMNOSD_STOP_AFTER=root-phase` or `bind:<device id>`): this start stops itself right after
    // the trace line that ends that stage, for the QEMU watchdog check. It is honoured only with the trace on.
    let stop_after = std::env::var("LEMNOSD_STOP_AFTER")
        .ok()
        .filter(|v| !v.is_empty());
    if tracing {
        lemnosd::start_trace_on();
        lemnos_host::set_start_trace(lemnosd::start_trace_line);
        if let Some(text) = stop_after {
            let Some(point) = lemnosd::StopAfter::parse(&text) else {
                return complain(&format!(
                    "LEMNOSD_STOP_AFTER is not root-phase or bind:<device id>: {text}"
                ));
            };
            lemnosd::stop_after_on(point);
        }
        lemnosd::start_trace_line("exec");
    } else if stop_after.is_some() {
        log_warn("LEMNOSD_STOP_AFTER is honoured only with LEMNOSD_START_TRACE: not stopping");
    }
    // The stop signals are blocked from here on, before the board is read, the privilege phase
    // forks anything, or a thread starts: the lane log's, below, is the first. A thread started
    // before this line keeps them unblocked, and a stop sent to the process is delivered there:
    // the process dies with none of its stop done, and systemd reports it as a clean one. Until
    // this line a SIGTERM takes the process down with the default action (status 143), so a stop
    // that comes during start-up is a crash, not a stop. Pending until `wait_for_signal` reads
    // them, the signal is then handled as any other.
    let signals = match SignalFd::new(&[SIGTERM, SIGINT]) {
        Ok(signals) => signals,
        Err(error) => return complain(&format!("signals: {error}")),
    };
    // The lane log (`LEMNOSD_LANE_LOG=<file>`): each call's and tick's wait for its lane and run
    // time, for a board run. Made here, while lemnosd is still root.
    let lane_log_path = set("LEMNOSD_LANE_LOG");
    let lane_log = match lane_log_path.as_deref() {
        Some(path) => match lemnosd::lane_log::start(Path::new(path)) {
            Ok((log, devices)) => {
                lemnos_host::set_lane_log(log);
                Some(devices)
            }
            Err(error) => return complain(&format!("LEMNOSD_LANE_LOG: {error}")),
        },
        None => None,
    };
    // Stall records (`LEMNOSD_DIAGNOSTICS=<dir>`): one file for each stream stall, with what lemnosd
    // saw at that moment. The directory is made here, while lemnosd is still root.
    let stall_writer = match set("LEMNOSD_DIAGNOSTICS") {
        Some(dir) => {
            match lemnosd::stall_record::start(
                Path::new(&dir),
                lane_log_path.as_deref().map(Path::new),
            ) {
                Ok((records, writer)) => {
                    lemnos_host::set_stall_log(records);
                    Some(writer)
                }
                Err(error) => return complain(&format!("LEMNOSD_DIAGNOSTICS: {error}")),
            }
        }
        None => None,
    };
    // The host's warnings are journal lines at warning priority, with or without the start trace.
    lemnos_host::set_warning_sink(lemnosd::warning_line);
    let packages = PackageConfig {
        dir: packages,
        keys: package_keys,
        open: match package_mode.as_str() {
            "signed" => false,
            "open" => true,
            _ => return complain(USAGE),
        },
    };
    let text = match std::fs::read_to_string(&board) {
        Ok(text) => text,
        Err(error) => return complain(&format!("{board}: {error}")),
    };
    if check {
        return match lemnosd::check(&text, &drivers()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(reason) => complain(&format!("{board}: {reason}")),
        };
    }
    // A device whose own entry is wrong is kept, refused with its reason: the file is refused only
    // for what nothing in it can run without (see `parse_lenient`).
    let mut board_file = match parse_lenient(&text) {
        Ok(board_file) => board_file,
        Err(error) => return complain(&format!("{board}: {error}")),
    };
    // This unit's own settings, over its devices' config, before the drivers check it. A file that
    // is missing or wrong leaves the board file's values, and says so: the board runs either way.
    if let Some(path) = board_file.host.unit_settings.clone() {
        match std::fs::read_to_string(&path) {
            Ok(text) => match board_file.apply_unit_settings(&text) {
                Ok(notes) => {
                    for note in notes {
                        log_info(&format!("{path}: {note}"));
                    }
                }
                Err(error) => log_warn(&format!("{path}: not used: {error}")),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                log_info(&format!("{path}: no unit settings"));
            }
            Err(error) => log_warn(&format!("{path}: not used: {error}")),
        }
    }
    // Each gadget's board serial is read once, here, so the root phase and the daemon agree on it. A
    // gadget whose identity is wrong is refused here, with the reason.
    gadget::resolve(&mut board_file);
    // Each driver's settings check, before anything is made. A device whose settings a driver
    // refuses is not made: the daemon starts without it, and says so here; its state carries the
    // same reason. `--check` refused the board above instead, as `lemnos-ctl validate` does.
    let mut drivers = drivers();
    let refused = lemnos_host::settings_refusals(&board_file, &drivers);
    for (_, reason) in &refused {
        log_warn(&format!("{board}: not started: {reason}"));
    }
    // The board's SoC map: the root phase claims the module's nodes from it, and the live tree is
    // checked against it after that. None under --sim, which touches no hardware.
    let map = if sim { None } else { soc_map(&board_file) };
    // The root phase: as root, the privileged start, then the drop to the requested user. Without
    // root there is nothing to drop, and the daemon says which capabilities it lacks.
    let drop = match privilege::request(user, group, groups.as_deref()) {
        Ok(drop) => drop,
        Err(error) => return complain(&error),
    };
    #[cfg(feature = "testing-boot-roots")]
    test_boot_roots();
    let mut root = privilege::Started::default();
    let mut dropped = false;
    match (drop, lemnos_linux_sys::privilege::observe()) {
        (Some(request), Ok(now)) if now.euid == 0 => {
            dropped = true;
            match privilege::start(
                &request,
                &board_file,
                map.as_ref(),
                Path::new(&socket),
                !sim,
                &|| report_live_tree(&board_file, map.as_ref()),
            ) {
                Ok(started) => root = started,
                Err(error) => return complain(&error),
            }
        }
        (None, Ok(now)) if now.euid == 0 => {
            let _ =
                complain("running as root; give --user lemnos (LEMNOSD_USER) to drop privileges");
        }
        (_, Ok(now)) => {
            if let Ok(Some(line)) = privilege::lacks(&now) {
                let _ = complain(&line);
            }
        }
        (_, Err(error)) => return complain(&format!("reading the credentials: {error}")),
    }
    if tracing {
        lemnosd::start_trace_line("root phase done (the drop included, when asked)");
    }
    // The live device tree against what the board file needs, when the board names a SoC map: in the
    // root phase when there is one (above), else here. A mismatch is reported and the daemon starts
    // anyway.
    if !dropped {
        report_live_tree(&board_file, map.as_ref());
    }
    // A device the root phase could not set up is refused, and the daemon starts without it.
    for line in &root.warnings {
        log_warn(&format!("{board}: {line}"));
    }
    for (_, reason) in &root.refused {
        log_warn(&format!("{board}: not started: {reason}"));
    }
    privilege::refuse(&mut board_file, &root.refused);
    // Without a root phase, the gadgets' files the service manager kept are taken here; any other
    // descriptor it passed stays open as it was.
    if !dropped {
        for (name, fd) in lemnos_linux_sys::listen::take() {
            if lemnos_linux::is_kept_name(&name) || lemnosd::ends::is_end_name(&name) {
                root.kept_gadgets.push((name, fd));
            } else {
                std::mem::forget(fd);
            }
        }
    }
    // The gadget helper the root phase forked, if the board has a gadget: the daemon's end, with the
    // gadgets' indexes in it.
    let gadget_helper: Option<GadgetHelper> = root.helper.take().map(|client| {
        let gadgets = client.gadgets().to_vec();
        (Arc::new(Mutex::new(client)), gadgets)
    });
    // What the board file calls its hardware, for the backend to say which of it comes and goes.
    // An `[[each]]` entry is told of by its pattern.
    let names: Vec<String> = board_file
        .devices
        .iter()
        .flat_map(|device| device.bus.iter().chain(device.uses.values()))
        .chain(board_file.each.iter().map(|each| &each.pattern))
        .cloned()
        .collect();
    let packages = add_packages(&mut drivers, &packages);
    for line in packages.lines() {
        if line.contains(" refused:") || line.contains(" not used:") {
            log_warn(&line);
        } else {
            log_info(&line);
        }
    }
    // Where the gadgets park their sessions, when their files are kept in the manager's store.
    let mut gadget_parking: Option<lemnos_linux::Parking> = None;
    // The lends' END holds, kept in the same store (the descriptors passed under their names).
    let (ends_given, gadgets_given) = lemnosd::ends::split(std::mem::take(&mut root.kept_gadgets));
    let store = if sim {
        None
    } else {
        lemnosd::notify_for_gadgets()
    };
    let ends = store
        .clone()
        .map(|store| lemnosd::ends::EndStore::new(store, ends_given));
    let config = Config {
        socket: PathBuf::from(socket),
        name: board_file.board.id.clone(),
        board: board_file,
        drivers,
        backend: if sim {
            Box::new(SimBoard::new())
        } else {
            let mut board = linux_board(gadget_helper.as_ref());
            board.look_at_controllers(controller_looks(map.as_ref()));
            if let Some(store) = store {
                for line in board.keep_gadgets(store, gadgets_given) {
                    log_info(&line);
                }
                gadget_parking = Some(board.gadget_parking());
            }
            Box::new(board)
        },
        options: Options {
            feed_keepalive_at_start: root.start_feeding,
            ..Options::default()
        },
    };
    if tracing {
        lemnosd::start_trace_line("host start begins: binds in board order");
    }
    let end_keeper = ends
        .clone()
        .map(|ends| ends as Arc<dyn lemnos_host::EndKeeper>);
    let started = Service::start_keeping_ends(config, packages, end_keeper);
    if tracing {
        lemnosd::start_trace_line("host started: every bind made");
    }
    let mut service = match started {
        Ok(service) => service,
        Err(error) => return complain(&error.to_string()),
    };
    if let Some(devices) = lane_log
        && let Err(error) = lemnosd::lane_log::write_devices(devices, &service.host().devices())
    {
        log_warn(&format!(
            "the lane log's device list can't be written: {error}"
        ));
    }
    if let Some(writer) = stall_writer
        && let Err(error) = service.record_stalls(writer)
    {
        log_warn(&format!("stall records are not written: {error}"));
    }
    // Every board device took up its hold at start; one kept for a device this board no longer
    // has is let go here, which ends that hold.
    if let Some(ends) = &ends {
        for line in ends.let_go_untaken() {
            log_info(&line);
        }
    }
    // Hints only: without them devices still bind, when their retries come round.
    if !sim
        && let Some(hints) = BoardHints::open(names.iter().map(String::as_str))
        && let Err(error) = service.watch(Box::new(hints))
    {
        let _ = complain(&format!(
            "not watching for hardware coming and going: {error}"
        ));
    }
    // A signal is the normal way out, and stopping is what releases the hardware.
    if let Err(error) = wait_for_signal(&signals) {
        let _ = complain(&format!("waiting for a signal: {error}"));
    }
    // A gadget whose files the service manager keeps stays bound through the stop, for the next
    // daemon; the tree is never taken down here. Without a manager (a BusyBox init: no
    // NOTIFY_SOCKET, so no parking) nothing is kept: the stop takes the gadget off its controller
    // and closes its files, and the next start sets it up again, as a first start.
    if let Some(parking) = &gadget_parking {
        parking.stopping();
    }
    if let Some(ends) = &ends {
        ends.stopping();
    }
    service.stop();
    std::mem::drop(gadget_helper);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    /// The shipped map's device controller look reaches the board as the gadget reads it: by its
    /// platform device, with DSTS read twice and PCGCTL as the guard.
    #[test]
    fn the_maps_looks_reach_the_board_by_platform_device() {
        let map =
            lemnos_devtree::SocMap::parse(include_str!("../../../socs/bcm2712-rp1.toml")).unwrap();
        let looks = super::controller_looks(Some(&map));
        assert_eq!(looks.len(), 1);
        let (device, spec) = &looks[0];
        assert_eq!(device, "1000480000.usb");
        assert_eq!(spec.resource, 0);
        assert_eq!(spec.registers.len(), 99);
        assert_eq!(spec.twice.len(), 1);
        assert_eq!(spec.registers[spec.twice[0]], ("DSTS".to_string(), 0x808));
        assert_eq!(
            spec.guard,
            Some(lemnos_linux::LookGuard {
                offset: 0xe00,
                mask: 0x3
            })
        );
        assert!(super::controller_looks(None).is_empty());
    }
}
