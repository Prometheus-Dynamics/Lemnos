use lemnos_driver_lis2dh12::{
    ALT_ADDRESS, AUTO_INC_BIT, AccelConfig, AccelSample, Accelerometer, ClickConfig,
    DEFAULT_ADDRESS, FIFO_DEPTH, FifoConfig, FifoMode, FifoStatus, HighPassConfig, HighPassMode,
    IntChannel, InterruptConfig, Lis2dh12, OutputDataRate, PowerMode, Range, SelfTest, Status,
    WHO_AM_I, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{FifoLength, MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn encode_xyz(xyz: [i16; 3]) -> [u8; 6] {
    let mut out = [0u8; 6];
    out[0..2].copy_from_slice(&xyz[0].to_le_bytes());
    out[2..4].copy_from_slice(&xyz[1].to_le_bytes());
    out[4..6].copy_from_slice(&xyz[2].to_le_bytes());
    out
}

fn mock_lis2dh12(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x40];
    regs[usize::from(reg::WHO_AM_I)] = WHO_AM_I;
    regs[usize::from(reg::CTRL_REG0)] = reg::CTRL0_REQUIRED;
    regs[usize::from(reg::CTRL_REG1)] = reg::CTRL1_XYZ_EN;
    regs[usize::from(reg::STATUS_REG)] =
        reg::STATUS_ZYXDA | reg::STATUS_ZDA | reg::STATUS_YDA | reg::STATUS_XDA;
    regs[usize::from(reg::STATUS_REG_AUX)] = reg::AUX_TDA;

    // Left-justified counts: [1000 << 4, -500 << 4, 256 << 4] = [16000, -8000, 4096].
    // - HighRes (>> 4): [1000, -500, 256] -> at +-2g (1 mg/LSB): [1000, -500, 256] mg.
    // - Normal  (>> 6): [250, -125, 64]   -> at +-2g (4 mg/LSB): [1000, -500, 256] mg.
    // - LowPower(>> 8): [62, -32, 16]     -> at +-2g (16 mg/LSB): [992, -512, 256] mg.
    let sample = encode_xyz([16_000, -8_000, 4_096]);
    // +2.25 °C delta = 9 << 6 = 576:
    // - Normal/HighRes: +225 -> 2725
    // - LowPower: (576 >> 8) = 2 -> +200 -> 2700
    let temp = (9i16 << 6).to_le_bytes();

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
        .with_registers(addr, u16::from(reg::OUT_X_L | AUTO_INC_BIT), &sample)
        .with_registers(addr, u16::from(reg::OUT_TEMP_L | AUTO_INC_BIT), &temp)
}

#[test]
fn validates_addresses_and_power_on_shadows() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x17, 0x1A, 0x53, 0x68, 0x77, 0xFF] {
        assert_eq!(
            Lis2dh12::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    for addr in [DEFAULT_ADDRESS, ALT_ADDRESS] {
        let dev = Lis2dh12::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.range(), Range::G2);
        assert_eq!(dev.power_mode(), PowerMode::Normal);
        assert_eq!(dev.odr(), OutputDataRate::PowerDown);
        assert!(!dev.temp_enabled());
        assert_eq!(dev.ctrl_reg1_shadow(), reg::CTRL1_XYZ_EN);
        assert_eq!(dev.ctrl_reg2_shadow(), 0x00);
        assert_eq!(dev.ctrl_reg3_shadow(), 0x00);
        assert_eq!(dev.ctrl_reg4_shadow(), 0x00);
        assert_eq!(dev.ctrl_reg5_shadow(), 0x00);
        assert_eq!(dev.ctrl_reg6_shadow(), 0x00);
        assert_eq!(dev.fifo_ctrl_shadow(), 0x00);
        assert_eq!(dev.temp_cfg_shadow(), 0x00);
    }

    let mut dev = Lis2dh12::with_default_address(bus);
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn probe_and_init_sequence_and_rejection_paths() {
    // Wrong WHO_AM_I aborts probe and init with zero writes.
    let bad_bus = mock_lis2dh12(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x42],
    );
    let mut bad_dev = Lis2dh12::with_default_address(bad_bus.clone());
    assert_eq!(bad_dev.read_who_am_i(), Ok(0x42));
    assert_eq!(bad_dev.probe(), Err(Status::NO_DEVICE));
    bad_bus.clear_log();
    assert_eq!(bad_dev.init(AccelConfig::default()), Err(Status::NO_DEVICE));
    assert_eq!(bad_bus.transfers().len(), 1);
    assert_eq!(bad_dev.ctrl_reg1_shadow(), reg::CTRL1_XYZ_EN);
    assert_eq!(bad_dev.ctrl_reg4_shadow(), 0x00);

    // Invalid configs fail before touching the bus.
    let bus = mock_lis2dh12(ALT_ADDRESS);
    let mut dev = Lis2dh12::new(bus.clone(), ALT_ADDRESS).unwrap();
    for mode in [PowerMode::Normal, PowerMode::HighRes] {
        let bad_odr = AccelConfig {
            mode,
            odr: OutputDataRate::LowPowerHz1620,
            ..AccelConfig::default()
        };
        assert_eq!(dev.init(bad_odr), Err(Status::INVALID_ARGUMENT));
    }
    assert_eq!(
        dev.init(AccelConfig {
            axes: 0x0F,
            ..AccelConfig::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.init(AccelConfig {
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: false,
                watermark: 32,
            },
            ..AccelConfig::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    // Valid init with temp_enable = true (forces BDU even if bdu = false) and Stream FIFO.
    let cfg = AccelConfig {
        range: Range::G8,
        mode: PowerMode::HighRes,
        odr: OutputDataRate::Hz200,
        axes: reg::CTRL1_XYZ_EN,
        bdu: false,
        temp_enable: true,
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            trigger_int2: true,
            watermark: 16,
        },
    };
    dev.init(cfg).unwrap();

    let log = bus.transfers();
    assert_eq!(log.len(), 7);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::WHO_AM_I]), MockOp::Read(1)]
    );
    assert_eq!(
        log[1].ops,
        vec![MockOp::Write(vec![reg::CTRL_REG1, reg::CTRL1_XYZ_EN])]
    );
    assert_eq!(
        log[2].ops,
        vec![MockOp::Write(vec![
            reg::CTRL_REG4,
            reg::CTRL4_BDU | (Range::G8 as u8) | reg::CTRL4_HR
        ])]
    );
    assert_eq!(
        log[3].ops,
        vec![MockOp::Write(vec![reg::CTRL_REG5, reg::CTRL5_FIFO_EN])]
    );
    assert_eq!(
        log[4].ops,
        vec![MockOp::Write(vec![
            reg::FIFO_CTRL_REG,
            ((FifoMode::Stream as u8) << reg::FIFO_CTRL_FM_SHIFT) | reg::FIFO_CTRL_TR_INT2 | 16
        ])]
    );
    assert_eq!(
        log[5].ops,
        vec![MockOp::Write(vec![reg::TEMP_CFG_REG, reg::TEMP_CFG_ENABLE])]
    );
    assert_eq!(
        log[6].ops,
        vec![MockOp::Write(vec![
            reg::CTRL_REG1,
            ((OutputDataRate::Hz200 as u8) << reg::CTRL1_ODR_SHIFT) | reg::CTRL1_XYZ_EN
        ])]
    );

    assert_eq!(dev.range(), Range::G8);
    assert_eq!(dev.power_mode(), PowerMode::HighRes);
    assert_eq!(dev.odr(), OutputDataRate::Hz200);
    assert!(dev.temp_enabled());
    assert_eq!(
        dev.ctrl_reg1_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::CTRL_REG1))
    );
    assert_eq!(
        dev.ctrl_reg4_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::CTRL_REG4))
    );
    assert_eq!(
        dev.ctrl_reg5_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::CTRL_REG5))
    );
    assert_eq!(
        dev.fifo_ctrl_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::FIFO_CTRL_REG))
    );
    assert_eq!(
        dev.temp_cfg_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::TEMP_CFG_REG))
    );
}

#[test]
fn modes_ranges_auto_inc_burst_self_test_and_polymorphic_accelerometer() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    let mut dev = Lis2dh12::with_default_address(bus.clone());
    dev.init(AccelConfig::default()).unwrap();

    // Verify raw burst uses ST auto-increment sub-address (OUT_X_L | 0x80 = 0xA8).
    bus.clear_log();
    assert_eq!(dev.read_raw(), Ok([16_000, -8_000, 4_096]));
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(
        log[0].ops,
        vec![
            MockOp::Write(vec![reg::OUT_X_L | AUTO_INC_BIT]),
            MockOp::Read(6),
        ]
    );

    // HighRes (12-bit, >> 4): [1000, -500, 256] * {1, 2, 4, 12} mg/LSB.
    let hr_cases = [
        (Range::G2, [1_000, -500, 256]),
        (Range::G4, [2_000, -1_000, 512]),
        (Range::G8, [4_000, -2_000, 1_024]),
        (Range::G16, [12_000, -6_000, 3_072]),
    ];
    for (range, expected_mg) in hr_cases {
        dev.set_range(range).unwrap();
        assert_eq!(dev.range(), range);
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG4)),
            reg::CTRL4_BDU | range.bits() | reg::CTRL4_HR
        );
        let accel: &mut dyn Accelerometer = &mut dev;
        assert_eq!(
            accel.read_accel_fixed(),
            Ok(AccelSample::from_mg(expected_mg))
        );
    }

    // Normal (10-bit, >> 6): [250, -125, 64] * {4, 8, 16, 48} mg/LSB.
    dev.set_power_mode(PowerMode::Normal).unwrap();
    assert_eq!(dev.power_mode(), PowerMode::Normal);
    let normal_cases = [
        (Range::G2, [1_000, -500, 256]),
        (Range::G4, [2_000, -1_000, 512]),
        (Range::G8, [4_000, -2_000, 1_024]),
        (Range::G16, [12_000, -6_000, 3_072]),
    ];
    for (range, expected_mg) in normal_cases {
        dev.set_range(range).unwrap();
        assert_eq!(
            dev.read_accel_fixed(),
            Ok(AccelSample::from_mg(expected_mg))
        );
    }

    // LowPower (8-bit, >> 8): [62, -32, 16] * {16, 32, 64, 192} mg/LSB.
    dev.set_power_mode(PowerMode::LowPower).unwrap();
    assert_eq!(dev.power_mode(), PowerMode::LowPower);
    let lp_cases = [
        (Range::G2, [992, -512, 256]),
        (Range::G4, [1_984, -1_024, 512]),
        (Range::G8, [3_968, -2_048, 1_024]),
        (Range::G16, [11_904, -6_144, 3_072]),
    ];
    for (range, expected_mg) in lp_cases {
        dev.set_range(range).unwrap();
        assert_eq!(
            dev.read_accel_fixed(),
            Ok(AccelSample::from_mg(expected_mg))
        );
    }

    // Direct LowPower -> HighRes clears LPen BEFORE setting HR, and HighRes -> LowPower clears HR
    // BEFORE setting LPen.
    bus.clear_log();
    dev.set_power_mode(PowerMode::HighRes).unwrap();
    let lp_to_hr = bus.transfers();
    assert_eq!(lp_to_hr.len(), 2);
    assert_eq!(
        lp_to_hr[0].ops[0],
        MockOp::Write(vec![reg::CTRL_REG1, 0x57])
    );
    assert_eq!(
        lp_to_hr[1].ops[0],
        MockOp::Write(vec![
            reg::CTRL_REG4,
            reg::CTRL4_BDU | (Range::G16 as u8) | reg::CTRL4_HR
        ])
    );

    bus.clear_log();
    dev.set_power_mode(PowerMode::LowPower).unwrap();
    let hr_to_lp = bus.transfers();
    assert_eq!(hr_to_lp.len(), 2);
    assert_eq!(
        hr_to_lp[0].ops[0],
        MockOp::Write(vec![reg::CTRL_REG4, reg::CTRL4_BDU | (Range::G16 as u8)])
    );
    assert_eq!(
        hr_to_lp[1].ops[0],
        MockOp::Write(vec![reg::CTRL_REG1, 0x57 | reg::CTRL1_LPEN])
    );

    // Self-test, BDU, SDO pull-up, and reboot preserve other CTRL_REG4 / CTRL_REG5 bits.
    dev.set_self_test(SelfTest::SelfTest0).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG4)),
        reg::CTRL4_BDU | (Range::G16 as u8) | (SelfTest::SelfTest0 as u8)
    );
    dev.set_bdu(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG4)),
        (Range::G16 as u8) | (SelfTest::SelfTest0 as u8)
    );
    dev.set_self_test(SelfTest::Normal).unwrap();
    dev.set_bdu(true).unwrap();

    dev.set_sdo_pullup_disconnected(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG0)),
        reg::CTRL0_SDO_PU_DISC | reg::CTRL0_REQUIRED
    );
    dev.set_sdo_pullup_disconnected(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG0)),
        reg::CTRL0_REQUIRED
    );

    dev.reboot_memory().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG5)),
        reg::CTRL5_BOOT
    );
    assert_eq!(dev.ctrl_reg5_shadow() & reg::CTRL5_BOOT, 0);
}

#[test]
fn odr_axes_status_and_low_power_1620_validation() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    let mut dev = Lis2dh12::with_default_address(bus.clone());
    dev.init(AccelConfig::default()).unwrap();

    // LowPowerHz1620 rejected in HighRes and Normal.
    assert_eq!(
        dev.set_odr(OutputDataRate::LowPowerHz1620),
        Err(Status::INVALID_ARGUMENT)
    );
    dev.set_power_mode(PowerMode::Normal).unwrap();
    assert_eq!(
        dev.set_odr(OutputDataRate::LowPowerHz1620),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.odr(), OutputDataRate::Hz100);

    // Accepted in LowPower; leaving LowPower while at LowPowerHz1620 is rejected.
    dev.set_power_mode(PowerMode::LowPower).unwrap();
    dev.set_odr(OutputDataRate::LowPowerHz1620).unwrap();
    assert_eq!(dev.odr(), OutputDataRate::LowPowerHz1620);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG1)),
        ((OutputDataRate::LowPowerHz1620 as u8) << reg::CTRL1_ODR_SHIFT)
            | reg::CTRL1_LPEN
            | reg::CTRL1_XYZ_EN
    );
    assert_eq!(
        dev.set_power_mode(PowerMode::HighRes),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_power_mode(PowerMode::Normal),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.power_mode(), PowerMode::LowPower);

    // Switch ODR to Hz1344OrLp5376, then leave LowPower cleanly.
    dev.set_odr(OutputDataRate::Hz1344OrLp5376).unwrap();
    dev.set_power_mode(PowerMode::HighRes).unwrap();
    assert_eq!(dev.power_mode(), PowerMode::HighRes);

    // Axes selection and power-down.
    assert_eq!(dev.set_axes(0x08), Err(Status::INVALID_ARGUMENT));
    dev.set_axes(reg::CTRL1_ZEN | reg::CTRL1_XEN).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG1)),
        ((OutputDataRate::Hz1344OrLp5376 as u8) << reg::CTRL1_ODR_SHIFT)
            | reg::CTRL1_ZEN
            | reg::CTRL1_XEN
    );
    dev.set_power_down().unwrap();
    assert_eq!(dev.odr(), OutputDataRate::PowerDown);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG1)),
        reg::CTRL1_ZEN | reg::CTRL1_XEN
    );

    // Status register decoding.
    assert_eq!(dev.data_ready(), Ok(true));
    let st = dev.read_status().unwrap();
    assert!(st.zyx_data_ready() && st.x_data_ready() && !st.zyx_overrun());
}

#[test]
fn fifo_modes_auto_fifo_en_status_and_burst_drain() {
    // Plain register target tests FIFO_CTRL_REG modes, CTRL_REG5.FIFO_EN auto toggle, and status.
    let reg_bus = mock_lis2dh12(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::FIFO_SRC_REG),
        &[reg::FIFO_SRC_WTM | 19],
    );
    let mut reg_dev = Lis2dh12::with_default_address(reg_bus.clone());
    // Enable LIR_INT1 first to verify FIFO_EN toggling preserves interrupt latch bits.
    reg_dev
        .configure_interrupt(
            IntChannel::Int1,
            InterruptConfig {
                cfg: reg::INT_CFG_XHIE,
                threshold: 20,
                duration: 2,
                latched: true,
            },
        )
        .unwrap();
    assert_eq!(
        reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG5)),
        reg::CTRL5_LIR_INT1
    );

    for mode in [FifoMode::Fifo, FifoMode::Stream, FifoMode::StreamToFifo] {
        let cfg = FifoConfig {
            mode,
            trigger_int2: true,
            watermark: 24,
        };
        reg_dev.set_fifo_config(cfg).unwrap();
        assert_eq!(
            reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG5)),
            reg::CTRL5_FIFO_EN | reg::CTRL5_LIR_INT1
        );
        assert_eq!(
            reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::FIFO_CTRL_REG)),
            cfg.encode().unwrap()
        );
    }

    // Returning to Bypass clears FIFO_EN while keeping LIR_INT1 intact.
    reg_dev
        .set_fifo_config(FifoConfig {
            mode: FifoMode::Bypass,
            trigger_int2: false,
            watermark: 0,
        })
        .unwrap();
    assert_eq!(
        reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG5)),
        reg::CTRL5_LIR_INT1
    );
    assert_eq!(
        reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::FIFO_CTRL_REG)),
        0x00
    );

    // Watermark > 31 rejected without touching bus.
    assert_eq!(
        reg_dev.set_fifo_config(FifoConfig {
            mode: FifoMode::Fifo,
            trigger_int2: false,
            watermark: 32,
        }),
        Err(Status::INVALID_ARGUMENT)
    );

    assert_eq!(
        reg_dev.read_fifo_status(),
        Ok(FifoStatus {
            watermark: true,
            overrun: false,
            empty: false,
            entries: 19,
        })
    );

    // Overrun (32 entries) and Empty (0 entries) status decoding.
    let ovrn_bus = mock_lis2dh12(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::FIFO_SRC_REG),
        &[reg::FIFO_SRC_WTM | reg::FIFO_SRC_OVRN | 31],
    );
    let mut ovrn_dev = Lis2dh12::with_default_address(ovrn_bus);
    ovrn_dev.init(AccelConfig::default()).unwrap();
    assert_eq!(
        ovrn_dev.read_fifo_status(),
        Ok(FifoStatus {
            watermark: true,
            overrun: true,
            empty: false,
            entries: 32,
        })
    );
    let mut full_out = [AccelSample::default(); 40];
    assert_eq!(ovrn_dev.read_fifo_burst(&mut full_out), Ok(FIFO_DEPTH));

    // Hardware FIFO drain via MockI2c::with_fifo on auto-inc data register (0xA8).
    let bus = mock_lis2dh12(DEFAULT_ADDRESS).with_fifo(
        DEFAULT_ADDRESS,
        u16::from(reg::OUT_X_L | AUTO_INC_BIT),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_SRC_REG),
            frame: 6,
        },
    );
    let mut dev = Lis2dh12::with_default_address(bus.clone());
    dev.init(AccelConfig {
        range: Range::G4,
        mode: PowerMode::HighRes, // 2 mg/LSB after >> 4
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            trigger_int2: false,
            watermark: 16,
        },
        ..AccelConfig::default()
    })
    .unwrap();

    // Push 5 distinct left-justified 12-bit samples.
    let queued = [
        [10i16 << 4, (-20i16) << 4, 500 << 4],
        [30 << 4, (-40i16) << 4, 501 << 4],
        [50 << 4, (-60i16) << 4, 502 << 4],
        [70 << 4, (-80i16) << 4, 503 << 4],
        [90 << 4, (-100i16) << 4, 504 << 4],
    ];
    for s in queued {
        bus.push_fifo(DEFAULT_ADDRESS, &encode_xyz(s));
    }
    assert_eq!(dev.read_fifo_status().unwrap().entries, 5);

    // Empty slice returns 0 without draining.
    assert_eq!(dev.read_fifo_burst(&mut []), Ok(0));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 5);

    // Partial drain of 2 samples.
    let mut part = [AccelSample::default(); 2];
    assert_eq!(dev.read_fifo_burst(&mut part), Ok(2));
    assert_eq!(part[0], AccelSample::from_mg([20, -40, 1_000]));
    assert_eq!(part[1], AccelSample::from_mg([60, -80, 1_002]));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 3);

    // Drain remaining 3 into a larger buffer.
    let mut rest = [AccelSample::default(); 8];
    assert_eq!(dev.read_fifo_burst(&mut rest), Ok(3));
    assert_eq!(rest[0], AccelSample::from_mg([100, -120, 1_004]));
    assert_eq!(rest[1], AccelSample::from_mg([140, -160, 1_006]));
    assert_eq!(rest[2], AccelSample::from_mg([180, -200, 1_008]));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 0);
    assert_eq!(dev.read_fifo_burst(&mut rest), Ok(0));

    // Drain 31 buffered samples cleanly.
    for i in 0..31i16 {
        bus.push_fifo(DEFAULT_ADDRESS, &encode_xyz([i << 4, (-i) << 4, 500 << 4]));
    }
    let mut many = [AccelSample::default(); 32];
    assert_eq!(dev.read_fifo_burst(&mut many), Ok(31));
    assert_eq!(many[0], AccelSample::from_mg([0, 0, 1_000]));
    assert_eq!(many[30], AccelSample::from_mg([60, -60, 1_000]));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 0);
}

#[test]
fn high_pass_interrupts_click_and_activity_wake() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS)
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::INT1_SRC),
            &[reg::INT_SRC_IA | reg::INT_SRC_XH],
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::INT2_SRC),
            &[reg::INT_SRC_IA | reg::INT_SRC_ZL],
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CLICK_SRC),
            &[reg::CLICK_SRC_IA | reg::CLICK_SRC_DCLICK | reg::CLICK_SRC_SIGN | reg::CLICK_SRC_Z],
        );
    let mut dev = Lis2dh12::with_default_address(bus.clone());

    // High-pass filter + reference.
    assert_eq!(
        dev.set_high_pass(HighPassConfig {
            cutoff: 4,
            ..HighPassConfig::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    let hp = HighPassConfig {
        mode: HighPassMode::Normal,
        cutoff: 2,
        fds: true,
        hp_click: true,
        hp_ia2: false,
        hp_ia1: true,
    };
    dev.set_high_pass(hp).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
        hp.encode().unwrap()
    );
    dev.set_reference(0x5A).unwrap();
    assert_eq!(dev.read_reference(), Ok(0x5A));

    // Interrupt 1 & 2 configuration, validation, routing, polarity, and sources.
    assert_eq!(
        dev.configure_interrupt(
            IntChannel::Int1,
            InterruptConfig {
                cfg: reg::INT_CFG_XHIE,
                threshold: 128,
                duration: 0,
                latched: true,
            }
        ),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.configure_interrupt(
            IntChannel::Int2,
            InterruptConfig {
                cfg: reg::INT_CFG_ZLIE,
                threshold: 10,
                duration: 128,
                latched: false,
            }
        ),
        Err(Status::INVALID_ARGUMENT)
    );

    dev.configure_interrupt(
        IntChannel::Int1,
        InterruptConfig {
            cfg: reg::INT_CFG_XHIE | reg::INT_CFG_YHIE,
            threshold: 32,
            duration: 4,
            latched: true,
        },
    )
    .unwrap();
    dev.configure_interrupt(
        IntChannel::Int2,
        InterruptConfig {
            cfg: reg::INT_CFG_AOI | reg::INT_CFG_ZLIE,
            threshold: 16,
            duration: 10,
            latched: true,
        },
    )
    .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG5)),
        reg::CTRL5_LIR_INT1 | reg::CTRL5_LIR_INT2
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::INT1_THS)), 32);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT1_DURATION)),
        4
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT1_CFG)),
        reg::INT_CFG_XHIE | reg::INT_CFG_YHIE
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::INT2_THS)), 16);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT2_DURATION)),
        10
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT2_CFG)),
        reg::INT_CFG_AOI | reg::INT_CFG_ZLIE
    );

    // Pin routing & reserved-bit validation.
    assert_eq!(
        dev.set_int1_pin_routing(0x01),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_int2_pin_routing(0x04),
        Err(Status::INVALID_ARGUMENT)
    );
    dev.set_int1_pin_routing(reg::CTRL3_I1_IA1 | reg::CTRL3_I1_ZYXDA | reg::CTRL3_I1_WTM)
        .unwrap();
    dev.set_int2_pin_routing(reg::CTRL6_I2_IA2 | reg::CTRL6_I2_ACT)
        .unwrap();
    dev.set_int_polarity(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG3)),
        reg::CTRL3_I1_IA1 | reg::CTRL3_I1_ZYXDA | reg::CTRL3_I1_WTM
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG6)),
        reg::CTRL6_I2_IA2 | reg::CTRL6_I2_ACT | reg::CTRL6_INT_POLARITY
    );

    let src1 = dev.read_int_source(IntChannel::Int1).unwrap();
    assert!(src1.active() && src1.x_high() && !src1.y_high());
    let src2 = dev.read_int_source(IntChannel::Int2).unwrap();
    assert!(src2.active() && src2.z_low() && !src2.z_high());

    // Click / double-click detection.
    assert_eq!(
        dev.configure_click(ClickConfig {
            cfg: 0x40 | reg::CLICK_CFG_ZD,
            threshold: 40,
            latched: true,
            time_limit: 20,
            time_latency: 30,
            time_window: 80,
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.configure_click(ClickConfig {
            cfg: reg::CLICK_CFG_ZD,
            threshold: 128,
            latched: false,
            time_limit: 20,
            time_latency: 30,
            time_window: 80,
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.configure_click(ClickConfig {
            cfg: reg::CLICK_CFG_ZD,
            threshold: 40,
            latched: false,
            time_limit: 128,
            time_latency: 30,
            time_window: 80,
        }),
        Err(Status::INVALID_ARGUMENT)
    );

    dev.configure_click(ClickConfig {
        cfg: reg::CLICK_CFG_ZD | reg::CLICK_CFG_ZS,
        threshold: 40,
        latched: true,
        time_limit: 20,
        time_latency: 30,
        time_window: 80,
    })
    .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLICK_THS)),
        reg::CLICK_THS_LIR | 40
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TIME_LIMIT)),
        20
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TIME_LATENCY)),
        30
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TIME_WINDOW)),
        80
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLICK_CFG)),
        reg::CLICK_CFG_ZD | reg::CLICK_CFG_ZS
    );
    let click = dev.read_click_source().unwrap();
    assert!(
        click.active()
            && click.double_click()
            && !click.single_click()
            && click.negative()
            && click.z()
    );

    // Sleep-to-wake activity.
    assert_eq!(
        dev.set_activity_wake(128, 10),
        Err(Status::INVALID_ARGUMENT)
    );
    dev.set_activity_wake(24, 200).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ACT_THS)), 24);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ACT_DUR)), 200);
}

#[test]
fn internal_temperature_enforces_bdu_and_scales_across_modes() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    let mut dev = Lis2dh12::with_default_address(bus.clone());

    // Before init, BDU = 0. Enabling temperature must automatically set CTRL_REG4.BDU = 1 first.
    assert_eq!(dev.ctrl_reg4_shadow() & reg::CTRL4_BDU, 0);
    dev.set_temp_enabled(true).unwrap();
    assert!(dev.temp_enabled());
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG4)) & reg::CTRL4_BDU,
        reg::CTRL4_BDU
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TEMP_CFG_REG)),
        reg::TEMP_CFG_ENABLE
    );

    assert_eq!(dev.temp_data_ready(), Ok(true));
    assert!(!dev.read_aux_status().unwrap().temp_overrun());

    // Verify 2-byte auto-inc burst at OUT_TEMP_L | 0x80 (0x8C).
    bus.clear_log();
    assert_eq!(dev.read_temp_raw(), Ok(9 << 6));
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(
        log[0].ops,
        vec![
            MockOp::Write(vec![reg::OUT_TEMP_L | AUTO_INC_BIT]),
            MockOp::Read(2),
        ]
    );

    // Normal mode: 10-bit (0.25 °C/LSB) -> +2.25 °C delta, +27.25 °C nominal.
    assert_eq!(dev.read_temp_delta_c_x100(), Ok(225));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_725));

    // HighRes mode: also 10-bit (0.25 °C/LSB).
    dev.set_power_mode(PowerMode::HighRes).unwrap();
    assert_eq!(dev.read_temp_delta_c_x100(), Ok(225));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_725));

    // LowPower mode: 8-bit (1 °C/LSB) -> (576 >> 8) = 2 -> +2.00 °C delta, +27.00 °C nominal.
    dev.set_power_mode(PowerMode::LowPower).unwrap();
    assert_eq!(dev.read_temp_delta_c_x100(), Ok(200));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_700));

    // Disable temperature sensor.
    dev.set_temp_enabled(false).unwrap();
    assert!(!dev.temp_enabled());
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TEMP_CFG_REG)),
        reg::TEMP_CFG_DISABLE
    );
}

#[test]
fn bus_errors_propagate_and_roll_back_shadows() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    let mut dev = Lis2dh12::with_default_address(bus.clone());
    dev.init(AccelConfig {
        range: Range::G4,
        mode: PowerMode::HighRes,
        odr: OutputDataRate::Hz200,
        fifo: FifoConfig {
            mode: FifoMode::Fifo,
            trigger_int2: false,
            watermark: 12,
        },
        ..AccelConfig::default()
    })
    .unwrap();

    let saved_c1 = dev.ctrl_reg1_shadow();
    let saved_c2 = dev.ctrl_reg2_shadow();
    let saved_c3 = dev.ctrl_reg3_shadow();
    let saved_c4 = dev.ctrl_reg4_shadow();
    let saved_c5 = dev.ctrl_reg5_shadow();
    let saved_c6 = dev.ctrl_reg6_shadow();
    let saved_fifo = dev.fifo_ctrl_shadow();
    let saved_temp = dev.temp_cfg_shadow();

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_range(Range::G16), Err(Status::BUSY));
    assert_eq!(dev.range(), Range::G4);
    assert_eq!(dev.ctrl_reg4_shadow(), saved_c4);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_power_mode(PowerMode::LowPower), Err(Status::BUSY));
    assert_eq!(dev.power_mode(), PowerMode::HighRes);
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);
    assert_eq!(dev.ctrl_reg4_shadow(), saved_c4);

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.set_odr(OutputDataRate::Hz50), Err(Status::IO));
    assert_eq!(dev.odr(), OutputDataRate::Hz200);
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_axes(reg::CTRL1_XEN), Err(Status::BUSY));
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_bdu(false), Err(Status::BUSY));
    assert_eq!(dev.ctrl_reg4_shadow(), saved_c4);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_self_test(SelfTest::SelfTest1), Err(Status::BUSY));
    assert_eq!(dev.ctrl_reg4_shadow(), saved_c4);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_high_pass(HighPassConfig {
            fds: true,
            ..HighPassConfig::default()
        }),
        Err(Status::BUSY)
    );
    assert_eq!(dev.ctrl_reg2_shadow(), saved_c2);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_int1_pin_routing(reg::CTRL3_I1_ZYXDA),
        Err(Status::BUSY)
    );
    assert_eq!(dev.ctrl_reg3_shadow(), saved_c3);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_int2_pin_routing(reg::CTRL6_I2_ACT),
        Err(Status::BUSY)
    );
    assert_eq!(dev.ctrl_reg6_shadow(), saved_c6);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_int_polarity(true), Err(Status::BUSY));
    assert_eq!(dev.ctrl_reg6_shadow(), saved_c6);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_fifo_config(FifoConfig {
            mode: FifoMode::Bypass,
            trigger_int2: false,
            watermark: 0,
        }),
        Err(Status::BUSY)
    );
    assert_eq!(dev.ctrl_reg5_shadow(), saved_c5);
    assert_eq!(dev.fifo_ctrl_shadow(), saved_fifo);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_temp_enabled(true), Err(Status::BUSY));
    assert_eq!(dev.temp_cfg_shadow(), saved_temp);
    assert!(!dev.temp_enabled());

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_accel_fixed(), Err(Status::IO));

    // Subsequent read recovers cleanly with unchanged HighRes ±4g scaling (2 mg/LSB).
    assert_eq!(
        dev.read_accel_fixed(),
        Ok(AccelSample::from_mg([2_000, -1_000, 512]))
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    let mut dev = Lis2dh12::with_default_address(bus.clone());
    dev.init(AccelConfig {
        temp_enable: true,
        ..AccelConfig::default()
    })
    .unwrap();

    // Warm up every register key touched in steady state.
    let _ = dev.read_raw().unwrap();
    let _ = dev.read_accel_fixed().unwrap();
    let _ = dev.read_status().unwrap();
    let _ = dev.data_ready().unwrap();
    let _ = dev.read_aux_status().unwrap();
    let _ = dev.read_temp_delta_c_x100().unwrap();
    let _ = dev.read_temp_c_x100().unwrap();
    let _ = dev.read_int_source(IntChannel::Int1).unwrap();
    let _ = dev.read_click_source().unwrap();
    let _ = dev.read_fifo_status().unwrap();
    dev.set_range(Range::G8).unwrap();
    dev.set_odr(OutputDataRate::Hz200).unwrap();
    bus.set_logging(false);

    // Second FIFO bus pre-populated before counting allocations.
    let fifo_bus = mock_lis2dh12(DEFAULT_ADDRESS).with_fifo(
        DEFAULT_ADDRESS,
        u16::from(reg::OUT_X_L | AUTO_INC_BIT),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_SRC_REG),
            frame: 6,
        },
    );
    let mut fifo_dev = Lis2dh12::with_default_address(fifo_bus.clone());
    fifo_dev
        .init(AccelConfig {
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: false,
                watermark: 8,
            },
            ..AccelConfig::default()
        })
        .unwrap();
    for i in 0..4i16 {
        fifo_bus.push_fifo(
            DEFAULT_ADDRESS,
            &encode_xyz([(i * 10) << 4, (-i * 10) << 4, 1_000 << 4]),
        );
    }
    fifo_bus.set_logging(false);

    let mut fifo_out = [AccelSample::default(); 8];
    let ((sample, temp, drained), allocs) = allocations(|| {
        let s = dev.read_accel_fixed().unwrap();
        {
            let accel: &mut dyn Accelerometer = &mut dev;
            let _ = accel.read_accel_fixed().unwrap();
        }
        let _ = dev.data_ready().unwrap();
        let t = dev.read_temp_c_x100().unwrap();
        let _ = dev.read_temp_delta_c_x100().unwrap();
        let _ = dev.read_int_source(IntChannel::Int1).unwrap();
        let _ = dev.read_click_source().unwrap();
        let _ = dev.read_fifo_status().unwrap();
        dev.set_range(Range::G16).unwrap();
        dev.set_odr(OutputDataRate::Hz400).unwrap();
        let n = fifo_dev.read_fifo_burst(&mut fifo_out).unwrap();
        (s, t, n)
    });
    assert_eq!(allocs, 0);
    assert_eq!(sample, AccelSample::from_mg([4_000, -2_000, 1_024]));
    assert_eq!(temp, 2_725);
    assert_eq!(drained, 4);
    assert_eq!(fifo_out[3], AccelSample::from_mg([30, -30, 1_000]));
}
