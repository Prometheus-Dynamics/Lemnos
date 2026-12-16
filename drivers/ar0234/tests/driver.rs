use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ar0234::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, Ar0234, CHIP_ID, DEFAULT_ADDRESS, DGAIN_MAX, DGAIN_MIN,
    EXPOSURE_MARGIN, LaneConfig, Mode, PixelDepth, RegVal16, SensorConfig, TestPattern, Variant,
    reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn ar0234_bus(addr: u8, chip_id: u16) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_VERSION, &chip_id.to_be_bytes())
}

fn read_word(bus: &MockI2c, addr: u8, r: u16) -> u16 {
    u16::from_be_bytes([bus.register(addr, r), bus.register(addr, r + 1)])
}

#[test]
fn validates_address_and_probes_chip_id() {
    assert_eq!(
        Ar0234::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ar0234::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut alt = Ar0234::new(
        ar0234_bus(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS).with_variant(Variant::Mono),
    )
    .unwrap();
    assert_eq!(alt.address(), ALT_ADDRESS);
    assert_eq!(alt.variant(), Variant::Mono);
    assert_eq!(alt.probe().unwrap(), CHIP_ID);

    let mut bad = Ar0234::with_default_address(ar0234_bus(DEFAULT_ADDRESS, 0x0356));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_1920x1200_1080p_and_720p_across_2lane_and_4lane_profiles() {
    let mut cam = Ar0234::new(
        ar0234_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default()
            .with_lanes(LaneConfig::FourLane)
            .with_depth(PixelDepth::Raw8)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Full1920x1200Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 20_000_000);
    assert_eq!(cam.lanes(), LaneConfig::FourLane);
    assert_eq!(cam.depth(), PixelDepth::Raw8);
    assert_eq!(cam.mode_info().width, 1_920);
    assert_eq!(cam.mode_info().height, 1_200);
    assert_eq!(cam.vts(), 1_250);
    assert_eq!(cam.exposure_lines(), 1_250 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());

    let bus = cam.bus();
    assert_eq!(read_word(bus, DEFAULT_ADDRESS, reg::SERIAL_FORMAT), 0x0204);
    assert_eq!(
        read_word(bus, DEFAULT_ADDRESS, reg::DATA_FORMAT_BITS),
        0x0808
    );
    assert_eq!(read_word(bus, DEFAULT_ADDRESS, reg::X_ADDR_START), 8);
    assert_eq!(read_word(bus, DEFAULT_ADDRESS, reg::X_ADDR_END), 1_927);
    assert_eq!(read_word(bus, DEFAULT_ADDRESS, reg::Y_ADDR_START), 8);
    assert_eq!(read_word(bus, DEFAULT_ADDRESS, reg::Y_ADDR_END), 1_207);
    assert_eq!(read_word(bus, DEFAULT_ADDRESS, reg::LINE_LENGTH_PCK), 2_400);
    assert_eq!(
        read_word(bus, DEFAULT_ADDRESS, reg::FRAME_LENGTH_LINES),
        1_250
    );
    assert_eq!(
        read_word(bus, DEFAULT_ADDRESS, reg::READ_MODE),
        reg::READ_MODE_HFLIP | reg::READ_MODE_VFLIP
    );

    cam.configure_mode(Mode::Hd1080pFps120, &mut delay).unwrap();
    assert_eq!(cam.mode_info().height, 1_080);
    assert_eq!(read_word(cam.bus(), DEFAULT_ADDRESS, reg::Y_ADDR_START), 68);
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::Y_ADDR_END),
        1_147
    );

    cam.configure_mode(Mode::Hd720pFps120, &mut delay).unwrap();
    assert_eq!(cam.mode_info().width, 1_280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.vts(), 750);
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::LINE_LENGTH_PCK),
        2_000
    );
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::FRAME_LENGTH_LINES),
        750
    );
}

#[test]
fn vts_exposure_gains_grouped_hold_and_test_patterns() {
    let mut cam = Ar0234::with_default_address(ar0234_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1920x1200Fps60, &mut delay)
        .unwrap();

    // Slow to 30 fps, set long exposure, then shrink VTS and verify exposure clamps.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vts(), 2_500);
    assert_eq!(cam.set_exposure_lines(2_000).unwrap(), 2_000);
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::COARSE_INTEGRATION_TIME),
        2_000
    );

    assert_eq!(cam.set_vts(500).unwrap(), 1_250);
    assert_eq!(cam.exposure_lines(), 1_246);
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::COARSE_INTEGRATION_TIME),
        1_246
    );

    // Atomic grouped exposure + analog gain + digital gain.
    let (exp, ag, dg) = cam
        .set_exposure_and_gains_grouped(500, 0x0024, 0x0180)
        .unwrap();
    assert_eq!((exp, ag, dg), (500, 0x0024, 0x0180));
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::COARSE_INTEGRATION_TIME),
        500
    );
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::ANALOG_GAIN),
        0x0024
    );
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::GLOBAL_GAIN),
        0x0180
    );
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::GROUPED_PARAMETER_HOLD),
        0x0000
    );

    // Gain clamping.
    assert_eq!(cam.set_analog_gain_reg(0x00FF).unwrap(), AGAIN_MAX);
    assert_eq!(cam.set_analog_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(0).unwrap(), DGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(0xFFFF).unwrap(), DGAIN_MAX);

    // Test patterns.
    cam.set_test_pattern(TestPattern::WalkingOnes).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::WalkingOnes);
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::TEST_PATTERN_MODE),
        256
    );
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(
        read_word(cam.bus(), DEFAULT_ADDRESS, reg::TEST_PATTERN_MODE),
        0
    );
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Ar0234::with_default_address(ar0234_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [
        RegVal16::new(0x302A, 0x0005),
        RegVal16::new(0x302C, 0x0001),
        RegVal16::new(0x3030, 0x004B),
    ];
    cam.init_with_table(&table, Mode::Hd1080pFps60.info(), &mut delay)
        .unwrap();
    assert_eq!(read_word(cam.bus(), DEFAULT_ADDRESS, 0x3030), 0x004B);
    assert_eq!(cam.vts(), 1_250);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Ar0234::with_default_address(ar0234_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1920x1200Fps60, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(4_000).unwrap(), 300);
    assert_eq!(ctrl.set_gain_q8(512).unwrap(), 0x0010);
    assert_eq!(ctrl.set_frame_rate_hz_x10(300).unwrap(), 300);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Ar0234::with_default_address(ar0234_bus(DEFAULT_ADDRESS, CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ar0234::with_default_address(ar0234_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1920x1200Fps60, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gains_grouped(400, 0x0014, 0x0100)
        .unwrap();
    cam.set_vts(1_500).unwrap();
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
        cam.set_exposure_and_gains_grouped(300, 0x0010, 0x00C0)?;
        cam.set_frame_rate_hz_x10(500)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state AR0234 ops must allocate nothing");
}
