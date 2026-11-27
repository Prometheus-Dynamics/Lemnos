use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx335::{
    BitDepth, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MARGIN, EXPOSURE_MIN, GAIN_MAX_0P3DB, Imx335,
    LaneConfig, Mode, RegVal, SHUTTER_MIN, SensorConfig, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::{ErrorType, I2c, Operation};
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_sensor(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::ID, &[CHIP_ID])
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
fn rejects_invalid_address_and_wrong_chip_id() {
    assert_eq!(
        Imx335::new(MockI2c::new(), SensorConfig::new(0x05)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx335::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::ID, &[0xFF]);
    let mut cam = Imx335::with_default_address(wrong);
    assert_eq!(cam.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_4lane_raw10_and_2lane_raw12_modes_and_streaming() {
    let mut cam = Imx335::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    assert_eq!(cam.probe().unwrap(), CHIP_ID);

    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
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
    assert_eq!(read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::VMAX_LO), 4_500);
    assert_eq!(read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::HMAX_LO), 550);
    assert!(!cam.is_streaming());

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STANDBY), 0x00);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::XMSTA), 0x00);

    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STANDBY), 0x01);

    // 2-lane RAW12 windowed 1080p@60 with initial flips.
    let cfg = SensorConfig::new(DEFAULT_ADDRESS)
        .with_lanes(LaneConfig::TwoLane)
        .with_bit_depth(BitDepth::Raw12)
        .with_flips(true, true);
    let mut cam12 = Imx335::new(mock_sensor(DEFAULT_ADDRESS), cfg).unwrap();
    cam12
        .configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam12.bus().register(DEFAULT_ADDRESS, reg::LANEMODE), 0x01);
    assert_eq!(cam12.bus().register(DEFAULT_ADDRESS, reg::ADBIT), 0x01);
    assert_eq!(cam12.bus().register(DEFAULT_ADDRESS, reg::MDBIT), 0x01);
    assert_eq!(
        read_u16_le(cam12.bus(), DEFAULT_ADDRESS, reg::BLKLEVEL_LO),
        200
    );
    assert_eq!(
        cam12.bus().register(DEFAULT_ADDRESS, reg::WINMODE),
        reg::WINMODE_WINDOW_CROP
    );
    assert_eq!(
        read_u16_le(cam12.bus(), DEFAULT_ADDRESS, reg::Y_OUT_SIZE_LO),
        1_080
    );
    assert_eq!(cam12.bus().register(DEFAULT_ADDRESS, reg::HREVERSE), 0x01);
    assert_eq!(cam12.bus().register(DEFAULT_ADDRESS, reg::VREVERSE), 0x01);
}

#[test]
fn vmax_shutter_reghold_and_0p3db_gain_control() {
    let mut cam = Imx335::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1280x720Fps60, &mut delay)
        .unwrap();

    // 1000 us -> 135 lines exact -> SHUTTER = 2250 - 135 = 2115.
    assert_eq!(cam.set_exposure_us(1_000).unwrap(), 135);
    assert_eq!(cam.exposure_lines(), 135);
    assert_eq!(
        read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::SHUTTER_LO),
        2_115
    );

    // Lower/upper exposure clamps.
    assert_eq!(cam.set_exposure_lines(0).unwrap(), EXPOSURE_MIN);
    assert_eq!(
        cam.set_exposure_lines(u16::MAX).unwrap(),
        2_250 - EXPOSURE_MARGIN
    );
    assert_eq!(
        read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::SHUTTER_LO),
        u32::from(SHUTTER_MIN)
    );

    // Raise FPS to 120.0 (VMAX = 1125) -> exposure auto-clamps inside REGHOLD.
    assert_eq!(cam.set_frame_rate_hz_x10(1_200).unwrap(), 1_200);
    assert_eq!(cam.vmax(), 1_125);
    assert_eq!(cam.exposure_lines(), 1_125 - EXPOSURE_MARGIN);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REGHOLD), 0x00);

    // Atomic REGHOLD update of shutter + 72 dB gain.
    let (exp, gain) = cam.set_exposure_and_gain_grouped(500, 240).unwrap();
    assert_eq!((exp, gain), (500, GAIN_MAX_0P3DB));
    assert_eq!(
        read_u20_le(cam.bus(), DEFAULT_ADDRESS, reg::SHUTTER_LO),
        625
    );
    assert_eq!(read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::GAIN_LO), 240);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::REGHOLD), 0x00);

    // Gain clamping above 240 (72.0 dB).
    assert_eq!(cam.set_gain_0p3db(255).unwrap(), GAIN_MAX_0P3DB);
}

struct FailNthWrite {
    inner: MockI2c,
    fail_on_write: usize,
    writes: usize,
}

impl ErrorType for FailNthWrite {
    type Error = ErrorKind;
}

impl I2c for FailNthWrite {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        if operations
            .iter()
            .any(|op| matches!(op, Operation::Write(_)))
        {
            self.writes += 1;
            if self.writes == self.fail_on_write {
                return Err(ErrorKind::Busy);
            }
        }
        self.inner.transaction(address, operations)
    }
}

#[test]
fn flips_rollback_on_bus_error() {
    let wrapped = FailNthWrite {
        inner: mock_sensor(DEFAULT_ADDRESS),
        fail_on_write: usize::MAX,
        writes: 0,
    };
    let mut cam = Imx335::with_default_address(wrapped);
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
        .unwrap();

    // Fail single hflip write -> cached state remains false.
    cam.bus_mut().writes = 0;
    cam.bus_mut().fail_on_write = 1;
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());

    // Fail second write of set_flips -> HREVERSE is rolled back to 0.
    cam.bus_mut().writes = 0;
    cam.bus_mut().fail_on_write = 2;
    assert_eq!(cam.set_flips(true, true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    assert!(!cam.vflip());
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::HREVERSE),
        0x00
    );

    // Clean paired flip succeeds.
    cam.bus_mut().fail_on_write = usize::MAX;
    cam.set_flips(true, true).unwrap();
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::HREVERSE),
        0x01
    );
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::VREVERSE),
        0x01
    );
}

#[test]
fn test_patterns_and_custom_table_replay() {
    let mut cam = Imx335::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    let table = [
        RegVal::new(0x3A01, 0x03),
        RegVal::new(0x3050, 0x01),
        RegVal::new(0x319D, 0x01),
    ];
    cam.init_with_table(&table, Mode::Hd1920x1080Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x319D), 0x01);
    assert_eq!(cam.mode_info().width, 1_920);

    cam.set_test_pattern(TestPattern::VerticalColorBars)
        .unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::VerticalColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TPG_MODE), 11);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::TPG_COLORWIDTH),
        0x11
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TPG_ENABLE), 0x01);

    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TPG_ENABLE), 0x00);
}

fn drive_contract<C: CameraControl>(cam: &mut C) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on()?;
    let lines = cam.set_exposure_us(1_000)?;
    let gain = cam.set_gain_q8(512)?;
    let fps = cam.set_frame_rate_hz_x10(150)?;
    cam.set_hflip(true)?;
    cam.set_vflip(true)?;
    cam.stream_off()?;
    Ok((lines, gain, fps))
}

#[test]
fn camera_control_contract_works_polymorphically() {
    let mut cam = Imx335::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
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
    let mut cam = Imx335::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full2592x1944Fps30, &mut delay)
        .unwrap();
    cam.set_exposure_and_gain_grouped(500, 40).unwrap();
    cam.set_vmax(6_000).unwrap();
    cam.set_flips(true, false).unwrap();
    cam.set_test_pattern(TestPattern::HorizontalColorBars)
        .unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(1_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gain_grouped(300, 80)?;
        cam.set_frame_rate_hz_x10(200)?;
        cam.set_flips(false, true)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state IMX335 ops must allocate nothing");
}
