use lemnos_driver_ft5x06::{
    ChipFamily, DEFAULT_ADDRESS, Ft5x06, InterruptMode, Status, TouchEvent, TouchPoint,
    VENDOR_ID_FOCALTECH, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ft5x06(chip_id: u8, vendor_id: u8) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(
            DEFAULT_ADDRESS,
            reg::LIB_VERSION_H as u16,
            &[
                0x30, 0x02,    // LIB_VERSION = 0x3002
                chip_id, // 0xA3 CHIP_ID
                0x00,    // 0xA4 G_MODE
                0x00,    // 0xA5 PWR_MODE
                0x07,    // 0xA6 FIRMID
                0x00,    // 0xA7 reserved
                vendor_id,
            ],
        )
}

fn encode_point(event: TouchEvent, id: u8, x: u16, y: u16, weight: u8, area: u8) -> [u8; 6] {
    let xh = ((event as u8) << 6) | ((x >> 8) as u8 & 0x0F);
    let xl = (x & 0xFF) as u8;
    let yh = (id << 4) | ((y >> 8) as u8 & 0x0F);
    let yl = (y & 0xFF) as u8;
    [xh, xl, yh, yl, weight, area << 4]
}

#[test]
fn rejects_invalid_addresses_max_points_and_floating_bus_probe() {
    let bus = mock_ft5x06(0x55, VENDOR_ID_FOCALTECH);
    assert_eq!(
        Ft5x06::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ft5x06::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ft5x06::new(bus.clone(), DEFAULT_ADDRESS)
            .unwrap()
            .with_max_points(0)
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ft5x06::new(bus, DEFAULT_ADDRESS)
            .unwrap()
            .with_max_points(6)
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    // Floating bus (0xFF) or dead bus (0x00) fails probe with NO_DEVICE.
    for (cid, vid) in [(0x00, 0x11), (0x55, 0x00), (0xFF, 0xFF)] {
        let bad_bus = mock_ft5x06(cid, vid);
        let mut touch = Ft5x06::new(bad_bus, DEFAULT_ADDRESS).unwrap();
        assert_eq!(touch.probe(), Err(Status::NO_DEVICE));
        assert_eq!(touch.family(), None);
    }
}

#[test]
fn probes_ft5x06_and_ft6x36_and_polls_multi_touch_events() {
    // 5-point FT5x06 (chip_id = 0x55).
    let bus = mock_ft5x06(0x55, VENDOR_ID_FOCALTECH);
    let mut touch = Ft5x06::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    let info = touch.probe().unwrap();
    assert_eq!(info.chip_id, 0x55);
    assert_eq!(info.vendor_id, VENDOR_ID_FOCALTECH);
    assert_eq!(info.firmware_version, 0x07);
    assert_eq!(info.library_version, 0x3002);
    assert_eq!(touch.family(), Some(ChipFamily::Ft5x06));
    assert_eq!(touch.max_points(), 5);

    // Populate 5 simultaneous touches with Down, Contact, Up events.
    let mut frame = [0u8; 2 + 5 * 6];
    frame[0] = 0x10; // gesture
    frame[1] = 5; // 5 active contacts
    frame[2..8].copy_from_slice(&encode_point(TouchEvent::Down, 0, 100, 200, 32, 4));
    frame[8..14].copy_from_slice(&encode_point(TouchEvent::Contact, 1, 800, 480, 48, 6));
    frame[14..20].copy_from_slice(&encode_point(TouchEvent::Up, 2, 1024, 600, 0, 1));
    frame[20..26].copy_from_slice(&encode_point(TouchEvent::Contact, 3, 2048, 1024, 25, 3));
    frame[26..32].copy_from_slice(&encode_point(TouchEvent::Down, 4, 4095, 4095, 60, 15));
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &frame);

    let report = touch.poll().unwrap();
    assert_eq!(report.gesture, 0x10);
    assert_eq!(report.count, 5);
    assert!(!report.is_empty());
    assert_eq!(
        report.points()[0],
        TouchPoint {
            id: 0,
            event: TouchEvent::Down,
            x: 100,
            y: 200,
            weight: 32,
            area: 4,
        }
    );
    assert_eq!(report.points()[1].event, TouchEvent::Contact);
    assert_eq!((report.points()[1].x, report.points()[1].y), (800, 480));
    assert_eq!(report.points()[2].event, TouchEvent::Up);
    assert_eq!(report.points()[2].id, 2);
    assert_eq!((report.points()[4].x, report.points()[4].y), (4095, 4095));

    // Empty report (no fingers touching).
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &[0x00, 0x00]);
    let empty = touch.poll().unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.points().len(), 0);

    // Out-of-range hardware count (0x0F) returns IO error.
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &[0x00, 0x0F]);
    assert_eq!(touch.poll(), Err(Status::IO));

    // 2-point FT6336U (chip_id = 0x64) auto-caps max_points to 2 and rejects count=3.
    let bus6 = mock_ft5x06(0x64, VENDOR_ID_FOCALTECH);
    let mut ft6 = Ft5x06::new(bus6.clone(), DEFAULT_ADDRESS).unwrap();
    let info6 = ft6.probe().unwrap();
    assert_eq!(info6.family(), ChipFamily::Ft6x36);
    assert_eq!(ft6.max_points(), 2);
    let _ = bus6
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &[0x00, 0x03]);
    assert_eq!(ft6.poll(), Err(Status::IO));

    // Configuration writes and bus error propagation.
    ft6.set_threshold(22).unwrap();
    ft6.set_interrupt_mode(InterruptMode::Trigger).unwrap();
    ft6.set_active_period(12).unwrap();
    assert_eq!(bus6.register(DEFAULT_ADDRESS, reg::TH_GROUP as u16), 22);
    assert_eq!(bus6.register(DEFAULT_ADDRESS, reg::G_MODE as u16), 0x01);
    assert_eq!(
        bus6.register(DEFAULT_ADDRESS, reg::PERIOD_ACTIVE as u16),
        12
    );

    bus6.fail_next(ErrorKind::Busy);
    assert_eq!(ft6.poll(), Err(Status::BUSY));
}

#[test]
fn steady_state_polling_allocates_nothing() {
    let bus = mock_ft5x06(0x55, VENDOR_ID_FOCALTECH);
    let mut frame = [0u8; 2 + 5 * 6];
    frame[1] = 2;
    frame[2..8].copy_from_slice(&encode_point(TouchEvent::Down, 0, 320, 240, 20, 2));
    frame[8..14].copy_from_slice(&encode_point(TouchEvent::Contact, 1, 640, 480, 30, 3));
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &frame);

    let mut touch = Ft5x06::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    touch.probe().unwrap();
    let _ = touch.poll().unwrap();
    bus.set_logging(false);

    let (report, allocs) = allocations(|| touch.poll().unwrap());
    assert_eq!(allocs, 0);
    assert_eq!(report.count, 2);
}

#[test]
fn generic_touch_controller_trait_polls_ft5x06_without_alloc() {
    use lemnos_driver_ft5x06::TouchController;

    fn poll_generic<T: TouchController>(dev: &mut T) -> (usize, usize, u16, u16) {
        let report = dev.poll_touch().unwrap().unwrap();
        let p = report.points()[0];
        (dev.max_points(), report.len(), p.x, p.y)
    }

    let bus = mock_ft5x06(0x55, VENDOR_ID_FOCALTECH);
    let mut frame = [0u8; 2 + 5 * 6];
    frame[1] = 2;
    frame[2..8].copy_from_slice(&encode_point(TouchEvent::Down, 0, 320, 240, 20, 2));
    frame[8..14].copy_from_slice(&encode_point(TouchEvent::Contact, 1, 640, 480, 30, 3));
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &frame);

    let mut touch = Ft5x06::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    touch.probe().unwrap();
    let _ = poll_generic(&mut touch);
    bus.set_logging(false);

    let (got, allocs) = allocations(|| poll_generic(&mut touch));
    assert_eq!(allocs, 0);
    assert_eq!(got, (5, 2, 320, 240));
}
