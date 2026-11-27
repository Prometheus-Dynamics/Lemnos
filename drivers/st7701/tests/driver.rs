use lemnos_driver_st7701::{CommandBank, InitCmd, PanelConfig, RgbFormat, St7701, Status, cmd};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{CommandRecord, MockCommandBus, MockDelay};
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

#[test]
fn init_runs_swreset_caller_table_command1_colmod_and_wake() {
    let bus = MockCommandBus::new();
    let cfg = PanelConfig {
        format: RgbFormat::Rgb565,
        invert: true,
        madctl: Some(0x00),
        skip_swreset: false,
    };
    let mut panel = St7701::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();

    let bk0 = CommandBank::Bk0.cmd2bkx_params();
    let bk1 = CommandBank::Bk1.cmd2bkx_params();
    let glass_table = [
        InitCmd::new(cmd::CMD2BKX_SEL, &bk0),
        InitCmd::new(0xC0, &[0x3B, 0x00]),
        InitCmd::with_delay(cmd::CMD2BKX_SEL, &bk1, 5),
        InitCmd::new(0xB0, &[0x4D]),
    ];

    panel.init(&glass_table, &mut delay).unwrap();

    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::SWRESET, vec![]),
            CommandRecord::Command(cmd::CMD2BKX_SEL, vec![0x77, 0x01, 0x00, 0x00, 0x10]),
            CommandRecord::Command(0xC0, vec![0x3B, 0x00]),
            CommandRecord::Command(cmd::CMD2BKX_SEL, vec![0x77, 0x01, 0x00, 0x00, 0x11]),
            CommandRecord::Command(0xB0, vec![0x4D]),
            // Return to Command1 before standard DCS commands
            CommandRecord::Command(cmd::CMD2BKX_SEL, vec![0x77, 0x01, 0x00, 0x00, 0x00]),
            CommandRecord::Command(cmd::COLMOD, vec![0x50]),
            CommandRecord::Command(cmd::MADCTL, vec![0x00]),
            CommandRecord::Command(cmd::INVON, vec![]),
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
        ]
    );
    // 120 ms (SWRESET) + 5 ms (table) + 120 ms (SLPOUT) + 20 ms (DISPON) = 265 ms
    assert_eq!(delay.total_ns, 265_000_000);
}

#[test]
fn init_can_skip_swreset_after_hard_reset() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    St7701::<MockCommandBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![true, false, true]);
    assert_eq!(delay.total_ns, 131_000_000);

    let bus = MockCommandBus::new();
    let cfg = PanelConfig {
        format: RgbFormat::Rgb666,
        invert: false,
        madctl: None,
        skip_swreset: true,
    };
    let mut panel = St7701::new(bus.clone(), cfg);
    let mut init_delay = MockDelay::new();
    panel.init(&[], &mut init_delay).unwrap();

    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::CMD2BKX_SEL, vec![0x77, 0x01, 0x00, 0x00, 0x00]),
            CommandRecord::Command(cmd::COLMOD, vec![0x60]),
            CommandRecord::Command(cmd::INVOFF, vec![]),
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
        ]
    );
    assert_eq!(init_delay.total_ns, 140_000_000);
}

#[test]
fn runtime_controls_bank_select_and_error_mapping() {
    let bus = MockCommandBus::new();
    let mut panel = St7701::new(bus.clone(), PanelConfig::default());
    let mut delay = MockDelay::new();

    panel.select_bank(CommandBank::Bk3).unwrap();
    panel.set_display_on(false).unwrap();
    panel.set_display_on(true).unwrap();
    panel.set_sleep(true, &mut delay).unwrap();
    panel.set_sleep(false, &mut delay).unwrap();
    panel.set_all_pixels(true).unwrap();
    panel.set_all_pixels(false).unwrap();

    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::CMD2BKX_SEL, vec![0x77, 0x01, 0x00, 0x00, 0x13]),
            CommandRecord::Command(cmd::DISPOFF, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
            CommandRecord::Command(cmd::SLPIN, vec![]),
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::ALLPON, vec![]),
            CommandRecord::Command(cmd::ALLPOFF, vec![]),
        ]
    );
    assert_eq!(delay.total_ns, 240_000_000);

    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(panel.set_display_on(true), Err(Status::TIMED_OUT));

    let mut failing_rst = TestPin {
        log: Vec::new(),
        fail: Some(ErrorKind::Failed),
    };
    assert_eq!(
        St7701::<MockCommandBus>::hard_reset(&mut failing_rst, &mut delay),
        Err(Status::IO)
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = MockCommandBus::new();
    bus.set_logging(false);
    let mut panel = St7701::new(bus, PanelConfig::default());
    let mut delay = MockDelay::new();
    let bk0 = CommandBank::Bk0.cmd2bkx_params();
    let table = [InitCmd::new(cmd::CMD2BKX_SEL, &bk0)];

    let (_, allocs) = allocations(|| {
        panel.init(&table, &mut delay).unwrap();
        panel.set_display_on(false).unwrap();
        panel.set_display_on(true).unwrap();
        panel.set_inversion(true).unwrap();
    });
    assert_eq!(allocs, 0);
}
