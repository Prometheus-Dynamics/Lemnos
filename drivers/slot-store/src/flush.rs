//! The durability barrier off the caller's thread.
//!
//! A slot install writes its bay set unsynced, then needs one flush (fdatasync) before the record
//! that names the set. On a loaded host that flush can take far longer than a driver call's
//! deadline, so it does not run on the driver's tick: [`Barrier::start`] hands the flush to one
//! worker thread and [`Barrier::poll`] asks on later ticks whether it has finished. The worker is
//! started once, on the first barrier, and lives with the process; a barrier costs one channel
//! message, not a thread. A flush that fails, or whose job panics, is an error by name; nothing
//! retries it and nothing else stands in for it.

use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::thread;

/// What a barrier runs: a flush of the device that was written, on the worker thread.
pub type Job = Box<dyn FnOnce() -> io::Result<()> + Send>;

struct Request {
    job: Job,
    reply: Sender<io::Result<()>>,
}

/// The worker's inbox, or why it could not be started (kept, so every barrier names the same cause).
static WORKER: OnceLock<Result<Sender<Request>, String>> = OnceLock::new();

fn inbox() -> io::Result<&'static Sender<Request>> {
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Request>();
            thread::Builder::new()
                .name("slot-flush".into())
                .spawn(move || {
                    for Request { job, reply } in rx {
                        let done = std::panic::catch_unwind(AssertUnwindSafe(job))
                            .unwrap_or_else(|_| Err(io::Error::other("the flush panicked")));
                        // The barrier may have been dropped (its install ended): nothing to tell.
                        let _ = reply.send(done);
                    }
                })
                .map(|_| tx)
                .map_err(|e| format!("the flush worker could not start: {e}"))
        })
        .as_ref()
        .map_err(|why| io::Error::other(why.clone()))
}

/// One flush in flight on the worker.
pub struct Barrier {
    reply: mpsc::Receiver<io::Result<()>>,
}

impl Barrier {
    /// Queues `job` on the worker. Returns at once.
    pub fn start(job: Job) -> io::Result<Self> {
        let (reply, answer) = mpsc::channel();
        inbox()?
            .send(Request { job, reply })
            .map_err(|_| io::Error::other("the flush worker is gone"))?;
        Ok(Self { reply: answer })
    }

    /// `Ok(true)` once the flush has finished, `Ok(false)` while it runs, `Err` when it failed.
    /// Never blocks.
    pub fn poll(&mut self) -> io::Result<bool> {
        match self.reply.try_recv() {
            Ok(done) => done.map(|()| true),
            Err(TryRecvError::Empty) => Ok(false),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("the flush worker is gone")),
        }
    }

    /// Waits for the flush to finish without polling. For callers outside ticks.
    pub fn wait(self) -> io::Result<()> {
        self.reply
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("the flush worker is gone")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;
    use std::time::{Duration, Instant};

    /// Polls `barrier` until it is done or failed, or `bound` has passed (`Ok(false)`). The jobs
    /// here that touch no disk use [`IN_PROCESS`].
    fn wait_within(barrier: &mut Barrier, bound: Duration) -> io::Result<bool> {
        let until = Instant::now() + bound;
        loop {
            match barrier.poll()? {
                true => return Ok(true),
                false if Instant::now() >= until => return Ok(false),
                false => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// The bound for a job that runs in process and touches no disk.
    const IN_PROCESS: Duration = Duration::from_secs(5);

    fn wait_for(barrier: &mut Barrier) -> io::Result<bool> {
        wait_within(barrier, IN_PROCESS)
    }

    /// The bound for a real `fdatasync`. A flush on a shared disk has no time bound of its own:
    /// it waits behind every other writer's data and the filesystem's commit, so any short bound
    /// measures the disk and not the code (a gate at load 61 saw one pass 5 s). The test proves
    /// the flush on a dup returns rather than hangs, so the bound is the kernel's own line for a
    /// hung task: `hung_task_timeout_secs` defaults to 120, the time a task blocked in the kernel
    /// is reported hung.
    const REAL_FLUSH: Duration = Duration::from_secs(120);

    /// What a red on a real flush needs to say why: the time it waited, the load, and the device
    /// and filesystem the file is on (from `/proc/self/mountinfo`, the longest mount point that
    /// holds `path`).
    fn flush_context(path: &std::path::Path, waited: Duration) -> String {
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let mut on = None::<(String, String, String)>;
        for line in mounts.lines() {
            let fields: Vec<&str> = line.split(' ').collect();
            let Some(sep) = fields.iter().position(|f| *f == "-") else {
                continue;
            };
            let (Some(point), Some(fstype), Some(source)) =
                (fields.get(4), fields.get(sep + 1), fields.get(sep + 2))
            else {
                continue;
            };
            let holds = path.starts_with(point);
            let longer = on.as_ref().is_none_or(|(p, _, _)| point.len() >= p.len());
            if holds && longer {
                on = Some((point.to_string(), fstype.to_string(), source.to_string()));
            }
        }
        let (point, fstype, source) = on.unwrap_or_default();
        format!(
            "waited {:.1} s; load {}; {} on {source} ({fstype}) mounted at {point}",
            waited.as_secs_f64(),
            load.trim(),
            path.display()
        )
    }

    #[test]
    fn a_barrier_is_pending_until_its_job_returns_then_done() {
        let (release, gate): (Sender<()>, Receiver<()>) = mpsc::channel();
        let mut barrier = Barrier::start(Box::new(move || {
            gate.recv().map_err(|_| io::Error::other("released early"))
        }))
        .unwrap();
        // The job waits for the gate: the barrier stays pending on every poll until it is released.
        for _ in 0..3 {
            assert!(!barrier.poll().unwrap(), "pending before release");
        }
        release.send(()).unwrap();
        assert!(wait_for(&mut barrier).unwrap(), "done after release");
    }

    #[test]
    fn a_failed_flush_is_an_error_by_name_and_not_a_pass() {
        let mut barrier =
            Barrier::start(Box::new(|| Err(io::Error::other("EIO on flush")))).unwrap();
        let err = wait_for(&mut barrier).expect_err("a failed flush must not pass");
        assert!(err.to_string().contains("EIO on flush"), "{err}");
    }

    #[test]
    fn a_panicking_flush_is_an_error_and_the_worker_serves_the_next_barrier() {
        let mut bad = Barrier::start(Box::new(|| panic!("boom"))).unwrap();
        assert!(wait_for(&mut bad).is_err(), "a panic must not pass");
        let mut good = Barrier::start(Box::new(|| Ok(()))).unwrap();
        assert!(
            wait_for(&mut good).unwrap(),
            "the worker outlives a panicking job"
        );
    }

    #[test]
    fn a_flush_red_names_the_wait_the_load_and_the_filesystem() {
        let said = flush_context(&std::env::temp_dir(), Duration::from_millis(1500));
        assert!(said.starts_with("waited 1.5 s; load "), "{said}");
        let fstype = said
            .split_once(" (")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(fstype, _)| fstype);
        assert!(fstype.is_some_and(|f| !f.is_empty()), "{said}");
        assert!(said.contains(" mounted at /"), "{said}");
    }

    #[test]
    fn a_real_fdatasync_on_a_dup_of_the_file_completes() {
        let dir = lemnos_scratch::Scratch::adopt(
            std::env::temp_dir().join(format!("lemnos-flush-{}", std::process::id())),
        );
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("device");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let dup = file.try_clone().unwrap();
        let began = Instant::now();
        let mut barrier = Barrier::start(Box::new(move || dup.sync_data())).unwrap();
        let done = wait_within(&mut barrier, REAL_FLUSH).unwrap();
        assert!(
            done,
            "the flush did not return: {}",
            flush_context(&path, began.elapsed())
        );
        drop(file);
    }
}
