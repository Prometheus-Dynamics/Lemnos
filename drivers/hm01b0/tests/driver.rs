use lemnos_core::Status;
use lemnos_driver_hm01b0::{
    CHIP_ID, CHIP_ID_HIGH, CHIP_ID_LOW, CameraControl, DEFAULT_ADDR, DataBusWidth, Hm01b0,
    MAX_GAIN_Q8, MIN_GAIN_Q8, Mode, SensorConfig, TestPattern, bits, combine_gain_q8, reg,
    split_gain_q8,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::{ErrorType, I2c, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

struct NoopDelay;
impl DelayNs for NoopDelay {
    fn delay_ns(&mut self, _ns: u32) {}
}

struct MockHm01b0I2c {
    regs: [(u16, u8); 64],
    count: usize,
    reset_count: usize,
    commit_count: usize,
    fail_next: Option<ErrorKind>,
}

impl MockHm01b0I2c {
    fn new() -> Self {
        let mut s = Self {
            regs: [(0, 0); 64],
            count: 0,
            reset_count: 0,
            commit_count: 0,
            fail_next: None,
        };
        s.write_reg(reg::MODEL_ID_H, CHIP_ID_HIGH);
        s.write_reg(reg::MODEL_ID_L, CHIP_ID_LOW);
        s.write_reg(reg::SILICON_REV, 0x02);
        s
    }

    fn write_reg(&mut self, addr: u16, val: u8) {
        if addr == reg::SW_RESET {
            self.reset_count += 1;
        }
        if addr == reg::GRP_PARAM_HOLD && val == bits::GRP_HOLD_COMMIT {
            self.commit_count += 1;
        }
        for &mut (reg, ref mut slot) in &mut self.regs[..self.count] {
            if reg == addr {
                *slot = val;
                return;
            }
        }
        assert!(self.count < self.regs.len());
        self.regs[self.count] = (addr, val);
        self.count += 1;
    }

    fn read_reg(&self, addr: u16) -> u8 {
        for &(reg, val) in &self.regs[..self.count] {
            if reg == addr {
                return val;
            }
        }
        0
    }
}

impl ErrorType for MockHm01b0I2c {
    type Error = ErrorKind;
}

impl I2c for MockHm01b0I2c {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        if address != DEFAULT_ADDR {
            return Err(ErrorKind::Nack);
        }
        let mut reg_ptr: Option<u16> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.len() == 2 {
                        reg_ptr = Some(u16::from_be_bytes([bytes[0], bytes[1]]));
                    } else if bytes.len() >= 3 {
                        let addr = u16::from_be_bytes([bytes[0], bytes[1]]);
                        self.write_reg(addr, bytes[2]);
                        reg_ptr = Some(addr);
                    }
                }
                Operation::Read(buf) => {
                    let addr = reg_ptr.unwrap_or(0);
                    for (idx, slot) in buf.iter_mut().enumerate() {
                        *slot = self.read_reg(addr.wrapping_add(idx as u16));
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn probes_chip_id_configures_modes_and_one_shot_trigger() {
    let mut mock = MockHm01b0I2c::new();
    mock.write_reg(reg::MODEL_ID_H, 0x00);
    let mut bad = Hm01b0::with_default_address(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.write_reg(reg::MODEL_ID_H, CHIP_ID_HIGH);
    let mut cam = Hm01b0::with_default_address(mock);
    let mut delay = NoopDelay;

    let cfg = SensorConfig {
        mode: Mode::Qqvga160x120,
        bus_width: DataBusWidth::Bits4,
        hflip: true,
        vflip: false,
        test_pattern: TestPattern::Walking1,
    };
    assert_eq!(cam.init(&cfg, &mut delay).unwrap(), CHIP_ID);
    assert_eq!(cam.read_silicon_rev().unwrap(), 0x02);
    assert_eq!(cam.mode(), Mode::Qqvga160x120);
    assert_eq!(cam.bus_width(), DataBusWidth::Bits4);
    assert!(!cam.is_streaming());
    assert_eq!(cam.read_reg(reg::BIT_CONTROL).unwrap(), 0x42);
    assert_eq!(cam.read_reg(reg::BINNING_MODE).unwrap(), 0x03);
    assert_eq!(cam.read_reg(reg::TEST_PATTERN_MODE).unwrap(), 0x11);

    // Switch to full QVGA 324x244.
    cam.configure_mode(Mode::Qvga324x244).unwrap();
    assert_eq!(cam.read_reg(reg::BINNING_MODE).unwrap(), 0x00);
    assert_eq!(cam.read_reg(reg::READOUT_X).unwrap(), 0x01);

    // Streaming / standby / one-shot N-frame capture.
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(
        cam.read_reg(reg::MODE_SELECT).unwrap(),
        bits::MODE_STREAMING
    );
    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(cam.read_reg(reg::MODE_SELECT).unwrap(), bits::MODE_STANDBY);

    assert_eq!(cam.trigger_n_frames(0), Err(Status::INVALID_ARGUMENT));
    cam.trigger_one_shot().unwrap();
    assert_eq!(cam.read_reg(reg::PMU_PROGRAMMABLE_FRAMECNT).unwrap(), 1);
    assert_eq!(
        cam.read_reg(reg::MODE_SELECT).unwrap(),
        bits::MODE_STREAMING_N_FRAMES
    );
}

#[test]
fn camera_control_exposure_gain_fps_flips_and_errors() {
    let mut cam = Hm01b0::with_default_address(MockHm01b0I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    // Exposure set and readback.
    let lines = CameraControl::set_exposure_us(&mut cam, 10_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap() as u32, lines);
    let read_us = cam.read_exposure_us().unwrap();
    assert!((9_900..=10_100).contains(&read_us));

    // Analog + digital gain split/combine across all 4 octaves.
    assert_eq!(split_gain_q8(0), (0x00, MIN_GAIN_Q8));
    assert_eq!(split_gain_q8(256), (0x00, 0x0100));
    assert_eq!(split_gain_q8(512), (0x10, 0x0100));
    assert_eq!(split_gain_q8(1_024), (0x20, 0x0100));
    assert_eq!(split_gain_q8(2_048), (0x30, 0x0100));
    assert_eq!(combine_gain_q8(0x30, 0x03FF), MAX_GAIN_Q8);

    let achieved_gain = CameraControl::set_gain_q8(&mut cam, 1_536).unwrap(); // 6.0x
    assert_eq!(achieved_gain, 1_536);
    assert_eq!(cam.read_gain_q8().unwrap(), 1_536);

    // Frame rate validation and VTS update.
    assert_eq!(
        CameraControl::set_frame_rate_hz_x10(&mut cam, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    let achieved_fps = CameraControl::set_frame_rate_hz_x10(&mut cam, 150).unwrap();
    assert!((145..=155).contains(&achieved_fps));

    // Orientation + test pattern.
    CameraControl::set_hflip(&mut cam, true).unwrap();
    CameraControl::set_vflip(&mut cam, true).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, true));
    cam.set_test_pattern(TestPattern::ColorBar).unwrap();
    assert_eq!(cam.read_reg(reg::TEST_PATTERN_MODE).unwrap(), 0x01);

    let mut mock = cam.free();
    assert_eq!(mock.reset_count, 1);
    assert!(mock.commit_count >= 7);
    mock.fail_next = Some(ErrorKind::Nack);
    let mut cam = Hm01b0::with_default_address(mock);
    assert_eq!(cam.read_chip_id(), Err(Status::NO_DEVICE));
}

#[test]
fn steady_state_controls_allocate_nothing() {
    let mut cam = Hm01b0::with_default_address(MockHm01b0I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam).unwrap();
        let _ = CameraControl::set_exposure_us(&mut cam, 8_000).unwrap();
        let _ = cam.set_budget_capped_exposure_us(40_000, 2_000).unwrap();
        let _ = CameraControl::set_gain_q8(&mut cam, 768).unwrap();
        let _ = CameraControl::set_frame_rate_hz_x10(&mut cam, 200).unwrap();
        CameraControl::set_hflip(&mut cam, true).unwrap();
        CameraControl::set_vflip(&mut cam, false).unwrap();
        cam.set_test_pattern(TestPattern::ColorBar).unwrap();
        let _ = cam.read_exposure_us().unwrap();
        let _ = cam.read_gain_q8().unwrap();
        cam.trigger_one_shot().unwrap();
        CameraControl::stream_off(&mut cam).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_mode_and_fps_changes() {
    let mut cam = Hm01b0::with_default_address(MockHm01b0I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    assert_eq!(cam.vts(), Mode::Qvga324x244.info().vts_default);
    assert_eq!(cam.frame_period_us(), 33_331);
    let max_guarded = cam.max_exposure_us(2_000);
    assert!(max_guarded <= 31_331);

    let lines = cam.set_budget_capped_exposure_us(60_000, 2_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap(), lines);
    assert_eq!(cam.read_exposure_us().unwrap(), max_guarded);

    // Dropping to 15 fps doubles VTS and expands the exposure budget.
    let _ = CameraControl::set_frame_rate_hz_x10(&mut cam, 150).unwrap();
    let period_15 = cam.frame_period_us();
    assert!(period_15 > 65_000);
    let lines_15 = cam.set_budget_capped_exposure_us(50_000, 2_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap(), lines_15);
    let actual_15 = cam.read_exposure_us().unwrap();
    assert!(actual_15 <= period_15 - 2_000);
    assert!((49_800..=50_200).contains(&actual_15));
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_hm01b0::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Hm01b0::with_default_address(MockHm01b0I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 60_000, 2_000);
    assert!(max_us <= frame_us - 2_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 60_000, 2_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_hm01b0::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Hm01b0::with_default_address(MockHm01b0I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert!(min_vts < max_vts);

    let (vts_20, period_20) = dial_period(&mut cam, 50_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_20));
    assert!((49_800..=50_200).contains(&period_20));
    assert_eq!(cam.current_vts(), vts_20);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);
    assert_eq!(cam.vts_for_target_period_us(u32::MAX), max_vts);

    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_hm01b0::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Hm01b0::with_default_address(MockHm01b0I2c::new());
    let mut delay = NoopDelay;
    let rx_ok = MipiTimingValidator::new(50, 10_000, 1);
    let rx_strict_vblank = MipiTimingValidator::new(50, 15_000, 1);
    let rx_slow = MipiTimingValidator::new(30, 10_000, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // QVGA 324x244 mono 8-bit on DVP (VTS = 372, HTS = 376, 4.2 MHz pclk).
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 4_200_000);
    assert_eq!(m30.line_time_ns, 89_524);
    assert_eq!(m30.frame_period_us, 33_303);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 128);
    assert_eq!(m30.vblank_us, 11_459);
    assert_eq!(m30.mipi_lane_mbps, 34);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 11_459,
            required_vblank_us: 15_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 34,
            max_lane_mbps: 30,
        })
    );

    // Lengthen VTS to 500: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 500), Ok(500));
    assert_eq!(cam.clock_profile().vts, 500);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 44_762);
    assert!(m_long.frame_period_us > m30.frame_period_us);
    assert_eq!(m_long.vblank_lines, 256);
    assert_eq!(m_long.vblank_us, 22_918);
    assert!(m_long.vblank_us > m30.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m30.mipi_lane_mbps);

    // Shorten VTS back to 372: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 372), Ok(372));
    assert_eq!(cam.clock_profile().vts, 372);
    assert_eq!(cam.timing_metrics(), Ok(m30));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // QQVGA 160x120 reports 1.712 MHz pclk, 8 bpp, and 14 Mbps link rate.
    cam.configure_mode(Mode::Qqvga160x120).unwrap();
    let m_qqvga = cam.timing_metrics().unwrap();
    assert_eq!(m_qqvga.pixel_clock_hz, 1_712_000);
    assert_eq!(m_qqvga.line_time_ns, 126_168);
    assert_eq!(m_qqvga.frame_period_us, 33_308);
    assert_eq!(m_qqvga.fps_x10, 300);
    assert_eq!(m_qqvga.vblank_lines, 144);
    assert_eq!(m_qqvga.vblank_us, 18_168);
    assert_eq!(m_qqvga.mipi_lane_mbps, 14);

    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 264);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
