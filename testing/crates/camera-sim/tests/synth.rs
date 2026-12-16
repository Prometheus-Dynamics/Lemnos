//! The synthetic sensor (`lemnos_camera_sim::synth`): modes, delays and colour response as data, a
//! `camera.sensor/1` driver over them, and frames the receiver renders from the codes in force on
//! each frame. Each test starts its own instance.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::{
    BLACK, Codes, EXPOSURE_MARGIN, FRAME_LENGTH_MAX, FULL_SCALE, GAIN_MAX, GAIN_UNITY, SynthMode,
    SynthScene, SynthSensor,
};
use lemnos_camera_sim::{Consumer, Event, Memory, Pace, Sim, SimFrame};
use lemnos_contract_camera_sensor::{
    CLAMP_ANALOGUE_GAIN, CLAMP_EXPOSURE, CLAMP_FRAME_LENGTH, CameraSensor, Controls, FrameValues,
    MAX_HELD_POSTS,
};
use lemnos_core::Status;

const WAIT: Duration = Duration::from_secs(10);
/// Mode 0 of the default table: 320 x 40, line time 9.1 µs.
const W: usize = 320;
const H: usize = 40;
const LINE_PS: f64 = 9_100_000.0;

/// Asks again while a call meets a tick (`TIMED_OUT`).
fn retry<T>(mut f: impl FnMut() -> Result<T, Status>) -> Result<T, Status> {
    let until = Instant::now() + WAIT;
    loop {
        match f() {
            Err(Status::TIMED_OUT) if Instant::now() < until => {}
            other => return other,
        }
    }
}

fn lockstep(sensor: SynthSensor) -> Sim {
    Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(sensor)
        .start()
        .unwrap()
}

fn started(sim: &Sim, mode: u16) -> Consumer {
    let mut consumer = sim.consumer_of("cam0", mode).unwrap();
    retry(|| consumer.start()).unwrap();
    consumer
}

fn next(consumer: &mut Consumer) -> SimFrame {
    let until = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < until, "no frame within {WAIT:?}");
        match consumer.next(WAIT).unwrap() {
            Event::Frame(frame) => return frame,
            Event::Idle => {}
            Event::Stalled { .. } | Event::Resumed => {}
            Event::Ended => panic!("the stream ended"),
        }
    }
}

/// Takes frames until frame `id` and returns its codes (the frames before it are given back).
fn frame_codes(consumer: &mut Consumer, id: u64, width: usize, height: usize) -> Vec<u16> {
    loop {
        let frame = next(consumer);
        let got = frame.id;
        let codes = (got == id).then(|| unpack(consumer.bytes(&frame), width, height));
        consumer.release(frame).unwrap();
        if let Some(codes) = codes {
            return codes;
        }
        assert!(got < id, "frame {id} was passed (at {got})");
    }
}

/// The 10-bit codes of a packed RAW10 frame `width` x `height`, its stride the receiver's.
fn unpack(bytes: &[u8], width: usize, height: usize) -> Vec<u16> {
    let stride = (width * 10 / 8).next_multiple_of(16);
    let mut out = Vec::with_capacity(width * height);
    for y in 0..height {
        let row = &bytes[y * stride..y * stride + width * 10 / 8];
        for group in row.as_chunks::<5>().0 {
            for i in 0..4 {
                out.push(u16::from(group[i]) << 2 | (u16::from(group[4] >> (2 * i)) & 3));
            }
        }
    }
    out
}

/// The rendering law, as `synth` documents it.
fn law(light: f64, sensitivity: f64, exposure_code: u32, gain_code: u32, line_ps: f64) -> u16 {
    let exposure_us = f64::from(exposure_code) / 16.0 * line_ps / 1e6;
    let gain = f64::from(gain_code) / f64::from(GAIN_UNITY);
    let v = f64::from(BLACK)
        + light
            * sensitivity
            * 0.5
            * (exposure_us / 10_000.0)
            * gain
            * f64::from(FULL_SCALE - BLACK);
    v.round().clamp(0.0, f64::from(FULL_SCALE)) as u16
}

/// The mean of one colour's samples (0 R, 1 G, 2 B) of an RGGB frame.
fn colour_mean(codes: &[u16], width: usize, colour: usize) -> f64 {
    let picked: Vec<f64> = codes
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            let (x, y) = (i % width, i / width);
            let c = match (y % 2, x % 2) {
                (0, 0) => 0,
                (1, 1) => 2,
                _ => 1,
            };
            c == colour
        })
        .map(|(_, v)| f64::from(*v))
        .collect();
    picked.iter().sum::<f64>() / picked.len() as f64
}

fn post(consumer: &mut Consumer, controls: Controls) {
    let sensor = consumer.sensor().unwrap();
    retry(|| {
        sensor.post_values_at(FrameValues {
            identity: 0,
            controls,
        })
    })
    .unwrap();
}

#[test]
fn the_modes_are_data_and_the_default_table_is_the_consumers() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    let sensor = consumer.sensor().unwrap();
    let info = retry(|| sensor.info()).unwrap();
    assert_eq!(info.modes, 4);
    assert_eq!(info.test_patterns, 3);
    let modes: Vec<_> = (0..4).map(|i| retry(|| sensor.mode(i)).unwrap()).collect();
    let sizes: Vec<_> = modes
        .iter()
        .map(|m| (m.link.width, m.link.height))
        .collect();
    assert_eq!(sizes, [(320, 40), (640, 40), (320, 40), (320, 40)]);
    // The minimum frame is the whole line count nearest each top rate.
    assert_eq!(modes[0].frame_length_min, 916, "8.333 ms of 9.1 µs lines");
    assert_eq!(modes[1].frame_length_min, 1832);
    assert_eq!(modes[2].frame_length_min, 458);
    assert_eq!(
        modes[3].frame_length_min, 1000,
        "the fast mode: 1000 lines of 3.849307 µs"
    );
    assert_eq!(modes[3].line_time_ps, 3_849_307);
    assert_eq!(modes[3].max_fps_milli, 259_787);
    for m in &modes {
        assert_eq!(m.frame_length_max, FRAME_LENGTH_MAX);
        assert_eq!(m.exposure_min, 16);
        assert_eq!(m.exposure_margin, EXPOSURE_MARGIN);
        assert_eq!(m.exposure_fraction_bits, 4);
        assert_eq!(
            (
                m.analogue_gain.min,
                m.analogue_gain.max,
                m.analogue_gain.unity,
                m.analogue_gain.step
            ),
            (16, 255, 16, 1)
        );
        assert_eq!(m.digital_gain.max, 0, "no digital gain");
        assert_eq!(
            (m.exposure_delay, m.gain_delay, m.frame_length_delay),
            (2, 1, 2)
        );
        assert_eq!(
            (m.link.bit_depth, m.link.data_type, m.link.lanes),
            (10, 0x2b, 2)
        );
        assert_eq!(m.black_level, BLACK);
        assert_eq!(m.drop_frames, 2);
    }
    assert_eq!(retry(|| sensor.mode(4)), Err(Status::NOT_FOUND));
    drop(consumer);

    // A table of the test's own.
    let custom = SynthSensor::default()
        .modes(vec![SynthMode {
            width: 64,
            height: 8,
            line_time_ps: 10_000_000,
            max_fps_milli: 1_000_000,
        }])
        .unwrap()
        .delays([3, 3, 3])
        .unwrap();
    let sim = lockstep(custom);
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    let sensor = consumer.sensor().unwrap();
    let mode = retry(|| sensor.mode(0)).unwrap();
    assert_eq!((mode.link.width, mode.link.height), (64, 8));
    assert_eq!(mode.frame_length_min, 100);
    assert_eq!(mode.exposure_delay, 3);
    assert_eq!(retry(|| sensor.mode(1)), Err(Status::NOT_FOUND));
}

#[test]
fn a_delay_of_zero_and_a_mode_that_cannot_pack_are_refused() {
    assert!(SynthSensor::default().delays([2, 0, 2]).is_err());
    assert!(
        SynthSensor::default()
            .modes(vec![SynthMode::new(322, 40, 60_000)])
            .is_err()
    );
    assert!(SynthSensor::default().modes(Vec::new()).is_err());
}

#[test]
fn the_period_is_the_frame_length_times_the_line_time_and_a_rate_above_the_ceiling_clamps() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    assert_eq!(sim.period_ns(), 916 * 9_100, "mode 0 at its shortest frame");
    // A frame shorter than the mode's minimum (a rate above its ceiling) is applied at the minimum.
    retry(|| consumer.set_frame_length(100)).unwrap();
    let sensor = consumer.sensor().unwrap();
    let in_force = retry(|| sensor.in_force()).unwrap();
    assert_eq!(in_force.frame_length, Some(916));
    assert_ne!(in_force.clamped & CLAMP_FRAME_LENGTH, 0);
    retry(|| consumer.set_frame_length(2000)).unwrap();
    assert_eq!(sim.period_ns(), 2000 * 9_100);
    retry(|| consumer.set_frame_length(60_000)).unwrap();
    let sensor = consumer.sensor().unwrap();
    assert_eq!(
        retry(|| sensor.in_force()).unwrap().frame_length,
        Some(FRAME_LENGTH_MAX)
    );
    // Exposure past the frame and gain past the range clamp too, with their bits.
    let sensor = consumer.sensor().unwrap();
    retry(|| {
        sensor.set_controls(Controls {
            frame_length: Some(1000),
            exposure: Some(u32::MAX >> 4),
            analogue_gain: Some(1000),
            ..Controls::default()
        })
    })
    .unwrap();
    let in_force = retry(|| sensor.in_force()).unwrap();
    assert_eq!(in_force.exposure_lines, Some(1000 - EXPOSURE_MARGIN));
    assert_eq!(in_force.analogue_gain, Some(GAIN_MAX));
    assert_eq!(in_force.clamped, CLAMP_EXPOSURE | CLAMP_ANALOGUE_GAIN);
    let refused = retry(|| {
        sensor.set_controls(Controls {
            digital_gain: Some(16),
            ..Controls::default()
        })
    });
    assert_eq!(refused, Err(Status::INVALID_ARGUMENT), "no digital gain");
}

#[test]
fn each_control_shows_on_the_frame_its_delay_gives_and_reads_back_by_frame() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = started(&sim, 0);
    // A few frames in, as a consumer past the dropped ones would be.
    for _ in 0..3 {
        let f = next(&mut consumer);
        consumer.release(f).unwrap();
    }
    let before = sim.synth_frame("cam0", 2).unwrap();
    let writes = sim.synth_writes("cam0").unwrap();
    let sensor = consumer.sensor().unwrap();
    let landing = retry(|| {
        sensor.post_values_at(FrameValues {
            identity: 7,
            controls: Controls {
                exposure: Some(400 << 4),
                analogue_gain: Some(48),
                frame_length: Some(1200),
                ..Controls::default()
            },
        })
    })
    .unwrap();
    // Launched in frame 2 (the one in progress): exposure and frame length show on 4, gain on 3.
    assert_eq!(landing.exposure, Some(4));
    assert_eq!(landing.analogue_gain, Some(3));
    assert_eq!(landing.frame_length, Some(4));
    assert_eq!(landing.latest, 4);
    assert_eq!(
        sim.synth_written("cam0").unwrap(),
        [Some(400 << 4), Some(48), Some(1200)]
    );
    assert_eq!(sim.synth_writes("cam0").unwrap(), writes + 1);
    for _ in 3..=5 {
        let f = next(&mut consumer);
        consumer.release(f).unwrap();
    }
    let at = |k| sim.synth_frame("cam0", k).unwrap();
    assert_eq!(
        at(3),
        Codes {
            analogue_gain: 48,
            ..before
        }
    );
    assert_eq!(
        at(4),
        Codes {
            exposure: 400 << 4,
            analogue_gain: 48,
            frame_length: 1200
        }
    );
    assert_eq!(at(5), at(4));
    // The period of the frames after the landing is the new frame length's.
    assert_eq!(sim.period_ns(), 1200 * 9_100);
    let sensor = consumer.sensor().unwrap();
    let applied = retry(|| sensor.applied_landing()).unwrap().unwrap();
    assert_eq!(applied.values.identity, 7);
    assert_eq!(applied.landing, landing);
}

#[test]
fn a_post_for_a_frame_is_held_and_lands_on_exactly_that_frame() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    let values = FrameValues {
        identity: 1,
        controls: Controls {
            exposure: Some(300 << 4),
            ..Controls::default()
        },
    };
    let sensor = consumer.sensor().unwrap();
    assert_eq!(
        retry(|| sensor.post_values_for(8, values)),
        Err(Status::INVALID_ARGUMENT),
        "not streaming"
    );
    retry(|| consumer.start()).unwrap();
    let sensor = consumer.sensor().unwrap();
    assert_eq!(
        retry(|| sensor.post_values_for(8, values)),
        Err(Status::BUSY),
        "no frame counted yet"
    );
    let f = next(&mut consumer);
    consumer.release(f).unwrap();
    let sensor = consumer.sensor().unwrap();
    let landing = retry(|| sensor.post_values_for(8, values)).unwrap();
    assert_eq!(landing.exposure, Some(8));
    // Mixed delays in one post are refused; a write frame that has passed is too late.
    let mixed = FrameValues {
        identity: 2,
        controls: Controls {
            exposure: Some(300 << 4),
            analogue_gain: Some(32),
            ..Controls::default()
        },
    };
    assert_eq!(
        retry(|| sensor.post_values_for(9, mixed)),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        retry(|| sensor.post_values_for(1, values)),
        Err(Status::INVALID_ARGUMENT)
    );
    // The table holds eight; one more is BUSY.
    for k in 0..MAX_HELD_POSTS as u64 - 1 {
        retry(|| sensor.post_values_for(20 + k, values)).unwrap();
    }
    assert_eq!(
        retry(|| sensor.post_values_for(40, values)),
        Err(Status::BUSY)
    );
    let old = sim.synth_frame("cam0", 0).unwrap().exposure;
    // The driver writes it itself in frame 6, on its own tick: give it the time each frame.
    for _ in 1..=9 {
        let f = next(&mut consumer);
        std::thread::sleep(Duration::from_millis(20));
        consumer.release(f).unwrap();
    }
    assert_eq!(sim.synth_frame("cam0", 7).unwrap().exposure, old);
    assert_eq!(sim.synth_frame("cam0", 8).unwrap().exposure, 300 << 4);
}

#[test]
fn brightness_follows_exposure_and_gain_by_the_law_and_clips_at_full_scale() {
    let sim = lockstep(SynthSensor::default().scene(SynthScene::Flat(0.5)));
    let mut consumer = started(&sim, 0);
    let f = next(&mut consumer);
    consumer.release(f).unwrap();
    post(
        &mut consumer,
        Controls {
            exposure: Some(500 << 4),
            analogue_gain: Some(16),
            ..Controls::default()
        },
    );
    // Launched in frame 0: on frame 2 both are in force.
    let codes = frame_codes(&mut consumer, 2, W, H);
    let g = law(0.5, 1.0, 500 << 4, 16, LINE_PS);
    assert_eq!(colour_mean(&codes, W, 1), f64::from(g));
    assert_eq!(
        colour_mean(&codes, W, 0),
        f64::from(law(0.5, 0.9, 500 << 4, 16, LINE_PS))
    );
    assert_eq!(
        colour_mean(&codes, W, 2),
        f64::from(law(0.5, 0.8, 500 << 4, 16, LINE_PS))
    );
    // Twice the gain: twice the signal above black.
    post(
        &mut consumer,
        Controls {
            analogue_gain: Some(32),
            ..Controls::default()
        },
    );
    let twice = frame_codes(&mut consumer, 4, W, H);
    let g2 = colour_mean(&twice, W, 1);
    assert!((g2 - f64::from(BLACK) - 2.0 * (f64::from(g) - f64::from(BLACK))).abs() <= 1.0);
    // Twice the exposure at that gain: twice again.
    post(
        &mut consumer,
        Controls {
            exposure: Some(1000 << 4),
            frame_length: Some(1100),
            ..Controls::default()
        },
    );
    let four = frame_codes(&mut consumer, 7, W, H);
    let g4 = colour_mean(&four, W, 1);
    assert!((g4 - f64::from(BLACK) - 4.0 * (f64::from(g) - f64::from(BLACK))).abs() <= 2.0);
    // Everything at its most: full scale, no further.
    post(
        &mut consumer,
        Controls {
            exposure: Some(u32::MAX >> 4),
            analogue_gain: Some(GAIN_MAX),
            ..Controls::default()
        },
    );
    let clipped = frame_codes(&mut consumer, 10, W, H);
    assert!(clipped.iter().all(|&c| c == FULL_SCALE));
}

#[test]
fn the_pattern_is_a_ramp_across_with_bands_of_eight_rows_and_unequal_colours() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = started(&sim, 0);
    let codes = frame_codes(&mut consumer, 0, W, H);
    let c = sim.synth_frame("cam0", 0).unwrap();
    for (y, x) in [
        (0, 0),
        (0, 1),
        (1, 1),
        (8, 0),
        (9, 101),
        (17, 318),
        (39, 319),
    ] {
        let band = if (y / 8) % 2 == 0 { 1.0 } else { 0.6 };
        let light = (x as f64 + 0.5) / W as f64 * band;
        let sens = match (y % 2, x % 2) {
            (0, 0) => 0.9,
            (1, 1) => 0.8,
            _ => 1.0,
        };
        assert_eq!(
            codes[y * W + x],
            law(light, sens, c.exposure, c.analogue_gain, LINE_PS),
            "({x}, {y})"
        );
    }
}

#[test]
fn two_synthetic_cameras_on_one_board_are_their_own() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().scene(SynthScene::Flat(0.2)))
        .synth(SynthSensor::default().scene(SynthScene::Flat(0.8)))
        .start()
        .unwrap();
    let mut second = sim.consumer_of("cam1", 1).unwrap();
    retry(|| second.start()).unwrap();
    let f = next(&mut second);
    let codes = unpack(second.bytes(&f), 640, 40);
    second.release(f).unwrap();
    let c = sim.synth_frame("cam1", 0).unwrap();
    assert_eq!(c.frame_length, 1832, "cam1 runs mode 1");
    assert_eq!(
        colour_mean(&codes, 640, 1),
        f64::from(law(0.8, 1.0, c.exposure, 16, LINE_PS))
    );
    assert!(sim.synth_frame("cam0", 0).is_none(), "cam0 made nothing");
    assert_eq!(sim.synth_writes("cam0"), Some(0));
}

#[test]
fn a_real_paced_synthetic_camera_runs_on_its_period_in_dma_buf_or_memfd() {
    for memory in [Memory::DmaHeap, Memory::Memfd] {
        let sim = match Sim::builder()
            .pace(Pace::Real)
            .memory(memory)
            .synth(SynthSensor::default().scene(SynthScene::Flat(0.5)))
            .start()
        {
            Ok(sim) => sim,
            Err(e) if memory == Memory::DmaHeap => {
                assert_eq!(e, "this host has no usable dma-heap");
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        let mut consumer = sim.consumer_of("cam0", 2).unwrap();
        retry(|| consumer.start()).unwrap();
        let mut stamps = Vec::new();
        while stamps.len() < 6 {
            if let Event::Frame(f) = consumer.recv(WAIT).unwrap() {
                stamps.push(f.timestamp_ns);
                if memory == Memory::Memfd {
                    let codes = unpack(consumer.bytes(&f), W, H);
                    let c = sim.synth_frame("cam0", f.id).unwrap();
                    assert_eq!(
                        colour_mean(&codes, W, 1),
                        f64::from(law(0.5, 1.0, c.exposure, c.analogue_gain, LINE_PS))
                    );
                }
                consumer.release(f).unwrap();
            }
        }
        // Mode 2: 458 lines of 9.1 µs.
        for pair in stamps.windows(2) {
            assert_eq!(pair[1] - pair[0], 458 * 9_100, "{memory:?}: {stamps:?}");
        }
    }
}

#[test]
fn a_failed_synthetic_sensor_refuses_with_io_until_cleared_and_its_frames_go_on() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = started(&sim, 0);
    let f = next(&mut consumer);
    consumer.release(f).unwrap();
    sim.sensor_fault(lemnos_camera_sim::SensorFault::Failed("test"));
    let sensor = consumer.sensor().unwrap();
    assert_eq!(retry(|| sensor.set_test_pattern(1)), Err(Status::IO));
    sim.clear_sensor_fault();
    retry(|| sensor.set_test_pattern(1)).unwrap();
    let f = next(&mut consumer);
    assert_eq!(f.id, 1);
    consumer.release(f).unwrap();
}

/// With `vary_bytes`, frame `n` carries `height - (n mod 4)` lines: a reader that takes the
/// buffer's size, not the frame's bytes, is caught. Without it, every frame is the whole buffer.
#[test]
fn with_vary_bytes_each_frames_bytes_follow_its_sequence() {
    let size = W * H * 10 / 8;
    let stride = W * 10 / 8;
    for vary in [false, true] {
        let mut builder = Sim::builder()
            .pace(Pace::Lockstep)
            .memory(Memory::Memfd)
            .synth(SynthSensor::default());
        if vary {
            builder = builder.vary_bytes();
        }
        let sim = builder.start().unwrap();
        let mut consumer = started(&sim, 0);
        for n in 0..8u64 {
            let f = next(&mut consumer);
            assert_eq!(f.id, n);
            let lines = if vary {
                (n % lemnos_camera_sim::VARY_LINES) as usize
            } else {
                0
            };
            assert_eq!(
                consumer.bytes(&f).len(),
                size - lines * stride,
                "vary {vary} frame {n}"
            );
            consumer.release(f).unwrap();
        }
    }
}

/// Waits for the stream's stall report, releasing what frames come meanwhile; its start.
fn stalled(consumer: &mut Consumer, within: Duration) -> u64 {
    let until = Instant::now() + within;
    loop {
        match consumer.recv(Duration::from_millis(20)).unwrap() {
            Event::Stalled { since_ns } => return since_ns,
            Event::Frame(f) => consumer.release(f).unwrap(),
            Event::Ended => panic!("the stream ended"),
            Event::Idle | Event::Resumed => {}
        }
        assert!(
            Instant::now() < until,
            "the stream was never reported stalled"
        );
    }
}

/// Waits for the resume report, then takes the next frame (in lock-step a frame is made only for
/// a `next`, so none comes while this waits); returns it.
fn resumed(consumer: &mut Consumer) -> SimFrame {
    let until = Instant::now() + WAIT;
    loop {
        match consumer.recv(Duration::from_millis(20)).unwrap() {
            Event::Resumed => return next(consumer),
            Event::Frame(f) => consumer.release(f).unwrap(),
            Event::Ended => panic!("the stream ended"),
            Event::Idle | Event::Stalled { .. } => {}
        }
        assert!(
            Instant::now() < until,
            "the stream was never reported resumed"
        );
    }
}

/// A fault that comes while the camera streams, with no call to the sensor: the host reads the
/// sensor's health at its watch tick, as on a board, and reports the stream stalled from then; the
/// fault cleared, the stream resumes.
#[test]
fn a_synthetic_sensor_that_fails_while_streaming_is_reported_stalled_then_resumed() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = started(&sim, 0);
    let f = next(&mut consumer);
    consumer.release(f).unwrap();
    sim.sensor_fault(lemnos_camera_sim::SensorFault::Failed("test"));
    // Within a few watches, however loaded the machine.
    let since = stalled(&mut consumer, Duration::from_secs(5));
    assert_ne!(since, 0, "the stall says when it began");
    sim.clear_sensor_fault();
    let f = resumed(&mut consumer);
    consumer.release(f).unwrap();
}

/// A gone sensor stays gone until its fault is cleared: the stream is reported stalled, the host's
/// binds of the sensor find no device meanwhile, and once cleared a bind finds it and the stream
/// resumes.
#[test]
fn a_gone_synthetic_sensor_stays_gone_until_cleared_and_is_bound_again_after() {
    let sim = lockstep(SynthSensor::default());
    let mut consumer = started(&sim, 0);
    let f = next(&mut consumer);
    consumer.release(f).unwrap();
    sim.sensor_fault(lemnos_camera_sim::SensorFault::Gone("test"));
    let since = stalled(&mut consumer, Duration::from_secs(5));
    assert_ne!(since, 0);
    // Still gone a good while later: nothing answers as the sensor.
    std::thread::sleep(Duration::from_millis(300));
    let sensor = consumer.sensor().unwrap();
    assert!(
        retry(|| sensor.set_test_pattern(1)).is_err(),
        "a gone sensor answers nothing until it is cleared"
    );
    sim.clear_sensor_fault();
    let f = resumed(&mut consumer);
    consumer.release(f).unwrap();
}
