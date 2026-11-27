#![cfg(feature = "async")]

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};

use lemnos_driver_lis3mdl::{
    ADDR_LOW, AUTO_INC_BIT, AsyncMag3Axis, AsyncTempSensor, DEFAULT_ADDRESS, FullScale, Lis3mdl,
    MagConfig, MagSample, Odr, OperatingMode, PerformanceMode, Status, WHO_AM_I_VALUE, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::asynch::i2c::{ErrorType, I2c as AsyncI2c, Operation};
use lemnos_hal::mock::{MockDelay, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Future that yields `remaining` times with `Poll::Pending` before returning `Ready(())`,
/// exercising real async state-machine suspension with zero allocations.
struct YieldPolls {
    remaining: u8,
}

impl Future for YieldPolls {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining == 0 {
            Poll::Ready(())
        } else {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Zero-allocation async in-test I2C mock modeling LIS3MDL register storage, `0x80`
/// auto-increment multi-byte reads, and pending async polls.
#[derive(Debug, Clone)]
struct FakeAsyncLis3mdlI2c {
    addr: u8,
    regs: [u8; 64],
    next_error: Option<ErrorKind>,
    pending_polls: u8,
    write_count: u32,
    reset_count: u32,
    last_read_subaddr: u8,
}

impl FakeAsyncLis3mdlI2c {
    fn new(addr: u8) -> Self {
        let mut regs = [0u8; 64];
        regs[reg::WHO_AM_I as usize] = WHO_AM_I_VALUE;
        regs[reg::CTRL_REG1 as usize] = 0x10;
        regs[reg::CTRL_REG3 as usize] = OperatingMode::PowerDown as u8;
        regs[reg::STATUS_REG as usize] = reg::STATUS_ZYXDA;
        Self {
            addr,
            regs,
            next_error: None,
            pending_polls: 1,
            write_count: 0,
            reset_count: 0,
            last_read_subaddr: 0,
        }
    }

    fn set_reg(&mut self, register: u8, value: u8) {
        self.regs[(register & 0x3F) as usize] = value;
    }

    fn reg(&self, register: u8) -> u8 {
        self.regs[(register & 0x3F) as usize]
    }

    fn set_mag_raw(&mut self, xyz: [i16; 3]) {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&xyz[0].to_le_bytes());
        buf[2..4].copy_from_slice(&xyz[1].to_le_bytes());
        buf[4..6].copy_from_slice(&xyz[2].to_le_bytes());
        for (i, &b) in buf.iter().enumerate() {
            self.regs[(reg::OUT_X_L as usize + i) & 0x3F] = b;
        }
    }

    fn set_temp_raw(&mut self, raw: i16) {
        let bytes = raw.to_le_bytes();
        self.regs[reg::TEMP_OUT_L as usize] = bytes[0];
        self.regs[reg::TEMP_OUT_L as usize + 1] = bytes[1];
    }

    fn fail_next(&mut self, err: ErrorKind) {
        self.next_error = Some(err);
    }

    fn handle_write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let sub = bytes[0];
        let auto_inc = (sub & AUTO_INC_BIT) != 0;
        let base = (sub & 0x7F) as usize;
        for (i, &val) in bytes[1..].iter().enumerate() {
            let idx = if auto_inc { base + i } else { base } & 0x3F;
            self.write_count += 1;
            if idx == reg::CTRL_REG2 as usize && (val & reg::CTRL2_SOFT_RST) != 0 {
                self.reset_count += 1;
                self.regs[reg::CTRL_REG1 as usize] = 0x10;
                self.regs[reg::CTRL_REG2 as usize] = 0x00;
                self.regs[reg::CTRL_REG3 as usize] = OperatingMode::PowerDown as u8;
                self.regs[reg::CTRL_REG4 as usize] = 0x00;
                self.regs[reg::CTRL_REG5 as usize] = 0x00;
            } else {
                self.regs[idx] = val;
            }
        }
    }

    fn handle_read(&mut self, sub: u8, out: &mut [u8]) {
        self.last_read_subaddr = sub;
        let auto_inc = (sub & AUTO_INC_BIT) != 0;
        let base = (sub & 0x7F) as usize;
        for (i, slot) in out.iter_mut().enumerate() {
            let idx = if auto_inc { base + i } else { base } & 0x3F;
            *slot = self.regs[idx];
        }
    }
}

impl ErrorType for FakeAsyncLis3mdlI2c {
    type Error = ErrorKind;
}

impl AsyncI2c for FakeAsyncLis3mdlI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), Self::Error> {
        YieldPolls {
            remaining: self.pending_polls,
        }
        .await;
        if let Some(err) = self.next_error.take() {
            return Err(err);
        }
        if address != self.addr {
            return Err(ErrorKind::Nack);
        }
        let mut pending_sub: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if bytes.len() == 1 {
                        pending_sub = Some(bytes[0]);
                    } else {
                        self.handle_write(bytes);
                    }
                }
                Operation::Read(buf) => {
                    let sub = pending_sub.take().unwrap_or(0);
                    self.handle_read(sub, buf);
                }
            }
        }
        Ok(())
    }
}

async fn read_mag_generic<M: AsyncMag3Axis>(mag: &mut M) -> MagSample {
    mag.read_mag_fixed_async().await.unwrap()
}

async fn read_temp_generic<T: AsyncTempSensor>(temp: &mut T) -> (i16, i16) {
    let x100 = temp.read_temp_c_x100_async().await.unwrap();
    let x10 = temp.read_temp_c_x10_async().await.unwrap();
    (x100, x10)
}

#[test]
fn async_probe_reset_init_reads_contracts_and_error_recovery() {
    // Wrong WHO_AM_I fails probe_async and init_async without resetting or delaying.
    let mut bad_bus = FakeAsyncLis3mdlI2c::new(DEFAULT_ADDRESS);
    bad_bus.set_reg(reg::WHO_AM_I, 0x00);
    let mut bad_dev = Lis3mdl::with_default_address(bad_bus);
    let mut bad_delay = MockDelay::new();
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
        assert_eq!(
            bad_dev
                .init_async(MagConfig::default(), &mut bad_delay)
                .await,
            Err(Status::NO_DEVICE)
        );
    });
    assert_eq!(bad_delay.total_ns, 0);
    assert_eq!(bad_dev.bus().write_count, 0);
    assert_eq!(bad_dev.bus().reset_count, 0);

    // Valid async init, auto-inc burst reads, generics, power-down, and error recovery.
    let mut bus = FakeAsyncLis3mdlI2c::new(ADDR_LOW);
    bus.set_mag_raw([3_421, -6_842, 1_711]); // at G8 (3421 LSB/G): +100_000, -200_000, +50_015 nT
    bus.set_temp_raw(2); // +25.25 °C = 25_250 m°C
    let mut dev = Lis3mdl::new(bus, ADDR_LOW).unwrap();
    let mut delay = MockDelay::new();
    let cfg = MagConfig {
        range: FullScale::G8,
        performance: PerformanceMode::High,
        odr: Odr::Fast,
        mode: OperatingMode::Continuous,
        temp_enable: true,
    };
    let expected = MagSample {
        mag_nt: [100_000, -200_000, 50_015],
    };

    block_on(async {
        dev.init_async(cfg, &mut delay).await.unwrap();
        assert_eq!(dev.config(), cfg);
        assert_eq!(dev.bus().reset_count, 1);
        assert_eq!(dev.bus().reg(reg::CTRL_REG5), reg::CTRL5_BDU);
        assert_eq!(dev.bus().reg(reg::CTRL_REG1), cfg.ctrl1());
        assert_eq!(dev.bus().reg(reg::CTRL_REG2), cfg.ctrl2());
        assert_eq!(dev.bus().reg(reg::CTRL_REG4), cfg.ctrl4());
        assert_eq!(dev.bus().reg(reg::CTRL_REG3), cfg.ctrl3());

        assert_eq!(dev.data_ready_async().await, Ok(true));
        assert_eq!(dev.read_raw_async().await, Ok([3_421, -6_842, 1_711]));
        assert_eq!(dev.bus().last_read_subaddr, reg::OUT_X_L | AUTO_INC_BIT);
        assert_eq!(dev.read_mag_fixed_async().await, Ok(expected));
        assert_eq!(read_mag_generic(&mut dev).await, expected);
        assert_eq!(dev.read_mag_mgauss_async().await, Ok([1_000, -2_000, 500]));
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(2_525));
        assert_eq!(dev.bus().last_read_subaddr, reg::TEMP_OUT_L | AUTO_INC_BIT);
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_250));
        assert_eq!(read_temp_generic(&mut dev).await, (2_525, 253));

        dev.set_power_down_async().await.unwrap();
        assert_eq!(
            dev.bus().reg(reg::CTRL_REG3),
            OperatingMode::PowerDown as u8
        );

        // Bus error propagation and recovery.
        dev.bus_mut().fail_next(ErrorKind::Nack);
        assert_eq!(dev.read_mag_fixed_async().await, Err(Status::IO));
        dev.bus_mut().fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_temp_mc_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_250));
    });

    assert_eq!(delay.calls, 1);
    assert_eq!(delay.total_ns, 5_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = FakeAsyncLis3mdlI2c::new(DEFAULT_ADDRESS);
    bus.set_mag_raw([6_842, 0, -6_842]);
    bus.set_temp_raw(-200); // 0.00 °C
    let mut dev = Lis3mdl::with_default_address(bus);
    let mut delay = MockDelay::new();

    block_on(async {
        dev.init_async(MagConfig::default(), &mut delay)
            .await
            .unwrap();
    });

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.probe_async().await.is_ok());
            assert!(dev.soft_reset_async(&mut delay).await.is_ok());
            assert!(
                dev.init_async(MagConfig::default(), &mut delay)
                    .await
                    .is_ok()
            );
            assert_eq!(dev.data_ready_async().await, Ok(true));
            assert_eq!(dev.read_raw_async().await, Ok([6_842, 0, -6_842]));
            assert_eq!(
                dev.read_mag_fixed_async().await,
                Ok(MagSample {
                    mag_nt: [100_000, 0, -100_000],
                })
            );
            assert!(AsyncMag3Axis::read_mag_fixed_async(&mut dev).await.is_ok());
            assert_eq!(dev.read_mag_mgauss_async().await, Ok([1_000, 0, -1_000]));
            assert_eq!(dev.read_temp_c_x100_async().await, Ok(0));
            assert_eq!(dev.read_temp_mc_async().await, Ok(0));
            assert_eq!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev).await,
                Ok(0)
            );
            assert_eq!(
                AsyncTempSensor::read_temp_c_x10_async(&mut dev).await,
                Ok(0)
            );
            assert!(dev.set_power_down_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
