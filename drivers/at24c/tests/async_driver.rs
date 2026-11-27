#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_at24c::{AsyncEeprom, At24c, ChipModel, DEFAULT_ADDRESS, Status};
use lemnos_hal::asynch::i2c::{
    Error, ErrorKind, ErrorType, I2c as AsyncI2c, NoAcknowledgeSource, Operation,
};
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
struct MockAsyncAt24cBus {
    expected_addr: u8,
    capacity: usize,
    page_size: usize,
    mem: Box<[u8; 65_536]>,
    busy_nacks_per_write: u32,
    busy_nacks_remaining: u32,
    stuck_busy: bool,
    stuck_busy_after_write: bool,
    nack_count: u32,
    tx_count: usize,
    record_writes: bool,
    write_chunks: Vec<(u16, usize)>,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncAt24cBus {
    fn new(addr: u8, model: ChipModel) -> Self {
        Self {
            expected_addr: addr,
            capacity: model.capacity_bytes() as usize,
            page_size: model.page_size(),
            mem: Box::new([0xFF; 65_536]),
            busy_nacks_per_write: 0,
            busy_nacks_remaining: 0,
            stuck_busy: false,
            stuck_busy_after_write: false,
            nack_count: 0,
            tx_count: 0,
            record_writes: true,
            write_chunks: Vec::new(),
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncAt24cBus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncAt24cBus {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.tx_count += 1;
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::NoAcknowledge(
                NoAcknowledgeSource::Address,
            )));
        }
        if self.stuck_busy {
            self.nack_count += 1;
            return Err(MockErr(ErrorKind::NoAcknowledge(
                NoAcknowledgeSource::Address,
            )));
        }
        if self.busy_nacks_remaining > 0 {
            self.busy_nacks_remaining -= 1;
            self.nack_count += 1;
            return Err(MockErr(ErrorKind::NoAcknowledge(
                NoAcknowledgeSource::Address,
            )));
        }

        match operations {
            [Operation::Write(bytes)] => {
                assert!(
                    bytes.len() >= 3,
                    "expected 2-byte address + >= 1 data byte, got {}",
                    bytes.len()
                );
                let start = ((bytes[0] as usize) << 8) | (bytes[1] as usize);
                let payload = &bytes[2..];
                let end = start + payload.len();
                assert!(end <= self.capacity, "async write exceeded capacity");
                let start_page = start / self.page_size;
                let end_page = (end - 1) / self.page_size;
                assert_eq!(
                    start_page,
                    end_page,
                    "async I2C write crossed hardware page boundary: start={start}, len={}, page_size={}",
                    payload.len(),
                    self.page_size
                );
                if self.record_writes {
                    self.write_chunks.push((start as u16, payload.len()));
                }
                self.mem[start..end].copy_from_slice(payload);
                if self.stuck_busy_after_write {
                    self.stuck_busy = true;
                } else {
                    self.busy_nacks_remaining = self.busy_nacks_per_write;
                }
                Ok(())
            }
            [Operation::Write(addr_bytes), Operation::Read(read_buf)] => {
                assert_eq!(addr_bytes.len(), 2);
                let start = ((addr_bytes[0] as usize) << 8) | (addr_bytes[1] as usize);
                assert!(start + read_buf.len() <= self.capacity);
                read_buf.copy_from_slice(&self.mem[start..start + read_buf.len()]);
                Ok(())
            }
            other => panic!(
                "unexpected async I2C operation sequence of length {}",
                other.len()
            ),
        }
    }
}

async fn roundtrip_via_contract<E: AsyncEeprom>(
    eeprom: &mut E,
    offset: u32,
    data: &[u8],
    out: &mut [u8],
) -> Result<(), Status> {
    assert_eq!(eeprom.capacity_bytes(), 8_192);
    assert_eq!(eeprom.page_size(), 32);
    eeprom.write_async(offset, data).await?;
    eeprom.read_async(offset, out).await
}

#[test]
fn async_multipage_writes_ack_polling_contract_and_errors_work() {
    let mut bus = MockAsyncAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c64);
    bus.busy_nacks_per_write = 3;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c64);
    let mut delay = MockDelay::new();

    let mut payload = [0u8; 100];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(13).wrapping_add(5);
    }
    let mut readback = [0u8; 100];

    block_on(async {
        // Out-of-bounds and empty operations do not touch bus
        assert_eq!(
            dev.read_async(u32::MAX, &mut readback).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.write_async(8_192, &[0xAA]).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(dev.read_async(0, &mut []).await, Ok(()));
        assert_eq!(dev.write_async(0, &[]).await, Ok(()));
        assert_eq!(dev.bus().tx_count, 0);

        // Generic AsyncEeprom roundtrip across 5 hardware pages (2, 32, 32, 32, 2)
        roundtrip_via_contract(&mut dev, 30, &payload, &mut readback)
            .await
            .unwrap();
        assert_eq!(readback, payload);
        assert_eq!(
            dev.bus().write_chunks,
            vec![(30, 2), (32, 32), (64, 32), (96, 32), (128, 2)]
        );
        assert_eq!(dev.bus().nack_count, 15);

        // Async delay-paced write: 2 pages * 3 ms = 6 ms
        dev.write_with_delay_async(254, &[0xCC; 4], &mut delay)
            .await
            .unwrap();
        assert_eq!(delay.total_ns, 6_000_000);

        // Stuck busy times out after 20 ms
        dev.bus_mut().stuck_busy_after_write = true;
        assert_eq!(
            dev.write_with_delay_async(0, &[0x01], &mut delay).await,
            Err(Status::TIMED_OUT)
        );
        assert_eq!(delay.total_ns, 26_000_000);
        assert_eq!(dev.poll_ready_async().await, Ok(false));

        dev.bus_mut().stuck_busy = false;
        dev.bus_mut().stuck_busy_after_write = false;
        assert_eq!(dev.poll_ready_async().await, Ok(true));

        // Non-NACK bus error propagates without retry
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.poll_ready_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = MockAsyncAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c256);
    bus.record_writes = false;
    bus.busy_nacks_per_write = 2;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c256);
    let mut delay = MockDelay::new();
    let payload = [0x3Du8; 200];
    let mut readback = [0u8; 200];

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.write_async(60, &payload).await.is_ok());
            assert!(dev.read_async(60, &mut readback).await.is_ok());
            assert!(
                dev.write_with_delay_async(300, &payload, &mut delay)
                    .await
                    .is_ok()
            );
            assert_eq!(dev.poll_ready_async().await, Ok(true));
            assert!(
                AsyncEeprom::write_async(&mut dev, 120, &payload[..80])
                    .await
                    .is_ok()
            );
            assert!(
                AsyncEeprom::read_async(&mut dev, 120, &mut readback[..80])
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
    assert_eq!(readback[..80], payload[..80]);
}
