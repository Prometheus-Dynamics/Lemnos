//! How the daemon's threads wait. The event loop waits for its next due time, a wake or the stop;
//! every other thread that sleeps (the liveness probe) waits only for its time or the stop. A wake
//! is the event loop's alone: it reaches no other thread and no other thread can take it, so a
//! device whose tick finishes does not also run the liveness probe early.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Waits {
    lock: Mutex<()>,
    /// Wakes the threads that wait only for the stop.
    stop: Condvar,
    /// Wakes the event loop: a wake, or the stop.
    wake: Condvar,
    /// A wake arrived while the event loop wasn't waiting. Changed under `lock`.
    woken: AtomicBool,
}

impl Waits {
    fn held(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the event loop's current wait, or its next one if it isn't waiting.
    pub(crate) fn wake(&self) {
        let _held = self.held();
        self.woken.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// The event loop's wait: until `wait` has passed, a wake, or `stopping` says so.
    pub(crate) fn wait_loop(&self, wait: Duration, stopping: impl Fn() -> bool) {
        let held = self.held();
        if !stopping() && !self.woken.swap(false, Ordering::Relaxed) {
            drop(
                self.wake
                    .wait_timeout(held, wait)
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
    }

    /// Any other thread's wait: until `wait` has passed or `stopping` says so. A wake does not
    /// end it.
    pub(crate) fn sleep(&self, wait: Duration, stopping: impl Fn() -> bool) {
        let until = Instant::now() + wait;
        let mut held = self.held();
        while !stopping() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            held = self
                .stop
                .wait_timeout(held, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The stop has been set: ends every wait. Called after `stopping` says so, under the same
    /// lock as each wait's look at it, so no wait that looked before misses it.
    pub(crate) fn stopped(&self) {
        let _held = self.held();
        self.stop.notify_all();
        self.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn a_wake_ends_the_loops_wait_and_no_other() {
        let waits = Arc::new(Waits::default());
        let sleeper = {
            let waits = Arc::clone(&waits);
            thread::spawn(move || {
                let began = Instant::now();
                waits.sleep(Duration::from_millis(300), || false);
                began.elapsed()
            })
        };
        // Wakes while the other thread sleeps: each is the loop's.
        for _ in 0..20 {
            waits.wake();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sleeper.join().unwrap() >= Duration::from_millis(300),
            "a wake did not end the other thread's sleep"
        );
        // And the wake is still the loop's: its wait ends at once.
        let began = Instant::now();
        waits.wait_loop(Duration::from_secs(20), || false);
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "the loop took its wake"
        );
    }

    #[test]
    fn the_stop_ends_every_wait() {
        let waits = Arc::new(Waits::default());
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = |looped: bool| {
            let waits = Arc::clone(&waits);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let stopping = || stop.load(Ordering::Acquire);
                let began = Instant::now();
                if looped {
                    waits.wait_loop(Duration::from_secs(30), stopping);
                } else {
                    waits.sleep(Duration::from_secs(30), stopping);
                }
                began.elapsed()
            })
        };
        let (looping, sleeping) = (waiting(true), waiting(false));
        thread::sleep(Duration::from_millis(50));
        stop.store(true, Ordering::Release);
        waits.stopped();
        assert!(looping.join().unwrap() < Duration::from_secs(20));
        assert!(sleeping.join().unwrap() < Duration::from_secs(20));
    }
}
