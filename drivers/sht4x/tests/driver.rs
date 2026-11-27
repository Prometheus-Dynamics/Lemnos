mod common;

use common::{Sht4xMockI2c, encode_words};
use lemnos_driver_sht4x::{
    ALT_ADDRESS, ALT_ADDRESS_46, DEFAULT_ADDRESS, HeaterPulse, HumiditySample, HumiditySensor,
    Measurement, Repeatability, Sht4x, Status, TempSensor, cmd, raw_rh_to_mpct, raw_temp_to_mc,
};
use lemnos_hal::i2c::ErrorKind;
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn validates_addresses_and_accessors() {
    for bad in [0x00, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Sht4x::new(Sht4xMockI2c::new(bad), MockDelay::new(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_default =
        Sht4x::with_default_address(Sht4xMockI2c::new(DEFAULT_ADDRESS), MockDelay::new());
    assert_eq!(dev_default.address(), DEFAULT_ADDRESS);
    assert_eq!(dev_default.repeatability(), Repeatability::High);

    let mut dev_alt = Sht4x::new(
        Sht4xMockI2c::new(ALT_ADDRESS),
        MockDelay::new(),
        ALT_ADDRESS,
    )
    .unwrap()
    .with_repeatability(Repeatability::Low);
    assert_eq!(dev_alt.address(), ALT_ADDRESS);
    assert_eq!(dev_alt.repeatability(), Repeatability::Low);
    dev_alt.set_repeatability(Repeatability::Medium);
    assert_eq!(dev_alt.repeatability(), Repeatability::Medium);

    let dev_46 = Sht4x::new(
        Sht4xMockI2c::new(ALT_ADDRESS_46),
        MockDelay::new(),
        ALT_ADDRESS_46,
    )
    .unwrap();
    assert_eq!(dev_46.address(), ALT_ADDRESS_46);
    let (bus, delay) = dev_46.release();
    assert_eq!(bus.expected_addr, ALT_ADDRESS_46);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn repeatabilities_and_delays_match_datasheet() {
    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    // T = 25.000 C (raw 26_214), RH = 50.001% (raw 29_360)
    bus.measurement_frame = encode_words(26_214, 29_360);
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());

    let expected = Measurement {
        temp_mc: 25_000,
        rh_mpct: 50_001,
    };

    assert_eq!(dev.measure_with(Repeatability::High), Ok(expected));
    assert_eq!(dev.delay().total_ns, 9_000_000);

    assert_eq!(dev.measure_with(Repeatability::Medium), Ok(expected));
    assert_eq!(dev.delay().total_ns, (9 + 5) * 1_000_000);

    assert_eq!(dev.measure_with(Repeatability::Low), Ok(expected));
    assert_eq!(dev.delay().total_ns, (9 + 5 + 2) * 1_000_000);

    dev.set_repeatability(Repeatability::Medium);
    assert_eq!(dev.measure(), Ok(expected));
    assert_eq!(dev.delay().total_ns, (9 + 5 + 2 + 5) * 1_000_000);

    assert_eq!(
        dev.bus().commands,
        vec![
            cmd::MEASURE_HIGH,
            cmd::MEASURE_MEDIUM,
            cmd::MEASURE_LOW,
            cmd::MEASURE_MEDIUM,
        ]
    );
}

#[test]
fn all_six_heater_pulses_and_delays() {
    let mut dev = Sht4x::with_default_address(Sht4xMockI2c::new(DEFAULT_ADDRESS), MockDelay::new());

    let cases = [
        (HeaterPulse::Mw200For1s, cmd::HEATER_200MW_1S, 1_100u64),
        (HeaterPulse::Mw200For100ms, cmd::HEATER_200MW_100MS, 110u64),
        (HeaterPulse::Mw110For1s, cmd::HEATER_110MW_1S, 1_100u64),
        (HeaterPulse::Mw110For100ms, cmd::HEATER_110MW_100MS, 110u64),
        (HeaterPulse::Mw20For1s, cmd::HEATER_20MW_1S, 1_100u64),
        (HeaterPulse::Mw20For100ms, cmd::HEATER_20MW_100MS, 110u64),
    ];

    let mut total_ms = 0u64;
    let mut expected_cmds = Vec::new();
    for (pulse, expected_cmd, wait_ms) in cases {
        assert_eq!(pulse.command(), expected_cmd);
        assert_eq!(pulse.delay_ms(), wait_ms as u32);
        assert!(dev.measure_with_heater(pulse).is_ok());
        total_ms += wait_ms;
        expected_cmds.push(expected_cmd);
        assert_eq!(dev.delay().total_ns, total_ms * 1_000_000);
    }
    assert_eq!(dev.bus().commands, expected_cmds);
}

#[test]
fn serial_soft_reset_and_crc_errors() {
    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    bus.serial_frame = encode_words(0x1357, 0x9BDF);
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());

    assert_eq!(dev.soft_reset(), Ok(()));
    assert_eq!(dev.delay().total_ns, 1_000_000);

    assert_eq!(dev.read_serial(), Ok(0x1357_9BDF));
    assert_eq!(dev.delay().total_ns, 2_000_000);

    // Corrupt word 0 CRC -> Status::IO on serial and measurement.
    dev.bus_mut().corrupt_word0_crc = true;
    assert_eq!(dev.read_serial(), Err(Status::IO));
    assert_eq!(dev.measure(), Err(Status::IO));
    dev.bus_mut().corrupt_word0_crc = false;

    // Corrupt word 1 CRC -> Status::IO on serial and measurement.
    dev.bus_mut().corrupt_word1_crc = true;
    assert_eq!(dev.read_serial(), Err(Status::IO));
    assert_eq!(dev.measure(), Err(Status::IO));
    dev.bus_mut().corrupt_word1_crc = false;

    assert_eq!(dev.read_serial(), Ok(0x1357_9BDF));
    assert_eq!(
        dev.bus().commands,
        vec![
            cmd::SOFT_RESET,
            cmd::READ_SERIAL,
            cmd::READ_SERIAL,
            cmd::MEASURE_HIGH,
            cmd::READ_SERIAL,
            cmd::MEASURE_HIGH,
            cmd::READ_SERIAL,
        ]
    );
}

#[test]
fn pure_32bit_conversions_and_clamping() {
    assert_eq!(raw_temp_to_mc(0), -45_000);
    assert_eq!(raw_temp_to_mc(26_214), 25_000);
    assert_eq!(raw_temp_to_mc(u16::MAX), 130_000);

    // RH formula starts at -6% and peaks at +119%, clamped to 0..=100_000 mpct.
    assert_eq!(raw_rh_to_mpct(0), 0);
    assert_eq!(raw_rh_to_mpct(3_145), 0);
    assert_eq!(raw_rh_to_mpct(3_146), 1);
    assert_eq!(raw_rh_to_mpct(29_360), 50_001);
    assert_eq!(raw_rh_to_mpct(55_574), 100_000);
    assert_eq!(raw_rh_to_mpct(u16::MAX), 100_000);

    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    // Extreme raw values: min temp (-45.00 C) & below-0% RH (clamped 0.00%)
    bus.measurement_frame = encode_words(0, 0);
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());
    assert_eq!(
        dev.read_humidity_fixed(),
        Ok(HumiditySample {
            rh_pct_x100: 0,
            temp_c_x100: -4_500,
        })
    );

    // Extreme raw values: max temp (+130.00 C) & above-100% RH (clamped 100.00%)
    dev.bus_mut().measurement_frame = encode_words(u16::MAX, u16::MAX);
    assert_eq!(
        dev.read_humidity_fixed(),
        Ok(HumiditySample {
            rh_pct_x100: 10_000,
            temp_c_x100: 13_000,
        })
    );
}

#[test]
fn polymorphic_contracts_and_bus_error_recovery() {
    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    bus.measurement_frame = encode_words(26_214, 29_360);
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());

    // Error propagation & clean recovery on subsequent reads.
    dev.bus_mut().fail_queue.push_back(ErrorKind::Bus);
    assert_eq!(dev.read_humidity_fixed(), Err(Status::IO));
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_temp_c_x100(), Err(Status::BUSY));
    assert_eq!(dev.delay().total_ns, 0);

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

    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(2_500));
    }

    dev.delay_mut().total_ns = 0;
    assert_eq!(dev.delay().total_ns, 0);
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    bus.record_commands = false;
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());

    let ((), allocs) = allocations(|| {
        assert!(dev.soft_reset().is_ok());
        assert!(dev.read_serial().is_ok());
        assert!(dev.measure().is_ok());
        assert!(dev.measure_with(Repeatability::Low).is_ok());
        assert!(dev.measure_with_heater(HeaterPulse::Mw20For100ms).is_ok());
        assert!(HumiditySensor::read_humidity_fixed(&mut dev).is_ok());
        assert!(TempSensor::read_temp_c_x100(&mut dev).is_ok());
    });
    assert_eq!(allocs, 0);
}
