#![cfg(feature = "async")]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_ov2710::{CHIP_ID, DEFAULT_ADDRESS, Mode, Ov2710, TestPattern, reg};
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("MockI2c / MockDelay future must resolve immediately"),
    }
}

fn ov2710_bus(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x27, 0x10])
}

async fn drive_contract<C: AsyncCameraControl>(
    cam: &mut C,
) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on_async().await?;
    let lines = cam.set_exposure_us_async(6_000).await?;
    let gain = cam.set_gain_q8_async(1_024).await?;
    let fps = cam.set_frame_rate_hz_x10_async(150).await?;
    cam.set_hflip_async(true).await?;
    cam.set_vflip_async(true).await?;
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await, Ok(CHIP_ID));
        cam.configure_mode_async(Mode::Fhd1920x1080Fps30, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 200);
        assert_eq!(gain, 1_024);
        assert_eq!(fps, 150);

        cam.set_test_pattern_async(TestPattern::Squares)
            .await
            .unwrap();
        assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PRE_ISP_TEST), 0x82);
    });
    assert_eq!(delay.total_ns, 5_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Fhd1920x1080Fps30, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gain_grouped_async(200, 0x0010)
            .await
            .unwrap();
    });
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(6_000).await?;
            cam.set_budget_capped_exposure_us_async(50_000, 2_000)
                .await?;
            cam.set_gain_q8_async(1_024).await?;
            cam.set_frame_rate_hz_x10_async(150).await?;
            cam.set_exposure_and_gain_grouped_async(250, 0x0030).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_respects_vblank_guard() {
    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Fps120, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.frame_period_us(), 8_336);
        let max_guarded = cam.max_exposure_us(1_000);
        assert!(max_guarded <= 7_336);

        let lines = cam
            .set_budget_capped_exposure_us_async(20_000, 1_000)
            .await
            .unwrap();
        assert_eq!(cam.exposure_lines(), lines);
        assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);
    });
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov2710::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Fps120, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 20_000, 1_000).await;
        assert!(max_us <= frame_us - 1_000);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 20_000, 1_000).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov2710::{AsyncFrameRateVtsControl, Status};

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov2710::with_default_address(ov2710_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Fps120, &mut delay)
            .await
            .unwrap();
        let (vts_60, period_60) = dial_period_async(&mut cam, 16_667).await.unwrap();
        assert_eq!(cam.current_vts(), vts_60);
        assert!((16_600..=16_750).contains(&period_60));
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 10_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
