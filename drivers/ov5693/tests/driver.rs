use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov5693::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, DGAIN_MAX, DGAIN_MIN,
    EXPOSURE_MARGIN, FIXED_HTS, Mode, Ov5693, RegVal, SensorConfig, TestPattern,
    pack_exposure_lines, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn ov5693_bus(addr: u8, chip_id: u16) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &chip_id.to_be_bytes())
        .with_registers(addr, reg::CHIP_REV, &[0x01])
}

fn read_u16_be(bus: &MockI2c, addr: u8, reg_hi: u16) -> u16 {
    u16::from_be_bytes([bus.register(addr, reg_hi), bus.register(addr, reg_hi + 1)])
}

#[test]
fn validates_address_and_probes_chip_id() {
    assert_eq!(
        Ov5693::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov5693::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut alt = Ov5693::new(
        ov5693_bus(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS),
    )
    .unwrap();
    assert_eq!(alt.address(), ALT_ADDRESS);
    assert_eq!(alt.probe().unwrap(), CHIP_ID);
    assert_eq!(alt.read_chip_rev().unwrap(), 0x01);

    let mut bad = Ov5693::with_default_address(ov5693_bus(DEFAULT_ADDRESS, 0x5647));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_all_four_modes() {
    let mut cam = Ov5693::new(
        ov5693_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default().with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.mode_info().width, 2_592);
    assert_eq!(cam.mode_info().height, 1_944);
    assert_eq!(cam.vts(), 1_984);
    assert_eq!(cam.exposure_lines(), 1_984 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_HTS_HI),
        FIXED_HTS
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_VTS_HI),
        1_984
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT1), 0x06);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT2), 0x06);

    cam.configure_mode(Mode::Hd1920x1080Fps30, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 1_920);
    assert_eq!(cam.mode_info().height, 1_080);

    cam.configure_mode(Mode::Hd1280x720Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 1_280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.vts(), 992);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_X_INC), 0x31);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT1), 0x07);

    cam.configure_mode(Mode::Vga640x480Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 640);
    assert_eq!(cam.mode_info().height, 480);
    assert_eq!(cam.vts(), 496);
}

#[test]
fn vts_exposure_gains_grouped_hold_and_test_patterns() {
    let mut cam = Ov5693::with_default_address(ov5693_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1280x720Fps60, &mut delay)
        .unwrap();

    // Lower FPS to 30 fps, set long exposure, then shrink VTS and verify exposure clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 1_984);
    assert_eq!(cam.set_exposure_lines(1_500).unwrap(), 1_500);

    assert_eq!(cam.set_vts(500).unwrap(), 760);
    assert_eq!(cam.exposure_lines(), 760 - EXPOSURE_MARGIN);

    // Atomic GROUP_ACCESS update of exposure + analog gain + RGB digital gain.
    let (exp, ag, dg) = cam.set_exposure_and_gains_grouped(500, 64, 0x0800).unwrap();
    assert_eq!((exp, ag, dg), (500, 64, 0x0800));
    let packed = pack_exposure_lines(500);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
        packed[0]
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
        packed[1]
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
        packed[2]
    );
    assert_eq!(read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::GAIN_HI), 64);
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::MWB_RED_GAIN_HI),
        0x0800
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::MWB_GREEN_GAIN_HI),
        0x0800
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::MWB_BLUE_GAIN_HI),
        0x0800
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_ACCESS), 0xA0);

    // Gain clamping.
    assert_eq!(cam.set_analog_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_analog_gain_reg(5_000).unwrap(), AGAIN_MAX);
    assert_eq!(cam.set_digital_gain_reg(0).unwrap(), DGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(0xFFFF).unwrap(), DGAIN_MAX);

    // Test patterns.
    cam.set_test_pattern(TestPattern::Squares).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Squares);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x82);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Ov5693::with_default_address(ov5693_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x0302, 0x32), RegVal::new(0x4837, 0x10)];
    cam.init_with_table(&table, Mode::Vga640x480Fps120.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x4837), 0x10);
    assert_eq!(cam.vts(), 496);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Ov5693::with_default_address(ov5693_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(8_400).unwrap(), 500);
    assert_eq!(ctrl.set_gain_q8(512).unwrap(), 32);
    assert_eq!(ctrl.set_frame_rate_hz_x10(150).unwrap(), 150);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Ov5693::with_default_address(ov5693_bus(DEFAULT_ADDRESS, CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov5693::with_default_address(ov5693_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gains_grouped(400, 32, 0x0600).unwrap();
    cam.set_vts(2_200).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(true).unwrap();
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(8_400)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gains_grouped(300, 48, 0x0400)?;
        cam.set_frame_rate_hz_x10(200)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state OV5693 ops must allocate nothing");
}
