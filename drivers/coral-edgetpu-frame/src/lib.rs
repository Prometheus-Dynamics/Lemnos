//! The program format `coral-edgetpu` loads ([`layout`]), and an Edge TPU model framed in it.
//!
//! [`frame`] takes the options of a model's `edgetpu-custom-op` (the bytes TensorFlow Lite hands
//! the op) and returns the program for `npu/1`'s `load` and its slot table: the slots to attach,
//! inputs first, then outputs. [`custom_options`] finds those bytes in a whole `.tflite`.
//!
//! What is read, and where its meaning comes from: the options are a FlexBuffers map whose key
//! "4" is a serialized `Package` (file identifier "DWN1") holding a `MultiExecutable` of
//! `Executable`s, all in libedgetpu's `executable/executable.fbs` and `tflite/custom_op_data.cc`
//! (google-coral/libedgetpu, Apache-2.0, commit `e35aed18`). The field numbers are written beside
//! each read. An executable's DMA hints are the order of the transfers; its instruction
//! bitstreams' field offsets are where addresses go.
//!
//! Which executables run, as libedgetpu's `driver/package_registry.cc` picks them: one is run
//! whatever its type; two must be a parameter-caching one and an execution-only one with the same
//! token, the first becoming the program's cache steps and token, the second its run steps; three
//! (stand-alone, caching, execution-only) run the stand-alone one alone.
//!
//! `no_std` with `alloc`, and no dependencies. Every read is bounds-checked: a malformed blob is
//! an [`Error`], never a panic.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod flat;
pub mod layout;

#[cfg(test)]
mod tests;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use flat::Table;
use layout::{
    BODY, CHUNK_BYTES, HEADER_BYTES, MAGIC, MAX_BODY_BYTES, MAX_CHUNKS, MAX_RELOCATIONS,
    MAX_SCRATCH_BYTES, MAX_SLOTS, MAX_STEPS, RELOCATION_BYTES, SCRATCH, STEP_BYTES, VERSION, op,
    tag,
};

/// Why a model could not be framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a TensorFlow Lite model (no "TFL3" identifier, or its root unreadable).
    NotAModel,
    /// The model has no `edgetpu-custom-op`, or the op has no options.
    NoEdgeTpuOp,
    /// The custom op's options are not the FlexBuffers map they should be.
    Options,
    /// The package or its multi-executable is unreadable, or holds no executable.
    Package,
    /// An executable is malformed: the detail says where.
    Executable(&'static str),
    /// Well formed, but something this framing does not carry: the detail says what.
    Unsupported(&'static str),
    /// The program would pass one of [`layout`]'s limits: the detail says which.
    TooLarge(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAModel => f.write_str("not a TensorFlow Lite model"),
            Self::NoEdgeTpuOp => f.write_str("no edgetpu-custom-op with options in the model"),
            Self::Options => f.write_str("the custom op's options are unreadable"),
            Self::Package => f.write_str("the package holds no readable executable"),
            Self::Executable(what) => write!(f, "malformed executable: {what}"),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::TooLarge(what) => write!(f, "past the program limits: {what}"),
        }
    }
}

impl core::error::Error for Error {}

/// Whether a slot is read by the chip or written by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

/// One slot of a framed program: what to attach there.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub direction: Direction,
    /// The layer's name in the model.
    pub name: String,
    /// Bytes the slot's buffer must hold at least.
    pub bytes: u32,
    /// The layer's y, x and z (height, width, channels for an image).
    pub dims: [i32; 3],
    /// Quantization: `real = (q - zero_point) * scale`.
    pub zero_point: i32,
    pub scale: f32,
}

/// A framed program and its slots, numbered from 0 in this order.
#[derive(Clone, Debug)]
pub struct Framed {
    /// The bytes `npu/1`'s `load` takes.
    pub program: Vec<u8>,
    /// Inputs first, then outputs.
    pub slots: Vec<Slot>,
}

impl Framed {
    /// The input slots, with their numbers.
    pub fn inputs(&self) -> impl Iterator<Item = (u16, &Slot)> {
        self.numbered(Direction::Input)
    }

    /// The output slots, with their numbers.
    pub fn outputs(&self) -> impl Iterator<Item = (u16, &Slot)> {
        self.numbered(Direction::Output)
    }

    fn numbered(&self, direction: Direction) -> impl Iterator<Item = (u16, &Slot)> {
        self.slots
            .iter()
            .enumerate()
            .filter(move |(_, s)| s.direction == direction)
            .map(|(i, s)| (i as u16, s))
    }
}

/// `Description` in the schema.
mod desc {
    pub(crate) const OUTPUT: i16 = 0;
    pub(crate) const INPUT: i16 = 1;
    pub(crate) const PARAMETER: i16 = 2;
    pub(crate) const SCRATCH: i16 = 3;
}

/// `ExecutableType` in the schema.
mod kind {
    pub(crate) const STAND_ALONE: i16 = 0;
    pub(crate) const PARAMETER_CACHING: i16 = 1;
    pub(crate) const EXECUTION_ONLY: i16 = 2;
}

/// The `AnyHint` union's type numbers (declaration order, from 1).
mod hint {
    pub(crate) const DMA_DESCRIPTOR: u8 = 1;
    pub(crate) const INSTRUCTION: u8 = 2;
    pub(crate) const INTERRUPT: u8 = 3;
    pub(crate) const FENCE: u8 = 4;
}

/// `Direction` in the schema: infeed is toward the chip.
const INFEED: i16 = 0;

/// The options of the first `edgetpu-custom-op` in a whole `.tflite`.
pub fn custom_options(model: &[u8]) -> Result<&[u8], Error> {
    // Model: operator_codes(1), subgraphs(2). OperatorCode: custom_code(1). SubGraph:
    // operators(3). Operator: opcode_index(0), custom_options(5).
    let root = flat::root(model, Some(b"TFL3")).ok_or(Error::NotAModel)?;
    let codes = root.tables(1).ok_or(Error::NotAModel)?;
    for graph in root.tables(2).ok_or(Error::NotAModel)? {
        for op in graph.tables(3).ok_or(Error::NotAModel)? {
            let is_tpu = usize::try_from(op.u32(0, 0))
                .ok()
                .and_then(|i| codes.get(i))
                .and_then(|c| c.string(1))
                .is_some_and(|name| name == "edgetpu-custom-op");
            if is_tpu {
                return op.bytes(5).ok_or(Error::NoEdgeTpuOp);
            }
        }
    }
    Err(Error::NoEdgeTpuOp)
}

/// Frames the executables an Edge TPU custom op's options carry.
pub fn frame(custom_options: &[u8]) -> Result<Framed, Error> {
    let packages = flat::custom_op_packages(custom_options).ok_or(Error::Options)?;
    // Only the first package runs (libedgetpu's direct path refuses more than one).
    let package = *packages.first().ok_or(Error::Options)?;
    // Package: serialized_multi_executable(1). MultiExecutable: serialized_executables(0).
    let package = flat::root(package, Some(b"DWN1")).ok_or(Error::Package)?;
    let multi = package.bytes(1).ok_or(Error::Package)?;
    let multi = flat::root(multi, None).ok_or(Error::Package)?;
    let exes: Vec<(Table<'_>, i16)> = multi
        .byte_strings(0)
        .ok_or(Error::Package)?
        .into_iter()
        .map(|bytes| {
            // Executable: type(13).
            let table = flat::root(bytes, None).ok_or(Error::Package)?;
            Ok((table, table.i16(13, kind::STAND_ALONE)))
        })
        .collect::<Result<_, Error>>()?;
    let find = |k: i16| exes.iter().find(|e| e.1 == k).map(|e| e.0);
    let (run, cache) = match exes.len() {
        0 => return Err(Error::Package),
        1 => (exes[0].0, None),
        2 => match (find(kind::EXECUTION_ONLY), find(kind::PARAMETER_CACHING)) {
            (Some(run), Some(cache)) => (run, Some(cache)),
            _ => {
                return Err(Error::Unsupported(
                    "two executables not caching and execution-only",
                ));
            }
        },
        3 => (
            find(kind::STAND_ALONE)
                .ok_or(Error::Unsupported("three executables, none stand-alone"))?,
            None,
        ),
        _ => return Err(Error::Unsupported("more than three executables")),
    };
    // Executable: batch_size(3).
    if run.i32(3, 1) > 1 {
        return Err(Error::Unsupported("batch size above 1"));
    }

    let slots = slots(&run)?;
    if slots.len() > usize::from(MAX_SLOTS) {
        return Err(Error::TooLarge("slots"));
    }

    let mut b = Builder::default();
    let (cache_steps, token) = match cache {
        Some(c) => {
            // Executable: parameter_caching_token(14).
            let token = c.u64(14, 0);
            if token == 0 || token != run.u64(14, 0) {
                return Err(Error::Unsupported("caching and running tokens differ"));
            }
            (b.add(&c, &slots)?, token)
        }
        None => (0, 0),
    };
    let steps = b.add(&run, &slots)?;
    // Executable: scratch_size_bytes(4); one scratch buffer serves both.
    let scratch = core::iter::once(run)
        .chain(cache)
        .map(|e| e.i32(4, 0).max(0) as u32)
        .max()
        .unwrap_or(0);
    b.finish(slots, cache_steps, steps, scratch, token)
}

/// The run executable's layers as slots: inputs(8), then outputs(9).
fn slots(exe: &Table<'_>) -> Result<Vec<Slot>, Error> {
    let mut out = Vec::new();
    for (field, direction) in [(8, Direction::Input), (9, Direction::Output)] {
        // Layer: name(0), size_bytes(1), y_dim(2), x_dim(3), z_dim(4), numerics(5).
        // Numerics: zero_point(0), dequantization_factor(1).
        for l in exe.tables(field).ok_or(Error::Executable("layers"))? {
            let numerics = l.table(5);
            out.push(Slot {
                direction,
                name: l.string(0).unwrap_or("").to_string(),
                bytes: u32::try_from(l.i32(1, 0)).map_err(|_| Error::Executable("layer size"))?,
                dims: [l.i32(2, 0), l.i32(3, 0), l.i32(4, 0)],
                zero_point: numerics.map_or(0, |n| n.i32(0, 0)),
                scale: numerics.map_or(1.0, |n| f32::from_bits(n.u32(1, 0))),
            });
        }
    }
    Ok(out)
}

/// The slot a layer named `name` with description `d` is at.
fn slot_of(slots: &[Slot], d: i16, name: &str) -> Option<u16> {
    let direction = match d {
        desc::INPUT => Direction::Input,
        desc::OUTPUT => Direction::Output,
        _ => return None,
    };
    slots
        .iter()
        .position(|s| s.direction == direction && s.name == name)
        .and_then(|i| u16::try_from(i).ok())
}

/// Whether the 32 bits from `bit` of `bytes` are all zero.
fn bits_zero(bytes: &[u8], bit: usize) -> bool {
    (bit..bit.saturating_add(32)).all(|b| bytes.get(b / 8).is_some_and(|&v| v >> (b % 8) & 1 == 0))
}

fn u32_of(v: usize, what: &'static str) -> Result<u32, Error> {
    u32::try_from(v).map_err(|_| Error::TooLarge(what))
}

fn entry16(fields: &[(&[u8], usize)]) -> [u8; 16] {
    let mut e = [0u8; 16];
    for (bytes, at) in fields {
        if let Some(to) = e.get_mut(*at..*at + bytes.len()) {
            to.copy_from_slice(bytes);
        }
    }
    e
}

/// The parts of the program, built up.
#[derive(Default)]
struct Builder {
    chunks: Vec<(u32, u32)>,
    relocations: Vec<[u8; RELOCATION_BYTES]>,
    steps: Vec<[u8; STEP_BYTES]>,
    body: Vec<u8>,
}

impl Builder {
    /// Adds one executable's parameters, chunks, relocations and steps. Returns how many steps.
    fn add(&mut self, exe: &Table<'_>, slots: &[Slot]) -> Result<u32, Error> {
        let bad = Error::Executable;
        // Executable: parameters(6). They go in the body.
        let params = exe.bytes(6).unwrap_or(&[]);
        let params_at = u32_of(self.body.len(), "body")?;
        self.body.extend_from_slice(params);
        let first_chunk = self.chunks.len();
        // Executable: scratch_size_bytes(4).
        let has_scratch = exe.i32(4, 0) > 0;

        // Executable: instruction_bitstreams(5). InstructionBitstream: bitstream(0),
        // field_offsets(1). FieldOffset: meta(0), offset_bit(1). Meta: desc(0), batch(1),
        // name(2), position(3).
        for bitstream in exe.tables(5).ok_or(bad("instruction bitstreams"))? {
            let bytes = bitstream
                .bytes(0)
                .filter(|b| !b.is_empty())
                .ok_or(bad("an empty instruction bitstream"))?;
            let chunk = u16::try_from(self.chunks.len())
                .ok()
                .filter(|&c| c < MAX_CHUNKS)
                .ok_or(Error::TooLarge("chunks"))?;
            let at = u32_of(self.body.len(), "body")?;
            self.body.extend_from_slice(bytes);
            self.chunks.push((at, u32_of(bytes.len(), "chunk")?));
            for field in bitstream.tables(1).ok_or(bad("field offsets"))? {
                let meta = field.table(0).ok_or(bad("a field offset without meta"))?;
                if meta.i32(1, 0) != 0 {
                    return Err(Error::Unsupported("batch above 0"));
                }
                let bit = u32::try_from(field.i32(1, -1)).map_err(|_| bad("a field offset bit"))?;
                let d = meta.i16(0, 0);
                let (target, addend) = match d {
                    desc::PARAMETER => (BODY, params_at),
                    // An executable without scratch is linked with address 0 there
                    // (package_registry.cc allocates none): the bits stay as the bitstream has
                    // them, which must be zero.
                    desc::SCRATCH if !has_scratch => {
                        if !bits_zero(bytes, bit as usize) {
                            return Err(bad("a scratch address without scratch"));
                        }
                        continue;
                    }
                    desc::SCRATCH => (SCRATCH, 0),
                    desc::INPUT | desc::OUTPUT => (
                        slot_of(slots, d, meta.string(2).unwrap_or(""))
                            .ok_or(bad("a field offset names no layer"))?,
                        0,
                    ),
                    _ => return Err(bad("a field offset's description")),
                };
                let high = u8::from(meta.i16(3, 0) == 1);
                self.relocations.push(entry16(&[
                    (&chunk.to_le_bytes(), 0),
                    (&target.to_le_bytes(), 2),
                    (&bit.to_le_bytes(), 4),
                    (&addend.to_le_bytes(), 8),
                    (&[high], 12),
                ]));
            }
        }

        // Executable: dma_hints(7). DmaHints: hints(0), fully_deterministic(1). DmaHint:
        // any_hint_type(0), any_hint(1), direction(2).
        let hints = exe.table(7).ok_or(bad("no DMA hints"))?;
        if !hints.bool(1) {
            return Err(Error::Unsupported("DMA hints not fully deterministic"));
        }
        let mut added = 0u32;
        for h in hints.tables(0).ok_or(bad("DMA hints"))? {
            let body = h.table(1);
            let step = match h.u8(0, 0) {
                hint::INSTRUCTION => {
                    // InstructionHint: instruction_chunk_index(0).
                    let index = body.map_or(0, |b| b.i32(0, 0));
                    let chunk = usize::try_from(index)
                        .ok()
                        .and_then(|i| i.checked_add(first_chunk))
                        .filter(|&c| c < self.chunks.len())
                        .ok_or(bad("an instruction hint names no chunk"))?;
                    let (_, bytes) = self.chunks[chunk];
                    let chunk = chunk as u16;
                    entry16(&[
                        (&[op::SEND, tag::INSTRUCTIONS], 0),
                        (&chunk.to_le_bytes(), 2),
                        (&bytes.to_le_bytes(), 8),
                    ])
                }
                hint::DMA_DESCRIPTOR => {
                    // DmaDescriptorHint: meta(0), offset_in_bytes(1), size_in_bytes(2).
                    let b = body.ok_or(bad("an empty DMA hint"))?;
                    let meta = b.table(0).ok_or(bad("a DMA hint without meta"))?;
                    let offset = u32::try_from(b.i32(1, 0)).map_err(|_| bad("a DMA offset"))?;
                    let size = u32::try_from(b.i32(2, 0))
                        .ok()
                        .filter(|&s| s > 0)
                        .ok_or(bad("a DMA size"))?;
                    let d = meta.i16(0, 0);
                    let infeed = h.i16(2, 0) == INFEED;
                    let name = meta.string(2).unwrap_or("");
                    let named = |d| slot_of(slots, d, name).ok_or(bad("a DMA hint names no layer"));
                    let (op_tag, target, offset) = match (d, infeed) {
                        (desc::INPUT, true) => ([op::SEND, tag::INPUT], named(d)?, offset),
                        // Parameters go out whatever the hint's direction
                        // (dma_info_extractor.cc).
                        (desc::PARAMETER, _) => (
                            [op::SEND, tag::PARAMETERS],
                            BODY,
                            params_at
                                .checked_add(offset)
                                .ok_or(Error::TooLarge("body"))?,
                        ),
                        (desc::OUTPUT, false) => ([op::RECEIVE, tag::OUTPUT], named(d)?, offset),
                        (desc::SCRATCH, true) => ([op::SEND, tag::INPUT], SCRATCH, offset),
                        (desc::SCRATCH, false) => ([op::RECEIVE, tag::OUTPUT], SCRATCH, offset),
                        _ => return Err(bad("a DMA hint's description and direction")),
                    };
                    entry16(&[
                        (&op_tag, 0),
                        (&target.to_le_bytes(), 2),
                        (&offset.to_le_bytes(), 4),
                        (&size.to_le_bytes(), 8),
                    ])
                }
                hint::INTERRUPT => {
                    // InterruptHint: type(0), the scalar core's interrupt 0 to 3.
                    let n = body.map_or(0, |b| b.i16(0, 0));
                    let n = u8::try_from(n)
                        .ok()
                        .filter(|&n| n <= 3)
                        .ok_or(bad("an interrupt hint"))?;
                    entry16(&[(&[op::WAIT, n], 0)])
                }
                // Transfers go one after another here, so a fence holds nothing back.
                hint::FENCE => continue,
                _ => return Err(bad("a hint type")),
            };
            self.steps.push(step);
            added += 1;
        }
        Ok(added)
    }

    fn finish(
        self,
        slots: Vec<Slot>,
        cache_steps: u32,
        steps: u32,
        scratch: u32,
        token: u64,
    ) -> Result<Framed, Error> {
        let body = u32_of(self.body.len(), "body")?;
        if body > MAX_BODY_BYTES {
            return Err(Error::TooLarge("body"));
        }
        if scratch > MAX_SCRATCH_BYTES {
            return Err(Error::TooLarge("scratch"));
        }
        let relocations = u32_of(self.relocations.len(), "relocations")?;
        if relocations > MAX_RELOCATIONS {
            return Err(Error::TooLarge("relocations"));
        }
        if u64::from(cache_steps) + u64::from(steps) > u64::from(MAX_STEPS) {
            return Err(Error::TooLarge("steps"));
        }
        if steps == 0 || self.chunks.is_empty() {
            return Err(Error::Executable("no steps or no instructions"));
        }
        let mut program = Vec::with_capacity(
            HEADER_BYTES
                + self.chunks.len() * CHUNK_BYTES
                + self.relocations.len() * RELOCATION_BYTES
                + self.steps.len() * STEP_BYTES
                + self.body.len(),
        );
        let mut head = [0u8; HEADER_BYTES];
        head[..4].copy_from_slice(&MAGIC);
        head[4..6].copy_from_slice(&VERSION.to_le_bytes());
        head[8..10].copy_from_slice(&(slots.len() as u16).to_le_bytes());
        head[10..12].copy_from_slice(&(self.chunks.len() as u16).to_le_bytes());
        head[12..16].copy_from_slice(&relocations.to_le_bytes());
        head[16..20].copy_from_slice(&cache_steps.to_le_bytes());
        head[20..24].copy_from_slice(&steps.to_le_bytes());
        head[24..28].copy_from_slice(&body.to_le_bytes());
        head[28..32].copy_from_slice(&scratch.to_le_bytes());
        head[32..40].copy_from_slice(&token.to_le_bytes());
        program.extend_from_slice(&head);
        for (at, bytes) in &self.chunks {
            program.extend_from_slice(&at.to_le_bytes());
            program.extend_from_slice(&bytes.to_le_bytes());
        }
        for r in &self.relocations {
            program.extend_from_slice(r);
        }
        for s in &self.steps {
            program.extend_from_slice(s);
        }
        program.extend_from_slice(&self.body);
        Ok(Framed { program, slots })
    }
}
