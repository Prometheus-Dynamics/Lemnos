//! The root phase: what lemnosd does as root before it drops to its own user.
//!
//! lemnosd starts as root when it is given `--user` (or `LEMNOSD_USER`). It then runs the privileged
//! start, every step in [`STEPS`] in order, with the board file, and drops to that user and group,
//! keeping only the capabilities in [`KEEP`]. It verifies the state after the drop and refuses to
//! run on a mismatch. Started without root, it runs as it is and says which capabilities it lacks.
//! The system's own unit and init script use this one path: neither gives the daemon a user.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use lemnos_host::board::BoardFile;
use lemnos_linux_sys::privilege::{self, CAP_SYS_RAWIO, Observed, Plan};

/// The devices a step set aside, by id, with the reason. A step returns these for a device it cannot
/// set up; the device is refused at start and shows failed, and the others run.
pub type Refusals = Vec<(String, String)>;

/// The capabilities lemnosd keeps after the drop. Today only `CAP_SYS_RAWIO`, for the kernel module's
/// register mapping; nothing else is needed by any driver built into the daemon.
pub const KEEP: &[u32] = &[CAP_SYS_RAWIO];

/// Where the drop goes, as the operator wrote it: a name or a number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The user, by name or number.
    pub user: String,
    /// The group, by name or number. `None` means the user's own primary group.
    pub group: Option<String>,
    /// The supplementary groups, each a name or a number. None of them unless the OS names them.
    pub groups: Vec<String>,
}

/// What the privileged start knows: the board file, the socket path, and the ids the daemon will
/// run as. A step may create files for those ids, before the drop.
pub struct Context<'a> {
    /// The board file, as parsed.
    pub board: &'a BoardFile,
    /// The socket the daemon listens on.
    pub socket: &'a Path,
    /// The user id the daemon will run as.
    pub uid: u32,
    /// The group id the daemon will run as.
    pub gid: u32,
}

/// One step of the privileged start: runs as root, before the drop. A step returns the devices it
/// cannot set up, each with its reason ([`Refusals`]): those devices are refused and the daemon
/// starts without them. An `Err` is for the process itself, which cannot run as asked (it cannot
/// make its socket's directory, say); it stops the daemon from starting.
///
/// Board-file-driven setup belongs here, as a new entry in [`STEPS`] after the built-in ones. The
/// USB gadget's configfs and FunctionFS setup is the second such step. Do not add `ExecStartPre=+`.
pub struct Step {
    /// The name, for the error when the step fails.
    pub name: &'static str,
    /// The step itself.
    pub run: fn(&Context<'_>) -> io::Result<Refusals>,
}

/// The privileged start's steps, in order. The one built in step makes the socket's directory,
/// owned by the daemon's user, so the socket is made in it after the drop. The USB gadgets are not
/// a step: the root phase forks the gadget helper for them, which keeps root (see `gadget::spawn`).
pub const STEPS: &[Step] = &[
    Step {
        name: "runtime directory",
        run: runtime_directory,
    },
    Step {
        name: "pwm channels",
        run: pwm_channels,
    },
    Step {
        name: "hwmon fans",
        run: hwmon_fans,
    },
];

/// The PWM channels the board names, granted before the drop (`pwm::grant`): each channel is
/// exported if the kernel has not, and its four attributes go to root:`lemnos` mode 0660, so the
/// daemon's user can write them. Only the channels a non-refused device uses. A channel that cannot
/// be granted refuses that device by name; the daemon keeps running and the others start. A channel
/// that is not there yet (`NotFound`) does not refuse: the device's driver binds it under the failure
/// rule, and the hotplug rule grants its attributes when they appear (packaging/udev/70-lemnos.rules).
fn pwm_channels(cx: &Context<'_>) -> io::Result<Refusals> {
    let linux = lemnos_linux::LinuxBoard::new();
    let mut refused = Vec::new();
    for device in cx.board.devices.iter().filter(|d| d.refused.is_none()) {
        for (need, name) in &device.uses {
            match linux.grant_pwm_before_drop(name, (0, cx.gid)) {
                Ok(Some(line)) => {
                    lemnos_linux_sys::stderr::line(&format!(
                        "lemnosd: root phase: {}: {need}: {line}",
                        device.id
                    ));
                }
                Ok(None) => {}
                Err((io::ErrorKind::NotFound, why)) => {
                    lemnos_linux_sys::stderr::line(&format!(
                        "lemnosd: root phase: {}: {need}: not there yet, bound when it is: {why}",
                        device.id
                    ));
                }
                Err((_, why)) => {
                    lemnos_linux_sys::stderr::line(&format!(
                        "lemnosd: root phase: {}: {need}: {why}",
                        device.id
                    ));
                    refused.push((device.id.clone(), format!("{need}: {why}")));
                }
            }
        }
    }
    Ok(refused)
}

/// The hwmon fans the board names, granted before the drop (`lemnos_driver_hwmon_fan::grant_before_drop`):
/// each fan's `pwm1` and `pwm1_enable` go to root:`lemnos` mode 0660, so the daemon's user can write the
/// duty and the mode. A fan that cannot be granted because it is not there yet (no `pwm1` in its
/// directory) does not refuse its device: the driver binds it under the failure rule, and the hotplug
/// rule grants its attributes when they appear. Any other failure refuses its device by name; the
/// daemon keeps running and the others start.
fn hwmon_fans(cx: &Context<'_>) -> io::Result<Refusals> {
    let mut refused = Vec::new();
    for device in cx
        .board
        .devices
        .iter()
        .filter(|d| d.refused.is_none() && d.driver == "hwmon-fan")
    {
        let granted = lemnos_host::with_device_config(cx.board, device, |cfg| {
            lemnos_driver_hwmon_fan::grant_before_drop(cfg, (0, cx.gid))
        });
        match granted {
            Ok(Ok(dir)) => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: fan: {}: granted to 0:{}",
                    device.id,
                    dir.display(),
                    cx.gid
                ));
            }
            Ok(Err(why)) if why.kind() == io::ErrorKind::NotFound => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: fan: not there yet, bound when it is: {why}",
                    device.id
                ));
            }
            Ok(Err(why)) => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: fan: {why}",
                    device.id
                ));
                refused.push((device.id.clone(), format!("fan: {why}")));
            }
            Err(why) => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: fan: its settings can't be read: {why}",
                    device.id
                ));
                refused.push((
                    device.id.clone(),
                    format!("fan: its settings can't be read: {why}"),
                ));
            }
        }
    }
    Ok(refused)
}

/// The drivers that take a step as root before the drop, by driver name: each is given its
/// device's settings and returns one line for the log. The slots and security drivers open the boot
/// partition here, which the daemon's user can't open by name, and keep the file for after the drop
/// (read-write only when the records on it are ours).
/// A driver's root phase: run as root with its device's settings, it returns the line it logs.
pub type RootPhase = fn(&lemnos_core::Config<'_>) -> String;

pub const ROOT_PHASES: &[(&str, RootPhase)] = &[
    ("system-slots", lemnos_driver_system_slots::root_phase),
    ("system-security", lemnos_driver_system_security::root_phase),
    ("system-flash", lemnos_driver_system_flash::root_phase),
    (
        "system-reboot",
        lemnos_driver_system_slots::reboot_root_phase,
    ),
    ("rpi-throttled", lemnos_driver_rpi_throttled::root_phase),
];

/// Runs [`ROOT_PHASES`] for every device of the board whose driver has one, in the board's order.
/// Nothing is refused here: a node that can't be handed over makes the driver's own writes fail by
/// name after the drop, and its health says so. Run after the gadget helper is forked, so the
/// helper (a fork with no exec, which close-on-exec does not cover) never holds the files.
fn driver_root_phases(cx: &Context<'_>) -> io::Result<Refusals> {
    for device in cx.board.devices.iter().filter(|d| d.refused.is_none()) {
        let Some((_, phase)) = ROOT_PHASES.iter().find(|(name, _)| *name == device.driver) else {
            continue;
        };
        let line = lemnos_host::with_device_config(cx.board, device, phase)
            .unwrap_or_else(|why| format!("its settings can't be read: {why}"));
        lemnos_linux_sys::stderr::line(&format!("lemnosd: root phase: {}: {line}", device.id));
    }
    Ok(Vec::new())
}

/// The file descriptor store's name for a held watchdog that the daemon that kept it had not yet been
/// healthy with. A restart that takes it back does not feed the watchdog during its start: the daemon
/// before it died before it was healthy, so that daemon's feeding is not trusted to go on.
pub const WATCHDOG_STORE_NAME: &str = "lemnos-watchdog";

/// The name for a held watchdog that the daemon that kept it had been healthy with. A restart that
/// takes it back may feed the watchdog during its start, as that daemon did, and re-marks it plain
/// first thing (see [`keep_in_store`]).
pub const WATCHDOG_HEALTHY_STORE_NAME: &str = "lemnos-watchdog-healthy";

/// How far the daemon that kept a watchdog descriptor got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Kept before the daemon was healthy ([`WATCHDOG_STORE_NAME`]).
    Plain,
    /// Kept by a daemon that was healthy ([`WATCHDOG_HEALTHY_STORE_NAME`]).
    Healthy,
}

/// The watchdog descriptors the service manager kept for this start, as one list with how far the
/// daemon that kept them got. `None` when nothing was kept.
struct KeptWatchdogs {
    files: Vec<std::fs::File>,
    mark: Option<Mark>,
}

/// The kept list a start takes: the healthy descriptors when there are any, else the plain ones. A
/// plain descriptor beside a healthy one is the copy a run left before it was healthy, and is closed.
fn choose_watchdogs(healthy: Vec<std::fs::File>, plain: Vec<std::fs::File>) -> KeptWatchdogs {
    if !healthy.is_empty() {
        drop(plain);
        KeptWatchdogs {
            files: healthy,
            mark: Some(Mark::Healthy),
        }
    } else if !plain.is_empty() {
        KeptWatchdogs {
            files: plain,
            mark: Some(Mark::Plain),
        }
    } else {
        KeptWatchdogs {
            files: Vec::new(),
            mark: None,
        }
    }
}

/// Takes the descriptors the service manager kept for this process, as root before the drop: the
/// watchdogs (both names, `choose_watchdogs`), and the USB gadgets' FunctionFS files with their names
/// (`lemnos_linux::is_kept_name`), which the daemon takes up after the drop. Any other descriptor the
/// manager passed is closed here.
fn stored() -> (KeptWatchdogs, Vec<(String, std::os::fd::OwnedFd)>) {
    let mut healthy = Vec::new();
    let mut plain = Vec::new();
    let mut gadgets = Vec::new();
    for (name, fd) in lemnos_linux_sys::listen::take() {
        if name == WATCHDOG_HEALTHY_STORE_NAME {
            healthy.push(std::fs::File::from(fd));
        } else if name == WATCHDOG_STORE_NAME {
            plain.push(std::fs::File::from(fd));
        } else if lemnos_linux::is_kept_name(&name) || crate::ends::is_end_name(&name) {
            gadgets.push((name, fd));
        }
    }
    (choose_watchdogs(healthy, plain), gadgets)
}

/// Claims, as root, every node the board gives to the kernel module (`[[hardware]]` with `module`):
/// its `driver_override` is set to the module's driver the SoC map names for it (`module_driver`,
/// `lemnos` by default), the stock driver the map names lets it go when it holds the node, and the
/// module's driver binds it ([`lemnos_linux::claim::claim`]). The module has no match table and a
/// built-in stock driver binds its node at boot, so without this the module owns nothing. One line
/// for each node. A node held by a driver the map does not name is left as it is, and said. Nothing
/// here stops the start: a node the module does not hold makes its devices fail at their binds,
/// by name.
pub fn claim_module_nodes(
    board: &BoardFile,
    map: Option<&lemnos_devtree::SocMap>,
    platform: &Path,
) {
    let given: Vec<_> = board
        .hardware
        .iter()
        .filter(|h| h.module.is_some())
        .collect();
    if given.is_empty() {
        return;
    }
    let Some(map) = map else {
        lemnos_linux_sys::stderr::line(
            "lemnosd: root phase: module nodes: not claimed: the board's SoC map can't be read (see the live tree line)",
        );
        return;
    };
    for hardware in given {
        let line = match map.controllers.get(&hardware.controller) {
            None => format!("not in the SoC map: {}", hardware.controller),
            Some(controller) => match &controller.sysfs {
                None => "the SoC map names no platform device for it (sysfs)".to_string(),
                Some(device) => {
                    let driver = controller.module_driver.as_deref().unwrap_or("lemnos");
                    match lemnos_linux::claim::claim(
                        platform,
                        device,
                        driver,
                        controller.stock_driver.as_deref(),
                    ) {
                        Ok(lemnos_linux::claim::Claimed::Already) => {
                            format!("{device}: already {driver}'s")
                        }
                        Ok(lemnos_linux::claim::Claimed::Bound { unbound }) => match unbound {
                            Some(stock) => {
                                format!("{device}: {stock} let it go; bound to {driver}")
                            }
                            None => format!("{device}: bound to {driver}"),
                        },
                        Ok(lemnos_linux::claim::Claimed::Waiting { unbound }) => format!(
                            "{device}: driver_override is {driver}{}; {driver} is not registered yet (the kernel binds the node when the module loads)",
                            unbound
                                .map(|s| format!(", {s} let it go"))
                                .unwrap_or_default()
                        ),
                        Err(why) => format!("not claimed: {why}"),
                    }
                }
            },
        };
        let label = hardware.name.as_deref().unwrap_or(&hardware.controller);
        lemnos_linux_sys::stderr::line(&format!(
            "lemnosd: root phase: module node {label}: {line}"
        ));
    }
}

/// Holds the nodes of every keep-alive device across the drop (`LinuxBoard::hold_before_drop`), as
/// root, before the drop. A node is held in one of two ways:
///
/// - the first start opens it as root and feeds it once, so the unfed hand-over from the initramfs
///   ends here, and its bind takes the held descriptor whatever the node's owner is;
/// - a restart takes the watchdog descriptor the service manager kept in its file descriptor store
///   (`stored`), as it is, and feeds nothing. Opening a running watchdog feeds it, so a daemon that
///   died before it was healthy would otherwise be fed by each restart's open, for good.
///
/// A stored descriptor that is not a character device with a keep-alive node's device number is
/// refused by name, and the node is opened as the first start does. Returns each node held, with
/// whether this start fed it or took it from the store ([`feeding_permitted`], [`keep_in_store`]).
fn hold_keepalive_nodes(
    board: &BoardFile,
    linux: &lemnos_linux::LinuxBoard,
    stored: &mut Vec<std::fs::File>,
) -> Vec<lemnos_linux::Hold> {
    let mut holds = Vec::new();
    for device in board
        .devices
        .iter()
        .filter(|d| d.keepalive && d.refused.is_none())
    {
        for (need, name) in &device.uses {
            match linux.hold_before_drop(name, stored) {
                Ok(Some(hold)) => {
                    lemnos_linux_sys::stderr::line(&format!(
                        "lemnosd: root phase: {}: {need}: {}",
                        device.id, hold.line
                    ));
                    let event = if hold.fed {
                        format!("root phase: {} fed", device.id)
                    } else {
                        format!("root phase: {} adopted, not fed", device.id)
                    };
                    crate::start_trace_line(&event);
                    holds.push(hold);
                }
                Ok(None) => {}
                Err(why) => {
                    lemnos_linux_sys::stderr::line(&format!(
                        "lemnosd: root phase: {}: {need}: {why}",
                        device.id
                    ));
                }
            }
        }
    }
    holds
}

/// Whether the daemon may feed its keep-alive devices during its start (`Options::feed_keepalive_at_start`).
/// A node taken back from a plain descriptor is not: that daemon was never healthy, so the start is
/// unfed until this one is. A node taken back from a healthy one is, and so is every first start.
#[must_use]
pub fn feeding_permitted(holds: &[lemnos_linux::Hold], mark: Option<Mark>) -> bool {
    holds.iter().all(|hold| hold.fed) || mark == Some(Mark::Healthy)
}

/// Keeps the descriptors of this start's watchdogs in the service manager's store, so the next start
/// takes them back ([`stored`]). A node this start fed is kept plain. A node taken back from a healthy
/// descriptor is re-marked plain, and the healthy one is let go, in that order: the store has the copy
/// before the old name is removed. A node taken back from a plain descriptor is left as the store has
/// it. Without a manager, nothing is kept and a restart opens its node by name, as a BusyBox init's
/// does. A store that refuses a descriptor is named, and nothing is removed.
pub fn keep_in_store(
    holds: &[lemnos_linux::Hold],
    mark: Option<Mark>,
    held: &[(std::path::PathBuf, std::fs::File)],
    store: &dyn lemnos_linux::FdStore,
) {
    for (path, file) in held {
        let Some(hold) = holds.iter().find(|hold| &hold.path == path) else {
            continue;
        };
        let re_mark = !hold.fed && mark == Some(Mark::Healthy);
        if !hold.fed && !re_mark {
            continue;
        }
        match store.keep(WATCHDOG_STORE_NAME, std::os::fd::AsFd::as_fd(file)) {
            Ok(true) => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: kept in the service's descriptor store, for a restart to take back",
                    path.display()
                ));
                if re_mark {
                    store.let_go(WATCHDOG_HEALTHY_STORE_NAME);
                }
            }
            Ok(false) => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: not kept: no service manager; a restart opens the node by name",
                    path.display()
                ));
            }
            Err(error) => {
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: root phase: {}: not kept in the service's descriptor store ({error}); a restart opens the node by name",
                    path.display()
                ));
            }
        }
    }
}

/// Re-keeps this daemon's watchdogs as healthy, once it is healthy (the first time): each is stored
/// under [`WATCHDOG_HEALTHY_STORE_NAME`], and only when every one was taken is the plain name let go.
/// Stored first, then removed, so the store always has a copy. Nothing happens without a manager.
pub fn mark_healthy(
    store: &dyn lemnos_linux::FdStore,
    held: &[(std::path::PathBuf, std::fs::File)],
) {
    if held.is_empty() {
        return;
    }
    let mut all = true;
    for (path, file) in held {
        match store.keep(WATCHDOG_HEALTHY_STORE_NAME, std::os::fd::AsFd::as_fd(file)) {
            Ok(true) => lemnos_linux_sys::stderr::line(&format!(
                "lemnosd: {}: healthy: kept as healthy in the service's descriptor store",
                path.display()
            )),
            Ok(false) => all = false,
            Err(error) => {
                all = false;
                lemnos_linux_sys::stderr::line(&format!(
                    "lemnosd: {}: not kept as healthy in the service's descriptor store ({error})",
                    path.display()
                ));
            }
        }
    }
    if all {
        store.let_go(WATCHDOG_STORE_NAME);
    }
}

/// Builds the request from `--user`, `--group` and `--groups`, or their environment variables. A
/// group needs a user. `groups` is a list with commas between.
///
/// # Errors
///
/// A group with no user.
pub fn request(
    user: Option<String>,
    group: Option<String>,
    groups: Option<&str>,
) -> Result<Option<Request>, String> {
    let groups: Vec<String> = groups
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    match (user, group) {
        (None, None) if groups.is_empty() => Ok(None),
        (None, None) => Err("--groups needs --user (LEMNOSD_GROUPS needs LEMNOSD_USER)".to_owned()),
        (None, Some(_)) => {
            Err("--group needs --user (LEMNOSD_GROUP needs LEMNOSD_USER)".to_owned())
        }
        (Some(user), group) => Ok(Some(Request {
            user,
            group,
            groups,
        })),
    }
}

/// The ids of a request's supplementary groups, and a line for each the account database does not
/// know. One of those is left out, which only gives the daemon less: it never stops the start.
fn supplementary(groups: &[String]) -> (Vec<u32>, Vec<String>) {
    let mut ids = Vec::new();
    let mut unknown = Vec::new();
    for group in groups {
        match privilege::resolve_group(group) {
            Ok(gid) => ids.push(gid),
            Err(why) => unknown.push(format!(
                "--groups: {why}: the daemon runs without that group"
            )),
        }
    }
    ids.sort_unstable();
    ids.dedup();
    (ids, unknown)
}

/// The user id and group id a request names, looked up in the account database when it is a
/// name.
///
/// # Errors
///
/// A name the database does not know, or one it cannot be read for.
pub fn resolve(request: &Request) -> Result<(u32, u32), String> {
    privilege::resolve(&request.user, request.group.as_deref())
}

/// What the privileged start left: the devices a step refused, what it noticed without refusing
/// anything, and the gadget helper it forked, if the board has a gadget.
#[derive(Default)]
pub struct Started {
    /// The devices refused by a step, with the reason ([`refuse`] puts them on the board).
    pub refused: Refusals,
    /// Lines for the error output: a node the daemon cannot open, say. Devices that need it fail
    /// at their bind with their own reason.
    pub warnings: Vec<String>,
    /// The daemon's end of the gadget helper, which keeps root. `None` without a gadget, or when
    /// the start was not asked for one (the simulated board).
    pub helper: Option<crate::helper::Client>,
    /// The USB gadgets' files the service manager kept for this start, with their names: the
    /// gadgets a daemon before this one left bound.
    pub kept_gadgets: Vec<(String, std::os::fd::OwnedFd)>,
    /// Whether the daemon may feed its keep-alive devices during its start (see
    /// [`feeding_permitted`]); the host's `Options::feed_keepalive_at_start`.
    pub start_feeding: bool,
}

/// Runs every step of `steps` in order, as root, and returns the devices they refused.
///
/// # Errors
///
/// A step that fails for the process itself, with the step's name.
pub fn run_steps(steps: &[Step], cx: &Context<'_>) -> Result<Refusals, String> {
    let mut refused = Vec::new();
    for step in steps {
        match (step.run)(cx) {
            Ok(set_aside) => refused.extend(set_aside),
            Err(error) => return Err(format!("privileged start, {}: {error}", step.name)),
        }
    }
    Ok(refused)
}

/// Runs the privileged start and the drop, and verifies the result. With `helper`, the gadget
/// helper is forked for the board's USB gadgets, before the drop.
///
/// # Errors
///
/// A request that does not resolve, a process-level step failure, a helper that cannot be forked,
/// a drop that fails, or a state after the drop that is not the one asked for. Each is a reason to
/// stop, with the reason in words. A device a step cannot set up is not one of them: it is in
/// [`Started::refused`].
pub fn start(
    request: &Request,
    board: &BoardFile,
    map: Option<&lemnos_devtree::SocMap>,
    socket: &Path,
    helper: bool,
    before_drop: &dyn Fn(),
) -> Result<Started, String> {
    let (uid, gid) = resolve(request)?;
    let cx = Context {
        board,
        socket,
        uid,
        gid,
    };
    let (mut kept, kept_gadgets) = stored();
    let mut refused = run_steps(STEPS, &cx)?;
    let client = if helper {
        let (client, invalid) = crate::gadget::spawn(board, lemnos_linux::Owner { uid, gid })?;
        refused.extend(invalid);
        client
    } else {
        None
    };
    refused
        .extend(driver_root_phases(&cx).map_err(|error| format!("driver root phases: {error}"))?);
    // The module's nodes, on a real board only (`helper` is false under --sim, which touches no
    // hardware).
    if helper {
        claim_module_nodes(board, map, Path::new("/sys/bus/platform"));
    }
    // What still needs root to read (the live-tree check reads debugfs), after the claim.
    before_drop();
    let holds = hold_keepalive_nodes(board, &lemnos_linux::LinuxBoard::new(), &mut kept.files);
    for file in kept.files.drain(..) {
        lemnos_linux_sys::stderr::line(
            "lemnosd: root phase: refused a stored watchdog descriptor: it is not a character device with a keep-alive node's device number; closed, and a node not adopted is opened by name",
        );
        drop(file);
    }
    let start_feeding = feeding_permitted(&holds, kept.mark);
    keep_in_store(
        &holds,
        kept.mark,
        &lemnos_linux::held_watchdogs(),
        &crate::notify::Notifier::from_env(),
    );
    let (groups, mut warnings) = supplementary(&request.groups);
    let plan = Plan {
        uid,
        gid,
        groups,
        keep: KEEP.to_vec(),
    };
    privilege::drop_to(&plan).map_err(|error| format!("dropping to {uid}:{gid}: {error}"))?;
    let now = privilege::observe().map_err(|error| format!("after the drop: {error}"))?;
    privilege::verify(&plan, &now).map_err(|reason| format!("refusing to run: {reason}"))?;
    // The nodes the daemon opens by name must be reachable by the user it now runs as. Checked here,
    // after the drop. A node it cannot open is a warning: the device that opens it fails at its bind,
    // with the reason, and every other device runs.
    let group = request
        .group
        .clone()
        .unwrap_or_else(|| request.user.clone());
    if let Err(why) = check_nodes(&module_and_heap_nodes(board), now.euid, now.egid, &group) {
        warnings.push(why);
    }
    Ok(Started {
        refused,
        warnings,
        helper: client,
        kept_gadgets,
        start_feeding,
    })
}

/// Puts the devices a privileged start refused on the board, as refused with their reason. A device
/// the board already refuses keeps its reason; an id the board does not have is ignored.
pub fn refuse(board: &mut BoardFile, refused: &Refusals) {
    for (id, reason) in refused {
        if let Some(device) = board
            .devices
            .iter_mut()
            .find(|device| device.id == *id && device.refused.is_none())
        {
            device.refused = Some(reason.clone());
        }
    }
}

/// The device nodes the daemon opens by name that exist now: the kernel module's `/dev/lemnos` and
/// its `/dev/lemnos-*` nodes, and each of the board's dma-heaps (`BoardFile::dma_heaps`). A node that
/// is not there is not listed as a failure here: a driver that needs it reports that when it binds.
#[must_use]
pub fn module_and_heap_nodes(board: &BoardFile) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "lemnos" || name.starts_with("lemnos-") {
                paths.push(entry.path());
            }
        }
    }
    paths.extend(
        board
            .dma_heaps()
            .into_iter()
            .map(|heap| PathBuf::from("/dev/dma_heap").join(heap)),
    );
    paths.sort();
    paths
}

/// Checks that each node that exists can be read and written by the user `uid` or the group `gid`,
/// from its owner, group and mode bits. A supplementary group (`--groups`) is not looked at: it is
/// for a socket the OS names, never for a device node. A node that cannot be reached is named, with the fix.
///
/// # Errors
///
/// A node that exists and that the daemon cannot read and write, named with its group `group`. A
/// node whose metadata cannot be read is named with the reason.
pub fn check_nodes(paths: &[PathBuf], uid: u32, gid: u32, group: &str) -> Result<(), String> {
    for path in paths {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let (mode, owner, node_group) = (meta.mode(), meta.uid(), meta.gid());
        let reachable = (owner == uid && mode & 0o600 == 0o600)
            || (node_group == gid && mode & 0o060 == 0o060)
            || mode & 0o006 == 0o006;
        if !reachable {
            return Err(format!(
                "{}: not readable/writable by group {group}: install the generated udev fragment",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Describes what a process without root lacks, or `None` when it holds every kept capability.
///
/// # Errors
///
/// The capability state cannot be read.
pub fn lacks(now: &Observed) -> io::Result<Option<String>> {
    let missing: Vec<&str> = KEEP
        .iter()
        .filter(|&&cap| now.effective & (1u64 << cap) == 0)
        .map(|&cap| cap_name(cap))
        .collect();
    if missing.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "running as uid {} without root: lacks {}; the registers of a block mapped through /dev/lemnos are refused",
        now.euid,
        missing.join(", ")
    )))
}

fn cap_name(cap: u32) -> &'static str {
    match cap {
        privilege::CAP_CHOWN => "CAP_CHOWN",
        privilege::CAP_SETGID => "CAP_SETGID",
        privilege::CAP_SETUID => "CAP_SETUID",
        privilege::CAP_SETPCAP => "CAP_SETPCAP",
        CAP_SYS_RAWIO => "CAP_SYS_RAWIO",
        _ => "a capability",
    }
}

/// The mode of the socket's directory: the daemon's user may write it, its group may open it.
pub const RUNTIME_DIRECTORY_MODE: u32 = 0o750;

/// Makes the socket's directory, `RUNTIME_DIRECTORY_MODE` and owned by the daemon's ids.
///
/// The mode is set while root owns the directory, and only then is it handed over: a change of mode
/// on a directory root does not own needs `CAP_FOWNER`, which the packaged unit's bounding set does
/// not give. A directory already owned by someone else with another mode is taken back to root
/// first (`CAP_CHOWN`, which the root phase has). Nothing is changed that is already right.
fn runtime_directory(cx: &Context<'_>) -> io::Result<Refusals> {
    use std::os::unix::fs::{PermissionsExt, chown};
    let Some(dir) = cx.socket.parent().filter(|dir| !dir.as_os_str().is_empty()) else {
        return Ok(Vec::new());
    };
    std::fs::create_dir_all(dir)?;
    let meta = std::fs::metadata(dir)?;
    let mut owner = (meta.uid(), meta.gid());
    if meta.mode() & 0o7777 != RUNTIME_DIRECTORY_MODE {
        let me = lemnos_linux_sys::privilege::observe()?.euid;
        if owner.0 != me {
            chown(dir, Some(me), None)?;
            owner.0 = me;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(RUNTIME_DIRECTORY_MODE))?;
    }
    if owner != (cx.uid, cx.gid) {
        chown(dir, Some(cx.uid), Some(cx.gid))?;
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_without_a_user_is_refused() {
        assert_eq!(request(None, None, None), Ok(None));
        assert!(request(None, Some("lemnos".to_owned()), None).is_err());
        assert!(request(None, None, Some("orion")).is_err());
        assert_eq!(
            request(Some("lemnos".to_owned()), None, None),
            Ok(Some(Request {
                user: "lemnos".to_owned(),
                group: None,
                groups: Vec::new(),
            }))
        );
    }

    #[test]
    fn the_supplementary_groups_are_a_list_with_commas() {
        let groups = |text| {
            request(Some("lemnos".to_owned()), None, Some(text))
                .unwrap()
                .unwrap()
                .groups
        };
        assert_eq!(groups("orion, 998,,"), ["orion", "998"]);
        assert!(groups("").is_empty());
    }

    /// A group the account database lacks costs the daemon that group, never its start.
    #[test]
    fn an_unknown_supplementary_group_is_left_out_and_said() {
        let names = ["998", "no-such-group-lemnos-test", "997", "998"].map(str::to_owned);
        let (ids, unknown) = supplementary(&names);
        assert_eq!(ids, [997, 998]);
        assert_eq!(unknown.len(), 1);
        assert!(
            unknown[0].contains("no-such-group-lemnos-test"),
            "{unknown:?}"
        );
    }

    #[test]
    fn numbers_resolve_without_the_account_database() {
        let request = Request {
            user: "999".to_owned(),
            group: Some("998".to_owned()),
            groups: Vec::new(),
        };
        assert_eq!(resolve(&request), Ok((999, 998)));
    }

    #[test]
    fn a_name_the_database_does_not_know_is_an_error() {
        let request = Request {
            user: "no-such-user-lemnos-test".to_owned(),
            group: None,
            groups: Vec::new(),
        };
        assert!(resolve(&request).is_err());
    }

    #[test]
    fn root_resolves_to_root() {
        let request = Request {
            user: "root".to_owned(),
            group: None,
            groups: Vec::new(),
        };
        assert_eq!(resolve(&request), Ok((0, 0)));
    }

    #[test]
    fn a_process_without_the_kept_capability_says_which() {
        let now = Observed {
            uid: 999,
            euid: 999,
            gid: 999,
            egid: 999,
            groups: vec![],
            effective: 0,
            permitted: 0,
            inheritable: 0,
            ambient: 0,
            bounding: 0,
            no_new_privs: false,
        };
        let message = lacks(&now).expect("read").expect("missing");
        assert!(message.contains("CAP_SYS_RAWIO"), "{message}");
        let mut holds = now;
        holds.effective = 1 << CAP_SYS_RAWIO;
        assert_eq!(lacks(&holds).expect("read"), None);
    }
}

#[cfg(test)]
mod node_tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::check_nodes;

    /// A file of the test's own, in a directory of its own under the test's scratch directory.
    /// A directory the test removes when it ends, pass or panic.
    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn node(name: &str, mode: u32) -> (Dir, std::path::PathBuf, u32, u32) {
        let dir = std::env::temp_dir().join(format!("lemnosd-node-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let guard = Dir(dir.clone());
        let path = dir.join("node");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let meta = fs::metadata(&path).unwrap();
        (guard, path, meta.uid(), meta.gid())
    }

    #[test]
    fn a_node_the_group_can_open_is_accepted() {
        let (_dir, path, _uid, gid) = node("group-rw", 0o660);
        // A user outside the file's owner but in its group: the group bits are read and written.
        assert!(check_nodes(std::slice::from_ref(&path), 987_654, gid, "lemnos").is_ok());
    }

    #[test]
    fn a_node_only_root_can_open_is_named_with_the_fix() {
        // The reference board's state before the udev fragment: root:root, mode 600.
        let (_dir, path, _uid, _gid) = node("root-only", 0o600);
        let error =
            check_nodes(std::slice::from_ref(&path), 987_654, 987_654, "lemnos").unwrap_err();
        assert_eq!(
            error,
            format!(
                "{}: not readable/writable by group lemnos: install the generated udev fragment",
                path.display()
            )
        );
    }

    #[test]
    fn a_node_that_is_not_there_is_not_this_checks_failure() {
        let missing = std::path::PathBuf::from("/nonexistent-lemnos-test/dma_heap/linux,cma");
        assert!(check_nodes(&[missing], 1, 1, "lemnos").is_ok());
    }

    #[test]
    fn a_node_readable_and_writable_by_other_is_accepted_and_one_half_open_is_not() {
        let (_dir, path, _uid, gid) = node("other-rw", 0o606);
        assert!(check_nodes(std::slice::from_ref(&path), 987_654, gid + 1, "lemnos").is_ok());
        let (_dir, path, _uid, gid) = node("other-r", 0o604);
        assert!(check_nodes(std::slice::from_ref(&path), 987_654, gid + 1, "lemnos").is_err());
    }
}

/// The watchdog descriptor store across restarts: what the service manager keeps for the daemon's
/// successive processes. Each process gets copies of what the manager kept, as a restart does.
#[cfg(test)]
mod keep_tests {
    use std::fs::File;
    use std::os::fd::BorrowedFd;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use lemnos_linux::{FdStore, Hold};

    use super::{
        Mark, WATCHDOG_HEALTHY_STORE_NAME, WATCHDOG_STORE_NAME, choose_watchdogs,
        feeding_permitted, keep_in_store, mark_healthy,
    };

    /// A service manager of the test's own: it keeps copies of what it is given, and the names it
    /// keeps them under are what the test checks at each step.
    #[derive(Default)]
    struct Manager {
        kept: Mutex<Vec<(String, File)>>,
        ops: Mutex<Vec<String>>,
    }

    impl Manager {
        fn names(&self) -> Vec<String> {
            let kept = self.kept.lock().unwrap();
            let mut names: Vec<String> = kept.iter().map(|(name, _)| name.clone()).collect();
            names.dedup();
            names
        }

        /// What a process given the manager's copies starts with: the healthy ones, else the plain.
        fn kept_for_start(&self) -> super::KeptWatchdogs {
            let kept = self.kept.lock().unwrap();
            let copies = |name: &str| -> Vec<File> {
                kept.iter()
                    .filter(|(kept, _)| kept == name)
                    .map(|(_, file)| file.try_clone().unwrap())
                    .collect()
            };
            choose_watchdogs(
                copies(WATCHDOG_HEALTHY_STORE_NAME),
                copies(WATCHDOG_STORE_NAME),
            )
        }

        fn take_ops(&self) -> Vec<String> {
            std::mem::take(&mut *self.ops.lock().unwrap())
        }
    }

    impl FdStore for Manager {
        fn keep(&self, name: &str, fd: BorrowedFd<'_>) -> std::io::Result<bool> {
            self.ops.lock().unwrap().push(format!("keep {name}"));
            self.kept
                .lock()
                .unwrap()
                .push((name.to_string(), File::from(fd.try_clone_to_owned()?)));
            Ok(true)
        }

        fn let_go(&self, name: &str) {
            self.ops.lock().unwrap().push(format!("let_go {name}"));
            self.kept.lock().unwrap().retain(|(kept, _)| kept != name);
        }

        fn barrier(&self) -> Option<std::os::fd::OwnedFd> {
            None
        }
    }

    /// The daemon's held node: its path, and the descriptor it holds (a file of the test's own).
    fn held(file: &File) -> Vec<(PathBuf, File)> {
        vec![(
            PathBuf::from("/fake/dev/watchdog0"),
            file.try_clone().unwrap(),
        )]
    }

    /// The hold a start makes of the node: fed when nothing was kept, else taken from what the
    /// manager kept (the real take is `watchdog::hold`, which adopts a stored descriptor for the
    /// node's device number; that needs a character device and is tested there).
    fn hold(kept: &mut super::KeptWatchdogs) -> Vec<Hold> {
        let path = PathBuf::from("/fake/dev/watchdog0");
        let fed = kept.files.is_empty();
        if !fed {
            kept.files.swap_remove(0);
        }
        vec![Hold {
            line: String::new(),
            path,
            fed,
        }]
    }

    #[test]
    fn a_first_start_feeds_and_keeps_plain_and_a_healthy_daemon_marks_it_healthy() {
        let dir = lemnos_socket_dir::scratch_dir().unwrap();
        let path = dir.join("held");
        std::fs::write(&path, b"").unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        let manager = Manager::default();
        let mut kept = manager.kept_for_start();
        assert_eq!(kept.mark, None, "nothing kept before the first start");
        let holds = hold(&mut kept);
        assert!(feeding_permitted(&holds, kept.mark), "a first start feeds");
        keep_in_store(&holds, kept.mark, &held(&file), &manager);
        assert_eq!(
            manager.take_ops(),
            ["keep ".to_string() + WATCHDOG_STORE_NAME]
        );
        assert_eq!(manager.names(), [WATCHDOG_STORE_NAME]);

        mark_healthy(&manager, &held(&file));
        assert_eq!(
            manager.take_ops(),
            [
                "keep ".to_string() + WATCHDOG_HEALTHY_STORE_NAME,
                "let_go ".to_string() + WATCHDOG_STORE_NAME,
            ],
            "the healthy name is stored first, then the plain one is removed"
        );
        assert_eq!(manager.names(), [WATCHDOG_HEALTHY_STORE_NAME]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_descriptor_beside_a_healthy_one_is_closed_and_healthy_wins() {
        let dir = lemnos_socket_dir::scratch_dir().unwrap();
        let path = dir.join("plain");
        std::fs::write(&path, b"").unwrap();
        let plain = File::options().write(true).open(&path).unwrap();
        let healthy = File::options().write(true).open(&path).unwrap();
        let kept = choose_watchdogs(vec![healthy], vec![plain]);
        assert_eq!(kept.mark, Some(Mark::Healthy));
        assert_eq!(kept.files.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Three processes of one board, each the next start of the one before. The first gets healthy and
    /// dies. The second takes the healthy descriptor back (it may feed during its start), re-marks it
    /// plain, and dies before it is healthy. The third takes the plain one: no feed during its start,
    /// and it is healthy only once it is itself.
    #[test]
    fn a_healthy_run_then_a_run_that_dies_then_a_restart_is_fed_only_as_far_as_it_was_healthy() {
        let dir = lemnos_socket_dir::scratch_dir().unwrap();
        let path = dir.join("held");
        std::fs::write(&path, b"").unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        let manager = Manager::default();

        // Start 1: nothing kept. Fed by the root phase, kept plain. Healthy: kept healthy, plain let go.
        let mut kept = manager.kept_for_start();
        let holds = hold(&mut kept);
        assert!(
            feeding_permitted(&holds, kept.mark),
            "first start: start feeding"
        );
        keep_in_store(&holds, kept.mark, &held(&file), &manager);
        assert_eq!(manager.names(), [WATCHDOG_STORE_NAME], "start 1 kept plain");
        mark_healthy(&manager, &held(&file));
        assert_eq!(
            manager.names(),
            [WATCHDOG_HEALTHY_STORE_NAME],
            "start 1 healthy"
        );
        manager.take_ops();

        // Start 2: takes the healthy copy back. Start feeding is permitted; the copy is re-marked
        // plain before anything else, and the healthy name let go. Then it dies before healthy.
        let mut kept = manager.kept_for_start();
        assert_eq!(kept.mark, Some(Mark::Healthy), "start 2 adopts healthy");
        let holds = hold(&mut kept);
        assert!(!holds[0].fed, "start 2 takes the descriptor, not feeds it");
        assert!(
            feeding_permitted(&holds, kept.mark),
            "start 2: start feeding"
        );
        keep_in_store(&holds, kept.mark, &held(&file), &manager);
        assert_eq!(
            manager.take_ops(),
            [
                "keep ".to_string() + WATCHDOG_STORE_NAME,
                "let_go ".to_string() + WATCHDOG_HEALTHY_STORE_NAME,
            ],
            "start 2 re-marks plain first"
        );
        assert_eq!(manager.names(), [WATCHDOG_STORE_NAME], "start 2 kept plain");
        // (start 2 dies before it is healthy: mark_healthy is never called for it)

        // Start 3: takes the plain copy. No start feeding; nothing kept changes until it is healthy.
        let mut kept = manager.kept_for_start();
        assert_eq!(kept.mark, Some(Mark::Plain), "start 3 adopts plain");
        let holds = hold(&mut kept);
        assert!(
            !feeding_permitted(&holds, kept.mark),
            "start 3: no start feeding"
        );
        keep_in_store(&holds, kept.mark, &held(&file), &manager);
        assert!(
            manager.take_ops().is_empty(),
            "start 3 keeps nothing while not healthy"
        );
        assert_eq!(manager.names(), [WATCHDOG_STORE_NAME]);
        mark_healthy(&manager, &held(&file));
        assert_eq!(
            manager.names(),
            [WATCHDOG_HEALTHY_STORE_NAME],
            "start 3 healthy"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
