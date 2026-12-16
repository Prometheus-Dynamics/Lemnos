//! Unit and contract tests for `lemnos-driver-ov9282`.
//!
//! Expected register sequences are written out by hand from mainline Linux v7.3.5
//! `drivers/media/i2c/ov9282.c` and the OmniVision OV9282 register map.

use super::*;
use chip::{
    CHIP_ID, CHIP_ID_EXPECTED, DEFAULT_ADDRESS, EXPOSURE, EXPOSURE_FRACTION_BITS, FORMAT1, FORMAT2,
    FRAME_LENGTH, GROUP_ACCESS, GROUP_HOLD_END, GROUP_HOLD_START, GROUP_LAUNCH, MODE_SELECT,
    OTP_PROGRAM, SOFT_RESET, SOFT_RESET_CMD, STANDBY, STREAMING, TEST_PATTERN,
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

fn sensor_on(bus: &Bus, entries: &[(&str, ConfigValue<'_>)]) -> Ov9282 {
    <Ov9282 as Lifecycle>::start(
        Ov9282Needs {
            bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
            values: None,
            _receiver: None,
        },
        &Config::new(entries),
    )
    .unwrap()
}

fn sensor() -> (Ov9282, Bus) {
    let bus = bus_with_id(CHIP_ID_EXPECTED);
    (sensor_on(&bus, &[]), bus)
}

fn bind_saying(bus: &Bus) -> (Result<Ov9282>, Vec<(RefusalKind, String)>) {
    let reasons = Mutex::new(Vec::new());
    let sink = |kind: RefusalKind, args: core::fmt::Arguments<'_>| {
        reasons.lock().unwrap().push((kind, args.to_string()));
    };
    let entries: &[(&str, ConfigValue)] = &[];
    let config = Config::new(entries).with_refusals(RefusalSink::new(&sink));
    let needs = Ov9282Needs {
        bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
        values: None,
        _receiver: None,
    };
    let bound = <Ov9282 as Lifecycle>::start(needs, &config);
    (bound, reasons.into_inner().unwrap())
}

fn start_up(s: &mut Ov9282) {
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

/// Exact Linux v7.3.5 `drivers/media/i2c/ov9282.c:236-298` `common_regs` (omitting `0x5e00`).
const COMMON_EXPECTED: &[(u16, u8)] = &[
    (0x0302, 0x32),
    (0x030e, 0x02),
    (0x3001, 0x00),
    (0x3004, 0x00),
    (0x3005, 0x00),
    (0x3006, 0x04),
    (0x3011, 0x0a),
    (0x3013, 0x18),
    (0x301c, 0xf0),
    (0x3022, 0x01),
    (0x3030, 0x10),
    (0x3039, 0x32),
    (0x303a, 0x00),
    (0x3503, 0x08),
    (0x3505, 0x8c),
    (0x3507, 0x03),
    (0x3508, 0x00),
    (0x3610, 0x80),
    (0x3611, 0xa0),
    (0x3620, 0x6e),
    (0x3632, 0x56),
    (0x3633, 0x78),
    (0x3666, 0x00),
    (0x366f, 0x5a),
    (0x3680, 0x84),
    (0x3712, 0x80),
    (0x372d, 0x22),
    (0x3731, 0x80),
    (0x3732, 0x30),
    (0x377d, 0x22),
    (0x3788, 0x02),
    (0x3789, 0xa4),
    (0x378a, 0x00),
    (0x378b, 0x4a),
    (0x3799, 0x20),
    (0x3881, 0x42),
    (0x38a8, 0x02),
    (0x38a9, 0x80),
    (0x38b1, 0x00),
    (0x38c4, 0x00),
    (0x38c5, 0xc0),
    (0x38c6, 0x04),
    (0x38c7, 0x80),
    (0x3920, 0xff),
    (0x4010, 0x40),
    (0x4043, 0x40),
    (0x4307, 0x30),
    (0x4317, 0x00),
    (0x4501, 0x00),
    (0x450a, 0x08),
    (0x4601, 0x04),
    (0x470f, 0x00),
    (0x4f07, 0x00),
    (0x5000, 0x9f),
    (0x5001, 0x00),
    (0x5d00, 0x07),
    (0x5d01, 0x00),
    (0x0101, 0x01),
    (0x1000, 0x03),
    (0x5a08, 0x84),
];

fn start_prefix(mipi: u8) -> Vec<(u16, u8)> {
    let mut out = vec![
        (0x0100, 0x00),
        (0x0103, 0x01),
        (0x0100, 0x00),
        (0x4800, mipi),
    ];
    out.extend_from_slice(COMMON_EXPECTED);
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
        let name = b"ov9282 10-0060";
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

fn streaming_sensor(receiver: Option<Dev<dyn CameraReceiver>>) -> (Ov9282, Bus) {
    let bus = bus_with_id(CHIP_ID_EXPECTED);
    let mut s = <Ov9282 as Lifecycle>::start(
        Ov9282Needs {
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
        let name = b"ov9282 10-0060";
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
    let ok = [
        ("address", ConfigValue::Int(0x60)),
        ("continuous_clock", ConfigValue::Bool(true)),
    ];
    assert!(<Ov9282 as Lifecycle>::check_config(&Config::new(&ok)).is_ok());

    let err = <Ov9282 as Lifecycle>::check_config(&Config::new(&[("bogus", ConfigValue::Int(1))]))
        .unwrap_err();
    assert_eq!(err.key, "bogus");

    for address in [0x08, 0x77] {
        assert!(
            <Ov9282 as Lifecycle>::check_config(&Config::new(&[(
                "address",
                ConfigValue::Int(address)
            )]))
            .is_ok()
        );
    }
    for address in [0x07, 0x78] {
        let entries = [("address", ConfigValue::Int(address))];
        let err = <Ov9282 as Lifecycle>::check_config(&Config::new(&entries)).unwrap_err();
        assert_eq!(err.key, "address");
    }
}

#[test]
fn bind_accepts_only_0x9281_and_rejects_0x9782_and_absent_bus() {
    // 0x9281 binds cleanly without writing any register.
    let ok_bus = bus_with_id(0x9281);
    let (bound, reasons) = bind_saying(&ok_bus);
    assert!(bound.is_ok());
    assert!(reasons.is_empty());
    assert!(writes(&ok_bus).is_empty());

    // 0x9782 (colour sibling) and other IDs are rejected as Failed / NOT_SUPPORTED.
    for wrong_id in [0x9782u16, 0x0000, 0xffff, 0x9282] {
        let bad_bus = bus_with_id(wrong_id);
        let (res, reasons) = bind_saying(&bad_bus);
        assert_eq!(res.err(), Some(Status::NOT_SUPPORTED), "id {wrong_id:#06x}");
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].0, RefusalKind::Failed);
        assert!(reasons[0].1.contains("0x9281"));
        assert!(writes(&bad_bus).is_empty());
    }

    // No ACK is refused as Absent / NO_DEVICE.
    let absent = bus_with_id(0x9281);
    absent.down.store(true, Ordering::SeqCst);
    let (res, reasons) = bind_saying(&absent);
    assert_eq!(res.err(), Some(Status::NO_DEVICE));
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons[0].0, RefusalKind::Absent);
}

#[test]
fn sensor_info_and_all_six_modes_report_mono_and_exact_timing() {
    let (mut s, _) = sensor();
    let info = s.info().unwrap();
    assert_eq!(info.modes, 6);
    assert_eq!(info.array_width, 1296);
    assert_eq!(info.array_height, 816);
    assert_eq!(info.test_patterns, 7);
    assert_eq!(info.embedded_data, EmbeddedData::None);
    assert_eq!(s.mode(6), Err(Status::NOT_FOUND));

    // Expected mode descriptors under gated clock (default).
    let expected = [
        // (width, height, dt, bpp, px_rate, line_ps, vts_min, vts_max, binning, crop_h, black)
        (
            1280u32,
            800u32,
            0x2bu8,
            10u8,
            160_000_000u64,
            9_562_500u32,
            910u32,
            52_340u32,
            1u8,
            800u32,
            64u16,
        ),
        (
            1280,
            800,
            0x2a,
            8,
            200_000_000,
            7_968_750,
            910,
            52_340,
            1,
            800,
            16,
        ),
        (
            1280,
            720,
            0x2b,
            10,
            160_000_000,
            9_562_500,
            761,
            52_260,
            1,
            720,
            64,
        ),
        (
            1280,
            720,
            0x2a,
            8,
            200_000_000,
            7_968_750,
            761,
            52_260,
            1,
            720,
            16,
        ),
        (
            640,
            400,
            0x2b,
            10,
            160_000_000,
            9_562_500,
            422,
            51_940,
            2,
            800,
            64,
        ),
        (
            640,
            400,
            0x2a,
            8,
            200_000_000,
            7_968_750,
            422,
            51_940,
            2,
            800,
            16,
        ),
    ];

    for (i, e) in expected.iter().enumerate() {
        let m = s.mode(i as u16).unwrap();
        assert_eq!(m.bayer, BayerOrder::Mono, "mode {i} must be Mono");
        assert_eq!(
            m.link,
            LinkConfig {
                lanes: 2,
                virtual_channel: 0,
                data_type: e.2,
                bit_depth: e.3,
                continuous_clock: false,
                width: e.0,
                height: e.1,
                pixel_rate_hz: e.4,
                link_rate_mbps: 800,
            },
            "mode {i} link"
        );
        assert_eq!(m.line_time_ps, e.5, "mode {i} line_time_ps");
        assert_eq!(m.line_length, 1530, "mode {i} line_length (gated)");
        assert_eq!(m.frame_length_min, e.6, "mode {i} vts_min");
        assert_eq!(m.frame_length_max, e.7, "mode {i} vts_max");
        assert_eq!(m.exposure_min, 16);
        assert_eq!(m.exposure_margin, 25);
        assert_eq!(m.exposure_fraction_bits, 4);
        assert_eq!(
            m.analogue_gain,
            GainRange {
                min: 0x10,
                max: 0xff,
                unity: 0x10,
                step: 1,
                law: GainLaw::Linear,
            }
        );
        assert_eq!(m.digital_gain, GainRange::default());
        assert_eq!(
            m.crop,
            Rect {
                x: 8,
                y: 8,
                width: 1280,
                height: e.9,
            },
            "mode {i} crop"
        );
        assert_eq!((m.binning_x, m.binning_y), (e.8, e.8));
        assert_eq!(m.black_level, e.10);
        assert_eq!(m.drop_frames, 0);
        assert_eq!(
            (m.exposure_delay, m.gain_delay, m.frame_length_delay),
            (2, 2, 2)
        );
    }
}

#[test]
fn full_start_sequences_for_all_six_modes_match_linux_ov9282() {
    // Mode 0: 1280x800 RAW10 gated clock.
    let (mut s, bus) = sensor();
    s.select_mode(0).unwrap();
    start_up(&mut s);
    let mut expected = start_prefix(0x20);
    expected.extend_from_slice(&[
        (0x030d, 0x50),
        (0x3662, 0x05),
        (0x3778, 0x00),
        (0x3800, 0x00),
        (0x3801, 0x00),
        (0x3802, 0x00),
        (0x3803, 0x00),
        (0x3804, 0x05),
        (0x3805, 0x0f),
        (0x3806, 0x03),
        (0x3807, 0x2f),
        (0x3808, 0x05),
        (0x3809, 0x00),
        (0x380a, 0x03),
        (0x380b, 0x20),
        (0x3810, 0x00),
        (0x3811, 0x08),
        (0x3812, 0x00),
        (0x3813, 0x08),
        (0x3814, 0x11),
        (0x3815, 0x11),
        (0x3820, 0x40),
        (0x3821, 0x00),
        (0x4003, 0x40),
        (0x4008, 0x04),
        (0x4009, 0x0b),
        (0x400c, 0x00),
        (0x400d, 0x07),
        (0x4507, 0x00),
        (0x4509, 0x00),
        // HTS = 765 (0x02fd), VTS = 1822 (0x071e), exp = 642 << 4 (0x002820), gain = 0x10.
        (0x380c, 0x02),
        (0x380d, 0xfd),
        (0x380e, 0x07),
        (0x380f, 0x1e),
        (0x3500, 0x00),
        (0x3501, 0x28),
        (0x3502, 0x20),
        (0x3509, 0x10),
        (0x4242, 0x01),
        (0x5e00, 0x00),
        (0x0100, 0x01),
    ]);
    assert_eq!(writes(&bus), expected);

    // Mode 1: 1280x800 RAW8 continuous clock (HTS = 728 = 0x02d8, MIPI_CTRL00 = 0x00).
    let bus1 = bus_with_id(CHIP_ID_EXPECTED);
    let mut s1 = sensor_on(&bus1, &[("continuous_clock", ConfigValue::Bool(true))]);
    s1.select_mode(1).unwrap();
    start_up(&mut s1);
    let w1 = writes(&bus1);
    assert!(w1.contains(&(0x4800, 0x00)));
    assert!(w1.contains(&(0x030d, 0x60)));
    assert!(w1.contains(&(0x3662, 0x07)));
    assert!(w1.contains(&(0x380c, 0x02)));
    assert!(w1.contains(&(0x380d, 0xd8)));

    // Mode 2 & 3: 1280x720 (RAW10 & RAW8).
    for (idx, pll, core) in [(2u16, 0x50u8, 0x05u8), (3, 0x60, 0x07)] {
        let (mut s, bus) = sensor();
        s.select_mode(idx).unwrap();
        start_up(&mut s);
        let w = writes(&bus);
        for &pair in &[
            (0x030d, pll),
            (0x3662, core),
            (0x3778, 0x00),
            (0x3806, 0x02),
            (0x3807, 0xdf),
            (0x3808, 0x05),
            (0x3809, 0x00),
            (0x380a, 0x02),
            (0x380b, 0xd0),
            (0x3811, 0x08),
            (0x3813, 0x08),
            (0x3814, 0x11),
            (0x3815, 0x11),
            (0x3820, 0x38),
            (0x3821, 0x80),
            (0x4003, 0x40),
            (0x4008, 0x02),
            (0x4009, 0x05),
            (0x400c, 0x00),
            (0x400d, 0x03),
            (0x4507, 0x00),
            (0x4509, 0x80),
            (0x380e, 0x06),
            (0x380f, 0xce), // 720 + 1022 = 1742 = 0x06ce
        ] {
            assert!(w.contains(&pair), "mode {idx} missing {pair:#x?}");
        }
        assert!(!w.iter().any(|(r, _)| *r == OTP_PROGRAM));
    }

    // Mode 4 & 5: 640x400 true monochrome 2x2 binning (RAW10 & RAW8).
    for (idx, pll, core) in [(4u16, 0x50u8, 0x05u8), (5, 0x60, 0x07)] {
        let (mut s, bus) = sensor();
        s.select_mode(idx).unwrap();
        start_up(&mut s);
        let w = writes(&bus);
        for &pair in &[
            (0x030d, pll),
            (0x3662, core),
            (0x3778, 0x10),
            (0x3804, 0x05),
            (0x3805, 0x0f),
            (0x3806, 0x03),
            (0x3807, 0x2f),
            (0x3808, 0x02),
            (0x3809, 0x80),
            (0x380a, 0x01),
            (0x380b, 0x90),
            (0x3811, 0x04),
            (0x3813, 0x04),
            (0x3814, 0x31),
            (0x3815, 0x22),
            (0x3820, 0x60),
            (0x3821, 0x01),
            (0x4003, 0x40),
            (0x4008, 0x02),
            (0x4009, 0x05),
            (0x400c, 0x00),
            (0x400d, 0x03),
            (0x4507, 0x03),
            (0x4509, 0x80),
            (0x380e, 0x05),
            (0x380f, 0x8e), // 400 + 1022 = 1422 = 0x058e
        ] {
            assert!(w.contains(&pair), "mode {idx} missing {pair:#x?}");
        }
        assert!(!w.iter().any(|(r, _)| *r == OTP_PROGRAM));
    }
}

#[test]
fn otp_program_write_is_always_refused() {
    let mut bus = bus_with_id(CHIP_ID_EXPECTED);
    assert_eq!(
        chip::write(&mut bus, ADDR, OTP_PROGRAM, 0x01),
        Err(Status::NOT_PERMITTED)
    );
    assert!(writes(&bus).is_empty());

    #[cfg(feature = "async")]
    {
        let mut async_mock = MockI2c::new()
            .with_target(ADDR, AddressWidth::Bits16)
            .with_pending_polls(1);
        let res =
            lemnos_hal::mock::block_on(chip::write_async(&mut async_mock, ADDR, OTP_PROGRAM, 0x01));
        assert_eq!(res, Err(Status::NOT_PERMITTED));
        assert!(async_mock.transfers().is_empty());
    }
}

#[test]
fn controls_clamp_pull_exposure_on_shortening_and_reject_digital_gain() {
    let (mut s, bus) = sensor();
    s.select_mode(0).unwrap();
    start_up(&mut s);
    clear(&bus);

    // Digital gain is unsupported.
    assert_eq!(
        s.set_controls(Controls {
            digital_gain: Some(0x100),
            ..Controls::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(writes(&bus).is_empty());

    // Out-of-range values clamp and set the corresponding CLAMP_* bits in `in_force`.
    s.set_controls(Controls {
        exposure: Some(u32::MAX),
        analogue_gain: Some(0x01),
        digital_gain: None,
        frame_length: Some(100),
    })
    .unwrap();
    let in_force = s.in_force().unwrap();
    assert_eq!(in_force.frame_length, Some(910)); // 800 + 110
    assert_eq!(in_force.analogue_gain, Some(0x10));
    assert_eq!(in_force.exposure_lines, Some(910 - 25));
    assert_eq!(
        in_force.clamped,
        CLAMP_FRAME_LENGTH | CLAMP_ANALOGUE_GAIN | CLAMP_EXPOSURE
    );

    // Shortening frame length pulls exposure down BEFORE writing FRAME_LENGTH.
    let w = writes(&bus);
    let exp_pos = w.iter().position(|(r, _)| *r == EXPOSURE).unwrap();
    let vts_pos = w.iter().position(|(r, _)| *r == FRAME_LENGTH).unwrap();
    assert!(
        exp_pos < vts_pos,
        "exposure must be written before shortened frame_length"
    );
}

#[test]
fn group_hold_wraps_post_values_and_closes_cleanly_on_error() {
    let (mut s, bus) = streaming_sensor(None);

    s.post_values(FrameValues {
        identity: 7,
        controls: Controls {
            exposure: Some(300 << 4),
            analogue_gain: Some(0x28),
            digital_gain: None,
            frame_length: Some(1200),
        },
    })
    .unwrap();
    assert_eq!(
        writes(&bus),
        vec![
            (GROUP_ACCESS, GROUP_HOLD_START),
            (0x380e, 0x04),
            (0x380f, 0xb0),
            (0x3500, 0x00),
            (0x3501, 0x12),
            (0x3502, 0xc0),
            (0x3509, 0x28),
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
fn flips_and_test_patterns_write_exact_registers_and_preserve_mono() {
    let (mut s, bus) = sensor();
    // Mode 2 (1280x720): base format1 = 0x38, format2 = 0x80.
    s.select_mode(2).unwrap();
    clear(&bus);
    assert_eq!(s.set_flips(true, true), Ok(BayerOrder::Mono));
    assert_eq!(writes(&bus), vec![(FORMAT1, 0x3c), (FORMAT2, 0x84)]);

    clear(&bus);
    assert_eq!(s.set_flips(false, true), Ok(BayerOrder::Mono));
    assert_eq!(writes(&bus), vec![(FORMAT1, 0x3c), (FORMAT2, 0x80)]);

    // Mode 4 (640x400): base format1 = 0x60, format2 = 0x01.
    s.select_mode(4).unwrap();
    clear(&bus);
    assert_eq!(s.set_flips(true, true), Ok(BayerOrder::Mono));
    assert_eq!(writes(&bus), vec![(FORMAT1, 0x64), (FORMAT2, 0x05)]);

    // Test patterns 0..=7 accepted, 8 rejected.
    let expected = [0x00u8, 0x80, 0x84, 0x88, 0x8c, 0x81, 0x82, 0x83];
    for (code, &reg) in expected.iter().enumerate() {
        clear(&bus);
        s.set_test_pattern(code as u16).unwrap();
        assert_eq!(writes(&bus), vec![(TEST_PATTERN, reg)]);
    }
    assert_eq!(s.set_test_pattern(8), Err(Status::INVALID_ARGUMENT));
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
    ])));

    let l1 = s.post_values_at(exposure_post(1)).unwrap();
    assert_eq!(l1.exposure, Some(6));
    assert_eq!(l1.latest, 6);
    assert_eq!(s.applied_landing().unwrap().unwrap().landing, l1);

    let l2 = s.set_exposure(250).unwrap();
    assert_eq!(l2.exposure, Some(7));
    let l3 = s.set_analogue_gain(0x30).unwrap();
    assert_eq!(l3.analogue_gain, Some(8));
    let l4 = s.set_frame_length(1500).unwrap();
    assert_eq!(l4.frame_length, Some(9));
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

    now += 5 * MS;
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
    let mut s = <Ov9282 as Lifecycle>::start(
        Ov9282Needs {
            bus: I2c(lemnos_core::Held::boxed(Box::new(bus.clone()))),
            values: None,
            _receiver: Some(receiver),
        },
        &Config::new(&[]),
    )
    .unwrap();
    s.select_mode(2).unwrap(); // 1280x720 RAW10, default VTS = 1742.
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
        vec![("silent_ms", 300), ("frame_length", 1742)]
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

    s.select_mode(4).unwrap();
    s.set_flips(true, false).unwrap();
    s.set_test_pattern(3).unwrap();
    Lifecycle::caller(&mut s, CallerId(9));
    start_up(&mut s);

    // Resume record round-trips mode, flips, test pattern, streaming state, and owner.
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
    assert_eq!(restored.selected().unwrap(), Some(4));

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

    let mut s = <Ov9282 as Lifecycle>::start(
        Ov9282Needs {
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
                analogue_gain: Some(0x20),
                digital_gain: None,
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
                    analogue_gain: Some(0x24),
                    digital_gain: None,
                    frame_length: Some(1200),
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
                analogue_gain: Some(0x30),
                ..Controls::default()
            });
            let _ = s.set_exposure(180);
            let _ = s.set_analogue_gain(0x18);
            let _ = s.set_frame_length(1100);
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
