//! The `system.operator/1` contract: lets a person in to the board's remote access, so a change
//! that shuts the rest out (the security switch turning on) does not shut them out too.
//!
//! The answer is text, one line:
//!
//! - `operator <name> <fingerprint> <state> <may>` when the remote access took the person in:
//!   `state` is `enrolled`, `pending` or `revoked`, and `may` is `everything`, or what the person
//!   may do, comma-separated (`read`, `actions:<a>+<b>`), or `nothing`.
//! - `refused: <why>` when it did not, in its own words. Nothing changed.

#![no_std]

use lemnos_core::{Result, contract};

/// The most an answer may say.
pub const TEXT_MAX: usize = 512;
/// The bytes of a key.
pub const KEY_LEN: usize = 32;
/// The most bytes of a name. A call from one driver to another carries at most 64 bytes of
/// arguments (`lemnos_core::LOCAL_ARGS`): the key, the name and the answer's buffer fit in it.
pub const NAME_MAX: usize = 20;

#[contract("system.operator", version = 1, kind = "system")]
pub trait Operator {
    /// Enrols the holder of `public_key` (an ed25519 key, its [`KEY_LEN`] bytes) as an operator
    /// called `name` (at most [`NAME_MAX`] bytes), with every right. The answer is one line, as
    /// above; a key or a name that is not one is answered `refused:` too.
    #[method(1)]
    fn enroll_everything(
        &mut self,
        public_key: &[u8],
        name: &str,
        #[out(text)] into: &mut [u8],
    ) -> Result<usize>;
}
