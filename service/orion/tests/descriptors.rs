//! A bridge that outlives its lemnosd keeps no more descriptors for each one it has seen. Alone in its
//! binary: it counts the descriptors of the whole process.
#![allow(clippy::print_stderr)]

#[allow(dead_code)]
#[path = "support/reconnect_kit.rs"]
mod kit;
use kit::*;

/// This process's open descriptors. The listing's own is one of them, each time.
fn open() -> usize {
    std::fs::read_dir("/proc/self/fd").expect("fd").count()
}

/// Each restart of lemnosd withdraws every device's topics and declares them again. A topic withdrawn
/// gives back every descriptor it had, or a bridge runs out of them.
#[test]
fn restarts_of_lemnosd_leave_no_descriptor_open() {
    let dir = dir("descriptors");
    let lemnosd = lemnos_socket_dir::socket(&dir, "lemnosd.sock").unwrap();
    let board = orion_stubs::Board::start_with(&dir, board_options());
    let _logic = Logic::start(&dir);
    let mut service = Some(start_lemnosd(&lemnosd));
    let _bridge = start_bridge(&lemnosd, board.socket());
    let dash = dashboard(board.socket());
    let here = |dash: &orion::Orion| resource(dash, "lemnos.thing").map(|_| ());
    wait_for("the devices on Orion", || here(&dash));

    let mut counts = Vec::new();
    for _ in 0..6 {
        drop(service.take());
        wait_for("the devices gone", || here(&dash).is_none().then_some(()));
        service = Some(start_lemnosd(&lemnosd));
        wait_for("the devices back", || here(&dash));
        // What the other threads have under way settles: the count stays where it is.
        let mut last = open();
        counts.push(wait_for("a steady count", || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let now = open();
            (std::mem::replace(&mut last, now) == now).then_some(now)
        }));
    }
    // The first restart may still take what it keeps from then on.
    assert_eq!(counts[1], counts[5], "open after each restart: {counts:?}");
}
