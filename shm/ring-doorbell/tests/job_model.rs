//! The job bell's shape under `loom`: the subscriber is a producing driver that never blocks on
//! the doorbell itself. A watcher thread blocks on the eventfd and makes the driver's tick due; the
//! driver, ticked, reads jobs until the ring is empty, and then arms and looks once more, and it
//! stays "asleep" across ticks until it finds a job. A second source of ticks (anything else that
//! wakes the driver) makes it look while it is already asleep.
//!
//! The eventfd and the "tick due" mark are both `Notify`s: a wake leaves one permit and many wakes
//! leave one, as an eventfd the watcher drains and a next-tick time set to now do. The driver
//! waits for a tick only while a job it hasn't seen is still to come, so a lost wake-up is a
//! driver blocked for ever with a job on the ring, which the model checker reports as a deadlock.
//! Nothing here times out: the backstop is not in the model, so no job can come by it.

use std::sync::atomic::Ordering;

use loom::sync::atomic::{AtomicBool, AtomicU64};
use loom::sync::{Arc, Notify};
use shm_ring::{Mem, MemMut};
use shm_ring_doorbell::protocol::{arm, disarm, wants_ring};

/// Word 0 is the doorbell page. Word 1 stands for the job ring's head.
/// Explores every interleaving with up to three preemptions: the spent-sleep lost wake-up needs
/// three (its teeth test passes at two), and the full space of the four-thread models is too large
/// to finish.
fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(f);
}

#[derive(Clone)]
struct Model(Arc<[AtomicU64; 2]>);

const HEAD: usize = 1;

impl Mem for Model {
    fn words(&self) -> usize {
        2
    }

    fn load(&self, index: usize, order: Ordering) -> u64 {
        self.0[index].load(order)
    }

    fn fence(order: Ordering) {
        loom::sync::atomic::fence(order);
    }
}

impl MemMut for Model {
    fn store(&self, index: usize, value: u64, order: Ordering) {
        self.0[index].store(value, order);
    }
}

/// The driver's end of the job ring, as `JobCollector::next` reads it with a bell.
struct Collector {
    mem: Model,
    seen: u64,
    sleeps: u64,
    asleep: bool,
    /// Whether an empty ring is looked at again after the arm (the lost-wakeup rule).
    recheck: bool,
    /// Whether an empty look while already asleep arms a new sleep. Without it, a ring spent on a
    /// job an earlier look took leaves the driver in a sleep the next post sees as rung.
    rearm: bool,
}

impl Collector {
    /// One `next`: `true` if it took a job. Every empty look arms a new sleep and looks again.
    fn next(&mut self) -> bool {
        let mut head = self.mem.load(HEAD, Ordering::Acquire);
        if head <= self.seen && (self.rearm || !self.asleep) {
            self.sleeps += 1;
            arm(&self.mem, self.sleeps);
            self.asleep = true;
            if self.recheck {
                head = self.mem.load(HEAD, Ordering::Acquire);
            }
        }
        if head <= self.seen {
            return false;
        }
        if self.asleep {
            disarm(&self.mem, self.sleeps);
            self.asleep = false;
        }
        self.seen += 1;
        true
    }

    /// One tick: every job there is.
    fn tick(&mut self) {
        while self.next() {}
    }
}

/// A consumer posts `jobs` jobs, ringing as `JobPoster::post` does; a watcher turns rings into
/// ticks; the driver ticks on each until it has every job.
fn run(jobs: u64, recheck: bool, rearm: bool) {
    let mem = Model(Arc::new([AtomicU64::new(0), AtomicU64::new(0)]));
    let eventfd = Arc::new(Notify::new());
    let due = Arc::new(Notify::new());
    let stop = Arc::new(AtomicBool::new(false));
    let consumer = {
        let (mem, eventfd) = (mem.clone(), eventfd.clone());
        loom::thread::spawn(move || {
            let mut rung = 0;
            for job in 1..=jobs {
                mem.store(HEAD, job, Ordering::Release);
                if wants_ring(&mem, &mut rung) {
                    eventfd.notify();
                }
            }
        })
    };
    // The host's watcher thread: each ring makes the tick due, until it is told to stop.
    let watcher = {
        let (eventfd, due, stop) = (eventfd.clone(), due.clone(), stop.clone());
        loom::thread::spawn(move || {
            loop {
                eventfd.wait();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                due.notify();
            }
        })
    };
    let mut driver = Collector {
        mem,
        seen: 0,
        sleeps: 0,
        asleep: false,
        recheck,
        rearm,
    };
    // The first tick comes with the bind; every later one only from a wake.
    driver.tick();
    while driver.seen < jobs {
        due.wait();
        driver.tick();
    }
    consumer.join().expect("consumer");
    // As the attachment's end: stop, then knock.
    stop.store(true, Ordering::Release);
    eventfd.notify();
    watcher.join().expect("watcher");
}

#[test]
fn every_job_posted_wakes_a_driver_asleep_on_the_job_bell() {
    model(|| run(2, true, true));
}

/// One post and one tick, nothing blocking: the driver's tick decides whether it is left asleep
/// with the job unseen, and the consumer whether it rang. A lost wake-up is both at once.
fn one_tick(recheck: bool) {
    let mem = Model(Arc::new([AtomicU64::new(0), AtomicU64::new(0)]));
    let consumer = {
        let mem = mem.clone();
        loom::thread::spawn(move || {
            mem.store(HEAD, 1, Ordering::Release);
            wants_ring(&mem, &mut 0)
        })
    };
    let mut driver = Collector {
        mem,
        seen: 0,
        sleeps: 0,
        asleep: false,
        recheck,
        rearm: true,
    };
    driver.tick();
    let rang = consumer.join().expect("consumer");
    assert!(!(driver.asleep && driver.seen == 0) || rang, "lost wake-up");
}

#[test]
fn a_driver_left_asleep_without_the_job_was_rung() {
    model(|| one_tick(true));
}

/// The model has teeth: a driver that arms without looking again sleeps through a job posted
/// between its last look and the arm. (The blocking model reports that as a deadlock, which loom
/// does not unwind from; this form fails as a panic.)
#[test]
#[should_panic(expected = "lost wake-up")]
fn a_driver_that_does_not_look_again_after_arming_sleeps_through_a_job() {
    model(|| one_tick(false));
}

/// The same driver with nothing blocking, so a lost wake-up fails as a panic rather than a
/// deadlock (which loom does not unwind from). Rings are a count; the driver ticks while there
/// are rings it hasn't answered (taking them all at once, as the watcher drains the eventfd) and
/// spins, yielding, until the consumer is done. Once every ring is answered, every job must be
/// taken.
fn counted(jobs: u64, other: bool, rearm: bool) {
    let mem = Model(Arc::new([AtomicU64::new(0), AtomicU64::new(0)]));
    let rings = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    // A tick from elsewhere: anything else that wakes the driver, at any point.
    let elsewhere = Arc::new(AtomicU64::new(0));
    if other {
        let elsewhere = elsewhere.clone();
        loom::thread::spawn(move || {
            elsewhere.store(1, Ordering::Release);
        });
    }
    {
        let (mem, rings, done) = (mem.clone(), rings.clone(), done.clone());
        loom::thread::spawn(move || {
            let mut rung = 0;
            for job in 1..=jobs {
                mem.store(HEAD, job, Ordering::Release);
                if wants_ring(&mem, &mut rung) {
                    rings.fetch_add(1, Ordering::AcqRel);
                }
            }
            done.store(true, Ordering::Release);
        });
    }
    let mut driver = Collector {
        mem,
        seen: 0,
        sleeps: 0,
        asleep: false,
        recheck: true,
        rearm,
    };
    driver.tick();
    let (mut answered, mut other_ticks) = (0, 0);
    loop {
        let finished = done.load(Ordering::Acquire);
        let rung = rings.load(Ordering::Acquire);
        let woken = elsewhere.load(Ordering::Acquire);
        if woken > other_ticks {
            other_ticks = woken;
            driver.tick();
        } else if rung > answered {
            answered = rung;
            driver.tick();
        } else if finished {
            break;
        } else {
            loom::thread::yield_now();
        }
    }
    assert_eq!(driver.seen, jobs, "lost wake-up");
}

#[test]
fn with_every_ring_answered_every_job_is_taken() {
    model(|| counted(2, false, true));
}

/// A tick from elsewhere finds the driver asleep and the ring empty, or takes a job before the
/// ring's wake comes: the next post still wakes it.
#[test]
fn ticks_from_elsewhere_lose_no_wake() {
    model(|| counted(2, true, true));
}

/// And a tick from elsewhere is what spends a sleep's ring most often: without the new sleep, the
/// model fails with it too.
#[test]
#[should_panic(expected = "lost wake-up")]
fn ticks_from_elsewhere_and_a_spent_sleep_miss_the_next_job() {
    model(|| counted(2, true, false));
}

/// The model has teeth: a driver that stays in a sleep whose ring was spent on a job it had
/// already taken is not rung for the next.
#[test]
#[should_panic(expected = "lost wake-up")]
fn a_driver_that_stays_in_a_spent_sleep_misses_the_next_job() {
    model(|| counted(2, false, false));
}
