//! The failure rule: never give up, retry after 1 s doubling to 8 s, no
//! automatic off unless a device in the board file opts in (`auto_off_after`).

mod lane;

pub(crate) use lane::{Holder, Lane, LaneError, LaneTimes, Work};

use std::time::Duration;

/// The longest wait between two binds of a device. The failure rule's cap: no setting goes
/// past it, and [`Options::retry_cap`] is held to it wherever it came from.
pub const MAX_RETRY_CAP: Duration = Duration::from_secs(8);

/// How the host treats its drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// How long any one driver call may run, not counting time its lane thread waited for a CPU,
    /// up to 8 times this in wall time (a starved call is still reported then).
    pub call_deadline: Duration,
    /// The wait before the first retry. It doubles with each failure in a row, up to the cap.
    pub retry_first: Duration,
    /// The longest wait. Held to [`MAX_RETRY_CAP`]: a longer one counts as that.
    pub retry_cap: Duration,
    /// Errors in a row that mean a device has gone away and needs rebinding.
    pub error_limit: u32,
    /// Stack of each lane thread.
    pub lane_stack: usize,
    /// The least time between two binds of one device that hints from the backend can bring
    /// about, however many arrive.
    pub hint_gap: Duration,
    /// The shortest period at which a polled reading is read for its subscribers, whatever period
    /// they ask for. A reading with nobody subscribed is not read at all. Held to
    /// [`MIN_READ_FLOOR`]: a shorter one counts as that. See [`Options::read_floor`].
    pub read_floor: Duration,
    /// Whether the start feeds keep-alive devices while it binds the board: after each bind, a
    /// keep-alive device whose tick is due is ticked (see `Host::start_keeping`). The daemon sets it
    /// when the root phase may feed the watchdog across the start (a first start, or a restart of a
    /// daemon that was healthy). Off by default: nothing is fed until the daemon is alive.
    pub feed_keepalive_at_start: bool,
    /// How many restarts of one running driver within [`restart_window`](Self::restart_window)
    /// are taken as a loop: one more than this degrades the device, naming the count, the window
    /// and the last cause, and says so once in the journal. At least 1.
    pub restart_warn: u32,
    /// The window restarts are counted in. The warning clears once a whole window passes without a
    /// restart.
    pub restart_window: Duration,
}

/// The shortest [`Options::read_floor`]: 1 ms, at most a thousand reads a second of one reading.
/// Without a floor a subscriber that asks for the fastest period has the reading read again the
/// moment its last read ended, which spins a thread of the service and the device's bus.
pub const MIN_READ_FLOOR: Duration = Duration::from_millis(1);

impl Default for Options {
    fn default() -> Self {
        Self {
            call_deadline: Duration::from_secs(2),
            retry_first: Duration::from_secs(1),
            retry_cap: MAX_RETRY_CAP,
            error_limit: 5,
            lane_stack: 256 * 1024,
            hint_gap: Duration::from_millis(250),
            read_floor: Duration::from_millis(10),
            feed_keepalive_at_start: false,
            restart_warn: 5,
            restart_window: Duration::from_secs(60),
        }
    }
}

impl Options {
    /// The read floor in force: [`read_floor`](Self::read_floor), never less than
    /// [`MIN_READ_FLOOR`].
    #[must_use]
    pub fn read_floor(&self) -> Duration {
        self.read_floor.max(MIN_READ_FLOOR)
    }

    /// The cap in force: [`retry_cap`](Self::retry_cap), never more than [`MAX_RETRY_CAP`].
    pub(crate) fn cap(&self) -> Duration {
        self.retry_cap.min(MAX_RETRY_CAP)
    }

    /// The wait before retry number `attempt` (0 is the first).
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        let cap = self.cap();
        let doubled = self
            .retry_first
            .checked_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
            .unwrap_or(cap);
        doubled.min(cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_the_cap_and_stays() {
        let options = Options::default();
        let waits: Vec<u64> = (0..7).map(|n| options.backoff(n).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 8, 8, 8]);
        assert_eq!(options.backoff(u32::MAX), Duration::from_secs(8));
    }

    #[test]
    fn a_cap_past_the_rules_is_held_to_it() {
        let options = Options {
            retry_first: Duration::from_secs(5),
            retry_cap: Duration::from_secs(60),
            ..Options::default()
        };
        let waits: Vec<u64> = (0..4).map(|n| options.backoff(n).as_secs()).collect();
        assert_eq!(waits, [5, 8, 8, 8]);
        let shorter = Options {
            retry_first: Duration::from_millis(100),
            retry_cap: Duration::from_millis(400),
            ..Options::default()
        };
        let waits: Vec<u128> = (0..4).map(|n| shorter.backoff(n).as_millis()).collect();
        assert_eq!(waits, [100, 200, 400, 400]);
    }
}
