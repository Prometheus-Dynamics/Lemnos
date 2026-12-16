use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_sc035hgs::{
    ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, GainRegs, LaneConfig, Mode, PixelDepth,
    RegVal, Sc035hgs, SensorConfig, StrobeMode, TestPattern, TriggerMode, gain_q8_to_regs,
    pack_exposure_lines, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn sc035_bus(addr: u8, chip_id: u16) -> MockI2c {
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
        Sc035hgs::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Sc035hgs::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut alt = Sc035hgs::new(
        sc035_bus(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS),
    )
    .unwrap();
    assert_eq!(alt.address(), ALT_ADDRESS);
    assert_eq!(alt.probe().unwrap(), CHIP_ID);

    let mut bad = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, 0xCB3A));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_120_180_and_240fps_modes_across_lanes_and_bit_depths() {
    let mut cam = Sc035hgs::new(
        sc035_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_lanes(LaneConfig::OneLane)
            .with_depth(PixelDepth::Raw8)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.lanes(), LaneConfig::OneLane);
    assert_eq!(cam.depth(), PixelDepth::Raw8);
    assert_eq!(cam.mode_info().width, 640);
    assert_eq!(cam.mode_info().height, 480);
    assert_eq!(cam.vts(), 500);
    assert_eq!(cam.exposure_lines(), 500 - EXPOSURE_MARGIN);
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
        640
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::WIN_HEIGHT_HI),
        480
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x66);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_CTRL), 0x00);

    cam.configure_mode(Mode::Vga640x480Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam.vts(), 1_000);
    assert_eq!(cam.mode_info().frame_rate_hz_x10(cam.vts()), 600);

    cam.configure_mode(Mode::Vga640x480Fps180, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().max_fps_x10(), 1_800);

    cam.configure_mode(Mode::Binned320x240Fps240, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 320);
    assert_eq!(cam.mode_info().height, 240);
    assert_eq!(cam.vts(), 250);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_CTRL), 0x06);
}

#[test]
fn vts_exposure_gains_grouped_hold_and_test_patterns() {
    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_LANE_CTRL),
        0x32
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_DATA_TYPE),
        0x2B
    );

    // Lower FPS to 60 fps, extend exposure, then shrink VTS and verify exposure clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.vts(), 1_000);
    assert_eq!(cam.set_exposure_lines(850).unwrap(), 850);

    assert_eq!(cam.set_vts(100).unwrap(), 500);
    assert_eq!(cam.exposure_lines(), 500 - EXPOSURE_MARGIN);

    // Atomic GROUP_HOLD update of exposure + analog/digital gains.
    let target_gains = gain_q8_to_regs(8_192);
    let (exp, applied_gains) = cam
        .set_exposure_and_gain_grouped(240, target_gains)
        .unwrap();
    assert_eq!(exp, 240);
    assert_eq!(applied_gains, target_gains);
    let packed = pack_exposure_lines(240);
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

    // External FSYNC trigger and illumination strobe.
    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRun);
    assert_eq!(cam.strobe_mode(), StrobeMode::Disabled);
    cam.set_trigger_mode(TriggerMode::ExternalFsync).unwrap();
    cam.set_strobe_mode(StrobeMode::ActiveHigh).unwrap();
    assert_eq!(cam.trigger_mode(), TriggerMode::ExternalFsync);
    assert_eq!(cam.strobe_mode(), StrobeMode::ActiveHigh);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::FSYNC_TRIGGER_CTRL),
        0x01
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STROBE_CTRL), 0x01);
    cam.set_strobe_mode(StrobeMode::ActiveLow).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STROBE_CTRL), 0x03);
    cam.set_trigger_mode(TriggerMode::FreeRun).unwrap();
    cam.set_strobe_mode(StrobeMode::Disabled).unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::FSYNC_TRIGGER_CTRL),
        0x00
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STROBE_CTRL), 0x00);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x3632, 0x18), RegVal::new(0x363C, 0x05)];
    cam.init_with_table(&table, Mode::Binned320x240Fps240.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x363C), 0x05);
    assert_eq!(cam.vts(), 250);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(4_000).unwrap(), 240);
    assert_eq!(ctrl.set_gain_q8(512).unwrap(), 512);
    assert_eq!(ctrl.set_frame_rate_hz_x10(600).unwrap(), 600);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gain_grouped(200, GainRegs::UNITY)
        .unwrap();
    cam.set_vts(750).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(true).unwrap();
    cam.set_test_pattern(TestPattern::Bars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(4_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(180, gain_q8_to_regs(512))?;
        cam.set_frame_rate_hz_x10(800)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state SC035HGS ops must allocate nothing");
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_sc035hgs::EXPOSURE_MIN;

    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned320x240Fps240, &mut delay)
        .unwrap();

    let period_us = cam.frame_period_us();
    assert!(period_us > 4_000);
    let max_us = cam.max_exposure_us(500);
    assert!(max_us <= period_us - 500);

    let applied = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    assert!(applied <= cam.vts() - EXPOSURE_MARGIN);
    assert!(
        Mode::Binned320x240Fps240
            .info()
            .lines_to_exposure_us(applied)
            <= period_us - 500
    );
    let packed = pack_exposure_lines(applied);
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
        cam.set_budget_capped_exposure_us(2_000, period_us + 100),
        Ok(EXPOSURE_MIN)
    );

    cam.bus_mut().set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(20_000, 500).unwrap();
    });
    assert_eq!(
        allocs, 0,
        "SC035HGS set_budget_capped_exposure_us allocated"
    );
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_sc035hgs::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned320x240Fps240, &mut delay)
        .unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 20_000, 500);
    assert!(max_us <= frame_us - 500);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 20_000, 500);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_sc035hgs::{FrameRateVtsControl, Status, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Sc035hgs::with_default_address(sc035_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned320x240Fps240, &mut delay)
        .unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Binned320x240Fps240.info().min_vts);
    assert_eq!(max_vts, VTS_MAX);

    let (vts_100, period_100) = dial_period(&mut cam, 10_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_100));
    assert!((9_900..=10_100).contains(&period_100));
    assert_eq!(cam.current_vts(), vts_100);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    cam.bus_mut().set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 8_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_sc035hgs::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = sc035_bus(DEFAULT_ADDRESS, CHIP_ID);
    let mut cam = Sc035hgs::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(400, 300, 2);
    let rx_strict_vblank = MipiTimingValidator::new(400, 1_500, 2);
    let rx_slow = MipiTimingValidator::new(300, 300, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // VGA 640x480 RAW10 2-lane @ 120 fps (HTS = 1200, VTS = 500, 72 MHz).
    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();
    let m120 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m120.pixel_clock_hz, 72_000_000);
    assert_eq!(m120.line_time_ns, 16_667);
    assert_eq!(m120.frame_period_us, 8_333);
    assert_eq!(m120.fps_x10, 1_200);
    assert_eq!(m120.vblank_lines, 20);
    assert_eq!(m120.vblank_us, 333);
    assert_eq!(m120.mipi_lane_mbps, 360);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 333,
            required_vblank_us: 1_500,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 360,
            max_lane_mbps: 300,
        })
    );

    // Lengthen VTS to 1000: frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(1_000).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_000);
    let m60 = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert!(m60.frame_period_us > m120.frame_period_us);
    assert_eq!(m60.vblank_lines, 520);
    assert!(m60.vblank_us > m120.vblank_us);
    assert_eq!(m60.mipi_lane_mbps, m120.mipi_lane_mbps);

    // Shorten VTS back to 500: metrics revert immediately and strict vblank rejects.
    cam.set_vts(500).unwrap();
    assert_eq!(cam.clock_profile().vts, 500);
    assert_eq!(cam.timing_metrics(), Ok(m120));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // 180 fps mode runs at 108 MHz pixel clock and 540 Mbps per lane.
    cam.configure_mode(Mode::Vga640x480Fps180, &mut delay)
        .unwrap();
    let rx_fast = MipiTimingValidator::new(600, 200, 2);
    let m180 = cam.validate_timing(&rx_fast).unwrap();
    assert_eq!(m180.pixel_clock_hz, 108_000_000);
    assert_eq!(m180.mipi_lane_mbps, 540);

    // 1-lane RAW8 config reflects lanes = 1 and bpp = 8.
    let one_lane_bus = sc035_bus(DEFAULT_ADDRESS, CHIP_ID);
    let mut one_lane = Sc035hgs::new(
        one_lane_bus,
        SensorConfig::default()
            .with_lanes(LaneConfig::OneLane)
            .with_depth(PixelDepth::Raw8),
    )
    .unwrap();
    one_lane
        .configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();
    let p1 = one_lane.clock_profile();
    assert_eq!((p1.lanes, p1.bpp), (1, 8));
    assert_eq!(one_lane.timing_metrics().unwrap().mipi_lane_mbps, 576);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_fast).unwrap();
        assert_eq!(p.vts, 500);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
