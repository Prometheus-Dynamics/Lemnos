use lemnos_driver_sc2336::{
    ALT_ADDRESS, CHIP_ID, CameraControl, DEFAULT_ADDRESS, EXPOSURE_MARGIN, EXPOSURE_MIN, GainRegs,
    Mode, RegVal, Sc2336, SensorConfig, Status, TestPattern, VTS_MAX, reg,
    unpack_exposure_half_lines,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_sc2336(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0xCB, 0x3A])
        .with_registers(addr, reg::FLIP_MIRROR, &[0x00])
        .with_registers(addr, reg::TEST_PATTERN, &[0x00])
}

#[test]
fn validates_address_and_probes_chip_id_non_destructively() {
    let bus = MockI2c::new();
    assert_eq!(
        Sc2336::new(bus.clone(), SensorConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Sc2336::new(bus.clone(), SensorConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Sc2336::new(bus, SensorConfig::new(ALT_ADDRESS)).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0x12, 0x34]);
    let mut cam = Sc2336::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(cam.chip_id(), Ok(0x1234));
    assert_eq!(cam.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        cam.configure_mode(Mode::Hd1080pRaw10, &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, reg::SOFTWARE_RESET), 0);
}

#[test]
fn init_with_table_stream_exposure_gain_vts_flips_and_test_pattern() {
    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let cfg = SensorConfig::default().with_flips(true, false);
    let mut cam = Sc2336::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    let vendor_table = [
        RegVal::new(0x36E9, 0x80),
        RegVal::new(0x37F9, 0x80),
        RegVal::new(0x301F, 0x02),
    ];
    cam.init_with_table(&vendor_table, Mode::Hd1080pRaw10.info(), &mut delay)
        .unwrap();

    assert_eq!(delay.total_ns, 10_000_000);
    assert!(!cam.is_streaming());
    assert_eq!(cam.chip_id(), Ok(CHIP_ID));
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x36E9), 0x80);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x37F9), 0x80);
    assert_eq!(bus.register(DEFAULT_ADDRESS, 0x301F), 0x02);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);
    // 1920x1080 window + HTS=2200 (0x0898) + VTS=1125 (0x0465).
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::WIN_WIDTH_HI),
            bus.register(DEFAULT_ADDRESS, reg::WIN_WIDTH_LO),
        ]),
        1920
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::WIN_HEIGHT_HI),
            bus.register(DEFAULT_ADDRESS, reg::WIN_HEIGHT_LO),
        ]),
        1080
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::HTS_HI),
            bus.register(DEFAULT_ADDRESS, reg::HTS_LO),
        ]),
        2200
    );
    assert_eq!(
        u16::from_be_bytes([
            bus.register(DEFAULT_ADDRESS, reg::VTS_HI),
            bus.register(DEFAULT_ADDRESS, reg::VTS_LO),
        ]),
        1125
    );
    // Initial hflip=true -> 0x06, initial exposure = 1125 - 6 = 1119 lines = 2238 half-lines.
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x06);
    let exp_half = unpack_exposure_half_lines([
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
    ]);
    assert_eq!(exp_half, (1125 - EXPOSURE_MARGIN) * 2);

    // Stream on / off.
    cam.stream_on().unwrap();
    assert!(cam.is_streaming());
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);
    cam.stream_off().unwrap();
    assert!(!cam.is_streaming());
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);

    // Exposure clamping & half-line register encoding.
    assert_eq!(cam.set_exposure_lines(0), Ok(EXPOSURE_MIN));
    assert_eq!(cam.set_exposure_lines(5000), Ok(1125 - EXPOSURE_MARGIN));
    assert_eq!(cam.set_exposure_us(10_000), Ok(338));

    // VTS shrink automatically clamps active exposure if needed.
    assert_eq!(cam.set_exposure_lines(1119), Ok(1119));
    assert_eq!(cam.set_vts(100), Ok(Mode::Hd1080pRaw10.info().min_vts()));
    assert_eq!(cam.set_vts(u16::MAX), Ok(VTS_MAX));
    assert_eq!(cam.set_frame_rate_hz_x10(150), Ok(150));
    assert_eq!(cam.vts(), 2250);
    assert_eq!(cam.set_frame_rate_hz_x10(0), Err(Status::INVALID_ARGUMENT));

    // Gain & atomic group hold.
    assert_eq!(cam.set_gain_q8(512), Ok(512));
    assert_eq!(
        cam.gain_regs(),
        GainRegs {
            ana_gain: 0x08,
            dig_gain: 0x00,
            dig_fine_gain: 0x80,
        }
    );
    let (exp, gain) = cam.set_exposure_and_gain_atomic(400, 1024).unwrap();
    assert_eq!((exp, gain), (400, 1024));
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::GROUP_HOLD), 0x30);

    // Flips & test pattern.
    cam.set_vflip(true).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x66);
    cam.set_hflip(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x60);

    cam.set_test_pattern(TestPattern::ColorBars).unwrap();
    assert_eq!(cam.test_pattern(), TestPattern::ColorBars);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x08);
    cam.set_test_pattern(TestPattern::Disabled).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x00);

    // Bus error propagation and recovery.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(cam.stream_on(), Err(Status::IO));
    assert!(cam.stream_on().is_ok());
}

#[test]
fn generic_camera_control_trait_and_steady_state_allocate_nothing() {
    fn run_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        assert_eq!(cam.set_exposure_us(10_000).unwrap(), 338);
        assert_eq!(cam.set_gain_q8(512).unwrap(), 512);
        assert_eq!(cam.set_frame_rate_hz_x10(300).unwrap(), 300);
        cam.set_hflip(true).unwrap();
        cam.set_vflip(false).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pRaw10, &mut delay).unwrap();

    // Warm up mock BTreeMap register slots once before counting.
    run_ae(&mut cam);
    bus.set_logging(false);

    let ((), count) = allocations(|| {
        let dyn_cam: &mut dyn CameraControl = &mut cam;
        run_ae(&mut { dyn_cam });
    });
    assert_eq!(count, 0, "steady-state SC2336 CameraControl loop allocated");
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd1080pRaw10, &mut delay).unwrap();

    let period_us = cam.frame_period_us();
    assert_eq!(period_us, 33_333);
    let max_us = cam.max_exposure_us(1_000);
    assert!(max_us <= period_us - 1_000);

    // Oversized exposure clamps cleanly to budget and writes valid half-line registers.
    let applied_lines = cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();
    assert!(applied_lines <= cam.vts() - EXPOSURE_MARGIN);
    assert!(
        Mode::Hd1080pRaw10
            .info()
            .lines_to_exposure_us(applied_lines)
            <= period_us - 1_000
    );
    let written_half = unpack_exposure_half_lines([
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_HI),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_MID),
        bus.register(DEFAULT_ADDRESS, reg::EXPOSURE_LO),
    ]);
    assert_eq!(written_half, applied_lines * 2);

    // Guard >= frame period floors at EXPOSURE_MIN.
    assert_eq!(
        cam.set_budget_capped_exposure_us(10_000, period_us + 100),
        Ok(EXPOSURE_MIN)
    );

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "SC2336 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_sc2336::{BudgetCappedExposure, CameraControl, EXPOSURE_MARGIN};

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

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let vts = cam.vts();

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 80_000, 1_000);
    assert!(max_us <= frame_us - 1_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    assert_eq!(cam.vts(), vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 80_000, 1_000);
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_sc2336::{FrameRateVtsControl, VTS_MAX};

    fn dial_period<C: FrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us(target_us)?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_sc2336(DEFAULT_ADDRESS);
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    cam.configure_mode(Mode::Hd720pRaw10, &mut delay).unwrap();
    let (min_vts, max_vts) = cam.vts_limits();
    assert_eq!(min_vts, Mode::Hd720pRaw10.info().min_vts());
    assert_eq!(max_vts, VTS_MAX);

    let (vts_20, period_20) = dial_period(&mut cam, 50_000).unwrap();
    assert!((min_vts..=max_vts).contains(&vts_20));
    assert!((49_800..=50_200).contains(&period_20));
    assert_eq!(cam.current_vts(), vts_20);
    assert_eq!(cam.vts_for_target_period_us(100), min_vts);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = dial_period(&mut cam, 40_000).unwrap();
    });
    assert_eq!(allocs, 0);
}
