#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_tmp117::{
    ADDR_GND, AsyncTempSensor, Averaging, ConversionCycle, ConversionMode, SensorConfig, Status,
    Tmp117, reg,
};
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
struct MockAsyncTmp117Bus {
    expected_addr: u8,
    regs: [u16; 16],
    eeprom_busy_reads_remaining: u32,
    eeprom_stuck_busy: bool,
    write_count: usize,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncTmp117Bus {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 16];
        regs[reg::TEMP_RESULT as usize] = 3_200u16; // +25.000 °C
        regs[reg::CONFIGURATION as usize] = 0x0220;
        regs[reg::DEVICE_ID as usize] = 0x2117; // rev 2, ID 0x0117
        Self {
            expected_addr: addr,
            regs,
            eeprom_busy_reads_remaining: 0,
            eeprom_stuck_busy: false,
            write_count: 0,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncTmp117Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncTmp117Bus {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::NoAcknowledge(
                NoAcknowledgeSource::Address,
            )));
        }
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    3 => {
                        let ptr = bytes[0];
                        let val = u16::from_be_bytes([bytes[1], bytes[2]]);
                        self.write_count += 1;
                        if ptr == reg::CONFIGURATION && (val & reg::CFG_SOFT_RESET) != 0 {
                            self.regs[reg::CONFIGURATION as usize] = 0x0220;
                        } else {
                            self.regs[ptr as usize] = val;
                        }
                    }
                    other => panic!("unexpected async TMP117 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("register pointer must precede read");
                    let mut val = self.regs[ptr as usize];
                    if ptr == reg::EEPROM_UL {
                        if self.eeprom_stuck_busy {
                            val |= reg::EEPROM_BUSY_BIT;
                        } else if self.eeprom_busy_reads_remaining > 0 {
                            self.eeprom_busy_reads_remaining -= 1;
                            val |= reg::EEPROM_BUSY_BIT;
                        } else {
                            val &= !reg::EEPROM_BUSY_BIT;
                        }
                    }
                    buf.copy_from_slice(&val.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

async fn read_temp_generic<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
    let x100 = sensor.read_temp_c_x100_async().await.unwrap();
    let x10 = sensor.read_temp_c_x10_async().await.unwrap();
    (x100, x10)
}

#[test]
fn async_init_limits_offset_eeprom_and_contract_work() {
    let mut bus = MockAsyncTmp117Bus::new(ADDR_GND);
    bus.eeprom_busy_reads_remaining = 2;
    let mut dev = Tmp117::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(dev.probe_async().await, Ok(2));

        let cfg = SensorConfig {
            mode: ConversionMode::Continuous,
            averaging: Averaging::Avg64,
            cycle: ConversionCycle::Ms500,
            therm_mode: false,
            alert_active_high: true,
            dr_alert: true,
        };
        dev.init_async(cfg, &mut delay).await.unwrap();
        assert_eq!(delay.total_ns, 2_000_000);
        assert_eq!(dev.bus().regs[reg::CONFIGURATION as usize], cfg.encode());

        dev.trigger_one_shot_async().await.unwrap();
        assert_eq!(
            dev.bus().regs[reg::CONFIGURATION as usize],
            SensorConfig {
                mode: ConversionMode::OneShot,
                ..cfg
            }
            .encode()
        );

        dev.bus_mut().regs[reg::CONFIGURATION as usize] |= reg::CFG_LOW_ALERT | reg::CFG_DATA_READY;
        let status = dev.read_status_async().await.unwrap();
        assert!(status.low_alert());
        assert!(status.data_ready());
        assert!(!status.high_alert());

        // Validation rejects before touching bus.
        let writes_before = dev.bus().write_count;
        assert_eq!(
            dev.set_limits_mc_async(50_000, 10_000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_limits_mc_async(-300_000, 0).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(dev.bus().write_count, writes_before);

        dev.set_limits_mc_async(-5_000, 45_000).await.unwrap();
        assert_eq!(dev.bus().regs[reg::TLOW_LIMIT as usize] as i16, -640);
        assert_eq!(dev.bus().regs[reg::THIGH_LIMIT as usize] as i16, 5_760);

        dev.set_offset_mc_async(-500).await.unwrap();
        assert_eq!(dev.read_offset_mc_async().await, Ok(-500));

        // EEPROM unlock + busy->ready transition + timeout.
        dev.unlock_eeprom_async().await.unwrap();
        dev.wait_eeprom_ready_async(&mut delay).await.unwrap();
        assert_eq!(delay.total_ns, 4_000_000); // 2 ms reset + 2 ms busy poll

        dev.bus_mut().eeprom_stuck_busy = true;
        assert_eq!(
            dev.wait_eeprom_ready_async(&mut delay).await,
            Err(Status::TIMED_OUT)
        );
        assert_eq!(delay.total_ns, 24_000_000);
        dev.bus_mut().eeprom_stuck_busy = false;

        // Generic AsyncTempSensor trait + negative temperature + error recovery.
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_000));
        assert_eq!(read_temp_generic(&mut dev).await, (2_500, 250));

        dev.bus_mut().regs[reg::TEMP_RESULT as usize] = (-1_920i16) as u16; // -15.000 °C
        assert_eq!(dev.read_temp_mc_async().await, Ok(-15_000));
        assert_eq!(read_temp_generic(&mut dev).await, (-1_500, -150));

        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_temp_c_x100_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(-1_500));

        // Probe mismatch -> NO_DEVICE.
        dev.bus_mut().regs[reg::DEVICE_ID as usize] = 0x0000;
        assert_eq!(dev.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut dev = Tmp117::with_default_address(MockAsyncTmp117Bus::new(ADDR_GND));
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.probe_async().await.is_ok());
            assert!(dev.read_status_async().await.is_ok());
            assert!(dev.trigger_one_shot_async().await.is_ok());
            assert!(dev.set_limits_mc_async(-10_000, 80_000).await.is_ok());
            assert!(dev.set_offset_mc_async(125).await.is_ok());
            assert!(dev.read_offset_mc_async().await.is_ok());
            assert!(dev.unlock_eeprom_async().await.is_ok());
            assert!(dev.wait_eeprom_ready_async(&mut delay).await.is_ok());
            assert!(dev.read_raw_async().await.is_ok());
            assert!(dev.read_temp_mc_async().await.is_ok());
            assert!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncTempSensor::read_temp_c_x10_async(&mut dev)
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
}
