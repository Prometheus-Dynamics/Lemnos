//! An indicator: named states (`idle`, `receiving`, `writing`, `verifying`, `done`, `failed`)
//! shown on LEDs, as `indicator/1`. A caller sets the state; the board says what each state looks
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
//! 3. A state set through `indicator/1`: `receiving`, `writing`, `verifying`, `failed`, and `done`
//!    for `done_ms` after it is set, when it drops to `idle`. `failed` stays until another state
//!    is set.
//! 4. The `lamp` self-test, for its two seconds.
//! 5. Locate (`indicator/1` `locate`), for the seconds asked, ending by itself.
//!
//! Every layer keeps taking what it is given while another is on top: an application's frames
//! land in its buffer and a state set under a locate is kept. When the top layer ends, the one
//! under it shows at once, the application's latest frame included. Nothing here makes a look:
//! an application computes its own frames, and each state's pattern is the board's.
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
//! | `locate` | `blink #ffffff period=250` | The pattern locate shows. |
//! | `done_ms` | 5000 | How long `done` shows before it drops to `idle`: 0 to 60000. |
//!
//! The built-in patterns are `idle` off, `receiving` a blue blink, `writing` a green bar over a dim
//! green, `verifying` a yellow chase, `done` solid green and `failed` a fast red blink.
//!
//! # Time
//!
//! The driver has no clock of its own. It is ticked: after it starts, after each method call, and when
//! the time it returned comes round. A state whose pattern never changes (`off`, `solid`, and a bar
//! at a fixed progress) costs nothing after it is drawn: its tick returns `None`. A blink or chase
//! returns the next instant its frame changes.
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
//! With the default `alloc` feature enabled, the daemon [`Indicator`] driver allocates its frame
//! and the application's two buffers (4 bytes per LED each) when it starts; steady state allocates
//! nothing. An application's frame costs two copies of 4 bytes per LED here (into its buffer at
//! `set`, and to the shown frame at `show`), then the same `set` and `show` to the strip that
//! driving the strip itself would have made.
//!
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
