use lemnos_core::Status;
use lemnos_driver_ov9782::chip::{
    ANALOGUE_GAIN, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE, FRAME_LENGTH, GROUP_ACCESS, GROUP_LAUNCH,
    MODE_SELECT, MODES, OTP_PROGRAM, Ov9782I2c, SOFT_RESET, SOFT_RESET_CMD, STANDBY, STREAMING,
    gain_q8_to_code,
};
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ov9782() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, CHIP_ID, &[0x97, 0x82])
}

#[test]
fn standalone_mcu_120fps_mode_ae_fps_and_otp_guard() {
    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    // OTP_PROGRAM is always refused.
    assert_eq!(cam.write_reg(OTP_PROGRAM, 0x01), Err(Status::NOT_PERMITTED));

    // Software reset puts sensor in standby and writes 0x0103 = 0x01.
    cam.soft_reset().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SOFT_RESET), SOFT_RESET_CMD);

    // Mode 0: 1280x800 RAW10, 120.6 fps max.
    let mode = cam.configure_mode(0).unwrap();
    assert_eq!((mode.window.width, mode.window.height), (1280, 800));
    assert_eq!(mode.max_fps_x10(true), 1206); // 120.6 fps
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);

    // Pure-integer FPS tuning to 120.0 fps and 60.0 fps.
    let achieved_120 = cam.set_frame_rate_hz_x10(1200).unwrap();
    assert!((1198..=1202).contains(&achieved_120));
    let achieved_60 = cam.set_frame_rate_hz_x10(600).unwrap();
    assert_eq!(achieved_60, 600);
    assert_eq!(cam.frame_rate_hz_x10(), Some(600));

    // Pure-integer exposure round-trip (5000 us = 5 ms) and Q8.8 gain.
    let raw = cam.set_exposure_us(5_000).unwrap();
    let us_back = mode.raw_to_exposure_us(raw, true);
    assert!((4_990..=5_010).contains(&us_back));
    assert_eq!(gain_q8_to_code(256), 0x10);
    assert_eq!(gain_q8_to_code(512), 0x20);
    assert_eq!(cam.set_gain_q8(384).unwrap(), 0x18);
    assert_eq!(bus.register(DEFAULT_ADDRESS, ANALOGUE_GAIN), 0x18);

    // Atomic Group 0 hold + launch updates exposure + gain together.
    let (exp, gain) = cam.set_exposure_gain_atomic(raw, 0x24).unwrap();
    assert_eq!((exp, gain), (raw, 0x24));
    assert_eq!(bus.register(DEFAULT_ADDRESS, GROUP_ACCESS), GROUP_LAUNCH);
    assert_eq!(bus.value(DEFAULT_ADDRESS, EXPOSURE, 3), exp);

    // Shortening frame pulls exposure down before writing FRAME_LENGTH.
    let _ = cam.set_frame_length(mode.frame_length_min()).unwrap();
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, FRAME_LENGTH, 2),
        mode.frame_length_min()
    );

    cam.stream_on().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STREAMING);
    cam.stream_off().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(MODES.len(), 6);
}

#[test]
fn standalone_mcu_steady_state_controls_allocate_nothing() {
    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap(); // 1280x800 RAW8
    cam.set_exposure_gain_atomic(3200, 0x20).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        cam.set_exposure_us(2_000).unwrap();
        cam.set_gain_q8(512).unwrap();
        cam.set_exposure_gain_atomic(4096, 0x30).unwrap();
        cam.set_frame_rate_hz_x10(1200).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn standalone_mcu_async_core_works_and_allocates_nothing() {
    use lemnos_hal::mock::block_on;

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), 0x9782);
        cam.soft_reset_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, SOFT_RESET), SOFT_RESET_CMD);
        cam.configure_mode_async(1).await.unwrap();
        let _ = cam.set_frame_rate_hz_x10_async(1200).await.unwrap();
        let raw = cam.set_exposure_us_async(3_000).await.unwrap();
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 0x20);
        let _ = cam.set_exposure_gain_atomic_async(raw, 0x28).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_exposure_gain_atomic_async(2048, 0x20)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_camera_control_trait_drives_ov9782_without_alloc() {
    use lemnos_driver_ov9782::CameraControl;

    fn run_generic_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        let fps = cam.set_frame_rate_hz_x10(1000).unwrap();
        assert!((fps as i32 - 1000).abs() <= 5);
        assert!(cam.set_exposure_us(2_000).unwrap() > 0);
        assert_eq!(cam.set_gain_q8(512).unwrap(), 0x20);
        cam.set_hflip(true).unwrap();
        cam.set_vflip(true).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap();
    run_generic_ae(&mut cam);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| run_generic_ae(&mut cam));
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_camera_control_trait_drives_ov9782() {
    use lemnos_driver_ov9782::AsyncCameraControl;
    use lemnos_hal::mock::block_on;

    async fn run_generic_async_ae<C: AsyncCameraControl>(cam: &mut C) {
        cam.stream_on_async().await.unwrap();
        let fps = cam.set_frame_rate_hz_x10_async(1000).await.unwrap();
        assert!((fps as i32 - 1000).abs() <= 5);
        assert!(cam.set_exposure_us_async(2_000).await.unwrap() > 0);
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 0x20);
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(false).await.unwrap();
        cam.stream_off_async().await.unwrap();
    }

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    block_on(async {
        cam.configure_mode_async(1).await.unwrap();
        run_generic_async_ae(&mut cam).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| block_on(run_generic_async_ae(&mut cam)));
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_ov9782::chip::{EXPOSURE_MIN, exposure_max};

    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    // Before configure_mode, timing getters return None and setter returns FAILED_PRECONDITION.
    assert_eq!(cam.frame_period_us(), None);
    assert_eq!(cam.max_exposure_us(500), None);
    assert_eq!(
        cam.set_budget_capped_exposure_us(5_000, 500),
        Err(Status::FAILED_PRECONDITION)
    );

    // Mode 0: 1280x800 RAW10, continuous clock, 120.6 fps at frame_length_min (910 lines).
    let mode = cam.configure_mode(0).unwrap();
    let min_vts = mode.frame_length_min();
    cam.set_frame_length(min_vts).unwrap();

    let period_us = cam.frame_period_us().unwrap();
    assert_eq!(period_us, 8_290);
    let max_us = cam.max_exposure_us(500).unwrap();
    assert!(max_us <= period_us - 500);
    assert!(max_us >= period_us - 520);

    // Oversized desired_us caps cleanly to budget and writes the exact 20-bit raw register.
    let raw = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    assert!(raw <= exposure_max(min_vts));
    assert!(mode.raw_to_exposure_us(raw, true) <= period_us - 500);
    assert_eq!(bus.value(DEFAULT_ADDRESS, EXPOSURE, 3), raw);

    // Small desired exposure within budget passes through unchanged.
    let small_raw = cam.set_budget_capped_exposure_us(2_000, 500).unwrap();
    assert_eq!(small_raw, mode.exposure_us_to_raw(2_000, true));

    // Guard >= frame period floors cleanly at EXPOSURE_MIN.
    assert_eq!(
        cam.set_budget_capped_exposure_us(5_000, period_us + 200),
        Ok(EXPOSURE_MIN)
    );

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(20_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "OV9782 set_budget_capped_exposure_us allocated");
}

#[cfg(feature = "async")]
#[test]
fn async_budget_capped_exposure_enforces_headroom_and_allocates_nothing() {
    use lemnos_driver_ov9782::chip::{EXPOSURE_MIN, exposure_max};
    use lemnos_hal::mock::block_on;

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();

    block_on(async {
        assert_eq!(
            cam.set_budget_capped_exposure_us_async(5_000, 500).await,
            Err(Status::FAILED_PRECONDITION)
        );
        // Mode 4: 640x400 RAW10, gated clock.
        let mode = cam.configure_mode_async(4).await.unwrap();
        let min_vts = mode.frame_length_min();
        cam.set_frame_length_async(min_vts).await.unwrap();

        let period_us = cam.frame_period_us().unwrap();
        assert!(period_us > 3_500);
        let max_us = cam.max_exposure_us(400).unwrap();
        assert!(max_us <= period_us - 400);

        let raw = cam
            .set_budget_capped_exposure_us_async(50_000, 400)
            .await
            .unwrap();
        assert!(raw <= exposure_max(min_vts));
        assert!(mode.raw_to_exposure_us(raw, false) <= period_us - 400);

        assert_eq!(
            cam.set_budget_capped_exposure_us_async(2_000, period_us + 100)
                .await,
            Ok(EXPOSURE_MIN)
        );
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_budget_capped_exposure_us_async(20_000, 400)
                .await
                .unwrap();
        });
    });
    assert_eq!(
        allocs, 0,
        "async OV9782 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov9782::chip::exposure_max;
    use lemnos_driver_ov9782::{BudgetCappedExposure, CameraControl};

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

    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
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
    assert!(max_us <= frame_us - 500);
    assert!(raw <= exposure_max(min_vts));
    assert!(mode.raw_to_exposure_us(raw, true) <= frame_us - 500);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 50_000, 500);
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov9782::chip::exposure_max;
    use lemnos_driver_ov9782::{AsyncBudgetCappedExposure, AsyncCameraControl};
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

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();

    block_on(async {
        let mode = cam.configure_mode_async(4).await.unwrap();
        let min_vts = mode.frame_length_min();
        cam.set_frame_length_async(min_vts).await.unwrap();

        let (frame_us, max_us, raw) = clamp_ae_async(&mut cam, 50_000, 400).await;
        assert!(max_us <= frame_us - 400);
        assert!(raw <= exposure_max(min_vts));
        assert!(mode.raw_to_exposure_us(raw, false) <= frame_us - 400);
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
    use lemnos_driver_ov9782::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(cam.vts_limits(), (0, 0));
    assert_eq!(cam.current_vts(), 0);
    assert_eq!(
        FrameRateVtsControl::set_vts(&mut cam, 1_000),
        Err(Status::FAILED_PRECONDITION)
    );

    let mode = cam.configure_mode(0).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, mode.frame_length_min() as u16);
    assert!(max_vts > min_vts);

    let (vts_60, period_60) = dial_period(&mut cam, 16_667).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_60));
    assert!((16_600..=16_750).contains(&period_60));
    assert_eq!(cam.current_vts(), vts_60);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 10_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov9782::AsyncFrameRateVtsControl;
    use lemnos_hal::mock::block_on;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();
    block_on(async {
        let _ = cam.configure_mode_async(4).await.unwrap();
        let (vts_100, period_100) = dial_period_async(&mut cam, 10_000).await.unwrap();
        assert_eq!(cam.current_vts(), vts_100);
        assert!((9_900..=10_100).contains(&period_100));
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 8_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov9782::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    let rx_ok = MipiTimingValidator::new(800, 1_000, 2);
    let rx_strict_vblank = MipiTimingValidator::new(800, 2_000, 2);
    let rx_slow = MipiTimingValidator::new(780, 1_000, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // Mode 0: 1280x800 RAW10, continuous clock (HTS = 1456, 160 MHz pixel clock).
    let mode0 = cam.configure_mode(0).unwrap();
    let min_vts = mode0.frame_length_min() as u16;
    assert_eq!(min_vts, 910);
    cam.set_vts(min_vts).unwrap();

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
            max_lane_mbps: 780,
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
    cam.set_vts(min_vts).unwrap();
    assert_eq!(cam.clock_profile().vts, min_vts);
    assert_eq!(cam.timing_metrics(), Ok(m120));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // Mode 1: 1280x800 RAW8 uses 192 MHz pixel clock and 768 Mbps per lane, passing 780 Mbps.
    cam.configure_mode(1).unwrap();
    let m_raw8 = cam.validate_timing(&rx_slow).unwrap();
    assert_eq!(m_raw8.pixel_clock_hz, 192_000_000);
    assert_eq!(m_raw8.mipi_lane_mbps, 768);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_slow).unwrap();
        assert_eq!(p.vts, 1_822);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
