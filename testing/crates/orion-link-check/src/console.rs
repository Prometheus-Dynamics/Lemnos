//! The check's lines from its other threads: what the children say (the daemon, the bridge, the host
//! session, the network peer) and what the stand-in service manager says. Each reader stamps a line
//! the moment it has it, keeps it, and hands it here; one printer thread writes it to standard output.
//! A reader never waits on the console: in QEMU the console is the guest's serial port, which backs
//! up when the host reads it slowly (the machine busy), and a write to it then waits. A reader that
//! printed before it stamped took its stamps late, by as long as the console was backed up, and the
//! link looked silent while it carried traffic (TAIL-CONSOLE-STAMP: the train t49 red, a 10.6 s
//! "silence" across which the daemon's own trace ran on every 20 ms).
//!
//! The printer keeps the largest lag between a line's stamp and its print, said on a failed watch.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

enum Message {
    Line(Instant, String),
    /// Answered once every line handed before it is written.
    Drained(SyncSender<()>),
}

static PRINTER: OnceLock<Mutex<Sender<Message>>> = OnceLock::new();
/// The largest lag since the last [`lag_mark`], in microseconds.
static LAG_US: AtomicU64 = AtomicU64::new(0);

fn printer() -> &'static Mutex<Sender<Message>> {
    PRINTER.get_or_init(|| {
        let (sender, receiver) = channel();
        std::thread::spawn(move || print(&receiver));
        Mutex::new(sender)
    })
}

fn print(receiver: &Receiver<Message>) {
    for message in receiver {
        match message {
            Message::Line(at, line) => {
                let _ = writeln!(std::io::stdout(), "{line}");
                let lag = u64::try_from(at.elapsed().as_micros()).unwrap_or(u64::MAX);
                LAG_US.fetch_max(lag, Ordering::Relaxed);
            }
            Message::Drained(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Hands `line`, stamped `at` by its reader, to the printer. Never waits on the console.
pub fn relay(at: Instant, line: String) {
    let _ = printer()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .send(Message::Line(at, line));
}

/// [`relay`] with the stamp taken now: a line whose time nothing judges.
pub fn say(line: String) {
    relay(Instant::now(), line);
}

/// Waits, up to `within`, until every line handed so far is written: before the check exits.
pub fn drain(within: Duration) {
    let (done, wait) = sync_channel(1);
    let sent = printer()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .send(Message::Drained(done));
    if sent.is_ok() {
        let _ = wait.recv_timeout(within);
    }
}

/// Starts the lag over: [`largest_lag`] counts from here.
pub fn lag_mark() {
    LAG_US.store(0, Ordering::Relaxed);
}

/// The largest lag between a line's stamp and its print since [`lag_mark`].
pub fn largest_lag() -> Duration {
    Duration::from_micros(LAG_US.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::{drain, largest_lag, relay};
    use std::time::{Duration, Instant};

    #[test]
    fn a_relayed_line_keeps_its_stamp_and_is_written_by_the_drain() {
        let at = Instant::now();
        std::thread::sleep(Duration::from_millis(20));
        relay(at, "console test: a line stamped 20 ms ago".to_owned());
        drain(Duration::from_secs(5));
        assert!(largest_lag() >= Duration::from_millis(20));
    }
}
