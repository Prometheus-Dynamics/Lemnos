use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx415::{
    BitDepth, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, EXPOSURE_MIN, GAIN_MAX_0P3DB, Imx415,
    LaneConfig, Mode, RegVal, SHR0_MIN, SensorConfig, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_sensor(addr: u8) -> MockI2c {
    // SENSOR_INFO is 16-bit LE; top 4 bits may carry non-zero revision bits masked by 0x0FFF.
    let info_with_rev: u16 = 0xA000 | CHIP_ID;
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::SENSOR_INFO_LO, &info_with_rev.to_le_bytes())
}

fn read_u16_le(bus: &MockI2c, addr: u8, lo: u16) -> u16 {
    u16::from_le_bytes([bus.register(addr, lo), bus.register(addr, lo + 1)])
}

fn read_u20_le(bus: &MockI2c, addr: u8, lo: u16) -> u32 {
    u32::from_le_bytes([
        bus.register(addr, lo),
        bus.register(addr, lo + 1),
        bus.register(addr, lo + 2) & 0x0F,
        0,
    ])
}

#[test]
fn rejects_invalid_address_wrong_id_and_2lane_4k60() {
    assert_eq!(
        Imx415::new(MockI2c::new(), SensorConfig::new(0x04)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx415::new(MockI2c::new(), SensorConfig::new(0x79)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(
            DEFAULT_ADDRESS,
            reg::SENSOR_INFO_LO,
            &0x0219u16.to_le_bytes(),
        );
    let mut cam = Imx415::with_default_address(wrong);
    assert_eq!(cam.probe().unwrap_err(), Status::NO_DEVICE);

    // 4K@60 requires 4-lane MIPI.
    let cfg2 = SensorConfig::new(DEFAULT_ADDRESS).with_lanes(LaneConfig::TwoLane);
    let mut cam2 = Imx415::new(mock_sensor(DEFAULT_ADDRESS), cfg2).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(
        cam2.configure_mode(Mode::Uhd3864x2192Fps60, &mut delay)
            .unwrap_err(),
        Status::NOT_SUPPORTED
    );
}

#[test]
fn configures_4k30_4k60_and_2lane_raw12_1080p60() {
    let mut cam = Imx415::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    assert_eq!(cam.probe().unwrap(), CHIP_ID);

    cam.configure_mode(Mode::Uhd3864x2192Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.lanes(), LaneConfig::FourLane);
    assert_eq!(cam.bit_depth(), BitDepth::Raw10);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::LANEMODE), 0x03);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::ADBIT), 0x00);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MDBIT), 0x00);
    assert_eq!(
        read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::BLKLEVEL_LO),
        50
    );
    assert_eq!(read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::HMAX_LO), 550);
    assert_eq!(read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::VMAX_LO), 2_250);
    assert!(!cam.is_streaming());

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MODE), 0x00);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::XMSTA), 0x00);

    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MODE), 0x01);

    // 2-lane RAW12 1080p@60 with initial flips.
    let cfg = SensorConfig::new(DEFAULT_ADDRESS)
        .with_lanes(LaneConfig::TwoLane)
        .with_bit_depth(BitDepth::Raw12)
        .with_flips(true, true);
    let mut cam2 = Imx415::new(mock_sensor(DEFAULT_ADDRESS), cfg).unwrap();
    cam2.configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam2.bus().register(DEFAULT_ADDRESS, reg::LANEMODE), 0x01);
    assert_eq!(cam2.bus().register(DEFAULT_ADDRESS, reg::ADBIT), 0x01);
    assert_eq!(cam2.bus().register(DEFAULT_ADDRESS, reg::MDBIT), 0x01);
    assert_eq!(
        read_u16_le(cam2.bus(), DEFAULT_ADDRESS, reg::BLKLEVEL_LO),
        200
    );
    assert_eq!(
        cam2.bus().register(DEFAULT_ADDRESS, reg::WINMODE),
        reg::WINMODE_WINDOW_CROP
    );
    assert_eq!(cam2.bus().register(DEFAULT_ADDRESS, reg::REVERSE), 0x03);
}

#[test]
fn vmax_shr0_reghold_and_0p3db_gain_control() {
    let mut cam = Imx415::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3864x2192Fps30, &mut delay)
        .unwrap();

    // 2000 us -> 135 lines exact -> SHR0 = 2250 - 135 = 2115.
    assert_eq!(cam.set_exposure_us(2_000).unwrap(), 135);
    assert_eq!(cam.exposure_lines(), 135);
    assert_eq!(read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::SHR0_LO), 2_115);

    // Lower/upper clamps.
    assert_eq!(cam.set_exposure_lines(0).unwrap(), EXPOSURE_MIN);
    assert_eq!(
        cam.set_exposure_lines(u16::MAX).unwrap(),
        2_250 - EXPOSURE_MARGIN
    );
    assert_eq!(
        read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::SHR0_LO),
        u32::from(SHR0_MIN)
    );

    // Extend VMAX to 4500 (15.0 FPS), raise exposure, then shrink back to 2250 -> auto-clamp.
    assert_eq!(cam.set_frame_rate_hz_x10(150).unwrap(), 150);
    assert_eq!(cam.vmax(), 4_500);
    assert_eq!(cam.set_exposure_lines(3_500).unwrap(), 3_500);
    assert_eq!(cam.set_vmax(2_250).unwrap(), 2_250);
    assert_eq!(cam.exposure_lines(), 2_250 - EXPOSURE_MARGIN);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REGHOLD), 0x00);

    // Atomic REGHOLD update of SHR0 + 72 dB gain.
    let (exp, gain) = cam.set_exposure_and_gain_grouped(500, 240).unwrap();
    assert_eq!((exp, gain), (500, GAIN_MAX_0P3DB));
    assert_eq!(read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::SHR0_LO), 1_750);
    assert_eq!(
        read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::GAIN_PCG_0_LO),
        240
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REGHOLD), 0x00);

    // Clamp above 240 (72.0 dB).
    assert_eq!(cam.set_gain_0p3db(255).unwrap(), GAIN_MAX_0P3DB);
}

#[test]
fn flips_rollback_on_bus_error() {
    let mut cam = Imx415::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3864x2192Fps30, &mut delay)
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
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REVERSE), 0x01);
    cam.set_vflip(true).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REVERSE), 0x03);
}

#[test]
fn test_patterns_and_custom_table_replay() {
    let mut cam = Imx415::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    let table = [
        RegVal::new(0x4001, 0x03),
        RegVal::new(0x3031, 0x01),
        RegVal::new(0x3032, 0x01),
    ];
    cam.init_with_table(&table, Mode::Uhd3864x2192Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x3032), 0x01);
    assert_eq!(cam.mode_info().width, 3_864);

    cam.set_test_pattern(TestPattern::VerticalColorBars)
        .unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::VerticalColorBars);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TPG_PATSEL_DUOUT),
        11
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TPG_COLORWIDTH),
        0x11
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TPG_EN_DUOUT), 0x01);

    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TPG_EN_DUOUT), 0x00);
}

fn drive_contract<C: CameraControl>(cam: &mut C) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on()?;
    let lines = cam.set_exposure_us(2_000)?;
    let gain = cam.set_gain_q8(512)?;
    let fps = cam.set_frame_rate_hz_x10(150)?;
    cam.set_hflip(true)?;
    cam.set_vflip(true)?;
    cam.stream_off()?;
    Ok((lines, gain, fps))
}

#[test]
fn camera_control_contract_works_polymorphically() {
    let mut cam = Imx415::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3864x2192Fps30, &mut delay)
        .unwrap();
    let (lines, gain, fps) = drive_contract(&mut cam).unwrap();
    assert_eq!(lines, 135);
    assert_eq!(gain, 20);
    assert_eq!(fps, 150);
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert!(!cam.is_streaming());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx415::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3864x2192Fps30, &mut delay)
        .unwrap();
    cam.set_exposure_and_gain_grouped(500, 40).unwrap();
    cam.set_vmax(4_500).unwrap();
    cam.set_flips(true, false).unwrap();
    cam.set_test_pattern(TestPattern::HorizontalColorBars)
        .unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(2_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(300, 80)?;
        cam.set_frame_rate_hz_x10(200)?;
        cam.set_flips(false, true)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state IMX415 ops must allocate nothing");
}
