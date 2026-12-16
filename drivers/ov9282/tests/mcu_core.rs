use lemnos_core::Status;
use lemnos_driver_ov9282::chip::{
    ANALOGUE_GAIN, BAYER, CHIP_ID, CHIP_ID_EXPECTED, DEFAULT_ADDRESS, DEFAULT_STROBE_FRAME_SPAN,
    EXPOSURE, FRAME_LENGTH, FRAME_ON_NUM, GROUP_ACCESS, GROUP_LAUNCH, LP_CTRL, LP_SLEEP_HI,
    LP_SLEEP_LO, MODE_SELECT, MODES, OTP_PROGRAM, Ov9282I2c, PSV_CTRL, PWM_CTRL_20, SC_CTRL_06,
    SOFT_RESET, SOFT_RESET_CMD, STANDBY, STREAMING, STROBE_FRAME_SPAN, StrobeConfig, TEST_PATTERN,
    TIMING_EXT_VSYNC, TriggerMode, gain_q8_to_code,
};
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ov9282() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, CHIP_ID, &CHIP_ID_EXPECTED.to_be_bytes())
}

#[test]
fn standalone_mcu_probe_rejects_ov9782_and_accepts_ov9281() {
    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, CHIP_ID, &[0x97, 0x82]);
    let mut bad = Ov9282I2c::new(wrong, DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
    assert_eq!(bad.configure_mode(0), Err(Status::NO_DEVICE));

    assert_eq!(
        Ov9282I2c::new(mock_ov9282(), 0x07, true).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov9282I2c::new(mock_ov9282(), 0x78, true).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut good = Ov9282I2c::new(mock_ov9282(), DEFAULT_ADDRESS, true).unwrap();
    assert_eq!(good.probe(), Ok(0x9281));
    assert_eq!(BAYER, lemnos_contract_camera_sensor::BayerOrder::Mono);
}

#[test]
fn standalone_mcu_modes_ae_fps_flips_patterns_and_otp_guard() {
    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    // OTP_PROGRAM is always refused.
    assert_eq!(cam.write_reg(OTP_PROGRAM, 0x01), Err(Status::NOT_PERMITTED));

    // Software reset puts sensor in standby and writes 0x0103 = 0x01.
    cam.soft_reset().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SOFT_RESET), SOFT_RESET_CMD);

    // Mode 0: 1280x800 RAW10, 120.6 fps max.
    let mode = cam.configure_mode(0).unwrap();
    assert_eq!((mode.window.width, mode.window.height), (1280, 800));
    assert_eq!(mode.max_fps_x10(true), 1206);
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

    // Mode 4: 640x400 RAW10 monochrome 2x2 binning registers.
    let mode4 = cam.configure_mode(4).unwrap();
    assert_eq!((mode4.window.width, mode4.window.height), (640, 400));
    assert_eq!(mode4.frame_length_min(), 422);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x3778), 0x10);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x3814), 0x31);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x3815), 0x22);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x3820), 0x60);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x3821), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x4507), 0x03);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x4509), 0x80);

    // Shortening frame pulls exposure down before writing FRAME_LENGTH.
    let _ = cam.set_frame_length(mode4.frame_length_min()).unwrap();
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, FRAME_LENGTH, 2),
        mode4.frame_length_min()
    );

    // Test patterns and streaming toggle.
    cam.set_test_pattern(1).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, TEST_PATTERN), 0x80);
    assert_eq!(cam.set_test_pattern(8), Err(Status::INVALID_ARGUMENT));
    cam.stream_on().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STREAMING);
    cam.stream_off().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(MODES.len(), 6);
}

#[test]
fn standalone_mcu_steady_state_controls_allocate_nothing() {
    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap();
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

    let bus = mock_ov9282().with_pending_polls(1);
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), 0x9281);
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
fn generic_camera_control_trait_drives_ov9282_without_alloc() {
    use lemnos_driver_ov9282::CameraControl;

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

    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap();
    run_generic_ae(&mut cam);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| run_generic_ae(&mut cam));
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_camera_control_trait_drives_ov9282() {
    use lemnos_driver_ov9282::AsyncCameraControl;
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

    let bus = mock_ov9282().with_pending_polls(1);
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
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
    use lemnos_driver_ov9282::chip::{EXPOSURE_MIN, exposure_max};
    use lemnos_driver_ov9282::{BudgetCappedExposure, CameraControl};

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

    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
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
    assert_eq!(frame_us, 8_290);
    assert!(max_us <= frame_us - 500);
    assert!(raw <= exposure_max(min_vts));
    assert!(mode.raw_to_exposure_us(raw, true) <= frame_us - 500);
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
    use lemnos_driver_ov9282::chip::exposure_max;
    use lemnos_driver_ov9282::{AsyncBudgetCappedExposure, AsyncCameraControl};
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

    let bus = mock_ov9282().with_pending_polls(1);
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();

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
    use lemnos_driver_ov9282::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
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
    use lemnos_driver_ov9282::AsyncFrameRateVtsControl;
    use lemnos_hal::mock::block_on;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov9282().with_pending_polls(1);
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, false).unwrap();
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
    use lemnos_driver_ov9282::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    let rx_ok = MipiTimingValidator::new(800, 1_000, 2);
    let rx_strict_vblank = MipiTimingValidator::new(800, 2_000, 2);
    let rx_slow = MipiTimingValidator::new(780, 1_000, 2);

    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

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

    cam.set_vts(1_820).unwrap();
    let m60 = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m60.frame_period_us, 16_562);
    assert_eq!(m60.vblank_lines, 1_020);
    assert_eq!(m60.vblank_us, 9_282);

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

/// The strobe pad and the `FSIN` trigger share `SC_CTRL_06`: each keeps the other's bit, a mode
/// program puts both back to free-running, and steady-state changes allocate nothing.
#[test]
fn strobe_and_fsin_trigger_share_sc_ctrl_06_and_reset_with_the_mode() {
    let bus = mock_ov9282();
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(0).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x04);
    assert_eq!(cam.strobe(), StrobeConfig::disabled());
    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRunning);
    let psv_after_mode = bus.register(DEFAULT_ADDRESS, PSV_CTRL);

    // The strobe: span, pulse control, then the pad's enable beside VSYNC out.
    cam.set_strobe(StrobeConfig::enabled(0x0012_3456)).unwrap();
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, STROBE_FRAME_SPAN, 4),
        0x0012_3456
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, PWM_CTRL_20), 0xff);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x0c);
    assert_eq!(cam.read_strobe_frame_span(), Ok(0x0012_3456));

    // No frames per edge is refused, and nothing is written for it.
    assert_eq!(
        cam.set_trigger_mode(TriggerMode::ExternalFsin {
            frames_per_trigger: 0,
            ext_vsync_sync: false,
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, PSV_CTRL), psv_after_mode);
    assert_eq!(bus.register(DEFAULT_ADDRESS, LP_CTRL), 0x10);
    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRunning);

    // FSIN: asleep between edges, two frames an edge, standby until the first; the strobe bit stays.
    cam.stream_on().unwrap();
    let fsin = TriggerMode::ExternalFsin {
        frames_per_trigger: 2,
        ext_vsync_sync: true,
    };
    cam.set_trigger_mode(fsin).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, PSV_CTRL), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, LP_CTRL), 0x04);
    assert_eq!(bus.register(DEFAULT_ADDRESS, FRAME_ON_NUM), 2);
    assert_eq!(bus.register(DEFAULT_ADDRESS, LP_SLEEP_HI), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, LP_SLEEP_LO), 0x7f);
    assert_eq!(bus.register(DEFAULT_ADDRESS, TIMING_EXT_VSYNC), 0x30);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x08);
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(cam.trigger_mode(), fsin);

    // The strobe off under FSIN leaves the trigger's value; free-running brings VSYNC out back.
    cam.disable_strobe().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, PWM_CTRL_20), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x00);
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, STROBE_FRAME_SPAN, 4),
        DEFAULT_STROBE_FRAME_SPAN
    );
    cam.set_trigger_mode(TriggerMode::FreeRunning).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, PSV_CTRL), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, LP_CTRL), 0x10);
    assert_eq!(bus.register(DEFAULT_ADDRESS, TIMING_EXT_VSYNC), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x04);

    // A mode program writes the free-running table, and the driver's view follows it.
    cam.set_strobe(StrobeConfig::enabled(7)).unwrap();
    cam.set_trigger_mode(fsin).unwrap();
    cam.configure_mode(1).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x04);
    assert_eq!(bus.register(DEFAULT_ADDRESS, LP_CTRL), 0x10);
    assert_eq!(cam.strobe(), StrobeConfig::disabled());
    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRunning);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        cam.set_strobe(StrobeConfig::enabled(0x40)).unwrap();
        cam.set_trigger_mode(fsin).unwrap();
        cam.set_trigger_mode(TriggerMode::FreeRunning).unwrap();
        cam.disable_strobe().unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn async_strobe_and_fsin_trigger_write_the_same_registers() {
    use lemnos_hal::mock::block_on;

    let bus = mock_ov9282().with_pending_polls(1);
    let mut cam = Ov9282I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    block_on(async {
        cam.configure_mode_async(0).await.unwrap();
        cam.set_strobe_async(StrobeConfig::enabled(0x0102_0304))
            .await
            .unwrap();
        assert_eq!(cam.read_strobe_frame_span_async().await, Ok(0x0102_0304));
        assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x0c);
        assert_eq!(
            cam.set_trigger_mode_async(TriggerMode::ExternalFsin {
                frames_per_trigger: 0,
                ext_vsync_sync: false,
            })
            .await,
            Err(Status::INVALID_ARGUMENT)
        );
        cam.set_trigger_mode_async(TriggerMode::ExternalFsin {
            frames_per_trigger: 1,
            ext_vsync_sync: false,
        })
        .await
        .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, PSV_CTRL), 0x01);
        assert_eq!(bus.register(DEFAULT_ADDRESS, FRAME_ON_NUM), 1);
        assert_eq!(bus.register(DEFAULT_ADDRESS, TIMING_EXT_VSYNC), 0x00);
        assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x08);
        assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
        cam.disable_strobe_async().await.unwrap();
        cam.set_trigger_mode_async(TriggerMode::FreeRunning)
            .await
            .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, SC_CTRL_06), 0x04);
        assert_eq!(bus.register(DEFAULT_ADDRESS, LP_CTRL), 0x10);
    });
}
