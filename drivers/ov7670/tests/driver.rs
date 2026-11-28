use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov7670::{
    CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Mode, Ov7670, PixelFormat, RegVal, SensorConfig,
    TestPattern, pack_exposure_lines, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn ov7670_bus(addr: u8, chip_id: u16) -> MockI2c {
    let [pid, ver] = chip_id.to_be_bytes();
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::PID), &[pid, ver])
}

#[test]
fn validates_config_and_probes_chip_id() {
    assert_eq!(
        Ov7670::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov7670::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov7670::new(
            MockI2c::new(),
            SensorConfig::new(DEFAULT_ADDRESS).with_clock(0, 0x01),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, 0x7721));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut ok = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, CHIP_ID));
    assert_eq!(ok.probe(), Ok(CHIP_ID));
}

#[test]
fn configure_modes_formats_auto_controls_flips_and_patterns() {
    let mut cam = Ov7670::new(
        ov7670_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_format(PixelFormat::Yuv422)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Qvga320x240, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.mode_info().width, 320);
    assert_eq!(cam.mode_info().height, 240);
    assert_eq!(cam.pixel_format(), PixelFormat::Yuv422);
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::COM7)),
        reg::COM7_FMT_QVGA
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::COM2)),
        reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::MVFP)),
        reg::MVFP_MIRROR | reg::MVFP_VFLIP
    );

    cam.set_pixel_format(PixelFormat::Rgb444).unwrap();
    assert_eq!(cam.pixel_format(), PixelFormat::Rgb444);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::RGB444)),
        reg::RGB444_ENABLE
    );

    cam.set_auto_controls(true, true, false).unwrap();
    assert_eq!(cam.auto_controls(), (true, true, false));
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::COM8)),
        reg::COM8_BASE | reg::COM8_AEC | reg::COM8_AGC
    );

    // Increase dummy lines, set long exposure, then shrink dummy lines and confirm re-clamp.
    assert_eq!(cam.set_frame_rate_hz_x10(150).unwrap(), 150);
    assert_eq!(cam.dummy_lines(), 510);
    assert_eq!(cam.set_exposure_lines(900).unwrap(), 900);
    let (aechh, aech, com1) = pack_exposure_lines(900);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::AECHH)),
        aechh
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::AECH)),
        aech
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::COM1)),
        com1
    );
    assert_eq!(cam.set_dummy_lines(0).unwrap(), 0);
    assert_eq!(cam.exposure_lines(), 510 - EXPOSURE_MARGIN);

    cam.set_test_pattern(TestPattern::FadeToGrayColorBars)
        .unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::FadeToGrayColorBars);
    assert_eq!(
        cam.bus()
            .register(DEFAULT_ADDRESS, u16::from(reg::SCALING_XSC)),
        reg::SCALING_XSC_BASE | reg::SCALING_TEST_BIT
    );
    assert_eq!(
        cam.bus()
            .register(DEFAULT_ADDRESS, u16::from(reg::SCALING_YSC)),
        reg::SCALING_YSC_BASE | reg::SCALING_TEST_BIT
    );
    cam.set_test_pattern(TestPattern::DspColorBars).unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::COM17)),
        reg::COM17_CBAR
    );

    let custom = [RegVal::new(reg::COM9, 0x38)];
    cam.init_with_table(&custom, Mode::Qqvga160x120.info(), &mut delay)
        .unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, u16::from(reg::COM9)),
        0x38
    );
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 100 lines @ 784 / 12 MHz = 6533 us
        assert_eq!(ctrl.set_exposure_us(6_533), Ok(100));
        assert_eq!(ctrl.set_gain_q8(512), Ok(512));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 6_533)?;
        cam.set_budget_capped_exposure_us(50_000, 2_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_024)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_dummy_lines_and_fps() {
    let mut cam = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();

    assert_eq!(cam.frame_period_us(), 33_320);
    let max_guarded = cam.max_exposure_us(2_000);
    assert!(max_guarded <= 31_320);

    let lines = cam.set_budget_capped_exposure_us(80_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines);
    assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);

    // Dropping to 15 fps doubles VTS (1020 lines) and frame period (66_640 us).
    assert_eq!(cam.set_frame_rate_hz_x10(150), Ok(150));
    assert_eq!(cam.frame_period_us(), 66_640);
    let lines_15 = cam.set_budget_capped_exposure_us(50_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines_15);
    let actual_15 = cam.mode_info().lines_to_exposure_us(lines_15);
    assert!(actual_15 <= 64_640);
    assert!((49_900..=50_100).contains(&actual_15));
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov7670::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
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
    use lemnos_driver_ov7670::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov7670::with_default_address(ov7670_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert!(min_vts < max_vts);

    let (vts_20, period_20) = dial_period(&mut cam, 50_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_20));
    assert!((49_800..=50_200).contains(&period_20));
    assert_eq!(cam.current_vts(), vts_20);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);
    assert_eq!(cam.vts_for_target_period_us(u32::MAX), max_vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}
