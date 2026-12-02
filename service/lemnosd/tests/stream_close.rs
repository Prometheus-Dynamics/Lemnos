//! A consumer that lets go of a stream without closing it, or goes away with it open. The daemon
//! must release the stream, and the next open must succeed within a deadline. It must never hang.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Running, StandIn, start_with, start_with_buffers};
use lemnos_client::{Client, Error, FrameStream, Session, StreamPlatform};
use lemnos_core::{
    Config as DriverConfig, Encode, JobId, JobState, Lifecycle, Reply, Result as CoreResult,
    Status, driver,
};
use lemnos_host::board::parse;
use lemnos_host::entry;
use lemnos_linux_stream::LinuxStreams;
use lemnos_sim::SimBoard;
use lemnosd::{Config, Service};

const DEVICE: u32 = 0;
const NAME: &str = "frames";
const BOARD: &str = "[[devices]]\nid = \"s\"\ndriver = \"fake-counter\"\n\
                     [devices.streams.frames]\nbuffers = 4\nbuffer_bytes = 4096\n";
const DMA_BOARD: &str = "[[devices]]\nid = \"s\"\ndriver = \"fake-counter\"\n\
                         [devices.streams.frames]\nbuffers = 4\nbuffer_bytes = 4096\n\
                         memory = \"dma-buf\"\nheap = \"system\"\n";

/// How long an open may take before the test calls it a hang. The client's own deadline is 5 s.
const DEADLINE: Duration = Duration::from_secs(2);

fn platform() -> Arc<dyn StreamPlatform> {
    Arc::new(LinuxStreams)
}

fn attached(running: &Running) -> bool {
    running
        .service
        .as_ref()
        .unwrap()
        .host()
        .stream_stats(DEVICE, NAME)
        .unwrap()
        .attached
}

/// Opens the stream, and checks the open answered within the deadline.
fn open_in_time(session: &mut Session) -> Result<FrameStream, Error> {
    let started = Instant::now();
    let opened = session.open_stream(DEVICE, NAME, platform());
    let took = started.elapsed();
    assert!(took < DEADLINE, "the open took {took:?}");
    opened
}

#[test]
fn dropping_a_stream_without_closing_lets_the_next_open_succeed() {
    let running = start_with(BOARD);
    let mut session = Session::connect(&running.socket, "consumer").unwrap();
    let stream = session.open_stream(DEVICE, NAME, platform()).unwrap();
    drop(stream);

    let again =
        open_in_time(&mut session).unwrap_or_else(|error| panic!("second open refused: {error:?}"));
    assert!(attached(&running), "the second open holds the stream");
    session.close_stream(again).unwrap();
}

#[test]
fn a_dropped_stream_is_closed_by_the_next_call_on_its_session() {
    let running = start_with(BOARD);
    let mut session = Session::connect(&running.socket, "consumer").unwrap();
    drop(session.open_stream(DEVICE, NAME, platform()).unwrap());
    assert!(attached(&running));
    session.list().unwrap();
    let deadline = Instant::now() + DEADLINE;
    while attached(&running) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!attached(&running), "the close never reached the service");
}

#[test]
fn a_close_owed_for_a_dropped_stream_never_closes_the_stream_opened_after_it() {
    let running = start_with(BOARD);
    let mut session = Session::connect(&running.socket, "consumer").unwrap();
    drop(session.open_stream(DEVICE, NAME, platform()).unwrap());
    // The owed close goes out before this open, so the new stream stays open.
    let second = open_in_time(&mut session).unwrap();
    session.list().unwrap();
    assert!(
        attached(&running),
        "the second stream was closed by the first's drop"
    );
    session.close_stream(second).unwrap();
}

#[test]
fn a_dropped_dma_buf_stream_is_closed_and_the_next_open_succeeds() {
    let running = start_with_buffers(DMA_BOARD, Arc::new(StandIn::default()));
    let mut session = Session::connect(&running.socket, "consumer").unwrap();
    drop(session.open_stream(DEVICE, NAME, platform()).unwrap());
    let again = open_in_time(&mut session)
        .unwrap_or_else(|error| panic!("second open of a dma-buf stream refused: {error:?}"));
    session.close_stream(again).unwrap();
}

#[test]
fn a_client_killed_with_a_stream_open_frees_it_for_the_next_client() {
    let running = start_with(BOARD);
    let mut first = Session::connect(&running.socket, "first").unwrap();
    let stream = first.open_stream(DEVICE, NAME, platform()).unwrap();
    // The process goes: its stream and its connection with it, no close sent.
    std::mem::forget(stream);
    drop(first);

    let mut second = Session::connect(&running.socket, "second").unwrap();
    let opened = open_in_time(&mut second)
        .unwrap_or_else(|error| panic!("open after a killed client refused: {error:?}"));
    second.close_stream(opened).unwrap();
}

#[test]
fn a_stream_dropped_by_one_client_is_free_for_another_once_its_connection_ends() {
    let running = start_with(BOARD);
    let mut first = Session::connect(&running.socket, "first").unwrap();
    drop(first.open_stream(DEVICE, NAME, platform()).unwrap());
    drop(first);

    let mut second = Session::connect(&running.socket, "second").unwrap();
    let opened = open_in_time(&mut second).unwrap_or_else(|error| panic!("refused: {error:?}"));
    second.close_stream(opened).unwrap();
}

#[test]
fn a_second_open_while_a_consumer_still_holds_the_stream_is_refused_with_busy() {
    let running = start_with(BOARD);
    let mut session = Session::connect(&running.socket, "consumer").unwrap();
    let held = session.open_stream(DEVICE, NAME, platform()).unwrap();
    let mut other = Session::connect(&running.socket, "other").unwrap();
    let error = open_in_time(&mut other).unwrap_err();
    assert!(
        matches!(&error, Error::Refused { status, .. } if *status == Status::BUSY),
        "{error:?}"
    );
    session.close_stream(held).unwrap();
}

/// Waits until `client` can open the stream or `deadline` passes, returning the last error on
/// timeout.
fn wait_open(client: &Client, deadline: Instant) -> Result<FrameStream, Error> {
    loop {
        match client.open_stream(DEVICE, NAME, platform()) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() < deadline => {
                assert!(
                    matches!(&error, Error::Refused { status, .. } if *status == Status::BUSY),
                    "unexpected error while waiting for close: {error:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

#[test]
fn a_client_that_drops_a_stream_and_goes_quiet_frees_it_for_another_client() {
    let running = start_with(BOARD);
    let client_a = Client::connect(&running.socket, "quiet-a").unwrap();
    let stream = client_a.open_stream(DEVICE, NAME, platform()).unwrap();
    assert!(attached(&running));
    // Client A drops the stream and stays connected and idle: no further calls on client A.
    drop(stream);

    let client_b = Client::connect(&running.socket, "open-b").unwrap();
    let opened =
        wait_open(&client_b, Instant::now() + Duration::from_millis(500)).unwrap_or_else(|error| {
            panic!("client B could not open after client A dropped: {error:?}")
        });
    client_b.close_stream(opened).unwrap();
    // Keep client A alive past client B's open so the test proves drop sent the close, not disconnect.
    assert!(client_a.is_connected());
}

#[test]
fn a_stream_dropped_while_another_thread_waits_on_the_client_is_closed_promptly() {
    let running = start_with(BOARD);
    let client_a = Client::connect(&running.socket, "waiter-a").unwrap();
    let stream = client_a.open_stream(DEVICE, NAME, platform()).unwrap();

    // Thread 1 holds client A's session lock across a long blocking wait.
    let waiter = client_a.clone();
    let handle = std::thread::spawn(move || waiter.wait_event(Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(40));

    // Drop the stream while thread 1 holds the session: must not block or wait for the 5 s timeout.
    let dropped_at = Instant::now();
    drop(stream);
    assert!(
        dropped_at.elapsed() < Duration::from_millis(100),
        "dropping a stream blocked on the waiting session"
    );

    let client_b = Client::connect(&running.socket, "open-b").unwrap();
    let opened = wait_open(&client_b, Instant::now() + Duration::from_millis(500))
        .unwrap_or_else(|error| panic!("client B could not open while client A waited: {error:?}"));
    assert!(
        dropped_at.elapsed() < Duration::from_secs(2),
        "close waited for the full wait_event timeout"
    );
    client_b.close_stream(opened).unwrap();
    drop(running);
    let _ = handle.join();
}

mod stepping_contract {
    use lemnos_core::{JobId, Result, contract};

    #[contract("stepper", version = 1)]
    pub trait Stepping {
        #[method(1, job, stall = 60, result = bytes)]
        fn step(&mut self, steps: u32) -> Result<JobId>;
    }
}
use stepping_contract::Stepping;

#[driver("stepper", provides = [Stepping])]
pub struct Stepper {
    run: Option<(JobId, u32, u32)>,
    due: u64,
}

impl Lifecycle for Stepper {
    type Needs = StepperNeeds;
    const TICKS: bool = true;
    const JOBS: bool = true;

    fn start(_: StepperNeeds, _: &DriverConfig<'_>) -> CoreResult<Self> {
        Ok(Self { run: None, due: 0 })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        let (_, done, total) = self.run.as_mut()?;
        if *done >= *total {
            return None;
        }
        if now_ns >= self.due {
            *done += 1;
            self.due = now_ns + 5_000_000;
        }
        Some(self.due)
    }

    fn job(&mut self, id: JobId, result: &mut Reply<'_>) -> JobState {
        let Some((run_id, done, total)) = self.run else {
            return JobState::Finished(Status::NOT_FOUND);
        };
        if run_id != id {
            return JobState::Finished(Status::NOT_FOUND);
        }
        if done >= total {
            self.run = None;
            match done.encode(result) {
                Ok(()) => JobState::Finished(Status::OK),
                Err(status) => JobState::Finished(status),
            }
        } else {
            JobState::Running {
                done: u64::from(done),
                total: u64::from(total),
            }
        }
    }
}

impl Stepping for Stepper {
    fn step(&mut self, steps: u32) -> CoreResult<JobId> {
        let id = JobId(1);
        self.run = Some((id, 0, steps));
        self.due = 0;
        Ok(id)
    }
}

#[test]
fn dropping_a_stream_inside_a_wait_job_progress_callback_does_not_deadlock_and_closes_it() {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let board = parse(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"s\"\ndriver = \"stepper\"\n\
         [devices.streams.frames]\nbuffers = 4\nbuffer_bytes = 4096\n",
    )
    .unwrap();
    let service = Service::start(Config {
        socket: socket.clone(),
        name: "stream-drop-cb".to_string(),
        board,
        drivers: vec![entry::<Stepper>()],
        backend: Box::new(SimBoard::new()),
        options: lemnos_test_options::options(),
    })
    .unwrap();

    let client_a = Client::connect(&socket, "cb-a").unwrap();
    let mut stream = Some(client_a.open_stream(DEVICE, NAME, platform()).unwrap());
    let mut handle = client_a.open_tag("s", "stepper/1").unwrap();
    let mut args = [0u8; 4];
    let mut writer = lemnos_core::Writer::new(&mut args);
    8u32.encode(&mut writer).unwrap();
    let job = client_a.start_job(&mut handle, 1, &args).unwrap();

    let mut dropped_in_cb = false;
    let end = client_a.wait_job(job, Duration::from_secs(2), &mut |_done, _total| {
        if let Some(held) = stream.take() {
            // Re-entrant drop while `Client::wait_job` holds the session mutex.
            drop(held);
            dropped_in_cb = true;
        }
    });
    assert!(
        dropped_in_cb,
        "progress callback ran and dropped the stream"
    );
    assert_eq!(end.map(|(status, _)| status), Some(Status::OK));

    // Client A stays connected and idle; client B must be able to open the stream right away.
    let client_b = Client::connect(&socket, "cb-b").unwrap();
    let opened = wait_open(&client_b, Instant::now() + Duration::from_millis(500))
        .unwrap_or_else(|error| panic!("client B refused after callback drop: {error:?}"));
    client_b.close_stream(opened).unwrap();
    assert!(client_a.is_connected());
    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}
