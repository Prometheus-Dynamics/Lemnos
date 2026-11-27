use lemnos_driver_pcf85063::{DEFAULT_ADDRESS, DateTime, LoadCapacitance, Pcf85063, Status, reg};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_rtc() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        // Power-on state: OS bit set (0x80) at 2000-01-01 00:00:00.
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::SECONDS),
            &[0x80, 0x00, 0x00, 0x01, 0x06, 0x01, 0x00],
        )
}

#[test]
fn validates_addresses_and_calendar_dates() {
    let bus = MockI2c::new();
    assert_eq!(
        Pcf85063::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Pcf85063::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let leap_ok = DateTime {
        year: 2024,
        month: 2,
        day: 29,
        weekday: 4,
        hour: 23,
        minute: 59,
        second: 59,
    };
    assert!(leap_ok.is_valid());
    let leap_bad = DateTime {
        year: 2026,
        ..leap_ok
    };
    assert!(!leap_bad.is_valid());
    assert!(
        !DateTime {
            year: 1999,
            ..leap_ok
        }
        .is_valid()
    );
    assert!(
        !DateTime {
            second: 60,
            ..leap_ok
        }
        .is_valid()
    );

    let mut rtc = Pcf85063::with_default_address(mock_rtc());
    assert_eq!(rtc.set_time(leap_bad), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn detects_oscillator_stop_and_sets_reads_bcd_time_round_trip() {
    let bus = mock_rtc();
    let mut rtc = Pcf85063::with_default_address(bus.clone());

    // Initially OS flag is set: read_time refuses, read_time_raw reports oscillator_stopped.
    assert_eq!(rtc.is_oscillator_stopped(), Ok(true));
    assert_eq!(rtc.read_time(), Err(Status::INVALID_ARGUMENT));
    let raw = rtc.read_time_raw().unwrap();
    assert!(raw.oscillator_stopped);
    assert_eq!(raw.datetime.year, 2000);

    // Set time: 2026-11-27 (Fri = 5) 04:19:45.
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 4,
        minute: 19,
        second: 45,
    };
    rtc.set_time(dt).unwrap();

    // Check raw BCD registers and that STOP + OS bits are cleared after set_time.
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)) & (1 << 5),
        0
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::SECONDS)), 0x45);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MINUTES)), 0x19);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::HOURS)), 0x04);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::DAYS)), 0x27);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::WEEKDAYS)),
        0x05
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MONTHS)), 0x11);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::YEARS)), 0x26);

    assert_eq!(rtc.is_oscillator_stopped(), Ok(false));
    assert_eq!(rtc.read_time(), Ok(dt));

    // RAM byte, load capacitance, soft reset, and bus recovery.
    rtc.write_ram(0xA5).unwrap();
    assert_eq!(rtc.read_ram(), Ok(0xA5));

    rtc.set_load_capacitance(LoadCapacitance::Pf12_5).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)) & 1, 1);
    rtc.set_load_capacitance(LoadCapacitance::Pf7).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)) & 1, 0);

    rtc.soft_reset().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1)), 0x58);

    // Corrupt BCD nibble from hardware is refused cleanly with Status::IO.
    let bad_bus = bus.with_registers(DEFAULT_ADDRESS, u16::from(reg::SECONDS), &[0x0F]);
    let mut bad_rtc = Pcf85063::with_default_address(bad_bus.clone());
    assert_eq!(bad_rtc.read_time(), Err(Status::IO));

    bad_bus.fail_next(ErrorKind::Nack);
    assert_eq!(bad_rtc.read_ram(), Err(Status::IO));
    assert_eq!(bad_rtc.read_ram(), Ok(0xA5));
}

#[test]
fn steady_state_time_reads_allocate_nothing() {
    let bus = mock_rtc();
    bus.set_logging(false);
    let mut rtc = Pcf85063::with_default_address(bus);
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 12,
        minute: 34,
        second: 56,
    };
    rtc.set_time(dt).unwrap();
    let _ = rtc.read_time().unwrap();

    let ((), count) = allocations(|| {
        for _ in 0..200 {
            assert_eq!(rtc.read_time(), Ok(dt));
            assert_eq!(rtc.is_oscillator_stopped(), Ok(false));
        }
    });
    assert_eq!(count, 0, "steady-state PCF85063 reads allocated");
}

#[test]
fn generic_rtc_clock_trait_drives_pcf85063_without_alloc() {
    use lemnos_driver_pcf85063::RtcClock;

    fn sync_generic<R: RtcClock>(rtc: &mut R, dt: DateTime) -> DateTime {
        rtc.set_time(dt).unwrap();
        assert!(!rtc.is_oscillator_stopped().unwrap());
        rtc.read_time().unwrap()
    }

    let bus = mock_rtc();
    let mut rtc = Pcf85063::with_default_address(bus.clone());
    let dt = DateTime {
        year: 2026,
        month: 11,
        day: 27,
        weekday: 5,
        hour: 12,
        minute: 0,
        second: 0,
    };
    assert_eq!(sync_generic(&mut rtc, dt), dt);
    bus.set_logging(false);

    let (got, allocs) = allocations(|| sync_generic(&mut rtc, dt));
    assert_eq!(allocs, 0);
    assert_eq!(got, dt);
}
