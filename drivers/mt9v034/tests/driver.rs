use std::collections::{BTreeMap, VecDeque};

use lemnos_driver_mt9v034::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS_1, CHIP_ID, CameraControl, DEFAULT_ADDRESS, Mode, Mt9v034,
    PIXEL_RATE_24MHZ_HZ, RegVal16, SensorConfig, Status, TestPattern, TriggerMode, reg,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MockErr(ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug)]
struct MockMt9v034Bus {
    expected_addr: u8,
    regs: BTreeMap<u8, u16>,
    writes: Vec<(u8, u16)>,
    record: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockMt9v034Bus {
    fn new(addr: u8) -> Self {
        let mut regs = BTreeMap::new();
        regs.insert(reg::CHIP_VERSION, CHIP_ID);
        Self {
            expected_addr: addr,
            regs,
            writes: Vec::new(),
            record: true,
            fail_queue: VecDeque::new(),
        }
    }

    fn reg(&self, addr: u8) -> u16 {
        self.regs.get(&addr).copied().unwrap_or(0)
    }
}

impl ErrorType for MockMt9v034Bus {
    type Error = MockErr;
}

impl I2c for MockMt9v034Bus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    3 => {
                        let r = bytes[0];
                        let v = u16::from_be_bytes([bytes[1], bytes[2]]);
                        self.regs.insert(r, v);
                        if self.record {
                            self.writes.push((r, v));
                        }
                    }
                    other => panic!("unexpected MT9V034 I2C write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let r = active_reg.expect("8-bit register address must precede read");
                    let v = self.reg(r);
                    buf.copy_from_slice(&v.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_config_and_probes_non_destructively() {
    assert_eq!(
        Mt9v034::new(MockMt9v034Bus::new(0x00), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Mt9v034::new(MockMt9v034Bus::new(0x78), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Mt9v034::new(
            MockMt9v034Bus::new(DEFAULT_ADDRESS),
            SensorConfig::new(DEFAULT_ADDRESS).with_pixel_rate_hz(0),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut wrong = MockMt9v034Bus::new(DEFAULT_ADDRESS);
    wrong.regs.insert(reg::CHIP_VERSION, 0x1313);
    let mut cam = Mt9v034::with_default_address(wrong);
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1313));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Wvga752x480, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert!(cam.bus().writes.is_empty());
}

#[test]
fn configure_modes_trigger_hdr_strobe_flips_and_patterns() {
    let mut cam = Mt9v034::new(
        MockMt9v034Bus::new(ALT_ADDRESS_1),
        SensorConfig::new(ALT_ADDRESS_1)
            .with_pixel_rate_hz(PIXEL_RATE_24MHZ_HZ)
            .with_hdr(true)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Binned376x240, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.bus().reg(reg::WINDOW_WIDTH_A), 752);
    assert_eq!(cam.bus().reg(reg::WINDOW_HEIGHT_A), 480);
    assert_eq!(cam.bus().reg(reg::SENSOR_TYPE_HDR), reg::HDR_ENABLE_A);
    assert_eq!(
        cam.bus().reg(reg::READ_MODE_A),
        reg::READ_MODE_BIN2X2 | reg::READ_MODE_HFLIP | reg::READ_MODE_VFLIP
    );
    assert!(!cam.is_streaming());
    assert_eq!(cam.trigger_mode(), TriggerMode::Master);

    cam.set_trigger_mode(TriggerMode::Snapshot).unwrap();
    assert_eq!(cam.trigger_mode(), TriggerMode::Snapshot);
    assert_eq!(
        cam.bus().reg(reg::CHIP_CONTROL),
        reg::CHIP_CTRL_SIMULTANEOUS | reg::CHIP_CTRL_SNAPSHOT
    );
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(
        cam.bus().reg(reg::CHIP_CONTROL),
        reg::CHIP_CTRL_SIMULTANEOUS | reg::CHIP_CTRL_PARALLEL_OUT | reg::CHIP_CTRL_SNAPSHOT
    );

    cam.set_auto_exposure_gain(true, false).unwrap();
    assert_eq!(cam.auto_exposure_gain(), (true, false));
    assert_eq!(cam.bus().reg(reg::AEC_AGC_ENABLE), reg::AEC_ENABLE_A);

    cam.set_hdr(false).unwrap();
    assert!(!cam.is_hdr_enabled());
    assert_eq!(cam.bus().reg(reg::SENSOR_TYPE_HDR), 0);

    cam.set_led_strobe(true, true).unwrap();
    assert_eq!(cam.bus().reg(reg::LED_OUT_CONTROL), reg::LED_OUT_INVERT);
    cam.set_led_strobe(false, false).unwrap();
    assert_eq!(cam.bus().reg(reg::LED_OUT_CONTROL), reg::LED_OUT_DISABLE);

    cam.set_test_pattern(TestPattern::DiagonalShade).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::DiagonalShade);
    assert_eq!(cam.bus().reg(reg::TEST_PATTERN), 0x3800);

    let custom = [RegVal16::new(reg::ROW_NOISE_CORR_CONTROL, 0x0001)];
    cam.init_with_table(&custom, Mode::Vga640x480.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().reg(reg::ROW_NOISE_CORR_CONTROL), 0x0001);
}

#[test]
fn polymorphic_camera_control_and_error_recovery() {
    let mut cam = Mt9v034::with_default_address(MockMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Wvga752x480, &mut delay).unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(300), Ok(300));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 100 lines @ 846 / 26.6 MHz = 3180 us
        assert_eq!(ctrl.set_exposure_us(3_180), Ok(100));
        assert_eq!(ctrl.set_gain_q8(512), Ok(32));
        assert_eq!(ctrl.set_gain_q8(0), Ok(AGAIN_MIN));
        assert_eq!(ctrl.set_gain_q8(u16::MAX), Ok(AGAIN_MAX));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.bus().reg(reg::CHIP_CONTROL),
        reg::CHIP_CTRL_SIMULTANEOUS | reg::CHIP_CTRL_MASTER
    );

    cam.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.stream_on(), Err(Status::BUSY));
    assert!(!cam.is_streaming());
    assert!(cam.stream_on().is_ok());
    assert!(cam.is_streaming());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Mt9v034::with_default_address(MockMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Wvga752x480, &mut delay).unwrap();
    // Warm up BTreeMap keys in the test mock before counting allocations.
    cam.set_led_strobe(true, false).unwrap();
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    cam.bus_mut().record = false;

    let ((), allocs) = allocations(|| {
        assert!(CameraControl::stream_on(&mut cam).is_ok());
        assert!(CameraControl::set_exposure_us(&mut cam, 3_180).is_ok());
        assert!(cam.set_budget_capped_exposure_us(40_000, 1_500).is_ok());
        assert!(CameraControl::set_gain_q8(&mut cam, 512).is_ok());
        assert!(CameraControl::set_frame_rate_hz_x10(&mut cam, 300).is_ok());
        assert!(cam.set_trigger_mode(TriggerMode::Snapshot).is_ok());
        assert!(cam.set_trigger_mode(TriggerMode::Master).is_ok());
        assert!(CameraControl::stream_off(&mut cam).is_ok());
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_vblank_and_fps() {
    let mut cam = Mt9v034::with_default_address(MockMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Wvga752x480, &mut delay).unwrap();

    assert_eq!(cam.frame_period_us(), 16_697);
    let max_guarded = cam.max_exposure_us(1_500);
    assert!(max_guarded <= 15_197);

    let lines = cam.set_budget_capped_exposure_us(50_000, 1_500).unwrap();
    assert_eq!(cam.exposure_lines(), lines);
    assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);

    // Dropping to 30 fps expands VTS and frame period (~33_331 us).
    assert_eq!(cam.set_frame_rate_hz_x10(300), Ok(300));
    let period_30 = cam.frame_period_us();
    assert!((33_200..=33_500).contains(&period_30));
    let lines_30 = cam.set_budget_capped_exposure_us(25_000, 1_500).unwrap();
    assert_eq!(cam.exposure_lines(), lines_30);
    let actual_30 = cam.mode_info().lines_to_exposure_us(lines_30);
    assert!(actual_30 <= period_30 - 1_500);
    assert!((24_900..=25_100).contains(&actual_30));
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_mt9v034::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Mt9v034::with_default_address(MockMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Wvga752x480, &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 50_000, 1_500);
    assert!(max_us <= frame_us - 1_500);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    cam.bus_mut().record = false;
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 50_000, 1_500);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_mt9v034::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Mt9v034::with_default_address(MockMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Wvga752x480, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert!(min_vts < max_vts);

    let (vts_30, period_30) = dial_period(&mut cam, 33_333).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_30));
    assert!((33_200..=33_500).contains(&period_30));
    assert_eq!(cam.current_vts(), vts_30);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);
    assert_eq!(cam.vts_for_target_period_us(u32::MAX), max_vts);

    cam.bus_mut().record = false;
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_mt9v034::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Mt9v034::with_default_address(MockMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(300, 1_000, 1);
    let rx_strict_vblank = MipiTimingValidator::new(300, 5_000, 1);
    let rx_slow = MipiTimingValidator::new(200, 1_000, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // WVGA 752x480 10-bit monochrome at 26.6 MHz pclk (HTS = 846, VTS = 525, 1 lane).
    cam.configure_mode(Mode::Wvga752x480, &mut delay).unwrap();
    let m60 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m60.pixel_clock_hz, 26_600_000);
    assert_eq!(m60.line_time_ns, 31_805);
    assert_eq!(m60.frame_period_us, 16_697);
    assert_eq!(m60.fps_x10, 599);
    assert_eq!(m60.vblank_lines, 45);
    assert_eq!(m60.vblank_us, 1_431);
    assert_eq!(m60.mipi_lane_mbps, 266);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 1_431,
            required_vblank_us: 5_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 266,
            max_lane_mbps: 200,
        })
    );

    // Lengthen VTS to 700: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 700), Ok(700));
    assert_eq!(cam.clock_profile().vts, 700);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 22_263);
    assert!(m_long.frame_period_us > m60.frame_period_us);
    assert_eq!(m_long.vblank_lines, 220);
    assert_eq!(m_long.vblank_us, 6_997);
    assert!(m_long.vblank_us > m60.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m60.mipi_lane_mbps);

    // Shorten VTS back to 525: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 525), Ok(525));
    assert_eq!(cam.clock_profile().vts, 525);
    assert_eq!(cam.timing_metrics(), Ok(m60));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // 2x2-binned 376x240 reports HTS = 470, VTS = 285, ~198.6 fps.
    cam.configure_mode(Mode::Binned376x240, &mut delay).unwrap();
    let m_bin2 = cam.timing_metrics().unwrap();
    assert_eq!(m_bin2.pixel_clock_hz, 26_600_000);
    assert_eq!(m_bin2.line_time_ns, 17_669);
    assert_eq!(m_bin2.frame_period_us, 5_036);
    assert_eq!(m_bin2.fps_x10, 1_986);
    assert_eq!(m_bin2.vblank_lines, 45);
    assert_eq!(m_bin2.vblank_us, 795);
    assert_eq!(m_bin2.mipi_lane_mbps, 266);

    let rx_bin2 = MipiTimingValidator::new(300, 500, 1);
    cam.bus_mut().record = false;
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_bin2).unwrap();
        assert_eq!(p.vts, 285);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
