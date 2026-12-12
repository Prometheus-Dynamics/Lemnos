//! The back end as the driver sees it, and the Linux implementation over the kernel module.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use lemnos_core::{Result, Status};
use lemnos_driver_pisp_sys::{self as sys, BeStream, CONFIG_BYTES, Control, Job, StreamParams};
use lemnos_linux_sys::dma_heap;
use lemnos_linux_sys::stream::ring::Marks;

use crate::be_job::KernelJob;

/// What a stream needs set aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Jobs the block may hold at once: the module's pool buffers, one per job.
    pub buffers: u32,
    /// Job and configuration slots, a power of two.
    pub job_slots: u32,
    /// Bytes of each of the two temporal denoise averages, when it's on.
    pub tdn_bytes: Option<u32>,
}

/// Where the driver's own memory is, as device addresses. Images are the clients' and are
/// registered job by job; what is left is the block's own working memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Placed {
    /// The two temporal denoise averages, when it's on.
    pub tdn: Option<[u64; 2]>,
}

/// A finished job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finished {
    /// The pool buffer the job was counted by.
    pub buffer: u32,
    /// Bytes, as the module reports them; 0 when the block flagged the job as failed.
    pub bytes: u32,
    /// Counts frames from the start of the stream.
    pub sequence: u64,
    /// The job's identity.
    pub identity: u64,
    /// When it was published.
    pub timestamp_ns: u64,
    /// When the frame ended (the block's finish, or the sensor's end of frame); 0 when not stamped.
    pub end_ns: u64,
}

/// A dma-buf the block may write, as the module pinned it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registered {
    /// What [`Hardware::unregister`] takes.
    pub region: u32,
    /// Its first byte, as a device address.
    pub addr: u64,
    /// Its real size in bytes, which may be more than asked for: a heap rounds up.
    pub size: u64,
}

/// What the driver asks of the block. The real one is [`LinuxHardware`]; tests use a stand-in.
pub trait Hardware: Send {
    /// Whether the block is there, without claiming or changing it, and its version register as the
    /// module read it at probe. The driver asks at bind: a block that is not there refuses the bind
    /// rather than starting without it, and a version the driver does not know is refused by
    /// [`bind_version`].
    fn present(&mut self) -> Result<u32>;
    /// The block's version register, once a stream has run; 0 before.
    fn hw_version(&self) -> u32;
    /// Makes the memory and the stream.
    fn start(&mut self, plan: &Plan) -> Result<Placed>;
    /// Ends the stream. The module returns once the block's DMA has stopped, or keeps every
    /// buffer it could not prove idle. Returns whether the block is wedged: it may still be using
    /// memory, and the module keeps its buffers until a reboot. Read before the stream closes.
    fn stop(&mut self) -> bool;
    /// Lets the block reach `memory`, a dma-buf, until it is unregistered or the stream ends.
    /// The module checks every range a job names against what is registered, and refuses an
    /// unregister while a job still uses it.
    fn register(&mut self, memory: BorrowedFd<'_>) -> Result<Registered>;
    /// Lets the block read `memory`, a front end's dma-buf, read-only, lent for one job. `generation`
    /// is the memory's generation, which keys the module's pin cache.
    fn register_lent(&mut self, memory: BorrowedFd<'_>, generation: u32) -> Result<Registered>;
    /// Lets go of what `register` gave.
    fn unregister(&mut self, region: u32) -> Result<()>;
    /// Puts `config`, the driver's own checked copy of the job's configuration, in a
    /// configuration slot, posts the job naming that slot, and has the module take it. `BUSY`
    /// when the job ring is full: nothing was posted and the stream goes on. Any other error ends
    /// the stream.
    fn post(&mut self, job: &KernelJob, config: &[u8; CONFIG_BYTES]) -> Result<()>;
    /// The next finished job.
    fn next_finished(&mut self) -> Result<Option<Finished>>;
    /// Gives a finished job's buffer back.
    fn give_back(&mut self, buffer: u32) -> Result<()>;
    /// Whether the stream is still running.
    fn check(&mut self) -> Result<()>;
    /// The doorbell the block's stream rings at each finished job: an eventfd the driver waits on
    /// in place of a poll. `None` where there is none.
    fn doorbell(&self) -> Option<BorrowedFd<'_>> {
        None
    }
}

/// Where the block is and what to allocate from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    device: String,
    heap: String,
    /// The board file's `[board] id` the driver was bound on: a simulated board's hook finds its
    /// board's blocks by it. Empty where nothing says.
    board: String,
}

impl Settings {
    /// `INVALID_ARGUMENT` for a name that could name a path elsewhere.
    pub fn new(device: &str, heap: &str) -> Result<Self> {
        let ok = |name: &str| !name.is_empty() && !name.contains('/') && !name.contains('\0');
        if !ok(device) || !ok(heap) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            device: device.to_owned(),
            heap: heap.to_owned(),
            board: String::new(),
        })
    }

    /// The same settings, bound on the board `board` (its `[board] id`).
    #[must_use]
    pub fn on_board(mut self, board: &str) -> Self {
        self.board = board.to_owned();
        self
    }

    /// The board the driver was bound on, as its board file's `[board] id` names it.
    #[must_use]
    pub fn board(&self) -> &str {
        &self.board
    }
}

impl Settings {
    /// The platform device name of the block, as the board file gives it.
    #[must_use]
    pub fn device(&self) -> &str {
        &self.device
    }

    /// The block, as a person reads it: its name on the module's control node.
    #[must_use]
    pub fn label(&self) -> String {
        format!("PiSP block {} on /dev/lemnos", self.device)
    }
}

/// The hardware a simulated board stands in, in place of the module's node: built for each
/// driver the host binds. Compiled only with the `sim-hardware` feature, so a daemon built
/// without it cannot be given any other block than the real one.
#[cfg(feature = "sim-hardware")]
type MakeHardware = fn(&Settings) -> Box<dyn Hardware>;

#[cfg(feature = "sim-hardware")]
static SIMULATED: std::sync::OnceLock<MakeHardware> = std::sync::OnceLock::new();

/// Makes every driver this crate binds from now on use `make` for its block instead of the
/// module's node. `false` if something was installed already. For a simulated board only.
#[cfg(feature = "sim-hardware")]
pub fn install_simulated(make: MakeHardware) -> bool {
    SIMULATED.set(make).is_ok()
}

/// The block the driver bound with `settings` talks to: the module's, or the simulated one.
pub(crate) fn hardware(settings: Settings) -> Box<dyn Hardware> {
    #[cfg(feature = "sim-hardware")]
    if let Some(make) = SIMULATED.get() {
        return make(&settings);
    }
    Box::new(LinuxHardware::new(settings))
}

/// A node or block that is not there is `NO_DEVICE`; anything else is as `status` says.
fn missing(e: &io::Error) -> Status {
    if e.kind() == io::ErrorKind::NotFound {
        Status::NO_DEVICE
    } else {
        status(e)
    }
}

fn status(e: &io::Error) -> Status {
    match e.raw_os_error() {
        Some(19) => Status::NO_DEVICE,
        Some(16) => Status::BUSY,
        Some(12) => Status::NO_MEMORY,
        Some(22) => Status::INVALID_ARGUMENT,
        _ => Status::IO,
    }
}

/// The version register family this driver knows: `BE_VERSION_BLOCK` in the module
/// (`kernel/rs/pisp_be.rs`), whose low four bits are the minor revision.
pub const BE_VERSION_FAMILY: u32 = 0x0225_2700;
const BE_VERSION_MINOR_MASK: u32 = 0xf;

/// Whether `version` is a version of the family this driver knows (any minor revision).
pub const fn known_version(version: u32) -> bool {
    version & !BE_VERSION_MINOR_MASK == BE_VERSION_FAMILY
}

const PAGE: u64 = 4096;
/// Bytes of a pool buffer. The pool holds no image: a buffer is only how the module counts a job
/// and publishes its end. The module's stream still needs a pool, at least a byte per buffer,
/// each buffer on its own page.
const TOKEN_BYTES: u32 = PAGE as u32;

fn page_align(v: u64) -> u64 {
    v.div_ceil(PAGE) * PAGE
}

struct Running {
    stream: BeStream,
    /// The pool and the temporal denoise averages, held as long as the stream is.
    _memory: Vec<OwnedFd>,
}

/// The block through `/dev/lemnos`. Opened as it's needed, so a block not yet bound is a failed
/// call rather than a failed bind, and a call can succeed once it is.
pub struct LinuxHardware {
    settings: Settings,
    running: Option<Running>,
    hw_version: u32,
    /// The eventfd the stream rings, made once and kept for the driver's life.
    doorbell: Option<OwnedFd>,
}

impl LinuxHardware {
    /// Nothing is opened until a start.
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            running: None,
            hw_version: 0,
            doorbell: sys::doorbell().ok(),
        }
    }

    fn open(&mut self, plan: &Plan) -> io::Result<Placed> {
        let control = Control::open("/dev/lemnos")?;
        let block = control.find_block(&self.settings.device)?;
        let heap = std::fs::File::open(format!("/dev/dma_heap/{}", self.settings.heap))?;
        let pool = dma_heap::allocate(
            heap.as_fd(),
            u64::from(plan.buffers) * u64::from(TOKEN_BYTES),
        )?;
        let mut stream = control.create(
            block,
            &StreamParams {
                buffers: plan.buffers,
                buffer_bytes: TOKEN_BYTES,
                frame_slots: plan.buffers.next_power_of_two(),
                job_slots: plan.job_slots,
            },
            pool.as_fd(),
            self.doorbell.as_ref().map(AsFd::as_fd),
        )?;
        // A taken frame is held until give_back: the marks page, at most B - 2 at once (docs/streams.md,
        // the margin: N = B - 1 - W - held, with W = 1 for a producer that asks while it fills one).
        let max_held = plan.buffers.saturating_sub(2).max(1);
        let marks = Marks::create(plan.buffers, 0, max_held)
            .map_err(|e| io::Error::other(format!("make the marks page: {e:?}")))?;
        stream.add_marks(marks, plan.buffers, max_held)?;
        let mut memory = vec![pool];
        let tdn = match plan.tdn_bytes {
            Some(bytes) => {
                let fd = dma_heap::allocate(heap.as_fd(), page_align(2 * u64::from(bytes)))?;
                let base = stream.register(fd.as_fd())?;
                memory.push(fd);
                Some([base, base + u64::from(bytes)])
            }
            None => None,
        };
        self.hw_version = stream.hw_version();
        self.running = Some(Running {
            stream,
            _memory: memory,
        });
        Ok(Placed { tdn })
    }

    fn running(&mut self) -> Result<&mut Running> {
        self.running.as_mut().ok_or(Status::NO_DEVICE)
    }
}

impl Hardware for LinuxHardware {
    fn present(&mut self) -> Result<u32> {
        // The module's control node, and the block on it: nothing is claimed or changed.
        let control = Control::open("/dev/lemnos").map_err(|e| missing(&e))?;
        let block = control
            .find_block(&self.settings.device)
            .map_err(|e| missing(&e))?;
        control.block_version(block).map_err(|e| status(&e))
    }

    fn hw_version(&self) -> u32 {
        self.hw_version
    }

    fn start(&mut self, plan: &Plan) -> Result<Placed> {
        self.stop();
        self.open(plan).map_err(|e| status(&e))
    }

    fn stop(&mut self) -> bool {
        // The block's state is read before the stream closes: the module keeps what it can't
        // prove idle, and says so in that state. Dropping the stream closes it.
        let wedged = self
            .running
            .as_ref()
            .is_some_and(|r| r.stream.block_status().is_ok_and(|s| s.wedged != 0));
        self.running = None;
        wedged
    }

    fn register_lent(&mut self, memory: BorrowedFd<'_>, generation: u32) -> Result<Registered> {
        let r = self
            .running()?
            .stream
            .register_lent(memory, generation)
            .map_err(|e| status(&e))?;
        Ok(Registered {
            region: r.region,
            addr: r.addr,
            size: r.size,
        })
    }

    fn register(&mut self, memory: BorrowedFd<'_>) -> Result<Registered> {
        let r = self
            .running()?
            .stream
            .register_region(memory)
            .map_err(|e| status(&e))?;
        Ok(Registered {
            region: r.region,
            addr: r.addr,
            size: r.size,
        })
    }

    fn unregister(&mut self, region: u32) -> Result<()> {
        self.running()?
            .stream
            .unregister(region)
            .map_err(|e| status(&e))
    }

    fn post(&mut self, job: &KernelJob, config: &[u8; CONFIG_BYTES]) -> Result<()> {
        let stream = &mut self.running()?.stream;
        let Some(slot) = stream.next_config_slot().map_err(|e| status(&e))? else {
            return Err(Status::BUSY);
        };
        // Past the room check, every failure ends the stream: `BUSY` means only a full ring.
        let ended = |e: io::Error| match status(&e) {
            Status::BUSY => Status::IO,
            other => other,
        };
        stream.write_config(slot, config).map_err(ended)?;
        stream
            .post(&Job {
                identity: job.identity,
                buffer: job.buffer,
                config: slot,
                addr: job.addr,
            })
            .map_err(ended)?;
        stream.kick().map_err(ended)
    }

    fn next_finished(&mut self) -> Result<Option<Finished>> {
        let r = self.running()?;
        let Some(frame) = r.stream.next_frame().map_err(|e| status(&e))? else {
            return Ok(None);
        };
        Ok(Some(Finished {
            buffer: frame.buffer,
            bytes: frame.bytes,
            sequence: frame.sequence,
            identity: frame.identity,
            timestamp_ns: frame.timestamp_ns,
            end_ns: frame.end_ns,
        }))
    }

    fn give_back(&mut self, buffer: u32) -> Result<()> {
        let r = self.running()?;
        r.stream.return_buffer(buffer).map_err(|e| status(&e))
    }

    fn doorbell(&self) -> Option<BorrowedFd<'_>> {
        self.doorbell.as_ref().map(AsFd::as_fd)
    }

    fn check(&mut self) -> Result<()> {
        let s = self.running()?.stream.status().map_err(|e| status(&e))?;
        if s.state == sys::STATE_OPEN {
            Ok(())
        } else {
            Err(Status::IO)
        }
    }
}

#[cfg(test)]
mod present_tests {
    use super::*;

    #[test]
    fn a_back_end_with_no_block_is_not_present() {
        // A block name no board has: either the module's control node is not there or the block is
        // not on it. Both are absent, and nothing is claimed or changed.
        let settings = Settings::new("lemnos-test-absent-block", "linux,cma").unwrap();
        let mut hw = LinuxHardware::new(settings);
        assert_eq!(hw.present(), Err(Status::NO_DEVICE));
    }
}
