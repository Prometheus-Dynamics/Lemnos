//! `lemnos-orion`: every device lemnosd serves, published to Orion as a resource.
//!
//! Four threads share one [`Shared`]. [`source`] keeps one lemnosd connection: it reads the
//! device list and each device's description, subscribes to its value items and writes what
//! arrives into the mirror, with the time the driver read it. [`calls`] keeps one lemnosd
//! connection per Orion caller and runs what Orion's actions ask of a device. [`publish`] owns
//! the Orion session: it describes each device as a resource with its topics and actions, says
//! each change as it happens (a device that comes or goes, a fact that appears or goes, a state or
//! a value that moves), and hands the runs of its actions to [`calls`]. [`files`] keeps an Orion
//! session of its own and receives files sent to a device that takes them, into the directory the
//! board gives for it. None of them knows what a device is: the resource, its labels, its topics'
//! fields and its actions come from the device's entry and description.
//!
//! Each half retries forever with the same backoff. Losing lemnosd withdraws each of its devices
//! from Orion (its topics say their publisher is gone) and the board's facts go with the session;
//! the devices come back as they are listed again. Losing Orion connects again and says everything
//! again.

use lemnos_shipped_features as _;

pub mod backoff;
pub mod calls;
pub mod config;
pub mod description;
pub mod files;
pub mod hello;
pub mod links;
pub mod mirror;
pub mod named;
pub mod privilege;
pub mod publish;
pub mod pushes;
pub mod source;
pub mod stream;
pub mod values;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::calls::{Done, Progress};
use crate::mirror::Mirror;

/// The name this service gives lemnosd when it connects.
pub const LEMNOSD_NAME: &str = "orion";
/// The name the call thread gives lemnosd.
pub const LEMNOSD_CALLS_NAME: &str = "orion-calls";
/// The name this service gives Orion.
pub const CLIENT_NAME: &str = "lemnos-orion";
/// What every device's resource name starts with: `lemnos.<device>`.
pub const RESOURCE_PREFIX: &str = "lemnos.";
/// The kind of every device's resource. Orion keeps it as this service's word.
pub const RESOURCE_KIND: &str = "lemnos.device";

/// Watched `lemnosd` device indices and a reusable scratch set so steady-state updates allocate
/// nothing.
#[derive(Debug, Default)]
struct Watched {
    current: HashSet<u32>,
    scratch: HashSet<u32>,
}

/// The mirror, finished calls, and the signals between the threads.
#[derive(Debug)]
pub struct Shared {
    mirror: Mutex<Mirror>,
    done: Mutex<Vec<Done>>,
    /// The newest progress of each long job a run is following, not yet passed on.
    progress: Mutex<Vec<Progress>>,
    /// When a file or stream chunk was last accepted: a transfer making progress renews the caller
    /// leases (see [`crate::calls`]).
    transferred: Mutex<Option<Instant>>,
    /// Why the publisher stopped for good: a configuration the comm core refuses (see [`Shared::refuse`]).
    refused: Mutex<Option<String>>,
    /// What the named-files offer (`named.rs`) is doing now, or why it is not: the last reason it
    /// gave, in words.
    named_files: Mutex<String>,
    /// Written by the other threads when there is something for the publisher. A byte waiting
    /// there is a wake-up; one is enough, so a full socket is not an error.
    bell: UnixStream,
    /// What the publisher waits on.
    woken: UnixStream,
    /// Whether a wake-up byte is already pending on [`Self::bell`], so a burst of changes writes
    /// once until the publisher clears it.
    bell_armed: AtomicBool,
    /// `lemnosd` device indices whose Orion `values` topic currently has at least one subscriber.
    /// `source` subscribes to a device's value methods only while its index is in this set.
    watched: Mutex<Watched>,
    /// Monotonic generation bumped whenever [`Self::watched`] changes.
    watched_version: AtomicU64,
    stop: AtomicBool,
}

impl Shared {
    /// # Errors
    ///
    /// When the wake-up socket cannot be made.
    pub fn new() -> std::io::Result<Self> {
        let (bell, woken) = UnixStream::pair()?;
        bell.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        Ok(Self {
            mirror: Mutex::new(Mirror::new()),
            done: Mutex::new(Vec::new()),
            progress: Mutex::new(Vec::new()),
            transferred: Mutex::new(None),
            refused: Mutex::new(None),
            named_files: Mutex::new(String::from("not started")),
            bell,
            woken,
            bell_armed: AtomicBool::new(false),
            watched: Mutex::new(Watched::default()),
            watched_version: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        })
    }

    /// Runs `f` on the mirror. The lock is held only for `f`.
    pub fn with<R>(&self, f: impl FnOnce(&mut Mirror) -> R) -> R {
        let mut mirror = self.mirror.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut mirror)
    }

    /// The publisher was refused a configuration it cannot run with, and stopped: the reason, in words.
    /// A configuration error is not a link fault, so it is not retried.
    pub fn refuse(&self, why: String) {
        *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(why);
    }

    /// The reason the publisher was refused, if it was.
    pub fn refusal(&self) -> Option<String> {
        self.refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// What the named-files offer is doing, or the reason it is not.
    pub fn named_files(&self) -> String {
        self.named_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records what the named-files offer is doing, or why it is not.
    pub fn set_named_files(&self, state: &str) {
        *self
            .named_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = state.to_owned();
    }

    /// A file or stream chunk was accepted now.
    pub fn transferred(&self) {
        *self
            .transferred
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    /// When a chunk was last accepted, if one ever was.
    pub fn last_transfer(&self) -> Option<Instant> {
        *self
            .transferred
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the publisher there may be something for it. Coalesces back-to-back wakes until the
    /// publisher clears the bell.
    pub fn changed(&self) {
        if !self.bell_armed.swap(true, Ordering::AcqRel) {
            // A full socket already holds a wake-up; any other error leaves the publisher to its
            // next tick.
            let _ = (&self.bell).write(&[1]);
        }
    }

    /// A call that ended, for the publisher to answer.
    pub fn finished(&self, done: Done) {
        self.done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(done);
        self.changed();
    }

    /// How far a run's long job has got. Only the newest of each run is kept.
    pub fn progressed(&self, progress: Progress) {
        let mut waiting = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        match waiting
            .iter_mut()
            .find(|p| p.session == progress.session && p.call == progress.call)
        {
            Some(older) => *older = progress,
            None => waiting.push(progress),
        }
        drop(waiting);
        self.changed();
    }

    /// Takes the progress not yet passed on into `into`.
    pub fn take_progress(&self, into: &mut Vec<Progress>) {
        into.append(&mut self.progress.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Takes the calls that ended into `into`.
    pub fn take_done(&self, into: &mut Vec<Done>) {
        into.append(&mut self.done.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// What the publisher polls for a wake-up.
    pub fn bell_fd(&self) -> BorrowedFd<'_> {
        self.woken.as_fd()
    }

    /// Clears the wake-ups that came. Call before reading shared state so a wake queued
    /// afterwards is never lost.
    pub fn quiet(&self) {
        self.clear_bell(true);
    }

    /// Drains the wake-up socket when `ready` (poll reported `PollFlags::IN`) and re-arms the
    /// bell before the publisher reads shared state.
    pub(crate) fn clear_bell(&self, ready: bool) {
        if ready {
            let mut sink = [0u8; 64];
            // `WouldBlock` ends them; any other error is the same as no wake-up.
            while matches!((&self.woken).read(&mut sink), Ok(n) if n > 0) {}
        }
        self.bell_armed.store(false, Ordering::Release);
    }

    /// Replaces the set of `lemnosd` device indices whose Orion `values` topics have subscribers.
    /// Bumps [`Self::watched_version`] only when the set changes. Allocates nothing in steady
    /// state once capacity is settled.
    pub fn set_watched(&self, indices: impl IntoIterator<Item = u32>) {
        let mut guard = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        let Watched { current, scratch } = &mut *guard;
        scratch.clear();
        scratch.extend(indices);
        if *current != *scratch {
            std::mem::swap(current, scratch);
            if scratch.capacity() < current.len() {
                scratch.reserve(current.len());
            }
            self.watched_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Clears the watched set (for example when the Orion session ends).
    pub fn clear_watched(&self) {
        let mut guard = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.current.is_empty() {
            guard.current.clear();
            self.watched_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Current generation of [`Self::watched`].
    pub fn watched_version(&self) -> u64 {
        self.watched_version.load(Ordering::Acquire)
    }

    /// Snapshot of currently watched `lemnosd` device indices.
    pub fn watched(&self) -> HashSet<u32> {
        self.watched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .current
            .clone()
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Ends every loop. Used by tests; the service runs until it is killed.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.changed();
    }
}

pub use lemnos_linux_sys::stderr::LogLevel;

/// Sets the bridge's active log level for stderr output.
pub fn set_log_level(level: LogLevel) {
    lemnos_linux_sys::stderr::set_level(level);
}

/// One line on stderr at `level`, with its systemd `<N>` syslog prefix, when `level` passes the
/// active filter.
pub fn log_at(level: LogLevel, message: &str) {
    lemnos_linux_sys::stderr::log(level, &format!("lemnos-orion: {message}"));
}

/// One info line on stderr (`<6>`).
pub fn log(message: &str) {
    log_at(LogLevel::Info, message);
}

/// One warning line on stderr (`<4>`).
pub fn log_warn(message: &str) {
    log_at(LogLevel::Warn, message);
}

/// One error line on stderr (`<3>`).
pub fn log_error(message: &str) {
    log_at(LogLevel::Error, message);
}
