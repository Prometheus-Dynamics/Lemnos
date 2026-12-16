use lemnos_driver_adxl345::{
    ALT_ADDRESS, AccelConfig, AccelSample, Accelerometer, ActivityConfig, Adxl345, DEFAULT_ADDRESS,
    DEVICE_ID, FIFO_DEPTH, FifoConfig, FifoMode, FifoStatus, FreefallConfig, OutputDataRate,
    PowerConfig, Range, Status, TapConfig, WakeupRate, reg,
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

fn mock_adxl345(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x3A];
    regs[usize::from(reg::DEVID)] = DEVICE_ID;
    regs[usize::from(reg::BW_RATE)] = OutputDataRate::Hz100 as u8;
    let sample = encode_xyz([250, -125, 64]);
    regs[usize::from(reg::DATAX0)..usize::from(reg::DATAX0) + 6].copy_from_slice(&sample);
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
}

#[test]
fn validates_addresses_and_power_on_shadows() {
    let bus = mock_adxl345(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x1C, 0x1E, 0x52, 0x54, 0x77, 0xFF] {
        assert_eq!(
            Adxl345::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    for addr in [DEFAULT_ADDRESS, ALT_ADDRESS] {
        let dev = Adxl345::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.range(), Range::G2);
        assert!(!dev.full_res());
        assert_eq!(dev.odr(), OutputDataRate::Hz100);
        assert!(!dev.low_power());
        assert_eq!(dev.data_format_shadow(), 0x00);
        assert_eq!(dev.bw_rate_shadow(), 0x0A);
        assert_eq!(dev.power_ctl_shadow(), 0x00);
        assert_eq!(dev.fifo_ctl_shadow(), 0x00);
    }

    let mut dev = Adxl345::with_default_address(bus);
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn probe_and_init_sequence_and_rejection_paths() {
    // Wrong DEVID aborts probe and init with zero writes.
    let bad_bus = mock_adxl345(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::DEVID),
        &[0x42],
    );
    let mut bad_dev = Adxl345::with_default_address(bad_bus.clone());
    assert_eq!(bad_dev.read_device_id(), Ok(0x42));
    assert_eq!(bad_dev.probe(), Err(Status::NO_DEVICE));
    bad_bus.clear_log();
    assert_eq!(bad_dev.init(AccelConfig::default()), Err(Status::NO_DEVICE));
    assert_eq!(bad_bus.transfers().len(), 1);
    assert_eq!(bad_dev.power_ctl_shadow(), 0x00);
    assert_eq!(bad_dev.data_format_shadow(), 0x00);

    // Invalid configs fail before touching the bus.
    let bus = mock_adxl345(ALT_ADDRESS);
    let mut dev = Adxl345::new(bus.clone(), ALT_ADDRESS).unwrap();
    let bad_lp = AccelConfig {
        odr: OutputDataRate::Hz800,
        low_power: true,
        ..AccelConfig::default()
    };
    assert_eq!(dev.init(bad_lp), Err(Status::INVALID_ARGUMENT));
    assert!(bus.transfers().is_empty());

    let bad_fifo = AccelConfig {
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            trigger_int2: false,
            samples: 32,
        },
        ..AccelConfig::default()
    };
    assert_eq!(dev.init(bad_fifo), Err(Status::INVALID_ARGUMENT));
    assert!(bus.transfers().is_empty());

    // Valid init: probe -> standby -> BW_RATE -> DATA_FORMAT -> FIFO_CTL -> measure.
    let cfg = AccelConfig {
        range: Range::G8,
        full_res: true,
        odr: OutputDataRate::Hz200,
        low_power: true,
        int_invert: true,
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            trigger_int2: true,
            samples: 16,
        },
    };
    dev.init(cfg).unwrap();

    let log = bus.transfers();
    assert_eq!(log.len(), 6);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::DEVID]), MockOp::Read(1)]
    );
    assert_eq!(log[1].ops, vec![MockOp::Write(vec![reg::POWER_CTL, 0x00])]);
    assert_eq!(
        log[2].ops,
        vec![MockOp::Write(vec![
            reg::BW_RATE,
            reg::BW_LOW_POWER | (OutputDataRate::Hz200 as u8)
        ])]
    );
    assert_eq!(
        log[3].ops,
        vec![MockOp::Write(vec![
            reg::DATA_FORMAT,
            reg::FORMAT_INT_INVERT | reg::FORMAT_FULL_RES | (Range::G8 as u8)
        ])]
    );
    assert_eq!(
        log[4].ops,
        vec![MockOp::Write(vec![
            reg::FIFO_CTL,
            ((FifoMode::Stream as u8) << reg::FIFO_MODE_SHIFT) | reg::FIFO_TRIGGER_INT2 | 16
        ])]
    );
    assert_eq!(
        log[5].ops,
        vec![MockOp::Write(vec![reg::POWER_CTL, reg::POWER_MEASURE])]
    );

    assert_eq!(dev.range(), Range::G8);
    assert!(dev.full_res());
    assert_eq!(dev.odr(), OutputDataRate::Hz200);
    assert!(dev.low_power());
    assert_eq!(
        dev.data_format_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::DATA_FORMAT))
    );
    assert_eq!(
        dev.bw_rate_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::BW_RATE))
    );
    assert_eq!(
        dev.fifo_ctl_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::FIFO_CTL))
    );
    assert_eq!(
        dev.power_ctl_shadow(),
        bus.register(ALT_ADDRESS, u16::from(reg::POWER_CTL))
    );
}

#[test]
fn ranges_full_res_10bit_self_test_and_polymorphic_accelerometer() {
    let bus = mock_adxl345(DEFAULT_ADDRESS);
    let mut dev = Adxl345::with_default_address(bus.clone());
    dev.init(AccelConfig::default()).unwrap();

    // Verify raw burst read.
    assert_eq!(dev.read_raw(), Ok([250, -125, 64]));

    // Full-res mode: 4 mg/LSB across all 4 ranges.
    for range in [Range::G2, Range::G4, Range::G8, Range::G16] {
        dev.set_range(range, true).unwrap();
        assert_eq!(dev.range(), range);
        assert!(dev.full_res());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::DATA_FORMAT)),
            reg::FORMAT_FULL_RES | range.bits()
        );
        assert_eq!(
            dev.read_accel_fixed(),
            Ok(AccelSample::from_mg([1_000, -500, 256]))
        );
    }

    // 10-bit fixed-resolution mode: 4 / 8 / 16 / 32 mg/LSB.
    let cases = [
        (Range::G2, [1_000, -500, 256]),
        (Range::G4, [2_000, -1_000, 512]),
        (Range::G8, [4_000, -2_000, 1_024]),
        (Range::G16, [8_000, -4_000, 2_048]),
    ];
    for (range, expected_mg) in cases {
        dev.set_range(range, false).unwrap();
        assert!(!dev.full_res());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::DATA_FORMAT)),
            range.bits()
        );
        let accel: &mut dyn Accelerometer = &mut dev;
        assert_eq!(
            accel.read_accel_fixed(),
            Ok(AccelSample::from_mg(expected_mg))
        );
    }

    // Self-test and INT_INVERT preserve range/full_res and vice versa.
    dev.set_range(Range::G4, true).unwrap();
    dev.set_self_test(true).unwrap();
    dev.set_int_invert(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DATA_FORMAT)),
        reg::FORMAT_SELF_TEST | reg::FORMAT_INT_INVERT | reg::FORMAT_FULL_RES | (Range::G4 as u8)
    );
    dev.set_range(Range::G16, false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DATA_FORMAT)),
        reg::FORMAT_SELF_TEST | reg::FORMAT_INT_INVERT | (Range::G16 as u8)
    );
    dev.set_self_test(false).unwrap();
    dev.set_int_invert(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DATA_FORMAT)),
        Range::G16 as u8
    );
}

#[test]
fn odr_power_modes_and_user_offsets() {
    let bus = mock_adxl345(DEFAULT_ADDRESS);
    let mut dev = Adxl345::with_default_address(bus.clone());
    dev.init(AccelConfig::default()).unwrap();

    // Low-power ODR validation.
    dev.set_odr(OutputDataRate::Hz12_5, true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::BW_RATE)),
        reg::BW_LOW_POWER | (OutputDataRate::Hz12_5 as u8)
    );
    dev.set_odr(OutputDataRate::Hz3200, false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::BW_RATE)),
        OutputDataRate::Hz3200 as u8
    );
    assert_eq!(
        dev.set_odr(OutputDataRate::Hz6_25, true),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_odr(OutputDataRate::Hz3200, true),
        Err(Status::INVALID_ARGUMENT)
    );
    // Shadow stays at Hz3200 / normal power after rejected writes.
    assert_eq!(dev.odr(), OutputDataRate::Hz3200);
    assert!(!dev.low_power());

    // Power control transitions.
    dev.set_standby().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
        0x00
    );
    dev.set_measure(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
        reg::POWER_MEASURE
    );
    dev.set_sleep(true, WakeupRate::Hz2).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
        reg::POWER_MEASURE | reg::POWER_SLEEP | (WakeupRate::Hz2 as u8)
    );
    dev.set_auto_sleep(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
        reg::POWER_LINK
            | reg::POWER_AUTO_SLEEP
            | reg::POWER_MEASURE
            | reg::POWER_SLEEP
            | (WakeupRate::Hz2 as u8)
    );
    dev.set_auto_sleep(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
        reg::POWER_LINK | reg::POWER_MEASURE | reg::POWER_SLEEP | (WakeupRate::Hz2 as u8)
    );
    dev.set_power_config(PowerConfig {
        link: false,
        auto_sleep: false,
        measure: true,
        sleep: false,
        wakeup: WakeupRate::Hz4,
    })
    .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
        reg::POWER_MEASURE | (WakeupRate::Hz4 as u8)
    );

    // User offset trim round-trip (signed i8, 15.6 mg/LSB).
    dev.set_offsets(-12, 0, 64).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::OFSX)),
        (-12i8) as u8
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::OFSY)), 0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::OFSZ)), 64);
    assert_eq!(dev.read_offsets(), Ok([-12, 0, 64]));
}

#[test]
fn fifo_modes_status_and_burst_drain() {
    // Plain register target tests FIFO_CTL modes and FIFO_TRIG decoding.
    let reg_bus = mock_adxl345(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::FIFO_STATUS),
        &[reg::FIFO_TRIG | 19],
    );
    let mut reg_dev = Adxl345::with_default_address(reg_bus.clone());
    for mode in [
        FifoMode::Bypass,
        FifoMode::Fifo,
        FifoMode::Stream,
        FifoMode::Trigger,
    ] {
        let cfg = FifoConfig {
            mode,
            trigger_int2: true,
            samples: 24,
        };
        reg_dev.set_fifo_config(cfg).unwrap();
        assert_eq!(
            reg_bus.register(DEFAULT_ADDRESS, u16::from(reg::FIFO_CTL)),
            cfg.encode().unwrap()
        );
    }
    assert_eq!(
        reg_dev.set_fifo_config(FifoConfig {
            mode: FifoMode::Fifo,
            trigger_int2: false,
            samples: 32,
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        reg_dev.read_fifo_status(),
        Ok(FifoStatus {
            triggered: true,
            entries: 19,
        })
    );

    // Hardware FIFO drain via MockI2c::with_fifo.
    let bus = mock_adxl345(DEFAULT_ADDRESS).with_fifo(
        DEFAULT_ADDRESS,
        u16::from(reg::DATAX0),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_STATUS),
            frame: 6,
        },
    );
    let mut dev = Adxl345::with_default_address(bus.clone());
    dev.init(AccelConfig {
        range: Range::G16,
        full_res: true,
        fifo: FifoConfig {
            mode: FifoMode::Stream,
            trigger_int2: false,
            samples: 16,
        },
        ..AccelConfig::default()
    })
    .unwrap();

    // Push 5 distinct samples.
    let queued = [
        [10i16, -20, 250],
        [30, -40, 251],
        [50, -60, 252],
        [70, -80, 253],
        [90, -100, 254],
    ];
    for s in queued {
        bus.push_fifo(DEFAULT_ADDRESS, &encode_xyz(s));
    }
    assert_eq!(
        dev.read_fifo_status(),
        Ok(FifoStatus {
            triggered: false,
            entries: 5,
        })
    );

    // Empty output slice returns 0 without draining.
    assert_eq!(dev.read_fifo_burst(&mut []), Ok(0));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 5);

    // Partial drain of 2 samples.
    let mut part = [AccelSample::default(); 2];
    assert_eq!(dev.read_fifo_burst(&mut part), Ok(2));
    assert_eq!(part[0], AccelSample::from_mg([40, -80, 1_000]));
    assert_eq!(part[1], AccelSample::from_mg([120, -160, 1_004]));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 3);

    // Drain remaining 3 into a larger buffer.
    let mut rest = [AccelSample::default(); 8];
    assert_eq!(dev.read_fifo_burst(&mut rest), Ok(3));
    assert_eq!(rest[0], AccelSample::from_mg([200, -240, 1_008]));
    assert_eq!(rest[1], AccelSample::from_mg([280, -320, 1_012]));
    assert_eq!(rest[2], AccelSample::from_mg([360, -400, 1_016]));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 0);
    assert_eq!(dev.read_fifo_burst(&mut rest), Ok(0));

    // Cap at FIFO_DEPTH (32) even when more frames wait in the mock queue.
    for i in 0..35i16 {
        bus.push_fifo(DEFAULT_ADDRESS, &encode_xyz([i, -i, 250]));
    }
    let mut big = [AccelSample::default(); 40];
    assert_eq!(dev.read_fifo_burst(&mut big), Ok(FIFO_DEPTH));
    assert_eq!(big[0], AccelSample::from_mg([0, 0, 1_000]));
    assert_eq!(big[31], AccelSample::from_mg([124, -124, 1_000]));
    assert_eq!(dev.read_fifo_status().unwrap().entries, 3);
}

#[test]
fn tap_activity_freefall_and_interrupt_configuration() {
    let bus = mock_adxl345(DEFAULT_ADDRESS)
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::ACT_TAP_STATUS),
            &[reg::ACT_X_SOURCE | reg::ASLEEP | reg::TAP_Z_SOURCE],
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::INT_SOURCE),
            &[reg::INT_DATA_READY | reg::INT_DOUBLE_TAP | reg::INT_FREE_FALL],
        );
    let mut dev = Adxl345::with_default_address(bus.clone());

    // Tap rejects reserved bits in axes_mask without writing registers.
    assert_eq!(
        dev.configure_tap(TapConfig {
            threshold: 48,
            duration: 16,
            latent: 80,
            window: 200,
            axes_mask: 0x10 | reg::TAP_Z_EN,
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    dev.configure_tap(TapConfig {
        threshold: 48,
        duration: 16,
        latent: 80,
        window: 200,
        axes_mask: reg::TAP_SUPPRESS | reg::TAP_Z_EN,
    })
    .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::THRESH_TAP)),
        48
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::DUR)), 16);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::LATENT)), 80);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::WINDOW)), 200);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TAP_AXES)),
        reg::TAP_SUPPRESS | reg::TAP_Z_EN
    );

    dev.configure_activity(ActivityConfig {
        act_threshold: 32,
        inact_threshold: 16,
        inact_time_s: 10,
        act_inact_ctl: reg::ACT_ACDC | reg::ACT_X_EN | reg::ACT_Y_EN | reg::INACT_Z_EN,
    })
    .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::THRESH_ACT)),
        32
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::THRESH_INACT)),
        16
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::TIME_INACT)),
        10
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::ACT_INACT_CTL)),
        reg::ACT_ACDC | reg::ACT_X_EN | reg::ACT_Y_EN | reg::INACT_Z_EN
    );

    dev.configure_freefall(FreefallConfig {
        threshold: 0x07,
        time: 0x20,
    })
    .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::THRESH_FF)),
        0x07
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::TIME_FF)), 0x20);

    let int_en =
        reg::INT_SINGLE_TAP | reg::INT_DOUBLE_TAP | reg::INT_FREE_FALL | reg::INT_WATERMARK;
    let int_map = reg::INT_FREE_FALL | reg::INT_WATERMARK;
    dev.set_int_enable(int_en).unwrap();
    dev.set_int_map(int_map).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT_ENABLE)),
        int_en
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT_MAP)),
        int_map
    );

    let src = dev.read_int_source().unwrap();
    assert!(src.data_ready());
    assert!(!src.single_tap());
    assert!(src.double_tap());
    assert!(src.free_fall());

    let act_tap = dev.read_act_tap_status().unwrap();
    assert!(act_tap.act_x());
    assert!(!act_tap.act_y());
    assert!(act_tap.asleep());
    assert!(act_tap.tap_z());
}

#[test]
fn bus_errors_propagate_and_roll_back_shadows() {
    let bus = mock_adxl345(DEFAULT_ADDRESS);
    let mut dev = Adxl345::with_default_address(bus.clone());
    let init_cfg = AccelConfig {
        range: Range::G4,
        full_res: true,
        odr: OutputDataRate::Hz200,
        low_power: false,
        int_invert: false,
        fifo: FifoConfig {
            mode: FifoMode::Fifo,
            trigger_int2: false,
            samples: 12,
        },
    };
    dev.init(init_cfg).unwrap();

    let saved_df = dev.data_format_shadow();
    let saved_bw = dev.bw_rate_shadow();
    let saved_pwr = dev.power_ctl_shadow();
    let saved_fifo = dev.fifo_ctl_shadow();

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_range(Range::G16, false), Err(Status::BUSY));
    assert_eq!(dev.range(), Range::G4);
    assert!(dev.full_res());
    assert_eq!(dev.data_format_shadow(), saved_df);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_self_test(true), Err(Status::BUSY));
    assert_eq!(dev.data_format_shadow(), saved_df);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_int_invert(true), Err(Status::BUSY));
    assert_eq!(dev.data_format_shadow(), saved_df);

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.set_odr(OutputDataRate::Hz50, true), Err(Status::IO));
    assert_eq!(dev.odr(), OutputDataRate::Hz200);
    assert!(!dev.low_power());
    assert_eq!(dev.bw_rate_shadow(), saved_bw);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_standby(), Err(Status::BUSY));
    assert_eq!(dev.power_ctl_shadow(), saved_pwr);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_sleep(true, WakeupRate::Hz1), Err(Status::BUSY));
    assert_eq!(dev.power_ctl_shadow(), saved_pwr);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_auto_sleep(true), Err(Status::BUSY));
    assert_eq!(dev.power_ctl_shadow(), saved_pwr);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_power_config(PowerConfig::default()),
        Err(Status::BUSY)
    );
    assert_eq!(dev.power_ctl_shadow(), saved_pwr);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_fifo_config(FifoConfig {
            mode: FifoMode::Stream,
            trigger_int2: true,
            samples: 20,
        }),
        Err(Status::BUSY)
    );
    assert_eq!(dev.fifo_ctl_shadow(), saved_fifo);

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_accel_fixed(), Err(Status::IO));

    // Subsequent call recovers cleanly with unchanged range/full_res scaling.
    assert_eq!(
        dev.read_accel_fixed(),
        Ok(AccelSample::from_mg([1_000, -500, 256]))
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_adxl345(DEFAULT_ADDRESS);
    let mut dev = Adxl345::with_default_address(bus.clone());
    dev.init(AccelConfig::default()).unwrap();

    // Warm up every register key touched in steady state.
    let _ = dev.read_raw().unwrap();
    let _ = dev.read_accel_fixed().unwrap();
    dev.set_range(Range::G8, true).unwrap();
    dev.set_odr(OutputDataRate::Hz100, false).unwrap();
    dev.set_measure(true).unwrap();
    dev.set_offsets(1, -2, 3).unwrap();
    let _ = dev.read_offsets().unwrap();
    let _ = dev.read_int_source().unwrap();
    let _ = dev.read_act_tap_status().unwrap();
    let _ = dev.read_fifo_status().unwrap();
    bus.set_logging(false);

    // Second FIFO bus pre-populated before counting allocations.
    let fifo_bus = mock_adxl345(DEFAULT_ADDRESS).with_fifo(
        DEFAULT_ADDRESS,
        u16::from(reg::DATAX0),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_STATUS),
            frame: 6,
        },
    );
    let mut fifo_dev = Adxl345::with_default_address(fifo_bus.clone());
    fifo_dev.init(AccelConfig::default()).unwrap();
    for i in 0..4i16 {
        fifo_bus.push_fifo(DEFAULT_ADDRESS, &encode_xyz([i * 10, -i * 10, 250]));
    }
    fifo_bus.set_logging(false);

    let mut fifo_out = [AccelSample::default(); 8];
    let ((sample, drained), allocs) = allocations(|| {
        let s = dev.read_accel_fixed().unwrap();
        {
            let accel: &mut dyn Accelerometer = &mut dev;
            let _ = accel.read_accel_fixed().unwrap();
        }
        dev.set_range(Range::G16, true).unwrap();
        dev.set_odr(OutputDataRate::Hz200, true).unwrap();
        dev.set_measure(true).unwrap();
        dev.set_offsets(2, -1, 4).unwrap();
        let _ = dev.read_offsets().unwrap();
        let _ = dev.read_int_source().unwrap();
        let _ = dev.read_act_tap_status().unwrap();
        let _ = dev.read_fifo_status().unwrap();
        let n = fifo_dev.read_fifo_burst(&mut fifo_out).unwrap();
        (s, n)
    });
    assert_eq!(allocs, 0);
    assert_eq!(sample, AccelSample::from_mg([1_000, -500, 256]));
    assert_eq!(drained, 4);
    assert_eq!(fifo_out[3], AccelSample::from_mg([120, -120, 1_000]));
}
