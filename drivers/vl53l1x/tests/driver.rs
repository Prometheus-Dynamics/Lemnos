use lemnos_driver_vl53l1x::{
    DEFAULT_ADDRESS, DistanceMode, DistanceSample, DistanceSensor, MODEL_ID_VL53L1X, RangeStatus,
    Roi, SensorConfig, Status, TimingBudget, Vl53l1x, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_vl53l1x(addr: u8) -> MockI2c {
    let mut result = [0u8; 17];
    result[0] = 0xE0 | 9; // Valid
    result[3] = 180; // 180 SPADs
    result[7..9].copy_from_slice(&10u16.to_be_bytes()); // 80 kcps ambient
    result[13..15].copy_from_slice(&1_420u16.to_be_bytes()); // 1420 mm
    result[15..17].copy_from_slice(&350u16.to_be_bytes()); // 2800 kcps signal

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::FIRMWARE_SYSTEM_STATUS, &[0x01])
        .with_registers(
            addr,
            reg::IDENTIFICATION_MODEL_ID,
            &MODEL_ID_VL53L1X.to_be_bytes(),
        )
        // Active-low interrupt polarity (bit 4 = 1), data ready (bit 0 = 0)
        .with_registers(addr, reg::GPIO_HV_MUX_CTRL, &[0x10])
        .with_registers(addr, reg::GPIO_TIO_HV_STATUS, &[0x00])
        // Oscillator calibration = 512
        .with_registers(addr, reg::OSC_CALIBRATE_VAL, &512u16.to_be_bytes())
        .with_registers(addr, reg::RESULT_RANGE_STATUS, &result)
}

#[test]
fn validates_address_probe_and_boot_timeout() {
    assert_eq!(
        Vl53l1x::new(MockI2c::new(), 0x07).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Vl53l1x::new(MockI2c::new(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let bus = mock_vl53l1x(DEFAULT_ADDRESS);
    let _ = bus.clone().with_registers(
        DEFAULT_ADDRESS,
        reg::IDENTIFICATION_MODEL_ID,
        &0xBEEFu16.to_be_bytes(),
    );
    let mut dev = Vl53l1x::with_default_address(bus.clone());
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));

    let _ = bus.clone().with_registers(
        DEFAULT_ADDRESS,
        reg::IDENTIFICATION_MODEL_ID,
        &MODEL_ID_VL53L1X.to_be_bytes(),
    );
    assert_eq!(dev.probe(), Ok(MODEL_ID_VL53L1X));

    // Boot stuck at 0 times out cleanly
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::FIRMWARE_SYSTEM_STATUS, &[0x00]);
    let mut delay = MockDelay::new();
    assert_eq!(dev.wait_booted(&mut delay), Err(Status::TIMED_OUT));
    assert_eq!(delay.total_ns, 50 * 1_000_000);
}

#[test]
fn init_short_long_roi_offset_and_address_change() {
    let bus = mock_vl53l1x(DEFAULT_ADDRESS);
    let mut dev = Vl53l1x::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Invalid configs rejected before touching hardware
    assert_eq!(
        dev.init(
            SensorConfig {
                distance_mode: DistanceMode::Long,
                timing_budget: TimingBudget::Ms15,
                inter_measurement_ms: 20,
                ..SensorConfig::default()
            },
            &mut delay
        ),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.init(
            SensorConfig {
                inter_measurement_ms: 40, // < 50 ms budget
                ..SensorConfig::default()
            },
            &mut delay
        ),
        Err(Status::INVALID_ARGUMENT)
    );

    let cfg = SensorConfig {
        distance_mode: DistanceMode::Short,
        timing_budget: TimingBudget::Ms15,
        inter_measurement_ms: 50,
        roi: Roi {
            width: 8,
            height: 6,
            center_spad: 167,
        },
        offset_mm: Some(-15),
    };
    dev.init(cfg, &mut delay).unwrap();
    assert_eq!(dev.distance_mode(), DistanceMode::Short);
    assert_eq!(dev.timing_budget(), TimingBudget::Ms15);

    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::RANGE_CONFIG_VCSEL_PERIOD_A),
        0x07
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::RANGE_CONFIG_VCSEL_PERIOD_B),
        0x05
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::RANGE_CONFIG_VALID_PHASE_HIGH),
        0x38
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::RANGE_CONFIG_TIMEOUT_MACROP_A_HI),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::RANGE_CONFIG_TIMEOUT_MACROP_A_HI + 1),
        0x1D
    );
    // 50 ms * 512 * 1.075 = 27_520 = 0x0000_6B80
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::SYSTEM_INTERMEASUREMENT_PERIOD + 2),
        0x6B
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::SYSTEM_INTERMEASUREMENT_PERIOD + 3),
        0x80
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ROI_CONFIG_USER_ROI_CENTRE_SPAD),
        167
    );
    assert_eq!(
        bus.register(
            DEFAULT_ADDRESS,
            reg::ROI_CONFIG_USER_ROI_REQUESTED_GLOBAL_XY_SIZE
        ),
        0x57 // ((6-1) << 4) | (8-1)
    );
    // -15 * 4 = -60 = 0xFFC4
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ALGO_PART_TO_PART_RANGE_OFFSET_MM),
        0xFF
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ALGO_PART_TO_PART_RANGE_OFFSET_MM + 1),
        0xC4
    );

    // Block write across chunk boundary (40 bytes)
    let block = [0x5Au8; 40];
    dev.write_register_block(reg::DEFAULT_CONFIG_START, &block)
        .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::DEFAULT_CONFIG_START),
        0x5A
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::DEFAULT_CONFIG_START + 39),
        0x5A
    );

    // Soft reset + live address reassignment
    dev.soft_reset(&mut delay).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SOFT_RESET), 0x01);

    assert_eq!(dev.set_i2c_address(0x02), Err(Status::INVALID_ARGUMENT));
    dev.set_i2c_address(0x30).unwrap();
    assert_eq!(dev.address(), 0x30);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::I2C_SLAVE_DEVICE_ADDRESS),
        0x30
    );
}

#[test]
fn ranging_polling_blocking_and_polymorphic_contract() {
    let bus = mock_vl53l1x(DEFAULT_ADDRESS);
    let mut dev = Vl53l1x::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(SensorConfig::default(), &mut delay).unwrap();
    dev.start_ranging().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SYSTEM_MODE_START), 0x40);

    // Not ready when active-low bit 0 == 1
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GPIO_TIO_HV_STATUS, &[0x01]);
    assert_eq!(
        dev.read_distance_fixed(),
        Ok(DistanceSample {
            distance_mm: 0,
            status: RangeStatus::NotReady,
            signal_kcps: None,
        })
    );
    assert_eq!(
        dev.read_distance_blocking(&mut delay, 5),
        Err(Status::TIMED_OUT)
    );

    // Ready when active-low bit 0 == 0 -> polymorphic DistanceSensor read
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GPIO_TIO_HV_STATUS, &[0x00]);
    {
        let sensor: &mut dyn DistanceSensor = &mut dev;
        assert_eq!(
            sensor.read_distance_fixed(),
            Ok(DistanceSample {
                distance_mm: 1_420,
                status: RangeStatus::Valid,
                signal_kcps: Some(2_800),
            })
        );
    }

    // Active-high polarity check
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GPIO_HV_MUX_CTRL, &[0x00]);
    dev.refresh_interrupt_polarity().unwrap();
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GPIO_TIO_HV_STATUS, &[0x01]);
    assert!(dev.data_ready().unwrap());
    let sample = dev.read_distance_blocking(&mut delay, 5).unwrap();
    assert_eq!(sample.distance_mm, 1_420);

    // Bus error propagation
    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_distance_fixed(), Err(Status::BUSY));
    dev.stop_ranging().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SYSTEM_MODE_START), 0x00);
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_vl53l1x(DEFAULT_ADDRESS);
    let mut dev = Vl53l1x::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(SensorConfig::default(), &mut delay).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.start_ranging().is_ok());
        assert!(dev.data_ready().is_ok());
        assert!(dev.read_result().is_ok());
        assert!(DistanceSensor::read_distance_fixed(&mut dev).is_ok());
        assert!(dev.read_distance_blocking(&mut delay, 2).is_ok());
        assert!(dev.stop_ranging().is_ok());
    });
    assert_eq!(allocs, 0);
}
