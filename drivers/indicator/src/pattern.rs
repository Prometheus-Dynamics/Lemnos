//! The patterns a board gives each state, as text, and how each one draws a frame.
//!
//! A pattern is a kind, then its colour (`#rgb` or `#rrggbb`), then its options:
//!
//! | Kind | Looks like | Options |
//! |---|---|---|
//! | `off` | dark | |
//! | `solid #c` | every LED lit | |
//! | `blink #c period=MS` | on for half the period, off for half | |
//! | `chase #c period=MS` | a lit segment (an eighth of the LEDs) going round once a period | |
//! | `bar #c` | the first LEDs lit in proportion to the progress, the rest at `off=` | `off=#c`, `breathe=MS`, `fast=MS`, `floor=N` |
//! | `breathe #c period=MS` | every LED easing between `floor=` and full and back once a period | `fast=MS`, `floor=N` |
//! | `fade #c period=MS` | rising from `floor` to full over the period, then held | |
//! | `bloom #c period=MS` | lit from the middle LED outward over the period, then held | |
//! | `comet #c period=MS` | a head going round once a period, its tail fading behind it | `tail=N` |
//! | `halves #a #b period=MS` | the two halves cross-fading between the colours in opposite phase | |
//!
//! Every kind takes `brightness=N` (0 to 255). A breathing pattern (`breathe`, or `bar` with
//! `breathe=`) with progress takes its period from the progress: `period` (or `breathe`) at 0, `fast`
//! at the whole job, in a straight line between; its phase carries on across a change, so the pace
//! changes and the light never jumps. `floor` (0 to 255, default [`FLOOR_DEFAULT`]) is the share of
//! the colour shown at the bottom of a breath, so a breathing state is never dark. Periods are at
//! least [`MIN_PERIOD_MS`].

use alloc::vec::Vec;

/// The shortest period any pattern may have, in milliseconds.
pub const MIN_PERIOD_MS: u32 = 100;

/// How often a pattern that moves all the time (a breath, a fade, a cross-fade) is drawn again, in
/// milliseconds: 50 frames a second.
pub const STEP_MS: u64 = 20;

/// The share of the colour (of 255) a breath or fade starts from, unless the pattern says.
pub const FLOOR_DEFAULT: u8 = 24;

/// A colour, red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb(pub [u8; 3]);

/// A breath: its period at no progress and at the whole job, and the share of the colour at its
/// bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Breath {
    pub period_ms: u32,
    pub fast_ms: u32,
    pub floor: u8,
}

impl Breath {
    /// The period at `progress` per mille (`None`: no progress, the slow period).
    pub fn period_at(&self, progress: Option<u16>) -> u32 {
        let p = i64::from(progress.unwrap_or(0).min(1000));
        let (slow, fast) = (i64::from(self.period_ms), i64::from(self.fast_ms));
        // Between the two, so it fits a u32 and is at least the shorter.
        (slow + (fast - slow) * p / 1000) as u32
    }
}

/// What a pattern does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Off,
    Solid,
    Blink { period_ms: u32 },
    Chase { period_ms: u32 },
    Bar { breath: Option<Breath> },
    Breathe(Breath),
    Fade { period_ms: u32 },
    Bloom { period_ms: u32 },
    Comet { period_ms: u32, tail: u16 },
    Halves { period_ms: u32 },
}

/// One state's pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pattern {
    pub kind: Kind,
    /// The lit colour.
    pub on: Rgb,
    /// The unlit colour (bar only; the rest of a pattern is black).
    pub off: Rgb,
    /// The second colour (halves only).
    pub second: Rgb,
    /// Scales every colour, 0 to 255.
    pub brightness: u8,
}

impl Pattern {
    /// The breath this pattern takes, if it breathes.
    pub fn breath(&self) -> Option<Breath> {
        match self.kind {
            Kind::Breathe(breath) => Some(breath),
            Kind::Bar { breath } => breath,
            _ => None,
        }
    }
}

/// Why a pattern text was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

/// The words a pattern text gave, before they are checked against its kind.
#[derive(Default)]
struct Words {
    colours: [Option<Rgb>; 2],
    off: Option<Rgb>,
    period: Option<u32>,
    breathe: Option<u32>,
    fast: Option<u32>,
    floor: Option<u8>,
    tail: Option<u16>,
    brightness: Option<u8>,
}

impl Words {
    /// Refuses every option set that `allowed` does not name.
    fn only(&self, allowed: &[&str], refusal: &'static str) -> Result<(), Refused> {
        let given = [
            ("off", self.off.is_some()),
            ("period", self.period.is_some()),
            ("breathe", self.breathe.is_some()),
            ("fast", self.fast.is_some()),
            ("floor", self.floor.is_some()),
            ("tail", self.tail.is_some()),
        ];
        if given
            .iter()
            .any(|(name, set)| *set && !allowed.contains(name))
        {
            return Err(Refused(refusal));
        }
        Ok(())
    }
}

fn period_of(ms: Option<u32>, missing: &'static str) -> Result<u32, Refused> {
    let ms = ms.ok_or(Refused(missing))?;
    if ms < MIN_PERIOD_MS {
        return Err(Refused("a period is under 100 ms"));
    }
    Ok(ms)
}

/// Parses `text`, with `default_brightness` where it sets none.
///
/// # Errors
///
/// When a word is unknown or repeated, a colour is not hex, a period is missing or under
/// [`MIN_PERIOD_MS`], or a pattern takes an option it doesn't have.
pub fn parse(text: &str, default_brightness: u8) -> Result<Pattern, Refused> {
    let mut words = text.split_whitespace();
    let kind_word = words.next().ok_or(Refused("the pattern is empty"))?;
    let mut w = Words::default();
    for word in words {
        if let Some(hex) = word.strip_prefix('#') {
            let colour = parse_hex(hex)?;
            match w.colours {
                [None, _] => w.colours[0] = Some(colour),
                [Some(_), None] => w.colours[1] = Some(colour),
                _ => return Err(Refused("more than two colours")),
            }
        } else if let Some(hex) = word.strip_prefix("off=#") {
            set_once(&mut w.off, parse_hex(hex)?, "off= is given twice")?;
        } else if let Some(ms) = word.strip_prefix("period=") {
            set_once(&mut w.period, number(ms)?, "period is given twice")?;
        } else if let Some(ms) = word.strip_prefix("breathe=") {
            set_once(&mut w.breathe, number(ms)?, "breathe is given twice")?;
        } else if let Some(ms) = word.strip_prefix("fast=") {
            set_once(&mut w.fast, number(ms)?, "fast is given twice")?;
        } else if let Some(level) = word.strip_prefix("floor=") {
            let level: u8 = level
                .parse()
                .map_err(|_| Refused("floor is not 0 to 255"))?;
            set_once(&mut w.floor, level, "floor is given twice")?;
        } else if let Some(n) = word.strip_prefix("tail=") {
            let n: u16 = n
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or(Refused("tail is not a number of LEDs above 0"))?;
            set_once(&mut w.tail, n, "tail is given twice")?;
        } else if let Some(level) = word.strip_prefix("brightness=") {
            let level: u8 = level
                .parse()
                .map_err(|_| Refused("brightness is not 0 to 255"))?;
            set_once(&mut w.brightness, level, "brightness is given twice")?;
        } else {
            return Err(Refused(
                "an option is not a colour, period=, off=, breathe=, fast=, floor=, tail= or brightness=",
            ));
        }
    }
    let two = w.colours[1].is_some();
    let breath = |w: &Words, slow: u32| -> Result<Breath, Refused> {
        let fast = match w.fast {
            Some(ms) => period_of(Some(ms), "")?,
            None => slow,
        };
        Ok(Breath {
            period_ms: slow,
            fast_ms: fast,
            floor: w.floor.unwrap_or(FLOOR_DEFAULT),
        })
    };
    let kind = match kind_word {
        "off" => {
            w.only(&[], "off takes no colour or options but brightness=")?;
            if w.colours[0].is_some() {
                return Err(Refused("off takes no colour or options but brightness="));
            }
            Kind::Off
        }
        "solid" => {
            w.only(&[], "solid takes a colour and brightness= only")?;
            Kind::Solid
        }
        "blink" | "chase" => {
            w.only(
                &["period"],
                "blink and chase take period= and brightness= only",
            )?;
            let period_ms = period_of(w.period, "blink and chase need period=")?;
            if kind_word == "blink" {
                Kind::Blink { period_ms }
            } else {
                Kind::Chase { period_ms }
            }
        }
        "bar" => {
            w.only(
                &["off", "breathe", "fast", "floor"],
                "bar takes off=, breathe=, fast=, floor= and brightness=",
            )?;
            if w.breathe.is_none() && (w.fast.is_some() || w.floor.is_some()) {
                return Err(Refused("fast= and floor= on a bar need breathe="));
            }
            let breath = match w.breathe {
                Some(ms) => Some(breath(&w, period_of(Some(ms), "")?)?),
                None => None,
            };
            Kind::Bar { breath }
        }
        "breathe" => {
            w.only(
                &["period", "fast", "floor"],
                "breathe takes period=, fast=, floor= and brightness=",
            )?;
            Kind::Breathe(breath(&w, period_of(w.period, "breathe needs period=")?)?)
        }
        "fade" | "bloom" => {
            w.only(
                &["period"],
                "fade and bloom take period= and brightness= only",
            )?;
            let period_ms = period_of(w.period, "fade and bloom need period=")?;
            if kind_word == "fade" {
                Kind::Fade { period_ms }
            } else {
                Kind::Bloom { period_ms }
            }
        }
        "comet" => {
            w.only(
                &["period", "tail"],
                "comet takes period=, tail= and brightness=",
            )?;
            Kind::Comet {
                period_ms: period_of(w.period, "comet needs period=")?,
                tail: w.tail.unwrap_or(0),
            }
        }
        "halves" => {
            w.only(
                &["period"],
                "halves takes two colours, period= and brightness=",
            )?;
            if !two {
                return Err(Refused("halves needs two colours"));
            }
            Kind::Halves {
                period_ms: period_of(w.period, "halves needs period=")?,
            }
        }
        _ => {
            return Err(Refused(
                "the pattern kind is not off, solid, blink, chase, bar, breathe, fade, bloom, comet or halves",
            ));
        }
    };
    if two && !matches!(kind, Kind::Halves { .. }) {
        return Err(Refused("only halves takes two colours"));
    }
    if kind != Kind::Off && w.colours[0].is_none() {
        return Err(Refused("the pattern needs a colour"));
    }
    Ok(Pattern {
        kind,
        on: w.colours[0].unwrap_or_default(),
        off: w.off.unwrap_or_default(),
        second: w.colours[1].unwrap_or_default(),
        brightness: w.brightness.unwrap_or(default_brightness),
    })
}

fn number(ms: &str) -> Result<u32, Refused> {
    ms.parse()
        .map_err(|_| Refused("a period is not a number of ms"))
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

/// `colour` at `level` (0 to 255), then at `brightness`.
fn lit(colour: Rgb, level: u8, brightness: u8) -> [u8; 4] {
    let [r, g, b] = colour.0;
    let at = |c: u8| scale(scale(c, level), brightness);
    [at(r), at(g), at(b), 0]
}

/// The two colours mixed, `share` of the second (0 to 65536), then at `brightness`.
fn mix(a: Rgb, b: Rgb, share: u32, brightness: u8) -> [u8; 4] {
    let one = |x: u8, y: u8| {
        let x = u32::from(x);
        let y = u32::from(y);
        let m = (x * (65536 - share) + y * share + 32768) >> 16;
        scale(m as u8, brightness)
    };
    [
        one(a.0[0], b.0[0]),
        one(a.0[1], b.0[1]),
        one(a.0[2], b.0[2]),
        0,
    ]
}

/// The phase after `dt_ns` more of a breath whose period is `period_ms`, as a share of a whole
/// breath (the full `u32` range is one breath).
pub fn advance(phase: u32, dt_ns: u64, period_ms: u32) -> u32 {
    let period_ns = u128::from(period_ms.max(1)) * 1_000_000;
    let step = (u128::from(dt_ns) << 32) / period_ns;
    phase.wrapping_add(step as u32)
}

/// Where in its swing a breath at `phase` is, 0 (bottom) to 65536 (top): up for the first half and
/// down for the second, eased at both ends (a smoothstep of a triangle).
fn swing(phase: u32) -> u32 {
    let t = u64::from(phase >> 16); // 0..65536
    let tri = if t < 32_768 { t * 2 } else { (65_536 - t) * 2 }; // 0..=65536
    // smoothstep: 3x^2 - 2x^3, in 16-bit fixed point.
    let s = (tri * tri * (3 * 65_536 - 2 * tri)) >> 32;
    s.min(65_536) as u32
}

/// The level (0 to 255) of a breath at `phase` with `floor`.
fn breath_level(phase: u32, floor: u8) -> u8 {
    let span = 255 - u32::from(floor);
    (u32::from(floor) + ((span * swing(phase) + 32_768) >> 16)) as u8
}

/// The level (0 to 255) a fade has `elapsed_ms` into `period_ms`.
fn fade_level(elapsed_ms: u64, period_ms: u32) -> u8 {
    let f = elapsed_ms.min(u64::from(period_ms));
    let span = u64::from(255 - FLOOR_DEFAULT);
    (u64::from(FLOOR_DEFAULT) + span * f / u64::from(period_ms)) as u8
}

/// Draws `pattern` on `count` LEDs into `frame` (4 bytes each: r, g, b, w), at `elapsed_ms` since
/// the state began and at `phase` of its breath (see [`advance`]). `progress` is per mille, or
/// `None` for a state with none.
///
/// # Panics
///
/// When `frame` is not `count * 4` bytes.
pub fn draw(
    pattern: &Pattern,
    count: usize,
    progress: Option<u16>,
    elapsed_ms: u64,
    phase: u32,
    frame: &mut [u8],
) {
    assert_eq!(frame.len(), count * 4, "the frame is sized for the strip");
    let black = [0u8; 4];
    let full = 255;
    let b = pattern.brightness;
    let on = pattern.on;
    // Per pattern, the colour of LED `i`.
    let mid = count / 2;
    let comet_tail = match pattern.kind {
        Kind::Comet { tail: 0, .. } => (count / 4).max(1),
        Kind::Comet { tail, .. } => usize::from(tail).min(count.max(1)),
        _ => 1,
    };
    for (i, led) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let colour = match pattern.kind {
            Kind::Off => black,
            Kind::Solid => lit(on, full, b),
            Kind::Blink { period_ms } => {
                let half = u64::from(period_ms / 2);
                if (elapsed_ms % (2 * half)) < half {
                    lit(on, full, b)
                } else {
                    black
                }
            }
            Kind::Chase { period_ms } => {
                let len = (count / 8).max(1);
                let pos = chase_pos(count, period_ms, elapsed_ms);
                if (i + count - pos) % count < len {
                    lit(on, full, b)
                } else {
                    black
                }
            }
            Kind::Bar { breath } => {
                let lit_here = progress.is_some_and(|p| i < bar_lit(p, count));
                if lit_here {
                    let level = breath.map_or(full, |br| breath_level(phase, br.floor));
                    lit(on, level, b)
                } else {
                    lit(pattern.off, full, b)
                }
            }
            Kind::Breathe(breath) => lit(on, breath_level(phase, breath.floor), b),
            Kind::Fade { period_ms } => lit(on, fade_level(elapsed_ms, period_ms), b),
            Kind::Bloom { period_ms } => {
                // The radius grows from the middle LED to the farthest one over the period.
                let reach = (count - mid).max(mid) as u64 + 1;
                let radius = elapsed_ms.min(u64::from(period_ms)) * reach / u64::from(period_ms);
                if (i.abs_diff(mid) as u64) < radius.max(1) {
                    lit(on, full, b)
                } else {
                    lit(on, FLOOR_DEFAULT, b)
                }
            }
            Kind::Comet { period_ms, .. } => {
                let pos = chase_pos(count, period_ms, elapsed_ms);
                let behind = (pos + count - i) % count.max(1);
                if behind < comet_tail {
                    let level = 255 * (comet_tail - behind) / comet_tail;
                    lit(on, level as u8, b)
                } else {
                    black
                }
            }
            Kind::Halves { period_ms } => {
                let t = ((elapsed_ms % u64::from(period_ms)) << 32) / u64::from(period_ms);
                let share = swing(t as u32);
                if i < mid {
                    mix(on, pattern.second, share, b)
                } else {
                    mix(pattern.second, on, share, b)
                }
            }
        };
        led.copy_from_slice(&colour);
    }
}

/// The LED a chase's (or comet's) head is at: one LED per step, a revolution per period.
fn chase_pos(count: usize, period_ms: u32, elapsed_ms: u64) -> usize {
    if count == 0 {
        return 0;
    }
    ((elapsed_ms * count as u64) / u64::from(period_ms)) as usize % count
}

/// How many LEDs of a bar are lit at `progress` per mille, rounded to the nearest.
pub fn bar_lit(progress: u16, count: usize) -> usize {
    let p = u64::from(progress.min(1000));
    ((p * count as u64 + 500) / 1000) as usize
}

/// The next [`STEP_MS`] boundary after `elapsed_ms`.
fn next_step(elapsed_ms: u64) -> u64 {
    (elapsed_ms / STEP_MS + 1) * STEP_MS
}

/// The first elapsed time (ms since the state began) after `elapsed_ms` at which `pattern` draws
/// something different, or `None` for a pattern that never changes.
pub fn next_change(pattern: &Pattern, count: usize, elapsed_ms: u64) -> Option<u64> {
    match pattern.kind {
        Kind::Off | Kind::Solid | Kind::Bar { breath: None } => None,
        Kind::Blink { period_ms } => {
            let half = u64::from(period_ms / 2);
            Some((elapsed_ms / half + 1) * half)
        }
        Kind::Chase { period_ms } | Kind::Comet { period_ms, .. } => {
            if count == 0 {
                return None;
            }
            let period = u64::from(period_ms);
            let count = count as u64;
            // The step after this one begins at ceil((k + 1) * period / count).
            let step = (elapsed_ms * count) / period + 1;
            Some((step * period).div_ceil(count))
        }
        Kind::Bar { breath: Some(_) } | Kind::Breathe(_) | Kind::Halves { .. } => {
            Some(next_step(elapsed_ms))
        }
        Kind::Fade { period_ms } | Kind::Bloom { period_ms } => {
            let end = u64::from(period_ms);
            (elapsed_ms < end).then(|| next_step(elapsed_ms).min(end))
        }
    }
}

/// The patterns for every state, in [`lemnos_contract_indicator::STATES`]'s order.
pub fn defaults() -> Vec<&'static str> {
    alloc::vec![
        // idle, receiving, writing, verifying, done, failed
        "off",
        "blink #0040ff period=800",
        "bar #00c040 off=#001000",
        "chase #ffc000 period=1200",
        "solid #00ff00",
        "blink #ff0000 period=400",
        // waiting, connected, backing_up, erasing
        "breathe #ffb060 period=3000",
        "fade #ffb060 period=800",
        "bar #00c0c0 off=#002020",
        "comet #ffa000 period=1200",
        // link_lost, write_failed, verify_mismatch, image_refused
        "breathe #ff0000 period=2000",
        "bar #ff0000 off=#200000",
        "halves #ff0000 #a040ff period=2000",
        "solid #ff8000",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn the_built_in_patterns_all_parse() {
        for text in defaults() {
            parse(text, 255).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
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
        draw(&p, 2, None, 0, 0, &mut frame);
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

    /// The first LED's red after drawing `text` on `count` LEDs.
    fn frame_of(
        text: &str,
        count: usize,
        progress: Option<u16>,
        ms: u64,
        phase: u32,
    ) -> Vec<[u8; 4]> {
        let p = parse(text, 255).unwrap();
        let mut frame = vec![0u8; count * 4];
        draw(&p, count, progress, ms, phase, &mut frame);
        frame.chunks(4).map(|c| [c[0], c[1], c[2], c[3]]).collect()
    }

    #[test]
    fn the_new_kinds_parse_with_their_own_options_only() {
        for text in [
            "breathe #fff period=2000",
            "breathe #fff period=2000 fast=500 floor=10",
            "bar #fff off=#111 breathe=2000 fast=600",
            "fade #fff period=800",
            "bloom #fff period=600",
            "comet #fff period=1200 tail=3",
            "halves #f00 #00f period=2000",
        ] {
            parse(text, 255).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
        for text in [
            "breathe #fff",
            "breathe #fff period=2000 tail=2",
            "breathe #fff period=2000 fast=50",
            "bar #fff fast=600",
            "bar #fff floor=10",
            "fade #fff period=800 fast=200",
            "comet #fff period=1200 tail=0",
            "halves #f00 period=2000",
            "solid #f00 #00f",
            "halves #f00 #0f0 #00f period=2000",
            "sparkle #fff period=2000",
        ] {
            assert!(parse(text, 255).is_err(), "{text} parsed");
        }
    }

    #[test]
    fn a_breath_goes_from_its_floor_to_full_and_back_and_is_never_dark() {
        let at = |phase: u32| frame_of("breathe #ff0000 period=2000", 1, None, 0, phase)[0][0];
        assert_eq!(at(0), FLOOR_DEFAULT, "the bottom is the floor");
        assert_eq!(at(1 << 31), 255, "half way is the top");
        let mut low = 255;
        let mut phase = 0u32;
        for _ in 0..1000 {
            low = low.min(at(phase));
            phase = phase.wrapping_add(u32::MAX / 1000);
        }
        assert_eq!(low, FLOOR_DEFAULT);
        assert_eq!(
            frame_of("breathe #ff0000 period=2000 floor=0", 1, None, 0, 0)[0][0],
            0,
            "a floor of 0 goes dark at the bottom, if a board asks for it"
        );
    }

    #[test]
    fn a_breath_takes_its_period_from_the_progress_and_its_phase_carries_on() {
        let b = Breath {
            period_ms: 2000,
            fast_ms: 600,
            floor: 24,
        };
        assert_eq!(b.period_at(None), 2000);
        assert_eq!(b.period_at(Some(0)), 2000);
        assert_eq!(b.period_at(Some(500)), 1300);
        assert_eq!(b.period_at(Some(1000)), 600);
        assert_eq!(b.period_at(Some(5000)), 600, "held to the whole job");
        // A whole period comes back to where it began; no time moves nothing.
        assert_eq!(advance(12345, 2_000_000_000, 2000), 12345);
        assert_eq!(advance(12345, 0, 600), 12345);
        // Half a period is half a breath.
        assert_eq!(advance(0, 1_000_000_000, 2000), 1 << 31);
    }

    #[test]
    fn a_fade_rises_over_its_period_and_then_holds() {
        let p = parse("fade #ff0000 period=800", 255).unwrap();
        assert_eq!(
            frame_of("fade #ff0000 period=800", 1, None, 0, 0)[0][0],
            FLOOR_DEFAULT
        );
        assert_eq!(
            frame_of("fade #ff0000 period=800", 1, None, 800, 0)[0][0],
            255
        );
        assert_eq!(next_change(&p, 1, 0), Some(STEP_MS));
        assert_eq!(next_change(&p, 1, 790), Some(800));
        assert_eq!(next_change(&p, 1, 800), None, "held: nothing more to draw");
    }

    #[test]
    fn a_bloom_lights_from_the_middle_outward_and_unlit_leds_are_at_the_floor() {
        let start = frame_of("bloom #00ff00 period=600", 9, None, 0, 0);
        assert_eq!(start[4][1], 255, "the middle LED is lit at once");
        assert_eq!(start[0][1], FLOOR_DEFAULT);
        assert_eq!(start[8][1], FLOOR_DEFAULT);
        let half = frame_of("bloom #00ff00 period=600", 9, None, 300, 0);
        assert!(half[3][1] == 255 && half[5][1] == 255 && half[0][1] == FLOOR_DEFAULT);
        let end = frame_of("bloom #00ff00 period=600", 9, None, 600, 0);
        assert!(end.iter().all(|led| led[1] == 255), "{end:?}");
    }

    #[test]
    fn a_comet_has_a_full_head_and_a_tail_that_fades_behind_it() {
        // Eight LEDs, a tail of 4: the head at LED 0, its tail behind it going round the ring.
        let f = frame_of("comet #ff0000 period=800 tail=4", 8, None, 0, 0);
        let reds: Vec<u8> = f.iter().map(|led| led[0]).collect();
        assert_eq!(reds, [255, 0, 0, 0, 0, 63, 127, 191]);
        // One LED a step: 100 ms later the head is at LED 1.
        let f = frame_of("comet #ff0000 period=800 tail=4", 8, None, 100, 0);
        assert_eq!(f[1][0], 255);
        assert_eq!(f[0][0], 191);
        let p = parse("comet #ff0000 period=800", 255).unwrap();
        assert_eq!(next_change(&p, 8, 0), Some(100));
    }

    #[test]
    fn halves_cross_fade_in_opposite_phase() {
        let f = frame_of("halves #ff0000 #0000ff period=2000", 4, None, 0, 0);
        assert_eq!(f[0], [255, 0, 0, 0]);
        assert_eq!(f[3], [0, 0, 255, 0]);
        let f = frame_of("halves #ff0000 #0000ff period=2000", 4, None, 1000, 0);
        assert_eq!(f[0], [0, 0, 255, 0], "half way, the halves have swapped");
        assert_eq!(f[3], [255, 0, 0, 0]);
    }

    #[test]
    fn a_breathing_bar_breathes_its_lit_part_only() {
        let text = "bar #0000ff off=#000010 breathe=2000";
        let bottom = frame_of(text, 4, Some(500), 0, 0);
        let top = frame_of(text, 4, Some(500), 0, 1 << 31);
        assert_eq!(bottom[0][2], FLOOR_DEFAULT);
        assert_eq!(top[0][2], 255);
        assert_eq!(bottom[3][2], 0x10, "the unlit part does not breathe");
        assert_eq!(top[3][2], 0x10);
    }
}
