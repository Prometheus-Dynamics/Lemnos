use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx462::{
    BitDepth, CHIP_ID_EXPECTED, ConversionGain, DEFAULT_ADDRESS, EXPOSURE_MARGIN, Imx462,
    LaneConfig, Mode, RegVal, SensorConfig, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn imx462_bus(addr: u8, chip_id_byte: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID, &[chip_id_byte])
        .with_registers(addr, reg::STANDBY, &[reg::STANDBY_BIT])
}

fn read_u16_le(bus: &MockI2c, addr: u8, lo_reg: u16) -> u16 {
    u16::from_le_bytes([bus.register(addr, lo_reg), bus.register(addr, lo_reg + 1)])
}

fn read_u18_le(bus: &MockI2c, addr: u8, lo_reg: u16) -> u32 {
    u32::from(bus.register(addr, lo_reg))
        | (u32::from(bus.register(addr, lo_reg + 1)) << 8)
        | (u32::from(bus.register(addr, lo_reg + 2) & 0x03) << 16)
}

#[test]
fn validates_address_and_probes_chip_id() {
    assert_eq!(
        Imx462::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx462::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad = Imx462::with_default_address(imx462_bus(DEFAULT_ADDRESS, 0x01));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut ok = Imx462::with_default_address(imx462_bus(DEFAULT_ADDRESS, CHIP_ID_EXPECTED));
    assert_eq!(ok.probe(), Ok(CHIP_ID_EXPECTED));
}

#[test]
fn configure_modes_hcg_shs1_grouped_updates_and_patterns() {
    let mut cam = Imx462::new(
        imx462_bus(DEFAULT_ADDRESS, 0x40 | CHIP_ID_EXPECTED),
        SensorConfig::default()
            .with_link(LaneConfig::FourLane, BitDepth::Raw12)
            .with_conversion_gain(ConversionGain::AutoHcg {
                threshold_0p3db: 34,
            })
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Hd1280x720Fps120, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.lanes(), LaneConfig::FourLane);
    assert_eq!(cam.bit_depth(), BitDepth::Raw12);
    assert_eq!(cam.mode_info().width, 1280);
    assert_eq!(cam.mode_info().height, 720);
    assert_eq!(cam.vmax(), 750);
    assert!(!cam.is_streaming());
    assert!(!cam.is_hcg_active());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PHY_LANE_NUM), 0x03);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::ADBIT), 0x01);
    assert_eq!(
        read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::CSI_DT_FMT_LO),
        0x0C0C
    );
    assert_eq!(
        read_u16_le(cam.bus(), DEFAULT_ADDRESS, reg::BLKLEVEL_LO),
        240
    );
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CTRL07),
        reg::CTRL07_WINMODE_720P | reg::CTRL07_HREVERSE | reg::CTRL07_VREVERSE
    );

    // Auto-HCG activates at >= 34 (10.2 dB) and deactivates below.
    assert_eq!(cam.set_gain_0p3db(40).unwrap(), 40);
    assert!(cam.is_hcg_active());
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::FRSEL),
        0x01 | reg::FRSEL_HCG
    );
    assert_eq!(cam.set_gain_0p3db(20).unwrap(), 20);
    assert!(!cam.is_hcg_active());
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FRSEL), 0x01);

    // Explicit HCG override.
    assert!(cam.set_conversion_gain(ConversionGain::Hcg).unwrap());
    assert!(cam.is_hcg_active());

    // Grouped SHS1 + gain update and VMAX shrink exposure re-clamp.
    cam.set_frame_rate_hz_x10(600).unwrap();
    assert_eq!(cam.vmax(), 1_500);
    let (exp, g) = cam.set_exposure_and_gain_grouped(1_200, 60).unwrap();
    assert_eq!((exp, g), (1_200, 60));
    assert_eq!(
        read_u18_le(cam.bus(), DEFAULT_ADDRESS, reg::SHS1_LO),
        1_500 - 1_200 - 1
    );
    cam.set_vmax(750).unwrap();
    assert_eq!(cam.exposure_lines(), 750 - EXPOSURE_MARGIN);
    assert_eq!(read_u18_le(cam.bus(), DEFAULT_ADDRESS, reg::SHS1_LO), 1);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PGCTRL), 0xA3);

    let custom = [RegVal::new(0x305C, 0x18)];
    cam.init_with_table(&custom, Mode::Fhd1920x1080Fps30.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, 0x305C), 0x18);
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Imx462::with_default_address(imx462_bus(DEFAULT_ADDRESS, CHIP_ID_EXPECTED));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps60, &mut delay)
        .unwrap();

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(300), Ok(300));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 270 lines @ 2200 / 148.5 MHz = 4_000 us
        assert_eq!(ctrl.set_exposure_us(4_000), Ok(270));
        assert_eq!(ctrl.set_gain_q8(1_024), Ok(1_024));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert!(cam.is_hcg_active()); // 1024 Q8 = 40 steps >= 34 AutoHCG threshold

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx462::with_default_address(imx462_bus(DEFAULT_ADDRESS, CHIP_ID_EXPECTED));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Fhd1920x1080Fps60, &mut delay)
        .unwrap();
    cam.set_exposure_and_gain_grouped(200, 40).unwrap();
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 4_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_024)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 300)?;
        cam.set_exposure_and_gain_grouped(250, 20)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}
