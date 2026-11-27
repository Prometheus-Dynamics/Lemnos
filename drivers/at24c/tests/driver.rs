use std::collections::VecDeque;

use lemnos_driver_at24c::{
    ADDR_MAX, ADDR_MIN, At24c, ChipModel, DEFAULT_ACK_POLL_RETRIES, DEFAULT_ADDRESS, Eeprom,
    MAX_PAGE_SIZE, Status,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, NoAcknowledgeSource, Operation};
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MockErr(ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug)]
struct MockAt24cBus {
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

impl MockAt24cBus {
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

impl ErrorType for MockAt24cBus {
    type Error = MockErr;
}

impl I2c for MockAt24cBus {
    fn transaction(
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
            // Single write: [addr_hi, addr_lo, payload...]
            [Operation::Write(bytes)] => {
                assert!(
                    bytes.len() >= 3,
                    "expected 2-byte address + >= 1 data byte, got {}",
                    bytes.len()
                );
                let start = ((bytes[0] as usize) << 8) | (bytes[1] as usize);
                let payload = &bytes[2..];
                let end = start + payload.len();
                assert!(
                    end <= self.capacity,
                    "write exceeded capacity: start={start}, len={}, capacity={}",
                    payload.len(),
                    self.capacity
                );
                let start_page = start / self.page_size;
                let end_page = (end - 1) / self.page_size;
                assert_eq!(
                    start_page,
                    end_page,
                    "I2C write crossed hardware page boundary (would wrap!): start={start}, len={}, page_size={}",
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
            // Write-read: [addr_hi, addr_lo] then read chunk (or 1-byte ACK probe)
            [Operation::Write(addr_bytes), Operation::Read(read_buf)] => {
                assert_eq!(
                    addr_bytes.len(),
                    2,
                    "AT24C requires 16-bit big-endian word address"
                );
                let start = ((addr_bytes[0] as usize) << 8) | (addr_bytes[1] as usize);
                assert!(
                    start + read_buf.len() <= self.capacity,
                    "read exceeded capacity: start={start}, len={}, capacity={}",
                    read_buf.len(),
                    self.capacity
                );
                read_buf.copy_from_slice(&self.mem[start..start + read_buf.len()]);
                Ok(())
            }
            other => panic!(
                "unexpected I2C operation sequence of length {}",
                other.len()
            ),
        }
    }
}

#[test]
fn validates_hardware_address_range_and_model_getters() {
    assert_eq!(
        At24c::new(
            MockAt24cBus::new(0x4F, ChipModel::At24c256),
            0x4F,
            ChipModel::At24c256
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        At24c::new(
            MockAt24cBus::new(0x58, ChipModel::At24c256),
            0x58,
            ChipModel::At24c256
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    for addr in ADDR_MIN..=ADDR_MAX {
        let dev = At24c::new(
            MockAt24cBus::new(addr, ChipModel::At24c64),
            addr,
            ChipModel::At24c64,
        )
        .unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.model(), ChipModel::At24c64);
        assert_eq!(dev.capacity_bytes(), 8_192);
        assert_eq!(dev.page_size(), 32);
        assert_eq!(dev.ack_poll_retries(), DEFAULT_ACK_POLL_RETRIES);
        let bus = dev.release();
        assert_eq!(bus.tx_count, 0);
    }
}

#[test]
fn unaligned_multipage_write_splits_cleanly_with_ack_polling_and_reads_back() {
    let mut bus = MockAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c64);
    bus.busy_nacks_per_write = 3;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c64);

    let mut payload = [0u8; 100];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(7).wrapping_add(3);
    }

    // Offset 30 on 32-byte pages: chunks of 2, 32, 32, 32, 2 bytes
    dev.write(30, &payload).unwrap();
    assert_eq!(
        dev.bus().write_chunks,
        vec![(30, 2), (32, 32), (64, 32), (96, 32), (128, 2)]
    );
    // 5 page writes * 3 busy NACKs each = 15 NACK retries
    assert_eq!(dev.bus().nack_count, 15);

    // Read back written range and verify untouched sentinel bytes before/after (no wrap corruption!)
    let mut verify = [0u8; 100];
    dev.read(30, &mut verify).unwrap();
    assert_eq!(verify, payload);

    let mut before = [0u8; 30];
    dev.read(0, &mut before).unwrap();
    assert!(before.iter().all(|&b| b == 0xFF));

    let mut after = [0u8; 30];
    dev.read(130, &mut after).unwrap();
    assert!(after.iter().all(|&b| b == 0xFF));
}

#[test]
fn write_with_delay_polls_every_ms_and_times_out_when_stuck_busy() {
    let mut bus = MockAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c64);
    bus.busy_nacks_per_write = 3;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c64);
    let mut delay = MockDelay::new();

    let payload = [0xA5u8; 100];
    dev.write_with_delay(30, &payload, &mut delay).unwrap();
    assert_eq!(
        dev.bus().write_chunks,
        vec![(30, 2), (32, 32), (64, 32), (96, 32), (128, 2)]
    );
    // 5 pages * 3 ms busy each = 15 ms
    assert_eq!(delay.total_ns, 15_000_000);

    // Stuck busy times out after 20 ms
    dev.bus_mut().stuck_busy_after_write = true;
    let before_ns = delay.total_ns;
    assert_eq!(
        dev.write_with_delay(0, &[0x11, 0x22], &mut delay),
        Err(Status::TIMED_OUT)
    );
    assert_eq!(delay.total_ns - before_ns, 20_000_000);
}

#[test]
fn ack_poll_retry_exhaustion_and_poll_ready_and_bus_errors() {
    // 3 NACKs per write with only 3 retries -> exhausts on the 3rd NACK
    let mut bus = MockAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c32);
    bus.busy_nacks_per_write = 3;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c32).with_ack_poll_retries(3);

    assert_eq!(dev.write(0, &[0x42]), Err(Status::TIMED_OUT));
    assert_eq!(dev.bus().nack_count, 3);
    // Device finished its 3rd NACK, so next poll_ready sees ACK
    assert_eq!(dev.poll_ready(), Ok(true));

    // Stuck busy always reports Ok(false) on poll_ready and TIMED_OUT on write
    dev.bus_mut().stuck_busy = true;
    assert_eq!(dev.poll_ready(), Ok(false));
    dev.bus_mut().stuck_busy = false;
    dev.bus_mut().stuck_busy_after_write = true;
    assert_eq!(dev.write(0, &[0x99]), Err(Status::TIMED_OUT));
    dev.bus_mut().stuck_busy = false;
    dev.bus_mut().stuck_busy_after_write = false;

    // Non-NACK error during ACK polling returns immediately without retrying
    dev.bus_mut().busy_nacks_per_write = 0;
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.poll_ready(), Err(Status::BUSY));

    // Non-NACK error injected right after page write (on first poll_ready) fails fast
    dev.bus_mut().tx_count = 0;
    let mut dev = dev.with_ack_poll_retries(50);
    // tx 1: page write succeeds; tx 2: first ACK poll hits Bus error
    dev.bus_mut().fail_queue.clear();
    dev.bus_mut().busy_nacks_per_write = 0;
    assert_eq!(dev.write(16, &[0x12, 0x34]), Ok(()));
    dev.bus_mut().fail_queue.push_back(ErrorKind::Bus);
    assert_eq!(dev.read(16, &mut [0u8; 2]), Err(Status::IO));
}

#[test]
fn at24c512_full_64k_boundary_and_multichunk_read() {
    let bus = MockAt24cBus::new(0x57, ChipModel::At24c512);
    let mut dev = At24c::new(bus, 0x57, ChipModel::At24c512).unwrap();

    // Write 300 bytes ending at exact 65_536 (offset 65_236 -> pages 65236..65280 [44],
    // 65280..65408 [128], 65408..65536 [128])
    let mut data = [0u8; 300];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i & 0xFF) as u8 ^ 0x5A;
    }
    let start = 65_536 - 300;
    dev.write(start, &data).unwrap();
    assert_eq!(
        dev.bus().write_chunks,
        vec![(65_236, 44), (65_280, 128), (65_408, 128)]
    );

    // Multi-chunk read (> MAX_PAGE_SIZE = 128)
    let mut out = [0u8; 300];
    dev.read(start, &mut out).unwrap();
    assert_eq!(out, data);
    assert!(out.len() > MAX_PAGE_SIZE);
}

#[test]
fn out_of_bounds_overflow_and_empty_slices_never_touch_bus() {
    let bus = MockAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c32);
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c32);
    let mut delay = MockDelay::new();
    let mut buf = [0u8; 8];

    // Out-of-bounds and u32::MAX overflow
    assert_eq!(
        dev.read(4_096, &mut buf[..1]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.read(4_090, &mut buf), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.read(u32::MAX, &mut buf), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        dev.read(4_097, &mut buf[..0]),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.write(4_096, &[1]), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.write(4_090, &[0; 8]), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.write(u32::MAX, &[1]), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        dev.write_with_delay(u32::MAX, &[1], &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.write(4_097, &[]), Err(Status::INVALID_ARGUMENT));

    // Valid empty operations succeed without touching the bus
    assert_eq!(dev.read(0, &mut []), Ok(()));
    assert_eq!(dev.read(4_096, &mut []), Ok(()));
    assert_eq!(dev.write(0, &[]), Ok(()));
    assert_eq!(dev.write(4_096, &[]), Ok(()));
    assert_eq!(dev.write_with_delay(0, &[], &mut delay), Ok(()));

    assert_eq!(dev.bus().tx_count, 0);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn polymorphic_dyn_eeprom_dispatch_works() {
    let mut bus = MockAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c128);
    bus.busy_nacks_per_write = 2;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c128);

    let pattern = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
    let mut readback = [0u8; 6];
    {
        let eeprom: &mut dyn Eeprom = &mut dev;
        assert_eq!(eeprom.capacity_bytes(), 16_384);
        assert_eq!(eeprom.page_size(), 64);
        // Cross the 64-byte page boundary (62..68 -> chunks of 2 and 4)
        assert_eq!(eeprom.write(62, &pattern), Ok(()));
        assert_eq!(eeprom.read(62, &mut readback), Ok(()));
        assert_eq!(eeprom.write(16_384, &[0xFF]), Err(Status::INVALID_ARGUMENT));
    }
    assert_eq!(readback, pattern);
    assert_eq!(dev.bus().write_chunks, vec![(62, 2), (64, 4)]);
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockAt24cBus::new(DEFAULT_ADDRESS, ChipModel::At24c256);
    bus.record_writes = false;
    bus.busy_nacks_per_write = 2;
    let mut dev = At24c::with_default_address(bus, ChipModel::At24c256);
    let mut delay = MockDelay::new();
    let payload = [0x5Cu8; 200];
    let mut readback = [0u8; 200];

    let ((), allocs) = allocations(|| {
        assert!(dev.write(60, &payload).is_ok());
        assert!(dev.read(60, &mut readback).is_ok());
        assert!(dev.write_with_delay(300, &payload, &mut delay).is_ok());
        assert_eq!(dev.poll_ready(), Ok(true));
        assert!(Eeprom::write(&mut dev, 120, &payload[..80]).is_ok());
        assert!(Eeprom::read(&mut dev, 120, &mut readback[..80]).is_ok());
    });
    assert_eq!(allocs, 0);
    assert_eq!(readback[..80], payload[..80]);
}
