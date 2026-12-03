//! Unit and contract tests for `lemnos-driver-ov4688`.
//!
//! Expected register sequences are written out by hand from mainline Linux v7.3.5
//! `drivers/media/i2c/ov4689.c` and the OmniVision OV4688/OV4689 register map.

use super::*;
use chip::{
    ANALOGUE_GAIN, CHIP_ID, CHIP_ID_EXPECTED, DEFAULT_ADDRESS, DIGITAL_GAIN, EXPOSURE,
    EXPOSURE_FRACTION_BITS, FORMAT1, FORMAT2, FRAME_LENGTH, GROUP_ACCESS, GROUP_HOLD_END,
    GROUP_HOLD_START, GROUP_LAUNCH, LINE_LENGTH, MODE_SELECT, OTP_PROGRAM, SOFT_RESET,
    SOFT_RESET_CMD, STANDBY, STREAMING, TEST_PATTERN, map_analogue_gain,
};
use lemnos_contract_camera_receiver::{CameraReceiver, FrameStarts};
use lemnos_contract_camera_sensor::{
    BayerOrder, CLAMP_ANALOGUE_GAIN, CLAMP_EXPOSURE, CLAMP_FRAME_LENGTH, EmbeddedData, GainLaw,
    GainRange, LinkConfig, Rect,
};
use lemnos_core::{
    CallerId, Config, ConfigValue, Description, Dev, Driver, Encode, Health, I2c, Lifecycle,
    RefusalKind, RefusalSink, Result, ResumeRecord, Status, Writer,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::StreamEndpoint;
use lemnos_hal::blocks::{BufferHandle, BufferKind, StreamFrame};
use lemnos_hal::i2c::{ErrorType, I2c as HalI2c, Operation};
use lemnos_hal::mock::{MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};
use lemnos_wire::ring::Layout;
use lemnos_wire::testing::Harness;

extern crate alloc;
extern crate std;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ADDR: u8 = DEFAULT_ADDRESS;
const FRAME_STARTS_METHOD: u16 = 12;
const MS: u64 = 1_000_000;
const W: u64 = RECEIVER_WATCH_NS;

/// A mock I2C bus that can inject single-transaction faults or total bus outages.
#[derive(Clone)]
struct Bus {
    mock: MockI2c,
    fail_at: Arc<AtomicI64>,
    down: Arc<AtomicBool>,
}

impl ErrorType for Bus {
    type Error = ErrorKind;
}

impl HalI2c for Bus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> core::result::Result<(), ErrorKind> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ErrorKind::Nack);
        }
        let left = self.fail_at.load(Ordering::SeqCst);
        if left > 0 {
            self.fail_at.store(left - 1, Ordering::SeqCst);
            if left == 1 {
                return Err(ErrorKind::Nack);
            }
        }
        self.mock.transaction(address, operations)
    }
}

fn bus_with_id(id: u16) -> Bus {
    Bus {
        mock: MockI2c::new()
            .with_target(ADDR, AddressWidth::Bits16)
            .with_registers(ADDR, CHIP_ID, &id.to_be_bytes()),
        fail_at: Arc::new(AtomicI64::new(0)),
        down: Arc::new(AtomicBool::new(false)),
    }
}

fn sensor_on(bus: &Bus, entries: &[(&str, ConfigValue<'_>)]) -> Ov4688 {
    <Ov4688 as Lifecycle>::start(
        Ov4688Needs {
            bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
            values: None,
            _receiver: None,
        },
        &Config::new(entries),
    )
    .unwrap()
}

fn sensor() -> (Ov4688, Bus) {
    let bus = bus_with_id(CHIP_ID_EXPECTED);
    (sensor_on(&bus, &[]), bus)
}

fn bind_saying(bus: &Bus) -> (Result<Ov4688>, Vec<(RefusalKind, String)>) {
    let reasons = Mutex::new(Vec::new());
    let sink = |kind: RefusalKind, args: core::fmt::Arguments<'_>| {
        reasons.lock().unwrap().push((kind, args.to_string()));
    };
    let entries: &[(&str, ConfigValue)] = &[];
    let config = Config::new(entries).with_refusals(RefusalSink::new(&sink));
    let needs = Ov4688Needs {
        bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
        values: None,
        _receiver: None,
    };
    let bound = <Ov4688 as Lifecycle>::start(needs, &config);
    (bound, reasons.into_inner().unwrap())
}

fn start_up(s: &mut Ov4688) {
    s.start().unwrap();
    let mut now = 0u64;
    if matches!(s.state, State::PowerUp { .. }) {
        assert_eq!(Lifecycle::tick(s, now), Some(POWER_UP_NS));
        now = POWER_UP_NS;
        assert_eq!(Lifecycle::tick(s, now), Some(now + SOFT_RESET_NS));
        now += SOFT_RESET_NS;
        Lifecycle::tick(s, now);
    } else if matches!(s.state, State::Resetting { .. }) {
        assert_eq!(Lifecycle::tick(s, now), Some(SOFT_RESET_NS));
        now = SOFT_RESET_NS;
        Lifecycle::tick(s, now);
    }
    assert_eq!(s.state, State::Streaming);
}

fn writes(bus: &Bus) -> Vec<(u16, u8)> {
    let mut out = Vec::new();
    for transfer in bus.mock.transfers() {
        let is_read = transfer.ops.iter().any(|op| matches!(op, MockOp::Read(_)));
        if is_read {
            continue;
        }
        for op in &transfer.ops {
            let MockOp::Write(bytes) = op else {
                panic!("unexpected op {op:?}");
            };
            assert_eq!(bytes.len(), 3, "every register write is one register");
            out.push((u16::from_be_bytes([bytes[0], bytes[1]]), bytes[2]));
        }
    }
    out
}

fn clear(bus: &Bus) {
    bus.mock.clear_log();
}

/// Exact Linux v7.3.5 `drivers/media/i2c/ov4689.c:161-256` `ov4689_2688x1520_regs`
/// (omitting `0x0103` written separately by `issue_reset`).
const COMMON_EXPECTED: &[(u16, u8)] = &[
    (0x3000, 0x20),
    (0x3021, 0x03),
    (0x3503, 0x04),
    (0x3603, 0x40),
    (0x3604, 0x02),
    (0x3609, 0x12),
    (0x360c, 0x08),
    (0x360f, 0xe5),
    (0x3608, 0x8f),
    (0x3611, 0x00),
    (0x3613, 0xf7),
    (0x3616, 0x58),
    (0x3619, 0x99),
    (0x361b, 0x60),
    (0x361e, 0x79),
    (0x3634, 0x10),
    (0x3635, 0x10),
    (0x3636, 0x15),
    (0x3646, 0x86),
    (0x364a, 0x0b),
    (0x3700, 0x17),
    (0x3701, 0x22),
    (0x3703, 0x10),
    (0x370a, 0x37),
    (0x3706, 0x63),
    (0x3709, 0x3c),
    (0x370c, 0x30),
    (0x3710, 0x24),
    (0x3720, 0x28),
    (0x3729, 0x7b),
    (0x372b, 0xbd),
    (0x372c, 0xbc),
    (0x372e, 0x52),
    (0x373c, 0x0e),
    (0x373e, 0x33),
    (0x3743, 0x10),
    (0x3744, 0x88),
    (0x3745, 0xc0),
    (0x374c, 0x00),
    (0x374e, 0x23),
    (0x3751, 0x7b),
    (0x3753, 0xbd),
    (0x3754, 0xbc),
    (0x3756, 0x52),
    (0x376b, 0x20),
    (0x3774, 0x51),
    (0x3776, 0xbd),
    (0x3777, 0xbd),
    (0x3781, 0x18),
    (0x3783, 0x25),
    (0x3798, 0x1b),
    (0x3819, 0x01),
    (0x3d85, 0x36),
    (0x3d8c, 0x71),
    (0x3d8d, 0xcb),
    (0x4001, 0x40),
    (0x401b, 0x00),
    (0x401d, 0x00),
    (0x401f, 0x00),
    (0x4500, 0x6c),
    (0x4503, 0x01),
    (0x4d00, 0x04),
    (0x4d01, 0x42),
    (0x4d02, 0xd1),
    (0x4d03, 0x93),
    (0x4d04, 0xf5),
    (0x4d05, 0xc1),
    (0x5050, 0x0c),
    (0x5501, 0x10),
    (0x5503, 0x0f),
];

const TIMING_EXPECTED: &[(u16, u8)] = &[
    (0x3800, 0x00),
    (0x3801, 0x08),
    (0x3802, 0x00),
    (0x3803, 0x08),
    (0x3804, 0x0a),
    (0x3805, 0x97),
    (0x3806, 0x05),
    (0x3807, 0xfb),
    (0x3808, 0x0a),
    (0x3809, 0x80),
    (0x380a, 0x05),
    (0x380b, 0xf0),
    (0x3810, 0x00),
    (0x3811, 0x08),
    (0x3812, 0x00),
    (0x3813, 0x04),
    (0x4601, 0xa7),
];

const BLC_ANCHOR_EXPECTED: &[(u16, u8)] = &[
    (0x4020, 0x00),
    (0x4021, 0x10),
    (0x4022, 0x07),
    (0x4023, 0xcf),
    (0x4024, 0x09),
    (0x4025, 0x60),
    (0x4026, 0x09),
    (0x4027, 0x6f),
];

fn start_prefix(mipi: u8) -> Vec<(u16, u8)> {
    let mut out = vec![
        (0x0100, 0x00),
        (0x0103, 0x01),
        (0x0100, 0x00),
        (0x4800, mipi),
    ];
    out.extend_from_slice(COMMON_EXPECTED);
    out.extend_from_slice(TIMING_EXPECTED);
    out.extend_from_slice(BLC_ANCHOR_EXPECTED);
    out
}

/// Scripted receiver for `post_values_at` and `post_values_for` tests.
struct ScriptedRx {
    answers: Mutex<VecDeque<Result<Option<FrameStarts>>>>,
}

impl lemnos_core::Router for ScriptedRx {
    fn call(
        &self,
        _device: u32,
        method: lemnos_core::MethodId,
        _args: &[u8],
        reply: &mut [u8],
    ) -> Result<usize> {
        if method.method == FRAME_STARTS_METHOD {
            let answer = self
                .answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(None))?;
            let mut writer = Writer::new(reply);
            Encode::encode(&answer, &mut writer)?;
            return Ok(writer.len());
        }
        let name = b"ov4688 10-0036";
        reply[..name.len()].copy_from_slice(name);
        Ok(name.len())
    }

    fn health(&self, _device: u32) -> Health {
        Health::Ok
    }
}

fn starts(count: u64) -> Result<Option<FrameStarts>> {
    Ok(Some(FrameStarts {
        count,
        latest_ns: count,
    }))
}

fn scripted_receiver(answers: Vec<Result<Option<FrameStarts>>>) -> Dev<dyn CameraReceiver> {
    // `program()` reads `frame_starts()` once before streaming to record `watch.before`.
    let mut queue = VecDeque::with_capacity(answers.len() + 1);
    queue.push_back(starts(0));
    queue.extend(answers);
    let rx: &'static ScriptedRx = Box::leak(Box::new(ScriptedRx {
        answers: Mutex::new(queue),
    }));
    lemnos_core::Bound::new(lemnos_core::LocalCaller::new(rx, 0, 0))
}

fn streaming_sensor(receiver: Option<Dev<dyn CameraReceiver>>) -> (Ov4688, Bus) {
    let bus = bus_with_id(CHIP_ID_EXPECTED);
    let mut s = <Ov4688 as Lifecycle>::start(
        Ov4688Needs {
            bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
            values: None,
            _receiver: receiver,
        },
        &Config::new(&[]),
    )
    .unwrap();
    s.select_mode(0).unwrap();
    start_up(&mut s);
    clear(&bus);
    (s, bus)
}

fn exposure_post(identity: u64) -> FrameValues {
    FrameValues {
        identity,
        controls: Controls {
            exposure: Some(200 << EXPOSURE_FRACTION_BITS),
            ..Controls::default()
        },
    }
}

/// Atomic receiver used for silence-watch and zero-alloc steady-state tests.
const COUNTING: u8 = 0;
const UNKNOWN: u8 = 1;
const UNSUPPORTED: u8 = 2;
const LOST: u8 = 3;

struct LiveRx {
    count: AtomicU64,
    mode: AtomicU8,
    failing: AtomicBool,
}

impl lemnos_core::Router for LiveRx {
    fn call(
        &self,
        _device: u32,
        method: lemnos_core::MethodId,
        _args: &[u8],
        reply: &mut [u8],
    ) -> Result<usize> {
        if method.method == FRAME_STARTS_METHOD {
            let answer = match self.mode.load(Ordering::SeqCst) {
                COUNTING => {
                    let count = self.count.load(Ordering::SeqCst);
                    Some(FrameStarts {
                        count,
                        latest_ns: count,
                    })
                }
                UNKNOWN => None,
                UNSUPPORTED => return Err(Status::NOT_SUPPORTED),
                _ => return Err(Status::NO_DEVICE),
            };
            let mut writer = Writer::new(reply);
            Encode::encode(&answer, &mut writer)?;
            return Ok(writer.len());
        }
        let name = b"ov4688 10-0036";
        reply[..name.len()].copy_from_slice(name);
        Ok(name.len())
    }

    fn health(&self, _device: u32) -> Health {
        if self.failing.load(Ordering::SeqCst) {
            Health::Failed("receiver failing")
        } else {
            Health::Ok
        }
    }
}

struct RingEnd(Harness);

impl StreamEndpoint for RingEnd {
    type Error = ErrorKind;

    fn buffer_count(&self) -> u32 {
        0
    }

    fn buffer_kind(&self) -> BufferKind {
        BufferKind::Plain
    }

    fn publish(&mut self, _frame: StreamFrame) -> core::result::Result<(), ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn next_buffer(&mut self) -> core::result::Result<Option<u32>, ErrorKind> {
        Ok(None)
    }

    fn next_job(&mut self, out: &mut [u8]) -> core::result::Result<Option<usize>, ErrorKind> {
        self.0.pop_job(out).map_err(|_| ErrorKind::InvalidInput)
    }

    fn write(&mut self, _: u32, _: usize, _: &[u8]) -> core::result::Result<bool, ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn read(&mut self, _: u32, _: usize, _: &mut [u8]) -> core::result::Result<bool, ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn buffer_handle(&self, _: u32) -> core::result::Result<Option<BufferHandle<'_>>, ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn fault_consumer(&mut self) -> core::result::Result<(), ErrorKind> {
        Ok(())
    }

    fn buffer_current(&self, _: u32) -> core::result::Result<bool, ErrorKind> {
        Ok(true)
    }
}

#[test]
fn check_config_accepts_valid_and_rejects_bad_keys_and_addresses() {
    for address in [0x36, 0x10, 0x3d, 0x08, 0x77] {
        let ok = [
            ("address", ConfigValue::Int(address)),
            ("continuous_clock", ConfigValue::Bool(true)),
        ];
        assert!(
            <Ov4688 as Lifecycle>::check_config(&Config::new(&ok)).is_ok(),
            "address {address:#04x} should be valid"
        );
    }

    let err = <Ov4688 as Lifecycle>::check_config(&Config::new(&[("bogus", ConfigValue::Int(1))]))
        .unwrap_err();
    assert_eq!(err.key, "bogus");

    for address in [0x07, 0x78] {
        let entries = [("address", ConfigValue::Int(address))];
        let err = <Ov4688 as Lifecycle>::check_config(&Config::new(&entries)).unwrap_err();
        assert_eq!(err.key, "address");
    }
}

#[test]
fn bind_accepts_only_0x4688_and_rejects_other_ids_and_absent_bus() {
    // 0x4688 binds cleanly without writing any register.
    let ok_bus = bus_with_id(0x4688);
    let (bound, reasons) = bind_saying(&ok_bus);
    assert!(bound.is_ok());
    assert!(reasons.is_empty());
    assert!(writes(&ok_bus).is_empty());

    // Any other chip ID is refused as Failed / NOT_SUPPORTED.
    for wrong_id in [0x4689u16, 0x9281, 0x9782, 0x0000, 0xffff] {
        let bad_bus = bus_with_id(wrong_id);
        let (res, reasons) = bind_saying(&bad_bus);
        assert_eq!(res.err(), Some(Status::NOT_SUPPORTED), "id {wrong_id:#06x}");
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].0, RefusalKind::Failed);
        assert!(reasons[0].1.contains("0x4688"));
        assert!(writes(&bad_bus).is_empty());
    }

    // No ACK is refused as Absent / NO_DEVICE.
    let absent = bus_with_id(0x4688);
    absent.down.store(true, Ordering::SeqCst);
    let (res, reasons) = bind_saying(&absent);
    assert_eq!(res.err(), Some(Status::NO_DEVICE));
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons[0].0, RefusalKind::Absent);
}

#[test]
fn sensor_info_and_both_modes_report_bggr_and_exact_timing() {
    let (mut s, _) = sensor();
    let info = s.info().unwrap();
    assert_eq!(info.modes, 2);
    assert_eq!(info.array_width, 2720);
    assert_eq!(info.array_height, 1536);
    assert_eq!(info.test_patterns, 4);
    assert_eq!(info.embedded_data, EmbeddedData::None);
    assert_eq!(s.mode(2), Err(Status::NOT_FOUND));

    let expected = [
        // (hts_pixels, line_time_ps, max_fps_milli, readout_ps)
        (10_296u32, 21_450_000u32, 30_000u32, 32_604_000_000u64),
        (3_432u32, 7_150_000u32, 90_000u32, 10_868_000_000u64),
    ];

    for (i, &(hts_pixels, line_time_ps, max_fps_milli, readout_ps)) in expected.iter().enumerate() {
        let m = s.mode(i as u16).unwrap();
        assert_eq!(m.bayer, BayerOrder::Bggr, "mode {i} must be BGGR");
        assert_eq!(
            m.link,
            LinkConfig {
                lanes: 4,
                virtual_channel: 0,
                data_type: 0x2b,
                bit_depth: 10,
                continuous_clock: false,
                width: 2688,
                height: 1520,
                pixel_rate_hz: 480_000_000,
                link_rate_mbps: 1008,
            },
            "mode {i} link"
        );
        assert_eq!(m.line_time_ps, line_time_ps, "mode {i} line_time_ps");
        assert_eq!(m.line_length, hts_pixels, "mode {i} line_length");
        assert_eq!(m.max_fps_milli, max_fps_milli, "mode {i} max_fps_milli");
        assert_eq!(m.readout_ps, readout_ps, "mode {i} readout_ps");
        assert_eq!(m.frame_offset_ps, 0, "mode {i} rolling shutter offset 0");
        assert_eq!(m.frame_length_min, 1554);
        assert_eq!(m.frame_length_max, 0x7fff);
        assert_eq!(m.exposure_min, 64);
        assert_eq!(m.exposure_margin, 4);
        assert_eq!(m.exposure_fraction_bits, 4);
        assert_eq!(
            m.analogue_gain,
            GainRange {
                min: 128,
                max: 2047,
                unity: 128,
                step: 1,
                law: GainLaw::Linear,
            }
        );
        assert_eq!(
            m.digital_gain,
            GainRange {
                min: 1,
                max: 0x7fff,
                unity: 0x800,
                step: 1,
                law: GainLaw::Linear,
            }
        );
        assert_eq!(
            m.crop,
            Rect {
                x: 16,
                y: 8,
                width: 2688,
                height: 1520,
            }
        );
        assert_eq!((m.binning_x, m.binning_y), (1, 1));
        assert_eq!(m.black_level, 64);
        assert_eq!(m.drop_frames, 0);
        assert_eq!(
            (m.exposure_delay, m.gain_delay, m.frame_length_delay),
            (2, 2, 2)
        );
    }
}

#[test]
fn full_start_sequences_for_both_modes_match_linux_ov4689() {
    // Mode 0: 2688x1520 @ 30 fps (HTS reg = 2574 = 0x0a0e, gated clock).
    let (mut s0, bus0) = sensor();
    s0.select_mode(0).unwrap();
    start_up(&mut s0);
    let mut expected0 = start_prefix(0x20);
    expected0.extend_from_slice(&[
        // Default unflipped: VFLIP = 0x00, HFLIP = 0x06 (inverted polarity).
        (FORMAT1, 0x00),
        (FORMAT2, 0x06),
        // HTS = 10296 / 4 = 2574 (0x0a0e), VTS = 1554 (0x0612).
        (LINE_LENGTH, 0x0a),
        (LINE_LENGTH + 1, 0x0e),
        (FRAME_LENGTH, 0x06),
        (FRAME_LENGTH + 1, 0x12),
        // Default exposure = 1536 << 4 = 0x006000.
        (EXPOSURE, 0x00),
        (EXPOSURE + 1, 0x60),
        (EXPOSURE + 2, 0x00),
        // Default analogue gain = 128 -> physical 0x0080.
        (ANALOGUE_GAIN, 0x00),
        (ANALOGUE_GAIN + 1, 0x80),
        // Default digital gain = 0x0800.
        (DIGITAL_GAIN, 0x08),
        (DIGITAL_GAIN + 1, 0x00),
        // Test pattern off, streaming on.
        (TEST_PATTERN, 0x00),
        (MODE_SELECT, STREAMING),
    ]);
    let w0 = writes(&bus0);
    assert_eq!(w0, expected0);
    // OTP power-up read/load regs are present, OTP_PROGRAM (0x3d80) is never written.
    assert!(w0.contains(&(0x3d85, 0x36)));
    assert!(w0.contains(&(0x3d8c, 0x71)));
    assert!(w0.contains(&(0x3d8d, 0xcb)));
    assert!(!w0.iter().any(|(r, _)| *r == OTP_PROGRAM));

    // Mode 1: 2688x1520 @ 90 fps (HTS reg = 858 = 0x035a, continuous clock).
    let bus1 = bus_with_id(CHIP_ID_EXPECTED);
    let mut s1 = sensor_on(&bus1, &[("continuous_clock", ConfigValue::Bool(true))]);
    s1.select_mode(1).unwrap();
    start_up(&mut s1);
    let mut expected1 = start_prefix(0x00);
    expected1.extend_from_slice(&[
        (FORMAT1, 0x00),
        (FORMAT2, 0x06),
        (LINE_LENGTH, 0x03),
        (LINE_LENGTH + 1, 0x5a),
        (FRAME_LENGTH, 0x06),
        (FRAME_LENGTH + 1, 0x12),
        (EXPOSURE, 0x00),
        (EXPOSURE + 1, 0x60),
        (EXPOSURE + 2, 0x00),
        (ANALOGUE_GAIN, 0x00),
        (ANALOGUE_GAIN + 1, 0x80),
        (DIGITAL_GAIN, 0x08),
        (DIGITAL_GAIN + 1, 0x00),
        (TEST_PATTERN, 0x00),
        (MODE_SELECT, STREAMING),
    ]);
    let w1 = writes(&bus1);
    assert_eq!(w1, expected1);
    assert!(!w1.iter().any(|(r, _)| *r == OTP_PROGRAM));
}

#[test]
fn map_analogue_gain_matches_linux_four_segment_table_exhaustively() {
    // Reference implementation matching Linux v7.3.5 `ov4689_gain_ranges` / `ov4689_map_gain`.
    fn reference(logical: u32) -> u16 {
        let g = logical.min(2047);
        let (off, div, lo, hi) = if g <= 255 {
            (0, 1, 0, 255)
        } else if g <= 511 {
            (252, 2, 376, 504)
        } else if g <= 1023 {
            (758, 4, 884, 1012)
        } else {
            (1788, 8, 1912, 2047)
        };
        (off + g / div).clamp(lo, hi) as u16
    }

    // Check every single value in 0..=2047 plus clamping above 2047.
    let mut prev = 0u16;
    for logical in 0u32..=2047 {
        let got = map_analogue_gain(logical);
        let want = reference(logical);
        assert_eq!(got, want, "logical={logical}");
        assert!(
            got >= prev,
            "must be monotonic at logical={logical}: {got} < {prev}"
        );
        prev = got;
    }

    // Segment boundary checks.
    assert_eq!(map_analogue_gain(0), 0);
    assert_eq!(map_analogue_gain(128), 128);
    assert_eq!(map_analogue_gain(255), 255);
    assert_eq!(map_analogue_gain(256), 380);
    assert_eq!(map_analogue_gain(504), 504);
    assert_eq!(map_analogue_gain(506), 504); // clamped to segment 1 physical_max = 504
    assert_eq!(map_analogue_gain(511), 504);
    assert_eq!(map_analogue_gain(512), 886);
    assert_eq!(map_analogue_gain(1016), 1012);
    assert_eq!(map_analogue_gain(1020), 1012); // clamped to segment 2 physical_max = 1012
    assert_eq!(map_analogue_gain(1023), 1012);
    assert_eq!(map_analogue_gain(1024), 1916);
    assert_eq!(map_analogue_gain(2047), 2043);
    // Out-of-range logical values clamp to logical = 2047 -> 2043.
    assert_eq!(map_analogue_gain(2048), 2043);
    assert_eq!(map_analogue_gain(u32::MAX), 2043);
}

#[test]
fn otp_program_write_is_always_refused_with_invalid_argument() {
    let mut bus = bus_with_id(CHIP_ID_EXPECTED);
    assert_eq!(
        chip::write(&mut bus, ADDR, OTP_PROGRAM, 0x01),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        chip::write(&mut bus, ADDR, OTP_PROGRAM, 0x00),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(writes(&bus).is_empty());

    // Non-0x3d80 OTP power-up read/load config registers remain writable.
    assert_eq!(chip::write(&mut bus, ADDR, 0x3d85, 0x36), Ok(()));
    assert_eq!(writes(&bus), vec![(0x3d85, 0x36)]);

    #[cfg(feature = "async")]
    {
        let mut async_mock = MockI2c::new()
            .with_target(ADDR, AddressWidth::Bits16)
            .with_pending_polls(1);
        let res =
            lemnos_hal::mock::block_on(chip::write_async(&mut async_mock, ADDR, OTP_PROGRAM, 0x01));
        assert_eq!(res, Err(Status::INVALID_ARGUMENT));
        assert!(async_mock.transfers().is_empty());
    }
}

#[test]
fn controls_clamp_map_gain_support_digital_gain_and_pull_exposure_on_shortening() {
    let (mut s, bus) = sensor();
    s.select_mode(0).unwrap();
    start_up(&mut s);

    // Lengthen VTS first so we can verify shortening pulls exposure down before writing VTS.
    s.set_controls(Controls {
        frame_length: Some(2500),
        exposure: Some(2400 << 4),
        analogue_gain: Some(512), // 4.0x logical -> physical 886 = 0x0376
        digital_gain: Some(0x1000),
    })
    .unwrap();
    clear(&bus);

    // Verify mapped physical analogue gain and digital gain registers written above.
    s.set_controls(Controls {
        analogue_gain: Some(1024), // 8.0x logical -> physical 1916 = 0x077c
        digital_gain: Some(0x1234),
        ..Controls::default()
    })
    .unwrap();
    assert_eq!(
        writes(&bus),
        vec![
            (ANALOGUE_GAIN, 0x07),
            (ANALOGUE_GAIN + 1, 0x7c),
            (DIGITAL_GAIN, 0x12),
            (DIGITAL_GAIN + 1, 0x34),
        ]
    );

    // Out-of-range values clamp, digital gain clamps to 1..=0x7fff, and shortening VTS pulls
    // exposure down BEFORE writing FRAME_LENGTH.
    clear(&bus);
    s.set_controls(Controls {
        exposure: Some(u32::MAX),
        analogue_gain: Some(10),
        digital_gain: Some(0),
        frame_length: Some(100),
    })
    .unwrap();
    let in_force = s.in_force().unwrap();
    assert_eq!(in_force.frame_length, Some(1554));
    assert_eq!(in_force.analogue_gain, Some(128));
    assert_eq!(in_force.exposure_lines, Some(1554 - 4));
    assert_eq!(
        in_force.clamped,
        CLAMP_FRAME_LENGTH | CLAMP_ANALOGUE_GAIN | CLAMP_EXPOSURE
    );

    let w = writes(&bus);
    let exp_pos = w.iter().position(|(r, _)| *r == EXPOSURE).unwrap();
    let vts_pos = w.iter().position(|(r, _)| *r == FRAME_LENGTH).unwrap();
    assert!(
        exp_pos < vts_pos,
        "exposure must be written before shortened frame_length"
    );
    assert!(w.contains(&(DIGITAL_GAIN, 0x00)));
    assert!(w.contains(&(DIGITAL_GAIN + 1, 0x01)));

    // Upper clamp of digital gain to 0x7fff.
    clear(&bus);
    s.set_controls(Controls {
        digital_gain: Some(u32::MAX),
        ..Controls::default()
    })
    .unwrap();
    assert_eq!(
        writes(&bus),
        vec![(DIGITAL_GAIN, 0x7f), (DIGITAL_GAIN + 1, 0xff)]
    );
}

#[test]
fn group_hold_wraps_post_values_including_digital_gain_and_closes_on_error() {
    let (mut s, bus) = streaming_sensor(None);

    s.post_values(FrameValues {
        identity: 7,
        controls: Controls {
            exposure: Some(300 << 4),
            analogue_gain: Some(256), // 2.0x -> physical 380 = 0x017c
            digital_gain: Some(0x0c00),
            frame_length: Some(2000),
        },
    })
    .unwrap();
    assert_eq!(
        writes(&bus),
        vec![
            (GROUP_ACCESS, GROUP_HOLD_START),
            (0x380e, 0x07),
            (0x380f, 0xd0),
            (0x3500, 0x00),
            (0x3501, 0x12),
            (0x3502, 0xc0),
            (0x3508, 0x01),
            (0x3509, 0x7c),
            (0x352a, 0x0c),
            (0x352b, 0x00),
            (GROUP_ACCESS, GROUP_HOLD_END),
            (GROUP_ACCESS, GROUP_LAUNCH),
        ]
    );
    assert_eq!(s.applied().unwrap().unwrap().identity, 7);

    // Bus error mid-group closes the group (GROUP_HOLD_END), does NOT launch, and starts recovery.
    clear(&bus);
    bus.fail_at.store(3, Ordering::SeqCst);
    assert_eq!(
        s.post_values(FrameValues {
            identity: 8,
            controls: Controls {
                exposure: Some(400 << 4),
                ..Controls::default()
            },
        }),
        Err(Status::IO)
    );
    let w = writes(&bus);
    assert_eq!(w.first(), Some(&(GROUP_ACCESS, GROUP_HOLD_START)));
    assert_eq!(w.last(), Some(&(GROUP_ACCESS, GROUP_HOLD_END)));
    assert!(!w.contains(&(GROUP_ACCESS, GROUP_LAUNCH)));
    assert!(matches!(s.state, State::Recovering { attempt: 0, .. }));
}

#[test]
fn flips_have_inverted_hflip_polarity_preserve_bggr_and_test_patterns_match_linux() {
    let (mut s, bus) = sensor();
    s.select_mode(0).unwrap();

    // All 4 flip combinations: FORMAT1 = 0x3820 (VFLIP), FORMAT2 = 0x3821 (inverted HFLIP).
    let cases = [
        (false, false, 0x00u8, 0x06u8),
        (true, false, 0x00u8, 0x00u8),
        (false, true, 0x06u8, 0x06u8),
        (true, true, 0x06u8, 0x00u8),
    ];
    for (hflip, vflip, want_f1, want_f2) in cases {
        clear(&bus);
        assert_eq!(s.set_flips(hflip, vflip), Ok(BayerOrder::Bggr));
        assert_eq!(
            writes(&bus),
            vec![(FORMAT1, want_f1), (FORMAT2, want_f2)],
            "hflip={hflip} vflip={vflip}"
        );
    }

    // Test patterns 0..=4 accepted, 5 rejected.
    let expected = [0x00u8, 0x80, 0x81, 0x82, 0x83];
    for (code, &reg) in expected.iter().enumerate() {
        clear(&bus);
        s.set_test_pattern(code as u16).unwrap();
        assert_eq!(writes(&bus), vec![(TEST_PATTERN, reg)]);
    }
    assert_eq!(s.set_test_pattern(5), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn post_values_at_setters_and_post_values_for_land_on_expected_frames() {
    let (mut s, bus) = streaming_sensor(Some(scripted_receiver(vec![
        // post_values_at in frame 4 (count = 5) -> lands on frame 6.
        starts(5),
        starts(5),
        // set_exposure in frame 5 (count = 6) -> lands on frame 7.
        starts(6),
        starts(6),
        // set_analogue_gain in frame 6 -> lands on frame 8.
        starts(7),
        starts(7),
        // set_frame_length in frame 7 -> lands on frame 9.
        starts(8),
        starts(8),
        // post_values_at with digital_gain in frame 8 -> lands on frame 10.
        starts(9),
        starts(9),
    ])));

    let l1 = s.post_values_at(exposure_post(1)).unwrap();
    assert_eq!(l1.exposure, Some(6));
    assert_eq!(l1.latest, 6);
    assert_eq!(s.applied_landing().unwrap().unwrap().landing, l1);

    let l2 = s.set_exposure(250).unwrap();
    assert_eq!(l2.exposure, Some(7));
    let l3 = s.set_analogue_gain(256).unwrap();
    assert_eq!(l3.analogue_gain, Some(8));
    let l4 = s.set_frame_length(2000).unwrap();
    assert_eq!(l4.frame_length, Some(9));
    let l5 = s
        .post_values_at(FrameValues {
            identity: 5,
            controls: Controls {
                digital_gain: Some(0x1000),
                ..Controls::default()
            },
        })
        .unwrap();
    assert_eq!(l5.digital_gain, Some(10));
    assert_eq!(l5.latest, 10);
    assert!(!writes(&bus).is_empty());

    // post_values_for held until write frame 6 (for target frame 8).
    let (mut s2, bus2) = streaming_sensor(Some(scripted_receiver(vec![
        // post_values_for(8): frame 4 in progress.
        starts(5),
        // tick in frame 5: still held.
        starts(6),
        starts(6),
        // tick in frame 6: due and written!
        starts(7),
        starts(7),
        starts(7),
        starts(7),
    ])));
    let planned = s2.post_values_for(8, exposure_post(42)).unwrap();
    assert_eq!(planned.latest, 8);
    assert!(writes(&bus2).is_empty());

    let mut now = 100 * MS;
    let due = Lifecycle::tick(&mut s2, now).unwrap();
    assert_eq!(due, now + s2.held_poll_ns());
    assert!(writes(&bus2).is_empty());

    now += 10 * MS;
    Lifecycle::tick(&mut s2, now);
    let applied = s2.applied_landing().unwrap().unwrap();
    assert_eq!(applied.values.identity, 42);
    assert_eq!(applied.landing.latest, 8);
    assert!(s2.held.is_empty());

    // Too-late frame is refused.
    let (mut s3, bus3) = streaming_sensor(Some(scripted_receiver(vec![starts(8)])));
    assert_eq!(
        s3.post_values_for(8, exposure_post(99)),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(writes(&bus3).is_empty());
}

#[test]
fn silence_watch_backoff_and_recovery_keep_settings_and_cap_at_8s() {
    let rx: &'static LiveRx = Box::leak(Box::new(LiveRx {
        count: AtomicU64::new(0),
        mode: AtomicU8::new(COUNTING),
        failing: AtomicBool::new(false),
    }));
    let receiver: Dev<dyn CameraReceiver> =
        lemnos_core::Bound::new(lemnos_core::LocalCaller::new(rx, 0, 0));
    let bus = bus_with_id(CHIP_ID_EXPECTED);
    let mut s = <Ov4688 as Lifecycle>::start(
        Ov4688Needs {
            bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
            values: None,
            _receiver: Some(receiver),
        },
        &Config::new(&[]),
    )
    .unwrap();
    s.select_mode(0).unwrap(); // 2688x1520 @ 30 fps, default VTS = 1554.
    start_up(&mut s);

    // Frames advance normally -> stays streaming.
    let mut now = POWER_UP_NS + SOFT_RESET_NS;
    for _ in 0..5 {
        now += W;
        rx.count.fetch_add(1, Ordering::SeqCst);
        Lifecycle::tick(&mut s, now);
        assert_eq!(s.state, State::Streaming);
    }

    // Freeze count for 3 watches (300 ms > 250 ms floor) -> triggers silent recovery.
    for _ in 0..3 {
        now += W;
        Lifecycle::tick(&mut s, now);
    }
    assert!(matches!(s.state, State::Recovering { attempt: 0, .. }));
    assert_eq!(
        Driver::health(&s),
        Health::Failed("no frame start: restarting the sensor")
    );
    assert_eq!(
        Driver::figures(&s).iter().collect::<Vec<_>>(),
        vec![("silent_ms", 300), ("frame_length", 1554)]
    );

    // Backoff schedule doubles from 250 ms and caps at 8 s when bus stays down.
    bus.down.store(true, Ordering::SeqCst);
    let expected_delays = [
        250 * MS,
        500 * MS,
        1_000 * MS,
        2_000 * MS,
        4_000 * MS,
        8_000 * MS,
        8_000 * MS,
    ];
    let mut due = Lifecycle::tick(&mut s, now).unwrap();
    assert_eq!(due, now + expected_delays[0]);
    for &delay in &expected_delays[1..] {
        now = due;
        due = Lifecycle::tick(&mut s, now).unwrap();
        assert_eq!(due, now + delay, "backoff delay mismatch");
    }

    // Bus comes back -> resets, settles 5 ms, reprograms, and resumes streaming.
    bus.down.store(false, Ordering::SeqCst);
    clear(&bus);
    now = due;
    let settle = Lifecycle::tick(&mut s, now).unwrap();
    assert_eq!(settle, now + SOFT_RESET_NS);
    now = settle;
    Lifecycle::tick(&mut s, now);
    assert_eq!(s.state, State::Streaming);
    let w = writes(&bus);
    assert_eq!(
        w[..2],
        [(MODE_SELECT, STANDBY), (SOFT_RESET, SOFT_RESET_CMD)]
    );
    assert_eq!(w.last(), Some(&(MODE_SELECT, STREAMING)));

    // Lost receiver stops sensor cleanly.
    rx.mode.store(LOST, Ordering::SeqCst);
    now += W;
    assert_eq!(Lifecycle::tick(&mut s, now), None);
    assert_eq!(s.state, State::Stopped);
}

#[test]
fn resume_record_caller_gone_and_describe_work() {
    let (mut s, bus) = sensor();
    let mut desc = Description::new();
    Lifecycle::describe(&s, &mut desc);
    assert!(desc.items().any(|i| i.name == "start"));
    assert!(desc.items().any(|i| i.name == "exposure"));
    assert!(desc.items().any(|i| i.name == "analogue_gain"));
    assert!(desc.items().any(|i| i.name == "frame_length"));

    s.select_mode(1).unwrap();
    s.set_controls(Controls {
        digital_gain: Some(0x1000),
        ..Controls::default()
    })
    .unwrap();
    s.set_flips(true, false).unwrap();
    s.set_test_pattern(3).unwrap();
    Lifecycle::caller(&mut s, CallerId(9));
    start_up(&mut s);

    // Resume record round-trips mode, digital gain, flips, test pattern, streaming state, and owner.
    let record = Lifecycle::resume_record(&s).unwrap();
    let bus2 = bus_with_id(CHIP_ID_EXPECTED);
    let mut restored = sensor_on(&bus2, &[]);
    assert!(Lifecycle::resume(&mut restored, &record));
    assert!(matches!(
        restored.state,
        State::Resetting { recovery: None, .. }
    ));
    let settle = Lifecycle::tick(&mut restored, 0).unwrap();
    assert_eq!(settle, SOFT_RESET_NS);
    Lifecycle::tick(&mut restored, settle);
    assert_eq!(restored.state, State::Streaming);
    assert_eq!(restored.selected().unwrap(), Some(1));
    let w2 = writes(&bus2);
    assert!(w2.contains(&(FORMAT1, 0x00)));
    assert!(w2.contains(&(FORMAT2, 0x00))); // hflip=true -> 0x00
    assert!(w2.contains(&(DIGITAL_GAIN, 0x10)));
    assert!(w2.contains(&(DIGITAL_GAIN + 1, 0x00)));
    assert!(w2.contains(&(TEST_PATTERN, 0x82)));

    // Invalid resume record is rejected cleanly.
    let bad = ResumeRecord::new(&[0u8; 4]).unwrap();
    let mut fresh = sensor_on(&bus2, &[]);
    assert!(!Lifecycle::resume(&mut fresh, &bad));

    // Owner departure stops the sensor.
    clear(&bus);
    Lifecycle::caller_gone(&mut s, CallerId(9));
    assert_eq!(s.state, State::Stopped);
    assert_eq!(writes(&bus), vec![(MODE_SELECT, STANDBY)]);
}

#[test]
fn values_ring_applies_latest_job_and_steady_state_allocates_nothing() {
    let rx: &'static LiveRx = Box::leak(Box::new(LiveRx {
        count: AtomicU64::new(10),
        mode: AtomicU8::new(COUNTING),
        failing: AtomicBool::new(false),
    }));
    let receiver: Dev<dyn CameraReceiver> =
        lemnos_core::Bound::new(lemnos_core::LocalCaller::new(rx, 0, 0));
    let bus = bus_with_id(CHIP_ID_EXPECTED);
    let layout = Layout::new(1, 64, 8, 64).unwrap();
    let (producer, mut jobs) = Harness::new(layout, true, false).unwrap();

    let mut s = <Ov4688 as Lifecycle>::start(
        Ov4688Needs {
            bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
            values: Some(lemnos_core::Held::boxed(Box::new(RingEnd(producer)))),
            _receiver: Some(receiver),
        },
        &Config::new(&[]),
    )
    .unwrap();
    s.select_mode(0).unwrap();
    start_up(&mut s);

    // Push a job onto the ring and verify tick applies it under group hold.
    let mut encoded = [0u8; JOB_BYTES];
    let mut w = Writer::new(&mut encoded);
    Encode::encode(
        &FrameValues {
            identity: 55,
            controls: Controls {
                exposure: Some(120 << 4),
                analogue_gain: Some(256),
                digital_gain: Some(0x0c00),
                frame_length: None,
            },
        },
        &mut w,
    )
    .unwrap();
    let len = w.len();
    assert!(jobs.jobs().post(&encoded[..len]).unwrap());

    let mut now = POWER_UP_NS + SOFT_RESET_NS;
    Lifecycle::tick(&mut s, now);
    assert_eq!(s.applied().unwrap().unwrap().identity, 55);

    // Disable mock I2C logging so test-fixture Vec growth is not counted, then prove zero
    // allocations across all steady-state daemon operations.
    bus.mock.set_logging(false);
    let (_, allocs) = allocations(|| {
        for step in 1u64..=10 {
            rx.count.fetch_add(1, Ordering::SeqCst);
            now += VALUES_POLL_NS;
            let _ = Lifecycle::tick(&mut s, now);
            let _ = s.post_values(FrameValues {
                identity: step,
                controls: Controls {
                    exposure: Some((150 + step as u32) << 4),
                    analogue_gain: Some(384),
                    digital_gain: Some(0x0900),
                    frame_length: Some(1800),
                },
            });
            let _ = s.post_values_at(FrameValues {
                identity: 100 + step,
                controls: Controls {
                    exposure: Some(200 << 4),
                    ..Controls::default()
                },
            });
            let target = rx.count.load(Ordering::SeqCst) + 4;
            let _ = s.post_values_for(target, exposure_post(200 + step));
            let _ = s.set_controls(Controls {
                analogue_gain: Some(512),
                digital_gain: Some(0x0a00),
                ..Controls::default()
            });
            let _ = s.set_exposure(180);
            let _ = s.set_analogue_gain(256);
            let _ = s.set_frame_length(1600);
            let _ = s.set_flips(step % 2 == 0, false);
            let _ = s.set_test_pattern(0);
            let _ = s.in_force();
            let _ = s.applied_landing();
            let _ = Driver::health(&s);
            let _ = Driver::figures(&s);
        }
    });
    assert_eq!(
        allocs, 0,
        "steady-state daemon operations must not allocate"
    );
}
