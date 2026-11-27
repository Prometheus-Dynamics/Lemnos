#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_veml7700::{
    AsyncAmbientLight, DEFAULT_ADDRESS, Gain, IntegrationTime, LightSample, PowerSaving,
    SensorConfig, Status, Veml7700, reg,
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
struct MockAsyncVemlBus {
    expected_addr: u8,
    regs: [u16; 8],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncVemlBus {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 8];
        regs[reg::ALS as usize] = 500;
        regs[reg::WHITE as usize] = 700;
        regs[reg::ALS_INT as usize] = reg::INT_TH_LOW;
        regs[reg::ID as usize] = 0xC481;
        Self {
            expected_addr: addr,
            regs,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncVemlBus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncVemlBus {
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
                        self.regs[bytes[0] as usize] = u16::from_le_bytes([bytes[1], bytes[2]]);
                    }
                    other => panic!("unexpected async VEML7700 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("command code must precede read");
                    buf.copy_from_slice(&self.regs[ptr as usize].to_le_bytes());
                }
            }
        }
        Ok(())
    }
}

async fn read_generic<L: AsyncAmbientLight>(sensor: &mut L) -> (LightSample, u32) {
    let s = sensor.read_light_fixed_async().await.unwrap();
    let m = sensor.read_millilux_async().await.unwrap();
    (s, m)
}

#[test]
fn async_lifecycle_and_contract_work() {
    let mut dev = Veml7700::with_default_address(MockAsyncVemlBus::new(DEFAULT_ADDRESS));

    block_on(async {
        dev.init_async(SensorConfig {
            gain: Gain::X2,
            integration_time: IntegrationTime::It800ms,
            power_saving: PowerSaving::Mode3,
            ..SensorConfig::default()
        })
        .await
        .unwrap();
        assert_eq!(dev.bus().regs[reg::POWER_SAVING as usize], 0x0005);

        // 500 * 3.6 mlux = 1_800 mlux
        let (sample, mlux) = read_generic(&mut dev).await;
        assert_eq!(
            sample,
            LightSample {
                millilux: 1_800,
                white_raw: Some(700),
            }
        );
        assert_eq!(mlux, 1_800);

        let intr = dev.read_interrupt_status_async().await.unwrap();
        assert!(intr.low_threshold());
        assert!(!intr.high_threshold());

        assert_eq!(
            dev.set_thresholds_async(20, 10).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_light_fixed_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut dev = Veml7700::with_default_address(MockAsyncVemlBus::new(DEFAULT_ADDRESS));

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.init_async(SensorConfig::default()).await.is_ok());
            assert!(
                AsyncAmbientLight::read_light_fixed_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncAmbientLight::read_millilux_async(&mut dev)
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
}
