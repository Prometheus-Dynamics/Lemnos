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
