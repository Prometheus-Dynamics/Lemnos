use std::collections::VecDeque;

use lemnos_driver_mcp4725::{
    ADDR_MAX, ADDR_MIN, CHANNEL_COUNT, DEFAULT_ADDRESS, DacChannel, DeviceStatus, MAX_RAW, Mcp4725,
    PowerDown, Status, cmd,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};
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
struct MockMcp4725Bus {
    expected_addr: u8,
    dac_raw: u16,
    dac_pd: PowerDown,
    eeprom_raw: u16,
    eeprom_pd: PowerDown,
    por: bool,
    busy_reads_remaining: u32,
    stuck_busy: bool,
    writes: Vec<Vec<u8>>,
    record_writes: bool,
    tx_count: usize,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockMcp4725Bus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            dac_raw: 0x800,
            dac_pd: PowerDown::Normal,
            eeprom_raw: 0x800,
            eeprom_pd: PowerDown::Normal,
            por: true,
            busy_reads_remaining: 0,
            stuck_busy: false,
            writes: Vec::new(),
            record_writes: true,
            tx_count: 0,
            fail_queue: VecDeque::new(),
        }
    }

    fn status_bytes(&mut self) -> [u8; 5] {
        let ready = if self.stuck_busy {
            false
        } else if self.busy_reads_remaining > 0 {
            self.busy_reads_remaining -= 1;
            false
        } else {
            true
        };
        let b0 = (u8::from(ready) << 7) | (u8::from(self.por) << 6) | ((self.dac_pd as u8) << 1);
        let b1 = ((self.dac_raw >> 4) & 0xFF) as u8;
        let b2 = ((self.dac_raw & 0x0F) << 4) as u8;
        let b3 = ((self.eeprom_pd as u8) << 5) | (((self.eeprom_raw >> 8) & 0x0F) as u8);
        let b4 = (self.eeprom_raw & 0xFF) as u8;
        [b0, b1, b2, b3, b4]
    }
}

impl ErrorType for MockMcp4725Bus {
    type Error = MockErr;
}

impl I2c for MockMcp4725Bus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.tx_count += 1;
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    if self.record_writes {
                        self.writes.push(bytes.to_vec());
                    }
                    match bytes.len() {
                        2 => {
                            // Fast Mode Write (C2=0, C1=0)
                            assert_eq!(bytes[0] & 0xC0, 0x00);
                            self.dac_pd = PowerDown::from_bits((bytes[0] >> 4) & 0x03);
                            self.dac_raw = (u16::from(bytes[0] & 0x0F) << 8) | u16::from(bytes[1]);
                        }
                        3 => {
                            let command = bytes[0] & 0xE0;
                            let pd = PowerDown::from_bits((bytes[0] >> 1) & 0x03);
                            let raw = (u16::from(bytes[1]) << 4) | (u16::from(bytes[2]) >> 4);
                            match command {
                                cmd::WRITE_DAC => {
                                    self.dac_pd = pd;
                                    self.dac_raw = raw;
                                }
                                cmd::WRITE_DAC_AND_EEPROM => {
                                    self.dac_pd = pd;
                                    self.dac_raw = raw;
                                    self.eeprom_pd = pd;
                                    self.eeprom_raw = raw;
                                }
                                other => panic!("unexpected MCP4725 command prefix: 0x{other:02X}"),
                            }
                        }
                        other => panic!("unexpected MCP4725 write length: {other}"),
                    }
                }
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 5);
                    buf.copy_from_slice(&self.status_bytes());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_hardware_address_range() {
    assert_eq!(
        Mcp4725::new(MockMcp4725Bus::new(0x5F), 0x5F).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Mcp4725::new(MockMcp4725Bus::new(0x68), 0x68).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    for addr in ADDR_MIN..=ADDR_MAX {
        let dev = Mcp4725::new(MockMcp4725Bus::new(addr), addr).unwrap();
        assert_eq!(dev.address(), addr);
        let bus = dev.release();
        assert_eq!(bus.tx_count, 0);
    }
}

#[test]
fn fast_write_dac_write_eeprom_polling_and_status_readback() {
    let bus = MockMcp4725Bus::new(DEFAULT_ADDRESS);
    let mut dev = Mcp4725::with_default_address(bus);
    let mut delay = MockDelay::new();

    // 2-byte Fast Mode Write
    dev.write_fast(0xABC, PowerDown::PullDown100k).unwrap();
    assert_eq!(dev.bus().writes.last().unwrap().as_slice(), &[0x2A, 0xBC]);

    // 3-byte Write DAC Register (0x40)
    dev.write_dac(0x345, PowerDown::PullDown1k).unwrap();
    assert_eq!(
        dev.bus().writes.last().unwrap().as_slice(),
        &[0x42, 0x34, 0x50]
    );

    // 3-byte Write DAC & EEPROM (0x60) with busy -> ready polling
    dev.bus_mut().busy_reads_remaining = 3;
    dev.write_eeprom_and_wait(0xDEF, PowerDown::Normal, &mut delay)
        .unwrap();
    assert_eq!(
        dev.bus().writes.last().unwrap().as_slice(),
        &[0x60, 0xDE, 0xF0]
    );
    assert_eq!(delay.total_ns, 3_000_000);

    let status = dev.read_status().unwrap();
    assert_eq!(
        status,
        DeviceStatus {
            eeprom_ready: true,
            power_on_reset: true,
            dac_power_down: PowerDown::Normal,
            dac_raw: 0xDEF,
            eeprom_power_down: PowerDown::Normal,
            eeprom_raw: 0xDEF,
        }
    );

    // Stuck busy times out after 60 ms
    dev.bus_mut().stuck_busy = true;
    let before_ns = delay.total_ns;
    assert_eq!(
        dev.write_eeprom_and_wait(0x100, PowerDown::PullDown500k, &mut delay),
        Err(Status::TIMED_OUT)
    );
    assert_eq!(delay.total_ns - before_ns, 60_000_000);
    dev.bus_mut().stuck_busy = false;

    // Voltage helper (1650 mV of 3300 mV -> raw 2048 = 0x800) uses Fast Mode Write Normal
    dev.set_voltage_mv(1_650, 3_300).unwrap();
    assert_eq!(dev.bus().writes.last().unwrap().as_slice(), &[0x08, 0x00]);

    // Power-down helper sends raw = 0 with requested PD via Fast Mode Write
    dev.power_down(PowerDown::PullDown500k).unwrap();
    assert_eq!(dev.bus().writes.last().unwrap().as_slice(), &[0x30, 0x00]);
}

#[test]
fn invalid_inputs_rejected_without_touching_bus() {
    let mut dev = Mcp4725::with_default_address(MockMcp4725Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    assert_eq!(
        dev.write_fast(MAX_RAW + 1, PowerDown::Normal),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_dac(MAX_RAW + 1, PowerDown::Normal),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_eeprom(MAX_RAW + 1, PowerDown::Normal),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.write_eeprom_and_wait(MAX_RAW + 1, PowerDown::Normal, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_voltage_mv(1_000, 0), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        dev.set_voltage_mv(3_301, 3_300),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_raw(1, 0), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_raw(0, MAX_RAW + 1), Err(Status::INVALID_ARGUMENT));

    assert_eq!(dev.bus().tx_count, 0);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn polymorphic_dac_channel_uses_fast_write_and_propagates_bus_errors() {
    let mut dev = Mcp4725::with_default_address(MockMcp4725Bus::new(DEFAULT_ADDRESS));

    {
        let dac: &mut dyn DacChannel = &mut dev;
        assert_eq!(dac.channel_count(), CHANNEL_COUNT);
        assert_eq!(dac.max_raw(), MAX_RAW);
        assert_eq!(dac.set_raw(0, 0x555), Ok(()));
        assert_eq!(dac.set_ratio_u16(0, u16::MAX), Ok(()));
        assert_eq!(dac.set_raw(1, 0), Err(Status::INVALID_ARGUMENT));
        assert_eq!(dac.set_raw(0, 4096), Err(Status::INVALID_ARGUMENT));
    }

    // Both valid writes must be 2-byte Fast Mode packets (zero EEPROM wear).
    assert_eq!(dev.bus().writes.len(), 2);
    assert_eq!(dev.bus().writes[0].as_slice(), &[0x05, 0x55]);
    assert_eq!(dev.bus().writes[1].as_slice(), &[0x0F, 0xFF]);

    // Bus error propagation and recovery
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.set_raw(0, 100), Err(Status::BUSY));
    assert_eq!(dev.set_raw(0, 100), Ok(()));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockMcp4725Bus::new(DEFAULT_ADDRESS);
    bus.record_writes = false;
    let mut dev = Mcp4725::with_default_address(bus);
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        assert!(dev.write_fast(1_024, PowerDown::Normal).is_ok());
        assert!(dev.write_dac(2_048, PowerDown::PullDown1k).is_ok());
        assert!(dev.write_eeprom(3_072, PowerDown::Normal).is_ok());
        assert!(
            dev.write_eeprom_and_wait(4_095, PowerDown::Normal, &mut delay)
                .is_ok()
        );
        assert!(dev.set_voltage_mv(1_650, 3_300).is_ok());
        assert!(dev.power_down(PowerDown::PullDown100k).is_ok());
        assert!(dev.read_status().is_ok());
        assert!(DacChannel::set_raw(&mut dev, 0, 512).is_ok());
        assert!(DacChannel::set_ratio_u16(&mut dev, 0, 32_768).is_ok());
    });
    assert_eq!(allocs, 0);
}
