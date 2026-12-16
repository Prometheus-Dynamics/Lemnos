use lemnos_contract_display::{BandPlanError, DirtyBand, DirtyRectBandPlanner, Window};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn ppa_16px_aligned_planning_and_iteration_allocate_nothing() {
    let ((full_count, full_bytes, partial_band, tile_count, tile_bytes), allocs) =
        allocations(|| {
            let planner = DirtyRectBandPlanner::new(800, 480, 16, 61_440, 16).unwrap();

            let mut full_count = 0usize;
            let mut full_bytes = 0u32;
            for band in planner.plan_window(Window::full(800, 480)).unwrap() {
                full_count += 1;
                full_bytes += band.byte_len;
            }

            let mut partial = planner.plan_rect(13, 25, 190, 95).unwrap();
            let partial_band = partial.next().unwrap();
            assert!(partial.next().is_none());

            let tiled = DirtyRectBandPlanner::new(800, 480, 16, 8_192, 16).unwrap();
            let mut tile_count = 0usize;
            let mut tile_bytes = 0u32;
            for band in tiled.plan_rect(0, 0, 800, 480).unwrap() {
                tile_count += 1;
                tile_bytes += band.byte_len;
            }

            (full_count, full_bytes, partial_band, tile_count, tile_bytes)
        });

    assert_eq!(allocs, 0);
    assert_eq!(full_count, 15);
    assert_eq!(full_bytes, 800 * 480 * 2);
    assert_eq!(
        partial_band,
        DirtyBand {
            x: 0,
            y: 16,
            width: 208,
            height: 112,
            byte_len: 46_592,
        }
    );
    assert_eq!(tile_count, 120);
    assert_eq!(tile_bytes, 800 * 480 * 2);
}

#[test]
fn spi_scanline_strip_iteration_and_errors_allocate_nothing() {
    let ((strip_count, strip_bytes, last_band, err_small), allocs) = allocations(|| {
        let spi = DirtyRectBandPlanner::new(240, 320, 1, 4_096, 16).unwrap();
        let mut strip_count = 0usize;
        let mut strip_bytes = 0u32;
        let mut last_band = DirtyBand::default();
        for band in spi.plan_rect(0, 0, 240, 320).unwrap() {
            strip_count += 1;
            strip_bytes += band.byte_len;
            last_band = band;
        }

        let too_small = DirtyRectBandPlanner::new(800, 480, 16, 256, 16).unwrap();
        let err_small = too_small.plan_rect(0, 0, 800, 480);

        (strip_count, strip_bytes, last_band, err_small)
    });

    assert_eq!(allocs, 0);
    assert_eq!(strip_count, 40);
    assert_eq!(strip_bytes, 240 * 320 * 2);
    assert_eq!(
        last_band,
        DirtyBand {
            x: 0,
            y: 312,
            width: 240,
            height: 8,
            byte_len: 3_840,
        }
    );
    assert_eq!(
        err_small,
        Err(BandPlanError::SliceTooSmall {
            required_bytes: 512,
            max_bytes_per_slice: 256,
        })
    );
}
