//! A client lemnosd refuses, or serves without some of its parts, is named in a warning: a client
//! built against another Lemnos retrying for days must show in the board's journal.

mod common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::start_board_logged;
use lemnos_sim::SimBoard;
use lemnos_wire::{Frame, VERSION, append};

fn logged() -> (common::Running, Arc<Mutex<Vec<String>>>) {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&lines);
    let running = start_board_logged(
        "",
        Vec::new(),
        SimBoard::new(),
        None,
        Some(Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_string());
        })),
    );
    (running, lines)
}

/// Sends `hello`, reads until the daemon answers, and returns the log line that has `needle`.
fn hello_and_find(
    running: &common::Running,
    lines: &Mutex<Vec<String>>,
    hello: Frame<'_>,
    needle: &str,
) -> String {
    let mut stream = UnixStream::connect(&running.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut out = Vec::new();
    append(&hello, &mut out).unwrap();
    stream.write_all(&out).unwrap();
    let mut buf = [0u8; 4096];
    let _ = stream.read(&mut buf);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(line) = lines.lock().unwrap().iter().find(|l| l.contains(needle)) {
            return line.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no line with {needle:?} in {lines:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_client_from_another_core_is_named_with_both_hashes() {
    let (running, lines) = logged();
    let line = hello_and_find(
        &running,
        &lines,
        Frame::Hello {
            core: 0x1122_3344_5566_7788,
            parts: lemnos_wire::Tail(&lemnos_wire::PART_BYTES[..]),
            lemnos: lemnos_wire::LemnosName("0.0.1"),
            version: VERSION,
            name: "old",
            events: false,
        },
        "another core protocol",
    );
    assert!(line.contains("0x1122334455667788"), "{line}");
    assert!(
        line.contains(&format!("{:#018x}", lemnos_wire::CORE_HASH)),
        "{line}"
    );
    assert!(line.contains("Lemnos 0.0.1"), "{line}");
    // The test is the client: its own process id.
    assert!(
        line.contains(&format!("pid {}", std::process::id())),
        "{line}"
    );
}

#[test]
fn a_client_whose_part_differs_is_named_with_the_part_and_both_hashes() {
    let (running, lines) = logged();
    let mut parts = lemnos_wire::PART_BYTES.to_vec();
    let mut at = 0;
    let mut theirs = 0u64;
    for name in lemnos_wire::PART_NAMES {
        let end = at + 1 + name.len() + 8;
        if name == "packages" {
            parts[end - 1] ^= 1;
            theirs = u64::from_le_bytes(parts[end - 8..end].try_into().unwrap());
        }
        at = end;
    }
    let line = hello_and_find(
        &running,
        &lines,
        Frame::Hello {
            core: lemnos_wire::CORE_HASH,
            parts: lemnos_wire::Tail(&parts[..]),
            lemnos: lemnos_wire::LemnosName(lemnos_wire::LEMNOS),
            version: VERSION,
            name: "old-packages",
            events: false,
        },
        "old-packages",
    );
    assert!(line.contains("packages (hash"), "{line}");
    assert!(line.contains(&format!("{theirs:#018x}")), "{line}");
}

#[test]
fn a_client_of_another_protocol_version_is_named() {
    let (running, lines) = logged();
    let line = hello_and_find(
        &running,
        &lines,
        Frame::Hello {
            core: lemnos_wire::CORE_HASH,
            parts: lemnos_wire::Tail(&lemnos_wire::PART_BYTES[..]),
            lemnos: lemnos_wire::LemnosName(lemnos_wire::LEMNOS),
            version: VERSION + 1,
            name: "future",
            events: false,
        },
        "\"future\"",
    );
    assert!(
        line.contains(&format!("protocol version {}", VERSION + 1)),
        "{line}"
    );
}
