#![cfg(feature = "async")]

use lemnos_driver_ds3231::{AsyncRtcClock, DEFAULT_ADDRESS, DateTime, Ds3231, Status, reg};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ds3231() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::SECONDS),
            &[0x00, 0x00, 0x00, 0x01, 0x01, 0x01, 0x00],
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CONTROL),
            &[0x80, 0x88, 0x00, 0x19, 0x40],
        )
        .with_pending_polls(1)
}

#[test]
fn async_rtc_clock_temp_and_controls_match_sync() {
    let bus = mock_ds3231();
    let mut rtc = Ds3231::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 21,
        minute: 15,
        second: 30,
    };

    block_on(async {
        assert!(rtc.is_oscillator_stopped_async().await.unwrap());
        assert_eq!(rtc.read_time_async().await, Err(Status::INVALID_ARGUMENT));
        assert_eq!(rtc.read_temp_c_x100_async().await, Ok(2525));
        assert_eq!(rtc.read_temp_c_x10_async().await, Ok(253));

        rtc.set_time_async(dt).await.unwrap();
        assert!(!rtc.is_oscillator_stopped_async().await.unwrap());
        assert_eq!(rtc.read_time_async().await, Ok(dt));

        rtc.set_aging_offset_async(3).await.unwrap();
        assert_eq!(rtc.aging_offset_async().await, Ok(3));
        rtc.set_32khz_output_async(false).await.unwrap();
        rtc.trigger_temp_conversion_async().await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(rtc.read_time_async().await, Err(Status::BUSY));
    });
}

#[test]
fn generic_async_rtc_clock_trait_allocates_nothing() {
    async fn sync_generic_async<R: AsyncRtcClock>(rtc: &mut R, dt: DateTime) -> DateTime {
        rtc.set_time_async(dt).await.unwrap();
        assert!(!rtc.is_oscillator_stopped_async().await.unwrap());
        rtc.read_time_async().await.unwrap()
    }

    let bus = mock_ds3231();
    let mut rtc = Ds3231::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 22,
        minute: 0,
        second: 0,
    };
    assert_eq!(block_on(sync_generic_async(&mut rtc, dt)), dt);
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        block_on(async {
            let t = sync_generic_async(&mut rtc, dt).await;
            assert_eq!(rtc.read_temp_c_x10_async().await, Ok(253));
            t
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(got, dt);
}
