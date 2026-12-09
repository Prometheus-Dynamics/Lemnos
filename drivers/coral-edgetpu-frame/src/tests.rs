//! Framing over packages built here, field by field, in the schema's layout.

extern crate std;

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

use crate::layout::{BODY, HEADER_BYTES, MAGIC, SCRATCH, op, tag};
use crate::{Direction, Error, custom_options, frame};

// ---------------------------------------------------------------------------------------------
// A FlatBuffers writer, children after parents

enum V {
    T(Vec<(usize, F)>),
    B(Vec<u8>),
    Tv(Vec<V>),
}

enum F {
    U8(u8),
    I16(i16),
    I32(i32),
    U32(u32),
    U64(u64),
    O(V),
}

fn s(text: &str) -> V {
    V::B(text.as_bytes().to_vec())
}

fn build(root: V, identifier: Option<&[u8; 4]>) -> Vec<u8> {
    let mut buf = vec![0u8; 8];
    if let Some(id) = identifier {
        buf[4..8].copy_from_slice(id);
    }
    let mut pending = VecDeque::from([(0usize, root)]);
    while let Some((slot, v)) = pending.pop_front() {
        let pos = match v {
            V::T(fields) => {
                let entries = fields.iter().map(|f| f.0 + 1).max().unwrap_or(0);
                let vtable = buf.len();
                buf.extend_from_slice(&(4 + 2 * entries as u16).to_le_bytes());
                buf.extend_from_slice(&(4 + 8 * fields.len() as u16).to_le_bytes());
                for index in 0..entries {
                    let at = fields
                        .iter()
                        .position(|f| f.0 == index)
                        .map_or(0, |k| 4 + 8 * k as u16);
                    buf.extend_from_slice(&at.to_le_bytes());
                }
                let table = buf.len();
                buf.extend_from_slice(&((table - vtable) as i32).to_le_bytes());
                for (_, f) in fields {
                    let at = buf.len();
                    buf.extend_from_slice(&[0; 8]);
                    let bytes = match f {
                        F::U8(v) => vec![v],
                        F::I16(v) => v.to_le_bytes().to_vec(),
                        F::I32(v) => v.to_le_bytes().to_vec(),
                        F::U32(v) => v.to_le_bytes().to_vec(),
                        F::U64(v) => v.to_le_bytes().to_vec(),
                        F::O(child) => {
                            pending.push_back((at, child));
                            continue;
                        }
                    };
                    buf[at..at + bytes.len()].copy_from_slice(&bytes);
                }
                table
            }
            V::B(bytes) => {
                let at = buf.len();
                buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                buf.extend_from_slice(&bytes);
                buf.push(0);
                at
            }
            V::Tv(children) => {
                let at = buf.len();
                buf.extend_from_slice(&(children.len() as u32).to_le_bytes());
                for child in children {
                    pending.push_back((buf.len(), child));
                    buf.extend_from_slice(&[0; 4]);
                }
                at
            }
        };
        let back = (pos - slot) as u32;
        buf[slot..slot + 4].copy_from_slice(&back.to_le_bytes());
    }
    buf
}

/// The custom op's options: a FlexBuffers map with the package at key "4".
fn options(package: &[u8]) -> Vec<u8> {
    let pad = |b: &mut Vec<u8>| {
        while !b.len().is_multiple_of(4) {
            b.push(0);
        }
    };
    let u32le = |b: &mut Vec<u8>, v: usize| b.extend_from_slice(&(v as u32).to_le_bytes());
    let mut b = b"4\0".to_vec();
    pad(&mut b);
    u32le(&mut b, package.len());
    let blob = b.len();
    b.extend_from_slice(package);
    pad(&mut b);
    u32le(&mut b, 1);
    let keys = b.len();
    u32le(&mut b, keys);
    let keys_slot = b.len();
    u32le(&mut b, keys_slot - keys);
    u32le(&mut b, 4);
    u32le(&mut b, 1);
    let values = b.len();
    u32le(&mut b, values - blob);
    b.push(25 << 2 | 2);
    pad(&mut b);
    let root = b.len();
    u32le(&mut b, root - values);
    b.push(9 << 2 | 2);
    b.push(4);
    b
}

// ---------------------------------------------------------------------------------------------
// Executables

fn meta(desc: i16, name: &str, position: i16) -> V {
    V::T(vec![
        (0, F::I16(desc)),
        (1, F::I32(0)),
        (2, F::O(s(name))),
        (3, F::I16(position)),
    ])
}

fn layer(name: &str, bytes: i32) -> V {
    V::T(vec![
        (0, F::O(s(name))),
        (1, F::I32(bytes)),
        (2, F::I32(1)),
        (3, F::I32(1)),
        (4, F::I32(bytes)),
        (
            5,
            F::O(V::T(vec![(0, F::I32(128)), (1, F::U32(0.5f32.to_bits()))])),
        ),
    ])
}

fn hint(kind: u8, body: V, infeed: bool) -> V {
    V::T(vec![
        (0, F::U8(kind)),
        (1, F::O(body)),
        (2, F::I16(if infeed { 0 } else { 1 })),
    ])
}

fn dma(desc: i16, name: &str, offset: i32, size: i32, infeed: bool) -> V {
    hint(
        1,
        V::T(vec![
            (0, F::O(meta(desc, name, 0))),
            (1, F::I32(offset)),
            (2, F::I32(size)),
        ]),
        infeed,
    )
}

fn instructions(index: i32) -> V {
    hint(2, V::T(vec![(0, F::I32(index))]), true)
}

fn interrupt(n: i16) -> V {
    hint(3, V::T(vec![(0, F::I16(n))]), false)
}

struct Exe {
    kind: i16,
    token: u64,
    params: Vec<u8>,
    bitstream: Vec<u8>,
    /// (description, layer name, position, bit)
    fields: Vec<(i16, &'static str, i16, i32)>,
    hints: Vec<V>,
    scratch: i32,
    deterministic: bool,
}

fn exe_bytes(e: Exe) -> Vec<u8> {
    let fields = e
        .fields
        .iter()
        .map(|&(d, name, pos, bit)| V::T(vec![(0, F::O(meta(d, name, pos))), (1, F::I32(bit))]))
        .collect();
    let bitstream = V::T(vec![(0, F::O(V::B(e.bitstream))), (1, F::O(V::Tv(fields)))]);
    build(
        V::T(vec![
            (3, F::I32(1)),
            (4, F::I32(e.scratch)),
            (5, F::O(V::Tv(vec![bitstream]))),
            (6, F::O(V::B(e.params))),
            (
                7,
                F::O(V::T(vec![
                    (0, F::O(V::Tv(e.hints))),
                    (1, F::U8(u8::from(e.deterministic))),
                ])),
            ),
            (8, F::O(V::Tv(vec![layer("in", 12)]))),
            (9, F::O(V::Tv(vec![layer("out", 4)]))),
            (13, F::I16(e.kind)),
            (14, F::U64(e.token)),
        ]),
        None,
    )
}

/// The parameter-caching executable: 6 bytes of parameters sent once.
fn caching(token: u64) -> Exe {
    Exe {
        kind: 1,
        token,
        params: vec![9; 6],
        bitstream: vec![0; 16],
        fields: vec![(2, "", 0, 0), (2, "", 1, 32)],
        hints: vec![instructions(0), dma(2, "", 0, 6, true), interrupt(0)],
        scratch: 0,
        deterministic: true,
    }
}

/// The execution-only executable: instructions linked to the input and output, the input sent,
/// the output received.
fn running(token: u64) -> Exe {
    Exe {
        kind: 2,
        token,
        params: Vec::new(),
        bitstream: vec![0; 24],
        fields: vec![
            (1, "in", 0, 0),
            (1, "in", 1, 32),
            (0, "out", 0, 64),
            (3, "", 0, 96),
        ],
        hints: vec![
            instructions(0),
            dma(1, "in", 0, 12, true),
            dma(0, "out", 0, 4, false),
            // A fence holds nothing back here: it is no step.
            hint(4, V::T(Vec::new()), true),
            interrupt(0),
        ],
        scratch: 0,
        deterministic: true,
    }
}

fn package(exes: Vec<Exe>) -> Vec<u8> {
    let exes: Vec<V> = exes.into_iter().map(|e| V::B(exe_bytes(e))).collect();
    let multi = build(V::T(vec![(0, F::O(V::Tv(exes)))]), None);
    build(V::T(vec![(1, F::O(V::B(multi)))]), Some(b"DWN1"))
}

// ---------------------------------------------------------------------------------------------
// Reading a program back

struct Read {
    head: [u32; 8],
    token: u64,
    relocations: Vec<[u8; 16]>,
    steps: Vec<[u8; 16]>,
    body: Vec<u8>,
}

fn read(program: &[u8]) -> Read {
    assert_eq!(program[..4], MAGIC);
    let u16_at = |at: usize| u32::from(u16::from_le_bytes([program[at], program[at + 1]]));
    let u32_at = |at: usize| u32::from_le_bytes(program[at..at + 4].try_into().unwrap());
    let head = [
        u16_at(8),
        u16_at(10),
        u32_at(12),
        u32_at(16),
        u32_at(20),
        u32_at(24),
        u32_at(28),
        0,
    ];
    let token = u64::from_le_bytes(program[32..40].try_into().unwrap());
    let mut at = HEADER_BYTES + head[1] as usize * 8;
    let mut take = |n: u32| -> Vec<[u8; 16]> {
        let out = (0..n as usize)
            .map(|i| program[at + 16 * i..at + 16 * i + 16].try_into().unwrap())
            .collect();
        at += 16 * n as usize;
        out
    };
    let relocations = take(head[2]);
    let steps = take(head[3] + head[4]);
    let body = program[at..].to_vec();
    assert_eq!(
        body.len(),
        head[5] as usize,
        "exactly header, tables and body"
    );
    Read {
        head,
        token,
        relocations,
        steps,
        body,
    }
}

fn step_of(s: &[u8; 16]) -> (u8, u8, u16, u32, u32) {
    (
        s[0],
        s[1],
        u16::from_le_bytes([s[2], s[3]]),
        u32::from_le_bytes(s[4..8].try_into().unwrap()),
        u32::from_le_bytes(s[8..12].try_into().unwrap()),
    )
}

// ---------------------------------------------------------------------------------------------
// The tests

#[test]
fn a_caching_and_a_running_executable_frame_as_one_program() {
    let framed = frame(&options(&package(vec![caching(0x55), running(0x55)]))).unwrap();
    let r = read(&framed.program);
    // slots, chunks, relocations, cache steps, steps, body, scratch
    assert_eq!(r.head[..7], [2, 2, 5, 3, 4, 6 + 16 + 24, 0]);
    assert_eq!(r.token, 0x55);
    assert_eq!(framed.slots.len(), 2);
    assert_eq!(framed.slots[0].direction, Direction::Input);
    assert_eq!(framed.slots[0].bytes, 12);
    assert_eq!(framed.slots[0].zero_point, 128);
    assert_eq!(framed.slots[0].scale, 0.5);
    assert_eq!(framed.outputs().map(|(n, _)| n).collect::<Vec<_>>(), [1]);
    assert_eq!(
        r.steps.iter().map(step_of).collect::<Vec<_>>(),
        [
            (op::SEND, tag::INSTRUCTIONS, 0, 0, 16),
            (op::SEND, tag::PARAMETERS, BODY, 0, 6),
            (op::WAIT, 0, 0, 0, 0),
            (op::SEND, tag::INSTRUCTIONS, 1, 0, 24),
            (op::SEND, tag::INPUT, 0, 0, 12),
            (op::RECEIVE, tag::OUTPUT, 1, 0, 4),
            (op::WAIT, 0, 0, 0, 0),
        ]
    );
    // The parameters first in the body; the running chunk's addresses at its slots, and its
    // scratch address dropped: the executable has no scratch.
    assert_eq!(r.body[..6], [9; 6]);
    let reloc = |r: &[u8; 16]| {
        (
            u16::from_le_bytes([r[0], r[1]]),
            u16::from_le_bytes([r[2], r[3]]),
            u32::from_le_bytes(r[4..8].try_into().unwrap()),
            r[12],
        )
    };
    assert_eq!(
        r.relocations.iter().map(reloc).collect::<Vec<_>>(),
        [
            (0, BODY, 0, 0),
            (0, BODY, 32, 1),
            (1, 0, 0, 0),
            (1, 0, 32, 1),
            (1, 1, 64, 0)
        ]
    );
}

#[test]
fn one_executable_runs_alone_with_nothing_cached() {
    let mut alone = running(0);
    alone.kind = 0;
    let r = read(&frame(&options(&package(vec![alone]))).unwrap().program);
    assert_eq!((r.head[3], r.head[4], r.token), (0, 4, 0));
}

#[test]
fn of_three_executables_the_stand_alone_one_runs() {
    let mut alone = running(0);
    alone.kind = 0;
    alone.hints.insert(1, dma(1, "in", 0, 12, true));
    let r = read(
        &frame(&options(&package(vec![caching(1), alone, running(1)])))
            .unwrap()
            .program,
    );
    assert_eq!((r.head[3], r.head[4], r.token), (0, 5, 0));
}

#[test]
fn scratch_is_linked_when_the_executable_has_it() {
    let mut run = running(0x55);
    run.scratch = 64;
    run.hints.insert(3, dma(3, "", 0, 64, false));
    let r = read(
        &frame(&options(&package(vec![caching(0x55), run])))
            .unwrap()
            .program,
    );
    assert_eq!(r.head[6], 64);
    assert!(
        r.relocations
            .iter()
            .any(|x| u16::from_le_bytes([x[2], x[3]]) == SCRATCH)
    );
    assert!(
        r.steps
            .iter()
            .map(step_of)
            .any(|s| s == (op::RECEIVE, tag::OUTPUT, SCRATCH, 0, 64))
    );
}

#[test]
fn what_the_framing_cannot_carry_is_an_error() {
    let f = |exes| frame(&options(&package(exes)));
    assert_eq!(
        f(vec![caching(1), running(2)]).err(),
        Some(Error::Unsupported("caching and running tokens differ"))
    );
    let mut run = running(1);
    run.deterministic = false;
    assert_eq!(
        f(vec![caching(1), run]).err(),
        Some(Error::Unsupported("DMA hints not fully deterministic"))
    );
    let mut run = running(1);
    run.hints.push(dma(1, "nowhere", 0, 4, true));
    assert_eq!(
        f(vec![caching(1), run]).err(),
        Some(Error::Executable("a DMA hint names no layer"))
    );
    let mut run = running(1);
    run.bitstream[12] = 1;
    assert_eq!(
        f(vec![caching(1), run]).err(),
        Some(Error::Executable("a scratch address without scratch"))
    );
    let mut run = running(1);
    run.hints.push(interrupt(4));
    assert_eq!(
        f(vec![caching(1), run]).err(),
        Some(Error::Executable("an interrupt hint"))
    );
    assert_eq!(
        f(vec![running(1), running(1)]).err(),
        Some(Error::Unsupported(
            "two executables not caching and execution-only"
        ))
    );
    assert_eq!(f(Vec::new()).err(), Some(Error::Package));
    assert_eq!(frame(b"not options").err(), Some(Error::Options));
}

#[test]
fn the_options_are_found_in_a_whole_model() {
    let opts = options(&package(vec![caching(3), running(3)]));
    let op = |code: u32, options: &[u8]| {
        V::T(vec![(0, F::U32(code)), (5, F::O(V::B(options.to_vec())))])
    };
    let model = build(
        V::T(vec![
            (
                1,
                F::O(V::Tv(vec![
                    V::T(vec![(1, F::O(s("other-op")))]),
                    V::T(vec![(1, F::O(s("edgetpu-custom-op")))]),
                ])),
            ),
            (
                2,
                F::O(V::Tv(vec![V::T(vec![(
                    3,
                    F::O(V::Tv(vec![op(0, b"other"), op(1, &opts)])),
                )])])),
            ),
        ]),
        Some(b"TFL3"),
    );
    assert_eq!(custom_options(&model), Ok(&opts[..]));
    assert_eq!(custom_options(&opts).err(), Some(Error::NotAModel));
}

#[test]
fn a_damaged_blob_is_an_error_never_a_panic() {
    let good = options(&package(vec![caching(7), running(7)]));
    assert!(frame(&good).is_ok());
    let mut errors = 0;
    for len in 0..good.len() {
        errors += usize::from(frame(&good[..len]).is_err());
    }
    assert_eq!(errors, good.len(), "every shorter blob is refused");
    let mut blob = good.clone();
    for at in 0..blob.len() {
        for flip in [0xff, 0x80, 0x01] {
            blob[at] ^= flip;
            let _ = frame(&blob);
            blob[at] ^= flip;
        }
    }
}
