use lemnos_driver_ds3231::{DEFAULT_ADDRESS, DateTime, Ds3231, RtcClock, Status, reg};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ds3231() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        // Power-on state: 2000-01-01 (day 1 = weekday 0) 00:00:00, EOSC=1, OSF=1, temp=+25.25 C.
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
}

#[test]
fn validates_addresses_and_calendar_dates() {
    let bus = MockI2c::new();
    assert_eq!(
        Ds3231::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ds3231::new(bus, 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut rtc = Ds3231::with_default_address(mock_ds3231());
    let invalid = DateTime {
        year: 2026,
        month: 2,
        day: 29,
        weekday: 0,
        hour: 0,
        minute: 0,
        second: 0,
    };
    assert_eq!(rtc.set_time(invalid), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn detects_osf_sets_and_reads_bcd_time_temp_and_controls() {
    let bus = mock_ds3231();
    let mut rtc = Ds3231::with_default_address(bus.clone());

    // Initially OSF is set: read_time refuses, read_time_raw reports oscillator_stopped.
    assert_eq!(rtc.is_oscillator_stopped(), Ok(true));
    assert_eq!(rtc.read_time(), Err(Status::INVALID_ARGUMENT));
    let raw = rtc.read_time_raw().unwrap();
    assert!(raw.oscillator_stopped);
    assert_eq!(raw.datetime.year, 2000);
    assert_eq!(raw.datetime.weekday, 0);

    // Die temperature reads +25.25 C (+2525 x100, +253 x10) zero-float.
    assert_eq!(rtc.read_temp_c_x100(), Ok(2525));
    assert_eq!(rtc.read_temp_c_x10(), Ok(253));

    // Set time: 2026-11-27 (Fri = weekday 5 -> DS3231 DAY = 6) 14:35:42.
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 14,
        minute: 35,
        second: 42,
    };
    rtc.set_time(dt).unwrap();

    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::SECONDS)), 0x42);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MINUTES)), 0x35);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::HOURS)), 0x14);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::DAY)), 0x06);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::DATE)), 0x27);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::MONTH_CENTURY)),
        0x11
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::YEAR)), 0x26);
    // EOSC cleared in CONTROL, OSF cleared in STATUS (EN32KHZ preserved).
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONTROL)) & 0x80,
        0
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::STATUS)) & 0x80,
        0
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::STATUS)) & 0x08,
        0x08
    );

    assert_eq!(rtc.is_oscillator_stopped(), Ok(false));
    assert_eq!(rtc.read_time(), Ok(dt));

    // 32 kHz output, aging offset, temp conversion trigger.
    rtc.set_32khz_output(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::STATUS)) & 0x08,
        0
    );
    rtc.set_aging_offset(-5).unwrap();
    assert_eq!(rtc.aging_offset(), Ok(-5));
    rtc.trigger_temp_conversion().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONTROL)) & (1 << 5),
        1 << 5
    );

    // Negative temperature -0.25 C (0xFF, 0xC0).
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::TEMP_MSB), &[0xFF, 0xC0]);
    assert_eq!(rtc.read_temp_c_x100(), Ok(-25));
    assert_eq!(rtc.read_temp_c_x10(), Ok(-3));

    // Corrupt BCD nibble refused with IO; bus error propagates.
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::SECONDS), &[0x0F]);
    assert_eq!(rtc.read_time(), Err(Status::IO));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(rtc.read_temp_c_x10(), Err(Status::BUSY));
}

#[test]
fn generic_rtc_clock_trait_and_steady_state_allocate_nothing() {
    fn sync_generic<R: RtcClock>(rtc: &mut R, dt: DateTime) -> DateTime {
        rtc.set_time(dt).unwrap();
        assert!(!rtc.is_oscillator_stopped().unwrap());
        rtc.read_time().unwrap()
    }

    let bus = mock_ds3231();
    let mut rtc = Ds3231::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 18,
        minute: 45,
        second: 0,
    };
    assert_eq!(sync_generic(&mut rtc, dt), dt);
    assert_eq!(rtc.read_temp_c_x10(), Ok(253));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        let t = sync_generic(&mut rtc, dt);
        assert_eq!(rtc.read_temp_c_x10(), Ok(253));
        t
    });
    assert_eq!(allocs, 0);
    assert_eq!(got, dt);
}

#[test]
fn generic_temp_sensor_trait_reads_ds3231_without_alloc() {
    use lemnos_driver_ds3231::TempSensor;

    fn read_generic<T: TempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100().unwrap(),
            sensor.read_temp_c_x10().unwrap(),
        )
    }

    let bus = mock_ds3231();
    let mut rtc = Ds3231::with_default_address(bus.clone());
    assert_eq!(read_generic(&mut rtc), (2525, 253));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        let dyn_sensor: &mut dyn TempSensor = &mut rtc;
        read_generic(&mut { dyn_sensor })
    });
    assert_eq!(allocs, 0);
    assert_eq!(got, (2525, 253));
}

#[cfg(feature = "async")]
#[test]
fn generic_async_temp_sensor_reads_ds3231_without_alloc() {
    use lemnos_driver_ds3231::AsyncTempSensor;
    use lemnos_hal::mock::block_on;

    async fn read_generic_async<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100_async().await.unwrap(),
            sensor.read_temp_c_x10_async().await.unwrap(),
        )
    }

    let bus = mock_ds3231().with_pending_polls(1);
    let mut rtc = Ds3231::with_default_address(bus.clone());
    assert_eq!(block_on(read_generic_async(&mut rtc)), (2525, 253));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(read_generic_async(&mut rtc)));
    assert_eq!(allocs, 0);
    assert_eq!(got, (2525, 253));
}
