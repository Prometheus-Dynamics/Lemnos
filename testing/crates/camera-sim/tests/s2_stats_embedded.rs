//! Integration tests for Series 2 Part 1:
//! 1. Real PiSP front-end statistics computed from rendered 16-bit RGGB frames (`AWB`, `AGC`,
//!    `CDAF`, and `BLC` subtraction).
//! 2. Synthetic sensor embedded registers (`EmbeddedData::Registers`) published on the receiver's
//!    `embedded` stream, paired by frame sequence and matching the applied control schedule.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::{
    BLACK, EMBEDDED_BYTES, EMBEDDED_MAGIC, EMBEDDED_VERSION, EmbeddedRegisters, LINE_TIME_PS,
    SynthScene, SynthSensor, decode_embedded, encode_embedded,
};
use lemnos_camera_sim::{Consumer, Event, Memory, Pace, Sim, StartOrFrame};
use lemnos_client::{Client, FrameStream, StartState};
use lemnos_contract_camera_isp::{
    BayerOrder as IspBayerOrder, CameraIsp, IspInput, IspJob, IspOutput, MAX_OUTPUTS, NO_BUFFER,
};
use lemnos_contract_camera_receiver::CameraReceiver;
use lemnos_contract_camera_sensor::{CameraSensor, Controls, EmbeddedData, FrameValues};
use lemnos_core::{Encode, Status, Writer};
use lemnos_driver_pisp::fe::FrontEnd;
use lemnos_driver_pisp::fe_job::STATS_BYTES;
use lemnos_driver_pisp::format::formats;
use lemnos_driver_pisp::stats::Statistics;
use lemnos_driver_pisp::uapi::{
    AGC_STATS_NUM_ZONES, BayerOrder as PispBayerOrder, BlaConfig, Branch, FeAgcStatsConfig,
    FeAwbStatsConfig, FeCdafStatsConfig, FeConfig, ImageFormatConfig, Wire, fe_enable,
};
use lemnos_linux_stream::LinuxStreams;

const WAIT: Duration = Duration::from_secs(10);
const OUTPUT_FRONT_END_0: u8 = 2;
const RG16: u32 = u32::from_le_bytes(*b"RG16");

/// Retries a contract call that met a driver tick (`TIMED_OUT`).
fn retry<T>(mut f: impl FnMut() -> Result<T, Status>) -> Result<T, Status> {
    let until = Instant::now() + WAIT;
    loop {
        match f() {
            Err(Status::TIMED_OUT) if Instant::now() < until => {}
            other => return other,
        }
    }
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

fn post_isp_job(stream: &mut FrameStream, job: &IspJob) {
    let mut encoded = [0u8; 128];
    let mut w = Writer::new(&mut encoded);
    job.encode(&mut w).expect("encode IspJob");
    let len = w.len();
    assert!(
        stream.post_job(&encoded[..len]).expect("post_job"),
        "job ring has room"
    );
}

fn build_fe_config(width: u16, height: u16, blc_on: bool, blc_level: u16) -> Vec<u8> {
    let mut fe = FrontEnd::new(width, height, PispBayerOrder::Rggb);
    fe.set_output_format(
        Branch::Zero,
        ImageFormatConfig {
            format: formats::BAYER16,
            ..Default::default()
        },
    );
    if blc_on {
        fe.set_blc(BlaConfig {
            black_level_r: blc_level,
            black_level_gr: blc_level,
            black_level_gb: blc_level,
            black_level_b: blc_level,
            ..Default::default()
        });
    }
    fe.set_awb_stats(FeAwbStatsConfig {
        r_hi: u16::MAX,
        g_hi: u16::MAX,
        b_hi: u16::MAX,
        ..Default::default()
    });
    fe.set_agc_stats(FeAgcStatsConfig {
        weights: [0x11; AGC_STATS_NUM_ZONES / 2],
        ..Default::default()
    });
    fe.set_cdaf_stats(FeCdafStatsConfig::default());
    let mut enables =
        fe_enable::output(0) | fe_enable::AWB_STATS | fe_enable::AGC_STATS | fe_enable::CDAF_STATS;
    if blc_on {
        enables |= fe_enable::BLC;
    }
    fe.enable(enables, true);
    let cfg = fe.prepare().expect("prepare FE config");
    let mut bytes = vec![0u8; FeConfig::SIZE];
    cfg.write_to(&mut bytes).expect("serialize FE config");
    bytes
}

struct FeRunner {
    _sim: Sim,
    sensor: lemnos_core::Bound<dyn CameraSensor, lemnos_client::RemoteCaller>,
    width: u16,
    height: u16,
    layout: u32,
    cfg: FrameStream,
    stats: FrameStream,
    output0: FrameStream,
    next_id: u64,
}

impl FeRunner {
    fn start(scene: SynthScene) -> Self {
        let sim = Sim::builder()
            .pace(Pace::Demand)
            .memory(Memory::Memfd)
            .synth(SynthSensor::default().scene(scene))
            .pisp()
            .start()
            .expect("start sim with PiSP");
        let client = Client::connect(sim.socket(), "s2-fe-test").expect("connect");
        client.set_timeout(Duration::from_secs(30));
        let fe_idx = device_index(&client, "cam0-fe");

        let mut sensor = client
            .open::<dyn CameraSensor>("cam0-sensor")
            .expect("open cam0-sensor");
        let mut fe = client
            .open::<dyn CameraIsp>("cam0-fe")
            .expect("open cam0-fe");

        retry(|| sensor.select_mode(0)).expect("select_mode(0)");
        let mode = retry(|| sensor.mode(0)).expect("mode(0)");
        let width = mode.link.width as u16;
        let height = mode.link.height as u16;

        retry(|| {
            fe.set_input(IspInput {
                width: mode.link.width,
                height: mode.link.height,
                bayer: IspBayerOrder::Rggb,
                bit_depth: 10,
            })
        })
        .expect("fe set_input");
        retry(|| {
            fe.set_output(
                OUTPUT_FRONT_END_0,
                IspOutput {
                    width: mode.link.width,
                    height: mode.link.height,
                    fourcc: RG16,
                    pad_bytes: 0,
                },
            )
        })
        .expect("fe set_output");
        let cfg_layout = retry(|| fe.config_layout(0)).expect("fe config_layout(0)");

        let platform = Arc::new(LinuxStreams);
        let cfg = client
            .open_stream_writable(fe_idx, "config", platform.clone())
            .expect("open config stream");
        let stats = client
            .open_stream(fe_idx, "statistics", platform.clone())
            .expect("open statistics stream");
        let output0 = client
            .open_stream(fe_idx, "output0", platform)
            .expect("open output0 stream");

        retry(|| fe.start()).expect("fe start");
        retry(|| sensor.start()).expect("sensor start");

        Self {
            _sim: sim,
            sensor,
            width,
            height,
            layout: cfg_layout.layout,
            cfg,
            stats,
            output0,
            next_id: 1,
        }
    }

    fn run_frame(&mut self, blc_on: bool, blc_level: u16) -> Statistics {
        let identity = self.next_id;
        self.next_id += 1;
        let slot = (identity % 4) as u32;
        let cfg_bytes = build_fe_config(self.width, self.height, blc_on, blc_level);
        self.cfg
            .write(slot, 0, &cfg_bytes)
            .expect("write FE config");
        let mut outputs = [NO_BUFFER; MAX_OUTPUTS];
        outputs[usize::from(OUTPUT_FRONT_END_0)] = slot;
        post_isp_job(
            &mut self.cfg,
            &IspJob {
                identity,
                layout: self.layout,
                config_buffer: slot,
                input_buffer: NO_BUFFER,
                outputs,
                input_lent: false,
                lent_buffer: 0,
                lent_source: 0,
            },
        );
        let out = self
            .output0
            .next_frame(WAIT)
            .expect("output0 next_frame")
            .expect("output0 frame arrived");
        assert_eq!(out.identity(), identity, "output0 identity matches job");
        self.output0.release(out).expect("release output0");

        let st = self
            .stats
            .next_frame(WAIT)
            .expect("statistics next_frame")
            .expect("statistics frame arrived");
        assert_eq!(st.identity(), identity, "statistics identity matches job");
        let raw_bytes = self.stats.bytes(&st);
        assert_eq!(raw_bytes.len(), STATS_BYTES, "statistics buffer length");
        let mut parsed = Statistics::default();
        parsed
            .parse_into(raw_bytes)
            .expect("parse PiSP RawStatistics");
        self.stats.release(st).expect("release statistics");
        parsed
    }
}

#[test]
fn pisp_fe_stats_follow_exposure_and_gain_and_honour_blc() {
    let mut fe = FeRunner::start(SynthScene::Flat(1.0));
    let blc = BLACK << 6;
    let total_quads = (u32::from(fe.width) / 2) * (u32::from(fe.height) / 2);

    // Set a known mid-range exposure (300 lines) and unity gain (1x = 16).
    retry(|| {
        fe.sensor.set_controls(Controls {
            exposure: Some(300 << 4),
            analogue_gain: Some(16),
            ..Controls::default()
        })
    })
    .expect("set baseline controls");

    let stats_blc = fe.run_frame(true, blc);
    let awb1 = stats_blc.awb_total();
    assert_eq!(awb1.counted, total_quads, "every quad counted into AWB");
    let (r1, g1, b1) = awb1.mean().expect("AWB mean present");
    assert!(g1 > 0.0, "G mean above zero after BLC: {g1}");

    // Default sensitivities are R:G:B = 0.9:1.0:0.8.
    let rg_ratio = r1 / g1;
    let bg_ratio = b1 / g1;
    assert!(
        (rg_ratio - 0.9).abs() < 0.02,
        "R/G ratio {rg_ratio:.4} expected ~0.9 (r={r1:.1}, g={g1:.1})"
    );
    assert!(
        (bg_ratio - 0.8).abs() < 0.02,
        "B/G ratio {bg_ratio:.4} expected ~0.8 (b={b1:.1}, g={g1:.1})"
    );

    // AGC histogram and row sums are populated and sane.
    assert_eq!(
        stats_blc.histogram_count(),
        u64::from(total_quads),
        "AGC histogram counts every quad"
    );
    let hist_mean1 = stats_blc.histogram_mean().expect("AGC histogram mean");
    assert!(
        hist_mean1 > 10.0 && hist_mean1 < 900.0,
        "baseline AGC histogram mean sane: {hist_mean1}"
    );
    assert!(
        stats_blc.raw.agc.row_sums.iter().any(|&s| s > 0),
        "AGC row sums populated"
    );

    // Without BLC, AWB means are higher by the black level (64 << 6 = 4096).
    let stats_no_blc = fe.run_frame(false, 0);
    let (r_no, g_no, b_no) = stats_no_blc.awb_total().mean().expect("no-BLC AWB mean");
    assert!(
        ((g_no - g1) - f64::from(blc)).abs() <= 1.0,
        "BLC subtracts {blc}: g_no={g_no}, g1={g1}"
    );
    assert!(
        ((r_no - r1) - f64::from(blc)).abs() <= 1.0 && ((b_no - b1) - f64::from(blc)).abs() <= 1.0,
        "BLC subtracts {blc} across all channels"
    );

    // Double exposure via `post_values` (delay 2 frames) and verify stats roughly double.
    retry(|| {
        fe.sensor.post_values(FrameValues {
            identity: 10,
            controls: Controls {
                exposure: Some(600 << 4),
                ..Controls::default()
            },
        })
    })
    .expect("post doubled exposure");
    // Advance past the 2-frame exposure delay: two frames before landing, then the landed frame.
    let _ = fe.run_frame(true, blc);
    let _ = fe.run_frame(true, blc);
    let stats_2x_exp = fe.run_frame(true, blc);
    let (r2, g2, b2) = stats_2x_exp.awb_total().mean().expect("2x exp AWB mean");
    let hist_mean2 = stats_2x_exp
        .histogram_mean()
        .expect("2x exp AGC histogram mean");
    assert!(
        (g2 / g1 - 2.0).abs() < 0.05,
        "doubled exposure doubles G mean: g1={g1:.1}, g2={g2:.1}, ratio={:.3}",
        g2 / g1
    );
    assert!(
        (r2 / r1 - 2.0).abs() < 0.05 && (b2 / b1 - 2.0).abs() < 0.05,
        "doubled exposure doubles R and B means: r={:.3}, b={:.3}",
        r2 / r1,
        b2 / b1
    );
    assert!(
        (hist_mean2 / hist_mean1 - 2.0).abs() < 0.05,
        "doubled exposure doubles AGC histogram mean: {hist_mean1:.2} -> {hist_mean2:.2}"
    );

    // Double gain via `set_controls` (immediate on next frame) and verify stats double again.
    retry(|| {
        fe.sensor.set_controls(Controls {
            analogue_gain: Some(32),
            ..Controls::default()
        })
    })
    .expect("set 2x gain");
    let stats_4x = fe.run_frame(true, blc);
    let (_, g4, _) = stats_4x.awb_total().mean().expect("4x AWB mean");
    let hist_mean4 = stats_4x.histogram_mean().expect("4x AGC histogram mean");
    assert!(
        (g4 / g2 - 2.0).abs() < 0.05,
        "doubled gain doubles G mean again: g2={g2:.1}, g4={g4:.1}, ratio={:.3}",
        g4 / g2
    );
    assert!(
        (hist_mean4 / hist_mean2 - 2.0).abs() < 0.05,
        "doubled gain doubles AGC histogram mean again: {hist_mean2:.2} -> {hist_mean4:.2}"
    );

    // Flat scene has zero horizontal contrast -> CDAF foms are all zero.
    assert!(
        stats_blc.raw.cdaf.foms.iter().all(|&v| v == 0),
        "flat scene has zero CDAF contrast"
    );

    drop(fe);

    // Pattern scene (horizontal ramp + bands) produces non-zero CDAF focus figures of merit.
    let mut pat = FeRunner::start(SynthScene::Pattern);
    let pat_stats = pat.run_frame(true, blc);
    let cdaf_sum: u64 = pat_stats.raw.cdaf.foms.iter().sum();
    assert!(
        cdaf_sum > 0,
        "pattern scene produces positive CDAF focus statistics"
    );
    assert!(
        pat_stats.raw.cdaf.foms.iter().all(|&v| v > 0),
        "every 8x8 CDAF zone sees horizontal ramp contrast on pattern scene"
    );
}

fn next_lockstep(consumer: &mut Consumer) -> lemnos_camera_sim::SimFrame {
    let until = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < until, "no frame within {WAIT:?}");
        match consumer.next(WAIT).expect("consumer.next") {
            Event::Frame(frame) => return frame,
            Event::Idle | Event::Stalled { .. } | Event::Resumed => {}
            Event::Ended => panic!("the stream ended"),
        }
    }
}

#[test]
fn synth_sensor_embedded_registers_match_applied_control_schedule() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().embedded_registers())
        .start()
        .expect("start sim with embedded registers");

    let mut consumer = sim.consumer_of("cam0", 0).expect("consumer_of");
    let info = retry(|| consumer.sensor().unwrap().info()).expect("sensor info");
    assert_eq!(
        info.embedded_data,
        EmbeddedData::Registers,
        "sensor reports EmbeddedData::Registers"
    );

    let mut receiver = consumer
        .client()
        .open::<dyn CameraReceiver>("cam0-receiver")
        .expect("open cam0-receiver");
    let mut name_buf = [0u8; 32];
    let n = retry(|| receiver.embedded_stream(&mut name_buf)).expect("embedded_stream");
    assert_eq!(&name_buf[..n], b"embedded");
    let mut tiny = [0u8; 4];
    assert_eq!(
        retry(|| receiver.embedded_stream(&mut tiny)),
        Err(Status::BUFFER_TOO_SMALL)
    );

    let receiver_idx = device_index(consumer.client(), "cam0-receiver");
    let mut embedded = consumer
        .client()
        .open_stream(receiver_idx, "embedded", Arc::new(LinuxStreams))
        .expect("open embedded stream");

    retry(|| consumer.start()).expect("start consumer");

    // Advance through frames 0..=2 with default controls and check embedded pairing.
    for expected_seq in 0..=2u64 {
        let f = next_lockstep(&mut consumer);
        assert_eq!(f.id, expected_seq);
        let emb = embedded
            .next_frame(WAIT)
            .expect("embedded next_frame")
            .expect("embedded buffer arrived");
        assert_eq!(emb.sequence(), f.id, "embedded sequence matches frame");
        assert_eq!(
            emb.timestamp_ns(),
            f.timestamp_ns,
            "embedded timestamp matches frame"
        );
        let reg = decode_embedded(embedded.bytes(&emb)).expect("decode_embedded");
        let expected = sim.synth_frame("cam0", expected_seq).expect("synth_frame");
        assert_eq!(reg.sequence, expected_seq);
        assert_eq!(reg.exposure, expected.exposure);
        assert_eq!(reg.analogue_gain, expected.analogue_gain);
        assert_eq!(reg.frame_length, expected.frame_length);
        assert_eq!(reg.line_time_ps, LINE_TIME_PS);
        embedded.release(emb).expect("release embedded");
        consumer.release(f).expect("release frame");
    }

    let before = sim.synth_frame("cam0", 2).expect("frame 2 codes");
    let new_exp = 400 << 4;
    let new_gain = 48;
    let new_fl = 1200;

    // Post exposure + gain + frame_length while frame 2 is in progress.
    // Delays are [2, 1, 2]: gain lands on frame 3 (F + 1), exposure & frame_length on frame 4 (F + 2).
    let landing = retry(|| {
        consumer.sensor().unwrap().post_values_at(FrameValues {
            identity: 42,
            controls: Controls {
                exposure: Some(new_exp),
                analogue_gain: Some(new_gain),
                frame_length: Some(new_fl),
                ..Controls::default()
            },
        })
    })
    .expect("post_values_at");
    assert_eq!(landing.analogue_gain, Some(3));
    assert_eq!(landing.exposure, Some(4));
    assert_eq!(landing.frame_length, Some(4));

    for expected_seq in 3..=6u64 {
        let f = next_lockstep(&mut consumer);
        assert_eq!(f.id, expected_seq);
        let emb = embedded
            .next_frame(WAIT)
            .expect("embedded next_frame")
            .expect("embedded buffer arrived");
        assert_eq!(emb.sequence(), expected_seq);
        assert_eq!(emb.timestamp_ns(), f.timestamp_ns);
        let reg = decode_embedded(embedded.bytes(&emb)).expect("decode_embedded");
        assert_eq!(reg.sequence, expected_seq);
        assert_eq!(reg.line_time_ps, LINE_TIME_PS);
        if expected_seq == 3 {
            assert_eq!(
                reg.exposure, before.exposure,
                "exposure not yet landed on F+1"
            );
            assert_eq!(reg.analogue_gain, new_gain, "gain landed on F+1");
            assert_eq!(
                reg.frame_length, before.frame_length,
                "frame_length not yet landed on F+1"
            );
        } else {
            assert_eq!(reg.exposure, new_exp, "exposure landed on F+2");
            assert_eq!(reg.analogue_gain, new_gain, "gain held on F+2+");
            assert_eq!(reg.frame_length, new_fl, "frame_length landed on F+2");
        }
        embedded.release(emb).expect("release embedded");
        consumer.release(f).expect("release frame");
    }

    drop(embedded);
    drop(receiver);
    drop(consumer);
    drop(sim);

    // Also verify abandoned frames with `starts(4)` never publish an embedded buffer.
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().starts(4).embedded_registers())
        .start()
        .expect("start sim with starts(4) + embedded_registers");
    let mut consumer = sim.consumer_of("cam0", 0).expect("consumer_of");
    let receiver_idx = device_index(consumer.client(), "cam0-receiver");
    let mut embedded = consumer
        .client()
        .open_stream(receiver_idx, "embedded", Arc::new(LinuxStreams))
        .expect("open embedded stream");
    retry(|| consumer.start()).expect("start consumer");

    let mut delivered = Vec::new();
    let mut abandoned = Vec::new();
    let mut emb_by_seq = BTreeMap::new();
    let until = Instant::now() + WAIT;
    while delivered.len() < 9 || abandoned.len() < 2 {
        assert!(
            Instant::now() < until,
            "delivered {delivered:?}, abandoned {abandoned:?}"
        );
        if let Ok(Some(emb)) = embedded.next_frame(Duration::from_millis(1)) {
            let reg = decode_embedded(embedded.bytes(&emb)).expect("decode_embedded");
            assert_eq!(reg.sequence, emb.sequence());
            emb_by_seq.insert(emb.sequence(), reg);
            embedded.release(emb).expect("release embedded");
        }
        match consumer
            .next_or_start(Duration::from_millis(20))
            .expect("next_or_start")
        {
            StartOrFrame::Started(start) if start.state == StartState::Abandoned => {
                abandoned.push(start.sequence);
            }
            StartOrFrame::Frame { sequence, .. } => {
                delivered.push(sequence);
            }
            StartOrFrame::Started(_) | StartOrFrame::Nothing => {}
        }
    }
    // Drain any embedded buffer published alongside the last delivered frame.
    let drain_until = Instant::now() + Duration::from_millis(500);
    while delivered.iter().any(|seq| !emb_by_seq.contains_key(seq)) && Instant::now() < drain_until
    {
        if let Ok(Some(emb)) = embedded.next_frame(Duration::from_millis(10)) {
            let reg = decode_embedded(embedded.bytes(&emb)).expect("decode_embedded");
            emb_by_seq.insert(emb.sequence(), reg);
            embedded.release(emb).expect("release embedded");
        }
    }
    for seq in &abandoned {
        assert!(
            !emb_by_seq.contains_key(seq),
            "abandoned frame {seq} must never publish an embedded buffer"
        );
    }
    assert!(
        emb_by_seq.keys().all(|seq| seq % 4 != 3),
        "no embedded sequence is an abandoned frame: {:?}",
        emb_by_seq.keys().collect::<Vec<_>>()
    );
    assert!(
        !emb_by_seq.is_empty(),
        "delivered frames published embedded buffers"
    );
}

#[test]
fn synth_sensor_without_embedded_registers_keeps_none_and_empty_stream() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start default synth sim");
    let mut consumer = sim.consumer_of("cam0", 0).expect("consumer_of");

    let info = retry(|| consumer.sensor().unwrap().info()).expect("sensor info");
    assert_eq!(
        info.embedded_data,
        EmbeddedData::None,
        "default synth sensor reports EmbeddedData::None"
    );

    let mut receiver = consumer
        .client()
        .open::<dyn CameraReceiver>("cam0-receiver")
        .expect("open cam0-receiver");
    let mut name_buf = [0u8; 32];
    let n = retry(|| receiver.embedded_stream(&mut name_buf)).expect("embedded_stream");
    assert_eq!(
        n, 0,
        "default synth receiver has empty embedded stream name"
    );

    // Wire codec sanity checks.
    let reg = EmbeddedRegisters {
        sequence: 7,
        exposure: 400 << 4,
        analogue_gain: 32,
        frame_length: 1200,
        line_time_ps: LINE_TIME_PS,
    };
    let mut short = [0u8; EMBEDDED_BYTES - 1];
    assert_eq!(encode_embedded(&reg, &mut short), None);
    let mut buf = [0u8; EMBEDDED_BYTES];
    assert_eq!(encode_embedded(&reg, &mut buf), Some(EMBEDDED_BYTES));
    assert_eq!(&buf[0..4], &EMBEDDED_MAGIC);
    assert_eq!(
        u32::from_le_bytes(buf[4..8].try_into().unwrap()),
        EMBEDDED_VERSION
    );
    assert_eq!(decode_embedded(&buf), Some(reg));
    assert_eq!(decode_embedded(&buf[..EMBEDDED_BYTES - 1]), None);

    let mut bad_magic = buf;
    bad_magic[0] = b'X';
    assert_eq!(decode_embedded(&bad_magic), None);

    let mut bad_ver = buf;
    bad_ver[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(decode_embedded(&bad_ver), None);
}
