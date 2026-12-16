//! The driver over a stand-in for the accelerator on USB: its registers answer the way the
//! bring-up expects, its bulk-out endpoint takes framed transfers, its bulk-in endpoint gives
//! output in pieces, and its event endpoint says when an interrupt was raised. It fails the way
//! the device does: a timeout, the fatal error status, a wrong event, leaving the bus.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lemnos_contract_npu::{JOB_BYTES, Npu, RESULT_BYTES, RunJob, RunResult, RunStatus};
use lemnos_core::{
    CallerId, Config, Decode, Encode, ErrorKind, Health, Held, Lifecycle, Reader, Status, Writer,
};
use lemnos_hal::UsbDevice;
use lemnos_hal::blocks::{ControlSetup, IsoPacket, StreamEndpoint};
use lemnos_hal::mock::MockStream;
use lemnos_measure::test_alloc::allocations;

use crate::chip::{BULK_IN, BULK_OUT, EVENT_IN, csr};
use crate::program::{BODY, CHUNK_BYTES, HEADER_BYTES, MAGIC, STEP_BYTES, VERSION, op, tag};
use crate::{CoralEdgeTpu, CoralEdgeTpuNeeds};

// ---------------------------------------------------------------------------------------------
// The stand-in

#[derive(Default)]
struct Chip {
    registers: BTreeMap<u32, u64>,
    /// Every register write, in order: (offset, value, bytes).
    writes: Vec<(u32, u64, usize)>,
    /// The bulk-in endpoint's largest packet: 512 at high speed, 1024 at SuperSpeed.
    max_packet: u16,
    /// The power state never follows the sleep request.
    stuck: bool,
    /// The transfer now being sent: tag, bytes announced, bytes so far, its first bytes.
    sending: Option<(u8, u32, usize, [u8; 128])>,
    /// Every transfer sent whole: tag and bytes. Not kept while `quiet`, so the stand-in
    /// allocates nothing in a measured tick.
    sent: Vec<(u8, usize)>,
    quiet: bool,
    output: VecDeque<u8>,
    events: VecDeque<[u8; 16]>,
    /// Bytes of output an input brings.
    output_bytes: usize,
    /// The tag of the next event, once, instead of the right one.
    wrong_event: Option<u8>,
    /// The next event never comes, and the fatal status is `fatal`.
    hang: Option<u64>,
    /// Bulk-in reads asked for, by length.
    reads: Vec<usize>,
    gone: bool,
    claimed: bool,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Chip>>);

impl Fake {
    fn new(max_packet: u16) -> Self {
        let chip = Chip {
            max_packet,
            output_bytes: 40,
            ..Chip::default()
        };
        // Powered up, out of reset.
        let fake = Self(Arc::new(Mutex::new(chip)));
        fake.with(|c| {
            // Slowest clocks, as the fields may be found.
            c.registers.insert(csr::SCU_CTRL_3, 0xf << 28);
            c.registers.insert(csr::SCU_CTRL_2, 1 << 18);
        });
        fake
    }

    fn with<T>(&self, f: impl FnOnce(&mut Chip) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    fn written(&self, at: u32) -> Vec<u64> {
        self.with(|c| c.writes.iter().filter(|w| w.0 == at).map(|w| w.1).collect())
    }

    fn tags_sent(&self) -> Vec<u8> {
        self.with(|c| c.sent.iter().map(|s| s.0).collect())
    }
}

fn descriptor(max_packet: u16) -> Vec<u8> {
    let mut d = vec![9, 2, 0, 0, 1, 1, 0, 0x80, 250];
    d.extend_from_slice(&[9, 4, 0, 0, 4, 0xff, 0xff, 0xff, 0]);
    let mps = max_packet.to_le_bytes();
    for (ep, attributes) in [(BULK_OUT, 2), (BULK_IN, 2), (EVENT_IN, 2), (0x83, 3)] {
        d.extend_from_slice(&[7, 5, ep, attributes, mps[0], mps[1], 0]);
    }
    let total = d.len() as u16;
    d[2..4].copy_from_slice(&total.to_le_bytes());
    d
}

impl Chip {
    fn present(&self) -> Result<(), ErrorKind> {
        if self.gone {
            Err(ErrorKind::Unavailable)
        } else {
            Ok(())
        }
    }

    fn read(&self, at: u32) -> u64 {
        let value = self.registers.get(&at).copied().unwrap_or(0);
        if at == csr::SCU_CTRL_3 && self.stuck {
            // Always between states.
            return value & !(3 << 8) | 1 << 8;
        }
        if at == csr::SCU_CTRL_3 {
            // The power state follows the sleep request: 3 asleep (state 2), 2 awake (state 0).
            let state = if value >> 22 & 3 == 3 { 2 } else { 0 };
            return value & !(3 << 8) | state << 8;
        }
        if at == csr::HIB_ERROR_STATUS {
            return self.hang.unwrap_or(0);
        }
        value
    }

    /// A whole transfer arrived.
    fn took(&mut self, tag: u8, bytes: usize, data: &[u8; 128]) {
        let event = |c: &mut Self| {
            if c.hang.is_some() {
                return;
            }
            let mut e = [0u8; 16];
            e[12] = c.wrong_event.take().unwrap_or(4);
            c.events.push_back(e);
        };
        match tag {
            t if t == tag::PARAMETERS => event(self),
            t if t == tag::INPUT => {
                // The output is the input's first bytes, plus one.
                for i in 0..self.output_bytes {
                    self.output
                        .push_back(data[i % bytes.min(128)].wrapping_add(1));
                }
                event(self);
            }
            _ => {}
        }
        if !self.quiet {
            self.sent.push((tag, bytes));
        }
    }
}

impl UsbDevice for Fake {
    type Error = ErrorKind;

    fn config_descriptor(&mut self, _index: u8, out: &mut [u8]) -> Result<usize, ErrorKind> {
        self.with(|c| {
            c.present()?;
            let d = descriptor(c.max_packet);
            out[..d.len()].copy_from_slice(&d);
            Ok(d.len())
        })
    }

    fn reset(&mut self) -> Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn detach_kernel_driver(&mut self, _interface: u8) -> Result<(), ErrorKind> {
        self.with(|c| c.present())
    }

    fn claim_interface(&mut self, interface: u8) -> Result<(), ErrorKind> {
        self.with(|c| {
            c.present()?;
            assert_eq!(interface, 0);
            c.claimed = true;
            Ok(())
        })
    }

    fn release_interface(&mut self, _interface: u8) -> Result<(), ErrorKind> {
        Ok(())
    }

    fn set_alternate(&mut self, _interface: u8, _alternate: u8) -> Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn control_in(
        &mut self,
        setup: ControlSetup,
        data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.with(|c| {
            c.present()?;
            assert_eq!(setup.request_type, 0xc0);
            let bytes = if setup.request == 0 { 8 } else { 4 };
            assert_eq!(data.len(), bytes);
            let at = u32::from(setup.value) | u32::from(setup.index) << 16;
            data.copy_from_slice(&c.read(at).to_le_bytes()[..bytes]);
            Ok(bytes)
        })
    }

    fn control_out(
        &mut self,
        setup: ControlSetup,
        data: &[u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.with(|c| {
            c.present()?;
            assert_eq!(setup.request_type, 0x40);
            let bytes = if setup.request == 0 { 8 } else { 4 };
            assert_eq!(data.len(), bytes);
            let at = u32::from(setup.value) | u32::from(setup.index) << 16;
            let mut v = [0u8; 8];
            v[..bytes].copy_from_slice(data);
            let value = u64::from_le_bytes(v);
            c.writes.push((at, value, bytes));
            c.registers.insert(at, value);
            // Into reset: the run controllers go back to halted (0), as at power-up.
            if at == csr::SCU_CTRL_3 && value >> 22 & 3 == 3 {
                c.registers.insert(csr::SCALAR_CORE_RUN_CONTROL, 0);
            }
            Ok(bytes)
        })
    }

    fn bulk_in(
        &mut self,
        endpoint: u8,
        data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.with(|c| {
            c.present()?;
            match endpoint {
                BULK_IN => {
                    if !c.quiet {
                        c.reads.push(data.len());
                    }
                    if c.output.is_empty() {
                        return Err(ErrorKind::Timeout);
                    }
                    let n = data.len().min(c.output.len());
                    for b in &mut data[..n] {
                        *b = c.output.pop_front().unwrap();
                    }
                    Ok(n)
                }
                EVENT_IN => {
                    let e = c.events.pop_front().ok_or(ErrorKind::Timeout)?;
                    data[..16].copy_from_slice(&e);
                    Ok(16)
                }
                other => panic!("bulk in on {other:#x}"),
            }
        })
    }

    fn bulk_out(
        &mut self,
        endpoint: u8,
        data: &[u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.with(|c| {
            c.present()?;
            assert_eq!(endpoint, BULK_OUT);
            match c.sending.take() {
                None => {
                    assert_eq!(data.len(), 8, "a header first");
                    assert_eq!(data[5..8], [0, 0, 0]);
                    let bytes = u32::from_le_bytes(data[..4].try_into().unwrap());
                    c.sending = Some((data[4], bytes, 0, [0; 128]));
                }
                Some((t, bytes, mut so_far, mut first)) => {
                    assert!(data.len() <= 1 << 20, "a piece is at most 1 MiB");
                    for (i, b) in data.iter().enumerate() {
                        if so_far + i < 128 {
                            first[so_far + i] = *b;
                        }
                    }
                    so_far += data.len();
                    assert!(so_far <= bytes as usize, "more than announced");
                    if so_far == bytes as usize {
                        c.took(t, so_far, &first);
                    } else {
                        c.sending = Some((t, bytes, so_far, first));
                    }
                }
            }
            Ok(data.len())
        })
    }

    fn interrupt_in(
        &mut self,
        _endpoint: u8,
        _data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        Err(ErrorKind::Timeout)
    }

    fn iso_in_start(
        &mut self,
        _endpoint: u8,
        _transfers: u8,
        _packets: u16,
        _packet_bytes: u32,
    ) -> Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn iso_in_next(
        &mut self,
        _data: &mut [u8],
        _packets: &mut [IsoPacket],
        _timeout: Duration,
    ) -> Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn iso_in_stop(&mut self) -> Result<(), ErrorKind> {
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
const ALICE: CallerId = CallerId(7);
const BOB: CallerId = CallerId(8);

fn step(op: u8, tag: u8, target: u16, offset: u32, bytes: u32) -> [u8; STEP_BYTES] {
    let mut s = [0u8; STEP_BYTES];
    s[0] = op;
    s[1] = tag;
    s[2..4].copy_from_slice(&target.to_le_bytes());
    s[4..8].copy_from_slice(&offset.to_le_bytes());
    s[8..12].copy_from_slice(&bytes.to_le_bytes());
    s
}

/// A model's shape: parameters cached once, then a chunk, the input, the output, the interrupt.
fn program() -> Vec<u8> {
    let cache = [
        step(op::SEND, tag::INSTRUCTIONS, 0, 0, 16),
        step(op::SEND, tag::PARAMETERS, BODY, 0, 32),
        step(op::WAIT, 0, 0, 0, 0),
    ];
    let run = [
        step(op::SEND, tag::INSTRUCTIONS, 1, 0, 16),
        step(op::SEND, tag::INPUT, 0, 0, 100),
        step(op::RECEIVE, tag::OUTPUT, 1, 0, 40),
        step(op::WAIT, 0, 0, 0, 0),
    ];
    let mut out = vec![0u8; HEADER_BYTES];
    out[..4].copy_from_slice(&MAGIC);
    out[4..6].copy_from_slice(&VERSION.to_le_bytes());
    out[8..10].copy_from_slice(&2u16.to_le_bytes());
    out[10..12].copy_from_slice(&2u16.to_le_bytes());
    out[16..20].copy_from_slice(&3u32.to_le_bytes());
    out[20..24].copy_from_slice(&4u32.to_le_bytes());
    out[24..28].copy_from_slice(&64u32.to_le_bytes());
    out[32..40].copy_from_slice(&0x77u64.to_le_bytes());
    for (at, bytes) in [(32u32, 16u32), (48, 16)] {
        let mut c = [0u8; CHUNK_BYTES];
        c[..4].copy_from_slice(&at.to_le_bytes());
        c[4..].copy_from_slice(&bytes.to_le_bytes());
        out.extend_from_slice(&c);
    }
    for s in cache.iter().chain(&run) {
        out.extend_from_slice(s);
    }
    out.extend((0..64).map(|i| i as u8));
    out
}

struct Rig {
    fake: Fake,
    stream: MockStream,
    npu: CoralEdgeTpu,
    now: u64,
}

impl Rig {
    fn new(max_packet: u16) -> Self {
        let fake = Fake::new(max_packet);
        let stream = MockStream::with_bytes(BUFFERS, BUFFER_BYTES);
        let usb =
            Held::from(Box::new(fake.clone()) as Box<dyn UsbDevice<Error = ErrorKind> + Send>);
        let jobs = Held::from(
            Box::new(stream.clone()) as Box<dyn StreamEndpoint<Error = ErrorKind> + Send>
        );
        let npu = CoralEdgeTpu::start(CoralEdgeTpuNeeds { usb, jobs }, &Config::new(&[])).unwrap();
        Self {
            fake,
            stream,
            npu,
            now: 0,
        }
    }

    /// Ticks until the chip is up or `limit` ticks went by, at the times asked.
    fn open(&mut self, limit: u32) -> bool {
        for _ in 0..limit {
            let next = self.npu.tick(self.now);
            if self.npu.is_open() {
                return true;
            }
            match next {
                Some(at) => self.now = at.max(self.now + 1),
                None => return false,
            }
        }
        false
    }

    /// Up, with the program loaded by `ALICE` and both slots attached.
    fn loaded() -> (Self, u32) {
        let mut rig = Self::new(512);
        assert!(rig.open(100));
        rig.npu.tick(rig.now);
        let bytes = program();
        rig.stream.fill(PROGRAM, &bytes);
        rig.stream
            .fill(INPUT, &(0..100).map(|i| i as u8).collect::<Vec<_>>());
        rig.npu.caller(ALICE);
        let p = rig.npu.load(PROGRAM, bytes.len() as u32).unwrap();
        rig.npu.attach(p, 0, INPUT, 100).unwrap();
        rig.npu.attach(p, 1, OUTPUT, 64).unwrap();
        (rig, p)
    }

    fn post(&self, identity: u64, program: u32) {
        let mut bytes = [0u8; JOB_BYTES];
        let mut writer = Writer::new(&mut bytes);
        RunJob {
            identity,
            program,
            result: RESULT,
        }
        .encode(&mut writer)
        .unwrap();
        let used = writer.len();
        self.stream.post_job(&bytes[..used]);
    }

    fn completion(&self) -> Option<(u64, RunStatus)> {
        let frame = self.stream.take_frame()?;
        assert_eq!(frame.bytes as usize, RESULT_BYTES);
        let status = RunResult::decode(&mut Reader::new(
            &self.stream.contents(frame.buffer)[..RESULT_BYTES],
        ))
        .unwrap()
        .status;
        self.stream.return_buffer(frame.buffer).unwrap();
        Some((frame.identity, status))
    }

    fn run(&mut self, identity: u64, program: u32) -> RunStatus {
        self.post(identity, program);
        self.npu.tick(self.now);
        let (id, status) = self.completion().expect("a completion");
        assert_eq!(id, identity);
        status
    }
}

// ---------------------------------------------------------------------------------------------
// The bring-up

#[test]
fn the_bring_up_takes_the_chip_through_reset_into_run() {
    let mut rig = Rig::new(512);
    assert!(!rig.npu.is_open());
    assert!(matches!(rig.npu.health(), Health::Degraded(_)));
    assert!(rig.open(100));
    assert_eq!(rig.npu.health(), Health::Ok);
    assert!(rig.fake.with(|c| c.claimed));
    let f = &rig.fake;
    // Into reset (3), then out of it (2) with the clock fields at the fastest (0).
    let sleeps: Vec<u64> = f
        .written(csr::SCU_CTRL_3)
        .iter()
        .map(|v| v >> 22 & 3)
        .collect();
    assert_eq!(sleeps, [3, 2]);
    assert_eq!(f.written(csr::SCU_CTRL_3)[1] >> 28, 0);
    assert_eq!(f.written(csr::GCBB_CREDIT0), [0xf, 0]);
    // The clock gate: off while the chip comes up, back on after.
    let gates: Vec<u64> = f
        .written(csr::SCU_CTRL_2)
        .iter()
        .map(|v| v >> 18 & 3)
        .collect();
    assert_eq!(gates, [2, 1]);
    assert_eq!(f.written(csr::DESCR_EP), [0xf0]);
    assert_eq!(f.written(csr::MULTI_BO_EP), [0]);
    assert_eq!(f.written(csr::OUTFEED_CHUNK_LENGTH), [0x20]);
    for at in [
        csr::SCALAR_CORE_RUN_CONTROL,
        csr::INFEED_RUN_CONTROL,
        csr::OUTFEED_RUN_CONTROL,
        csr::OP_RUN_CONTROL,
        csr::RING_BUS[2],
    ] {
        assert_eq!(f.written(at).last(), Some(&1), "{at:#x} running");
    }
    assert_eq!(f.written(csr::FATAL_ERR_INT_CONTROL), [1]);
    assert_eq!(f.written(csr::TOP_LEVEL_INT_CONTROL[3]), [1]);
    assert_eq!(rig.npu.opens(), 1);
}

#[test]
fn at_superspeed_the_output_comes_in_kilobyte_pieces() {
    let mut rig = Rig::new(1024);
    // The clock gate found off is not touched before it is turned on.
    rig.fake.with(|c| c.registers.insert(csr::SCU_CTRL_2, 0));
    assert!(rig.open(100));
    assert_eq!(rig.fake.written(csr::OUTFEED_CHUNK_LENGTH), [0x80]);
    let gates: Vec<u64> = rig
        .fake
        .written(csr::SCU_CTRL_2)
        .iter()
        .map(|v| v >> 18 & 3)
        .collect();
    assert_eq!(gates, [1]);
}

#[test]
fn a_chip_that_does_not_wake_fails_the_bring_up_and_it_is_tried_again() {
    let mut rig = Rig::new(512);
    rig.fake.with(|c| c.stuck = true);
    let mut failed_at = None;
    for _ in 0..10_000 {
        let next = rig.npu.tick(rig.now).unwrap();
        assert!(!rig.npu.is_open());
        if let Health::Failed(why) = rig.npu.health() {
            assert_eq!(why, "the chip did not come out of reset: retrying");
            failed_at = Some((rig.now, next));
            break;
        }
        rig.now = next.max(rig.now + 1);
    }
    let (at, retry) = failed_at.expect("the bring-up fails");
    // Past the poll's 2 s deadline, and tried again after the first backoff.
    assert!(at > 2_000_000_000, "{at}");
    assert_eq!(retry - at, 100_000_000);
    rig.now = retry;
    // After the backoff, a chip that wakes comes up.
    rig.fake.with(|c| c.stuck = false);
    assert!(rig.open(100));
    assert_eq!(rig.npu.health(), Health::Ok);
}

#[test]
fn a_device_that_leaves_is_gone_and_the_driver_stops_asking() {
    let mut rig = Rig::new(512);
    rig.fake.with(|c| c.gone = true);
    assert_eq!(rig.npu.tick(0), None);
    assert!(matches!(rig.npu.health(), Health::Gone(_)));
}

#[test]
fn letting_go_halts_the_chip_and_holds_it_in_reset() {
    let mut rig = Rig::new(512);
    assert!(rig.open(100));
    let fake = rig.fake.clone();
    drop(rig);
    assert_eq!(fake.written(csr::SCALAR_CORE_RUN_CONTROL).last(), Some(&2));
    assert_eq!(fake.written(csr::FATAL_ERR_INT_CONTROL).last(), Some(&0));
    let last_sleep = fake.written(csr::SCU_CTRL_3).last().map(|v| v >> 22 & 3);
    assert_eq!(last_sleep, Some(3));
}

// ---------------------------------------------------------------------------------------------
// Runs

#[test]
fn a_run_goes_over_the_wire_and_its_output_lands_in_the_slot() {
    let (mut rig, p) = Rig::loaded();
    assert_eq!(rig.run(1, p), RunStatus::Done);
    assert_eq!(
        rig.fake.tags_sent(),
        [
            tag::INSTRUCTIONS,
            tag::PARAMETERS,
            tag::INSTRUCTIONS,
            tag::INPUT
        ]
    );
    let out = rig.stream.contents(OUTPUT);
    assert_eq!(out[..40], (1..41).collect::<Vec<u8>>()[..]);
    // High speed: 256-byte pieces.
    assert!(rig.fake.with(|c| c.reads.iter().all(|&n| n == 256)));

    // The second run sends no parameters.
    assert_eq!(rig.run(2, p), RunStatus::Done);
    assert_eq!(rig.fake.tags_sent()[4..], [tag::INSTRUCTIONS, tag::INPUT]);
    assert_eq!(rig.npu.counters().unwrap().jobs, 2);
}

#[test]
fn output_read_ahead_goes_to_the_next_receive() {
    // The chip sends 60 bytes for a 40-byte receive: the 20 left are the next run's first.
    let (mut rig, p) = Rig::loaded();
    rig.fake.with(|c| c.output_bytes = 60);
    assert_eq!(rig.run(1, p), RunStatus::Done);
    rig.fake.with(|c| c.output_bytes = 20);
    assert_eq!(rig.run(2, p), RunStatus::Done);
    let out = rig.stream.contents(OUTPUT);
    assert_eq!(out[..20], (41..61).collect::<Vec<u8>>()[..]);
    assert_eq!(out[20..40], (1..21).collect::<Vec<u8>>()[..]);
}

#[test]
fn a_wrong_event_fails_the_run_and_the_chip_comes_up_again_with_programs_kept() {
    let (mut rig, p) = Rig::loaded();
    assert_eq!(rig.run(1, p), RunStatus::Done);
    rig.fake.with(|c| c.wrong_event = Some(5));
    assert_eq!(rig.run(2, p), RunStatus::Failed);
    assert!(
        matches!(rig.npu.health(), Health::Degraded(_)),
        "{:?}",
        rig.npu.health()
    );
    assert!(rig.open(100));
    assert_eq!(rig.npu.opens(), 2);
    let before = rig.fake.tags_sent().len();
    assert_eq!(rig.run(3, p), RunStatus::Done);
    assert!(
        rig.fake.tags_sent()[before..].contains(&tag::PARAMETERS),
        "a chip opened again holds no parameters"
    );
}

#[test]
fn a_run_the_chip_failed_keeps_the_health_degraded_until_a_run_succeeds() {
    let (mut rig, p) = Rig::loaded();
    assert_eq!(rig.npu.health(), Health::Ok);
    rig.fake.with(|c| c.wrong_event = Some(5));
    assert_eq!(rig.run(1, p), RunStatus::Failed);
    assert!(rig.open(100));
    assert!(rig.npu.is_open());
    assert!(
        matches!(rig.npu.health(), Health::Degraded(why) if why.contains("no run has succeeded")),
        "the chip is up again but no run has worked: {:?}",
        rig.npu.health()
    );
    assert_eq!(rig.run(2, p), RunStatus::Done);
    assert_eq!(rig.npu.health(), Health::Ok);
    // A caller's own bad job is not the chip's.
    assert_eq!(rig.run(3, 7), RunStatus::Refused);
    assert_eq!(rig.npu.health(), Health::Ok);
}

#[test]
fn a_hang_with_the_fatal_status_set_is_the_chips_fatal_error() {
    let (mut rig, p) = Rig::loaded();
    rig.fake.with(|c| c.hang = Some(0x10));
    assert_eq!(rig.run(1, p), RunStatus::Failed);
    assert_eq!(
        rig.npu.session().last_failure(),
        Some(crate::session::Failure::Chip(
            crate::session::WireError::Fatal
        ))
    );
}

#[test]
fn a_device_that_leaves_mid_run_fails_the_run_and_is_gone() {
    let (mut rig, p) = Rig::loaded();
    rig.post(1, p);
    rig.fake.with(|c| c.gone = true);
    rig.npu.tick(rig.now);
    assert_eq!(rig.completion(), Some((1, RunStatus::Failed)));
    assert!(matches!(rig.npu.health(), Health::Gone(_)));
    assert_eq!(rig.npu.tick(rig.now), None);
}

/// The program streamed through one buffer in parts loads and runs as one loaded whole; a part
/// is the caller's, and its assembly goes with it.
#[test]
fn a_program_loaded_in_parts_runs_and_its_parts_are_its_callers() {
    let mut rig = Rig::new(512);
    assert!(rig.open(100));
    rig.npu.tick(rig.now);
    let bytes = program();
    rig.stream
        .fill(INPUT, &(0..100).map(|i| i as u8).collect::<Vec<_>>());
    rig.npu.caller(ALICE);
    rig.npu.load_begin(bytes.len() as u32).unwrap();
    for part in bytes.chunks(37) {
        rig.stream.fill(PROGRAM, part);
        rig.npu.load_part(PROGRAM, part.len() as u32).unwrap();
        // Another caller has no assembly, and cannot end Alice's.
        rig.npu.caller(BOB);
        assert_eq!(rig.npu.load_end(), Err(Status::NOT_FOUND));
        rig.npu.caller(ALICE);
    }
    let p = rig.npu.load_end().unwrap();
    rig.npu.attach(p, 0, INPUT, 100).unwrap();
    rig.npu.attach(p, 1, OUTPUT, 64).unwrap();
    assert_eq!(rig.run(1, p), RunStatus::Done);
    // Bob's program is his; Alice's unfinished one goes with her.
    rig.npu.caller(BOB);
    assert_eq!(rig.npu.unload(p), Err(Status::NOT_FOUND));
    rig.npu.caller(ALICE);
    rig.npu.load_begin(bytes.len() as u32).unwrap();
    rig.npu.caller_gone(ALICE);
    assert_eq!(rig.npu.load_end(), Err(Status::NOT_FOUND));
}

#[test]
fn a_program_is_its_callers() {
    let (mut rig, p) = Rig::loaded();
    rig.npu.caller(BOB);
    assert_eq!(rig.npu.unload(p), Err(Status::NOT_FOUND));
    assert_eq!(rig.npu.detach(p, 0), Err(Status::NOT_FOUND));
    assert_eq!(rig.npu.attach(p, 0, INPUT, 100), Err(Status::NOT_FOUND));
    rig.npu.caller_gone(ALICE);
    assert_eq!(
        rig.run(1, p),
        RunStatus::Refused,
        "unloaded with its caller"
    );
}

#[test]
fn ticks_with_runs_allocate_nothing() {
    let (mut rig, p) = Rig::loaded();
    rig.run(0, p);
    rig.fake.with(|c| c.quiet = true);
    let mut count = 0;
    for n in 1..100 {
        rig.post(n, p);
        let ((), allocated) = allocations(|| {
            rig.npu.tick(rig.now);
        });
        count += allocated;
        assert_eq!(rig.completion(), Some((n, RunStatus::Done)));
    }
    assert_eq!(count, 0, "allocations in 99 ticks with a run each");
}

/// A consumer that rings the job bell is not polled: the driver asks only for the backstop, and a
/// post is run on the tick its ring brings. One that does not ring is polled every 1 ms.
#[test]
fn a_ringing_consumer_is_not_polled_and_its_post_runs_on_the_wake() {
    for rings in [false, true] {
        let (mut rig, p) = Rig::loaded();
        rig.stream.set_jobs_ring(rings);
        let idle = rig.npu.tick(rig.now).unwrap();
        let want = if rings {
            crate::driver::BACKSTOP_NS
        } else {
            crate::driver::POLL_NS
        };
        assert_eq!(idle - rig.now, want, "rings {rings}");
        rig.post(1, p);
        rig.now += 1;
        let after = rig.npu.tick(rig.now).unwrap();
        assert_eq!(rig.completion().map(|(id, _)| id), Some(1), "rings {rings}");
        assert_eq!(after - rig.now, want, "rings {rings}");
    }
}
