#![cfg(feature = "async")]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use lemnos_driver_tcs3472::{
    AsyncAmbientLight, CMD_BIT, CMD_CLEAR_INT, DEFAULT_ADDRESS, Gain, ID_TCS34725, ID_TCS34727,
    IntegrationTime, LightSample, Persistence, RgbcSample, SensorConfig, Status, Tcs3472, Variant,
    reg,
};
use lemnos_hal::asynch::delay::DelayNs as AsyncDelayNs;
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    RegWrite {
        reg: u8,
        auto_inc: bool,
        bytes: Vec<u8>,
    },
    ClearInt,
    DelayMs(u32),
}

#[derive(Debug)]
struct TcsAsyncMockI2c {
    expected_addr: u8,
    regs: [u8; 0x20],
    events: Rc<RefCell<Vec<Event>>>,
    record_events: bool,
    clear_int_count: u32,
    burst_reads: u32,
    fail_queue: VecDeque<ErrorKind>,
}

impl TcsAsyncMockI2c {
    fn new(addr: u8, id: u8) -> Self {
        let mut regs = [0u8; 0x20];
        regs[reg::ATIME as usize] = 0xFF;
        regs[reg::WTIME as usize] = 0xFF;
        regs[reg::ID as usize] = id;
        regs[reg::STATUS as usize] = reg::STATUS_AVALID | reg::STATUS_AINT;
        let mut mock = Self {
            expected_addr: addr,
            regs,
            events: Rc::new(RefCell::new(Vec::new())),
            record_events: true,
            clear_int_count: 0,
            burst_reads: 0,
            fail_queue: VecDeque::new(),
        };
        mock.set_rgbc(RgbcSample {
            clear: 3_000,
            red: 1_000,
            green: 1_000,
            blue: 1_000,
        });
        mock
    }

    fn set_rgbc(&mut self, sample: RgbcSample) {
        let c = sample.clear.to_le_bytes();
        let r = sample.red.to_le_bytes();
        let g = sample.green.to_le_bytes();
        let b = sample.blue.to_le_bytes();
        self.regs[reg::CDATAL as usize] = c[0];
        self.regs[reg::CDATAH as usize] = c[1];
        self.regs[reg::RDATAL as usize] = r[0];
        self.regs[reg::RDATAH as usize] = r[1];
        self.regs[reg::GDATAL as usize] = g[0];
        self.regs[reg::GDATAH as usize] = g[1];
        self.regs[reg::BDATAL as usize] = b[0];
        self.regs[reg::BDATAH as usize] = b[1];
    }

    fn delay(&self) -> SharedAsyncDelay {
        SharedAsyncDelay {
            events: Rc::clone(&self.events),
            record: self.record_events,
        }
    }
}

impl ErrorType for TcsAsyncMockI2c {
    type Error = MockErr;
}

impl AsyncI2c for TcsAsyncMockI2c {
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

        let mut active: Option<(u8, bool)> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    assert!(!bytes.is_empty(), "empty async write to TCS3472");
                    let cmd = bytes[0];
                    assert_ne!(cmd & CMD_BIT, 0, "COMMAND bit must be set: {cmd:#04x}");
                    if cmd == CMD_CLEAR_INT {
                        assert_eq!(bytes.len(), 1, "CMD_CLEAR_INT must be a single byte");
                        self.regs[reg::STATUS as usize] &= !reg::STATUS_AINT;
                        self.clear_int_count += 1;
                        if self.record_events {
                            self.events.borrow_mut().push(Event::ClearInt);
                        }
                        continue;
                    }
                    let protocol = cmd & 0x60;
                    let auto_inc = match protocol {
                        0x00 => false,
                        0x20 => true,
                        other => panic!("unsupported async TCS3472 command type: {other:#04x}"),
                    };
                    let start_reg = cmd & 0x1F;
                    if bytes.len() == 1 {
                        active = Some((start_reg, auto_inc));
                    } else {
                        let payload = &bytes[1..];
                        if !auto_inc {
                            assert_eq!(payload.len(), 1, "multi-byte write requires auto-inc");
                        }
                        for (i, &b) in payload.iter().enumerate() {
                            let idx = if auto_inc {
                                (start_reg as usize + i) & 0x1F
                            } else {
                                start_reg as usize
                            };
                            self.regs[idx] = b;
                        }
                        if self.record_events {
                            self.events.borrow_mut().push(Event::RegWrite {
                                reg: start_reg,
                                auto_inc,
                                bytes: payload.to_vec(),
                            });
                        }
                    }
                }
                Operation::Read(buf) => {
                    let (start_reg, auto_inc) = active.expect("command byte must precede read");
                    if buf.len() > 1 {
                        assert!(auto_inc, "multi-byte read requires CMD_AUTO_INC");
                        self.burst_reads += 1;
                    }
                    for (i, slot) in buf.iter_mut().enumerate() {
                        let idx = if auto_inc {
                            (start_reg as usize + i) & 0x1F
                        } else {
                            start_reg as usize
                        };
                        *slot = self.regs[idx];
                    }
                }
            }
        }
        Ok(())
    }
}

struct SharedAsyncDelay {
    events: Rc<RefCell<Vec<Event>>>,
    record: bool,
}

impl AsyncDelayNs for SharedAsyncDelay {
    async fn delay_ns(&mut self, ns: u32) {
        if self.record {
            self.events
                .borrow_mut()
                .push(Event::DelayMs(ns / 1_000_000));
        }
    }
}

struct NullAsyncDelay;

impl AsyncDelayNs for NullAsyncDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}

async fn read_generic<L: AsyncAmbientLight>(sensor: &mut L) -> (LightSample, u32) {
    let sample = sensor.read_light_fixed_async().await.unwrap();
    let mlux = sensor.read_millilux_async().await.unwrap();
    (sample, mlux)
}

#[test]
fn async_lifecycle_controls_and_contract_work() {
    let cfg = SensorConfig::new()
        .with_integration(IntegrationTime::MS_614)
        .with_gain(Gain::X60)
        .with_interrupt_enable(true)
        .with_persistence(Persistence::CYCLES_3);
    let bus = TcsAsyncMockI2c::new(DEFAULT_ADDRESS, ID_TCS34727);
    let mut delay = bus.delay();
    let mut dev = Tcs3472::new(bus, cfg).unwrap();

    block_on(async {
        assert_eq!(dev.init_async(&mut delay).await, Ok(Variant::Tcs34727));
        assert_eq!(dev.variant(), Some(Variant::Tcs34727));
        assert_eq!(
            *dev.bus().events.borrow(),
            vec![
                Event::RegWrite {
                    reg: reg::ATIME,
                    auto_inc: false,
                    bytes: vec![IntegrationTime::MS_614.0],
                },
                Event::RegWrite {
                    reg: reg::CONTROL,
                    auto_inc: false,
                    bytes: vec![Gain::X60.raw()],
                },
                Event::RegWrite {
                    reg: reg::PERS,
                    auto_inc: false,
                    bytes: vec![Persistence::CYCLES_3.raw()],
                },
                Event::RegWrite {
                    reg: reg::ENABLE,
                    auto_inc: false,
                    bytes: vec![reg::ENABLE_PON],
                },
                Event::DelayMs(3),
                Event::RegWrite {
                    reg: reg::ENABLE,
                    auto_inc: false,
                    bytes: vec![reg::ENABLE_PON | reg::ENABLE_AEN | reg::ENABLE_AIEN],
                },
            ]
        );

        // MS_614 + Gain::X60, R=G=B=1000 -> 5_819 mlux.
        let (sample, mlux) = read_generic(&mut dev).await;
        assert_eq!(
            sample,
            LightSample {
                millilux: 5_819,
                white_raw: Some(3_000),
            }
        );
        assert_eq!(mlux, 5_819);
        assert_eq!(dev.bus().burst_reads, 2);

        // Threshold validation and 4-byte LE auto-increment burst write.
        assert_eq!(
            dev.set_interrupt_thresholds_async(50, 40).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.set_interrupt_thresholds_async(0x0010, 0x2000)
            .await
            .unwrap();
        assert_eq!(dev.bus().regs[reg::AILTL as usize], 0x10);
        assert_eq!(dev.bus().regs[reg::AILTH as usize], 0x00);
        assert_eq!(dev.bus().regs[reg::AIHTL as usize], 0x00);
        assert_eq!(dev.bus().regs[reg::AIHTH as usize], 0x20);

        // Status & special clear-interrupt command (0xE6).
        let st = dev.read_status_async().await.unwrap();
        assert!(st.is_valid());
        assert!(st.interrupt_asserted());
        dev.clear_interrupt_async().await.unwrap();
        assert_eq!(dev.bus().clear_int_count, 1);
        assert!(!dev.read_status_async().await.unwrap().interrupt_asserted());

        // Setters + power off.
        dev.set_integration_time_async(IntegrationTime::MS_24)
            .await
            .unwrap();
        dev.set_gain_async(Gain::X1).await.unwrap();
        dev.set_persistence_async(Persistence::CYCLES_10)
            .await
            .unwrap();
        dev.set_interrupt_enabled_async(false).await.unwrap();
        assert_eq!(
            dev.bus().regs[reg::ENABLE as usize],
            reg::ENABLE_PON | reg::ENABLE_AEN
        );
        dev.power_off_async().await.unwrap();
        assert_eq!(dev.bus().regs[reg::ENABLE as usize], 0x00);

        // Error propagation & recovery.
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_rgbc_async().await, Err(Status::BUSY));
        assert!(dev.read_rgbc_async().await.is_ok());

        // Bad chip ID fails with NO_DEVICE.
        let mut bad = Tcs3472::with_default_address(TcsAsyncMockI2c::new(DEFAULT_ADDRESS, 0x11));
        assert_eq!(bad.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = TcsAsyncMockI2c::new(DEFAULT_ADDRESS, ID_TCS34725);
    bus.record_events = false;
    let mut dev = Tcs3472::with_default_address(bus);
    let mut delay = NullAsyncDelay;

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert_eq!(dev.probe_async().await, Ok(Variant::Tcs34725));
            assert_eq!(dev.init_async(&mut delay).await, Ok(Variant::Tcs34725));
            assert!(
                dev.set_integration_time_async(IntegrationTime::MS_101)
                    .await
                    .is_ok()
            );
            assert!(dev.set_gain_async(Gain::X4).await.is_ok());
            assert!(dev.set_interrupt_thresholds_async(10, 5_000).await.is_ok());
            assert!(
                dev.set_persistence_async(Persistence::CYCLES_1)
                    .await
                    .is_ok()
            );
            assert!(dev.set_interrupt_enabled_async(true).await.is_ok());
            assert!(dev.clear_interrupt_async().await.is_ok());
            assert!(dev.read_status_async().await.is_ok());
            assert!(dev.read_rgbc_async().await.is_ok());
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
            assert!(dev.power_off_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
