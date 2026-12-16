//! The Rockchip `rkisp` block as `lemnos-driver-rkisp` sees it, behind the real `rkisp` driver.
//!
//! The driver is the real [`lemnos_driver_rkisp::Rkisp`]: every call and job passes through the
//! driver's own media-graph planner (`graph::plan`), `set_input` / `set_output` / `start` checks,
//! job bounds (`job::check`), single parameter copy, busy config-buffer tracking, and per-sequence
//! matching of statistics and output frames. Only the kernel queues underneath are replaced
//! ([`install`]).
//!
//! Each block belongs to the chain of the board its driver was bound on ([`Home::lookup`] by the
//! board's name, which the driver's settings carry): two instances in one process share no state.

use std::collections::VecDeque;

use lemnos_core::{Result, Status};
use lemnos_driver_rkisp::Generation;
use lemnos_driver_rkisp::graph::{
    ISP_ENTITY, MAINPATH_ENTITY, PARAMS_ENTITY, SELFPATH_ENTITY, STATISTICS_ENTITY,
};
use lemnos_driver_rkisp::hw::{self, Done, Hardware, Image, Opened, QUEUES, Queue, Setup};
use lemnos_driver_rkisp_sys::bytes::Bytes;
use lemnos_v4l2::media::{
    Entity, EntityFlags, EntityFunction, Link, LinkFlags, Pad, PadFlags, PadRef, Topology,
};
use lemnos_v4l2::subdev::MbusFormat;

use crate::chain::Home;

const NV12: u32 = u32::from_le_bytes(*b"NV12");
const NV16: u32 = u32::from_le_bytes(*b"NV16");

/// `rk-isp2-config.h` (`rockchip-linux/kernel` `develop-6.1`, `include/uapi/linux`):
/// `meas_type` bits for raw AWB, raw AE (0..3) and raw histograms (0..3).
const STAT_RAWAWB: u32 = 1 << 5;
const STAT_RAWAE0: u32 = 1 << 7;
const STAT_RAWAE1: u32 = 1 << 8;
const STAT_RAWAE2: u32 = 1 << 9;
const STAT_RAWAE3: u32 = 1 << 10;
const STAT_RAWHST0: u32 = 1 << 11;
const STAT_RAWHST1: u32 = 1 << 12;
const STAT_RAWHST2: u32 = 1 << 13;
const STAT_RAWHST3: u32 = 1 << 14;
const STAT_MEAS_ALL: u32 = STAT_RAWAWB
    | STAT_RAWAE0
    | STAT_RAWAE1
    | STAT_RAWAE2
    | STAT_RAWAE3
    | STAT_RAWHST0
    | STAT_RAWHST1
    | STAT_RAWHST2
    | STAT_RAWHST3;

/// Frame interval advanced per simulated frame (60 fps).
const FRAME_INTERVAL_NS: u64 = 16_666_667;

/// One parameter buffer queued to the simulated `rkisp` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RkispJob {
    /// Frame sequence number the kernel applied the parameters to.
    pub sequence: u32,
    /// Parameter bytes queued to the kernel (`generation.config_layout().bytes` bytes).
    pub params: Vec<u8>,
    /// Whether the parameter module masks matched this generation (`false` when flagged bad).
    pub accepted: bool,
}

/// Gives every `rkisp` driver this process binds a simulated block on its board's chain.
/// `false` if another hook was installed before this crate's: nothing is changed then. Installing
/// again is `true` and changes nothing.
#[must_use]
pub fn install() -> bool {
    static OURS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OURS.get_or_init(|| {
        hw::install_simulated(|settings, generation| {
            Box::new(RkispBlock::on(Home::lookup(settings.board()), generation))
        })
    })
}

/// Standard `rkisp` media graph: one receiver source feeding `rkisp-isp-subdev`, plus parameter,
/// statistics, mainpath and selfpath video nodes, matching `drivers/rkisp/src/graph.rs`.
fn topology() -> Topology {
    let entity = |id, name: &str, function| Entity {
        id,
        name: name.to_string(),
        function,
        flags: EntityFlags::empty(),
    };
    let pad = |id, entity_id, index| Pad {
        id,
        entity_id,
        flags: PadFlags::empty(),
        index,
    };
    let on = |id, source_id, sink_id| Link {
        id,
        source_id,
        sink_id,
        flags: LinkFlags::ENABLED,
    };
    Topology {
        version: 1,
        entities: vec![
            entity(1, ISP_ENTITY, EntityFunction::PROC_VIDEO_ISP),
            entity(2, PARAMS_ENTITY, EntityFunction::IO_V4L),
            entity(3, STATISTICS_ENTITY, EntityFunction::IO_V4L),
            entity(4, MAINPATH_ENTITY, EntityFunction::IO_V4L),
            entity(5, SELFPATH_ENTITY, EntityFunction::IO_V4L),
            entity(6, "rkcif-mipi-lvds", EntityFunction::IO_V4L),
        ],
        pads: vec![
            pad(10, 1, 0),
            pad(11, 1, 1),
            pad(12, 1, 2),
            pad(13, 1, 3),
            pad(20, 2, 0),
            pad(30, 3, 0),
            pad(40, 4, 0),
            pad(50, 5, 0),
            pad(60, 6, 0),
        ],
        links: vec![
            on(100, 60, 10),
            on(101, 20, 11),
            on(102, 12, 40),
            on(103, 12, 50),
            on(104, 13, 30),
        ],
        interfaces: Vec::new(),
    }
}

/// Computes the NV12/NV16 stride and image size the simulated `rkisp` output nodes accept.
fn layout_output(image: Image) -> Result<Image> {
    if image.width == 0 || image.height == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let stride = image
        .width
        .checked_next_multiple_of(16)
        .ok_or(Status::INVALID_ARGUMENT)?;
    let size = match image.fourcc {
        NV12 => {
            if !image.height.is_multiple_of(2) {
                return Err(Status::INVALID_ARGUMENT);
            }
            u64::from(stride)
                .checked_mul(u64::from(image.height))
                .and_then(|luma| luma.checked_mul(3))
                .map(|n| n / 2)
        }
        NV16 => u64::from(stride)
            .checked_mul(u64::from(image.height))
            .and_then(|luma| luma.checked_mul(2)),
        _ => return Err(Status::INVALID_ARGUMENT),
    }
    .and_then(|n| u32::try_from(n).ok())
    .ok_or(Status::INVALID_ARGUMENT)?;
    Ok(Image {
        stride,
        size,
        ..image
    })
}

/// Checks the three leading `u64` module bitmasks (`module_en_update`, `module_ens`,
/// `module_cfg_update`) that every `rkisp` generation's parameter struct begins with.
fn params_modules_valid(generation: Generation, params: &[u8]) -> bool {
    let Some(head) = params.get(..24) else {
        return false;
    };
    let word = |at: usize| {
        u64::from_le_bytes([
            head[at],
            head[at + 1],
            head[at + 2],
            head[at + 3],
            head[at + 4],
            head[at + 5],
            head[at + 6],
            head[at + 7],
        ])
    };
    generation.accepts_modules(word(0))
        && generation.accepts_modules(word(8))
        && generation.accepts_modules(word(16))
}

/// Builds a structurally valid statistics buffer for `generation` and `sequence`.
// Packed `#[repr(C, packed)]` fields cannot be borrowed as slices (`iter_mut`), so indexed loops
// assign elements by value.
#[allow(clippy::needless_range_loop)]
fn make_statistics(generation: Generation, sequence: u32) -> Vec<u8> {
    let base = (sequence % 32) + 1;
    match generation {
        Generation::Isp21 => {
            use lemnos_driver_rkisp_sys::isp21::{
                isp2x_rawae_meas_data, isp2x_rawawb_ramdata, rkisp_isp21_stat_buffer,
            };
            let zeros = vec![0u8; rkisp_isp21_stat_buffer::SIZE];
            let mut stat = rkisp_isp21_stat_buffer::from_bytes(&zeros).expect("isp21 stat size");
            stat.meas_type = STAT_MEAS_ALL;
            stat.frame_id = sequence;
            stat.params_id = sequence;
            for i in 0..225 {
                let v = 128 + ((base + i as u32) & 0x3f);
                stat.params.rawawb.ramdata[i] = isp2x_rawawb_ramdata {
                    wp: 100,
                    r: v * 100,
                    g: (v + 4) * 100,
                    b: (v - 4) * 100,
                };
                stat.params.rawae3.data[i] = isp2x_rawae_meas_data {
                    channelr_xy: (v as u16) << 2,
                    channelg_xy: ((v + 4) as u16) << 2,
                    channelb_xy: ((v - 4) as u16) << 2,
                };
            }
            for i in 0..25 {
                let v = (128 + ((base + i as u32) & 0x3f)) as u16;
                stat.params.rawae0.data[i] = isp2x_rawae_meas_data {
                    channelr_xy: v << 2,
                    channelg_xy: (v + 4) << 2,
                    channelb_xy: (v - 4) << 2,
                };
            }
            for i in 0..256 {
                stat.params.rawhist1.hist_bin[i] = 16 + (i as u32 % 8);
            }
            stat.as_bytes().to_vec()
        }
        Generation::Isp30 => {
            use lemnos_driver_rkisp_sys::isp3x::{
                isp2x_rawae_meas_data, isp2x_rawawb_ramdata, rkisp3x_isp_stat_buffer,
            };
            let zeros = vec![0u8; rkisp3x_isp_stat_buffer::SIZE];
            let mut stat = rkisp3x_isp_stat_buffer::from_bytes(&zeros).expect("isp30 stat size");
            stat.meas_type = STAT_MEAS_ALL;
            stat.frame_id = sequence;
            stat.params_id = sequence;
            for i in 0..225 {
                let v = 128 + ((base + i as u32) & 0x3f);
                stat.params.rawawb.ramdata[i] = isp2x_rawawb_ramdata {
                    wp: 100,
                    r: v * 100,
                    g: (v + 4) * 100,
                    b: (v - 4) * 100,
                };
                stat.params.rawae3.data[i] = isp2x_rawae_meas_data {
                    channelr_xy: (v as u16) << 2,
                    channelg_xy: ((v + 4) as u16) << 2,
                    channelb_xy: ((v - 4) as u16) << 2,
                };
            }
            for i in 0..25 {
                let v = (128 + ((base + i as u32) & 0x3f)) as u16;
                stat.params.rawae0.data[i] = isp2x_rawae_meas_data {
                    channelr_xy: v << 2,
                    channelg_xy: (v + 4) << 2,
                    channelb_xy: (v - 4) << 2,
                };
            }
            for i in 0..256 {
                stat.params.rawhist1.hist_bin[i] = 16 + (i as u32 % 8);
            }
            stat.as_bytes().to_vec()
        }
        Generation::Isp32 => {
            use lemnos_driver_rkisp_sys::isp32::{isp32_rawawb_ramdata, rkisp32_isp_stat_buffer};
            let zeros = vec![0u8; rkisp32_isp_stat_buffer::SIZE];
            let mut stat = rkisp32_isp_stat_buffer::from_bytes(&zeros).expect("isp32 stat size");
            stat.meas_type = STAT_MEAS_ALL;
            stat.frame_id = sequence;
            stat.params_id = sequence;
            for i in 0..225 {
                let v = u64::from(128 + ((base + i as u32) & 0x3f));
                let mut cell = stat.params.rawawb.ramdata[i];
                cell.set_b((v - 4) * 10);
                cell.set_g((v + 4) * 10);
                cell.set_r(v * 10);
                cell.set_wp(100);
                stat.params.rawawb.ramdata[i] = cell;
                let _ = isp32_rawawb_ramdata::new_bitfield_1;
            }
            for i in 0..256 {
                stat.params.rawhist1.hist_bin[i] = 16 + (i as u32 % 8);
            }
            stat.as_bytes().to_vec()
        }
        Generation::Isp32Lite => {
            use lemnos_driver_rkisp_sys::isp32::{isp2x_rawae_meas_data, rkisp32_lite_stat_buffer};
            let zeros = vec![0u8; rkisp32_lite_stat_buffer::SIZE];
            let mut stat =
                rkisp32_lite_stat_buffer::from_bytes(&zeros).expect("isp32lite stat size");
            stat.meas_type = STAT_MEAS_ALL;
            stat.frame_id = sequence;
            stat.params_id = sequence;
            for i in 0..25 {
                let v = 128 + ((base + i as u32) & 0x3f);
                stat.params.rawawb.ramdata_r[i] = v * 10;
                stat.params.rawawb.ramdata_g[i] = (v + 4) * 10;
                stat.params.rawawb.ramdata_b[i] = (v - 4) * 10;
                stat.params.rawae0.data[i] = isp2x_rawae_meas_data {
                    channelr_xy: (v as u16) << 2,
                    channelg_xy: ((v + 4) as u16) << 2,
                    channelb_xy: ((v - 4) as u16) << 2,
                };
            }
            for i in 0..13 {
                stat.params.rawawb.ramdata_wpnum0[i] = 100 | (100 << 16);
                stat.params.rawawb.ramdata_wpnum1[i] = 100 | (100 << 16);
            }
            for i in 0..256 {
                stat.params.rawhist3.hist_bin[i] = 16 + (i as u32 % 8);
            }
            stat.as_bytes().to_vec()
        }
        Generation::Isp35 => {
            use lemnos_driver_rkisp_sys::isp35::rkisp35_stat_buffer;
            let zeros = vec![0u8; rkisp35_stat_buffer::SIZE];
            let mut stat = rkisp35_stat_buffer::from_bytes(&zeros).expect("isp35 stat size");
            stat.meas_type = STAT_MEAS_ALL;
            stat.frame_id = sequence;
            stat.params_id = sequence;
            for y in 0..15 {
                for x in 0..15 {
                    let v = u64::from(128 + ((base + (y * 15 + x) as u32) & 0x3f));
                    let mut cell = stat.stat.rawawb.ramdata_blk_y[y].ramdata_blk_x[x];
                    cell.set_b((v - 4) * 10);
                    cell.set_g((v + 4) * 10);
                    cell.set_r(v * 10);
                    cell.set_wp(100);
                    stat.stat.rawawb.ramdata_blk_y[y].ramdata_blk_x[x] = cell;
                }
            }
            for i in 0..256 {
                stat.stat.rawhist0.bin[i] = 16 + (i as u32 % 8);
                stat.stat.rawhist3.bin[i] = 16 + (i as u32 % 8);
            }
            stat.as_bytes().to_vec()
        }
        Generation::Isp39 => {
            use lemnos_driver_rkisp_sys::isp39::rkisp39_stat_buffer;
            let zeros = vec![0u8; rkisp39_stat_buffer::SIZE];
            let mut stat = rkisp39_stat_buffer::from_bytes(&zeros).expect("isp39 stat size");
            stat.meas_type = STAT_MEAS_ALL;
            stat.frame_id = sequence;
            stat.params_id = sequence;
            for y in 0..15 {
                for x in 0..15 {
                    let v = u64::from(128 + ((base + (y * 15 + x) as u32) & 0x3f));
                    let mut cell = stat.stat.rawawb.ramdata_blk_y[y].ramdata_blk_x[x];
                    cell.set_b((v - 4) * 10);
                    cell.set_g((v + 4) * 10);
                    cell.set_r(v * 10);
                    cell.set_wp(100);
                    stat.stat.rawawb.ramdata_blk_y[y].ramdata_blk_x[x] = cell;
                }
            }
            for i in 0..256 {
                stat.stat.rawhist0.bin[i] = 16 + (i as u32 % 8);
                stat.stat.rawhist3.bin[i] = 16 + (i as u32 % 8);
            }
            stat.as_bytes().to_vec()
        }
    }
}

/// Builds a deterministic NV12/NV16 frame for output `image` and frame `sequence`.
fn make_image(image: Image, sequence: u32) -> Vec<u8> {
    let total = image.size as usize;
    let luma = (image.stride as usize)
        .saturating_mul(image.height as usize)
        .min(total);
    let mut out = vec![128u8; total];
    let y_val = (sequence as u8).wrapping_mul(17).wrapping_add(32);
    out[..luma].fill(y_val);
    out
}

/// Simulated Rockchip `rkisp` hardware queues behind [`lemnos_driver_rkisp::Rkisp`].
struct RkispBlock {
    home: Home,
    generation: Generation,
    topology: Topology,
    open: bool,
    setup: Option<Setup>,
    granted: [u32; QUEUES],
    params: Vec<Vec<u8>>,
    finished: [VecDeque<(Done, Vec<u8>)>; QUEUES],
    current: [Vec<u8>; QUEUES],
    sequence: u32,
}

impl RkispBlock {
    fn on(home: Home, generation: Generation) -> Self {
        Self {
            home,
            generation,
            topology: topology(),
            open: false,
            setup: None,
            granted: [0; QUEUES],
            params: Vec::new(),
            finished: Default::default(),
            current: Default::default(),
            sequence: 0,
        }
    }
}

impl Hardware for RkispBlock {
    fn topology(&mut self) -> Result<Topology> {
        Ok(self.topology.clone())
    }

    fn setup_link(&mut self, source: PadRef, sink: PadRef, enable: bool) -> Result<()> {
        let find_pad = |p: PadRef| {
            self.topology
                .pads
                .iter()
                .find(|pad| pad.entity_id == p.entity && pad.index == p.index)
                .map(|pad| pad.id)
        };
        let (Some(src), Some(dst)) = (find_pad(source), find_pad(sink)) else {
            return Err(Status::NOT_FOUND);
        };
        let Some(link) = self
            .topology
            .links
            .iter_mut()
            .find(|l| l.source_id == src && l.sink_id == dst)
        else {
            return Err(Status::NOT_FOUND);
        };
        if enable {
            link.flags |= LinkFlags::ENABLED;
        } else {
            link.flags = LinkFlags(link.flags.bits() & !LinkFlags::ENABLED.bits());
        }
        Ok(())
    }

    fn set_formats(
        &mut self,
        _t: &Topology,
        _source: PadRef,
        _isp: u32,
        raw: MbusFormat,
    ) -> Result<()> {
        if raw.width == 0 || raw.height == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn try_output(&mut self, output: usize, image: Image) -> Result<Image> {
        if output > 1 {
            return Err(Status::NOT_FOUND);
        }
        layout_output(image)
    }

    fn open(&mut self, _t: &Topology, setup: &Setup) -> Result<Opened> {
        self.stop();
        let expected_params = self.generation.config_layout().bytes;
        let expected_stats = self.generation.statistics_layout().bytes;
        if setup.params_bytes < expected_params || setup.statistics_bytes < expected_stats {
            return Err(Status::NOT_SUPPORTED);
        }
        let mut outputs = [None; 2];
        let mut buffers = [setup.params_buffers, setup.buffers, 0, 0];
        for (i, queue) in [(0, Queue::Main), (1, Queue::SelfPath)] {
            if let Some(image) = setup.outputs[i] {
                outputs[i] = Some(layout_output(image)?);
                buffers[queue as usize] = setup.buffers;
            }
        }
        self.params = vec![vec![0u8; setup.params_bytes as usize]; setup.params_buffers as usize];
        self.granted = buffers;
        self.setup = Some(Setup { outputs, ..*setup });
        self.sequence = 0;
        self.open = true;
        Ok(Opened { buffers, outputs })
    }

    fn stop(&mut self) {
        self.open = false;
        self.setup = None;
        self.granted = [0; QUEUES];
        for q in &mut self.finished {
            q.clear();
        }
        for c in &mut self.current {
            c.clear();
        }
    }

    fn dequeue(&mut self, queue: Queue) -> Result<Option<Done>> {
        if !self.open {
            return Err(Status::IO);
        }
        let Some((done, data)) = self.finished[queue as usize].pop_front() else {
            return Ok(None);
        };
        let current = &mut self.current[queue as usize];
        current.clear();
        current.extend_from_slice(&data);
        Ok(Some(done))
    }

    fn payload(&self, queue: Queue, _done: &Done) -> Result<&[u8]> {
        if !self.open {
            return Err(Status::IO);
        }
        Ok(&self.current[queue as usize])
    }

    fn requeue(&mut self, queue: Queue, index: u32) -> Result<()> {
        if !self.open {
            return Err(Status::IO);
        }
        if index >= self.granted[queue as usize] {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn params_buffer(&mut self, index: u32) -> Result<&mut [u8]> {
        if !self.open {
            return Err(Status::IO);
        }
        self.params
            .get_mut(index as usize)
            .map(Vec::as_mut_slice)
            .ok_or(Status::INVALID_ARGUMENT)
    }

    fn queue_params(&mut self, index: u32, bytes: u32) -> Result<()> {
        if !self.open {
            return Err(Status::IO);
        }
        let Some(setup) = self.setup else {
            return Err(Status::IO);
        };
        let Some(buf) = self.params.get(index as usize) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let Some(slice) = buf.get(..bytes as usize) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let params = slice.to_vec();
        let accepted = params_modules_valid(self.generation, &params);
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let timestamp_ns = self.home.chain().clock.take_start(FRAME_INTERVAL_NS);
        self.home.chain().clock.advance_to(timestamp_ns);

        // Log before queuing completions so any consumer observing the statistics frame finds the
        // job in `Sim::rkisp_jobs()`.
        self.home.chain().push_rkisp_job(RkispJob {
            sequence,
            params,
            accepted,
        });

        self.finished[Queue::Params as usize].push_back((
            Done {
                index,
                sequence,
                timestamp_ns,
                bad: !accepted,
            },
            Vec::new(),
        ));

        let stat_idx = sequence % self.granted[Queue::Statistics as usize].max(1);
        let stats = make_statistics(self.generation, sequence);
        self.finished[Queue::Statistics as usize].push_back((
            Done {
                index: stat_idx,
                sequence,
                timestamp_ns,
                bad: false,
            },
            stats,
        ));

        for (i, queue) in [(0, Queue::Main), (1, Queue::SelfPath)] {
            if let Some(image) = setup.outputs[i] {
                let idx = sequence % self.granted[queue as usize].max(1);
                let data = make_image(image, sequence);
                self.finished[queue as usize].push_back((
                    Done {
                        index: idx,
                        sequence,
                        timestamp_ns,
                        bad: false,
                    },
                    data,
                ));
            }
        }
        Ok(())
    }
}
