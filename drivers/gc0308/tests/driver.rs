use lemnos_core::Status;
use lemnos_driver_gc0308::{
    CHIP_ID, CameraControl, DEFAULT_ADDR, GAIN_CODE_MAX, GAIN_CODE_UNITY, Gc0308, Mode, Page,
    PixelFormat, SensorConfig, bits, code_to_gain_q8, gain_q8_to_code, reg,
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

struct MockGc0308I2c {
    pages: [[u8; 256]; 2],
    active_page: usize,
    reset_count: usize,
    fail_next: Option<ErrorKind>,
}

impl MockGc0308I2c {
    fn new() -> Self {
        let mut s = Self {
            pages: [[0u8; 256]; 2],
            active_page: 0,
            reset_count: 0,
            fail_next: None,
        };
        s.pages[0][reg::CHIP_ID as usize] = CHIP_ID;
        s
    }

    fn write_reg(&mut self, addr: u8, val: u8) {
        if addr == reg::PAGE_SELECT {
            if (val & bits::SOFT_RESET) != 0 {
                self.reset_count += 1;
                self.active_page = 0;
            } else {
                self.active_page = (val & 0x01) as usize;
            }
            return;
        }
        self.pages[self.active_page][addr as usize] = val;
    }

    fn read_reg(&self, addr: u8) -> u8 {
        if addr == reg::PAGE_SELECT {
            return self.active_page as u8;
        }
        self.pages[self.active_page][addr as usize]
    }
}

impl ErrorType for MockGc0308I2c {
    type Error = ErrorKind;
}

impl I2c for MockGc0308I2c {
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
                        self.write_reg(bytes[0], bytes[1]);
                        reg_ptr = Some(bytes[0]);
                    }
                }
                Operation::Read(buf) => {
                    let addr = reg_ptr.unwrap_or(0);
                    for slot in buf.iter_mut() {
                        *slot = self.read_reg(addr);
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn probes_chip_id_switches_pages_and_configures_presets() {
    let mut mock = MockGc0308I2c::new();
    mock.pages[0][reg::CHIP_ID as usize] = 0x00;
    let mut bad = Gc0308::with_default_address(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.pages[0][reg::CHIP_ID as usize] = CHIP_ID;
    let mut cam = Gc0308::with_default_address(mock);
    let mut delay = NoopDelay;

    let cfg = SensorConfig {
        mode: Mode::Qvga320x240,
        format: PixelFormat::Uyvy,
        hflip: true,
        vflip: false,
        colorbar: true,
    };
    assert_eq!(cam.init(&cfg, &mut delay).unwrap(), CHIP_ID);
    assert_eq!(cam.mode(), Mode::Qvga320x240);
    assert_eq!(cam.format(), PixelFormat::Uyvy);
    assert!(!cam.is_streaming());

    for (mode, fmt) in [
        (Mode::Qqvga160x120, PixelFormat::Rgb565),
        (Mode::Qvga320x240, PixelFormat::Yuyv),
        (Mode::Vga640x480, PixelFormat::Uyvy),
    ] {
        cam.configure_mode(mode, fmt).unwrap();
        assert_eq!(
            cam.read_page_reg(Page::P0, reg::SUBSAMPLE_MODE).unwrap(),
            mode.info().subsample
        );
        assert_eq!(
            cam.read_page_reg(Page::P0, reg::OUTPUT_FORMAT).unwrap(),
            fmt.reg_value()
        );
    }

    cam.write_page_reg(Page::P1, 0x10, 0xA5).unwrap();
    assert_eq!(cam.read_page_reg(Page::P1, 0x10).unwrap(), 0xA5);
    assert_eq!(cam.read_chip_id().unwrap(), CHIP_ID);
}

#[test]
fn camera_control_exposure_gain_fps_flips_colorbar_and_errors() {
    let mut cam = Gc0308::with_default_address(MockGc0308I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    CameraControl::stream_on(&mut cam).unwrap();
    assert_eq!(
        cam.read_page_reg(Page::P0, reg::OUTPUT_EN).unwrap(),
        bits::DVP_OUT_ON
    );
    CameraControl::stream_off(&mut cam).unwrap();
    assert_eq!(
        cam.read_page_reg(Page::P0, reg::OUTPUT_EN).unwrap(),
        bits::DVP_OUT_OFF
    );

    let lines = CameraControl::set_exposure_us(&mut cam, 10_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap() as u32, lines);
    let read_us = cam.read_exposure_us().unwrap();
    assert!((9_900..=10_100).contains(&read_us));

    assert_eq!(gain_q8_to_code(0), GAIN_CODE_UNITY);
    assert_eq!(gain_q8_to_code(256), GAIN_CODE_UNITY);
    assert_eq!(gain_q8_to_code(512), 0x20);
    assert_eq!(gain_q8_to_code(u16::MAX), GAIN_CODE_MAX);
    assert_eq!(code_to_gain_q8(0x20), 512);

    let code = CameraControl::set_gain_q8(&mut cam, 512).unwrap();
    assert_eq!(code, 0x20);
    assert_eq!(cam.read_gain_q8().unwrap(), 512);

    assert_eq!(
        CameraControl::set_frame_rate_hz_x10(&mut cam, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    let achieved = CameraControl::set_frame_rate_hz_x10(&mut cam, 150).unwrap();
    assert!((145..=155).contains(&achieved));

    CameraControl::set_hflip(&mut cam, true).unwrap();
    CameraControl::set_vflip(&mut cam, true).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, true));
    cam.set_colorbar(true).unwrap();
    assert_eq!(
        cam.read_page_reg(Page::P0, reg::DEBUG_MODE).unwrap(),
        bits::DEBUG_COLORBAR
    );
    cam.set_colorbar(false).unwrap();
    assert_eq!(cam.read_page_reg(Page::P0, reg::DEBUG_MODE).unwrap(), 0);

    let mut mock = cam.free();
    assert_eq!(mock.reset_count, 1);
    mock.fail_next = Some(ErrorKind::Nack);
    let mut cam = Gc0308::with_default_address(mock);
    assert_eq!(cam.read_chip_id(), Err(Status::NO_DEVICE));
}

#[test]
fn steady_state_controls_allocate_nothing() {
    let mut cam = Gc0308::with_default_address(MockGc0308I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam).unwrap();
        let _ = CameraControl::set_exposure_us(&mut cam, 8_000).unwrap();
        let _ = cam.set_budget_capped_exposure_us(50_000, 2_000).unwrap();
        let _ = CameraControl::set_gain_q8(&mut cam, 384).unwrap();
        let _ = CameraControl::set_frame_rate_hz_x10(&mut cam, 200).unwrap();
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
    let mut cam = Gc0308::with_default_address(MockGc0308I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    assert_eq!(cam.vts(), Mode::Vga640x480.info().vts_default);
    assert_eq!(cam.frame_period_us(), 33_317);
    let max_guarded = cam.max_exposure_us(2_000);
    assert!(max_guarded <= 31_317);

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
    use lemnos_driver_gc0308::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Gc0308::with_default_address(MockGc0308I2c::new());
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
    use lemnos_driver_gc0308::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Gc0308::with_default_address(MockGc0308I2c::new());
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
    use lemnos_driver_gc0308::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Gc0308::with_default_address(MockGc0308I2c::new());
    let mut delay = NoopDelay;
    let rx_ok = MipiTimingValidator::new(250, 2_000, 1);
    let rx_strict_vblank = MipiTimingValidator::new(250, 10_000, 1);
    let rx_slow = MipiTimingValidator::new(150, 2_000, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // VGA 640x480 RGB565 on DVP (VTS = 528, HTS = 757, 16 bpp, 12 MHz pclk).
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 12_000_000);
    assert_eq!(m30.line_time_ns, 63_083);
    assert_eq!(m30.frame_period_us, 33_308);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 48);
    assert_eq!(m30.vblank_us, 3_028);
    assert_eq!(m30.mipi_lane_mbps, 192);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 3_028,
            required_vblank_us: 10_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 192,
            max_lane_mbps: 150,
        })
    );

    // Lengthen VTS to 700: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 700), Ok(700));
    assert_eq!(cam.clock_profile().vts, 700);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 44_158);
    assert!(m_long.frame_period_us > m30.frame_period_us);
    assert_eq!(m_long.vblank_lines, 220);
    assert_eq!(m_long.vblank_us, 13_878);
    assert!(m_long.vblank_us > m30.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m30.mipi_lane_mbps);

    // Shorten VTS back to 528: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 528), Ok(528));
    assert_eq!(cam.clock_profile().vts, 528);
    assert_eq!(cam.timing_metrics(), Ok(m30));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // QVGA 320x240 updates active_height and vblank cleanly.
    cam.configure_mode(Mode::Qvga320x240, PixelFormat::Yuyv)
        .unwrap();
    let m_qvga = cam.timing_metrics().unwrap();
    assert_eq!(m_qvga.vblank_lines, 288);
    assert_eq!(m_qvga.mipi_lane_mbps, 192);

    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 528);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
