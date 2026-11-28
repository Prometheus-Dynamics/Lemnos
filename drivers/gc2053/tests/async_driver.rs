#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_contract_camera_sensor::AsyncCameraControl;
use lemnos_driver_gc2053::{
    CHIP_ID, DEFAULT_ADDRESS, Gc2053, Mode, Page, RegVal, Status, TestPattern, reg,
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
struct MockAsyncGc2053Bus {
    expected_addr: u8,
    page: usize,
    pages: [[u8; 256]; 4],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncGc2053Bus {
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

impl ErrorType for MockAsyncGc2053Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncGc2053Bus {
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
                    other => panic!("unexpected async GC2053 write length: {other}"),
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
    let lines = cam.set_exposure_us_async(20_000).await?;
    let gain = cam.set_gain_q8_async(1_152).await?;
    let fps = cam.set_frame_rate_hz_x10_async(150).await?;
    cam.set_hflip_async(true).await?;
    cam.set_vflip_async(true).await?;
    cam.stream_off_async().await?;
    Ok((lines, gain, fps))
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let mut cam = Gc2053::with_default_address(MockAsyncGc2053Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.probe_async().await.unwrap(), CHIP_ID);
        cam.configure_mode_async(Mode::Fhd1920x1080Fps30, &mut delay)
            .await
            .unwrap();
        let (lines, gain, fps) = drive_contract(&mut cam).await.unwrap();
        assert_eq!(lines, 675);
        assert_eq!(gain, 1_152);
        assert_eq!(fps, 150);

        cam.set_test_pattern_async(TestPattern::ColorBars)
            .await
            .unwrap();
        assert_eq!(cam.bus().reg(Page::P1, reg::P1_TEST_PATTERN), 0x11);
        cam.set_test_pattern_async(TestPattern::FadeColorBars)
            .await
            .unwrap();
        assert_eq!(cam.bus().reg(Page::P1, reg::P1_TEST_PATTERN), 0x12);

        let custom = [RegVal::new(Page::P2, 0x14, 0x3C), RegVal::p0(0x41, 0x04)];
        cam.init_with_table_async(&custom, Mode::Hd1280x720Fps60.info(), &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.bus().reg(Page::P2, 0x14), 0x3C);

        cam.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(cam.set_hflip_async(false).await, Err(Status::BUSY));
        assert!(cam.hflip());
    });
    assert_eq!(delay.total_ns, 20_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut cam = Gc2053::with_default_address(MockAsyncGc2053Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Fhd1920x1080Fps30, &mut delay)
            .await
            .unwrap();
    });

    let (res, allocs) = allocations(|| {
        block_on(async {
            cam.stream_on_async().await?;
            cam.set_exposure_us_async(20_000).await?;
            cam.set_gain_q8_async(1_152).await?;
            cam.set_frame_rate_hz_x10_async(150).await?;
            cam.set_hflip_async(true).await?;
            cam.set_vflip_async(false).await?;
            cam.set_test_pattern_async(TestPattern::ColorBars).await?;
            cam.set_test_pattern_async(TestPattern::Disabled).await?;
            cam.stream_off_async().await
        })
    });
    res.unwrap();
    assert_eq!(allocs, 0);
}
