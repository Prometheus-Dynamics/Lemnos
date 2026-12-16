//! `lemnos-ctl health` against a running daemon.

#[path = "support/scratch.rs"]
mod scratch;

use std::time::{Duration, Instant};

use lemnos_fake_devices::FakeCounter;
use lemnos_host::board::parse;
use lemnos_host::entry;
use lemnos_sim::SimBoard;
use lemnosd::{Config, Service};
use scratch::Scratch;

fn ctl(socket: &std::path::Path, words: &[&str]) -> Result<String, String> {
    let mut args = vec!["--socket".to_string(), socket.display().to_string()];
    args.extend(words.iter().map(ToString::to_string));
    let mut out = Vec::new();
    lemnos_ctl::run(&args, &mut out)?;
    Ok(String::from_utf8(out).expect("utf-8"))
}

#[test]
fn health_prints_daemon_liveness_and_device_counts() {
    let dir = Scratch(lemnos_socket_dir::scratch_dir().unwrap());
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let text = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
        [[devices]]\nid = \"a\"\ndriver = \"fake-counter\"\n\
        [[devices]]\nid = \"b\"\ndriver = \"fake-counter\"\n\
        [[devices]]\nid = \"broken\"\ndriver = \"nothing-by-this-name\"\n";
    let config = Config {
        socket: socket.clone(),
        name: "t".to_string(),
        board: parse(text).unwrap(),
        drivers: vec![entry::<FakeCounter>()],
        backend: Box::new(SimBoard::new()),
        options: lemnos_test_options::options(),
    };
    let _service = Service::start(config).expect("service start");

    let deadline = Instant::now() + Duration::from_secs(3);
    let output = loop {
        let out = ctl(&socket, &["health"]).expect("lemnos-ctl health");
        if out.contains("alive: yes") {
            break out;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for alive: yes; last output:\n{out}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        output,
        "alive: yes\ndevices: 3 (running 2, degraded 0, failed 1, retrying 1, off 0)\n"
    );

    ctl(&socket, &["off", "b"]).expect("off b");
    let after_off = ctl(&socket, &["health"]).expect("lemnos-ctl health after off");
    assert_eq!(
        after_off,
        "alive: yes\ndevices: 3 (running 1, degraded 0, failed 1, retrying 1, off 1)\n"
    );
}
