extern crate alloc;

use alloc::vec::Vec;

use super::*;

/// The bit stream for one LED: its data bytes in G, R, B, W order, 3 SPI bytes each.
fn led(pixel: Rgbw, wire: Wire) -> Vec<u8> {
    [pixel.g, pixel.r, pixel.b, pixel.w][..wire.bytes()]
        .iter()
        .flat_map(|&byte| encode_spi_byte(byte))
        .collect()
}

#[test]
fn spi_frame_puts_each_led_at_its_physical_slot_with_offset() {
    let config = StripConfig::new(4, Wire::Rgbw).with_offset(1);
    let mut out = [0xaa; 48];
    let n = encode_spi(
        &config,
        [Rgbw::new(1, 2, 3, 4), Rgbw::rgb(0x102030)].into_iter(),
        &mut out,
    );
    assert_eq!(n, 48);
    // Logical 0 at physical 1, logical 1 at physical 2, the rest off.
    let off = led(Rgbw::new(0, 0, 0, 0), Wire::Rgbw);
    let expected = [
        off.clone(),
        led(Rgbw::new(1, 2, 3, 4), Wire::Rgbw),
        led(Rgbw::rgb(0x102030), Wire::Rgbw),
        off,
    ]
    .concat();
    assert_eq!(out.as_slice(), expected.as_slice());
    assert_eq!(config.physical(3), 0);
}

#[test]
fn output_folds_white_into_rgb_and_scales_brightness() {
    let config = StripConfig::new(1, Wire::Rgb).with_brightness(128);
    // 100 × 128/255 = 50, 20 → 10; 250 → 125; white folded in.
    assert_eq!(
        config.output(Rgbw::new(100, 0, 250, 20)),
        Rgbw::new(60, 10, 135, 0)
    );
    assert_eq!(Rgbw::rgb(0x123456).to_rgb(), 0x123456);
}

#[test]
fn spi_stream_encodes_three_bits_per_bit_in_grb_order() {
    assert_eq!(encode_spi_byte(0x00), [0x92, 0x49, 0x24]);
    assert_eq!(encode_spi_byte(0xff), [0xdb, 0x6d, 0xb6]);
    let config = StripConfig::new(2, Wire::Rgb);
    let mut out = [0; 18];
    assert_eq!(
        encode_spi(&config, [Rgbw::rgb(0xff0000)].into_iter(), &mut out),
        18
    );
    // Green 0, red 0xff, blue 0, then an off LED.
    assert_eq!(
        &out[..9],
        &[0x92, 0x49, 0x24, 0xdb, 0x6d, 0xb6, 0x92, 0x49, 0x24]
    );
    assert_eq!(&out[9..12], &encode_spi_byte(0));
    assert_eq!(StripConfig::new(3, Wire::Rgbw).spi_len(), 36);
    assert_eq!(Wire::from_name("rgbw"), Some(Wire::Rgbw));
}

#[test]
fn geometry_maps_logical_indices_round_the_ring() {
    let example = StripConfig::new(16, Wire::Rgb).with_offset(5);
    assert_eq!(
        (
            example.physical(0),
            example.physical(10),
            example.physical(11)
        ),
        (5, 15, 0)
    );
    let ccw = example.with_direction(Direction::Ccw);
    assert_eq!(
        (ccw.physical(0), ccw.physical(1), ccw.physical(6)),
        (5, 4, 15)
    );
    assert_eq!(Direction::from_name("ccw"), Some(Direction::Ccw));
}

#[test]
fn spi_byte_encoding_matches_the_bit_expansion_for_every_byte() {
    for byte in 0..=255u8 {
        assert_eq!(
            encode_spi_byte(byte),
            spi_byte_bits(byte),
            "byte {byte:#04x}"
        );
    }
}

#[test]
fn slice_wire_and_pulse_encoders_match_grb_order_without_alloc() {
    let config = StripConfig::new(2, Wire::Rgb).with_brightness(128);
    let pixels = [Rgbw::new(0xff, 0x00, 0x80, 0)];

    // Wire bytes: scaled(255, 128) = 128, scaled(0, 128) = 0, scaled(128, 128) = 64 -> G=0, R=128, B=64.
    assert_eq!(config.wire_len(), 6);
    let mut wire = [0xeeu8; 6];
    assert_eq!(encode_wire(&config, &pixels, &mut wire), 6);
    assert_eq!(wire, [0x00, 0x80, 0x40, 0x00, 0x00, 0x00]);

    // SPI slice wrapper matches encode_spi.
    let mut spi_a = [0u8; 18];
    let mut spi_b = [0u8; 18];
    assert_eq!(encode_spi_slice(&config, &pixels, &mut spi_a), 18);
    assert_eq!(encode_spi(&config, pixels.into_iter(), &mut spi_b), 18);
    assert_eq!(spi_a, spi_b);

    // Pulse symbols: 48 symbols (24 per RGB LED), MSB-first of [0x00, 0x80, 0x40] then zeros.
    assert_eq!(config.pulse_len(), 48);
    let mut pulses = [9u8; 48];
    assert_eq!(encode_pulses(&config, &pixels, 0u8, 1u8, &mut pulses), 48);
    // Byte 0 (G=0x00): bits 0..8 all 0.
    assert_eq!(&pulses[0..8], &[0; 8]);
    // Byte 1 (R=0x80): bit 0 is 1, rest 0.
    assert_eq!(&pulses[8..16], &[1, 0, 0, 0, 0, 0, 0, 0]);
    // Byte 2 (B=0x40): bit 1 is 1, rest 0.
    assert_eq!(&pulses[16..24], &[0, 1, 0, 0, 0, 0, 0, 0]);
    // Second LED (off): all 0.
    assert_eq!(&pulses[24..48], &[0; 24]);
}
