use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx519::{
    AGAIN_MAX, AGAIN_MIN, CHIP_ID, DEFAULT_ADDRESS, DGAIN_MAX, DGAIN_MIN, EXPOSURE_MARGIN, Imx519,
    Mode, RegVal, SensorConfig, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn imx519_bus(chip_id: u16) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &chip_id.to_be_bytes())
}

fn read_u16_be(bus: &MockI2c, reg_hi: u16) -> u16 {
    u16::from_be_bytes([
        bus.register(DEFAULT_ADDRESS, reg_hi),
        bus.register(DEFAULT_ADDRESS, reg_hi + 1),
    ])
}

#[test]
fn validates_address_and_probes_chip_id() {
    assert_eq!(
        Imx519::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx519::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut cam = Imx519::with_default_address(imx519_bus(CHIP_ID));
    assert_eq!(cam.probe().unwrap(), CHIP_ID);

    let mut bad = Imx519::with_default_address(imx519_bus(0x0477));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_all_four_modes() {
    let mut cam = Imx519::new(
        imx519_bus(CHIP_ID),
        SensorConfig::default().with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Full4656x3496Fps9, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.mode_info().width, 4_656);
    assert_eq!(cam.mode_info().height, 3_496);
    assert_eq!(cam.fll(), 3_528);
    assert_eq!(cam.exposure_lines(), 3_528 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());
    assert_eq!(read_u16_be(cam.bus(), reg::X_OUT_SIZE_HI), 4_656);
    assert_eq!(read_u16_be(cam.bus(), reg::Y_OUT_SIZE_HI), 3_496);
    assert_eq!(read_u16_be(cam.bus(), reg::LINE_LENGTH_PCK_HI), 12_650);
    assert_eq!(read_u16_be(cam.bus(), reg::FRAME_LENGTH_LINES_HI), 3_528);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_MODE), 0x00);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::IMAGE_ORIENTATION),
        reg::ORIENT_HFLIP | reg::ORIENT_VFLIP
    );

    cam.configure_mode(Mode::Binned2328x1748Fps30, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 2_328);
    assert_eq!(cam.mode_info().height, 1_748);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_MODE), 0x01);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::BINNING_TYPE), 0x22);

    cam.configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 1_920);
    assert_eq!(cam.mode_info().height, 1_080);

    cam.configure_mode(Mode::Hd1280x720Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 1_280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.fll(), 833);
}

#[test]
fn fll_exposure_gains_grouped_hold_and_test_patterns() {
    let mut cam = Imx519::with_default_address(imx519_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();

    // Lower FPS to 30 fps, set long exposure, then shrink FLL and verify exposure clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.fll(), 2_667);
    assert_eq!(cam.set_exposure_lines(2_000).unwrap(), 2_000);

    assert_eq!(cam.set_fll(500).unwrap(), 1_112);
    assert_eq!(cam.exposure_lines(), 1_112 - EXPOSURE_MARGIN);

    // Atomic GROUPED_PARAMETER_HOLD update of exposure + analog gain + digital gain.
    let (exp, ag, dg) = cam
        .set_exposure_and_gains_grouped(400, 768, 0x0200)
        .unwrap();
    assert_eq!((exp, ag, dg), (400, 768, 0x0200));
    assert_eq!(read_u16_be(cam.bus(), reg::COARSE_INTEGRATION_TIME_HI), 400);
    assert_eq!(read_u16_be(cam.bus(), reg::ANA_GAIN_GLOBAL_HI), 768);
    assert_eq!(read_u16_be(cam.bus(), reg::DIG_GAIN_GLOBAL_HI), 0x0200);
    assert_eq!(
        cam.bus()
            .register(DEFAULT_ADDRESS, reg::GROUPED_PARAMETER_HOLD),
        0x00
    );

    // Gain clamping.
    assert_eq!(cam.set_analog_gain_reg(5_000).unwrap(), AGAIN_MAX);
    assert_eq!(cam.set_analog_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(0).unwrap(), DGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(0xFFFF).unwrap(), DGAIN_MAX);

    // Test patterns.
    cam.set_test_pattern(TestPattern::Pn9).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Pn9);
    assert_eq!(read_u16_be(cam.bus(), reg::TEST_PATTERN_HI), 4);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(read_u16_be(cam.bus(), reg::TEST_PATTERN_HI), 0);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Imx519::with_default_address(imx519_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x0305, 0x04), RegVal::new(0x0307, 0x64)];
    cam.init_with_table(&table, Mode::Binned2328x1748Fps30.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x0307), 0x64);
    assert_eq!(cam.fll(), 1_780);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Imx519::with_default_address(imx519_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(4_000).unwrap(), 320);
    assert_eq!(ctrl.set_gain_q8(512).unwrap(), 512);
    assert_eq!(ctrl.set_frame_rate_hz_x10(300).unwrap(), 300);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Imx519::with_default_address(imx519_bus(CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx519::with_default_address(imx519_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gains_grouped(400, 512, 0x0180)
        .unwrap();
    cam.set_fll(1_500).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(true).unwrap();
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(4_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gains_grouped(300, 256, 0x0100)?;
        cam.set_frame_rate_hz_x10(500)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state IMX519 ops must allocate nothing");
}
