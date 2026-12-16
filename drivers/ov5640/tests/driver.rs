use lemnos_driver_ov5640::{
    AGAIN_MAX, AGAIN_MIN, CHIP_ID, CameraControl, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Interface,
    Mode, Ov5640, PixelFormat, RegVal, SensorConfig, Status, TestPattern, reg,
    unpack_exposure_lines,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_ov5640(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x56, 0x40])
}

#[test]
fn validates_address_and_probes_chip_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Ov5640::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov5640::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x12, 0x34]);
    let mut cam = Ov5640::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Hd720p, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::SYSTEM_CTRL0), 0);
}

#[test]
fn configure_modes_interfaces_formats_flips_and_test_pattern() {
    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::new(
        bus.clone(),
        SensorConfig::default()
            .with_interface_and_format(Interface::Dvp, PixelFormat::Jpeg)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    // 720p @ 60 FPS on DVP + JPEG
    cam.configure_mode(Mode::Hd720p, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.chip_id(), Ok(CHIP_ID));
    assert!(!cam.is_streaming());
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::IO_MIPI_CTRL00), 0x58);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAD_OUTPUT_EN01), 0xFF);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FORMAT_CONTROL00), 0x30);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ISP_FORMAT_MUX), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_TC_REG20), 0x47);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_TC_REG21), 0x07);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::SYSTEM_CTRL0),
        reg::SYS_STANDBY
    );

    // JPEG quality bounds
    assert_eq!(cam.set_jpeg_quality(3), Err(Status::INVALID_ARGUMENT));
    assert_eq!(cam.set_jpeg_quality(64), Err(Status::INVALID_ARGUMENT));
    cam.set_jpeg_quality(12).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::JPEG_QS), 12);

    // Switch formats: RGB565, RAW8, YUV422
    cam.set_pixel_format(PixelFormat::Rgb565).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FORMAT_CONTROL00), 0x61);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ISP_FORMAT_MUX), 0x01);
    cam.set_pixel_format(PixelFormat::Raw8).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FORMAT_CONTROL00), 0xF8);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ISP_FORMAT_MUX), 0x02);

    // VGA @ 60 FPS and 1080p @ 30 FPS
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
    assert_eq!(cam.vts(), 540);
    cam.configure_mode(Mode::Fhd1080p, &mut delay).unwrap();
    assert_eq!(cam.vts(), 1_120);

    // Shrinking VTS clamps exposure
    cam.set_vts(1_500).unwrap();
    cam.set_exposure_lines(1_400).unwrap();
    assert_eq!(cam.exposure_lines(), 1_400);
    cam.set_vts(1_120).unwrap();
    assert_eq!(cam.exposure_lines(), 1_120 - EXPOSURE_MARGIN);
    assert_eq!(
        unpack_exposure_lines([
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
        ]),
        1_120 - EXPOSURE_MARGIN
    );

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PRE_ISP_TEST_SET1), 0x80);

    let custom = [RegVal::new(0x4800, 0x24)];
    cam.init_with_table(&custom, Mode::Hd720p.info(), &mut delay)
        .unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x4800), 0x24);
}

#[test]
fn polymorphic_camera_control_and_error_recovery() {
    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1080p, &mut delay).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::IO_MIPI_CTRL00), 0x45);

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(300), Ok(300));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 1080p: 168 lines = 5000 us exact
        assert_eq!(ctrl.set_exposure_us(5_000), Ok(168));
        assert_eq!(ctrl.set_gain_q8(512), Ok(0x0020));
        assert_eq!(ctrl.set_gain_q8(0), Ok(AGAIN_MIN));
        assert_eq!(ctrl.set_gain_q8(u16::MAX), Ok(AGAIN_MAX));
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
fn steady_state_operations_allocate_nothing() {
    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720p, &mut delay).unwrap();
    // Warm up MockI2c's register BTreeMap before measuring steady-state allocations.
    CameraControl::stream_on(&mut cam).unwrap();
    CameraControl::set_exposure_us(&mut cam, 4_000).unwrap();
    CameraControl::set_gain_q8(&mut cam, 384).unwrap();
    CameraControl::set_frame_rate_hz_x10(&mut cam, 300).unwrap();
    cam.set_pixel_format(PixelFormat::Yuv422).unwrap();
    CameraControl::stream_off(&mut cam).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(CameraControl::stream_on(&mut cam).is_ok());
        assert!(CameraControl::set_exposure_us(&mut cam, 4_000).is_ok());
        assert!(CameraControl::set_gain_q8(&mut cam, 384).is_ok());
        assert!(CameraControl::set_frame_rate_hz_x10(&mut cam, 300).is_ok());
        assert!(cam.set_pixel_format(PixelFormat::Yuv422).is_ok());
        assert!(CameraControl::stream_off(&mut cam).is_ok());
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_ov5640::EXPOSURE_MIN;

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720p, &mut delay).unwrap();

    let period_us = cam.frame_period_us();
    assert!(period_us > 16_000);
    let max_us = cam.max_exposure_us(500);
    assert!(max_us <= period_us - 500);

    let applied = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    assert!(applied <= cam.vts() - EXPOSURE_MARGIN);
    assert!(Mode::Hd720p.info().lines_to_exposure_us(applied) <= period_us - 500);
    assert_eq!(
        unpack_exposure_lines([
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
        ]),
        applied
    );

    assert_eq!(
        cam.set_budget_capped_exposure_us(5_000, period_us + 100),
        Ok(EXPOSURE_MIN)
    );

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(30_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "OV5640 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov5640::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720p, &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 80_000, 500);
    assert!(max_us <= frame_us - 500);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 80_000, 500);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov5640::{FrameRateVtsControl, Status, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720p, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Hd720p.info().min_vts);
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
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov5640::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(700, 400, 2);
    let rx_strict_vblank = MipiTimingValidator::new(700, 1_500, 2);
    let rx_slow = MipiTimingValidator::new(500, 400, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 720p RGB565 2-lane MIPI @ 60 fps (HTS = 1892, VTS = 740, 84 MHz).
    cam.configure_mode(Mode::Hd720p, &mut delay).unwrap();
    let m60 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m60.pixel_clock_hz, 84_000_000);
    assert_eq!(m60.line_time_ns, 22_524);
    assert_eq!(m60.frame_period_us, 16_668);
    assert_eq!(m60.fps_x10, 600);
    assert_eq!(m60.vblank_lines, 20);
    assert_eq!(m60.vblank_us, 450);
    assert_eq!(m60.mipi_lane_mbps, 672);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 450,
            required_vblank_us: 1_500,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 672,
            max_lane_mbps: 500,
        })
    );

    // Lengthen VTS to 1000: frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(1_000).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_000);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert!(m_long.frame_period_us > m60.frame_period_us);
    assert_eq!(m_long.vblank_lines, 280);
    assert!(m_long.vblank_us > m60.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m60.mipi_lane_mbps);

    // Shorten VTS back to 740: metrics revert immediately and strict vblank rejects.
    cam.set_vts(740).unwrap();
    assert_eq!(cam.clock_profile().vts, 740);
    assert_eq!(cam.timing_metrics(), Ok(m60));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // Switching to RAW8 halves bpp (8) and lane rate (336 Mbps), passing 500 Mbps ceiling.
    cam.set_pixel_format(PixelFormat::Raw8).unwrap();
    let m_raw8 = cam.validate_timing(&rx_slow).unwrap();
    assert_eq!(m_raw8.mipi_lane_mbps, 336);

    // DVP-configured OV5640 reports 1 lane and VGA 61.44 MHz pixel clock.
    let dvp_bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut dvp_cam = Ov5640::new(
        dvp_bus,
        SensorConfig::default().with_interface_and_format(Interface::Dvp, PixelFormat::Raw8),
    )
    .unwrap();
    dvp_cam
        .configure_mode(Mode::Vga640x480, &mut delay)
        .unwrap();
    assert_eq!(dvp_cam.clock_profile().lanes, 1);
    assert_eq!(dvp_cam.timing_metrics().unwrap().pixel_clock_hz, 61_440_000);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_slow).unwrap();
        assert_eq!(p.vts, 740);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
