#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_sht3x::{
    ADDR_LOW, AsyncHumiditySensor, AsyncTempSensor, HumiditySample, PeriodicRate, Repeatability,
    Sht3x, Status, cmd, crc8,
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
struct MockAsyncShtBus {
    expected_addr: u8,
    writes: Vec<u16>,
    record_writes: bool,
    read_reply: [u8; 6],
    status_reply: [u8; 3],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncShtBus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            writes: Vec::new(),
            record_writes: true,
            read_reply: encode_measurement(26_214, 32_768),
            status_reply: encode_status(0x2010),
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncShtBus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncShtBus {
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
                    assert_eq!(bytes.len(), 2);
                    let word = u16::from_be_bytes([bytes[0], bytes[1]]);
                    if self.record_writes {
                        self.writes.push(word);
                    }
                }
                Operation::Read(buf) => match buf.len() {
                    3 => buf.copy_from_slice(&self.status_reply),
                    6 => buf.copy_from_slice(&self.read_reply),
                    other => panic!("unexpected SHT3x async read length: {other}"),
                },
            }
        }
        Ok(())
    }
}

fn encode_measurement(raw_t: u16, raw_rh: u16) -> [u8; 6] {
    let t = raw_t.to_be_bytes();
    let rh = raw_rh.to_be_bytes();
    [t[0], t[1], crc8(&t), rh[0], rh[1], crc8(&rh)]
}

fn encode_status(status: u16) -> [u8; 3] {
    let s = status.to_be_bytes();
    [s[0], s[1], crc8(&s)]
}

async fn read_both<S: AsyncHumiditySensor + AsyncTempSensor>(
    sensor: &mut S,
) -> (HumiditySample, i16) {
    let hum = sensor.read_humidity_fixed_async().await.unwrap();
    let temp = sensor.read_temp_c_x100_async().await.unwrap();
    (hum, temp)
}

#[test]
fn async_lifecycle_crc_and_traits() {
    let mut bus = MockAsyncShtBus::new(ADDR_LOW);
    bus.read_reply = encode_measurement(25_634, 40_107);
    let mut dev = Sht3x::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        let st = dev.read_status_async().await.unwrap();
        assert!(st.heater_on());
        assert!(st.reset_detected());
        dev.clear_status_async().await.unwrap();
        dev.set_heater_async(true).await.unwrap();
        dev.set_heater_async(false).await.unwrap();
        dev.soft_reset_async(&mut delay).await.unwrap();

        let single = dev
            .measure_single_shot_async(Repeatability::Medium, &mut delay)
            .await
            .unwrap();
        assert_eq!(
            single,
            HumiditySample {
                rh_pct_x100: 6_120,
                temp_c_x100: 2_345,
            }
        );

        dev.start_periodic_async(PeriodicRate::Mps10, Repeatability::Low)
            .await
            .unwrap();
        let (hum, temp) = read_both(&mut dev).await;
        assert_eq!(hum, single);
        assert_eq!(temp, 2_345);
        dev.stop_periodic_async().await.unwrap();

        // Bus error & bad CRC handling
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_humidity_fixed_async().await, Err(Status::BUSY));

        dev.bus_mut().read_reply[5] ^= 0x01;
        assert_eq!(dev.read_humidity_fixed_async().await, Err(Status::IO));
    });

    assert_eq!(delay.total_ns, (2 + 6) * 1_000_000);
    assert_eq!(
        dev.bus().writes,
        vec![
            cmd::READ_STATUS,
            cmd::CLEAR_STATUS,
            cmd::HEATER_ENABLE,
            cmd::HEATER_DISABLE,
            cmd::SOFT_RESET,
            cmd::SINGLE_NO_STRETCH_MED,
            0x272A, // 10 mps low
            cmd::FETCH_DATA,
            cmd::FETCH_DATA,
            cmd::BREAK,
            cmd::SINGLE_STRETCH_LOW,
        ]
    );
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = MockAsyncShtBus::new(ADDR_LOW);
    bus.record_writes = false;
    let mut dev = Sht3x::with_default_address(bus);
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.read_status_async().await.is_ok());
            assert!(dev.set_heater_async(true).await.is_ok());
            assert!(
                dev.measure_single_shot_async(Repeatability::High, &mut delay)
                    .await
                    .is_ok()
            );
            assert!(
                dev.start_periodic_async(PeriodicRate::Mps1, Repeatability::High)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncHumiditySensor::read_humidity_fixed_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(dev.stop_periodic_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
