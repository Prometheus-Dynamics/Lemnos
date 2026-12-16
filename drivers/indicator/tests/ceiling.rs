//! The brightness ceiling: callers hold one each, the lowest is in force, and it caps what goes to
//! the LEDs whatever layer is on top. The layers keep what their owners set.

#![cfg(feature = "alloc")]

mod support;

use lemnos_contract_indicator::{Indicator as IndicatorContract, MAX_CEILINGS, NO_PROGRESS};
use lemnos_contract_pixels::Pixels;
use lemnos_core::{CallerId, Config, ConfigValue, Lifecycle, Status};
use lemnos_driver_indicator::Indicator;
use support::{FakePixels, driver, start, tick};

const LEDS: usize = 4;
const DARK: [u8; 4] = [0, 0, 0, 0];

/// A bench tool, Atlas's session, and an application: three callers.
const BENCH: CallerId = CallerId(5);
const ATLAS: CallerId = CallerId(6);
const APP: CallerId = CallerId(7);

/// `failed` solid red, `done` solid green, locate solid white: plain to read.
fn indicator(
    fake: &'static FakePixels,
    extra: &[(&'static str, ConfigValue<'static>)],
) -> Indicator {
    let mut entries = vec![
        ("state.failed", ConfigValue::Str("solid #ff0000")),
        ("state.done", ConfigValue::Str("solid #00ff00")),
        ("done_ms", ConfigValue::Int(0)),
        ("locate", ConfigValue::Str("solid #ffffff")),
    ];
    entries.extend_from_slice(extra);
    driver(fake, &entries)
}

fn all(colour: [u8; 4]) -> Vec<[u8; 4]> {
    vec![colour; LEDS]
}

fn as_caller(indicator: &mut Indicator, caller: CallerId) -> &mut Indicator {
    Lifecycle::caller(indicator, caller);
    indicator
}

fn hold(indicator: &mut Indicator, caller: CallerId, level: u8) -> Result<(), Status> {
    as_caller(indicator, caller).hold_ceiling(level)
}

fn set_state(indicator: &mut Indicator, state: &str, progress: u16) -> Result<(), Status> {
    IndicatorContract::set(as_caller(indicator, APP), state, progress)
}

fn holder(indicator: &mut Indicator) -> String {
    let mut buf = [0u8; 64];
    let n = indicator.ceiling_holder(&mut buf).unwrap();
    String::from_utf8(buf[..n].to_vec()).unwrap()
}

fn readback_frame(indicator: &mut Indicator) -> Vec<[u8; 4]> {
    let mut buf = [0u8; LEDS * 4];
    let n = indicator.frame(&mut buf).unwrap();
    buf[..n]
        .chunks(4)
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect()
}

/// The application shows `colour` on every LED.
fn app_shows(indicator: &mut Indicator, colour: [u8; 4]) {
    let bytes: Vec<u8> = all(colour).concat();
    let app = as_caller(indicator, APP);
    Pixels::set(app, 0, &bytes).unwrap();
    Pixels::show(app).unwrap();
}

/// One ceiling caps each layer in turn: the application's frame, a state over it, locate over
/// that. Each layer keeps its own colours and brightness, and shows them whole once the ceiling
/// is given up.
#[test]
fn a_ceiling_caps_every_layer_and_the_layers_keep_what_they_were_given() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    tick(&mut indicator, 0);
    assert_eq!(indicator.ceiling(), Ok(None));
    assert_eq!(holder(&mut indicator), "none");

    hold(&mut indicator, BENCH, 40).unwrap();
    app_shows(&mut indicator, [200, 100, 0, 0]);
    tick(&mut indicator, 10);
    assert_eq!(
        fake.last(),
        all([40, 20, 0, 0]),
        "the app's frame, capped, colour kept"
    );
    assert_eq!(
        readback_frame(&mut indicator),
        all([40, 20, 0, 0]),
        "frame reads what is sent"
    );
    assert_eq!(
        indicator.brightness(),
        Ok(255),
        "the layer's brightness is its own"
    );

    set_state(&mut indicator, "failed", NO_PROGRESS).unwrap();
    tick(&mut indicator, 20);
    assert_eq!(fake.last(), all([40, 0, 0, 0]), "a state, capped");

    indicator.locate(5).unwrap();
    tick(&mut indicator, 30);
    assert_eq!(fake.last(), all([40, 40, 40, 0]), "locate, capped");

    as_caller(&mut indicator, BENCH).release_ceiling().unwrap();
    tick(&mut indicator, 40);
    assert_eq!(
        fake.last(),
        all([255, 255, 255, 0]),
        "locate at its own brightness"
    );
    indicator.locate(0).unwrap();
    tick(&mut indicator, 50);
    assert_eq!(fake.last(), all([255, 0, 0, 0]), "the state as it was set");
    set_state(&mut indicator, "idle", NO_PROGRESS).unwrap();
    tick(&mut indicator, 60);
    assert_eq!(
        fake.last(),
        all([200, 100, 0, 0]),
        "the app's frame as it was shown"
    );
    assert_eq!(indicator.ceiling(), Ok(None));
}

/// The lowest held wins, and the readback names its holder. When the holder gives it up or goes,
/// the next lowest is in force; a caller that holds none going changes nothing.
#[test]
fn the_lowest_ceiling_wins_and_the_next_takes_over_when_its_holder_goes() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    set_state(&mut indicator, "failed", NO_PROGRESS).unwrap();
    tick(&mut indicator, 0);

    hold(&mut indicator, BENCH, 100).unwrap();
    hold(&mut indicator, ATLAS, 30).unwrap();
    tick(&mut indicator, 10);
    assert_eq!(indicator.ceiling(), Ok(Some(30)));
    assert_eq!(holder(&mut indicator), "caller 6");
    assert_eq!(fake.last(), all([30, 0, 0, 0]));

    // A higher one held later does not lift it.
    hold(&mut indicator, APP, 200).unwrap();
    tick(&mut indicator, 20);
    assert_eq!(fake.last(), all([30, 0, 0, 0]));

    // A holder changes its own: it is replaced, not added.
    hold(&mut indicator, ATLAS, 120).unwrap();
    tick(&mut indicator, 30);
    assert_eq!(indicator.ceiling(), Ok(Some(100)));
    assert_eq!(holder(&mut indicator), "caller 5");
    assert_eq!(fake.last(), all([100, 0, 0, 0]));

    // A caller with no ceiling goes: nothing changes.
    Lifecycle::caller_gone(&mut indicator, CallerId(99));
    tick(&mut indicator, 40);
    assert_eq!(fake.last(), all([100, 0, 0, 0]));

    // The lowest's holder goes: the next lowest is in force.
    Lifecycle::caller_gone(&mut indicator, BENCH);
    tick(&mut indicator, 50);
    assert_eq!(indicator.ceiling(), Ok(Some(120)));
    assert_eq!(holder(&mut indicator), "caller 6");
    assert_eq!(fake.last(), all([120, 0, 0, 0]));

    as_caller(&mut indicator, ATLAS).release_ceiling().unwrap();
    as_caller(&mut indicator, ATLAS).release_ceiling().unwrap();
    tick(&mut indicator, 60);
    assert_eq!(holder(&mut indicator), "caller 7");
    assert_eq!(fake.last(), all([200, 0, 0, 0]));

    Lifecycle::caller_gone(&mut indicator, APP);
    tick(&mut indicator, 70);
    assert_eq!(indicator.ceiling(), Ok(None));
    assert_eq!(holder(&mut indicator), "none");
}

/// 0 is dark, over everything. On a tie the earliest holder is named.
#[test]
fn a_ceiling_of_zero_is_dark_and_a_tie_names_the_earliest() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    indicator.locate(5).unwrap();
    tick(&mut indicator, 0);
    assert_eq!(fake.last(), all([255, 255, 255, 0]));
    hold(&mut indicator, ATLAS, 0).unwrap();
    hold(&mut indicator, BENCH, 0).unwrap();
    tick(&mut indicator, 10);
    assert_eq!(fake.last(), all(DARK));
    assert_eq!(readback_frame(&mut indicator), all(DARK));
    assert_eq!(holder(&mut indicator), "caller 6");
    assert!(
        indicator.locating().unwrap(),
        "locate is still the top layer"
    );
}

/// An LED's light is its brightest colour plus its white. An LED above the ceiling is scaled down
/// to it, never past it; one at or under it is left alone.
#[test]
fn each_led_is_scaled_to_the_ceiling_by_its_colour_plus_its_white() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    hold(&mut indicator, BENCH, 100).unwrap();
    let frame: Vec<u8> = [
        [100, 100, 100, 100], // light 200: halved
        [255, 255, 255, 255], // light 510, white folded in on an RGB strip
        [60, 0, 30, 40],      // light 100: at the ceiling, untouched
        [0, 3, 1, 0],         // dim: untouched
    ]
    .concat();
    let app = as_caller(&mut indicator, APP);
    Pixels::set(app, 0, &frame).unwrap();
    Pixels::show(app).unwrap();
    tick(&mut indicator, 0);
    let sent = fake.last();
    assert_eq!(
        sent,
        vec![
            [50, 50, 50, 50],
            [50, 50, 50, 50],
            [60, 0, 30, 40],
            [0, 3, 1, 0]
        ]
    );
    for led in sent {
        let light = u16::from(led[0].max(led[1]).max(led[2])) + u16::from(led[3]);
        assert!(light <= 100, "{led:?}");
    }
}

/// A frame that does not change is sent again when a ceiling is held, changed or given up, so a
/// solid state is capped at once.
#[test]
fn a_new_ceiling_sends_a_still_frame_again() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    set_state(&mut indicator, "done", NO_PROGRESS).unwrap();
    assert_eq!(
        tick(&mut indicator, 0),
        None,
        "a solid state asks for no more ticks"
    );
    let shows = fake.shows();
    assert_eq!(tick(&mut indicator, 5), None);
    assert_eq!(fake.shows(), shows, "nothing to send");

    hold(&mut indicator, BENCH, 16).unwrap();
    tick(&mut indicator, 10);
    assert_eq!(fake.shows(), shows + 1);
    assert_eq!(fake.last(), all([0, 16, 0, 0]));

    as_caller(&mut indicator, BENCH).release_ceiling().unwrap();
    tick(&mut indicator, 20);
    assert_eq!(fake.shows(), shows + 2);
    assert_eq!(fake.last(), all([0, 255, 0, 0]));
}

/// The board's ceiling caps the very first frame, always holds, and is named as the board's. A
/// caller may hold a lower one, not lift it.
#[test]
fn the_boards_ceiling_caps_the_first_frame_and_always_holds() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(
        fake,
        &[
            ("ceiling", ConfigValue::Int(32)),
            ("state.idle", ConfigValue::Str("solid #ffffff")),
        ],
    );
    tick(&mut indicator, 0);
    assert_eq!(fake.shows(), 1);
    assert_eq!(
        fake.last(),
        all([32, 32, 32, 0]),
        "dim from the first frame"
    );
    assert_eq!(indicator.ceiling(), Ok(Some(32)));
    assert_eq!(holder(&mut indicator), "board");

    hold(&mut indicator, ATLAS, 32).unwrap();
    assert_eq!(
        holder(&mut indicator),
        "board",
        "the board's first on a tie"
    );
    hold(&mut indicator, ATLAS, 200).unwrap();
    tick(&mut indicator, 10);
    assert_eq!(fake.last(), all([32, 32, 32, 0]), "not lifted");
    hold(&mut indicator, ATLAS, 8).unwrap();
    tick(&mut indicator, 20);
    assert_eq!(fake.last(), all([8, 8, 8, 0]));
    assert_eq!(holder(&mut indicator), "caller 6");
    Lifecycle::caller_gone(&mut indicator, ATLAS);
    tick(&mut indicator, 30);
    assert_eq!(fake.last(), all([32, 32, 32, 0]), "back to the board's");
    assert_eq!(holder(&mut indicator), "board");
}

#[test]
fn the_boards_ceiling_is_a_byte() {
    let check = |level: i64| {
        let entries = [("ceiling", ConfigValue::Int(level))];
        <Indicator as Lifecycle>::check_config(&Config::new(&entries)).map_err(|e| e.key.to_owned())
    };
    assert_eq!(check(256), Err("ceiling".to_owned()));
    assert_eq!(check(-1), Err("ceiling".to_owned()));
    assert_eq!(check(0), Ok(()));
    assert_eq!(check(255), Ok(()));
    assert!(start(FakePixels::leak(LEDS), &[("ceiling", ConfigValue::Int(0))]).is_ok());
}

/// Room for a fixed number of holders. One more is refused; a holder may still change its own,
/// and a slot freed is taken.
#[test]
fn one_holder_more_than_there_is_room_for_is_refused_busy() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    for n in 0..MAX_CEILINGS as u64 {
        hold(&mut indicator, CallerId(100 + n), 200).unwrap();
    }
    assert_eq!(hold(&mut indicator, CallerId(999), 10), Err(Status::BUSY));
    assert_eq!(
        indicator.ceiling(),
        Ok(Some(200)),
        "the refused one is not held"
    );
    hold(&mut indicator, CallerId(100), 50).unwrap();
    assert_eq!(indicator.ceiling(), Ok(Some(50)));
    Lifecycle::caller_gone(&mut indicator, CallerId(101));
    hold(&mut indicator, CallerId(999), 10).unwrap();
    assert_eq!(indicator.ceiling(), Ok(Some(10)));
}

/// Another device on the board holding a ceiling is named as a device, by its slot.
#[test]
fn a_device_holder_is_named_as_a_device() {
    let fake = FakePixels::leak(LEDS);
    let mut indicator = indicator(fake, &[]);
    hold(&mut indicator, CallerId::device(3), 60).unwrap();
    assert_eq!(holder(&mut indicator), "device 3");
    let mut small = [0u8; 4];
    assert_eq!(
        indicator.ceiling_holder(&mut small),
        Err(Status::BUFFER_TOO_SMALL)
    );
}
