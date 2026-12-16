#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ads1115::{
    ADDR_GND, AdcSample, Ads1115, AdsConfig, AsyncAdcChannel, DataRate, Gain, Mux, OperatingMode,
    Status, reg,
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
struct MockAsyncAdsBus {
    expected_addr: u8,
    regs: [u16; 4],
    busy_reads_remaining: u32,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncAdsBus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            regs: [16_000u16, 0x8583, 0x8000, 0x7FFF],
            busy_reads_remaining: 0,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncAdsBus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncAdsBus {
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
                        self.regs[bytes[0] as usize] = u16::from_be_bytes([bytes[1], bytes[2]]);
                    }
                    other => panic!("unexpected async ADS1115 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("pointer must precede read");
                    let mut val = self.regs[ptr as usize];
                    if ptr == reg::CONFIG {
                        if self.busy_reads_remaining > 0 {
                            self.busy_reads_remaining -= 1;
                            val &= !reg::CONFIG_OS;
                        } else {
                            val |= reg::CONFIG_OS;
                        }
                    }
                    buf.copy_from_slice(&val.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

async fn read_mv_generic<A: AsyncAdcChannel>(adc: &mut A, ch: u8) -> i32 {
    adc.read_mv_async(ch).await.unwrap()
}

#[test]
fn async_single_shot_and_contract_work() {
    let mut bus = MockAsyncAdsBus::new(ADDR_GND);
    bus.busy_reads_remaining = 1;
    let mut dev = Ads1115::with_default_address(bus).with_config(AdsConfig {
        mux: Mux::Single0,
        gain: Gain::Fs4_096V,
        mode: OperatingMode::SingleShot,
        data_rate: DataRate::Sps860,
        enable_alert_rdy: false,
    });
    let mut delay = MockDelay::new();

    block_on(async {
        let s = dev
            .read_single_shot_async(Mux::Single2, &mut delay)
            .await
            .unwrap();
        assert_eq!(
            s,
            AdcSample {
                raw: 16_000,
                voltage_uv: 2_000_000,
            }
        );
        assert_eq!(read_mv_generic(&mut dev, 1).await, 2_000);
        assert_eq!(
            dev.read_adc_fixed_async(4).await,
            Err(Status::INVALID_ARGUMENT)
        );

        dev.enable_conversion_ready_pin_async().await.unwrap();
        assert_eq!(dev.bus().regs[reg::HI_THRESH as usize], 0x8000);

        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_adc_fixed_async(0).await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, (1_163 + 1_000) * 1_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut dev = Ads1115::with_default_address(MockAsyncAdsBus::new(ADDR_GND));
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(
                dev.read_single_shot_async(Mux::Single0, &mut delay)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncAdcChannel::read_adc_fixed_async(&mut dev, 2)
                    .await
                    .is_ok()
            );
            assert!(AsyncAdcChannel::read_mv_async(&mut dev, 3).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
