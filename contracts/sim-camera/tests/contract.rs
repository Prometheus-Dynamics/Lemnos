use lemnos_contract_sim_camera::{
    LOG_HEADER, LogRecord, MAX_LATCH_WAIT_MS, SimCamera, read_log, write_log_record,
};
use lemnos_core::{Contract, Status};

#[test]
fn the_tag_and_numbers_are_stable() {
    let info = <dyn SimCamera as Contract>::INFO;
    assert_eq!(info.tag.as_str(), "sim.camera/1");
    let ids: Vec<_> = info.methods.iter().map(|m| (m.name, m.id)).collect();
    assert_eq!(
        ids,
        [
            ("info", 1),
            ("set_pace", 2),
            ("now", 3),
            ("advance_to", 4),
            ("grant", 5),
            ("latched", 6),
            ("pause", 7),
            ("stalled_from", 8),
            ("fail_starts", 9),
            ("receiver_gone", 10),
            ("sensor_fault", 11),
            ("fault_consumer", 12),
            ("frame_codes", 13),
            ("last_written", 14),
            ("writes", 15),
            ("take_log", 16),
            ("hold", 17),
        ]
    );
    // Under the host's call deadline (2 s by default).
    const { assert!(MAX_LATCH_WAIT_MS < 2000) };
}

#[test]
fn log_records_round_trip_in_order() {
    let mut log = [0u8; 64];
    let mut at = 0;
    for (device, method) in [("cam0-sensor", "start"), ("cam1-receiver", "stop")] {
        at += write_log_record(&LogRecord { device, method }, &mut log[at..]).unwrap();
    }
    let read: Vec<_> = read_log(&log[..at]).map(Result::unwrap).collect();
    assert_eq!(
        read,
        [
            LogRecord {
                device: "cam0-sensor",
                method: "start"
            },
            LogRecord {
                device: "cam1-receiver",
                method: "stop"
            },
        ]
    );
    assert_eq!(
        at,
        2 * LOG_HEADER + "cam0-sensorstartcam1-receiverstop".len()
    );
}

#[test]
fn a_record_that_does_not_fit_or_is_cut_short_is_refused() {
    let record = LogRecord {
        device: "cam0-sensor",
        method: "start",
    };
    assert_eq!(
        write_log_record(&record, &mut [0u8; 4]),
        Err(Status::BUFFER_TOO_SMALL)
    );
    let mut log = [0u8; 32];
    let n = write_log_record(&record, &mut log).unwrap();
    let mut read = read_log(&log[..n - 1]);
    assert_eq!(read.next(), Some(Err(Status::INVALID_ARGUMENT)));
    assert_eq!(read.next(), None);
}
