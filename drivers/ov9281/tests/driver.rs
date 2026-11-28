use lemnos_driver_ov9281::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, CameraControl, DEFAULT_ADDRESS,
    DEFAULT_STROBE_FRAME_SPAN, EXPOSURE_MARGIN, Mode, Ov9281, RawFormat, RegVal, SensorConfig,
    Status, StrobeConfig, TestPattern, TriggerMode, reg, unpack_exposure_lines,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_ov9281(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x92, 0x81])
}

#[test]
fn validates_address_and_probes_chip_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Ov9281::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov9281::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Ov9281::new(bus, SensorConfig::new(ALT_ADDRESS)).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x12, 0x34]);
    let mut cam = Ov9281::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Full1280x800, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::SOFTWARE_RESET), 0);
}

#[test]
fn configure_modes_grouped_updates_flips_and_test_pattern() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::new(bus.clone(), SensorConfig::default().with_flips(true, true)).unwrap();
    let mut delay = MockDelay::new();

    // 1280x800 @ 120.8 FPS
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.chip_id(), Ok(CHIP_ID));
    assert!(!cam.is_streaming());
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI),
            bus.register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI + 1),
        ]),
        1280
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::TIMING_Y_OUTPUT_SIZE_HI),
            bus.register(DEFAULT_ADDRESS, reg::TIMING_Y_OUTPUT_SIZE_HI + 1),
        ]),
        800
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1), 0x44);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2), 0x04);

    // 640x400 @ 218 FPS preserves binning bits (0x60 / 0x01) under flips
    cam.configure_mode(Mode::Binned640x400, &mut delay).unwrap();
    assert_eq!(cam.vts(), 504);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_X_INC), 0x31);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_Y_INC), 0x31);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1), 0x64);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2), 0x05);

    // Grouped exposure + gain update
    let (exp, gain) = cam.set_exposure_and_gain_grouped(400, 0x40).unwrap();
    assert_eq!((exp, gain), (400, 0x40));
    assert_eq!(
        unpack_exposure_lines([
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
        ]),
        400
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::AGAIN), 0x40);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0xA0);

    // Shrinking VTS back down clamps exposure to vts - EXPOSURE_MARGIN
    cam.set_vts(1000).unwrap();
    cam.set_exposure_lines(950).unwrap();
    assert_eq!(cam.exposure_lines(), 950);
    cam.set_vts(504).unwrap();
    assert_eq!(cam.exposure_lines(), 504 - EXPOSURE_MARGIN);

    // Test pattern + custom init table
    cam.set_test_pattern(TestPattern::Bars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Bars);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x80);

    let custom = [RegVal::new(0x4800, 0x24)];
    cam.init_with_table(&custom, Mode::Hd1280x720.info(), &mut delay)
        .unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x4800), 0x24);
}

#[test]
fn polymorphic_camera_control_and_error_recovery() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(600), Ok(600));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 100 lines = 910 us
        assert_eq!(ctrl.set_exposure_us(910), Ok(100));
        assert_eq!(ctrl.set_gain_q8(512), Ok(0x20));
        assert_eq!(ctrl.set_gain_q8(0), Ok(AGAIN_MIN as u16));
        assert_eq!(ctrl.set_gain_q8(u16::MAX), Ok(AGAIN_MAX as u16));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(cam.stream_on(), Err(Status::BUSY));
    assert!(cam.stream_on().is_ok());
}

#[test]
fn raw_format_strobe_fsin_trigger_and_readbacks() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Configure 1280x800 RAW8 directly
    cam.configure_mode_with_format(Mode::Full1280x800, RawFormat::Raw8, &mut delay)
        .unwrap();
    assert_eq!(cam.raw_format(), RawFormat::Raw8);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL_0D), 0x60);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ANA_CORE_62), 0x07);

    // Switch dynamically to RAW10
    cam.set_raw_format(RawFormat::Raw10).unwrap();
    assert_eq!(cam.raw_format(), RawFormat::Raw10);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL_0D), 0x50);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ANA_CORE_62), 0x05);

    // Enable hardware strobe while free-running -> SC_CTRL_06 keeps bit 2 (0x04) + sets bit 3 (0x08) = 0x0C
    let strobe = StrobeConfig::enabled(0x0001_2345);
    cam.set_strobe(strobe).unwrap();
    assert_eq!(cam.strobe_config(), strobe);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PWM_CTRL_20), 0xFF);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SC_CTRL_06), 0x0C);
    assert_eq!(cam.read_strobe_frame_span(), Ok(0x0001_2345));

    // Reject zero frames_per_trigger
    assert_eq!(
        cam.set_trigger_mode(TriggerMode::ExternalFsin {
            frames_per_trigger: 0,
            ext_vsync_sync: true,
        }),
        Err(Status::INVALID_ARGUMENT)
    );

    // Enter external FSIN trigger mode while strobe remains enabled -> SC_CTRL_06 = 0x08
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    let trig = TriggerMode::ExternalFsin {
        frames_per_trigger: 2,
        ext_vsync_sync: true,
    };
    cam.set_trigger_mode(trig).unwrap();
    assert_eq!(cam.trigger_mode(), trig);
    assert!(!cam.is_streaming());
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PSV_CTRL), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::LP_CTRL), 0x04);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FRAME_ON_NUM), 2);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::LP_SLEEP_HI), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::LP_SLEEP_LO), 0x7F);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_EXT_VSYNC), 0x30);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SC_CTRL_06), 0x08);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);

    // Disable strobe while in external trigger mode -> SC_CTRL_06 = 0x00
    cam.disable_strobe().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PWM_CTRL_20), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SC_CTRL_06), 0x00);
    assert_eq!(cam.read_strobe_frame_span(), Ok(DEFAULT_STROBE_FRAME_SPAN));

    // Return to free-running -> SC_CTRL_06 restored to 0x04
    cam.set_trigger_mode(TriggerMode::FreeRunning).unwrap();
    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRunning);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PSV_CTRL), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::LP_CTRL), 0x10);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_EXT_VSYNC), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SC_CTRL_06), 0x04);

    // Live register readbacks for VTS, exposure, gain, flips
    cam.set_vts(1_200).unwrap();
    cam.set_exposure_lines(100).unwrap();
    cam.set_gain_code(0x28).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(false).unwrap();

    assert_eq!(cam.read_vts(), Ok(1_200));
    assert_eq!(cam.read_exposure_lines(), Ok(100));
    assert_eq!(cam.read_exposure_us(), Ok(910));
    assert_eq!(cam.read_gain_code(), Ok(0x28));
    assert_eq!(cam.read_gain_q8(), Ok(0x280));
    assert_eq!(cam.read_flips(), Ok((true, false)));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned640x400, &mut delay).unwrap();
    // Warm up touched register keys in MockI2c before zero-alloc measurement.
    cam.set_strobe(StrobeConfig::enabled(0x20)).unwrap();
    cam.set_trigger_mode(TriggerMode::ExternalFsin {
        frames_per_trigger: 1,
        ext_vsync_sync: false,
    })
    .unwrap();
    cam.set_trigger_mode(TriggerMode::FreeRunning).unwrap();
    cam.set_exposure_and_gain_grouped(200, 0x24).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(CameraControl::stream_on(&mut cam).is_ok());
        assert!(CameraControl::set_exposure_us(&mut cam, 1_000).is_ok());
        assert!(CameraControl::set_gain_q8(&mut cam, 384).is_ok());
        assert!(CameraControl::set_frame_rate_hz_x10(&mut cam, 2_000).is_ok());
        assert!(cam.set_exposure_and_gain_grouped(200, 0x24).is_ok());
        assert!(cam.set_raw_format(RawFormat::Raw8).is_ok());
        assert!(cam.set_strobe(StrobeConfig::enabled(0x40)).is_ok());
        assert!(cam.read_exposure_us().is_ok());
        assert!(cam.read_gain_q8().is_ok());
        assert!(cam.read_flips().is_ok());
        assert!(cam.read_strobe_frame_span().is_ok());
        assert!(
            cam.set_trigger_mode(TriggerMode::ExternalFsin {
                frames_per_trigger: 1,
                ext_vsync_sync: true,
            })
            .is_ok()
        );
        assert!(cam.set_trigger_mode(TriggerMode::FreeRunning).is_ok());
        assert!(CameraControl::stream_off(&mut cam).is_ok());
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_protects_high_fps_global_shutter_modes() {
    use lemnos_driver_ov9281::EXPOSURE_MIN;

    let mut cam = Ov9281::with_default_address(mock_ov9281(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    for (mode, guard_us) in [
        (Mode::Full1280x800, 500u32),
        (Mode::Hd1280x720, 500),
        (Mode::Binned640x400, 400),
    ] {
        cam.configure_mode(mode, &mut delay).unwrap();
        let vts = cam.vts();
        let info = cam.mode_info();
        let frame_us = cam.frame_period_us();
        let max_us = cam.max_exposure_us(guard_us);
        assert!(max_us <= frame_us - guard_us);

        let capped = cam.set_budget_capped_exposure_us(50_000, guard_us).unwrap();
        assert_eq!(cam.vts(), vts);
        assert!(capped >= EXPOSURE_MIN);
        assert!(capped <= vts - EXPOSURE_MARGIN);
        assert!(info.lines_to_exposure_us(capped) <= frame_us - guard_us);

        let short = cam.set_budget_capped_exposure_us(1_000, guard_us).unwrap();
        assert_eq!(short, info.exposure_us_to_lines(1_000));
        assert!(short < capped);

        let floored = cam
            .set_budget_capped_exposure_us(5_000, frame_us + 2_000)
            .unwrap();
        assert_eq!(floored, EXPOSURE_MIN);
    }

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        cam.set_budget_capped_exposure_us(20_000, 500).unwrap();
        cam.set_budget_capped_exposure_us(1_000, 500).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov9281::BudgetCappedExposure;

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

    let mut cam = Ov9281::with_default_address(mock_ov9281(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned640x400, &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 40_000, 400);
    assert!(max_us <= frame_us - 400);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 40_000, 400);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov9281::{FrameRateVtsControl, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov9281::with_default_address(mock_ov9281(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Full1280x800.info().min_vts);
    assert_eq!(max_vts, VTS_MAX);

    let (vts_60, period_60) = dial_period(&mut cam, 16_667).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_60));
    assert!((16_600..=16_750).contains(&period_60));
    assert_eq!(cam.current_vts(), vts_60);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 10_000).unwrap();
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
    let is_vts = |r: u16| r == reg::TIMING_VTS_HI || r == reg::TIMING_VTS_HI + 1;

    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(500);

    // 1280x800: min_vts = 910. Start lengthened at VTS = 1600 with full exposure.
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();
    cam.set_vts(1_600).unwrap();
    cam.set_budget_capped_exposure_us(50_000, 500).unwrap();

    // Multi-step shrink: 1600 -> 1200 -> 910. Exposure must precede VTS.
    for target_vts in [1_200u16, 910] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 50_000).unwrap();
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

    // Unchanged VTS writes exposure only (zero VTS writes).
    bus.clear_log();
    let same = coord.transition_vts(&mut cam, 910, 2_000).unwrap();
    assert_eq!(same.order, TransitionOrder::ExposureOnly);
    assert_eq!(same.applied_vts, 910);
    let same_regs = written_regs(&bus);
    assert!(same_regs.iter().any(|&r| is_exp(r)));
    assert!(!same_regs.iter().any(|&r| is_vts(r)));

    // Lengthen 910 -> 1200 -> 1600. VTS must precede exposure.
    for target_vts in [1_200u16, 1_600] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 50_000).unwrap();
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

    // Target period helper shrinks cleanly to 10_000 us.
    let by_period = coord
        .transition_target_period_us(&mut cam, 10_000, 50_000)
        .unwrap();
    assert_eq!(by_period.order, TransitionOrder::ExposureThenVts);
    assert!(by_period.applied_vts < 1_600);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = coord.transition_vts(&mut cam, 1_600, 50_000).unwrap();
        let _ = coord.transition_vts(&mut cam, 910, 50_000).unwrap();
        let _ = coord.transition_vts(&mut cam, 910, 2_000).unwrap();
        let _ = coord
            .transition_target_period_us(&mut cam, 12_000, 50_000)
            .unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov9281::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(800, 1_000, 2);
    let rx_strict_vblank = MipiTimingValidator::new(800, 2_000, 2);
    let rx_slow = MipiTimingValidator::new(750, 1_000, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 1280x800 RAW10 @ 120.8 fps (VTS = 910).
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();
    let m120 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m120.pixel_clock_hz, 160_000_000);
    assert_eq!(m120.line_time_ns, 9_100);
    assert_eq!(m120.frame_period_us, 8_281);
    assert_eq!(m120.fps_x10, 1_208);
    assert_eq!(m120.vblank_lines, 110);
    assert_eq!(m120.vblank_us, 1_001);
    assert_eq!(m120.mipi_lane_mbps, 800);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 1_001,
            required_vblank_us: 2_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 800,
            max_lane_mbps: 750,
        })
    );

    // Lengthen VTS to 1820: frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(1_820).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_820);
    let m60 = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m60.frame_period_us, 16_562);
    assert!(m60.frame_period_us > m120.frame_period_us);
    assert_eq!(m60.vblank_lines, 1_020);
    assert_eq!(m60.vblank_us, 9_282);
    assert!(m60.vblank_us > m120.vblank_us);
    assert_eq!(m60.mipi_lane_mbps, m120.mipi_lane_mbps);

    // Shorten VTS back to 910: metrics revert immediately and strict vblank rejects.
    cam.set_vts(910).unwrap();
    assert_eq!(cam.clock_profile().vts, 910);
    assert_eq!(cam.timing_metrics(), Ok(m120));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // Switching to RAW8 drops lane rate to 640 Mbps and passes the 750 Mbps validator.
    cam.set_raw_format(RawFormat::Raw8).unwrap();
    let m_raw8 = cam.validate_timing(&rx_slow).unwrap();
    assert_eq!(m_raw8.mipi_lane_mbps, 640);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_slow).unwrap();
        assert_eq!(p.vts, 910);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
