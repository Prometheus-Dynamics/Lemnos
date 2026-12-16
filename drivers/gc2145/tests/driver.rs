use lemnos_core::Status;
use lemnos_driver_gc2145::{
    CHIP_ID, CHIP_ID_HIGH, CHIP_ID_LOW, CameraControl, DEFAULT_ADDR, GAIN_CODE_MAX,
    GAIN_CODE_UNITY, Gc2145, Mode, OutputBus, Page, PixelFormat, SensorConfig, bits,
    code_to_gain_q8, gain_q8_to_code, reg,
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

struct MockGc2145I2c {
    pages: [[u8; 256]; 4],
    active_page: usize,
    reset_count: usize,
    fail_next: Option<ErrorKind>,
}

impl MockGc2145I2c {
    fn new() -> Self {
        let mut s = Self {
            pages: [[0u8; 256]; 4],
            active_page: 0,
            reset_count: 0,
            fail_next: None,
        };
        s.pages[0][reg::CHIP_ID_H as usize] = CHIP_ID_HIGH;
        s.pages[0][reg::CHIP_ID_L as usize] = CHIP_ID_LOW;
        s
    }

    fn write_reg(&mut self, addr: u8, val: u8) {
        if addr == reg::PAGE_SELECT {
            if (val & bits::SOFT_RESET) != 0 {
                self.reset_count += 1;
                self.active_page = 0;
            } else {
                self.active_page = (val & 0x03) as usize;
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

impl ErrorType for MockGc2145I2c {
    type Error = ErrorKind;
}

impl I2c for MockGc2145I2c {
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
    let mut mock = MockGc2145I2c::new();
    mock.pages[0][reg::CHIP_ID_H as usize] = 0x00;
    let mut bad = Gc2145::with_default_address(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.pages[0][reg::CHIP_ID_H as usize] = CHIP_ID_HIGH;
    let mut cam = Gc2145::with_default_address(mock);
    let mut delay = NoopDelay;

    let cfg = SensorConfig {
        mode: Mode::Uxga1600x1200,
        format: PixelFormat::Uyvy,
        bus: OutputBus::Mipi2Lane,
        hflip: true,
        vflip: false,
        colorbar: true,
    };
    let id = cam.init(&cfg, &mut delay).unwrap();
    assert_eq!(id, CHIP_ID);
    assert_eq!(cam.mode(), Mode::Uxga1600x1200);
    assert_eq!(cam.format(), PixelFormat::Uyvy);
    assert_eq!(cam.bus(), OutputBus::Mipi2Lane);
    assert!(!cam.is_streaming());

    // Stream on/off toggles Page 3 MIPI control register cleanly.
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(
        cam.read_page_reg(Page::P3, reg::P3_MIPI_CTRL).unwrap(),
        bits::MIPI_2LANE_ON
    );
    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.read_page_reg(Page::P3, reg::P3_MIPI_CTRL).unwrap(),
        bits::MIPI_OFF
    );

    // Cycle through QVGA, VGA, SVGA, UXGA and RGB565 / YUYV formats.
    for (mode, fmt) in [
        (Mode::Qvga320x240, PixelFormat::Rgb565),
        (Mode::Vga640x480, PixelFormat::Yuyv),
        (Mode::Svga800x600, PixelFormat::Uyvy),
        (Mode::Uxga1600x1200, PixelFormat::Rgb565),
    ] {
        cam.configure_mode(mode, fmt).unwrap();
        let info = mode.info();
        assert_eq!(
            cam.read_page_reg(Page::P0, reg::SUBSAMPLE).unwrap(),
            info.subsample
        );
        assert_eq!(
            cam.read_page_reg(Page::P0, reg::OUTPUT_FORMAT).unwrap(),
            fmt.reg_value()
        );
        let w = u16::from_be_bytes([
            cam.read_page_reg(Page::P0, reg::CROP_W_H).unwrap(),
            cam.read_page_reg(Page::P0, reg::CROP_W_L).unwrap(),
        ]);
        let h = u16::from_be_bytes([
            cam.read_page_reg(Page::P0, reg::CROP_H_H).unwrap(),
            cam.read_page_reg(Page::P0, reg::CROP_H_L).unwrap(),
        ]);
        assert_eq!((w, h), (info.width, info.height));
    }

    // Verify page-2 register read/write doesn't clobber page 0.
    cam.write_page_reg(Page::P2, 0x20, 0x5A).unwrap();
    assert_eq!(cam.read_page_reg(Page::P2, 0x20).unwrap(), 0x5A);
    assert_eq!(cam.read_chip_id().unwrap(), CHIP_ID);
}

#[test]
fn camera_control_exposure_gain_fps_flips_colorbar_and_errors() {
    let mut cam = Gc2145::with_default_address(MockGc2145I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    // DVP stream on/off toggles SYNC_PAD_IO_EN on Page 0.
    CameraControl::stream_on(&mut cam).unwrap();
    assert_eq!(
        cam.read_page_reg(Page::P0, reg::SYNC_PAD_IO_EN).unwrap(),
        bits::DVP_PADS_ON
    );
    CameraControl::stream_off(&mut cam).unwrap();
    assert_eq!(
        cam.read_page_reg(Page::P0, reg::SYNC_PAD_IO_EN).unwrap(),
        bits::DVP_PADS_OFF
    );

    // Exposure set and readback round-trip.
    let lines = CameraControl::set_exposure_us(&mut cam, 10_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap() as u32, lines);
    let read_us = cam.read_exposure_us().unwrap();
    assert!((9_900..=10_100).contains(&read_us));

    // Gain Q8.8 clamping and readback.
    assert_eq!(gain_q8_to_code(0), GAIN_CODE_UNITY);
    assert_eq!(gain_q8_to_code(256), GAIN_CODE_UNITY);
    assert_eq!(gain_q8_to_code(512), 0x80);
    assert_eq!(gain_q8_to_code(u16::MAX), GAIN_CODE_MAX);
    assert_eq!(code_to_gain_q8(0x80), 512);

    let code = CameraControl::set_gain_q8(&mut cam, 512).unwrap();
    assert_eq!(code, 0x80);
    assert_eq!(cam.read_gain_q8().unwrap(), 512);

    // Frame rate validation and adjustment.
    assert_eq!(
        CameraControl::set_frame_rate_hz_x10(&mut cam, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    let achieved = CameraControl::set_frame_rate_hz_x10(&mut cam, 150).unwrap();
    assert!((145..=155).contains(&achieved));

    // Hflip / Vflip + colorbar.
    CameraControl::set_hflip(&mut cam, true).unwrap();
    CameraControl::set_vflip(&mut cam, true).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, true));
    cam.set_colorbar(true).unwrap();
    assert_eq!(
        cam.read_page_reg(Page::P0, reg::DEBUG_MODE2).unwrap(),
        bits::DEBUG_COLORBAR
    );
    cam.set_colorbar(false).unwrap();
    assert_eq!(cam.read_page_reg(Page::P0, reg::DEBUG_MODE2).unwrap(), 0);

    // I2C NACK maps to Status::NO_DEVICE.
    let mut mock = cam.free();
    assert_eq!(mock.reset_count, 1);
    mock.fail_next = Some(ErrorKind::Nack);
    let mut cam = Gc2145::with_default_address(mock);
    assert_eq!(cam.read_chip_id(), Err(Status::NO_DEVICE));
}

#[test]
fn steady_state_controls_allocate_nothing() {
    let mut cam = Gc2145::with_default_address(MockGc2145I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam).unwrap();
        let _ = CameraControl::set_exposure_us(&mut cam, 8_000).unwrap();
        let _ = CameraControl::set_gain_q8(&mut cam, 384).unwrap();
        let _ = CameraControl::set_frame_rate_hz_x10(&mut cam, 250).unwrap();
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
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_gc2145::{EXPOSURE_MARGIN, MIN_EXPOSURE_LINES};

    let mut cam = Gc2145::with_default_address(MockGc2145I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let period_us = cam.frame_period_us();
    assert_eq!(period_us, 33_320);
    let max_us = cam.max_exposure_us(1_000);
    assert!(max_us <= period_us - 1_000);

    let applied = cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();
    assert!(applied <= cam.vts() - EXPOSURE_MARGIN);
    assert_eq!(cam.read_exposure_lines().unwrap(), applied);
    assert!(cam.read_exposure_us().unwrap() <= period_us - 1_000);

    assert_eq!(
        cam.set_budget_capped_exposure_us(10_000, period_us + 100),
        Ok(MIN_EXPOSURE_LINES)
    );

    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "GC2145 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_gc2145::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Gc2145::with_default_address(MockGc2145I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 100_000, 1_000);
    assert!(max_us <= frame_us - 1_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 100_000, 1_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_gc2145::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Gc2145::with_default_address(MockGc2145I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert!(min_vts < max_vts);

    let (vts_20, period_20) = dial_period(&mut cam, 50_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_20));
    assert!((49_800..=50_200).contains(&period_20));
    assert_eq!(cam.current_vts(), vts_20);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_gc2145::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Gc2145::with_default_address(MockGc2145I2c::new());
    let mut delay = NoopDelay;
    let rx_ok = MipiTimingValidator::new(400, 2_000, 2);
    let rx_strict_vblank = MipiTimingValidator::new(400, 5_000, 2);
    let rx_slow = MipiTimingValidator::new(300, 2_000, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // UXGA 1600x1200 on 2-lane MIPI (VTS = 1248, 16 bpp, 40 MHz pclk).
    let cfg = SensorConfig {
        mode: Mode::Uxga1600x1200,
        format: PixelFormat::Uyvy,
        bus: OutputBus::Mipi2Lane,
        hflip: false,
        vflip: false,
        colorbar: false,
    };
    cam.init(&cfg, &mut delay).unwrap();
    let m15 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m15.pixel_clock_hz, 40_000_000);
    assert_eq!(m15.line_time_ns, 53_400);
    assert_eq!(m15.frame_period_us, 66_643);
    assert_eq!(m15.fps_x10, 150);
    assert_eq!(m15.vblank_lines, 48);
    assert_eq!(m15.vblank_us, 2_563);
    assert_eq!(m15.mipi_lane_mbps, 320);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 2_563,
            required_vblank_us: 5_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 320,
            max_lane_mbps: 300,
        })
    );

    // Lengthen VTS to 1400: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 1_400), Ok(1_400));
    assert_eq!(cam.clock_profile().vts, 1_400);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 74_760);
    assert!(m_long.frame_period_us > m15.frame_period_us);
    assert_eq!(m_long.vblank_lines, 200);
    assert_eq!(m_long.vblank_us, 10_680);
    assert!(m_long.vblank_us > m15.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m15.mipi_lane_mbps);

    // Shorten VTS back to 1248: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 1_248), Ok(1_248));
    assert_eq!(cam.clock_profile().vts, 1_248);
    assert_eq!(cam.timing_metrics(), Ok(m15));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // VGA on DVP reports 1 lane, 30 MHz pclk, and 49.0 us line time.
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let p_dvp = cam.clock_profile();
    assert_eq!(p_dvp.lanes, 1);
    assert_eq!(p_dvp.bpp, 16);
    let m_dvp = cam.timing_metrics().unwrap();
    assert_eq!(m_dvp.pixel_clock_hz, 30_000_000);
    assert_eq!(m_dvp.line_time_ns, 49_000);
    assert_eq!(m_dvp.frame_period_us, 33_320);
    assert_eq!(m_dvp.mipi_lane_mbps, 480);

    let rx_dvp = MipiTimingValidator::new(500, 1_000, 1);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_dvp).unwrap();
        assert_eq!(p.vts, 680);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
