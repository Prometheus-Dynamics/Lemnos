#![cfg(feature = "async")]

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use lemnos_driver_ov3660::{
    AsyncCameraControl, CHIP_ID, CHIP_ID_HIGH, CHIP_ID_LOW, DEFAULT_ADDR, Mode, OutputBus, Ov3660,
    PixelFormat, SensorConfig, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::asynch::delay::DelayNs as AsyncDelayNs;
use lemnos_hal::asynch::i2c::I2c as AsyncI2c;
use lemnos_hal::i2c::{ErrorType, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = core::pin::pin!(fut);
    loop {
        if let Poll::Ready(val) = Pin::as_mut(&mut fut).poll(&mut cx) {
            return val;
        }
    }
}

struct AsyncNoopDelay;
impl AsyncDelayNs for AsyncNoopDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}

struct AsyncMockOv3660I2c {
    regs: [(u16, u8); 64],
    count: usize,
}

impl AsyncMockOv3660I2c {
    fn new() -> Self {
        let mut s = Self {
            regs: [(0, 0); 64],
            count: 0,
        };
        s.write_reg(reg::CHIP_ID_H, CHIP_ID_HIGH);
        s.write_reg(reg::CHIP_ID_L, CHIP_ID_LOW);
        s
    }

    fn write_reg(&mut self, addr: u16, val: u8) {
        for &mut (reg, ref mut slot) in &mut self.regs[..self.count] {
            if reg == addr {
                *slot = val;
                return;
            }
        }
        assert!(self.count < self.regs.len());
        self.regs[self.count] = (addr, val);
        self.count += 1;
    }

    fn read_reg(&self, addr: u16) -> u8 {
        for &(reg, val) in &self.regs[..self.count] {
            if reg == addr {
                return val;
            }
        }
        0
    }
}

impl ErrorType for AsyncMockOv3660I2c {
    type Error = ErrorKind;
}

impl AsyncI2c for AsyncMockOv3660I2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        if address != DEFAULT_ADDR {
            return Err(ErrorKind::Nack);
        }
        let mut reg_ptr: Option<u16> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.len() == 2 {
                        reg_ptr = Some(u16::from_be_bytes([bytes[0], bytes[1]]));
                    } else if bytes.len() >= 3 {
                        let addr = u16::from_be_bytes([bytes[0], bytes[1]]);
                        self.write_reg(addr, bytes[2]);
                        reg_ptr = Some(addr);
                    }
                }
                Operation::Read(buf) => {
                    let addr = reg_ptr.unwrap_or(0);
                    for (idx, slot) in buf.iter_mut().enumerate() {
                        *slot = self.read_reg(addr.wrapping_add(idx as u16));
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn async_init_modes_and_camera_control_match_sync() {
    let mut cam = Ov3660::with_default_address(AsyncMockOv3660I2c::new());
    let mut delay = AsyncNoopDelay;

    block_on(async {
        let cfg = SensorConfig {
            mode: Mode::Xga1024x768,
            format: PixelFormat::Uyvy,
            bus: OutputBus::Mipi1Lane,
            hflip: false,
            vflip: true,
            colorbar: false,
        };
        let id = cam.init_async(&cfg, &mut delay).await.unwrap();
        assert_eq!(id, CHIP_ID);
        assert_eq!(cam.mode(), Mode::Xga1024x768);
        assert_eq!(cam.format(), PixelFormat::Uyvy);

        AsyncCameraControl::stream_on_async(&mut cam).await.unwrap();
        let lines = AsyncCameraControl::set_exposure_us_async(&mut cam, 12_000)
            .await
            .unwrap();
        assert_eq!(cam.read_exposure_lines_async().await.unwrap() as u32, lines);

        let code = AsyncCameraControl::set_gain_q8_async(&mut cam, 512)
            .await
            .unwrap();
        assert_eq!(code, 0x0020);
        assert_eq!(cam.read_gain_q8_async().await.unwrap(), 512);

        let fps = AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 200)
            .await
            .unwrap();
        assert!((195..=205).contains(&fps));

        AsyncCameraControl::set_hflip_async(&mut cam, true)
            .await
            .unwrap();
        assert_eq!(cam.read_flips_async().await.unwrap(), (true, true));
        cam.set_colorbar_async(true).await.unwrap();
        AsyncCameraControl::stream_off_async(&mut cam)
            .await
            .unwrap();
    });
}

#[test]
fn async_steady_state_controls_allocate_nothing() {
    let mut cam = Ov3660::with_default_address(AsyncMockOv3660I2c::new());
    let mut delay = AsyncNoopDelay;
    block_on(async {
        cam.init_async(&SensorConfig::new(), &mut delay)
            .await
            .unwrap();
    });

    let ((), allocs) = allocations(|| {
        block_on(async {
            AsyncCameraControl::stream_on_async(&mut cam).await.unwrap();
            let _ = AsyncCameraControl::set_exposure_us_async(&mut cam, 6_000)
                .await
                .unwrap();
            let _ = AsyncCameraControl::set_gain_q8_async(&mut cam, 384)
                .await
                .unwrap();
            let _ = AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 250)
                .await
                .unwrap();
            AsyncCameraControl::set_hflip_async(&mut cam, true)
                .await
                .unwrap();
            let _ = cam.read_exposure_us_async().await.unwrap();
            AsyncCameraControl::stream_off_async(&mut cam)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_enforces_headroom_and_allocates_nothing() {
    use lemnos_driver_ov3660::{EXPOSURE_MARGIN, MIN_EXPOSURE_LINES};

    let mut cam = Ov3660::with_default_address(AsyncMockOv3660I2c::new());
    let mut delay = AsyncNoopDelay;

    block_on(async {
        let cfg = SensorConfig {
            mode: Mode::Qxga2048x1536,
            ..SensorConfig::new()
        };
        cam.init_async(&cfg, &mut delay).await.unwrap();

        let period_us = cam.frame_period_us();
        assert!(period_us > 66_000);
        let max_us = cam.max_exposure_us(1_000);
        assert!(max_us <= period_us - 1_000);

        let lines = cam
            .set_budget_capped_exposure_us_async(100_000, 1_000)
            .await
            .unwrap();
        assert!(lines <= cam.vts() - EXPOSURE_MARGIN);
        assert_eq!(cam.read_exposure_lines_async().await.unwrap(), lines);
        assert!(cam.read_exposure_us_async().await.unwrap() <= period_us - 1_000);

        assert_eq!(
            cam.set_budget_capped_exposure_us_async(10_000, period_us + 100)
                .await,
            Ok(MIN_EXPOSURE_LINES)
        );
    });

    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_budget_capped_exposure_us_async(80_000, 500)
                .await
                .unwrap();
        });
    });
    assert_eq!(
        allocs, 0,
        "async OV3660 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov3660::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Ov3660::with_default_address(AsyncMockOv3660I2c::new());
    let mut delay = AsyncNoopDelay;
    block_on(async {
        cam.init_async(&SensorConfig::new(), &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 100_000, 1_000).await;
        assert!(max_us <= frame_us - 1_000);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 100_000, 1_000).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_core::Status;
    use lemnos_driver_ov3660::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov3660::with_default_address(AsyncMockOv3660I2c::new());
    let mut delay = AsyncNoopDelay;
    block_on(async {
        cam.init_async(&SensorConfig::new(), &mut delay)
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
