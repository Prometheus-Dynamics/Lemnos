use lemnos_driver_mmc5603::{
    Bandwidth, DEFAULT_ADDRESS, Mag3Axis, MagSample, Mmc5603, PRODUCT_ID, SensorConfig, Status,
    TempSensor, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn encode_20bit_burst(x: u32, y: u32, z: u32) -> [u8; 9] {
    [
        (x >> 12) as u8,
        ((x >> 4) & 0xFF) as u8,
        (y >> 12) as u8,
        ((y >> 4) & 0xFF) as u8,
        (z >> 12) as u8,
        ((z >> 4) & 0xFF) as u8,
        ((x & 0x0F) << 4) as u8,
        ((y & 0x0F) << 4) as u8,
        ((z & 0x0F) << 4) as u8,
    ]
}

fn mock_mmc5603(ready_mask: u8) -> MockI2c {
    // +50_000 nT (+8000 counts), -25_000 nT (-4000 counts), +12_500 nT (+2000 counts)
    let burst = encode_20bit_burst(524_288 + 8_000, 524_288 - 4_000, 524_288 + 2_000);
    // TOUT = 125 -> 125 * 0.8 - 75 = +25.00 °C
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::XOUT0), &burst)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::TOUT), &[125])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS1), &[ready_mask])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::PRODUCT_ID), &[PRODUCT_ID])
}

#[test]
fn validates_address_and_probes_product_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Mmc5603::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Mmc5603::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Mmc5603::new(bus, DEFAULT_ADDRESS).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::PRODUCT_ID), &[0xFF]);
    let mut mag = Mmc5603::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(mag.product_id(), Ok(0xFF));
    assert_eq!(mag.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        mag.init(SensorConfig::default(), &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)), 0);
}

#[test]
fn init_single_shot_continuous_set_reset_and_timeouts() {
    // 0xD0 = Meas_T_Done | Meas_M_Done | OTP_Read_Done
    let bus = mock_mmc5603(0xD0);
    let mut mag = Mmc5603::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Rejects continuous_odr == Some(0).
    let bad_cfg = SensorConfig {
        continuous_odr: Some(0),
        ..SensorConfig::default()
    };
    assert_eq!(mag.init(bad_cfg, &mut delay), Err(Status::INVALID_ARGUMENT));

    // Single-shot mode with auto set/reset.
    mag.init(SensorConfig::default(), &mut delay).unwrap();
    assert_eq!(delay.total_ns, 20_000_000);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL2)), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL0)), 0x20);

    let sample = mag.read_mag_fixed().unwrap();
    assert_eq!(
        sample,
        MagSample {
            mag_nt: [50_000, -25_000, 12_500],
        }
    );
    assert_eq!(sample.mag_ut_x10(), [500, -250, 125]);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL0)), 0x21);

    // Manual SET and RESET pulses wait 1 ms each.
    mag.do_set(&mut delay).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL0)), 0x08);
    mag.do_reset(&mut delay).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL0)), 0x10);
    assert_eq!(delay.total_ns, 22_000_000);

    // Continuous mode sets ODR, CMM_FREQ_EN, CMM_EN, EN_PRD_SET, and pauses/restores CMM for temp.
    let cmm_cfg = SensorConfig {
        bandwidth: Bandwidth::Ms1_2,
        auto_set_reset: true,
        continuous_odr: Some(100),
        high_power: false,
    };
    mag.init(cmm_cfg, &mut delay).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ODR)), 100);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)), 0x03);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL0)), 0xA0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL2)), 0x18);
    assert_eq!(mag.read_temp_c_x100(), Ok(2500));
    // CMM_EN restored after temp read.
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL2)), 0x18);

    // Timeout when ready bit never rises.
    let stuck_bus = mock_mmc5603(0x00);
    let mut stuck = Mmc5603::with_default_address(stuck_bus);
    assert_eq!(stuck.read_mag_fixed(), Err(Status::TIMED_OUT));
    assert_eq!(stuck.read_temp_c_x100(), Err(Status::TIMED_OUT));

    // Bus error propagation and recovery.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(mag.read_mag_fixed(), Err(Status::IO));
    assert!(mag.read_mag_fixed().is_ok());
}

#[test]
fn polymorphic_mag3axis_and_temp_sensor_allocate_nothing() {
    fn poll_mag<M: Mag3Axis>(m: &mut M) -> MagSample {
        m.read_mag_fixed().unwrap()
    }
    fn poll_temp<T: TempSensor>(t: &mut T) -> (i16, i16) {
        (t.read_temp_c_x100().unwrap(), t.read_temp_c_x10().unwrap())
    }

    let bus = mock_mmc5603(0xD0);
    let mut dev = Mmc5603::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(SensorConfig::default(), &mut delay).unwrap();

    let expected_mag = MagSample {
        mag_nt: [50_000, -25_000, 12_500],
    };
    assert_eq!(poll_mag(&mut dev), expected_mag);
    assert_eq!(poll_temp(&mut dev), (2500, 250));
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        {
            let dyn_mag: &mut dyn Mag3Axis = &mut dev;
            assert_eq!(poll_mag(&mut { dyn_mag }), expected_mag);
        }
        {
            let dyn_temp: &mut dyn TempSensor = &mut dev;
            assert_eq!(poll_temp(&mut { dyn_temp }), (2500, 250));
        }
    });
    assert_eq!(
        allocs, 0,
        "polymorphic MMC5603 Mag3Axis/TempSensor allocated"
    );
}
