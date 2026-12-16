use lemnos_contract_lens::{Lens, Range};
use lemnos_driver_vcm::chip::{Chip, DEFAULT_ADDRESS, VcmI2c};
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn standalone_mcu_vcm_dw9714_and_ak7375_work_and_allocate_nothing() {
    // DW9714: raw 2-byte target, 10-bit (position << 4), 12 ms power-up wait.
    let bus = MockI2c::new().with_raw_target(DEFAULT_ADDRESS);
    let mut vcm = VcmI2c::new(bus.clone(), DEFAULT_ADDRESS, Chip::Dw9714).unwrap();
    let mut delay = MockDelay::new();
    vcm.init(&mut delay).unwrap();
    assert_eq!(delay.total_ns, 12_000_000);
    assert_eq!(vcm.range().unwrap(), Range { min: 0, max: 1023 });

    // Position 512 -> (512 << 4) = 0x2000 -> [0x20, 0x00]
    assert_eq!(vcm.move_to(512).unwrap(), 512);
    assert_eq!(vcm.position().unwrap(), 512);
    assert_eq!(
        bus.target(DEFAULT_ADDRESS).unwrap().raw_writes,
        vec![vec![0x20, 0x00]]
    );

    // Clamps above max_position (1023) and powers down with [0x80, 0x00].
    vcm.set_position(2000).unwrap();
    assert_eq!(vcm.current_position(), 1023);
    vcm.power_down().unwrap();
    assert_eq!(
        bus.target(DEFAULT_ADDRESS)
            .unwrap()
            .raw_writes
            .last()
            .unwrap(),
        &vec![0x80, 0x00]
    );

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        let _ = vcm.move_to(256).unwrap();
        let _ = vcm.move_to(768).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn standalone_mcu_vcm_async_ak7375_works_and_allocates_nothing() {
    use lemnos_hal::mock::block_on;

    let bus = MockI2c::new()
        .with_raw_target(DEFAULT_ADDRESS)
        .with_pending_polls(1);
    let mut vcm = VcmI2c::new(bus.clone(), DEFAULT_ADDRESS, Chip::Ak7375).unwrap();
    let mut delay = MockDelay::new();

    block_on(async {
        vcm.init_async(&mut delay).await.unwrap();
        assert_eq!(delay.total_ns, 10_000_000);
        // AK7375: 12-bit, max 4095, reg 0x00, shift 4
        assert_eq!(vcm.move_to_async(2048).await.unwrap(), 2048);
        assert_eq!(
            bus.target(DEFAULT_ADDRESS).unwrap().raw_writes,
            vec![vec![0x02, 0x00], vec![0x00, 0x80, 0x00]]
        );
        vcm.power_down_async().await.unwrap();
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = vcm.move_to_async(1024).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
