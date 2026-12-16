#![cfg(feature = "async")]

use lemnos_driver_lm75::{
    AsyncTempSensor, Config, DEFAULT_ADDRESS, FaultQueue, Lm75, MAX_ADDRESS, OsMode, OsPolarity,
    Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_lm75(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_word_register(addr, reg::TEMP, &0x1900u16.to_be_bytes())
        .with_word_register(addr, reg::CONF, &[reg::CONF_DEFAULT])
        .with_word_register(addr, reg::THYST, &reg::THYST_DEFAULT.to_be_bytes())
        .with_word_register(addr, reg::TOS, &reg::TOS_DEFAULT.to_be_bytes())
        .with_pending_polls(1)
}

fn set_temp_raw(bus: &MockI2c, addr: u8, raw: u16) {
    let _ = bus
        .clone()
        .with_word_register(addr, reg::TEMP, &raw.to_be_bytes());
}

fn conf_reg(bus: &MockI2c, addr: u8) -> u8 {
    bus.register(addr, u16::from(reg::CONF) << 8)
}

async fn read_temp_generic<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
    let x100 = sensor.read_temp_c_x100_async().await.unwrap();
    let x10 = sensor.read_temp_c_x10_async().await.unwrap();
    (x100, x10)
}

#[test]
fn async_init_config_thresholds_contract_and_rollback_match_sync() {
    let bus = mock_lm75(DEFAULT_ADDRESS);
    let mut dev = Lm75::with_default_address(bus.clone());

    block_on(async {
        let cfg = Config {
            fault_queue: FaultQueue::F6,
            os_polarity: OsPolarity::ActiveHigh,
            os_mode: OsMode::Interrupt,
            shutdown: false,
        };
        dev.init_async(cfg).await.unwrap();
        assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x1E);
        assert_eq!(dev.read_config_async().await, Ok(cfg));

        dev.set_shutdown_async(true).await.unwrap();
        assert!(dev.is_shutdown());
        assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x1F);

        dev.set_os_mode_async(OsMode::Comparator).await.unwrap();
        dev.set_os_polarity_async(OsPolarity::ActiveLow)
            .await
            .unwrap();
        dev.set_fault_queue_async(FaultQueue::F2).await.unwrap();
        dev.set_shutdown_async(false).await.unwrap();
        assert_eq!(dev.conf_shadow(), 0x08);
        assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x08);

        // Shadow rollback on Busy error.
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_config_async(cfg).await, Err(Status::BUSY));
        assert_eq!(dev.conf_shadow(), 0x08);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.set_shutdown_async(true).await, Err(Status::BUSY));
        assert!(!dev.is_shutdown());

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_fault_queue_async(FaultQueue::F4).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.conf_shadow(), 0x08);

        // Invalid thresholds rejected before touching the bus.
        bus.clear_log();
        assert_eq!(
            dev.set_thresholds_mc_async(75_000, 75_000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_thresholds_mc_async(80_000, 70_000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_tos_mc_async(128_000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        // Valid thresholds round-trip.
        dev.set_thresholds_mc_async(-25_500, 75_500).await.unwrap();
        assert_eq!(dev.read_thyst_mc_async().await, Ok(-25_500));
        assert_eq!(dev.read_tos_mc_async().await, Ok(75_500));

        dev.set_thyst_half_c_async(-110).await.unwrap();
        dev.set_tos_half_c_async(160).await.unwrap();
        assert_eq!(dev.read_thyst_mc_async().await, Ok(-55_000));
        assert_eq!(dev.read_tos_mc_async().await, Ok(80_000));

        // Temperature reads + generic AsyncTempSensor trait + Busy recovery.
        assert_eq!(dev.read_temp_raw_async().await, Ok(0x1900));
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_000));
        assert_eq!(read_temp_generic(&mut dev).await, (2_500, 250));

        set_temp_raw(&bus, DEFAULT_ADDRESS, 0xC900); // -55.000 °C
        assert_eq!(dev.read_temp_mc_async().await, Ok(-55_000));
        assert_eq!(read_temp_generic(&mut dev).await, (-5_500, -550));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_temp_c_x100_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(-5_500));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let addr = MAX_ADDRESS;
    let bus = mock_lm75(addr);
    let mut dev = Lm75::new(bus.clone(), addr).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.read_temp_raw_async().await.is_ok());
            assert!(dev.read_temp_mc_async().await.is_ok());
            assert!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncTempSensor::read_temp_c_x10_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(dev.read_config_async().await.is_ok());
            assert!(dev.set_fault_queue_async(FaultQueue::F4).await.is_ok());
            assert!(
                dev.set_os_polarity_async(OsPolarity::ActiveHigh)
                    .await
                    .is_ok()
            );
            assert!(dev.set_os_mode_async(OsMode::Interrupt).await.is_ok());
            assert!(dev.set_shutdown_async(true).await.is_ok());
            assert!(dev.set_shutdown_async(false).await.is_ok());
            assert!(dev.set_thresholds_mc_async(60_000, 70_000).await.is_ok());
            assert!(dev.read_thyst_mc_async().await.is_ok());
            assert!(dev.read_tos_mc_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
