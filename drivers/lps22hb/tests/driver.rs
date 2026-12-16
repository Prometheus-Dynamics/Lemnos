use lemnos_driver_lps22hb::{
    ALT_ADDRESS, BaroSample, Barometer, Config, DEFAULT_ADDRESS, FIFO_DEPTH, FifoConfig, FifoMode,
    FifoStatus, InterruptConfig, LowPassFilter, Lps22hb, Measurement, OutputDataRate, Status,
    TempSensor, WHO_AM_I, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{FifoLength, MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn encode_pt(raw_p: i32, raw_t: i16) -> [u8; 5] {
    let p = raw_p.to_le_bytes();
    let t = raw_t.to_le_bytes();
    [p[0], p[1], p[2], t[0], t[1]]
}

fn mock_lps22hb(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x38];
    regs[usize::from(reg::WHO_AM_I)] = WHO_AM_I;
    regs[usize::from(reg::CTRL_REG2)] = reg::CTRL2_IF_ADD_INC;
    regs[usize::from(reg::STATUS)] = reg::STATUS_P_DA | reg::STATUS_T_DA;
    regs[usize::from(reg::LPFP_RES)] = 0x5A;

    // 1013.25 hPa = 4_150_272 LSB -> 101_325 Pa; +25.25 °C = 2_525 LSB -> 25_250 mC.
    let sample = encode_pt(4_150_272, 2_525);
    regs[usize::from(reg::PRESS_OUT_XL)..usize::from(reg::PRESS_OUT_XL) + 5]
        .copy_from_slice(&sample);

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
}

#[test]
fn validates_addresses_and_power_on_shadows() {
    let bus = mock_lps22hb(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x18, 0x5B, 0x5E, 0x76, 0x77, 0xFF] {
        assert_eq!(
            Lps22hb::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    for addr in [DEFAULT_ADDRESS, ALT_ADDRESS] {
        let dev = Lps22hb::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.odr(), OutputDataRate::OneShot);
        assert_eq!(dev.lpf(), LowPassFilter::Disabled);
        assert!(!dev.bdu_enabled());
        assert!(!dev.low_current_enabled());
        assert_eq!(dev.ctrl_reg1_shadow(), 0x00);
        assert_eq!(dev.ctrl_reg2_shadow(), reg::CTRL2_IF_ADD_INC);
        assert_eq!(dev.ctrl_reg3_shadow(), 0x00);
        assert_eq!(dev.fifo_ctrl_shadow(), 0x00);
        assert_eq!(dev.interrupt_cfg_shadow(), 0x00);
        assert_eq!(dev.res_conf_shadow(), 0x00);
    }

    let mut dev = Lps22hb::with_default_address(bus);
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn probe_init_sequence_and_rejection_paths() {
    // Wrong WHO_AM_I aborts probe and init with zero writes.
    let bad_bus = mock_lps22hb(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x42],
    );
    let mut bad_dev = Lps22hb::with_default_address(bad_bus.clone());
    assert_eq!(bad_dev.read_who_am_i(), Ok(0x42));
    assert_eq!(bad_dev.probe(), Err(Status::NO_DEVICE));
    bad_bus.clear_log();
    assert_eq!(bad_dev.init(Config::default()), Err(Status::NO_DEVICE));
    assert_eq!(bad_bus.transfers().len(), 1);
    assert_eq!(bad_dev.ctrl_reg1_shadow(), 0x00);
    assert_eq!(bad_dev.ctrl_reg2_shadow(), reg::CTRL2_IF_ADD_INC);

    // Invalid FIFO watermark fails before touching bus.
    let bus = mock_lps22hb(ALT_ADDRESS);
    let mut dev = Lps22hb::new(bus.clone(), ALT_ADDRESS).unwrap();
    assert_eq!(
        dev.init(Config {
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                watermark: 32,
                stop_on_watermark: false,
            },
            ..Config::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    // Valid init with low-current mode and Stream FIFO + stop-on-watermark.
    let cfg = Config {
        odr: OutputDataRate::Hz50,
        lpf: LowPassFilter::OdrDiv20,
        bdu: true,
        low_current: true,
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            watermark: 16,
            stop_on_watermark: true,
        },
    };
    dev.init(cfg).unwrap();

    let log = bus.transfers();
    assert_eq!(log.len(), 6);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::WHO_AM_I]), MockOp::Read(1)]
    );
    assert_eq!(log[1].ops, vec![MockOp::Write(vec![reg::CTRL_REG1, 0x00])]);
    assert_eq!(
        log[2].ops,
        vec![MockOp::Write(vec![reg::RES_CONF, reg::RES_CONF_LC_EN])]
    );
    assert_eq!(
        log[3].ops,
        vec![MockOp::Write(vec![
            reg::CTRL_REG2,
            reg::CTRL2_FIFO_EN | reg::CTRL2_STOP_ON_FTH | reg::CTRL2_IF_ADD_INC
        ])]
    );
    assert_eq!(
        log[4].ops,
        vec![MockOp::Write(vec![
            reg::FIFO_CTRL,
            FifoMode::Stream.bits() | 16
        ])]
    );
    assert_eq!(
        log[5].ops,
        vec![MockOp::Write(vec![
            reg::CTRL_REG1,
            OutputDataRate::Hz50.bits() | LowPassFilter::OdrDiv20.bits() | reg::CTRL1_BDU
        ])]
    );

    assert_eq!(dev.odr(), OutputDataRate::Hz50);
    assert_eq!(dev.lpf(), LowPassFilter::OdrDiv20);
    assert!(dev.bdu_enabled());
    assert!(dev.low_current_enabled());
    assert_eq!(
        dev.ctrl_reg1_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::CTRL_REG1))
    );
    assert_eq!(
        dev.ctrl_reg2_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::CTRL_REG2))
    );
    assert_eq!(
        dev.ctrl_reg2_shadow() & reg::CTRL2_IF_ADD_INC,
        reg::CTRL2_IF_ADD_INC
    );
    assert_eq!(dev.ctrl_reg2_shadow() & reg::CTRL2_I2C_DIS, 0);
    assert_eq!(
        dev.fifo_ctrl_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::FIFO_CTRL))
    );
    assert_eq!(
        dev.res_conf_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::RES_CONF))
    );
}

#[test]
fn measurement_bursts_one_shot_controls_reset_and_contracts() {
    let bus = mock_lps22hb(DEFAULT_ADDRESS);
    let mut dev = Lps22hb::with_default_address(bus.clone());
    dev.init(Config::default()).unwrap();

    // 5-byte coherent burst starts directly at PRESS_OUT_XL (0x28), NOT 0x28 | 0x80.
    bus.clear_log();
    let expected = Measurement {
        pressure_pa: 101_325,
        temp_c_x100: 2_525,
        temp_mc: 25_250,
    };
    assert_eq!(dev.read_measurement(), Ok(expected));
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::PRESS_OUT_XL]), MockOp::Read(5)]
    );

    // 3-byte pressure-only burst starts at PRESS_OUT_XL (0x28).
    bus.clear_log();
    assert_eq!(dev.read_pressure_pa(), Ok(101_325));
    let p_log = bus.transfers();
    assert_eq!(p_log.len(), 1);
    assert_eq!(
        p_log[0].ops,
        vec![MockOp::Write(vec![reg::PRESS_OUT_XL]), MockOp::Read(3)]
    );

    // 2-byte temperature-only burst starts at TEMP_OUT_L (0x2B).
    bus.clear_log();
    assert_eq!(dev.read_temp_c_x100(), Ok(2_525));
    assert_eq!(dev.read_temp_mc(), Ok(25_250));
    let t_log = bus.transfers();
    assert_eq!(t_log.len(), 2);
    assert_eq!(
        t_log[0].ops,
        vec![MockOp::Write(vec![reg::TEMP_OUT_L]), MockOp::Read(2)]
    );

    // Polymorphic Barometer and TempSensor contracts.
    {
        let baro: &mut dyn Barometer = &mut dev;
        assert_eq!(
            baro.read_baro_fixed(),
            Ok(BaroSample {
                pressure_pa: 101_325,
                temp_c_x100: 2_525,
            })
        );
    }
    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(2_525));
        assert_eq!(temp.read_temp_c_x10(), Ok(253));
    }

    // Negative temperature and lower pressure (950.00 hPa, -15.50 °C).
    let cold = encode_pt(950 * 4_096, -1_550);
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::PRESS_OUT_XL), &cold);
    assert_eq!(
        dev.read_measurement(),
        Ok(Measurement {
            pressure_pa: 95_000,
            temp_c_x100: -1_550,
            temp_mc: -15_500,
        })
    );

    // ODR, LPF, LPF reset, BDU, low-current transition while running, one-shot, status, reboot.
    dev.set_odr(OutputDataRate::Hz75).unwrap();
    dev.set_low_pass_filter(LowPassFilter::OdrDiv9).unwrap();
    assert_eq!(dev.reset_low_pass_filter(), Ok(0x5A));
    dev.set_bdu(false).unwrap();
    assert!(!dev.bdu_enabled());
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG1)),
        OutputDataRate::Hz75.bits() | LowPassFilter::OdrDiv9.bits()
    );
    dev.set_bdu(true).unwrap();

    // Toggling low-current while continuous ODR is active steps through power-down safely.
    bus.clear_log();
    dev.set_low_current_mode(true).unwrap();
    let lc_log = bus.transfers();
    assert_eq!(lc_log.len(), 3);
    assert_eq!(
        lc_log[0].ops,
        vec![MockOp::Write(vec![
            reg::CTRL_REG1,
            LowPassFilter::OdrDiv9.bits() | reg::CTRL1_BDU
        ])]
    );
    assert_eq!(
        lc_log[1].ops,
        vec![MockOp::Write(vec![reg::RES_CONF, reg::RES_CONF_LC_EN])]
    );
    assert_eq!(
        lc_log[2].ops,
        vec![MockOp::Write(vec![
            reg::CTRL_REG1,
            OutputDataRate::Hz75.bits() | LowPassFilter::OdrDiv9.bits() | reg::CTRL1_BDU
        ])]
    );
    assert!(dev.low_current_enabled());
    assert_eq!(dev.odr(), OutputDataRate::Hz75);

    // Power-down -> single-write low-current disable + one-shot trigger + status polling.
    dev.set_power_down().unwrap();
    assert_eq!(dev.odr(), OutputDataRate::OneShot);
    bus.clear_log();
    dev.set_low_current_mode(false).unwrap();
    assert_eq!(bus.transfers().len(), 1);
    assert!(!dev.low_current_enabled());

    dev.trigger_one_shot().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
        reg::CTRL2_IF_ADD_INC | reg::CTRL2_ONE_SHOT
    );
    assert_eq!(dev.ctrl_reg2_shadow() & reg::CTRL2_ONE_SHOT, 0);
    assert_eq!(dev.data_ready(), Ok(true));
    assert_eq!(dev.pressure_data_ready(), Ok(true));
    assert_eq!(dev.temp_data_ready(), Ok(true));
    let st = dev.status().unwrap();
    assert!(st.both_data_ready() && !st.pressure_overrun() && !st.temp_overrun());

    dev.reboot_memory().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
        reg::CTRL2_IF_ADD_INC | reg::CTRL2_BOOT
    );
    assert_eq!(dev.ctrl_reg2_shadow() & reg::CTRL2_BOOT, 0);

    // Soft reset writes IF_ADD_INC | SWRESET and restores all shadows to power-on defaults.
    dev.set_odr(OutputDataRate::Hz25).unwrap();
    dev.set_int_pin_routing(reg::CTRL3_DRDY | reg::CTRL3_INT_H_L)
        .unwrap();
    dev.soft_reset().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
        reg::CTRL2_IF_ADD_INC | reg::CTRL2_SWRESET
    );
    assert_eq!(dev.odr(), OutputDataRate::OneShot);
    assert_eq!(dev.lpf(), LowPassFilter::Disabled);
    assert_eq!(dev.ctrl_reg1_shadow(), 0x00);
    assert_eq!(dev.ctrl_reg2_shadow(), reg::CTRL2_IF_ADD_INC);
    assert_eq!(dev.ctrl_reg3_shadow(), 0x00);
    assert_eq!(dev.fifo_ctrl_shadow(), 0x00);
    assert_eq!(dev.interrupt_cfg_shadow(), 0x00);
    assert_eq!(dev.res_conf_shadow(), 0x00);
}

#[test]
fn fifo_modes_ctrl2_invariants_status_and_burst_drain() {
    let reg_bus = mock_lps22hb(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::FIFO_STATUS),
        &[reg::FIFO_STATUS_FTH | 19],
    );
    let mut reg_dev = Lps22hb::with_default_address(reg_bus.clone());

    for mode in [
        FifoMode::Fifo,
        FifoMode::Stream,
        FifoMode::StreamToFifo,
        FifoMode::BypassToStream,
        FifoMode::DynamicStream,
        FifoMode::BypassToFifo,
    ] {
        let cfg = FifoConfig {
            mode,
            watermark: 24,
            stop_on_watermark: true,
        };
        reg_dev.set_fifo_config(cfg).unwrap();
        assert_eq!(
            reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
            reg::CTRL2_FIFO_EN | reg::CTRL2_STOP_ON_FTH | reg::CTRL2_IF_ADD_INC
        );
        assert_eq!(
            reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::FIFO_CTRL)),
            mode.bits() | 24
        );
    }

    // Returning to Bypass clears FIFO_EN and STOP_ON_FTH while preserving IF_ADD_INC.
    reg_dev.set_fifo_config(FifoConfig::default()).unwrap();
    assert_eq!(
        reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
        reg::CTRL2_IF_ADD_INC
    );
    assert_eq!(
        reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::FIFO_CTRL)),
        0x00
    );

    // Watermark > 31 rejected without touching bus.
    reg_bus.clear_log();
    assert_eq!(
        reg_dev.set_fifo_config(FifoConfig {
            mode: FifoMode::Fifo,
            watermark: 32,
            stop_on_watermark: false,
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(reg_bus.transfers().is_empty());

    assert_eq!(
        reg_dev.read_fifo_status(),
        Ok(FifoStatus {
            fth_reached: true,
            overrun: false,
            entries: 19,
        })
    );

    // Full 32-entry overrun status caps burst drain at FIFO_DEPTH (32).
    let ovr_bus = mock_lps22hb(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::FIFO_STATUS),
        &[reg::FIFO_STATUS_FTH | reg::FIFO_STATUS_OVR | 32],
    );
    let mut ovr_dev = Lps22hb::with_default_address(ovr_bus);
    ovr_dev.init(Config::default()).unwrap();
    assert_eq!(
        ovr_dev.read_fifo_status(),
        Ok(FifoStatus {
            fth_reached: true,
            overrun: true,
            entries: 32,
        })
    );
    let mut full_out = [Measurement::default(); 40];
    assert_eq!(ovr_dev.read_fifo_burst(&mut full_out), Ok(FIFO_DEPTH));

    // Hardware FIFO drain via MockI2c::with_fifo on PRESS_OUT_XL (0x28), 5-byte P+T entries.
    let bus = mock_lps22hb(DEFAULT_ADDRESS).with_fifo(
        DEFAULT_ADDRESS,
        u16::from(reg::PRESS_OUT_XL),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_STATUS),
            frame: 5,
        },
    );
    let mut dev = Lps22hb::with_default_address(bus.clone());
    dev.init(Config {
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            watermark: 16,
            stop_on_watermark: false,
        },
        ..Config::default()
    })
    .unwrap();

    let queued = [
        (1_000 * 4_096, 2_000i16),
        (1_005 * 4_096, 2_100),
        (1_010 * 4_096, 2_200),
        (1_015 * 4_096, 2_300),
        (1_020 * 4_096, 2_400),
    ];
    for (p, t) in queued {
        bus.push_fifo(DEFAULT_ADDRESS, &encode_pt(p, t));
    }
    assert_eq!(dev.read_fifo_status().unwrap().entries, 5);

    // Empty slice drains nothing.
    assert_eq!(dev.read_fifo_burst(&mut []), Ok(0));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 5);

    // Partial drain of 2 entries.
    let mut part = [Measurement::default(); 2];
    assert_eq!(dev.read_fifo_burst(&mut part), Ok(2));
    assert_eq!(
        part[0],
        Measurement {
            pressure_pa: 100_000,
            temp_c_x100: 2_000,
            temp_mc: 20_000,
        }
    );
    assert_eq!(
        part[1],
        Measurement {
            pressure_pa: 100_500,
            temp_c_x100: 2_100,
            temp_mc: 21_000,
        }
    );
    assert_eq!(dev.read_fifo_status().unwrap().entries, 3);

    // Drain remaining 3 entries into larger buffer.
    let mut rest = [Measurement::default(); 8];
    assert_eq!(dev.read_fifo_burst(&mut rest), Ok(3));
    assert_eq!(rest[0].pressure_pa, 101_000);
    assert_eq!(rest[1].pressure_pa, 101_500);
    assert_eq!(rest[2].pressure_pa, 102_000);
    assert_eq!(rest[2].temp_mc, 24_000);
    assert!(dev.read_fifo_status().unwrap().is_empty());
    assert_eq!(dev.read_fifo_burst(&mut rest), Ok(0));

    // Drain full 32-entry FIFO cleanly.
    for i in 0..32i32 {
        bus.push_fifo(
            DEFAULT_ADDRESS,
            &encode_pt((900 + i) * 4_096, (1_500 + i * 10) as i16),
        );
    }
    let mut all = [Measurement::default(); 32];
    assert_eq!(dev.read_fifo_burst(&mut all), Ok(32));
    assert_eq!(all[0].pressure_pa, 90_000);
    assert_eq!(all[31].pressure_pa, 93_100);
    assert_eq!(all[31].temp_c_x100, 1_810);
    assert!(dev.read_fifo_status().unwrap().is_empty());
}

#[test]
fn interrupts_thresholds_offset_and_reference_pressure() {
    let bus = mock_lps22hb(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::INT_SOURCE),
        &[reg::INT_SRC_IA | reg::INT_SRC_PH],
    );
    let mut dev = Lps22hb::with_default_address(bus.clone());

    // RPDS pressure offset (positive and negative 16-bit signed LE).
    dev.set_pressure_offset_rpds(1_234).unwrap();
    assert_eq!(dev.read_pressure_offset_rpds(), Ok(1_234));
    dev.set_pressure_offset_rpds(-4_321).unwrap();
    assert_eq!(dev.read_pressure_offset_rpds(), Ok(-4_321));

    // REF_P 24-bit signed reference pressure + out-of-range rejection.
    bus.clear_log();
    assert_eq!(
        dev.set_reference_pressure(0x0080_0000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_reference_pressure(-0x0080_0001),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    dev.set_reference_pressure(4_150_272).unwrap();
    assert_eq!(dev.read_reference_pressure(), Ok(4_150_272));
    dev.set_reference_pressure(-123_456).unwrap();
    assert_eq!(dev.read_reference_pressure(), Ok(-123_456));

    // THS_P unsigned 15-bit pressure threshold + > 0x7FFF rejection.
    bus.clear_log();
    assert_eq!(
        dev.set_pressure_threshold(0x8000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_pressure_threshold(u16::MAX),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    dev.set_pressure_threshold(16_000).unwrap();
    assert_eq!(dev.read_pressure_threshold(), Ok(16_000));
    dev.set_pressure_threshold(reg::THS_P_MAX).unwrap();
    assert_eq!(dev.read_pressure_threshold(), Ok(reg::THS_P_MAX));

    // INTERRUPT_CFG, CTRL_REG3 routing, and INT_SOURCE.
    let icfg = InterruptConfig {
        autozero: true,
        diff_en: true,
        latched: true,
        high_event: true,
        ..InterruptConfig::default()
    };
    dev.set_interrupt_config(icfg).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INTERRUPT_CFG)),
        reg::INT_CFG_AUTOZERO | reg::INT_CFG_DIFF_EN | reg::INT_CFG_LIR | reg::INT_CFG_PHE
    );
    assert_eq!(dev.interrupt_cfg_shadow(), icfg.encode());

    let pin_mask = reg::CTRL3_INT_H_L
        | reg::CTRL3_PP_OD
        | reg::CTRL3_F_FTH
        | reg::CTRL3_DRDY
        | reg::CTRL3_INT_S_P_HIGH;
    dev.set_int_pin_routing(pin_mask).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG3)),
        pin_mask
    );
    assert_eq!(dev.ctrl_reg3_shadow(), pin_mask);

    let src = dev.read_int_source().unwrap();
    assert!(src.active() && src.pressure_high() && !src.pressure_low() && !src.boot_running());
}

#[test]
fn bus_errors_propagate_and_roll_back_shadows() {
    let bus = mock_lps22hb(DEFAULT_ADDRESS);
    let mut dev = Lps22hb::with_default_address(bus.clone());
    dev.init(Config {
        odr: OutputDataRate::Hz25,
        lpf: LowPassFilter::OdrDiv9,
        bdu: true,
        low_current: false,
        fifo: FifoConfig {
            mode: FifoMode::Fifo,
            watermark: 12,
            stop_on_watermark: true,
        },
    })
    .unwrap();

    let saved_c1 = dev.ctrl_reg1_shadow();
    let saved_c2 = dev.ctrl_reg2_shadow();
    let saved_c3 = dev.ctrl_reg3_shadow();
    let saved_fifo = dev.fifo_ctrl_shadow();
    let saved_icfg = dev.interrupt_cfg_shadow();
    let saved_res = dev.res_conf_shadow();

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_odr(OutputDataRate::Hz75), Err(Status::BUSY));
    assert_eq!(dev.odr(), OutputDataRate::Hz25);
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(
        dev.set_low_pass_filter(LowPassFilter::OdrDiv20),
        Err(Status::IO)
    );
    assert_eq!(dev.lpf(), LowPassFilter::OdrDiv9);
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_bdu(false), Err(Status::BUSY));
    assert!(dev.bdu_enabled());
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_low_current_mode(true), Err(Status::BUSY));
    assert!(!dev.low_current_enabled());
    assert_eq!(dev.odr(), OutputDataRate::Hz25);
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);
    assert_eq!(dev.res_conf_shadow(), saved_res);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_fifo_config(FifoConfig::default()),
        Err(Status::BUSY)
    );
    assert_eq!(dev.ctrl_reg2_shadow(), saved_c2);
    assert_eq!(dev.fifo_ctrl_shadow(), saved_fifo);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_interrupt_config(InterruptConfig {
            diff_en: true,
            ..InterruptConfig::default()
        }),
        Err(Status::BUSY)
    );
    assert_eq!(dev.interrupt_cfg_shadow(), saved_icfg);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_int_pin_routing(reg::CTRL3_DRDY), Err(Status::BUSY));
    assert_eq!(dev.ctrl_reg3_shadow(), saved_c3);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.soft_reset(), Err(Status::BUSY));
    assert_eq!(dev.odr(), OutputDataRate::Hz25);
    assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);
    assert_eq!(dev.ctrl_reg2_shadow(), saved_c2);

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_measurement(), Err(Status::IO));

    // Subsequent read recovers cleanly.
    assert_eq!(dev.read_pressure_pa(), Ok(101_325));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_525));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_lps22hb(DEFAULT_ADDRESS);
    let mut dev = Lps22hb::with_default_address(bus.clone());
    dev.init(Config::default()).unwrap();

    // Warm up every register key touched in steady state.
    let _ = dev.read_measurement().unwrap();
    let _ = dev.read_baro_fixed().unwrap();
    let _ = dev.read_pressure_pa().unwrap();
    let _ = dev.read_temp_c_x100().unwrap();
    let _ = dev.read_temp_mc().unwrap();
    let _ = dev.status().unwrap();
    let _ = dev.data_ready().unwrap();
    let _ = dev.read_int_source().unwrap();
    let _ = dev.read_fifo_status().unwrap();
    dev.trigger_one_shot().unwrap();
    dev.set_odr(OutputDataRate::Hz50).unwrap();
    dev.set_low_pass_filter(LowPassFilter::OdrDiv9).unwrap();
    bus.set_logging(false);

    let fifo_bus = mock_lps22hb(DEFAULT_ADDRESS).with_fifo(
        DEFAULT_ADDRESS,
        u16::from(reg::PRESS_OUT_XL),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_STATUS),
            frame: 5,
        },
    );
    let mut fifo_dev = Lps22hb::with_default_address(fifo_bus.clone());
    fifo_dev
        .init(Config {
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                watermark: 8,
                stop_on_watermark: false,
            },
            ..Config::default()
        })
        .unwrap();
    for i in 0..4i32 {
        fifo_bus.push_fifo(
            DEFAULT_ADDRESS,
            &encode_pt((1_000 + i) * 4_096, (2_500 + i * 25) as i16),
        );
    }
    fifo_bus.set_logging(false);

    let mut fifo_out = [Measurement::default(); 8];
    let ((m, p, t, drained), allocs) = allocations(|| {
        let m = dev.read_measurement().unwrap();
        {
            let baro: &mut dyn Barometer = &mut dev;
            let _ = baro.read_baro_fixed().unwrap();
        }
        {
            let temp: &mut dyn TempSensor = &mut dev;
            let _ = temp.read_temp_c_x100().unwrap();
        }
        let p = dev.read_pressure_pa().unwrap();
        let t = dev.read_temp_mc().unwrap();
        let _ = dev.data_ready().unwrap();
        let _ = dev.read_int_source().unwrap();
        let _ = dev.read_fifo_status().unwrap();
        dev.trigger_one_shot().unwrap();
        dev.set_odr(OutputDataRate::Hz75).unwrap();
        dev.set_low_pass_filter(LowPassFilter::OdrDiv20).unwrap();
        let n = fifo_dev.read_fifo_burst(&mut fifo_out).unwrap();
        (m, p, t, n)
    });
    assert_eq!(allocs, 0);
    assert_eq!(
        m,
        Measurement {
            pressure_pa: 101_325,
            temp_c_x100: 2_525,
            temp_mc: 25_250,
        }
    );
    assert_eq!(p, 101_325);
    assert_eq!(t, 25_250);
    assert_eq!(drained, 4);
    assert_eq!(fifo_out[3].pressure_pa, 100_300);
    assert_eq!(fifo_out[3].temp_c_x100, 2_575);
}
