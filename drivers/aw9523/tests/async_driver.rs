#![cfg(feature = "async")]

use lemnos_driver_aw9523::{
    AsyncIoExpander, Aw9523, CHIP_ID, CurrentRange, DEFAULT_ADDRESS, GlobalConfig, MAX_ADDRESS,
    PinDirection, PinMode, Port0Mode, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_aw9523(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x80];
    regs[usize::from(reg::INPUT_P0)] = 0b1100_0011;
    regs[usize::from(reg::INPUT_P1)] = 0b0011_1100;
    regs[usize::from(reg::CONFIG_P0)] = 0xFF;
    regs[usize::from(reg::CONFIG_P1)] = 0xFF;
    regs[usize::from(reg::INT_P0)] = 0xFF;
    regs[usize::from(reg::INT_P1)] = 0xFF;
    regs[usize::from(reg::ID)] = CHIP_ID;
    regs[usize::from(reg::GCR)] = 0x00;
    regs[usize::from(reg::LED_MODE_P0)] = 0xFF;
    regs[usize::from(reg::LED_MODE_P1)] = 0xFF;
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
        .with_pending_polls(1)
}

#[test]
fn async_init_gpio_led_dim_and_rollback_match_sync() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);
    let mut dev = Aw9523::with_default_address(bus.clone());

    block_on(async {
        assert_eq!(dev.read_chip_id_async().await, Ok(CHIP_ID));
        assert_eq!(dev.probe_async().await, Ok(CHIP_ID));

        let cfg = GlobalConfig::new()
            .with_port0_mode(Port0Mode::PushPull)
            .with_current_range(CurrentRange::Half);
        dev.init_async(cfg, 0x0F0F, 0x0A05).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::GCR)),
            reg::GCR_P0_PUSH_PULL | 0x02
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_P0)),
            0x05
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_P1)),
            0x0A
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG_P0)),
            0xF0
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG_P1)),
            0xF0
        );

        dev.write_pin_async(0, false).await.unwrap();
        dev.write_pin_async(12, true).await.unwrap();
        assert_eq!(dev.output_shadow(), 0x1A04);

        dev.write_masked_async(0x00F0, 0x0030).await.unwrap();
        assert_eq!(dev.output_shadow(), 0x1A34);

        dev.set_led_mode_mask_async(0x0F05).await.unwrap();
        dev.set_pin_mode_async(7, PinMode::Led).await.unwrap();
        dev.set_pin_mode_async(8, PinMode::Gpio).await.unwrap();
        assert_eq!(dev.led_mode_shadow(), !0x0E85u16);

        // Verify all 16 non-contiguous DIM registers via async helper.
        let expected_regs: [u8; 16] = [
            0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x20, 0x21, 0x22, 0x23, 0x2C, 0x2D,
            0x2E, 0x2F,
        ];
        let mut levels = [0u8; 16];
        for (pin, slot) in levels.iter_mut().enumerate() {
            *slot = 0x20u8 + (pin as u8) * 3;
        }
        dev.set_all_led_dim_async(&levels).await.unwrap();
        for (pin, &expected_reg) in expected_regs.iter().enumerate() {
            assert_eq!(
                bus.register(DEFAULT_ADDRESS, u16::from(expected_reg)),
                levels[pin]
            );
        }

        dev.set_interrupt_enable_mask_async(0x1234).await.unwrap();
        assert_eq!(dev.int_mask_shadow(), !0x1234u16);
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::INT_P0)),
            !0x34u8
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::INT_P1)),
            !0x12u8
        );

        assert_eq!(dev.read_port_async().await, Ok(0x3CC3));
        assert_eq!(dev.read_masked_async(0x0FF0).await, Ok(0x0CC0));
        assert_eq!(dev.read_pin_async(0).await, Ok(true));
        assert_eq!(dev.read_pin_async(8).await, Ok(false));
        assert_eq!(dev.read_pin_async(10).await, Ok(true));

        // Out-of-range pin rejected without bus access.
        assert_eq!(
            dev.write_pin_async(16, true).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(dev.read_pin_async(16).await, Err(Status::INVALID_ARGUMENT));
        assert_eq!(
            dev.set_led_dim_async(16, 100).await,
            Err(Status::INVALID_ARGUMENT)
        );

        // Error propagation + shadow rollback.
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_port_async(0xFFFF).await, Err(Status::BUSY));
        assert_eq!(dev.output_shadow(), 0x1A34);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_pin_direction_async(3, PinDirection::Input).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.config_shadow(), 0xF0F0);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_pin_mode_async(0, PinMode::Gpio).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.led_mode_shadow(), !0x0E85u16);

        // Soft reset restores defaults.
        dev.soft_reset_async().await.unwrap();
        assert_eq!(dev.config_shadow(), 0xFFFF);
        assert_eq!(dev.output_shadow(), 0x0000);
        assert_eq!(dev.led_mode_shadow(), 0xFFFF);
        assert_eq!(dev.int_mask_shadow(), 0xFFFF);
        assert_eq!(dev.gcr_shadow(), 0x00);
    });

    // Bad chip ID returns NO_DEVICE in async probe.
    let bad_bus =
        mock_aw9523(DEFAULT_ADDRESS).with_registers(DEFAULT_ADDRESS, u16::from(reg::ID), &[0x00]);
    let mut bad_dev = Aw9523::with_default_address(bad_bus);
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn generic_async_io_expander_trait_allocates_nothing() {
    async fn drive_generic_async<E: AsyncIoExpander>(exp: &mut E) -> u16 {
        assert_eq!(exp.pin_count(), 16);
        exp.set_port_direction_async(0x0F0F).await.unwrap();
        exp.set_pin_direction_async(12, PinDirection::Output)
            .await
            .unwrap();
        exp.write_port_async(0x0503).await.unwrap();
        exp.write_pin_async(12, true).await.unwrap();
        assert_eq!(exp.read_pin_async(0).await, Ok(true));
        assert_eq!(exp.read_pin_async(10).await, Ok(true));
        exp.read_port_async().await.unwrap()
    }

    let addr = MAX_ADDRESS;
    let bus = mock_aw9523(addr);
    let mut dev = Aw9523::new(bus.clone(), addr).unwrap();

    // Warm up mock register storage before counting allocations.
    assert_eq!(block_on(drive_generic_async(&mut dev)), 0x3CC3);
    block_on(dev.write_masked_async(0x00F0, 0x0060)).unwrap();
    block_on(dev.set_led_dim_async(0, 128)).unwrap();
    block_on(dev.set_led_dim_async(8, 64)).unwrap();
    block_on(dev.set_led_dim_async(12, 32)).unwrap();
    bus.set_logging(false);

    let (port, allocs) = allocations(|| {
        block_on(async {
            let p = drive_generic_async(&mut dev).await;
            dev.write_masked_async(0x00F0, 0x0060).await.unwrap();
            let _ = dev.read_masked_async(0xFF00).await.unwrap();
            dev.set_led_dim_async(0, 200).await.unwrap();
            dev.set_led_dim_async(8, 100).await.unwrap();
            dev.set_led_dim_async(12, 50).await.unwrap();
            p
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(port, 0x3CC3);
}
