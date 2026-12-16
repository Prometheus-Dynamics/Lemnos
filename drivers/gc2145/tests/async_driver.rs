#![cfg(feature = "async")]

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use lemnos_driver_gc2145::{
    AsyncCameraControl, CHIP_ID, CHIP_ID_HIGH, CHIP_ID_LOW, DEFAULT_ADDR, Gc2145, Mode, OutputBus,
    PixelFormat, SensorConfig, bits, reg,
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

struct AsyncMockGc2145I2c {
    pages: [[u8; 256]; 4],
    active_page: usize,
}

impl AsyncMockGc2145I2c {
    fn new() -> Self {
        let mut s = Self {
            pages: [[0u8; 256]; 4],
            active_page: 0,
        };
        s.pages[0][reg::CHIP_ID_H as usize] = CHIP_ID_HIGH;
        s.pages[0][reg::CHIP_ID_L as usize] = CHIP_ID_LOW;
        s
    }
}

impl ErrorType for AsyncMockGc2145I2c {
    type Error = ErrorKind;
}

impl AsyncI2c for AsyncMockGc2145I2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        if address != DEFAULT_ADDR {
            return Err(ErrorKind::Nack);
        }
        let mut reg_ptr: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.len() == 1 {
                        reg_ptr = Some(bytes[0]);
                    } else if bytes.len() >= 2 {
                        let (addr, val) = (bytes[0], bytes[1]);
                        if addr == reg::PAGE_SELECT {
                            if (val & bits::SOFT_RESET) != 0 {
                                self.active_page = 0;
                            } else {
                                self.active_page = (val & 0x03) as usize;
                            }
                        } else {
                            self.pages[self.active_page][addr as usize] = val;
                        }
                        reg_ptr = Some(addr);
                    }
                }
                Operation::Read(buf) => {
                    let addr = reg_ptr.unwrap_or(0);
                    for slot in buf.iter_mut() {
                        *slot = if addr == reg::PAGE_SELECT {
                            self.active_page as u8
                        } else {
                            self.pages[self.active_page][addr as usize]
                        };
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn async_init_modes_and_camera_control_match_sync() {
    let mut cam = Gc2145::with_default_address(AsyncMockGc2145I2c::new());
    let mut delay = AsyncNoopDelay;

    block_on(async {
        let cfg = SensorConfig {
            mode: Mode::Svga800x600,
            format: PixelFormat::Rgb565,
            bus: OutputBus::Mipi2Lane,
            hflip: false,
            vflip: true,
            colorbar: false,
        };
        let id = cam.init_async(&cfg, &mut delay).await.unwrap();
        assert_eq!(id, CHIP_ID);
        assert_eq!(cam.mode(), Mode::Svga800x600);
        assert_eq!(cam.format(), PixelFormat::Rgb565);

        AsyncCameraControl::stream_on_async(&mut cam).await.unwrap();
        let lines = AsyncCameraControl::set_exposure_us_async(&mut cam, 12_000)
            .await
            .unwrap();
        assert_eq!(cam.read_exposure_lines_async().await.unwrap() as u32, lines);

        let code = AsyncCameraControl::set_gain_q8_async(&mut cam, 512)
            .await
            .unwrap();
        assert_eq!(code, 0x80);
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
    let mut cam = Gc2145::with_default_address(AsyncMockGc2145I2c::new());
    let mut delay = AsyncNoopDelay;
    block_on(async {
        cam.init_async(&SensorConfig::new(), &mut delay)
            .await
            .unwrap();
    });

    let ((), allocs) = allocations(|| {
        block_on(async {
            AsyncCameraControl::stream_on_async(&mut cam).await.unwrap();
            let _ = AsyncCameraControl::set_exposure_us_async(&mut cam, 5_000)
                .await
                .unwrap();
            let _ = AsyncCameraControl::set_gain_q8_async(&mut cam, 300)
                .await
                .unwrap();
            let _ = AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 300)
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
    use lemnos_driver_gc2145::{EXPOSURE_MARGIN, MIN_EXPOSURE_LINES};

    let mut cam = Gc2145::with_default_address(AsyncMockGc2145I2c::new());
    let mut delay = AsyncNoopDelay;

    block_on(async {
        let cfg = SensorConfig {
            mode: Mode::Uxga1600x1200,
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
        "async GC2145 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_gc2145::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let mut cam = Gc2145::with_default_address(AsyncMockGc2145I2c::new());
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
    use lemnos_driver_gc2145::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Gc2145::with_default_address(AsyncMockGc2145I2c::new());
    let mut delay = AsyncNoopDelay;
    block_on(async {
        cam.init_async(&SensorConfig::new(), &mut delay)
            .await
            .unwrap();
        let (vts_20, period_20) = dial_period_async(&mut cam, 50_000).await.unwrap();
        assert_eq!(cam.current_vts(), vts_20);
        assert!((49_800..=50_200).contains(&period_20));
    });

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 40_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
