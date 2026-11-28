#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ov2640::{
    Bank, CameraConfig, DEFAULT_ADDRESS, ExposureMode, FrameSize, Ov2640, PID_VALUE, PixelFormat,
    REG_BANK_SEL, Status, VER_REV_A, reg,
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
struct MockAsyncOv2640Bus {
    expected_addr: u8,
    bank: usize,
    banks: [[u8; 256]; 2],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncOv2640Bus {
    fn new(addr: u8) -> Self {
        let mut banks = [[0u8; 256]; 2];
        banks[Bank::Sensor as usize][reg::sensor::PID as usize] = PID_VALUE;
        banks[Bank::Sensor as usize][reg::sensor::VER as usize] = VER_REV_A;
        Self {
            expected_addr: addr,
            bank: 0,
            banks,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncOv2640Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncOv2640Bus {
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
                        if bytes[0] == REG_BANK_SEL {
                            self.bank = (bytes[1] & 0x01) as usize;
                        } else {
                            self.banks[self.bank][bytes[0] as usize] = bytes[1];
                        }
                    }
                    other => panic!("unexpected async OV2640 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 1);
                    let r = active_reg.expect("register must precede read");
                    buf[0] = self.banks[self.bank][r as usize];
                }
            }
        }
        Ok(())
    }
}

#[test]
fn async_init_and_controls_work() {
    let mut cam = Ov2640::with_default_address(MockAsyncOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.init_async(
            CameraConfig {
                frame_size: FrameSize::Vga,
                pixel_format: PixelFormat::Grayscale,
                ..CameraConfig::default()
            },
            &mut delay,
        )
        .await
        .unwrap();
        assert_eq!(
            cam.bus().banks[Bank::Dsp as usize][reg::dsp::ZMOW as usize],
            0xA0
        );
        assert_ne!(
            cam.bus().banks[Bank::Dsp as usize][reg::dsp::CTRL2 as usize] & reg::dsp::CTRL2_SDE_EN,
            0
        );

        cam.set_exposure_mode_async(ExposureMode::Manual {
            exposure: 600,
            gain: 0x18,
        })
        .await
        .unwrap();
        cam.set_test_pattern_async(true).await.unwrap();
        cam.set_standby_async(true).await.unwrap();

        cam.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(cam.set_flips_async(true, false).await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 10_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Ov2640::with_default_address(MockAsyncOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(cam.init_async(CameraConfig::default(), &mut delay)).unwrap();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(cam.set_frame_size_async(FrameSize::Svga).await.is_ok());
            assert!(
                cam.set_pixel_format_async(PixelFormat::Yuv422)
                    .await
                    .is_ok()
            );
            assert!(cam.set_flips_async(false, true).await.is_ok());
            assert!(cam.set_test_pattern_async(false).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_enforces_headroom_and_allocates_nothing() {
    use lemnos_driver_ov2640::{EXPOSURE_MARGIN, EXPOSURE_MIN};

    let mut cam = Ov2640::with_default_address(MockAsyncOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.init_async(
            CameraConfig {
                frame_size: FrameSize::Qvga,
                ..CameraConfig::default()
            },
            &mut delay,
        )
        .await
        .unwrap();

        let period_us = cam.frame_period_us();
        assert!(period_us > 16_000);
        let max_us = cam.max_exposure_us(500);
        assert!(max_us <= period_us - 500);

        let lines = cam
            .set_budget_capped_exposure_us_async(50_000, 500)
            .await
            .unwrap();
        assert!(lines <= FrameSize::Qvga.timing().vts - EXPOSURE_MARGIN);
        assert!(FrameSize::Qvga.timing().lines_to_exposure_us(lines) <= period_us - 500);

        assert_eq!(
            cam.set_budget_capped_exposure_us_async(5_000, period_us + 100)
                .await,
            Ok(EXPOSURE_MIN)
        );
    });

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
        "async OV2640 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov2640::{AsyncBudgetCappedExposure, EXPOSURE_MARGIN};

    async fn clamp_ae_async<C: AsyncBudgetCappedExposure>(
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

    let mut cam = Ov2640::with_default_address(MockAsyncOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.init_async(CameraConfig::default(), &mut delay)
            .await
            .unwrap();
        let vts = cam.config().frame_size.timing().vts;
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 100_000, 500).await;
        assert!(max_us <= frame_us - 500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 100_000, 500).await;
        });
    });
    assert_eq!(allocs, 0);
}
