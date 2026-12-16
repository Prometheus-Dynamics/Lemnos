#![cfg(feature = "async")]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_mt9v034::{
    AsyncCameraControl, CHIP_ID, DEFAULT_ADDRESS, Mode, Mt9v034, Status, TestPattern, TriggerMode,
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
struct MockAsyncMt9v034Bus {
    expected_addr: u8,
    regs: BTreeMap<u8, u16>,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncMt9v034Bus {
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

impl ErrorType for MockAsyncMt9v034Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncMt9v034Bus {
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
                    3 => {
                        let r = bytes[0];
                        let v = u16::from_be_bytes([bytes[1], bytes[2]]);
                        self.regs.insert(r, v);
                    }
                    other => panic!("unexpected async MT9V034 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let r = active_reg.expect("8-bit reg addr must precede read");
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
    let fps = cam.set_frame_rate_hz_x10_async(300).await.unwrap();
    let exp = cam.set_exposure_us_async(3_180).await.unwrap();
    let gain = cam.set_gain_q8_async(512).await.unwrap();
    cam.set_hflip_async(true).await.unwrap();
    cam.set_vflip_async(true).await.unwrap();
    cam.stream_off_async().await.unwrap();
    (exp, gain, fps)
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Mt9v034::with_default_address(MockAsyncMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Wvga752x480, &mut delay)
            .await
            .unwrap();
        let (exp, gain, fps) = run_ae_step(&mut cam).await;
        assert_eq!(exp, 100);
        assert_eq!(gain, 32);
        assert_eq!(fps, 300);

        cam.set_trigger_mode_async(TriggerMode::Snapshot)
            .await
            .unwrap();
        assert_eq!(cam.trigger_mode(), TriggerMode::Snapshot);

        cam.set_hdr_async(true).await.unwrap();
        assert!(cam.is_hdr_enabled());
        cam.set_auto_exposure_gain_async(false, true).await.unwrap();
        assert_eq!(cam.auto_exposure_gain(), (false, true));
        cam.set_led_strobe_async(true, false).await.unwrap();
        assert_eq!(cam.bus().regs.get(&reg::LED_OUT_CONTROL), Some(&0));

        cam.set_test_pattern_async(TestPattern::VerticalShade)
            .await
            .unwrap();
        assert_eq!(cam.bus().regs.get(&reg::TEST_PATTERN), Some(&0x2800));

        cam.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 10_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Mt9v034::with_default_address(MockAsyncMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Wvga752x480, &mut delay)
            .await
            .unwrap();
        cam.set_led_strobe_async(true, false).await.unwrap();
    });

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(AsyncCameraControl::stream_on_async(&mut cam).await.is_ok());
            assert!(
                AsyncCameraControl::set_exposure_us_async(&mut cam, 3_180)
                    .await
                    .is_ok()
            );
            assert!(
                cam.set_budget_capped_exposure_us_async(40_000, 1_500)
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
            assert!(
                cam.set_trigger_mode_async(TriggerMode::Snapshot)
                    .await
                    .is_ok()
            );
            assert!(
                cam.set_trigger_mode_async(TriggerMode::Master)
                    .await
                    .is_ok()
            );
            assert!(AsyncCameraControl::stream_off_async(&mut cam).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_respects_vblank_guard() {
    let mut cam = Mt9v034::with_default_address(MockAsyncMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Wvga752x480, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.frame_period_us(), 16_697);
        let max_guarded = cam.max_exposure_us(1_500);
        assert!(max_guarded <= 15_197);

        let lines = cam
            .set_budget_capped_exposure_us_async(50_000, 1_500)
            .await
            .unwrap();
        assert_eq!(cam.exposure_lines(), lines);
        assert_eq!(cam.mode_info().lines_to_exposure_us(lines), max_guarded);
    });
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_mt9v034::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Mt9v034::with_default_address(MockAsyncMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Wvga752x480, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 50_000, 1_500).await;
        assert!(max_us <= frame_us - 1_500);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 50_000, 1_500).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_core::Status;
    use lemnos_driver_mt9v034::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Mt9v034::with_default_address(MockAsyncMt9v034Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Wvga752x480, &mut delay)
            .await
            .unwrap();
        let (min_vts, max_vts) = cam.vts_limits();
        assert!(min_vts < max_vts);
        let (vts_30, period_30) = dial_period_async(&mut cam, 33_333).await.unwrap();
        assert!((min_vts..=max_vts).contains(&vts_30));
        assert_eq!(cam.current_vts(), vts_30);
        assert!((33_200..=33_500).contains(&period_30));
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
