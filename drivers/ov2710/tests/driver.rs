use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov2710::{
    CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, GAIN_REG_MAX, Mode, OutputInterface, Ov2710,
    PixelFormat, RegVal, SensorConfig, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn ov2710_bus(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x27, 0x10])
}

fn read_u16_be(bus: &MockI2c, addr: u8, hi_reg: u16) -> u16 {
    u16::from_be_bytes([bus.register(addr, hi_reg), bus.register(addr, hi_reg + 1)])
}

fn read_exposure_lines(bus: &MockI2c, addr: u8) -> u16 {
    let raw = (u32::from(bus.register(addr, reg::EXPOSURE_HI) & 0x0F) << 16)
        | (u32::from(bus.register(addr, reg::EXPOSURE_MID)) << 8)
        | u32::from(bus.register(addr, reg::EXPOSURE_LO));
    (raw >> 4) as u16
}

#[test]
fn validates_address_and_probes_chip_id() {
    assert_eq!(
        Ov2710::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov2710::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let bad_bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x56, 0x40]);
    let mut bad = Ov2710::with_default_address(bad_bus);
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut ok = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    assert_eq!(ok.probe(), Ok(CHIP_ID));
}

#[test]
fn configure_modes_exposure_gain_grouped_flips_and_tpg() {
    let mut cam = Ov2710::new(
        ov2710_bus(DEFAULT_ADDRESS),
        SensorConfig::default()
            .with_output(OutputInterface::Mipi, PixelFormat::Raw8)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.interface(), OutputInterface::Mipi);
    assert_eq!(cam.format(), PixelFormat::Raw8);
    assert_eq!(cam.vts(), 521);
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_CTRL_00), 0x04);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT_CTRL), 0xF0);
    // HFLIP (0x40) | VFLIP (0x20) | VSUB (0x01) = 0x61
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_TC_REG18),
        0x61
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::ANA_ARRAY_01), 0x14);
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_DVP_HS_HI),
        640
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_DVP_VS_HI),
        480
    );

    // Increase VTS to 60 FPS, apply grouped exposure + 9-bit gain, then shrink VTS to verify re-clamp.
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.vts(), 1_042);
    let (exp, g) = cam.set_exposure_and_gain_grouped(900, 0x01F0).unwrap();
    assert_eq!((exp, g), (900, 0x01F0));
    assert_eq!(read_exposure_lines(cam.bus(), DEFAULT_ADDRESS), 900);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GAIN_HI), 0x01);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GAIN_LO), 0xF0);

    assert_eq!(cam.set_gain_reg(0xFFFF).unwrap(), GAIN_REG_MAX);
    cam.set_vts(521).unwrap();
    assert_eq!(cam.exposure_lines(), 521 - EXPOSURE_MARGIN);
    assert_eq!(
        read_exposure_lines(cam.bus(), DEFAULT_ADDRESS),
        521 - EXPOSURE_MARGIN
    );

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PRE_ISP_TEST), 0x80);

    let custom = [RegVal::new(0x3630, 0x2E)];
    cam.init_with_table(&custom, Mode::Hd1280x720Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x3630), 0x2E);
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::PAD_OUTPUT_ENABLE0),
        0x7F
    );

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 200 lines @ 2400 / 80 MHz = 6_000 us
        assert_eq!(ctrl.set_exposure_us(6_000), Ok(200));
        assert_eq!(ctrl.set_gain_q8(1_024), Ok(1_024));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert_eq!(cam.gain_reg(), 0x0030);

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    cam.set_exposure_and_gain_grouped(200, 0x0010).unwrap();
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 6_000)?;
        cam.set_budget_capped_exposure_us(50_000, 2_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_024)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        cam.set_exposure_and_gain_grouped(250, 0x0030)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_vts_and_fps() {
    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();

    assert_eq!(cam.frame_period_us(), 33_330);
    let max_guarded = cam.max_exposure_us(2_000);
    assert!(max_guarded <= 31_330);

    let lines = cam.set_budget_capped_exposure_us(80_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines);
    assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);

    assert_eq!(cam.set_frame_rate_hz_x10(150), Ok(150));
    assert_eq!(cam.frame_period_us(), 66_660);
    let lines_15 = cam.set_budget_capped_exposure_us(50_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines_15);
    let actual_15 = cam.mode_info().lines_to_exposure_us(lines_15);
    assert!(actual_15 <= 64_660);
    assert!((49_900..=50_100).contains(&actual_15));
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov2710::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 80_000, 2_000);
    assert!(max_us <= frame_us - 2_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 80_000, 2_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov2710::{FrameRateVtsControl, Status, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Fhd1920x1080Fps30.info().min_vts);
    assert_eq!(max_vts, VTS_MAX);

    let (vts_20, period_20) = dial_period(&mut cam, 50_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_20));
    assert!((49_800..=50_200).contains(&period_20));
    assert_eq!(cam.current_vts(), vts_20);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov2710::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = ov2710_bus(DEFAULT_ADDRESS);
    let mut cam = Ov2710::new(
        bus.clone(),
        SensorConfig::default().with_output(OutputInterface::Mipi, PixelFormat::Raw10),
    )
    .unwrap();
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(850, 900, 1);
    let rx_strict_vblank = MipiTimingValidator::new(850, 2_000, 1);
    let rx_slow = MipiTimingValidator::new(700, 900, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 1080p RAW10 1-lane @ 30 fps (HTS = 2400, VTS = 1111, 80 MHz).
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 80_000_000);
    assert_eq!(m30.line_time_ns, 30_000);
    assert_eq!(m30.frame_period_us, 33_330);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 31);
    assert_eq!(m30.vblank_us, 930);
    assert_eq!(m30.mipi_lane_mbps, 800);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 930,
            required_vblank_us: 2_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 800,
            max_lane_mbps: 700,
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

    // Shorten VTS back to 1111: metrics revert immediately and strict vblank rejects.
    cam.set_vts(1_111).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_111);
    assert_eq!(cam.timing_metrics(), Ok(m30));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // RAW8 config drops lane rate to 640 Mbps and passes the 700 Mbps validator.
    let bus_raw8 = ov2710_bus(DEFAULT_ADDRESS);
    let mut cam_raw8 = Ov2710::new(
        bus_raw8,
        SensorConfig::default().with_output(OutputInterface::Mipi, PixelFormat::Raw8),
    )
    .unwrap();
    cam_raw8
        .configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    let m_raw8 = cam_raw8.validate_timing(&rx_slow).unwrap();
    assert_eq!(m_raw8.mipi_lane_mbps, 640);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 1_111);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
