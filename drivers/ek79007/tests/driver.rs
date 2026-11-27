use lemnos_driver_ek79007::{
    ColorFormat, DsiLanes, Ek79007, InitCmd, PanelConfig, PowerMode, Status, cmd,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{DsiRecord, MockDelay, MockDsiCommandBus};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SAMPLE_ID: [u8; 3] = [0x79, 0x00, 0x07];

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

fn ek79007_bus() -> MockDsiCommandBus {
    MockDsiCommandBus::new()
        .with_read_response(cmd::RDDID, &SAMPLE_ID)
        .with_read_response(cmd::RDDPM, &[0x9C])
}

#[test]
fn probe_checks_expected_rddid_and_aborts_before_writes_on_mismatch() {
    let mut panel = Ek79007::new(ek79007_bus(), PanelConfig::default());
    assert_eq!(panel.read_id(), Ok(SAMPLE_ID));
    panel.probe(SAMPLE_ID).unwrap();

    let bad_bus = MockDsiCommandBus::new().with_read_response(cmd::RDDID, &[0x00, 0x00, 0x00]);
    let cfg = PanelConfig {
        expected_id: Some(SAMPLE_ID),
        ..PanelConfig::default()
    };
    let mut bad = Ek79007::new(bad_bus.clone(), cfg);
    assert_eq!(bad.probe(SAMPLE_ID), Err(Status::NO_DEVICE));
    bad_bus.clear_log();

    let mut delay = MockDelay::new();
    let table = [InitCmd::new(0x80, &[0x8B])];
    assert_eq!(bad.init(&table, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(bad_bus.records(), vec![DsiRecord::Read(cmd::RDDID, 3)]);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_replays_vendor_table_verbatim_sets_lanes_colmod_and_wakes_panel() {
    let bus = ek79007_bus();
    let cfg = PanelConfig {
        lanes: DsiLanes::Lanes2,
        format: ColorFormat::Rgb565,
        madctl: Some(0x00),
        expected_id: Some(SAMPLE_ID),
    };
    let mut panel = Ek79007::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    // Includes 1-param vendor entries sharing 0x11/0x29 opcodes to verify verbatim replay.
    let glass_table = [
        InitCmd::new(0x80, &[0x8B]),
        InitCmd::new(0x81, &[0x78]),
        InitCmd::new(0x11, &[0x4B]),
        InitCmd::with_delay(0x29, &[0x48], 5),
    ];

    panel.init(&glass_table, &mut delay).unwrap();

    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Read(cmd::RDDID, 3),
            DsiRecord::Write(0x80, vec![0x8B]),
            DsiRecord::Write(0x81, vec![0x78]),
            DsiRecord::Write(0x11, vec![0x4B]),
            DsiRecord::Write(0x29, vec![0x48]),
            DsiRecord::Write(cmd::PAD_CONTROL, vec![0x10]),
            DsiRecord::Write(cmd::COLMOD, vec![0x55]),
            DsiRecord::Write(cmd::MADCTL, vec![0x00]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    // 5 ms (table) + 120 ms (SLPOUT) + 20 ms (DISPON) = 145 ms.
    assert_eq!(delay.total_ns, 145_000_000);
    assert_eq!(DsiLanes::Lanes2.count(), 2);
    assert_eq!(DsiLanes::Lanes4.count(), 4);
}

#[test]
fn init_without_expected_id_works_on_write_only_links() {
    let bus = MockDsiCommandBus::new();
    let cfg = PanelConfig {
        lanes: DsiLanes::Lanes4,
        ..PanelConfig::default()
    };
    let mut panel = Ek79007::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    panel.init(&[], &mut delay).unwrap();
    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Write(cmd::PAD_CONTROL, vec![0x00]),
            DsiRecord::Write(cmd::COLMOD, vec![0x77]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    assert_eq!(delay.total_ns, 140_000_000);
}

#[test]
fn power_mode_hard_reset_bist_and_runtime_controls() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Ek79007::<MockDsiCommandBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![true, false, true]);
    assert_eq!(delay.total_ns, 135_000_000);

    let mut failing_rst = TestPin {
        log: Vec::new(),
        fail: Some(ErrorKind::Failed),
    };
    assert_eq!(
        Ek79007::<MockDsiCommandBus>::hard_reset(&mut failing_rst, &mut delay),
        Err(Status::IO)
    );

    let bus = ek79007_bus();
    let mut panel = Ek79007::new(bus.clone(), PanelConfig::default());
    let pm = panel.read_power_mode().unwrap();
    assert_eq!(pm, PowerMode(0x9C));
    assert!(pm.is_active());
    assert!(pm.booster_on() && pm.sleep_out() && pm.normal_mode() && pm.display_on());
    assert!(!PowerMode(0x08).is_active());

    delay.total_ns = 0;
    panel.soft_reset(&mut delay).unwrap();
    panel.set_bist(true).unwrap();
    panel.set_bist(false).unwrap();
    panel.set_display_on(false).unwrap();
    panel.set_display_on(true).unwrap();
    panel.set_sleep(true, &mut delay).unwrap();
    panel.set_sleep(false, &mut delay).unwrap();
    panel.set_inversion(true).unwrap();
    panel.set_inversion(false).unwrap();
    panel.set_tearing_effect(Some(0x00)).unwrap();
    panel.set_tearing_effect(None).unwrap();
    panel.set_madctl(0x40).unwrap();
    panel.set_color_format(ColorFormat::Rgb666).unwrap();

    assert_eq!(
        bus.records()[1..],
        [
            DsiRecord::Write(cmd::SWRESET, vec![]),
            DsiRecord::Write(cmd::BIST, vec![0x08]),
            DsiRecord::Write(cmd::BIST, vec![0x00]),
            DsiRecord::Write(cmd::DISPOFF, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
            DsiRecord::Write(cmd::SLPIN, vec![]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::INVON, vec![]),
            DsiRecord::Write(cmd::INVOFF, vec![]),
            DsiRecord::Write(cmd::TEON, vec![0x00]),
            DsiRecord::Write(cmd::TEOFF, vec![]),
            DsiRecord::Write(cmd::MADCTL, vec![0x40]),
            DsiRecord::Write(cmd::COLMOD, vec![0x66]),
        ]
    );
    assert_eq!(delay.total_ns, 360_000_000);

    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(panel.read_power_mode(), Err(Status::TIMED_OUT));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = ek79007_bus();
    bus.set_logging(false);
    let mut panel = Ek79007::new(bus, PanelConfig::default());
    let mut delay = MockDelay::new();
    let table = [InitCmd::new(0x80, &[0x8B])];

    let (_, allocs) = allocations(|| {
        panel.init(&table, &mut delay).unwrap();
        let pm = panel.read_power_mode().unwrap();
        assert!(pm.is_active());
        panel.set_bist(true).unwrap();
        panel.set_bist(false).unwrap();
        panel.set_display_on(false).unwrap();
        panel.set_display_on(true).unwrap();
    });
    assert_eq!(allocs, 0);
}
