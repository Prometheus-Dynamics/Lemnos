//! The framing a program is loaded in: a header, three tables, and a body the driver never reads.
//!
//! # Why a framing
//!
//! The accelerator takes no program. Over USB it takes a stream of transfers, each a header and
//! some bytes: instructions, inputs, parameters; it sends outputs back, and says when a part of
//! the work is done. Which transfers, in what order, of which bytes, is fixed by the compiled
//! model, and the vendor's runtime works it out by reading the model. Here the caller works it
//! out and writes it down: the steps of a run, the bytes each step sends or receives, and the
//! places in the instructions where an address goes. The driver follows the steps, and writes the
//! addresses; it reads nothing else of the body.
//!
//! The addresses are not where anything is. Over USB the accelerator reaches no memory of the
//! host: what it gets is what the steps send it. An address in the instructions only names a
//! stream to the accelerator, so the driver writes a fixed one per target (see [`Target::base`]),
//! the same for every program and every run.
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
//! | 4 | 4 | bit: the chunk's bit the value's lowest bit goes to (see [`write_bits`]) |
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

/// Why a program's framing was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramingError {
    /// Not [`MAGIC`], or not [`VERSION`].
    Magic,
    /// A flag or reserved field this version does not know.
    Reserved,
    /// An empty body, or one past [`MAX_BODY_BYTES`].
    Body,
    /// Scratch past [`MAX_SCRATCH_BYTES`].
    Scratch,
    /// More than [`MAX_SLOTS`] slots.
    Slots,
    /// No chunk, more than [`MAX_CHUNKS`], or one that is empty or not inside the body.
    Chunk,
    /// More relocations or steps than the limits, or no run step.
    Count,
    /// The program is not exactly header, tables and body long.
    Length,
    /// A relocation's chunk, place, target, addend or half is not one the program has.
    Relocation,
    /// A step's op, tag, source or range is not one the program has.
    Step,
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    let mut b = [0; 2];
    if let Some(from) = bytes.get(at..at + 2) {
        b.copy_from_slice(from);
    }
    u16::from_le_bytes(b)
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut b = [0; 4];
    if let Some(from) = bytes.get(at..at + 4) {
        b.copy_from_slice(from);
    }
    u32::from_le_bytes(b)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut b = [0; 8];
    if let Some(from) = bytes.get(at..at + 8) {
        b.copy_from_slice(from);
    }
    u64::from_le_bytes(b)
}

/// A checked header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Slots, at most [`MAX_SLOTS`].
    pub slots: u16,
    /// Instruction chunks, 1 to [`MAX_CHUNKS`].
    pub chunks: u16,
    /// Relocation entries.
    pub relocations: u32,
    /// Steps run first when the chip's cached parameters are not this program's.
    pub cache_steps: u32,
    /// Steps of every run, at least 1.
    pub steps: u32,
    /// Body bytes, 1 to [`MAX_BODY_BYTES`].
    pub body: u32,
    /// Scratch bytes, at most [`MAX_SCRATCH_BYTES`].
    pub scratch: u32,
    /// What the chip holds after the cache steps; 0 when there are none.
    pub cache_token: u64,
}

impl Header {
    /// Checks the header of a program `total` bytes long.
    pub fn parse(bytes: &[u8; HEADER_BYTES], total: u32) -> Result<Self, FramingError> {
        if bytes[..4] != MAGIC || u16_at(bytes, 4) != VERSION {
            return Err(FramingError::Magic);
        }
        if u16_at(bytes, 6) != 0 || bytes[40..].iter().any(|&b| b != 0) {
            return Err(FramingError::Reserved);
        }
        let header = Self {
            slots: u16_at(bytes, 8),
            chunks: u16_at(bytes, 10),
            relocations: u32_at(bytes, 12),
            cache_steps: u32_at(bytes, 16),
            steps: u32_at(bytes, 20),
            body: u32_at(bytes, 24),
            scratch: u32_at(bytes, 28),
            cache_token: u64_at(bytes, 32),
        };
        if header.body == 0 || header.body > MAX_BODY_BYTES {
            return Err(FramingError::Body);
        }
        if header.scratch > MAX_SCRATCH_BYTES {
            return Err(FramingError::Scratch);
        }
        if header.slots > MAX_SLOTS {
            return Err(FramingError::Slots);
        }
        if header.chunks == 0 || header.chunks > MAX_CHUNKS {
            return Err(FramingError::Chunk);
        }
        let steps = u64::from(header.cache_steps) + u64::from(header.steps);
        if header.steps == 0
            || steps > u64::from(MAX_STEPS)
            || header.relocations > MAX_RELOCATIONS
            // Cache steps and a token come together: a token says what the steps leave behind.
            || (header.cache_steps == 0) != (header.cache_token == 0)
        {
            return Err(FramingError::Count);
        }
        if u64::from(total) != header.total_bytes() {
            return Err(FramingError::Length);
        }
        Ok(header)
    }

    /// The program's length, from its header.
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.body_at() as u64 + self.body as u64
    }

    /// Where the chunk table starts.
    #[must_use]
    pub const fn chunks_at(&self) -> usize {
        HEADER_BYTES
    }

    /// Where the relocation table starts.
    #[must_use]
    pub const fn relocations_at(&self) -> usize {
        self.chunks_at() + self.chunks as usize * CHUNK_BYTES
    }

    /// Where the steps start: the cache steps, then the run steps.
    #[must_use]
    pub const fn steps_at(&self) -> usize {
        self.relocations_at() + self.relocations as usize * RELOCATION_BYTES
    }

    /// Where the body starts.
    #[must_use]
    pub const fn body_at(&self) -> usize {
        self.steps_at() + (self.cache_steps as usize + self.steps as usize) * STEP_BYTES
    }
}

/// A checked instruction chunk: a range of the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// Body offset.
    pub at: u32,
    /// Bytes, at least 1.
    pub bytes: u32,
}

impl Chunk {
    /// Checks one chunk entry of a program with `header`.
    pub fn parse(bytes: &[u8; CHUNK_BYTES], header: &Header) -> Result<Self, FramingError> {
        let chunk = Self {
            at: u32_at(bytes, 0),
            bytes: u32_at(bytes, 4),
        };
        if chunk.bytes == 0 || u64::from(chunk.at) + u64::from(chunk.bytes) > u64::from(header.body)
        {
            return Err(FramingError::Chunk);
        }
        Ok(chunk)
    }
}

/// What a relocation, a send or a receive names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The body.
    Body,
    /// The scratch buffer.
    Scratch,
    /// The buffer attached at a slot.
    Slot(u16),
}

impl Target {
    fn parse(raw: u16, header: &Header) -> Option<Self> {
        match raw {
            BODY => Some(Self::Body),
            SCRATCH if header.scratch > 0 => Some(Self::Scratch),
            slot if slot < header.slots => Some(Self::Slot(slot)),
            _ => None,
        }
    }

    /// The address the instructions name this target by: distinct per target, 4 KiB aligned,
    /// never 0. The chip reaches no host memory over USB, so this names a stream, not a place.
    #[must_use]
    pub const fn base(self) -> u64 {
        let index: u64 = match self {
            Self::Slot(slot) => slot as u64,
            Self::Scratch => SCRATCH as u64,
            Self::Body => BODY as u64,
        };
        (index + 1) << 32
    }

    /// The bytes the target has, when the program alone says: the body and scratch. A slot's
    /// size is the attached buffer's, known at a run.
    const fn known_bytes(self, header: &Header) -> Option<u32> {
        match self {
            Self::Body => Some(header.body),
            Self::Scratch => Some(header.scratch),
            Self::Slot(_) => None,
        }
    }
}

/// A checked relocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Relocation {
    /// The chunk written.
    pub chunk: u16,
    /// The chunk's bit the value's lowest bit goes to; the 32 bits fit in the chunk.
    pub bit: u32,
    /// The target whose address is written.
    pub target: Target,
    /// Bytes into the target.
    pub addend: u32,
    /// The address's high 32 bits, or its low 32 bits.
    pub high: bool,
}

impl Relocation {
    /// Checks one relocation of a program with `header`, whose chunks are `chunks`.
    pub fn parse(
        bytes: &[u8; RELOCATION_BYTES],
        header: &Header,
        chunks: &[Chunk],
    ) -> Result<Self, FramingError> {
        let chunk = u16_at(bytes, 0);
        let bit = u32_at(bytes, 4);
        let addend = u32_at(bytes, 8);
        let high = match bytes[12] {
            0 => false,
            1 => true,
            _ => return Err(FramingError::Relocation),
        };
        if bytes[13..16] != [0; 3] {
            return Err(FramingError::Relocation);
        }
        let place = chunks
            .get(usize::from(chunk))
            .ok_or(FramingError::Relocation)?;
        if u64::from(bit) + 32 > u64::from(place.bytes) * 8 {
            return Err(FramingError::Relocation);
        }
        let target = Target::parse(u16_at(bytes, 2), header).ok_or(FramingError::Relocation)?;
        if target
            .known_bytes(header)
            .is_some_and(|size| addend >= size)
        {
            return Err(FramingError::Relocation);
        }
        Ok(Self {
            chunk,
            bit,
            target,
            addend,
            high,
        })
    }

    /// The 32 bits this relocation writes.
    #[must_use]
    pub const fn value(&self) -> u32 {
        let address = self.target.base() + self.addend as u64;
        if self.high {
            (address >> 32) as u32
        } else {
            address as u32
        }
    }
}

/// Writes the 32 bits of `value` into `chunk` from bit `bit`: the value's bit `i` goes to the
/// chunk's bit `bit + i`, a chunk's bit `n` being bit `n % 8` of byte `n / 8`. `false`, with
/// nothing written, when the bits are not all in the chunk.
pub fn write_bits(chunk: &mut [u8], bit: u32, value: u32) -> bool {
    let bit = bit as usize;
    if bit.checked_add(32).is_none_or(|end| end > chunk.len() * 8) {
        return false;
    }
    for i in 0..32 {
        let to = bit + i;
        let mask = 1u8 << (to % 8);
        if value >> i & 1 == 1 {
            chunk[to / 8] |= mask;
        } else {
            chunk[to / 8] &= !mask;
        }
    }
    true
}

/// A checked step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Send a chunk of instructions.
    Instructions { chunk: u16 },
    /// Send `bytes` from `offset` of `from` with `tag`: [`tag::INPUT`] or [`tag::PARAMETERS`].
    Send {
        tag: u8,
        from: Target,
        offset: u32,
        bytes: u32,
    },
    /// Receive `bytes` into `to` at `offset`: never the body.
    Receive { to: Target, offset: u32, bytes: u32 },
    /// Wait for the scalar core's interrupt `interrupt` (0 to 3).
    Wait { interrupt: u8 },
}

impl Step {
    /// Checks one step of a program with `header`, whose chunks are `chunks`.
    pub fn parse(
        bytes: &[u8; STEP_BYTES],
        header: &Header,
        chunks: &[Chunk],
    ) -> Result<Self, FramingError> {
        let (op, tag) = (bytes[0], bytes[1]);
        let raw = u16_at(bytes, 2);
        let offset = u32_at(bytes, 4);
        let len = u32_at(bytes, 8);
        if u32_at(bytes, 12) != 0 {
            return Err(FramingError::Step);
        }
        let range = |target: Target| -> Result<(), FramingError> {
            if len == 0 {
                return Err(FramingError::Step);
            }
            match target.known_bytes(header) {
                Some(size) if u64::from(offset) + u64::from(len) > u64::from(size) => {
                    Err(FramingError::Step)
                }
                _ => Ok(()),
            }
        };
        match (op, tag) {
            (op::SEND, tag::INSTRUCTIONS) => {
                let chunk = chunks.get(usize::from(raw)).ok_or(FramingError::Step)?;
                // A chunk goes whole: the instructions in it are linked as one.
                if offset != 0 || len != chunk.bytes {
                    return Err(FramingError::Step);
                }
                Ok(Self::Instructions { chunk: raw })
            }
            (op::SEND, tag::INPUT | tag::PARAMETERS) => {
                let from = Target::parse(raw, header).ok_or(FramingError::Step)?;
                range(from)?;
                Ok(Self::Send {
                    tag,
                    from,
                    offset,
                    bytes: len,
                })
            }
            (op::RECEIVE, tag::OUTPUT) => {
                let to = Target::parse(raw, header).ok_or(FramingError::Step)?;
                if to == Target::Body {
                    return Err(FramingError::Step);
                }
                range(to)?;
                Ok(Self::Receive {
                    to,
                    offset,
                    bytes: len,
                })
            }
            (op::WAIT, interrupt @ 0..=3) if raw == 0 && offset == 0 && len == 0 => {
                Ok(Self::Wait { interrupt })
            }
            _ => Err(FramingError::Step),
        }
    }

    /// The slot range this step reads or writes, to check against the attached buffer.
    #[must_use]
    pub const fn slot_range(&self) -> Option<(u16, u32, u32)> {
        match *self {
            Self::Send {
                from: Target::Slot(slot),
                offset,
                bytes,
                ..
            }
            | Self::Receive {
                to: Target::Slot(slot),
                offset,
                bytes,
            } => Some((slot, offset, bytes)),
            _ => None,
        }
    }
}

/// A program as loaded: its tables checked, its body copied, its relocations written.
#[derive(Debug)]
pub struct Program {
    /// The header.
    pub header: Header,
    /// The instruction chunks, ranges of `body`.
    pub chunks: Vec<Chunk>,
    /// The cache steps, then the run steps.
    pub steps: Vec<Step>,
    /// The body, with every relocation written.
    pub body: Vec<u8>,
}

impl Program {
    /// Checks a whole program and makes it ready to run. Allocates.
    pub fn load(bytes: &[u8]) -> Result<Self, FramingError> {
        let total = u32::try_from(bytes.len()).map_err(|_| FramingError::Length)?;
        let head: &[u8; HEADER_BYTES] = bytes
            .get(..HEADER_BYTES)
            .and_then(|b| b.try_into().ok())
            .ok_or(FramingError::Length)?;
        let header = Header::parse(head, total)?;
        let entry = |at: usize, len: usize| bytes.get(at..at + len).ok_or(FramingError::Length);

        let mut chunks = Vec::with_capacity(usize::from(header.chunks));
        for i in 0..usize::from(header.chunks) {
            let raw = entry(header.chunks_at() + i * CHUNK_BYTES, CHUNK_BYTES)?;
            let raw: &[u8; CHUNK_BYTES] = raw.try_into().map_err(|_| FramingError::Length)?;
            chunks.push(Chunk::parse(raw, &header)?);
        }

        let mut body = entry(header.body_at(), header.body as usize)?.to_vec();
        for i in 0..header.relocations as usize {
            let raw = entry(
                header.relocations_at() + i * RELOCATION_BYTES,
                RELOCATION_BYTES,
            )?;
            let raw: &[u8; RELOCATION_BYTES] = raw.try_into().map_err(|_| FramingError::Length)?;
            let relocation = Relocation::parse(raw, &header, &chunks)?;
            let chunk = chunks[usize::from(relocation.chunk)];
            let place = body
                .get_mut(chunk.at as usize..(chunk.at + chunk.bytes) as usize)
                .ok_or(FramingError::Relocation)?;
            if !write_bits(place, relocation.bit, relocation.value()) {
                return Err(FramingError::Relocation);
            }
        }

        let count = header.cache_steps as usize + header.steps as usize;
        let mut steps = Vec::with_capacity(count);
        for i in 0..count {
            let raw = entry(header.steps_at() + i * STEP_BYTES, STEP_BYTES)?;
            let raw: &[u8; STEP_BYTES] = raw.try_into().map_err(|_| FramingError::Length)?;
            steps.push(Step::parse(raw, &header, &chunks)?);
        }
        Ok(Self {
            header,
            chunks,
            steps,
            body,
        })
    }

    /// The steps run when the chip's cached parameters are not this program's.
    #[must_use]
    pub fn cache_steps(&self) -> &[Step] {
        &self.steps[..self.header.cache_steps as usize]
    }

    /// The steps of every run.
    #[must_use]
    pub fn run_steps(&self) -> &[Step] {
        &self.steps[self.header.cache_steps as usize..]
    }

    /// A chunk's bytes, relocations written.
    #[must_use]
    pub fn chunk(&self, chunk: u16) -> &[u8] {
        let c = self.chunks[usize::from(chunk)];
        &self.body[c.at as usize..(c.at + c.bytes) as usize]
    }
}
