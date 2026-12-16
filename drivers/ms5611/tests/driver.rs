mod common;

use common::{DATASHEET_COEFFS, DATASHEET_D1, DATASHEET_D2, Ms5611MockI2c, prom_with_crc};
use lemnos_driver_ms5611::{
    ALT_ADDRESS, BaroSample, Barometer, Calibration, DEFAULT_ADDRESS, Measurement, Ms5611,
    Oversampling, Status, TempSensor, cmd, crc4, is_valid_address,
};
use lemnos_hal::i2c::ErrorKind;
use lemnos_hal::mock::{FifoLength, MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn validates_addresses_and_accessors() {
    assert!(is_valid_address(DEFAULT_ADDRESS));
    assert!(is_valid_address(ALT_ADDRESS));
    for bad in [0x00, 0x08, 0x75, 0x78, 0xFF] {
        assert!(!is_valid_address(bad));
        assert_eq!(
            Ms5611::new(Ms5611MockI2c::new(bad), MockDelay::new(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_default =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());
    assert_eq!(dev_default.address(), DEFAULT_ADDRESS);
    assert_eq!(dev_default.oversampling(), Oversampling::Osr4096);
    assert_eq!(dev_default.calibration(), None);

    let mut dev_alt = Ms5611::new(
        Ms5611MockI2c::new(ALT_ADDRESS),
        MockDelay::new(),
        ALT_ADDRESS,
    )
    .unwrap()
    .with_oversampling(Oversampling::Osr256);
    assert_eq!(dev_alt.address(), ALT_ADDRESS);
    assert_eq!(dev_alt.oversampling(), Oversampling::Osr256);
    dev_alt.set_oversampling(Oversampling::Osr1024);
    assert_eq!(dev_alt.oversampling(), Oversampling::Osr1024);

    let (bus, delay) = dev_alt.release();
    assert_eq!(bus.expected_addr, ALT_ADDRESS);
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn requires_init_before_compensated_reads() {
    let mut dev =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());

    assert_eq!(dev.read_measurement(), Err(Status::FAILED_PRECONDITION));
    assert_eq!(dev.read_baro_fixed(), Err(Status::FAILED_PRECONDITION));
    assert_eq!(
        dev.read_temperature_only(),
        Err(Status::FAILED_PRECONDITION)
    );
    assert_eq!(dev.read_temperature_mc(), Err(Status::FAILED_PRECONDITION));
    assert_eq!(
        TempSensor::read_temp_c_x100(&mut dev),
        Err(Status::FAILED_PRECONDITION)
    );
    assert!(dev.bus().commands.is_empty());
    assert_eq!(dev.delay().total_ns, 0);
}

#[test]
fn init_and_datasheet_worked_example_end_to_end() {
    let mut dev =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());

    let expected_calib = Calibration {
        c1: DATASHEET_COEFFS[0],
        c2: DATASHEET_COEFFS[1],
        c3: DATASHEET_COEFFS[2],
        c4: DATASHEET_COEFFS[3],
        c5: DATASHEET_COEFFS[4],
        c6: DATASHEET_COEFFS[5],
    };

    assert_eq!(dev.init(), Ok(expected_calib));
    assert_eq!(dev.calibration(), Some(expected_calib));
    // Reset waits 3 ms; reading PROM takes no delay.
    assert_eq!(dev.delay().total_ns, 3_000_000);

    assert_eq!(dev.read_raw_d1(), Ok(DATASHEET_D1));
    assert_eq!(dev.read_raw_d2(), Ok(DATASHEET_D2));

    let m = dev.read_measurement().unwrap();
    assert_eq!(
        m,
        Measurement {
            pressure_pa: 100_009,
            temp_c_x100: 2_007,
            temp_mc: 20_079,
        }
    );

    // Temperature-only path runs only D2 conversion (no D1).
    let before_cmds = dev.bus().commands.len();
    assert_eq!(dev.read_temperature_only(), Ok(2_007));
    assert_eq!(
        &dev.bus().commands[before_cmds..],
        &[Oversampling::Osr4096.d2_command(), cmd::ADC_READ]
    );
    assert_eq!(dev.read_temperature_mc(), Ok(20_079));

    // Total delay: reset (3 ms) + 6 conversions at OSR 4096 (9100 us each).
    let expected_ns = 3_000_000 + 6 * (Oversampling::Osr4096.conversion_delay_us() as u64) * 1_000;
    assert_eq!(dev.delay().total_ns, expected_ns);
}

#[test]
fn all_oversampling_modes_and_delays() {
    let mut dev =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());
    dev.init().unwrap();
    dev.delay_mut().total_ns = 0;
    dev.bus_mut().commands.clear();

    let modes = [
        (Oversampling::Osr256, 0x40u8, 0x50u8, 650u64),
        (Oversampling::Osr512, 0x42, 0x52, 1_200),
        (Oversampling::Osr1024, 0x44, 0x54, 2_300),
        (Oversampling::Osr2048, 0x46, 0x56, 4_600),
        (Oversampling::Osr4096, 0x48, 0x58, 9_100),
    ];

    let mut total_us = 0u64;
    let mut expected_cmds = Vec::new();
    for (osr, d1_cmd, d2_cmd, wait_us) in modes {
        assert_eq!(osr.d1_command(), d1_cmd);
        assert_eq!(osr.d2_command(), d2_cmd);
        assert_eq!(osr.conversion_delay_us(), wait_us as u32);
        dev.set_oversampling(osr);
        let m = dev.read_measurement().unwrap();
        assert_eq!(m.pressure_pa, 100_009);
        assert_eq!(m.temp_c_x100, 2_007);
        total_us += 2 * wait_us;
        expected_cmds.extend_from_slice(&[d1_cmd, cmd::ADC_READ, d2_cmd, cmd::ADC_READ]);
        assert_eq!(dev.delay().total_ns, total_us * 1_000);
    }

    assert_eq!(dev.bus().commands, expected_cmds);
}

#[test]
fn rejects_bad_prom_crc_and_stuck_bus() {
    let mut bus = Ms5611MockI2c::new(DEFAULT_ADDRESS);
    // Flip a CRC bit in prom[7].
    bus.prom[7] ^= 0x0001;
    let mut dev = Ms5611::with_default_address(bus, MockDelay::new());
    assert_eq!(dev.init(), Err(Status::IO));
    assert_eq!(dev.calibration(), None);

    // Stuck low (all zeros).
    dev.bus_mut().prom = [0x0000; 8];
    assert_eq!(dev.init(), Err(Status::IO));
    assert_eq!(dev.calibration(), None);

    // Stuck high (all 0xFFFF with matching CRC).
    let mut stuck_hi = [0xFFFF; 8];
    stuck_hi[7] = 0xFF00 | (crc4(&stuck_hi) as u16);
    dev.bus_mut().prom = stuck_hi;
    assert_eq!(dev.init(), Err(Status::IO));
    assert_eq!(dev.calibration(), None);

    // Restore valid PROM -> init succeeds cleanly.
    dev.bus_mut().prom = prom_with_crc(DATASHEET_COEFFS);
    assert!(dev.init().is_ok());
    assert!(dev.calibration().is_some());
}

#[test]
fn second_order_cold_and_very_cold_reads() {
    let mut dev =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());
    let calib = dev.init().unwrap();

    // Below 20 C, above -15 C.
    dev.bus_mut().d1 = 8_500_000;
    dev.bus_mut().d2 = ((calib.c5 as u32) << 8) - 592_000;
    let cold = dev.read_measurement().unwrap();
    assert_eq!(cold.temp_c_x100, -162);
    assert_eq!(cold.temp_mc, -1_611);
    assert_eq!(cold.pressure_pa, 85_095);
    assert_eq!(dev.read_temperature_only(), Ok(-162));

    // Below -15 C.
    dev.bus_mut().d1 = 8_000_000;
    dev.bus_mut().d2 = ((calib.c5 as u32) << 8) - 1_330_000;
    let very_cold = dev.read_measurement().unwrap();
    assert_eq!(very_cold.temp_c_x100, -3_312);
    assert_eq!(very_cold.temp_mc, -33_119);
    assert_eq!(very_cold.pressure_pa, 70_692);
    assert_eq!(dev.read_temperature_only(), Ok(-3_312));
}

#[test]
fn polymorphic_contracts_and_bus_error_recovery() {
    let mut dev =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());
    dev.init().unwrap();

    dev.bus_mut().fail_queue.push_back(ErrorKind::Bus);
    assert_eq!(dev.read_baro_fixed(), Err(Status::IO));

    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(TempSensor::read_temp_c_x100(&mut dev), Err(Status::BUSY));

    {
        let baro: &mut dyn Barometer = &mut dev;
        assert_eq!(
            baro.read_baro_fixed(),
            Ok(BaroSample {
                pressure_pa: 100_009,
                temp_c_x100: 2_007,
            })
        );
    }

    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(2_007));
    }
}

#[test]
fn works_with_hal_mock_i2c_and_fifo() {
    let prom = prom_with_crc(DATASHEET_COEFFS);
    let mut prom_bytes = [0u8; 16];
    for (idx, word) in prom.iter().enumerate() {
        let be = word.to_be_bytes();
        prom_bytes[idx * 2] = be[0];
        prom_bytes[idx * 2 + 1] = be[1];
    }

    let bus = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, cmd::PROM_READ_BASE as u16, &prom_bytes)
        .with_fifo(
            DEFAULT_ADDRESS,
            cmd::ADC_READ as u16,
            FifoLength::Bytes(0xF0),
        );

    let d1 = DATASHEET_D1.to_be_bytes();
    let d2 = DATASHEET_D2.to_be_bytes();
    bus.push_fifo(DEFAULT_ADDRESS, &[d1[1], d1[2], d1[3], d2[1], d2[2], d2[3]]);

    let mut dev = Ms5611::with_default_address(bus, MockDelay::new());
    assert!(dev.init().is_ok());
    assert_eq!(
        dev.read_baro_fixed(),
        Ok(BaroSample {
            pressure_pa: 100_009,
            temp_c_x100: 2_007,
        })
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = Ms5611MockI2c::new(DEFAULT_ADDRESS);
    bus.record_commands = false;
    let mut dev = Ms5611::with_default_address(bus, MockDelay::new());
    dev.init().unwrap();

    let ((), allocs) = allocations(|| {
        assert!(dev.reset().is_ok());
        assert!(dev.read_prom().is_ok());
        assert!(dev.read_raw_d1().is_ok());
        assert!(dev.read_raw_d2().is_ok());
        assert!(dev.read_measurement().is_ok());
        assert!(dev.read_temperature_only().is_ok());
        assert!(dev.read_temperature_mc().is_ok());
        assert!(Barometer::read_baro_fixed(&mut dev).is_ok());
        assert!(TempSensor::read_temp_c_x100(&mut dev).is_ok());
    });
    assert_eq!(allocs, 0);
}
