//! Steady state allocates nothing: a blink, a chase and a bar ticked for a long while.

#![cfg(feature = "alloc")]

mod support;

use lemnos_contract_indicator::{Indicator as _, NO_PROGRESS};
use lemnos_core::ConfigValue;
use lemnos_measure::test_alloc::{Counting, allocations};
use support::{FakePixels, driver, settle, tick};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn steady_state_allocates_nothing() {
    let fake = FakePixels::leak(24);
    let mut indicator = driver(
        fake,
        &[
            (
                "state.receiving",
                ConfigValue::Str("blink #0040ff period=800"),
            ),
            (
                "state.verifying",
                ConfigValue::Str("chase #ffc000 period=1200"),
            ),
            (
                "state.writing",
                ConfigValue::Str("bar #00c040 off=#001000 breathe=2000 fast=600"),
            ),
            (
                "state.waiting",
                ConfigValue::Str("breathe #ffb060 period=3000"),
            ),
            (
                "state.connected",
                ConfigValue::Str("fade #ffb060 period=800"),
            ),
            (
                "state.erasing",
                ConfigValue::Str("comet #ffa000 period=1200"),
            ),
            ("state.done", ConfigValue::Str("bloom #00ff40 period=600")),
            (
                "state.verify_mismatch",
                ConfigValue::Str("halves #ff0000 #a040ff period=2000"),
            ),
        ],
    );
    // Warm up: the first draw and every state's first change.
    settle(&mut indicator, 0, 10_000);
    let ((), count) = allocations(|| {
        let mut text = [0u8; 256];
        let mut raw = [0u8; 24 * 4];
        for (state, progress) in [
            ("receiving", NO_PROGRESS),
            ("verifying", NO_PROGRESS),
            ("writing", 420),
            ("writing", 900),
            ("waiting", NO_PROGRESS),
            ("connected", NO_PROGRESS),
            ("erasing", NO_PROGRESS),
            ("done", NO_PROGRESS),
            ("verify_mismatch", NO_PROGRESS),
        ] {
            indicator.set(state, progress).unwrap();
            let mut now = 0;
            let mut next = tick(&mut indicator, now);
            let _ = indicator.layer(&mut text).unwrap();
            let _ = indicator.state(&mut text).unwrap();
            let _ = indicator.pattern(&mut text).unwrap();
            let _ = indicator.brightness().unwrap();
            let _ = indicator.progress().unwrap();
            let _ = indicator.frame(&mut raw).unwrap();
            for _ in 0..2_000 {
                let Some(at) = next else { break };
                now = at;
                next = tick(&mut indicator, now);
            }
            let _ = now;
        }
    });
    assert_eq!(count, 0, "allocations in steady state");
}

/// The application's frames, a locate over them and its end allocate nothing either.
#[test]
fn an_application_animating_under_a_locate_allocates_nothing() {
    use lemnos_contract_pixels::Pixels;
    use lemnos_core::{CallerId, Lifecycle};
    let fake = FakePixels::leak(16);
    let mut indicator = driver(fake, &[]);
    let frame = [0x20u8; 16 * 4];
    // Warm up: the first frame, and one locate from start to end.
    Lifecycle::caller(&mut indicator, CallerId(7));
    Pixels::set(&mut indicator, 0, &frame[..14 * 4]).unwrap();
    Pixels::set(&mut indicator, 14, &frame[14 * 4..]).unwrap();
    Pixels::show(&mut indicator).unwrap();
    tick(&mut indicator, 0);
    indicator.locate(1).unwrap();
    settle(&mut indicator, 1, 2_000);
    let ((), count) = allocations(|| {
        indicator.locate(2).unwrap();
        for step in 0..3_000u64 {
            Lifecycle::caller(&mut indicator, CallerId(7));
            Pixels::set(&mut indicator, 0, &frame[..14 * 4]).unwrap();
            Pixels::set(&mut indicator, 14, &frame[14 * 4..]).unwrap();
            Pixels::show(&mut indicator).unwrap();
            tick(&mut indicator, 3_000 + step);
        }
    });
    assert_eq!(count, 0, "allocations with an application and a locate");
    assert_eq!(
        fake.last(),
        vec![[0x20; 4]; 16],
        "the application's frame is back"
    );
}

/// Holding, changing and giving up a ceiling, and every frame sent under one, allocate nothing:
/// room for the holders is taken at start.
#[test]
fn a_ceiling_held_changed_and_given_up_allocates_nothing() {
    use lemnos_core::{CallerId, Lifecycle};
    let fake = FakePixels::leak(24);
    let mut indicator = driver(
        fake,
        &[
            ("ceiling", ConfigValue::Int(64)),
            (
                "state.erasing",
                ConfigValue::Str("comet #ffa000 period=1200"),
            ),
        ],
    );
    indicator.set("erasing", NO_PROGRESS).unwrap();
    tick(&mut indicator, 0);
    let ((), count) = allocations(|| {
        let mut text = [0u8; 64];
        let mut raw = [0u8; 24 * 4];
        let mut now = 0;
        for round in 0..200u64 {
            for caller in 0..lemnos_contract_indicator::MAX_CEILINGS as u64 {
                Lifecycle::caller(&mut indicator, CallerId(10 + caller));
                indicator.hold_ceiling((round + caller) as u8).unwrap();
            }
            let _ = indicator.ceiling().unwrap();
            let _ = indicator.ceiling_holder(&mut text).unwrap();
            let _ = indicator.frame(&mut raw).unwrap();
            for _ in 0..10 {
                now = tick(&mut indicator, now).unwrap_or(now + 1);
            }
            for caller in 0..lemnos_contract_indicator::MAX_CEILINGS as u64 {
                if caller % 2 == 0 {
                    Lifecycle::caller_gone(&mut indicator, CallerId(10 + caller));
                } else {
                    Lifecycle::caller(&mut indicator, CallerId(10 + caller));
                    indicator.release_ceiling().unwrap();
                }
            }
            now = tick(&mut indicator, now).unwrap_or(now + 1);
        }
    });
    assert_eq!(count, 0, "allocations with ceilings held and given up");
}
