//! Steady-state reads of `rpi-throttled` allocate nothing.

use lemnos_contract_system_throttled::{SystemThrottled, ThrottledState};
use lemnos_driver_rpi_throttled::{RpiThrottled, SimWord};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn steady_state_read_allocates_nothing() {
    let sim = SimWord::new(0x5_0005);
    let mut driver = RpiThrottled::simulated(sim.clone());
    assert_eq!(driver.read().unwrap(), ThrottledState::from_raw(0x5_0005));

    let (state, allocs) = allocations(|| {
        let mut last = ThrottledState::default();
        for _ in 0..16 {
            last = driver.read().unwrap();
        }
        last
    });
    assert_eq!(allocs, 0, "rpi-throttled read allocated in steady state");
    assert_eq!(state.raw, 0x5_0005);
}
