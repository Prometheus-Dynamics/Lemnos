//! `lemnos-ctl show` and `lemnos-ctl call` on the `rpi-throttled` (`system.throttled/1`) device.

#[path = "support/scratch.rs"]
mod scratch;
use scratch::Scratch;
use std::path::PathBuf;
use std::time::Duration;

use lemnos_host::Options;
use lemnos_host::board::parse;
use lemnos_sim::SimBoard;
use lemnosd::{Config, Service};

struct Running {
    _service: Service,
    socket: PathBuf,
    _dir: Scratch,
}

fn start(sim_word: u32) -> Running {
    let dir = Scratch(lemnos_socket_dir::scratch_dir().unwrap());
    std::fs::create_dir_all(&*dir).unwrap();
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let text = format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"throttled\"\ndriver = \"rpi-throttled\"\nlabel = \"Firmware throttled\"\n\
         config = {{ sim_word = {sim_word} }}\n"
    );
    let config = Config {
        socket: socket.clone(),
        name: "throttled-test".to_string(),
        board: parse(&text).unwrap(),
        drivers: lemnosd::builtin::drivers(),
        backend: Box::new(SimBoard::new()),
        options: Options {
            call_deadline: Duration::from_millis(500),
            ..Options::default()
        },
    };
    let service = Service::start(config).unwrap();
    Running {
        _dir: dir,
        _service: service,
        socket,
    }
}

fn run_ctl(running: &Running, extra: &[&str]) -> String {
    let mut args = vec!["--socket".to_string(), running.socket.display().to_string()];
    args.extend(extra.iter().map(|s| (*s).to_string()));
    let mut out = Vec::new();
    lemnos_ctl::run(&args, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn show_and_call_report_named_bits_without_clearing_sticky_flags() {
    // 0x5_0001 = under_voltage_now | under_voltage_occurred | throttled_occurred
    let running = start(0x5_0001);

    let panel = run_ctl(&running, &["show", "throttled"]);
    assert!(panel.starts_with("Firmware throttled\n"), "{panel}");
    assert!(panel.contains("  kind     system\n"), "{panel}");
    assert!(panel.contains("  raw  "), "{panel}");
    assert!(panel.contains("  under_voltage_now  "), "{panel}");
    assert!(panel.contains("  throttled_occurred  "), "{panel}");

    let first = run_ctl(&running, &["call", "throttled", "read"]);
    assert!(first.contains("raw: 327681"), "{first}");
    assert!(first.contains("under_voltage_now: true"), "{first}");
    assert!(first.contains("frequency_capped_now: false"), "{first}");
    assert!(first.contains("throttled_now: false"), "{first}");
    assert!(
        first.contains("soft_temperature_limit_now: false"),
        "{first}"
    );
    assert!(first.contains("under_voltage_occurred: true"), "{first}");
    assert!(
        first.contains("frequency_capped_occurred: false"),
        "{first}"
    );
    assert!(first.contains("throttled_occurred: true"), "{first}");
    assert!(
        first.contains("soft_temperature_limit_occurred: false"),
        "{first}"
    );

    // Second read returns the exact same sticky bits.
    let second = run_ctl(&running, &["call", "throttled", "read"]);
    assert_eq!(first, second);
}
