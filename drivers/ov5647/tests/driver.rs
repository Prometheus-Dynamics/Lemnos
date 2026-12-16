use lemnos_driver_ov5647::{
    CHIP_ID, DEFAULT_ADDRESS, EXPOSURE_MIN, GAIN_MAX, Mode, Ov5647, RawFormat, SensorConfig,
    Status, TestPattern, VTS_MAX, gain_q8_to_reg, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_sensor(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_H, &CHIP_ID.to_be_bytes())
}

#[test]
fn rejects_invalid_sensor_configs() {
    let bus = MockI2c::new();
    assert_eq!(
        Ov5647::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov5647::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov5647::new(
            bus.clone(),
            SensorConfig::new(DEFAULT_ADDRESS).with_virtual_channel(4)
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(
        Ov5647::new(
            bus,
            SensorConfig::new(DEFAULT_ADDRESS).with_virtual_channel(3)
        )
        .is_ok()
    );
}

#[test]
fn probe_and_configure_refuse_wrong_chip_id_without_writing() {
    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_H, &[0x12, 0x34]);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Vga640x480Raw10, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SW_RESET), 0);
    assert_eq!(cam.mode(), None);
}

#[test]
fn configures_vga_and_binned_modes_in_raw8_and_raw10() {
    for (mode, expected_w, expected_h, expected_pll, expected_vts) in [
        (Mode::Vga640x480Raw10, 640u16, 480u16, 0x1Au8, 0x01F8u16),
        (Mode::Vga640x480Raw8, 640, 480, 0x18, 0x01F8),
        (Mode::Binned1296x972Raw10, 1296, 972, 0x1A, 0x059B),
        (Mode::Binned1296x972Raw8, 1296, 972, 0x18, 0x059B),
    ] {
        let bus = mock_sensor(DEFAULT_ADDRESS);
        let cfg = SensorConfig::default().with_virtual_channel(2);
        let mut cam = Ov5647::new(bus.clone(), cfg).unwrap();
        let mut delay = MockDelay::new();

        cam.configure_mode(mode, &mut delay).unwrap();
        assert_eq!(cam.mode(), Some(mode));
        assert_eq!(delay.total_ns, 5 * 1_000_000);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), expected_pll);
        assert_eq!(bus.value(DEFAULT_ADDRESS, 0x3808, 2), u32::from(expected_w));
        assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380A, 2), u32::from(expected_h));
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2),
            u32::from(expected_vts)
        );
        // Virtual channel 2 -> bits [7:6] = 0b10 -> 0x80.
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MIPI_CTRL14) & 0xC0, 0x80);
        // Leaves MIPI lanes in LP-11 stream-off until caller calls stream_on().
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MIPI_CTRL00), 0x25);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FRAME_OFF_NUMBER), 0x0F);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAD_OUT), 0x01);
    }

    assert_eq!(Mode::Vga640x480Raw8.info().format, RawFormat::Raw8);
    assert_eq!(Mode::Binned1296x972Raw10.info().fps, 30);
}

#[test]
fn controls_stream_exposure_gain_flips_and_test_pattern() {
    let bus = mock_sensor(DEFAULT_ADDRESS);
    let cfg = SensorConfig::default().with_non_continuous_clock(true);
    let mut cam = Ov5647::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Raw8, &mut delay)
        .unwrap();

    // Exposure: 0x1234 lines -> HI=0x01, MID=0x23, LO=0x40; below EXPOSURE_MIN is refused.
    assert_eq!(
        cam.set_exposure(EXPOSURE_MIN - 1),
        Err(Status::INVALID_ARGUMENT)
    );
    cam.set_exposure(0x1234).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::EXP_HI), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::EXP_MID), 0x23);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::EXP_LO), 0x40);

    // Gain: 10-bit max 0x03FF; above GAIN_MAX is refused.
    assert_eq!(cam.set_gain(GAIN_MAX + 1), Err(Status::INVALID_ARGUMENT));
    cam.set_gain(0x02A5).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::GAIN_HI), 0x02);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::GAIN_LO), 0xA5);

    // VTS bounds.
    assert_eq!(cam.set_vts(0), Err(Status::INVALID_ARGUMENT));
    assert_eq!(cam.set_vts(VTS_MAX + 1), Err(Status::INVALID_ARGUMENT));

    // Manual AEC/AGC.
    cam.set_manual_controls(true, false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::AEC_AGC) & 0x03, 0x01);

    // H/V flips preserve binning bit 0 (0x3820 started at 0x41, 0x3821 at 0x07).
    cam.set_vflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_TC_REG20), 0x47);
    cam.set_vflip(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_TC_REG20), 0x41);
    cam.set_hflip(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_TC_REG21), 0x01);
    cam.set_hflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TIMING_TC_REG21), 0x07);

    // Test pattern.
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ISP_CTRL3D), 0x80);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ISP_CTRL3D), 0x00);

    // Stream on (non-continuous clock -> 0x34) and stream off (-> 0x25).
    cam.stream_on().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SW_STANDBY), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MIPI_CTRL00), 0x34);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FRAME_OFF_NUMBER), 0x00);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAD_OUT), 0x00);

    cam.stream_off().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MIPI_CTRL00), 0x25);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FRAME_OFF_NUMBER), 0x0F);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAD_OUT), 0x01);

    // Bus error propagation and recovery.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(cam.set_gain(32), Err(Status::IO));
    assert!(cam.set_gain(32).is_ok());
}

#[test]
fn steady_state_control_updates_allocate_nothing() {
    let bus = mock_sensor(DEFAULT_ADDRESS);
    bus.set_logging(false);
    let mut cam = Ov5647::new(bus, SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Raw10, &mut delay)
        .unwrap();

    // Warm up the mock's register BTreeMap before counting steady-state allocations.
    cam.set_exposure(100).unwrap();
    cam.set_gain(16).unwrap();
    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();

    let ((), count) = allocations(|| {
        for i in 0..100u16 {
            cam.set_exposure(100 + i).unwrap();
            cam.set_exposure_us(5_000 + u32::from(i) * 10).unwrap();
            cam.set_gain(16 + i).unwrap();
            cam.set_gain_q8(256 + i).unwrap();
            cam.set_test_pattern(TestPattern::ColorBars).unwrap();
            cam.stream_on().unwrap();
            cam.stream_off().unwrap();
        }
    });
    assert_eq!(count, 0, "steady-state OV5647 control writes allocated");
}

#[test]
fn programs_1080p30_raw8_and_raw10_modes_and_integer_ae_helpers() {
    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    // set_exposure_us requires an active mode first.
    assert_eq!(cam.set_exposure_us(10_000), Err(Status::INVALID_ARGUMENT));
    assert_eq!(cam.frame_rate_hz_x10(), None);

    cam.configure_mode(Mode::Hd1080pRaw8, &mut delay).unwrap();
    let info = Mode::Hd1080pRaw8.info();
    assert_eq!((info.width, info.height, info.fps), (1920, 1080, 30));
    assert_eq!(info.format, RawFormat::Raw8);
    assert_eq!(
        (info.hts, info.vts, info.pixel_rate_hz),
        (2416, 0x0450, 81_666_700)
    );
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x3808, 2), 1920);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380A, 2), 1080);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380C, 2), 2416);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2), 0x0450);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), 0x18);
    assert_eq!(cam.frame_rate_hz_x10(), Some(306)); // 30.6 fps

    // Pure-integer exposure math round-trips within 1 line (~29.6 us at 1080p30).
    let lines_10ms = info.exposure_us_to_lines(10_000);
    assert_eq!(lines_10ms, 338);
    let us_back = info.lines_to_exposure_us(lines_10ms);
    assert!((9_970..=10_030).contains(&us_back));
    assert_eq!(info.exposure_us_to_lines(0), EXPOSURE_MIN);
    assert_eq!(info.frame_rate_hz_x10(0), 0);

    // set_exposure_us clamps to VTS - 4 and writes exposure registers.
    assert_eq!(cam.set_exposure_us(10_000).unwrap(), 338);
    assert_eq!(cam.set_exposure_us(100_000).unwrap(), 0x0450 - 4);
    assert_eq!(info.min_vts(), 1084);
    assert_eq!(info.max_fps_x10(), 312);
    assert_eq!(info.vts_for_fps_x10(0), None);
    assert_eq!(cam.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));
    assert_eq!(cam.set_frame_rate_hz_x10(150).unwrap(), 150);
    assert_eq!(cam.vts(), 2253);
    assert_eq!(cam.frame_rate_hz_x10(), Some(150));
    // Requesting above max clamps cleanly to min_vts / max_fps_x10.
    assert_eq!(cam.set_frame_rate_hz_x10(1200).unwrap(), info.max_fps_x10());
    assert_eq!(cam.vts(), info.min_vts());

    // Q8.8 fixed-point gain conversion (256 = 1.0x -> reg 16; 384 = 1.5x -> reg 24).
    assert_eq!(gain_q8_to_reg(256), 16);
    assert_eq!(gain_q8_to_reg(384), 24);
    assert_eq!(gain_q8_to_reg(512), 32);
    assert_eq!(gain_q8_to_reg(u16::MAX), GAIN_MAX);
    assert_eq!(cam.set_gain_q8(384).unwrap(), 24);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::GAIN_HI, 2), 24);

    // Raw10 selects PLL_CTRL0 = 0x1A.
    cam.configure_mode(Mode::Hd1080pRaw10, &mut delay).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), 0x1A);

    // Full 5 MP 2592x1944 15 fps (RAW8 & RAW10).
    cam.configure_mode(Mode::Full2592x1944Raw8, &mut delay)
        .unwrap();
    let full = Mode::Full2592x1944Raw8.info();
    assert_eq!((full.width, full.height, full.fps), (2592, 1944, 15));
    assert_eq!(
        (full.hts, full.vts, full.pixel_rate_hz),
        (2844, 0x07B0, 87_500_000)
    );
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x3808, 2), 2592);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380A, 2), 1944);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380C, 2), 2844);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2), 0x07B0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), 0x18);
    assert_eq!(cam.frame_rate_hz_x10(), Some(156));

    cam.configure_mode(Mode::Full2592x1944Raw10, &mut delay)
        .unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), 0x1A);
}

#[test]
fn generic_camera_control_trait_drives_ov5647_without_alloc() {
    use lemnos_driver_ov5647::CameraControl;

    fn run_generic_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        let fps = cam.set_frame_rate_hz_x10(300).unwrap();
        assert_eq!(fps, 300);
        let exp = cam.set_exposure_us(10_000).unwrap();
        assert!(exp > 0);
        let gain = cam.set_gain_q8(512).unwrap();
        assert_eq!(gain, 32);
        cam.set_hflip(true).unwrap();
        cam.set_vflip(true).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Vga640x480Raw8, &mut delay)
        .unwrap();
    run_generic_ae(&mut cam);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| run_generic_ae(&mut cam));
    assert_eq!(allocs, 0);
}

#[test]
fn configures_1280x960_30fps_and_1280x720_60fps_with_pll_and_readback() {
    use lemnos_driver_ov5647::gain_reg_to_q8;

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    // 1280x960 @ 30 fps (RAW10 & RAW8).
    cam.configure_mode(Mode::Binned1280x960Raw10, &mut delay)
        .unwrap();
    let info960 = Mode::Binned1280x960Raw10.info();
    assert_eq!(
        (info960.width, info960.height, info960.fps),
        (1280, 960, 30)
    );
    assert_eq!(cam.frame_rate_hz_x10(), Some(300));
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x3808, 2), 1280);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380A, 2), 960);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380C, 2), 1896);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2), 0x059B);

    let pll960 = Mode::Binned1280x960Raw10.pll_config();
    assert_eq!(pll960.input_clk_hz, 25_000_000);
    assert_eq!(pll960.pll_ctrl0, 0x1A);
    assert_eq!(pll960.pll_ctrl1, 0x21);
    assert_eq!(pll960.pll_ctrl2, 0x62);
    assert_eq!(pll960.pll_ctrl3, 0x11);
    assert_eq!(pll960.sysclk_div, 0xF5);
    assert_eq!(pll960.mipi_lanes, 2);

    // 1280x720 @ 60 fps (RAW8).
    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    let info720 = Mode::Hd720pRaw8.info();
    assert_eq!(
        (info720.width, info720.height, info720.fps),
        (1280, 720, 60)
    );
    assert_eq!(info720.format, RawFormat::Raw8);
    assert_eq!(cam.frame_rate_hz_x10(), Some(600));
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x3808, 2), 1280);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380A, 2), 720);
    assert_eq!(bus.value(DEFAULT_ADDRESS, 0x380C, 2), 1800);
    assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2), 0x02F4);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), 0x18);
    assert_eq!(Mode::Hd720pRaw8.pll_config().pll_ctrl0, 0x18);
    assert_eq!(Mode::Vga640x480Raw10.pll_config().pll_ctrl2, 0x46);
    assert_eq!(Mode::Full2592x1944Raw10.pll_config().pll_ctrl2, 0x69);

    // Live register readbacks match programmed values.
    cam.set_manual_controls(true, false).unwrap();
    assert_eq!(cam.read_manual_controls().unwrap(), (true, false));
    cam.set_manual_controls(true, true).unwrap();
    assert_eq!(cam.read_manual_controls().unwrap(), (true, true));

    let lines = cam.set_exposure_us(10_000).unwrap();
    assert_eq!(cam.read_exposure_lines().unwrap(), lines);
    let us = cam.read_exposure_us().unwrap();
    assert!((9_970..=10_030).contains(&us));

    let g_reg = cam.set_gain_q8(512).unwrap();
    assert_eq!(g_reg, 32);
    assert_eq!(cam.read_gain().unwrap(), 32);
    assert_eq!(cam.read_gain_q8().unwrap(), 512);
    assert_eq!(gain_reg_to_q8(16), 256);

    cam.set_hflip(true).unwrap();
    cam.set_vflip(false).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, false));
    cam.set_vflip(true).unwrap();
    assert_eq!(cam.read_flips().unwrap(), (true, true));
}

#[test]
fn high_fps_audit_720p_960p_and_vga_vts_vblank_margins() {
    use lemnos_driver_ov5647::VBLANK_MIN;

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(cam.vblank(), None);

    // 1) 1280x720 RAW8 (pclk = 81.6667 MHz, HTS = 1800, min_vts = 724 -> max 62.7 Hz).
    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    let hd = Mode::Hd720pRaw8.info();
    assert_eq!(
        (hd.pixel_rate_hz, hd.hts, hd.min_vts()),
        (81_666_700, 1800, 724)
    );
    assert_eq!(hd.max_fps_x10(), 627);
    assert_eq!(cam.vts(), 756);
    assert_eq!(cam.vblank(), Some(36));
    assert_eq!(cam.frame_rate_hz_x10(), Some(600));
    // Verify 2x2-binned Y window has full ISP crop headroom (244..=1699 -> 1456 raw -> 728 binned >= 4 + 720).
    let y_start = bus.value(DEFAULT_ADDRESS, 0x3802, 2);
    let y_end = bus.value(DEFAULT_ADDRESS, 0x3806, 2);
    let isp_y_off = u32::from(bus.register(DEFAULT_ADDRESS, 0x3813));
    assert_eq!((y_start, y_end, isp_y_off), (244, 1699, 4));
    assert_eq!(y_start & 1, 0);
    assert_eq!(y_end & 1, 1);
    let raw_rows = y_end - y_start + 1;
    assert_eq!(raw_rows, 1456);
    assert!(raw_rows / 2 >= isp_y_off + u32::from(hd.height));

    for (target_fps_x10, expected_vts, expected_vblank, expected_fps_x10) in [
        (450u32, 1008u16, 288u16, 450u32), // 45.0 Hz
        (500, 907, 187, 500),              // 50.0 Hz
        (600, 756, 36, 600),               // 60.0 Hz
        (700, 724, VBLANK_MIN, 627),       // Clamped cleanly to VBLANK_MIN = 4 (62.7 Hz)
    ] {
        assert_eq!(
            cam.set_frame_rate_hz_x10(target_fps_x10).unwrap(),
            expected_fps_x10
        );
        assert_eq!(cam.vts(), expected_vts);
        assert_eq!(cam.vblank(), Some(expected_vblank));
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2),
            u32::from(expected_vts)
        );
    }

    // 2) 1280x960 RAW8 (pclk = 81.6667 MHz, HTS = 1896, min_vts = 964 -> max 44.7 Hz).
    cam.configure_mode(Mode::Binned1280x960Raw8, &mut delay)
        .unwrap();
    let xga = Mode::Binned1280x960Raw8.info();
    assert_eq!(
        (xga.pixel_rate_hz, xga.hts, xga.min_vts()),
        (81_666_700, 1896, 964)
    );
    assert_eq!(xga.max_fps_x10(), 447);
    assert_eq!(cam.vts(), 1435);
    assert_eq!(cam.vblank(), Some(475));
    assert_eq!(cam.frame_rate_hz_x10(), Some(300));

    for (target_fps_x10, expected_vts, expected_vblank, expected_fps_x10) in [
        (300u32, 1436u16, 476u16, 300u32), // 30.0 Hz
        (360, 1196, 236, 360),             // 36.0 Hz
        (365, 1180, 220, 365),             // 36.5 Hz
        (400, 1077, 117, 400),             // 40.0 Hz
        (600, 964, VBLANK_MIN, 447),       // Clamped cleanly to VBLANK_MIN = 4 (44.7 Hz)
    ] {
        assert_eq!(
            cam.set_frame_rate_hz_x10(target_fps_x10).unwrap(),
            expected_fps_x10
        );
        assert_eq!(cam.vts(), expected_vts);
        assert_eq!(cam.vblank(), Some(expected_vblank));
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2),
            u32::from(expected_vts)
        );
    }

    // 3) 640x480 RAW8 (pclk = 55.0 MHz, HTS = 1852, min_vts = 484 -> max 61.4 Hz).
    cam.configure_mode(Mode::Vga640x480Raw8, &mut delay)
        .unwrap();
    let vga = Mode::Vga640x480Raw8.info();
    assert_eq!(
        (vga.pixel_rate_hz, vga.hts, vga.min_vts()),
        (55_000_000, 1852, 484)
    );
    assert_eq!(vga.max_fps_x10(), 614);
    assert_eq!(cam.vts(), 504);
    assert_eq!(cam.vblank(), Some(24));
    assert_eq!(cam.frame_rate_hz_x10(), Some(589));
    assert_eq!(cam.set_frame_rate_hz_x10(600).unwrap(), 600);
    assert_eq!(cam.vts(), 495);
    assert_eq!(cam.vblank(), Some(15));
    assert_eq!(cam.set_frame_rate_hz_x10(900).unwrap(), 614);
    assert_eq!(cam.vts(), 484);
    assert_eq!(cam.vblank(), Some(VBLANK_MIN));
}

#[test]
fn hd720p_vts_presets_and_budget_capped_exposure_protect_fps() {
    use lemnos_driver_ov5647::{
        EXPOSURE_MIN, VBLANK_MIN, VTS_720P_40HZ, VTS_720P_45HZ, VTS_720P_50HZ, VTS_720P_60HZ,
    };

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(
        cam.set_budget_capped_exposure_us(10_000, 1_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(cam.frame_period_us(), None);
    assert_eq!(cam.max_exposure_us(1_000), None);

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    let hd = Mode::Hd720pRaw8.info();
    assert_eq!(VTS_720P_40HZ, 1_134);
    assert_eq!(VTS_720P_45HZ, 1_008);
    assert_eq!(VTS_720P_50HZ, 907);
    assert_eq!(VTS_720P_60HZ, 756);

    for (vts_preset, expected_fps_x10, guard_us) in [
        (VTS_720P_40HZ, 400u32, 1_500u32),
        (VTS_720P_45HZ, 450, 1_000),
        (VTS_720P_50HZ, 500, 1_000),
        (VTS_720P_60HZ, 600, 500),
    ] {
        cam.set_vts(vts_preset).unwrap();
        assert_eq!(cam.frame_rate_hz_x10(), Some(expected_fps_x10));
        let frame_us = cam.frame_period_us().unwrap();
        let max_exp_us = cam.max_exposure_us(guard_us).unwrap();
        assert!(max_exp_us <= frame_us - guard_us);

        // Requesting an enormous AE exposure must clamp strictly inside budget and never touch VTS.
        let capped_lines = cam
            .set_budget_capped_exposure_us(100_000, guard_us)
            .unwrap();
        assert_eq!(cam.vts(), vts_preset);
        assert!(capped_lines >= EXPOSURE_MIN);
        assert!(capped_lines <= vts_preset - VBLANK_MIN);
        assert!(hd.lines_to_exposure_us(capped_lines) <= frame_us - guard_us);
        assert_eq!(cam.read_exposure_lines().unwrap(), capped_lines);

        // Requesting a short exposure below budget programs the requested exposure cleanly.
        let short_lines = cam.set_budget_capped_exposure_us(4_000, guard_us).unwrap();
        assert_eq!(short_lines, hd.exposure_us_to_lines(4_000));
        assert!(short_lines < capped_lines);

        // Excessive guard larger than frame period safely floors at EXPOSURE_MIN.
        let min_lines = cam
            .set_budget_capped_exposure_us(10_000, frame_us + 5_000)
            .unwrap();
        assert_eq!(min_lines, EXPOSURE_MIN);
    }

    // Zero-allocation steady-state proof.
    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        cam.set_vts(VTS_720P_45HZ).unwrap();
        cam.set_budget_capped_exposure_us(50_000, 1_000).unwrap();
        cam.set_budget_capped_exposure_us(5_000, 1_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov5647::{BudgetCappedExposure, CameraControl, VBLANK_MIN, VTS_720P_50HZ};

    fn clamp_ae<C: CameraControl + BudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let lines = cam
            .set_budget_capped_exposure_us(desired_us, guard_us)
            .unwrap();
        (frame_us, max_us, lines)
    }

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(BudgetCappedExposure::frame_period_us(&cam), None);
    assert_eq!(BudgetCappedExposure::max_exposure_us(&cam, 1_000), None);
    assert_eq!(
        BudgetCappedExposure::set_budget_capped_exposure_us(&mut cam, 10_000, 1_000),
        Err(Status::INVALID_ARGUMENT)
    );

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    cam.set_vts(VTS_720P_50HZ).unwrap();
    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 100_000, 1_000);
    assert!(max_us <= frame_us - 1_000);
    assert!(lines <= u32::from(VTS_720P_50HZ - VBLANK_MIN));
    assert_eq!(cam.vts(), VTS_720P_50HZ);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 100_000, 1_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov5647::{FrameRateVtsControl, VTS_720P_50HZ, VTS_720P_60HZ, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(cam.vts_limits(), (0, 0));
    assert_eq!(cam.current_vts(), 0);
    assert_eq!(FrameRateVtsControl::frame_period_us(&cam), 0);
    assert_eq!(
        FrameRateVtsControl::set_vts(&mut cam, 900),
        Err(Status::INVALID_ARGUMENT)
    );

    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Hd720pRaw8.info().min_vts());
    assert_eq!(max_vts, VTS_MAX);

    let (vts_50, period_50) = dial_period(&mut cam, 20_000).unwrap();
    assert_eq!(vts_50, VTS_720P_50HZ);
    assert!((19_950..=20_050).contains(&period_50));
    assert_eq!(cam.current_vts(), VTS_720P_50HZ);

    let (vts_60, period_60) = dial_period(&mut cam, 16_667).unwrap();
    assert_eq!(vts_60, VTS_720P_60HZ);
    assert!((16_600..=16_750).contains(&period_60));

    // Too-short target period clamps safely to min_vts.
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);
    assert_eq!(FrameRateVtsControl::set_vts(&mut cam, 1), Ok(min_vts));

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 20_000).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_driver_ov5647::{VBLANK_MIN, VTS_720P_50HZ, VTS_720P_60HZ};
    use lemnos_hal::mock::MockOp;

    fn written_regs(bus: &MockI2c) -> Vec<u16> {
        let mut regs = Vec::new();
        for xfer in bus.transfers() {
            for op in xfer.ops {
                if let MockOp::Write(bytes) = op
                    && bytes.len() >= 3
                {
                    let base = u16::from_be_bytes([bytes[0], bytes[1]]);
                    for off in 0..(bytes.len() - 2) {
                        regs.push(base.wrapping_add(off as u16));
                    }
                }
            }
        }
        regs
    }

    let is_exp = |r: u16| matches!(r, reg::EXP_HI | reg::EXP_MID | reg::EXP_LO);
    let is_vts = |r: u16| matches!(r, reg::VTS_HI | reg::VTS_LO);

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(1_000);

    // Unconfigured sensor is refused cleanly.
    assert_eq!(
        coord.transition_vts(&mut cam, VTS_720P_60HZ, 10_000),
        Err(Status::INVALID_ARGUMENT)
    );

    // 720p RAW8: min_vts = 724. Start at VTS = 907 (50 Hz) with full exposure.
    cam.configure_mode(Mode::Hd720pRaw8, &mut delay).unwrap();
    cam.set_vts(VTS_720P_50HZ).unwrap();
    cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();

    // Multi-step shrink: 907 -> 756 -> 724. Exposure must be written strictly BEFORE VTS.
    for target_vts in [VTS_720P_60HZ, 724u16] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 100_000).unwrap();
        assert_eq!(tr.order, TransitionOrder::ExposureThenVts);
        assert_eq!(tr.applied_vts, target_vts);
        assert!(tr.exposure_native <= u32::from(target_vts - VBLANK_MIN));

        let regs = written_regs(&bus);
        let last_exp = regs
            .iter()
            .rposition(|&r| is_exp(r))
            .expect("shrink must write exposure");
        let first_vts = regs
            .iter()
            .position(|&r| is_vts(r))
            .expect("shrink must write VTS");
        assert!(
            last_exp < first_vts,
            "shrink to VTS {target_vts} wrote VTS before exposure: {regs:#x?}"
        );
    }

    // Unchanged VTS writes exposure only (zero VTS register writes).
    bus.clear_log();
    let same = coord.transition_vts(&mut cam, 724, 5_000).unwrap();
    assert_eq!(same.order, TransitionOrder::ExposureOnly);
    assert_eq!(same.applied_vts, 724);
    let same_regs = written_regs(&bus);
    assert!(same_regs.iter().any(|&r| is_exp(r)));
    assert!(!same_regs.iter().any(|&r| is_vts(r)));

    // Lengthen 724 -> 756 -> 907. VTS must be written strictly BEFORE exposure.
    for target_vts in [VTS_720P_60HZ, VTS_720P_50HZ] {
        bus.clear_log();
        let tr = coord.transition_vts(&mut cam, target_vts, 100_000).unwrap();
        assert_eq!(tr.order, TransitionOrder::VtsThenExposure);
        assert_eq!(tr.applied_vts, target_vts);

        let regs = written_regs(&bus);
        let last_vts = regs
            .iter()
            .rposition(|&r| is_vts(r))
            .expect("lengthen must write VTS");
        let first_exp = regs
            .iter()
            .position(|&r| is_exp(r))
            .expect("lengthen must write exposure");
        assert!(
            last_vts < first_exp,
            "lengthen to VTS {target_vts} wrote exposure before VTS: {regs:#x?}"
        );
    }

    // Target period helper transitions back to 60 Hz (16_667 us -> VTS 756).
    let by_period = coord
        .transition_target_period_us(&mut cam, 16_667, 100_000)
        .unwrap();
    assert_eq!(by_period.order, TransitionOrder::ExposureThenVts);
    assert_eq!(by_period.applied_vts, VTS_720P_60HZ);

    // Zero heap allocations in steady-state coordinated transitions.
    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = coord
            .transition_vts(&mut cam, VTS_720P_50HZ, 50_000)
            .unwrap();
        let _ = coord
            .transition_vts(&mut cam, VTS_720P_60HZ, 50_000)
            .unwrap();
        let _ = coord
            .transition_vts(&mut cam, VTS_720P_60HZ, 5_000)
            .unwrap();
        let _ = coord
            .transition_target_period_us(&mut cam, 20_000, 50_000)
            .unwrap();
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sensor_timing_info_tracks_live_vts_and_allocates_nothing() {
    use lemnos_driver_ov5647::{
        MipiTimingError, MipiTimingValidator, SensorClockProfile, SensorTimingInfo, VTS_720P_50HZ,
        VTS_720P_60HZ,
    };

    let bus = mock_sensor(DEFAULT_ADDRESS);
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let rx_ok = MipiTimingValidator::new(500, 750, 2);
    let rx_strict_vblank = MipiTimingValidator::new(500, 1_000, 2);
    let rx_slow = MipiTimingValidator::new(400, 500, 2);

    // Unconfigured sensor fails closed with ZeroXclk.
    assert_eq!(cam.clock_profile(), SensorClockProfile::ZERO);
    assert_eq!(cam.timing_metrics(), Err(MipiTimingError::ZeroXclk));
    assert_eq!(cam.validate_timing(&rx_ok), Err(MipiTimingError::ZeroXclk));

    // 720p RAW10 @ 60 fps (VTS = 756).
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let m60 = cam.validate_timing(&rx_ok).unwrap();
    assert_eq!(m60.pixel_clock_hz, 81_666_667);
    assert_eq!(m60.line_time_ns, 22_041);
    assert_eq!(m60.frame_period_us, 16_663);
    assert_eq!(m60.fps_x10, 600);
    assert_eq!(m60.vblank_lines, 36);
    assert_eq!(m60.vblank_us, 793);
    assert_eq!(m60.mipi_lane_mbps, 409);
    assert_eq!(
        cam.validate_timing(&rx_strict_vblank),
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 793,
            required_vblank_us: 1_000,
        })
    );
    assert_eq!(
        cam.validate_timing(&rx_slow),
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 409,
            max_lane_mbps: 400,
        })
    );

    // Lengthen VTS to 50 fps (907): frame_period_us and vblank_us grow, lane rate stays fixed.
    cam.set_vts(VTS_720P_50HZ).unwrap();
    assert_eq!(cam.clock_profile().vts, VTS_720P_50HZ);
    let m50 = cam.validate_timing(&rx_strict_vblank).unwrap();
    assert_eq!(m50.frame_period_us, 19_991);
    assert!(m50.frame_period_us > m60.frame_period_us);
    assert_eq!(m50.fps_x10, 500);
    assert_eq!(m50.vblank_lines, 187);
    assert_eq!(m50.vblank_us, 4_122);
    assert!(m50.vblank_us > m60.vblank_us);
    assert_eq!(m50.mipi_lane_mbps, m60.mipi_lane_mbps);

    // Shorten VTS back to 60 fps (756): metrics revert immediately and strict vblank rejects.
    cam.set_vts(VTS_720P_60HZ).unwrap();
    assert_eq!(cam.clock_profile().vts, VTS_720P_60HZ);
    assert_eq!(cam.timing_metrics(), Ok(m60));
    assert!(cam.validate_timing(&rx_strict_vblank).is_err());

    // Verify VGA RAW8 and 5 MP RAW10 PLL branches match their mode pixel clocks.
    cam.configure_mode(Mode::Vga640x480Raw8, &mut delay)
        .unwrap();
    let mvga = cam.timing_metrics().unwrap();
    assert_eq!(mvga.pixel_clock_hz, 55_000_000);
    assert_eq!(mvga.mipi_lane_mbps, 220);

    cam.configure_mode(Mode::Full2592x1944Raw10, &mut delay)
        .unwrap();
    let mfull = cam.timing_metrics().unwrap();
    assert_eq!(mfull.pixel_clock_hz, 87_500_000);
    assert_eq!(mfull.mipi_lane_mbps, 438);

    // Zero heap allocations across clock_profile(), timing_metrics(), and validate_timing().
    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let p = cam.clock_profile();
        let m = cam.timing_metrics().unwrap();
        let v = cam.validate_timing(&rx_ok).unwrap();
        assert_eq!(p.vts, 0x07B0);
        assert_eq!(m, v);
    });
    assert_eq!(allocs, 0);
}
