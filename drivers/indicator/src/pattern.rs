//! The patterns a board gives each state, as text, and how each one draws a frame.
//!
//! A pattern is one of `off`, `solid`, `blink`, `chase` or `bar`, then its colour (`#rgb` or
//! `#rrggbb`), then its options: `period=MS` (blink and chase), `off=#rrggbb` (bar's unlit colour),
//! `brightness=N` (0 to 255, every kind). See the crate's documentation for what each one looks like.

#[cfg(feature = "alloc")]
use alloc::vec::Vec;

/// The shortest period a blink or chase may have, in milliseconds.
pub const MIN_PERIOD_MS: u32 = 100;

/// A colour, red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb(pub [u8; 3]);

/// What a pattern does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Off,
    Solid,
    Blink { period_ms: u32 },
    Chase { period_ms: u32 },
    Bar,
}

/// One state's pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pattern {
    pub kind: Kind,
    /// The lit colour.
    pub on: Rgb,
    /// The unlit colour (bar only; the rest of a pattern is black).
    pub off: Rgb,
    /// Scales every colour, 0 to 255.
    pub brightness: u8,
}

/// Why a pattern text was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

/// Parses `text`, with `default_brightness` where it sets none.
///
/// # Errors
///
/// When a word is unknown or repeated, a colour is not hex, a period is missing or under
/// [`MIN_PERIOD_MS`], or a pattern takes an option it doesn't have.
pub fn parse(text: &str, default_brightness: u8) -> Result<Pattern, Refused> {
    let mut words = text.split_whitespace();
    let kind_word = words.next().ok_or(Refused("the pattern is empty"))?;
    let kind_name = match kind_word {
        "off" => Kind::Off,
        "solid" => Kind::Solid,
        "blink" => Kind::Blink { period_ms: 0 },
        "chase" => Kind::Chase { period_ms: 0 },
        "bar" => Kind::Bar,
        _ => {
            return Err(Refused(
                "the pattern kind is not off, solid, blink, chase or bar",
            ));
        }
    };
    let mut on = None;
    let mut off = None;
    let mut period = None;
    let mut brightness = None;
    for word in words {
        if let Some(hex) = word.strip_prefix('#') {
            set_once(&mut on, parse_hex(hex)?, "the colour is given twice")?;
        } else if let Some(hex) = word.strip_prefix("off=#") {
            set_once(&mut off, parse_hex(hex)?, "off= is given twice")?;
        } else if let Some(ms) = word.strip_prefix("period=") {
            let ms: u32 = ms
                .parse()
                .map_err(|_| Refused("period is not a number of ms"))?;
            set_once(&mut period, ms, "period is given twice")?;
        } else if let Some(level) = word.strip_prefix("brightness=") {
            let level: u8 = level
                .parse()
                .map_err(|_| Refused("brightness is not 0 to 255"))?;
            set_once(&mut brightness, level, "brightness is given twice")?;
        } else {
            return Err(Refused(
                "an option is not colour, period=, off= or brightness=",
            ));
        }
    }
    let kind = match kind_name {
        Kind::Off => {
            if on.is_some() || off.is_some() || period.is_some() {
                return Err(Refused("off takes no colour or options but brightness="));
            }
            Kind::Off
        }
        Kind::Solid => {
            if off.is_some() || period.is_some() {
                return Err(Refused("solid takes a colour and brightness= only"));
            }
            Kind::Solid
        }
        Kind::Blink { .. } | Kind::Chase { .. } => {
            if off.is_some() {
                return Err(Refused("off= is for bar only"));
            }
            let period_ms = period.ok_or(Refused("blink and chase need period="))?;
            if period_ms < MIN_PERIOD_MS {
                return Err(Refused("period is under 100 ms"));
            }
            match kind_name {
                Kind::Blink { .. } => Kind::Blink { period_ms },
                _ => Kind::Chase { period_ms },
            }
        }
        Kind::Bar => {
            if period.is_some() {
                return Err(Refused("bar takes no period="));
            }
            Kind::Bar
        }
    };
    if kind != Kind::Off && on.is_none() {
        return Err(Refused("the pattern needs a colour"));
    }
    Ok(Pattern {
        kind,
        on: on.unwrap_or_default(),
        off: off.unwrap_or_default(),
        brightness: brightness.unwrap_or(default_brightness),
    })
}

fn set_once<T>(slot: &mut Option<T>, value: T, twice: &'static str) -> Result<(), Refused> {
    if slot.is_some() {
        return Err(Refused(twice));
    }
    *slot = Some(value);
    Ok(())
}

/// `rgb` or `rrggbb`, without the `#`.
fn parse_hex(hex: &str) -> Result<Rgb, Refused> {
    let bytes = hex.as_bytes();
    let nibble = |b: u8| -> Result<u8, Refused> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(Refused("a colour is not hex")),
        }
    };
    match bytes.len() {
        3 => {
            let r = nibble(bytes[0])?;
            let g = nibble(bytes[1])?;
            let b = nibble(bytes[2])?;
            Ok(Rgb([r * 17, g * 17, b * 17]))
        }
        6 => {
            let mut out = [0u8; 3];
            for (i, pair) in bytes.chunks(2).enumerate() {
                out[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
            }
            Ok(Rgb(out))
        }
        _ => Err(Refused("a colour is #rgb or #rrggbb")),
    }
}

/// The colour `c` at `brightness` (0 to 255), rounded.
fn scale(c: u8, brightness: u8) -> u8 {
    ((u32::from(c) * u32::from(brightness) + 127) / 255) as u8
}

fn scaled(colour: Rgb, brightness: u8) -> [u8; 4] {
    let [r, g, b] = colour.0;
    [
        scale(r, brightness),
        scale(g, brightness),
        scale(b, brightness),
        0,
    ]
}

/// Draws `pattern` on `count` LEDs into `frame` (4 bytes each: r, g, b, w), at `elapsed_ms` since
/// the state began. `progress` is per mille, or `None` for a state with none.
///
/// # Panics
///
/// When `frame` is not `count * 4` bytes.
pub fn draw(
    pattern: &Pattern,
    count: usize,
    progress: Option<u16>,
    elapsed_ms: u64,
    frame: &mut [u8],
) {
    assert_eq!(frame.len(), count * 4, "the frame is sized for the strip");
    let black = [0u8; 4];
    let on = scaled(pattern.on, pattern.brightness);
    let off = scaled(pattern.off, pattern.brightness);
    let state = FrameState::new(pattern.kind, count, progress, elapsed_ms);
    for (i, led) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let colour = if state.is_lit(i) {
            on
        } else if pattern.kind == Kind::Bar {
            off
        } else {
            black
        };
        led.copy_from_slice(&colour);
    }
}

/// Draws `pattern` on `count` LEDs into an RGB `frame` (3 bytes per LED: `r, g, b`), at
/// `elapsed_ms` since the state began, with zero allocation (suitable for driving WS2812 strips
/// directly on `#![no_std]` MCUs).
///
/// # Panics
///
/// When `frame` is not `count * 3` bytes.
pub fn draw_rgb(
    pattern: &Pattern,
    count: usize,
    progress: Option<u16>,
    elapsed_ms: u64,
    frame: &mut [u8],
) {
    assert_eq!(
        frame.len(),
        count * 3,
        "the RGB frame is sized for the strip"
    );
    let black = [0u8; 3];
    let on_rgba = scaled(pattern.on, pattern.brightness);
    let off_rgba = scaled(pattern.off, pattern.brightness);
    let on = [on_rgba[0], on_rgba[1], on_rgba[2]];
    let off = [off_rgba[0], off_rgba[1], off_rgba[2]];
    let state = FrameState::new(pattern.kind, count, progress, elapsed_ms);
    for (i, led) in frame.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        let colour = if state.is_lit(i) {
            on
        } else if pattern.kind == Kind::Bar {
            off
        } else {
            black
        };
        led.copy_from_slice(&colour);
    }
}

/// Samples a single-LED RGB color `[r, g, b]` for `pattern` at `elapsed_ms` (zero allocation).
pub fn sample_rgb(pattern: &Pattern, progress: Option<u16>, elapsed_ms: u64) -> [u8; 3] {
    let mut rgb = [0u8; 3];
    draw_rgb(pattern, 1, progress, elapsed_ms, &mut rgb);
    rgb
}

/// Precomputed per-frame state hoisted outside the per-LED loop.
enum FrameState {
    Constant(bool),
    Chase {
        count: usize,
        pos: usize,
        len: usize,
    },
    Bar {
        lit: usize,
    },
}

impl FrameState {
    fn new(kind: Kind, count: usize, progress: Option<u16>, elapsed_ms: u64) -> Self {
        match kind {
            Kind::Off => Self::Constant(false),
            Kind::Solid => Self::Constant(true),
            Kind::Blink { period_ms } => {
                let half = period_ms / 2;
                let full = half.saturating_mul(2);
                Self::Constant(rem_u64_by_u16_bound(elapsed_ms, full) < half)
            }
            Kind::Chase { period_ms } => Self::Chase {
                count,
                pos: chase_pos(count, period_ms, elapsed_ms),
                len: (count / 8).max(1),
            },
            Kind::Bar => Self::Bar {
                lit: progress.map_or(0, |p| bar_lit(p, count)),
            },
        }
    }

    fn is_lit(&self, i: usize) -> bool {
        match *self {
            Self::Constant(on) => on,
            Self::Chase { count, pos, len } => {
                if count == 0 {
                    false
                } else {
                    (i + count - pos) % count < len
                }
            }
            Self::Bar { lit } => i < lit,
        }
    }
}

/// Exact `n % d` for `1 <= d <= 65_535` (all valid `period_ms` are `<= 60_000`) using only
/// 32-bit remainders so 32-bit MCUs emit zero `__umoddi3` libcalls.
fn rem_u64_by_u16_bound(n: u64, d: u32) -> u32 {
    if d <= 1 {
        return 0;
    }
    if n <= u32::MAX as u64 {
        return (n as u32) % d;
    }
    let hi = (n >> 32) as u32;
    let lo = n as u32;
    let r = hi % d;
    let r = ((r << 16) | (lo >> 16)) % d;
    ((r << 16) | (lo & 0xFFFF)) % d
}

/// Exact `n / d` for `1 <= d <= 65_535` using only 32-bit divisions so 32-bit MCUs emit zero
/// `__udivdi3` libcalls.
fn div_u64_by_u16_bound(n: u64, d: u32) -> u64 {
    if d == 0 {
        return 0;
    }
    if n <= u32::MAX as u64 {
        return ((n as u32) / d) as u64;
    }
    let hi = (n >> 32) as u32;
    let lo = n as u32;
    let q_hi = hi / d;
    let r = hi % d;
    let mid = (r << 16) | (lo >> 16);
    let q_mid = mid / d;
    let r = mid % d;
    let low = (r << 16) | (lo & 0xFFFF);
    let q_lo = low / d;
    ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64)
}

/// The LED a chase's lit segment starts at: one LED per step, a revolution per period.
fn chase_pos(count: usize, period_ms: u32, elapsed_ms: u64) -> usize {
    if count == 0 || period_ms == 0 {
        return 0;
    }
    let rem_ms = rem_u64_by_u16_bound(elapsed_ms, period_ms);
    let step = div_u64_by_u16_bound(u64::from(rem_ms) * count as u64, period_ms) as usize;
    step % count
}

/// How many LEDs of a bar are lit at `progress` per mille, rounded to the nearest.
pub fn bar_lit(progress: u16, count: usize) -> usize {
    let p = u64::from(progress.min(1000));
    div_u64_by_u16_bound(p * count as u64 + 500, 1000) as usize
}

/// The first elapsed time (ms since the state began) after `elapsed_ms` at which `pattern` draws
/// something different, or `None` for a pattern that never changes.
pub fn next_change(pattern: &Pattern, count: usize, elapsed_ms: u64) -> Option<u64> {
    match pattern.kind {
        Kind::Off | Kind::Solid | Kind::Bar => None,
        Kind::Blink { period_ms } => {
            let half = u64::from(period_ms / 2);
            Some((elapsed_ms / half + 1) * half)
        }
        Kind::Chase { period_ms } => {
            if count == 0 {
                return None;
            }
            let period = u64::from(period_ms);
            let count = count as u64;
            // The step after this one begins at ceil((k + 1) * period / count).
            let step = (elapsed_ms * count) / period + 1;
            Some((step * period).div_ceil(count))
        }
    }
}

/// The default pattern strings for the six indicator states (`idle`, `receiving`, `writing`,
/// `verifying`, `done`, `failed`), zero-alloc.
pub const DEFAULTS: [&str; 6] = [
    "off",
    "blink #0040ff period=800",
    "bar #00c040 off=#001000",
    "chase #ffc000 period=1200",
    "solid #00ff00",
    "blink #ff0000 period=400",
];

/// The patterns for every state, in [`lemnos_contract_indicator::STATES`]'s order.
#[cfg(feature = "alloc")]
pub fn defaults() -> Vec<&'static str> {
    DEFAULTS.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_patterns_all_parse() {
        for text in DEFAULTS {
            parse(text, 255).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }

    #[test]
    fn draw_rgb_and_sample_rgb_render_without_alloc() {
        let p = parse("blink #ff8000 period=400 brightness=128", 255).unwrap();
        assert_eq!(sample_rgb(&p, None, 0), [128, 64, 0]);
        assert_eq!(sample_rgb(&p, None, 200), [0, 0, 0]);
        // Elapsed timestamps beyond u32::MAX wrap cleanly with exact period arithmetic.
        let large_base = 10_000_000_000u64; // 10 billion ms (multiple of 400)
        assert_eq!(sample_rgb(&p, None, large_base + 50), [128, 64, 0]);
        assert_eq!(sample_rgb(&p, None, large_base + 250), [0, 0, 0]);

        let chase = parse("chase #00ff00 period=1000", 255).unwrap();
        let mut frame_lo = [0u8; 24];
        let mut frame_hi = [0u8; 24];
        draw_rgb(&chase, 8, None, 375, &mut frame_lo);
        draw_rgb(&chase, 8, None, 10_000_000_000u64 + 375, &mut frame_hi);
        assert_eq!(frame_lo, frame_hi);

        let mut buf = [0u8; 6];
        draw_rgb(&p, 2, None, 50, &mut buf);
        assert_eq!(buf, [128, 64, 0, 128, 64, 0]);
    }

    #[test]
    fn colours_are_hex_in_three_or_six_digits() {
        assert_eq!(parse("solid #f80", 255).unwrap().on, Rgb([255, 136, 0]));
        assert_eq!(parse("solid #FF8000", 255).unwrap().on, Rgb([255, 128, 0]));
        assert!(parse("solid #ff80", 255).is_err());
        assert!(parse("solid ff8000", 255).is_err());
    }

    #[test]
    fn a_pattern_takes_only_its_own_options() {
        assert!(parse("off #fff", 255).is_err());
        assert!(parse("solid #fff period=400", 255).is_err());
        assert!(parse("solid #fff off=#000", 255).is_err());
        assert!(parse("bar #fff period=400", 255).is_err());
        assert!(parse("blink #fff", 255).is_err(), "blink needs its period");
        assert!(parse("blink #fff period=99", 255).is_err());
        assert!(parse("solid #fff #000", 255).is_err(), "two colours");
        assert!(parse("solid #fff brightness=256", 255).is_err());
        assert_eq!(parse("solid #fff brightness=7", 255).unwrap().brightness, 7);
        assert_eq!(parse("solid #fff", 9).unwrap().brightness, 9);
    }

    #[test]
    fn draw_scales_by_brightness_with_rounding() {
        let p = parse("solid #ff8000 brightness=128", 255).unwrap();
        let mut frame = [0u8; 8];
        draw(&p, 2, None, 0, &mut frame);
        assert_eq!(&frame[..4], &[128, 64, 0, 0]);
    }

    #[test]
    fn a_bar_rounds_its_lit_count_to_the_nearest_led() {
        assert_eq!(bar_lit(0, 8), 0);
        assert_eq!(bar_lit(500, 8), 4);
        assert_eq!(bar_lit(1000, 8), 8);
        assert_eq!(bar_lit(1000, 7), 7);
        assert_eq!(bar_lit(60, 7), 0, "0.42 of one LED rounds down");
        assert_eq!(bar_lit(70, 7), 0, "0.49 of one LED rounds down");
        assert_eq!(bar_lit(72, 7), 1, "0.504 of one LED rounds up");
    }

    #[test]
    fn next_change_of_a_chase_lands_on_its_step_boundaries() {
        let p = parse("chase #fff period=1000", 255).unwrap();
        // Eight LEDs, a step every 125 ms.
        assert_eq!(next_change(&p, 8, 0), Some(125));
        assert_eq!(next_change(&p, 8, 124), Some(125));
        assert_eq!(next_change(&p, 8, 125), Some(250));
        // Three LEDs: the boundaries fall at ceil(k * 1000 / 3).
        assert_eq!(next_change(&p, 3, 0), Some(334));
        assert_eq!(next_change(&p, 3, 334), Some(667));
    }
}
