use std::collections::VecDeque;

use lemnos_driver_tmp117::{
    ADDR_GND, ADDR_SCL, ADDR_SDA, ADDR_VPLUS, Averaging, ConversionCycle, ConversionMode,
    DEFAULT_ADDRESS, SensorConfig, Status, TempSensor, Tmp117, reg,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, NoAcknowledgeSource, Operation};
use lemnos_hal::mock::MockDelay;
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
struct MockTmp117Bus {
    expected_addr: u8,
    regs: [u16; 16],
    eeprom_busy_reads_remaining: u32,
    eeprom_stuck_busy: bool,
    writes: Vec<(u8, u16)>,
    record_writes: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockTmp117Bus {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 16];
        regs[reg::TEMP_RESULT as usize] = 3_200u16; // +25.000 °C
        regs[reg::CONFIGURATION as usize] = 0x0220; // factory power-on default
        regs[reg::THIGH_LIMIT as usize] = 0x6000;
        regs[reg::TLOW_LIMIT as usize] = 0x8000;
        regs[reg::DEVICE_ID as usize] = 0x0117; // rev 0, ID 0x117
        Self {
            expected_addr: addr,
            regs,
            eeprom_busy_reads_remaining: 0,
            eeprom_stuck_busy: false,
            writes: Vec::new(),
            record_writes: true,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockTmp117Bus {
    type Error = MockErr;
}

impl I2c for MockTmp117Bus {
    fn transaction(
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
                        if self.record_writes {
                            self.writes.push((ptr, val));
                        }
                        if ptr == reg::CONFIGURATION && (val & reg::CFG_SOFT_RESET) != 0 {
                            self.regs[reg::CONFIGURATION as usize] = 0x0220;
                        } else {
                            self.regs[ptr as usize] = val;
                        }
                    }
                    other => panic!("unexpected TMP117 write length: {other}"),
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

#[test]
fn validates_hardware_address_range_and_accessors() {
    assert_eq!(
        Tmp117::new(MockTmp117Bus::new(0x47), 0x47).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Tmp117::new(MockTmp117Bus::new(0x4C), 0x4C).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    for addr in [ADDR_GND, ADDR_VPLUS, ADDR_SDA, ADDR_SCL] {
        let dev = Tmp117::new(MockTmp117Bus::new(addr), addr).unwrap();
        assert_eq!(dev.address(), addr);
        let bus = dev.release();
        assert_eq!(bus.expected_addr, addr);
    }
    let default_dev = Tmp117::with_default_address(MockTmp117Bus::new(DEFAULT_ADDRESS));
    assert_eq!(default_dev.address(), ADDR_GND);
}

#[test]
fn probe_extracts_revision_and_rejects_wrong_device_id() {
    let mut bus = MockTmp117Bus::new(ADDR_GND);
    bus.regs[reg::DEVICE_ID as usize] = 0x3117; // revision 3, ID 0x0117
    let mut dev = Tmp117::with_default_address(bus);
    assert_eq!(dev.probe(), Ok(3));

    dev.bus_mut().regs[reg::DEVICE_ID as usize] = 0x0116;
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));

    dev.bus_mut().regs[reg::DEVICE_ID as usize] = 0xFFFF;
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));
}

#[test]
fn init_status_and_one_shot_preserve_cached_config_bits() {
    let mut dev = Tmp117::with_default_address(MockTmp117Bus::new(ADDR_GND));
    let mut delay = MockDelay::new();

    let cfg = SensorConfig {
        mode: ConversionMode::Shutdown,
        averaging: Averaging::Avg32,
        cycle: ConversionCycle::Ms250,
        therm_mode: true,
        alert_active_high: true,
        dr_alert: false,
    };
    dev.init(cfg, &mut delay).unwrap();

    // Soft reset delays 2 ms.
    assert_eq!(delay.total_ns, 2_000_000);
    assert_eq!(
        dev.bus().writes,
        vec![
            (reg::CONFIGURATION, reg::CFG_SOFT_RESET),
            (reg::CONFIGURATION, cfg.encode()),
        ]
    );
    assert_eq!(dev.bus().regs[reg::CONFIGURATION as usize], cfg.encode());

    // Read status flags from CONFIGURATION.
    dev.bus_mut().regs[reg::CONFIGURATION as usize] =
        cfg.encode() | reg::CFG_DATA_READY | reg::CFG_HIGH_ALERT;
    let status = dev.read_status().unwrap();
    assert!(status.high_alert());
    assert!(!status.low_alert());
    assert!(status.data_ready());
    assert!(!status.eeprom_busy());

    // Trigger one-shot: MOD becomes 0b11 while AVG/CONV/T-nA/POL/DR-Alert stay intact.
    dev.trigger_one_shot().unwrap();
    let expected_oneshot = SensorConfig {
        mode: ConversionMode::OneShot,
        ..cfg
    }
    .encode();
    assert_eq!(
        dev.bus().regs[reg::CONFIGURATION as usize],
        expected_oneshot
    );
    assert_eq!(dev.config().mode, ConversionMode::OneShot);
    assert_eq!(dev.config().averaging, Averaging::Avg32);
    assert_eq!(dev.config().cycle, ConversionCycle::Ms250);
    assert!(dev.config().therm_mode);
    assert!(dev.config().alert_active_high);
}

#[test]
fn limits_and_offset_validate_before_touching_bus() {
    let mut dev = Tmp117::new(MockTmp117Bus::new(ADDR_VPLUS), ADDR_VPLUS).unwrap();

    // Invalid limits rejected before any I2C write.
    assert_eq!(
        dev.set_limits_mc(30_000, 20_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_limits_mc(-260_000, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_limits_mc(0, 260_000), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_offset_mc(300_000), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_offset_mc(-300_000), Err(Status::INVALID_ARGUMENT));
    assert!(dev.bus().writes.is_empty());

    // Valid negative and positive limits (-10.000 °C to +85.125 °C).
    dev.set_limits_mc(-10_000, 85_125).unwrap();
    assert_eq!(dev.bus().regs[reg::TLOW_LIMIT as usize] as i16, -1_280);
    assert_eq!(dev.bus().regs[reg::THIGH_LIMIT as usize] as i16, 10_896);

    // Valid negative and positive user temperature offset.
    dev.set_offset_mc(-1_250).unwrap();
    assert_eq!(dev.bus().regs[reg::TEMP_OFFSET as usize] as i16, -160);
    assert_eq!(dev.read_offset_mc(), Ok(-1_250));

    dev.set_offset_mc(2_500).unwrap();
    assert_eq!(dev.read_offset_mc(), Ok(2_500));
}

#[test]
fn eeprom_unlock_busy_transition_and_timeout() {
    let mut bus = MockTmp117Bus::new(ADDR_GND);
    bus.eeprom_busy_reads_remaining = 3; // Busy for 3 polls, ready on 4th
    let mut dev = Tmp117::with_default_address(bus);
    let mut delay = MockDelay::new();

    dev.unlock_eeprom().unwrap();
    assert_eq!(
        dev.bus().regs[reg::EEPROM_UL as usize],
        reg::EEPROM_UNLOCK_BIT
    );

    dev.wait_eeprom_ready(&mut delay).unwrap();
    assert_eq!(delay.total_ns, 3_000_000); // 3 x 1 ms

    // Already ready -> 0 extra delay
    dev.wait_eeprom_ready(&mut delay).unwrap();
    assert_eq!(delay.total_ns, 3_000_000);

    // Stuck busy times out cleanly after 20 ms
    dev.bus_mut().eeprom_stuck_busy = true;
    assert_eq!(dev.wait_eeprom_ready(&mut delay), Err(Status::TIMED_OUT));
    assert_eq!(delay.total_ns, 23_000_000); // +20 ms
}

#[test]
fn temperature_reads_polymorphic_contract_and_error_recovery() {
    let mut bus = MockTmp117Bus::new(ADDR_GND);
    // +25.125 °C = 3216 LSB
    bus.regs[reg::TEMP_RESULT as usize] = 3_216u16;
    let mut dev = Tmp117::with_default_address(bus);

    assert_eq!(dev.read_raw(), Ok(3_216));
    assert_eq!(dev.read_temp_mc(), Ok(25_125));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_513));

    {
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(2_513));
        assert_eq!(sensor.read_temp_c_x10(), Ok(251));
    }

    // Negative temperature: -40.250 °C = -5152 LSB
    dev.bus_mut().regs[reg::TEMP_RESULT as usize] = (-5_152i16) as u16;
    assert_eq!(dev.read_raw(), Ok(-5_152));
    assert_eq!(dev.read_temp_mc(), Ok(-40_250));
    {
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(-4_025));
        assert_eq!(sensor.read_temp_c_x10(), Ok(-403));
    }

    // Transient bus error propagates and subsequent reads recover cleanly.
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_temp_mc(), Err(Status::BUSY));
    assert_eq!(dev.read_temp_mc(), Ok(-40_250));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockTmp117Bus::new(ADDR_GND);
    bus.record_writes = false;
    let mut dev = Tmp117::with_default_address(bus);
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        assert!(dev.probe().is_ok());
        assert!(dev.read_status().is_ok());
        assert!(dev.trigger_one_shot().is_ok());
        assert!(dev.set_limits_mc(-10_000, 80_000).is_ok());
        assert!(dev.set_offset_mc(125).is_ok());
        assert!(dev.read_offset_mc().is_ok());
        assert!(dev.unlock_eeprom().is_ok());
        assert!(dev.wait_eeprom_ready(&mut delay).is_ok());
        assert!(dev.read_raw().is_ok());
        assert!(dev.read_temp_mc().is_ok());
        assert!(TempSensor::read_temp_c_x100(&mut dev).is_ok());
        assert!(TempSensor::read_temp_c_x10(&mut dev).is_ok());
    });
    assert_eq!(allocs, 0);
}
