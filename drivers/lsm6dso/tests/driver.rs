use lemnos_driver_lsm6dso::{
    ADDR_HIGH, ADDR_LOW, AccelRange, DEFAULT_ADDRESS, DataStatus, GyroRange, Imu6Dof, ImuConfig,
    ImuFixedSample, Lsm6dso, Odr, RawSample, Status, TempSensor, WHO_AM_I_VALUE, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_lsm6dso(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::WHO_AM_I), &[WHO_AM_I_VALUE])
        .with_registers(addr, u16::from(reg::CTRL1_XL), &[0x00])
        .with_registers(addr, u16::from(reg::CTRL2_G), &[0x00])
        .with_registers(addr, u16::from(reg::CTRL3_C), &[reg::CTRL3_IF_INC])
        .with_registers(addr, u16::from(reg::CTRL4_C), &[0x00])
        .with_registers(
            addr,
            u16::from(reg::STATUS_REG),
            &[reg::STATUS_XLDA | reg::STATUS_GDA | reg::STATUS_TDA],
        )
        .with_registers(addr, u16::from(reg::OUT_TEMP_L), &[0u8; 14])
}

fn load_burst(bus: MockI2c, addr: u8, temp: i16, gyro: [i16; 3], accel: [i16; 3]) -> MockI2c {
    let mut bytes = [0u8; 14];
    bytes[0..2].copy_from_slice(&temp.to_le_bytes());
    bytes[2..4].copy_from_slice(&gyro[0].to_le_bytes());
    bytes[4..6].copy_from_slice(&gyro[1].to_le_bytes());
    bytes[6..8].copy_from_slice(&gyro[2].to_le_bytes());
    bytes[8..10].copy_from_slice(&accel[0].to_le_bytes());
    bytes[10..12].copy_from_slice(&accel[1].to_le_bytes());
    bytes[12..14].copy_from_slice(&accel[2].to_le_bytes());
    bus.with_registers(addr, u16::from(reg::OUT_TEMP_L), &bytes)
}

/// Wraps [`MockDelay`] and clears `CTRL3_C.SW_RESET` on the shared [`MockI2c`] after
/// `clear_on_call` delay invocations while `SW_RESET` is asserted.
struct ResetClearingDelay {
    inner: MockDelay,
    bus: MockI2c,
    addr: u8,
    clear_on_call: u32,
    pending_calls: u32,
}

impl ResetClearingDelay {
    fn new(bus: MockI2c, addr: u8, clear_on_call: u32) -> Self {
        Self {
            inner: MockDelay::new(),
            bus,
            addr,
            clear_on_call,
            pending_calls: 0,
        }
    }
}

impl DelayNs for ResetClearingDelay {
    fn delay_ns(&mut self, ns: u32) {
        self.inner.delay_ns(ns);
        let ctrl3 = self.bus.register(self.addr, u16::from(reg::CTRL3_C));
        if (ctrl3 & reg::CTRL3_SW_RESET) != 0 {
            self.pending_calls += 1;
            if self.pending_calls >= self.clear_on_call {
                let _ = self.bus.clone().with_registers(
                    self.addr,
                    u16::from(reg::CTRL3_C),
                    &[ctrl3 & !reg::CTRL3_SW_RESET],
                );
                self.pending_calls = 0;
            }
        }
    }
}

#[test]
fn validates_address_constructors_and_accessors() {
    let bus = mock_lsm6dso(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Lsm6dso::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = Lsm6dso::new(bus.clone(), 0x08).unwrap();
    assert_eq!(dev_min.address(), 0x08);
    assert_eq!(dev_min.config(), ImuConfig::default());

    let dev_high = Lsm6dso::new(bus.clone(), ADDR_HIGH).unwrap();
    assert_eq!(dev_high.address(), 0x6B);

    let dev_max = Lsm6dso::new(bus.clone(), 0x77).unwrap();
    assert_eq!(dev_max.address(), 0x77);

    let mut dev = Lsm6dso::with_default_address(bus);
    assert_eq!(dev.address(), ADDR_LOW);
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert_eq!(dev.config(), ImuConfig::default());
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn probe_rejects_wrong_who_am_i_and_init_aborts_before_writes() {
    let bus = mock_lsm6dso(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x6A],
    );
    let mut dev = Lsm6dso::with_default_address(bus.clone());
    let mut delay = ResetClearingDelay::new(bus.clone(), DEFAULT_ADDRESS, 1);

    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));

    let cfg = ImuConfig {
        accel_range: AccelRange::G8,
        gyro_range: GyroRange::Dps1000,
        accel_odr: Odr::Hz416,
        gyro_odr: Odr::Hz416,
    };
    assert_eq!(dev.init(cfg, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.inner.total_ns, 0);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL3_C)),
        reg::CTRL3_IF_INC
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1_XL)),
        0x00
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL2_G)), 0x00);
    assert_eq!(dev.config(), ImuConfig::default());
}

#[test]
fn soft_reset_polling_timeout_init_registers_status_and_power_down() {
    let bus = mock_lsm6dso(ADDR_HIGH);
    let mut dev = Lsm6dso::new(bus.clone(), ADDR_HIGH).unwrap();

    // Probe verifies WHO_AM_I = 0x6C.
    dev.probe().unwrap();

    // Stuck SW_RESET bit with plain MockDelay times out after 20 x 1 ms polls.
    let mut stuck_delay = MockDelay::new();
    assert_eq!(dev.soft_reset(&mut stuck_delay), Err(Status::TIMED_OUT));
    assert_eq!(stuck_delay.calls, 20);
    assert_eq!(stuck_delay.total_ns, 20_000_000);
    assert_eq!(
        bus.register(ADDR_HIGH, u16::from(reg::CTRL3_C)),
        reg::CTRL3_SW_RESET | reg::CTRL3_IF_INC
    );

    // Failed init due to reset timeout does not write CTRL1_XL/CTRL2_G or update config.
    let mut stuck_init_delay = MockDelay::new();
    let cfg_g16 = ImuConfig {
        accel_range: AccelRange::G16, // non-monotonic FS_XL = 0b01
        gyro_range: GyroRange::Dps125,
        accel_odr: Odr::Hz208,
        gyro_odr: Odr::Hz416,
    };
    assert_eq!(
        dev.init(cfg_g16, &mut stuck_init_delay),
        Err(Status::TIMED_OUT)
    );
    assert_eq!(stuck_init_delay.calls, 20);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL1_XL)), 0x00);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL2_G)), 0x00);
    assert_eq!(dev.config(), ImuConfig::default());

    // Multi-poll reset that clears on the 3rd 1 ms poll succeeds cleanly.
    let mut slow_delay = ResetClearingDelay::new(bus.clone(), ADDR_HIGH, 3);
    dev.soft_reset(&mut slow_delay).unwrap();
    assert_eq!(slow_delay.inner.calls, 3);
    assert_eq!(slow_delay.inner.total_ns, 3_000_000);
    assert_eq!(
        bus.register(ADDR_HIGH, u16::from(reg::CTRL3_C)),
        reg::CTRL3_IF_INC
    );

    // Init verifies BDU | IF_INC and ST's non-monotonic FS_XL encoding across all 4 ranges.
    let mut delay = ResetClearingDelay::new(bus.clone(), ADDR_HIGH, 1);
    let cases = [
        (
            AccelRange::G2,
            0b00u8,
            GyroRange::Dps250,
            0x00u8,
            Odr::Hz104,
            Odr::Hz104,
        ),
        (
            AccelRange::G16,
            0b01u8,
            GyroRange::Dps125,
            0x02u8,
            Odr::Hz208,
            Odr::Hz52,
        ),
        (
            AccelRange::G4,
            0b10u8,
            GyroRange::Dps500,
            0x04u8,
            Odr::Hz416,
            Odr::Hz833,
        ),
        (
            AccelRange::G8,
            0b11u8,
            GyroRange::Dps2000,
            0x0Cu8,
            Odr::Hz1660,
            Odr::Hz6660,
        ),
    ];
    for (accel_range, expected_fs_xl, gyro_range, expected_ctrl2_fs, accel_odr, gyro_odr) in cases {
        let cfg = ImuConfig {
            accel_range,
            gyro_range,
            accel_odr,
            gyro_odr,
        };
        dev.init(cfg, &mut delay).unwrap();
        assert_eq!(dev.config(), cfg);
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::CTRL3_C)),
            reg::CTRL3_BDU | reg::CTRL3_IF_INC
        );
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::CTRL1_XL)),
            ((accel_odr as u8) << 4) | (expected_fs_xl << 2)
        );
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::CTRL2_G)),
            ((gyro_odr as u8) << 4) | expected_ctrl2_fs
        );
    }

    // read_status decodes XLDA, GDA, TDA bits.
    let st = dev.read_status().unwrap();
    assert_eq!(
        st,
        DataStatus(reg::STATUS_XLDA | reg::STATUS_GDA | reg::STATUS_TDA)
    );
    assert!(st.accel_ready());
    assert!(st.gyro_ready());
    assert!(st.temp_ready());

    let _ = bus
        .clone()
        .with_registers(ADDR_HIGH, u16::from(reg::STATUS_REG), &[reg::STATUS_GDA]);
    let st_gyro = dev.read_status().unwrap();
    assert!(!st_gyro.accel_ready());
    assert!(st_gyro.gyro_ready());
    assert!(!st_gyro.temp_ready());

    // set_power_down writes CTRL1_XL = 0 and CTRL2_G = 0.
    dev.set_power_down().unwrap();
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL1_XL)), 0x00);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL2_G)), 0x00);
}

#[test]
fn le_burst_scaling_across_all_ranges_and_polymorphic_contracts() {
    let bus = load_burst(
        mock_lsm6dso(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        256,                     // +26.00 °C (26_000 m°C)
        [4, -8, 100],            // gyro raw
        [1_000, -2_000, 16_393], // accel raw
    );
    let mut dev = Lsm6dso::with_default_address(bus.clone());
    let mut delay = ResetClearingDelay::new(bus.clone(), DEFAULT_ADDRESS, 1);
    dev.init(ImuConfig::default(), &mut delay).unwrap();

    assert_eq!(
        dev.read_raw(),
        Ok(RawSample {
            temp: 256,
            gyro: [4, -8, 100],
            accel: [1_000, -2_000, 16_393],
        })
    );

    // Default config: G2 (0.061 mg/LSB), Dps250 (8.75 mdps/LSB).
    let expected_default = ImuFixedSample {
        accel_mg: [61, -122, 1_000],
        gyro_mdps: [35, -70, 875],
        temp_c_x100: 2_600,
    };
    assert_eq!(dev.read_imu_fixed(), Ok(expected_default));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_600));
    assert_eq!(dev.read_temp_mc(), Ok(26_000));

    // Polymorphic dispatch via &mut dyn Imu6Dof and &mut dyn TempSensor.
    {
        let imu: &mut dyn Imu6Dof = &mut dev;
        assert_eq!(imu.read_imu_fixed(), Ok(expected_default));
    }
    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(2_600));
        assert_eq!(temp.read_temp_c_x10(), Ok(260));
    }

    // Sweep remaining accel and gyro ranges with negative temperature (-40.00 °C = -16_640 LSB).
    let _ = load_burst(
        bus.clone(),
        DEFAULT_ADDRESS,
        -16_640,
        [8, -16, 100],
        [1_000, -1_000, 2_000],
    );

    let sweep = [
        (
            AccelRange::G4,
            GyroRange::Dps125,
            [122, -122, 244],
            [35, -70, 438], // 100 * 4.375 = 437.5 -> 438
        ),
        (
            AccelRange::G8,
            GyroRange::Dps500,
            [244, -244, 488],
            [140, -280, 1_750],
        ),
        (
            AccelRange::G16,
            GyroRange::Dps1000,
            [488, -488, 976],
            [280, -560, 3_500],
        ),
        (
            AccelRange::G16,
            GyroRange::Dps2000,
            [488, -488, 976],
            [560, -1_120, 7_000],
        ),
    ];

    for (accel_range, gyro_range, expected_accel, expected_gyro) in sweep {
        let cfg = ImuConfig {
            accel_range,
            gyro_range,
            accel_odr: Odr::Hz208,
            gyro_odr: Odr::Hz208,
        };
        dev.init(cfg, &mut delay).unwrap();
        assert_eq!(
            dev.read_imu_fixed(),
            Ok(ImuFixedSample {
                accel_mg: expected_accel,
                gyro_mdps: expected_gyro,
                temp_c_x100: -4_000,
            })
        );
    }
    assert_eq!(dev.read_temp_c_x100(), Ok(-4_000));
    assert_eq!(dev.read_temp_mc(), Ok(-40_000));
}

#[test]
fn propagates_bus_errors_and_recovers_cleanly() {
    let bus = load_burst(
        mock_lsm6dso(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        0,
        [0, 0, 0],
        [16_393, 0, 0],
    );
    let mut dev = Lsm6dso::with_default_address(bus.clone());
    let mut delay = ResetClearingDelay::new(bus.clone(), DEFAULT_ADDRESS, 1);
    dev.init(ImuConfig::default(), &mut delay).unwrap();

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_imu_fixed(), Err(Status::IO));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_temp_c_x100(), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Failed);
    assert_eq!(dev.read_status(), Err(Status::IO));

    // Failed init does not overwrite cached config.
    let other_cfg = ImuConfig {
        accel_range: AccelRange::G16,
        gyro_range: GyroRange::Dps2000,
        accel_odr: Odr::Hz833,
        gyro_odr: Odr::Hz833,
    };
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.init(other_cfg, &mut delay), Err(Status::IO));
    assert_eq!(dev.config(), ImuConfig::default());

    // Subsequent calls succeed cleanly.
    assert!(dev.read_status().unwrap().accel_ready());
    assert_eq!(dev.read_temp_c_x100(), Ok(2_500));
    assert_eq!(
        dev.read_imu_fixed(),
        Ok(ImuFixedSample {
            accel_mg: [1_000, 0, 0],
            gyro_mdps: [0, 0, 0],
            temp_c_x100: 2_500,
        })
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = load_burst(
        mock_lsm6dso(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        64,
        [4, 0, -4],
        [1_000, -1_000, 0],
    );
    let mut dev = Lsm6dso::with_default_address(bus.clone());
    let mut delay = ResetClearingDelay::new(bus.clone(), DEFAULT_ADDRESS, 1);

    // Warm up MockI2c register map entries, then disable transfer logging.
    dev.init(ImuConfig::default(), &mut delay).unwrap();
    dev.probe().unwrap();
    dev.soft_reset(&mut delay).unwrap();
    dev.read_status().unwrap();
    dev.read_raw().unwrap();
    dev.read_imu_fixed().unwrap();
    dev.read_temp_c_x100().unwrap();
    dev.read_temp_mc().unwrap();
    dev.set_power_down().unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.probe().is_ok());
        assert!(dev.soft_reset(&mut delay).is_ok());
        assert!(dev.init(ImuConfig::default(), &mut delay).is_ok());
        assert!(dev.read_status().unwrap().accel_ready());
        assert!(dev.read_raw().is_ok());
        assert!(dev.read_imu_fixed().is_ok());
        assert_eq!(dev.read_temp_c_x100(), Ok(2_525));
        assert_eq!(dev.read_temp_mc(), Ok(25_250));
        assert!(dev.set_power_down().is_ok());
        {
            let imu: &mut dyn Imu6Dof = &mut dev;
            assert!(imu.read_imu_fixed().is_ok());
        }
        {
            let temp: &mut dyn TempSensor = &mut dev;
            assert_eq!(temp.read_temp_c_x100(), Ok(2_525));
            assert_eq!(temp.read_temp_c_x10(), Ok(253));
        }
    });
    assert_eq!(allocs, 0);
}
