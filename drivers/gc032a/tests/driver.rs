use std::collections::VecDeque;

use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_gc032a::{
    CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Gc032a, InterfaceMode, Mode, Page, PixelFormat,
    RegVal, SensorConfig, reg,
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
struct MockGc032aBus {
    expected_addr: u8,
    page: usize,
    pages: [[u8; 256]; 4],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockGc032aBus {
    fn new(addr: u8, chip_id: u16) -> Self {
        let mut pages = [[0u8; 256]; 4];
        let [hi, lo] = chip_id.to_be_bytes();
        pages[0][usize::from(reg::CHIP_ID_H)] = hi;
        pages[0][usize::from(reg::CHIP_ID_L)] = lo;
        Self {
            expected_addr: addr,
            page: 0,
            pages,
            fail_queue: VecDeque::new(),
        }
    }

    fn reg(&self, page: Page, r: u8) -> u8 {
        self.pages[page as usize][usize::from(r)]
    }
}

impl ErrorType for MockGc032aBus {
    type Error = MockErr;
}

impl I2c for MockGc032aBus {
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
                    2 => {
                        let r = bytes[0];
                        let v = bytes[1];
                        if r == reg::PAGE_SELECT {
                            if (v & reg::SOFT_RESET) != 0 {
                                self.page = 0;
                            } else {
                                self.page = usize::from(v & 0x03);
                            }
                        } else {
                            self.pages[self.page][usize::from(r)] = v;
                        }
                    }
                    other => panic!("unexpected GC032A I2C write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 1);
                    let r = active_reg.expect("8-bit reg addr must precede read");
                    buf[0] = self.pages[self.page][usize::from(r)];
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_config_and_probes_chip_id() {
    assert_eq!(
        Gc032a::new(MockGc032aBus::new(0x00, CHIP_ID), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Gc032a::new(MockGc032aBus::new(0x78, CHIP_ID), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Gc032a::new(
            MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID),
            SensorConfig::new(DEFAULT_ADDRESS).with_pixel_rate_hz(0),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, 0x9B00));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut ok = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    assert_eq!(ok.probe(), Ok(CHIP_ID));
}

#[test]
fn configure_modes_formats_spi_interface_flips_and_colorbar() {
    let mut cam = Gc032a::new(
        MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_format(PixelFormat::Uyvy)
            .with_interface(InterfaceMode::Spi)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Qvga320x240, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.mode_info().width, 320);
    assert_eq!(cam.mode_info().height, 240);
    assert_eq!(cam.interface(), InterfaceMode::Spi);
    assert_eq!(cam.pixel_format(), PixelFormat::Uyvy);
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().reg(Page::P0, reg::SUBSAMPLE_MODE), 0x22);
    assert_eq!(cam.bus().reg(Page::P0, reg::OUTPUT_FORMAT), 0x00);
    assert_eq!(cam.bus().reg(Page::P3, reg::P3_SPI_CTRL), 0x01);
    assert_eq!(
        cam.bus().reg(Page::P0, reg::PAD_OUTPUT_EN),
        reg::PAD_STANDBY
    );
    assert_eq!(
        cam.bus().reg(Page::P0, reg::CISCTL_MODE1),
        reg::CISCTL_BASE | reg::CISCTL_HFLIP | reg::CISCTL_VFLIP
    );

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(cam.bus().reg(Page::P0, reg::PAD_OUTPUT_EN), reg::PAD_SPI_ON);

    cam.set_pixel_format(PixelFormat::Yuyv).unwrap();
    assert_eq!(cam.bus().reg(Page::P0, reg::OUTPUT_FORMAT), 0x02);

    cam.set_aec_enabled(true).unwrap();
    assert!(cam.aec_enabled());
    assert_eq!(cam.bus().reg(Page::P0, reg::AEC_EN), 0x01);

    // Increase vblank, set long exposure, shrink vblank, verify exposure re-clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(150).unwrap(), 150);
    assert_eq!(cam.vblank(), 520);
    assert_eq!(cam.set_exposure_lines(900).unwrap(), 900);
    assert_eq!(cam.set_vblank(20).unwrap(), 20);
    assert_eq!(cam.exposure_lines(), 500 - EXPOSURE_MARGIN);

    cam.set_colorbar(true).unwrap();
    assert!(cam.colorbar());
    assert_eq!(
        cam.bus().reg(Page::P0, reg::DEBUG_MODE),
        reg::DEBUG_COLORBAR
    );

    let custom = [RegVal::new(Page::P1, 0x20, 0x5A), RegVal::p0(0x50, 0x01)];
    cam.init_with_table(&custom, Mode::Qqvga160x120.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().reg(Page::P1, 0x20), 0x5A);
    assert_eq!(cam.bus().reg(Page::P0, 0x50), 0x01);
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 150 lines @ 800 / 12 MHz = 10_000 us
        assert_eq!(ctrl.set_exposure_us(10_000), Ok(150));
        assert_eq!(ctrl.set_gain_q8(512), Ok(512));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.bus().reg(Page::P0, reg::PAD_OUTPUT_EN),
        reg::PAD_STANDBY
    );

    cam.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 10_000)?;
        cam.set_budget_capped_exposure_us(60_000, 2_000)?;
        CameraControl::set_gain_q8(&mut cam, 512)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        cam.set_colorbar(true)?;
        cam.set_colorbar(false)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_vblank_and_fps() {
    let mut cam = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();

    assert_eq!(cam.frame_period_us(), 33_333);
    let max_guarded = cam.max_exposure_us(2_000);
    assert!(max_guarded <= 31_333);

    let lines = cam.set_budget_capped_exposure_us(80_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines);
    assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);

    // Dropping to 15 fps doubles VTS (1000 lines) and frame period (66_667 us).
    assert_eq!(cam.set_frame_rate_hz_x10(150), Ok(150));
    assert_eq!(cam.frame_period_us(), 66_667);
    let lines_15 = cam.set_budget_capped_exposure_us(50_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines_15);
    let actual_15 = cam.mode_info().lines_to_exposure_us(lines_15);
    assert!(actual_15 <= 64_667);
    assert!((49_900..=50_100).contains(&actual_15));
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_gc032a::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 80_000, 2_000);
    assert!(max_us <= frame_us - 2_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 80_000, 2_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_gc032a::FrameRateVtsControl;

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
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
    use lemnos_driver_gc032a::{
        FrameRateVtsControl, MipiTimingError, MipiTimingValidator, SensorClockProfile,
        SensorTimingInfo,
    };

    let mut cam = Gc032a::with_default_address(MockGc032aBus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(250, 1_000, 1);
    let rx_strict_vblank = MipiTimingValidator::new(250, 5_000, 1);
    let rx_slow = MipiTimingValidator::new(150, 1_000, 1);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // VGA 640x480 RGB565 on DVP (VTS = 500, HTS = 800, 16 bpp, 12 MHz pclk).
    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 12_000_000);
    assert_eq!(m30.line_time_ns, 66_667);
    assert_eq!(m30.frame_period_us, 33_333);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 20);
    assert_eq!(m30.vblank_us, 1_333);
    assert_eq!(m30.mipi_lane_mbps, 192);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 1_333,
            required_vblank_us: 5_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 192,
            max_lane_mbps: 150,
        })
    );

    // Lengthen VTS to 680: frame_period_us and vblank_us grow, lane rate stays fixed.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 680), Ok(680));
    assert_eq!(cam.clock_profile().vts, 680);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m_long.frame_period_us, 45_333);
    assert!(m_long.frame_period_us > m30.frame_period_us);
    assert_eq!(m_long.vblank_lines, 200);
    assert_eq!(m_long.vblank_us, 13_333);
    assert!(m_long.vblank_us > m30.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m30.mipi_lane_mbps);

    // Shorten VTS back to 500: metrics revert immediately and strict vblank rejects.
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 500), Ok(500));
    assert_eq!(cam.clock_profile().vts, 500);
    assert_eq!(cam.timing_metrics(), Ok(m30));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // QVGA 320x240 updates active_height and vblank cleanly.
    cam.configure_mode(Mode::Qvga320x240, &mut delay).unwrap();
    let m_qvga = cam.timing_metrics().unwrap();
    assert_eq!(m_qvga.vblank_lines, 260);
    assert_eq!(m_qvga.vblank_us, 17_333);
    assert_eq!(m_qvga.mipi_lane_mbps, 192);

    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 500);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
