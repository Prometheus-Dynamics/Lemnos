use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov7251::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Mode, Ov7251,
    RegVal, SensorConfig, TestPattern, pack_exposure_lines, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn ov7251_bus(addr: u8, chip_id: u16) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &chip_id.to_be_bytes())
        .with_registers(addr, reg::CHIP_REV, &[0x02])
}

fn read_u16_be(bus: &MockI2c, addr: u8, reg_hi: u16) -> u16 {
    let hi = bus.register(addr, reg_hi);
    let lo = bus.register(addr, reg_hi + 1);
    u16::from_be_bytes([hi, lo])
}

#[test]
fn rejects_invalid_addresses_and_accepts_alternate() {
    assert_eq!(
        Ov7251::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov7251::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    let mut cam = Ov7251::new(
        ov7251_bus(ALT_ADDRESS, CHIP_ID),
        SensorConfig::new(ALT_ADDRESS),
    )
    .unwrap();
    assert_eq!(cam.address(), ALT_ADDRESS);
    assert_eq!(cam.probe().unwrap(), CHIP_ID);
    assert_eq!(cam.read_chip_rev().unwrap(), 0x02);
}

#[test]
fn probe_rejects_wrong_chip_id() {
    let mut cam = Ov7251::with_default_address(ov7251_bus(DEFAULT_ADDRESS, 0x9281));
    assert_eq!(cam.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_vga_100fps_and_binned_180_200fps_modes() {
    let mut cam = Ov7251::with_default_address(ov7251_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Vga640x480Fps100, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.mode_info().width, 640);
    assert_eq!(cam.mode_info().height, 480);
    assert_eq!(cam.vts(), 516);
    assert_eq!(cam.exposure_lines(), 516 - EXPOSURE_MARGIN);
    assert_eq!(cam.gain_reg(), AGAIN_MIN);
    assert!(!cam.is_streaming());
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI),
        640
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_Y_OUTPUT_SIZE_HI),
        480
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_VTS_HI),
        516
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_X_INC), 0x11);

    cam.configure_mode(Mode::Binned320x240Fps180, &mut delay)
        .unwrap();
    assert_eq!(cam.mode_info().width, 320);
    assert_eq!(cam.mode_info().height, 240);
    assert_eq!(cam.vts(), 287);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_X_INC), 0x31);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1),
        0x41
    );

    cam.configure_mode(Mode::Binned320x240Fps200, &mut delay)
        .unwrap();
    assert_eq!(cam.vts(), 258);
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TIMING_VTS_HI),
        258
    );
}

#[test]
fn vts_exposure_gain_grouped_flips_and_test_pattern() {
    let mut cam = Ov7251::new(
        ov7251_bus(DEFAULT_ADDRESS, CHIP_ID),
        SensorConfig::default().with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Fps100, &mut delay)
        .unwrap();
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT1),
        0x44
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TIMING_FORMAT2),
        0x04
    );

    // Lower FPS to ~50 fps, extend exposure, then shrink VTS and verify exposure re-clamps.
    let fps50 = cam.set_frame_rate_hz_x10(500).unwrap();
    assert!((499..=501).contains(&fps50), "fps={fps50}");
    let vts50 = cam.vts();
    assert!(vts50 > 1_000);
    assert_eq!(cam.set_exposure_lines(900).unwrap(), 900);

    let shrunk = cam.set_vts(100).unwrap();
    assert_eq!(shrunk, 516);
    assert_eq!(cam.exposure_lines(), 516 - EXPOSURE_MARGIN);

    // Atomic group hold update.
    let (exp, gain) = cam.set_exposure_and_gain_grouped(250, 320).unwrap();
    assert_eq!(exp, 250);
    assert_eq!(gain, 320);
    let packed = pack_exposure_lines(250);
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
    assert_eq!(read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::AGAIN_HI), 320);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0xA0);

    // Gain clamping.
    assert_eq!(cam.set_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_gain_reg(5_000).unwrap(), AGAIN_MAX);

    // Test patterns.
    cam.set_test_pattern(TestPattern::Squares).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::Squares);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x82);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Ov7251::with_default_address(ov7251_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x30B3, 0x64), RegVal::new(0x4837, 0x18)];
    cam.init_with_table(&table, Mode::Binned320x240Fps200.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x4837), 0x18);
    assert_eq!(cam.vts(), 258);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Ov7251::with_default_address(ov7251_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Fps100, &mut delay)
        .unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    let lines = ctrl.set_exposure_us(5_000).unwrap();
    assert_eq!(lines, 259);
    let gain_code = ctrl.set_gain_q8(512).unwrap();
    assert_eq!(gain_code, 32);
    let fps = ctrl.set_frame_rate_hz_x10(600).unwrap();
    assert!((599..=601).contains(&fps), "fps={fps}");
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Ov7251::with_default_address(ov7251_bus(DEFAULT_ADDRESS, CHIP_ID));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov7251::with_default_address(ov7251_bus(DEFAULT_ADDRESS, CHIP_ID));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Fps100, &mut delay)
        .unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gain_grouped(200, 64).unwrap();
    cam.set_vts(600).unwrap();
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
        cam.set_exposure_and_gain_grouped(180, 48)?;
        cam.set_frame_rate_hz_x10(800)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state OV7251 ops must allocate nothing");
}
