#![cfg(feature = "async")]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_core::Status;
use lemnos_driver_imx296::{
    CHIP_ID, DEFAULT_ADDRESS, Imx296, Mode, SENSOR_INFO_IMX296, SENSOR_INFO_MONO_BIT, TestPattern,
    TriggerMode, Variant, reg,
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
    let lines = cam.set_exposure_us_async(10_000).await?;
    let gain = cam.set_gain_q8_async(512).await?;
    let fps = cam.set_frame_rate_hz_x10_async(600).await?;
    assert_eq!(cam.set_hflip_async(false).await, Ok(()));
    assert_eq!(cam.set_vflip_async(false).await, Ok(()));
    assert_eq!(cam.set_hflip_async(true).await, Err(Status::NOT_SUPPORTED));
    assert_eq!(cam.set_vflip_async(true).await, Err(Status::NOT_SUPPORTED));
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_configure_and_contract() {
    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(
            DEFAULT_ADDRESS,
            reg::SENSOR_INFO_LO,
            &(SENSOR_INFO_IMX296 | SENSOR_INFO_MONO_BIT).to_le_bytes(),
        );
    let mut cam = Imx296::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), Variant::Mono);
        cam.configure_mode_async(Mode::Full1456x1088Fps60, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert!((670..=680).contains(&lines), "lines={lines}");
        assert_eq!(gain, 60);
        assert!((599..=604).contains(&fps), "fps={fps}");
        cam.set_trigger_mode_async(TriggerMode::External)
            .await
            .unwrap();
        cam.set_test_pattern_async(TestPattern::DiagonalBars)
            .await
            .unwrap();
    });

    assert_eq!(delay.total_ns, 5_000_000);
    assert_eq!(
        cam.bus().register(DEFAULT_ADDRESS, reg::CTRL0B),
        reg::CTRL0B_TRIGEN
    );
    assert_eq!(cam.bus().register(DEFAULT_ADDRESS, reg::PG_PATTERN), 0x0B);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::SENSOR_INFO_LO, &CHIP_ID.to_le_bytes());
    let mut cam = Imx296::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Full1456x1088Fps60, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gain_grouped_async(400, 120)
            .await
            .unwrap();
        cam.set_vmax_async(1_200).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });
    cam.bus_mut().set_logging(false);

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(5_000).await?;
            cam.set_gain_q8_async(1_024).await?;
            cam.set_exposure_and_gain_grouped_async(250, 60).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(
        allocs, 0,
        "async steady-state IMX296 ops must allocate nothing"
    );
}
