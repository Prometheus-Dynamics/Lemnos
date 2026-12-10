//! The daemon stops cleanly on the signals an init system sends.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n";
const PATIENCE: Duration = Duration::from_secs(20);

fn eventually(mut done: impl FnMut() -> bool, what: &str) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn stops_on(signal: &str, backend: &[&str]) {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let board = dir.join("board.toml");
    std::fs::write(&board, BOARD).unwrap();
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let mut daemon = Reaped(
        Command::new(env!("CARGO_BIN_EXE_lemnosd"))
            .args(backend)
            .arg("--board")
            .arg(&board)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = None;
    eventually(
        || {
            client = UnixStream::connect(&socket).ok();
            client.is_some()
        },
        "the daemon never listened",
    );
    let sent = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(daemon.0.id().to_string())
        .status()
        .unwrap();
    assert!(sent.success());
    let mut status = None;
    eventually(
        || {
            status = daemon.0.try_wait().unwrap();
            status.is_some()
        },
        "the daemon ignored the signal",
    );
    let status = status.unwrap();
    assert!(status.success(), "{signal}: {status}");
    assert!(!Path::new(&socket).exists(), "{signal} left the socket");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A daemon process that is always reaped: a test that fails before the daemon stops still
/// takes it down, so no daemon outlives the test binary.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[test]
fn sigterm_stops_the_daemon_and_removes_the_socket() {
    stops_on("TERM", &["--sim"]);
}

#[test]
fn sigint_stops_the_daemon_and_removes_the_socket() {
    stops_on("INT", &["--sim"]);
}

#[test]
fn the_real_backend_is_the_default_and_stops_the_same_way() {
    stops_on("TERM", &[]);
}

/// Whether the daemon's main thread has SIGTERM blocked, which it does once it has made the signal
/// descriptor. Read from `/proc`, so the test waits for this state rather than for a time.
fn stop_signal_blocked(pid: u32) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << (lemnos_linux_sys::signal::SIGTERM - 1)) != 0)
}

/// A SIGTERM once the daemon has blocked it is a clean stop, whether or not it listens yet: the
/// daemon exits 0 and leaves no socket. The sync point is the blocked mask, not a sleep. A
/// regression guard: a SIGTERM sent before the mask is blocked, during exec, is not covered.
#[test]
fn sigterm_during_start_up_is_a_clean_stop() {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let board = dir.join("board.toml");
    std::fs::write(&board, BOARD).unwrap();
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let mut daemon = Reaped(
        Command::new(env!("CARGO_BIN_EXE_lemnosd"))
            .args(["--sim", "--board"])
            .arg(&board)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = daemon.0.id();
    eventually(
        || stop_signal_blocked(pid),
        "the daemon never blocked the stop signal",
    );
    lemnos_linux_sys::guest::kill(pid as i32, lemnos_linux_sys::signal::SIGTERM).unwrap();
    let mut status = None;
    eventually(
        || {
            status = daemon.0.try_wait().unwrap();
            status.is_some()
        },
        "the daemon ignored the signal",
    );
    let status = status.unwrap();
    assert!(status.success(), "SIGTERM during start-up: {status}");
    assert!(!Path::new(&socket).exists(), "the socket was left behind");
    let _ = std::fs::remove_dir_all(&dir);
}

const STREAM_BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
    [[devices]]\nid = \"s\"\ndriver = \"fake-counter\"\n\
    [devices.streams.frames]\nbuffers = 4\nbuffer_bytes = 4096\n";

/// The board's case, through the real binary: a stop signal while a consumer holds a stream. The
/// daemon records the stream's end before it exits, so a consumer that reads only its ring (it
/// makes no call and never looks at the connection) reads the end, closed.
#[test]
fn sigterm_records_each_streams_end_for_its_consumer() {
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
    let mut session = None;
    eventually(
        || {
            session = Session::connect(&socket, "consumer").ok();
            session.is_some()
        },
        "the daemon never listened",
    );
    let mut session = session.unwrap();
    let mut stream = session
        .open_stream(
            0,
            "frames",
            std::sync::Arc::new(lemnos_linux_stream::LinuxStreams),
        )
        .unwrap();
    assert_eq!(stream.end(), None);

    let sent = Command::new("kill")
        .arg("-TERM")
        .arg(daemon.0.id().to_string())
        .status()
        .unwrap();
    assert!(sent.success());
    eventually(
        || daemon.0.try_wait().unwrap().is_some(),
        "the daemon ignored the signal",
    );

    assert_eq!(
        stream.end(),
        Some(StreamEnd::Closed),
        "the ring records the end the daemon wrote as it stopped"
    );
    match stream.next_or_end(Duration::from_millis(200)).unwrap() {
        Next::Ended(StreamEnd::Closed) => {}
        other => panic!("a stopped daemon's stream ends, closed; got {other:?}"),
    }
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}
