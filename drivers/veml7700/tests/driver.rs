use std::collections::VecDeque;

use lemnos_driver_veml7700::{
    AmbientLight, DEFAULT_ADDRESS, Gain, IntegrationTime, LightSample, Persistence, PowerSaving,
    SensorConfig, Status, Veml7700, reg,
};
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

#[derive(Debug)]
struct MockVemlBus {
    expected_addr: u8,
    regs: [u16; 8],
    writes: Vec<(u8, u16)>,
    record_writes: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockVemlBus {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 8];
        regs[reg::ALS as usize] = 1_000;
        regs[reg::WHITE as usize] = 1_450;
        regs[reg::ALS_INT as usize] = reg::INT_TH_HIGH;
        regs[reg::ID as usize] = 0xC481;
        Self {
            expected_addr: addr,
            regs,
            writes: Vec::new(),
            record_writes: true,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockVemlBus {
    type Error = MockErr;
}

impl I2c for MockVemlBus {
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
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    3 => {
                        let ptr = bytes[0];
                        let val = u16::from_le_bytes([bytes[1], bytes[2]]);
                        self.regs[ptr as usize] = val;
                        if self.record_writes {
                            self.writes.push((ptr, val));
                        }
                    }
                    other => panic!("unexpected VEML7700 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("command code must precede read");
                    let val = self.regs[ptr as usize];
                    buf.copy_from_slice(&val.to_le_bytes());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_address_and_config_writes_in_little_endian() {
    assert_eq!(
        Veml7700::new(MockVemlBus::new(0x07), 0x07).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Veml7700::new(MockVemlBus::new(0x78), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut dev = Veml7700::with_default_address(MockVemlBus::new(DEFAULT_ADDRESS));
    assert_eq!(dev.address(), DEFAULT_ADDRESS);

    let cfg = SensorConfig {
        gain: Gain::X2,
        integration_time: IntegrationTime::It400ms,
        persistence: Persistence::Two,
        interrupt_enable: true,
        shutdown: false,
        power_saving: PowerSaving::Mode1,
    };
    dev.init(cfg).unwrap();
    assert_eq!(dev.bus().regs[reg::ALS_CONF_0 as usize], cfg.encode_conf0());
    assert_eq!(dev.bus().regs[reg::POWER_SAVING as usize], 0x0001);

    dev.set_shutdown(true).unwrap();
    assert_ne!(dev.bus().regs[reg::ALS_CONF_0 as usize] & reg::CONF_SD, 0);
    dev.set_shutdown(false).unwrap();
    assert_eq!(dev.bus().regs[reg::ALS_CONF_0 as usize] & reg::CONF_SD, 0);

    dev.set_gain_and_integration(Gain::X1_4, IntegrationTime::It100ms)
        .unwrap();
    dev.set_power_saving(PowerSaving::Mode4).unwrap();
    assert_eq!(dev.bus().regs[reg::POWER_SAVING as usize], 0x0007);

    // Invalid threshold window rejected without touching bus
    let before = dev.bus().writes.len();
    assert_eq!(dev.set_thresholds(500, 499), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.bus().writes.len(), before);

    dev.set_thresholds(100, 2_000).unwrap();
    assert_eq!(dev.bus().regs[reg::ALS_WL as usize], 100);
    assert_eq!(dev.bus().regs[reg::ALS_WH as usize], 2_000);
}

#[test]
fn reads_lux_interrupt_status_id_and_polymorphic_contract() {
    let mut dev = Veml7700::with_default_address(MockVemlBus::new(DEFAULT_ADDRESS));
    dev.init(SensorConfig::default()).unwrap();

    // Default X1 / 100 ms -> 57.6 mlux/cnt; raw ALS = 1000 -> 57_600 mlux
    let expected = LightSample {
        millilux: 57_600,
        white_raw: Some(1_450),
    };
    {
        let sensor: &mut dyn AmbientLight = &mut dev;
        assert_eq!(sensor.read_light_fixed(), Ok(expected));
        assert_eq!(sensor.read_millilux(), Ok(57_600));
    }

    let intr = dev.read_interrupt_status().unwrap();
    assert!(intr.high_threshold());
    assert!(!intr.low_threshold());
    assert_eq!(dev.read_device_id(), Ok(0xC481));

    // Error propagation & recovery
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_light_fixed(), Err(Status::BUSY));
    assert_eq!(dev.read_light_fixed(), Ok(expected));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockVemlBus::new(DEFAULT_ADDRESS);
    bus.record_writes = false;
    let mut dev = Veml7700::with_default_address(bus);

    let ((), allocs) = allocations(|| {
        assert!(dev.init(SensorConfig::default()).is_ok());
        assert!(dev.set_thresholds(50, 5_000).is_ok());
        assert!(dev.read_als_raw().is_ok());
        assert!(dev.read_white_raw().is_ok());
        assert!(dev.read_interrupt_status().is_ok());
        assert!(AmbientLight::read_light_fixed(&mut dev).is_ok());
        assert!(AmbientLight::read_millilux(&mut dev).is_ok());
    });
    assert_eq!(allocs, 0);
}
