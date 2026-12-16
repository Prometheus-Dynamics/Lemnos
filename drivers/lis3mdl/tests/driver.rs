use lemnos_driver_lis3mdl::{
    ADDR_HIGH, ADDR_LOW, AUTO_INC_BIT, DEFAULT_ADDRESS, FullScale, Lis3mdl, Mag3Axis, MagConfig,
    MagSample, Odr, OperatingMode, PerformanceMode, Status, TempSensor, WHO_AM_I_VALUE, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::{ErrorType, I2c, Operation};
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Zero-allocation in-test I2C mock modeling LIS3MDL register storage and ST's `0x80`
/// sub-address auto-increment rule (multi-byte reads only advance the register pointer when
/// `AUTO_INC_BIT` is set).
#[derive(Debug, Clone)]
struct FakeLis3mdlI2c {
    addr: u8,
    regs: [u8; 64],
    next_error: Option<ErrorKind>,
    write_count: u32,
    reset_count: u32,
    last_read_subaddr: u8,
}

impl FakeLis3mdlI2c {
    fn new(addr: u8) -> Self {
        let mut regs = [0u8; 64];
        regs[reg::WHO_AM_I as usize] = WHO_AM_I_VALUE;
        // Datasheet reset defaults: CTRL_REG1 = 0x10 (10 Hz), CTRL_REG3 = 0x03 (PowerDown).
        regs[reg::CTRL_REG1 as usize] = 0x10;
        regs[reg::CTRL_REG3 as usize] = OperatingMode::PowerDown as u8;
        regs[reg::STATUS_REG as usize] = reg::STATUS_ZYXDA;
        Self {
            addr,
            regs,
            next_error: None,
            write_count: 0,
            reset_count: 0,
            last_read_subaddr: 0,
        }
    }

    fn set_reg(&mut self, register: u8, value: u8) {
        self.regs[(register & 0x3F) as usize] = value;
    }

    fn reg(&self, register: u8) -> u8 {
        self.regs[(register & 0x3F) as usize]
    }

    fn set_mag_raw(&mut self, xyz: [i16; 3]) {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&xyz[0].to_le_bytes());
        buf[2..4].copy_from_slice(&xyz[1].to_le_bytes());
        buf[4..6].copy_from_slice(&xyz[2].to_le_bytes());
        for (i, &b) in buf.iter().enumerate() {
            self.regs[(reg::OUT_X_L as usize + i) & 0x3F] = b;
        }
    }

    fn set_temp_raw(&mut self, raw: i16) {
        let bytes = raw.to_le_bytes();
        self.regs[reg::TEMP_OUT_L as usize] = bytes[0];
        self.regs[reg::TEMP_OUT_L as usize + 1] = bytes[1];
    }

    fn fail_next(&mut self, err: ErrorKind) {
        self.next_error = Some(err);
    }

    fn check_addr_and_error(&mut self, address: u8) -> Result<(), ErrorKind> {
        if let Some(err) = self.next_error.take() {
            return Err(err);
        }
        if address != self.addr {
            return Err(ErrorKind::Nack);
        }
        Ok(())
    }

    fn handle_write(&mut self, bytes: &[u8]) -> Result<(), ErrorKind> {
        if bytes.is_empty() {
            return Ok(());
        }
        let sub = bytes[0];
        let auto_inc = (sub & AUTO_INC_BIT) != 0;
        let base = (sub & 0x7F) as usize;
        for (i, &val) in bytes[1..].iter().enumerate() {
            let idx = if auto_inc { base + i } else { base } & 0x3F;
            self.write_count += 1;
            if idx == reg::CTRL_REG2 as usize && (val & reg::CTRL2_SOFT_RST) != 0 {
                self.reset_count += 1;
                self.regs[reg::CTRL_REG1 as usize] = 0x10;
                self.regs[reg::CTRL_REG2 as usize] = 0x00;
                self.regs[reg::CTRL_REG3 as usize] = OperatingMode::PowerDown as u8;
                self.regs[reg::CTRL_REG4 as usize] = 0x00;
                self.regs[reg::CTRL_REG5 as usize] = 0x00;
            } else {
                self.regs[idx] = val;
            }
        }
        Ok(())
    }

    fn handle_read(&mut self, sub: u8, out: &mut [u8]) {
        self.last_read_subaddr = sub;
        let auto_inc = (sub & AUTO_INC_BIT) != 0;
        let base = (sub & 0x7F) as usize;
        for (i, slot) in out.iter_mut().enumerate() {
            let idx = if auto_inc { base + i } else { base } & 0x3F;
            *slot = self.regs[idx];
        }
    }
}

impl ErrorType for FakeLis3mdlI2c {
    type Error = ErrorKind;
}

impl I2c for FakeLis3mdlI2c {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        self.check_addr_and_error(address)?;
        let mut pending_sub: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.len() == 1 {
                        pending_sub = Some(bytes[0]);
                    } else {
                        self.handle_write(bytes)?;
                    }
                }
                Operation::Read(buf) => {
                    let sub = pending_sub.take().unwrap_or(0);
                    self.handle_read(sub, buf);
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_address_constructors_and_accessors() {
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Lis3mdl::new(FakeLis3mdlI2c::new(DEFAULT_ADDRESS), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = Lis3mdl::new(FakeLis3mdlI2c::new(0x08), 0x08).unwrap();
    assert_eq!(dev_min.address(), 0x08);
    assert_eq!(dev_min.config(), MagConfig::default());

    let dev_low = Lis3mdl::new(FakeLis3mdlI2c::new(ADDR_LOW), ADDR_LOW).unwrap();
    assert_eq!(dev_low.address(), 0x1C);

    let dev_max = Lis3mdl::new(FakeLis3mdlI2c::new(0x77), 0x77).unwrap();
    assert_eq!(dev_max.address(), 0x77);

    let mut dev = Lis3mdl::with_default_address(FakeLis3mdlI2c::new(DEFAULT_ADDRESS));
    assert_eq!(dev.address(), ADDR_HIGH);
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert_eq!(dev.config(), MagConfig::default());
    assert_eq!(dev.bus().write_count, 0);
    assert_eq!(dev.bus_mut().write_count, 0);
    let bus = dev.release();
    assert_eq!(bus.write_count, 0);
}

#[test]
fn probe_rejects_wrong_who_am_i_and_init_aborts_before_writes() {
    let mut bus = FakeLis3mdlI2c::new(DEFAULT_ADDRESS);
    bus.set_reg(reg::WHO_AM_I, 0x3C);
    let mut dev = Lis3mdl::with_default_address(bus);
    let mut delay = MockDelay::new();

    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));

    let cfg = MagConfig {
        range: FullScale::G16,
        performance: PerformanceMode::LowPower,
        odr: Odr::Fast,
        mode: OperatingMode::Single,
        temp_enable: false,
    };
    assert_eq!(dev.init(cfg, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
    assert_eq!(dev.bus().write_count, 0);
    assert_eq!(dev.bus().reset_count, 0);
    assert_eq!(dev.config(), MagConfig::default());
}

#[test]
fn soft_reset_init_registers_data_ready_and_power_down() {
    let mut dev = Lis3mdl::new(FakeLis3mdlI2c::new(ADDR_LOW), ADDR_LOW).unwrap();
    let mut delay = MockDelay::new();

    dev.probe().unwrap();

    // Soft reset writes CTRL_REG2 = SOFT_RST and delays 5 ms.
    dev.soft_reset(&mut delay).unwrap();
    assert_eq!(dev.bus().reset_count, 1);
    assert_eq!(delay.calls, 1);
    assert_eq!(delay.total_ns, 5_000_000);

    // Init verifies CTRL_REG5 = BDU and CTRL_REG1..4 across representative configs.
    let cases = [
        MagConfig::default(),
        MagConfig {
            range: FullScale::G8,
            performance: PerformanceMode::High,
            odr: Odr::Hz40,
            mode: OperatingMode::Continuous,
            temp_enable: true,
        },
        MagConfig {
            range: FullScale::G12,
            performance: PerformanceMode::Medium,
            odr: Odr::Fast,
            mode: OperatingMode::Single,
            temp_enable: false,
        },
        MagConfig {
            range: FullScale::G16,
            performance: PerformanceMode::LowPower,
            odr: Odr::Hz0_625,
            mode: OperatingMode::PowerDown,
            temp_enable: false,
        },
    ];

    for (idx, cfg) in cases.iter().copied().enumerate() {
        dev.init(cfg, &mut delay).unwrap();
        assert_eq!(dev.config(), cfg);
        assert_eq!(dev.bus().reset_count, (idx as u32) + 2);
        assert_eq!(dev.bus().reg(reg::CTRL_REG5), reg::CTRL5_BDU);
        assert_eq!(dev.bus().reg(reg::CTRL_REG1), cfg.ctrl1());
        assert_eq!(dev.bus().reg(reg::CTRL_REG2), cfg.ctrl2());
        assert_eq!(dev.bus().reg(reg::CTRL_REG4), cfg.ctrl4());
        assert_eq!(dev.bus().reg(reg::CTRL_REG3), cfg.ctrl3());
    }

    // data_ready checks STATUS_REG.ZYXDA.
    dev.bus_mut().set_reg(reg::STATUS_REG, 0x07); // XDA | YDA | ZDA without ZYXDA
    assert_eq!(dev.data_ready(), Ok(false));
    dev.bus_mut().set_reg(reg::STATUS_REG, reg::STATUS_ZYXDA);
    assert_eq!(dev.data_ready(), Ok(true));

    // set_power_down writes CTRL_REG3 = PowerDown (0x03).
    dev.init(MagConfig::default(), &mut delay).unwrap();
    assert_eq!(
        dev.bus().reg(reg::CTRL_REG3),
        OperatingMode::Continuous as u8
    );
    dev.set_power_down().unwrap();
    assert_eq!(
        dev.bus().reg(reg::CTRL_REG3),
        OperatingMode::PowerDown as u8
    );
}

#[test]
fn auto_inc_bursts_all_full_scale_ranges_temp_and_polymorphic_contracts() {
    let mut bus = FakeLis3mdlI2c::new(DEFAULT_ADDRESS);
    // Distinct non-zero high/low bytes prove AUTO_INC_BIT advances the register pointer.
    bus.set_mag_raw([6_842, -3_421, 1_711]);
    bus.set_temp_raw(2); // +25.25 °C = 25_250 m°C (LSB = 0x02, MSB = 0x00)

    let mut dev = Lis3mdl::with_default_address(bus);
    let mut delay = MockDelay::new();
    dev.init(MagConfig::default(), &mut delay).unwrap();

    assert_eq!(dev.read_raw(), Ok([6_842, -3_421, 1_711]));
    assert_eq!(dev.bus().last_read_subaddr, reg::OUT_X_L | AUTO_INC_BIT);

    // G4 (6842 LSB/G): [6842, -3421, 1711] -> [+100_000, -50_000, +25_007] nT, [+1000, -500, +250] mG.
    let expected_g4 = MagSample {
        mag_nt: [100_000, -50_000, 25_007],
    };
    assert_eq!(dev.read_mag_fixed(), Ok(expected_g4));
    assert_eq!(dev.read_mag_mgauss(), Ok([1_000, -500, 250]));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_525));
    assert_eq!(dev.bus().last_read_subaddr, reg::TEMP_OUT_L | AUTO_INC_BIT);
    assert_eq!(dev.read_temp_mc(), Ok(25_250));

    // Polymorphic dispatch via &mut dyn Mag3Axis and &mut dyn TempSensor.
    {
        let mag: &mut dyn Mag3Axis = &mut dev;
        assert_eq!(mag.read_mag_fixed(), Ok(expected_g4));
    }
    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(2_525));
        assert_eq!(temp.read_temp_c_x10(), Ok(253));
    }

    // Sweep remaining full-scale ranges (G8, G12, G16) + negative temperature (-40.00 °C).
    dev.bus_mut().set_temp_raw(-520);
    assert_eq!(dev.read_temp_c_x100(), Ok(-4_000));
    assert_eq!(dev.read_temp_mc(), Ok(-40_000));

    let range_cases = [
        (
            FullScale::G8,
            [3_421i16, -6_842, 0],
            [100_000, -200_000, 0],
            [1_000, -2_000, 0],
        ),
        (
            FullScale::G12,
            [2_281, -4_562, 11_405],
            [100_000, -200_000, 500_000],
            [1_000, -2_000, 5_000],
        ),
        (
            FullScale::G16,
            [1_711, -3_422, 17_110],
            [100_000, -200_000, 1_000_000],
            [1_000, -2_000, 10_000],
        ),
    ];

    for (range, raw_xyz, expected_nt, expected_mg) in range_cases {
        dev.bus_mut().set_mag_raw(raw_xyz);
        let cfg = MagConfig {
            range,
            ..MagConfig::default()
        };
        dev.init(cfg, &mut delay).unwrap();
        assert_eq!(
            dev.read_mag_fixed(),
            Ok(MagSample {
                mag_nt: expected_nt,
            })
        );
        assert_eq!(dev.read_mag_mgauss(), Ok(expected_mg));
    }
}

#[test]
fn propagates_bus_errors_and_recovers_cleanly() {
    let mut bus = FakeLis3mdlI2c::new(DEFAULT_ADDRESS);
    bus.set_mag_raw([6_842, 0, -6_842]);
    bus.set_temp_raw(0);
    let mut dev = Lis3mdl::with_default_address(bus);
    let mut delay = MockDelay::new();
    dev.init(MagConfig::default(), &mut delay).unwrap();

    dev.bus_mut().fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_mag_fixed(), Err(Status::IO));

    dev.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_temp_c_x100(), Err(Status::BUSY));

    dev.bus_mut().fail_next(ErrorKind::Failed);
    assert_eq!(dev.data_ready(), Err(Status::IO));

    // Failed init preserves cached config.
    let other_cfg = MagConfig {
        range: FullScale::G16,
        performance: PerformanceMode::LowPower,
        odr: Odr::Hz10,
        mode: OperatingMode::Single,
        temp_enable: false,
    };
    dev.bus_mut().fail_next(ErrorKind::Nack);
    assert_eq!(dev.init(other_cfg, &mut delay), Err(Status::IO));
    assert_eq!(dev.config(), MagConfig::default());

    // Subsequent calls recover cleanly.
    assert_eq!(dev.data_ready(), Ok(true));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_500));
    assert_eq!(
        dev.read_mag_fixed(),
        Ok(MagSample {
            mag_nt: [100_000, 0, -100_000],
        })
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = FakeLis3mdlI2c::new(DEFAULT_ADDRESS);
    bus.set_mag_raw([3_421, -3_421, 6_842]);
    bus.set_temp_raw(8); // +26.00 °C
    let mut dev = Lis3mdl::with_default_address(bus);
    let mut delay = MockDelay::new();

    dev.init(MagConfig::default(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        assert!(dev.probe().is_ok());
        assert!(dev.soft_reset(&mut delay).is_ok());
        assert!(dev.init(MagConfig::default(), &mut delay).is_ok());
        assert_eq!(dev.data_ready(), Ok(true));
        assert_eq!(dev.read_raw(), Ok([3_421, -3_421, 6_842]));
        assert_eq!(
            dev.read_mag_fixed(),
            Ok(MagSample {
                mag_nt: [50_000, -50_000, 100_000],
            })
        );
        assert_eq!(dev.read_mag_mgauss(), Ok([500, -500, 1_000]));
        assert_eq!(dev.read_temp_c_x100(), Ok(2_600));
        assert_eq!(dev.read_temp_mc(), Ok(26_000));
        assert!(dev.set_power_down().is_ok());
        {
            let mag: &mut dyn Mag3Axis = &mut dev;
            assert!(mag.read_mag_fixed().is_ok());
        }
        {
            let temp: &mut dyn TempSensor = &mut dev;
            assert_eq!(temp.read_temp_c_x100(), Ok(2_600));
            assert_eq!(temp.read_temp_c_x10(), Ok(260));
        }
    });
    assert_eq!(allocs, 0);
}
