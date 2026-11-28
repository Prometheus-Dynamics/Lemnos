#![cfg(feature = "async")]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_imx662::{ConversionGain, DEFAULT_ADDRESS, Imx662, Mode, TestPattern, reg};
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

fn imx662_bus(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::STANDBY, &[reg::STANDBY_BIT])
        .with_registers(addr, reg::ADBIT, &[0x00])
}

async fn drive_contract<C: AsyncCameraControl>(
    cam: &mut C,
) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on_async().await?;
    let lines = cam.set_exposure_us_async(4_000).await?;
    let gain = cam.set_gain_q8_async(1_024).await?;
    let fps = cam.set_frame_rate_hz_x10_async(300).await?;
    cam.set_hflip_async(true).await?;
    cam.set_vflip_async(true).await?;
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Imx662::with_default_address(imx662_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.probe_async().await.unwrap();
        cam.configure_mode_async(Mode::Fhd1920x1080Fps60, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 300);
        assert_eq!(gain, 1_024);
        assert_eq!(fps, 300);
        assert!(cam.is_hcg_active());

        assert!(
            !cam.set_conversion_gain_async(ConversionGain::Lcg)
                .await
                .unwrap()
        );
        cam.set_test_pattern_async(TestPattern::HorizontalBars)
            .await
            .unwrap();
        assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::TPG_EN_DUOUT), 0x01);
        assert_eq!(
            cam.bus().register(DEFAULT_ADDRESS, reg::TPG_PATSEL_DUOUT),
            0x0B
        );
    });
    assert_eq!(delay.total_ns, 5_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Imx662::with_default_address(imx662_bus(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Fhd1920x1080Fps60, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gain_grouped_async(200, 40)
            .await
            .unwrap();
    });
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(4_000).await?;
            cam.set_gain_q8_async(1_024).await?;
            cam.set_frame_rate_hz_x10_async(300).await?;
            cam.set_exposure_and_gain_grouped_async(250, 20).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}
