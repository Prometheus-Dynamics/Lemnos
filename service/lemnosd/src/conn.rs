//! One client: what's waiting to be written to it. The serving thread does the writing; other
//! threads queue here and wake it.

use std::collections::VecDeque;
use std::io::Write;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use lemnos_core::CallerId;
use lemnos_wire::{Frame, MAX_QUEUED_BYTES, append};

/// Values stop being queued here. Replies have the rest of the room.
const VALUE_LIMIT: usize = 1 << 20;
pub(crate) const OUTBOX_START: usize = 16 * 1024;

/// Wakes the serving thread from another thread.
pub(crate) struct Waker {
    tx: UnixStream,
    armed: AtomicBool,
}

impl Waker {
    pub(crate) const fn new(tx: UnixStream) -> Self {
        Self {
            tx,
            armed: AtomicBool::new(false),
        }
    }

    pub(crate) fn wake(&self) {
        if !self.armed.swap(true, Ordering::SeqCst) {
            // A full socket already holds a wake-up.
            let _ = (&self.tx).write(&[1]);
        }
    }

    /// Lets the next `wake` write again. The serving thread calls this before it looks at the
    /// queues, so nothing queued afterwards goes unnoticed.
    pub(crate) fn clear(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

/// Descriptors to send with the byte at `at`.
pub(crate) struct Attachment {
    pub(crate) at: usize,
    pub(crate) fds: Vec<OwnedFd>,
}

struct Outbox {
    bytes: Vec<u8>,
    /// In byte order, and positions are from the start of `bytes`.
    attachments: VecDeque<Attachment>,
    closed: bool,
}

pub(crate) struct Conn {
    stream: UnixStream,
    outbox: Mutex<Outbox>,
    /// True while `outbox.bytes` is non-empty. Lets the serving thread skip locking idle clients.
    queued: AtomicBool,
    /// Mirrors `outbox.closed` for lock-free checks on the serving thread.
    closed: AtomicBool,
    waker: Arc<Waker>,
    pub(crate) events: AtomicBool,
    /// Subscriptions this client holds.
    pub(crate) subscriptions: Mutex<Vec<u64>>,
    /// Who this client is to a driver.
    pub(crate) id: CallerId,
    /// Drivers have been told this client has gone.
    pub(crate) gone: AtomicBool,
    /// The client agreed to frame starts (`FRAME_STARTS` in the hello's answer): its streams get
    /// start records. Off until the hello.
    pub(crate) starts: AtomicBool,
    /// The client reads health `HELD` (`knows::HELD` in its hello). Off until the hello, and for a
    /// client from before the field: such a client is sent `FAILED` in its place.
    pub(crate) reads_held: AtomicBool,
}

/// The next client's number. Starts above [`CallerId::LOCAL`] and is never reused.
static NEXT_CALLER: AtomicU64 = AtomicU64::new(1);

impl Conn {
    pub(crate) fn new(stream: UnixStream, waker: Arc<Waker>) -> Self {
        Self {
            stream,
            outbox: Mutex::new(Outbox {
                bytes: Vec::with_capacity(OUTBOX_START),
                attachments: VecDeque::new(),
                closed: false,
            }),
            queued: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            waker,
            events: AtomicBool::new(false),
            subscriptions: Mutex::new(Vec::new()),
            id: CallerId(NEXT_CALLER.fetch_add(1, Ordering::Relaxed)),
            gone: AtomicBool::new(false),
            starts: AtomicBool::new(false),
            reads_held: AtomicBool::new(false),
        }
    }

    pub(crate) const fn stream(&self) -> &UnixStream {
        &self.stream
    }

    fn lock(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues an answer on the serving thread, which writes it before it next waits. A client that
    /// lets too many pile up is closed: it isn't reading, and answers can't be dropped.
    pub(crate) fn answer(&self, frame: &Frame<'_>) {
        let mut outbox = self.lock();
        if outbox.closed {
            return;
        }
        if outbox.bytes.len() > MAX_QUEUED_BYTES || append(frame, &mut outbox.bytes).is_err() {
            drop(outbox);
            self.close();
            return;
        }
        self.queued.store(true, Ordering::SeqCst);
    }

    /// Queues an answer carrying descriptors. They close here if the connection has gone.
    pub(crate) fn answer_with_descriptors(&self, frame: &Frame<'_>, fds: Vec<OwnedFd>) {
        let mut outbox = self.lock();
        if outbox.closed {
            return;
        }
        let at = outbox.bytes.len();
        if at > MAX_QUEUED_BYTES || append(frame, &mut outbox.bytes).is_err() {
            drop(outbox);
            self.close();
            return;
        }
        outbox.attachments.push_back(Attachment { at, fds });
        self.queued.store(true, Ordering::SeqCst);
    }

    /// Queues an answer from another thread.
    pub(crate) fn event(&self, frame: &Frame<'_>) {
        self.answer(frame);
        self.waker.wake();
    }

    /// Queues a value, or a job's progress, from another thread, unless this client has fallen
    /// behind: only the newest of either matters.
    pub(crate) fn value(&self, frame: &Frame<'_>) {
        let mut outbox = self.lock();
        if outbox.closed || outbox.bytes.len() > VALUE_LIMIT {
            return;
        }
        if append(frame, &mut outbox.bytes).is_ok() {
            self.queued.store(true, Ordering::SeqCst);
            drop(outbox);
            self.waker.wake();
        }
    }

    /// Whether any bytes are waiting in the outbox.
    pub(crate) fn has_queued(&self) -> bool {
        self.queued.load(Ordering::SeqCst)
    }

    /// Swaps the queued bytes for the empty `sending`, moving their descriptors into
    /// `attachments`. False when nothing is queued.
    pub(crate) fn take_queued(
        &self,
        sending: &mut Vec<u8>,
        attachments: &mut VecDeque<Attachment>,
    ) -> bool {
        let mut outbox = self.lock();
        if outbox.bytes.is_empty() {
            self.queued.store(false, Ordering::Release);
            return false;
        }
        core::mem::swap(&mut outbox.bytes, sending);
        core::mem::swap(&mut outbox.attachments, attachments);
        self.queued.store(false, Ordering::Release);
        true
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Ends the connection.
    pub(crate) fn close(&self) {
        {
            let mut outbox = self.lock();
            outbox.closed = true;
            self.closed.store(true, Ordering::SeqCst);
        }
        let _ = self.stream.shutdown(Shutdown::Both);
        self.waker.wake();
    }

    pub(crate) fn wants_events(&self) -> bool {
        self.events.load(Ordering::Relaxed)
    }

    /// A wire health as this client can read it: `HELD` becomes `FAILED` for a client that does
    /// not read it (a client before it drops a device frame whose health it does not know).
    pub(crate) fn health_for(&self, health: u8) -> u8 {
        if health == lemnos_wire::health::HELD && !self.reads_held.load(Ordering::Relaxed) {
            lemnos_wire::health::FAILED
        } else {
            health
        }
    }
}
