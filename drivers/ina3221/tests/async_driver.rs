#![cfg(feature = "async")]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ina3221::{
    ADDR_GND, AsyncPowerMonitor, Averaging, Channel, Config, ConversionTime, DIE_ID, Ina3221,
    MANUFACTURER_ID, OperatingMode, PowerSample, SHUNT_MAX_UV, SHUNT_MIN_UV, Status, reg,
};
use lemnos_hal::asynch::i2c::{
    Error, ErrorKind, ErrorType, I2c as AsyncI2c, NoAcknowledgeSource, Operation,
};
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
struct MockAsyncIna3221Bus {
    expected_addr: u8,
    regs: [u16; 256],
    write_count: usize,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAsyncIna3221Bus {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 256];
        regs[reg::CONFIGURATION as usize] = 0x7127;
        regs[reg::MANUFACTURER_ID as usize] = MANUFACTURER_ID;
        regs[reg::DIE_ID as usize] = DIE_ID;
        Self {
            expected_addr: addr,
            regs,
            write_count: 0,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAsyncIna3221Bus {
    type Error = MockErr;
}

impl AsyncI2c for MockAsyncIna3221Bus {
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
                        if ptr == reg::CONFIGURATION && (val & reg::CFG_RST) != 0 {
                            self.regs[reg::CONFIGURATION as usize] = 0x7127;
                        } else {
                            self.regs[ptr as usize] = val;
                        }
                    }
                    other => panic!("unexpected async INA3221 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("register pointer must precede read");
                    let val = self.regs[ptr as usize];
                    buf.copy_from_slice(&val.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

async fn read_power_generic<P: AsyncPowerMonitor>(monitor: &mut P) -> PowerSample {
    monitor.read_power_async().await.unwrap()
}

#[test]
fn async_init_reads_limits_flags_and_contract_work() {
    let mut bus = MockAsyncIna3221Bus::new(ADDR_GND);
    bus.regs[reg::CH1_SHUNT_V as usize] = 500u16 << 3; // +20_000 uV -> +200 mA
    bus.regs[reg::CH1_BUS_V as usize] = 625u16 << 3; // 5_000 mV -> 1_000 mW
    bus.regs[reg::CH2_SHUNT_V as usize] = (-750i16 << 3) as u16; // -30_000 uV -> -600 mA (50 mOhm)
    bus.regs[reg::CH2_BUS_V as usize] = 1_500u16 << 3; // 12_000 mV -> 7_200 mW
    bus.regs[reg::SHUNT_V_SUM as usize] = (-500i16 << 1) as u16; // -20_000 uV

    let mut dev = Ina3221::new(bus, ADDR_GND, [100, 50, 100]).unwrap();

    block_on(async {
        assert_eq!(dev.probe_async().await, Ok((MANUFACTURER_ID, DIE_ID)));

        let cfg = Config::new()
            .with_averaging(Averaging::Samples64)
            .with_bus_ct(ConversionTime::Us2116)
            .with_shunt_ct(ConversionTime::Us2116)
            .with_mode(OperatingMode::ShuntAndBusContinuous);
        dev.init_async(cfg).await.unwrap();
        assert_eq!(dev.read_config_raw_async().await, Ok(cfg.encode()));

        // Generic AsyncPowerMonitor on Ina3221 (Ch1) and ChannelMonitor (Ch2).
        assert_eq!(
            read_power_generic(&mut dev).await,
            PowerSample {
                bus_mv: 5_000,
                shunt_uv: 20_000,
                current_ma: 200,
                power_mw: 1_000,
            }
        );
        {
            let mut ch2 = dev.channel(Channel::Ch2);
            assert_eq!(
                read_power_generic(&mut ch2).await,
                PowerSample {
                    bus_mv: 12_000,
                    shunt_uv: -30_000,
                    current_ma: -600,
                    power_mw: 7_200,
                }
            );
        }

        // Validation rejects out-of-range limits before touching the bus.
        let writes_before = dev.bus().write_count;
        assert_eq!(
            dev.set_warning_limit_uv_async(Channel::Ch1, SHUNT_MAX_UV + 1)
                .await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_critical_limit_uv_async(Channel::Ch3, SHUNT_MIN_UV - 1)
                .await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(dev.bus().write_count, writes_before);

        dev.set_warning_limit_uv_async(Channel::Ch1, 40_000)
            .await
            .unwrap();
        dev.set_critical_limit_uv_async(Channel::Ch3, -80_000)
            .await
            .unwrap();
        assert_eq!(dev.bus().regs[reg::CH1_WARN_LIMIT as usize], 1_000u16 << 3);
        assert_eq!(
            dev.bus().regs[reg::CH3_CRIT_LIMIT as usize],
            (-2_000i16 << 3) as u16
        );

        // MASK_ENABLE and SHUNT_V_SUM.
        dev.write_mask_enable_async(reg::MASK_CEN).await.unwrap();
        dev.bus_mut().regs[reg::MASK_ENABLE as usize] =
            reg::MASK_CF2 | reg::MASK_WF3 | reg::MASK_SF | reg::MASK_PVF | reg::MASK_CVRF;
        let status = dev.read_mask_enable_async().await.unwrap();
        assert!(status.crit_alert(Channel::Ch2));
        assert!(!status.crit_alert(Channel::Ch1));
        assert!(status.warn_alert(Channel::Ch3));
        assert!(status.summation_alert());
        assert!(status.power_valid());
        assert!(!status.timing_control_alert());
        assert!(status.conversion_ready());

        assert_eq!(dev.read_shunt_sum_uv_async().await, Ok(-20_000));

        // Reset restores default config.
        dev.reset_async().await.unwrap();
        assert_eq!(dev.read_config_raw_async().await, Ok(0x7127));

        // Transient bus error propagates and recovers.
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_bus_mv_async(Channel::Ch1).await, Err(Status::BUSY));
        assert_eq!(dev.read_bus_mv_async(Channel::Ch1).await, Ok(5_000));

        // Probe mismatch -> NO_DEVICE.
        dev.bus_mut().regs[reg::DIE_ID as usize] = 0x0000;
        assert_eq!(dev.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = MockAsyncIna3221Bus::new(ADDR_GND);
    bus.regs[reg::CH1_SHUNT_V as usize] = 500u16 << 3;
    bus.regs[reg::CH1_BUS_V as usize] = 625u16 << 3;
    let mut dev = Ina3221::with_default_address(bus);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.probe_async().await.is_ok());
            assert!(dev.write_config_async(Config::default()).await.is_ok());
            assert!(dev.read_config_raw_async().await.is_ok());
            assert!(dev.read_shunt_uv_async(Channel::Ch1).await.is_ok());
            assert!(dev.read_bus_mv_async(Channel::Ch1).await.is_ok());
            assert!(dev.read_channel_power_async(Channel::Ch1).await.is_ok());
            assert!(
                dev.set_warning_limit_uv_async(Channel::Ch1, 40_000)
                    .await
                    .is_ok()
            );
            assert!(
                dev.set_critical_limit_uv_async(Channel::Ch1, 80_000)
                    .await
                    .is_ok()
            );
            assert!(dev.write_mask_enable_async(reg::MASK_WEN).await.is_ok());
            assert!(dev.read_mask_enable_async().await.is_ok());
            assert!(dev.read_shunt_sum_uv_async().await.is_ok());
            assert!(AsyncPowerMonitor::read_power_async(&mut dev).await.is_ok());
            let mut ch2 = dev.channel(Channel::Ch2);
            assert!(AsyncPowerMonitor::read_power_async(&mut ch2).await.is_ok());
            assert!(dev.reset_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
