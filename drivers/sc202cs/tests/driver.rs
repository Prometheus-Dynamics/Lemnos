use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_sc202cs::{
    ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, GainRegs, LaneConfig, Mode, PixelDepth,
    RegVal, Sc202cs, SensorConfig, TestPattern, gain_q8_to_regs, pack_exposure_lines, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn sc202_bus(addr: u8, chip_id: u16) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &chip_id.to_be_bytes())
}

fn read_u16_be(bus: &MockI2c, addr: u8, reg_hi: u16) -> u16 {
    u16::from_be_bytes([bus.register(addr, reg_hi), bus.register(addr, reg_hi + 1)])
}

#[test]
fn validates_address_and_probes_chip_id() {
    assert_eq!(
        Sc202cs::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Sc202cs::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut alt = Sc202cs::new(
        sc202_bus(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS),
    )
    .unwrap();
    assert_eq!(alt.address(), ALT_ADDRESS);
    assert_eq!(alt.probe().unwrap(), CHIP_ID);

    let mut bad = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, 0x0031));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_1600x1200_720p90_and_800x600_120fps_modes() {
    let mut cam = Sc202cs::new(
        sc202_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_lanes(LaneConfig::OneLane)
            .with_depth(PixelDepth::Raw8)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.lanes(), LaneConfig::OneLane);
    assert_eq!(cam.depth(), PixelDepth::Raw8);
    assert_eq!(cam.mode_info().width, 1_600);
    assert_eq!(cam.mode_info().height, 1_200);
    assert_eq!(cam.vts(), 1_250);
    assert_eq!(cam.exposure_lines(), 1_250 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_LANE_CTRL),
        0x12
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_DATA_TYPE),
        0x2A
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::WIN_WIDTH_HI),
        1_600
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::WIN_HEIGHT_HI),
        1_200
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x66);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_CTRL), 0x00);

    cam.configure_mode(Mode::Hd1280x720Fps90, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 1_280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.vts(), 800);

    cam.configure_mode(Mode::Binned800x600Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 800);
    assert_eq!(cam.mode_info().height, 600);
    assert_eq!(cam.vts(), 625);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_CTRL), 0x06);
}

#[test]
fn vts_exposure_gains_grouped_hold_and_test_patterns() {
    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_LANE_CTRL),
        0x32
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_DATA_TYPE),
        0x2B
    );

    // Lower FPS to 30 fps, extend exposure, then shrink VTS and verify exposure clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 2_500);
    assert_eq!(cam.set_exposure_lines(2_000).unwrap(), 2_000);

    assert_eq!(cam.set_vts(500).unwrap(), 1_250);
    assert_eq!(cam.exposure_lines(), 1_250 - EXPOSURE_MARGIN);

    // Atomic GROUP_HOLD update of exposure + analog/digital gains.
    let target_gains = gain_q8_to_regs(8_192);
    let (exp, applied_gains) = cam
        .set_exposure_and_gain_grouped(300, target_gains)
        .unwrap();
    assert_eq!(exp, 300);
    assert_eq!(applied_gains, target_gains);
    let packed = pack_exposure_lines(300);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
        packed[0]
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
        packed[1]
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
        packed[2]
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::ANA_COARSE_GAIN),
        target_gains.ana_coarse
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::ANA_FINE_GAIN),
        target_gains.ana_fine
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::DIG_COARSE_GAIN),
        target_gains.dig_coarse
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::DIG_FINE_GAIN),
        target_gains.dig_fine
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0x30);

    // Test patterns.
    cam.set_test_pattern(TestPattern::VerticalBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::VerticalBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x88);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x3632, 0x18), RegVal::new(0x363C, 0x05)];
    cam.init_with_table(&table, Mode::Binned800x600Fps120.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x363C), 0x05);
    assert_eq!(cam.vts(), 625);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(4_000).unwrap(), 300);
    assert_eq!(ctrl.set_gain_q8(512).unwrap(), 512);
    assert_eq!(ctrl.set_frame_rate_hz_x10(300).unwrap(), 300);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gain_grouped(400, GainRegs::UNITY)
        .unwrap();
    cam.set_vts(1_500).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(true).unwrap();
    cam.set_test_pattern(TestPattern::Bars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(4_000)?;
        cam.set_budget_capped_exposure_us(30_000, 1_500)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(300, gain_q8_to_regs(512))?;
        cam.set_frame_rate_hz_x10(500)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state SC202CS ops must allocate nothing");
}

#[test]
fn budget_capped_exposure_tracks_vts_and_fps() {
    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();

    assert_eq!(cam.frame_period_us(), 16_667);
    let max_guarded = cam.max_exposure_us(1_500);
    assert!(max_guarded <= 15_167);

    let lines = cam.set_budget_capped_exposure_us(40_000, 1_500).unwrap();
    assert_eq!(cam.exposure_lines(), lines);
    assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);

    assert_eq!(cam.set_frame_rate_hz_x10(300), Ok(300));
    assert_eq!(cam.frame_period_us(), 33_333);
    let lines_30 = cam.set_budget_capped_exposure_us(25_000, 1_500).unwrap();
    assert_eq!(cam.exposure_lines(), lines_30);
    let actual_30 = cam.mode_info().lines_to_exposure_us(lines_30);
    assert!(actual_30 <= 31_833);
    assert!((24_900..=25_100).contains(&actual_30));
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_sc202cs::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 50_000, 1_500);
    assert!(max_us <= frame_us - 1_500);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 50_000, 1_500);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_sc202cs::{FrameRateVtsControl, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Full1600x1200Fps60.info().min_vts);
    assert_eq!(max_vts, VTS_MAX);

    let (vts_30, period_30) = dial_period(&mut cam, 33_333).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_30));
    assert!((33_250..=33_450).contains(&period_30));
    assert_eq!(cam.current_vts(), vts_30);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 20_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_sc202cs::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let mut cam = Sc202cs::with_default_address(sc202_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(800, 600, 2);
    let rx_strict_vblank = MipiTimingValidator::new(800, 1_000, 2);
    let rx_slow = MipiTimingValidator::new(700, 600, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 1600x1200 2-lane RAW10 @ 60 fps (VTS = 1250).
    cam.configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();
    let m60 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m60.pixel_clock_hz, 144_000_000);
    assert_eq!(m60.line_time_ns, 13_333);
    assert_eq!(m60.frame_period_us, 16_667);
    assert_eq!(m60.fps_x10, 600);
    assert_eq!(m60.vblank_lines, 50);
    assert_eq!(m60.vblank_us, 667);
    assert_eq!(m60.mipi_lane_mbps, 720);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 667,
            required_vblank_us: 1_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 720,
            max_lane_mbps: 700,
        })
    );

    // Lengthen VTS to 2500 (30 fps): frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(2_500).unwrap();
    assert_eq!(cam.clock_profile().vts, 2_500);
    let m30 = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m30.frame_period_us, 33_333);
    assert!(m30.frame_period_us > m60.frame_period_us);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 1_300);
    assert_eq!(m30.vblank_us, 17_333);
    assert!(m30.vblank_us > m60.vblank_us);
    assert_eq!(m30.mipi_lane_mbps, m60.mipi_lane_mbps);

    // Shorten VTS back to 1250: metrics revert immediately and strict vblank rejects.
    cam.set_vts(1_250).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_250);
    assert_eq!(cam.timing_metrics(), Ok(m60));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // 1-lane RAW8 configuration reflects configured lanes and bpp.
    let mut one_lane = Sc202cs::new(
        sc202_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_lanes(LaneConfig::OneLane)
            .with_depth(PixelDepth::Raw8),
    )
    .unwrap();
    one_lane
        .configure_mode(Mode::Full1600x1200Fps60, &mut delay)
        .unwrap();
    assert_eq!(one_lane.clock_profile().lanes, 1);
    assert_eq!(one_lane.clock_profile().bpp, 8);
    assert_eq!(one_lane.timing_metrics().unwrap().mipi_lane_mbps, 1_152);

    cam.bus_mut().set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 1_250);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
