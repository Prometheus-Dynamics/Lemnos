//! A daemon killed while a consumer sleeps in its frame wait. Alone in its test binary: it counts
//! this process's descriptors, which another test running beside it would change.

use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(20);
const STREAM_BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
    [[devices]]\nid = \"s\"\ndriver = \"fake-counter\"\n\
    [devices.streams.frames]\nbuffers = 4\nbuffer_bytes = 4096\n";

fn eventually(mut done: impl FnMut() -> bool, what: &str) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A daemon process that is always reaped, as in `signals.rs`.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// Descriptors this process has open.
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// A killed daemon writes nothing: no end word, no producer state. A consumer asleep in its
/// frame wait, making no other call, is woken by its connection's hang-up and given the end,
/// closed. Once it drops the stream and the session, every descriptor the stream brought is closed.
#[test]
fn a_killed_daemon_ends_the_stream_for_a_consumer_asleep_in_its_frame_wait() {
    use lemnos_client::{Next, Session, StreamEnd};
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let board = dir.join("board.toml");
    std::fs::write(&board, STREAM_BOARD).unwrap();
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let mut daemon = Reaped(
        Command::new(env!("CARGO_BIN_EXE_lemnosd"))
            .arg("--sim")
            .arg("--board")
            .arg(&board)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    eventually(
        || UnixStream::connect(&socket).is_ok(),
        "the daemon never listened",
    );
    let before = open_fds();
    let mut session = Session::connect(&socket, "consumer").unwrap();
    let mut stream = session
        .open_stream(
            0,
            "frames",
            std::sync::Arc::new(lemnos_linux_stream::LinuxStreams),
        )
        .unwrap();
    assert!(open_fds() > before, "the stream brought descriptors");

    let pid = daemon.0.id().to_string();
    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let sent = Command::new("kill")
            .arg("-KILL")
            .arg(&pid)
            .status()
            .unwrap();
        assert!(sent.success());
    });
    // A stall (the sim's counter has no producer here) is not an end: the wait goes on.
    let asleep = Instant::now();
    let deadline = asleep + Duration::from_secs(5);
    let woke = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match stream.next_or_end(left).unwrap() {
            Next::Stalled(_) | Next::Resumed { .. } => {}
            other => break other,
        }
    };
    let waited = asleep.elapsed();
    killer.join().unwrap();
    assert!(
        matches!(woke, Next::Ended(StreamEnd::Closed)),
        "the connection's hang-up ends the stream; got {woke:?} after {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(2),
        "woken by the hang-up, not the time: {waited:?}"
    );
    assert_eq!(stream.end(), Some(StreamEnd::Closed));
    eventually(
        || daemon.0.try_wait().unwrap().is_some(),
        "the daemon was not reaped",
    );

    drop(stream);
    drop(session);
    assert_eq!(
        open_fds(),
        before,
        "the dead daemon's descriptors went with the stream"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
