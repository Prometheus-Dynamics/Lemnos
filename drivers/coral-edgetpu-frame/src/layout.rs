//! The program format `coral-edgetpu` loads (`npu/1`'s `load`).
//!
//! # Layout
//!
//! Little-endian throughout.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | [`MAGIC`] |
//! | 4 | 2 | version, [`VERSION`] |
//! | 6 | 2 | flags, 0 |
//! | 8 | 2 | slots: buffers the program runs on, numbered from 0; a run needs every one attached |
//! | 10 | 2 | chunks: entries of the chunk table, at least 1 |
//! | 12 | 4 | relocations: entries of the relocation table |
//! | 16 | 4 | cache steps: the steps run first when the chip's cached parameters are not this program's |
//! | 20 | 4 | steps: the steps of every run, at least 1 |
//! | 24 | 4 | body bytes, at least 1 |
//! | 28 | 4 | scratch bytes: a zeroed buffer the driver keeps for the program, or 0 |
//! | 32 | 8 | cache token: what the chip holds once the cache steps have run, 0 for none |
//! | 40 | 24 | reserved, 0 |
//!
//! Then `chunks` entries of [`CHUNK_BYTES`], the instruction chunks, each a range of the body:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | at: the body offset the chunk starts at |
//! | 4 | 4 | bytes, at least 1 |
//!
//! Then `relocations` entries of [`RELOCATION_BYTES`], each a place in a chunk where 32 bits of an
//! address go:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 2 | chunk |
//! | 2 | 2 | target: a slot, [`SCRATCH`] or [`BODY`] |
//! | 4 | 4 | bit: the chunk's bit the value's lowest bit goes to (see the driver's `write_bits`: the value's bit `i` goes to the chunk's bit `bit + i`, a chunk's bit `n` being bit `n % 8` of byte `n / 8`) |
//! | 8 | 4 | addend: bytes into the target |
//! | 12 | 1 | half: 0 for the address's low 32 bits, 1 for its high 32 bits |
//! | 13 | 3 | reserved, 0 |
//!
//! Then `cache steps` and then `steps` entries of [`STEP_BYTES`]:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 1 | op: [`op::SEND`], [`op::RECEIVE`] or [`op::WAIT`] |
//! | 1 | 1 | tag: for a send, [`tag::INSTRUCTIONS`], [`tag::INPUT`] or [`tag::PARAMETERS`]; for a receive, [`tag::OUTPUT`]; for a wait, the scalar core's interrupt, 0 to 3 |
//! | 2 | 2 | from or to: for instructions a chunk; otherwise a slot, [`SCRATCH`] or [`BODY`]; 0 for a wait |
//! | 4 | 4 | offset into it |
//! | 8 | 4 | bytes, at least 1; 0 for a wait |
//! | 12 | 4 | reserved, 0 |
//!
//! Then the body. A program is exactly header, tables and body long.
//!
//! Every range a step or relocation names is checked here against what the program holds; a
//! slot's range is checked again at each run against the buffer attached there. A receive never
//! writes the body.

/// The framing's first four bytes.
pub const MAGIC: [u8; 4] = *b"LTPU";

/// The only version.
pub const VERSION: u16 = 1;

/// Header bytes.
pub const HEADER_BYTES: usize = 64;

/// Bytes of one chunk entry.
pub const CHUNK_BYTES: usize = 8;

/// Bytes of one relocation.
pub const RELOCATION_BYTES: usize = 16;

/// Bytes of one step.
pub const STEP_BYTES: usize = 16;

/// Slots a program may use: the contract's `max_attached`.
pub const MAX_SLOTS: u16 = 32;

/// Instruction chunks a program may have.
pub const MAX_CHUNKS: u16 = 256;

/// Relocations a program may have.
pub const MAX_RELOCATIONS: u32 = 65_536;

/// Steps a program may have, cache steps and run steps together.
pub const MAX_STEPS: u32 = 65_536;

/// The largest body. The chip's parameter memory is 8 MiB; a model whose parameters stream
/// every run can be larger.
pub const MAX_BODY_BYTES: u32 = 64 << 20;

/// The largest scratch buffer.
pub const MAX_SCRATCH_BYTES: u32 = 16 << 20;

/// The largest program as loaded.
pub const MAX_PROGRAM_BYTES: u32 = HEADER_BYTES as u32
    + MAX_CHUNKS as u32 * CHUNK_BYTES as u32
    + (MAX_RELOCATIONS * RELOCATION_BYTES as u32)
    + (MAX_STEPS * STEP_BYTES as u32)
    + MAX_BODY_BYTES;

/// Target: the body itself.
pub const BODY: u16 = 0xffff;

/// Target: the scratch buffer.
pub const SCRATCH: u16 = 0xfffe;

/// Step operations.
pub mod op {
    /// Send bytes to the chip, after a header naming the tag and the length.
    pub const SEND: u8 = 1;
    /// Receive bytes from the chip.
    pub const RECEIVE: u8 = 2;
    /// Wait until the chip says a scalar core interrupt was raised.
    pub const WAIT: u8 = 3;
}

/// The tags of the chip's streams (libedgetpu `usb_ml_commands.h`, `DescriptorTag`).
pub mod tag {
    pub const INSTRUCTIONS: u8 = 0;
    pub const INPUT: u8 = 1;
    pub const PARAMETERS: u8 = 2;
    pub const OUTPUT: u8 = 3;
    /// The first of the four scalar core interrupts; interrupt `n` is `INTERRUPT_0 + n`.
    pub const INTERRUPT_0: u8 = 4;
}
