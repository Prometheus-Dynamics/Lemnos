#![cfg(feature = "async")]

use lemnos_driver_mcp23017::{
    AsyncIoExpander, DEFAULT_ADDRESS, InterruptConfig, InterruptMode, IoConfig, MAX_ADDRESS,
    Mcp23017, PinDirection, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_mcp23017(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x16];
    regs[usize::from(reg::IODIRA)] = 0xFF;
    regs[usize::from(reg::IODIRB)] = 0xFF;
    regs[usize::from(reg::INTFA)] = 0x04;
    regs[usize::from(reg::INTFB)] = 0x40;
    regs[usize::from(reg::INTCAPA)] = 0x11;
    regs[usize::from(reg::INTCAPB)] = 0x22;
    regs[usize::from(reg::GPIOA)] = 0b1100_0011;
    regs[usize::from(reg::GPIOB)] = 0b0011_1100;
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
        .with_pending_polls(1)
}

#[test]
fn async_init_gpio_interrupts_and_rollback_match_sync() {
    let bus = mock_mcp23017(DEFAULT_ADDRESS);
    let mut dev = Mcp23017::with_default_address(bus.clone());

    block_on(async {
        let cfg = IoConfig::new().with_mirror_interrupts(true);
        dev.init_async(cfg, 0x0F0F, 0x0A05).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::IOCONA)),
            reg::IOCON_MIRROR
        );
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::OLATA)), 0x05);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::OLATB)), 0x0A);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::IODIRA)), 0xF0);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::IODIRB)), 0xF0);
        assert_eq!(dev.read_olat_async().await, Ok(0x0A05));

        dev.write_pin_async(0, false).await.unwrap();
        dev.write_pin_async(12, true).await.unwrap();
        assert_eq!(dev.output_shadow(), 0x1A04);

        dev.write_masked_async(0x00F0, 0x0030).await.unwrap();
        assert_eq!(dev.output_shadow(), 0x1A34);

        dev.set_pullups_async(0xF00F).await.unwrap();
        dev.set_pin_pullup_async(8, true).await.unwrap();
        assert_eq!(dev.pullup_shadow(), 0xF10F);

        dev.set_polarity_async(0x1234).await.unwrap();
        assert_eq!(dev.polarity_shadow(), 0x1234);

        let icfg = InterruptConfig::new()
            .with_pin(2, InterruptMode::OnChange)
            .with_pin(
                14,
                InterruptMode::CompareDefval {
                    expected_high: true,
                },
            );
        dev.configure_interrupts_async(icfg).await.unwrap();
        assert_eq!(dev.read_interrupt_flags_async().await, Ok(0x4004));
        assert_eq!(dev.read_interrupt_capture_async().await, Ok(0x2211));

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

        // Error propagation + shadow rollback.
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_port_async(0xFFFF).await, Err(Status::BUSY));
        assert_eq!(dev.output_shadow(), 0x1A34);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_pin_direction_async(3, PinDirection::Input).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.iodir_shadow(), 0xF0F0);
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
    let bus = mock_mcp23017(addr);
    let mut dev = Mcp23017::new(bus.clone(), addr).unwrap();

    // Warm up mock register storage before counting allocations.
    assert_eq!(block_on(drive_generic_async(&mut dev)), 0x3CC3);
    block_on(dev.write_masked_async(0x00F0, 0x0060)).unwrap();
    bus.set_logging(false);

    let (port, allocs) = allocations(|| {
        block_on(async {
            let p = drive_generic_async(&mut dev).await;
            dev.write_masked_async(0x00F0, 0x0060).await.unwrap();
            let _ = dev.read_masked_async(0xFF00).await.unwrap();
            p
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(port, 0x3CC3);
}
