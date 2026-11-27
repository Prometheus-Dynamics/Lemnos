use lemnos_driver_ov9281::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, CameraControl, DEFAULT_ADDRESS, EXPOSURE_MARGIN,
    Mode, Ov9281, RegVal, SensorConfig, Status, TestPattern, reg, unpack_exposure_lines,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_ov9281(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x92, 0x81])
}

#[test]
fn validates_address_and_probes_chip_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Ov9281::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov9281::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Ov9281::new(bus, SensorConfig::new(ALT_ADDRESS)).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x12, 0x34]);
    let mut cam = Ov9281::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Full1280x800, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::SOFTWARE_RESET), 0);
}

#[test]
fn configure_modes_grouped_updates_flips_and_test_pattern() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::new(bus.clone(), SensorConfig::default().with_flips(true, true)).unwrap();
    let mut delay = MockDelay::new();

    // 1280x800 @ 120.8 FPS
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.chip_id(), Ok(CHIP_ID));
    assert!(!cam.is_streaming());
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI),
            bus.register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI + 1),
        ]),
        1280
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::TIMING_Y_OUTPUT_SIZE_HI),
            bus.register(DEFAULT_ADDRESS, reg::TIMING_Y_OUTPUT_SIZE_HI + 1),
        ]),
        800
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1), 0x44);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2), 0x04);

    // 640x400 @ 218 FPS preserves binning bits (0x60 / 0x01) under flips
    cam.configure_mode(Mode::Binned640x400, &mut delay).unwrap();
    assert_eq!(cam.vts(), 504);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_X_INC), 0x31);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_Y_INC), 0x31);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1), 0x64);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2), 0x05);

    // Grouped exposure + gain update
    let (exp, gain) = cam.set_exposure_and_gain_grouped(400, 0x40).unwrap();
    assert_eq!((exp, gain), (400, 0x40));
    assert_eq!(
        unpack_exposure_lines([
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
            bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
        ]),
        400
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::AGAIN), 0x40);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0xA0);

    // Shrinking VTS back down clamps exposure to vts - EXPOSURE_MARGIN
    cam.set_vts(1000).unwrap();
    cam.set_exposure_lines(950).unwrap();
    assert_eq!(cam.exposure_lines(), 950);
    cam.set_vts(504).unwrap();
    assert_eq!(cam.exposure_lines(), 504 - EXPOSURE_MARGIN);

    // Test pattern + custom init table
    cam.set_test_pattern(TestPattern::Bars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Bars);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x80);

    let custom = [RegVal::new(0x4800, 0x24)];
    cam.init_with_table(&custom, Mode::Hd1280x720.info(), &mut delay)
        .unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x4800), 0x24);
}

#[test]
fn polymorphic_camera_control_and_error_recovery() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1280x800, &mut delay).unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(600), Ok(600));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 100 lines = 910 us
        assert_eq!(ctrl.set_exposure_us(910), Ok(100));
        assert_eq!(ctrl.set_gain_q8(512), Ok(0x20));
        assert_eq!(ctrl.set_gain_q8(0), Ok(AGAIN_MIN as u16));
        assert_eq!(ctrl.set_gain_q8(u16::MAX), Ok(AGAIN_MAX as u16));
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
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned640x400, &mut delay).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(CameraControl::stream_on(&mut cam).is_ok());
        assert!(CameraControl::set_exposure_us(&mut cam, 1_000).is_ok());
        assert!(CameraControl::set_gain_q8(&mut cam, 384).is_ok());
        assert!(CameraControl::set_frame_rate_hz_x10(&mut cam, 2_000).is_ok());
        assert!(cam.set_exposure_and_gain_grouped(200, 0x24).is_ok());
        assert!(CameraControl::stream_off(&mut cam).is_ok());
    });
    assert_eq!(allocs, 0);
}
