use std::collections::VecDeque;

use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_gc2053::{
    ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, GainRegs, Gc2053, LaneConfig, Mode,
    Page, RegVal, SensorConfig, TestPattern, reg,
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
struct MockGc2053Bus {
    expected_addr: u8,
    page: usize,
    pages: [[u8; 256]; 4],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockGc2053Bus {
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

    fn reg_u14(&self, page: Page, hi_reg: u8) -> u16 {
        let hi = u16::from(self.reg(page, hi_reg) & 0x3F);
        let lo = u16::from(self.reg(page, hi_reg + 1));
        (hi << 8) | lo
    }
}

impl ErrorType for MockGc2053Bus {
    type Error = MockErr;
}

impl I2c for MockGc2053Bus {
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
                    other => panic!("unexpected GC2053 I2C write length: {other}"),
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
        Gc2053::new(MockGc2053Bus::new(0x00, CHIP_ID), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Gc2053::new(MockGc2053Bus::new(0x78, CHIP_ID), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Gc2053::new(
            MockGc2053Bus::new(DEFAULT_ADDRESS, CHIP_ID),
            SensorConfig::new(DEFAULT_ADDRESS).with_pixel_rate_hz(0),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad = Gc2053::with_default_address(MockGc2053Bus::new(DEFAULT_ADDRESS, 0x2093));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut ok = Gc2053::with_default_address(MockGc2053Bus::new(DEFAULT_ADDRESS, CHIP_ID));
    assert_eq!(ok.probe(), Ok(CHIP_ID));

    let mut alt = Gc2053::new(
        MockGc2053Bus::new(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS).with_lanes(LaneConfig::OneLane),
    )
    .unwrap();
    assert_eq!(alt.address(), ALT_ADDRESS);
    assert_eq!(alt.lanes(), LaneConfig::OneLane);
    assert_eq!(alt.probe(), Ok(CHIP_ID));
    alt.stream_on().unwrap();
    assert_eq!(
        alt.bus().reg(Page::P0, reg::STREAM_CTRL),
        reg::STREAM_ON_1LANE
    );
}

#[test]
fn configure_modes_crop_gains_test_pattern_and_custom_table() {
    let mut cam = Gc2053::new(
        MockGc2053Bus::new(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_lanes(LaneConfig::TwoLane)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Hd1280x720Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.mode_info().width, 1_280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.vts(), 750);
    assert_eq!(cam.exposure_lines(), 750 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().reg(Page::P0, reg::STREAM_CTRL), reg::STREAM_OFF);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::HTS_H), 1_650);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::VTS_H), 750);
    assert_eq!(cam.bus().reg(Page::P0, reg::CROP_EN), reg::CROP_ENABLE);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::CROP_Y_START_H), 180);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::CROP_X_START_H), 320);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::CROP_HEIGHT_H), 720);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::CROP_WIDTH_H), 1_280);
    assert_eq!(
        cam.bus().reg(Page::P0, reg::FLIP_MIRROR),
        reg::FLIP_BASE | reg::FLIP_HFLIP | reg::FLIP_VFLIP
    );
    assert_eq!(cam.bus().reg(Page::P1, reg::P1_TEST_PATTERN), 0x00);

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(
        cam.bus().reg(Page::P0, reg::STREAM_CTRL),
        reg::STREAM_ON_2LANE
    );

    // Lower FPS to 30.0 -> VTS 1500, set long exposure, raise back to 60.0 -> exposure re-clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 1_500);
    assert_eq!(cam.set_exposure_lines(1_400).unwrap(), 1_400);
    assert_eq!(cam.bus().reg_u14(Page::P0, reg::EXPOSURE_H), 1_400);
    assert_eq!(cam.set_vts(750).unwrap(), 750);
    assert_eq!(cam.exposure_lines(), 750 - EXPOSURE_MARGIN);
    assert_eq!(
        cam.bus().reg_u14(Page::P0, reg::EXPOSURE_H),
        750 - EXPOSURE_MARGIN
    );

    // Explicit split analog/digital gain programming.
    let applied = cam
        .set_gain_regs(GainRegs {
            ana_coarse_idx: 13,
            col_gain: 0x09,
            dig_gain_int: 2,
            dig_gain_frac: 0x83, // lower 2 bits masked off -> 0x80
        })
        .unwrap();
    assert_eq!(applied.dig_gain_frac, 0x80);
    assert_eq!(cam.bus().reg(Page::P0, reg::ANA_GAIN_INDEX), 13);
    assert_eq!(cam.bus().reg(Page::P0, reg::COL_GAIN), 0x09);
    assert_eq!(cam.bus().reg(Page::P0, reg::COL_GAIN_FINE), 0x00);
    assert_eq!(cam.bus().reg(Page::P0, reg::DIG_GAIN_INT), 2);
    assert_eq!(cam.bus().reg(Page::P0, reg::DIG_GAIN_FRAC), 0x80);

    // Page 1 test pattern switching.
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().reg(Page::P1, reg::P1_TEST_PATTERN), 0x11);
    cam.set_test_pattern(TestPattern::FadeColorBars).unwrap();
    assert_eq!(cam.bus().reg(Page::P1, reg::P1_TEST_PATTERN), 0x12);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().reg(Page::P1, reg::P1_TEST_PATTERN), 0x00);

    // Multi-page caller-supplied init table.
    let custom = [
        RegVal::p0(0x10, 0xAA),
        RegVal::new(Page::P1, 0x20, 0x5A),
        RegVal::new(Page::P2, 0x30, 0x77),
        RegVal::new(Page::P3, 0x02, 0x1E),
    ];
    cam.init_with_table(&custom, Mode::Vga640x480Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().reg(Page::P0, 0x10), 0xAA);
    assert_eq!(cam.bus().reg(Page::P1, 0x20), 0x5A);
    assert_eq!(cam.bus().reg(Page::P2, 0x30), 0x77);
    assert_eq!(cam.bus().reg(Page::P3, 0x02), 0x1E);
    assert_eq!(cam.bus().reg(Page::P0, reg::STREAM_CTRL), reg::STREAM_OFF);
    assert!(!cam.is_streaming());
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Gc2053::with_default_address(MockGc2053Bus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 675 lines @ 2200 / 74.25 MHz = 20_000 us exact
        assert_eq!(ctrl.set_exposure_us(20_000), Ok(675));
        assert_eq!(ctrl.set_gain_q8(1_152), Ok(1_152));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert!(cam.hflip());
    assert!(!cam.vflip());
    assert_eq!(cam.bus().reg(Page::P0, reg::STREAM_CTRL), reg::STREAM_OFF);

    cam.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());

    cam.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.set_hflip(false), Err(Status::BUSY));
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Gc2053::with_default_address(MockGc2053Bus::new(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps30, &mut delay)
        .unwrap();

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 20_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_152)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        cam.set_test_pattern(TestPattern::ColorBars)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}
