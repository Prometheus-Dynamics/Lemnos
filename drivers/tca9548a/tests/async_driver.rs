#![cfg(feature = "async")]

use lemnos_driver_tca9548a::{DEFAULT_ADDRESS, Status, Tca9548a};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn async_channel_switching_and_read_match_sync() {
    let bus = MockI2c::new()
        .with_raw_target(DEFAULT_ADDRESS)
        .with_registers(DEFAULT_ADDRESS, 0, &[0x03])
        .with_pending_polls(1);
    let mut mux = Tca9548a::with_default_address(bus.clone());

    block_on(async {
        assert_eq!(
            mux.select_channel_async(8).await,
            Err(Status::INVALID_ARGUMENT)
        );
        mux.select_channel_async(0).await.unwrap();
        mux.select_channel_async(1).await.unwrap();
        mux.select_mask_async(0x03).await.unwrap();
        assert_eq!(mux.read_mask_async().await.unwrap(), 0x03);
        mux.disable_all_async().await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(mux.select_channel_async(2).await, Err(Status::BUSY));
        assert_eq!(mux.cached_mask(), None);
    });
    assert_eq!(
        bus.target(DEFAULT_ADDRESS).unwrap().raw_writes,
        vec![vec![0x01], vec![0x02], vec![0x03], vec![0x00]]
    );
}

#[test]
fn async_steady_state_switching_allocates_nothing() {
    let bus = MockI2c::new()
        .with_raw_target(DEFAULT_ADDRESS)
        .with_registers(DEFAULT_ADDRESS, 0, &[0x01])
        .with_pending_polls(1);
    bus.set_logging(false);
    let mut mux = Tca9548a::with_default_address(bus);

    let (_, allocs) = allocations(|| {
        block_on(async {
            mux.select_channel_async(0).await.unwrap();
            mux.select_channel_async(1).await.unwrap();
            let _ = mux.read_mask_async().await.unwrap();
            mux.disable_all_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
