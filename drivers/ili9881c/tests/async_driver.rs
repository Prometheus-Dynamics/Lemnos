#![cfg(feature = "async")]

use lemnos_driver_ili9881c::{
    ColorFormat, Ili9881c, InitCmd, PanelConfig, Status, cmd, page_switch_params,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{DsiRecord, MockDelay, MockDsiCommandBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SAMPLE_ID: [u8; 3] = [0x98, 0x81, 0x0C];

fn ili9881c_bus() -> MockDsiCommandBus {
    MockDsiCommandBus::new()
        .with_read_response(cmd::RDDID, &SAMPLE_ID)
        .with_read_response(cmd::RDDPM, &[0x9C])
        .with_pending_polls(1)
}

#[test]
fn async_probe_init_verbatim_table_and_controls_match_sync() {
    let bus = ili9881c_bus();
    let cfg = PanelConfig {
        format: ColorFormat::Rgb888,
        madctl: Some(0x00),
        expected_id: Some(SAMPLE_ID),
    };
    let mut panel = Ili9881c::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();
    let page3 = page_switch_params(0x03);
    let table = [
        InitCmd::new(cmd::SWITCH_PAGE, &page3),
        InitCmd::new(0x11, &[0x4B]),
        InitCmd::with_delay(0x29, &[0x48], 5),
    ];

    block_on(async {
        assert_eq!(panel.read_id_async().await, Ok(SAMPLE_ID));
        panel.init_async(&table, &mut delay).await.unwrap();
        assert!(panel.read_power_mode_async().await.unwrap().is_active());
        panel.soft_reset_async(&mut delay).await.unwrap();
        panel.set_display_on_async(false).await.unwrap();
        panel.set_display_on_async(true).await.unwrap();
        panel.set_sleep_async(true, &mut delay).await.unwrap();
        panel.set_inversion_async(true).await.unwrap();
        panel.set_tearing_effect_async(Some(0x00)).await.unwrap();
        panel.set_madctl_async(0x08).await.unwrap();
        panel
            .set_color_format_async(ColorFormat::Rgb565)
            .await
            .unwrap();

        bus.fail_next(ErrorKind::Timeout);
        assert_eq!(panel.read_power_mode_async().await, Err(Status::TIMED_OUT));
    });

    let records = bus.records();
    assert_eq!(
        records[2..5],
        [
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x03]),
            DsiRecord::Write(0x11, vec![0x4B]),
            DsiRecord::Write(0x29, vec![0x48]),
        ]
    );
    // 5 ms (table) + 120 ms (SLPOUT) + 20 ms (DISPON) + 120 ms (SWRESET) + 120 ms (SLPIN) = 385 ms.
    assert_eq!(delay.total_ns, 385_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = ili9881c_bus();
    bus.set_logging(false);
    let mut panel = Ili9881c::new(bus, PanelConfig::default());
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
