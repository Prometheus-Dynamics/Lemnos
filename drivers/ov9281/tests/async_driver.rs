#![cfg(feature = "async")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ov9281::{
    AsyncCameraControl, DEFAULT_ADDRESS, Mode, Ov9281, Status, TestPattern, reg,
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

fn mock_ov9281(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x92, 0x81])
}

async fn run_ae_step<C: AsyncCameraControl>(cam: &mut C) -> (u32, u16, u32) {
    cam.stream_on_async().await.unwrap();
    let fps = cam.set_frame_rate_hz_x10_async(1_200).await.unwrap();
    let exp = cam.set_exposure_us_async(910).await.unwrap();
    let gain = cam.set_gain_q8_async(512).await.unwrap();
    cam.set_hflip_async(true).await.unwrap();
    cam.set_vflip_async(true).await.unwrap();
    cam.stream_off_async().await.unwrap();
    (exp, gain, fps)
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Hd1280x720, &mut delay)
            .await
            .unwrap();
        let (exp, gain, fps) = run_ae_step(&mut cam).await;
        assert_eq!(exp, 100);
        assert_eq!(gain, 0x20);
        assert_eq!(fps, 1_200);

        cam.set_test_pattern_async(TestPattern::Squares)
            .await
            .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x82);

        let grouped = cam
            .set_exposure_and_gain_grouped_async(300, 0x30)
            .await
            .unwrap();
        assert_eq!(grouped, (300, 0x30));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 5_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(cam.configure_mode_async(Mode::Full1280x800, &mut delay)).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(AsyncCameraControl::stream_on_async(&mut cam).await.is_ok());
            assert!(
                AsyncCameraControl::set_exposure_us_async(&mut cam, 1_820)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncCameraControl::set_gain_q8_async(&mut cam, 512)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 1_000)
                    .await
                    .is_ok()
            );
            assert!(AsyncCameraControl::stream_off_async(&mut cam).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
