//! The daemon, started as the binary is started, with `[host] unit_settings`: the unit's values
//! reach the drivers' own config check, and a file that cannot be used leaves the board as its board
//! file has it, with the reason in the log.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(20);

/// The daemon, killed when the test ends. It is a child of this test, so only its own PID is used.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the daemon on a board whose `unit_settings` names `unit.toml` in its directory, with
/// `unit` in it, and returns its log once it has listened for a moment.
fn run_with(unit: Option<&str>) -> String {
    let dir: PathBuf = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let unit_path = dir.join("unit.toml");
    let board = format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [host]\nunit_settings = \"{}\"\n\
         [[devices]]\nid = \"lease\"\ndriver = \"gpu-lease\"\n",
        unit_path.display()
    );
    std::fs::write(dir.join("board.toml"), board).unwrap();
    if let Some(text) = unit {
        std::fs::write(&unit_path, text).unwrap();
    }
    let log = spawn_and_read(&dir);
    let _ = std::fs::remove_dir_all(dir);
    log
}

fn spawn_and_read(dir: &Path) -> String {
    let stderr = dir.join("stderr.txt");
    let child = Command::new(env!("CARGO_BIN_EXE_lemnosd"))
        .args(["--sim", "--board"])
        .arg(dir.join("board.toml"))
        .arg("--socket")
        .arg(lemnos_socket_dir::socket(dir, "sock").unwrap())
        .stdin(Stdio::null())
        .stderr(std::fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let mut daemon = Daemon(child);
    let start = Instant::now();
    while UnixStream::connect(lemnos_socket_dir::socket(dir, "sock").unwrap()).is_err() {
        assert!(start.elapsed() < PATIENCE, "the daemon never listened");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    let alive = daemon.0.try_wait().unwrap().is_none();
    let log = std::fs::read_to_string(&stderr).unwrap();
    drop(daemon);
    assert!(alive, "the daemon exited: {log}");
    log
}

const HEAD: &str = "format = \"lemnos.unit-settings\"\nschema_version = 1\n";

#[test]
fn a_units_settings_reach_the_drivers_check() {
    let log = run_with(Some(&format!("{HEAD}[devices.lease]\nwobble = 3\n")));
    assert!(log.contains("unit settings for \"lease\": wobble"), "{log}");
    // gpu-lease has no `wobble`: its own check refuses the key the unit's file added.
    assert!(
        log.contains("not started") && log.contains("wobble"),
        "{log}"
    );
}

#[test]
fn a_missing_or_wrong_file_leaves_the_board_as_it_is() {
    let log = run_with(None);
    assert!(log.contains("unit.toml: no unit settings"), "{log}");
    assert!(!log.contains("not started"), "{log}");
    let log = run_with(Some("format = \"lemnos.board\"\nschema_version = 1\n"));
    assert!(
        log.contains("unit.toml: not used: format is \"lemnos.board\""),
        "{log}"
    );
    assert!(!log.contains("not started"), "{log}");
}
