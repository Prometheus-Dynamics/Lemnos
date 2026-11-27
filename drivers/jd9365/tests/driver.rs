use lemnos_driver_jd9365::{
    ColorFormat, DsiLanes, EXPECTED_ID, InitCmd, Jd9365, PanelConfig, PowerMode, Status, cmd,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{DsiRecord, MockDelay, MockDsiCommandBus};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Default)]
struct TestPin {
    log: Vec<bool>,
    fail: Option<ErrorKind>,
}

impl PinErrorType for TestPin {
    type Error = ErrorKind;
}

impl OutputPin for TestPin {
    fn set_low(&mut self) -> Result<(), ErrorKind> {
        if let Some(kind) = self.fail {
            return Err(kind);
        }
        self.log.push(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), ErrorKind> {
        if let Some(kind) = self.fail {
            return Err(kind);
        }
        self.log.push(true);
        Ok(())
    }
}

fn jd9365_bus() -> MockDsiCommandBus {
    MockDsiCommandBus::new()
        .with_read_response(cmd::RDDID, &EXPECTED_ID)
        .with_read_response(cmd::RDDPM, &[0x9C])
}

#[test]
fn probe_checks_expected_rddid_and_rejects_mismatch() {
    let mut panel = Jd9365::new(jd9365_bus(), PanelConfig::default());
    assert_eq!(panel.read_id().unwrap(), EXPECTED_ID);
    panel.probe().unwrap();

    let bad_bus = MockDsiCommandBus::new().with_read_response(cmd::RDDID, &[0x00, 0x00, 0x00]);
    let mut bad = Jd9365::new(bad_bus.clone(), PanelConfig::default());
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
    bad_bus.clear_log();

    // With verify_id enabled, init fails before sending any vendor writes.
    let mut delay = MockDelay::new();
    let table = [InitCmd::new(cmd::SWITCH_PAGE, &[0x01])];
    assert_eq!(bad.init(&table, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(bad_bus.records(), vec![DsiRecord::Read(cmd::RDDID, 3)]);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_replays_caller_table_sets_lanes_colmod_and_wakes_panel() {
    let bus = jd9365_bus();
    let cfg = PanelConfig {
        lanes: DsiLanes::Lanes4,
        format: ColorFormat::Rgb565,
        madctl: Some(0x00),
        verify_id: true,
    };
    let mut panel = Jd9365::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    let glass_table = [
        InitCmd::new(cmd::SWITCH_PAGE, &[0x01]),
        InitCmd::with_delay(0x00, &[0x00], 5),
        InitCmd::new(cmd::SWITCH_PAGE, &[0x02]),
        InitCmd::new(0x10, &[0x12, 0x34]),
    ];

    panel.init(&glass_table, &mut delay).unwrap();

    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Read(cmd::RDDID, 3),
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x01]),
            DsiRecord::Write(0x00, vec![0x00]),
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x02]),
            DsiRecord::Write(0x10, vec![0x12, 0x34]),
            // Page 0 unlock + 4-lane select
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x00]),
            DsiRecord::Write(cmd::PASSWD1, vec![0x93]),
            DsiRecord::Write(cmd::PASSWD2, vec![0x65]),
            DsiRecord::Write(cmd::PASSWD3, vec![0xF8]),
            DsiRecord::Write(cmd::LANE_CFG, vec![DsiLanes::Lanes4.reg_value()]),
            // Format, MADCTL, SLPOUT, DISPON
            DsiRecord::Write(cmd::COLMOD, vec![0x55]),
            DsiRecord::Write(cmd::MADCTL, vec![0x00]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    // 5 ms (table) + 120 ms (SLPOUT) + 20 ms (DISPON) = 145 ms
    assert_eq!(delay.total_ns, 145_000_000);
}

#[test]
fn init_without_verify_id_works_on_write_only_links() {
    let bus = MockDsiCommandBus::new();
    let cfg = PanelConfig {
        lanes: DsiLanes::Lanes2,
        format: ColorFormat::Rgb888,
        madctl: None,
        verify_id: false,
    };
    let mut panel = Jd9365::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    panel.init(&[], &mut delay).unwrap();
    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x00]),
            DsiRecord::Write(cmd::PASSWD1, vec![0x93]),
            DsiRecord::Write(cmd::PASSWD2, vec![0x65]),
            DsiRecord::Write(cmd::PASSWD3, vec![0xF8]),
            DsiRecord::Write(cmd::LANE_CFG, vec![0x01]),
            DsiRecord::Write(cmd::COLMOD, vec![0x77]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    assert_eq!(delay.total_ns, 140_000_000);
    assert_eq!(DsiLanes::Lanes2.count(), 2);
    assert_eq!(DsiLanes::Lanes4.count(), 4);
}

#[test]
fn power_mode_decodes_rddpm_bits() {
    let mut panel = Jd9365::new(jd9365_bus(), PanelConfig::default());
    let pm = panel.read_power_mode().unwrap();
    assert_eq!(pm, PowerMode(0x9C));
    assert!(pm.booster_on());
    assert!(!pm.idle_mode());
    assert!(!pm.partial_mode());
    assert!(pm.sleep_out());
    assert!(pm.normal_mode());
    assert!(pm.display_on());
    assert!(pm.is_active());

    let asleep = PowerMode(0x08);
    assert!(!asleep.is_active());
    assert!(!asleep.sleep_out());
    assert!(!asleep.display_on());
}

#[test]
fn hard_reset_and_runtime_controls() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Jd9365::<MockDsiCommandBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![true, false, true]);
    assert_eq!(delay.total_ns, 145_000_000);

    let mut failing_rst = TestPin {
        log: Vec::new(),
        fail: Some(ErrorKind::Failed),
    };
    assert_eq!(
        Jd9365::<MockDsiCommandBus>::hard_reset(&mut failing_rst, &mut delay),
        Err(Status::IO)
    );

    let bus = jd9365_bus();
    let mut panel = Jd9365::new(bus.clone(), PanelConfig::default());
    panel.set_display_on(false).unwrap();
    panel.set_display_on(true).unwrap();
    panel.set_sleep(true, &mut delay).unwrap();
    panel.set_sleep(false, &mut delay).unwrap();
    panel.set_tearing_effect(Some(0x00)).unwrap();
    panel.set_tearing_effect(None).unwrap();
    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Write(cmd::DISPOFF, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
            DsiRecord::Write(cmd::SLPIN, vec![]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::TEON, vec![0x00]),
            DsiRecord::Write(cmd::TEOFF, vec![]),
        ]
    );

    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(panel.read_power_mode(), Err(Status::TIMED_OUT));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = jd9365_bus();
    bus.set_logging(false);
    let mut panel = Jd9365::new(bus, PanelConfig::default());
    let mut delay = MockDelay::new();
    let table = [InitCmd::new(cmd::SWITCH_PAGE, &[0x01])];

    let (_, allocs) = allocations(|| {
        panel.init(&table, &mut delay).unwrap();
        let pm = panel.read_power_mode().unwrap();
        assert!(pm.is_active());
        panel.set_display_on(false).unwrap();
        panel.set_display_on(true).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn non_zero_page_table_entries_matching_slpout_or_dispon_keep_parameters() {
    use lemnos_hal::dsi::{DT_DCS_SHORT_WRITE_0, DT_DCS_SHORT_WRITE_1, dcs_write_data_type};

    let bus = jd9365_bus();
    let cfg = PanelConfig {
        lanes: DsiLanes::Lanes2,
        format: ColorFormat::Rgb888,
        madctl: None,
        verify_id: false,
    };
    let mut panel = Jd9365::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    // Page 2 GIP registers 0x11 and 0x29 share opcodes with Page 0 SLPOUT/DISPON,
    // but carry 1 parameter byte each and must NOT be stripped to 0-param writes.
    let table = [
        InitCmd::new(cmd::SWITCH_PAGE, &[0x02]),
        InitCmd::new(0x11, &[0x4B]),
        InitCmd::new(0x29, &[0x48]),
    ];

    panel.init(&table, &mut delay).unwrap();

    let records = bus.records();
    assert_eq!(
        records[0..3],
        [
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x02]),
            DsiRecord::Write(0x11, vec![0x4B]),
            DsiRecord::Write(0x29, vec![0x48]),
        ]
    );
    assert_eq!(dcs_write_data_type(1), DT_DCS_SHORT_WRITE_1);
    assert_eq!(dcs_write_data_type(0), DT_DCS_SHORT_WRITE_0);

    // After table replay, init switches back to Page 0, sets lanes + COLMOD, and sends
    // 0-parameter SLPOUT (0x11) and DISPON (0x29).
    let tail = &records[3..];
    assert_eq!(tail[0], DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x00]));
    assert_eq!(
        tail[tail.len() - 2..],
        [
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    // Exactly 120 ms (Page 0 SLPOUT) + 20 ms (Page 0 DISPON); zero spurious delay on Page 2.
    assert_eq!(delay.total_ns, 140_000_000);
}
