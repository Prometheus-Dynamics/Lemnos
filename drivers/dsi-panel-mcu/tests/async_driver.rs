#![cfg(feature = "async")]

use lemnos_driver_dsi_panel_mcu::{
    AsyncBacklightControl, DEFAULT_ADDRESS, DsiPanelMcu, Protocol, RESET_RELEASE, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_mcu() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_pending_polls(1)
}

#[test]
fn async_init_power_and_backlight_match_sync() {
    let bus = mock_mcu();
    let mut mcu = DsiPanelMcu::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        mcu.init_async(&mut delay).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET_CTRL)),
            RESET_RELEASE
        );
        mcu.power_on_async().await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTRL)),
            0x01
        );
        mcu.set_brightness_async(180).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::BACKLIGHT_PWM)),
            180
        );
        mcu.power_off_async().await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(mcu.power_on_async().await, Err(Status::BUSY));
    });
}

#[test]
fn generic_async_backlight_control_trait_allocates_nothing() {
    async fn dim_generic_async<B: AsyncBacklightControl>(bl: &mut B) {
        assert_eq!(bl.max_brightness(), 255);
        bl.set_brightness_async(32).await.unwrap();
        bl.set_brightness_async(255).await.unwrap();
    }

    let bus = mock_mcu();
    let mut mcu =
        DsiPanelMcu::with_default_address(bus.clone()).with_protocol(Protocol::LegacyInverted);
    let mut delay = MockDelay::new();
    block_on(async {
        mcu.init_async(&mut delay).await.unwrap();
        dim_generic_async(&mut mcu).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| block_on(dim_generic_async(&mut mcu)));
    assert_eq!(allocs, 0);
}
