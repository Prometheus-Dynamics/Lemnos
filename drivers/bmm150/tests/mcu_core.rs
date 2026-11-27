use lemnos_contract_magnetometer::Magnetometer;
use lemnos_driver_bmm150::chip::{
    Bmm150I2c, CHIP_ID, Fault, REG_CHIP_ID, REG_DATA, REG_OP_MODE, REG_POWER, REG_REP_XY,
    REG_REP_Z, REG_TRIM_X1, REG_TRIM_Z2, REG_TRIM_Z4, Settings,
};
use lemnos_driver_bmm150::{DEFAULT_ADDRESS, DataRate, Preset};
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_bmm150() -> MockI2c {
    let mut trim_rest = [0u8; 10];
    trim_rest[0..2].copy_from_slice(&700_i16.to_le_bytes()); // z2
    trim_rest[2..4].copy_from_slice(&24_000_u16.to_le_bytes()); // z1
    trim_rest[4..6].copy_from_slice(&6_600_u16.to_le_bytes()); // xyz1

    // X=+160 (<<3), Y=-80 (<<3), Z=+320 (<<1), RHALL=6600 (<<2 | DRDY=1)
    let mut data = [0u8; 8];
    data[0..2].copy_from_slice(&(160_i16 << 3).to_le_bytes());
    data[2..4].copy_from_slice(&((-80_i16) << 3).to_le_bytes());
    data[4..6].copy_from_slice(&(320_i16 << 1).to_le_bytes());
    data[6..8].copy_from_slice(&((6_600_u16 << 2) | 1).to_le_bytes());

    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, REG_CHIP_ID, &[CHIP_ID])
        .with_registers(DEFAULT_ADDRESS, REG_TRIM_X1, &[0, 0])
        .with_registers(DEFAULT_ADDRESS, REG_TRIM_Z4, &[0, 0, 0, 0])
        .with_registers(DEFAULT_ADDRESS, REG_TRIM_Z2, &trim_rest)
        .with_registers(DEFAULT_ADDRESS, REG_DATA, &data)
}

#[test]
fn standalone_mcu_core_initializes_and_reads_fixed_and_tesla() {
    let bus = mock_bmm150();
    assert!(matches!(
        Bmm150I2c::new(bus.clone(), 0x00, Settings::default()),
        Err(Fault::Bus(_))
    ));

    let settings = Settings {
        preset: Preset::Regular,
        data_rate: DataRate::Hz20,
    };
    let mut mag = Bmm150I2c::new(bus.clone(), DEFAULT_ADDRESS, settings).unwrap();
    assert_eq!(mag.read_fixed(), Err(Fault::PoweredDown));

    let mut delay = MockDelay::new();
    mag.init(&mut delay).unwrap();
    assert_eq!(delay.total_ns, 3_000_000);
    assert_eq!(bus.register(DEFAULT_ADDRESS, REG_POWER), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, REG_REP_XY), 0x04);
    assert_eq!(bus.register(DEFAULT_ADDRESS, REG_REP_Z), 0x0E);
    assert_eq!(bus.register(DEFAULT_ADDRESS, REG_OP_MODE), 0b101 << 3);

    let fixed = mag.read_fixed().unwrap();
    assert!(fixed.x_ut16.unwrap() > 0);
    assert!(fixed.y_ut16.unwrap() < 0);
    assert!(fixed.z_ut16.unwrap() > 0);

    let vec = Magnetometer::read(&mut mag).unwrap();
    assert!(vec.x > 0.0 && vec.y < 0.0 && vec.z > 0.0);
}

#[test]
fn standalone_mcu_steady_state_reads_allocate_nothing() {
    let bus = mock_bmm150();
    let mut mag = Bmm150I2c::new(bus.clone(), DEFAULT_ADDRESS, Settings::default()).unwrap();
    let mut delay = MockDelay::new();
    mag.init(&mut delay).unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        let _ = mag.read_fixed().unwrap();
        let _ = Magnetometer::read(&mut mag).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn standalone_mcu_async_core_works_and_allocates_nothing() {
    use lemnos_hal::mock::block_on;

    let bus = mock_bmm150().with_pending_polls(1);
    let mut mag = Bmm150I2c::new(bus.clone(), DEFAULT_ADDRESS, Settings::default()).unwrap();
    let mut delay = MockDelay::new();

    block_on(async {
        mag.init_async(&mut delay).await.unwrap();
        assert_eq!(mag.chip_id_async().await.unwrap(), CHIP_ID);
        let fixed = mag.read_fixed_async().await.unwrap();
        assert!(fixed.x_ut16.unwrap() > 0);
        let vec = mag.read_tesla_async().await.unwrap();
        assert!(vec.x > 0.0 && vec.y < 0.0 && vec.z > 0.0);
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = mag.read_fixed_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_mag3axis_trait_reads_bmm150_without_alloc() {
    use lemnos_driver_bmm150::chip::{Mag3Axis, MagSample};

    fn read_generic<M: Mag3Axis>(mag: &mut M) -> MagSample {
        mag.read_mag_fixed().unwrap()
    }

    let bus = mock_bmm150();
    let mut mag = Bmm150I2c::new(bus.clone(), DEFAULT_ADDRESS, Settings::default()).unwrap();
    let mut delay = MockDelay::new();
    mag.init(&mut delay).unwrap();

    let expected = mag.read_fixed().unwrap().to_mag_sample().unwrap();
    assert!(expected.mag_nt[0] > 0 && expected.mag_nt[1] < 0 && expected.mag_nt[2] > 0);
    assert_eq!(read_generic(&mut mag), expected);
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| {
        let dyn_mag: &mut dyn Mag3Axis = &mut mag;
        read_generic(&mut { dyn_mag })
    });
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_mag3axis_reads_bmm150_without_alloc() {
    use lemnos_driver_bmm150::chip::{AsyncMag3Axis, MagSample};
    use lemnos_hal::mock::block_on;

    async fn read_generic_async<M: AsyncMag3Axis>(mag: &mut M) -> MagSample {
        mag.read_mag_fixed_async().await.unwrap()
    }

    let bus = mock_bmm150().with_pending_polls(1);
    let mut mag = Bmm150I2c::new(bus.clone(), DEFAULT_ADDRESS, Settings::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(mag.init_async(&mut delay)).unwrap();

    let expected = block_on(mag.read_fixed_async())
        .unwrap()
        .to_mag_sample()
        .unwrap();
    assert_eq!(block_on(read_generic_async(&mut mag)), expected);
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| block_on(read_generic_async(&mut mag)));
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}
