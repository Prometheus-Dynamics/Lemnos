//! The `system.start/1` contract: whether the board holds its heavy work at this start.
//!
//! A board that restarts several times in a row without shutting down, each time soon after it
//! started, is most likely losing its power when its work starts. It then comes up with that work
//! held, and says why. What "heavy work" is belongs to the software above Lemnos: it reads `state`
//! and starts nothing it saved while it says `held`.

#![no_std]

use lemnos_core::{Result, contract};

#[contract("system.start", version = 1, kind = "system")]
pub trait Start {
    /// The start's state as text, one fact per line: `held` or `go`; `unclean N`, the starts in a
    /// row that followed a boot with no clean stop in its first two minutes; `spread_ms N`, how long
    /// to wait before the first heavy start; while held, `reason <words>`; after a release,
    /// `released by <who>`. Returns its length; `BUFFER_TOO_SMALL` when it doesn't fit.
    #[method(1)]
    fn state(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;

    /// Lets the held work start in this boot. The count is kept: a board that loses its power
    /// again is held again at its next start. Nothing to do when the start is not held.
    #[method(2)]
    fn release(&mut self) -> Result<()>;
}
