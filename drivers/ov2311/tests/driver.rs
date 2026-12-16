use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov2311::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Mode, Ov2311,
    PixelDepth, RegVal, SensorConfig, TestPattern, pack_exposure_lines, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn ov2311_bus(addr: u8, chip_id: u16) -> MockI2c {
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
        Ov2311::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov2311::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut alt = Ov2311::new(
        ov2311_bus(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS),
    )
    .unwrap();
    assert_eq!(alt.address(), ALT_ADDRESS);
    assert_eq!(alt.probe().unwrap(), CHIP_ID);
    assert_eq!(alt.read_chip_rev().unwrap(), 0x01);

    let mut bad = Ov2311::with_default_address(ov2311_bus(DEFAULT_ADDRESS, 0x9281));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_full_1600x1300_and_binned_800x650_with_raw8_and_raw10() {
    let mut cam = Ov2311::new(
        ov2311_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_depth(PixelDepth::Raw8)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Full1600x1300Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.depth(), PixelDepth::Raw8);
    assert_eq!(cam.mode_info().width, 1_600);
    assert_eq!(cam.mode_info().height, 1_300);
    assert_eq!(cam.vts(), 1_334);
    assert_eq!(cam.exposure_lines(), 1_334 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_DATA_TYPE),
        0x2A
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_BIT_MODE),
        0x08
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI),
        1_600
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_Y_OUTPUT_SIZE_HI),
        1_300
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1),
        0x44
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2),
        0x04
    );

    cam.configure_mode(Mode::Binned800x650Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 800);
    assert_eq!(cam.mode_info().height, 650);
    assert_eq!(cam.vts(), 666);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_X_INC), 0x31);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1),
        0x45
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2),
        0x05
    );
}

#[test]
fn vts_exposure_gain_grouped_hold_and_test_patterns() {
    let mut cam = Ov2311::with_default_address(ov2311_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1300Fps60, &mut delay)
        .unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_DATA_TYPE),
        0x2B
    );

    // Lower FPS to 30 fps, extend exposure, then shrink VTS and verify exposure clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 2_667);
    assert_eq!(cam.set_exposure_lines(2_200).unwrap(), 2_200);

    assert_eq!(cam.set_vts(100).unwrap(), 1_334);
    assert_eq!(cam.exposure_lines(), 1_334 - EXPOSURE_MARGIN);

    // Atomic group hold update.
    let (exp, gain) = cam.set_exposure_and_gain_grouped(500, 0x60).unwrap();
    assert_eq!((exp, gain), (500, 0x60));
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
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::AGAIN_LO), 0x60);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0xA0);

    // Gain clamping.
    assert_eq!(cam.set_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_gain_reg(0xFF).unwrap(), AGAIN_MAX);

    // Test patterns.
    cam.set_test_pattern(TestPattern::Squares).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Squares);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x82);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Ov2311::with_default_address(ov2311_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x3039, 0x32), RegVal::new(0x4837, 0x10)];
    cam.init_with_table(&table, Mode::Binned800x650Fps120.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x4837), 0x10);
    assert_eq!(cam.vts(), 666);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Ov2311::with_default_address(ov2311_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1300Fps60, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(4_000).unwrap(), 320);
    assert_eq!(ctrl.set_gain_q8(512).unwrap(), 0x20);
    assert_eq!(ctrl.set_frame_rate_hz_x10(300).unwrap(), 300);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Ov2311::with_default_address(ov2311_bus(DEFAULT_ADDRESS, CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov2311::with_default_address(ov2311_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1600x1300Fps60, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gain_grouped(400, 0x40).unwrap();
    cam.set_vts(1_500).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(true).unwrap();
    cam.set_test_pattern(TestPattern::Bars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(4_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(300, 0x30)?;
        cam.set_frame_rate_hz_x10(500)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state OV2311 ops must allocate nothing");
}
