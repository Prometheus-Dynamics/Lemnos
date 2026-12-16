use lemnos_driver_imx477::{
    AGAIN_MAX, AGAIN_MIN, CHIP_ID, CameraControl, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Imx477, Mode,
    RegVal, SensorConfig, Status, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_imx477(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x04, 0x77])
}

#[test]
fn validates_address_and_probes_chip_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Imx477::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx477::new(bus, SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x12, 0x34]);
    let mut cam = Imx477::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Full4056x3040Fps10, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::SOFTWARE_RESET), 0);
}

#[test]
fn configure_modes_grouped_updates_flips_and_test_pattern() {
    let bus = mock_imx477(DEFAULT_ADDRESS);
    let mut cam = Imx477::new(bus.clone(), SensorConfig::default().with_flips(true, true)).unwrap();
    let mut delay = MockDelay::new();

    // 1332x990 @ 120 FPS (RAW10, 2x2 binned)
    cam.configure_mode(Mode::Fast1332x990Fps120, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.chip_id(), Ok(CHIP_ID));
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::CSI_DATA_FORMAT_HI),
            bus.register(DEFAULT_ADDRESS, reg::CSI_DATA_FORMAT_HI + 1),
        ]),
        0x0A0A
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_MODE), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_TYPE), 0x22);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::IMAGE_ORIENTATION), 0x03);

    // 2028x1080 @ 50 FPS (RAW12, 2x2 binned) & 4056x3040 @ 10 FPS (RAW12, unbinned)
    cam.configure_mode(Mode::Binned2028x1080Fps50, &mut delay)
        .unwrap();
    assert_eq!(cam.vts(), 1_260);
    cam.configure_mode(Mode::Full4056x3040Fps10, &mut delay)
        .unwrap();
    assert_eq!(cam.vts(), 3_500);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_MODE), 0x00);

    // Grouped parameter hold exposure + gain
    let (exp, gain) = cam.set_exposure_and_gain_grouped(500, 768).unwrap();
    assert_eq!((exp, gain), (500, 768));
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI + 1),
        ]),
        500
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::ANALOG_GAIN_HI),
            bus.register(DEFAULT_ADDRESS, reg::ANALOG_GAIN_HI + 1),
        ]),
        768
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::GROUPED_PARAMETER_HOLD),
        0x00
    );

    // Shrinking VTS clamps exposure to vts - EXPOSURE_MARGIN
    cam.set_vts(4_000).unwrap();
    cam.set_exposure_lines(3_900).unwrap();
    cam.set_vts(3_110).unwrap();
    assert_eq!(cam.exposure_lines(), 3_110 - EXPOSURE_MARGIN);

    cam.set_test_pattern(TestPattern::Pn9).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Pn9);
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN_HI),
            bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN_HI + 1),
        ]),
        4
    );

    let custom = [RegVal::new(0x0305, 0x04)];
    cam.init_with_table(&custom, Mode::Fast1332x990Fps120.info(), &mut delay)
        .unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x0305), 0x04);
}

#[test]
fn polymorphic_camera_control_and_error_recovery() {
    let bus = mock_imx477(DEFAULT_ADDRESS);
    let mut cam = Imx477::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full4056x3040Fps10, &mut delay)
        .unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(100), Ok(100));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // Full 12.3 MP: 350 lines = 10_000 us exact
        assert_eq!(ctrl.set_exposure_us(10_000), Ok(350));
        assert_eq!(ctrl.set_gain_q8(512), Ok(512));
        assert_eq!(ctrl.set_gain_q8(0), Ok(AGAIN_MIN));
        assert_eq!(ctrl.set_gain_q8(u16::MAX), Ok(AGAIN_MAX));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(cam.stream_on(), Err(Status::BUSY));
    assert!(cam.stream_on().is_ok());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_imx477(DEFAULT_ADDRESS);
    let mut cam = Imx477::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fast1332x990Fps120, &mut delay)
        .unwrap();
    // Warm up MockI2c's register BTreeMap before measuring steady-state allocations.
    cam.set_exposure_and_gain_grouped(200, 512).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(CameraControl::stream_on(&mut cam).is_ok());
        assert!(CameraControl::set_exposure_us(&mut cam, 2_000).is_ok());
        assert!(CameraControl::set_gain_q8(&mut cam, 512).is_ok());
        assert!(CameraControl::set_frame_rate_hz_x10(&mut cam, 600).is_ok());
        assert!(cam.set_exposure_and_gain_grouped(200, 768).is_ok());
        assert!(CameraControl::stream_off(&mut cam).is_ok());
    });
    assert_eq!(allocs, 0);
}
