use lemnos_core::Status;
use lemnos_driver_ov4688::chip::{
    ANALOGUE_GAIN, BAYER, CHIP_ID, CHIP_ID_EXPECTED, DEFAULT_ADDRESS, DIGITAL_GAIN, EXPOSURE,
    FORMAT1, FORMAT2, FRAME_LENGTH, GROUP_ACCESS, GROUP_LAUNCH, LINE_LENGTH, MODE_SELECT, MODES,
    OTP_PROGRAM, Ov4688I2c, SOFT_RESET, SOFT_RESET_CMD, STANDBY, STREAMING, TEST_PATTERN,
    gain_q8_to_logical, map_analogue_gain,
};
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ov4688() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, CHIP_ID, &CHIP_ID_EXPECTED.to_be_bytes())
}

#[test]
fn standalone_mcu_probe_rejects_wrong_id_and_accepts_0x4688() {
    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, CHIP_ID, &[0x92, 0x81]);
    let mut bad = Ov4688I2c::new(wrong, DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
    assert_eq!(bad.configure_mode(0), Err(Status::NO_DEVICE));

    assert_eq!(
        Ov4688I2c::new(mock_ov4688(), 0x07, true).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov4688I2c::new(mock_ov4688(), 0x78, true).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut good = Ov4688I2c::new(mock_ov4688(), DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(good.probe(), Ok(0x4688));
    assert_eq!(BAYER, lemnos_contract_camera_sensor::BayerOrder::Bggr);
}

#[test]
fn standalone_mcu_modes_ae_fps_gains_flips_patterns_and_otp_guard() {
    let bus = mock_ov4688();
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    // OTP_PROGRAM (0x3d80) is always refused with INVALID_ARGUMENT.
    assert_eq!(
        cam.write_reg(OTP_PROGRAM, 0x01),
        Err(Status::INVALID_ARGUMENT)
    );

    // Software reset puts sensor in standby and writes 0x0103 = 0x01.
    cam.soft_reset().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SOFT_RESET), SOFT_RESET_CMD);

    // Mode 0: 2688x1520 RAW10 @ 30.0 fps (HTS reg = 2574 = 0x0a0e).
    let mode0 = cam.configure_mode(0).unwrap();
    assert_eq!((mode0.width, mode0.height), (2688, 1520));
    assert_eq!(mode0.max_fps_x10(), 300);
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(bus.value(DEFAULT_ADDRESS, LINE_LENGTH, 2), 2574);
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT1), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT2), 0x06); // unflipped HFLIP = 0x06

    // Mode 1: 2688x1520 RAW10 @ 90.0 fps (HTS reg = 858 = 0x035a).
    let mode1 = cam.configure_mode(1).unwrap();
    assert_eq!(mode1.max_fps_x10(), 900);
    assert_eq!(bus.value(DEFAULT_ADDRESS, LINE_LENGTH, 2), 858);

    // Pure-integer FPS tuning to 60.0 fps and 30.0 fps in Mode 1.
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.frame_rate_hz_x10(), Some(600));
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);

    // Pure-integer exposure round-trip (5000 us = 5 ms), Q8.8 analogue gain, and digital gain.
    let raw = cam.set_exposure_us(5_000).unwrap();
    let us_back = mode1.raw_to_exposure_us(raw);
    assert!((4_990..=5_010).contains(&us_back));
    assert_eq!(gain_q8_to_logical(256), 128);
    assert_eq!(gain_q8_to_logical(512), 256);
    assert_eq!(cam.set_gain_q8(512).unwrap(), map_analogue_gain(256));
    assert_eq!(bus.value(DEFAULT_ADDRESS, ANALOGUE_GAIN, 2), 380);
    assert_eq!(cam.set_digital_gain(0x1000).unwrap(), 0x1000);
    assert_eq!(bus.value(DEFAULT_ADDRESS, DIGITAL_GAIN, 2), 0x1000);
    assert_eq!(cam.set_digital_gain(0).unwrap(), 1);
    assert_eq!(cam.set_digital_gain(u16::MAX).unwrap(), 0x7fff);

    // Atomic Group 0 hold + launch updates exposure + analogue gain together.
    let (exp, phys_gain) = cam.set_exposure_gain_atomic(raw, 512).unwrap();
    assert_eq!((exp, phys_gain), (raw, map_analogue_gain(512)));
    assert_eq!(bus.register(DEFAULT_ADDRESS, GROUP_ACCESS), GROUP_LAUNCH);
    assert_eq!(bus.value(DEFAULT_ADDRESS, EXPOSURE, 3), exp);
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, ANALOGUE_GAIN, 2),
        u32::from(phys_gain)
    );

    // Inverted HFLIP polarity.
    cam.set_hflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT1), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT2), 0x00);
    cam.set_vflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT1), 0x06);
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT2), 0x00);
    cam.set_hflip(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT1), 0x06);
    assert_eq!(bus.register(DEFAULT_ADDRESS, FORMAT2), 0x06);

    // Shortening frame pulls exposure down before writing FRAME_LENGTH.
    let _ = cam.set_frame_length(mode1.frame_length_min()).unwrap();
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, FRAME_LENGTH, 2),
        mode1.frame_length_min()
    );

    // Test patterns and streaming toggle.
    cam.set_test_pattern(1).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, TEST_PATTERN), 0x80);
    cam.set_test_pattern(4).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, TEST_PATTERN), 0x83);
    assert_eq!(cam.set_test_pattern(5), Err(Status::INVALID_ARGUMENT));
    cam.stream_on().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STREAMING);
    cam.stream_off().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(MODES.len(), 2);
}

#[test]
fn standalone_mcu_steady_state_controls_allocate_nothing() {
    let bus = mock_ov4688();
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap();
    cam.set_exposure_gain_atomic(3200, 256).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        cam.set_exposure_us(2_000).unwrap();
        cam.set_gain_q8(512).unwrap();
        cam.set_digital_gain(0x0c00).unwrap();
        cam.set_exposure_gain_atomic(4096, 512).unwrap();
        cam.set_frame_rate_hz_x10(600).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn standalone_mcu_async_core_works_and_allocates_nothing() {
    use lemnos_hal::mock::block_on;

    let bus = mock_ov4688().with_pending_polls(1);
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), 0x4688);
        assert_eq!(
            cam.write_reg_async(OTP_PROGRAM, 0x01).await,
            Err(Status::INVALID_ARGUMENT)
        );
        cam.soft_reset_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, SOFT_RESET), SOFT_RESET_CMD);
        cam.configure_mode_async(1).await.unwrap();
        let _ = cam.set_frame_rate_hz_x10_async(600).await.unwrap();
        let raw = cam.set_exposure_us_async(3_000).await.unwrap();
        assert_eq!(
            cam.set_gain_q8_async(512).await.unwrap(),
            map_analogue_gain(256)
        );
        assert_eq!(cam.set_digital_gain_async(0x1000).await.unwrap(), 0x1000);
        let _ = cam.set_exposure_gain_atomic_async(raw, 512).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = cam.set_exposure_gain_atomic_async(2048, 256).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_camera_control_trait_drives_ov4688_without_alloc() {
    use lemnos_driver_ov4688::CameraControl;

    fn run_generic_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        let fps = cam.set_frame_rate_hz_x10(600).unwrap();
        assert!((fps as i32 - 600).abs() <= 5);
        assert!(cam.set_exposure_us(2_000).unwrap() > 0);
        assert_eq!(cam.set_gain_q8(512).unwrap(), map_analogue_gain(256));
        cam.set_hflip(true).unwrap();
        cam.set_vflip(true).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_ov4688();
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap();
    run_generic_ae(&mut cam);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| run_generic_ae(&mut cam));
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_camera_control_trait_drives_ov4688() {
    use lemnos_driver_ov4688::AsyncCameraControl;
    use lemnos_hal::mock::block_on;

    async fn run_generic_async_ae<C: AsyncCameraControl>(cam: &mut C) {
        cam.stream_on_async().await.unwrap();
        let fps = cam.set_frame_rate_hz_x10_async(600).await.unwrap();
        assert!((fps as i32 - 600).abs() <= 5);
        assert!(cam.set_exposure_us_async(2_000).await.unwrap() > 0);
        assert_eq!(
            cam.set_gain_q8_async(512).await.unwrap(),
            map_analogue_gain(256)
        );
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(false).await.unwrap();
        cam.stream_off_async().await.unwrap();
    }

    let bus = mock_ov4688().with_pending_polls(1);
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    block_on(async {
        cam.configure_mode_async(1).await.unwrap();
        run_generic_async_ae(&mut cam).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| block_on(run_generic_async_ae(&mut cam)));
    assert_eq!(allocs, 0);
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov4688::chip::{EXPOSURE_MIN, exposure_max};
    use lemnos_driver_ov4688::{BudgetCappedExposure, CameraControl};

    fn clamp_ae<C: CameraControl + BudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let raw = cam
            .set_budget_capped_exposure_us(desired_us, guard_us)
            .unwrap();
        (frame_us, max_us, raw)
    }

    let bus = mock_ov4688();
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(BudgetCappedExposure::frame_period_us(&cam), None);
    assert_eq!(BudgetCappedExposure::max_exposure_us(&cam, 500), None);
    assert_eq!(
        BudgetCappedExposure::set_budget_capped_exposure_us(&mut cam, 5_000, 500),
        Err(Status::FAILED_PRECONDITION)
    );

    let mode = cam.configure_mode(0).unwrap();
    let min_vts = mode.frame_length_min();
    cam.set_frame_length(min_vts).unwrap();

    let (frame_us, max_us, raw) = clamp_ae(&mut cam, 50_000, 500);
    assert_eq!(frame_us, 33_333);
    assert!(max_us <= frame_us - 500);
    assert!(raw <= exposure_max(min_vts));
    assert!(mode.raw_to_exposure_us(raw) <= frame_us - 500);
    assert_eq!(
        cam.set_budget_capped_exposure_us(5_000, frame_us + 200),
        Ok(EXPOSURE_MIN)
    );

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 50_000, 500);
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov4688::chip::exposure_max;
    use lemnos_driver_ov4688::{AsyncBudgetCappedExposure, AsyncCameraControl};
    use lemnos_hal::mock::block_on;

    async fn clamp_ae_async<C: AsyncCameraControl + AsyncBudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let raw = cam
            .set_budget_capped_exposure_us_async(desired_us, guard_us)
            .await
            .unwrap();
        (frame_us, max_us, raw)
    }

    let bus = mock_ov4688().with_pending_polls(1);
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();

    block_on(async {
        let mode = cam.configure_mode_async(1).await.unwrap();
        let min_vts = mode.frame_length_min();
        cam.set_frame_length_async(min_vts).await.unwrap();

        let (frame_us, max_us, raw) = clamp_ae_async(&mut cam, 50_000, 400).await;
        assert_eq!(frame_us, 11_111);
        assert!(max_us <= frame_us - 400);
        assert!(raw <= exposure_max(min_vts));
        assert!(mode.raw_to_exposure_us(raw) <= frame_us - 400);
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 50_000, 400).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov4688::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov4688();
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(cam.vts_limits(), (0, 0));
    assert_eq!(cam.current_vts(), 0);
    assert_eq!(
        FrameRateVtsControl::set_vts(&mut cam, 2_000),
        Err(Status::FAILED_PRECONDITION)
    );

    let mode = cam.configure_mode(1).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, mode.frame_length_min() as u16);
    assert_eq!(max_vts, 0x7fff);

    let (vts_60, period_60) = dial_period(&mut cam, 16_667).unwrap();
    assert_eq!(vts_60, 2331);
    assert!((16_650..=16_680).contains(&period_60));
    assert_eq!(cam.current_vts(), vts_60);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 20_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov4688::AsyncFrameRateVtsControl;
    use lemnos_hal::mock::block_on;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov4688().with_pending_polls(1);
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();
    block_on(async {
        let _ = cam.configure_mode_async(1).await.unwrap();
        let (vts_60, period_60) = dial_period_async(&mut cam, 16_667).await.unwrap();
        assert_eq!(cam.current_vts(), vts_60);
        assert!((16_650..=16_680).contains(&period_60));
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 20_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov4688::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let bus = mock_ov4688();
    let mut cam = Ov4688I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    let rx_ok = MipiTimingValidator::new(1_200, 700, 4);
    let rx_strict_vblank = MipiTimingValidator::new(1_200, 2_000, 4);
    let rx_two_lanes = MipiTimingValidator::new(1_200, 200, 2);

    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    let mode0 = cam.configure_mode(0).unwrap();
    let min_vts = mode0.frame_length_min() as u16;
    assert_eq!(min_vts, 1554);

    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 480_000_000);
    assert_eq!(m30.line_time_ns, 21_450);
    assert_eq!(m30.frame_period_us, 33_333);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 34);
    assert_eq!(m30.vblank_us, 729);
    assert_eq!(m30.mipi_lane_mbps, 1_200);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 729,
            required_vblank_us: 2_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_two_lanes),
        Err(MipiTimingError::TooManyLanes {
            requested_lanes: 4,
            max_lanes: 2,
        })
    );

    cam.set_vts(2_000).unwrap();
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.vblank_lines, 480);
    assert_eq!(m_long.vblank_us, 10_296);

    cam.configure_mode(1).unwrap();
    let m90 = cam.timing_metrics().unwrap();
    assert_eq!(m90.line_time_ns, 7_150);
    assert_eq!(m90.frame_period_us, 11_111);
    assert_eq!(m90.fps_x10, 900);
    assert_eq!(m90.vblank_us, 243);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        assert_eq!(p.vts, 1554);
        assert_eq!(m.fps_x10, 900);
    });
    assert_eq!(allocs, 0);
}
