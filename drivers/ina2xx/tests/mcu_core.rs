use lemnos_driver_ina2xx::chip::{
    Calibration, DEFAULT_ADDRESS, Ina, MANUFACTURER_TI, Model, ReadingMilli,
};
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ina260() -> MockI2c {
    // INA260 fixed LSBs: current = 1.25 mA/LSB, bus = 1.25 mV/LSB, power = 10 mW/LSB
    // 1000 counts -> 1250 mA, 4000 counts -> 5000 mV, 625 counts -> 6250 mW
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_word_register(DEFAULT_ADDRESS, 0xFE, &MANUFACTURER_TI.to_be_bytes())
        .with_word_register(DEFAULT_ADDRESS, 0xFF, &0x2270_u16.to_be_bytes())
        .with_word_register(DEFAULT_ADDRESS, 0x01, &1000_i16.to_be_bytes())
        .with_word_register(DEFAULT_ADDRESS, 0x02, &4000_u16.to_be_bytes())
        .with_word_register(DEFAULT_ADDRESS, 0x03, &625_u16.to_be_bytes())
}

#[test]
fn ina260_read_milli_and_zero_alloc_proof() {
    let mut bus = mock_ina260();
    let chip = Ina::new(
        Model::Ina260,
        DEFAULT_ADDRESS,
        Calibration::from_micro(0, 0),
    )
    .unwrap();
    chip.init(&mut bus).unwrap();

    let m = chip.read_milli(&mut bus).unwrap();
    assert_eq!(
        m,
        ReadingMilli {
            bus_mv: 5_000,
            shunt_uv: 2_500, // 1250 mA * 2 mOhm integrated shunt
            current_ma: 1_250,
            power_mw: 6_250,
            die_temp_c_x10: None,
        }
    );

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = chip.read_fixed(&mut bus).unwrap();
        let _ = chip.read_milli(&mut bus).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn ina260_async_init_read_and_zero_alloc_proof() {
    use lemnos_hal::mock::block_on;

    let mut bus = mock_ina260().with_pending_polls(1);
    let chip = Ina::new(
        Model::Ina260,
        DEFAULT_ADDRESS,
        Calibration::from_micro(0, 0),
    )
    .unwrap();

    block_on(async {
        assert_eq!(
            chip.manufacturer_async(&mut bus).await.unwrap(),
            MANUFACTURER_TI
        );
        chip.init_async(&mut bus).await.unwrap();
        let m = chip.read_milli_async(&mut bus).await.unwrap();
        assert_eq!(m.bus_mv, 5_000);
        assert_eq!(m.current_ma, 1_250);
        assert_eq!(m.power_mw, 6_250);
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = chip.read_fixed_async(&mut bus).await.unwrap();
            let _ = chip.read_milli_async(&mut bus).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_power_monitor_trait_reads_ina260_without_alloc() {
    use lemnos_driver_ina2xx::chip::{InaI2c, PowerMonitor, PowerSample};

    fn read_generic<P: PowerMonitor>(dev: &mut P) -> PowerSample {
        dev.read_power().unwrap()
    }

    let bus = mock_ina260();
    let mut dev = InaI2c::new(
        bus.clone(),
        Model::Ina260,
        DEFAULT_ADDRESS,
        Calibration::from_micro(0, 0),
    )
    .unwrap();
    dev.init().unwrap();
    let expected = PowerSample {
        bus_mv: 5_000,
        shunt_uv: 2_500,
        current_ma: 1_250,
        power_mw: 6_250,
    };
    assert_eq!(read_generic(&mut dev), expected);
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| read_generic(&mut dev));
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_power_monitor_trait_reads_ina260_without_alloc() {
    use lemnos_driver_ina2xx::chip::{AsyncPowerMonitor, InaI2c, PowerSample};
    use lemnos_hal::mock::block_on;

    async fn read_generic_async<P: AsyncPowerMonitor>(dev: &mut P) -> PowerSample {
        dev.read_power_async().await.unwrap()
    }

    let bus = mock_ina260().with_pending_polls(1);
    let mut dev = InaI2c::new(
        bus.clone(),
        Model::Ina260,
        DEFAULT_ADDRESS,
        Calibration::from_micro(0, 0),
    )
    .unwrap();
    block_on(dev.init_async()).unwrap();
    let expected = PowerSample {
        bus_mv: 5_000,
        shunt_uv: 2_500,
        current_ma: 1_250,
        power_mw: 6_250,
    };
    assert_eq!(block_on(read_generic_async(&mut dev)), expected);
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| block_on(read_generic_async(&mut dev)));
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}

fn mock_ina238(raw_temp: i16) -> MockI2c {
    // INA238: manufacturer 0x3E = 0x5449, device 0x3F = 0x2381, die temp 0x06 = 12-bit MSB-aligned (0.125 C/LSB)
    let reg06 = ((raw_temp << 4) as u16).to_be_bytes();
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_word_register(DEFAULT_ADDRESS, 0x3E, &MANUFACTURER_TI.to_be_bytes())
        .with_word_register(DEFAULT_ADDRESS, 0x3F, &0x2381_u16.to_be_bytes())
        .with_word_register(DEFAULT_ADDRESS, 0x06, &reg06)
}

#[test]
fn generic_temp_sensor_trait_reads_ina238_and_rejects_ina260_without_alloc() {
    use lemnos_core::Status;
    use lemnos_driver_ina2xx::chip::{InaI2c, TempSensor};

    fn read_generic<T: TempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100().unwrap(),
            sensor.read_temp_c_x10().unwrap(),
        )
    }

    // INA260 has no die temperature sensor -> NOT_SUPPORTED.
    let mut ina260 = InaI2c::new(
        mock_ina260(),
        Model::Ina260,
        DEFAULT_ADDRESS,
        Calibration::from_micro(0, 0),
    )
    .unwrap();
    assert_eq!(
        TempSensor::read_temp_c_x100(&mut ina260),
        Err(Status::NOT_SUPPORTED)
    );

    // INA238: 202 counts * 0.125 °C = +25.25 °C -> 2525 c_x100, 253 c_x10.
    let bus = mock_ina238(202);
    let mut ina238 = InaI2c::new(
        bus.clone(),
        Model::Ina238,
        DEFAULT_ADDRESS,
        Calibration::from_micro(10_000, 3_000_000),
    )
    .unwrap();
    assert_eq!(read_generic(&mut ina238), (2525, 253));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        let dyn_sensor: &mut dyn TempSensor = &mut ina238;
        read_generic(&mut { dyn_sensor })
    });
    assert_eq!(allocs, 0);
    assert_eq!(got, (2525, 253));
}

#[cfg(feature = "async")]
#[test]
fn generic_async_temp_sensor_reads_ina238_without_alloc() {
    use lemnos_driver_ina2xx::chip::{AsyncTempSensor, InaI2c};
    use lemnos_hal::mock::block_on;

    async fn read_generic_async<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100_async().await.unwrap(),
            sensor.read_temp_c_x10_async().await.unwrap(),
        )
    }

    // -84 counts * 0.125 °C = -10.50 °C -> -1050 c_x100, -105 c_x10.
    let bus = mock_ina238(-84).with_pending_polls(1);
    let mut ina238 = InaI2c::new(
        bus.clone(),
        Model::Ina238,
        DEFAULT_ADDRESS,
        Calibration::from_micro(10_000, 3_000_000),
    )
    .unwrap();
    assert_eq!(block_on(read_generic_async(&mut ina238)), (-1050, -105));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(read_generic_async(&mut ina238)));
    assert_eq!(allocs, 0);
    assert_eq!(got, (-1050, -105));
}
