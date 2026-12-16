//! Log-level filtering (`--log-level` / `LEMNOS_LOG`) and systemd `<3>`/`<4>`/`<6>`/`<7>`
//! prefixes on stderr, while keeping `LogSink` unprefixed.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lemnos_host::Options;
use lemnos_host::board::parse;
use lemnos_sim::SimBoard;
use lemnosd::{Config, LogLevel, Service, builtin};

const PATIENCE: Duration = Duration::from_secs(20);
/// A board with one refused gadget (missing identity -> warn) and one running device (info).
const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
    [[devices]]\nid = \"gadget\"\ndriver = \"usb-gadget\"\nuses = { function = \"udc:udc0\" }\n\
    [devices.config]\nvendor = 4617\nproduct = 1\nidentity = \"nothing\"\n\
    interfaces = \"interface 0xff 0 0 pipe\\nendpoint in bulk\\nendpoint out bulk\\n\"\n\
    [[devices]]\nid = \"good\"\ndriver = \"gpu-lease\"\n";

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn scratch() -> std::path::PathBuf {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("board.toml"), BOARD).unwrap();
    dir
}

fn run_daemon(dir: &Path, env: Option<&str>, args: &[&str]) -> String {
    let stderr = dir.join("stderr.txt");
    let sock = lemnos_socket_dir::socket(dir, "sock").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lemnosd"));
    cmd.args(["--sim", "--board"])
        .arg(dir.join("board.toml"))
        .arg("--socket")
        .arg(&sock)
        .args(args)
        .stdin(Stdio::null())
        .stderr(std::fs::File::create(&stderr).unwrap());
    match env {
        Some(v) => {
            cmd.env("LEMNOS_LOG", v);
        }
        None => {
            cmd.env_remove("LEMNOS_LOG");
        }
    }
    let daemon = Daemon(cmd.spawn().unwrap());
    let start = Instant::now();
    while UnixStream::connect(&sock).is_err() {
        assert!(start.elapsed() < PATIENCE, "daemon never listened");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(200));
    drop(daemon);
    std::fs::read_to_string(&stderr).unwrap()
}

#[test]
fn stderr_carries_syslog_prefixes_and_filters_by_flag_and_env() {
    // Default (`info`): emits `<6>` info lines (version, bring-up) and `<4>` warnings (refused gadget).
    let dir = scratch();
    let info_log = run_daemon(&dir, None, &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        info_log
            .lines()
            .any(|l| { lemnos_linux_sys::stderr::unstamped(l).starts_with("<6>lemnosd ") }),
        "expected <6> version line at default info:\n{info_log}"
    );
    assert!(
        info_log.lines().any(|l| {
            lemnos_linux_sys::stderr::unstamped(l).starts_with("<4>lemnosd: ")
                && l.contains("`identity` names nothing")
        }),
        "expected <4> warning line at default info:\n{info_log}"
    );

    // `LEMNOS_LOG=warn`: suppresses `<6>` info while keeping `<4>` warning.
    let dir = scratch();
    let warn_log = run_daemon(&dir, Some("warn"), &[]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !warn_log
            .lines()
            .any(|l| { lemnos_linux_sys::stderr::unstamped(l).starts_with("<6>") }),
        "info lines must be suppressed at LEMNOS_LOG=warn:\n{warn_log}"
    );
    assert!(
        warn_log.lines().any(|l| {
            lemnos_linux_sys::stderr::unstamped(l).starts_with("<4>lemnosd: ")
                && l.contains("`identity` names nothing")
        }),
        "warnings must remain at LEMNOS_LOG=warn:\n{warn_log}"
    );

    // `--log-level error`: suppresses both `<6>` info and `<4>` warnings.
    let dir = scratch();
    let err_log = run_daemon(&dir, Some("info"), &["--log-level", "error"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !err_log.lines().any(|l| {
            let u = lemnos_linux_sys::stderr::unstamped(l);
            u.starts_with("<6>") || u.starts_with("<4>")
        }),
        "--log-level error must suppress info and warn:\n{err_log}"
    );

    // `--log-level info` overrides `LEMNOS_LOG=error`.
    let dir = scratch();
    let override_log = run_daemon(&dir, Some("error"), &["--log-level", "info"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        override_log
            .lines()
            .any(|l| { lemnos_linux_sys::stderr::unstamped(l).starts_with("<6>lemnosd ") }),
        "--log-level info must override LEMNOS_LOG=error:\n{override_log}"
    );
}

#[test]
fn invalid_log_level_exits_with_error_prefix() {
    let dir = scratch();
    let out = Command::new(env!("CARGO_BIN_EXE_lemnosd"))
        .args(["--sim", "--board"])
        .arg(dir.join("board.toml"))
        .args(["--log-level", "verbose"])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().any(|l| {
            lemnos_linux_sys::stderr::unstamped(l).starts_with("<3>lemnosd: invalid log level")
        }),
        "expected <3> error line on invalid log level:\n{stderr}"
    );
}

#[test]
fn log_sink_stays_unprefixed() {
    lemnosd::set_log_level(LogLevel::Info);
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&lines);
    let board = parse(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"good\"\ndriver = \"gpu-lease\"\n",
    )
    .unwrap();
    let service = Service::start_with_buffers_logged(
        Config {
            socket: lemnos_socket_dir::socket(&dir, "sock").unwrap(),
            name: "t".to_owned(),
            board,
            drivers: builtin::drivers(),
            backend: Box::new(SimBoard::new()),
            options: Options::default(),
        },
        Arc::new(lemnosd::DmaHeaps::default()),
        Arc::new(move |line| capture.lock().unwrap().push(line.to_owned())),
    )
    .unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("lemnosd: good: running ok"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    service.stop();
    let _ = std::fs::remove_dir_all(&dir);
    let got = lines.lock().unwrap();
    assert!(
        got.iter()
            .any(|l| l.starts_with("lemnosd: good: running ok")),
        "expected unprefixed LogSink line: {got:?}"
    );
    assert!(
        got.iter().all(|l| !l.starts_with('<')),
        "LogSink lines must remain unprefixed: {got:?}"
    );
}
