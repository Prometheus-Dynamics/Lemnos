#![cfg(feature = "async")]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ar0144::{
    Ar0144, AsyncCameraControl, CHIP_ID, DEFAULT_ADDRESS, Mode, Status, TestPattern, TriggerMode,
    reg,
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
struct MockAsyncAr0144Bus {
    expected_addr: u8,
    regs: BTreeMap<u16, u16>,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncAr0144Bus {
    fn new(addr: u8) -> Self {
        let mut regs = BTreeMap::new();
        regs.insert(reg::CHIP_VERSION, CHIP_ID);
        Self {
            expected_addr: addr,
            regs,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncAr0144Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncAr0144Bus {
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
        let mut active_reg: Option<u16> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    2 => active_reg = Some(u16::from_be_bytes([bytes[0], bytes[1]])),
                    4 => {
                        let r = u16::from_be_bytes([bytes[0], bytes[1]]);
                        let v = u16::from_be_bytes([bytes[2], bytes[3]]);
                        self.regs.insert(r, v);
                    }
                    other => panic!("unexpected async AR0144 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let r = active_reg.expect("16-bit reg addr must precede read");
                    let v = self.regs.get(&r).copied().unwrap_or(0);
                    buf.copy_from_slice(&v.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

async fn run_ae_step<C: AsyncCameraControl>(cam: &mut C) -> (u32, u16, u32) {
    cam.stream_on_async().await.unwrap();
    let fps = cam.set_frame_rate_hz_x10_async(600).await.unwrap();
    let exp = cam.set_exposure_us_async(2_004).await.unwrap();
    let gain = cam.set_gain_q8_async(512).await.unwrap();
    cam.set_hflip_async(true).await.unwrap();
    cam.set_vflip_async(true).await.unwrap();
    cam.stream_off_async().await.unwrap();
    (exp, gain, fps)
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Ar0144::with_default_address(MockAsyncAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Full1280x800Fps120, &mut delay)
            .await
            .unwrap();
        let (exp, gain, fps) = run_ae_step(&mut cam).await;
        // At 148.5 MHz, 2004 us = 200 lines!
        assert_eq!(exp, 200);
        assert_eq!(gain, 0x0010);
        assert_eq!(fps, 600);

        cam.set_test_pattern_async(TestPattern::ColorBars)
            .await
            .unwrap();
        assert_eq!(cam.bus().regs.get(&reg::TEST_PATTERN_MODE), Some(&2));

        cam.set_trigger_mode_async(TriggerMode::ExternalTrigger)
            .await
            .unwrap();
        assert_eq!(cam.trigger_mode(), TriggerMode::ExternalTrigger);
        assert_eq!(
            cam.bus().regs.get(&reg::RESET_REGISTER),
            Some(&(reg::RESET_STANDBY_BASE | reg::RESET_GPI_EN | reg::RESET_FORCED_PLL_ON))
        );
        cam.set_trigger_mode_async(TriggerMode::FreeRun)
            .await
            .unwrap();
        assert_eq!(cam.trigger_mode(), TriggerMode::FreeRun);

        let grouped = cam
            .set_exposure_and_gain_grouped_async(250, 0x0020)
            .await
            .unwrap();
        assert_eq!(grouped, (250, 0x0020));

        cam.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 20_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Ar0144::with_default_address(MockAsyncAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Full1280x800Fps60, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_and_gain_grouped_async(200, 0x0010)
            .await
            .unwrap();
    });

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(AsyncCameraControl::stream_on_async(&mut cam).await.is_ok());
            assert!(
                AsyncCameraControl::set_exposure_us_async(&mut cam, 2_004)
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
    use lemnos_driver_ar0144::{EXPOSURE_MARGIN, EXPOSURE_MIN};

    let mut cam = Ar0144::with_default_address(MockAsyncAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Binned640x400Fps120, &mut delay)
            .await
            .unwrap();
        let period_us = cam.frame_period_us();
        assert!(period_us > 8_000);
        let max_us = cam.max_exposure_us(500);
        assert!(max_us <= period_us - 500);

        let lines = cam
            .set_budget_capped_exposure_us_async(50_000, 500)
            .await
            .unwrap();
        assert!(lines <= cam.vts() - EXPOSURE_MARGIN);
        assert!(Mode::Binned640x400Fps120.info().lines_to_exposure_us(lines) <= period_us - 500);

        assert_eq!(
            cam.set_budget_capped_exposure_us_async(2_000, period_us + 100)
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
        "async AR0144 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ar0144::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ar0144::with_default_address(MockAsyncAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Binned640x400Fps120, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 50_000, 500).await;
        assert!(max_us <= frame_us - 500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 50_000, 500).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ar0144::{AsyncFrameRateVtsControl, Status};

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ar0144::with_default_address(MockAsyncAr0144Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Full1280x800Fps120, &mut delay)
            .await
            .unwrap();
        let (vts_60, period_60) = dial_period_async(&mut cam, 16_667).await.unwrap();
        assert_eq!(cam.current_vts(), vts_60);
        assert!((16_600..=16_750).contains(&period_60));
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 10_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
