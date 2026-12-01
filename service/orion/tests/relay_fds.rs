//! The relay passes each frame with the descriptors that belong to it, also when two frames reach it in
//! one read: the frame without descriptors keeps none, and the frame with them keeps them.

#[path = "support/relay.rs"]
mod relay;
use relay::Relay;
use relay::frames::{receive, send_all};

use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);

/// The test's scratch directory under TMPDIR, removed when the test ends, passed or panicked. Declared
/// first in the test, so it is dropped last, after the relay and the sockets in it.
struct Scratch(std::path::PathBuf);

impl std::ops::Deref for Scratch {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(test: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("lemnos-relay-fds-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    Scratch(dir)
}

#[test]
fn descriptors_stay_with_their_frame_when_two_frames_arrive_in_one_read() {
    let dir = dir("one-read");
    let upstream_path = dir.join("upstream.sock");
    let upstream = UnixListener::bind(&upstream_path).expect("upstream");
    let relay = Relay::start(&dir.join("relay.sock"), upstream_path.clone());
    let client = UnixStream::connect(dir.join("relay.sock")).expect("client");
    let deadline = Instant::now() + WAIT;
    while relay.accepted() < 1 {
        assert!(Instant::now() < deadline, "the relay never accepted");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Stalled: the relay reads nothing, so both frames are queued in its socket when it resumes.
    relay.stall();
    let file = dir.join("ring.bin");
    std::fs::write(&file, b"ring").expect("file");
    let with_fd: OwnedFd = std::fs::File::open(&file).expect("open").into();
    send_all(&client, b"\x05\x00\x00\x00plain", Vec::new());
    assert!(send_all(&client, b"\x04\x00\x00\x00ring", vec![with_fd]));
    relay.resume();

    let (server, _) = upstream.accept().expect("the relay's upstream connection");
    let mut frame = Vec::new();
    let first = receive(&server, &mut frame).expect("the first frame");
    assert_eq!(&frame[4..], b"plain");
    assert_eq!(
        first.len(),
        0,
        "a frame without descriptors was sent with one"
    );
    let second = receive(&server, &mut frame).expect("the second frame");
    assert_eq!(&frame[4..], b"ring");
    assert_eq!(
        second.len(),
        1,
        "the frame's descriptor did not arrive with it"
    );
}
