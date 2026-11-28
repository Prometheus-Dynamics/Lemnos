use lemnos_driver_sc2336::{
    ALT_ADDRESS, CHIP_ID, CameraControl, DEFAULT_ADDRESS, EXPOSURE_MARGIN, EXPOSURE_MIN, GainRegs,
    Mode, RegVal, Sc2336, SensorConfig, Status, TestPattern, VTS_MAX, reg,
    unpack_exposure_half_lines,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_sc2336(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0xCB, 0x3A])
        .with_registers(addr, reg::FLIP_MIRROR, &[0x00])
        .with_registers(addr, reg::TEST_PATTERN, &[0x00])
}

#[test]
fn validates_address_and_probes_chip_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Sc2336::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Sc2336::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Sc2336::new(bus, SensorConfig::new(ALT_ADDRESS)).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x12, 0x34]);
    let mut cam = Sc2336::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Hd1080pRaw10, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::SOFTWARE_RESET), 0);
}

#[test]
fn init_with_table_stream_exposure_gain_vts_flips_and_test_pattern() {
    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let cfg = SensorConfig::default().with_flips(true, false);
    let mut cam = Sc2336::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    let vendor_table = [
        RegVal::new(0x36E9, 0x80),
        RegVal::new(0x37F9, 0x80),
        RegVal::new(0x301F, 0x02),
    ];
    cam.init_with_table(&vendor_table, Mode::Hd1080pRaw10.info(), &mut delay)
        .unwrap();

    assert_eq!(delay.total_ns, 10_000_000);
    assert!(!cam.is_streaming());
    assert_eq!(cam.chip_id(), Ok(CHIP_ID));
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x36E9), 0x80);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x37F9), 0x80);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x301F), 0x02);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);
    // 1920x1080 window + HTS=2200 (0x0898) + VTS=1125 (0x0465).
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::WIN_WIDTH_HI),
            bus.register(DEFAULT_ADDRESS, reg::WIN_WIDTH_LO),
        ]),
        1920
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::WIN_HEIGHT_HI),
            bus.register(DEFAULT_ADDRESS, reg::WIN_HEIGHT_LO),
        ]),
        1080
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::HTS_HI),
            bus.register(DEFAULT_ADDRESS, reg::HTS_LO),
        ]),
        2200
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::VTS_HI),
            bus.register(DEFAULT_ADDRESS, reg::VTS_LO),
        ]),
        1125
    );
    // Initial hflip=true -> 0x06, initial exposure = 1125 - 6 = 1119 lines = 2238 half-lines.
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x06);
    let exp_half = unpack_exposure_half_lines([
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
    ]);
    assert_eq!(exp_half, (1125 - EXPOSURE_MARGIN) * 2);

    // Stream on / off.
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);
    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);

    // Exposure clamping & half-line register encoding.
    assert_eq!(cam.set_exposure_lines(0), Ok(EXPOSURE_MIN));
    assert_eq!(cam.set_exposure_lines(5000), Ok(1125 - EXPOSURE_MARGIN));
    assert_eq!(cam.set_exposure_us(10_000), Ok(338));

    // VTS shrink automatically clamps active exposure if needed.
    assert_eq!(cam.set_exposure_lines(1119), Ok(1119));
    assert_eq!(cam.set_vts(100), Ok(Mode::Hd1080pRaw10.info().min_vts()));
    assert_eq!(cam.set_vts(u16::MAX), Ok(VTS_MAX));
    assert_eq!(cam.set_frame_rate_hz_x10(150), Ok(150));
    assert_eq!(cam.vts(), 2250);
    assert_eq!(cam.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));

    // Gain & atomic group hold.
    assert_eq!(cam.set_gain_q8(512), Ok(512));
    assert_eq!(
        cam.gain_regs(),
        GainRegs {
            ana_gain: 0x08,
            dig_gain: 0x00,
            dig_fine_gain: 0x80,
        }
    );
    let (exp, gain) = cam.set_exposure_and_gain_atomic(400, 1024).unwrap();
    assert_eq!((exp, gain), (400, 1024));
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0x30);

    // Flips & test pattern.
    cam.set_vflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x66);
    cam.set_hflip(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x60);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x08);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);

    // Bus error propagation and recovery.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(cam.stream_on(), Err(Status::IO));
    assert!(cam.stream_on().is_ok());
}

#[test]
fn generic_camera_control_trait_and_steady_state_allocate_nothing() {
    fn run_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        assert_eq!(cam.set_exposure_us(10_000).unwrap(), 338);
        assert_eq!(cam.set_gain_q8(512).unwrap(), 512);
        assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
        cam.set_hflip(true).unwrap();
        cam.set_vflip(false).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pRaw10, &mut delay).unwrap();

    // Warm up mock BTreeMap register slots once before counting.
    run_ae(&mut cam);
    bus.set_logging(false);

    let ((), count) = allocations(|| {
        let dyn_cam: &mut dyn CameraControl = &mut cam;
        run_ae(&mut { dyn_cam });
    });
    assert_eq!(count, 0, "steady-state SC2336 CameraControl loop allocated");
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pRaw10, &mut delay).unwrap();

    let period_us = cam.frame_period_us();
    assert_eq!(period_us, 33_333);
    let max_us = cam.max_exposure_us(1_000);
    assert!(max_us <= period_us - 1_000);

    // Oversized exposure clamps cleanly to budget and writes valid half-line registers.
    let applied_lines = cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();
    assert!(applied_lines <= cam.vts() - EXPOSURE_MARGIN);
    assert!(
        Mode::Hd1080pRaw10
            .info()
            .lines_to_exposure_us(applied_lines)
            <= period_us - 1_000
    );
    let written_half = unpack_exposure_half_lines([
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
    ]);
    assert_eq!(written_half, applied_lines * 2);

    // Guard >= frame period floors at EXPOSURE_MIN.
    assert_eq!(
        cam.set_budget_capped_exposure_us(10_000, period_us + 100),
        Ok(EXPOSURE_MIN)
    );

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "SC2336 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_sc2336::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

    fn clamp_ae<C: CameraControl + BudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let lines = cam
            .set_budget_capped_exposure_us(desired_us, guard_us)
            .unwrap();
        (frame_us, max_us, lines)
    }

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 80_000, 1_000);
    assert!(max_us <= frame_us - 1_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 80_000, 1_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_sc2336::{FrameRateVtsControl, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Hd720pRaw10.info().min_vts());
    assert_eq!(max_vts, VTS_MAX);

    let (vts_20, period_20) = dial_period(&mut cam, 50_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_20));
    assert!((49_800..=50_200).contains(&period_20));
    assert_eq!(cam.current_vts(), vts_20);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_hal::mock::MockOp;

    fn written_regs(bus: &MockI2c) -> Vec<u16> {
        let mut regs = Vec::new();
        for xfer in bus.transfers() {
            for op in xfer.ops {
                if let MockOp::Write(bytes) = op
                    && bytes.len() >= 3
                {
                    let base = u16::from_be_bytes([bytes[0], bytes[1]]);
                    for off in 0..(bytes.len() - 2) {
                        regs.push(base.wrapping_add(off as u16));
                    }
                }
            }
        }
        regs
    }

    let is_exp = |r: u16| matches!(r, reg::EXPOSURE_HI | reg::EXPOSURE_MID | reg::EXPOSURE_LO);
    let is_vts = |r: u16| matches!(r, reg::VTS_HI | reg::VTS_LO);

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(1_000);

    // 720p RAW10: min_vts = 765. Start lengthened at VTS = 1125 with full exposure.
    let lo_vts = Mode::Hd720pRaw10.info().min_vts();
    assert_eq!(lo_vts, 765);
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    cam.set_vts(1_125).unwrap();
    cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();

    // Multi-step shrink: 1125 -> 900 -> 765. Exposure must precede VTS.
    for target_vts in [900u16, lo_vts] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 100_000).unwrap();
        assert_eq!(tr.order, TransitionOrder::ExposureThenVts);
        assert_eq!(tr.applied_vts, target_vts);
        assert!(tr.exposure_native <= u32::from(target_vts - EXPOSURE_MARGIN));

        let regs = written_regs(&bus);
        let last_exp = regs
            .iter()
            .rposition(|&r| is_exp(r))
            .expect("shrink must write exposure");
        let first_vts = regs
            .iter()
            .position(|&r| is_vts(r))
            .expect("shrink must write VTS");
        assert!(
            last_exp < first_vts,
            "shrink to VTS {target_vts} wrote VTS before exposure: {regs:#x?}"
        );
    }

    // Unchanged VTS writes exposure only (no VTS write).
    bus.clear_log();
    let same = coord.transition_vts(&mut cam, lo_vts, 8_000).unwrap();
    assert_eq!(same.order, TransitionOrder::ExposureOnly);
    assert_eq!(same.applied_vts, lo_vts);
    let same_regs = written_regs(&bus);
    assert!(same_regs.iter().any(|&r| is_exp(r)));
    assert!(!same_regs.iter().any(|&r| is_vts(r)));

    // Lengthen 765 -> 900 -> 1125. VTS must precede exposure.
    for target_vts in [900u16, 1_125] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 100_000).unwrap();
        assert_eq!(tr.order, TransitionOrder::VtsThenExposure);
        assert_eq!(tr.applied_vts, target_vts);

        let regs = written_regs(&bus);
        let last_vts = regs
            .iter()
            .rposition(|&r| is_vts(r))
            .expect("lengthen must write VTS");
        let first_exp = regs
            .iter()
            .position(|&r| is_exp(r))
            .expect("lengthen must write exposure");
        assert!(
            last_vts < first_exp,
            "lengthen to VTS {target_vts} wrote exposure before VTS: {regs:#x?}"
        );
    }

    // Target period helper transitions cleanly to 40_000 us (900 lines).
    let by_period = coord
        .transition_target_period_us(&mut cam, 40_000, 100_000)
        .unwrap();
    assert_eq!(by_period.order, TransitionOrder::ExposureThenVts);
    assert_eq!(by_period.applied_vts, 900);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = coord.transition_vts(&mut cam, 1_125, 50_000).unwrap();
        let _ = coord.transition_vts(&mut cam, lo_vts, 50_000).unwrap();
        let _ = coord.transition_vts(&mut cam, lo_vts, 5_000).unwrap();
        let _ = coord
            .transition_target_period_us(&mut cam, 40_000, 50_000)
            .unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_sc2336::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(500, 1_000, 2);
    let rx_strict_vblank = MipiTimingValidator::new(500, 2_000, 2);
    let rx_slow = MipiTimingValidator::new(350, 1_000, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 1080p RAW10 @ 30 fps (VTS = 1125).
    cam.configure_mode(Mode::Hd1080pRaw10, &mut delay).unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 74_250_000);
    assert_eq!(m30.line_time_ns, 29_630);
    assert_eq!(m30.frame_period_us, 33_333);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 45);
    assert_eq!(m30.vblank_us, 1_333);
    assert_eq!(m30.mipi_lane_mbps, 372);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 1_333,
            required_vblank_us: 2_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 372,
            max_lane_mbps: 350,
        })
    );

    // Lengthen VTS to 1500: frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(1_500).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_500);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert!(m_long.frame_period_us > m30.frame_period_us);
    assert_eq!(m_long.vblank_lines, 420);
    assert!(m_long.vblank_us > m30.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m30.mipi_lane_mbps);

    // Shorten VTS back to 1125: metrics revert immediately and strict vblank rejects.
    cam.set_vts(1_125).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_125);
    assert_eq!(cam.timing_metrics(), Ok(m30));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // 720p RAW10 uses 37.125 MHz pixel clock and 186 Mbps per lane.
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let m720 = cam.validate_timing(&rx_slow).unwrap();
    assert_eq!(m720.pixel_clock_hz, 37_125_000);
    assert_eq!(m720.mipi_lane_mbps, 186);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_slow).unwrap();
        assert_eq!(p.vts, 750);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
