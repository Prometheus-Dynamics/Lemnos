use lemnos_driver_indicator::pattern::{DEFAULTS, draw, draw_rgb, next_change, parse, sample_rgb};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn pattern_parse_and_render_allocate_nothing() {
    let (_, allocs) = allocations(|| {
        for text in DEFAULTS {
            let p = parse(text, 128).unwrap();
            let mut rgba = [0u8; 32];
            let mut rgb = [0u8; 24];
            draw(&p, 8, Some(500), 125, &mut rgba);
            draw_rgb(&p, 8, Some(500), 125, &mut rgb);
            let _ = sample_rgb(&p, Some(500), 125);
            let _ = next_change(&p, 8, 125);
        }
    });
    assert_eq!(allocs, 0);
}
