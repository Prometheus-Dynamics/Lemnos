use lemnos_driver_cst816::{
    CHIP_ID_CST816D, CHIP_ID_CST816S, CHIP_ID_CST816T, CHIP_ID_CST820, ChipVariant, Cst816,
    DEFAULT_ADDRESS, Gesture, Status, TouchController, TouchEvent, TouchReport, TouchSample, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_cst816(chip_id: u8, frame: [u8; 6]) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::GESTURE_ID), &frame)
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CHIP_ID),
            &[chip_id, 0x02, 0x05],
        )
}

#[test]
fn validates_address_and_probes_all_known_variants() {
    let bus = MockI2c::new();
    assert_eq!(
        Cst816::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Cst816::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Cst816::new(bus, DEFAULT_ADDRESS).is_ok());

    for (id, variant) in [
        (CHIP_ID_CST816S, ChipVariant::Cst816s),
        (CHIP_ID_CST816T, ChipVariant::Cst816t),
        (CHIP_ID_CST816D, ChipVariant::Cst816d),
        (CHIP_ID_CST820, ChipVariant::Cst820),
    ] {
        let mut dev = Cst816::with_default_address(mock_cst816(id, [0; 6]));
        let info = dev.probe().unwrap();
        assert_eq!(info.chip_id, id);
        assert_eq!(info.variant, Some(variant));
        assert_eq!(info.project_id, 0x02);
        assert_eq!(info.fw_version, 0x05);
    }

    let mut bad = Cst816::with_default_address(mock_cst816(0x99, [0; 6]));
    assert_eq!(bad.probe(), Err(Status::NO_DEVICE));
}

#[test]
fn reads_frame_controls_sleep_irq_and_handles_errors() {
    // Gesture = SlideRight (0x04), 1 finger, Down (0x00) | X = 120 (0x078), ID = 1 | Y = 240 (0x0F0)
    let frame_bytes = [0x04, 0x01, 0x00, 0x78, 0x10, 0xF0];
    let bus = mock_cst816(CHIP_ID_CST816S, frame_bytes);
    let mut dev = Cst816::with_default_address(bus.clone());

    let frame = dev.read_frame().unwrap();
    assert_eq!(frame.gesture, Gesture::SlideRight);
    assert_eq!(frame.finger_count, 1);
    assert_eq!(
        frame.point,
        Some(TouchSample {
            id: 1,
            event: TouchEvent::Down,
            x: 120,
            y: 240,
            size: 0,
        })
    );

    dev.set_auto_sleep(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DIS_AUTO_SLEEP)),
        0x01
    );
    dev.set_auto_sleep(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DIS_AUTO_SLEEP)),
        0x00
    );

    dev.set_irq_control(0x60).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::IRQ_CTL)), 0x60);

    dev.enter_sleep().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SLEEP_MODE)),
        0x03
    );

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_frame(), Err(Status::IO));
    assert!(dev.read_frame().is_ok());
}

#[test]
fn polymorphic_touch_controller_polls_without_alloc() {
    fn poll_generic<T: TouchController>(touch: &mut T) -> TouchReport {
        assert_eq!(touch.max_points(), 1);
        touch.poll_touch().unwrap().unwrap()
    }

    let bus = mock_cst816(CHIP_ID_CST816D, [0x05, 0x01, 0x80, 0xA0, 0x01, 0x20]);
    let mut dev = Cst816::with_default_address(bus.clone());

    let first = poll_generic(&mut dev);
    assert_eq!(first.len(), 1);
    assert_eq!(
        first.points()[0],
        TouchSample {
            id: 0,
            event: TouchEvent::Contact,
            x: 0x0A0,
            y: 0x120,
            size: 0,
        }
    );
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        let dyn_touch: &mut dyn TouchController = &mut dev;
        poll_generic(&mut { dyn_touch })
    });
    assert_eq!(allocs, 0, "polymorphic CST816 TouchController allocated");
    assert_eq!(got, first);
}
