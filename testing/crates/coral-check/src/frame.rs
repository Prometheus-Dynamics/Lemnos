//! An Edge TPU model as an `npu/1` program for `coral-edgetpu`: the executables the model's custom
//! op carries, turned into the driver's framing (`lemnos_driver_coral_edgetpu::program`).
//!
//! What is read, and where its meaning comes from: the model is a TensorFlow Lite flatbuffer; its
//! Edge TPU custom op's options name the executables (`flat::custom_op_packages`); each is a
//! `Package` holding a `MultiExecutable` holding `Executable`s, in libedgetpu's
//! `executable/executable.fbs` (google-coral/libedgetpu `e35aed18`). An executable's DMA hints
//! are the order of the transfers; its instruction bitstreams' field offsets are where addresses
//! go. The schema's field numbers are written beside each read.
//!
//! Slots: the executable's input layers first, in order, then its output layers.

use crate::flat::{self, Table};
use lemnos_driver_coral_edgetpu::program::{
    BODY, CHUNK_BYTES, HEADER_BYTES, MAGIC, RELOCATION_BYTES, SCRATCH, STEP_BYTES, VERSION, op, tag,
};

/// `Description` in the schema.
mod desc {
    pub const OUTPUT: i16 = 0;
    pub const INPUT: i16 = 1;
    pub const PARAMETER: i16 = 2;
    pub const SCRATCH: i16 = 3;
}

/// `ExecutableType` in the schema.
mod kind {
    pub const STAND_ALONE: i16 = 0;
    pub const PARAMETER_CACHING: i16 = 1;
    pub const EXECUTION_ONLY: i16 = 2;
}

/// The `AnyHint` union's type numbers (declaration order, from 1).
mod hint {
    pub const DMA_DESCRIPTOR: u8 = 1;
    pub const INSTRUCTION: u8 = 2;
    pub const INTERRUPT: u8 = 3;
    pub const FENCE: u8 = 4;
}

/// `Direction` in the schema.
const INFEED: i16 = 0;

/// A tensor the program runs on: its slot's layer.
#[derive(Debug, Clone)]
pub struct Tensor {
    pub name: String,
    pub bytes: u32,
    pub dims: [i32; 3],
    pub zero_point: i32,
    pub scale: f32,
}

/// A framed program and what its slots are.
#[derive(Debug)]
pub struct Framed {
    pub program: Vec<u8>,
    pub inputs: Vec<Tensor>,
    pub outputs: Vec<Tensor>,
}

/// One executable, as read.
struct Exe<'a> {
    table: Table<'a>,
    kind: i16,
}

fn layers(exe: &Table<'_>, field: usize) -> Vec<Tensor> {
    exe.tables(field)
        .iter()
        .map(|l| {
            let numerics = l.table(5);
            Tensor {
                name: l.string(0).unwrap_or("").to_owned(),
                bytes: l.i32(1, 0).max(0) as u32,
                dims: [l.i32(2, 0), l.i32(3, 0), l.i32(4, 0)],
                zero_point: numerics.map_or(0, |n| n.i32(0, 0)),
                scale: numerics.map_or(1.0, |n| f32::from_bits(n.u32(1, 0))),
            }
        })
        .collect()
}

/// The executables of a `.tflite` Edge TPU model's first Edge TPU custom op.
fn executables(model: &[u8]) -> Result<Vec<&[u8]>, String> {
    // Model: operator_codes(1), subgraphs(2). OperatorCode: custom_code(1). SubGraph:
    // operators(3). Operator: opcode_index(0), custom_options(5).
    let root = flat::root(model, Some(b"TFL3")).ok_or("not a TensorFlow Lite model")?;
    let codes = root.tables(1);
    let op = root
        .tables(2)
        .iter()
        .flat_map(|g| g.tables(3))
        .find(|op| {
            codes
                .get(op.u32(0, 0) as usize)
                .and_then(|c| c.string(1))
                .is_some_and(|name| name == "edgetpu-custom-op")
        })
        .ok_or("no edgetpu-custom-op in the model")?;
    let options = op.bytes(5).ok_or("the custom op has no options")?;
    let packages = flat::custom_op_packages(options).ok_or("custom op options unreadable")?;
    let package = packages[0];
    // Package: serialized_multi_executable(1). MultiExecutable: serialized_executables(0).
    let package = flat::root(package, Some(b"DWN1")).ok_or("not a DWN1 package")?;
    let multi = package
        .bytes(1)
        .ok_or("the package has no multi-executable")?;
    let multi = flat::root(multi, None).ok_or("multi-executable unreadable")?;
    let exes = multi.byte_strings(0);
    if exes.is_empty() {
        return Err("no executable in the package".into());
    }
    Ok(exes)
}

/// The parts of the framing, built up.
#[derive(Default)]
struct Builder {
    chunks: Vec<(u32, u32)>,
    relocations: Vec<[u8; RELOCATION_BYTES]>,
    steps: Vec<[u8; STEP_BYTES]>,
    body: Vec<u8>,
}

fn entry16(fields: &[(&[u8], usize)]) -> [u8; 16] {
    let mut e = [0u8; 16];
    for (bytes, at) in fields {
        e[*at..*at + bytes.len()].copy_from_slice(bytes);
    }
    e
}

impl Builder {
    /// Adds one executable's chunks, relocations and steps. `slot_of` names the slot a layer
    /// (by name) is attached at. Returns how many steps it added.
    fn add(
        &mut self,
        exe: &Table<'_>,
        slot_of: &dyn Fn(i16, &str) -> Option<u16>,
    ) -> Result<u32, String> {
        // Parameters go in the body, once per executable that has them.
        let params = exe.bytes(6).unwrap_or(&[]);
        let params_at = self.body.len() as u32;
        self.body.extend_from_slice(params);
        let first_chunk = self.chunks.len() as u16;

        // Executable: instruction_bitstreams(5). InstructionBitstream: bitstream(0),
        // field_offsets(1). FieldOffset: meta(0), offset_bit(1). Meta: desc(0), batch(1),
        // name(2), position(3).
        for (i, bitstream) in exe.tables(5).iter().enumerate() {
            let bytes = bitstream
                .bytes(0)
                .ok_or("an instruction bitstream is empty")?;
            let at = self.body.len() as u32;
            self.body.extend_from_slice(bytes);
            let chunk = first_chunk + i as u16;
            self.chunks.push((at, bytes.len() as u32));
            for field in bitstream.tables(1) {
                let meta = field.table(0).ok_or("a field offset has no meta")?;
                if meta.i32(1, 0) != 0 {
                    return Err("batch above 0 is not framed".into());
                }
                let d = meta.i16(0, 0);
                let (target, addend) = match d {
                    desc::PARAMETER => (BODY, params_at),
                    // An executable without scratch is linked with address 0 there
                    // (package_registry.cc allocates none; the mapped empty buffer is 0): the
                    // bits are left as the bitstream has them, checked zero.
                    desc::SCRATCH if exe.i32(4, 0) <= 0 => {
                        let bit = field.i32(1, -1);
                        if bit < 0 || !bits_zero(bytes, bit as usize) {
                            return Err("an executable without scratch names it".into());
                        }
                        continue;
                    }
                    desc::SCRATCH => (SCRATCH, 0),
                    desc::INPUT | desc::OUTPUT => (
                        slot_of(d, meta.string(2).unwrap_or(""))
                            .ok_or_else(|| format!("no layer named {:?}", meta.string(2)))?,
                        0,
                    ),
                    other => return Err(format!("field offset description {other}")),
                };
                let high = u8::from(meta.i16(3, 0) == 1);
                let bit = field.i32(1, -1);
                if bit < 0 {
                    return Err("a field offset has no bit".into());
                }
                self.relocations.push(entry16(&[
                    (&chunk.to_le_bytes(), 0),
                    (&target.to_le_bytes(), 2),
                    (&(bit as u32).to_le_bytes(), 4),
                    (&addend.to_le_bytes(), 8),
                    (&[high], 12),
                ]));
            }
        }

        // Executable: dma_hints(7). DmaHints: hints(0), fully_deterministic(1). DmaHint:
        // any_hint_type(0), any_hint(1), direction(2).
        let hints = exe.table(7).ok_or("no DMA hints")?;
        if !hints.bool(1) {
            return Err("the DMA hints are not fully deterministic".into());
        }
        let mut added = 0;
        for h in hints.tables(0) {
            let body = h.table(1);
            let step = match h.u8(0, 0) {
                hint::INSTRUCTION => {
                    // InstructionHint: instruction_chunk_index(0).
                    let index = body.map_or(0, |b| b.i32(0, 0));
                    let chunk = first_chunk + index as u16;
                    let (_, bytes) = *self
                        .chunks
                        .get(usize::from(chunk))
                        .ok_or("an instruction hint names no chunk")?;
                    Some(entry16(&[
                        (&[op::SEND, tag::INSTRUCTIONS], 0),
                        (&chunk.to_le_bytes(), 2),
                        (&bytes.to_le_bytes(), 8),
                    ]))
                }
                hint::DMA_DESCRIPTOR => {
                    // DmaDescriptorHint: meta(0), offset_in_bytes(1), size_in_bytes(2).
                    let b = body.ok_or("an empty DMA descriptor hint")?;
                    let meta = b.table(0).ok_or("a DMA hint has no meta")?;
                    let offset = b.i32(1, 0) as u32;
                    let size = b.i32(2, 0) as u32;
                    let d = meta.i16(0, 0);
                    let infeed = h.i16(2, 0) == INFEED;
                    let name = meta.string(2).unwrap_or("");
                    let (op_tag, target, offset) = match (d, infeed) {
                        (desc::INPUT, true) => (
                            [op::SEND, tag::INPUT],
                            slot_of(d, name).ok_or("an input hint names no layer")?,
                            offset,
                        ),
                        // Parameters go out whatever the hint's direction (dma_info_extractor.cc).
                        (desc::PARAMETER, _) => {
                            ([op::SEND, tag::PARAMETERS], BODY, params_at + offset)
                        }
                        (desc::OUTPUT, false) => (
                            [op::RECEIVE, tag::OUTPUT],
                            slot_of(d, name).ok_or("an output hint names no layer")?,
                            offset,
                        ),
                        (desc::SCRATCH, true) => ([op::SEND, tag::INPUT], SCRATCH, offset),
                        (desc::SCRATCH, false) => ([op::RECEIVE, tag::OUTPUT], SCRATCH, offset),
                        _ => return Err(format!("DMA hint {d} infeed={infeed}")),
                    };
                    Some(entry16(&[
                        (&op_tag, 0),
                        (&target.to_le_bytes(), 2),
                        (&offset.to_le_bytes(), 4),
                        (&size.to_le_bytes(), 8),
                    ]))
                }
                hint::INTERRUPT => {
                    // InterruptHint: type(0).
                    let n = body.map_or(0, |b| b.i16(0, 0));
                    Some(entry16(&[(&[op::WAIT, n as u8], 0)]))
                }
                hint::FENCE => None,
                other => return Err(format!("hint type {other}")),
            };
            if let Some(step) = step {
                self.steps.push(step);
                added += 1;
            }
        }
        Ok(added)
    }
}

/// Whether the 32 bits from `bit` of `bytes` are all zero.
fn bits_zero(bytes: &[u8], bit: usize) -> bool {
    (bit..bit + 32).all(|b| bytes.get(b / 8).is_some_and(|&v| v >> (b % 8) & 1 == 0))
}

/// Frames the Edge TPU model `model`.
pub fn frame(model: &[u8]) -> Result<Framed, String> {
    let exes: Vec<Exe<'_>> = executables(model)?
        .into_iter()
        .map(|bytes| {
            let table = flat::root(bytes, None).ok_or("an executable is unreadable")?;
            Ok(Exe {
                kind: table.i16(13, 0),
                table,
            })
        })
        .collect::<Result<_, &str>>()?;
    let run = exes
        .iter()
        .find(|e| matches!(e.kind, kind::STAND_ALONE | kind::EXECUTION_ONLY))
        .ok_or("no executable to run")?;
    let cache = exes.iter().find(|e| e.kind == kind::PARAMETER_CACHING);
    if run.table.i32(3, 1) > 1 {
        return Err("batch size above 1 is not framed".into());
    }

    let inputs = layers(&run.table, 8);
    let outputs = layers(&run.table, 9);
    let n_in = inputs.len();
    let slot_of = |d: i16, name: &str| -> Option<u16> {
        match d {
            desc::INPUT => inputs.iter().position(|l| l.name == name).map(|i| i as u16),
            desc::OUTPUT => outputs
                .iter()
                .position(|l| l.name == name)
                .map(|i| (n_in + i) as u16),
            _ => None,
        }
    };

    let mut b = Builder::default();
    let (cache_steps, token) = match cache {
        Some(c) => {
            let token = c.table.u64(14, 0);
            if token == 0 || token != run.table.u64(14, 0) {
                return Err("the caching and running executables' tokens differ".into());
            }
            (b.add(&c.table, &slot_of)?, token)
        }
        None => (0, 0),
    };
    let steps = b.add(&run.table, &slot_of)?;
    let scratch = exes
        .iter()
        .map(|e| e.table.i32(4, 0).max(0) as u32)
        .max()
        .unwrap_or(0);
    // A chunk that ends up empty of a body (an empty parameters block) is fine; an empty body is
    // not: there is always an instruction chunk.
    let slots = (inputs.len() + outputs.len()) as u16;

    let mut program = Vec::new();
    let mut head = [0u8; HEADER_BYTES];
    head[..4].copy_from_slice(&MAGIC);
    head[4..6].copy_from_slice(&VERSION.to_le_bytes());
    head[8..10].copy_from_slice(&slots.to_le_bytes());
    head[10..12].copy_from_slice(&(b.chunks.len() as u16).to_le_bytes());
    head[12..16].copy_from_slice(&(b.relocations.len() as u32).to_le_bytes());
    head[16..20].copy_from_slice(&cache_steps.to_le_bytes());
    head[20..24].copy_from_slice(&steps.to_le_bytes());
    head[24..28].copy_from_slice(&(b.body.len() as u32).to_le_bytes());
    head[28..32].copy_from_slice(&scratch.to_le_bytes());
    head[32..40].copy_from_slice(&token.to_le_bytes());
    program.extend_from_slice(&head);
    for (at, bytes) in &b.chunks {
        let mut e = [0u8; CHUNK_BYTES];
        e[..4].copy_from_slice(&at.to_le_bytes());
        e[4..].copy_from_slice(&bytes.to_le_bytes());
        program.extend_from_slice(&e);
    }
    for r in &b.relocations {
        program.extend_from_slice(r);
    }
    for s in &b.steps {
        program.extend_from_slice(s);
    }
    program.extend_from_slice(&b.body);
    Ok(Framed {
        program,
        inputs,
        outputs,
    })
}
