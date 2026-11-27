#![cfg(feature = "async")]

use lemnos_driver_jd9365::{
    ColorFormat, DsiLanes, EXPECTED_ID, InitCmd, Jd9365, PanelConfig, Status, cmd,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockDsiCommandBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn jd9365_bus() -> MockDsiCommandBus {
    MockDsiCommandBus::new()
        .with_read_response(cmd::RDDID, &EXPECTED_ID)
        .with_read_response(cmd::RDDPM, &[0x9C])
        .with_pending_polls(1)
}

#[test]
fn async_probe_init_and_controls_match_sync() {
    let bus = jd9365_bus();
    let cfg = PanelConfig {
        lanes: DsiLanes::Lanes2,
        format: ColorFormat::Rgb888,
        madctl: Some(0x00),
        verify_id: true,
    };
    let mut panel = Jd9365::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();
    let table = [InitCmd::with_delay(cmd::SWITCH_PAGE, &[0x01], 5)];

    block_on(async {
        assert_eq!(panel.read_id_async().await.unwrap(), EXPECTED_ID);
        panel.init_async(&table, &mut delay).await.unwrap();
        assert!(panel.read_power_mode_async().await.unwrap().is_active());
        panel.set_display_on_async(false).await.unwrap();
        panel.set_display_on_async(true).await.unwrap();
        panel.set_sleep_async(true, &mut delay).await.unwrap();
        panel.set_tearing_effect_async(Some(0x00)).await.unwrap();

        bus.fail_next(ErrorKind::Timeout);
        assert_eq!(panel.read_power_mode_async().await, Err(Status::TIMED_OUT));
    });
    assert_eq!(delay.total_ns, 265_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = jd9365_bus();
    bus.set_logging(false);
    let mut panel = Jd9365::new(bus, PanelConfig::default());
    let mut delay = MockDelay::new();

    let (_, allocs) = allocations(|| {
        block_on(async {
            panel.init_async(&[], &mut delay).await.unwrap();
            assert!(panel.read_power_mode_async().await.unwrap().is_active());
            panel.set_display_on_async(false).await.unwrap();
            panel.set_display_on_async(true).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_non_zero_page_table_entries_keep_parameters() {
    use lemnos_hal::mock::DsiRecord;

    let bus = jd9365_bus();
    let cfg = PanelConfig {
        verify_id: false,
        ..PanelConfig::default()
    };
    let mut panel = Jd9365::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();
    let table = [
        InitCmd::new(cmd::SWITCH_PAGE, &[0x02]),
        InitCmd::new(0x11, &[0x4B]),
        InitCmd::new(0x29, &[0x48]),
    ];

    block_on(panel.init_async(&table, &mut delay)).unwrap();
    let records = bus.records();
    assert_eq!(
        records[0..3],
        [
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x02]),
            DsiRecord::Write(0x11, vec![0x4B]),
            DsiRecord::Write(0x29, vec![0x48]),
        ]
    );
    assert_eq!(records[3], DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x00]));
    assert_eq!(
        records[records.len() - 2..],
        [
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    assert_eq!(delay.total_ns, 140_000_000);
}
