//! The precheck against a real Orion comm core (`orion-stubs`): a fresh node, a node with an enrollment
//! key, a node below the precheck's level, and a node that never answers. The driver is started as the
//! host starts it, with its settings; its answers are read through the contract.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lemnos_contract_security_precondition::{SecurityPrecondition, TEXT_MAX};
use lemnos_core::{Config, ConfigValue, Health, Lifecycle};
use lemnos_driver_orion_precheck::{OrionPrecheck, OrionPrecheckNeeds};
use orion_stubs::{Board, Options as BoardOptions};

/// A comm core of Orion's own (`orion-comm-app`, as Orion's precheck test runs it) in a thread of its
/// own, until dropped. Its security switch record says off, so the precheck is asked of a switch that
/// is off, the way the board asks it before a change to on.
struct Core {
    socket: PathBuf,
    kill: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The settings of a comm core in `dir`, with `more` added (as Orion's test writes them).
fn core_settings(dir: &Path, more: &str) -> orion_comm_app::CommSettings {
    let view = dir.join("security");
    std::fs::write(&view, "off\ngeneration 1\n").expect("security record");
    let text = format!(
        "node.name = board\nsocket = {0}/orion.sock\nstate.dir = {0}/state\nkeys.dir = {0}/keys\n\
         recovery.keys = {0}/recovery_keys\n{more}",
        dir.display()
    );
    let mut source = orion_config::Source::parse(&text, Vec::new()).expect("source");
    orion_comm_app::CommSettings::from_source_with_view(&mut source, &view).expect("settings")
}

impl Core {
    fn start(dir: &Path, more: &str) -> Self {
        std::fs::create_dir_all(dir.join("keys")).expect("keys dir");
        let settings = core_settings(dir, more);
        let socket = settings.config.socket.clone();
        let (kill, killed) = std::sync::mpsc::channel::<()>();
        let (started, ready) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            tokio::task::LocalSet::new().block_on(&runtime, async move {
                let core = orion_comm_app::CommCore::start(settings)
                    .await
                    .expect("start");
                let _ = started.send(());
                // Waited for off the executor's thread, so the comm core keeps running meanwhile.
                let _ = tokio::task::spawn_blocking(move || killed.recv()).await;
                drop(core);
            });
        });
        ready.recv().expect("the comm core starts");
        Self {
            socket,
            kill: Some(kill),
            thread: Some(thread),
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        if let (Some(kill), Some(thread)) = (self.kill.take(), self.thread.take()) {
            let _ = kill.send(());
            let _ = thread.join();
        }
    }
}

/// How long a test waits for the worker to connect before it looks at the answers.
const CONNECT_WAIT: Duration = Duration::from_secs(20);

/// A scratch directory under TMPDIR, removed when the test ends, whether it passed or panicked.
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

fn dir(_name: &str) -> Scratch {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test directory");
    Scratch(dir)
}

/// The driver, started with the comm core at `socket` (its `address` setting).
fn device(socket: &Path) -> OrionPrecheck {
    let address = socket.display().to_string();
    let entries = [("address", ConfigValue::Str(&address))];
    let cfg = Config::new(&entries).on_board("test");
    <OrionPrecheck as Lifecycle>::start(OrionPrecheckNeeds {}, &cfg).expect("the driver starts")
}

/// Waits until the driver's session is up (its health is `Ok`).
fn connected(dev: &OrionPrecheck) {
    let until = Instant::now() + CONNECT_WAIT;
    while dev.health() != Health::Ok {
        assert!(Instant::now() < until, "the driver never connected");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One precheck, its text and how long it took.
fn ask(dev: &mut OrionPrecheck, on: bool) -> (String, Duration) {
    let mut buffer = vec![0u8; TEXT_MAX];
    let started = Instant::now();
    let n = dev
        .precondition(on, &mut buffer)
        .expect("the precondition answers");
    (
        String::from_utf8_lossy(&buffer[..n]).into_owned(),
        started.elapsed(),
    )
}

#[test]
fn a_fresh_node_with_no_operator_says_no_to_on_and_yes_to_off() {
    let dir = dir("fresh");
    let core = Core::start(&dir, "");
    let mut dev = device(&core.socket);
    connected(&dev);
    let (on, _) = ask(&mut dev, true);
    assert!(
        on.lines()
            .any(|line| line.starts_with("missing: orion: nobody but root could get in")),
        "{on}"
    );
    let (off, _) = ask(&mut dev, false);
    assert_eq!(off, "", "Orion has nothing against off");
}

/// Orion restarting between prechecks costs none of them: the lost session is found with no call
/// made, and the first precheck after Orion is back is answered.
#[test]
fn an_orion_that_restarts_between_prechecks_is_found_and_the_next_one_answers() {
    let dir = dir("restart");
    let core = Core::start(&dir, "enrollment.key = shared\n");
    let mut dev = device(&core.socket);
    connected(&dev);
    drop(core);
    let until = Instant::now() + CONNECT_WAIT;
    while dev.health() == Health::Ok {
        assert!(Instant::now() < until, "the lost session was not found");
        std::thread::sleep(Duration::from_millis(20));
    }
    let _core = Core::start(&dir, "enrollment.key = shared\n");
    connected(&dev);
    assert_eq!(ask(&mut dev, true).0, "");
}

#[test]
fn a_node_with_an_enrollment_key_says_yes_to_on() {
    let dir = dir("enrollment");
    let core = Core::start(&dir, "enrollment.key = shared\n");
    let mut dev = device(&core.socket);
    connected(&dev);
    let (on, _) = ask(&mut dev, true);
    assert_eq!(
        on, "",
        "a node that lets newcomers enrol has nothing against on"
    );
}

/// A real node below the precheck's interface level answers the level, not a yes or a no: the
/// client names the level it needs and the level the node speaks.
#[test]
fn a_node_below_the_precheck_level_says_the_level_needed_and_seen() {
    let dir = dir("level");
    let options = BoardOptions {
        for_node: true,
        level: 4,
        ..BoardOptions::default()
    };
    let board = Board::start_with(&dir, options);
    let mut dev = device(board.socket());
    connected(&dev);
    let (on, _) = ask(&mut dev, true);
    assert_eq!(
        on.trim_end(),
        "missing: orion: the node speaks interface level 4; the precheck needs level 5",
        "{on}"
    );
}

/// A node that accepts the connection and never answers is not a yes: the call times out within its
/// deadline, the driver says it did not answer, and the health is `Degraded` while it keeps trying.
#[test]
fn a_silent_node_is_did_not_answer_within_the_deadline() {
    let dir = dir("silent");
    let socket = lemnos_socket_dir::socket(&dir, "silent.sock").unwrap();
    let listener = UnixListener::bind(&socket).expect("the silent node listens");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    let mut dev = device(&socket);
    assert!(
        matches!(dev.health(), Health::Degraded(_)),
        "not connected while it is silent"
    );
    let (on, elapsed) = ask(&mut dev, true);
    assert!(
        on.starts_with("missing: orion: it did not answer ("),
        "{on}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the answer comes within the host's call deadline: {elapsed:?}"
    );
    assert!(matches!(dev.health(), Health::Degraded(_)));
}

/// With no comm core at all, the driver keeps trying on its backoff and answers at once, as not
/// connected, rather than blocking a call on the connect.
#[test]
fn no_comm_core_is_did_not_answer_at_once_and_the_driver_keeps_trying() {
    let dir = dir("absent");
    let mut dev = device(&lemnos_socket_dir::socket(&dir, "absent.sock").unwrap());
    let (on, elapsed) = ask(&mut dev, true);
    assert!(
        on.starts_with("missing: orion: it did not answer ("),
        "{on}"
    );
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

/// An operator's public key, from a seed.
fn operator_key(seed: u8) -> [u8; 32] {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
        .verifying_key()
        .to_bytes()
}

/// One enrolment through the operator contract, its text.
fn enroll(dev: &mut OrionPrecheck, key: &[u8], name: &str) -> String {
    use lemnos_contract_system_operator::{Operator, TEXT_MAX as OPERATOR_MAX};
    let mut buffer = vec![0u8; OPERATOR_MAX];
    let n = dev
        .enroll_everything(key, name, &mut buffer)
        .expect("the enrolment answers");
    String::from_utf8_lossy(&buffer[..n]).into_owned()
}

/// While the switch is off, the daemon may let a person in with every right; the precheck for on
/// then no longer says that nobody but root could get in.
#[test]
fn an_operator_enrolled_with_everything_lets_the_switch_on_precheck_pass() {
    let dir = dir("enrol");
    let core = Core::start(&dir, "");
    let mut dev = device(&core.socket);
    connected(&dev);
    let key = operator_key(7);
    let answer = enroll(&mut dev, &key, "the pc");
    let fields: Vec<&str> = answer.split_whitespace().collect();
    assert_eq!(fields.len(), 5, "{answer}");
    assert_eq!(fields[0..2], ["operator", "the_pc"], "{answer}");
    assert!(fields[2].starts_with("sha256:"), "{answer}");
    assert_eq!(fields[3..], ["enrolled", "everything"], "{answer}");
    let (on, _) = ask(&mut dev, true);
    assert!(
        !on.contains("nobody but root could get in"),
        "the operator is a way in: {on}"
    );
}

#[test]
fn a_key_that_is_not_one_is_refused_and_orion_is_not_asked() {
    let dir = dir("enrol-bad");
    let core = Core::start(&dir, "");
    let mut dev = device(&core.socket);
    connected(&dev);
    assert_eq!(
        enroll(&mut dev, &[1, 2, 3], "pc"),
        "refused: the public key is not 32 bytes"
    );
    assert_eq!(
        enroll(&mut dev, &operator_key(1), "a name of 21 bytes..."),
        "refused: the name is longer than 20 bytes"
    );
    assert_eq!(
        enroll(&mut dev, &operator_key(1), " "),
        "refused: the operator has no name"
    );
    let (on, _) = ask(&mut dev, true);
    assert!(on.contains("nobody but root could get in"), "{on}");
}
