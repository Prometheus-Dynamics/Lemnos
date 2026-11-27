#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_mcp4725::{
    AsyncDacChannel, CHANNEL_COUNT, DEFAULT_ADDRESS, DeviceStatus, MAX_RAW, Mcp4725, PowerDown,
    Status, cmd,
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
struct MockAsyncMcp4725Bus {
    expected_addr: u8,
    dac_raw: u16,
    dac_pd: PowerDown,
    eeprom_raw: u16,
    eeprom_pd: PowerDown,
    por: bool,
    busy_reads_remaining: u32,
    stuck_busy: bool,
    writes: Vec<Vec<u8>>,
    record_writes: bool,
    tx_count: usize,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncMcp4725Bus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            dac_raw: 0x800,
            dac_pd: PowerDown::Normal,
            eeprom_raw: 0x800,
            eeprom_pd: PowerDown::Normal,
            por: true,
            busy_reads_remaining: 0,
            stuck_busy: false,
            writes: Vec::new(),
            record_writes: true,
            tx_count: 0,
            fail_queue: VecDeque::new(),
        }
    }

    fn status_bytes(&mut self) -> [u8; 5] {
        let ready = if self.stuck_busy {
            false
        } else if self.busy_reads_remaining > 0 {
            self.busy_reads_remaining -= 1;
            false
        } else {
            true
        };
        let b0 = (u8::from(ready) << 7) | (u8::from(self.por) << 6) | ((self.dac_pd as u8) << 1);
        let b1 = ((self.dac_raw >> 4) & 0xFF) as u8;
        let b2 = ((self.dac_raw & 0x0F) << 4) as u8;
        let b3 = ((self.eeprom_pd as u8) << 5) | (((self.eeprom_raw >> 8) & 0x0F) as u8);
        let b4 = (self.eeprom_raw & 0xFF) as u8;
        [b0, b1, b2, b3, b4]
    }
}

impl ErrorType for MockAsyncMcp4725Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncMcp4725Bus {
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
            return Err(MockErr(ErrorKind::Other));
        }
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if self.record_writes {
                        self.writes.push(bytes.to_vec());
                    }
                    match bytes.len() {
                        2 => {
                            assert_eq!(bytes[0] & 0xC0, 0x00);
                            self.dac_pd = PowerDown::from_bits((bytes[0] >> 4) & 0x03);
                            self.dac_raw = (u16::from(bytes[0] & 0x0F) << 8) | u16::from(bytes[1]);
                        }
                        3 => {
                            let command = bytes[0] & 0xE0;
                            let pd = PowerDown::from_bits((bytes[0] >> 1) & 0x03);
                            let raw = (u16::from(bytes[1]) << 4) | (u16::from(bytes[2]) >> 4);
                            match command {
                                cmd::WRITE_DAC => {
                                    self.dac_pd = pd;
                                    self.dac_raw = raw;
                                }
                                cmd::WRITE_DAC_AND_EEPROM => {
                                    self.dac_pd = pd;
                                    self.dac_raw = raw;
                                    self.eeprom_pd = pd;
                                    self.eeprom_raw = raw;
                                }
                                other => panic!("unexpected async MCP4725 command: 0x{other:02X}"),
                            }
                        }
                        other => panic!("unexpected async MCP4725 write length: {other}"),
                    }
                }
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 5);
                    buf.copy_from_slice(&self.status_bytes());
                }
            }
        }
        Ok(())
    }
}

async fn set_mid_scale<D: AsyncDacChannel>(dac: &mut D) -> Result<(), Status> {
    assert_eq!(dac.channel_count(), CHANNEL_COUNT);
    assert_eq!(dac.max_raw(), MAX_RAW);
    dac.set_ratio_u16_async(0, 32_768).await
}

#[test]
fn async_writes_polling_contract_and_errors_work() {
    let mut bus = MockAsyncMcp4725Bus::new(DEFAULT_ADDRESS);
    bus.busy_reads_remaining = 2;
    let mut dev = Mcp4725::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        // Invalid inputs do not touch bus
        assert_eq!(dev.set_raw_async(1, 0).await, Err(Status::INVALID_ARGUMENT));
        assert_eq!(
            dev.set_raw_async(0, MAX_RAW + 1).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_voltage_mv_async(5_001, 5_000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(dev.bus().tx_count, 0);

        // Write EEPROM and poll until ready
        dev.write_eeprom_and_wait_async(0x789, PowerDown::PullDown1k, &mut delay)
            .await
            .unwrap();
        assert_eq!(
            dev.bus().writes.last().unwrap().as_slice(),
            &[0x62, 0x78, 0x90]
        );
        assert_eq!(
            dev.read_status_async().await,
            Ok(DeviceStatus {
                eeprom_ready: true,
                power_on_reset: true,
                dac_power_down: PowerDown::PullDown1k,
                dac_raw: 0x789,
                eeprom_power_down: PowerDown::PullDown1k,
                eeprom_raw: 0x789,
            })
        );

        // Stuck busy times out
        dev.bus_mut().stuck_busy = true;
        assert_eq!(
            dev.write_eeprom_and_wait_async(0x111, PowerDown::Normal, &mut delay)
                .await,
            Err(Status::TIMED_OUT)
        );
        dev.bus_mut().stuck_busy = false;

        // AsyncDacChannel generic dispatch uses 2-byte fast write (2048 = 0x800)
        set_mid_scale(&mut dev).await.unwrap();
        assert_eq!(dev.bus().writes.last().unwrap().as_slice(), &[0x08, 0x00]);

        // Voltage and power-down async helpers
        dev.set_voltage_mv_async(3_300, 3_300).await.unwrap();
        assert_eq!(dev.bus().writes.last().unwrap().as_slice(), &[0x0F, 0xFF]);

        dev.power_down_async(PowerDown::PullDown100k).await.unwrap();
        assert_eq!(dev.bus().writes.last().unwrap().as_slice(), &[0x20, 0x00]);

        // Bus error propagation
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.set_raw_async(0, 42).await, Err(Status::BUSY));
        assert_eq!(dev.set_raw_async(0, 42).await, Ok(()));
    });

    // 2 ms busy polling + 60 ms timeout polling = 62 ms
    assert_eq!(delay.total_ns, 62_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = MockAsyncMcp4725Bus::new(DEFAULT_ADDRESS);
    bus.record_writes = false;
    let mut dev = Mcp4725::with_default_address(bus);
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.write_fast_async(1_024, PowerDown::Normal).await.is_ok());
            assert!(
                dev.write_dac_async(2_048, PowerDown::PullDown1k)
                    .await
                    .is_ok()
            );
            assert!(
                dev.write_eeprom_and_wait_async(4_095, PowerDown::Normal, &mut delay)
                    .await
                    .is_ok()
            );
            assert!(dev.set_voltage_mv_async(1_650, 3_300).await.is_ok());
            assert!(dev.power_down_async(PowerDown::PullDown500k).await.is_ok());
            assert!(dev.read_status_async().await.is_ok());
            assert!(
                AsyncDacChannel::set_raw_async(&mut dev, 0, 512)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncDacChannel::set_ratio_u16_async(&mut dev, 0, 32_768)
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
}
