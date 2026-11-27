#![cfg(feature = "async")]

use lemnos_driver_pcf85063::{DEFAULT_ADDRESS, DateTime, LoadCapacitance, Pcf85063, Status, reg};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_rtc() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::SECONDS), &[0x80])
        .with_pending_polls(1)
}

#[test]
fn async_set_and_read_time_match_sync() {
    let bus = mock_rtc();
    let mut rtc = Pcf85063::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 14,
        minute: 35,
        second: 42,
    };

    block_on(async {
        assert!(rtc.is_oscillator_stopped_async().await.unwrap());
        rtc.set_load_capacitance_async(LoadCapacitance::Pf12_5)
            .await
            .unwrap();
        rtc.set_time_async(dt).await.unwrap();
        assert!(!rtc.is_oscillator_stopped_async().await.unwrap());
        assert_eq!(rtc.read_time_async().await.unwrap(), dt);

        rtc.write_ram_async(0xA5).await.unwrap();
        assert_eq!(rtc.read_ram_async().await.unwrap(), 0xA5);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(rtc.read_time_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_reads_allocate_nothing() {
    let bus = mock_rtc();
    let mut rtc = Pcf85063::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 14,
        minute: 35,
        second: 42,
    };
    block_on(rtc.set_time_async(dt)).unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            assert_eq!(rtc.read_time_async().await.unwrap(), dt);
            assert!(!rtc.is_oscillator_stopped_async().await.unwrap());
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_rtc_clock_trait_drives_pcf85063_without_alloc() {
    use lemnos_driver_pcf85063::AsyncRtcClock;

    async fn sync_generic_async<R: AsyncRtcClock>(rtc: &mut R, dt: DateTime) -> DateTime {
        rtc.set_time_async(dt).await.unwrap();
        assert!(!rtc.is_oscillator_stopped_async().await.unwrap());
        rtc.read_time_async().await.unwrap()
    }

    let bus = mock_rtc();
    let mut rtc = Pcf85063::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 14,
        minute: 35,
        second: 42,
    };
    assert_eq!(block_on(sync_generic_async(&mut rtc, dt)), dt);
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(sync_generic_async(&mut rtc, dt)));
    assert_eq!(allocs, 0);
    assert_eq!(got, dt);
}
