use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_nt99141::{
    CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Mode, Nt99141, PixelFormat, RegVal, SensorConfig,
    TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn nt99141_bus(addr: u8, chip_id: u16) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_H, &chip_id.to_be_bytes())
}

fn read_u16_be(bus: &MockI2c, addr: u8, hi_reg: u16) -> u16 {
    u16::from_be_bytes([bus.register(addr, hi_reg), bus.register(addr, hi_reg + 1)])
}

#[test]
fn validates_config_and_probes_chip_id() {
    assert_eq!(
        Nt99141::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Nt99141::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Nt99141::new(
            MockI2c::new(),
            SensorConfig::new(DEFAULT_ADDRESS).with_pixel_rate_hz(0),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad = Nt99141::with_default_address(nt99141_bus(DEFAULT_ADDRESS, 0x1420));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut ok = Nt99141::with_default_address(nt99141_bus(DEFAULT_ADDRESS, CHIP_ID));
    assert_eq!(ok.probe(), Ok(CHIP_ID));
}

#[test]
fn configure_modes_formats_ae_flips_and_patterns() {
    let mut cam = Nt99141::new(
        nt99141_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_format(PixelFormat::Yuyv)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Vga640x480, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.mode_info().width, 640);
    assert_eq!(cam.mode_info().height, 480);
    assert_eq!(cam.pixel_format(), PixelFormat::Yuyv);
    assert!(!cam.is_streaming());
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::OUT_WIDTH_H),
        640
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::OUT_HEIGHT_H),
        480
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::OUTPUT_FORMAT),
        0x01
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::ORIENTATION),
        reg::ORIENT_HFLIP | reg::ORIENT_VFLIP
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STANDBY_CTRL), 0x01);

    cam.set_pixel_format(PixelFormat::Jpeg).unwrap();
    assert_eq!(cam.pixel_format(), PixelFormat::Jpeg);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::OUTPUT_FORMAT),
        0x0F
    );

    cam.set_ae_enabled(true).unwrap();
    assert!(cam.ae_enabled());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::AE_CTRL),
        reg::AE_AUTO
    );

    // Lower FPS, extend exposure, then raise FPS and verify exposure re-clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 1_000);
    assert_eq!(cam.set_exposure_lines(850).unwrap(), 850);
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.vts(), 500);
    assert_eq!(cam.exposure_lines(), 500 - EXPOSURE_MARGIN);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x05);

    let custom = [RegVal::new(0x32F2, 0x20)];
    cam.init_with_table(&custom, Mode::Qvga320x240.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x32F2), 0x20);
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Nt99141::with_default_address(nt99141_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720p1280x720, &mut delay)
        .unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 90 lines @ 1600 / 36 MHz = 4_000 us
        assert_eq!(ctrl.set_exposure_us(4_000), Ok(90));
        assert_eq!(ctrl.set_gain_q8(512), Ok(512));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STANDBY_CTRL), 0x01);

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Nt99141::with_default_address(nt99141_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720p1280x720, &mut delay)
        .unwrap();
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 4_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_024)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}
