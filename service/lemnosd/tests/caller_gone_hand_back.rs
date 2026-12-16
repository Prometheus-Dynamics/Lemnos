//! A client that sets a fan's duty and is killed with `SIGKILL` gets its override handed back by
//! lemnosd. The client runs no code when it dies: its connection just ends, and lemnosd does the
//! rest. The fan goes back where the client found it (hwmon-fan: its `pwm1` and mode, as the
//! take-over recorded them) or to full duty (pwm-channel-fan, which has no baseline yet).
//!
//! The bound, `BOUND`: lemnosd's poll wakes on the connection's end at once. It then tells the
//! fan's driver through its lane, and the driver hands the fan back in that same call, so no tick
//! is waited for. The lane answers within the call deadline (200 ms in this harness), and the two
//! sysfs writes or the PWM configure are microseconds. `BOUND` is one second: the deadline plus
//! margin for a loaded machine. The measured time is printed for each run.
//!
//! The client is this test binary run again (see [`a_client_that_sets_a_fan_and_waits`]), so the
//! kill is a real `SIGKILL` of a real process that holds a real connection.

// The client role reports on stdout, where the parent reads it. The measured times are printed for the record.
#![allow(clippy::print_stdout)]

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use std::sync::{Arc, Mutex};

use common::{Running, start_board, start_board_logged};
use lemnos_client::Client;
use lemnos_contract_fan::Fan;
use lemnos_contract_fan_control::FanControl;
use lemnos_driver_fan_control::FanController;
use lemnos_driver_hwmon_fan::HwmonFan;
use lemnos_driver_pwm_channel_fan::PwmChannelFan;
use lemnos_fake_devices::FakeThermalZone;
use lemnos_host::entry;
use lemnos_sim::SimBoard;

/// How long the fan may take to be handed back after its client is killed.
const BOUND: Duration = Duration::from_secs(1);
/// How long the controller may take to hold the fan again after its override's client is killed: its step
/// comes once a second, so one step is the wait, and this is that plus margin.
const CONTROLLER_BOUND: Duration = Duration::from_secs(2);
/// The duty the client sets, per mille. On hwmon that is `pwm1` 153; on the PWM channel, 24000 ns of 40000.
const OVERRIDE: u16 = 600;
/// The client's test name, and the environment that makes this binary the client.
const CLIENT_TEST: &str = "a_client_that_sets_a_fan_and_waits";
const CLIENT_SOCKET: &str = "LEMNOS_FAN_CLIENT_SOCKET";
const CLIENT_DEVICE: &str = "LEMNOS_FAN_CLIENT_DEVICE";
/// The line the client prints once its override is in place.
const OVERRIDDEN: &str = "FAN-CLIENT OVERRIDDEN";

/// Not a test of its own: when this binary is started as the client, it sets the fan's duty and
/// waits to be killed. Run normally it does nothing.
#[test]
fn a_client_that_sets_a_fan_and_waits() {
    let (Ok(socket), Ok(device)) = (std::env::var(CLIENT_SOCKET), std::env::var(CLIENT_DEVICE))
    else {
        return;
    };
    let client = Client::connect(Path::new(&socket), "fan-client").unwrap();
    let mut fan = client.open::<dyn Fan>(&device).unwrap();
    fan.set_duty(OVERRIDE).unwrap();
    println!("{OVERRIDDEN}");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The client process, killed on drop so a failing test leaves none behind.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts this binary as the client on `device`, and returns once it reports its override.
fn spawn_client(socket: &Path, device: &str) -> Killed {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CLIENT_TEST, "--nocapture", "--test-threads=1"])
        .env(CLIENT_SOCKET, socket)
        .env(CLIENT_DEVICE, device)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if line.contains(OVERRIDDEN) {
                let _ = tx.send(());
            }
        }
    });
    rx.recv_timeout(Duration::from_secs(20))
        .expect("the client never set the fan");
    Killed(child)
}

/// Waits until `done` holds, and panics on `what` when it does not hold in time.
fn wait_for(what: &str, done: impl FnMut() -> bool) {
    wait_up_to(Duration::from_secs(20), what, done);
}

/// How long a new controller takes to come down to its curve: it starts at full duty and slews
/// down at its `slew_per_s` (50 per mille a second on these boards, so full to the floor of 300 is
/// 14 s of the controller's own time), on top of [`wait_for`]'s bound for the start and the bind.
const SETTLE: Duration = Duration::from_secs((1000 - 300) / 50 + 20);

/// Waits for a new controller to settle at its curve.
fn settled(what: &str, done: impl FnMut() -> bool) {
    wait_up_to(SETTLE, what, done);
}

fn wait_up_to(bound: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + bound;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A fan's sysfs attributes, read the way a sysfs attribute is read. A real attribute never reads empty: a read sees
/// the old value or the new one. The fake is a plain file on tmpfs, and the hwmon driver's write truncates it before
/// writing the new value (as `echo 115 > pwm1` does), so a read between the two is empty. The attribute still holds
/// the value it held before that write, which is the last whole value read here, so an empty read gives that value.
/// It is exact where the test reads a value it has waited for before it reads again, as these tests do.
struct Sysfs {
    dir: PathBuf,
    last: RefCell<BTreeMap<String, String>>,
}

impl Sysfs {
    /// The attributes of `dir`, each seeded with the value the test wrote, so an attribute always has one.
    fn new(dir: &Path, seeded: &[(&str, &str)]) -> Self {
        let last = seeded
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Self {
            dir: dir.to_path_buf(),
            last: RefCell::new(last),
        }
    }

    fn read(&self, name: &str) -> String {
        let text = fs::read_to_string(self.dir.join(name))
            .unwrap()
            .trim()
            .to_string();
        let mut last = self.last.borrow_mut();
        if text.is_empty() {
            return last
                .get(name)
                .cloned()
                .unwrap_or_else(|| panic!("{name} read empty with no value before it"));
        }
        last.insert(name.to_string(), text.clone());
        text
    }
}

/// A scratch directory for one test, removed when the test starts.
fn scratch(name: &str) -> lemnos_scratch::Scratch {
    let dir = lemnos_scratch::Scratch::adopt(
        // In RAM, as sysfs is: a fake attribute on a disk waits behind the disk's flushes, and a
        // controller's tick that writes it then runs past its call deadline and is restarted, which
        // real sysfs never makes it do.
        lemnos_scratch::ram_temp_dir()
            .join(format!("fan-caller-gone-{}-{name}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Polls `read` until it equals `want`, for at most [`BOUND`] from `started`. Returns how long
/// that took, or the last reading if it never got there.
fn hand_back_time<T: PartialEq + std::fmt::Debug>(
    started: Instant,
    bound: Duration,
    want: &T,
    mut read: impl FnMut() -> T,
) -> Result<Duration, T> {
    loop {
        let now = read();
        if now == *want {
            return Ok(started.elapsed());
        }
        if started.elapsed() >= bound {
            return Err(now);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_killed_client_hands_the_hwmon_fan_back_within_the_bound() {
    let dir = scratch("hwmon");
    let sys = dir.join("sys");
    let fan_dir = sys.join("class/hwmon/hwmon2");
    fs::create_dir_all(&fan_dir).unwrap();
    // The fan as the kernel left it: automatic mode (2) at pwm1 77. The take-over records these.
    fs::write(fan_dir.join("name"), "pwmfan\n").unwrap();
    fs::write(fan_dir.join("pwm1"), "77\n").unwrap();
    fs::write(fan_dir.join("pwm1_enable"), "2\n").unwrap();
    fs::write(fan_dir.join("fan1_input"), "900\n").unwrap();
    let board = format!(
        "[[devices]]\nid = \"fan\"\ndriver = \"hwmon-fan\"\n\
         config = {{ hwmon = \"hwmon2\", sys_root = \"{}\" }}\n",
        sys.display()
    );
    let running = start_board(&board, vec![entry::<HwmonFan>()], SimBoard::new(), None);
    let client = Client::connect(&running.socket, "test").unwrap();
    wait_for("the fan is bound", || client.open::<dyn Fan>("fan").is_ok());

    let sysfs = Sysfs::new(&fan_dir, &[("pwm1", "77"), ("pwm1_enable", "2")]);
    let read = |name: &str| sysfs.read(name);
    let mut child = spawn_client(&running.socket, "fan");
    wait_for("the client's override is on the fan", || {
        read("pwm1") == "153"
    });
    assert_eq!(
        read("pwm1_enable"),
        "1",
        "the override puts the fan in manual mode"
    );

    let started = Instant::now();
    let _ = child.0.kill();
    let _ = child.0.wait();
    let back = hand_back_time(started, BOUND, &("77".to_string(), "2".to_string()), || {
        (read("pwm1"), read("pwm1_enable"))
    });
    match back {
        Ok(took) => println!(
            "hwmon-fan hand-back after SIGKILL: {} ms (bound {} ms)",
            took.as_millis(),
            BOUND.as_millis()
        ),
        Err(state) => panic!(
            "the fan stayed at (pwm1, pwm1_enable) = {state:?} for the {} ms bound after its client was killed",
            BOUND.as_millis()
        ),
    }
    drop(running);
}

#[test]
fn a_killed_client_hands_the_pwm_fan_back_within_the_bound() {
    let _dir = scratch("pwm");
    let sim = SimBoard::new();
    let pwm = sim.add_pwm("pwm0");
    let board = "[[devices]]\nid = \"fan\"\ndriver = \"pwm-channel-fan\"\n\
                 uses = { pwm = \"pwm0\" }\nconfig = { frequency_hz = 25000 }\n";
    let running = start_board(board, vec![entry::<PwmChannelFan>()], sim, None);
    let client = Client::connect(&running.socket, "test").unwrap();
    wait_for("the fan starts at full duty", || {
        client.open::<dyn Fan>("fan").is_ok() && pwm.current().duty_ns == 40_000
    });

    let mut child = spawn_client(&running.socket, "fan");
    wait_for("the client's override is on the channel", || {
        pwm.current().duty_ns == 24_000
    });

    let started = Instant::now();
    let _ = child.0.kill();
    let _ = child.0.wait();
    let back = hand_back_time(started, BOUND, &40_000, || pwm.current().duty_ns);
    match back {
        Ok(took) => println!(
            "pwm-channel-fan hand-back after SIGKILL: {} ms (bound {} ms)",
            took.as_millis(),
            BOUND.as_millis()
        ),
        Err(duty_ns) => panic!(
            "the channel stayed at duty {duty_ns} ns (full is 40000) for the {} ms bound after its client was killed",
            BOUND.as_millis()
        ),
    }
    drop(running);
}

/// The fan controller over a real hwmon fan. The controller steps once a second and writes its duty each
/// step, so a client's override lasts until the next step. If the client goes after a step, the controller
/// is the last writer and nothing is handed back. If it goes between two steps, the fan is handed back to its
/// baseline (the kernel's automatic mode) for the gap, and the controller takes the fan again at its next step:
/// the wait is one step, measured at about 1 s. The test checks the controller is back within two steps.
#[test]
fn a_killed_override_under_a_controller_leaves_the_controller_in_charge() {
    let dir = scratch("controller");
    let sys = dir.join("sys");
    let fan_dir = sys.join("class/hwmon/hwmon2");
    fs::create_dir_all(&fan_dir).unwrap();
    fs::write(fan_dir.join("name"), "pwmfan\n").unwrap();
    fs::write(fan_dir.join("pwm1"), "77\n").unwrap();
    fs::write(fan_dir.join("pwm1_enable"), "2\n").unwrap();
    fs::write(fan_dir.join("fan1_input"), "900\n").unwrap();
    let zone = dir.join("zone");
    fs::create_dir_all(&zone).unwrap();
    // 45 C on the B14 curve is 450 per mille: pwm1 115.
    fs::write(zone.join("temp"), "45000\n").unwrap();
    let board = format!(
        "[[devices]]\nid = \"fan\"\ndriver = \"hwmon-fan\"\n\
         config = {{ hwmon = \"hwmon2\", sys_root = \"{}\" }}\n\
         [[devices]]\nid = \"cpu-thermal\"\ndriver = \"fake-thermal-zone\"\n\
         config = {{ path = \"{}\" }}\n\
         [[devices]]\nid = \"fan-control\"\ndriver = \"fan-control\"\n\
         uses = {{ fan = \"fan\", t0 = \"cpu-thermal\" }}\n\
         config = {{ curve_t0 = \"30000:300,60000:600,75000:1000\", floor = 300, slew_per_s = 50, max_age_ms = 3000 }}\n",
        sys.display(),
        zone.display()
    );
    let drivers = vec![
        entry::<HwmonFan>(),
        entry::<FanController>(),
        entry::<FakeThermalZone>(),
    ];
    let running = start_board(&board, drivers, SimBoard::new(), None);
    let client = Client::connect(&running.socket, "test").unwrap();
    let mut control = client.open::<dyn FanControl>("fan-control").unwrap();

    let sysfs = Sysfs::new(&fan_dir, &[("pwm1", "77"), ("pwm1_enable", "2")]);
    let read = |name: &str| sysfs.read(name);
    settled("the controller holds the fan at its curve", || {
        read("pwm1") == "115" && control.state().map(|s| s.duty) == Ok(450)
    });

    // Killed straight after the override: the worst case, when no controller step has come since it. The
    // fan is handed back to the kernel's baseline (automatic mode) until the controller's next step.
    let mut child = spawn_client(&running.socket, "fan");
    let started = Instant::now();
    let _ = child.0.kill();
    let _ = child.0.wait();
    let back = hand_back_time(
        started,
        CONTROLLER_BOUND,
        &("115".to_string(), "1".to_string()),
        || (read("pwm1"), read("pwm1_enable")),
    );
    match back {
        Ok(took) => println!(
            "controller back in charge after the override's client was killed: {} ms (bound {} ms)",
            took.as_millis(),
            CONTROLLER_BOUND.as_millis()
        ),
        Err(state) => panic!(
            "the controller did not take the fan back within {} ms: (pwm1, pwm1_enable) = {state:?}",
            CONTROLLER_BOUND.as_millis()
        ),
    }
    // It stays in charge: a later step keeps the curve's duty.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(read("pwm1"), "115");
    assert_eq!(control.state().unwrap().duty, 450);
    drop(running);
}

/// Starts `text` with the daemon's log going to a list, and returns the service and the list.
fn logged(
    text: &str,
    drivers: Vec<lemnos_host::DriverEntry>,
    sim: SimBoard,
) -> (Running, Arc<Mutex<Vec<String>>>) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let running = start_board_logged(
        text,
        drivers,
        sim,
        None,
        Some(Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_string());
        })),
    );
    (running, lines)
}

/// Waits until the log holds `line`.
fn logs(lines: &Arc<Mutex<Vec<String>>>, line: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if lines.lock().unwrap().iter().any(|l| l == line) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the log never said {line:?}: {:?}",
            lines.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A fake sysfs hwmon fan at `sys`, in automatic mode at pwm1 77: what a take-over records.
fn write_hwmon(sys: &Path) -> PathBuf {
    let fan_dir = sys.join("class/hwmon/hwmon2");
    fs::create_dir_all(&fan_dir).unwrap();
    fs::write(fan_dir.join("name"), "pwmfan\n").unwrap();
    fs::write(fan_dir.join("pwm1"), "77\n").unwrap();
    fs::write(fan_dir.join("pwm1_enable"), "2\n").unwrap();
    fs::write(fan_dir.join("fan1_input"), "900\n").unwrap();
    fan_dir
}

/// A thermal zone at 45 C, which the B14 curve asks for 450 per mille.
fn write_zone(dir: &Path) -> PathBuf {
    let zone = dir.join("zone");
    fs::create_dir_all(&zone).unwrap();
    fs::write(zone.join("temp"), "45000\n").unwrap();
    zone
}

/// The controller's board over `fan_device`: the fan, a zone, and fan-control on them.
fn controlled(fan: &str, zone: &Path) -> String {
    format!(
        "[[devices]]\nid = \"fan\"\n{fan}\
         [[devices]]\nid = \"cpu-thermal\"\ndriver = \"fake-thermal-zone\"\n\
         config = {{ path = \"{}\" }}\n\
         [[devices]]\nid = \"fan-control\"\ndriver = \"fan-control\"\n\
         uses = {{ fan = \"fan\", t0 = \"cpu-thermal\" }}\n\
         config = {{ curve_t0 = \"30000:300,60000:600,75000:1000\", floor = 300, slew_per_s = 50, max_age_ms = 3000 }}\n",
        zone.display()
    )
}

#[test]
fn a_client_killed_before_the_controllers_next_step_leaves_the_controller_in_charge() {
    // The client is killed straight after its override, before the controller's next step. The fan must not
    // go to its baseline (automatic mode, pwm1 77) on the way: the controller is still the owner and takes it
    // back at its step.
    let dir = scratch("ctl-hwmon");
    let sys = dir.join("sys");
    let fan_dir = write_hwmon(&sys);
    let zone = write_zone(&dir);
    let board = controlled(
        &format!(
            "driver = \"hwmon-fan\"\nconfig = {{ hwmon = \"hwmon2\", sys_root = \"{}\" }}\n",
            sys.display()
        ),
        &zone,
    );
    let drivers = vec![
        entry::<HwmonFan>(),
        entry::<FanController>(),
        entry::<FakeThermalZone>(),
    ];
    let (running, _lines) = logged(&board, drivers, SimBoard::new());
    let client = Client::connect(&running.socket, "test").unwrap();
    let mut control = client.open::<dyn FanControl>("fan-control").unwrap();
    let sysfs = Sysfs::new(&fan_dir, &[("pwm1", "77"), ("pwm1_enable", "2")]);
    let read = |name: &str| sysfs.read(name);
    settled("the controller holds the fan at its curve", || {
        read("pwm1") == "115" && control.state().map(|s| s.duty) == Ok(450)
    });

    let mut child = spawn_client(&running.socket, "fan");
    // The ordering under test: the override is on the fan, and the controller has not stepped since. A step
    // that lands between the override and the kill would make this test pass for the wrong reason, so the
    // test fails instead, loudly.
    wait_for("the client's override is on the fan", || {
        read("pwm1") == "153"
    });
    assert_eq!(
        read("pwm1"),
        "153",
        "the controller stepped between the override and the kill: the ordering under test did not happen"
    );
    let _ = child.0.kill();
    let _ = child.0.wait();
    // Every state the fan is in until the controller has it back, in order.
    let mut seen: Vec<(String, String)> = Vec::new();
    let deadline = Instant::now() + CONTROLLER_BOUND;
    loop {
        let state = (read("pwm1"), read("pwm1_enable"));
        if seen.last() != Some(&state) {
            seen.push(state.clone());
        }
        if state == ("115".to_string(), "1".to_string()) || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !seen.iter().any(|(pwm, mode)| pwm == "77" && mode == "2"),
        "the fan went to its baseline between the kill and the controller's step: {seen:?}"
    );
    assert_eq!(
        seen.last(),
        Some(&("115".to_string(), "1".to_string())),
        "the controller did not take the fan back: {seen:?}"
    );
}

#[test]
fn a_pwm_channel_under_a_controller_keeps_the_controllers_duty_when_the_client_is_killed() {
    // The channel must not go to full duty when the client is killed: it stays at the client's duty until the
    // controller's next step (18000 ns of 40000 is the curve's 450 per mille), which writes its own.
    let dir = scratch("ctl-pwm");
    let zone = write_zone(&dir);
    let sim = SimBoard::new();
    let pwm = sim.add_pwm("pwm0");
    let board = controlled(
        "driver = \"pwm-channel-fan\"\nuses = { pwm = \"pwm0\" }\nconfig = { frequency_hz = 25000 }\n",
        &zone,
    );
    let drivers = vec![
        entry::<PwmChannelFan>(),
        entry::<FanController>(),
        entry::<FakeThermalZone>(),
    ];
    let (running, lines) = logged(&board, drivers, sim);
    let client = Client::connect(&running.socket, "test").unwrap();
    let mut control = client.open::<dyn FanControl>("fan-control").unwrap();
    settled("the controller holds the channel at its curve", || {
        pwm.current().duty_ns == 18_000 && control.state().map(|s| s.duty) == Ok(450)
    });

    let mut child = spawn_client(&running.socket, "fan");
    wait_for("the client's override is on the channel", || {
        pwm.current().duty_ns == 24_000
    });
    // The ordering under test: the controller's last write came before the override, and nothing has been
    // written since it. Otherwise the test would pass for the wrong reason, so it fails instead, loudly.
    let before = pwm.history().len();
    let tail: Vec<u64> = pwm.history()[before.saturating_sub(2)..]
        .iter()
        .map(|config| config.duty_ns)
        .collect();
    assert_eq!(
        tail,
        [18_000, 24_000],
        "the controller's last write is not the one before the override: the ordering under test did not happen"
    );
    assert_eq!(
        pwm.history().len(),
        before,
        "the controller stepped between the override and the kill: the ordering under test did not happen"
    );
    let _ = child.0.kill();
    let _ = child.0.wait();
    std::thread::sleep(Duration::from_millis(1500));
    let after: Vec<u64> = pwm.history()[before..]
        .iter()
        .map(|config| config.duty_ns)
        .collect();
    assert!(
        !after.contains(&40_000),
        "the channel went to full duty when its client was killed: {after:?}"
    );
    assert!(
        after.contains(&18_000),
        "the controller's duty never came back: {after:?}"
    );
    logs(&lines, "lemnosd: fan: handed back to the controller");
}

#[test]
fn a_hand_back_to_the_declared_default_names_it_in_the_log() {
    let _dir = scratch("log-default");
    let sim = SimBoard::new();
    let _pwm = sim.add_pwm("pwm0");
    let board = "[[devices]]\nid = \"fan\"\ndriver = \"pwm-channel-fan\"\n\
                 uses = { pwm = \"pwm0\" }\nconfig = { frequency_hz = 25000, default_duty = 300 }\n";
    let (running, lines) = logged(board, vec![entry::<PwmChannelFan>()], sim);
    let client = Client::connect(&running.socket, "test").unwrap();
    wait_for("the fan is bound", || client.open::<dyn Fan>("fan").is_ok());
    let mut child = spawn_client(&running.socket, "fan");
    let _ = child.0.kill();
    let _ = child.0.wait();
    logs(
        &lines,
        "lemnosd: fan: handed back to the declared default duty, per mille: 300",
    );
}

#[test]
fn a_hand_back_to_full_duty_names_that_no_default_is_declared() {
    let _dir = scratch("log-full");
    let sim = SimBoard::new();
    let _pwm = sim.add_pwm("pwm0");
    let board = "[[devices]]\nid = \"fan\"\ndriver = \"pwm-channel-fan\"\n\
                 uses = { pwm = \"pwm0\" }\nconfig = { frequency_hz = 25000 }\n";
    let (running, lines) = logged(board, vec![entry::<PwmChannelFan>()], sim);
    let client = Client::connect(&running.socket, "test").unwrap();
    wait_for("the fan is bound", || client.open::<dyn Fan>("fan").is_ok());
    let mut child = spawn_client(&running.socket, "fan");
    let _ = child.0.kill();
    let _ = child.0.wait();
    logs(
        &lines,
        "lemnosd: fan: handed back to full duty: no default duty is declared",
    );
}

#[test]
fn a_hand_back_to_the_governor_names_it_in_the_log() {
    let dir = scratch("log-governor");
    let sys = dir.join("sys");
    write_hwmon(&sys);
    let board = format!(
        "[[devices]]\nid = \"fan\"\ndriver = \"hwmon-fan\"\n\
         config = {{ hwmon = \"hwmon2\", sys_root = \"{}\" }}\n",
        sys.display()
    );
    let (running, lines) = logged(&board, vec![entry::<HwmonFan>()], SimBoard::new());
    let client = Client::connect(&running.socket, "test").unwrap();
    wait_for("the fan is bound", || client.open::<dyn Fan>("fan").is_ok());
    let mut child = spawn_client(&running.socket, "fan");
    let _ = child.0.kill();
    let _ = child.0.wait();
    logs(&lines, "lemnosd: fan: handed back to the governor");
}
