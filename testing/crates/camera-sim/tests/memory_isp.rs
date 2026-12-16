//! End-to-end tests for the simulated memory-fed ISPs (`SimBuilder::k230isp` and
//! `SimBuilder::rkisp`) through the real `lemnosd` socket and the real `k230isp` and `rkisp`
//! drivers.

use std::sync::Arc;
use std::time::Duration;

use lemnos_camera_sim::{Memory, RkispGeneration, Sim, SimBuffers};
use lemnos_client::{Client, FrameStream};
use lemnos_contract_camera_isp::{
    BayerOrder, CameraIsp, IspInput, IspJob, IspOutput, MAX_OUTPUTS, NO_BUFFER,
};
use lemnos_core::{Encode, Status, Writer};
use lemnos_driver_k230isp::{
    CONFIG_BYTES as K230_CONFIG_BYTES, LAYOUT_STATISTICS as K230_LAYOUT_STATISTICS,
    LAYOUT_WRITES as K230_LAYOUT_WRITES, STATISTICS_BYTES as K230_STATISTICS_BYTES, stats,
};
use lemnos_driver_k230isp_sys::regs::{ISP_AWB_GAIN_G, ISP_AWB_GAIN_RB, MI_BASE};
use lemnos_driver_rkisp_sys::bytes::Bytes;
use lemnos_driver_rkisp_sys::isp3x::rkisp3x_isp_stat_buffer;
use lemnos_driver_rkisp_sys::isp21::{isp21_isp_params_cfg, rkisp_isp21_stat_buffer};
use lemnos_driver_rkisp_sys::isp32::{rkisp32_isp_stat_buffer, rkisp32_lite_stat_buffer};
use lemnos_driver_rkisp_sys::isp35::rkisp35_stat_buffer;
use lemnos_driver_rkisp_sys::isp39::rkisp39_stat_buffer;
use lemnos_driver_rkisp_sys::{module, module35};
use lemnos_linux_stream::LinuxStreams;

const NV12: u32 = u32::from_le_bytes(*b"NV12");
const TIMEOUT: Duration = Duration::from_secs(5);

fn post_job(stream: &mut FrameStream, job: &IspJob) {
    let mut encoded = [0u8; 128];
    let mut w = Writer::new(&mut encoded);
    job.encode(&mut w).expect("encode IspJob");
    let len = w.len();
    assert!(
        stream.post_job(&encoded[..len]).expect("post_job"),
        "job ring has room"
    );
}

fn encode_k230_writes(writes: &[(u32, u32)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + 8 * writes.len());
    buf.extend_from_slice(&(writes.len() as u32).to_le_bytes());
    for &(addr, value) in writes {
        buf.extend_from_slice(&addr.to_le_bytes());
        buf.extend_from_slice(&value.to_le_bytes());
    }
    buf
}

fn device_index(client: &Client, name: &str) -> u32 {
    client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("device {name} present"))
        .index
}

fn run_k230_path(memory: Memory) {
    let sim = Sim::builder()
        .k230isp()
        .memory(memory)
        .start()
        .expect("sim");
    let client = Client::connect(sim.socket(), "k230-test").expect("connect");
    let isp_idx = device_index(&client, "cam0-isp");
    let mut isp = client
        .open::<dyn CameraIsp>("cam0-isp")
        .expect("open cam0-isp");

    let info = isp.info().expect("info");
    assert_eq!(info.max_outputs, 0);
    assert_eq!(info.max_width, 0);
    assert_eq!(info.max_height, 0);
    assert_eq!(info.config_layouts, 1);
    assert_eq!(info.statistics_layout, K230_LAYOUT_STATISTICS);
    assert_eq!(info.statistics_bytes, K230_STATISTICS_BYTES as u32);

    let cfg_layout = isp.config_layout(0).expect("config_layout(0)");
    assert_eq!(cfg_layout.layout, K230_LAYOUT_WRITES);
    assert_eq!(cfg_layout.bytes, K230_CONFIG_BYTES as u32);
    assert_eq!(isp.config_layout(1), Err(Status::NOT_FOUND));

    // Hardware semantics: K230Isp carries tuning/statistics only (no input/output streams).
    assert_eq!(
        isp.set_input(IspInput {
            width: 640,
            height: 480,
            bayer: BayerOrder::Rggb,
            bit_depth: 10,
        }),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        isp.set_output(
            0,
            IspOutput {
                width: 640,
                height: 480,
                fourcc: NV12,
                pad_bytes: 0,
            }
        ),
        Err(Status::NOT_FOUND)
    );

    let platform = Arc::new(LinuxStreams);
    let mut cfg = client
        .open_stream_writable(isp_idx, "config", platform.clone())
        .expect("open config");
    let mut stats_stream = client
        .open_stream(isp_idx, "statistics", platform)
        .expect("open statistics");
    assert_eq!(
        cfg.buffers_are_dma_bufs(),
        memory == Memory::DmaHeap,
        "config stream memory matches Memory::{memory:?}"
    );
    assert_eq!(
        stats_stream.buffers_are_dma_bufs(),
        memory == Memory::DmaHeap,
        "statistics stream memory matches Memory::{memory:?}"
    );

    // Hardware semantics: stopped ISP does not process jobs until `start()`.
    let pre_writes = [(ISP_AWB_GAIN_G, 0x0100_0100)];
    cfg.write(0, 0, &encode_k230_writes(&pre_writes))
        .expect("write pre-start config");
    post_job(
        &mut cfg,
        &IspJob {
            identity: 999,
            layout: K230_LAYOUT_WRITES,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    assert!(
        stats_stream
            .next_frame(Duration::from_millis(50))
            .expect("wait while stopped")
            .is_none(),
        "no statistics while stopped"
    );
    assert!(sim.k230_jobs().is_empty());

    // Start the ISP: the queued job runs and settles after 2 frame-out interrupts.
    isp.start().expect("start");
    let first = stats_stream
        .next_frame(TIMEOUT)
        .expect("wait first")
        .expect("statistics for first job");
    assert_eq!(first.identity(), 999);
    assert_eq!(first.len(), K230_STATISTICS_BYTES);
    assert_eq!(first.sequence(), 2);
    assert!(first.timestamp_ns() > 0);
    stats_stream.release(first).expect("release first");
    sim.clear_k230_jobs();

    // Post 12 distinct register-write jobs and verify every write reaches the simulated block and
    // every returned statistics frame decodes cleanly.
    let mut expected = Vec::new();
    for n in 0u64..12 {
        let writes = vec![
            (ISP_AWB_GAIN_G, 0x0100_0100 + n as u32),
            (
                ISP_AWB_GAIN_RB,
                (0x0120 + n as u32) | ((0x0140 - n as u32) << 16),
            ),
        ];
        let buf_idx = (n as u32) % cfg.layout().buffers;
        cfg.write(buf_idx, 0, &encode_k230_writes(&writes))
            .expect("write config");
        let identity = 100 + n;
        post_job(
            &mut cfg,
            &IspJob {
                identity,
                layout: K230_LAYOUT_WRITES,
                config_buffer: buf_idx,
                input_buffer: NO_BUFFER,
                outputs: [NO_BUFFER; MAX_OUTPUTS],
                input_lent: false,
                lent_buffer: 0,
                lent_source: 0,
            },
        );
        expected.push(writes);

        let frame = stats_stream
            .next_frame(TIMEOUT)
            .expect("wait stats")
            .unwrap_or_else(|| panic!("statistics frame for job {identity}"));
        assert_eq!(frame.identity(), identity);
        assert_eq!(frame.len(), K230_STATISTICS_BYTES);
        let decoded = stats_stream
            .read_bytes(&frame, stats::Raw::decode)
            .expect("read stats bytes")
            .expect("decode K230 stats");
        assert!(decoded.ae.iter().all(|&m| m > 0));
        assert!(decoded.hist.iter().any(|&b| b > 0));
        assert!(decoded.awb_white > 0);
        assert!(decoded.awb_mean.iter().all(|&c| c > 0));
        stats_stream.release(frame).expect("release stats");
    }

    let seen = sim.k230_jobs();
    assert_eq!(seen.len(), 12);
    for (job, writes) in seen.iter().zip(&expected) {
        assert_eq!(job.writes, *writes);
    }

    // Hardware semantics: a write to an address/DMA register outside `WRITABLE` is refused whole.
    let bad = encode_k230_writes(&[(ISP_AWB_GAIN_G, 0x0100_0100), (MI_BASE, 0x1234_5678)]);
    cfg.write(0, 0, &bad).expect("write bad config");
    post_job(
        &mut cfg,
        &IspJob {
            identity: 5000,
            layout: K230_LAYOUT_WRITES,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    // Follow with a valid job so we know the bad job was already processed and dropped.
    let good = vec![(ISP_AWB_GAIN_G, 0x0111_0111)];
    cfg.write(1, 0, &encode_k230_writes(&good))
        .expect("write follow-up");
    post_job(
        &mut cfg,
        &IspJob {
            identity: 5001,
            layout: K230_LAYOUT_WRITES,
            config_buffer: 1,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    let frame = stats_stream
        .next_frame(TIMEOUT)
        .expect("wait follow-up")
        .expect("follow-up statistics");
    assert_eq!(frame.identity(), 5001);
    stats_stream.release(frame).expect("release follow-up");
    let counters = isp.counters().expect("counters");
    assert_eq!(counters.dropped, 1, "disallowed register write was dropped");
    assert_eq!(counters.errors, 0);
    assert_eq!(sim.k230_jobs().len(), 13);
    assert_eq!(sim.k230_jobs().last().unwrap().writes, good);

    isp.stop().expect("stop");
}

#[test]
fn k230isp_runs_jobs_enforces_allowlist_and_isolates_instances() {
    run_k230_path(Memory::Memfd);
    if SimBuffers::dma_heap().is_some() {
        run_k230_path(Memory::DmaHeap);
    }

    // Two concurrent instances share no state.
    let sim_a = Sim::builder().k230isp().start().expect("sim_a");
    let sim_b = Sim::builder().k230isp().start().expect("sim_b");
    let client_a = Client::connect(sim_a.socket(), "a").expect("connect a");
    let client_b = Client::connect(sim_b.socket(), "b").expect("connect b");
    let idx_a = device_index(&client_a, "cam0-isp");
    let idx_b = device_index(&client_b, "cam0-isp");
    let mut isp_a = client_a.open::<dyn CameraIsp>("cam0-isp").expect("open a");
    let mut isp_b = client_b.open::<dyn CameraIsp>("cam0-isp").expect("open b");
    let platform = Arc::new(LinuxStreams);
    let mut cfg_a = client_a
        .open_stream_writable(idx_a, "config", platform.clone())
        .expect("cfg a");
    let mut stats_a = client_a
        .open_stream(idx_a, "statistics", platform.clone())
        .expect("stats a");
    let mut cfg_b = client_b
        .open_stream_writable(idx_b, "config", platform.clone())
        .expect("cfg b");
    let mut stats_b = client_b
        .open_stream(idx_b, "statistics", platform)
        .expect("stats b");
    isp_a.start().expect("start a");
    isp_b.start().expect("start b");

    let wa = vec![(ISP_AWB_GAIN_G, 0x0001_0001)];
    let wb = vec![(ISP_AWB_GAIN_G, 0x0002_0002)];
    cfg_a.write(0, 0, &encode_k230_writes(&wa)).unwrap();
    cfg_b.write(0, 0, &encode_k230_writes(&wb)).unwrap();
    post_job(
        &mut cfg_a,
        &IspJob {
            identity: 1,
            layout: K230_LAYOUT_WRITES,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    post_job(
        &mut cfg_b,
        &IspJob {
            identity: 2,
            layout: K230_LAYOUT_WRITES,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    let fa = stats_a.next_frame(TIMEOUT).unwrap().expect("stats a");
    let fb = stats_b.next_frame(TIMEOUT).unwrap().expect("stats b");
    stats_a.release(fa).unwrap();
    stats_b.release(fb).unwrap();
    assert_eq!(sim_a.k230_jobs().len(), 1);
    assert_eq!(sim_b.k230_jobs().len(), 1);
    assert_eq!(sim_a.k230_jobs()[0].writes, wa);
    assert_eq!(sim_b.k230_jobs()[0].writes, wb);
}

fn make_isp21_params(frame_id: u32, module_mask: u64) -> Vec<u8> {
    let zeros = vec![0u8; isp21_isp_params_cfg::SIZE];
    let mut params = isp21_isp_params_cfg::from_bytes(&zeros).expect("isp21 params");
    params.module_en_update = module_mask;
    params.module_ens = module_mask;
    params.module_cfg_update = module_mask;
    params.frame_id = frame_id;
    params.as_bytes().to_vec()
}

fn run_rkisp_isp21_path(memory: Memory) {
    let generation = RkispGeneration::Isp21;
    let sim = Sim::builder()
        .rkisp(generation)
        .memory(memory)
        .start()
        .expect("sim");
    let client = Client::connect(sim.socket(), "rkisp-test").expect("connect");
    let isp_idx = device_index(&client, "cam0-isp");
    let mut isp = client
        .open::<dyn CameraIsp>("cam0-isp")
        .expect("open cam0-isp");

    let info = isp.info().expect("info");
    assert_eq!(info.max_outputs, 2);
    assert_eq!(info.config_layouts, 1);
    assert_eq!(
        info.statistics_layout,
        generation.statistics_layout().layout
    );
    assert_eq!(info.statistics_bytes, generation.statistics_layout().bytes);

    let cfg_layout = isp.config_layout(0).expect("config_layout(0)");
    assert_eq!(cfg_layout.layout, generation.config_layout().layout);
    assert_eq!(cfg_layout.bytes, generation.config_layout().bytes);

    // Hardware semantics: `rkisp` refuses `start()` until `set_input` and `set_output(0)` are set.
    assert_eq!(isp.start(), Err(Status::INVALID_ARGUMENT));
    isp.set_input(IspInput {
        width: 640,
        height: 480,
        bayer: BayerOrder::Rggb,
        bit_depth: 10,
    })
    .expect("set_input");
    assert_eq!(isp.start(), Err(Status::INVALID_ARGUMENT));
    let out0_layout = isp
        .set_output(
            0,
            IspOutput {
                width: 640,
                height: 480,
                fourcc: NV12,
                pad_bytes: 0,
            },
        )
        .expect("set_output(0)");
    assert_eq!(out0_layout.stride, 640);
    assert_eq!(out0_layout.size, 640 * 480 * 3 / 2);

    let platform = Arc::new(LinuxStreams);
    let mut cfg = client
        .open_stream_writable(isp_idx, "config", platform.clone())
        .expect("open config");
    let mut stats_stream = client
        .open_stream(isp_idx, "statistics", platform.clone())
        .expect("open statistics");
    let mut out0_stream = client
        .open_stream(isp_idx, "output0", platform)
        .expect("open output0");
    assert_eq!(cfg.buffers_are_dma_bufs(), memory == Memory::DmaHeap);
    assert_eq!(
        stats_stream.buffers_are_dma_bufs(),
        memory == Memory::DmaHeap
    );
    assert_eq!(
        out0_stream.buffers_are_dma_bufs(),
        memory == Memory::DmaHeap
    );

    isp.start().expect("start");

    // 12 statistics-only jobs (`[NO_BUFFER; MAX_OUTPUTS]`).
    let mut posted = Vec::new();
    for n in 0u64..12 {
        let bytes = make_isp21_params(n as u32, module::AWB_GAIN | module::RAWAWB);
        let buf_idx = (n as u32) % cfg.layout().buffers;
        cfg.write(buf_idx, 0, &bytes).expect("write params");
        let identity = 200 + n;
        post_job(
            &mut cfg,
            &IspJob {
                identity,
                layout: generation.config_layout().layout,
                config_buffer: buf_idx,
                input_buffer: NO_BUFFER,
                outputs: [NO_BUFFER; MAX_OUTPUTS],
                input_lent: false,
                lent_buffer: 0,
                lent_source: 0,
            },
        );
        posted.push(bytes);

        let frame = stats_stream
            .next_frame(TIMEOUT)
            .expect("wait stats")
            .unwrap_or_else(|| panic!("statistics for job {identity}"));
        assert_eq!(frame.identity(), identity);
        assert_eq!(frame.len(), generation.statistics_layout().bytes as usize);
        let (meas_type, frame_id, wp0) = stats_stream
            .read_bytes(&frame, |b| {
                let stat = rkisp_isp21_stat_buffer::from_bytes(b).expect("decode isp21 stat");
                (
                    stat.meas_type,
                    stat.frame_id,
                    stat.params.rawawb.ramdata[0].wp,
                )
            })
            .expect("read stats");
        assert_ne!(meas_type, 0);
        assert_eq!(u64::from(frame_id), frame.sequence());
        assert!(wp0 > 0);
        stats_stream.release(frame).expect("release stats");
    }

    let seen = sim.rkisp_jobs();
    assert_eq!(seen.len(), 12);
    for (job, bytes) in seen.iter().zip(&posted) {
        assert!(job.accepted);
        assert_eq!(job.params, *bytes);
    }

    // Output frame delivery: naming `output0` buffer delivers both statistics and NV12 image.
    let bytes = make_isp21_params(12, module::AWB_GAIN);
    cfg.write(0, 0, &bytes).expect("write output job params");
    post_job(
        &mut cfg,
        &IspJob {
            identity: 900,
            layout: generation.config_layout().layout,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [0, NO_BUFFER, NO_BUFFER, NO_BUFFER],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    let stat_frame = stats_stream
        .next_frame(TIMEOUT)
        .expect("wait out job stats")
        .expect("stats for output job");
    let img_frame = out0_stream
        .next_frame(TIMEOUT)
        .expect("wait output0 frame")
        .expect("output0 NV12 frame");
    assert_eq!(stat_frame.identity(), 900);
    assert_eq!(img_frame.identity(), 900);
    assert_eq!(img_frame.sequence(), stat_frame.sequence());
    assert_eq!(img_frame.len(), out0_layout.size as usize);
    stats_stream.release(stat_frame).expect("release stats");
    out0_stream.release(img_frame).expect("release img");

    // Hardware semantics: parameter bits from another generation are flagged bad by the block.
    let invalid = make_isp21_params(13, module35::RGBIR);
    cfg.write(1, 0, &invalid).expect("write invalid params");
    post_job(
        &mut cfg,
        &IspJob {
            identity: 901,
            layout: generation.config_layout().layout,
            config_buffer: 1,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    // Follow with a valid job so the bad one has retired before reading counters.
    let ok_after = make_isp21_params(14, module::BLS);
    cfg.write(2, 0, &ok_after).expect("write follow-up params");
    post_job(
        &mut cfg,
        &IspJob {
            identity: 902,
            layout: generation.config_layout().layout,
            config_buffer: 2,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    let after = stats_stream
        .next_frame(TIMEOUT)
        .expect("wait after bad")
        .expect("stats for job 902");
    assert_eq!(after.identity(), 902);
    stats_stream.release(after).expect("release after");
    let counters = isp.counters().expect("counters");
    assert_eq!(
        counters.errors, 1,
        "invalid generation module bit counted as error"
    );
    let jobs = sim.rkisp_jobs();
    assert!(!jobs[jobs.len() - 2].accepted);
    assert!(jobs[jobs.len() - 1].accepted);

    isp.stop().expect("stop");
}

#[test]
fn rkisp_runs_isp21_enforces_setup_and_delivers_stats_and_outputs() {
    run_rkisp_isp21_path(Memory::Memfd);
    if SimBuffers::dma_heap().is_some() {
        run_rkisp_isp21_path(Memory::DmaHeap);
    }
}

#[test]
fn rkisp_supports_every_generation_with_valid_typed_statistics() {
    let generations = [
        RkispGeneration::Isp21,
        RkispGeneration::Isp30,
        RkispGeneration::Isp32,
        RkispGeneration::Isp32Lite,
        RkispGeneration::Isp35,
        RkispGeneration::Isp39,
    ];
    for generation in generations {
        let sim = Sim::builder().rkisp(generation).start().expect("sim");
        let client = Client::connect(sim.socket(), "gen-test").expect("connect");
        let isp_idx = device_index(&client, "cam0-isp");
        let mut isp = client
            .open::<dyn CameraIsp>("cam0-isp")
            .expect("open cam0-isp");
        isp.set_input(IspInput {
            width: 640,
            height: 480,
            bayer: BayerOrder::Rggb,
            bit_depth: 10,
        })
        .expect("set_input");
        isp.set_output(
            0,
            IspOutput {
                width: 640,
                height: 480,
                fourcc: NV12,
                pad_bytes: 0,
            },
        )
        .expect("set_output");
        let platform = Arc::new(LinuxStreams);
        let mut cfg = client
            .open_stream_writable(isp_idx, "config", platform.clone())
            .expect("open config");
        let mut stats_stream = client
            .open_stream(isp_idx, "statistics", platform)
            .expect("open statistics");
        isp.start().expect("start");

        let params = vec![0u8; generation.config_layout().bytes as usize];
        cfg.write(0, 0, &params).expect("write params");
        post_job(
            &mut cfg,
            &IspJob {
                identity: 42,
                layout: generation.config_layout().layout,
                config_buffer: 0,
                input_buffer: NO_BUFFER,
                outputs: [NO_BUFFER; MAX_OUTPUTS],
                input_lent: false,
                lent_buffer: 0,
                lent_source: 0,
            },
        );
        let frame = stats_stream
            .next_frame(TIMEOUT)
            .expect("wait stats")
            .unwrap_or_else(|| panic!("statistics for {generation:?}"));
        assert_eq!(frame.identity(), 42);
        assert_eq!(frame.len(), generation.statistics_layout().bytes as usize);
        let meas_type = stats_stream
            .read_bytes(&frame, |bytes| match generation {
                RkispGeneration::Isp21 => {
                    rkisp_isp21_stat_buffer::from_bytes(bytes)
                        .unwrap()
                        .meas_type
                }
                RkispGeneration::Isp30 => {
                    rkisp3x_isp_stat_buffer::from_bytes(bytes)
                        .unwrap()
                        .meas_type
                }
                RkispGeneration::Isp32 => {
                    rkisp32_isp_stat_buffer::from_bytes(bytes)
                        .unwrap()
                        .meas_type
                }
                RkispGeneration::Isp32Lite => {
                    rkisp32_lite_stat_buffer::from_bytes(bytes)
                        .unwrap()
                        .meas_type
                }
                RkispGeneration::Isp35 => rkisp35_stat_buffer::from_bytes(bytes).unwrap().meas_type,
                RkispGeneration::Isp39 => rkisp39_stat_buffer::from_bytes(bytes).unwrap().meas_type,
            })
            .expect("read stats");
        assert_ne!(meas_type, 0);
        stats_stream.release(frame).expect("release stats");
        assert_eq!(sim.rkisp_jobs().len(), 1);
        isp.stop().expect("stop");
    }
}

#[test]
fn rkisp_isolates_concurrent_instances_and_delivers_output1_nv16() {
    const NV16: u32 = u32::from_le_bytes(*b"NV16");

    let sim_a = Sim::builder()
        .rkisp(RkispGeneration::Isp21)
        .start()
        .expect("sim_a");
    let sim_b = Sim::builder()
        .rkisp(RkispGeneration::Isp30)
        .start()
        .expect("sim_b");
    let client_a = Client::connect(sim_a.socket(), "rk-a").expect("connect a");
    let client_b = Client::connect(sim_b.socket(), "rk-b").expect("connect b");
    let idx_a = device_index(&client_a, "cam0-isp");
    let idx_b = device_index(&client_b, "cam0-isp");
    let mut isp_a = client_a.open::<dyn CameraIsp>("cam0-isp").expect("open a");
    let mut isp_b = client_b.open::<dyn CameraIsp>("cam0-isp").expect("open b");

    let input = IspInput {
        width: 640,
        height: 480,
        bayer: BayerOrder::Rggb,
        bit_depth: 10,
    };
    isp_a.set_input(input).expect("a set_input");
    isp_a
        .set_output(
            0,
            IspOutput {
                width: 640,
                height: 480,
                fourcc: NV12,
                pad_bytes: 0,
            },
        )
        .expect("a out0");
    let out1_layout = isp_a
        .set_output(
            1,
            IspOutput {
                width: 320,
                height: 240,
                fourcc: NV16,
                pad_bytes: 0,
            },
        )
        .expect("a out1");
    assert_eq!(out1_layout.stride, 320);
    assert_eq!(out1_layout.size, 320 * 240 * 2);

    isp_b.set_input(input).expect("b set_input");
    isp_b
        .set_output(
            0,
            IspOutput {
                width: 640,
                height: 480,
                fourcc: NV12,
                pad_bytes: 0,
            },
        )
        .expect("b out0");

    let platform = Arc::new(LinuxStreams);
    let mut cfg_a = client_a
        .open_stream_writable(idx_a, "config", platform.clone())
        .expect("cfg a");
    let mut stats_a = client_a
        .open_stream(idx_a, "statistics", platform.clone())
        .expect("stats a");
    let mut out1_a = client_a
        .open_stream(idx_a, "output1", platform.clone())
        .expect("out1 a");
    let mut cfg_b = client_b
        .open_stream_writable(idx_b, "config", platform.clone())
        .expect("cfg b");
    let mut stats_b = client_b
        .open_stream(idx_b, "statistics", platform)
        .expect("stats b");

    isp_a.start().expect("start a");
    isp_b.start().expect("start b");

    let params_a = make_isp21_params(7, module::AWB_GAIN);
    let params_b = vec![0u8; RkispGeneration::Isp30.config_layout().bytes as usize];
    cfg_a.write(0, 0, &params_a).unwrap();
    cfg_b.write(0, 0, &params_b).unwrap();
    post_job(
        &mut cfg_a,
        &IspJob {
            identity: 11,
            layout: RkispGeneration::Isp21.config_layout().layout,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER, 0, NO_BUFFER, NO_BUFFER],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );
    post_job(
        &mut cfg_b,
        &IspJob {
            identity: 22,
            layout: RkispGeneration::Isp30.config_layout().layout,
            config_buffer: 0,
            input_buffer: NO_BUFFER,
            outputs: [NO_BUFFER; MAX_OUTPUTS],
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        },
    );

    let sa = stats_a.next_frame(TIMEOUT).unwrap().expect("stats a");
    let o1 = out1_a.next_frame(TIMEOUT).unwrap().expect("out1 a");
    let sb = stats_b.next_frame(TIMEOUT).unwrap().expect("stats b");
    assert_eq!(sa.identity(), 11);
    assert_eq!(o1.identity(), 11);
    assert_eq!(o1.len(), out1_layout.size as usize);
    assert_eq!(sb.identity(), 22);
    stats_a.release(sa).unwrap();
    out1_a.release(o1).unwrap();
    stats_b.release(sb).unwrap();

    assert_eq!(sim_a.rkisp_jobs().len(), 1);
    assert_eq!(sim_b.rkisp_jobs().len(), 1);
    assert_eq!(sim_a.rkisp_jobs()[0].params, params_a);
    assert_eq!(sim_b.rkisp_jobs()[0].params, params_b);
}
