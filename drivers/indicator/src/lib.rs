//! An indicator: named states (`idle`, `receiving`, `writing`, `done`, `link_lost` and the rest of
//! [`STATES`]) shown on LEDs, as `indicator/1`. A caller sets the state; the board says what each state looks
//! like.
//!
//! # One writer, in layers
//!
//! The indicator is the only writer of its LEDs, and what it shows is the top one of these, lowest
//! first:
//!
//! 1. `idle`: the board's idle pattern (off unless the board sets one).
//! 2. The application's frames. The driver also serves `pixels/1`: an application drives the
//!    *indicator* as it would a strip (`pixel_count`, `set`, `show`) and never the strip itself.
//!    The first caller to `set` or `show` owns the layer; another caller is refused `BUSY` until
//!    the owner goes or gives it up (`indicator/1` `release`), and then the layer is gone and
//!    what is under it shows. An application that only pauses shows a dark frame and stays the
//!    owner; one that is done releases, so another program can draw. A frame is taken whole at
//!    `show`, so a frame sent in several `set` calls is never shown half way.
//! 3. A state set through `indicator/1`. Each stays until another state is set, but `done`, which
//!    drops to `idle` `done_ms` after it is set (unless `done_ms` is 0). The same state set again
//!    with a new progress carries its pattern on where it is (a breath changes pace, it never
//!    jumps); a different state starts its pattern from the beginning. When the caller that set a
//!    working state goes, `link_lost` shows (the contract's rule).
//! 4. The `lamp` self-test, for its two seconds.
//! 5. Locate (`indicator/1` `locate`), for the seconds asked, ending by itself.
//!
//! Every layer keeps taking what it is given while another is on top: an application's frames
//! land in its buffer and a state set under a locate is kept. When the top layer ends, the one
//! under it shows at once, the application's latest frame included. Nothing here makes a look:
//! an application computes its own frames, and each state's pattern is the board's.
//!
//! # The brightness ceiling
//!
//! Over every layer, whichever is on top, sits a ceiling on the light sent to each LED, for a
//! board whose supply cannot carry the strip at full. An LED's light is its brightest colour
//! channel plus its white one (on an RGB strip the white is added to each colour, so the sum is
//! the most any channel is driven). An LED above the ceiling is scaled down to it, each channel
//! rounded down, so its colour stays and its light never passes the ceiling; an LED at or under it
//! is sent as it is. Only the output is capped: every layer keeps what its owner set, and the
//! `brightness` and `pattern` readbacks are the layer's own. `frame` reads what is sent.
//!
//! A caller holds a ceiling with `indicator/1` `hold_ceiling(level)`, at most one each (a second
//! call replaces its first), and up to `MAX_CEILINGS` callers at once; one more is refused `BUSY`.
//! The board may set one in `ceiling`, which holds from the first frame and never goes. The
//! lowest held is in force, and 0 is dark. A caller's ceiling goes on `release_ceiling` or when
//! the caller goes (`caller_gone`: its session ends, or a bridge drops it at the end of its
//! lease), and the next lowest is in force at the next tick. A new ceiling sends a frame that is
//! not changing again at once. `ceiling` reads the level in force, `ceiling_holder` who holds it
//! (`none`, `board`, `caller <n>` or `device <n>`; on a tie the board, then the earliest caller).
//!
//! # Wiring
//!
//! - `pixels` (required): a `pixels/1` device the LEDs are on: the LED strip driver, or a GPIO LED
//!   driver that provides `pixels/1`. The LED count is the device's `pixel_count`.
//!
//! ```toml
//! [[devices]]
//! id = "indicator"
//! driver = "indicator"
//! uses = { pixels = "strip" }
//! config = { "state.failed" = "blink #ff0000 period=250", brightness = 128 }
//! ```
//!
//! # Configuration
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `state.<name>` | the built-in pattern | The pattern for that state: see [`pattern`]. |
//! | `brightness` | 255 | Scales every pattern that sets no brightness of its own. |
//! | `ceiling` | none | The board's brightness ceiling, 0 (dark) to 255: no LED is sent more light than this, from the first frame (see above). A caller may hold a lower one, never lift it. |
//! | `locate` | `blink #ffffff period=250` | The pattern locate shows. |
//! | `done_ms` | 5000 | How long `done` shows before it drops to `idle`: 1 to 60000, or 0 to keep it until another state is set. |
//!
//! The built-in patterns are `idle` off, `receiving` a blue blink, `writing` a green bar over a dim
//! green, `verifying` a yellow chase, `done` solid green, `failed` a fast red blink, `waiting` a warm
//! white breath, `connected` a warm white fade-up, `backing_up` a teal bar, `erasing` an amber
//! comet, `link_lost` a red breath, `write_failed` a red bar, `verify_mismatch` red and violet
//! halves cross-fading, and `image_refused` solid orange. A board names its own in `state.<name>`.
//!
//! # Time
//!
//! The driver has no clock of its own. It is ticked: after it starts, after each method call, and when
//! the time it returned comes round. A state whose pattern never changes (`off`, `solid`, a bar at a
//! fixed progress, and a fade or bloom once it has risen) costs nothing after it is drawn: its tick
//! returns `None`. A blink, chase or comet returns the next instant its frame changes; a pattern
//! that moves all the time (a breath, a cross-fade, a fade or bloom while it rises) is drawn every
//! [`pattern::STEP_MS`].
//!
//! # Failure
//!
//! A failed write to the pixels is never final. The frame stays and is written again after a backoff
//! that starts at 100 ms, doubles, and is capped at 8 s. `health` reports the failure until a write
//! succeeds. Nothing auto-offs.
//!
//! # State
//!
//! Nothing is kept across a restart: the driver starts `idle` with no application frame, and the
//! callers set theirs again.
//!
//! # Allocation
//!
//! The frame and the application's two buffers (4 bytes per LED each), and room for
//! `MAX_CEILINGS` ceilings, are allocated when the driver starts; steady state allocates nothing,
//! and neither does holding or giving up a ceiling. An application's frame costs two copies of
//! 4 bytes per LED here (into its buffer at `set`, and to the shown frame at `show`), then the
//! same `set` and `show` to the strip that driving the strip itself would have made.

//! With `default-features = false`, only the zero-allocation [`pattern`] module is built, with no
//! heap allocator or daemon dependencies.

#![no_std]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod pattern;

#[cfg(feature = "alloc")]
mod daemon;
#[cfg(feature = "alloc")]
pub use daemon::{Indicator, IndicatorNeeds};
