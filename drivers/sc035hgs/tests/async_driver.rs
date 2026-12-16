#![cfg(feature = "async")]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_sc035hgs::{
    CHIP_ID, DEFAULT_ADDRESS, GainRegs, Mode, Sc035hgs, StrobeMode, TestPattern, TriggerMode,
    gain_q8_to_regs, reg,
};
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

async fn drive_contract<C: AsyncCameraControl>(
    cam: &mut C,
) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on_async().await?;
    let lines = cam.set_exposure_us_async(4_000).await?;
    let gain = cam.set_gain_q8_async(512).await?;
    let fps = cam.set_frame_rate_hz_x10_async(600).await?;
    cam.set_hflip_async(true).await?;
    cam.set_vflip_async(true).await?;
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_configure_and_contract() {
    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes());
    let mut cam = Sc035hgs::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), CHIP_ID);
        cam.configure_mode_async(Mode::Vga640x480Fps120, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 240);
        assert_eq!(gain, 512);
        assert_eq!(fps, 600);
        cam.set_test_pattern_async(TestPattern::Bars).await.unwrap();
        cam.set_trigger_mode_async(TriggerMode::ExternalFsync)
            .await
            .unwrap();
        cam.set_strobe_mode_async(StrobeMode::ActiveHigh)
            .await
            .unwrap();
    });

    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x08);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FLIP_MIRROR), 0x66);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::FSYNC_TRIGGER_CTRL),
        0x01
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::STROBE_CTRL), 0x01);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes());
    let mut cam = Sc035hgs::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Fps120, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gain_grouped_async(200, GainRegs::UNITY)
            .await
            .unwrap();
        cam.set_vts_async(750).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(4_000).await?;
            cam.set_gain_q8_async(1_024).await?;
            cam.set_exposure_and_gain_grouped_async(180, gain_q8_to_regs(512))
                .await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(
        allocs, 0,
        "async steady-state SC035HGS ops must allocate nothing"
    );
}

#[test]
fn async_budget_capped_exposure_enforces_headroom_and_allocates_nothing() {
    use lemnos_driver_sc035hgs::{EXPOSURE_MARGIN, EXPOSURE_MIN};

    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes());
    let mut cam = Sc035hgs::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Fps180, &mut delay)
            .await
            .unwrap();
        let period_us = cam.frame_period_us();
        assert!(period_us > 5_000);
        let max_us = cam.max_exposure_us(500);
        assert!(max_us <= period_us - 500);

        let lines = cam
            .set_budget_capped_exposure_us_async(50_000, 500)
            .await
            .unwrap();
        assert!(lines <= cam.vts() - EXPOSURE_MARGIN);
        assert!(Mode::Vga640x480Fps180.info().lines_to_exposure_us(lines) <= period_us - 500);

        assert_eq!(
            cam.set_budget_capped_exposure_us_async(2_000, period_us + 100)
                .await,
            Ok(EXPOSURE_MIN)
        );
    });

    cam.bus_mut().set_logging(false);
    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_budget_capped_exposure_us_async(25_000, 500)
                .await
                .unwrap();
        });
    });
    assert_eq!(
        allocs, 0,
        "async SC035HGS set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_sc035hgs::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes());
    let mut cam = Sc035hgs::with_default_address(bus);
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Binned320x240Fps240, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 25_000, 500).await;
        assert!(max_us <= frame_us - 500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 25_000, 500).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_sc035hgs::{AsyncFrameRateVtsControl, Status};

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes());
    let mut cam = Sc035hgs::with_default_address(bus);
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Binned320x240Fps240, &mut delay)
            .await
            .unwrap();
        let (vts_100, period_100) = dial_period_async(&mut cam, 10_000).await.unwrap();
        assert_eq!(cam.current_vts(), vts_100);
        assert!((9_900..=10_100).contains(&period_100));
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 8_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
