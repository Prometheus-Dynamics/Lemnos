use lemnos_core::Status;
use lemnos_driver_ov9782::chip::{
    ANALOGUE_GAIN, CHIP_ID, DEFAULT_ADDRESS, EXPOSURE, FRAME_LENGTH, GROUP_ACCESS, GROUP_LAUNCH,
    MODE_SELECT, MODES, OTP_PROGRAM, Ov9782I2c, STANDBY, STREAMING, gain_q8_to_code,
};
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ov9782() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, CHIP_ID, &[0x97, 0x82])
}

#[test]
fn standalone_mcu_120fps_mode_ae_fps_and_otp_guard() {
    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    // OTP_PROGRAM is always refused.
    assert_eq!(cam.write_reg(OTP_PROGRAM, 0x01), Err(Status::NOT_PERMITTED));

    // Mode 0: 1280x800 RAW10, 120.6 fps max.
    let mode = cam.configure_mode(0).unwrap();
    assert_eq!((mode.window.width, mode.window.height), (1280, 800));
    assert_eq!(mode.max_fps_x10(true), 1206); // 120.6 fps
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);

    // Pure-integer FPS tuning to 120.0 fps and 60.0 fps.
    let achieved_120 = cam.set_frame_rate_hz_x10(1200).unwrap();
    assert!((1198..=1202).contains(&achieved_120));
    let achieved_60 = cam.set_frame_rate_hz_x10(600).unwrap();
    assert_eq!(achieved_60, 600);
    assert_eq!(cam.frame_rate_hz_x10(), Some(600));

    // Pure-integer exposure round-trip (5000 us = 5 ms) and Q8.8 gain.
    let raw = cam.set_exposure_us(5_000).unwrap();
    let us_back = mode.raw_to_exposure_us(raw, true);
    assert!((4_990..=5_010).contains(&us_back));
    assert_eq!(gain_q8_to_code(256), 0x10);
    assert_eq!(gain_q8_to_code(512), 0x20);
    assert_eq!(cam.set_gain_q8(384).unwrap(), 0x18);
    assert_eq!(bus.register(DEFAULT_ADDRESS, ANALOGUE_GAIN), 0x18);

    // Atomic Group 0 hold + launch updates exposure + gain together.
    let (exp, gain) = cam.set_exposure_gain_atomic(raw, 0x24).unwrap();
    assert_eq!((exp, gain), (raw, 0x24));
    assert_eq!(bus.register(DEFAULT_ADDRESS, GROUP_ACCESS), GROUP_LAUNCH);
    assert_eq!(bus.value(DEFAULT_ADDRESS, EXPOSURE, 3), exp);

    // Shortening frame pulls exposure down before writing FRAME_LENGTH.
    let _ = cam.set_frame_length(mode.frame_length_min()).unwrap();
    assert_eq!(
        bus.value(DEFAULT_ADDRESS, FRAME_LENGTH, 2),
        mode.frame_length_min()
    );

    cam.stream_on().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STREAMING);
    cam.stream_off().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, MODE_SELECT), STANDBY);
    assert_eq!(MODES.len(), 6);
}

#[test]
fn standalone_mcu_steady_state_controls_allocate_nothing() {
    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap(); // 1280x800 RAW8
    cam.set_exposure_gain_atomic(3200, 0x20).unwrap();
    cam.stream_on().unwrap();
    cam.stream_off().unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        cam.set_exposure_us(2_000).unwrap();
        cam.set_gain_q8(512).unwrap();
        cam.set_exposure_gain_atomic(4096, 0x30).unwrap();
        cam.set_frame_rate_hz_x10(1200).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn standalone_mcu_async_core_works_and_allocates_nothing() {
    use lemnos_hal::mock::block_on;

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), 0x9782);
        cam.configure_mode_async(1).await.unwrap();
        let _ = cam.set_frame_rate_hz_x10_async(1200).await.unwrap();
        let raw = cam.set_exposure_us_async(3_000).await.unwrap();
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 0x20);
        let _ = cam.set_exposure_gain_atomic_async(raw, 0x28).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_exposure_gain_atomic_async(2048, 0x20)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_camera_control_trait_drives_ov9782_without_alloc() {
    use lemnos_driver_ov9782::CameraControl;

    fn run_generic_ae<C: CameraControl>(cam: &mut C) {
        cam.stream_on().unwrap();
        let fps = cam.set_frame_rate_hz_x10(1000).unwrap();
        assert!((fps as i32 - 1000).abs() <= 5);
        assert!(cam.set_exposure_us(2_000).unwrap() > 0);
        assert_eq!(cam.set_gain_q8(512).unwrap(), 0x20);
        cam.set_hflip(true).unwrap();
        cam.set_vflip(true).unwrap();
        cam.stream_off().unwrap();
    }

    let bus = mock_ov9782();
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    cam.configure_mode(1).unwrap();
    run_generic_ae(&mut cam);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| run_generic_ae(&mut cam));
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_camera_control_trait_drives_ov9782() {
    use lemnos_driver_ov9782::AsyncCameraControl;
    use lemnos_hal::mock::block_on;

    async fn run_generic_async_ae<C: AsyncCameraControl>(cam: &mut C) {
        cam.stream_on_async().await.unwrap();
        let fps = cam.set_frame_rate_hz_x10_async(1000).await.unwrap();
        assert!((fps as i32 - 1000).abs() <= 5);
        assert!(cam.set_exposure_us_async(2_000).await.unwrap() > 0);
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 0x20);
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(false).await.unwrap();
        cam.stream_off_async().await.unwrap();
    }

    let bus = mock_ov9782().with_pending_polls(1);
    let mut cam = Ov9782I2c::new(bus.clone(), DEFAULT_ADDRESS, true).unwrap();
    block_on(async {
        cam.configure_mode_async(1).await.unwrap();
        run_generic_async_ae(&mut cam).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| block_on(run_generic_async_ae(&mut cam)));
    assert_eq!(allocs, 0);
}
