use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx296::{
    CHIP_ID, DEFAULT_ADDRESS, DEFAULT_HMAX, EXPOSURE_MARGIN, GAIN_DB_X10_MAX, Imx296, Mode, RegVal,
    SENSOR_INFO_IMX296, SENSOR_INFO_MONO_BIT, SensorConfig, TestPattern, TriggerMode, Variant,
    exposure_lines_to_shs1, gain_q8_to_db_x10, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn imx296_bus(sensor_info: u16) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(
            DEFAULT_ADDRESS,
            reg::SENSOR_INFO_LO,
            &sensor_info.to_le_bytes(),
        )
}

fn read_u16_le(bus: &MockI2c, reg_lo: u16) -> u16 {
    let b0 = bus.register(DEFAULT_ADDRESS, reg_lo);
    let b1 = bus.register(DEFAULT_ADDRESS, reg_lo + 1);
    u16::from_le_bytes([b0, b1])
}

fn read_u24_le(bus: &MockI2c, reg_lo: u16) -> u32 {
    let b0 = bus.register(DEFAULT_ADDRESS, reg_lo);
    let b1 = bus.register(DEFAULT_ADDRESS, reg_lo + 1);
    let b2 = bus.register(DEFAULT_ADDRESS, reg_lo + 2);
    u32::from_le_bytes([b0, b1, b2, 0])
}

#[test]
fn rejects_invalid_addresses() {
    assert_eq!(
        Imx296::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx296::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Imx296::new(MockI2c::new(), SensorConfig::new(0x1A)).is_ok());
}

#[test]
fn probes_mono_color_and_canonical_ids_and_rejects_mismatch() {
    let mut cam_mono =
        Imx296::with_default_address(imx296_bus(SENSOR_INFO_IMX296 | SENSOR_INFO_MONO_BIT));
    assert_eq!(cam_mono.probe().unwrap(), Variant::Mono);
    assert_eq!(cam_mono.variant(), Variant::Mono);

    let mut cam_color = Imx296::with_default_address(imx296_bus(SENSOR_INFO_IMX296));
    assert_eq!(cam_color.probe().unwrap(), Variant::Color);
    assert_eq!(cam_color.variant(), Variant::Color);

    let mut cam_canon = Imx296::with_default_address(imx296_bus(CHIP_ID));
    assert_eq!(cam_canon.probe().unwrap(), Variant::Mono);

    let mut cam_bad = Imx296::with_default_address(imx296_bus(0x9999));
    assert_eq!(cam_bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_full_and_crop_modes_with_le_registers() {
    let mut cam =
        Imx296::with_default_address(imx296_bus(SENSOR_INFO_IMX296 | SENSOR_INFO_MONO_BIT));
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Full1456x1088Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.mode_info().width, 1_456);
    assert_eq!(cam.mode_info().height, 1_088);
    assert_eq!(cam.vmax(), 1_118);
    assert_eq!(cam.exposure_lines(), 1_118 - EXPOSURE_MARGIN);
    assert!(!cam.is_streaming());

    let bus = cam.bus();
    assert_eq!(read_u16_le(bus, reg::CROP_X_START_LO), 0);
    assert_eq!(read_u16_le(bus, reg::CROP_Y_START_LO), 0);
    assert_eq!(read_u16_le(bus, reg::CROP_WIDTH_LO), 1_456);
    assert_eq!(read_u16_le(bus, reg::CROP_HEIGHT_LO), 1_088);
    assert_eq!(read_u16_le(bus, reg::HMAX_LO), DEFAULT_HMAX);
    assert_eq!(read_u24_le(bus, reg::VMAX_LO), 1_118);
    assert_eq!(read_u16_le(bus, reg::BLKLEVEL_LO), 0x003C);
    assert_eq!(
        read_u24_le(bus, reg::SHS1_LO),
        u32::from(exposure_lines_to_shs1(1_118, 1_114))
    );
    assert_eq!(read_u16_le(bus, reg::GAIN_LO), 0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::CTRL0B), 0x00);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::CTRL00),
        reg::CTRL00_STANDBY
    );

    cam.configure_mode(Mode::Crop728x544Fps118, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.mode_info().width, 728);
    assert_eq!(cam.mode_info().height, 544);
    assert_eq!(cam.vmax(), 574);
    assert_eq!(read_u16_le(cam.bus(), reg::CROP_X_START_LO), 364);
    assert_eq!(read_u16_le(cam.bus(), reg::CROP_Y_START_LO), 272);
    assert_eq!(read_u24_le(cam.bus(), reg::VMAX_LO), 574);
}

#[test]
fn external_trigger_stream_and_test_patterns() {
    let mut cam = Imx296::new(
        imx296_bus(SENSOR_INFO_IMX296),
        SensorConfig::default().with_trigger(TriggerMode::External),
    )
    .unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1456x1088Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam.trigger_mode(), TriggerMode::External);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CTRL0B),
        reg::CTRL0B_TRIGEN
    );

    cam.set_trigger_mode(TriggerMode::Internal).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::CTRL0B), 0x00);

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::CTRL00), 0x00);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::CTRL0A), 0xF0);

    cam.set_test_pattern(TestPattern::VerticalBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::VerticalBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PGCTRL), 0x01);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PG_PATTERN), 0x04);

    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PGCTRL), 0x00);

    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::CTRL0A), 0xF1);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CTRL00),
        reg::CTRL00_STANDBY
    );
}

#[test]
fn vmax_exposure_shs1_and_grouped_hold() {
    let mut cam = Imx296::with_default_address(imx296_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1456x1088Fps60, &mut delay)
        .unwrap();

    // Extend VMAX to ~30 fps, set long exposure, then shrink VMAX and verify exposure clamps.
    let fps30 = cam.set_frame_rate_hz_x10(300).unwrap();
    assert!((299..=301).contains(&fps30), "got {fps30}");
    let vmax30 = cam.vmax();
    assert!(vmax30 > 2_000);

    let applied_exp = cam.set_exposure_lines(2_000).unwrap();
    assert_eq!(applied_exp, 2_000);
    assert_eq!(
        read_u24_le(cam.bus(), reg::SHS1_LO),
        u32::from(vmax30 - 2_000)
    );

    // Shrink VMAX back to 1118 -> exposure must clamp to 1114 and SHS1 must become 4.
    let shrunk = cam.set_vmax(500).unwrap();
    assert_eq!(shrunk, 1_118);
    assert_eq!(cam.exposure_lines(), 1_114);
    assert_eq!(read_u24_le(cam.bus(), reg::SHS1_LO), 4);

    // Atomic REGHOLD update of exposure + gain.
    let (exp, gain) = cam.set_exposure_and_gain_grouped(500, 180).unwrap();
    assert_eq!(exp, 500);
    assert_eq!(gain, 180);
    assert_eq!(cam.exposure_lines(), 500);
    assert_eq!(cam.gain_db_x10(), 180);
    assert_eq!(read_u24_le(cam.bus(), reg::SHS1_LO), 1_118 - 500);
    assert_eq!(read_u16_le(cam.bus(), reg::GAIN_LO), 180);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::CTRL08), 0x00);

    // Clamping of gain above 48.0 dB.
    assert_eq!(cam.set_gain_db_x10(999).unwrap(), GAIN_DB_X10_MAX);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Imx296::with_default_address(imx296_bus(SENSOR_INFO_IMX296));
    let mut delay = MockDelay::new();
    let table = [
        RegVal::new(0x3054, 0x3C),
        RegVal::new(0x3055, 0x00),
        RegVal::new(0x418C, 0x2A),
    ];
    cam.init_with_table(&table, Mode::Crop728x544Fps118.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x418C), 0x2A);
    assert_eq!(cam.vmax(), 574);
}

#[test]
fn camera_control_contract_polymorphic_and_flip_rejection() {
    let mut cam = Imx296::with_default_address(imx296_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1456x1088Fps60, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    let lines = ctrl.set_exposure_us(10_000).unwrap();
    assert!((670..=680).contains(&lines), "lines={lines}");
    let gain_code = ctrl.set_gain_q8(512).unwrap();
    assert_eq!(gain_code, gain_q8_to_db_x10(512));
    assert_eq!(gain_code, 60);
    let fps = ctrl.set_frame_rate_hz_x10(600).unwrap();
    assert!((599..=604).contains(&fps), "fps={fps}");
    assert_eq!(ctrl.set_hflip(false), Ok(()));
    assert_eq!(ctrl.set_vflip(false), Ok(()));
    assert_eq!(ctrl.set_hflip(true), Err(Status::NOT_SUPPORTED));
    assert_eq!(ctrl.set_vflip(true), Err(Status::NOT_SUPPORTED));
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_recovery() {
    let mut cam = Imx296::with_default_address(imx296_bus(CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.probe().unwrap_err(), Status::BUSY);
    assert_eq!(cam.probe().unwrap(), Variant::Mono);
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx296::with_default_address(imx296_bus(CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full1456x1088Fps60, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gain_grouped(400, 120).unwrap();
    cam.set_vmax(1_200).unwrap();
    cam.set_test_pattern(TestPattern::SolidColor).unwrap();
    cam.set_trigger_mode(TriggerMode::External).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(8_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(300, 90)?;
        cam.set_frame_rate_hz_x10(500)?;
        cam.set_trigger_mode(TriggerMode::Internal)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state IMX296 ops must allocate nothing");
}
