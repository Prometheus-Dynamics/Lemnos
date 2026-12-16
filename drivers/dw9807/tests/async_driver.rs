#![cfg(feature = "async")]

use lemnos_driver_dw9807::{
    AsyncFocusActuator, DEFAULT_ADDRESS, Dw9807, MAX_POSITION, Prescale, RingingConfig, SacMode,
    Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_async_dw9807(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(
            addr,
            u16::from(reg::CTL),
            &[0x00, 0x00, 0x00, 0x00, 0x01, 0x20],
        )
        .with_pending_polls(1)
}

async fn drive_generic_async<F: AsyncFocusActuator>(actuator: &mut F) {
    assert_eq!(actuator.max_position(), MAX_POSITION);
    assert_eq!(actuator.set_position_async(256).await, Ok(()));
    assert_eq!(actuator.position(), 256);
    assert_eq!(actuator.set_ratio_u16_async(32_768).await, Ok(()));
    assert_eq!(actuator.position(), 512);
    assert_eq!(
        actuator.set_position_async(MAX_POSITION + 1).await,
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(actuator.position(), 512);
}

#[test]
fn async_lifecycle_ramp_contract_and_errors() {
    let bus = mock_async_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        // Invalid sact rejected before touching bus.
        assert_eq!(
            dev.init_async(RingingConfig {
                enable: true,
                sact: 64,
                ..RingingConfig::default()
            })
            .await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        let cfg = RingingConfig {
            enable: true,
            sac_mode: SacMode::Sac4,
            prescale: Prescale::DivHalf,
            sact: 0x2A,
        };
        dev.init_async(cfg).await.unwrap();
        assert!(!dev.is_powered_down());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
            reg::CTL_RING_EN
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE)),
            cfg.encode_mode()
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::RESONANCE)),
            0x2A
        );

        // Power down preserves CTL_RING_EN.
        dev.set_power_down_async(true).await.unwrap();
        assert!(dev.is_powered_down());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
            reg::CTL_POWER_DOWN | reg::CTL_RING_EN
        );
        dev.set_power_down_async(false).await.unwrap();
        assert!(!dev.is_powered_down());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
            reg::CTL_RING_EN
        );

        // Status polling.
        assert_eq!(dev.is_busy_async().await, Ok(false));
        let _ = bus.clone().with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::STATUS),
            &[reg::STATUS_BUSY],
        );
        assert_eq!(dev.is_busy_async().await, Ok(true));

        // Async generic contract dispatch.
        drive_generic_async(&mut dev).await;
        assert_eq!(dev.read_position_async().await, Ok(512));

        // Async ramp validation & stepping (512 -> 312 -> 112 -> 100).
        assert_eq!(
            dev.ramp_to_position_async(MAX_POSITION + 1, 50, 500, &mut delay)
                .await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.ramp_to_position_async(100, 0, 500, &mut delay).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(delay.calls, 0);

        dev.ramp_to_position_async(100, 200, 750, &mut delay)
            .await
            .unwrap();
        assert_eq!(dev.position(), 100);
        assert_eq!(dev.read_position_async().await, Ok(100));
        assert_eq!(delay.calls, 2);
        assert_eq!(delay.total_ns, 1_500_000);

        // Bus error propagation and recovery.
        bus.fail_next(ErrorKind::Nack);
        assert_eq!(dev.set_position_async(300).await, Err(Status::IO));
        assert_eq!(dev.position(), 100);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_position_async().await, Err(Status::BUSY));

        assert_eq!(dev.set_position_async(300).await, Ok(()));
        assert_eq!(dev.read_position_async().await, Ok(300));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_async_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let cfg = RingingConfig {
        enable: true,
        sac_mode: SacMode::Sac3,
        prescale: Prescale::Div1x,
        sact: 0x20,
    };

    // Warm up MockI2c register map entries, then disable transfer logging.
    block_on(async {
        dev.init_async(cfg).await.unwrap();
        dev.set_position_async(100).await.unwrap();
        dev.read_position_async().await.unwrap();
        dev.is_busy_async().await.unwrap();
        dev.set_power_down_async(true).await.unwrap();
        dev.set_power_down_async(false).await.unwrap();
        dev.ramp_to_position_async(200, 50, 200, &mut delay)
            .await
            .unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.init_async(cfg).await.is_ok());
            assert!(dev.set_position_async(120).await.is_ok());
            assert_eq!(dev.read_position_async().await, Ok(120));
            assert_eq!(dev.is_busy_async().await, Ok(false));
            assert!(dev.set_power_down_async(true).await.is_ok());
            assert!(dev.set_power_down_async(false).await.is_ok());
            assert!(
                dev.ramp_to_position_async(240, 60, 250, &mut delay)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncFocusActuator::set_position_async(&mut dev, 400)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncFocusActuator::set_ratio_u16_async(&mut dev, 32_768)
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
}
