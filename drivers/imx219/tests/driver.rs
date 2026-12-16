use lemnos_driver_imx219::{
    ANALOG_GAIN_MAX, CHIP_ID, DEFAULT_ADDRESS, DIGITAL_GAIN_MAX, DIGITAL_GAIN_MIN, EXPOSURE_MIN,
    Imx219, LINE_LENGTH_DEFAULT, Mode, SensorConfig, Status, TEST_PATTERN_COLOR_MAX, TestPattern,
    reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_imx219() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_H, &[0x02, 0x19])
}

#[test]
fn rejects_invalid_address_and_wrong_chip_id_without_writing() {
    let bus = mock_imx219();
    assert_eq!(
        Imx219::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx219::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_H, &[0x56, 0x47]);
    let mut cam = Imx219::new(wrong.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id().unwrap(), 0x5647);
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Vga640x480Raw10, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::CSI_LANE_MODE), 0);
    assert_eq!(cam.mode(), None);
}

#[test]
fn configures_all_modes_with_expected_geometry_binning_and_data_format() {
    let cases = [
        (
            Mode::Vga640x480Raw10,
            640u16,
            480u16,
            1000u16,
            2279u16,
            752u16,
            1711u16,
            0x01u8,
            0x0A0Au16,
            10u8,
            1763u16,
        ),
        (
            Mode::Vga640x480Raw8,
            640,
            480,
            1000,
            2279,
            752,
            1711,
            0x03,
            0x0808,
            8,
            1763,
        ),
        (
            Mode::Hd720pRaw10,
            1280,
            720,
            360,
            2919,
            512,
            1951,
            0x01,
            0x0A0A,
            10,
            1763,
        ),
        (
            Mode::Hd720pRaw8,
            1280,
            720,
            360,
            2919,
            512,
            1951,
            0x03,
            0x0808,
            8,
            1763,
        ),
        (
            Mode::Binned1640x1232Raw10,
            1640,
            1232,
            0,
            3279,
            0,
            2463,
            0x01,
            0x0A0A,
            10,
            1763,
        ),
        (
            Mode::Binned1640x1232Raw8,
            1640,
            1232,
            0,
            3279,
            0,
            2463,
            0x03,
            0x0808,
            8,
            1763,
        ),
        (
            Mode::Hd1080pRaw10,
            1920,
            1080,
            680,
            2599,
            692,
            1771,
            0x00,
            0x0A0A,
            10,
            1763,
        ),
        (
            Mode::Hd1080pRaw8,
            1920,
            1080,
            680,
            2599,
            692,
            1771,
            0x00,
            0x0808,
            8,
            1763,
        ),
        (
            Mode::Full3280x2464Raw10,
            3280,
            2464,
            0,
            3279,
            0,
            2463,
            0x00,
            0x0A0A,
            10,
            3526,
        ),
        (
            Mode::Full3280x2464Raw8,
            3280,
            2464,
            0,
            3279,
            0,
            2463,
            0x00,
            0x0808,
            8,
            3526,
        ),
    ];

    for (mode, w, h, xs, xe, ys, ye, bin, csi_fmt, oppxck, vts) in cases {
        let bus = mock_imx219();
        let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
        let mut delay = MockDelay::new();

        assert_eq!(cam.chip_id().unwrap(), CHIP_ID);
        cam.configure_mode(mode, &mut delay).unwrap();

        assert_eq!(cam.mode(), Some(mode));
        assert_eq!(cam.vts(), vts);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::CSI_LANE_MODE), 0x01);
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::LINE_LENGTH_A_H, 2),
            u32::from(LINE_LENGTH_DEFAULT)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::X_ADD_STA_A_H, 2),
            u32::from(xs)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::X_ADD_END_A_H, 2),
            u32::from(xe)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::Y_ADD_STA_A_H, 2),
            u32::from(ys)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::Y_ADD_END_A_H, 2),
            u32::from(ye)
        );
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_MODE_H), bin);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_MODE_V), bin);
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::X_OUTPUT_SIZE_H, 2),
            u32::from(w)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::Y_OUTPUT_SIZE_H, 2),
            u32::from(h)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::TP_WINDOW_WIDTH_H, 2),
            u32::from(w)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::TP_WINDOW_HEIGHT_H, 2),
            u32::from(h)
        );
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::CSI_DATA_FORMAT_A_H, 2),
            u32::from(csi_fmt)
        );
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::OPPXCK_DIV), oppxck);
        assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_H, 2), u32::from(vts));
        assert_eq!(delay.total_ns, 200 * 1_000);
    }
}

#[test]
fn stream_controls_flips_test_patterns_and_error_validation() {
    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    // Controls requiring an active mode reject calls before configure_mode.
    assert_eq!(cam.frame_rate_hz_x10(), None);
    assert_eq!(cam.set_exposure_us(10_000), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        cam.set_frame_rate_hz_x10(300),
        Err(Status::INVALID_ARGUMENT)
    );

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    assert_eq!(cam.frame_rate_hz_x10(), Some(300));

    // Stream on / off.
    cam.stream_on().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);
    cam.stream_off().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);

    // FPS tuning to 60.0 fps on 720p.
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.vts(), 882);
    assert_eq!(cam.frame_rate_hz_x10(), Some(600));
    assert_eq!(cam.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
    assert_eq!(cam.set_vts(0), Err(Status::INVALID_ARGUMENT));

    // Exposure clamping and validation.
    assert_eq!(
        cam.set_exposure(EXPOSURE_MIN - 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(cam.set_exposure_us(10_000).unwrap(), 529);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::EXPOSURE_H, 2), 529);
    // Clamped to vts - 4 = 878.
    assert_eq!(cam.set_exposure_us(500_000).unwrap(), 878);

    // Analogue & digital gain validation.
    assert_eq!(
        cam.set_analog_gain(ANALOG_GAIN_MAX + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(cam.set_analog_gain_q8(512).unwrap(), 128);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ANALOG_GAIN), 128);

    assert_eq!(
        cam.set_digital_gain(DIGITAL_GAIN_MIN - 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        cam.set_digital_gain(DIGITAL_GAIN_MAX + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    cam.set_digital_gain(0x0200).unwrap();
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::DIGITAL_GAIN_H, 2), 0x0200);

    // Orientation flips (bit 0 = hflip, bit 1 = vflip).
    cam.set_hflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ORIENTATION), 0x01);
    cam.set_vflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ORIENTATION), 0x03);
    cam.set_hflip(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ORIENTATION), 0x02);
    cam.set_flip(false, false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ORIENTATION), 0x00);

    // Test patterns and solid-color RGB components.
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::TEST_PATTERN_H, 2), 2);
    cam.set_test_pattern_color(0x03FF, 0x0100, 0x0200, 0x0155)
        .unwrap();
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::TESTP_RED_H, 2), 0x03FF);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::TESTP_GREENR_H, 2), 0x0100);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::TESTP_BLUE_H, 2), 0x0200);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::TESTP_GREENB_H, 2), 0x0155);
    assert_eq!(
        cam.set_test_pattern_color(TEST_PATTERN_COLOR_MAX + 1, 0, 0, 0),
        Err(Status::INVALID_ARGUMENT)
    );

    // Bus error propagation.
    bus.fail_next(ErrorKind::Busy);
    assert_eq!(cam.stream_on(), Err(Status::BUSY));
}

#[test]
fn steady_state_controls_allocate_nothing() {
    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Raw8, &mut delay)
        .unwrap();
    cam.set_exposure(100).unwrap();
    cam.set_analog_gain(64).unwrap();
    cam.set_digital_gain(0x0180).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        cam.set_exposure_us(8_000).unwrap();
        cam.set_analog_gain_q8(512).unwrap();
        cam.set_digital_gain(0x0200).unwrap();
        cam.set_frame_rate_hz_x10(600).unwrap();
        cam.set_flip(true, false).unwrap();
        cam.set_test_pattern(TestPattern::Pn9).unwrap();
        cam.stream_on().unwrap();
        cam.stream_off().unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_camera_control_trait_drives_imx219_without_alloc() {
    use lemnos_driver_imx219::CameraControl;

    fn run_generic_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
        assert_eq!(cam.set_exposure_us(10_000).unwrap(), 529);
        assert_eq!(cam.set_gain_q8(512).unwrap(), 128);
        cam.set_hflip(true).unwrap();
        cam.set_vflip(true).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    run_generic_ae(&mut cam);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| run_generic_ae(&mut cam));
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_protects_high_fps_and_allocates_nothing() {
    use lemnos_driver_imx219::{EXPOSURE_MIN, EXPOSURE_OFFSET};

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(cam.frame_period_us(), None);
    assert_eq!(cam.max_exposure_us(1_000), None);
    assert_eq!(
        cam.set_budget_capped_exposure_us(10_000, 1_000),
        Err(Status::INVALID_ARGUMENT)
    );

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    let vts = cam.vts();
    let info = Mode::Hd720pRaw8.info();
    let frame_us = cam.frame_period_us().unwrap();
    let max_us = cam.max_exposure_us(1_000).unwrap();
    assert!(max_us <= frame_us - 1_000);

    let capped = cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();
    assert_eq!(cam.vts(), vts);
    assert!(capped >= EXPOSURE_MIN);
    assert!(capped <= vts - EXPOSURE_OFFSET);
    assert!(info.lines_to_exposure_us(capped) <= frame_us - 1_000);

    let short = cam.set_budget_capped_exposure_us(4_000, 1_000).unwrap();
    assert_eq!(short, info.exposure_us_to_lines(4_000));
    assert!(short < capped);

    let floored = cam
        .set_budget_capped_exposure_us(10_000, frame_us + 5_000)
        .unwrap();
    assert_eq!(floored, EXPOSURE_MIN);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        cam.set_budget_capped_exposure_us(80_000, 1_000).unwrap();
        cam.set_budget_capped_exposure_us(4_000, 1_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_imx219::{BudgetCappedExposure, CameraControl, EXPOSURE_OFFSET};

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

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(BudgetCappedExposure::frame_period_us(&cam), None);
    assert_eq!(BudgetCappedExposure::max_exposure_us(&cam, 1_000), None);
    assert_eq!(
        BudgetCappedExposure::set_budget_capped_exposure_us(&mut cam, 10_000, 1_000),
        Err(Status::INVALID_ARGUMENT)
    );

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 100_000, 1_000);
    assert!(max_us <= frame_us - 1_000);
    assert!(lines <= u32::from(vts - EXPOSURE_OFFSET));
    assert_eq!(cam.vts(), vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 100_000, 1_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_imx219::{FrameRateVtsControl, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(cam.vts_limits(), (0, 0));
    assert_eq!(
        FrameRateVtsControl::set_vts(&mut cam, 900),
        Err(Status::INVALID_ARGUMENT)
    );

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Hd720pRaw8.info().min_vts());
    assert_eq!(max_vts, VTS_MAX);

    let (vts_50, period_50) = dial_period(&mut cam, 20_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_50));
    assert!((19_950..=20_050).contains(&period_50));
    assert_eq!(cam.current_vts(), vts_50);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 16_667).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_driver_imx219::EXPOSURE_OFFSET;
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

    let is_exp = |r: u16| matches!(r, reg::EXPOSURE_H | reg::EXPOSURE_L);
    let is_vts = |r: u16| matches!(r, reg::VTS_H | reg::VTS_L);

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(1_000);

    // Unconfigured sensor is refused cleanly.
    assert_eq!(
        coord.transition_vts(&mut cam, 882, 10_000),
        Err(Status::INVALID_ARGUMENT)
    );

    // 720p RAW8: default VTS = 1763, min_vts = 724.
    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();

    // Multi-step shrink: 1763 -> 882 -> 724. Exposure must precede VTS.
    for target_vts in [882u16, 724] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 100_000).unwrap();
        assert_eq!(tr.order, TransitionOrder::ExposureThenVts);
        assert_eq!(tr.applied_vts, target_vts);
        assert!(tr.exposure_native <= u32::from(target_vts - EXPOSURE_OFFSET));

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

    // Unchanged VTS skips VTS writes.
    bus.clear_log();
    let same = coord.transition_vts(&mut cam, 724, 5_000).unwrap();
    assert_eq!(same.order, TransitionOrder::ExposureOnly);
    assert_eq!(same.applied_vts, 724);
    let same_regs = written_regs(&bus);
    assert!(same_regs.iter().any(|&r| is_exp(r)));
    assert!(!same_regs.iter().any(|&r| is_vts(r)));

    // Lengthen 724 -> 882 -> 1763. VTS must precede exposure.
    for target_vts in [882u16, 1763] {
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

    // Target period helper shrinks cleanly to 60 Hz (~16_667 us).
    let by_period = coord
        .transition_target_period_us(&mut cam, 16_667, 100_000)
        .unwrap();
    assert_eq!(by_period.order, TransitionOrder::ExposureThenVts);
    assert_eq!(by_period.applied_vts, 882);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = coord.transition_vts(&mut cam, 1763, 50_000).unwrap();
        let _ = coord.transition_vts(&mut cam, 882, 50_000).unwrap();
        let _ = coord.transition_vts(&mut cam, 882, 5_000).unwrap();
        let _ = coord
            .transition_target_period_us(&mut cam, 20_000, 50_000)
            .unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_imx219::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(1_000, 1_000, 2);
    let rx_slow = MipiTimingValidator::new(800, 1_000, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 720p RAW10 @ 30 fps (VTS = 1763).
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 182_400_000);
    assert_eq!(m30.line_time_ns, 18_904);
    assert_eq!(m30.frame_period_us, 33_327);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 1_043);
    assert_eq!(m30.vblank_us, 19_716);
    assert_eq!(m30.mipi_lane_mbps, 912);
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 912,
            max_lane_mbps: 800,
        })
    );

    // Shorten VTS to 740: frame_period_us and vblank_us drop, lane rate stays fixed.
    cam.set_vts(740).unwrap();
    assert_eq!(cam.clock_profile().vts, 740);
    let m_short = cam.timing_metrics().unwrap();
    assert!(m_short.frame_period_us < m30.frame_period_us);
    assert_eq!(m_short.vblank_lines, 20);
    assert_eq!(m_short.vblank_us, 378);
    assert_eq!(m_short.mipi_lane_mbps, m30.mipi_lane_mbps);
    assert_eq!(
        cam.validate_timing(&rx_ok),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 378,
            required_vblank_us: 1_000,
        })
    );

    // Lengthen VTS back to 1763: metrics restore and validator passes.
    cam.set_vts(1_763).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_763);
    assert_eq!(cam.validate_timing(&rx_ok), Ok(m30));

    // RAW8 lowers per-lane rate to 730 Mbps, passing the 800 Mbps validator.
    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    let m_raw8 = cam.validate_timing(&rx_slow).unwrap();
    assert_eq!(m_raw8.mipi_lane_mbps, 730);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_slow).unwrap();
        assert_eq!(p.vts, 1_763);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
