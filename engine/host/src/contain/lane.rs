//! A lane is a thread that runs driver calls. Devices on one bus share a lane,
//! because a bus runs one transaction at a time anyway, so a slow bus can't
//! delay another. The caller waits with a deadline: if a driver hangs, the
//! caller gets its answer on time and the lane is abandoned and replaced.
//!
//! A call is hung when it has had its deadline of time in which it could have run and has not
//! returned. Time the lane's thread spent runnable but waiting for a CPU does not count: when the
//! wall deadline passes, the caller samples that thread's run-queue wait (the kernel's schedstat)
//! over one short window, and while it grows the deadline is extended by the growth. The kernel
//! adds a wait to that count only when the thread next gets a CPU, so a thread that waited the
//! whole window shows none yet: one that is runnable (its state `R`) and got no CPU time in the
//! window is taken as waiting for the whole window. A thread asleep in its driver (a syscall that
//! never returns, a lock, a device that never answers) and a thread that runs and doesn't return
//! accrue none, and are hung one window after the deadline. Past [`CAP_FACTOR`] times the deadline
//! the call is hung whatever the wait says. Nothing is read while a call is inside its deadline.
//! A caller queued behind another's work on the lane waits by the same rule: the lane's thread
//! waiting for a CPU does not use up the queued caller's deadline either. A lane thread in a call
//! on another lane (a driver calling a device it uses) is asleep waiting for that lane, so the
//! counts of the lanes it is in a call on are taken with its own. And the caller is starved too:
//! when it looks later than it asked to, the time it could not run is time this process was not
//! let run (a lane thread asleep on a lock held by a starved thread, say), and the deadline is
//! extended by that lateness. On time, as on a machine with room, it adds nothing.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use lemnos_core::{CallerId, MethodId, Result};

use crate::host::{CallWork, TickWork};

/// What a lane runs: reads `args`, fills `reply`, and returns the reply's length.
pub(crate) enum Work {
    /// A driver call. The common case, and the one that must not allocate.
    Call(CallWork),
    /// A driver's tick. Also must not allocate.
    Tick(TickWork),
    Once(OnceWork),
}

type OnceWork = Box<dyn FnOnce(&[u8], &mut [u8]) -> Result<usize> + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneError {
    /// The work didn't finish in time. The lane is stuck, so replace it.
    Deadline,
    /// Other work held the lane for the whole wait. This work never started. What held it last,
    /// when the lane knows.
    Busy(Option<Holder>),
    /// The thread couldn't be started.
    Spawn,
}

/// How long a work waited for its lane and ran on it (see [`Lane::run_timed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct LaneTimes {
    pub(crate) waited: Duration,
    pub(crate) ran: Duration,
}

/// What a lane is running, so a caller refused for a busy lane can be told what held it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holder {
    /// The device's tick, by its index.
    Tick { device: u32 },
    /// A method of the device, and its caller.
    Call {
        device: u32,
        method: MethodId,
        caller: CallerId,
    },
    /// The host's own work: a bind, a teardown, a caller's leaving.
    Host,
}

impl Work {
    fn holder(&self) -> Holder {
        match self {
            Self::Call(call) => call.holder(),
            Self::Tick(tick) => tick.holder(),
            Self::Once(_) => Holder::Host,
        }
    }
}

/// A work waiting for the lane thread, with the buffers it runs with and the thread to wake when
/// it ends.
struct Queued {
    ticket: u64,
    work: Work,
    args: Vec<u8>,
    reply: Vec<u8>,
    reply_len: usize,
    waiter: Thread,
}

/// A finished work not yet collected by its caller.
struct Done {
    ticket: u64,
    result: Result<usize>,
    args: Vec<u8>,
    reply: Vec<u8>,
    began: Instant,
    ran: Duration,
}

#[derive(Default)]
struct State {
    /// Works waiting for the lane thread, in the order they were asked: it takes the next as soon
    /// as one ends, without waiting for anyone to wake.
    queue: VecDeque<Queued>,
    /// Finished works not yet collected by their callers.
    done: Vec<Done>,
    /// Buffers collected and free for the next work, its arguments' and its reply's: no work
    /// allocates one once the lane has had as many works in hand at once as it will. Each stays what
    /// it was, so a reply's only ever grows: one used for arguments is cut short, and would be
    /// filled with zeros again for each reply after it.
    spare: Vec<(Vec<u8>, Vec<u8>)>,
    /// The ticket the next work gets.
    next_ticket: u64,
    /// The work the lane thread is running: its ticket, its caller's thread, and when it began.
    running: Option<(u64, Thread, Instant)>,
    /// The lane thread is running a work.
    busy: bool,
    /// The lane thread is waiting on `work_ready` for a work.
    idle: bool,
    stop: bool,
    /// What `busy` is for.
    holder: Option<Holder>,
}

/// A caller's deadline is its timed wait for its work to end, and the wait takes `state` again
/// before it returns: the deadline holds only while nothing that can block runs under `state`. So
/// only bookkeeping runs under it (queueing work, storing its result, waking the other side), and
/// the driver's call or tick always runs with it released. Keep it so: anything under `state` that
/// could wait, on a driver, a file or another lock, would make every deadline on the lane wait
/// with it (`a_holder_of_the_lanes_mutex_stops_the_callers_deadline_with_it`).
///
/// Works queue in the order they are asked and the lane thread runs them back to back: handing the
/// lane from one work to the next wakes nobody. Each wake is targeted: `work_ready` wakes the lane
/// thread only when it is idle and work arrives, and a work's caller is unparked only when its own
/// work ends (or the lane is given up).
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    work_ready: Condvar,
    /// The lane thread's own counts, once it has opened them.
    counts: Mutex<Option<Arc<dyn RunWait>>>,
    /// The lane this lane's thread is in a call on, while it is.
    inner: Mutex<Option<Arc<Shared>>>,
    /// How many times the lane thread returned from waiting for work (test-only).
    #[cfg(test)]
    worker_wakes: std::sync::atomic::AtomicU64,
}

fn held<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

thread_local! {
    /// The lane whose thread this is: none on any other thread.
    static ON_LANE: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

/// While a lane's thread is in a call on another lane, that lane is its `inner`.
struct Within {
    outer: Option<Arc<Shared>>,
    before: Option<Arc<Shared>>,
}

impl Within {
    fn enter(lane: &Arc<Shared>) -> Self {
        let outer = ON_LANE.with(|on| on.borrow().clone());
        let before = outer
            .as_ref()
            .and_then(|outer| held(&outer.inner).replace(Arc::clone(lane)));
        Self { outer, before }
    }
}

impl Drop for Within {
    fn drop(&mut self) {
        if let Some(outer) = &self.outer {
            *held(&outer.inner) = self.before.take();
        }
    }
}

/// How many lanes deep a chain of calls is followed.
const CHAIN: usize = 4;

/// The counts of `shared`'s thread and of the lanes it is in a call on, summed, and the lane it
/// is in a call on now (its address, 0 for none). `None` when its own counts can't be read.
fn chain(shared: &Shared) -> Option<(Count, usize)> {
    let mut sum = held(&shared.counts).clone()?.count()?;
    let mut next = held(&shared.inner).clone();
    let id = next.as_ref().map_or(0, |lane| Arc::as_ptr(lane) as usize);
    for _ in 0..CHAIN {
        let Some(lane) = next else {
            break;
        };
        if let Some(count) = held(&lane.counts).clone().and_then(|counts| counts.count()) {
            sum.ran_ns = sum.ran_ns.saturating_add(count.ran_ns);
            sum.waited_ns = sum.waited_ns.saturating_add(count.waited_ns);
            sum.runnable |= count.runnable;
        }
        next = held(&lane.inner).clone();
    }
    Some((sum, id))
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A call is hung past this many times its deadline of wall time, however long its thread waited
/// for a CPU: a machine starved to a standstill still reports. 16 s at the default 2 s.
pub(crate) const CAP_FACTOR: u32 = 8;

/// The window a starved call's run-queue wait is sampled over, as a fraction of its deadline: the
/// most a hang is reported after its deadline (250 ms at the default 2 s).
const SAMPLE_DIVISOR: u32 = 8;

/// The least a starved call is extended by, so a thread waiting a little at a time is not sampled
/// in a busy loop.
const LEAST_EXTENSION: Duration = Duration::from_millis(1);

/// A lane thread's counts at one moment, as the kernel keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Count {
    /// Time on a CPU, in nanoseconds.
    pub(crate) ran_ns: u64,
    /// Time runnable and waiting for a CPU, in nanoseconds, up to its last time on a CPU.
    pub(crate) waited_ns: u64,
    /// Whether it is runnable now (state `R`: on a CPU or waiting for one). `false` when the state
    /// can't be read, so an unread state never gives more time.
    pub(crate) runnable: bool,
}

/// A lane thread's counts: `None` when they can't be read.
pub(crate) trait RunWait: Send + Sync {
    fn count(&self) -> Option<Count>;
}

/// The lane thread's own `/proc/thread-self/schedstat` and `/proc/thread-self/stat`, opened by
/// that thread when it starts (an open file stays its, whichever thread reads it). Schedstat's
/// fields 1 and 2 are its time on a CPU and its time waiting for one; stat's third field is its
/// state. Each is read with one pread into a fixed buffer: no path built, nothing allocated.
struct Schedstat {
    schedstat: File,
    stat: Option<File>,
}

impl Schedstat {
    fn open_own() -> Option<Self> {
        let schedstat = File::open("/proc/thread-self/schedstat").ok()?;
        let stat = File::open("/proc/thread-self/stat").ok();
        Some(Self { schedstat, stat })
    }
}

/// Whether a `stat` line's state is `R`. The state follows the name, which is in parentheses and
/// may itself hold `)`: it is the first field after the last `)`.
fn runnable_in(stat: &[u8]) -> bool {
    let Some(end) = stat.iter().rposition(|&b| b == b')') else {
        return false;
    };
    stat.get(end + 1..)
        .and_then(|rest| rest.iter().find(|b| !b.is_ascii_whitespace()))
        == Some(&b'R')
}

impl RunWait for Schedstat {
    fn count(&self) -> Option<Count> {
        let mut buf = [0u8; 96];
        let n = self.schedstat.read_at(&mut buf, 0).ok()?;
        let text = core::str::from_utf8(buf.get(..n)?).ok()?;
        let mut fields = text.split_ascii_whitespace();
        let ran_ns = fields.next()?.parse().ok()?;
        let waited_ns = fields.next()?.parse().ok()?;
        // The pid, a name of at most 15 bytes in parentheses, and the state: well inside 64 bytes.
        let mut line = [0u8; 64];
        let runnable = self
            .stat
            .as_ref()
            .and_then(|stat| stat.read_at(&mut line, 0).ok())
            .and_then(|n| line.get(..n))
            .is_some_and(runnable_in);
        Some(Count {
            ran_ns,
            waited_ns,
            runnable,
        })
    }
}

/// Whether the host has said that a lane's run-queue wait can't be read (said once).
static UNREADABLE_SAID: AtomicBool = AtomicBool::new(false);

fn say_unreadable() {
    if !UNREADABLE_SAID.swap(true, Ordering::Relaxed) {
        crate::host::warn(|| {
            "a lane thread's run-queue wait (/proc/thread-self/schedstat) can't be read: a call is hung at its wall deadline, however long it waited for a CPU".to_string()
        });
    }
}

pub(crate) struct Lane {
    shared: Arc<Shared>,
}

/// Where a call past its wall deadline stands.
enum Past {
    /// Its thread waited for a CPU: wait on, until this.
    Extended(Instant),
    /// It is hung.
    Hung,
}

fn serve(shared: &Shared) {
    let mut state = shared.lock();
    loop {
        let next = loop {
            if state.stop {
                return;
            }
            if let Some(next) = state.queue.pop_front() {
                break next;
            }
            state.idle = true;
            state = shared
                .work_ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            state.idle = false;
            #[cfg(test)]
            shared.worker_wakes.fetch_add(1, Ordering::Relaxed);
        };
        let Queued {
            ticket,
            work,
            args,
            mut reply,
            reply_len,
            waiter,
        } = next;
        let began = Instant::now();
        state.busy = true;
        state.holder = Some(work.holder());
        state.running = Some((ticket, waiter, began));
        drop(state);

        let result = match work {
            Work::Call(call) => call.run(&args, &mut reply[..reply_len]),
            Work::Tick(tick) => tick.run(),
            Work::Once(once) => once(&args, &mut reply[..reply_len]),
        };
        let ran = began.elapsed();

        state = shared.lock();
        state.busy = false;
        state.holder = None;
        state.done.push(Done {
            ticket,
            result,
            args,
            reply,
            began,
            ran,
        });
        if let Some((_, waiter, _)) = state.running.take() {
            waiter.unpark();
        }
    }
}

impl Lane {
    pub(crate) fn spawn(name: String, stack: usize) -> core::result::Result<Self, LaneError> {
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let (opened, own) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name(name)
            .stack_size(stack)
            .spawn(move || {
                ON_LANE.with(|on| *on.borrow_mut() = Some(Arc::clone(&worker)));
                let _ = opened.send(Schedstat::open_own());
                serve(&worker);
            })
            .map_err(|_| LaneError::Spawn)?;
        let counts = own.recv().ok().flatten();
        if counts.is_none() {
            say_unreadable();
        }
        *held(&shared.counts) = counts.map(|c| Arc::new(c) as Arc<dyn RunWait>);
        Ok(Self { shared })
    }

    /// The wait is past its wall deadline at `now`. `sample` is the counts read at the last check,
    /// when, and the lane the thread was in a call on (`None` at the first). Hung when the counts
    /// can't be read, the call is past `cap`, or the thread (with the lanes it is in a call on)
    /// neither waited for a CPU over the last window, nor sat runnable through it without a turn,
    /// nor moved on to another lane's call; else extended by the time it waited.
    fn past(
        &self,
        sample: &mut Option<(Instant, Count, usize)>,
        now: Instant,
        asked: Instant,
        cap: Instant,
        deadline: Duration,
    ) -> Past {
        if now >= cap {
            return Past::Hung;
        }
        // How much later than `asked` the caller got to look: time it was not let run.
        let late = now.saturating_duration_since(asked);
        let Some((count, on)) = chain(&self.shared) else {
            // A lane given up has no thread to read once its call returns: that is no news of
            // the kernel's counts.
            if held(&self.shared.counts).is_some() && !self.shared.lock().stop {
                say_unreadable();
            }
            return Past::Hung;
        };
        let waited = match sample.replace((now, count, on)) {
            // The first check: one window to see whether the thread is waiting for a CPU.
            None => deadline / SAMPLE_DIVISOR,
            // It finished a call on another lane, or began one: it is getting on.
            Some((at, _, was)) if was != on => now.saturating_duration_since(at),
            Some((_, before, _)) if count.waited_ns > before.waited_ns => {
                Duration::from_nanos(count.waited_ns - before.waited_ns)
            }
            // No turn on a CPU all window and runnable now: it waited the whole window, which
            // the kernel counts only at its next turn.
            Some((at, before, _)) if count.runnable && count.ran_ns == before.ran_ns => {
                now.saturating_duration_since(at)
            }
            Some(_) => Duration::ZERO,
        };
        let more = waited.max(late);
        if more < LEAST_EXTENSION {
            return Past::Hung;
        }
        Past::Extended(now.checked_add(more).map_or(cap, |to| to.min(cap)))
    }

    /// Runs `work` on the lane and copies its reply into `reply`.
    pub(crate) fn run(
        &self,
        args: &[u8],
        reply: &mut [u8],
        deadline: Duration,
        work: Work,
    ) -> core::result::Result<Result<usize>, LaneError> {
        self.run_timed(args, reply, deadline, work, &mut LaneTimes::default())
    }

    /// [`Lane::run`], saying in `times` how long the work waited for the lane and how long it ran.
    /// A work refused for a busy lane waited its whole time and ran none; a work past its deadline
    /// ran from when it took the lane.
    pub(crate) fn run_timed(
        &self,
        args: &[u8],
        reply: &mut [u8],
        deadline: Duration,
        work: Work,
        times: &mut LaneTimes,
    ) -> core::result::Result<Result<usize>, LaneError> {
        let _within = Within::enter(&self.shared);
        let start = Instant::now();
        let mut until = start + deadline;
        let cap = start + deadline.saturating_mul(CAP_FACTOR);
        let mut sample = None;
        let shared = &*self.shared;
        let mut state = shared.lock();

        // A lane given up (its call judged hung) never serves again: work asked of it is refused
        // at once, and never judged by that lane's thread, which ends when its call returns.
        if state.stop {
            return Err(LaneError::Busy(state.holder));
        }
        let ticket = state.next_ticket;
        state.next_ticket = ticket.wrapping_add(1);
        let (mut kept_args, mut kept_reply) = state.spare.pop().unwrap_or_default();
        kept_args.clear();
        kept_args.extend_from_slice(args);
        if kept_reply.len() < reply.len() {
            kept_reply.resize(reply.len(), 0);
        }
        // Behind other work, it runs after all of it, in turn: work asked later, even by the
        // thread whose work just ended, runs after this.
        state.queue.push_back(Queued {
            ticket,
            work,
            args: kept_args,
            reply: kept_reply,
            reply_len: reply.len(),
            waiter: thread::current(),
        });
        if state.idle {
            state.idle = false;
            shared.work_ready.notify_one();
        }

        // Queued behind other work, the lane's thread waiting for a CPU does not use this deadline
        // up either. Past it, by the same rule, this work never starts. Once it runs, it is hung
        // by the same rule past its deadline.
        loop {
            if let Some(at) = state.done.iter().position(|done| done.ticket == ticket) {
                let done = state.done.swap_remove(at);
                times.ran = done.ran;
                times.waited = done.began.saturating_duration_since(start);
                if let Ok(n) = done.result
                    && let Some(from) = done.reply.get(..n)
                    && let Some(to) = reply.get_mut(..n)
                {
                    to.copy_from_slice(from);
                }
                state.spare.push((done.args, done.reply));
                return Ok(done.result);
            }
            let queued = state.queue.iter().position(|q| q.ticket == ticket);
            if let Some(at) = queued
                && state.stop
            {
                return Err(Self::withdraw(&mut state, at, start, times));
            }
            let now = Instant::now();
            let mut left = until.saturating_duration_since(now);
            if left.is_zero() {
                // The read runs with the lane's mutex released (only bookkeeping runs under it).
                drop(state);
                let past = self.past(&mut sample, now, until, cap, deadline);
                state = shared.lock();
                if state.done.iter().any(|done| done.ticket == ticket) {
                    continue;
                }
                match past {
                    Past::Extended(to) => {
                        until = to;
                        left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            continue;
                        }
                    }
                    Past::Hung => {
                        let queued = state.queue.iter().position(|q| q.ticket == ticket);
                        // Behind other work all its time: it never started, and is refused.
                        if let Some(at) = queued
                            && state.busy
                        {
                            return Err(Self::withdraw(&mut state, at, start, times));
                        }
                        // Not behind any work, yet not taken: the lane thread is the one not
                        // getting on, as if this work had taken the lane and hung.
                        if let Some(at) = queued {
                            let _ = Self::withdraw(&mut state, at, start, times);
                        }
                        // This work is running and hung. Whatever the driver is doing, this lane
                        // never serves again, and the work queued behind it is told so now.
                        let began = state.running.as_ref().map(|(_, _, began)| *began);
                        state.stop = true;
                        shared.work_ready.notify_one();
                        for queued in &state.queue {
                            queued.waiter.unpark();
                        }
                        times.waited = began.map_or(Duration::ZERO, |b| b.duration_since(start));
                        times.ran = began.map_or(Duration::ZERO, |b| b.elapsed());
                        return Err(LaneError::Deadline);
                    }
                }
            }
            drop(state);
            thread::park_timeout(left);
            state = shared.lock();
        }
    }

    /// Takes the queued work at `at` back: it never started. Its buffers go back to the spares.
    fn withdraw(state: &mut State, at: usize, start: Instant, times: &mut LaneTimes) -> LaneError {
        if let Some(queued) = state.queue.remove(at) {
            state.spare.push((queued.args, queued.reply));
        }
        times.waited = start.elapsed();
        LaneError::Busy(state.holder)
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.stop = true;
        self.shared.work_ready.notify_one();
        for queued in &state.queue {
            queued.waiter.unpark();
        }
        if let Some((_, waiter, _)) = &state.running {
            waiter.unpark();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// A stand-in for the kernel's counts: each read adds `step` ns to the wait (0: a thread that
    /// never waits for a CPU) and `ran_step` ns to the time on a CPU, reports `runnable` as the
    /// state, and counts the reads. `None` when unreadable.
    struct Fake {
        n: AtomicU64,
        step: u64,
        ran_step: u64,
        runnable: bool,
        readable: bool,
        reads: Arc<AtomicU64>,
    }

    impl RunWait for Fake {
        fn count(&self) -> Option<Count> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let n = self.n.fetch_add(1, Ordering::Relaxed) + 1;
            self.readable.then(|| Count {
                ran_ns: n * self.ran_step,
                waited_ns: n * self.step,
                runnable: self.runnable,
            })
        }
    }

    fn lane_fake(
        step: u64,
        ran_step: u64,
        runnable: bool,
        readable: bool,
    ) -> (Lane, Arc<AtomicU64>) {
        let lane = Lane::spawn("lane-test".into(), 256 * 1024).unwrap();
        let reads = Arc::new(AtomicU64::new(0));
        *held(&lane.shared.counts) = Some(Arc::new(Fake {
            n: AtomicU64::new(0),
            step,
            ran_step,
            runnable,
            readable,
            reads: Arc::clone(&reads),
        }));
        (lane, reads)
    }

    fn lane_with(step: u64, readable: bool) -> (Lane, Arc<AtomicU64>) {
        lane_fake(step, 0, false, readable)
    }

    fn sleeping(d: Duration) -> Work {
        Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
            thread::sleep(d);
            Ok(0)
        }))
    }

    const DEADLINE: Duration = Duration::from_millis(80);

    /// A thread asleep in its driver accrues no run-queue wait: hung one sample window after the
    /// deadline, as before but for that window.
    #[test]
    fn a_call_asleep_past_its_deadline_is_hung_one_window_after_it() {
        let (lane, _) = lane_with(0, true);
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(Duration::from_secs(5)));
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(took >= DEADLINE, "{took:?}");
        assert!(
            took < DEADLINE + DEADLINE / SAMPLE_DIVISOR + Duration::from_millis(400),
            "hung only after {took:?}"
        );
    }

    /// A thread that waits for a CPU (each window's wait grows by the window) is not hung: its
    /// call is waited for past the wall deadline, and its answer comes back.
    #[test]
    fn a_call_whose_thread_waits_for_a_cpu_is_waited_for() {
        let window = (DEADLINE / SAMPLE_DIVISOR).as_nanos() as u64;
        let (lane, _) = lane_with(window, true);
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(DEADLINE * 3));
        assert_eq!(got, Ok(Ok(0)));
    }

    /// However long the thread waits for a CPU, the call is hung at the cap.
    #[test]
    fn a_starved_call_is_hung_at_the_cap() {
        let window = (DEADLINE / SAMPLE_DIVISOR).as_nanos() as u64;
        let (lane, _) = lane_with(window * 4, true);
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(Duration::from_secs(30)));
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        let cap = DEADLINE * CAP_FACTOR;
        assert!(took >= cap, "hung at {took:?}, before the cap {cap:?}");
        assert!(took < cap + Duration::from_millis(500), "hung at {took:?}");
    }

    /// When the wait can't be read, the wall deadline holds, as before: never more time unseen.
    #[test]
    fn an_unreadable_wait_keeps_the_wall_deadline() {
        let (lane, _) = lane_with(1_000_000_000, false);
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(Duration::from_secs(5)));
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(took < DEADLINE + Duration::from_millis(400), "{took:?}");
    }

    /// Calls inside their deadline read nothing.
    #[test]
    fn calls_inside_their_deadline_read_nothing() {
        let (lane, reads) = lane_with(0, true);
        for _ in 0..200 {
            let work = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
            assert_eq!(
                lane.run(&[], &mut [], Duration::from_secs(5), work),
                Ok(Ok(0))
            );
        }
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }

    /// The real counts: a lane opens its own schedstat and stat when it starts. Idle, waiting for
    /// work, its thread is asleep (not runnable); running a call that spins, it is runnable and its
    /// time on a CPU grows. (That its wait grows under starvation is the CPU-quota proof's.)
    #[test]
    fn a_lane_reads_its_own_counts_and_state() {
        let lane = Arc::new(Lane::spawn("lane-test".into(), 256 * 1024).unwrap());
        let counts = held(&lane.shared.counts)
            .clone()
            .expect("the lane opened its counts");
        // Just started, it may still be on its way to waiting for work.
        let asleep = (0..200).any(|_| {
            thread::sleep(Duration::from_millis(10));
            matches!(
                counts.count(),
                Some(Count {
                    runnable: false,
                    ..
                })
            )
        });
        assert!(asleep, "an idle lane thread never read as asleep");

        let spin = Arc::new(AtomicBool::new(true));
        let caller = {
            let (lane, spin) = (Arc::clone(&lane), Arc::clone(&spin));
            thread::spawn(move || {
                let work = Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
                    while spin.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                    Ok(0)
                }));
                lane.run(&[], &mut [], Duration::from_secs(60), work)
            })
        };
        let wait = held(&lane.shared.counts).clone().unwrap();
        let first = wait.count().unwrap();
        // Spinning, it is runnable at every look and its time on a CPU grows.
        let spun = (0..200).any(|_| {
            thread::sleep(Duration::from_millis(10));
            let now = wait.count().unwrap();
            now.runnable && now.ran_ns > first.ran_ns
        });
        spin.store(false, Ordering::Relaxed);
        assert_eq!(caller.join().unwrap(), Ok(Ok(0)));
        assert!(
            spun,
            "a spinning lane thread never read as runnable with time on a CPU"
        );
    }

    /// The state is the first field after the last `)`: a name holding `)` doesn't hide it.
    #[test]
    fn the_state_is_read_after_the_name() {
        assert!(runnable_in(b"4242 (lane-0) R 1 4242"));
        assert!(!runnable_in(b"4242 (lane-0) S 1 4242"));
        assert!(!runnable_in(b"4242 (a) R) S 1 4242"));
        assert!(runnable_in(b"4242 (a) S) R 1 4242"));
        assert!(!runnable_in(b"4242 (lane-0"));
        assert!(!runnable_in(b""));
    }

    /// A thread runnable through the whole window without a turn has waited it all, though the
    /// kernel adds that wait only at its next turn: it is waited for, and its answer comes back.
    #[test]
    fn a_thread_runnable_without_a_turn_all_window_is_waited_for() {
        let (lane, _) = lane_fake(0, 0, true, true);
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(DEADLINE * 3));
        assert_eq!(got, Ok(Ok(0)));
    }

    /// A thread that runs (its time on a CPU grows) and never waits is a call that runs and does
    /// not return, runnable or not: hung one window after its deadline.
    #[test]
    fn a_thread_that_runs_and_never_waits_is_hung_one_window_after_its_deadline() {
        let window = (DEADLINE / SAMPLE_DIVISOR).as_nanos() as u64;
        let (lane, _) = lane_fake(0, window, true, true);
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(Duration::from_secs(5)));
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(
            took < DEADLINE + DEADLINE / SAMPLE_DIVISOR + Duration::from_millis(400),
            "hung only after {took:?}"
        );
    }

    /// A caller that gets to look well after it asked (starved itself) does not judge the call
    /// over the time it could not run: the deadline is extended by its lateness, though the
    /// thread's counts did not move. On time, the same counts are a hang.
    #[test]
    fn a_caller_that_looks_late_extends_by_its_lateness() {
        let (lane, _) = lane_with(0, true);
        let start = Instant::now();
        let asked = start + DEADLINE;
        let cap = start + DEADLINE * CAP_FACTOR;
        let mut sample = None;
        // The first look, on time: one window to see.
        assert!(matches!(
            lane.past(&mut sample, asked, asked, cap, DEADLINE),
            Past::Extended(_)
        ));
        let window = DEADLINE / SAMPLE_DIVISOR;
        // Unmoved counts and on time: hung.
        let mut on_time = sample;
        assert!(matches!(
            lane.past(&mut on_time, asked + window, asked + window, cap, DEADLINE),
            Past::Hung
        ));
        // Unmoved counts, but 200 ms late: extended by the 200 ms.
        let late = Duration::from_millis(200);
        let now = asked + window + late;
        match lane.past(&mut sample, now, asked + window, cap, DEADLINE) {
            Past::Extended(to) => assert_eq!(to, now + late),
            Past::Hung => panic!("a late look judged the call hung"),
        }
        // Late past the cap: hung, however late.
        assert!(matches!(
            lane.past(&mut sample, cap, asked, cap, DEADLINE),
            Past::Hung
        ));
    }

    /// Runs `first` on `lane` from another thread and, once it holds the lane, queues a quick call
    /// behind it: the queued call's answer and how long it took.
    fn queued_behind(
        lane: &Arc<Lane>,
        first: Work,
    ) -> (core::result::Result<Result<usize>, LaneError>, Duration) {
        let holder = {
            let lane = Arc::clone(lane);
            thread::spawn(move || lane.run(&[], &mut [], Duration::from_secs(60), first))
        };
        while !lane.shared.lock().busy {
            thread::yield_now();
        }
        let start = Instant::now();
        let quick = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(7)));
        let got = lane.run(&[], &mut [], DEADLINE, quick);
        let took = start.elapsed();
        drop(holder);
        (got, took)
    }

    /// A call whose work is a call on another lane: the inner call has its own long deadline, so
    /// only the outer one is judged.
    fn calling(inner: &Arc<Lane>, work: Work) -> Work {
        let inner = Arc::clone(inner);
        Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
            match inner.run(&[], &mut [], Duration::from_secs(60), work) {
                Ok(answer) => answer,
                Err(_) => Err(lemnos_core::Status::IO),
            }
        }))
    }

    /// A lane thread in a call on another lane is asleep, waiting for it: while that lane's
    /// thread waits for a CPU, the outer call is waited for too, and its answer comes back.
    #[test]
    fn a_call_waiting_on_a_starved_lane_is_waited_for() {
        let (outer, _) = lane_with(0, true);
        let (inner, _) = lane_fake(0, 0, true, true);
        let work = calling(&Arc::new(inner), sleeping(DEADLINE * 3));
        assert_eq!(outer.run(&[], &mut [], DEADLINE, work), Ok(Ok(0)));
    }

    /// A lane thread in a call on another lane whose call is hung (asleep, no wait for a CPU) is
    /// hung with it, one window after its own deadline.
    #[test]
    fn a_call_waiting_on_a_hung_lane_is_hung_one_window_after_its_deadline() {
        let (outer, _) = lane_with(0, true);
        let (inner, _) = lane_with(0, true);
        let work = calling(&Arc::new(inner), sleeping(Duration::from_secs(5)));
        let start = Instant::now();
        let got = outer.run(&[], &mut [], DEADLINE, work);
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(
            took < DEADLINE + DEADLINE / SAMPLE_DIVISOR + Duration::from_millis(400),
            "hung only after {took:?}"
        );
    }

    /// Queued behind work on a lane whose thread is waiting for a CPU, a call is not refused at
    /// its wall deadline: it waits its turn, and is served.
    #[test]
    fn a_call_queued_behind_a_starved_lane_is_served() {
        let window = (DEADLINE / SAMPLE_DIVISOR).as_nanos() as u64;
        let (lane, _) = lane_with(window, true);
        let (got, _) = queued_behind(&Arc::new(lane), sleeping(DEADLINE * 3));
        assert_eq!(got, Ok(Ok(7)));
    }

    /// Queued behind a call that is hung (asleep, no wait for a CPU), a call is refused one window
    /// after its deadline: the queue never outlasts a real hang.
    #[test]
    fn a_call_queued_behind_a_hung_call_is_refused_one_window_after_its_deadline() {
        let (lane, _) = lane_with(0, true);
        let (got, took) = queued_behind(&Arc::new(lane), sleeping(Duration::from_secs(5)));
        // The refusal names what held the lane: here the host's own kind of work.
        assert_eq!(got.err(), Some(LaneError::Busy(Some(Holder::Host))));
        assert!(took >= DEADLINE, "refused at {took:?}");
        assert!(
            took < DEADLINE + DEADLINE / SAMPLE_DIVISOR + Duration::from_millis(400),
            "refused only after {took:?}"
        );
    }

    /// A call queued behind a call judged hung is refused when the lane is given up, not at its own
    /// deadline: the lane never serves again. With the real counts, the queued call is not judged
    /// by reading the given-up lane's thread, which has exited once its call returned (train 31's
    /// "can't be read" line came from such a read).
    #[test]
    fn a_call_queued_on_a_lane_given_up_is_refused_when_the_lane_is_given_up() {
        let lane = Arc::new(Lane::spawn("lane-test".into(), 256 * 1024).unwrap());
        let (release, gate) = mpsc::channel::<()>();
        let stuck = {
            let lane = Arc::clone(&lane);
            thread::spawn(move || {
                let work = Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
                    let _ = gate.recv();
                    Ok(0)
                }));
                lane.run(&[], &mut [], DEADLINE, work)
            })
        };
        while !lane.shared.lock().busy {
            thread::yield_now();
        }
        let queued_deadline = Duration::from_secs(3);
        let queued = {
            let lane = Arc::clone(&lane);
            thread::spawn(move || {
                let quick = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(7)));
                let got = lane.run(&[], &mut [], queued_deadline, quick);
                (got, Instant::now())
            })
        };
        let hung = stuck.join().unwrap();
        let given_up = Instant::now();
        assert_eq!(hung.err(), Some(LaneError::Deadline));
        // The stuck call returns and the lane's thread ends.
        release.send(()).unwrap();
        let (got, at) = queued.join().unwrap();
        assert!(
            matches!(got.err(), Some(LaneError::Busy(_))),
            "{:?}",
            got.err()
        );
        let after = at.saturating_duration_since(given_up);
        assert!(
            after < queued_deadline / 2,
            "the queued call was refused {after:?} after the lane was given up, not at once"
        );
    }

    /// The slack a real-count test allows for the caller itself being late to look (a loaded
    /// gate). The decision is made at the deadline or the cap; this only bounds when it is seen.
    const LATE: Duration = Duration::from_secs(5);

    /// A real hang with the kernel's own count: a call that runs and never returns is runnable
    /// the whole time. Unstarved it accrues no run-queue wait and is hung one window after its
    /// deadline; starved (a loaded gate) its wait grows and it is waited for, but never past the
    /// cap. Either way it is reported within the cap.
    #[test]
    fn a_real_call_that_runs_and_never_returns_is_hung_within_the_cap() {
        let lane = Lane::spawn("lane-test".into(), 256 * 1024).unwrap();
        assert!(
            held(&lane.shared.counts).is_some(),
            "the lane opened its schedstat"
        );
        let spin = Arc::new(AtomicBool::new(true));
        let work = {
            let spin = Arc::clone(&spin);
            Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
                while spin.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
                Ok(0)
            }))
        };
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, work);
        let took = start.elapsed();
        spin.store(false, Ordering::Relaxed);
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(took >= DEADLINE, "hung at {took:?}, before its deadline");
        assert!(
            took < DEADLINE * CAP_FACTOR + LATE,
            "a runnable hang reported only after {took:?}"
        );
    }

    /// A real hang asleep in its driver, with the kernel's own count: asleep, the thread accrues
    /// no run-queue wait, so it is hung one window after its deadline, not at the cap.
    #[test]
    fn a_real_call_asleep_is_hung_one_window_after_its_deadline() {
        let lane = Lane::spawn("lane-test".into(), 256 * 1024).unwrap();
        assert!(
            held(&lane.shared.counts).is_some(),
            "the lane opened its schedstat"
        );
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(Duration::from_secs(5)));
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(took >= DEADLINE, "hung at {took:?}, before its deadline");
        assert!(
            took < DEADLINE + DEADLINE / SAMPLE_DIVISOR + LATE,
            "a sleeping hang reported only after {took:?}"
        );
    }

    /// The fallback when the lane could not open its schedstat (a kernel without
    /// CONFIG_SCHED_INFO): no count at all, so the wall deadline holds, as before the rule.
    #[test]
    fn a_lane_without_its_schedstat_keeps_the_wall_deadline() {
        let lane = Lane::spawn("lane-test".into(), 256 * 1024).unwrap();
        *held(&lane.shared.counts) = None;
        let start = Instant::now();
        let got = lane.run(&[], &mut [], DEADLINE, sleeping(Duration::from_secs(5)));
        let took = start.elapsed();
        assert_eq!(got.err(), Some(LaneError::Deadline));
        assert!(took >= DEADLINE, "hung at {took:?}, before its deadline");
        assert!(took < DEADLINE + Duration::from_millis(400), "{took:?}");
    }

    /// The caller's deadline is its timed wait on the lane's condvar, and that wait begins by
    /// taking the lane's mutex. Only the lane's own bookkeeping runs under that mutex, never a
    /// driver's code, so a stuck driver never holds it. A lane thread stopped from outside at the
    /// instant it holds it (a tracer stopping one thread, as a harness may) is another matter: the
    /// caller then waits on the mutex itself, with no bound, and its deadline never comes. This
    /// pins that down, so a harness that stops lane threads knows to stop them only while they
    /// wait for work.
    #[test]
    fn a_holder_of_the_lanes_mutex_stops_the_callers_deadline_with_it() {
        let lane = Arc::new(Lane::spawn("lane-test".into(), 256 * 1024).unwrap());
        // Stands in for the lane thread stopped while it holds the mutex.
        let stopped = lane.shared.lock();
        let (sent, got) = mpsc::channel();
        let caller = {
            let lane = Arc::clone(&lane);
            thread::spawn(move || {
                let work = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
                let answer = lane.run(&[], &mut [], Duration::from_millis(50), work);
                let _ = sent.send(answer);
            })
        };
        assert!(
            got.recv_timeout(Duration::from_millis(500)).is_err(),
            "the call came back while the mutex was held: its 50 ms deadline ran"
        );
        drop(stopped);
        // Let go, the call ends one way or the other: served, or past its deadline.
        let answer = got
            .recv_timeout(Duration::from_secs(10))
            .expect("an answer");
        assert!(
            matches!(answer, Ok(Ok(0)) | Err(LaneError::Deadline)),
            "{answer:?}"
        );
        caller.join().unwrap();
    }

    #[test]
    fn each_call_wakes_the_lane_thread_at_most_once() {
        let lane = Lane::spawn("lane-wake".into(), 256 * 1024).unwrap();
        // Warm up once so the lane thread is parked waiting for work.
        let warm = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
        assert_eq!(
            lane.run(&[], &mut [], Duration::from_secs(2), warm),
            Ok(Ok(0))
        );
        thread::sleep(Duration::from_millis(5));
        lane.shared.worker_wakes.store(0, Ordering::SeqCst);

        const CALLS: u64 = 10_000;
        for _ in 0..CALLS {
            let work = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
            assert_eq!(
                lane.run(&[], &mut [], Duration::from_secs(2), work),
                Ok(Ok(0))
            );
        }
        // Give any spurious wake from the final `busy = false` time to land.
        thread::sleep(Duration::from_millis(5));
        let wakes = lane.shared.worker_wakes.load(Ordering::SeqCst);
        assert!(
            wakes <= CALLS,
            "expected at most 1 worker wake per call: {wakes} wakes for {CALLS} calls"
        );
    }

    #[test]
    fn isolated_and_queued_calls_wake_the_lane_thread_at_most_once_per_call() {
        let lane = Arc::new(Lane::spawn("lane-wake-iso".into(), 256 * 1024).unwrap());
        let warm = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
        assert_eq!(
            lane.run(&[], &mut [], Duration::from_secs(2), warm),
            Ok(Ok(0))
        );
        thread::sleep(Duration::from_millis(5));
        lane.shared.worker_wakes.store(0, Ordering::SeqCst);

        // Spaced calls: the lane thread parks between every call, so a broadcast on `busy = false`
        // would wake it twice per call. Targeted condvars wake it once.
        const SPACED: u64 = 50;
        for _ in 0..SPACED {
            let work = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
            assert_eq!(
                lane.run(&[], &mut [], Duration::from_secs(2), work),
                Ok(Ok(0))
            );
            thread::sleep(Duration::from_micros(200));
        }
        let wakes = lane.shared.worker_wakes.load(Ordering::SeqCst);
        assert!(
            wakes <= SPACED,
            "expected at most 1 worker wake per spaced call: {wakes} wakes for {SPACED} calls"
        );

        // Contended calls: works queued behind a busy lane thread are taken as each ends, without
        // extra wakes on `work_ready`.
        lane.shared.worker_wakes.store(0, Ordering::SeqCst);
        const THREADS: u64 = 4;
        const PER_THREAD: u64 = 50;
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let lane = Arc::clone(&lane);
                thread::spawn(move || {
                    for _ in 0..PER_THREAD {
                        let work = Work::Once(Box::new(|_: &[u8], _: &mut [u8]| Ok(0)));
                        assert_eq!(
                            lane.run(&[], &mut [], Duration::from_secs(5), work),
                            Ok(Ok(0))
                        );
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        thread::sleep(Duration::from_millis(5));
        let wakes = lane.shared.worker_wakes.load(Ordering::SeqCst);
        let total = THREADS * PER_THREAD;
        assert!(
            wakes <= total,
            "expected at most 1 worker wake per contended call: {wakes} wakes for {total} calls"
        );
    }

    #[test]
    fn reply_buffer_keeps_capacity_across_short_and_large_calls() {
        let lane = Lane::spawn("lane-reply".into(), 256 * 1024).unwrap();
        let mut big = vec![0u8; 4096];
        let work = Work::Once(Box::new(|_: &[u8], out: &mut [u8]| {
            assert_eq!(out.len(), 4096);
            out[..4].copy_from_slice(&[1, 2, 3, 4]);
            Ok(4)
        }));
        assert_eq!(
            lane.run(&[], &mut big, Duration::from_secs(2), work),
            Ok(Ok(4))
        );
        assert_eq!(&big[..4], &[1, 2, 3, 4]);

        // Interleave a 0-length call (like a tick): the backing buffer stays allocated and sized.
        let tick = Work::Once(Box::new(|_: &[u8], out: &mut [u8]| {
            assert_eq!(out.len(), 0);
            Ok(0)
        }));
        assert_eq!(
            lane.run(&[], &mut [], Duration::from_secs(2), tick),
            Ok(Ok(0))
        );
        assert!(
            lane.shared
                .lock()
                .spare
                .iter()
                .any(|(_, reply)| reply.len() >= 4096),
            "the large reply buffer is kept, with its capacity"
        );

        // Next large call sees the exact requested slice length and writes fresh bytes cleanly.
        let mut small = [0u8; 8];
        let work2 = Work::Once(Box::new(|_: &[u8], out: &mut [u8]| {
            assert_eq!(out.len(), 8);
            out[..3].copy_from_slice(&[9, 8, 7]);
            Ok(3)
        }));
        assert_eq!(
            lane.run(&[], &mut small, Duration::from_secs(2), work2),
            Ok(Ok(3))
        );
        assert_eq!(&small[..3], &[9, 8, 7]);
    }

    /// A read with a large reply buffer (lemnosd's readers ask with 64 KB for a reading of a few bytes)
    /// costs no more than its own bytes: the lane's reply buffer is filled with zeros once, as it
    /// grows, and never again. What a driver left past its answer is still there at the next call.
    #[test]
    fn a_reply_buffer_is_not_filled_again_for_each_call() {
        let lane = Lane::spawn("lane-reply".into(), 256 * 1024).unwrap();
        let mut reply = vec![0u8; 64 * 1024];
        let mut seen = Vec::new();
        for round in 0..4u8 {
            let (tell, told) = mpsc::channel();
            let work = Work::Once(Box::new(move |_: &[u8], out: &mut [u8]| {
                let _ = tell.send(out[out.len() - 1]);
                out[out.len() - 1] = round + 1;
                Ok(4)
            }));
            let args = 65_536u32.to_le_bytes();
            assert_eq!(
                lane.run(&args, &mut reply, Duration::from_secs(2), work),
                Ok(Ok(4))
            );
            seen.push(told.recv().unwrap());
        }
        assert_eq!(seen, [0, 1, 2, 3], "the buffer was filled again");
    }

    /// A thread that runs work on a lane back to back (a device's tick posted again as soon as it
    /// ends) does not take the lane from a caller already waiting for it: the waiting call runs
    /// before the second work. Before, the second work found the lane free and took it before the
    /// woken caller could, and a device ticking at once again kept a call off its lane until the
    /// call's deadline.
    #[test]
    fn a_waiting_call_runs_before_work_asked_again_by_the_thread_that_just_ran() {
        let lane = Arc::new(Lane::spawn("lane-test".into(), 256 * 1024).unwrap());
        let order = Arc::new(Mutex::new(Vec::new()));
        let (release, gate) = mpsc::channel::<()>();
        let ticker = {
            let (lane, order) = (Arc::clone(&lane), Arc::clone(&order));
            thread::spawn(move || {
                let first = {
                    let order = Arc::clone(&order);
                    Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
                        let _ = gate.recv();
                        order.lock().unwrap().push("first tick");
                        Ok(0)
                    }))
                };
                lane.run(&[], &mut [], DEADLINE, first).unwrap().unwrap();
                // At once again, as a tick due now is posted again as soon as it ends.
                let second = Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
                    order.lock().unwrap().push("second tick");
                    Ok(0)
                }));
                lane.run(&[], &mut [], DEADLINE, second).unwrap().unwrap();
            })
        };
        while !lane.shared.lock().busy {
            thread::yield_now();
        }
        let call = {
            let (lane, order) = (Arc::clone(&lane), Arc::clone(&order));
            thread::spawn(move || {
                let work = Work::Once(Box::new(move |_: &[u8], _: &mut [u8]| {
                    order.lock().unwrap().push("call");
                    Ok(0)
                }));
                lane.run(&[], &mut [], DEADLINE, work).unwrap().unwrap();
            })
        };
        while lane.shared.lock().queue.is_empty() {
            thread::yield_now();
        }
        release.send(()).unwrap();
        ticker.join().unwrap();
        call.join().unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            ["first tick", "call", "second tick"],
            "the waiting call goes before the work asked again"
        );
    }

    /// Callers racing for one lane each get their own reply. The lane is freed as each work ends,
    /// before its caller has copied the reply out, so each reply is kept in its own buffer until
    /// its caller takes it.
    #[test]
    fn callers_racing_for_a_lane_each_get_their_own_reply() {
        let lane = Arc::new(Lane::spawn("lane-test".into(), 256 * 1024).unwrap());
        let callers: Vec<_> = (0u8..4)
            .map(|who| {
                let lane = Arc::clone(&lane);
                thread::spawn(move || {
                    for round in 0u8..200 {
                        let mark = who.wrapping_mul(64).wrapping_add(round);
                        let work = Work::Once(Box::new(move |_: &[u8], reply: &mut [u8]| {
                            reply.fill(mark);
                            Ok(reply.len())
                        }));
                        let mut reply = [0u8; 32];
                        let n = lane.run(&[], &mut reply, DEADLINE, work).unwrap().unwrap();
                        assert_eq!(n, 32);
                        assert!(
                            reply.iter().all(|b| *b == mark),
                            "caller {who} round {round}: {reply:?}"
                        );
                    }
                })
            })
            .collect();
        for caller in callers {
            caller.join().unwrap();
        }
    }
}
