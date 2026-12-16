use std::collections::{BTreeMap, VecDeque};

use lemnos_driver_ar0144::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, Ar0144, CHIP_ID, CameraControl, DEFAULT_ADDRESS,
    EXPOSURE_MARGIN, Mode, PixelDepth, RegVal16, SensorConfig, Status, TestPattern, TriggerMode,
    reg,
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
struct MockAr0144Bus {
    expected_addr: u8,
    regs: BTreeMap<u16, u16>,
    writes: Vec<(u16, u16)>,
    record: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAr0144Bus {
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

    fn reg(&self, addr: u16) -> u16 {
        self.regs.get(&addr).copied().unwrap_or(0)
    }
}

impl ErrorType for MockAr0144Bus {
    type Error = MockErr;
}

impl I2c for MockAr0144Bus {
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
        let mut active_reg: Option<u16> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    2 => active_reg = Some(u16::from_be_bytes([bytes[0], bytes[1]])),
                    4 => {
                        let r = u16::from_be_bytes([bytes[0], bytes[1]]);
                        let v = u16::from_be_bytes([bytes[2], bytes[3]]);
                        self.regs.insert(r, v);
                        if self.record {
                            self.writes.push((r, v));
                        }
                    }
                    other => panic!("unexpected AR0144 I2C write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let r = active_reg.expect("16-bit register address must precede read");
                    let v = self.reg(r);
                    buf.copy_from_slice(&v.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_address_lanes_and_probes_non_destructively() {
    assert_eq!(
        Ar0144::new(MockAr0144Bus::new(0x00), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ar0144::new(MockAr0144Bus::new(0x78), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ar0144::new(
            MockAr0144Bus::new(ALT_ADDRESS),
            SensorConfig::new(ALT_ADDRESS).with_link(PixelDepth::Raw10, 4)
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut wrong = MockAr0144Bus::new(DEFAULT_ADDRESS);
    wrong.regs.insert(reg::CHIP_VERSION, 0x1234);
    let mut cam = Ar0144::with_default_address(wrong);
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Full1280x800Fps60, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert!(cam.bus().writes.is_empty());
}

#[test]
fn configure_modes_grouped_updates_flips_and_test_pattern() {
    let mut cam = Ar0144::new(
        MockAr0144Bus::new(ALT_ADDRESS),
        SensorConfig::new(ALT_ADDRESS)
            .with_link(PixelDepth::Raw10, 1)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Binned640x400Fps120, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 20_000_000);
    assert_eq!(cam.bus().reg(reg::SERIAL_FORMAT), 0x0201);
    assert_eq!(cam.bus().reg(reg::DATA_FORMAT_BITS), 0x0A0A);
    assert_eq!(cam.bus().reg(reg::X_ODD_INC), 0x0003);
    assert_eq!(cam.bus().reg(reg::Y_ODD_INC), 0x0003);
    assert_eq!(cam.bus().reg(reg::FRAME_LENGTH_LINES), 415);
    assert_eq!(
        cam.bus().reg(reg::READ_MODE),
        reg::READ_MODE_BIN2X2 | reg::READ_MODE_HFLIP | reg::READ_MODE_VFLIP
    );

    // Grouped parameter hold atomic exposure + gain
    cam.bus_mut().writes.clear();
    let (exp, gain) = cam.set_exposure_and_gain_grouped(300, 0x0028).unwrap();
    assert_eq!((exp, gain), (300, 0x0028));
    assert_eq!(
        cam.bus().writes,
        vec![
            (reg::GROUPED_PARAMETER_HOLD, 0x0001),
            (reg::COARSE_INTEGRATION_TIME, 300),
            (reg::ANALOG_GAIN, 0x0028),
            (reg::GROUPED_PARAMETER_HOLD, 0x0000),
        ]
    );

    // Shrinking VTS clamps exposure
    cam.set_vts(800).unwrap();
    cam.set_exposure_lines(700).unwrap();
    assert_eq!(cam.exposure_lines(), 700);
    cam.set_vts(415).unwrap();
    assert_eq!(cam.exposure_lines(), 415 - EXPOSURE_MARGIN);

    cam.set_test_pattern(TestPattern::WalkingOnes).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::WalkingOnes);
    assert_eq!(cam.bus().reg(reg::TEST_PATTERN_MODE), 256);

    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRun);
    cam.set_trigger_mode(TriggerMode::ExternalTrigger).unwrap();
    assert_eq!(cam.trigger_mode(), TriggerMode::ExternalTrigger);
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.bus().reg(reg::RESET_REGISTER),
        reg::RESET_STANDBY_BASE | reg::RESET_GPI_EN | reg::RESET_FORCED_PLL_ON
    );
    cam.set_trigger_mode(TriggerMode::FreeRun).unwrap();
    assert_eq!(cam.trigger_mode(), TriggerMode::FreeRun);
    assert_eq!(cam.bus().reg(reg::RESET_REGISTER), reg::RESET_STANDBY_BASE);

    let custom = [RegVal16::new(0x302A, 0x0005)];
    cam.init_with_table(&custom, Mode::Full1280x800Fps120.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().reg(0x302A), 0x0005);
}

#[test]
fn polymorphic_camera_control_and_error_recovery() {
    let mut cam = Ar0144::with_default_address(MockAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800Fps60, &mut delay)
        .unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(300), Ok(300));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 100 lines @ 1488 / 74.25 MHz = 2004 us
        assert_eq!(ctrl.set_exposure_us(2_004), Ok(100));
        assert_eq!(ctrl.set_gain_q8(768), Ok(0x0018));
        assert_eq!(ctrl.set_gain_q8(0), Ok(AGAIN_MIN));
        assert_eq!(ctrl.set_gain_q8(u16::MAX), Ok(AGAIN_MAX));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().reg(reg::RESET_REGISTER), reg::RESET_STANDBY_BASE);

    cam.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.stream_on(), Err(Status::BUSY));
    assert!(cam.stream_on().is_ok());
    assert_eq!(
        cam.bus().reg(reg::RESET_REGISTER),
        reg::RESET_STANDBY_BASE | reg::STREAM_BIT
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ar0144::with_default_address(MockAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800Fps60, &mut delay)
        .unwrap();
    // Warm up BTreeMap keys in the test mock before counting allocations.
    cam.set_exposure_and_gain_grouped(200, 0x0010).unwrap();
    cam.bus_mut().record = false;

    let ((), allocs) = allocations(|| {
        assert!(CameraControl::stream_on(&mut cam).is_ok());
        assert!(CameraControl::set_exposure_us(&mut cam, 2_004).is_ok());
        assert!(CameraControl::set_gain_q8(&mut cam, 512).is_ok());
        assert!(CameraControl::set_frame_rate_hz_x10(&mut cam, 300).is_ok());
        assert!(cam.set_exposure_and_gain_grouped(150, 0x0018).is_ok());
        assert!(CameraControl::stream_off(&mut cam).is_ok());
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_ar0144::EXPOSURE_MIN;

    let mut cam = Ar0144::with_default_address(MockAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800Fps120, &mut delay)
        .unwrap();

    let period_us = cam.frame_period_us();
    assert!(period_us > 8_000);
    let max_us = cam.max_exposure_us(500);
    assert!(max_us <= period_us - 500);

    let applied = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    assert!(applied <= cam.vts() - EXPOSURE_MARGIN);
    assert!(
        Mode::Full1280x800Fps120
            .info()
            .lines_to_exposure_us(applied)
            <= period_us - 500
    );
    assert_eq!(cam.bus().reg(reg::COARSE_INTEGRATION_TIME), applied);

    assert_eq!(
        cam.set_budget_capped_exposure_us(4_000, period_us + 100),
        Ok(EXPOSURE_MIN)
    );

    cam.bus_mut().record = false;
    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(30_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "AR0144 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ar0144::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ar0144::with_default_address(MockAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800Fps120, &mut delay)
        .unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 50_000, 500);
    assert!(max_us <= frame_us - 500);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    cam.bus_mut().record = false;
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 50_000, 500);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ar0144::{FrameRateVtsControl, Status, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ar0144::with_default_address(MockAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800Fps120, &mut delay)
        .unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Full1280x800Fps120.info().min_vts);
    assert_eq!(max_vts, VTS_MAX);

    let (vts_60, period_60) = dial_period(&mut cam, 16_667).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_60));
    assert!((16_600..=16_750).contains(&period_60));
    assert_eq!(cam.current_vts(), vts_60);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    cam.bus_mut().record = false;
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 10_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ar0144::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = MockAr0144Bus::new(DEFAULT_ADDRESS);
    let mut cam = Ar0144::with_default_address(bus);
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(500, 500, 2);
    let rx_strict_vblank = MipiTimingValidator::new(500, 1_500, 2);
    let rx_slow = MipiTimingValidator::new(400, 500, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 1280x800 RAW12 2-lane @ 60.1 fps (HTS = 1488, VTS = 830, 74.25 MHz).
    cam.configure_mode(Mode::Full1280x800Fps60, &mut delay)
        .unwrap();
    let m60 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m60.pixel_clock_hz, 74_250_000);
    assert_eq!(m60.line_time_ns, 20_040);
    assert_eq!(m60.frame_period_us, 16_634);
    assert_eq!(m60.fps_x10, 601);
    assert_eq!(m60.vblank_lines, 30);
    assert_eq!(m60.vblank_us, 601);
    assert_eq!(m60.mipi_lane_mbps, 446);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 601,
            required_vblank_us: 1_500,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 446,
            max_lane_mbps: 400,
        })
    );

    // Lengthen VTS to 1200: frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(1_200).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_200);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert!(m_long.frame_period_us > m60.frame_period_us);
    assert_eq!(m_long.vblank_lines, 400);
    assert!(m_long.vblank_us > m60.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m60.mipi_lane_mbps);

    // Shorten VTS back to 830: metrics revert immediately and strict vblank rejects.
    cam.set_vts(830).unwrap();
    assert_eq!(cam.clock_profile().vts, 830);
    assert_eq!(cam.timing_metrics(), Ok(m60));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // High-speed 120 fps mode doubles pixel clock to 148.5 MHz and lane rate to 891 Mbps.
    cam.configure_mode(Mode::Full1280x800Fps120, &mut delay)
        .unwrap();
    let rx_fast = MipiTimingValidator::new(900, 200, 2);
    let m120 = cam.validate_timing(&rx_fast).unwrap();
    assert_eq!(m120.pixel_clock_hz, 148_500_000);
    assert_eq!(m120.mipi_lane_mbps, 891);

    // Soft reset returns to unconfigured fail-closed state.
    cam.soft_reset(&mut delay).unwrap();
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);

    cam.configure_mode(Mode::Full1280x800Fps60, &mut delay)
        .unwrap();
    cam.bus_mut().record = false;
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 830);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
