#![cfg(feature = "async")]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_ov13850::{CHIP_ID, DEFAULT_ADDRESS, Mode, Ov13850, TestPattern, reg};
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
    let lines = cam.set_exposure_us_async(10_000).await?;
    let gain = cam.set_gain_q8_async(512).await?;
    let fps = cam.set_frame_rate_hz_x10_async(100).await?;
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
    let mut cam = Ov13850::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), CHIP_ID);
        cam.configure_mode_async(Mode::Full4224x3136Fps15, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 500);
        assert_eq!(gain, 32);
        assert_eq!(fps, 100);
        cam.set_test_pattern_async(TestPattern::RandomData)
            .await
            .unwrap();
    });

    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::MIPI_PHY_CTRL),
        0x72
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x81);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT1), 0x06);
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::FORMAT2), 0x06);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &CHIP_ID.to_be_bytes());
    let mut cam = Ov13850::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Full4224x3136Fps15, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gains_grouped_async(400, 32, 0x0600)
            .await
            .unwrap();
        cam.set_vts_async(4_000).await.unwrap();
        cam.set_flips_async(true, false).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(10_000).await?;
            cam.set_gain_q8_async(1_024).await?;
            cam.set_exposure_and_gains_grouped_async(300, 48, 0x0400)
                .await?;
            cam.set_flips_async(false, true).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(
        allocs, 0,
        "async steady-state OV13850 ops must allocate nothing"
    );
}
