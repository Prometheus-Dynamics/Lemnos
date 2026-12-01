//! The flash looks through the driver: a breath that changes pace with progress and never jumps,
//! `link_lost` when the caller that set a working state goes, end states kept, and `done` that
//! stays with `done_ms = 0`.

#![cfg(feature = "alloc")]

mod support;

use lemnos_contract_indicator::{Indicator as IndicatorContract, NO_PROGRESS};
use lemnos_core::{CallerId, ConfigValue, Lifecycle};
use lemnos_driver_indicator::Indicator;
use support::{FakePixels, driver, tick};

const LEDS: usize = 8;
const FLASHER: CallerId = CallerId(7);
const OTHER: CallerId = CallerId(8);

/// The board's lines from the approved table, `done` kept.
fn board(fake: &'static FakePixels) -> Indicator {
    driver(
        fake,
        &[
            ("done_ms", ConfigValue::Int(0)),
            (
                "state.waiting",
                ConfigValue::Str("breathe #ffb060 period=3000"),
            ),
            (
                "state.connected",
                ConfigValue::Str("fade #ffb060 period=800"),
            ),
            (
                "state.backing_up",
                ConfigValue::Str("bar #00c0c0 off=#002020"),
            ),
            (
                "state.erasing",
                ConfigValue::Str("comet #ffa000 period=1200"),
            ),
            (
                "state.writing",
                ConfigValue::Str("bar #0040ff off=#000818 breathe=2000 fast=600"),
            ),
            (
                "state.verifying",
                ConfigValue::Str("bar #a040ff off=#100018"),
            ),
            ("state.done", ConfigValue::Str("bloom #00ff40 period=600")),
            (
                "state.link_lost",
                ConfigValue::Str("breathe #ff0000 period=2000"),
            ),
            (
                "state.write_failed",
                ConfigValue::Str("bar #ff0000 off=#200000"),
            ),
            (
                "state.verify_mismatch",
                ConfigValue::Str("halves #ff0000 #a040ff period=2000"),
            ),
            ("state.image_refused", ConfigValue::Str("solid #ff8000")),
        ],
    )
}

fn set(indicator: &mut Indicator, caller: CallerId, state: &str, progress: u16) {
    Lifecycle::caller(indicator, caller);
    IndicatorContract::set(indicator, state, progress).unwrap();
}

/// The blue of the first LED (the lit end of a bar), which a writing breath moves.
fn first_blue(fake: &FakePixels) -> u8 {
    fake.last()[0][2]
}

/// Every LED shows some light.
fn never_dark(fake: &FakePixels) -> bool {
    fake.last()
        .iter()
        .all(|led| led[..3].iter().any(|&c| c > 0))
}

#[test]
fn every_flash_state_is_known_and_draws_a_frame_that_is_never_dark() {
    for (state, progress) in [
        ("waiting", NO_PROGRESS),
        ("connected", NO_PROGRESS),
        ("backing_up", 500),
        ("writing", 500),
        ("verifying", 500),
        ("done", NO_PROGRESS),
        ("link_lost", NO_PROGRESS),
        ("write_failed", 300),
        ("verify_mismatch", NO_PROGRESS),
        ("image_refused", NO_PROGRESS),
    ] {
        let fake = FakePixels::leak(LEDS);
        let mut indicator = board(fake);
        set(&mut indicator, FLASHER, state, progress);
        // Through two seconds of the look, at the times the driver asks for.
        let mut now = 0;
        let mut next = tick(&mut indicator, now);
        assert!(never_dark(fake), "{state} at 0: {:?}", fake.last());
        while let Some(at) = next.filter(|at| *at <= 2_000) {
            now = at;
            next = tick(&mut indicator, now);
            assert!(never_dark(fake), "{state} at {now}: {:?}", fake.last());
        }
    }
    // The comet's tail is the one look with dark LEDs: the ring always has its head lit.
    let fake = FakePixels::leak(LEDS);
    let mut indicator = board(fake);
    set(&mut indicator, FLASHER, "erasing", NO_PROGRESS);
    tick(&mut indicator, 0);
    assert!(fake.last().iter().any(|led| led[0] == 255));
}

#[test]
fn the_same_state_with_a_new_progress_carries_its_breath_on_and_a_new_state_starts_over() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = board(fake);
    set(&mut indicator, FLASHER, "writing", 100);
    // Into the breath, a little under half its slow period: the light is near its top.
    let mut now = 0;
    tick(&mut indicator, now);
    let bottom = first_blue(fake);
    while now < 900 {
        now += 20;
        tick(&mut indicator, now);
    }
    let up = first_blue(fake);
    assert!(up > bottom + 100, "the breath rose: {bottom} then {up}");
    // Progress moves on, ten times a second: the light never jumps back to the bottom.
    for step in 1..=10u16 {
        set(&mut indicator, FLASHER, "writing", 100 + step * 50);
        let before = first_blue(fake);
        tick(&mut indicator, now);
        let after = first_blue(fake);
        assert!(
            before.abs_diff(after) < 40,
            "a progress update moved the light from {before} to {after}"
        );
        for _ in 0..5 {
            now += 20;
            tick(&mut indicator, now);
        }
    }
    // A different state starts its look from the beginning: a fade from its floor.
    set(&mut indicator, FLASHER, "connected", NO_PROGRESS);
    tick(&mut indicator, now);
    let start = fake.last()[0][0];
    tick(&mut indicator, now + 800);
    assert!(fake.last()[0][0] > start + 150, "the fade starts again");
}

#[test]
fn a_faster_breath_at_more_progress() {
    // Count the breaths in ten seconds near the start and at the whole job.
    let breaths = |progress: u16| {
        let fake = FakePixels::leak(LEDS);
        let mut indicator = board(fake);
        set(&mut indicator, FLASHER, "writing", progress);
        let mut rising = false;
        let mut last = 0u8;
        let mut tops = 0;
        let mut now = 0;
        while now <= 10_000 {
            tick(&mut indicator, now);
            let blue = first_blue(fake);
            // A top is where the light turns from rising to falling; a level stretch is neither.
            if blue > last {
                rising = true;
            } else if blue < last {
                if rising {
                    tops += 1;
                }
                rising = false;
            }
            last = blue;
            now += 20;
        }
        tops
    };
    // At 125 per mille the bar lights its first LED whole (below that the first LED is the unlit
    // colour, which does not breathe), and the period is 2000 - 1400 / 8 = 1825 ms: 5 tops.
    let slow = breaths(125);
    let fast = breaths(1000);
    assert_eq!(slow, 5, "1.825 s a breath near the start");
    assert!(
        (16..=17).contains(&fast),
        "0.6 s a breath at the whole job: {fast}"
    );
}

#[test]
fn link_lost_shows_when_the_caller_of_a_working_state_goes_and_an_end_state_stays() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = board(fake);
    set(&mut indicator, FLASHER, "writing", 400);
    tick(&mut indicator, 0);
    // Another caller going changes nothing.
    Lifecycle::caller_gone(&mut indicator, OTHER);
    tick(&mut indicator, 20);
    assert_eq!(fake.last()[0][0], 0, "still the blue bar");
    Lifecycle::caller_gone(&mut indicator, FLASHER);
    tick(&mut indicator, 40);
    let red = fake.last();
    assert!(
        red.iter()
            .all(|led| led[0] > 0 && led[1] == 0 && led[2] == 0),
        "link_lost's red breath: {red:?}"
    );

    for end in ["done", "write_failed", "verify_mismatch", "image_refused"] {
        let fake = FakePixels::leak(LEDS);
        let mut indicator = board(fake);
        set(&mut indicator, FLASHER, end, 600);
        tick(&mut indicator, 0);
        tick(&mut indicator, 2_000);
        let before = fake.last();
        Lifecycle::caller_gone(&mut indicator, FLASHER);
        tick(&mut indicator, 2_000);
        assert_eq!(fake.last(), before, "{end} stays when its caller goes");
    }
}

#[test]
fn done_stays_with_done_ms_0_and_drops_after_its_time_otherwise() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = board(fake);
    set(&mut indicator, FLASHER, "done", NO_PROGRESS);
    let mut now = 0;
    let mut next = tick(&mut indicator, now);
    while let Some(at) = next {
        assert!(
            at <= 600,
            "the bloom ends at its period, then nothing is due"
        );
        now = at;
        next = tick(&mut indicator, now);
    }
    tick(&mut indicator, 3_600_000);
    assert!(
        fake.last().iter().all(|led| led[1] == 255),
        "an hour on, done is still lit green"
    );

    let fake = FakePixels::leak(LEDS);
    let mut indicator = driver(fake, &[("done_ms", ConfigValue::Int(1_000))]);
    set(&mut indicator, FLASHER, "done", NO_PROGRESS);
    tick(&mut indicator, 0);
    tick(&mut indicator, 1_000);
    assert!(fake.last().iter().all(|led| *led == [0, 0, 0, 0]), "idle");
}

#[test]
fn write_failed_draws_its_arc_to_the_point_reached() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = board(fake);
    set(&mut indicator, FLASHER, "write_failed", 500);
    tick(&mut indicator, 0);
    let frame = fake.last();
    assert!(frame[..4].iter().all(|led| *led == [255, 0, 0, 0]));
    assert!(frame[4..].iter().all(|led| *led == [0x20, 0, 0, 0]));
}
