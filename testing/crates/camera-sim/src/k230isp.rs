//! The K230 ISP8000 block as `lemnos-driver-k230isp` sees it, behind the real `k230isp` driver.
//!
//! The driver is the real [`lemnos_driver_k230isp::K230Isp`]: every job passes through the driver's
//! own buffer checks, single copy, register allowlist (`k230isp-sys`), `ISP_CTRL` `GEN_CFG_UPD`
//! strobe, two-frame settle (`FRAMES_TO_SETTLE = 2`) and statistics readback. Only the block
//! underneath is replaced ([`install`]).
//!
//! Each block belongs to the chain of the board its driver was bound on ([`Home::lookup`] by the
//! board's name, which the driver's settings carry): two instances in one process share no state.

use std::collections::BTreeMap;

use lemnos_core::{Result, Status};
use lemnos_driver_k230isp::FRAMES_TO_SETTLE;
use lemnos_driver_k230isp::hw::{self, Event, Hardware};
use lemnos_driver_k230isp_sys::access::{allowed, readable, writable};
use lemnos_driver_k230isp_sys::regs::{
    AE_MEAN_0, CTRL_GEN_CFG_UPD, HIST_BIN_0, ISP_AWB_MEAN, ISP_AWB_WHITE_CNT, ISP_CTRL,
    MIS_FRAME_OUT,
};

use crate::chain::Home;

/// One job's register writes committed to the simulated K230 ISP block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct K230Job {
    /// Register writes `(addr, value)` applied to the block for this job, in order, excluding the
    /// driver's trailing `(ISP_CTRL, CTRL_GEN_CFG_UPD)` strobe.
    pub writes: Vec<(u32, u32)>,
    /// The frame-out sequence number at which the block latched and settled this job's statistics.
    pub frame: u64,
}

/// Gives every `k230isp` driver this process binds a simulated block on its board's chain.
/// `false` if another hook was installed before this crate's: nothing is changed then. Installing
/// again is `true` and changes nothing.
#[must_use]
pub fn install() -> bool {
    static OURS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OURS.get_or_init(|| {
        hw::install_simulated(|settings| Box::new(K230Block::on(Home::lookup(settings.board()))))
    })
}

/// Frame interval advanced per simulated `MIS_FRAME_OUT` interrupt (60 fps).
const FRAME_INTERVAL_NS: u64 = 16_666_667;

/// Simulated K230 ISP8000 block behind [`lemnos_driver_k230isp::K230Isp`].
struct K230Block {
    home: Home,
    open: bool,
    regs: BTreeMap<u32, u32>,
    staged_writes: Vec<(u32, u32)>,
    /// True once `ISP_CTRL` `CTRL_GEN_CFG_UPD` has been written; cleared on the driver's
    /// immediate post-update `next_event()` drain, which arms `frames_to_emit`.
    saw_update: bool,
    /// Remaining `MIS_FRAME_OUT` interrupts to emit for the active job.
    frames_to_emit: u64,
    /// Total `MIS_FRAME_OUT` interrupts delivered since `open`.
    frames_out: u64,
    /// Jobs committed since `open`.
    jobs: u64,
}

impl K230Block {
    fn on(home: Home) -> Self {
        Self {
            home,
            open: false,
            regs: BTreeMap::new(),
            staged_writes: Vec::new(),
            saw_update: false,
            frames_to_emit: 0,
            frames_out: 0,
            jobs: 0,
        }
    }

    /// Populates the 43 statistics registers with deterministic non-zero measurements for job `job`.
    fn populate_stats(&mut self, job: u64) {
        let base = ((job.wrapping_mul(7)) & 0x3f) as u32;
        for i in 0..25u32 {
            let mean = (64 + ((base + i * 5) & 0x7f)).min(255);
            self.regs.insert(AE_MEAN_0 + 4 * i, mean);
        }
        for i in 0..16u32 {
            // 16 integer + 4 fractional bits (HIST_BIN_MASK = 0x000f_ffff).
            let bin = ((100 + i * 20 + base) << 4) & 0x000f_ffff;
            self.regs.insert(HIST_BIN_0 + 4 * i, bin);
        }
        // Valid 26-bit white pixel count and RGB channel means (G: 23..16, B: 15..8, R: 7..0).
        self.regs.insert(ISP_AWB_WHITE_CNT, 153_600);
        let r = (120 + (base & 0x1f)).min(255);
        let g = (128 + (base & 0x0f)).min(255);
        let b = (116 + (base & 0x1f)).min(255);
        self.regs.insert(ISP_AWB_MEAN, (g << 16) | (b << 8) | r);
    }
}

impl Hardware for K230Block {
    fn open(&mut self) -> Result<()> {
        self.open = true;
        self.staged_writes.clear();
        self.saw_update = false;
        self.frames_to_emit = 0;
        self.frames_out = 0;
        self.jobs = 0;
        self.populate_stats(0);
        Ok(())
    }

    fn close(&mut self) {
        self.open = false;
        self.staged_writes.clear();
        self.saw_update = false;
        self.frames_to_emit = 0;
    }

    fn read(&mut self, addr: u32) -> Result<u32> {
        if !self.open {
            return Err(Status::IO);
        }
        if !readable(addr) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(self.regs.get(&addr).copied().unwrap_or(0))
    }

    fn write(&mut self, addr: u32, value: u32) -> Result<()> {
        if !self.open {
            return Err(Status::IO);
        }
        if !allowed(addr, value) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mask = writable(addr).ok_or(Status::INVALID_ARGUMENT)?;
        let prev = self.regs.get(&addr).copied().unwrap_or(0);
        self.regs.insert(addr, (prev & !mask) | (value & mask));
        self.staged_writes.push((addr, value));
        if addr == ISP_CTRL && value & CTRL_GEN_CFG_UPD != 0 {
            self.saw_update = true;
        }
        Ok(())
    }

    fn next_event(&mut self) -> Result<Option<Event>> {
        if !self.open {
            return Err(Status::IO);
        }
        // `K230Isp::submit` drains events immediately after writing `(ISP_CTRL, CTRL_GEN_CFG_UPD)`
        // and then waits for `FRAMES_TO_SETTLE` (2) frame-out interrupts on the next tick.
        // Returning `None` here ends that drain cleanly and arms the two settle interrupts for the
        // following tick, recording the committed job before any statistics can be published.
        if self.saw_update {
            self.saw_update = false;
            let mut writes = std::mem::take(&mut self.staged_writes);
            if writes.last() == Some(&(ISP_CTRL, CTRL_GEN_CFG_UPD)) {
                writes.pop();
            }
            self.jobs = self.jobs.wrapping_add(1);
            let settle_frame = self.frames_out.wrapping_add(FRAMES_TO_SETTLE);
            self.populate_stats(self.jobs);
            self.home.chain().push_k230_job(K230Job {
                writes,
                frame: settle_frame,
            });
            self.frames_to_emit = FRAMES_TO_SETTLE;
            return Ok(None);
        }
        if self.frames_to_emit > 0 {
            self.frames_to_emit -= 1;
            self.frames_out = self.frames_out.wrapping_add(1);
            let ts = self.home.chain().clock.take_start(FRAME_INTERVAL_NS);
            self.home.chain().clock.advance_to(ts);
            return Ok(Some(Event {
                status: MIS_FRAME_OUT,
                timestamp_ns: ts,
            }));
        }
        Ok(None)
    }
}
