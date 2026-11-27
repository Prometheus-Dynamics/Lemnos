use lemnos_driver_ili9881c::{
    ColorFormat, Ili9881c, InitCmd, PAGE_MAGIC, PanelConfig, PowerMode, Status, cmd,
    page_switch_params,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{DsiRecord, MockDelay, MockDsiCommandBus};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SAMPLE_ID: [u8; 3] = [0x98, 0x81, 0x0C];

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

fn ili9881c_bus() -> MockDsiCommandBus {
    MockDsiCommandBus::new()
        .with_read_response(cmd::RDDID, &SAMPLE_ID)
        .with_read_response(cmd::RDDPM, &[0x9C])
}

#[test]
fn probe_checks_expected_rddid_and_aborts_before_writes_on_mismatch() {
    let mut panel = Ili9881c::new(ili9881c_bus(), PanelConfig::default());
    assert_eq!(panel.read_id(), Ok(SAMPLE_ID));
    panel.probe(SAMPLE_ID).unwrap();

    let bad_bus = MockDsiCommandBus::new().with_read_response(cmd::RDDID, &[0x00, 0x00, 0x00]);
    let cfg = PanelConfig {
        expected_id: Some(SAMPLE_ID),
        ..PanelConfig::default()
    };
    let mut bad = Ili9881c::new(bad_bus.clone(), cfg);
    assert_eq!(bad.probe(SAMPLE_ID), Err(Status::NO_DEVICE));
    bad_bus.clear_log();

    let mut delay = MockDelay::new();
    let table = [InitCmd::new(cmd::SWITCH_PAGE, &[0x98, 0x81, 0x03])];
    assert_eq!(bad.init(&table, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(bad_bus.records(), vec![DsiRecord::Read(cmd::RDDID, 3)]);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_replays_vendor_table_verbatim_switches_page0_and_wakes_panel() {
    let bus = ili9881c_bus();
    let cfg = PanelConfig {
        format: ColorFormat::Rgb565,
        madctl: Some(0x08),
        expected_id: Some(SAMPLE_ID),
    };
    let mut panel = Ili9881c::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    assert_eq!(PAGE_MAGIC, [0x98, 0x81]);
    let page3 = page_switch_params(0x03);
    assert_eq!(page3, [0x98, 0x81, 0x03]);

    // Includes Page 3 registers 0x11 and 0x29 with 1 parameter byte each to prove
    // verbatim replay never strips parameters from non-zero pages.
    let glass_table = [
        InitCmd::new(cmd::SWITCH_PAGE, &page3),
        InitCmd::new(0x01, &[0x00]),
        InitCmd::new(0x11, &[0x05]),
        InitCmd::with_delay(0x29, &[0x02], 5),
        InitCmd::new(cmd::SWITCH_PAGE, &[0x98, 0x81, 0x01]),
        InitCmd::new(0x22, &[0x0A]),
    ];

    panel.init(&glass_table, &mut delay).unwrap();

    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Read(cmd::RDDID, 3),
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x03]),
            DsiRecord::Write(0x01, vec![0x00]),
            DsiRecord::Write(0x11, vec![0x05]),
            DsiRecord::Write(0x29, vec![0x02]),
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x01]),
            DsiRecord::Write(0x22, vec![0x0A]),
            // Return to Page 0 before COLMOD / MADCTL / SLPOUT / DISPON.
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x00]),
            DsiRecord::Write(cmd::COLMOD, vec![0x55]),
            DsiRecord::Write(cmd::MADCTL, vec![0x08]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    // 5 ms (table) + 120 ms (SLPOUT) + 20 ms (DISPON) = 145 ms.
    assert_eq!(delay.total_ns, 145_000_000);
}

#[test]
fn init_without_expected_id_works_on_write_only_links() {
    let bus = MockDsiCommandBus::new();
    let mut panel = Ili9881c::new(bus.clone(), PanelConfig::default());
    let mut delay = MockDelay::new();

    panel.init(&[], &mut delay).unwrap();
    assert_eq!(
        bus.records(),
        vec![
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x00]),
            DsiRecord::Write(cmd::COLMOD, vec![0x77]),
            DsiRecord::Write(cmd::SLPOUT, vec![]),
            DsiRecord::Write(cmd::DISPON, vec![]),
        ]
    );
    assert_eq!(delay.total_ns, 140_000_000);
}

#[test]
fn power_mode_decodes_rddpm_bits() {
    let mut panel = Ili9881c::new(ili9881c_bus(), PanelConfig::default());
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
fn hard_reset_soft_reset_and_runtime_controls() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Ili9881c::<MockDsiCommandBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![true, false, true]);
    assert_eq!(delay.total_ns, 145_000_000);

    let mut failing_rst = TestPin {
        log: Vec::new(),
        fail: Some(ErrorKind::Failed),
    };
    assert_eq!(
        Ili9881c::<MockDsiCommandBus>::hard_reset(&mut failing_rst, &mut delay),
        Err(Status::IO)
    );

    let bus = ili9881c_bus();
    let mut panel = Ili9881c::new(bus.clone(), PanelConfig::default());
    delay.total_ns = 0;

    panel.soft_reset(&mut delay).unwrap();
    panel.select_page(0x02).unwrap();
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
        bus.records(),
        vec![
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x00]),
            DsiRecord::Write(cmd::SWRESET, vec![]),
            DsiRecord::Write(cmd::SWITCH_PAGE, vec![0x98, 0x81, 0x02]),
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
    // 120 ms (SWRESET) + 120 ms (SLPIN) + 120 ms (SLPOUT) = 360 ms.
    assert_eq!(delay.total_ns, 360_000_000);

    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(panel.read_power_mode(), Err(Status::TIMED_OUT));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = ili9881c_bus();
    bus.set_logging(false);
    let mut panel = Ili9881c::new(bus, PanelConfig::default());
    let mut delay = MockDelay::new();
    let table = [
        InitCmd::new(cmd::SWITCH_PAGE, &[0x98, 0x81, 0x03]),
        InitCmd::new(0x11, &[0x05]),
    ];

    let (_, allocs) = allocations(|| {
        panel.init(&table, &mut delay).unwrap();
        let pm = panel.read_power_mode().unwrap();
        assert!(pm.is_active());
        panel.set_display_on(false).unwrap();
        panel.set_display_on(true).unwrap();
    });
    assert_eq!(allocs, 0);
}
