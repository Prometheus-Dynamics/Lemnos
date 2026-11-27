use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx258::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, DGAIN_MAX, DGAIN_MIN,
    EXPOSURE_MARGIN, EXPOSURE_MIN, Imx258, LaneConfig, Mode, RegVal, SensorConfig, TestPattern,
    reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_sensor(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes())
}

fn read_u16_be(bus: &MockI2c, addr: u8, hi: u16) -> u16 {
    u16::from_be_bytes([bus.register(addr, hi), bus.register(addr, hi + 1)])
}

#[test]
fn rejects_invalid_address_and_wrong_chip_id() {
    assert_eq!(
        Imx258::new(MockI2c::new(), SensorConfig::new(0x03)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx258::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &0x0519u16.to_be_bytes());
    let mut cam = Imx258::with_default_address(wrong);
    assert_eq!(cam.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_4lane_and_2lane_modes_and_streaming() {
    let mut cam = Imx258::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    assert_eq!(cam.probe().unwrap(), CHIP_ID);

    cam.configure_mode(Mode::Full4208x3120Fps30, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.lanes(), LaneConfig::FourLane);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CSI_LANE_MODE),
        0x03
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::X_OUT_SIZE_HI),
        4_208
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::Y_OUT_SIZE_HI),
        3_120
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::FRAME_LENGTH_LINES_HI),
        3_156
    );
    assert!(!cam.is_streaming());

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);

    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);

    // 2-lane alternate address 0x10 high-speed 1048x780 mode (60 FPS on 2-lane) with flips.
    let cfg = SensorConfig::new(ALT_ADDRESS)
        .with_lanes(LaneConfig::TwoLane)
        .with_flips(true, true);
    let mut cam2 = Imx258::new(mock_sensor(ALT_ADDRESS), cfg).unwrap();
    cam2.configure_mode(Mode::HighSpeed1048x780Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam2.lanes(), LaneConfig::TwoLane);
    assert_eq!(cam2.mode_info().default_fps_x10(), 600);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::CSI_LANE_MODE), 0x01);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::BINNING_MODE), 0x01);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::BINNING_TYPE), 0x42);
    assert_eq!(
        cam2.bus().register(ALT_ADDRESS, reg::IMAGE_ORIENTATION),
        0x03
    );
}

#[test]
fn fll_cit_grouped_hold_and_sony_gains() {
    let mut cam = Imx258::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned2104x1560Fps30, &mut delay)
        .unwrap();

    // 16725 us -> 1584 lines EXACT.
    assert_eq!(cam.set_exposure_us(16_725).unwrap(), 1_584);
    assert_eq!(cam.exposure_lines(), 1_584);
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::COARSE_INTEGRATION_TIME_HI),
        1_584
    );

    // Lower/upper clamps.
    assert_eq!(cam.set_exposure_lines(0).unwrap(), EXPOSURE_MIN);
    assert_eq!(
        cam.set_exposure_lines(u16::MAX).unwrap(),
        3_156 - EXPOSURE_MARGIN
    );

    // Raise FPS to 60.0 (FLL = 1578) -> exposure auto-clamps inside GROUPED_PARAMETER_HOLD.
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.fll(), 1_578);
    assert_eq!(cam.exposure_lines(), 1_578 - EXPOSURE_MARGIN);
    assert_eq!(
        cam.bus()
            .register(DEFAULT_ADDRESS, reg::GROUPED_PARAMETER_HOLD),
        0x00
    );

    // Atomic GROUPED_PARAMETER_HOLD update of exposure + analog gain + 4-channel digital gain.
    let (exp, ag, dg) = cam
        .set_exposure_and_gains_grouped(800, 256, 0x0200)
        .unwrap();
    assert_eq!((exp, ag, dg), (800, 256, 0x0200));
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::ANA_GAIN_GLOBAL_HI),
        256
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::DIG_GAIN_GR_HI),
        0x0200
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::DIG_GAIN_R_HI),
        0x0200
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::DIG_GAIN_B_HI),
        0x0200
    );
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::DIG_GAIN_GB_HI),
        0x0200
    );

    // Gain bounds.
    assert_eq!(cam.set_analog_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_analog_gain_reg(u16::MAX).unwrap(), AGAIN_MAX);
    assert_eq!(cam.set_digital_gain_reg(0).unwrap(), DGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(u16::MAX).unwrap(), DGAIN_MAX);
}

#[test]
fn flips_rollback_on_bus_error() {
    let mut cam = Imx258::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full4208x3120Fps30, &mut delay)
        .unwrap();

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.vflip());

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_flips(true, true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    assert!(!cam.vflip());

    cam.set_flips(true, false).unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::IMAGE_ORIENTATION),
        0x01
    );
    cam.set_vflip(true).unwrap();
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::IMAGE_ORIENTATION),
        0x03
    );
}

#[test]
fn test_patterns_and_custom_table_replay() {
    let mut cam = Imx258::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    let table = [
        RegVal::new(0x0114, 0x03),
        RegVal::new(0x0305, 0x04),
        RegVal::new(0x0307, 0x69),
    ];
    cam.init_with_table(&table, Mode::Binned2104x1560Fps30.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x0307), 0x69);
    assert_eq!(cam.mode_info().width, 2_104);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TEST_PATTERN_HI),
        2
    );

    cam.set_test_pattern(TestPattern::Pn9).unwrap();
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TEST_PATTERN_HI),
        4
    );

    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(
        read_u16_be(cam.bus(), DEFAULT_ADDRESS, reg::TEST_PATTERN_HI),
        0
    );
}

fn drive_contract<C: CameraControl>(cam: &mut C) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on()?;
    let lines = cam.set_exposure_us(16_725)?;
    let gain = cam.set_gain_q8(512)?;
    let fps = cam.set_frame_rate_hz_x10(150)?;
    cam.set_hflip(true)?;
    cam.set_vflip(true)?;
    cam.stream_off()?;
    Ok((lines, gain, fps))
}

#[test]
fn camera_control_contract_works_polymorphically() {
    let mut cam = Imx258::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full4208x3120Fps30, &mut delay)
        .unwrap();
    let (lines, gain, fps) = drive_contract(&mut cam).unwrap();
    assert_eq!(lines, 1_584);
    assert_eq!(gain, 256);
    assert_eq!(fps, 150);
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert!(!cam.is_streaming());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx258::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full4208x3120Fps30, &mut delay)
        .unwrap();
    cam.set_exposure_and_gains_grouped(800, 256, 0x0200)
        .unwrap();
    cam.set_fll(4_000).unwrap();
    cam.set_flips(true, false).unwrap();
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(16_725)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gains_grouped(600, 384, 0x0100)?;
        cam.set_frame_rate_hz_x10(200)?;
        cam.set_flips(false, true)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state IMX258 ops must allocate nothing");
}
