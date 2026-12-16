//! The `indicator/1` contract: a device that shows named states, such as "receiving" or "failed",
//! on LEDs. A caller sets the state; what each state looks like is the board's, not Lemnos's.
//!
//! The states a device accepts are the list [`STATES`], and the `states` method returns the same
//! list as text, comma-separated, so a caller can ask a device which states it knows. A state
//! name the device does not list is refused `INVALID_ARGUMENT`.
//!
//! Locate. `locate` makes the device show its locate look for a number of seconds, over whatever
//! else it shows, so a person can find the board among others; `locating` says whether it is
//! showing now. The look is the board's. It ends at its time, on `locate(0)`, or when the caller
//! that asked goes; what was under it is shown again at once.
//!
//! The application's layer. A device that also serves `pixels/1` takes an application's frames
//! there, from one owner at a time (see the indicator driver). `release` gives that ownership up
//! without ending the session.
//!
//! Progress is a fraction of the job the state belongs to, in per mille (0 to 1000), or
//! [`NO_PROGRESS`] when the state has none. Setting the state a device already shows, with a new
//! progress, moves the progress on and keeps the look going where it is: a caller may send its
//! progress as often as it likes (ten times a second is plenty). `write_failed` takes the last
//! progress the write reached, so the look can show where it stopped; a caller always passes it.
//!
//! Working states and end states. `receiving`, `writing`, `verifying`, `waiting`, `connected`,
//! `backing_up` and `erasing` are working states: a job is under way. When the caller that set a
//! working state goes (its session ends), the device shows `link_lost` by itself; a caller never
//! sets `link_lost`. The rest (`idle`, `done`, `failed`, `link_lost`, `write_failed`,
//! `verify_mismatch`, `image_refused`) are end states, and stay when their caller goes.
//!
//! A device older than a state refuses its name `INVALID_ARGUMENT`; a caller asks `states` first.
//!
//! The brightness ceiling. A caller that needs the LEDs dim, such as a bench whose supply cannot
//! carry the strip at full, holds a ceiling with `hold_ceiling`: no LED is sent more light than
//! the ceiling, whatever layer is on top. It caps what goes to the LEDs, not the layers: each
//! layer keeps what its owner set, and shows at its own brightness again once no ceiling is lower.
//! Each caller holds at most one ceiling, and the lowest held wins; 0 is dark. A caller's ceiling
//! goes with the caller (its session ends, or a bridge's lease drops it) or on `release_ceiling`.
//! The board may set one too, which always holds. `ceiling` and `ceiling_holder` read what is in
//! force and who holds it.

#![no_std]

use lemnos_core::{Result, contract};

/// The states an indicator accepts, in the order `states` lists them. New states are added at the
/// end, so a state keeps its place.
pub const STATES: [&str; 14] = [
    "idle",
    "receiving",
    "writing",
    "verifying",
    "done",
    "failed",
    "waiting",
    "connected",
    "backing_up",
    "erasing",
    "link_lost",
    "write_failed",
    "verify_mismatch",
    "image_refused",
];

/// Passed as the progress when a state has none.
pub const NO_PROGRESS: u16 = 0xFFFF;

/// The largest progress a state takes: 1000 per mille, the whole of its job.
pub const FULL_PROGRESS: u16 = 1000;

/// The most callers that hold a ceiling at once. One more is refused `BUSY`.
pub const MAX_CEILINGS: usize = 8;

/// The longest a `locate` may be asked for, in seconds: ten minutes.
pub const MAX_LOCATE_SECONDS: u16 = 600;

#[contract("indicator", version = 1)]
pub trait Indicator {
    /// Shows `state`, with its progress per mille or [`NO_PROGRESS`]. A state the device does not
    /// list, or a progress above [`FULL_PROGRESS`] that isn't [`NO_PROGRESS`], is refused.
    #[method(1)]
    fn set(&mut self, state: &str, progress: u16) -> Result<()>;
    /// The states this device accepts, as text: their names, comma-separated, in [`STATES`]'s order.
    /// Returns its length; `BUFFER_TOO_SMALL` when it doesn't fit. The whole list of [`STATES`] is
    /// 134 bytes, so a 256-byte buffer holds the list with room for more.
    #[method(2)]
    fn states(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
    /// Shows the locate look for `seconds`, over anything else the device shows; 0 ends it now.
    /// A new call replaces the one before it. More than [`MAX_LOCATE_SECONDS`] is refused
    /// `INVALID_ARGUMENT`, and `BUSY` while the device runs a test that needs its LEDs.
    #[added]
    #[method(3)]
    fn locate(&mut self, seconds: u16) -> Result<()>;
    /// Whether the locate look is showing now.
    #[added]
    #[method(4, reading = switch)]
    fn locating(&mut self) -> Result<bool>;
    /// Gives up the application's layer: the caller's frames go, what is under them shows, and
    /// the next caller to draw owns the layer. For an application that is done with the LEDs but
    /// keeps its session; one that only pauses shows a dark frame and stays the owner. Nothing
    /// to give up is not an error; `BUSY` when another caller owns the layer.
    #[added]
    #[method(5)]
    fn release(&mut self) -> Result<()>;
    /// The top layer currently driving the hardware LEDs: `"idle"`, `"app"`, `"state"`,
    /// `"lamp"`, or `"locate"`.
    #[added]
    #[method(6, reading = text)]
    fn layer(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
    /// The currently active named state (one of [`STATES`], `"idle"` when none is active).
    #[added]
    #[method(7, reading = text)]
    fn state(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
    /// The active pattern specification driving the LEDs (for example `"blink #ffffff period=250 brightness=255"`),
    /// or `"app"` while the application's `pixels/1` frame layer is on top.
    #[added]
    #[method(8, reading = text)]
    fn pattern(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
    /// The active brightness (`0..=255`): the active pattern's brightness, or `255` while an
    /// unscaled application frame is on top. The layer's own, before any ceiling.
    #[added]
    #[method(9, reading = range)]
    fn brightness(&mut self) -> Result<u8>;
    /// The active state's progress in per mille (`0..=1000`), or `None` when none is set.
    #[added]
    #[method(10, reading = range)]
    fn progress(&mut self) -> Result<Option<u16>>;
    /// The per-LED RGBW frame currently rendered for the hardware strip (`4 * pixel_count` bytes:
    /// `[r, g, b, w]` per LED, 0..=255), as it is sent: with the ceiling in force applied. Returns
    /// its byte length, or `BUFFER_TOO_SMALL`.
    #[added]
    #[method(11, reading = colour_array)]
    fn frame(&mut self, #[out(bytes)] into: &mut [u8]) -> Result<usize>;
    /// Holds a brightness ceiling of `level` (0 dark, 255 no cap) for this caller, replacing the
    /// one it held. An LED's light is its brightest colour channel plus its white channel; an LED
    /// brighter than the ceiling is scaled down to it, keeping its colour. The lowest ceiling held
    /// by anyone is the one in force. It lasts until the caller goes or calls `release_ceiling`;
    /// `BUSY` when [`MAX_CEILINGS`] other callers hold one.
    #[added]
    #[method(12)]
    fn hold_ceiling(&mut self, level: u8) -> Result<()>;
    /// Gives up this caller's ceiling. The next lowest held is in force, or none. Holding none is
    /// not an error.
    #[added]
    #[method(13)]
    fn release_ceiling(&mut self) -> Result<()>;
    /// The ceiling in force (`0..=255`), or `None` when no one holds one.
    #[added]
    #[method(14, reading = range)]
    fn ceiling(&mut self) -> Result<Option<u8>>;
    /// Who holds the ceiling in force: `"none"`, `"board"` (the board file's), `"caller <n>"` (a
    /// client, by the number the daemon gives its connection) or `"device <n>"` (another device on
    /// the board). When several hold the same level, the board, then the earliest caller to hold
    /// it.
    #[added]
    #[method(15, reading = text)]
    fn ceiling_holder(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
}
