use lemnos_core::Status;
use lemnos_driver_ov7725::{
    CHIP_ID, CHIP_ID_HIGH, CHIP_ID_LOW, CameraControl, DEFAULT_ADDR, MAX_GAIN_Q8, MIN_GAIN_Q8,
    Mode, Ov7725, PixelFormat, SensorConfig, bits, code_to_gain_q8, gain_q8_to_code, reg,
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

struct MockOv7725I2c {
    regs: [u8; 256],
    reset_count: usize,
    fail_next: Option<ErrorKind>,
}

impl MockOv7725I2c {
    fn new() -> Self {
        let mut s = Self {
            regs: [0u8; 256],
            reset_count: 0,
            fail_next: None,
        };
        s.regs[reg::PID as usize] = CHIP_ID_HIGH;
        s.regs[reg::VER as usize] = CHIP_ID_LOW;
        s
    }
}

impl ErrorType for MockOv7725I2c {
    type Error = ErrorKind;
}

impl I2c for MockOv7725I2c {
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
        let mut reg_ptr: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.len() == 1 {
                        reg_ptr = Some(bytes[0]);
                    } else if bytes.len() >= 2 {
                        let (addr, val) = (bytes[0], bytes[1]);
                        if addr == reg::COM7 && (val & bits::COM7_RESET) != 0 {
                            self.reset_count += 1;
                        }
                        self.regs[addr as usize] = val;
                        reg_ptr = Some(addr);
                    }
                }
                Operation::Read(buf) => {
                    let addr = reg_ptr.unwrap_or(0);
                    for slot in buf.iter_mut() {
                        *slot = self.regs[addr as usize];
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn probes_chip_id_configures_presets_formats_and_aec_agc() {
    let mut mock = MockOv7725I2c::new();
    mock.regs[reg::PID as usize] = 0x00;
    let mut bad = Ov7725::with_default_address(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.regs[reg::PID as usize] = CHIP_ID_HIGH;
    let mut cam = Ov7725::with_default_address(mock);
    let mut delay = NoopDelay;

    let cfg = SensorConfig {
        mode: Mode::Qvga320x240,
        format: PixelFormat::Uyvy,
        auto_exposure_gain: true,
        hflip: true,
        vflip: false,
        colorbar: true,
    };
    assert_eq!(cam.init(&cfg, &mut delay).unwrap(), CHIP_ID);
    assert_eq!(cam.mode(), Mode::Qvga320x240);
    assert_eq!(cam.format(), PixelFormat::Uyvy);
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.read_reg(reg::COM7).unwrap(),
        bits::COM7_RES_QVGA | bits::COM7_FMT_YUV
    );
    assert_eq!(
        cam.read_reg(reg::COM3).unwrap(),
        bits::COM3_HFLIP | bits::COM3_SWAP_YUV
    );
    assert_eq!(
        cam.read_reg(reg::COM8).unwrap(),
        bits::COM8_BASE | bits::COM8_AGC | bits::COM8_AWB | bits::COM8_AEC
    );
    assert_eq!(cam.read_reg(reg::COM17).unwrap(), bits::COM17_COLORBAR);

    // Cycle formats and modes.
    for (mode, fmt) in [
        (Mode::Vga640x480, PixelFormat::Rgb565),
        (Mode::Qvga320x240, PixelFormat::Yuyv),
        (Mode::Vga640x480, PixelFormat::Uyvy),
    ] {
        cam.configure_mode(mode, fmt).unwrap();
        let info = mode.info();
        assert_eq!(
            cam.read_reg(reg::HOUTSIZE).unwrap(),
            (info.width >> 2) as u8
        );
        assert_eq!(
            cam.read_reg(reg::VOUTSIZE).unwrap(),
            (info.height >> 1) as u8
        );
    }

    cam.set_auto_exposure_gain(false).unwrap();
    assert_eq!(cam.read_reg(reg::COM8).unwrap(), bits::COM8_BASE);
}

#[test]
fn camera_control_exposure_gain_fps_flips_colorbar_and_errors() {
    let mut cam = Ov7725::with_default_address(MockOv7725I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    CameraControl::stream_on(&mut cam).unwrap();
    assert_eq!(cam.read_reg(reg::COM2).unwrap(), bits::COM2_ACTIVE);
    CameraControl::stream_off(&mut cam).unwrap();
    assert_eq!(cam.read_reg(reg::COM2).unwrap(), bits::COM2_SOFT_SLEEP);

    let lines = CameraControl::set_exposure_us(&mut cam, 10_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap() as u32, lines);
    let read_us = cam.read_exposure_us().unwrap();
    assert!((9_900..=10_100).contains(&read_us));

    // Split binary+fractional gain encoding across all 5 octaves.
    assert_eq!(gain_q8_to_code(0), 0x00);
    assert_eq!(code_to_gain_q8(0x00), MIN_GAIN_Q8);
    assert_eq!(gain_q8_to_code(512), 0x10);
    assert_eq!(code_to_gain_q8(0x10), 512);
    assert_eq!(gain_q8_to_code(1_024), 0x30);
    assert_eq!(code_to_gain_q8(0x30), 1_024);
    assert_eq!(gain_q8_to_code(2_048), 0x70);
    assert_eq!(code_to_gain_q8(0x70), 2_048);
    assert_eq!(gain_q8_to_code(4_096), 0xF0);
    assert_eq!(code_to_gain_q8(0xF0), 4_096);
    assert_eq!(gain_q8_to_code(u16::MAX), 0xFF);
    assert_eq!(code_to_gain_q8(0xFF), MAX_GAIN_Q8);

    let code = CameraControl::set_gain_q8(&mut cam, 1_024).unwrap();
    assert_eq!(code, 0x30);
    assert_eq!(cam.read_gain_q8().unwrap(), 1_024);

    assert_eq!(
        CameraControl::set_frame_rate_hz_x10(&mut cam, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    let achieved = CameraControl::set_frame_rate_hz_x10(&mut cam, 300).unwrap();
    assert!((295..=305).contains(&achieved));

    CameraControl::set_hflip(&mut cam, true).unwrap();
    CameraControl::set_vflip(&mut cam, true).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, true));
    cam.set_colorbar(true).unwrap();
    assert_eq!(cam.read_reg(reg::COM17).unwrap(), bits::COM17_COLORBAR);
    cam.set_colorbar(false).unwrap();
    assert_eq!(cam.read_reg(reg::COM17).unwrap(), 0x00);

    let mut mock = cam.free();
    assert_eq!(mock.reset_count, 1);
    mock.fail_next = Some(ErrorKind::Nack);
    let mut cam = Ov7725::with_default_address(mock);
    assert_eq!(cam.read_chip_id(), Err(Status::NO_DEVICE));
}

#[test]
fn steady_state_controls_allocate_nothing() {
    let mut cam = Ov7725::with_default_address(MockOv7725I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam).unwrap();
        let _ = CameraControl::set_exposure_us(&mut cam, 8_000).unwrap();
        let _ = cam.set_budget_capped_exposure_us(20_000, 1_000).unwrap();
        let _ = CameraControl::set_gain_q8(&mut cam, 768).unwrap();
        let _ = CameraControl::set_frame_rate_hz_x10(&mut cam, 300).unwrap();
        CameraControl::set_hflip(&mut cam, true).unwrap();
        CameraControl::set_vflip(&mut cam, false).unwrap();
        cam.set_colorbar(true).unwrap();
        let _ = cam.read_exposure_us().unwrap();
        let _ = cam.read_gain_q8().unwrap();
        CameraControl::stream_off(&mut cam).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_mode_and_fps_changes() {
    let mut cam = Ov7725::with_default_address(MockOv7725I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    assert_eq!(cam.vts(), Mode::Vga640x480.info().base_vts);
    let period_60 = cam.frame_period_us();
    assert_eq!(period_60, 16_677);
    let max_guarded = cam.max_exposure_us(1_500);
    assert!(max_guarded <= period_60 - 1_500);

    // Oversized desired exposure is capped inside frame period minus vblank guard.
    let lines = cam.set_budget_capped_exposure_us(50_000, 1_500).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap(), lines);
    assert_eq!(cam.read_exposure_us().unwrap(), max_guarded);

    // Dropping frame rate to 30 fps doubles VTS and expands the exposure budget.
    let _ = CameraControl::set_frame_rate_hz_x10(&mut cam, 300).unwrap();
    let period_30 = cam.frame_period_us();
    assert!(period_30 > 32_000);
    let lines_30 = cam.set_budget_capped_exposure_us(25_000, 1_500).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap(), lines_30);
    assert!(cam.read_exposure_us().unwrap() <= period_30 - 1_500);
    assert!(cam.read_exposure_us().unwrap() >= 24_900);
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov7725::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov7725::with_default_address(MockOv7725I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 40_000, 1_200);
    assert!(max_us <= frame_us - 1_200);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 40_000, 1_200);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov7725::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov7725::with_default_address(MockOv7725I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert!(min_vts < max_vts);

    let (vts_30, period_30) = dial_period(&mut cam, 33_333).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_30));
    assert!((33_200..=33_500).contains(&period_30));
    assert_eq!(cam.current_vts(), vts_30);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);
    assert_eq!(cam.vts_for_target_period_us(u32::MAX), max_vts);

    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 50_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov7725::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Ov7725::with_default_address(MockOv7725I2c::new());
    let mut delay = NoopDelay;
    let rx_ok = MipiTimingValidator::new(400, 500, 1);
    let rx_strict_vblank = MipiTimingValidator::new(400, 5_000, 1);
    let rx_slow = MipiTimingValidator::new(300, 500, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // VGA 640x480 RGB565 on DVP (VTS = 510, 16 bpp, 24 MHz pclk).
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let m60 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m60.pixel_clock_hz, 24_000_000);
    assert_eq!(m60.line_time_ns, 32_667);
    assert_eq!(m60.frame_period_us, 16_660);
    assert_eq!(m60.fps_x10, 600);
    assert_eq!(m60.vblank_lines, 30);
    assert_eq!(m60.vblank_us, 980);
    assert_eq!(m60.mipi_lane_mbps, 384);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 980,
            required_vblank_us: 5_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 384,
            max_lane_mbps: 300,
        })
    );

    // Lengthen VTS to 680: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 680), Ok(680));
    assert_eq!(cam.clock_profile().vts, 680);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 22_213);
    assert!(m_long.frame_period_us > m60.frame_period_us);
    assert_eq!(m_long.vblank_lines, 200);
    assert_eq!(m_long.vblank_us, 6_533);
    assert!(m_long.vblank_us > m60.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m60.mipi_lane_mbps);

    // Shorten VTS back to 510: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 510), Ok(510));
    assert_eq!(cam.clock_profile().vts, 510);
    assert_eq!(cam.timing_metrics(), Ok(m60));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // QVGA 320x240 reports 12 MHz pclk and 59.9 us line time.
    cam.configure_mode(Mode::Qvga320x240, PixelFormat::Yuyv)
        .unwrap();
    let m_qvga = cam.timing_metrics().unwrap();
    assert_eq!(m_qvga.pixel_clock_hz, 12_000_000);
    assert_eq!(m_qvga.line_time_ns, 59_917);
    assert_eq!(m_qvga.frame_period_us, 16_657);
    assert_eq!(m_qvga.fps_x10, 600);
    assert_eq!(m_qvga.vblank_lines, 38);
    assert_eq!(m_qvga.vblank_us, 2_277);
    assert_eq!(m_qvga.mipi_lane_mbps, 192);

    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 278);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
