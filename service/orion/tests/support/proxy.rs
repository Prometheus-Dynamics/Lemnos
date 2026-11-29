//! A Unix-socket proxy for the bridge's tests: it stands between the bridge and a service it reaches by socket
//! (lemnosd, or the Orion node), copying frames both ways together with the file descriptors that come with them.
//! Orion's transport passes descriptors (the shared rings and their doorbells) with the frames they belong to, so
//! a proxy that copied only the bytes would drop them and no topic would arrive through it. A test can hold the
//! service's replies on the connections whose client named itself with given bytes (a slow daemon call, as the
//! bridge sees it), or cut every connection there is (a broken session; the next connect is served again).
//!
//! A frame is `[u32 LE length][body]`, the wire's own framing on a socket, and its descriptors travel as
//! `SCM_RIGHTS` on its first byte (see `shm/fdpass`). The proxy takes exactly one frame per receive, so no
//! descriptor is attached to another frame's bytes, and sends each frame with its descriptors attached.

use std::io::ErrorKind;
use std::io::IoSlice;
use std::io::IoSliceMut;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes of a frame's length prefix.
const HEADER: usize = 4;
/// The most descriptors one frame may carry through the proxy (`shm/fdpass`'s `MAX_FDS`).
const FDS: usize = 16;
/// The largest frame body the proxy will take; a longer length prefix is not a frame of this protocol.
const MAX_BODY: usize = 16 << 20;

#[derive(Default)]
struct Rules {
    /// The next reply on a connection whose client sent these bytes is held this long, once.
    hold: Option<(Vec<u8>, Duration)>,
    /// When a held reply was let go, and how long it was held.
    held: Option<Duration>,
    /// Every live connection's two ends, for `cut`.
    open: Vec<(UnixStream, UnixStream)>,
}

pub struct Proxy {
    path: PathBuf,
    rules: Arc<Mutex<Rules>>,
    stop: Arc<AtomicBool>,
}

impl Proxy {
    /// Listens at `path` and serves each connection by connecting to `upstream`.
    pub fn start(path: &Path, upstream: &Path) -> Self {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).expect("the proxy's socket");
        listener.set_nonblocking(true).expect("nonblocking");
        let rules = Arc::new(Mutex::new(Rules::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (upstream, accept_rules, accept_stop) = (
            upstream.to_path_buf(),
            Arc::clone(&rules),
            Arc::clone(&stop),
        );
        std::thread::spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                let client = match listener.accept() {
                    Ok((client, _)) => client,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                client.set_nonblocking(false).expect("blocking");
                let Ok(service) = UnixStream::connect(&upstream) else {
                    continue;
                };
                serve(client, service, &accept_rules);
            }
        });
        Self {
            path: path.to_path_buf(),
            rules,
            stop,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Holds the next reply, for `long`, on a connection whose client has sent `named` (its hello carries its
    /// name), once.
    #[allow(dead_code)] // Used by the tests that hold a reply; each test binary includes this file.
    pub fn hold_next(&self, named: &[u8], long: Duration) {
        let mut rules = self.rules.lock().unwrap();
        rules.hold = Some((named.to_vec(), long));
        rules.held = None;
    }

    /// How long the held reply was held, once it was let go.
    #[allow(dead_code)]
    pub fn held(&self) -> Option<Duration> {
        self.rules.lock().unwrap().held
    }

    /// Cuts every connection there is now, both ends.
    pub fn cut(&self) {
        let open = std::mem::take(&mut self.rules.lock().unwrap().open);
        for (a, b) in open {
            let _ = a.shutdown(std::net::Shutdown::Both);
            let _ = b.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.cut();
    }
}

fn serve(client: UnixStream, service: UnixStream, rules: &Arc<Mutex<Rules>>) {
    rules.lock().unwrap().open.push((
        client.try_clone().expect("clone"),
        service.try_clone().expect("clone"),
    ));
    let sent = Arc::new(Mutex::new(Vec::<u8>::new()));
    {
        let (from, to, sent) = (
            client.try_clone().expect("clone"),
            service.try_clone().expect("clone"),
            Arc::clone(&sent),
        );
        std::thread::spawn(move || {
            let mut frame = Vec::new();
            while let Some(fds) = receive(&from, &mut frame) {
                {
                    let mut sent = sent.lock().unwrap();
                    if sent.len() < 4096 {
                        sent.extend_from_slice(&frame[..frame.len().min(4096)]);
                    }
                }
                if !send_all(&to, &frame, fds) {
                    break;
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
    }
    let (from, to, rules) = (service, client, Arc::clone(rules));
    std::thread::spawn(move || {
        let mut frame = Vec::new();
        while let Some(fds) = receive(&from, &mut frame) {
            let hold = {
                let mut rules = rules.lock().unwrap();
                let mine = rules.hold.as_ref().is_some_and(|(named, _)| {
                    let sent = sent.lock().unwrap();
                    sent.windows(named.len()).any(|w| w == named.as_slice())
                });
                if mine {
                    rules.hold.take().map(|(_, long)| long)
                } else {
                    None
                }
            };
            if let Some(long) = hold {
                let since = Instant::now();
                std::thread::sleep(long);
                rules.lock().unwrap().held = Some(since.elapsed());
            }
            if !send_all(&to, &frame, fds) {
                break;
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
}

/// Receives one whole frame into `frame` (its length prefix and body) and the descriptors tied to it. The
/// length is peeked first, so the receive takes exactly this frame and no more. `None` when the connection is
/// over or broken, or the length is not one this protocol sends.
fn receive(from: &UnixStream, frame: &mut Vec<u8>) -> Option<Vec<OwnedFd>> {
    let mut header = [0u8; HEADER];
    let (_, peeked) = rustix::net::recv(
        from,
        &mut header[..],
        rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::WAITALL,
    )
    .ok()?;
    if peeked != HEADER {
        return None;
    }
    let body = usize::try_from(u32::from_le_bytes(header)).ok()?;
    if body > MAX_BODY {
        return None;
    }
    frame.clear();
    frame.resize(HEADER + body, 0);
    let mut received_space =
        [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(FDS))];
    let mut received = rustix::net::RecvAncillaryBuffer::new(&mut received_space);
    let mut iov = [IoSliceMut::new(frame)];
    let message = rustix::net::recvmsg(
        from,
        &mut iov,
        &mut received,
        rustix::net::RecvFlags::WAITALL,
    )
    .ok()?;
    if message.bytes != HEADER + body {
        return None;
    }
    let mut fds = Vec::new();
    for message in received.drain() {
        if let rustix::net::RecvAncillaryMessage::ScmRights(incoming) = message {
            fds.extend(incoming);
        }
    }
    Some(fds)
}

/// Sends all of `bytes`, with `fds` on the first send. `false` when the connection is broken.
fn send_all(to: &UnixStream, mut bytes: &[u8], fds: Vec<OwnedFd>) -> bool {
    let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();
    let mut first = true;
    while !bytes.is_empty() {
        let mut sent_space =
            [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(FDS))];
        let mut out = rustix::net::SendAncillaryBuffer::new(&mut sent_space);
        if first && !borrowed.is_empty() {
            out.push(rustix::net::SendAncillaryMessage::ScmRights(&borrowed));
        }
        match rustix::net::sendmsg(
            to,
            &[IoSlice::new(bytes)],
            &mut out,
            rustix::net::SendFlags::empty(),
        ) {
            Ok(0) => return false,
            Ok(n) => {
                bytes = &bytes[n..];
                first = false;
            }
            Err(error) if std::io::Error::from(error).kind() == ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}
