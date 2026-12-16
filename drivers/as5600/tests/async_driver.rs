#![cfg(feature = "async")]

use lemnos_driver_as5600::{
    As5600, AsyncRotaryEncoder, Config, DEFAULT_ADDRESS, Diagnostics, FastFilterThreshold,
    Hysteresis, MAX_RAW, MagnetStatus, OutputStage, PowerMode, PwmFrequency, SlowFilter, Status,
    reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_async_as5600(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::ZMCO), &[0xFC | 0x03])
        .with_registers(addr, u16::from(reg::ZPOS_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::MPOS_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::MANG_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::CONF_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::STATUS), &[reg::STATUS_MD])
        .with_registers(addr, u16::from(reg::RAW_ANGLE_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::ANGLE_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::AGC), &[0x55])
        .with_registers(addr, u16::from(reg::MAGNITUDE_HI), &[0xE7, 0x65])
        .with_pending_polls(1)
}

async fn read_generic_async<E: AsyncRotaryEncoder>(enc: &mut E) -> (u16, u16, u16) {
    let max = enc.max_raw();
    let raw = enc.raw_angle_async().await.unwrap();
    let cdeg = enc.angle_cdeg_async().await.unwrap();
    (max, raw, cdeg)
}

#[test]
fn async_angles_diagnostics_config_range_contract_and_errors() {
    let bus = mock_async_as5600(DEFAULT_ADDRESS);
    let mut dev = As5600::with_default_address(bus.clone());

    block_on(async {
        // Status, AGC, magnitude, diagnostics, and burn count.
        let status = dev.read_status_async().await.unwrap();
        assert!(status.is_in_range());
        assert_eq!(dev.read_agc_async().await, Ok(0x55));
        assert_eq!(dev.read_magnitude_async().await, Ok(0x0765));
        assert_eq!(
            dev.read_diagnostics_async().await,
            Ok(Diagnostics {
                status: MagnetStatus(reg::STATUS_MD),
                agc: 0x55,
                magnitude: 0x0765,
            })
        );
        assert_eq!(dev.read_burn_count_async().await, Ok(3));

        // 12-bit angle masking, centi-degree scaling, and AsyncRotaryEncoder trait.
        let cases: &[(u16, u16)] = &[
            (0, 0),
            (1024, 9_000),
            (2048, 18_000),
            (3072, 27_000),
            (4095, 35_991),
        ];
        for &(raw, expected_cdeg) in cases {
            let raw_bytes = (raw | 0xA000).to_be_bytes();
            let _ = bus
                .clone()
                .with_registers(DEFAULT_ADDRESS, u16::from(reg::RAW_ANGLE_HI), &raw_bytes)
                .with_registers(DEFAULT_ADDRESS, u16::from(reg::ANGLE_HI), &raw_bytes);

            assert_eq!(dev.read_raw_angle_async().await, Ok(raw));
            assert_eq!(dev.read_angle_async().await, Ok(raw));
            assert_eq!(dev.read_raw_angle_cdeg_async().await, Ok(expected_cdeg));
            assert_eq!(dev.read_angle_cdeg_async().await, Ok(expected_cdeg));
            assert_eq!(
                read_generic_async(&mut dev).await,
                (MAX_RAW, raw, expected_cdeg)
            );
        }

        // Config round-trip.
        let cfg = Config::new()
            .with_power_mode(PowerMode::Lpm1)
            .with_hysteresis(Hysteresis::Lsb1)
            .with_output_stage(OutputStage::AnalogReduced)
            .with_pwm_frequency(PwmFrequency::Hz230)
            .with_slow_filter(SlowFilter::X8)
            .with_fast_filter(FastFilterThreshold::Lsb9)
            .with_watchdog(true);
        dev.write_config_async(cfg).await.unwrap();
        assert_eq!(dev.read_config_async().await, Ok(cfg));

        // Range register validation & writes.
        bus.clear_log();
        assert_eq!(
            dev.set_zero_position_async(MAX_RAW + 1).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_max_position_async(MAX_RAW + 1).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_max_angle_async(u16::MAX).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        dev.set_zero_position_async(0x0234).await.unwrap();
        dev.set_max_position_async(0x0CDE).await.unwrap();
        dev.set_max_angle_async(0x0FFF).await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ZPOS_HI)), 0x02);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ZPOS_LO)), 0x34);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MPOS_HI)), 0x0C);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MPOS_LO)), 0xDE);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MANG_HI)), 0x0F);
        assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MANG_LO)), 0xFF);

        // Bus error propagation and recovery.
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_angle_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_angle_async().await, Ok(4095));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_async_as5600(DEFAULT_ADDRESS);
    let mut dev = As5600::with_default_address(bus.clone());
    let cfg = Config::new()
        .with_power_mode(PowerMode::Normal)
        .with_slow_filter(SlowFilter::X4);

    // Warm up MockI2c register map entries, then disable transfer logging.
    block_on(async {
        dev.read_status_async().await.unwrap();
        dev.read_raw_angle_async().await.unwrap();
        dev.read_angle_async().await.unwrap();
        dev.read_angle_cdeg_async().await.unwrap();
        dev.read_raw_angle_cdeg_async().await.unwrap();
        dev.read_agc_async().await.unwrap();
        dev.read_magnitude_async().await.unwrap();
        dev.read_diagnostics_async().await.unwrap();
        dev.read_burn_count_async().await.unwrap();
        dev.write_config_async(cfg).await.unwrap();
        dev.read_config_async().await.unwrap();
        dev.set_zero_position_async(100).await.unwrap();
        dev.set_max_position_async(3000).await.unwrap();
        dev.set_max_angle_async(4095).await.unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.read_status_async().await.is_ok());
            assert!(dev.read_raw_angle_async().await.is_ok());
            assert!(dev.read_angle_async().await.is_ok());
            assert!(dev.read_angle_cdeg_async().await.is_ok());
            assert!(dev.read_raw_angle_cdeg_async().await.is_ok());
            assert!(dev.read_agc_async().await.is_ok());
            assert!(dev.read_magnitude_async().await.is_ok());
            assert!(dev.read_diagnostics_async().await.is_ok());
            assert!(dev.read_burn_count_async().await.is_ok());
            assert!(dev.write_config_async(cfg).await.is_ok());
            assert_eq!(dev.read_config_async().await, Ok(cfg));
            assert!(dev.set_zero_position_async(100).await.is_ok());
            assert!(dev.set_max_position_async(3000).await.is_ok());
            assert!(dev.set_max_angle_async(4095).await.is_ok());
            assert!(AsyncRotaryEncoder::raw_angle_async(&mut dev).await.is_ok());
            assert!(AsyncRotaryEncoder::angle_cdeg_async(&mut dev).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
