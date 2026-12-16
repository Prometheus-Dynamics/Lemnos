use lemnos_contract_camera_sensor::CameraControl;
use lemnos_core::Status;
use lemnos_driver_imx585::{
    ALT_ADDRESS, BitDepth, ConversionGain, DEFAULT_ADDRESS, GAIN_MAX_0P3DB, Imx585, LaneConfig,
    Mode, RegVal, SHR0_MIN, SensorConfig, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn imx585_bus(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::STANDBY, &[reg::STANDBY_BIT])
        .with_registers(addr, reg::ADBIT, &[0x00])
}

fn read_u16_le(bus: &MockI2c, addr: u8, lo_reg: u16) -> u16 {
    u16::from_le_bytes([bus.register(addr, lo_reg), bus.register(addr, lo_reg + 1)])
}

fn read_u20_le(bus: &MockI2c, addr: u8, lo_reg: u16) -> u32 {
    u32::from(bus.register(addr, lo_reg))
        | (u32::from(bus.register(addr, lo_reg + 1)) << 8)
        | (u32::from(bus.register(addr, lo_reg + 2) & 0x0F) << 16)
}

#[test]
fn validates_address_and_probes_default_and_alt_addresses() {
    assert_eq!(
        Imx585::new(MockI2c::new(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Imx585::new(MockI2c::new(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let bad_bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::STANDBY, &[0xFF]);
    let mut bad = Imx585::with_default_address(bad_bus);
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));

    let mut primary = Imx585::with_default_address(imx585_bus(DEFAULT_ADDRESS));
    assert_eq!(primary.address(), 0x1A);
    assert_eq!(primary.probe(), Ok(()));

    let mut secondary = Imx585::with_alt_address(imx585_bus(ALT_ADDRESS));
    assert_eq!(secondary.address(), 0x37);
    assert_eq!(secondary.probe(), Ok(()));
}

#[test]
fn configure_modes_shr0_hcg_grouped_updates_and_tpg() {
    let mut cam = Imx585::new(
        imx585_bus(ALT_ADDRESS),
        SensorConfig::new(ALT_ADDRESS)
            .with_link(LaneConfig::FourLane, BitDepth::Raw12)
            .with_conversion_gain(ConversionGain::AutoHcg {
                threshold_0p3db: 34,
            })
            .with_flips(true, true),
    )
    .unwrap();
    let mut delay = MockDelay::new();

    cam.configure_mode(Mode::Uhd3840x2160Fps60, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(cam.lanes(), LaneConfig::FourLane);
    assert_eq!(cam.bit_depth(), BitDepth::Raw12);
    assert_eq!(cam.vmax(), 2_250);
    assert!(!cam.is_streaming());
    assert!(!cam.is_hcg_active());
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::LANEMODE), 0x03);
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::ADBIT), 0x01);
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::MDBIT), 0x01);
    assert_eq!(read_u16_le(cam.bus(), ALT_ADDRESS, reg::BLKLEVEL_LO), 200);
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::HREVERSE), 1);
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::VREVERSE), 1);

    // Gain ceiling 240 + AutoHCG toggle.
    assert_eq!(cam.set_gain_0p3db(255).unwrap(), GAIN_MAX_0P3DB);
    assert!(cam.is_hcg_active());
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::FDG_SEL0), 1);
    assert_eq!(cam.set_gain_0p3db(20).unwrap(), 20);
    assert!(!cam.is_hcg_active());
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::FDG_SEL0), 0);

    // Explicit HCG override.
    assert!(cam.set_conversion_gain(ConversionGain::Hcg).unwrap());
    assert!(cam.is_hcg_active());

    // Grouped SHR0 + gain update and VMAX shrink re-clamp.
    cam.set_frame_rate_hz_x10(300).unwrap();
    assert_eq!(cam.vmax(), 4_500);
    let (exp, g) = cam.set_exposure_and_gain_grouped(3_000, 60).unwrap();
    assert_eq!((exp, g), (3_000, 60));
    assert_eq!(
        read_u20_le(cam.bus(), ALT_ADDRESS, reg::SHR0_LO),
        4_500 - 3_000
    );
    cam.set_vmax(2_250).unwrap();
    assert_eq!(cam.exposure_lines(), 2_250 - SHR0_MIN);
    assert_eq!(
        read_u20_le(cam.bus(), ALT_ADDRESS, reg::SHR0_LO),
        u32::from(SHR0_MIN)
    );

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::TPG_EN_DUOUT), 0x01);
    assert_eq!(cam.bus().register(ALT_ADDRESS, reg::TPG_PATSEL_DUOUT), 0x0A);

    let custom = [RegVal::new(0x3058, 0x58)];
    cam.init_with_table(&custom, Mode::Fhd1920x1080Fps60.info(), &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(ALT_ADDRESS, 0x3058), 0x58);
}

#[test]
fn polymorphic_camera_control_and_error_rollback() {
    let mut cam = Imx585::new(
        imx585_bus(DEFAULT_ADDRESS),
        SensorConfig::default().with_link(LaneConfig::TwoLane, BitDepth::Raw10),
    )
    .unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3840x2160Fps30, &mut delay)
        .unwrap();
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::LANEMODE), 0x01);

    {
        let ctrl: &mut dyn CameraControl = &mut cam;
        ctrl.stream_on().unwrap();
        assert_eq!(ctrl.set_frame_rate_hz_x10(150), Ok(150));
        assert_eq!(ctrl.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
        // 270 lines @ 2200 / 148.5 MHz = 4_000 us
        assert_eq!(ctrl.set_exposure_us(4_000), Ok(270));
        assert_eq!(ctrl.set_gain_q8(1_024), Ok(1_024));
        ctrl.set_hflip(true).unwrap();
        ctrl.set_vflip(false).unwrap();
        ctrl.stream_off().unwrap();
    }
    assert!(!cam.is_streaming());
    assert!(cam.is_hcg_active());

    cam.bus_mut().fail_next(ErrorKind::Busy);
    assert_eq!(cam.set_vflip(true), Err(Status::BUSY));
    assert!(!cam.vflip());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Imx585::with_default_address(imx585_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Uhd3840x2160Fps30, &mut delay)
        .unwrap();
    cam.set_exposure_and_gain_grouped(200, 40).unwrap();
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        CameraControl::stream_on(&mut cam)?;
        CameraControl::set_exposure_us(&mut cam, 4_000)?;
        CameraControl::set_gain_q8(&mut cam, 1_024)?;
        CameraControl::set_frame_rate_hz_x10(&mut cam, 150)?;
        cam.set_exposure_and_gain_grouped(250, 20)?;
        CameraControl::set_hflip(&mut cam, true)?;
        CameraControl::set_vflip(&mut cam, false)?;
        CameraControl::stream_off(&mut cam)
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}
