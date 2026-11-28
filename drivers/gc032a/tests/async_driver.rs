#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_gc032a::{
    CHIP_ID, DEFAULT_ADDRESS, Gc032a, Mode, Page, PixelFormat, Status, reg,
};
use lemnos_hal::asynch::i2c::{Error, ErrorKind, ErrorType, I2c as AsyncI2c, Operation};
use lemnos_hal::mock::MockDelay;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MockErr(ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug)]
struct MockAsyncGc032aBus {
    expected_addr: u8,
    page: usize,
    pages: [[u8; 256]; 4],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncGc032aBus {
    fn new(addr: u8) -> Self {
        let mut pages = [[0u8; 256]; 4];
        let [hi, lo] = CHIP_ID.to_be_bytes();
        pages[0][usize::from(reg::CHIP_ID_H)] = hi;
        pages[0][usize::from(reg::CHIP_ID_L)] = lo;
        Self {
            expected_addr: addr,
            page: 0,
            pages,
            fail_queue: VecDeque::new(),
        }
    }

    fn reg(&self, page: Page, r: u8) -> u8 {
        self.pages[page as usize][usize::from(r)]
    }
}

impl ErrorType for MockAsyncGc032aBus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncGc032aBus {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    2 => {
                        let r = bytes[0];
                        let v = bytes[1];
                        if r == reg::PAGE_SELECT {
                            if (v & reg::SOFT_RESET) != 0 {
                                self.page = 0;
                            } else {
                                self.page = usize::from(v & 0x03);
                            }
                        } else {
                            self.pages[self.page][usize::from(r)] = v;
                        }
                    }
                    other => panic!("unexpected async GC032A write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 1);
                    let r = active_reg.expect("8-bit reg addr must precede read");
                    buf[0] = self.pages[self.page][usize::from(r)];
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
    let lines = cam.set_exposure_us_async(10_000).await?;
    let gain = cam.set_gain_q8_async(512).await?;
    let fps = cam.set_frame_rate_hz_x10_async(150).await?;
    cam.set_hflip_async(true).await?;
    cam.set_vflip_async(true).await?;
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Gc032a::with_default_address(MockAsyncGc032aBus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), CHIP_ID);
        cam.configure_mode_async(Mode::Vga640x480, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 150);
        assert_eq!(gain, 512);
        assert_eq!(fps, 150);

        cam.set_pixel_format_async(PixelFormat::Uyvy).await.unwrap();
        assert_eq!(cam.bus().reg(Page::P0, reg::OUTPUT_FORMAT), 0x00);

        cam.set_colorbar_async(true).await.unwrap();
        assert_eq!(
            cam.bus().reg(Page::P0, reg::DEBUG_MODE),
            reg::DEBUG_COLORBAR
        );

        cam.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 10_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Gc032a::with_default_address(MockAsyncGc032aBus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480, &mut delay)
            .await
            .unwrap();
    });

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(10_000).await?;
            cam.set_budget_capped_exposure_us_async(60_000, 2_000)
                .await?;
            cam.set_gain_q8_async(512).await?;
            cam.set_frame_rate_hz_x10_async(150).await?;
            cam.set_colorbar_async(true).await?;
            cam.set_colorbar_async(false).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_respects_vblank_guard() {
    let mut cam = Gc032a::with_default_address(MockAsyncGc032aBus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.frame_period_us(), 33_333);
        let max_guarded = cam.max_exposure_us(2_500);
        assert!(max_guarded <= 30_833);

        let lines = cam
            .set_budget_capped_exposure_us_async(80_000, 2_500)
            .await
            .unwrap();
        assert_eq!(cam.exposure_lines(), lines);
        assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);
    });
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_gc032a::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Gc032a::with_default_address(MockAsyncGc032aBus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 80_000, 2_500).await;
        assert!(max_us <= frame_us - 2_500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 80_000, 2_500).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_core::Status;
    use lemnos_driver_gc032a::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Gc032a::with_default_address(MockAsyncGc032aBus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480, &mut delay)
            .await
            .unwrap();
        let (min_vts, max_vts) = cam.vts_limits();
        assert!(min_vts < max_vts);
        let (vts_20, period_20) = dial_period_async(&mut cam, 50_000).await.unwrap();
        assert!((min_vts..=max_vts).contains(&vts_20));
        assert_eq!(cam.current_vts(), vts_20);
        assert!((49_800..=50_200).contains(&period_20));
        assert_eq!(cam.vts_for_target_period_us(100), min_vts);
        assert_eq!(cam.vts_for_target_period_us(u32::MAX), max_vts);
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 40_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
