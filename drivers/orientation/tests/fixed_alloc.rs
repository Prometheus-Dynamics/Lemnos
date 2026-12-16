use lemnos_driver_orientation::fusion::fixed::{ComplementaryFixed, tilt_from_accel_mg};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn fixed_point_complementary_filter_allocates_nothing() {
    let mut filter = ComplementaryFixed::default();
    let (_, allocs) = allocations(|| {
        let _ = tilt_from_accel_mg([0, 500, 866]).unwrap();
        // Moving phase
        for _ in 0..100 {
            let _ = filter.update([0, 500, 866], [1_000, -500, 25_000], 5_000);
        }
        // Stationary table-settle & stillness bias capture phase
        for _ in 0..100 {
            let _ = filter.update([0, 0, 1000], [1_200, -900, 1_500], 10_000);
        }
    });
    assert_eq!(allocs, 0);
}
