use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use lemnos_driver_tcs3472::{
    AmbientLight, CMD_AUTO_INC, CMD_BIT, CMD_CLEAR_INT, DEFAULT_ADDRESS, Gain, ID_TCS34725,
    ID_TCS34727, IntegrationTime, LightSample, Persistence, RgbcSample, SensorConfig, Status,
    Tcs3472, Variant, reg,
};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};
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
struct TcsMockI2c {
    expected_addr: u8,
    regs: [u8; 0x20],
    events: Rc<RefCell<Vec<Event>>>,
    record_events: bool,
    clear_int_count: u32,
    burst_reads: u32,
    fail_queue: VecDeque<ErrorKind>,
}

impl TcsMockI2c {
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

    fn delay(&self) -> SharedDelay {
        SharedDelay {
            events: Rc::clone(&self.events),
            record: self.record_events,
        }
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
}

impl ErrorType for TcsMockI2c {
    type Error = MockErr;
}

impl I2c for TcsMockI2c {
    fn transaction(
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
                    assert!(!bytes.is_empty(), "empty write to TCS3472");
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
                        other => panic!("unsupported TCS3472 command type: {other:#04x}"),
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

struct SharedDelay {
    events: Rc<RefCell<Vec<Event>>>,
    record: bool,
}

impl DelayNs for SharedDelay {
    fn delay_ns(&mut self, ns: u32) {
        if self.record {
            self.events
                .borrow_mut()
                .push(Event::DelayMs(ns / 1_000_000));
        }
    }
}

struct NullDelay;

impl DelayNs for NullDelay {
    fn delay_ns(&mut self, _ns: u32) {}
}

#[test]
fn validates_address_and_probes_both_variants_and_rejects_bad_id() {
    assert_eq!(
        Tcs3472::new(
            TcsMockI2c::new(0x07, ID_TCS34725),
            SensorConfig::new().with_address(0x07),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Tcs3472::new(
            TcsMockI2c::new(0x78, ID_TCS34725),
            SensorConfig::new().with_address(0x78),
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut dev25 = Tcs3472::with_default_address(TcsMockI2c::new(DEFAULT_ADDRESS, ID_TCS34725));
    assert_eq!(dev25.address(), DEFAULT_ADDRESS);
    assert_eq!(dev25.variant(), None);
    assert_eq!(dev25.probe(), Ok(Variant::Tcs34725));
    assert_eq!(dev25.variant(), Some(Variant::Tcs34725));

    let mut dev27 = Tcs3472::with_default_address(TcsMockI2c::new(DEFAULT_ADDRESS, ID_TCS34727));
    assert_eq!(dev27.probe(), Ok(Variant::Tcs34727));
    assert_eq!(dev27.variant(), Some(Variant::Tcs34727));

    let mut bad = Tcs3472::with_default_address(TcsMockI2c::new(DEFAULT_ADDRESS, 0x99));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
    assert_eq!(bad.variant(), None);
}

#[test]
fn init_sequence_enforces_pon_warmup_then_aen_and_handles_controls() {
    let cfg = SensorConfig::new()
        .with_integration(IntegrationTime::MS_50)
        .with_gain(Gain::X4)
        .with_interrupt_enable(true)
        .with_persistence(Persistence::CYCLES_5);
    let bus = TcsMockI2c::new(DEFAULT_ADDRESS, ID_TCS34725);
    let mut delay = bus.delay();
    let mut dev = Tcs3472::new(bus, cfg).unwrap();

    assert_eq!(dev.init(&mut delay), Ok(Variant::Tcs34725));
    assert_eq!(
        *dev.bus().events.borrow(),
        vec![
            Event::RegWrite {
                reg: reg::ATIME,
                auto_inc: false,
                bytes: vec![IntegrationTime::MS_50.0],
            },
            Event::RegWrite {
                reg: reg::CONTROL,
                auto_inc: false,
                bytes: vec![Gain::X4.raw()],
            },
            Event::RegWrite {
                reg: reg::PERS,
                auto_inc: false,
                bytes: vec![Persistence::CYCLES_5.raw()],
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

    // Disable interrupt via read-modify-write: PON | AEN must remain set.
    dev.set_interrupt_enabled(false).unwrap();
    assert_eq!(
        dev.bus().regs[reg::ENABLE as usize],
        reg::ENABLE_PON | reg::ENABLE_AEN
    );
    dev.set_interrupt_enabled(true).unwrap();
    assert_eq!(
        dev.bus().regs[reg::ENABLE as usize],
        reg::ENABLE_PON | reg::ENABLE_AEN | reg::ENABLE_AIEN
    );

    // Runtime gain, integration time, and persistence updates.
    dev.set_integration_time(IntegrationTime::MS_154).unwrap();
    assert_eq!(dev.integration(), IntegrationTime::MS_154);
    assert_eq!(
        dev.bus().regs[reg::ATIME as usize],
        IntegrationTime::MS_154.0
    );

    dev.set_gain(Gain::X16).unwrap();
    assert_eq!(dev.gain(), Gain::X16);
    assert_eq!(dev.bus().regs[reg::CONTROL as usize], Gain::X16.raw());

    dev.set_persistence(Persistence(0xF7)).unwrap();
    assert_eq!(dev.bus().regs[reg::PERS as usize], 0x07);

    // Power off clears ENABLE completely.
    dev.power_off().unwrap();
    let bus = dev.release();
    assert_eq!(bus.regs[reg::ENABLE as usize], 0x00);
}

#[test]
fn interrupt_thresholds_burst_validation_status_and_clear_interrupt() {
    let mut dev = Tcs3472::with_default_address(TcsMockI2c::new(DEFAULT_ADDRESS, ID_TCS34725));
    let mut delay = NullDelay;
    dev.init(&mut delay).unwrap();

    // Invalid threshold window (low > high) rejected without touching the bus.
    let before = dev.bus().events.borrow().len();
    assert_eq!(
        dev.set_interrupt_thresholds(500, 499),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.bus().events.borrow().len(), before);

    // Valid threshold window written in a single 4-byte LE auto-increment burst.
    dev.set_interrupt_thresholds(0x1234, 0xABCD).unwrap();
    assert_eq!(dev.bus().regs[reg::AILTL as usize], 0x34);
    assert_eq!(dev.bus().regs[reg::AILTH as usize], 0x12);
    assert_eq!(dev.bus().regs[reg::AIHTL as usize], 0xCD);
    assert_eq!(dev.bus().regs[reg::AIHTH as usize], 0xAB);
    assert_eq!(
        dev.bus().events.borrow().last(),
        Some(&Event::RegWrite {
            reg: reg::AILTL,
            auto_inc: true,
            bytes: vec![0x34, 0x12, 0xCD, 0xAB],
        })
    );

    let status = dev.read_status().unwrap();
    assert!(status.is_valid());
    assert!(status.interrupt_asserted());

    dev.clear_interrupt().unwrap();
    assert_eq!(dev.bus().clear_int_count, 1);
    let cleared = dev.read_status().unwrap();
    assert!(cleared.is_valid());
    assert!(!cleared.interrupt_asserted());
}

#[test]
fn reads_rgbc_burst_ambient_light_contract_and_recovers_from_bus_errors() {
    let mut dev = Tcs3472::with_default_address(TcsMockI2c::new(DEFAULT_ADDRESS, ID_TCS34725));
    let mut delay = NullDelay;
    dev.init(&mut delay).unwrap();

    let rgbc = dev.read_rgbc().unwrap();
    assert_eq!(
        rgbc,
        RgbcSample {
            clear: 3_000,
            red: 1_000,
            green: 1_000,
            blue: 1_000,
        }
    );
    assert_eq!(dev.bus().burst_reads, 1);
    assert_eq!(rgbc.rgb_ratios_permille(), [333, 333, 333]);
    assert!(!rgbc.is_saturated(IntegrationTime::MS_154));
    assert!(rgbc.is_saturated(IntegrationTime::MS_2_4));

    // Default MS_154 + Gain::X1, R=G=B=1000 -> 1_396_615 mlux.
    let expected = LightSample {
        millilux: 1_396_615,
        white_raw: Some(3_000),
    };
    {
        let sensor: &mut dyn AmbientLight = &mut dev;
        assert_eq!(sensor.read_light_fixed(), Ok(expected));
        assert_eq!(sensor.read_millilux(), Ok(1_396_615));
    }
    assert_eq!(dev.bus().burst_reads, 3);
    assert_eq!(CMD_AUTO_INC | reg::CDATAL, 0xB4);

    // Inject transient bus error and verify clean recovery on retry.
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_rgbc(), Err(Status::BUSY));
    assert_eq!(dev.read_light_fixed(), Ok(expected));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = TcsMockI2c::new(DEFAULT_ADDRESS, ID_TCS34725);
    bus.record_events = false;
    let mut dev = Tcs3472::with_default_address(bus);
    let mut delay = NullDelay;

    let ((), allocs) = allocations(|| {
        assert_eq!(dev.probe(), Ok(Variant::Tcs34725));
        assert_eq!(dev.init(&mut delay), Ok(Variant::Tcs34725));
        assert!(dev.set_integration_time(IntegrationTime::MS_101).is_ok());
        assert!(dev.set_gain(Gain::X4).is_ok());
        assert!(dev.set_interrupt_thresholds(100, 10_000).is_ok());
        assert!(dev.set_persistence(Persistence::CYCLES_2).is_ok());
        assert!(dev.set_interrupt_enabled(true).is_ok());
        assert!(dev.clear_interrupt().is_ok());
        assert!(dev.read_status().is_ok());
        assert!(dev.read_rgbc().is_ok());
        assert!(AmbientLight::read_light_fixed(&mut dev).is_ok());
        assert!(AmbientLight::read_millilux(&mut dev).is_ok());
        assert!(dev.power_off().is_ok());
    });
    assert_eq!(allocs, 0);
}
