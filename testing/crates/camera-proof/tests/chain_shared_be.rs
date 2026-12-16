//! Two cameras' jobs through one back end: two synthetic cameras, each through its own front end,
//! and one back end whose lend reads both (`lent_source` 0 and 1, in board order). One consumer
//! posts both cameras' back-end jobs on the one config stream, as a consumer of a shared back end
//! does. A camera paused leaves the other's jobs at its full rate, and a source past the last is
//! ended `bad-config` with nothing lent.
//!
//! A lent input is a dma-buf, so this runs on the host's dma-heap. A host without one is told
//! apart by the builder's refusal, never run on another kind of buffer.

use std::time::{Duration, Instant};

use lemnos_camera_proof::setup::{Back, Front, Tuning, post_back_from, post_front};
use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim, SimBuffers};
use lemnos_client::{Client, HeldFrame, JobReason, Next};
use lemnos_contract_camera_isp::CameraIsp;
use lemnos_contract_sim_camera::SimCamera;

/// Frames each camera runs in each phase.
const FRAMES: u64 = 24;
/// The sensor's frame length: 60 fps at the synthetic sensor's line time.
const FRAME_LENGTH: u32 = 1832;
/// How long a frame or a job's end is waited for. Only liveness: the rate is judged by the frames'
/// own timestamps.
const WAIT: Duration = Duration::from_secs(10);

/// One camera as the consumer drives it: its front end, the jobs posted on it, and what its back-end
/// frames showed.
struct Camera {
    front: Front,
    /// The source the back end's lend reads this camera's front end as.
    source: u8,
    posted: u64,
    /// Back-end frames' sequence numbers and timestamps, in order.
    seen: Vec<(u64, u64)>,
}

impl Camera {
    fn slots(&self) -> u64 {
        u64::from(self.front.streams.out.layout().buffers)
    }

    /// Posts front-end jobs until `ahead` are queued past the frames taken.
    fn fill(&mut self, taken: u64, ahead: u64) {
        while self.posted < taken + ahead {
            let buffer = (self.posted % self.slots()) as u32;
            // Each camera's identities are its own: a lend matches the job's identity to its frame's.
            let identity = (u64::from(self.source) << 32) | (self.posted + 1);
            post_front(&mut self.front.streams.cfg, identity, buffer).unwrap();
            self.posted += 1;
        }
    }

    /// The next front-end frame, its statistics given back.
    fn next(&mut self) -> HeldFrame {
        let frame = self
            .front
            .streams
            .out
            .next_frame(WAIT)
            .unwrap()
            .unwrap_or_else(|| panic!("{}: no front-end frame", self.front.front_name));
        if let Some(stats) = self.front.streams.stats.next_frame(WAIT).unwrap() {
            self.front.streams.stats.release(stats).unwrap();
        }
        frame
    }
}

/// One back-end job for `camera`'s frame, lent from its source: waits for the output and checks
/// it is that job's. The front-end frame is given back once the output has come.
fn through_back_end(back: &mut Back, camera: &mut Camera, frame: HeldFrame, job: u64) {
    let slots = u64::from(back.streams.cfg.layout().buffers);
    let outputs = u64::from(back.streams.out.layout().buffers);
    let identity = frame.identity();
    assert_eq!(
        identity >> 32,
        u64::from(camera.source),
        "the frame is this camera's"
    );
    post_back_from(
        &mut back.streams.cfg,
        identity,
        (job % slots) as u32,
        camera.source,
        frame.buffer(),
        (job % outputs) as u32,
    )
    .unwrap();
    let out = match back.streams.out.next_or_end(WAIT).unwrap() {
        Next::Frame(out) => out,
        Next::JobEnded {
            identity: got,
            reason,
        } => {
            panic!("back-end job {got:#x} ended {reason:?}, waiting for {identity:#x}")
        }
        other => panic!(
            "no back-end frame for job {identity:#x}: {:?}; counters {:?}",
            core::mem::discriminant(&other),
            back.be.counters()
        ),
    };
    assert_eq!(
        out.identity(),
        identity,
        "the back end's frame is its job's"
    );
    camera.seen.push((frame.sequence(), frame.timestamp_ns()));
    back.streams.out.release(out).unwrap();
    camera.front.streams.out.release(frame).unwrap();
}

/// Every step between `camera`'s frames from `from` on is one frame period (within 10 %), and no
/// sequence is skipped: the camera ran at its full rate.
fn full_rate(camera: &Camera, from: usize, period_ns: u64, phase: &str) {
    let name = &camera.front.front_name;
    let seen = &camera.seen[from..];
    assert!(seen.len() >= 2, "{name} {phase}: {} frames", seen.len());
    for w in seen.windows(2) {
        let ((s0, t0), (s1, t1)) = (w[0], w[1]);
        assert_eq!(s1, s0 + 1, "{name} {phase}: frame {s0} then {s1}");
        let step = t1.saturating_sub(t0);
        assert!(
            step.abs_diff(period_ns) * 10 <= period_ns,
            "{name} {phase}: frame {s1} came {step} ns after {s0}, the period is {period_ns} ns"
        );
    }
}

fn wait_running(client: &Client, names: &[&str]) -> Vec<lemnos_client::DeviceEntry> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let list = client.list().unwrap();
        let running = names
            .iter()
            .all(|name| list.iter().any(|d| d.name == *name && d.reason.is_empty()));
        if running {
            return list;
        }
        assert!(Instant::now() < until, "not running: {list:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn two_cameras_share_one_back_end_and_a_paused_one_leaves_the_other_at_full_rate() {
    let sim = match Sim::builder()
        .pace(Pace::Demand)
        .memory(Memory::DmaHeap)
        .pisp()
        .shared_back_end()
        .synth(SynthSensor::default())
        .synth(SynthSensor::default())
        .start()
    {
        Ok(sim) => sim,
        Err(why) => {
            // Only a host with no dma-heap is let off, and the builder must say that is why.
            assert!(
                SimBuffers::dma_heap().is_none(),
                "the host has a heap: {why}"
            );
            assert!(why.contains("dma-heap"), "{why}");
            return;
        }
    };
    let client = Client::connect(sim.socket(), "shared-be").unwrap();
    client.set_timeout(Duration::from_secs(30));
    let list = wait_running(
        &client,
        &[
            "cam0-isp",
            "cam0-fe",
            "cam1-fe",
            "cam0-sensor",
            "cam1-sensor",
        ],
    );
    let tuning = Tuning {
        frame_length: Some(FRAME_LENGTH),
        pattern: None,
    };
    let front = |n: u8| Camera {
        front: Front::open(
            &client,
            &list,
            [
                &format!("cam{n}-sensor"),
                &format!("cam{n}-receiver"),
                &format!("cam{n}-fe"),
            ],
            tuning,
        )
        .unwrap(),
        source: n,
        posted: 0,
        seen: Vec::new(),
    };
    let mut cams = [front(0), front(1)];
    let mut back = Back::open(&client, &list, "cam0-isp", &cams[0].front).unwrap();
    let period_ns = u64::from(FRAME_LENGTH) * u64::from(cams[0].front.mode.line_time_ps) / 1000;

    // The back end reads both front ends, in board order.
    let info = back.be.info().unwrap();
    assert!(info.input_lend);
    assert_eq!(info.lent_sources, 2);

    back.be.start().unwrap();
    for cam in &mut cams {
        cam.front.start().unwrap();
    }

    // Phase 1: both cameras, the consumer alternating their back-end jobs.
    let mut job = 0u64;
    let mut taken = [0u64; 2];
    for _ in 0..FRAMES {
        for (n, cam) in cams.iter_mut().enumerate() {
            let ahead = cam.slots() - 1;
            cam.fill(taken[n], ahead);
            let frame = cam.next();
            taken[n] += 1;
            through_back_end(&mut back, cam, frame, job);
            job += 1;
        }
    }
    // The first frame of each runs from its start: the rate is judged from the second.
    for cam in &cams {
        full_rate(cam, 1, period_ns, "with both running");
    }
    let counters = back.be.counters().unwrap();
    assert_eq!(counters.lent_by_source, [FRAMES, FRAMES, 0, 0]);

    // A source past the last: the job ends `bad-config`, and nothing is lent.
    {
        let cam = &mut cams[0];
        cam.fill(taken[0], 1);
        let frame = cam.next();
        taken[0] += 1;
        let identity = frame.identity();
        post_back_from(&mut back.streams.cfg, identity, 0, 2, frame.buffer(), 0).unwrap();
        let reason = match back.streams.out.next_or_end(WAIT).unwrap() {
            Next::JobEnded {
                identity: got,
                reason,
            } if got == identity => reason,
            Next::Frame(out) => panic!(
                "a frame for a job past the last source: {:#x}",
                out.identity()
            ),
            _ => panic!("the job past the last source never ended"),
        };
        assert_eq!(reason, JobReason::BadConfig);
        assert_eq!(
            back.be.counters().unwrap().lent_by_source,
            [FRAMES, FRAMES, 0, 0]
        );
        cam.front.streams.out.release(frame).unwrap();
    }

    // Phase 2: cam1 paused. cam0's jobs keep its full rate on the shared back end.
    let mut control = client.open::<dyn SimCamera>("sim-control").unwrap();
    control.pause(1, true).unwrap();
    let from = cams[0].seen.len();
    // The frame after the probe's gap starts the run that is judged.
    for _ in 0..=FRAMES {
        let cam = &mut cams[0];
        let ahead = cam.slots() - 1;
        cam.fill(taken[0], ahead);
        let frame = cam.next();
        taken[0] += 1;
        through_back_end(&mut back, cam, frame, job);
        job += 1;
    }
    full_rate(&cams[0], from + 1, period_ns, "with cam1 paused");
    let counters = back.be.counters().unwrap();
    assert_eq!(
        counters.lent_by_source,
        [2 * FRAMES + 1, FRAMES, 0, 0],
        "cam1 lent nothing while paused"
    );
    // Paused, cam1's front end is sent nothing: a job queued on it makes no frame, and the frame it
    // would have made is the one stalled_from names.
    let cam1 = &mut cams[1];
    let made = cam1.posted;
    cam1.fill(made, 1);
    let until = Instant::now() + Duration::from_secs(1);
    let first = loop {
        if let Some(seq) = control.stalled_from(1).unwrap() {
            break seq;
        }
        assert!(Instant::now() < until, "cam1 took no start while paused");
        std::thread::sleep(Duration::from_millis(5));
    };
    let last_made = cams[1].seen.last().map_or(0, |&(seq, _)| seq);
    assert!(
        first > last_made,
        "stalled_from {first} is past the last frame made, {last_made}"
    );
    // Frames made before the pause may still be waiting to be read; none is at or past it.
    let out = &mut cams[1].front.streams.out;
    while let Some(frame) = out.next_frame(Duration::from_millis(200)).unwrap() {
        let seq = frame.sequence();
        out.release(frame).unwrap();
        assert!(
            seq < first,
            "a paused camera's front end made frame {seq}, stalled from {first}"
        );
    }
}
