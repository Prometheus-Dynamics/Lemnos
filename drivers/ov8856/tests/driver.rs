use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_ov8856::{
    AGAIN_MAX, AGAIN_MIN, ALT_ADDRESS, CHIP_ID, CHIP_ID_24, DEFAULT_ADDRESS, DGAIN_MAX, DGAIN_MIN,
    EXPOSURE_MARGIN, EXPOSURE_MIN, MipiLanes, Mode, Ov8856, RegVal, SensorConfig, TestPattern, reg,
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
        .with_registers(addr, reg::CHIP_ID_HI, &[0x00, 0x88, 0x5A])
        .with_registers(addr, reg::CHIP_REV, &[0xB1])
}

#[test]
fn rejects_invalid_address_and_bad_chip_id() {
    assert_eq!(
        Ov8856::new(MockI2c::new(), SensorConfig::new(0x03)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov8856::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_MID, &[0x56, 0x90]);
    let mut cam = Ov8856::with_default_address(wrong);
    assert_eq!(cam.probe().unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn configures_4lane_and_2lane_modes_and_stream_control() {
    let mut cam4 = Ov8856::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    assert_eq!(cam4.probe().unwrap(), CHIP_ID);
    assert_eq!(cam4.read_chip_id_24().unwrap(), CHIP_ID_24);
    assert_eq!(cam4.read_chip_rev().unwrap(), 0xB1);

    cam4.configure_mode(Mode::Full3264x2448Fps30, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam4.lanes(), MipiLanes::Four);
    assert_eq!(
        cam4.bus().register(DEFAULT_ADDRESS, reg::MIPI_SC_CTRL),
        0x42
    );
    assert_eq!(cam4.bus().register(DEFAULT_ADDRESS, reg::ADC_SYNC), 0x10);
    assert_eq!(
        u16::from_be_bytes([
            cam4.bus()
                .register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI),
            cam4.bus()
                .register(DEFAULT_ADDRESS, reg::TIMING_X_OUTPUT_SIZE_HI + 1),
        ]),
        3_264
    );
    assert_eq!(
        u16::from_be_bytes([
            cam4.bus().register(DEFAULT_ADDRESS, reg::TIMING_VTS_HI),
            cam4.bus().register(DEFAULT_ADDRESS, reg::TIMING_VTS_HI + 1),
        ]),
        2_482
    );
    assert!(!cam4.is_streaming());

    cam4.stream_on().unwrap();
    assert!(cam4.is_streaming());
    assert_eq!(cam4.bus().register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);

    // Switch to 2-lane alternate address and 120->60 FPS 720p mode.
    let cfg2 = SensorConfig::new(ALT_ADDRESS)
        .with_lanes(MipiLanes::Two)
        .with_flips(true, true);
    let mut cam2 = Ov8856::new(mock_sensor(ALT_ADDRESS), cfg2).unwrap();
    cam2.configure_mode(Mode::Hd1280x720Fps120, &mut delay)
        .unwrap();
    assert_eq!(cam2.lanes(), MipiLanes::Two);
    assert_eq!(cam2.mode_info().default_fps_x10(), 600);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::MIPI_SC_CTRL), 0x22);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::ADC_SYNC), 0x08);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::FORMAT1), 0x47);
    assert_eq!(cam2.bus().register(ALT_ADDRESS, reg::FORMAT2), 0x07);
}

#[test]
fn exposure_vts_clamping_and_group_hold_atomic_update() {
    let mut cam = Ov8856::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1280x720Fps120, &mut delay)
        .unwrap();

    // Exact 1000 us -> 90 lines on 4-lane 1280x720 (HTS=1600, SCLK=144 MHz).
    assert_eq!(cam.set_exposure_us(1_000).unwrap(), 90);
    assert_eq!(cam.exposure_lines(), 90);
    // 90 << 4 = 0x05A0 -> [0x00, 0x05, 0xA0].
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_HI), 0x00);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_MID), 0x05);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::EXPOSURE_LO), 0xA0);

    // Lower and upper exposure clamping.
    assert_eq!(cam.set_exposure_lines(0).unwrap(), EXPOSURE_MIN);
    assert_eq!(
        cam.set_exposure_lines(u16::MAX).unwrap(),
        750 - EXPOSURE_MARGIN
    );

    // Extend VTS to 1500 (60.0 FPS), raise exposure, then shrink VTS back to 750 -> auto-clamp.
    let fps = cam.set_frame_rate_hz_x10(600).unwrap();
    assert_eq!(fps, 600);
    assert_eq!(cam.vts(), 1_500);
    assert_eq!(cam.set_exposure_lines(1_200).unwrap(), 1_200);
    assert_eq!(cam.set_vts(750).unwrap(), 750);
    assert_eq!(cam.exposure_lines(), 750 - EXPOSURE_MARGIN);

    // Atomic group-hold exposure + 1/128x analog + 1/1024x digital gain update.
    let (exp, ag, dg) = cam
        .set_exposure_and_gains_grouped(320, 0x0200, 0x0800)
        .unwrap();
    assert_eq!((exp, ag, dg), (320, 0x0200, 0x0800));
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::GROUP_ACCESS), 0xA0);
    assert_eq!(
        u16::from_be_bytes([
            cam.bus().register(DEFAULT_ADDRESS, reg::GAIN_HI),
            cam.bus().register(DEFAULT_ADDRESS, reg::GAIN_LO),
        ]),
        0x0200
    );
    assert_eq!(
        u16::from_be_bytes([
            cam.bus().register(DEFAULT_ADDRESS, reg::MWB_GREEN_GAIN_HI),
            cam.bus()
                .register(DEFAULT_ADDRESS, reg::MWB_GREEN_GAIN_HI + 1),
        ]),
        0x0800
    );

    // Analog and digital gain bounds.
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
    let mut cam = Ov8856::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Binned1632x1224Fps60, &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT1), 0x41);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT2), 0x01);

    // Inject bus error on single flip writes -> state stays unchanged.
    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_hflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true).unwrap_err(), Status::BUSY);
    assert!(!cam.vflip());

    // Fail the second register write of set_flips -> FORMAT1 is rolled back.
    let inner = cam.into_inner();
    let wrapped = FailNthWrite {
        inner,
        fail_on_write: 2,
        writes: 0,
    };
    let mut cam = Ov8856::with_default_address(wrapped);
    // Re-sync driver mode to Binned1632x1224Fps60 via direct configure before arming failure.
    cam.bus_mut().fail_on_write = usize::MAX;
    cam.configure_mode(Mode::Binned1632x1224Fps60, &mut delay)
        .unwrap();
    cam.bus_mut().writes = 0;
    cam.bus_mut().fail_on_write = 2;
    assert_eq!(cam.set_flips(true, true).unwrap_err(), Status::BUSY);
    assert!(!cam.hflip());
    assert!(!cam.vflip());
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT1),
        0x41
    );

    // Clean flip update preserves binning bit 0 and base bit 6.
    cam.bus_mut().fail_on_write = usize::MAX;
    cam.set_flips(true, true).unwrap();
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT1),
        0x47
    );
    assert_eq!(
        cam.bus().inner.register(DEFAULT_ADDRESS, reg::FORMAT2),
        0x07
    );
}

#[test]
fn test_patterns_and_custom_table_replay() {
    let mut cam = Ov8856::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    let table = [
        RegVal::new(0x0100, 0x00),
        RegVal::new(0x301E, 0x42),
        RegVal::new(0x366E, 0x10),
        RegVal::new(0x4837, 0x16),
    ];
    cam.init_with_table(&table, Mode::Binned1632x1224Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x4837), 0x16);
    assert_eq!(cam.mode_info().width, 1_632);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x80);

    cam.set_test_pattern(TestPattern::RollingColorBars).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x84);

    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);
}

fn drive_contract<C: CameraControl>(cam: &mut C) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on()?;
    let lines = cam.set_exposure_us(1_610)?;
    let gain = cam.set_gain_q8(512)?;
    let fps = cam.set_frame_rate_hz_x10(150)?;
    cam.set_hflip(true)?;
    cam.set_vflip(true)?;
    cam.stream_off()?;
    Ok((lines, gain, fps))
}

#[test]
fn camera_control_contract_works_polymorphically() {
    let mut cam = Ov8856::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full3264x2448Fps30, &mut delay)
        .unwrap();
    let (lines, gain, fps) = drive_contract(&mut cam).unwrap();
    assert_eq!(lines, 120);
    assert_eq!(gain, 0x0100);
    assert_eq!(fps, 150);
    assert!(cam.hflip());
    assert!(cam.vflip());
    assert!(!cam.is_streaming());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov8856::with_default_address(mock_sensor(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Full3264x2448Fps30, &mut delay)
        .unwrap();
    // Warm up every register key in MockI2c's map before measuring.
    cam.set_exposure_and_gains_grouped(400, 0x0100, 0x0600)
        .unwrap();
    cam.set_vts(3_000).unwrap();
    cam.set_flips(true, false).unwrap();
    cam.set_test_pattern(TestPattern::Squares).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        cam.stream_on()?;
        cam.set_exposure_us(1_610)?;
        cam.set_gain_q8(1_024)?;
        cam.set_exposure_and_gains_grouped(300, 0x0180, 0x0400)?;
        cam.set_frame_rate_hz_x10(200)?;
        cam.set_flips(false, true)?;
        cam.set_test_pattern(TestPattern::Disabled)?;
        cam.stream_off()
    });
    res.unwrap();
    assert_eq!(allocs, 0, "steady-state OV8856 ops must allocate nothing");
}
