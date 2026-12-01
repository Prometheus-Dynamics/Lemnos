//! The back end opened again after a stop: its consumer's streams are let go and opened again, on
//! the same client and on a new one, and each open runs its jobs. The buffers the driver took for
//! the consumer before are not the next one's (the stream's memory goes with its consumer): the
//! driver gives each up and takes it again under the consumer now there
//! (`StreamEndpoint::buffer_current`), so a job's output reaches the consumer that posted it. Also
//! with an output frame of the last open still held at the stop, and with a job in flight at the
//! stop.
//!
//! A lent input is a dma-buf, so this runs on the host's dma-heap. A host without one is told
//! apart by the builder's refusal, never run on another kind of buffer.

use std::time::{Duration, Instant};

use lemnos_camera_proof::setup::{Back, Front, Tuning, post_back_from, post_front};
use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim, SimBuffers};
use lemnos_client::{Client, HeldFrame, Next};
use lemnos_contract_camera_isp::CameraIsp;

/// The sensor's frame length: 60 fps at the synthetic sensor's line time.
const FRAME_LENGTH: u32 = 1832;
/// How long a frame or a job's end is waited for. Only liveness.
const WAIT: Duration = Duration::from_secs(10);

/// The camera as the consumer drives it: its front end and the jobs posted on it.
struct Camera {
    front: Front,
    posted: u64,
    taken: u64,
}

impl Camera {
    fn slots(&self) -> u64 {
        u64::from(self.front.streams.out.layout().buffers)
    }

    /// The next front-end frame, with a job queued ahead for each of the others, its statistics
    /// given back.
    fn next(&mut self) -> HeldFrame {
        while self.posted < self.taken + self.slots() - 1 {
            let buffer = (self.posted % self.slots()) as u32;
            post_front(&mut self.front.streams.cfg, self.posted + 1, buffer).unwrap();
            self.posted += 1;
        }
        let frame = self
            .front
            .streams
            .out
            .next_frame(WAIT)
            .unwrap()
            .unwrap_or_else(|| panic!("{}: no front-end frame", self.front.front_name));
        self.taken += 1;
        if let Some(stats) = self.front.streams.stats.next_frame(WAIT).unwrap() {
            self.front.streams.stats.release(stats).unwrap();
        }
        frame
    }
}

/// Posts one back-end job for the camera's next frame, lent from it, and returns its frame. Job
/// `job` names configuration buffer and output buffer `job` modulo their counts.
fn post(back: &mut Back, camera: &mut Camera, job: u64) -> HeldFrame {
    let slots = u64::from(back.streams.cfg.layout().buffers);
    let outputs = u64::from(back.streams.out.layout().buffers);
    let frame = camera.next();
    post_back_from(
        &mut back.streams.cfg,
        frame.identity(),
        (job % slots) as u32,
        0,
        frame.buffer(),
        (job % outputs) as u32,
    )
    .unwrap();
    frame
}

/// The output of the job for `frame`: its identity is the frame's.
fn output(back: &mut Back, frame: &HeldFrame, what: &str) -> HeldFrame {
    let identity = frame.identity();
    match back.streams.out.next_or_end(WAIT).unwrap() {
        Next::Frame(out) => {
            assert_eq!(out.identity(), identity, "{what}: the output is its job's");
            out
        }
        Next::JobEnded {
            identity: got,
            reason,
        } => {
            panic!("{what}: back-end job {got} ended {reason:?}, waiting for {identity}")
        }
        other => panic!(
            "{what}: no back-end output for job {identity} within {WAIT:?}: {:?}; counters {:?}",
            core::mem::discriminant(&other),
            back.be.counters()
        ),
    }
}

/// One job, start to end: its output read and given back, and its front-end frame given back.
fn one_job(back: &mut Back, camera: &mut Camera, job: u64, what: &str) {
    let frame = post(back, camera, job);
    let out = output(back, &frame, what);
    back.streams.out.release(out).unwrap();
    camera.front.streams.out.release(frame).unwrap();
}

/// Opens the back end for the camera and starts it.
fn open(client: &Client, list: &[lemnos_client::DeviceEntry], camera: &Camera, what: &str) -> Back {
    let mut back = Back::open(client, list, "cam0-isp", &camera.front)
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    back.be.start().unwrap();
    back
}

/// Stops the back end and gives its streams back on `client`, waiting for each close: a stream
/// only dropped is closed with its client's next write, which another client does not wait for.
fn close(client: &Client, back: Back) {
    let Back {
        mut be, streams, ..
    } = back;
    be.stop().unwrap();
    client.close_stream(streams.cfg).unwrap();
    if let Some(input) = streams.input {
        client.close_stream(input).unwrap();
    }
    client.close_stream(streams.out).unwrap();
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
fn the_back_end_runs_jobs_after_a_stop_and_an_open_on_the_same_client_and_on_a_new_one() {
    let sim = match Sim::builder()
        .pace(Pace::Demand)
        .memory(Memory::DmaHeap)
        .pisp()
        .synth(SynthSensor::default())
        .start()
    {
        Ok(sim) => sim,
        Err(why) => {
            assert!(
                SimBuffers::dma_heap().is_none(),
                "the host has a heap: {why}"
            );
            assert!(why.contains("dma-heap"), "{why}");
            return;
        }
    };
    let client = Client::connect(sim.socket(), "be-reopen").unwrap();
    client.set_timeout(Duration::from_secs(30));
    let list = wait_running(&client, &["cam0-isp", "cam0-fe", "cam0-sensor"]);
    let tuning = Tuning {
        frame_length: Some(FRAME_LENGTH),
        pattern: None,
    };
    let mut camera = Camera {
        front: Front::open(
            &client,
            &list,
            ["cam0-sensor", "cam0-receiver", "cam0-fe"],
            tuning,
        )
        .unwrap(),
        posted: 0,
        taken: 0,
    };
    // Every job below names output buffer `job` modulo the count: each open's first job names a
    // buffer the driver took for the consumer before, which is not this consumer's.
    let mut job = 0u64;
    let mut back = open(&client, &list, &camera, "first open");
    camera.front.start().unwrap();
    for _ in 0..3 {
        one_job(&mut back, &mut camera, job, "first open");
        job += 1;
    }
    // Dropped, not closed: the close goes out with this client's next write, before its open.
    back.be.stop().unwrap();
    drop(back);

    let mut back = open(&client, &list, &camera, "open again on the same client");
    for _ in 0..3 {
        one_job(&mut back, &mut camera, job, "open again on the same client");
        job += 1;
    }
    close(&client, back);

    let other = Client::connect(sim.socket(), "be-reopen-2").unwrap();
    other.set_timeout(Duration::from_secs(30));
    let mut back = open(&other, &list, &camera, "open on a new client");
    for _ in 0..3 {
        one_job(&mut back, &mut camera, job, "open on a new client");
        job += 1;
    }

    // An output of this open still held when the back end stops and is opened again.
    let frame = post(&mut back, &mut camera, job);
    job += 1;
    let held = output(&mut back, &frame, "the output held over the stop");
    camera.front.streams.out.release(frame).unwrap();
    close(&other, back);
    let mut back = open(
        &other,
        &list,
        &camera,
        "open with an output of the last open held",
    );
    for _ in 0..3 {
        one_job(
            &mut back,
            &mut camera,
            job,
            "open with an output of the last open held",
        );
        job += 1;
    }
    drop(held);

    // A job in flight when the back end stops: its output reaches no one, and the next open runs.
    let frame = post(&mut back, &mut camera, job);
    job += 1;
    close(&other, back);
    camera.front.streams.out.release(frame).unwrap();
    let mut back = open(
        &other,
        &list,
        &camera,
        "open after a stop with a job in flight",
    );
    for _ in 0..3 {
        one_job(
            &mut back,
            &mut camera,
            job,
            "open after a stop with a job in flight",
        );
        job += 1;
    }
    close(&other, back);
}
