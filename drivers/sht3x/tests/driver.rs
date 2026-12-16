use std::collections::VecDeque;

use lemnos_driver_sht3x::{
    ADDR_HIGH, ADDR_LOW, DEFAULT_ADDRESS, HumiditySample, HumiditySensor, PeriodicRate,
    Repeatability, Sht3x, Status, TempSensor, cmd, crc8,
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

#[derive(Debug, Default)]
struct MockShtBus {
    expected_addr: u8,
    writes: Vec<u16>,
    record_writes: bool,
    read_reply: [u8; 6],
    status_reply: [u8; 3],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockShtBus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            writes: Vec::new(),
            record_writes: true,
            read_reply: encode_measurement(26_214, 32_768),
            status_reply: encode_status(0x8010),
            fail_queue: VecDeque::new(),
        }
    }

    fn take_error(&mut self) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        Ok(())
    }
}

impl ErrorType for MockShtBus {
    type Error = MockErr;
}

impl I2c for MockShtBus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        self.take_error()?;
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        for op in operations {
            match op {
                Operation::Write(bytes) => {
                    assert_eq!(bytes.len(), 2, "SHT3x commands are always 16-bit");
                    let word = u16::from_be_bytes([bytes[0], bytes[1]]);
                    if self.record_writes {
                        self.writes.push(word);
                    }
                }
                Operation::Read(buf) => match buf.len() {
                    3 => buf.copy_from_slice(&self.status_reply),
                    6 => buf.copy_from_slice(&self.read_reply),
                    other => panic!("unexpected SHT3x read length: {other}"),
                },
            }
        }
        Ok(())
    }
}

fn encode_measurement(raw_t: u16, raw_rh: u16) -> [u8; 6] {
    let t = raw_t.to_be_bytes();
    let rh = raw_rh.to_be_bytes();
    [t[0], t[1], crc8(&t), rh[0], rh[1], crc8(&rh)]
}

fn encode_status(status: u16) -> [u8; 3] {
    let s = status.to_be_bytes();
    [s[0], s[1], crc8(&s)]
}

#[test]
fn rejects_out_of_range_addresses_and_accepts_valid_ones() {
    assert_eq!(
        Sht3x::new(MockShtBus::new(0), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Sht3x::new(MockShtBus::new(0), 0x07).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Sht3x::new(MockShtBus::new(0), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let dev_low = Sht3x::with_default_address(MockShtBus::new(DEFAULT_ADDRESS));
    assert_eq!(dev_low.address(), ADDR_LOW);
    assert_eq!(dev_low.repeatability(), Repeatability::High);
    assert!(!dev_low.is_periodic());

    let dev_high = Sht3x::new(MockShtBus::new(ADDR_HIGH), ADDR_HIGH)
        .unwrap()
        .with_repeatability(Repeatability::Medium);
    assert_eq!(dev_high.address(), ADDR_HIGH);
    assert_eq!(dev_high.repeatability(), Repeatability::Medium);
}

#[test]
fn status_heater_reset_and_crc_validation() {
    let mut bus = MockShtBus::new(ADDR_LOW);
    // Bit 15 alert_pending, bit 13 heater_on, bit 11 rh_alert, bit 10 temp_alert, bit 4 reset_detected, bit 1 command_failed, bit 0 write_crc_error
    bus.status_reply = encode_status(0b1010_1100_0001_0011);
    let mut dev = Sht3x::with_default_address(bus);
    let mut delay = MockDelay::new();

    let st = dev.read_status().unwrap();
    assert!(st.alert_pending());
    assert!(st.heater_on());
    assert!(st.rh_alert());
    assert!(st.temp_alert());
    assert!(st.reset_detected());
    assert!(st.command_failed());
    assert!(st.write_crc_error());

    // Corrupt status CRC -> Status::IO
    dev.bus_mut().status_reply[2] ^= 0x55;
    assert_eq!(dev.read_status(), Err(Status::IO));

    dev.clear_status().unwrap();
    dev.set_heater(true).unwrap();
    dev.set_heater(false).unwrap();
    dev.start_periodic(PeriodicRate::Mps2, Repeatability::Medium)
        .unwrap();
    assert!(dev.is_periodic());
    dev.soft_reset(&mut delay).unwrap();
    assert!(!dev.is_periodic());
    assert_eq!(delay.total_ns, 2_000_000);

    assert_eq!(
        dev.bus().writes,
        vec![
            cmd::READ_STATUS,
            cmd::READ_STATUS,
            cmd::CLEAR_STATUS,
            cmd::HEATER_ENABLE,
            cmd::HEATER_DISABLE,
            0x2220, // 2 mps medium
            cmd::SOFT_RESET,
        ]
    );
}

#[test]
fn single_shot_and_periodic_measurements_with_crc_checks() {
    let mut bus = MockShtBus::new(ADDR_LOW);
    // ~23.45 C -> raw_t = round((23.45 + 45) * 65535 / 175) = 25634
    // ~61.20 % -> raw_rh = round(61.20 * 65535 / 100) = 40107
    bus.read_reply = encode_measurement(25_634, 40_107);
    let mut dev = Sht3x::with_default_address(bus);
    let mut delay = MockDelay::new();

    let s_low = dev
        .measure_single_shot(Repeatability::Low, &mut delay)
        .unwrap();
    let s_med = dev
        .measure_single_shot(Repeatability::Medium, &mut delay)
        .unwrap();
    let s_high = dev
        .measure_single_shot(Repeatability::High, &mut delay)
        .unwrap();
    assert_eq!(delay.total_ns, (4 + 6 + 15) * 1_000_000);
    assert_eq!(
        s_low,
        HumiditySample {
            rh_pct_x100: 6_120,
            temp_c_x100: 2_345,
        }
    );
    assert_eq!(s_med, s_low);
    assert_eq!(s_high, s_low);

    // Corrupted measurement CRC fails with Status::IO
    dev.bus_mut().read_reply[2] ^= 0xFF;
    assert_eq!(
        dev.measure_single_shot(Repeatability::Low, &mut delay),
        Err(Status::IO)
    );
    dev.bus_mut().read_reply[2] ^= 0xFF;

    // Non-periodic read_humidity_fixed uses clock-stretched command.
    let stretched = dev.read_humidity_fixed().unwrap();
    assert_eq!(stretched, s_high);

    // Periodic mode switches read_humidity_fixed to FETCH_DATA (0xE000).
    dev.start_periodic(PeriodicRate::Mps1, Repeatability::High)
        .unwrap();
    assert!(dev.is_periodic());
    let fetched = dev.read_humidity_fixed().unwrap();
    assert_eq!(fetched, s_high);
    dev.stop_periodic().unwrap();
    assert!(!dev.is_periodic());

    assert_eq!(
        dev.bus().writes,
        vec![
            cmd::SINGLE_NO_STRETCH_LOW,
            cmd::SINGLE_NO_STRETCH_MED,
            cmd::SINGLE_NO_STRETCH_HIGH,
            cmd::SINGLE_NO_STRETCH_LOW,
            cmd::SINGLE_STRETCH_HIGH,
            0x2130, // 1 mps high
            cmd::FETCH_DATA,
            cmd::BREAK,
        ]
    );
}

#[test]
fn polymorphic_contracts_and_error_recovery() {
    let mut bus = MockShtBus::new(ADDR_LOW);
    bus.read_reply = encode_measurement(26_214, 32_768);
    let mut dev = Sht3x::with_default_address(bus);

    // Error propagation & recovery
    dev.bus_mut().fail_queue.push_back(ErrorKind::Bus);
    assert_eq!(dev.read_humidity_fixed(), Err(Status::IO));
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_temp_c_x100(), Err(Status::BUSY));

    // Polymorphic HumiditySensor
    {
        let hum: &mut dyn HumiditySensor = &mut dev;
        assert_eq!(
            hum.read_humidity_fixed(),
            Ok(HumiditySample {
                rh_pct_x100: 5_000,
                temp_c_x100: 2_500,
            })
        );
    }

    // Polymorphic TempSensor
    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(2_500));
    }
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockShtBus::new(ADDR_LOW);
    bus.record_writes = false;
    let mut dev = Sht3x::with_default_address(bus);
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        assert!(dev.read_status().is_ok());
        assert!(dev.clear_status().is_ok());
        assert!(dev.set_heater(true).is_ok());
        assert!(dev.set_heater(false).is_ok());
        assert!(
            dev.measure_single_shot(Repeatability::High, &mut delay)
                .is_ok()
        );
        assert!(
            dev.start_periodic(PeriodicRate::Mps4, Repeatability::High)
                .is_ok()
        );
        assert!(dev.fetch_periodic().is_ok());
        assert!(HumiditySensor::read_humidity_fixed(&mut dev).is_ok());
        assert!(TempSensor::read_temp_c_x100(&mut dev).is_ok());
        assert!(dev.stop_periodic().is_ok());
    });
    assert_eq!(allocs, 0);
}
