//! The daemon as its own process in the guest: `lemnosd`, started by this check on its board file,
//! dropped to the daemon's user by its own privileged start, and stopped by the PID this check
//! recorded when it started it. The check never stops anything it did not start.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use lemnos_client::{DeviceHealth, DeviceState, Error, Session};
use lemnos_daemon_ready::Ready;

use crate::{GADGET_DIR, UDC};

/// The user and group the daemon drops to. Numbers, so no account database is needed.
pub const DAEMON_ID: &str = "999";
/// How long the daemon has to say it is ready.
const READY_WAIT: Duration = Duration::from_secs(20);

/// One `lemnosd` process this check started, with the board and socket it runs on.
pub struct Lemnosd {
    program: PathBuf,
    board: PathBuf,
    socket: PathBuf,
    /// Where the daemon's standard output and error go, when not to this check's.
    log: Option<PathBuf>,
    child: Option<Child>,
}

impl Lemnosd {
    /// Starts the daemon as root under the unit's capability bounding set, which its privileged
    /// start needs, and waits until it says it is ready (its socket listens).
    pub fn start(program: &Path, board: &Path, socket: &Path) -> Result<Self, String> {
        let mut daemon = Self {
            program: program.to_path_buf(),
            board: board.to_path_buf(),
            socket: socket.to_path_buf(),
            log: None,
            child: None,
        };
        daemon.spawn()?;
        Ok(daemon)
    }

    /// As [`Lemnosd::start`], with the daemon's lines (its standard output and error) appended to
    /// the file `log` for the check to read.
    pub fn start_logged(
        program: &Path,
        board: &Path,
        socket: &Path,
        log: &Path,
    ) -> Result<Self, String> {
        let mut daemon = Self {
            program: program.to_path_buf(),
            board: board.to_path_buf(),
            socket: socket.to_path_buf(),
            log: Some(log.to_path_buf()),
            child: None,
        };
        daemon.spawn()?;
        Ok(daemon)
    }

    fn spawn(&mut self) -> Result<(), String> {
        // The socket is the one this check's last daemon made, and that daemon is gone (or killed):
        // the new daemon binds the path itself.
        let _ = fs::remove_file(&self.socket);
        let ready = Ready::new()?;
        // Started as the packaged unit with the gadget drop-in starts it: root, with only the
        // unit's bounding set and no_new_privs (testing/crates/unit-check, its `exec` role).
        let mut command = Command::new(self.program.with_file_name("lemnos-unit-check"));
        command
            .args(["exec", "--with", "gadget", "--runtime-dir"])
            .arg(self.socket.parent().unwrap_or(Path::new("/run")))
            .arg("--")
            .arg(&self.program)
            .arg("--board")
            .arg(&self.board)
            .arg("--socket")
            .arg(&self.socket)
            .arg("--user")
            .arg(DAEMON_ID)
            .arg("--group")
            .arg(DAEMON_ID);
        ready.give(&mut command);
        if let Some(log) = &self.log {
            let file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .map_err(|error| format!("open {}: {error}", log.display()))?;
            let copy = file
                .try_clone()
                .map_err(|error| format!("dup {}: {error}", log.display()))?;
            command.stdout(file).stderr(copy);
        }
        let child = self.child.insert(
            command
                .spawn()
                .map_err(|error| format!("start lemnosd: {error}"))?,
        );
        ready.wait(child, READY_WAIT)
    }

    /// The PID of the daemon this check started, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Whether the daemon this check started has ended (or was never started). Reaps it if it
    /// has; nothing is signalled.
    pub fn ended(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
    }

    /// Kills the daemon this check started, by the PID it recorded, and reaps it. A daemon that is
    /// already gone is not an error here.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Kills the running daemon and starts it again on the same board and socket.
    pub fn restart(&mut self) -> Result<(), String> {
        self.kill();
        self.spawn()
    }

    /// A client connection to the daemon's socket.
    pub fn connect(&self) -> Result<Session, Error> {
        Session::connect(&self.socket, "gadget-check")
    }
}

impl Drop for Lemnosd {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Waits until the device called `name` is as `wanted` says, by the daemon's own word: the list says
/// how it is now, and each change after that comes as an event on `session` (the daemon tells every
/// client of a change of state, health or reason as it happens). `Ok(true)` when it held, `Ok(false)`
/// when `within` ran out first. An error when the list fails, the device is not listed, or the
/// session lost its connection: a reconnect would hide what happened meanwhile.
pub fn wait_for_device(
    session: &mut Session,
    name: &str,
    within: Duration,
    wanted: impl Fn(DeviceState, DeviceHealth, &str) -> bool,
) -> Result<bool, String> {
    let until = Instant::now() + within;
    let generation = session.generation();
    let entries = session.list().map_err(|error| format!("list: {error:?}"))?;
    let entry = entries
        .iter()
        .find(|e| e.name == name)
        .ok_or_else(|| format!("the daemon lists no {name}"))?;
    // Every event already here came before the list's answer: the list is newer than all of them.
    while session.next_event().is_some() {}
    if wanted(entry.state, entry.health, &entry.reason) {
        return Ok(true);
    }
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        let event = session.wait_event(left);
        if session.generation() != generation {
            return Err("the connection to the daemon was lost".into());
        }
        match event {
            Some(e) if e.device == entry.index && wanted(e.state, e.health, &e.reason) => {
                return Ok(true);
            }
            Some(_) => {}
            None => return Ok(false),
        }
    }
}

/// Whether the gadget is bound to the dummy controller: configfs names it in the `UDC` attribute.
pub fn enabled() -> bool {
    fs::read_to_string(format!("{GADGET_DIR}/UDC")).is_ok_and(|text| text.trim() == UDC)
}

/// Asks `ready` until it holds, or `within` runs out. Whether it held.
pub fn wait_until(within: Duration, ready: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
