use lemnos_driver_dsi_panel_mcu::{
    BacklightControl, DEFAULT_ADDRESS, DEFAULT_RESET_DELAY_MS, DsiPanelMcu, PowerMode, Protocol,
    RESET_RELEASE, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_mcu() -> MockI2c {
    MockI2c::new().with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
}

#[test]
fn rejects_invalid_addresses() {
    let bus = mock_mcu();
    assert_eq!(
        DsiPanelMcu::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        DsiPanelMcu::new(bus, 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
}

#[test]
fn standard_protocol_sequences_reset_backlight_and_power() {
    let bus = mock_mcu();
    let mut mcu = DsiPanelMcu::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    mcu.init(&mut delay).unwrap();
    assert_eq!(
        delay.total_ns,
        u64::from(DEFAULT_RESET_DELAY_MS) * 1_000_000
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET_CTRL)),
        RESET_RELEASE
    );

    mcu.power_on().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTRL)),
        0x01
    );

    mcu.set_brightness(200).unwrap();
    assert_eq!(mcu.brightness(), 200);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::BACKLIGHT_PWM)),
        200
    );

    mcu.set_power(PowerMode::Alternate).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTRL)),
        0x02
    );

    mcu.power_off().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTRL)),
        0x00
    );

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(mcu.set_brightness(100), Err(Status::BUSY));
}

#[test]
fn legacy_inverted_protocol_writes_expected_registers() {
    let bus = mock_mcu();
    let mut mcu =
        DsiPanelMcu::with_default_address(bus.clone()).with_protocol(Protocol::LegacyInverted);
    let mut delay = MockDelay::new();

    mcu.init(&mut delay).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LEGACY_INIT_0)),
        0x01
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LEGACY_INIT_1)),
        0x01
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LEGACY_INIT_2)),
        0x01
    );

    mcu.set_brightness(200).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LEGACY_BACKLIGHT)),
        55
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LEGACY_COMMIT)),
        0x01
    );
}

#[test]
fn generic_backlight_control_trait_and_steady_state_allocate_nothing() {
    fn dim_generic<B: BacklightControl>(bl: &mut B) {
        assert_eq!(bl.max_brightness(), 255);
        bl.set_brightness(64).unwrap();
        bl.set_brightness(255).unwrap();
    }

    let bus = mock_mcu();
    let mut mcu = DsiPanelMcu::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    mcu.init(&mut delay).unwrap();
    mcu.power_on().unwrap();
    dim_generic(&mut mcu);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        dim_generic(&mut mcu);
        mcu.power_off().unwrap();
        mcu.power_on().unwrap();
    });
    assert_eq!(allocs, 0);
}
