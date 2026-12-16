use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov2735::{
    AGAIN_MAX, ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Mode, Ov2735, RegVal,
    SensorConfig, TestPattern, reg,
};
use lemnos_hal::i2c::{ErrorKind, ErrorType, I2c, Operation};
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

/// Zero-allocation paged 8-bit I2C mock modeling OV2735's `0xFD` register banks.
#[derive(Debug)]
struct PagedBus {
    addr: u8,
    page: u8,
    banks: [[u8; 256]; 2],
    fail_next: Option<ErrorKind>,
}

impl PagedBus {
    fn new(addr: u8, id_hi: u8, id_lo: u8) -> Self {
        let mut banks = [[0u8; 256]; 2];
        banks[0][reg::P0_CHIP_ID_HI as usize] = id_hi;
        banks[0][reg::P0_CHIP_ID_LO as usize] = id_lo;
        Self {
            addr,
            page: 0,
            banks,
            fail_next: None,
        }
    }

    fn reg(&self, page: u8, r: u8) -> u8 {
        self.banks[page as usize][r as usize]
    }

    fn reg_u16_be(&self, page: u8, hi: u8) -> u16 {
        u16::from_be_bytes([self.reg(page, hi), self.reg(page, hi + 1)])
    }
}

impl ErrorType for PagedBus {
    type Error = ErrorKind;
}

impl I2c for PagedBus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), ErrorKind> {
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        if address != self.addr {
            return Err(ErrorKind::Other);
        }
        let mut ptr: u8 = 0;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    ptr = bytes[0];
                    if bytes.len() >= 2 {
                        let val = bytes[1];
                        if ptr == reg::PAGE_SELECT {
                            self.page = val & 0x01;
                        } else {
                            self.banks[self.page as usize][ptr as usize] = val;
                        }
                    }
                }
                Operation::Read(buf) => {
                    for b in buf.iter_mut() {
                        *b = if ptr == reg::PAGE_SELECT {
                            self.page
                        } else {
                            self.banks[self.page as usize][ptr as usize]
                        };
                        ptr = ptr.wrapping_add(1);
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_address_and_probes_default_and_alt_addresses() {
    assert_eq!(
        Ov2735::new(PagedBus::new(0x00, 0x27, 0x35), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov2735::new(PagedBus::new(0x78, 0x27, 0x35), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x10));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut primary = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35));
    assert_eq!(primary.address(), 0x3C);
    assert_eq!(primary.probe(), Ok(CHIP_ID));

    let mut secondary = Ov2735::with_alt_address(PagedBus::new(ALT_ADDRESS, 0x27, 0x35));
    assert_eq!(secondary.address(), 0x3D);
    assert_eq!(secondary.probe(), Ok(CHIP_ID));
}

#[test]
fn configure_modes_paged_writes_grouped_updates_and_tpg() {
    let mut cam = Ov2735::new(
        PagedBus::new(ALT_ADDRESS, 0x27, 0x35),
        SensorConfig::new(ALT_ADDRESS).with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Hd1280x720Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.active_page(), Some(reg::PAGE_SENSOR));
    assert_eq!(cam.vts(), 800);
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().reg_u16_be(1, reg::P1_OUT_WIDTH_HI), 1_280);
    assert_eq!(cam.bus().reg_u16_be(1, reg::P1_OUT_HEIGHT_HI), 720);
    assert_eq!(cam.bus().reg(1, reg::P1_FLIP_MIRROR), 0x03);
    assert_eq!(cam.bus().reg(1, reg::P1_SYNC_EN), 0x01);

    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 1_600);
    assert_eq!(cam.bus().reg_u16_be(1, reg::P1_VBLANK_HI), 800);

    let (exp, g) = cam.set_exposure_and_gain_grouped(1_200, 0x80).unwrap();
    assert_eq!((exp, g), (1_200, 0x80));
    assert_eq!(cam.bus().reg_u16_be(1, reg::P1_EXPOSURE_HI), 1_200);
    assert_eq!(cam.bus().reg(1, reg::P1_AGAIN), 0x80);

    assert_eq!(cam.set_again(0xFF).unwrap(), AGAIN_MAX);
    cam.set_vts(800).unwrap();
    assert_eq!(cam.exposure_lines(), 800 - EXPOSURE_MARGIN);
    assert_eq!(
        cam.bus().reg_u16_be(1, reg::P1_EXPOSURE_HI),
        800 - EXPOSURE_MARGIN
    );

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().reg(1, reg::P1_TEST_PATTERN), 0x01);

    let custom = [
        RegVal::new(reg::PAGE_SELECT, reg::PAGE_SENSOR),
        RegVal::new(0x45, 0x5A),
    ];
    cam.init_with_table(&custom, Mode::Fhd1920x1080Fps30.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().reg(1, 0x45), 0x5A);
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 150 lines @ 2240 / 84 MHz = 4_000 us
        assert_eq!(ctrl.set_exposure_us(4_000), Ok(150));
        assert_eq!(ctrl.set_gain_q8(1_024), Ok(1_024));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert_eq!(cam.again(), 0x40);

    cam.bus_mut().fail_next = Some(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    cam.set_exposure_and_gain_grouped(150, 0x20).unwrap();

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 4_000)?;
        cam.set_budget_capped_exposure_us(50_000, 2_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_024)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        cam.set_exposure_and_gain_grouped(200, 0x40)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_tracks_vts_and_fps() {
    let mut cam = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();

    assert_eq!(cam.frame_period_us(), 33_333);
    let max_guarded = cam.max_exposure_us(2_000);
    assert!(max_guarded <= 31_333);

    let lines = cam.set_budget_capped_exposure_us(80_000, 2_000).unwrap();
    assert_eq!(cam.exposure_lines(), lines);
    assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);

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
    use lemnos_driver_ov2735::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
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
    use lemnos_driver_ov2735::{FrameRateVtsControl, Status, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov2735::with_default_address(PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Fhd1920x1080Fps30.info().min_vts);
    assert_eq!(max_vts, VTS_MAX);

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
    use lemnos_driver_ov2735::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
    };

    let bus = PagedBus::new(DEFAULT_ADDRESS, 0x27, 0x35);
    let mut cam = Ov2735::with_default_address(bus);
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(500, 4_000, 2);
    let rx_strict_vblank = MipiTimingValidator::new(500, 6_000, 2);
    let rx_slow = MipiTimingValidator::new(400, 4_000, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 1080p RAW10 2-lane @ 30 fps (HTS = 2240, VTS = 1250, 84 MHz).
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();
    let m30 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m30.pixel_clock_hz, 84_000_000);
    assert_eq!(m30.line_time_ns, 26_667);
    assert_eq!(m30.frame_period_us, 33_333);
    assert_eq!(m30.fps_x10, 300);
    assert_eq!(m30.vblank_lines, 170);
    assert_eq!(m30.vblank_us, 4_533);
    assert_eq!(m30.mipi_lane_mbps, 420);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 4_533,
            required_vblank_us: 6_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 420,
            max_lane_mbps: 400,
        })
    );

    // Lengthen VTS to 1500: frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(1_500).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_500);
    let m_long = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert!(m_long.frame_period_us > m30.frame_period_us);
    assert_eq!(m_long.vblank_lines, 420);
    assert!(m_long.vblank_us > m30.vblank_us);
    assert_eq!(m_long.mipi_lane_mbps, m30.mipi_lane_mbps);

    // Shorten VTS back to 1250: metrics revert immediately and strict vblank rejects.
    cam.set_vts(1_250).unwrap();
    assert_eq!(cam.clock_profile().vts, 1_250);
    assert_eq!(cam.timing_metrics(), Ok(m30));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // 720p @ 60 fps keeps 84 MHz pixel clock and 420 Mbps per lane with VTS = 800.
    cam.configure_mode(Mode::Hd1280x720Fps60, &mut delay)
        .unwrap();
    let rx_720 = MipiTimingValidator::new(500, 1_000, 2);
    let m720 = cam.validate_timing(&rx_720).unwrap();
    assert_eq!(m720.pixel_clock_hz, 84_000_000);
    assert_eq!(m720.frame_period_us, 16_667);
    assert_eq!(m720.mipi_lane_mbps, 420);

    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_720).unwrap();
        assert_eq!(p.vts, 800);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
