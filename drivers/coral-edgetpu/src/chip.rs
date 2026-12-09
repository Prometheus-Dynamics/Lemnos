//! The accelerator's chip over USB: its registers, its bring-up from reset, and the transfers a
//! run is made of.
//!
//! # Where the facts come from
//!
//! Every register offset, value and order here is transcribed from libedgetpu
//! (google-coral/libedgetpu, Apache-2.0, commit `e35aed18`), the open-source user-space driver,
//! for the chip in its single bulk-out endpoint mode:
//!
//! - register access: `driver/usb/usb_ml_commands.cc` (vendor control requests 0 and 1, the
//!   offset split over `wValue` and `wIndex`);
//! - the bring-up: `driver/usb/usb_driver.cc` `DoOpen` and `InitializeChip`,
//!   `driver/beagle/beagle_top_level_handler.cc` (`Open`, `EnableReset`, `QuitReset`, the clock
//!   gate), `driver/run_controller.cc` (`DoRunControl`),
//!   `driver/beagle/beagle_top_level_interrupt_manager.cc` and `driver/interrupt/*`;
//! - the offsets: `driver/config/beagle/beagle_csr_offsets.h`; the fields:
//!   `driver/config/beagle_csr_helper.h` and `driver/config/common_csr_helper.h`;
//! - the transfers: `driver/usb/usb_driver.cc` and `usb_ml_commands.cc` (the 8-byte header,
//!   1 MiB data pieces, the 16-byte event, the bulk-in piece sizes).
//!
//! libedgetpu waits forever on its register polls and ends the process on a failed bulk
//! transfer. Here every poll has a deadline and every transfer a timeout, and a failure brings
//! the chip up again from reset.
//!
//! The chip runs at the clocks libedgetpu's TensorFlow Lite path picks by default ("max": the
//! fastest clock dividers).

use core::time::Duration;

use lemnos_core::ErrorKind;
use lemnos_hal::UsbDevice;
use lemnos_hal::blocks::ControlSetup;

use crate::session::{Wire, WireError};

/// The device handle the chip is reached through.
pub type Usb = dyn UsbDevice<Error = ErrorKind> + Send;

/// The interface the chip is driven on.
pub const INTERFACE: u8 = 0;
/// The one bulk-out endpoint: every send.
pub const BULK_OUT: u8 = 0x01;
/// Output data.
pub const BULK_IN: u8 = 0x81;
/// Events: 16 bytes each.
pub const EVENT_IN: u8 = 0x82;

/// A register transfer's timeout, and a bulk transfer's (libedgetpu's 6 s).
const REGISTER_TIMEOUT: Duration = Duration::from_millis(6_000);
const TRANSFER_TIMEOUT: Duration = Duration::from_millis(6_000);

/// The most one bulk-out transfer carries.
pub const MAX_BULK_OUT: usize = 1 << 20;

/// Bytes of one event.
const EVENT_BYTES: usize = 16;

/// How long a register poll may take before the bring-up fails.
const POLL_DEADLINE_NS: u64 = 2_000_000_000;

/// Register transfers in one [`Opening::step`]: the rest go on the next tick.
const TRANSFERS_PER_STEP: u32 = 48;

/// The registers this driver touches (`beagle_csr_offsets.h`).
pub mod csr {
    pub const OMC0_00: u32 = 0x1a000;
    pub const OMC0_D4: u32 = 0x1a0d4;
    pub const OMC0_D8: u32 = 0x1a0d8;
    pub const SLV_ABM_EN: u32 = 0x1a500;
    pub const SLV_ERR_RESP_ISR_MASK: u32 = 0x1a558;
    pub const MST_ABM_EN: u32 = 0x1a600;
    pub const MST_ERR_RESP_ISR_MASK: u32 = 0x1a658;
    pub const RAMBIST_CTRL_1: u32 = 0x1a704;
    pub const SCU_CTRL_0: u32 = 0x1a30c;
    pub const SCU_CTRL_2: u32 = 0x1a314;
    pub const SCU_CTRL_3: u32 = 0x1a318;
    pub const SCU_CTR_7: u32 = 0x1a33c;
    pub const GCBB_CREDIT0: u32 = 0x1907c;
    pub const SCALAR_CORE_RUN_CONTROL: u32 = 0x44018;
    pub const AV_DATA_POP_RUN_CONTROL: u32 = 0x44158;
    pub const PARAMETER_POP_RUN_CONTROL: u32 = 0x44198;
    pub const INFEED_RUN_CONTROL: u32 = 0x441d8;
    pub const OUTFEED_RUN_CONTROL: u32 = 0x44218;
    pub const IDLE_REGISTER: u32 = 0x4a000;
    pub const TILECONFIG0: u32 = 0x48788;
    pub const DEEP_SLEEP: u32 = 0x40020;
    pub const OP_RUN_CONTROL: u32 = 0x400c0;
    pub const NARROW_TO_WIDE_RUN_CONTROL: u32 = 0x40150;
    pub const WIDE_TO_NARROW_RUN_CONTROL: u32 = 0x40110;
    pub const MESH_BUS: [u32; 4] = [0x40250, 0x40298, 0x402e0, 0x40328];
    pub const RING_BUS: [u32; 3] = [0x40190, 0x401d0, 0x40210];
    pub const DESCR_EP: u32 = 0x4c148;
    pub const MULTI_BO_EP: u32 = 0x4c160;
    pub const OUTFEED_CHUNK_LENGTH: u32 = 0x4c058;
    pub const FATAL_ERR_INT_CONTROL: u32 = 0x4c060;
    pub const TOP_LEVEL_INT_CONTROL: [u32; 4] = [0x4c070, 0x4c080, 0x4c090, 0x4c0a0];
    pub const HIB_ERROR_STATUS: u32 = 0x486f0;
}

/// `scu_ctrl_3`'s fields: `rg_force_sleep` (bits 22-23), `cur_pwr_state` (bits 8-9), and the
/// clock fields (gcb divider 28-29, AXI 125 MHz bit 30, 8051 250 MHz bit 31).
const FORCE_SLEEP: u32 = 3 << 22;
const PWR_STATE: u32 = 3 << 8;
const CLOCKS: u32 = 0xf << 28;
/// `scu_ctrl_2`'s `rg_gated_gcb` (bits 18-19).
const GATED_GCB: u32 = 3 << 18;
/// `scu_ctrl_0`'s inactive PHY modes, PCIe (bits 8-10) and USB (bits 11-13).
const INACT_PHY_MODES: u32 = 0x3f << 8;
/// `tileconfig0`'s broadcast to every tile.
const TILES_BROADCAST: u64 = 0x7f;
/// Run control values (`hardware_structures.h`).
const MOVE_TO_RUN: u64 = 1;
const MOVE_TO_HALT: u64 = 2;

/// One register operation of a sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Takes the interface and reads the speed from the endpoints.
    Claim,
    /// 32-bit read, `(value & !mask) | set`, write.
    Rmw32 {
        at: u32,
        mask: u32,
        set: u32,
    },
    Write32 {
        at: u32,
        value: u32,
    },
    Write64 {
        at: u32,
        value: u64,
    },
    /// A 32-bit read whose value is not used (libedgetpu reads it to log it).
    Read32 {
        at: u32,
    },
    /// Reads until `value & mask == expect`.
    Poll32 {
        at: u32,
        mask: u32,
        expect: u32,
    },
    /// Reads until the value is `expect`.
    Poll64 {
        at: u32,
        expect: u64,
    },
    /// Skips the next `skip` operations when `value & mask == equals`.
    SkipIf32 {
        at: u32,
        mask: u32,
        equals: u32,
        skip: u8,
    },
    /// Skips the next `skip` operations unless `value & mask == equals`.
    SkipUnless32 {
        at: u32,
        mask: u32,
        equals: u32,
        skip: u8,
    },
    /// `outfeed_chunk_length` for the speed the claim found.
    OutfeedChunk,
}

/// The run controllers moved to `value` (`run_controller.cc`; the Beagle offsets that are not
/// sentinels, in its order).
macro_rules! run_control {
    ($value:expr) => {
        [
            Op::Write64 {
                at: csr::SCALAR_CORE_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::AV_DATA_POP_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::PARAMETER_POP_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::INFEED_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::OUTFEED_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::TILECONFIG0,
                value: TILES_BROADCAST,
            },
            Op::Poll64 {
                at: csr::TILECONFIG0,
                expect: TILES_BROADCAST,
            },
            Op::Write64 {
                at: csr::OP_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::NARROW_TO_WIDE_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::WIDE_TO_NARROW_RUN_CONTROL,
                value: $value,
            },
            Op::Write64 {
                at: csr::MESH_BUS[0],
                value: $value,
            },
            Op::Write64 {
                at: csr::MESH_BUS[1],
                value: $value,
            },
            Op::Write64 {
                at: csr::MESH_BUS[2],
                value: $value,
            },
            Op::Write64 {
                at: csr::MESH_BUS[3],
                value: $value,
            },
            Op::Write64 {
                at: csr::RING_BUS[0],
                value: $value,
            },
            Op::Write64 {
                at: csr::RING_BUS[1],
                value: $value,
            },
            Op::Write64 {
                at: csr::RING_BUS[2],
                value: $value,
            },
        ]
    };
}

/// `EnableReset`: into reset unless already there, waiting for the power state, then the credit
/// pulse.
const ENABLE_RESET: [Op; 5] = [
    Op::SkipIf32 {
        at: csr::SCU_CTRL_3,
        mask: FORCE_SLEEP,
        equals: FORCE_SLEEP,
        skip: 4,
    },
    Op::Rmw32 {
        at: csr::SCU_CTRL_3,
        mask: FORCE_SLEEP,
        set: FORCE_SLEEP,
    },
    Op::Poll32 {
        at: csr::SCU_CTRL_3,
        mask: PWR_STATE,
        expect: 2 << 8,
    },
    Op::Write32 {
        at: csr::GCBB_CREDIT0,
        value: 0xf,
    },
    Op::Write32 {
        at: csr::GCBB_CREDIT0,
        value: 0,
    },
];

const fn concat<const N: usize>(parts: &[&[Op]]) -> [Op; N] {
    let mut out = [Op::Claim; N];
    let mut n = 0;
    let mut p = 0;
    while p < parts.len() {
        let mut i = 0;
        while i < parts[p].len() {
            out[n] = parts[p][i];
            n += 1;
            i += 1;
        }
        p += 1;
    }
    assert!(n == N, "the parts fill the sequence");
    out
}

const OPEN_HEAD: [Op; 4] = [
    Op::Claim,
    // TopLevelHandler::Open: both inactive PHY modes to 0.
    Op::Rmw32 {
        at: csr::SCU_CTRL_0,
        mask: INACT_PHY_MODES,
        set: 0,
    },
    // DisableHardwareClockGate, only when the gate is on.
    Op::SkipUnless32 {
        at: csr::SCU_CTRL_2,
        mask: GATED_GCB,
        equals: 1 << 18,
        skip: 1,
    },
    Op::Rmw32 {
        at: csr::SCU_CTRL_2,
        mask: GATED_GCB,
        set: 2 << 18,
    },
];

const QUIT_RESET: [Op; 8] = [
    // Out of reset, at the fastest clocks.
    Op::Rmw32 {
        at: csr::SCU_CTRL_3,
        mask: FORCE_SLEEP | CLOCKS,
        set: 2 << 22,
    },
    Op::Poll32 {
        at: csr::SCU_CTRL_3,
        mask: PWR_STATE,
        expect: 0,
    },
    Op::Poll64 {
        at: csr::SCALAR_CORE_RUN_CONTROL,
        expect: 0,
    },
    Op::Write64 {
        at: csr::IDLE_REGISTER,
        value: 1,
    },
    Op::Write64 {
        at: csr::TILECONFIG0,
        value: TILES_BROADCAST,
    },
    Op::Poll64 {
        at: csr::TILECONFIG0,
        expect: TILES_BROADCAST,
    },
    // Sleep delay 2, wake delay 30.
    Op::Write64 {
        at: csr::DEEP_SLEEP,
        value: 0x1e02,
    },
    // EnableHardwareClockGate.
    Op::Rmw32 {
        at: csr::SCU_CTRL_2,
        mask: GATED_GCB,
        set: 1 << 18,
    },
];

const INITIALIZE: [Op; 4] = [
    Op::Read32 { at: csr::OMC0_00 },
    // Only the scalar core's interrupt events come on the event endpoint.
    Op::Write64 {
        at: csr::DESCR_EP,
        value: 0xf0,
    },
    // One bulk-out endpoint.
    Op::Write64 {
        at: csr::MULTI_BO_EP,
        value: 0,
    },
    Op::OutfeedChunk,
];

const INTERRUPTS_ON: [Op; 13] = [
    Op::Write64 {
        at: csr::FATAL_ERR_INT_CONTROL,
        value: 1,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[0],
        value: 1,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[1],
        value: 1,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[2],
        value: 1,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[3],
        value: 1,
    },
    // Thermal warning on.
    Op::Rmw32 {
        at: csr::OMC0_D4,
        mask: 1 << 31,
        set: 1 << 31,
    },
    // Memory self-test interrupt status and mask cleared.
    Op::Rmw32 {
        at: csr::RAMBIST_CTRL_1,
        mask: 0x77 << 16,
        set: 0,
    },
    // PLL lock, USB select and boot failures unmasked.
    Op::Rmw32 {
        at: csr::SCU_CTR_7,
        mask: 0xf << 16,
        set: 0,
    },
    Op::Write32 {
        at: csr::SLV_ABM_EN,
        value: 1,
    },
    Op::Write32 {
        at: csr::MST_ABM_EN,
        value: 1,
    },
    Op::Write32 {
        at: csr::SLV_ERR_RESP_ISR_MASK,
        value: 3,
    },
    Op::Write32 {
        at: csr::MST_ERR_RESP_ISR_MASK,
        value: 3,
    },
    // Thermal shutdown on.
    Op::Rmw32 {
        at: csr::OMC0_D8,
        mask: 1 << 31,
        set: 1 << 31,
    },
];

const INTERRUPTS_OFF: [Op; 13] = [
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[0],
        value: 0,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[1],
        value: 0,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[2],
        value: 0,
    },
    Op::Write64 {
        at: csr::TOP_LEVEL_INT_CONTROL[3],
        value: 0,
    },
    Op::Rmw32 {
        at: csr::OMC0_D4,
        mask: 1 << 31,
        set: 0,
    },
    Op::Rmw32 {
        at: csr::RAMBIST_CTRL_1,
        mask: 7 << 20,
        set: 7 << 20,
    },
    Op::Rmw32 {
        at: csr::SCU_CTR_7,
        mask: 3 << 18,
        set: 3 << 18,
    },
    Op::Write32 {
        at: csr::SLV_ABM_EN,
        value: 0,
    },
    Op::Write32 {
        at: csr::MST_ABM_EN,
        value: 0,
    },
    Op::Write32 {
        at: csr::SLV_ERR_RESP_ISR_MASK,
        value: 0,
    },
    Op::Write32 {
        at: csr::MST_ERR_RESP_ISR_MASK,
        value: 0,
    },
    Op::Rmw32 {
        at: csr::OMC0_D8,
        mask: 1 << 31,
        set: 0,
    },
    Op::Write64 {
        at: csr::FATAL_ERR_INT_CONTROL,
        value: 0,
    },
];

const RUN: [Op; 17] = run_control!(MOVE_TO_RUN);
const HALT: [Op; 17] = run_control!(MOVE_TO_HALT);

/// The bring-up from whatever state the chip is in: into reset, out of it, set up, running,
/// interrupts on.
pub const OPEN: [Op; 4 + 5 + 8 + 4 + 17 + 13] = concat(&[
    &OPEN_HEAD,
    &ENABLE_RESET,
    &QUIT_RESET,
    &INITIALIZE,
    &RUN,
    &INTERRUPTS_ON,
]);

/// Back to the safe state: interrupts off, halted, held in reset.
pub const CLOSE: [Op; 13 + 17 + 5] = concat(&[&INTERRUPTS_OFF, &HALT, &ENABLE_RESET]);

/// Why the chip could not be brought up or a transfer failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipError {
    /// The device left the bus: the handle is dead.
    Gone,
    /// Something else holds the interface.
    Busy,
    /// A register or bulk transfer failed or timed out.
    Transfer,
    /// The configuration descriptor is not the accelerator's.
    Descriptor,
    /// A register never reached its value.
    Stuck,
}

impl ChipError {
    /// The health reason.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Gone => "the device left the bus",
            Self::Busy => "something else holds the device: retrying",
            Self::Transfer => "a register transfer failed during bring-up: retrying",
            Self::Descriptor => {
                "the device does not describe the accelerator's endpoints: retrying"
            }
            Self::Stuck => "the chip did not come out of reset: retrying",
        }
    }

    fn from_usb(error: ErrorKind) -> Self {
        match error {
            ErrorKind::Unavailable => Self::Gone,
            ErrorKind::Busy => Self::Busy,
            _ => Self::Transfer,
        }
    }
}

fn setup(direction_in: bool, request: u8, offset: u32) -> ControlSetup {
    ControlSetup {
        // Vendor, device; bit 7 the direction.
        request_type: if direction_in { 0xc0 } else { 0x40 },
        request,
        value: offset as u16,
        index: (offset >> 16) as u16,
    }
}

/// 64-bit register access is request 0, 32-bit request 1.
fn read(usb: &mut Usb, offset: u32, bytes: usize) -> Result<u64, ErrorKind> {
    let mut data = [0u8; 8];
    let request = if bytes == 8 { 0 } else { 1 };
    let n = usb.control_in(
        setup(true, request, offset),
        &mut data[..bytes],
        REGISTER_TIMEOUT,
    )?;
    if n != bytes {
        return Err(ErrorKind::Failed);
    }
    Ok(u64::from_le_bytes(data))
}

fn write(usb: &mut Usb, offset: u32, value: u64, bytes: usize) -> Result<(), ErrorKind> {
    let data = value.to_le_bytes();
    let request = if bytes == 8 { 0 } else { 1 };
    let n = usb.control_out(
        setup(false, request, offset),
        &data[..bytes],
        REGISTER_TIMEOUT,
    )?;
    if n != bytes {
        return Err(ErrorKind::Failed);
    }
    Ok(())
}

pub fn read32(usb: &mut Usb, offset: u32) -> Result<u32, ErrorKind> {
    read(usb, offset, 4).map(|v| v as u32)
}

pub fn read64(usb: &mut Usb, offset: u32) -> Result<u64, ErrorKind> {
    read(usb, offset, 8)
}

pub fn write32(usb: &mut Usb, offset: u32, value: u32) -> Result<(), ErrorKind> {
    write(usb, offset, u64::from(value), 4)
}

pub fn write64(usb: &mut Usb, offset: u32, value: u64) -> Result<(), ErrorKind> {
    write(usb, offset, value, 8)
}

/// The largest packet of bulk endpoint `endpoint` in a configuration descriptor.
fn max_packet(descriptor: &[u8], endpoint: u8) -> Option<u16> {
    let mut at = 0;
    while at + 2 <= descriptor.len() {
        let len = usize::from(descriptor[at]);
        if len < 2 || at + len > descriptor.len() {
            return None;
        }
        // An endpoint descriptor: type 5, 7 bytes, address at 2, attributes at 3 (2 = bulk).
        if descriptor[at + 1] == 5 && len >= 7 && descriptor[at + 2] == endpoint {
            if descriptor[at + 3] & 3 != 2 {
                return None;
            }
            return Some(u16::from_le_bytes([descriptor[at + 4], descriptor[at + 5]]) & 0x7ff);
        }
        at += len;
    }
    None
}

/// The bulk-in piece for a bulk-in endpoint of `max_packet` bytes: high speed (512) reads
/// 256-byte pieces, faster and slower 1 KiB (`usb_driver.cc` `DoOpen`). `outfeed_chunk_length`
/// follows: 0x20 for 256, 0x80 for 1 KiB (`InitializeChip`).
const fn piece_for(max_packet: u16) -> usize {
    if max_packet == 512 { 256 } else { 1024 }
}

/// The bring-up, a few register transfers per step.
#[derive(Debug)]
pub struct Opening {
    ops: &'static [Op],
    next: usize,
    poll_since_ns: Option<u64>,
    piece: usize,
}

impl Default for Opening {
    fn default() -> Self {
        Self::new()
    }
}

impl Opening {
    /// The bring-up from the start.
    #[must_use]
    pub const fn new() -> Self {
        Self::of(&OPEN)
    }

    /// Runs `ops` instead: a test's sequence.
    #[must_use]
    pub const fn of(ops: &'static [Op]) -> Self {
        Self {
            ops,
            next: 0,
            poll_since_ns: None,
            piece: 1024,
        }
    }

    /// The bulk-in piece the claim found.
    #[must_use]
    pub const fn piece(&self) -> usize {
        self.piece
    }

    /// Goes on with the bring-up. `Ok(None)` once the chip is up; `Ok(Some(at))` to be called
    /// again at `at`; an error ends this bring-up.
    pub fn step(&mut self, usb: &mut Usb, now_ns: u64) -> Result<Option<u64>, ChipError> {
        let mut transfers = 0;
        while let Some(&op) = self.ops.get(self.next) {
            if transfers >= TRANSFERS_PER_STEP {
                return Ok(Some(now_ns));
            }
            transfers += 1;
            let usb_err = ChipError::from_usb;
            let advance = match op {
                Op::Claim => {
                    // No host driver of its own should hold it; if one does, it is taken away.
                    usb.detach_kernel_driver(INTERFACE).map_err(usb_err)?;
                    usb.claim_interface(INTERFACE).map_err(usb_err)?;
                    let mut descriptor = [0u8; 512];
                    let n = usb.config_descriptor(0, &mut descriptor).map_err(usb_err)?;
                    let descriptor = &descriptor[..n.min(512)];
                    let packet = max_packet(descriptor, BULK_IN).ok_or(ChipError::Descriptor)?;
                    if max_packet(descriptor, BULK_OUT).is_none()
                        || max_packet(descriptor, EVENT_IN).is_none()
                    {
                        return Err(ChipError::Descriptor);
                    }
                    self.piece = piece_for(packet);
                    1
                }
                Op::Rmw32 { at, mask, set } => {
                    let value = read32(usb, at).map_err(usb_err)?;
                    write32(usb, at, (value & !mask) | set).map_err(usb_err)?;
                    1
                }
                Op::Write32 { at, value } => {
                    write32(usb, at, value).map_err(usb_err)?;
                    1
                }
                Op::Write64 { at, value } => {
                    write64(usb, at, value).map_err(usb_err)?;
                    1
                }
                Op::Read32 { at } => {
                    read32(usb, at).map_err(usb_err)?;
                    1
                }
                Op::Poll32 { at, mask, expect } => {
                    let done = read32(usb, at).map_err(usb_err)? & mask == expect;
                    self.polled(done, now_ns)?
                }
                Op::Poll64 { at, expect } => {
                    let done = read64(usb, at).map_err(usb_err)? == expect;
                    self.polled(done, now_ns)?
                }
                Op::SkipIf32 {
                    at,
                    mask,
                    equals,
                    skip,
                } => {
                    let hit = read32(usb, at).map_err(usb_err)? & mask == equals;
                    if hit { 1 + usize::from(skip) } else { 1 }
                }
                Op::SkipUnless32 {
                    at,
                    mask,
                    equals,
                    skip,
                } => {
                    let hit = read32(usb, at).map_err(usb_err)? & mask == equals;
                    if hit { 1 } else { 1 + usize::from(skip) }
                }
                Op::OutfeedChunk => {
                    let value = if self.piece == 256 { 0x20 } else { 0x80 };
                    write64(usb, csr::OUTFEED_CHUNK_LENGTH, value).map_err(usb_err)?;
                    1
                }
            };
            if advance == 0 {
                // A poll not there yet: again on the next tick.
                return Ok(Some(now_ns.saturating_add(1_000_000)));
            }
            self.next += advance;
        }
        Ok(None)
    }

    /// 1 when a poll is done; 0 to try it again; `Stuck` past its deadline.
    fn polled(&mut self, done: bool, now_ns: u64) -> Result<usize, ChipError> {
        if done {
            self.poll_since_ns = None;
            return Ok(1);
        }
        let since = *self.poll_since_ns.get_or_insert(now_ns);
        if now_ns.saturating_sub(since) > POLL_DEADLINE_NS {
            return Err(ChipError::Stuck);
        }
        Ok(0)
    }
}

/// Runs [`CLOSE`] at once, each poll tried a bounded number of times: the chip back to its safe
/// state when the driver lets go of it. Best effort: the device may be gone.
pub fn close(usb: &mut Usb) {
    let mut opening = Opening::of(&CLOSE);
    for _ in 0..2_000 {
        // The clock only bounds the polls; each step is at most a few dozen transfers.
        match opening.step(usb, 0) {
            Ok(None) | Err(_) => return,
            Ok(Some(_)) => {}
        }
    }
}

/// Bytes left over from a bulk-in piece, for the next receive.
#[derive(Debug)]
pub struct Carry {
    bytes: [u8; 1024],
    start: usize,
    end: usize,
}

impl Default for Carry {
    fn default() -> Self {
        Self {
            bytes: [0; 1024],
            start: 0,
            end: 0,
        }
    }
}

impl Carry {
    /// Forgets what is left: the chip was opened again.
    pub fn clear(&mut self) {
        self.start = 0;
        self.end = 0;
    }
}

/// A run's transfers over the device.
pub struct Link<'a> {
    usb: &'a mut Usb,
    piece: usize,
    carry: &'a mut Carry,
}

impl<'a> Link<'a> {
    #[must_use]
    pub fn new(usb: &'a mut Usb, piece: usize, carry: &'a mut Carry) -> Self {
        Self {
            usb,
            piece: piece.clamp(1, 1024),
            carry,
        }
    }

    /// A failed transfer, as the run sees it: a timeout with the chip's error status set is the
    /// chip's fatal error.
    fn failed(&mut self, error: ErrorKind) -> WireError {
        match error {
            ErrorKind::Unavailable => WireError::Gone,
            ErrorKind::Timeout => match read64(self.usb, csr::HIB_ERROR_STATUS) {
                Ok(0) => WireError::Transfer,
                Ok(_) => WireError::Fatal,
                Err(ErrorKind::Unavailable) => WireError::Gone,
                Err(_) => WireError::Transfer,
            },
            _ => WireError::Transfer,
        }
    }

    fn bulk_out(&mut self, data: &[u8]) -> Result<(), WireError> {
        match self.usb.bulk_out(BULK_OUT, data, TRANSFER_TIMEOUT) {
            Ok(n) if n == data.len() => Ok(()),
            Ok(_) => Err(WireError::Transfer),
            Err(e) => Err(self.failed(e)),
        }
    }
}

impl Wire for Link<'_> {
    fn begin(&mut self, tag: u8, bytes: u32) -> Result<(), WireError> {
        let mut header = [0u8; 8];
        header[..4].copy_from_slice(&bytes.to_le_bytes());
        header[4] = tag & 0xf;
        self.bulk_out(&header)
    }

    fn send(&mut self, data: &[u8]) -> Result<(), WireError> {
        for piece in data.chunks(MAX_BULK_OUT) {
            self.bulk_out(piece)?;
        }
        Ok(())
    }

    fn receive(&mut self, into: &mut [u8]) -> Result<(), WireError> {
        let mut at = 0;
        while at < into.len() {
            if self.carry.start == self.carry.end {
                let piece = self.piece;
                let n = match self.usb.bulk_in(
                    BULK_IN,
                    &mut self.carry.bytes[..piece],
                    TRANSFER_TIMEOUT,
                ) {
                    Ok(n) => n.min(piece),
                    Err(e) => {
                        self.carry.clear();
                        return Err(self.failed(e));
                    }
                };
                self.carry.start = 0;
                self.carry.end = n;
                continue;
            }
            let n = (self.carry.end - self.carry.start).min(into.len() - at);
            into[at..at + n]
                .copy_from_slice(&self.carry.bytes[self.carry.start..self.carry.start + n]);
            self.carry.start += n;
            at += n;
        }
        Ok(())
    }

    fn wait(&mut self, interrupt: u8) -> Result<(), WireError> {
        let mut event = [0u8; EVENT_BYTES];
        match self.usb.bulk_in(EVENT_IN, &mut event, TRANSFER_TIMEOUT) {
            // The tag is the low nibble of byte 12; the scalar core's interrupt n is tag 4 + n.
            Ok(EVENT_BYTES) if event[12] & 0xf == 4 + interrupt => Ok(()),
            Ok(_) => Err(WireError::Protocol),
            Err(e) => Err(self.failed(e)),
        }
    }
}
