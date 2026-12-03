//! `lemnos-ctl show` and `lemnos-ctl read` on the `system-stats` (`system.stats/1`) device.

#[path = "support/scratch.rs"]
mod scratch;

use lemnos_host::board::parse;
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
fn show_and_read_system_stats_via_lemnos_ctl() {
    let dir = Scratch(lemnos_socket_dir::scratch_dir().unwrap());
    let proc = dir.join("proc");
    std::fs::create_dir_all(&proc).unwrap();
    std::fs::write(proc.join("stat"), "cpu  100 20 50 800 30 5 5 0 0 0\n").unwrap();
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal:        4096000 kB\nMemFree:         1024000 kB\nMemAvailable:    3072000 kB\n",
    )
    .unwrap();
    std::fs::write(proc.join("loadavg"), "0.42 1.25 0.99 2/314 1923\n").unwrap();
    std::fs::write(proc.join("uptime"), "1234.56 4800.12\n").unwrap();

    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();
    let text = format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"stats\"\ndriver = \"system-stats\"\n\
         [devices.config]\nproc_root = \"{}\"\n",
        proc.display()
    );
    let config = Config {
        socket: socket.clone(),
        name: "t".to_string(),
        board: parse(&text).unwrap(),
        drivers: lemnosd::builtin::drivers(),
        backend: Box::new(SimBoard::new()),
        options: lemnos_test_options::options(),
    };
    let _service = Service::start(config).expect("service start");

    let shown = ctl(&socket, &["show", "stats"]).expect("show stats");
    assert!(shown.contains("system.stats/1"), "{shown}");
    assert!(shown.contains("cpu_busy"), "{shown}");
    assert!(shown.contains("mem_available_kib"), "{shown}");
    assert!(shown.contains("load_1m"), "{shown}");
    assert!(shown.contains("uptime_s"), "{shown}");

    let read = ctl(&socket, &["read", "stats"]).expect("read stats");
    assert!(read.contains("mem_total_kib"), "{read}");
    assert!(read.contains("4096000"), "{read}");
    assert!(read.contains("load_5m"), "{read}");
    assert!(read.contains("1.25"), "{read}");
    assert!(read.contains("uptime_s"), "{read}");
    assert!(read.contains("1234.56"), "{read}");
}
