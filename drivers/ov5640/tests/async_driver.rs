#![cfg(feature = "async")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ov5640::{
    AsyncCameraControl, DEFAULT_ADDRESS, Mode, Ov5640, PixelFormat, Status, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(val) => val,
        Poll::Pending => panic!("sync mock future returned Pending"),
    }
}

fn mock_ov5640(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x56, 0x40])
}

async fn run_ae_step<C: AsyncCameraControl>(cam: &mut C) -> (u32, u16, u32) {
    cam.stream_on_async().await.unwrap();
    let fps = cam.set_frame_rate_hz_x10_async(300).await.unwrap();
    let exp = cam.set_exposure_us_async(5_000).await.unwrap();
    let gain = cam.set_gain_q8_async(512).await.unwrap();
    cam.set_hflip_async(true).await.unwrap();
    cam.set_vflip_async(true).await.unwrap();
    cam.stream_off_async().await.unwrap();
    (exp, gain, fps)
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Fhd1080p, &mut delay)
            .await
            .unwrap();
        let (exp, gain, fps) = run_ae_step(&mut cam).await;
        assert_eq!(exp, 168);
        assert_eq!(gain, 0x0020);
        assert_eq!(fps, 300);

        cam.set_pixel_format_async(PixelFormat::Raw8).await.unwrap();
        cam.set_jpeg_quality_async(16).await.unwrap();
        cam.set_test_pattern_async(TestPattern::Squares)
            .await
            .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PRE_ISP_TEST_SET1), 0x82);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 10_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(cam.configure_mode_async(Mode::Hd720p, &mut delay)).unwrap();
    // Warm up MockI2c's register BTreeMap before measuring steady-state allocations.
    block_on(async {
        AsyncCameraControl::stream_on_async(&mut cam).await.unwrap();
        AsyncCameraControl::set_exposure_us_async(&mut cam, 4_000)
            .await
            .unwrap();
        AsyncCameraControl::set_gain_q8_async(&mut cam, 512)
            .await
            .unwrap();
        AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 300)
            .await
            .unwrap();
        AsyncCameraControl::stream_off_async(&mut cam)
            .await
            .unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(AsyncCameraControl::stream_on_async(&mut cam).await.is_ok());
            assert!(
                AsyncCameraControl::set_exposure_us_async(&mut cam, 4_000)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncCameraControl::set_gain_q8_async(&mut cam, 512)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 300)
                    .await
                    .is_ok()
            );
            assert!(AsyncCameraControl::stream_off_async(&mut cam).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_enforces_headroom_and_allocates_nothing() {
    use lemnos_driver_ov5640::{EXPOSURE_MARGIN, EXPOSURE_MIN};

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Fhd1080p, &mut delay)
            .await
            .unwrap();
        let period_us = cam.frame_period_us();
        assert!(period_us > 33_000);
        let max_us = cam.max_exposure_us(1_000);
        assert!(max_us <= period_us - 1_000);

        let lines = cam
            .set_budget_capped_exposure_us_async(100_000, 1_000)
            .await
            .unwrap();
        assert!(lines <= cam.vts() - EXPOSURE_MARGIN);
        assert!(Mode::Fhd1080p.info().lines_to_exposure_us(lines) <= period_us - 1_000);

        assert_eq!(
            cam.set_budget_capped_exposure_us_async(5_000, period_us + 100)
                .await,
            Ok(EXPOSURE_MIN)
        );
    });

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_budget_capped_exposure_us_async(50_000, 500)
                .await
                .unwrap();
        });
    });
    assert_eq!(
        allocs, 0,
        "async OV5640 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov5640::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

    async fn clamp_ae_async<C: AsyncCameraControl + AsyncBudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let lines = cam
            .set_budget_capped_exposure_us_async(desired_us, guard_us)
            .await
            .unwrap();
        (frame_us, max_us, lines)
    }

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720p, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 80_000, 500).await;
        assert!(max_us <= frame_us - 500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 80_000, 500).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov5640::{AsyncFrameRateVtsControl, Status};

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov5640(DEFAULT_ADDRESS);
    let mut cam = Ov5640::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720p, &mut delay)
            .await
            .unwrap();
        let (vts_20, period_20) = dial_period_async(&mut cam, 50_000).await.unwrap();
        assert_eq!(cam.current_vts(), vts_20);
        assert!((49_800..=50_200).contains(&period_20));
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 40_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
