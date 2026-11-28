#![cfg(feature = "async")]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_ov2735::{ALT_ADDRESS, CHIP_ID, Mode, Ov2735, TestPattern, reg};
use lemnos_hal::asynch::i2c::{ErrorKind, ErrorType, I2c as AsyncI2c, Operation};
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("async mock future must resolve immediately"),
    }
}

struct AsyncPagedBus {
    addr: u8,
    page: u8,
    banks: [[u8; 256]; 2],
}

impl AsyncPagedBus {
    fn new(addr: u8) -> Self {
        let mut banks = [[0u8; 256]; 2];
        banks[0][reg::P0_CHIP_ID_HI as usize] = 0x27;
        banks[0][reg::P0_CHIP_ID_LO as usize] = 0x35;
        Self {
            addr,
            page: 0,
            banks,
        }
    }

    fn reg(&self, page: u8, r: u8) -> u8 {
        self.banks[page as usize][r as usize]
    }
}

impl ErrorType for AsyncPagedBus {
    type Error = ErrorKind;
}

impl AsyncI2c for AsyncPagedBus {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), ErrorKind> {
        if address != self.addr {
            return Err(ErrorKind::Other);
        }
        let mut ptr: u8 = 0;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    ptr = bytes[0];
                    if bytes.len() >= 2 {
                        let val = bytes[1];
                        if ptr == reg::PAGE_SELECT {
                            self.page = val & 0x01;
                        } else {
                            self.banks[self.page as usize][ptr as usize] = val;
                        }
                    }
                }
                Operation::Read(buf) => {
                    for b in buf.iter_mut() {
                        *b = if ptr == reg::PAGE_SELECT {
                            self.page
                        } else {
                            self.banks[self.page as usize][ptr as usize]
                        };
                        ptr = ptr.wrapping_add(1);
                    }
                }
            }
        }
        Ok(())
    }
}

async fn drive_contract<C: AsyncCameraControl>(
    cam: &mut C,
) -> lemnos_core::Result<(u32, u16, u32)> {
    cam.stream_on_async().await?;
    let lines = cam.set_exposure_us_async(4_000).await?;
    let gain = cam.set_gain_q8_async(1_024).await?;
    let fps = cam.set_frame_rate_hz_x10_async(150).await?;
    cam.set_hflip_async(true).await?;
    cam.set_vflip_async(true).await?;
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Ov2735::with_alt_address(AsyncPagedBus::new(ALT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await, Ok(CHIP_ID));
        cam.configure_mode_async(Mode::Fhd1920x1080Fps30, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 150);
        assert_eq!(gain, 1_024);
        assert_eq!(fps, 150);

        cam.set_test_pattern_async(TestPattern::ColorBars)
            .await
            .unwrap();
        assert_eq!(cam.bus().reg(1, reg::P1_TEST_PATTERN), 0x01);
    });
    assert_eq!(delay.total_ns, 5_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Ov2735::with_alt_address(AsyncPagedBus::new(ALT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Fhd1920x1080Fps30, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gain_grouped_async(150, 0x20)
            .await
            .unwrap();
    });

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(4_000).await?;
            cam.set_budget_capped_exposure_us_async(50_000, 2_000)
                .await?;
            cam.set_gain_q8_async(1_024).await?;
            cam.set_frame_rate_hz_x10_async(150).await?;
            cam.set_exposure_and_gain_grouped_async(200, 0x40).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_respects_vblank_guard() {
    let mut cam = Ov2735::with_alt_address(AsyncPagedBus::new(ALT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd1280x720Fps60, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.frame_period_us(), 16_667);
        let max_guarded = cam.max_exposure_us(1_500);
        assert!(max_guarded <= 15_167);

        let lines = cam
            .set_budget_capped_exposure_us_async(40_000, 1_500)
            .await
            .unwrap();
        assert_eq!(cam.exposure_lines(), lines);
        assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);
    });
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov2735::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov2735::with_alt_address(AsyncPagedBus::new(ALT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd1280x720Fps60, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 40_000, 1_500).await;
        assert!(max_us <= frame_us - 1_500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 40_000, 1_500).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov2735::{AsyncFrameRateVtsControl, Status};

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov2735::with_alt_address(AsyncPagedBus::new(ALT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd1280x720Fps60, &mut delay)
            .await
            .unwrap();
        let (vts_30, period_30) = dial_period_async(&mut cam, 33_333).await.unwrap();
        assert_eq!(cam.current_vts(), vts_30);
        assert!((33_250..=33_450).contains(&period_30));
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 20_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
