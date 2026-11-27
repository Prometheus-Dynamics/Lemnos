#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ssd1306::{
    ADDR_LOW, AddressingMode, CTRL_CMD_STREAM, CTRL_DATA_STREAM, DirtyPages, DisplayConfig,
    DisplaySize, Ssd1306, Status, cmd,
};
use lemnos_hal::asynch::i2c::{Error, ErrorKind, ErrorType, I2c as AsyncI2c, Operation};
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
struct MockAsyncOledBus {
    expected_addr: u8,
    packets: Vec<Vec<u8>>,
    record: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncOledBus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            packets: Vec::new(),
            record: true,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncOledBus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncOledBus {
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
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if self.record {
                        self.packets.push(bytes.to_vec());
                    }
                }
                Operation::Read(_) => panic!("SSD1306 async driver never issues I2C reads"),
            }
        }
        Ok(())
    }
}

#[test]
fn async_init_blits_dirty_pages_and_errors() {
    let mut dev =
        Ssd1306::with_default_address(MockAsyncOledBus::new(ADDR_LOW), DisplaySize::Size128x64);
    let fb = [0x3Cu8; DisplaySize::Size128x64.buffer_len()];
    let mut dirty = DirtyPages::new();

    block_on(async {
        dev.init_async(DisplayConfig::default()).await.unwrap();
        dev.set_contrast_async(0x99).await.unwrap();
        dev.set_inverted_async(true).await.unwrap();
        dev.set_flip_async(true, true).await.unwrap();
        dev.set_display_on_async(false).await.unwrap();
        dev.set_display_on_async(true).await.unwrap();

        dev.bus_mut().packets.clear();
        dirty.mark_page(1);
        dirty.mark_page(6);
        dev.write_dirty_pages_async(&fb, &mut dirty).await.unwrap();
        assert!(!dirty.is_dirty());
        // Horizontal mode: 2 dirty pages -> 2 * (window cmd + 129-byte data packet) = 4 packets
        assert_eq!(dev.bus().packets.len(), 4);
        assert_eq!(
            dev.bus().packets[0],
            vec![
                CTRL_CMD_STREAM,
                cmd::SET_COLUMN_ADDR,
                0,
                127,
                cmd::SET_PAGE_ADDR,
                1,
                1
            ]
        );
        assert_eq!(dev.bus().packets[1][0], CTRL_DATA_STREAM);
        assert_eq!(dev.bus().packets[1].len(), 129);
        assert_eq!(
            dev.bus().packets[2],
            vec![
                CTRL_CMD_STREAM,
                cmd::SET_COLUMN_ADDR,
                0,
                127,
                cmd::SET_PAGE_ADDR,
                6,
                6
            ]
        );

        dev.set_addressing_mode_async(AddressingMode::Page)
            .await
            .unwrap();
        dev.write_framebuffer_async(&fb).await.unwrap();
        dev.clear_display_async().await.unwrap();

        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.set_contrast_async(0x10).await, Err(Status::BUSY));
        assert_eq!(
            dev.write_window_async(0, 127, 0, 8, &[0; 1152]).await,
            Err(Status::INVALID_ARGUMENT)
        );
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = MockAsyncOledBus::new(ADDR_LOW);
    bus.record = false;
    let mut dev = Ssd1306::with_default_address(bus, DisplaySize::Size128x64);
    let fb = [0xFFu8; DisplaySize::Size128x64.buffer_len()];
    let mut dirty = DirtyPages::new();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.init_async(DisplayConfig::default()).await.is_ok());
            assert!(dev.set_contrast_async(0x80).await.is_ok());
            assert!(dev.write_window_async(0, 7, 0, 0, &[0xAA; 8]).await.is_ok());
            assert!(dev.write_page_async(2, 0, &[0x55; 16]).await.is_ok());
            assert!(dev.write_framebuffer_async(&fb).await.is_ok());
            dirty.mark_page(0);
            dirty.mark_page(7);
            assert!(dev.write_dirty_pages_async(&fb, &mut dirty).await.is_ok());
            assert!(dev.clear_display_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
