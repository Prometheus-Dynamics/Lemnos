use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov13850::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, DEFAULT_ADDRESS, DGAIN_MAX, DGAIN_MIN,
    EXPOSURE_MARGIN, EXPOSURE_MIN, MipiLanes, Mode, Ov13850, RegVal, SensorConfig, TestPattern,
    reg,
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
        .with_registers(addr, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes())
        .with_registers(addr, reg::CHIP_REV, &[0xB2])
}

#[test]
fn rejects_invalid_address_and_wrong_chip_id() {
    assert_eq!(
        Ov13850::new(MockI2c::new(), SensorConfig::new(0x03)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov13850::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x56, 0x90]);
    let mut cam = Ov13850::with_default_address(wrong);
    assert_eq!(cam.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_4lane_and_2lane_modes_and_stream_control() {
    let mut cam = Ov13850::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    assert_eq!(cam.probe().unwrap(), CHIP_ID);
    assert_eq!(cam.read_chip_rev().unwrap(), 0xB2);

    cam.configure_mode(Mode::Full4224x3136Fps15, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.lanes(), MipiLanes::Four);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_PHY_CTRL),
        0x72
    );
    assert_eq!(
        u16::from_be_bytes([
            cam.bus()
                .register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI),
            cam.bus()
                .register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI + 1),
        ]),
        4_224
    );
    assert!(!cam.is_streaming());

    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);

    // 2-lane alternate address 0x36 720p mode (60 FPS on 2-lane) with initial flips.
    let cfg = SensorConfig::new(ALT_ADDRESS)
        .with_lanes(MipiLanes::Two)
        .with_flips(true, true);
    let mut cam2 = Ov13850::new(mock_sensor(ALT_ADDRESS), cfg).unwrap();
    cam2.configure_mode(Mode::Hd1280x720Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam2.lanes(), MipiLanes::Two);
    assert_eq!(cam2.mode_info().default_fps_x10(), 600);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::MIPI_PHY_CTRL), 0x32);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::FORMAT1), 0x07);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::FORMAT2), 0x07);
}

#[test]
fn exposure_vts_clamping_and_group_hold_atomic_update() {
    let mut cam = Ov13850::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3840x2160Fps30, &mut delay)
        .unwrap();

    // 15_000 us -> 1000 lines EXACT -> 1000 << 4 = 0x3E80 -> [0x00, 0x3E, 0x80].
    assert_eq!(cam.set_exposure_us(15_000).unwrap(), 1_000);
    assert_eq!(cam.exposure_lines(), 1_000);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_HI), 0x00);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_MID), 0x3E);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_LO), 0x80);

    // Lower/upper clamps.
    assert_eq!(cam.set_exposure_lines(0).unwrap(), EXPOSURE_MIN);
    assert_eq!(
        cam.set_exposure_lines(u16::MAX).unwrap(),
        2_222 - EXPOSURE_MARGIN
    );

    // Drop to 15.0 FPS (VTS = 4444), raise exposure, then shrink VTS back -> atomic clamp.
    assert_eq!(cam.set_frame_rate_hz_x10(150).unwrap(), 150);
    assert_eq!(cam.vts(), 4_444);
    assert_eq!(cam.set_exposure_lines(3_500).unwrap(), 3_500);
    assert_eq!(cam.set_vts(2_222).unwrap(), 2_222);
    assert_eq!(cam.exposure_lines(), 2_222 - EXPOSURE_MARGIN);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_ACCESS), 0xA0);

    // Atomic GROUP_ACCESS update of exposure + 1/16x analog + 1/1024x MWB digital gain.
    let (exp, ag, dg) = cam.set_exposure_and_gains_grouped(600, 64, 0x0800).unwrap();
    assert_eq!((exp, ag, dg), (600, 64, 0x0800));
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_ACCESS), 0xA0);
    assert_eq!(
        u16::from_be_bytes([
            cam.bus().register(DEFAULT_ADDRESS, reg::GAIN_HI),
            cam.bus().register(DEFAULT_ADDRESS, reg::GAIN_LO),
        ]),
        64
    );
    assert_eq!(
        u16::from_be_bytes([
            cam.bus().register(DEFAULT_ADDRESS, reg::MWB_GREEN_GAIN_HI),
            cam.bus()
                .register(DEFAULT_ADDRESS, reg::MWB_GREEN_GAIN_HI + 1),
        ]),
        0x0800
    );

    // Bounds.
    assert_eq!(cam.set_analog_gain_reg(0).unwrap(), AGAIN_MIN);
    assert_eq!(cam.set_analog_gain_reg(u16::MAX).unwrap(), AGAIN_MAX);
    assert_eq!(cam.set_digital_gain_reg(0).unwrap(), DGAIN_MIN);
    assert_eq!(cam.set_digital_gain_reg(u16::MAX).unwrap(), DGAIN_MAX);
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
    let mut cam = Ov13850::with_default_address(wrapped);
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1920x1080Fps60, &mut delay)
        .unwrap();
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT1),
        0x01
    );

    cam.bus_mut().writes = 0;
    cam.bus_mut().fail_on_write = 1;
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());

    // Fail second write of set_flips -> FORMAT1 rolls back to 0x01.
    cam.bus_mut().writes = 0;
    cam.bus_mut().fail_on_write = 2;
    assert_eq!(cam.set_flips(true, true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    assert!(!cam.vflip());
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT1),
        0x01
    );

    cam.bus_mut().fail_on_write = usize::MAX;
    cam.set_flips(true, true).unwrap();
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT1),
        0x07
    );
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT2),
        0x07
    );
}

#[test]
fn test_patterns_and_custom_table_replay() {
    let mut cam = Ov13850::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    let table = [
        RegVal::new(0x0100, 0x00),
        RegVal::new(0x3018, 0x72),
        RegVal::new(0x4837, 0x10),
    ];
    cam.init_with_table(&table, Mode::Hd1920x1080Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x4837), 0x10);
    assert_eq!(cam.mode_info().width, 1_920);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x80);

    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);
}

fn drive_contract<C: CameraControl>(cam: &mut C) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on()?;
    let lines = cam.set_exposure_us(10_000)?;
    let gain = cam.set_gain_q8(512)?;
    let fps = cam.set_frame_rate_hz_x10(100)?;
    cam.set_hflip(true)?;
    cam.set_vflip(true)?;
    cam.stream_off()?;
    Ok((lines, gain, fps))
}

#[test]
fn camera_control_contract_works_polymorphically() {
    let mut cam = Ov13850::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full4224x3136Fps15, &mut delay)
        .unwrap();
    let (lines, gain, fps) = drive_contract(&mut cam).unwrap();
    assert_eq!(lines, 500);
    assert_eq!(gain, 32);
    assert_eq!(fps, 100);
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert!(!cam.is_streaming());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov13850::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full4224x3136Fps15, &mut delay)
        .unwrap();
    cam.set_exposure_and_gains_grouped(400, 32, 0x0600).unwrap();
    cam.set_vts(4_000).unwrap();
    cam.set_flips(true, false).unwrap();
    cam.set_test_pattern(TestPattern::Squares).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(10_000)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gains_grouped(300, 48, 0x0400)?;
        cam.set_frame_rate_hz_x10(120)?;
        cam.set_flips(false, true)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state OV13850 ops must allocate nothing");
}
