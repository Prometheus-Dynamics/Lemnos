#![cfg(feature = "async")]

use lemnos_driver_mmc5603::{
    AsyncMag3Axis, AsyncTempSensor, DEFAULT_ADDRESS, MagSample, Mmc5603, PRODUCT_ID, SensorConfig,
    Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_mmc5603() -> MockI2c {
    let x: u32 = 524_288 + 8_000;
    let y: u32 = 524_288 - 4_000;
    let z: u32 = 524_288 + 2_000;
    let burst = [
        (x >> 12) as u8,
        ((x >> 4) & 0xFF) as u8,
        (y >> 12) as u8,
        ((y >> 4) & 0xFF) as u8,
        (z >> 12) as u8,
        ((z >> 4) & 0xFF) as u8,
        ((x & 0x0F) << 4) as u8,
        ((y & 0x0F) << 4) as u8,
        ((z & 0x0F) << 4) as u8,
    ];
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::XOUT0), &burst)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::TOUT), &[125])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS1), &[0xD0])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::PRODUCT_ID), &[PRODUCT_ID])
        .with_pending_polls(1)
}

#[test]
fn async_polymorphic_mag3axis_and_temp_sensor_allocate_nothing() {
    async fn poll_mag_async<M: AsyncMag3Axis>(m: &mut M) -> MagSample {
        m.read_mag_fixed_async().await.unwrap()
    }
    async fn poll_temp_async<T: AsyncTempSensor>(t: &mut T) -> (i16, i16) {
        (
            t.read_temp_c_x100_async().await.unwrap(),
            t.read_temp_c_x10_async().await.unwrap(),
        )
    }

    let bus = mock_mmc5603();
    let mut dev = Mmc5603::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let expected = MagSample {
        mag_nt: [50_000, -25_000, 12_500],
    };

    block_on(async {
        assert_eq!(dev.product_id_async().await, Ok(PRODUCT_ID));
        dev.init_async(SensorConfig::default(), &mut delay)
            .await
            .unwrap();
        assert_eq!(poll_mag_async(&mut dev).await, expected);
        assert_eq!(poll_temp_async(&mut dev).await, (2500, 250));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_mag_fixed_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 20_000_000);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            assert_eq!(poll_mag_async(&mut dev).await, expected);
            assert_eq!(poll_temp_async(&mut dev).await, (2500, 250));
        });
    });
    assert_eq!(allocs, 0, "async MMC5603 Mag3Axis/TempSensor allocated");
}
