use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx290::{
    BitDepth, ConversionGain, DEFAULT_ADDRESS, EXPOSURE_MARGIN, GAIN_MAX_0P3DB, Imx290, LaneConfig,
    Mode, RegVal, SensorConfig, TestPattern, exposure_lines_to_shs1, gain_q8_to_0p3db, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn imx290_bus(standby: u8) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::STANDBY, &[standby])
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
fn validates_address_and_probes_standby_register() {
    assert_eq!(
        Imx290::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx290::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut cam = Imx290::with_default_address(imx290_bus(0x01));
    assert_eq!(cam.probe().unwrap(), 0x01);

    let mut bad = Imx290::with_default_address(imx290_bus(0xFF));
    assert_eq!(bad.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_1080p60_1080p120_and_720p120_across_2lane_and_4lane_profiles() {
    let mut cam = Imx290::new(
        imx290_bus(0x01),
        SensorConfig::default()
            .with_lanes(LaneConfig::FourLane)
            .with_bit_depth(BitDepth::Raw12)
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Hd1080pFps120, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.lanes(), LaneConfig::FourLane);
    assert_eq!(cam.bit_depth(), BitDepth::Raw12);
    assert_eq!(cam.mode_info().width, 1_920);
    assert_eq!(cam.mode_info().height, 1_080);
    assert_eq!(cam.vmax(), 1_125);
    assert_eq!(cam.exposure_lines(), 1_125 - EXPOSURE_MARGIN);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PHY_LANE_NUM), 0x03);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CSI_LANE_MODE),
        0x03
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::ADBIT), 0x01);
    assert_eq!(read_u16_le(cam.bus(), reg::CSI_DT_FMT_LO), 0x0C0C);
    assert_eq!(read_u16_le(cam.bus(), reg::BLKLEVEL_LO), 0x00F0);
    assert_eq!(read_u16_le(cam.bus(), reg::X_OUT_SIZE_LO), 1_920);
    assert_eq!(read_u16_le(cam.bus(), reg::Y_OUT_SIZE_LO), 1_080);
    assert_eq!(read_u16_le(cam.bus(), reg::HMAX_LO), 1_100);
    assert_eq!(read_u24_le(cam.bus(), reg::VMAX_LO), 1_125);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CTRL07),
        reg::CTRL07_WINMODE_1080P | reg::CTRL07_HREVERSE | reg::CTRL07_VREVERSE
    );

    cam.configure_mode(Mode::Hd720pFps120, &mut delay).unwrap();
    assert_eq!(cam.mode_info().width, 1_280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.vmax(), 750);
    assert_eq!(read_u16_le(cam.bus(), reg::HMAX_LO), 1_650);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CTRL07),
        reg::CTRL07_WINMODE_720P | reg::CTRL07_HREVERSE | reg::CTRL07_VREVERSE
    );

    let mut cam2 = Imx290::with_default_address(imx290_bus(0x01));
    cam2.configure_mode(Mode::Hd1080pFps60, &mut delay).unwrap();
    assert_eq!(
        cam2.bus().register(DEFAULT_ADDRESS, reg::PHY_LANE_NUM),
        0x01
    );
    assert_eq!(read_u16_le(cam2.bus(), reg::HMAX_LO), 2_200);
    assert_eq!(read_u16_le(cam2.bus(), reg::BLKLEVEL_LO), 0x003C);
}

#[test]
fn gain_0p3db_auto_hcg_vmax_shs1_reghold_and_test_patterns() {
    let mut cam = Imx290::with_default_address(imx290_bus(0x01));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pFps60, &mut delay).unwrap();

    // Auto-HCG toggles FRSEL bit 4 at threshold (34 = 10.2 dB).
    assert!(!cam.is_hcg_active());
    assert_eq!(cam.set_gain_0p3db(20).unwrap(), 20);
    assert!(!cam.is_hcg_active());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FRSEL), 0x01);

    assert_eq!(cam.set_gain_0p3db(100).unwrap(), 100);
    assert!(cam.is_hcg_active());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::FRSEL),
        0x01 | reg::FRSEL_HCG
    );

    // Clamp gain at 240 (72.0 dB).
    assert_eq!(cam.set_gain_0p3db(255).unwrap(), GAIN_MAX_0P3DB);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GAIN), 240);

    // Explicit LCG override clears HCG bit.
    assert!(!cam.set_conversion_gain(ConversionGain::Lcg).unwrap());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FRSEL), 0x01);
    assert!(cam.set_conversion_gain(ConversionGain::Hcg).unwrap());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::FRSEL),
        0x01 | reg::FRSEL_HCG
    );

    // Extend VMAX for 30 fps, set long exposure, then shrink VMAX and verify SHS1 clamping.
    assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
    assert_eq!(cam.vmax(), 2_250);
    assert_eq!(cam.set_exposure_lines(2_000).unwrap(), 2_000);
    assert_eq!(
        read_u24_le(cam.bus(), reg::SHS1_LO),
        u32::from(exposure_lines_to_shs1(2_250, 2_000))
    );

    assert_eq!(cam.set_vmax(500).unwrap(), 1_125);
    assert_eq!(cam.exposure_lines(), 1_123);
    assert_eq!(read_u24_le(cam.bus(), reg::SHS1_LO), 1);

    // Atomic REGHOLD update of exposure + gain + HCG.
    cam.set_conversion_gain(ConversionGain::AutoHcg {
        threshold_0p3db: 34,
    })
    .unwrap();
    let (exp, gain) = cam.set_exposure_and_gain_grouped(400, 10).unwrap();
    assert_eq!(exp, 400);
    assert_eq!(gain, 10);
    assert!(!cam.is_hcg_active());
    assert_eq!(read_u24_le(cam.bus(), reg::SHS1_LO), 1_125 - 400 - 1);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GAIN), 10);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REGHOLD), 0x00);

    // Test patterns.
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PGCTRL), 0xA3);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PGCTRL), 0x00);
}

#[test]
fn replays_custom_register_table() {
    let mut cam = Imx290::with_default_address(imx290_bus(0x01));
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x317C, 0x00), RegVal::new(0x31EC, 0x0E)];
    cam.init_with_table(&table, Mode::Hd720pFps120.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x31EC), 0x0E);
    assert_eq!(cam.vmax(), 750);
}

#[test]
fn camera_control_contract_polymorphic() {
    let mut cam = Imx290::with_default_address(imx290_bus(0x01));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pFps60, &mut delay).unwrap();

    let ctrl: &mut dyn CameraControl = &mut cam;
    ctrl.stream_on().unwrap();
    assert_eq!(ctrl.set_exposure_us(4_000).unwrap(), 270);
    assert_eq!(
        ctrl.set_gain_q8(1_024).unwrap(),
        u16::from(gain_q8_to_0p3db(1_024))
    );
    assert_eq!(ctrl.set_frame_rate_hz_x10(300).unwrap(), 300);
    ctrl.set_hflip(true).unwrap();
    ctrl.set_vflip(true).unwrap();
    ctrl.stream_off().unwrap();
}

#[test]
fn bus_error_propagation_and_flip_rollback() {
    let mut cam = Imx290::with_default_address(imx290_bus(0x01));
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    cam.set_hflip(true).unwrap();
    assert!(cam.hflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx290::with_default_address(imx290_bus(0x01));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pFps60, &mut delay).unwrap();

    // Warm up MockI2c register map keys so BTreeMap does not allocate inside the measurement.
    cam.set_exposure_and_gain_grouped(400, 60).unwrap();
    cam.set_vmax(1_500).unwrap();
    cam.set_hflip(true).unwrap();
    cam.set_vflip(true).unwrap();
    cam.set_test_pattern(TestPattern::VerticalBars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(4_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(300, 10)?;
        cam.set_frame_rate_hz_x10(500)?;
        cam.set_hflip(false)?;
        cam.set_vflip(false)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state IMX290 ops must allocate nothing");
}
