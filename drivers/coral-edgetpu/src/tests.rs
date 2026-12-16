//! The framing and the session, over a wire that records what it is given.

use lemnos_contract_npu::{JOB_BYTES, RESULT_BYTES, RunJob, RunResult, RunStatus};
use lemnos_core::{Decode, Encode, Reader, Status, Writer};
use lemnos_hal::mock::MockStream;
use lemnos_measure::test_alloc::allocations;

use crate::program::{
    BODY, CHUNK_BYTES, FramingError, HEADER_BYTES, MAGIC, Program, RELOCATION_BYTES, SCRATCH,
    STEP_BYTES, Target, VERSION, op, tag, write_bits,
};
use crate::session::{Failure, Session, Wire, WireError};

#[global_allocator]
static ALLOCATOR: lemnos_measure::test_alloc::Counting = lemnos_measure::test_alloc::Counting;

// ---------------------------------------------------------------------------------------------
// Framing a program

#[derive(Clone, Default)]
struct Frame {
    slots: u16,
    chunks: Vec<(u32, u32)>,
    relocations: Vec<[u8; RELOCATION_BYTES]>,
    cache: Vec<[u8; STEP_BYTES]>,
    steps: Vec<[u8; STEP_BYTES]>,
    body: Vec<u8>,
    scratch: u32,
    token: u64,
}

fn step(op: u8, tag: u8, target: u16, offset: u32, bytes: u32) -> [u8; STEP_BYTES] {
    let mut s = [0u8; STEP_BYTES];
    s[0] = op;
    s[1] = tag;
    s[2..4].copy_from_slice(&target.to_le_bytes());
    s[4..8].copy_from_slice(&offset.to_le_bytes());
    s[8..12].copy_from_slice(&bytes.to_le_bytes());
    s
}

fn relocation(chunk: u16, target: u16, bit: u32, addend: u32, high: bool) -> [u8; 16] {
    let mut r = [0u8; RELOCATION_BYTES];
    r[0..2].copy_from_slice(&chunk.to_le_bytes());
    r[2..4].copy_from_slice(&target.to_le_bytes());
    r[4..8].copy_from_slice(&bit.to_le_bytes());
    r[8..12].copy_from_slice(&addend.to_le_bytes());
    r[12] = u8::from(high);
    r
}

impl Frame {
    fn bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; HEADER_BYTES];
        out[..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&VERSION.to_le_bytes());
        out[8..10].copy_from_slice(&self.slots.to_le_bytes());
        out[10..12].copy_from_slice(&(self.chunks.len() as u16).to_le_bytes());
        out[12..16].copy_from_slice(&(self.relocations.len() as u32).to_le_bytes());
        out[16..20].copy_from_slice(&(self.cache.len() as u32).to_le_bytes());
        out[20..24].copy_from_slice(&(self.steps.len() as u32).to_le_bytes());
        out[24..28].copy_from_slice(&(self.body.len() as u32).to_le_bytes());
        out[28..32].copy_from_slice(&self.scratch.to_le_bytes());
        out[32..40].copy_from_slice(&self.token.to_le_bytes());
        for (at, bytes) in &self.chunks {
            let mut c = [0u8; CHUNK_BYTES];
            c[..4].copy_from_slice(&at.to_le_bytes());
            c[4..].copy_from_slice(&bytes.to_le_bytes());
            out.extend_from_slice(&c);
        }
        for r in &self.relocations {
            out.extend_from_slice(r);
        }
        for s in self.cache.iter().chain(&self.steps) {
            out.extend_from_slice(s);
        }
        out.extend_from_slice(&self.body);
        out
    }
}

/// The shape of an Edge TPU model: parameters and a chunk sent once while cached, then a chunk
/// linked to the input and output slots, the input sent, the output received.
fn model() -> Frame {
    // Body: 64 bytes of parameters, a 32-byte cache chunk, a 32-byte run chunk.
    let mut body: Vec<u8> = (0..64u8).collect();
    body.extend_from_slice(&[0xc0; 32]);
    body.extend_from_slice(&[0; 32]);
    Frame {
        slots: 2,
        chunks: vec![(64, 32), (96, 32)],
        relocations: vec![
            relocation(1, 0, 0, 0, false),
            relocation(1, 0, 32, 0, true),
            relocation(1, 1, 64, 16, false),
        ],
        cache: vec![
            step(op::SEND, tag::INSTRUCTIONS, 0, 0, 32),
            step(op::SEND, tag::PARAMETERS, BODY, 0, 64),
            step(op::WAIT, 0, 0, 0, 0),
        ],
        steps: vec![
            step(op::SEND, tag::INSTRUCTIONS, 1, 0, 32),
            step(op::SEND, tag::INPUT, 0, 0, 100),
            step(op::RECEIVE, tag::OUTPUT, 1, 0, 40),
            step(op::WAIT, 0, 0, 0, 0),
        ],
        body,
        scratch: 0,
        token: 0x1234,
    }
}

// ---------------------------------------------------------------------------------------------
// The wire

#[derive(Debug, Clone, PartialEq, Eq)]
enum Sent {
    Begin(u8, u32),
    Data(Vec<u8>),
    Received(usize),
    Waited(u8),
}

/// Records every transfer; outputs count up from `fill`; fails the `fail_at`th call.
#[derive(Default)]
struct FakeWire {
    log: Vec<Sent>,
    record: bool,
    fill: u8,
    calls: u32,
    fail_at: Option<(u32, WireError)>,
}

impl FakeWire {
    fn recording() -> Self {
        Self {
            record: true,
            ..Self::default()
        }
    }

    fn call(&mut self) -> Result<(), WireError> {
        self.calls += 1;
        match self.fail_at {
            Some((n, e)) if n == self.calls => Err(e),
            _ => Ok(()),
        }
    }

    fn begins(&self) -> Vec<(u8, u32)> {
        self.log
            .iter()
            .filter_map(|s| match s {
                Sent::Begin(t, n) => Some((*t, *n)),
                _ => None,
            })
            .collect()
    }
}

impl Wire for FakeWire {
    fn begin(&mut self, tag: u8, bytes: u32) -> Result<(), WireError> {
        self.call()?;
        if self.record {
            self.log.push(Sent::Begin(tag, bytes));
        }
        Ok(())
    }

    fn send(&mut self, data: &[u8]) -> Result<(), WireError> {
        self.call()?;
        if self.record {
            self.log.push(Sent::Data(data.to_vec()));
        }
        Ok(())
    }

    fn receive(&mut self, into: &mut [u8]) -> Result<(), WireError> {
        self.call()?;
        for (i, b) in into.iter_mut().enumerate() {
            *b = self.fill.wrapping_add(i as u8);
        }
        if self.record {
            self.log.push(Sent::Received(into.len()));
        }
        Ok(())
    }

    fn wait(&mut self, interrupt: u8) -> Result<(), WireError> {
        self.call()?;
        if self.record {
            self.log.push(Sent::Waited(interrupt));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// The rig

const BUFFERS: u32 = 6;
const BUFFER_BYTES: usize = 4096;
const PROGRAM: u32 = 0;
const INPUT: u32 = 1;
const OUTPUT: u32 = 2;
const RESULT: u32 = 3;

fn stream() -> MockStream {
    MockStream::with_bytes(BUFFERS, BUFFER_BYTES)
}

fn post(stream: &MockStream, job: RunJob) {
    let mut bytes = [0u8; JOB_BYTES];
    let mut writer = Writer::new(&mut bytes);
    job.encode(&mut writer).unwrap();
    let used = writer.len();
    stream.post_job(&bytes[..used]);
}

fn completion(stream: &MockStream) -> (u64, RunStatus) {
    let frame = stream.take_frame().expect("a completion");
    assert_eq!(frame.bytes as usize, RESULT_BYTES);
    let status = RunResult::decode(&mut Reader::new(
        &stream.contents(frame.buffer)[..RESULT_BYTES],
    ))
    .unwrap()
    .status;
    stream.return_buffer(frame.buffer).unwrap();
    (frame.identity, status)
}

fn job(identity: u64, program: u32) -> RunJob {
    RunJob {
        identity,
        program,
        result: RESULT,
    }
}

/// A session with `frame` loaded from buffer 0, the input at buffer 1 (`input` bytes) and the
/// output at buffer 2 (`output` bytes) attached.
fn loaded(frame: &Frame, input: u32, output: u32) -> (Session, MockStream, u32) {
    let mut s = stream();
    let mut session = Session::new();
    let bytes = frame.bytes();
    s.fill(PROGRAM, &bytes);
    let program = session.load(&mut s, PROGRAM, bytes.len() as u32).unwrap();
    s.fill(
        INPUT,
        &(0..=255u8).cycle().take(input as usize).collect::<Vec<_>>(),
    );
    session.attach(&mut s, program, 0, INPUT, input).unwrap();
    session.attach(&mut s, program, 1, OUTPUT, output).unwrap();
    (session, s, program)
}

fn run(session: &mut Session, s: &mut MockStream, wire: &mut FakeWire, j: RunJob) -> RunStatus {
    post(s, j);
    assert_eq!(session.serve(s, wire, 7), Ok(1));
    let (identity, status) = completion(s);
    assert_eq!(identity, j.identity);
    status
}

// ---------------------------------------------------------------------------------------------
// Framing

#[test]
fn a_relocation_writes_the_targets_address_lowest_bit_first() {
    let mut chunk = [0u8; 8];
    assert!(write_bits(&mut chunk, 4, 0x8000_0001));
    assert_eq!(chunk, [0x10, 0, 0, 0, 0x08, 0, 0, 0]);
    assert!(!write_bits(&mut chunk, 33, 1), "bits past the chunk");
}

#[test]
fn every_target_has_its_own_address() {
    let bases = [
        Target::Slot(0),
        Target::Slot(1),
        Target::Scratch,
        Target::Body,
    ]
    .map(Target::base);
    for (i, a) in bases.iter().enumerate() {
        assert_ne!(*a, 0);
        assert_eq!(a & 0xfff, 0);
        assert!(bases[i + 1..].iter().all(|b| b != a));
    }
}

#[test]
fn a_program_loads_with_its_relocations_written() {
    let program = Program::load(&model().bytes()).unwrap();
    let chunk = program.chunk(1);
    let slot0 = Target::Slot(0).base();
    let slot1 = Target::Slot(1).base() + 16;
    assert_eq!(chunk[0..4], (slot0 as u32).to_le_bytes());
    assert_eq!(chunk[4..8], ((slot0 >> 32) as u32).to_le_bytes());
    assert_eq!(chunk[8..12], (slot1 as u32).to_le_bytes());
    assert_eq!(program.cache_steps().len(), 3);
    assert_eq!(program.run_steps().len(), 4);
}

#[test]
fn a_framing_that_names_what_it_does_not_hold_is_refused() {
    let refused = |f: Frame| Program::load(&f.bytes()).err();
    let mut f = model();
    f.steps.push(step(op::RECEIVE, tag::OUTPUT, BODY, 0, 4));
    assert_eq!(
        refused(f),
        Some(FramingError::Step),
        "a receive into the body"
    );
    let mut f = model();
    f.steps.push(step(op::SEND, tag::PARAMETERS, BODY, 100, 29));
    assert_eq!(refused(f), Some(FramingError::Step), "a send past the body");
    let mut f = model();
    f.steps.push(step(op::SEND, tag::INPUT, SCRATCH, 0, 1));
    assert_eq!(
        refused(f),
        Some(FramingError::Step),
        "scratch the program has none of"
    );
    let mut f = model();
    f.steps.push(step(op::SEND, tag::INPUT, 2, 0, 1));
    assert_eq!(
        refused(f),
        Some(FramingError::Step),
        "a slot past the program's"
    );
    let mut f = model();
    f.steps.push(step(op::SEND, tag::INSTRUCTIONS, 1, 0, 16));
    assert_eq!(refused(f), Some(FramingError::Step), "part of a chunk");
    let mut f = model();
    f.relocations.push(relocation(1, 0, 225, 0, false));
    assert_eq!(
        refused(f),
        Some(FramingError::Relocation),
        "bits past the chunk"
    );
    let mut f = model();
    f.relocations.push(relocation(0, BODY, 0, 128, false));
    assert_eq!(
        refused(f),
        Some(FramingError::Relocation),
        "an addend past the body"
    );
    let mut f = model();
    f.chunks.push((100, 29));
    assert!(refused(f).is_some(), "a chunk past the body");
    let mut bytes = model().bytes();
    bytes.pop();
    assert!(Program::load(&bytes).is_err(), "a short program");
}

// ---------------------------------------------------------------------------------------------
// Runs

#[test]
fn a_run_sends_what_its_steps_name_and_fills_the_output() {
    let (mut session, mut s, program) = loaded(&model(), 100, 64);
    let mut wire = FakeWire::recording();
    wire.fill = 9;
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(5, program)),
        RunStatus::Done
    );

    let expected = Program::load(&model().bytes()).unwrap();
    let input: Vec<u8> = (0..=255u8).cycle().take(100).collect();
    assert_eq!(
        wire.log,
        vec![
            Sent::Begin(tag::INSTRUCTIONS, 32),
            Sent::Data(expected.chunk(0).to_vec()),
            Sent::Begin(tag::PARAMETERS, 64),
            Sent::Data((0..64).collect()),
            Sent::Waited(0),
            Sent::Begin(tag::INSTRUCTIONS, 32),
            Sent::Data(expected.chunk(1).to_vec()),
            Sent::Begin(tag::INPUT, 100),
            Sent::Data(input),
            Sent::Received(40),
            Sent::Waited(0),
        ]
    );
    let out = s.contents(OUTPUT);
    assert_eq!(out[..40], (9..49).collect::<Vec<u8>>()[..]);
    assert_eq!(session.counters().jobs, 1);
}

#[test]
fn parameters_are_sent_once_while_the_chip_holds_them() {
    let (mut session, mut s, program) = loaded(&model(), 100, 64);
    let mut wire = FakeWire::recording();
    run(&mut session, &mut s, &mut wire, job(1, program));
    let mut wire = FakeWire::recording();
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(2, program)),
        RunStatus::Done
    );
    assert_eq!(
        wire.begins(),
        vec![(tag::INSTRUCTIONS, 32), (tag::INPUT, 100)],
        "the second run sends no parameters"
    );
    // The chip opened again holds nothing.
    session.opened();
    let mut wire = FakeWire::recording();
    run(&mut session, &mut s, &mut wire, job(3, program));
    assert!(wire.begins().contains(&(tag::PARAMETERS, 64)));
}

#[test]
fn a_failed_transfer_fails_the_run_and_the_chip_and_is_never_redone() {
    let (mut session, mut s, program) = loaded(&model(), 100, 64);
    // The input's announcement: the 8th call.
    let mut wire = FakeWire {
        fail_at: Some((8, WireError::Transfer)),
        ..FakeWire::default()
    };
    post(&s, job(1, program));
    post(&s, job(2, program));
    assert_eq!(
        session.serve(&mut s, &mut wire, 0),
        Ok(1),
        "the second waits"
    );
    assert_eq!(completion(&s), (1, RunStatus::Failed));
    assert_eq!(session.broken(), Some(WireError::Transfer));
    assert_eq!(
        session.last_failure(),
        Some(Failure::Chip(WireError::Transfer))
    );
    assert!(s.take_frame().is_none(), "nothing more");
    // Opened again, the next job runs whole, parameters included.
    session.opened();
    let mut wire = FakeWire::recording();
    assert_eq!(session.serve(&mut s, &mut wire, 0), Ok(1));
    assert_eq!(completion(&s), (2, RunStatus::Done));
    assert!(wire.begins().contains(&(tag::PARAMETERS, 64)));
}

#[test]
fn a_slot_smaller_than_its_steps_is_refused_before_anything_is_sent() {
    // The output step receives 40 bytes; 39 are attached.
    let (mut session, mut s, program) = loaded(&model(), 100, 39);
    let mut wire = FakeWire::recording();
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(1, program)),
        RunStatus::Refused
    );
    assert!(wire.log.is_empty());
    assert_eq!(session.broken(), None);
}

#[test]
fn a_slot_not_attached_or_the_result_buffer_attached_is_refused() {
    let (mut session, mut s, program) = loaded(&model(), 100, 64);
    session.detach(program, 1).unwrap();
    let mut wire = FakeWire::recording();
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(1, program)),
        RunStatus::Refused
    );
    session
        .attach(&mut s, program, 1, RESULT, 64)
        .expect("the result buffer is a buffer like any other");
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(2, program)),
        RunStatus::Refused
    );
    assert!(wire.log.is_empty());
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(3, 99)),
        RunStatus::Refused
    );
}

#[test]
fn programs_unload_and_their_numbers_are_checked() {
    let (mut session, mut s, program) = loaded(&model(), 100, 64);
    session.unload(program).unwrap();
    assert_eq!(session.unload(program), Err(Status::NOT_FOUND));
    assert_eq!(session.detach(program, 0), Err(Status::NOT_FOUND));
    assert_eq!(session.unload(0), Err(Status::NOT_FOUND));
    let mut wire = FakeWire::recording();
    assert_eq!(
        run(&mut session, &mut s, &mut wire, job(1, program)),
        RunStatus::Refused
    );
}

#[test]
fn a_load_past_its_buffer_or_of_a_bad_framing_is_refused() {
    let mut s = stream();
    let mut session = Session::new();
    let bytes = model().bytes();
    s.fill(PROGRAM, &bytes);
    assert_eq!(
        session.load(&mut s, PROGRAM, BUFFER_BYTES as u32 + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        session.load(&mut s, PROGRAM, bytes.len() as u32 - 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        session.load(&mut s, PROGRAM, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(session.load(&mut s, PROGRAM, bytes.len() as u32).is_ok());
}

#[test]
fn an_undecodable_job_faults_its_consumer() {
    let (mut session, mut s, _) = loaded(&model(), 100, 64);
    s.post_job(&[0xff; 3]);
    let mut wire = FakeWire::recording();
    assert_eq!(session.serve(&mut s, &mut wire, 0), Ok(1));
    assert_eq!(s.faults(), 1);
    assert_eq!(session.last_failure(), Some(Failure::Undecodable));
    assert!(wire.log.is_empty());
}

#[test]
fn runs_in_a_row_allocate_nothing() {
    let (mut session, mut s, program) = loaded(&model(), 100, 64);
    let mut wire = FakeWire::default();
    // The first run warms the stream's own state.
    run(&mut session, &mut s, &mut wire, job(0, program));
    let mut count = 0;
    for n in 1..200 {
        // Posting and taking the completion are the consumer's side, and allocate.
        post(&s, job(n, program));
        let (served, allocated) = allocations(|| session.serve(&mut s, &mut wire, n));
        assert_eq!(served, Ok(1));
        count += allocated;
        assert_eq!(completion(&s), (n, RunStatus::Done));
    }
    assert_eq!(count, 0, "allocations in 199 runs");
}

#[test]
fn a_load_holds_one_copy_of_the_program() {
    // A program whose body is 1 MiB of parameters.
    let mut frame = model();
    let extra = 1 << 20;
    frame.body.extend(core::iter::repeat_n(5u8, extra));
    let bytes = frame.bytes();
    let mut s = MockStream::with_bytes(2, bytes.len());
    s.fill(PROGRAM, &bytes);
    let mut session = Session::new();
    let (program, peak) = lemnos_measure::test_alloc::peak_bytes(|| {
        session.load(&mut s, PROGRAM, bytes.len() as u32)
    });
    assert!(program.is_ok());
    assert!(
        peak < bytes.len() + bytes.len() / 8,
        "a {} B program loaded at a peak of {peak} B",
        bytes.len()
    );
}
