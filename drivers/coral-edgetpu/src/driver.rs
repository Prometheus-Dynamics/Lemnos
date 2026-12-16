//! [`CoralEdgeTpu`]: the USB accelerator as `npu/1`, a [`Session`] over its chip serving the
//! device's job stream.
//!
//! # The board file
//!
//! The accelerator comes up in its boot ROM as one USB device, takes its firmware from
//! `coral-loader`, and comes back as another. Each identity has its own entry:
//!
//! ```toml
//! [[each]]
//! id = "coral-boot"
//! driver = "coral-loader"
//! match = "usb:1a6e:089a"
//! need = "usb"
//! config = { firmware = "/lib/firmware/edgetpu/apex_latest_single_ep.bin" }
//!
//! [[each]]
//! id = "npu"
//! driver = "coral-edgetpu"
//! match = "usb:18d1:9302"
//! need = "usb"
//!
//! [each.streams.jobs]
//! buffers = 8
//! buffer_bytes = 1048576
//! ```
//!
//! - The firmware is the single-endpoint image: this driver speaks the single bulk-out endpoint
//!   protocol only.
//! - The stream named [`JOB_STREAM`] holds the programs, the buffers attached to them and the
//!   result buffers, and carries the runs. The driver reads and writes the buffers by copying.
//!   At most [`MAX_BUFFERS`] buffers; more is refused at bind.
//!
//! # Callers
//!
//! A program belongs to the caller that loaded it. Another caller's `unload`, `attach` and
//! `detach` of it answer `NOT_FOUND`, and when its caller goes, it is unloaded.
//!
//! # Ticks
//!
//! Each tick first brings the chip up if it is not (a few register transfers per tick, see
//! [`crate::chip::Opening`]), then takes the stream's free buffers and runs the jobs waiting,
//! and asks again after [`POLL_NS`], or, when the stream's consumer rings the job bell on each
//! post, only at the [`BACKSTOP_NS`] backstop, since a post wakes it. A round that took its most
//! jobs asks again at once (untested on board: `testing/board-runs/IDLE-POLLS.md`). A run blocks until its last step is done or a transfer
//! times out.
//!
//! # Failures
//!
//! A bring-up that fails starts again from reset after a backoff from 100 ms, doubling to 8 s.
//! A run whose transfer fails completes as failed, and the chip is brought up again from reset
//! before the next run; the programs stay loaded. The health stays [`Health::Degraded`], with how
//! the chip failed, until a run succeeds: a chip that answers its registers but fails every run
//! does not read as healthy. A caller's own bad job is refused in that caller's result and leaves
//! the health alone. The device leaving the bus (unplugged, or reset
//! back to its boot ROM) leaves the handle dead: the health is then [`Health::Gone`], and the host
//! binds the device again when it is back. The driver never turns itself off.
//!
//! # Allocation
//!
//! Loading and attaching allocate. A tick with the chip up allocates nothing.

use lemnos_contract_npu::assembly::Assemblies;
use lemnos_contract_npu::{Counters, Npu, NpuInfo};
use lemnos_core::{
    CallerId, Config, ConfigError, Health, Key, Lifecycle, Result, Status, StreamHandle,
    UsbDeviceHandle, driver,
};

use crate::chip::{self, Carry, ChipError, Link, Opening};
use crate::session::{MAX_BUFFERS, MAX_JOBS_PER_ROUND, MAX_PROGRAMS, Session, WireError};

/// The stream jobs come on: the need's name, and the name `job_stream` answers.
pub const JOB_STREAM: &str = "jobs";

/// How often the stream is looked at while its consumer does not ring the job bell.
pub const POLL_NS: u64 = 1_000_000;

/// How long the driver goes without a tick while its consumer rings the job bell on each post:
/// the backstop for a lost wake. Such a stream is not polled; a post wakes the driver.
pub const BACKSTOP_NS: u64 = 1_000_000_000;

/// First delay before a failed bring-up starts again.
const BACKOFF_FIRST_NS: u64 = 100_000_000;

/// Longest delay between bring-ups.
const BACKOFF_CAP_NS: u64 = 8_000_000_000;

/// The delay after `failures` failures in a row (from 1), doubling to the 8 s cap.
#[must_use]
pub const fn backoff_ns(failures: u32) -> u64 {
    let shift = if failures > 7 {
        7
    } else {
        failures.saturating_sub(1)
    };
    let ns = BACKOFF_FIRST_NS << shift;
    if ns > BACKOFF_CAP_NS {
        BACKOFF_CAP_NS
    } else {
        ns
    }
}

/// Where the chip is.
#[derive(Debug)]
enum State {
    /// Being brought up.
    Opening(Opening),
    /// Up: runs go to it.
    Open,
    /// The last bring-up failed; the next starts at `at_ns`.
    Backoff { at_ns: u64, why: ChipError },
    /// The device left the bus: the handle is dead.
    Gone,
}

/// The USB accelerator as `npu/1`.
#[driver("coral-edgetpu", provides = [Npu])]
pub struct CoralEdgeTpu {
    #[needs]
    usb: UsbDeviceHandle,
    #[needs(job)]
    jobs: StreamHandle,
    session: Session,
    state: State,
    /// Bring-ups failed in a row.
    failures: u32,
    /// Bring-ups done, for the description and the tests.
    opens: u32,
    /// The bulk-in piece the last bring-up found.
    piece: usize,
    /// Output bytes read ahead of the receive that wants them.
    carry: Carry,
    /// The caller of the method running now.
    caller: CallerId,
    /// Who loaded each program, by program index.
    owners: [Option<CallerId>; MAX_PROGRAMS],
    /// Stream errors in a row.
    stream_failures: u32,
    /// Programs being loaded in parts, one per caller.
    assemblies: Assemblies<MAX_PROGRAMS>,
    /// When the stream is tried again after an error.
    stream_retry_at_ns: u64,
}

/// No settings: the device is the `usb` need, the stream the `jobs` need.
const KEYS: &[Key] = &[];

impl Lifecycle for CoralEdgeTpu {
    type Needs = CoralEdgeTpuNeeds;
    const TICKS: bool = true;
    const TRACKS_CALLERS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)
    }

    fn start(needs: CoralEdgeTpuNeeds, _cfg: &Config<'_>) -> Result<Self> {
        if needs.jobs.buffer_count() > MAX_BUFFERS {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            usb: needs.usb,
            jobs: needs.jobs,
            session: Session::new(),
            state: State::Opening(Opening::new()),
            failures: 0,
            opens: 0,
            piece: 1024,
            carry: Carry::default(),
            caller: CallerId::LOCAL,
            owners: [None; MAX_PROGRAMS],
            stream_failures: 0,
            assemblies: Assemblies::default(),
            stream_retry_at_ns: 0,
        })
    }

    fn health(&self) -> Health {
        match &self.state {
            State::Gone => {
                Health::Gone("the device left the bus: binding it again when it is back")
            }
            State::Opening(_) if self.opens == 0 => Health::Degraded("bringing the chip up"),
            State::Opening(_) => Health::Degraded("a run failed: bringing the chip up again"),
            State::Backoff { why, .. } => Health::Failed(why.reason()),
            State::Open if self.stream_failures > 0 => {
                Health::Degraded("the job stream failed: trying it again")
            }
            State::Open => match self.session.chip_fault() {
                None => Health::Ok,
                Some(error) => Health::Degraded(run_fault(error)),
            },
        }
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        loop {
            match &mut self.state {
                State::Gone => return None,
                State::Backoff { at_ns, .. } => {
                    if now_ns < *at_ns {
                        return Some(*at_ns);
                    }
                    self.state = State::Opening(Opening::new());
                }
                State::Opening(opening) => match opening.step(&mut *self.usb, now_ns) {
                    Ok(Some(at_ns)) => return Some(at_ns),
                    Ok(None) => {
                        self.piece = opening.piece();
                        self.carry.clear();
                        self.session.opened();
                        self.failures = 0;
                        self.opens = self.opens.saturating_add(1);
                        self.state = State::Open;
                    }
                    Err(ChipError::Gone) => self.state = State::Gone,
                    Err(why) => {
                        self.failures = self.failures.saturating_add(1);
                        let at_ns = now_ns.saturating_add(backoff_ns(self.failures));
                        self.state = State::Backoff { at_ns, why };
                        return Some(at_ns);
                    }
                },
                State::Open => return Some(self.serve(now_ns)),
            }
        }
    }

    fn caller(&mut self, caller: CallerId) {
        self.caller = caller;
    }

    fn caller_gone(&mut self, caller: CallerId) {
        self.assemblies.drop_caller(caller);
        for index in 0..MAX_PROGRAMS {
            if self.owners[index] == Some(caller) {
                self.owners[index] = None;
                let _ = self.session.unload(index as u32 + 1);
            }
        }
    }
}

impl CoralEdgeTpu {
    /// Runs the jobs waiting; returns when to look again.
    fn serve(&mut self, now_ns: u64) -> u64 {
        if self.stream_failures > 0 && now_ns < self.stream_retry_at_ns {
            return self.stream_retry_at_ns;
        }
        let mut link = Link::new(&mut *self.usb, self.piece, &mut self.carry);
        let served = self.session.serve(&mut *self.jobs, &mut link, now_ns);
        match self.session.broken() {
            Some(WireError::Gone) => self.state = State::Gone,
            Some(_) => self.state = State::Opening(Opening::new()),
            None => {}
        }
        match served {
            Ok(read) => {
                self.stream_failures = 0;
                if read >= MAX_JOBS_PER_ROUND {
                    now_ns
                } else if self.jobs.jobs_wake() {
                    now_ns.saturating_add(BACKSTOP_NS)
                } else {
                    now_ns.saturating_add(POLL_NS)
                }
            }
            Err(_) => {
                self.stream_failures = self.stream_failures.saturating_add(1);
                self.stream_retry_at_ns = now_ns.saturating_add(backoff_ns(self.stream_failures));
                self.stream_retry_at_ns
            }
        }
    }

    /// Bring-ups done since bind.
    #[must_use]
    pub const fn opens(&self) -> u32 {
        self.opens
    }

    /// The session: programs, counters, the last failure.
    #[must_use]
    pub const fn session(&self) -> &Session {
        &self.session
    }

    /// Whether the chip is up.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self.state, State::Open)
    }

    /// Records the caller as the owner of the program it just loaded.
    fn owned(&mut self, program: u32) -> u32 {
        if let Some(index) = (program as usize)
            .checked_sub(1)
            .filter(|&i| i < MAX_PROGRAMS)
        {
            self.owners[index] = Some(self.caller);
        }
        program
    }

    /// Whether the caller now may change program `program`.
    fn owns(&self, program: u32) -> bool {
        let index = usize::try_from(program)
            .ok()
            .and_then(|p| p.checked_sub(1))
            .filter(|&index| index < MAX_PROGRAMS);
        index.is_some_and(|index| self.owners[index] == Some(self.caller))
    }
}

/// The health reason for a run the chip failed, kept until a run succeeds.
const fn run_fault(error: WireError) -> &'static str {
    match error {
        WireError::Gone => "the device left the bus during a run",
        WireError::Transfer => {
            "a run's transfer to or from the chip failed: no run has succeeded since"
        }
        WireError::Protocol => "the chip answered a run out of turn: no run has succeeded since",
        WireError::Fatal => "the chip reported a fatal error in a run: no run has succeeded since",
    }
}

/// The chip back to its safe state, halted and held in reset, when the driver lets go of it.
impl Drop for CoralEdgeTpu {
    fn drop(&mut self) {
        if !matches!(self.state, State::Gone) {
            chip::close(&mut *self.usb);
        }
    }
}

impl Npu for CoralEdgeTpu {
    fn info(&mut self) -> Result<NpuInfo> {
        Ok(Session::info())
    }

    fn job_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = JOB_STREAM.as_bytes();
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }

    fn load(&mut self, buffer: u32, bytes: u32) -> Result<u32> {
        let program = self.session.load(&mut *self.jobs, buffer, bytes)?;
        Ok(self.owned(program))
    }

    fn load_begin(&mut self, bytes: u32) -> Result<()> {
        self.assemblies
            .begin(self.caller, bytes, crate::program::MAX_PROGRAM_BYTES)
    }

    fn load_part(&mut self, buffer: u32, bytes: u32) -> Result<()> {
        let (session, jobs) = (&mut self.session, &mut *self.jobs);
        self.assemblies.part(self.caller, bytes, |out| {
            session.read_buffer(jobs, buffer, out)
        })
    }

    fn load_end(&mut self) -> Result<u32> {
        let bytes = self.assemblies.end(self.caller)?;
        let program = self.session.load_bytes(bytes)?;
        Ok(self.owned(program))
    }

    fn unload(&mut self, program: u32) -> Result<()> {
        if !self.owns(program) {
            return Err(Status::NOT_FOUND);
        }
        self.session.unload(program)?;
        self.owners[program as usize - 1] = None;
        Ok(())
    }

    fn attach(&mut self, program: u32, slot: u16, buffer: u32, bytes: u32) -> Result<()> {
        if !self.owns(program) {
            return Err(Status::NOT_FOUND);
        }
        self.session
            .attach(&mut *self.jobs, program, slot, buffer, bytes)
    }

    fn detach(&mut self, program: u32, slot: u16) -> Result<()> {
        if !self.owns(program) {
            return Err(Status::NOT_FOUND);
        }
        self.session.detach(program, slot)
    }

    fn counters(&mut self) -> Result<Counters> {
        Ok(self.session.counters())
    }
}
