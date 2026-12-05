//! The tool against a real service. It holds no code for these devices.

#[path = "support/scratch.rs"]
mod scratch;
use scratch::Scratch;
use std::path::PathBuf;

use lemnos_fake_devices::{FakeCounter, FakeMagnetometer};
use lemnos_host::board::{parse, parse_lenient};
use lemnos_host::entry;
use lemnos_sim::SimBoard;
use lemnosd::packages::{PackageConfig, PackageFile, PackageMode, PackageReport, add_packages};
use lemnosd::{Config, Service};

struct Running {
    _service: Service,
    socket: PathBuf,
    _dir: Scratch,
}

fn start() -> Running {
    start_with(PackageReport::default())
}

/// A service that reports `packages` as what became of its driver packages.
fn start_with(packages: PackageReport) -> Running {
    let dir = Scratch(lemnos_socket_dir::scratch_dir().unwrap());
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let text = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
        [[devices]]\nid = \"thing\"\ndriver = \"fake-counter\"\n[devices.config]\nstart = 41\n\
        [[devices]]\nid = \"broken\"\ndriver = \"nothing-by-this-name\"\n\
        [[devices]]\nid = \"sensor\"\ndriver = \"fake-counter\"\nlink = \"receiver\"\n\
        [[devices]]\nid = \"receiver\"\ndriver = \"fake-counter\"\nlink = \"isp\"\n\
        [[devices]]\nid = \"isp\"\ndriver = \"fake-counter\"\n\
        [[devices]]\nid = \"stray\"\ndriver = \"fake-counter\"\nlink = \"nowhere\"\n\
        [[devices]]\nid = \"round\"\ndriver = \"fake-counter\"\nlink = \"about\"\n\
        [[devices]]\nid = \"about\"\ndriver = \"fake-counter\"\nlink = \"round\"\n\
        [[devices]]\nid = \"mag\"\ndriver = \"fake-magnetometer\"\n[devices.config]\nrefusal = \"absent\"\n";
    let config = Config {
        socket: socket.clone(),
        name: "t".to_string(),
        // Lenient: the two devices that link to each other are a loop, which the strict reader
        // refuses and the daemon starts without (the device that closes it is refused).
        board: parse_lenient(text).unwrap(),
        drivers: vec![entry::<FakeCounter>(), entry::<FakeMagnetometer>()],
        backend: Box::new(SimBoard::new()),
        options: lemnos_test_options::options(),
    };
    let service = Service::start_with_packages(config, packages).unwrap();
    Running {
        _dir: dir,
        _service: service,
        socket,
    }
}

/// Runs the tool. A describe waits for a driver in a tick or a call (see `Host::describe`), so
/// the answer is the answer: there is no asking again.
fn ctl(running: &Running, words: &[&str]) -> Result<String, String> {
    let mut args = vec!["--socket".to_string(), running.socket.display().to_string()];
    args.extend(words.iter().map(ToString::to_string));
    let mut out = Vec::new();
    lemnos_ctl::run(&args, &mut out)?;
    Ok(String::from_utf8(out).unwrap())
}

#[test]
fn list_shows_every_device_and_why_one_is_down() {
    let running = start();
    let text = ctl(&running, &["list"]).unwrap();
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 9);
    assert!(rows[0].starts_with("thing "));
    assert!(rows[0].contains("running"));
    assert!(rows[0].contains("example.counter/1"));
    assert!(!rows[0].contains("->"), "wired to nothing");
    assert!(rows[1].contains("retrying"));
    assert!(rows[1].contains("no driver named"));
    // What a device is wired to, as the board file's `link` has it.
    assert!(rows[2].starts_with("sensor "));
    assert!(rows[2].ends_with("  -> receiver"), "{}", rows[2]);
    assert!(rows[3].ends_with("  -> isp"), "{}", rows[3]);
    assert!(rows[4].starts_with("isp ") && !rows[4].contains("->"));
}

#[test]
fn chain_follows_a_device_to_what_it_is_wired_to() {
    let running = start();
    let names = |from: &str| -> Vec<String> {
        ctl(&running, &["chain", from])
            .unwrap()
            .lines()
            .map(|row| row.split_whitespace().next().unwrap().to_string())
            .collect()
    };
    // The tool has no code for a sensor, a receiver or an ISP: the board's links are all it has.
    assert_eq!(names("sensor"), ["sensor", "receiver", "isp"]);
    assert_eq!(names("receiver"), ["receiver", "isp"]);
    assert_eq!(names("thing"), ["thing"]);
    let text = ctl(&running, &["chain", "sensor"]).unwrap();
    assert!(text.lines().all(|row| row.contains("running")), "{text}");
    // Where the board's links lead nowhere, or round, it says so and ends.
    let stray = ctl(&running, &["chain", "stray"]).unwrap();
    assert_eq!(stray.lines().count(), 2);
    assert!(stray.ends_with("-> nowhere: no such device\n"), "{stray}");
    let round = ctl(&running, &["chain", "round"]).unwrap();
    assert_eq!(names("round")[..2], ["round", "about"]);
    assert!(round.ends_with("-> round: already above\n"), "{round}");
    assert!(
        ctl(&running, &["chain", "nothing"])
            .unwrap_err()
            .contains("no device")
    );
}

#[test]
fn describe_comes_from_the_device() {
    let running = start();
    let text = ctl(&running, &["describe", "thing"]).unwrap();
    assert!(text.contains("example.counter/1"));
    assert!(text.contains("set(value: u32) -> ()"));
    assert!(text.contains("control target"));
}

#[test]
fn read_gets_one_value_or_all() {
    let running = start();
    assert_eq!(
        ctl(&running, &["read", "thing", "count"]).unwrap(),
        "count = 42\n"
    );
    assert_eq!(ctl(&running, &["read", "thing"]).unwrap(), "count = 43\n");
}

#[test]
fn set_writes_a_control_and_refuses_a_value() {
    let running = start();
    ctl(&running, &["set", "thing", "target", "9"]).unwrap();
    assert_eq!(ctl(&running, &["call", "thing", "peek"]).unwrap(), "9\n");
    assert!(ctl(&running, &["set", "thing", "count", "1"]).is_err());
}

#[test]
fn call_reaches_any_method_by_name_or_with_its_tag() {
    let running = start();
    assert_eq!(ctl(&running, &["call", "thing", "get"]).unwrap(), "42\n");
    assert_eq!(
        ctl(&running, &["call", "thing", "example.counter/1:get"]).unwrap(),
        "43\n"
    );
    assert_eq!(ctl(&running, &["call", "thing", "set", "5"]).unwrap(), "");
    assert!(ctl(&running, &["call", "thing", "set", "lots"]).is_err());
    assert!(ctl(&running, &["call", "thing", "nope"]).is_err());
}

#[test]
fn watch_prints_as_many_as_asked_for() {
    let running = start();
    let text = ctl(
        &running,
        &[
            "watch",
            "thing",
            "count",
            "--period-ms",
            "1",
            "--count",
            "3",
        ],
    )
    .unwrap();
    assert_eq!(text.lines().count(), 3);
    assert!(text.lines().all(|l| l.starts_with("count = ")));
}

#[test]
fn off_and_on_take_effect() {
    let running = start();
    ctl(&running, &["off", "thing"]).unwrap();
    assert!(
        ctl(&running, &["list"])
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .contains("off")
    );
    assert!(ctl(&running, &["call", "thing", "get"]).is_err());
    ctl(&running, &["on", "thing"]).unwrap();
    assert_eq!(ctl(&running, &["call", "thing", "peek"]).unwrap(), "41\n");
}

#[test]
fn unknown_things_are_explained() {
    let running = start();
    assert!(
        ctl(&running, &["read", "ghost"])
            .unwrap_err()
            .contains("ghost")
    );
    assert!(
        ctl(&running, &["read", "thing", "ghost"])
            .unwrap_err()
            .contains("ghost")
    );
    assert!(
        ctl(&running, &["nonsense"])
            .unwrap_err()
            .contains("lemnos-ctl")
    );
}

#[test]
fn read_and_watch_of_a_device_that_is_not_running_say_its_state_and_reason() {
    // `mag` is absent at bind: nothing is bound, so it has no items. Its read is an error that
    // names the state and the reason, and the exit is non-zero (the error is what `main` prints).
    let running = start();
    let err = ctl(&running, &["read", "mag"]).unwrap_err();
    assert!(err.starts_with("mag is retrying: "), "{err}");
    assert!(err.contains("fake refusal: absent"), "{err}");
    let err = ctl(&running, &["read", "mag", "count"]).unwrap_err();
    assert!(err.starts_with("mag is retrying: "), "{err}");
    let err = ctl(&running, &["watch", "mag", "count", "--count", "1"]).unwrap_err();
    assert!(err.starts_with("mag is retrying: "), "{err}");
    // A device the board names with no driver says that: its state is the host's reason.
    let err = ctl(&running, &["read", "broken"]).unwrap_err();
    assert!(err.starts_with("broken is retrying: "), "{err}");
    assert!(err.contains("no driver named"), "{err}");
    // A device that is off says so.
    ctl(&running, &["off", "thing"]).unwrap();
    let err = ctl(&running, &["read", "thing"]).unwrap_err();
    assert!(err.starts_with("thing is off"), "{err}");
    // A running device still reads.
    ctl(&running, &["on", "thing"]).unwrap();
    assert_eq!(
        ctl(&running, &["read", "thing", "count"]).unwrap(),
        "count = 42\n"
    );
}

#[test]
fn call_of_a_device_that_is_not_running_says_its_state_and_reason() {
    // `mag` is absent at bind and retrying. Its driver's `read` is listed, so the call reaches the
    // host, which refuses it. The refusal says the same as `read` does, not only the method and the status.
    let running = start();
    let err = ctl(&running, &["call", "mag", "read"]).unwrap_err();
    assert!(err.starts_with("mag is retrying: "), "{err}");
    assert!(err.contains("fake refusal: absent"), "{err}");
    // The sentence is the one `read` prints; only the retry countdown may differ between the two.
    let read = ctl(&running, &["read", "mag"]).unwrap_err();
    let sentence = |text: &str| text.split(", next try").next().unwrap().to_string();
    assert_eq!(sentence(&err), sentence(&read));
    // A device that is off says so.
    ctl(&running, &["off", "thing"]).unwrap();
    let err = ctl(&running, &["call", "thing", "peek"]).unwrap_err();
    assert!(err.starts_with("thing is off"), "{err}");
    // A running device still calls.
    ctl(&running, &["on", "thing"]).unwrap();
    assert_eq!(ctl(&running, &["call", "thing", "peek"]).unwrap(), "41\n");
}

#[test]
fn packages_shows_what_was_loaded_and_why_the_rest_was_refused() {
    // A service with packages off says so.
    assert_eq!(
        ctl(&start(), &["packages"]).unwrap(),
        "packages off: no package directory is configured\n"
    );

    // A real scan of a directory holding a file that is no package, in open mode, and beside it
    // a package that loaded.
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    std::fs::create_dir_all(&*dir).unwrap();
    std::fs::write(dir.join("junk.so"), "not a shared object").unwrap();
    let mut drivers = vec![entry::<FakeCounter>()];
    let mut report = add_packages(
        &mut drivers,
        &PackageConfig {
            dir: Some(dir.clone()),
            keys: None,
            open: true,
        },
    );
    assert_eq!(report.mode, PackageMode::Open);
    report.files.insert(
        0,
        PackageFile {
            path: "/packages/good.so".into(),
            driver: Some("some-driver".to_string()),
            reason: String::new(),
        },
    );
    let junk = dir.join("junk.so").display().to_string();
    let width = junk.len();
    assert_eq!(
        ctl(&start_with(report), &["packages"]).unwrap(),
        format!(
            "packages open: any package in the directory runs\n\
             {:width$}  loaded   some-driver\n\
             {junk}  refused  not a driver package: not a shared object\n",
            "/packages/good.so"
        )
    );

    // Signed mode with no keys: nothing was looked at, and the reason is there to read.
    let report = add_packages(
        &mut drivers,
        &PackageConfig {
            dir: Some(dir.clone()),
            keys: None,
            open: false,
        },
    );
    let text = ctl(&start_with(report), &["packages"]).unwrap();
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(
        rows[0],
        "packages signed: only packages signed by a trusted key run"
    );
    assert!(
        rows[1].ends_with("not used: signed mode needs a key file"),
        "{text}"
    );
    assert_eq!(rows.len(), 2);
    let _ = std::fs::remove_dir_all(dir);
}

/// Writes `text` to a board file of its own and runs `validate` on it, with no daemon.
fn validate(text: &str) -> Result<String, String> {
    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    std::fs::create_dir_all(&*dir).unwrap();
    let path = dir.join("board.toml");
    std::fs::write(&path, text).unwrap();
    let mut out = Vec::new();
    // No daemon is listening there: validate never connects.
    let args = [
        "--socket".to_string(),
        dir.join("nobody").display().to_string(),
        "validate".to_string(),
        "--socs".to_string(),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../socs")
            .display()
            .to_string(),
        path.display().to_string(),
    ];
    let result = lemnos_ctl::run(&args, &mut out).map(|()| String::from_utf8(out).unwrap());
    std::fs::remove_dir_all(&*dir).unwrap();
    result
}

const HEAD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n";

/// A board whose slot device keeps the tryboot record states what the Pi firmware reads by itself;
/// `validate` refuses one that does not, by key, with the image builder's own rule.
#[test]
fn validate_refuses_a_tryboot_board_without_its_firmware_keys_by_name() {
    let slots = "[[devices]]\nid = \"slots\"\ndriver = \"system-slots\"\nconfig = { data = \"/data\", boot = \"/boot/firmware\", record = \"tryboot\", boot_sources = [\"rpi-boot-mode-1=/soc@107c000000/mmc@fff000\"], boot_args = \"os\", reserve_mb = 2048, keep = 3 }\n";
    let head = HEAD.replace("id = \"t\"\n", "id = \"t\"\nsoc = \"bcm2712-rp1\"\n");
    let names = "device_tree_names = [\"bcm2712-rpi-5-b.dtb\"]\n";
    let files = "firmware_files = [\"overlay_map.dtb\", \"hat_map.dtb\"]\n";
    let eeprom =
        "[boot.eeprom]\nbuild = \"2026-05-12\"\nmax_restarts = 3\nreboot_on_fatal_error = true\n";
    let board = |boot: &str, eeprom: &str| format!("{head}[boot]\n{boot}{eeprom}{slots}");
    let why = validate(&board(files, eeprom)).unwrap_err();
    assert!(why.ends_with("[boot] device_tree_names is not set: the firmware loads the device tree by its own default names for the board, and no device_tree= line is written; state them"), "{why}");
    let why = validate(&board(names, eeprom)).unwrap_err();
    assert!(
        why.contains("[boot] firmware_files does not list overlay_map.dtb"),
        "{why}"
    );
    let why = validate(&board(&format!("{names}{files}"), "")).unwrap_err();
    assert!(why.ends_with("[boot.eeprom] is not set: a Raspberry Pi 5 board states what its bootloader EEPROM holds (build, max_restarts, reboot_on_fatal_error; a setting the EEPROM does not hold is \"not set\")"), "{why}");
    // A description: a setting the EEPROM does not hold is "not set", and is accepted.
    let unset = "[boot.eeprom]\nbuild = \"2025-12-08\"\nmax_restarts = \"not set\"\nreboot_on_fatal_error = \"not set\"\n";
    validate(&board(&format!("{names}{files}"), unset)).unwrap();
    // Each setting is stated: left out, the board file is refused.
    let missing = unset.replace("max_restarts = \"not set\"\n", "");
    assert!(
        validate(&board(&format!("{names}{files}"), &missing))
            .unwrap_err()
            .contains("max_restarts")
    );
    let word = unset.replace("max_restarts = \"not set\"", "max_restarts = \"unset\"");
    assert!(validate(&board(&format!("{names}{files}"), &word)).is_err());
    validate(&board(&format!("{names}{files}"), eeprom)).unwrap();
}

/// `validate` says which devices only their users may drive, and by whom; more than one user is
/// said, since two writers of one device is a mistake the key can't see.
#[test]
fn validate_lists_the_devices_only_their_users_may_drive() {
    let strip = "[[devices]]\nid = \"light\"\ndriver = \"x\"\ncallers = \"users\"\n";
    let one = "[[devices]]\nid = \"indicator\"\ndriver = \"y\"\nuses = { pixels = \"light\" }\n";
    let two = "[[devices]]\nid = \"status\"\ndriver = \"z\"\nuses = { pixels = \"light\" }\n";
    let text = validate(&format!("{HEAD}{strip}{one}")).unwrap();
    assert!(
        text.contains("callers: light is driven only by indicator\n"),
        "{text}"
    );
    let text = validate(&format!("{HEAD}{strip}{one}{two}")).unwrap();
    assert!(
        text.contains(
            "callers: light is driven only by indicator, status: more than one device drives it, \
             and nothing arbitrates between them"
        ),
        "{text}"
    );
    let error = validate(&format!("{HEAD}{strip}")).unwrap_err();
    assert!(error.contains("no device uses it"), "{error}");
    let plain = validate(&format!(
        "{HEAD}{one}[[devices]]\nid = \"light\"\ndriver = \"x\"\n"
    ))
    .unwrap();
    assert!(!plain.contains("callers:"), "{plain}");
}

#[test]
fn validate_shows_the_defaults_with_no_host_section() {
    let text = validate(&format!("{HEAD}[[devices]]\nid = \"a\"\ndriver = \"x\"\n")).unwrap();
    assert!(text.contains("board \"t\", 1 devices"), "{text}");
    assert!(
        text.contains("host: call deadline 2000 ms, first retry 1000 ms, retry cap 8000 ms"),
        "{text}"
    );
    assert!(
        text.contains("restarts: degraded past 5 in 60 s\n"),
        "{text}"
    );
    assert!(text.contains("auto-off: none"), "{text}");
}

#[test]
fn validate_shows_what_the_host_section_and_the_devices_set() {
    let text = validate(&format!(
        "{HEAD}[host]\ncall_deadline_ms = 500\nretry_first_ms = 250\nretry_cap_ms = 4000\n\
         restart_warn = 2\nrestart_window_s = 30\n\
         [[devices]]\nid = \"a\"\ndriver = \"x\"\nauto_off_after = 3\n\
         [[devices]]\nid = \"b\"\ndriver = \"x\"\n"
    ))
    .unwrap();
    assert!(
        text.contains("host: call deadline 500 ms, first retry 250 ms, retry cap 4000 ms"),
        "{text}"
    );
    assert!(
        text.contains("restarts: degraded past 2 in 30 s\n"),
        "{text}"
    );
    assert!(text.contains("auto-off: a after 3\n"), "{text}");
}

#[test]
fn validate_refuses_a_retry_cap_past_eight_seconds_and_says_why() {
    let error = validate(&format!("{HEAD}[host]\nretry_cap_ms = 9000\n")).unwrap_err();
    assert!(error.contains("retry_cap_ms"), "{error}");
    assert!(error.contains("8 s"), "{error}");
}

#[test]
fn validate_refuses_bad_host_settings_by_name() {
    for (keys, named) in [
        ("[host]\ncall_deadline_ms = 0\n", "call_deadline_ms"),
        (
            "[host]\nretry_first_ms = 5000\nretry_cap_ms = 1000\n",
            "retry_first_ms",
        ),
        ("[host]\nauto_off = true\n", "auto_off"),
        (
            "[[devices]]\nid = \"a\"\ndriver = \"x\"\nauto_off_after = 0\n",
            "auto_off_after",
        ),
    ] {
        let error = validate(&format!("{HEAD}{keys}")).unwrap_err();
        assert!(error.contains(named), "{keys}: {error}");
    }
}

#[test]
fn validate_names_a_file_it_cant_read() {
    let mut out = Vec::new();
    let error = lemnos_ctl::run(
        &[
            "validate".to_string(),
            "/nonexistent/board.toml".to_string(),
        ],
        &mut out,
    )
    .unwrap_err();
    assert!(error.starts_with("/nonexistent/board.toml: "), "{error}");
    assert!(lemnos_ctl::run(&["validate".to_string()], &mut out).is_err());
}

/// Counts to what it is asked, one step per millisecond, and ends with the count. Asked for 0,
/// it fails.
#[lemnos_core::contract("counting", version = 1)]
pub trait Counting {
    #[method(1, job, stall = 60, result = bytes)]
    fn count(&mut self, to: u32) -> lemnos_core::Result<lemnos_core::JobId>;
}

#[lemnos_core::driver("counting", provides = [Counting])]
pub struct Counter {
    counting: Option<(u32, u32)>,
}

impl lemnos_core::Lifecycle for Counter {
    type Needs = CounterNeeds;
    const TICKS: bool = true;
    const JOBS: bool = true;

    fn start(_: CounterNeeds, _: &lemnos_core::Config<'_>) -> lemnos_core::Result<Self> {
        Ok(Self { counting: None })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        let (done, to) = self.counting.as_mut()?;
        if *done >= *to {
            return None;
        }
        *done += 1;
        Some(now_ns + 1_000_000)
    }

    fn job(
        &mut self,
        _: lemnos_core::JobId,
        result: &mut lemnos_core::Reply<'_>,
    ) -> lemnos_core::JobState {
        use lemnos_core::{Encode, JobState, Status};
        match self.counting {
            Some((_, 0)) => {
                self.counting = None;
                JobState::Finished(Status::INVALID_ARGUMENT)
            }
            Some((done, to)) if done < to => JobState::Running {
                done: u64::from(done),
                total: u64::from(to),
            },
            Some((done, _)) => {
                self.counting = None;
                JobState::Finished(match done.encode(result) {
                    Ok(()) => Status::OK,
                    Err(status) => status,
                })
            }
            None => JobState::Finished(Status::NOT_FOUND),
        }
    }
}

impl Counting for Counter {
    fn count(&mut self, to: u32) -> lemnos_core::Result<lemnos_core::JobId> {
        self.counting = Some((0, to));
        Ok(lemnos_core::JobId(1))
    }
}

fn start_counting() -> (Running, PathBuf) {
    let dir = Scratch(lemnos_socket_dir::scratch_dir().unwrap());
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let kept = dir.to_path_buf();
    let text = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
        [[devices]]\nid = \"counter\"\ndriver = \"counting\"\n";
    let service = Service::start(Config {
        socket: socket.clone(),
        name: "t".to_string(),
        board: parse(text).unwrap(),
        drivers: vec![entry::<Counter>()],
        backend: Box::new(SimBoard::new()),
        options: lemnos_test_options::options(),
    })
    .unwrap();
    (
        Running {
            _dir: dir,
            _service: service,
            socket,
        },
        kept,
    )
}

#[test]
fn a_job_method_runs_as_a_job_with_its_progress() {
    let (running, dir) = start_counting();
    let described = ctl(&running, &["describe", "counter"]).unwrap();
    assert!(described.contains("-> job"), "{described}");
    let text = ctl(&running, &["call", "counter", "count", "20"]).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with("job 0x") && lines[0].ends_with(" started"),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("progress ") && l.ends_with("/20")),
        "{text}"
    );
    assert!(
        lines.last().unwrap().ends_with(" done: 14 00 00 00"),
        "{text}"
    );
    let failed = ctl(&running, &["call", "counter", "count", "0"]).unwrap_err();
    assert!(failed.ends_with("failed: status -22"), "{failed}");
    drop(running);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn validate_refuses_a_link_to_a_device_the_board_does_not_have() {
    let error = validate(&format!(
        "{HEAD}[[devices]]\nid = \"cam0-sensor\"\ndriver = \"ov9782\"\nlink = \"cam0-recevier\"\n"
    ))
    .unwrap_err();
    assert!(error.contains("\"cam0-sensor\""), "{error}");
    assert!(error.contains("\"cam0-recevier\""), "{error}");
    assert!(error.contains("doesn't have"), "{error}");
}

#[test]
fn validate_refuses_a_link_to_the_device_itself() {
    let error = validate(&format!(
        "{HEAD}[[devices]]\nid = \"a\"\ndriver = \"x\"\nlink = \"a\"\n"
    ))
    .unwrap_err();
    assert!(error.contains("linked to itself"), "{error}");
}

#[test]
fn validate_accepts_links_between_devices_the_board_has() {
    validate(&format!(
        "{HEAD}[[devices]]\nid = \"s\"\ndriver = \"x\"\nlink = \"r\"\n\
         [[devices]]\nid = \"r\"\ndriver = \"x\"\n"
    ))
    .unwrap();
}

/// A board whose `n` front ends link one back end that reads a lend, the back end's config stream
/// with `job_slots` slots.
fn shared_back_end(n: usize, job_slots: u32) -> String {
    let mut text = format!(
        "{HEAD}[[devices]]\nid = \"be\"\ndriver = \"x\"\nlend = \"output0\"\n\
         [devices.streams.config]\nbuffers = 4\nbuffer_bytes = 64\njob_slots = {job_slots}\n"
    );
    for i in 0..n {
        text.push_str(&format!(
            "[[devices]]\nid = \"fe{i}\"\ndriver = \"x\"\nlink = \"be\"\n"
        ));
    }
    text
}

/// More devices link a lend's reader than a lend reads (4): refused, naming the file, the reader and
/// every device, never cut to the first four.
#[test]
fn validate_refuses_more_than_four_devices_linking_one_lend() {
    let error = validate(&shared_back_end(5, 16)).unwrap_err();
    assert!(error.contains("board.toml"), "{error}");
    assert!(
        error.contains(
            "device \"be\" reads a lend from 5 devices (fe0, fe1, fe2, fe3, fe4); a lend reads at most 4"
        ),
        "{error}"
    );
    validate(&shared_back_end(4, 16)).unwrap();
}

/// A lend's reader with n upstreams and fewer than 2n job slots on a stream is named as a warning:
/// the board is still valid.
#[test]
fn validate_warns_when_a_shared_lend_reader_has_too_few_job_slots() {
    let text = validate(&shared_back_end(2, 3)).unwrap();
    assert!(
        text.contains(
            "warning: device \"be\" reads a lend from 2 devices, and its stream \"config\" has 3 job slots: give it at least 4, 2 for each"
        ),
        "{text}"
    );
    let text = validate(&shared_back_end(2, 4)).unwrap();
    assert!(!text.contains("job slots"), "{text}");
    let text = validate(&shared_back_end(1, 1)).unwrap();
    assert!(!text.contains("job slots"), "one upstream: {text}");
}
