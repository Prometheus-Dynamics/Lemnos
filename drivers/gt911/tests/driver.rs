use lemnos_driver_gt911::{
    ADDR_PRIMARY, ADDR_SECONDARY, Controller, GT911_MAX_POINTS, GT9271_MAX_POINTS, Gt911,
    ProductInfo, Status, TouchPoint, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_controller(addr: u8, product_id: &[u8; 4], x_max: u16, y_max: u16) -> MockI2c {
    let mut info = [0u8; 11];
    info[0..4].copy_from_slice(product_id);
    info[4..6].copy_from_slice(&0x1060_u16.to_le_bytes());
    info[6..8].copy_from_slice(&x_max.to_le_bytes());
    info[8..10].copy_from_slice(&y_max.to_le_bytes());
    info[10] = 0x03;

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::PRODUCT_ID, &info)
}

fn mock_gt911(addr: u8, x_max: u16, y_max: u16) -> MockI2c {
    mock_controller(addr, b"911\0", x_max, y_max)
}

fn encode_point(id: u8, x: u16, y: u16, size: u16) -> [u8; 8] {
    let [xl, xh] = x.to_le_bytes();
    let [yl, yh] = y.to_le_bytes();
    let [sl, sh] = size.to_le_bytes();
    [id, xl, xh, yl, yh, sl, sh, 0x00]
}

#[test]
fn rejects_invalid_addresses_and_probes_primary_or_secondary() {
    let bus = MockI2c::new();
    assert_eq!(
        Gt911::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Gt911::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(Gt911::probe(bus).unwrap_err(), Status::NO_DEVICE);

    // Primary 0x5D found directly (GT911 -> 5 max points).
    let bus_primary = mock_gt911(ADDR_PRIMARY, 1024, 600);
    let mut touch = Gt911::probe(bus_primary).unwrap();
    assert_eq!(touch.address(), ADDR_PRIMARY);
    assert_eq!(touch.controller(), Some(Controller::Gt911));
    assert_eq!(touch.max_points(), GT911_MAX_POINTS);
    let info = touch.read_info().unwrap();
    assert_eq!(
        info,
        ProductInfo {
            product_id: *b"911\0",
            firmware_version: 0x1060,
            x_max: 1024,
            y_max: 600,
            vendor_id: 0x03,
        }
    );
    assert_eq!(info.product_id_str(), Some("911"));
    assert!(info.is_gt911());
    assert!(!info.is_gt9271());
    assert_eq!(touch.read_resolution(), Ok((1024, 600)));

    // Falls back to secondary 0x14 when 0x5D NACKs (GT9271 -> 10 max points).
    let bus_secondary = mock_controller(ADDR_SECONDARY, b"9271", 800, 1280);
    let mut touch2 = Gt911::probe(bus_secondary).unwrap();
    assert_eq!(touch2.address(), ADDR_SECONDARY);
    assert_eq!(touch2.controller(), Some(Controller::Gt9271));
    assert_eq!(touch2.max_points(), GT9271_MAX_POINTS);
    let info2 = touch2.read_info().unwrap();
    assert_eq!(info2.product_id_str(), Some("9271"));
    assert!(info2.is_gt9271());
    assert_eq!(touch2.read_resolution(), Ok((800, 1280)));

    // Non-GT911 product ID at 0x5D is rejected by probe().
    let wrong = MockI2c::new()
        .with_target(ADDR_PRIMARY, AddressWidth::Bits16)
        .with_registers(ADDR_PRIMARY, reg::PRODUCT_ID, b"1234");
    assert_eq!(Gt911::probe(wrong).unwrap_err(), Status::NO_DEVICE);
}

#[test]
fn polls_up_to_five_touch_points_clears_status_and_handles_release() {
    let mut raw_points = [0u8; GT911_MAX_POINTS * 8];
    let expected = [
        TouchPoint {
            id: 0,
            x: 100,
            y: 200,
            size: 32,
        },
        TouchPoint {
            id: 1,
            x: 512,
            y: 300,
            size: 48,
        },
        TouchPoint {
            id: 2,
            x: 1023,
            y: 599,
            size: 16,
        },
        TouchPoint {
            id: 3,
            x: 42,
            y: 77,
            size: 24,
        },
        TouchPoint {
            id: 4,
            x: 800,
            y: 400,
            size: 60,
        },
    ];
    for (i, p) in expected.iter().enumerate() {
        raw_points[i * 8..(i + 1) * 8].copy_from_slice(&encode_point(p.id, p.x, p.y, p.size));
    }

    let bus =
        mock_gt911(ADDR_PRIMARY, 1024, 600).with_registers(ADDR_PRIMARY, reg::POINT_1, &raw_points);
    let mut touch = Gt911::new(bus.clone(), ADDR_PRIMARY).unwrap();

    // Buffer not ready -> Ok(None), status left untouched.
    assert_eq!(touch.poll(), Ok(None));

    // Buffer ready with 5 touches + large_detect flag (0x80 | 0x40 | 5 = 0xC5).
    let bus = bus.with_registers(ADDR_PRIMARY, reg::STATUS, &[0xC5]);
    let mut touch = Gt911::new(bus.clone(), ADDR_PRIMARY).unwrap();
    let report = touch.poll().unwrap().expect("touch report");
    assert_eq!(report.count, 5);
    assert!(report.large_detect);
    assert!(!report.have_key);
    assert_eq!(report.points(), &expected);
    // STATUS must be cleared to 0x00 after read.
    assert_eq!(bus.register(ADDR_PRIMARY, reg::STATUS), 0x00);

    // Next poll sees STATUS == 0x00 -> Ok(None).
    assert_eq!(touch.poll(), Ok(None));

    // Finger-up event: BUFFER_READY set with count == 0 (0x80).
    let bus = bus.with_registers(ADDR_PRIMARY, reg::STATUS, &[0x80]);
    let mut touch = Gt911::new(bus.clone(), ADDR_PRIMARY).unwrap();
    let release = touch.poll().unwrap().expect("release report");
    assert!(release.is_empty());
    assert_eq!(release.points(), &[]);
    assert_eq!(bus.register(ADDR_PRIMARY, reg::STATUS), 0x00);
}

#[test]
fn gt9271_polls_all_ten_touch_points_and_rejects_above_ten() {
    let mut raw_points = [0u8; GT9271_MAX_POINTS * 8];
    let mut expected = [TouchPoint::default(); GT9271_MAX_POINTS];
    for (i, slot) in expected.iter_mut().enumerate() {
        let p = TouchPoint {
            id: i as u8,
            x: (i as u16) * 70 + 10,
            y: (i as u16) * 110 + 20,
            size: 16 + (i as u16) * 4,
        };
        *slot = p;
        raw_points[i * 8..(i + 1) * 8].copy_from_slice(&encode_point(p.id, p.x, p.y, p.size));
    }

    let bus = mock_controller(ADDR_PRIMARY, b"9271", 800, 1280)
        .with_registers(ADDR_PRIMARY, reg::POINT_1, &raw_points)
        .with_registers(ADDR_PRIMARY, reg::STATUS, &[0x80 | 10]);
    let mut touch = Gt911::probe(bus.clone()).unwrap();
    let report = touch.poll().unwrap().expect("10-point touch report");
    assert_eq!(report.count, 10);
    assert_eq!(report.points(), &expected);
    assert_eq!(bus.register(ADDR_PRIMARY, reg::STATUS), 0x00);

    // Count 11 exceeds GT9271's 10-point limit -> IO and STATUS cleared.
    let bus = bus.with_registers(ADDR_PRIMARY, reg::STATUS, &[0x80 | 11]);
    let mut touch = Gt911::probe(bus.clone()).unwrap();
    assert_eq!(touch.poll(), Err(Status::IO));
    assert_eq!(bus.register(ADDR_PRIMARY, reg::STATUS), 0x00);
}

#[test]
fn rejects_corrupt_contact_count_and_recovers_from_bus_errors() {
    // GT911 reporting count = 9 (> 5): refuse with IO and clear STATUS.
    let bus =
        mock_gt911(ADDR_PRIMARY, 1024, 600).with_registers(ADDR_PRIMARY, reg::STATUS, &[0x89]);
    let mut touch = Gt911::new(bus.clone(), ADDR_PRIMARY)
        .unwrap()
        .with_controller(Controller::Gt911);
    assert_eq!(touch.poll(), Err(Status::IO));
    assert_eq!(bus.register(ADDR_PRIMARY, reg::STATUS), 0x00);

    // Transient bus NACK propagates and subsequent poll recovers cleanly.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(touch.poll(), Err(Status::IO));
    assert_eq!(touch.poll(), Ok(None));
}

#[test]
fn steady_state_polling_allocates_nothing() {
    use lemnos_hal::i2c::I2c;

    let pt = encode_point(0, 320, 240, 20);
    let bus = mock_gt911(ADDR_PRIMARY, 1024, 600)
        .with_registers(ADDR_PRIMARY, reg::POINT_1, &pt)
        .with_registers(ADDR_PRIMARY, reg::STATUS, &[0x81]);
    bus.set_logging(false);
    let mut touch = Gt911::new(bus, ADDR_PRIMARY).unwrap();

    // Warm up once before counting.
    assert!(touch.poll().unwrap().is_some());

    let [st_hi, st_lo] = reg::STATUS.to_be_bytes();
    let ((), count) = allocations(|| {
        for _ in 0..200 {
            touch
                .bus_mut()
                .write(ADDR_PRIMARY, &[st_hi, st_lo, 0x81])
                .unwrap();
            let report = touch.poll().unwrap().expect("active touch");
            assert_eq!(report.count, 1);
            let _ = touch.read_info().unwrap();
            let _ = touch.read_resolution().unwrap();
        }
    });
    assert_eq!(count, 0, "steady-state GT911 polling allocated");
}

#[test]
fn generic_touch_controller_trait_polls_gt911_without_alloc() {
    use lemnos_driver_gt911::{TouchController, TouchEvent};

    fn poll_generic<T: TouchController>(dev: &mut T) -> (usize, u16, u16) {
        let report = dev.poll_touch().unwrap().unwrap();
        assert_eq!(report.len(), 1);
        let p = report.points()[0];
        assert_eq!(p.event, TouchEvent::Contact);
        (dev.max_points(), p.x, p.y)
    }

    let pt = encode_point(1, 512, 300, 24);
    let bus = mock_gt911(ADDR_PRIMARY, 1024, 600)
        .with_registers(ADDR_PRIMARY, reg::POINT_1, &pt)
        .with_registers(ADDR_PRIMARY, reg::STATUS, &[0x81]);
    let mut touch = Gt911::probe(bus.clone()).unwrap();
    let _ = poll_generic(&mut touch);
    let _ = bus
        .clone()
        .with_registers(ADDR_PRIMARY, reg::STATUS, &[0x81]);
    bus.set_logging(false);

    let (got, allocs) = allocations(|| poll_generic(&mut touch));
    assert_eq!(allocs, 0);
    assert_eq!(got, (GT911_MAX_POINTS, 512, 300));
}
