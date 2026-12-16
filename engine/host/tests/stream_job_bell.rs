//! The job bell, end to end in one process: the consumer's post rings the host's eventfd, the
//! host's watcher thread makes the producer's tick due at once, and the producer serves the job.
//! The producer here never polls while its consumer rings: its only deadline is a backstop far
//! longer than the test, so a job the bell failed to bring would wait for it, and show.
//!
//! Real time and a real tick loop (as the daemon's): bursts of posts against a host that sleeps
//! between them. Each job must come back within a bound, and no job may be taken by a backstop
//! tick. A consumer that never asked for the bell (an old client) is served too, by the
//! producer's own poll, and its producer reads `jobs_wake` as `false`.

mod test_options;

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lemnos_core::{CallerId, Config, HostClock, Lifecycle, Result, Status, StreamHandle, driver};
use lemnos_hal::blocks::StreamFrame;
use lemnos_host::board::parse;
use lemnos_host::{Host, entry};
use lemnos_sim::SimBoard;
use lemnos_wire::ring::Consumer;

const CONSUMER: CallerId = CallerId(7);
const OTHER: CallerId = CallerId(8);
/// The producer's only deadline while its consumer rings: longer than the whole test.
const BACKSTOP_NS: u64 = 30_000_000_000;
/// Its poll for a consumer that doesn't ring.
const POLL_NS: u64 = 1_000_000;
/// The most a job may take from its post to its result in the consumer's hands. Far under the
/// backstop; generous for a loaded machine.
const BOUND: Duration = Duration::from_millis(250);
const BURSTS: u64 = 150;

/// What the producer saw, for the test to read.
static TICKS: AtomicU64 = AtomicU64::new(0);
static IDLE_TICKS: AtomicU64 = AtomicU64::new(0);
static TAKEN_AT_BACKSTOP: AtomicU64 = AtomicU64::new(0);
static NO_BUFFER: AtomicU64 = AtomicU64::new(0);
static RINGS: AtomicBool = AtomicBool::new(false);

fn reset() {
    for counter in [&TICKS, &IDLE_TICKS, &TAKEN_AT_BACKSTOP, &NO_BUFFER] {
        counter.store(0, Ordering::SeqCst);
    }
    RINGS.store(false, Ordering::SeqCst);
}

/// Serves each job at once: its result is the job's eight bytes, with the job's number as the
/// frame's identity. Sleeps to the backstop while its consumer rings, else polls every 1 ms.
#[driver("bell-server", provides = [])]
pub struct BellServer {
    #[needs(job)]
    frames: StreamHandle,
    /// The backstop this driver last asked for, if its last deadline was one (not the poll of a
    /// consumer that didn't ring then).
    backstop: Option<u64>,
}

impl Lifecycle for BellServer {
    type Needs = BellServerNeeds;
    const TICKS: bool = true;

    fn start(needs: BellServerNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {
            frames: needs.frames,
            backstop: None,
        })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        TICKS.fetch_add(1, Ordering::SeqCst);
        let rings = self.frames.jobs_wake();
        // A tick at or after the backstop the driver asked for came from it, not from a ring.
        let at_backstop = rings && self.backstop.is_some_and(|at| now_ns >= at);
        let mut job = [0u8; 16];
        let mut took = 0;
        while let Ok(Some(n)) = self.frames.next_job(&mut job) {
            took += 1;
            if at_backstop {
                TAKEN_AT_BACKSTOP.fetch_add(1, Ordering::SeqCst);
            }
            let id = u64::from_le_bytes(job[..8].try_into().unwrap());
            let Ok(Some(buffer)) = self.frames.ask_buffer() else {
                NO_BUFFER.fetch_add(1, Ordering::SeqCst);
                continue;
            };
            assert!(self.frames.write(buffer, 0, &job[..n.min(8)]).unwrap());
            self.frames
                .publish(StreamFrame {
                    buffer,
                    bytes: 8,
                    sequence: id,
                    identity: id,
                    timestamp_ns: now_ns,
                    end_ns: 0,
                })
                .unwrap();
        }
        if took == 0 {
            IDLE_TICKS.fetch_add(1, Ordering::SeqCst);
        }
        // Read again after the jobs: the bell is the consumer's to ask for, and comes after the
        // attach. With no consumer it reads true too, so a ring is counted only on a tick that
        // served jobs.
        let rings = self.frames.jobs_wake();
        if rings && took > 0 {
            RINGS.store(true, Ordering::SeqCst);
        }
        let next = now_ns + if rings { BACKSTOP_NS } else { POLL_NS };
        self.backstop = rings.then_some(next);
        Some(next)
    }
}

/// The test's clock: real time since the first reading, from 1 s, so no deadline is ever 0. The
/// host and the tick loop read the same one.
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn now_ns() -> u64 {
    let start = *START.get_or_init(Instant::now);
    1_000_000_000 + u64::try_from(start.elapsed().as_nanos()).unwrap()
}

struct Monotonic;

impl HostClock for Monotonic {
    fn now_ns(&self) -> u64 {
        now_ns()
    }
}

fn start() -> Host {
    let text = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"a\"\ndriver = \"bell-server\"\n\
         [devices.streams.frames]\nbuffers = 8\nbuffer_bytes = 64\njob_slots = 8\njob_bytes = 16\n";
    Host::start(
        &parse(text).unwrap(),
        &[entry::<BellServer>()],
        Box::new(SimBoard::new()),
        Arc::new(Monotonic),
        test_options::options(),
    )
    .unwrap()
}

/// The daemon's tick loop: run what is due, then sleep until the next tick or a wake.
struct Loop {
    woken: Mutex<bool>,
    wake: Condvar,
    stop: AtomicBool,
}

impl Loop {
    fn run(&self, host: &Host) {
        while !self.stop.load(Ordering::SeqCst) {
            host.run_ticks();
            let next = host.next_tick_ns();
            let mut woken = self.woken.lock().unwrap();
            if !*woken {
                let wait = next.map_or(Duration::from_secs(60), |next| {
                    Duration::from_nanos(next.saturating_sub(now_ns()))
                });
                woken = self.wake.wait_timeout(woken, wait).unwrap().0;
            }
            *woken = false;
        }
    }

    fn poke(&self) {
        *self.woken.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

fn post(consumer: &mut Consumer, id: u64) {
    let mut job = [0u8; 16];
    job[..8].copy_from_slice(&id.to_le_bytes());
    assert!(consumer.jobs().post(&job).unwrap(), "room for job {id}");
}

/// Waits for the results of `posted`, each checked against its job and timed from its post. Returns the
/// slowest.
fn collect(consumer: &mut Consumer, posted: &mut Vec<(u64, Instant)>) -> Duration {
    let mut slowest = Duration::ZERO;
    while !posted.is_empty() {
        let Some(slot) = consumer
            .pop_entry()
            .unwrap()
            .and_then(|entry| entry.frame())
        else {
            let (id, at) = posted[0];
            assert!(
                at.elapsed() < BOUND,
                "job {id} not back after {:?}: the bell didn't bring it",
                at.elapsed()
            );
            consumer.wait(Duration::from_millis(20)).unwrap();
            continue;
        };
        let at = posted
            .iter()
            .position(|(id, _)| *id == slot.identity)
            .map(|i| posted.remove(i).1)
            .unwrap_or_else(|| panic!("a result for no job: {}", slot.identity));
        let mut got = [0u8; 8];
        assert!(consumer.read(slot.buffer, 0, &mut got));
        assert_eq!(u64::from_le_bytes(got), slot.identity);
        assert!(consumer.release(slot.buffer));
        slowest = slowest.max(at.elapsed());
    }
    slowest
}

/// Runs bursts of 1 to 4 posts with sleeps of 2 to 5 ms between them. Returns the slowest job
/// and how many were posted.
fn bursts(consumer: &mut Consumer) -> (Duration, u64) {
    let mut id = 0;
    let mut slowest = Duration::ZERO;
    for burst in 0..BURSTS {
        let mut posted = Vec::new();
        for _ in 0..=(burst % 4) {
            id += 1;
            post(consumer, id);
            posted.push((id, Instant::now()));
        }
        slowest = slowest.max(collect(consumer, &mut posted));
        std::thread::sleep(Duration::from_millis(2 + (burst * 7) % 4));
    }
    (slowest, id)
}

fn with_loop<T>(f: impl FnOnce(&Host) -> T) -> T {
    let host = start();
    let tick_loop = Arc::new(Loop {
        woken: Mutex::new(false),
        wake: Condvar::new(),
        stop: AtomicBool::new(false),
    });
    let waking = Arc::clone(&tick_loop);
    host.set_waker(move || waking.poke());
    std::thread::scope(|scope| {
        scope.spawn(|| tick_loop.run(&host));
        // Stops the loop however `f` ends, a failed assert too, so the scope can join it.
        let _stop = Stop(&tick_loop);
        f(&host)
    })
}

struct Stop<'a>(&'a Loop);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
        self.0.poke();
    }
}

/// The threads of this process named `lemnos-job-bell`.
fn bell_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim() == "lemnos-job-bell")
        .count()
}

#[test]
fn bursts_from_a_ringing_consumer_are_each_served_on_the_ring_never_at_the_backstop() {
    let _one = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    with_loop(|host| {
        let mut consumer = host
            .stream_attach(0, "frames", CONSUMER)
            .unwrap()
            .consumer()
            .unwrap();
        let [eventfd, page]: [OwnedFd; 2] = host.stream_job_bell(0, "frames", CONSUMER).unwrap();
        consumer
            .jobs()
            .set_bell(shm_ring_doorbell::Bell::attach(eventfd, page).unwrap());
        assert!(consumer.jobs_ring());
        let (slowest, jobs) = bursts(&mut consumer);
        let ticks = TICKS.load(Ordering::SeqCst);
        let idle = IDLE_TICKS.load(Ordering::SeqCst);
        let seen = format!(
            "{jobs} jobs in {BURSTS} bursts, slowest {slowest:?}, {ticks} ticks, {idle} idle"
        );
        assert!(RINGS.load(Ordering::SeqCst), "the producer saw the bell");
        assert_eq!(
            TAKEN_AT_BACKSTOP.load(Ordering::SeqCst),
            0,
            "the backstop took a job"
        );
        assert_eq!(NO_BUFFER.load(Ordering::SeqCst), 0);
        assert!(slowest < BOUND, "{seen}");
        // No poll: a tick that finds nothing is a ring the tick before it already answered, at
        // most one a burst. A 1 ms poll over the sleeps between bursts makes several a burst.
        assert!(idle <= BURSTS, "{seen}: the producer is polling");
        assert_eq!(bell_threads(), 1);
        host.stream_detach(0, "frames", CONSUMER).unwrap();
        // The watcher ends with the attachment.
        let gone = Instant::now();
        while bell_threads() != 0 {
            assert!(
                gone.elapsed() < Duration::from_secs(5),
                "the watcher outlived the attach"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

/// A stream nobody has open is not looked at: its producer reads `jobs_wake` as `true` and sleeps
/// to its backstop. A consumer attaching kicks it at once, so the first job of a consumer that
/// never rings is served within the bound, not at the backstop, and the poll starts.
#[test]
fn a_stream_with_no_consumer_is_not_polled_and_an_attach_wakes_its_producer() {
    let _one = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    with_loop(|host| {
        std::thread::sleep(Duration::from_millis(300));
        let idle = IDLE_TICKS.load(Ordering::SeqCst);
        // The first tick, and at most a few around the start; a 1 ms poll makes hundreds.
        assert!(
            idle <= 5,
            "{idle} ticks in 300 ms with nobody attached: polled"
        );
        let mut consumer = host
            .stream_attach(0, "frames", CONSUMER)
            .unwrap()
            .consumer()
            .unwrap();
        assert!(!consumer.jobs_ring());
        post(&mut consumer, 1);
        let slowest = collect(&mut consumer, &mut vec![(1, Instant::now())]);
        assert!(slowest < BOUND, "the attach did not wake the producer");
        // Not ringing: polled from the attach on.
        std::thread::sleep(Duration::from_millis(100));
        let polled = IDLE_TICKS.load(Ordering::SeqCst) - idle;
        assert!(
            polled > 20,
            "{polled} ticks in 100 ms for a consumer that does not ring"
        );
    });
}

/// An old client: it never asks for the bell. Its producer reads `jobs_wake` as `false`, polls, and
/// serves every job.
#[test]
fn a_consumer_without_the_bell_is_served_by_the_producers_poll() {
    let _one = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset();
    with_loop(|host| {
        let mut consumer = host
            .stream_attach(0, "frames", CONSUMER)
            .unwrap()
            .consumer()
            .unwrap();
        assert!(!consumer.jobs_ring());
        let (slowest, jobs) = bursts(&mut consumer);
        assert!(slowest < BOUND, "polled: {jobs} jobs, slowest {slowest:?}");
        assert!(!RINGS.load(Ordering::SeqCst));
        // The poll the ringing test rules out, seen here: many more ticks that found nothing
        // than there were bursts.
        let idle = IDLE_TICKS.load(Ordering::SeqCst);
        assert!(
            idle > BURSTS,
            "{idle} idle ticks: the idle check could not tell a poll"
        );
        assert_eq!(NO_BUFFER.load(Ordering::SeqCst), 0);
        assert_eq!(bell_threads(), 0);
    });
}

/// The bell is the attached consumer's, once.
#[test]
fn only_the_attached_consumer_gets_the_bell_and_only_once() {
    let _one = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    with_loop(|host| {
        assert_eq!(
            host.stream_job_bell(0, "frames", CONSUMER).unwrap_err(),
            Status::NOT_FOUND,
            "nobody attached"
        );
        assert_eq!(
            host.stream_job_bell(0, "nothing", CONSUMER).unwrap_err(),
            Status::NOT_FOUND
        );
        let _lease = host.stream_attach(0, "frames", CONSUMER).unwrap();
        assert_eq!(
            host.stream_job_bell(0, "frames", OTHER).unwrap_err(),
            Status::NOT_FOUND,
            "not the consumer"
        );
        let _bell = host.stream_job_bell(0, "frames", CONSUMER).unwrap();
        assert_eq!(
            host.stream_job_bell(0, "frames", CONSUMER).unwrap_err(),
            Status::BUSY
        );
        host.stream_detach(0, "frames", CONSUMER).unwrap();
    });
}

/// The tests count threads and share the driver's counters: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
