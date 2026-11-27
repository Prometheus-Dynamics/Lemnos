//! Zero-alloc encoding checks: runs both with default features and with `--no-default-features`.

use lemnos_driver_ws2812::{Rgbw, StripConfig, Wire, encode_pulses, encode_spi_slice, encode_wire};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn slice_wire_and_pulse_encoders_allocate_nothing() {
    let config = StripConfig::new(4, Wire::Rgb).with_brightness(64);
    let pixels = [
        Rgbw::rgb(0xff0000),
        Rgbw::rgb(0x00ff00),
        Rgbw::rgb(0x0000ff),
        Rgbw::rgb(0xffffff),
    ];
    let mut spi = [0u8; 36];
    let mut wire = [0u8; 12];
    let mut pulses = [0u32; 96];

    // Warm up once before counting.
    let _ = encode_spi_slice(&config, &pixels, &mut spi);
    let _ = encode_wire(&config, &pixels, &mut wire);
    let _ = encode_pulses(&config, &pixels, 0x0001_0002, 0x0003_0004, &mut pulses);

    let ((), count) = allocations(|| {
        for _ in 0..500 {
            assert_eq!(encode_spi_slice(&config, &pixels, &mut spi), 36);
            assert_eq!(encode_wire(&config, &pixels, &mut wire), 12);
            assert_eq!(
                encode_pulses(&config, &pixels, 0x0001_0002, 0x0003_0004, &mut pulses),
                96
            );
        }
    });
    assert_eq!(count, 0, "ws2812 slice encoders allocated");
}
