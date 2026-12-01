use lemnos_core::Status;
use lemnos_driver_ov3660::{
    CHIP_ID, CHIP_ID_HIGH, CHIP_ID_LOW, CameraControl, DEFAULT_ADDR, GAIN_CODE_MAX,
    GAIN_CODE_UNITY, Mode, OutputBus, Ov3660, PixelFormat, SensorConfig, bits, code_to_gain_q8,
    gain_q8_to_code, reg,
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

struct MockOv3660I2c {
    // Fixed-size sparse register table (zero heap allocation in steady state).
    regs: [(u16, u8); 64],
    count: usize,
    reset_count: usize,
    fail_next: Option<ErrorKind>,
}

impl MockOv3660I2c {
    fn new() -> Self {
        let mut s = Self {
            regs: [(0, 0); 64],
            count: 0,
            reset_count: 0,
            fail_next: None,
        };
        s.write_reg(reg::CHIP_ID_H, CHIP_ID_HIGH);
        s.write_reg(reg::CHIP_ID_L, CHIP_ID_LOW);
        s
    }

    fn write_reg(&mut self, addr: u16, val: u8) {
        if addr == reg::SYSTEM_CTROL0 && (val & 0x80) != 0 {
            self.reset_count += 1;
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

impl ErrorType for MockOv3660I2c {
    type Error = ErrorKind;
}

impl I2c for MockOv3660I2c {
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
fn probes_chip_id_and_configures_presets_and_formats() {
    let mut mock = MockOv3660I2c::new();
    mock.write_reg(reg::CHIP_ID_H, 0x00);
    let mut bad = Ov3660::with_default_address(mock);
    assert_eq!(bad.probe(), Err(Status::NOT_FOUND));

    let mut mock = bad.free();
    mock.write_reg(reg::CHIP_ID_H, CHIP_ID_HIGH);
    let mut cam = Ov3660::with_default_address(mock);
    let mut delay = NoopDelay;

    let cfg = SensorConfig {
        mode: Mode::Qxga2048x1536,
        format: PixelFormat::Raw8,
        bus: OutputBus::Mipi1Lane,
        hflip: true,
        vflip: false,
        colorbar: true,
    };
    let id = cam.init(&cfg, &mut delay).unwrap();
    assert_eq!(id, CHIP_ID);
    assert_eq!(cam.mode(), Mode::Qxga2048x1536);
    assert_eq!(cam.format(), PixelFormat::Raw8);
    assert_eq!(cam.bus(), OutputBus::Mipi1Lane);
    assert!(!cam.is_streaming());

    // Stream on/off toggles SYSTEM_CTROL0 and MIPI_CTRL00.
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(
        cam.read_reg(reg::SYSTEM_CTROL0).unwrap(),
        bits::SYS_STREAM_ON
    );
    assert_eq!(cam.read_reg(reg::MIPI_CTRL00).unwrap(), bits::MIPI_ACTIVE);
    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(cam.read_reg(reg::SYSTEM_CTROL0).unwrap(), bits::SYS_STANDBY);
    assert_eq!(cam.read_reg(reg::MIPI_CTRL00).unwrap(), bits::MIPI_STANDBY);

    // Cycle through QVGA, VGA, XGA, QXGA and UYVY / YUYV / RGB565 / RAW8.
    for (mode, fmt) in [
        (Mode::Qvga320x240, PixelFormat::Rgb565),
        (Mode::Vga640x480, PixelFormat::Uyvy),
        (Mode::Xga1024x768, PixelFormat::Yuyv),
        (Mode::Qxga2048x1536, PixelFormat::Raw8),
    ] {
        cam.configure_mode(mode, fmt).unwrap();
        let info = mode.info();
        let w = u16::from_be_bytes([
            cam.read_reg(reg::TIMING_DVPHO_H).unwrap(),
            cam.read_reg(reg::TIMING_DVPHO_L).unwrap(),
        ]);
        let h = u16::from_be_bytes([
            cam.read_reg(reg::TIMING_DVPVO_H).unwrap(),
            cam.read_reg(reg::TIMING_DVPVO_L).unwrap(),
        ]);
        assert_eq!((w, h), (info.width, info.height));
        let (fc0, mux) = fmt.reg_pair();
        assert_eq!(cam.read_reg(reg::FORMAT_CONTROL00).unwrap(), fc0);
        assert_eq!(cam.read_reg(reg::ISP_FORMAT_MUX).unwrap(), mux);
    }
}

#[test]
fn camera_control_exposure_gain_fps_flips_colorbar_and_errors() {
    let mut cam = Ov3660::with_default_address(MockOv3660I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    // 20-bit exposure write & readback.
    let lines = CameraControl::set_exposure_us(&mut cam, 10_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap() as u32, lines);
    let read_us = cam.read_exposure_us().unwrap();
    assert!((9_900..=10_100).contains(&read_us));

    // 10-bit gain clamping and Q8.8 round-trip.
    assert_eq!(gain_q8_to_code(0), GAIN_CODE_UNITY);
    assert_eq!(gain_q8_to_code(256), GAIN_CODE_UNITY);
    assert_eq!(gain_q8_to_code(1024), 0x0040);
    assert_eq!(gain_q8_to_code(u16::MAX), GAIN_CODE_MAX);
    assert_eq!(code_to_gain_q8(0x0040), 1024);

    let code = CameraControl::set_gain_q8(&mut cam, 1024).unwrap();
    assert_eq!(code, 0x0040);
    assert_eq!(cam.read_gain_q8().unwrap(), 1024);

    // Frame rate validation and VTS update.
    assert_eq!(
        CameraControl::set_frame_rate_hz_x10(&mut cam, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    let achieved = CameraControl::set_frame_rate_hz_x10(&mut cam, 150).unwrap();
    assert!((145..=155).contains(&achieved));

    // HFLIP / VFLIP preserve binning bits.
    CameraControl::set_hflip(&mut cam, true).unwrap();
    CameraControl::set_vflip(&mut cam, true).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, true));
    assert_eq!(
        cam.read_reg(reg::TIMING_TC_REG20).unwrap(),
        bits::TC20_VBIN | bits::TC20_VFLIP
    );
    assert_eq!(
        cam.read_reg(reg::TIMING_TC_REG21).unwrap(),
        bits::TC21_HBIN | bits::TC21_HFLIP
    );

    // Colorbar test pattern toggle.
    cam.set_colorbar(true).unwrap();
    assert_eq!(
        cam.read_reg(reg::PRE_ISP_TEST_SETTING).unwrap(),
        bits::TEST_COLORBAR_ENABLE
    );
    cam.set_colorbar(false).unwrap();
    assert_eq!(cam.read_reg(reg::PRE_ISP_TEST_SETTING).unwrap(), 0x00);

    // I2C NACK maps to Status::NO_DEVICE.
    let mut mock = cam.free();
    assert_eq!(mock.reset_count, 1);
    mock.fail_next = Some(ErrorKind::Nack);
    let mut cam = Ov3660::with_default_address(mock);
    assert_eq!(cam.read_chip_id(), Err(Status::NO_DEVICE));
}

#[test]
fn steady_state_controls_allocate_nothing() {
    let mut cam = Ov3660::with_default_address(MockOv3660I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam).unwrap();
        let _ = CameraControl::set_exposure_us(&mut cam, 8_000).unwrap();
        let _ = CameraControl::set_gain_q8(&mut cam, 512).unwrap();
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
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_ov3660::{EXPOSURE_MARGIN, MIN_EXPOSURE_LINES};

    let mut cam = Ov3660::with_default_address(MockOv3660I2c::new());
    let mut delay = NoopDelay;
    cam.init(&SensorConfig::new(), &mut delay).unwrap();

    let period_us = cam.frame_period_us();
    assert!(period_us > 33_000);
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
    assert_eq!(allocs, 0, "OV3660 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov3660::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov3660::with_default_address(MockOv3660I2c::new());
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
    use lemnos_driver_ov3660::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov3660::with_default_address(MockOv3660I2c::new());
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
    use lemnos_driver_ov3660::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Ov3660::with_default_address(MockOv3660I2c::new());
    let mut delay = NoopDelay;
    let rx_ok = MipiTimingValidator::new(500, 1_000, 1);
    let rx_strict_vblank = MipiTimingValidator::new(500, 5_000, 1);
    let rx_slow = MipiTimingValidator::new(400, 1_000, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // QXGA 2048x1536 RAW8 on 1-lane MIPI (VTS = 1568, 8 bpp, 54 MHz pclk).
    let cfg = SensorConfig {
        mode: Mode::Qxga2048x1536,
        format: PixelFormat::Raw8,
        bus: OutputBus::Mipi1Lane,
        hflip: false,
        vflip: false,
        colorbar: false,
    };
    cam.init(&cfg, &mut delay).unwrap();
    let m15 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m15.pixel_clock_hz, 54_000_000);
    assert_eq!(m15.line_time_ns, 42_593);
    assert_eq!(m15.frame_period_us, 66_785);
    assert_eq!(m15.fps_x10, 150);
    assert_eq!(m15.vblank_lines, 32);
    assert_eq!(m15.vblank_us, 1_363);
    assert_eq!(m15.mipi_lane_mbps, 432);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 1_363,
            required_vblank_us: 5_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 432,
            max_lane_mbps: 400,
        })
    );

    // Lengthen VTS to 1700: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 1_700), Ok(1_700));
    assert_eq!(cam.clock_profile().vts, 1_700);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 72_407);
    assert!(m_long.frame_period_us > m15.frame_period_us);
    assert_eq!(m_long.vblank_lines, 164);
    assert_eq!(m_long.vblank_us, 6_985);
    assert!(m_long.vblank_us > m15.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m15.mipi_lane_mbps);

    // Shorten VTS back to 1568: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 1_568), Ok(1_568));
    assert_eq!(cam.clock_profile().vts, 1_568);
    assert_eq!(cam.timing_metrics(), Ok(m15));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // VGA on DVP reports 1 lane, 16 bpp, 56 MHz pclk, and 33.9 us line time.
    cam.init(&SensorConfig::new(), &mut delay).unwrap();
    let p_dvp = cam.clock_profile();
    assert_eq!(p_dvp.lanes, 1);
    assert_eq!(p_dvp.bpp, 16);
    let m_dvp = cam.timing_metrics().unwrap();
    assert_eq!(m_dvp.pixel_clock_hz, 56_000_000);
    assert_eq!(m_dvp.line_time_ns, 33_929);
    assert_eq!(m_dvp.frame_period_us, 33_386);
    assert_eq!(m_dvp.fps_x10, 300);
    assert_eq!(m_dvp.vblank_lines, 504);
    assert_eq!(m_dvp.vblank_us, 17_100);
    assert_eq!(m_dvp.mipi_lane_mbps, 896);

    let rx_dvp = MipiTimingValidator::new(900, 1_000, 1);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_dvp).unwrap();
        assert_eq!(p.vts, 984);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
