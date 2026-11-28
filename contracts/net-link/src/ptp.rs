//! Zero-allocation `#![no_std]` IEEE 1588v2 (PTPv2) slave clock codec and client.
//!
//! Encodes and parses PTPv2 `Sync`, `Follow_Up`, `Delay_Req`, and `Delay_Resp` messages over raw
//! Layer 2 Ethernet II (EtherType `0x88F7`, IEEE 1588v2 Annex F) and IPv4 UDP (ports `319` and
//! `320`, IEEE 1588v2 Annex D), and computes end-to-end clock offset, mean path delay, and
//! constant-shift EMA smoothing using pure integer arithmetic without heap allocation,
//! floating-point math, 64-bit division, variable 64-bit shifts, or `unsafe` code.

use crate::frame::{
    ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, IP_PROTO_UDP, IPV4_MIN_HEADER_LEN,
    UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// IEEE 802 EtherType for Layer 2 IEEE 1588v2 PTP frames (`0x88F7`).
pub const ETHERTYPE_PTP: u16 = 0x88F7;

/// Standard Layer 2 multicast destination MAC for end-to-end PTPv2 messages
/// (`01:1B:19:00:00:00`, IEEE 1588v2 Annex F).
pub const PTP_L2_MULTICAST_MAC: MacAddr = MacAddr::new([0x01, 0x1B, 0x19, 0x00, 0x00, 0x00]);

/// Standard Layer 2 multicast destination MAC for peer-delay PTPv2 messages
/// (`01:80:C2:00:00:0E`, IEEE 1588v2 Annex F).
pub const PTP_L2_PDELAY_MULTICAST_MAC: MacAddr = MacAddr::new([0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E]);

/// Standard IPv4 UDP destination port for PTPv2 event messages (`319`, `Sync` and `Delay_Req`).
pub const PTP_UDP_EVENT_PORT: u16 = 319;

/// Standard IPv4 UDP destination port for PTPv2 general messages (`320`, `Follow_Up` and
/// `Delay_Resp`).
pub const PTP_UDP_GENERAL_PORT: u16 = 320;

/// Primary IPv4 multicast address for end-to-end PTPv2 messages (`224.0.1.129`, IEEE 1588v2
/// Annex D).
pub const PTP_IPV4_MULTICAST_IP: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);

/// Ethernet multicast MAC corresponding to [`PTP_IPV4_MULTICAST_IP`] (`01:00:5E:00:01:81`).
pub const PTP_IPV4_MULTICAST_MAC: MacAddr = MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x01, 0x81]);

/// IEEE 1588v2 protocol version nibble (`2`).
pub const PTP_VERSION_2: u8 = 2;

/// Fixed wire length in bytes of the IEEE 1588v2 common message header (`34`).
pub const PTP_HEADER_LEN: usize = 34;

/// Minimum wire length in bytes of a PTPv2 `Sync` message (`44`).
pub const PTP_SYNC_MSG_LEN: usize = 44;

/// Minimum wire length in bytes of a PTPv2 `Follow_Up` message (`44`).
pub const PTP_FOLLOW_UP_MSG_LEN: usize = 44;

/// Minimum wire length in bytes of a PTPv2 `Delay_Req` message (`44`).
pub const PTP_DELAY_REQ_MSG_LEN: usize = 44;

/// Minimum wire length in bytes of a PTPv2 `Delay_Resp` message (`54`).
pub const PTP_DELAY_RESP_MSG_LEN: usize = 54;

/// Minimum wire length in bytes of a Layer 2 Ethernet II PTPv2 frame carrying a common header
/// (`48`).
pub const PTP_L2_MIN_FRAME_LEN: usize = ETHERNET_HEADER_LEN + PTP_HEADER_LEN;

/// Wire length in bytes of a Layer 2 Ethernet II PTPv2 `Sync`, `Follow_Up`, or `Delay_Req` frame
/// (`58`).
pub const PTP_L2_EVENT_FRAME_LEN: usize = ETHERNET_HEADER_LEN + PTP_SYNC_MSG_LEN;

/// Wire length in bytes of a Layer 2 Ethernet II PTPv2 `Delay_Resp` frame (`68`).
pub const PTP_L2_DELAY_RESP_FRAME_LEN: usize = ETHERNET_HEADER_LEN + PTP_DELAY_RESP_MSG_LEN;

/// Wire length in bytes of an Ethernet II + IPv4 + UDP PTPv2 `Sync`, `Follow_Up`, or `Delay_Req`
/// frame (`86`).
pub const PTP_UDP_EVENT_FRAME_LEN: usize =
    ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + UDP_HEADER_LEN + PTP_SYNC_MSG_LEN;

/// Wire length in bytes of an Ethernet II + IPv4 + UDP PTPv2 `Delay_Resp` frame (`96`).
pub const PTP_UDP_DELAY_RESP_FRAME_LEN: usize =
    ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + UDP_HEADER_LEN + PTP_DELAY_RESP_MSG_LEN;

/// IEEE 1588v2 `twoStepFlag` bit in the big-endian 16-bit header flag field (`0x0200`, wire bytes
/// `[0x02, 0x00]`).
pub const PTP_FLAG_TWO_STEP: u16 = 1 << 9;

/// Default IEEE 1588v2 domain number (`0`).
pub const PTP_DEFAULT_DOMAIN: u8 = 0;

/// Default minimum interval between transmitted `Delay_Req` messages in milliseconds (`1_000` ms).
pub const PTP_DEFAULT_DELAY_REQ_INTERVAL_MS: u32 = 1_000;

/// Default maximum age of the last completed `Sync` before lock is considered lost (`5_000` ms).
pub const PTP_DEFAULT_SYNC_TIMEOUT_MS: u32 = 5_000;

/// Default constant-shift EMA smoothing exponent (`2`, corresponding to weight `1/4`).
pub const PTP_DEFAULT_FILTER_SHIFT: u8 = 2;

/// Number of nanoseconds per second (`1_000_000_000`).
pub const PTP_NS_PER_SEC: u32 = 1_000_000_000;

/// Maximum representable 48-bit PTP timestamp seconds value (`2^48 - 1`).
const PTP_MAX_SECONDS: u64 = (1u64 << 48) - 1;

/// Maximum whole-nanosecond correction value that scales into a 64-bit Q48.16 wire field.
const PTP_MAX_CORRECTION_NS: i64 = i64::MAX >> 16;

/// Minimum whole-nanosecond correction value that scales into a 64-bit Q48.16 wire field.
const PTP_MIN_CORRECTION_NS: i64 = i64::MIN >> 16;

/// IPv4 flags/fragment mask covering the More Fragments (`MF`) bit and 13-bit fragment offset.
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Half-range threshold for wrap-safe 32-bit modular time comparisons (`2^31`).
const WRAP_HALF_MS: u32 = 0x8000_0000;

/// IEEE 1588v2 `logMessageInterval` value indicating not applicable for `Delay_Req` (`0x7F`).
const PTP_LOG_INTERVAL_UNSPECIFIED: i8 = 0x7F;

/// Divides `n` by non-zero `d` using four 16-bit chunks of `u32` division.
///
/// Avoids emitting 64-bit software division helpers (`__udivdi3` / `__umoddi3`).
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    let c3 = ((n >> 48) & 0xFFFF) as u32;
    let c2 = ((n >> 32) & 0xFFFF) as u32;
    let c1 = ((n >> 16) & 0xFFFF) as u32;
    let c0 = (n & 0xFFFF) as u32;

    let q3 = c3 / d32;
    let r3 = c3 % d32;

    let v2 = (r3 << 16) | c2;
    let q2 = v2 / d32;
    let r2 = v2 % d32;

    let v1 = (r2 << 16) | c1;
    let q1 = v1 / d32;
    let r1 = v1 % d32;

    let v0 = (r1 << 16) | c0;
    let q0 = v0 / d32;

    ((q3 as u64) << 48) | ((q2 as u64) << 32) | ((q1 as u64) << 16) | (q0 as u64)
}

/// Splits a total nanosecond count into `(seconds, rem_nanoseconds)` without 64-bit division.
///
/// Uses the exact factorization `1_000_000_000 = 512 * 15_625 * 125`.
const fn div_rem_1e9(n: u64) -> (u64, u32) {
    let q = div_u64_by_u16(div_u64_by_u16(n >> 9, 15_625), 125);
    let r = (n - q * (PTP_NS_PER_SEC as u64)) as u32;
    (q, r)
}

/// Arithmetic right shift by a compile-time constant `0..=4` without variable 64-bit shifts.
///
/// Avoids emitting `__ashrdi3` on 32-bit targets.
const fn shift_right_i64(delta: i64, shift: u8) -> i64 {
    match shift {
        0 => delta,
        1 => delta >> 1,
        2 => delta >> 2,
        3 => delta >> 3,
        _ => delta >> 4,
    }
}

/// Computes `floor((a + b) / 2)` for all `i64` inputs without overflow or division.
const fn avg_sum_i64(a: i64, b: i64) -> i64 {
    (a & b).wrapping_add((a ^ b) >> 1)
}

/// Computes `floor((a - b) / 2)` for all `i64` inputs without overflow or division.
const fn avg_diff_i64(a: i64, b: i64) -> i64 {
    let borrow = (b & 1) & !(a & 1);
    (a >> 1).wrapping_sub(b >> 1).wrapping_sub(borrow)
}

const fn scale_correction_to_wire(correction_ns: i64) -> i64 {
    let clamped = if correction_ns > PTP_MAX_CORRECTION_NS {
        PTP_MAX_CORRECTION_NS
    } else if correction_ns < PTP_MIN_CORRECTION_NS {
        PTP_MIN_CORRECTION_NS
    } else {
        correction_ns
    };
    clamped << 16
}

const fn clamp_nonzero_ms(ms: u32) -> u32 {
    if ms == 0 { 1 } else { ms }
}

const fn is_time_due(now_ms: u32, due_ms: u32) -> bool {
    now_ms.wrapping_sub(due_ms) < WRAP_HALF_MS
}

/// Wire transport used to carry PTPv2 messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PtpTransport {
    /// Raw Layer 2 Ethernet II frames using EtherType `0x88F7` (IEEE 1588v2 Annex F).
    #[default]
    Layer2,
    /// IPv4 UDP datagrams on ports `319` (event) and `320` (general) (IEEE 1588v2 Annex D).
    UdpIpv4,
}

/// Supported IEEE 1588v2 message types carried in the low nibble of header byte 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PtpMessageType {
    /// `Sync` event message (`0x0`).
    Sync = 0x0,
    /// `Delay_Req` event message (`0x1`).
    DelayReq = 0x1,
    /// `Follow_Up` general message (`0x8`).
    FollowUp = 0x8,
    /// `Delay_Resp` general message (`0x9`).
    DelayResp = 0x9,
}

impl PtpMessageType {
    /// Decodes a 4-bit PTPv2 `messageType` nibble.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x0 => Some(Self::Sync),
            0x1 => Some(Self::DelayReq),
            0x8 => Some(Self::FollowUp),
            0x9 => Some(Self::DelayResp),
            _ => None,
        }
    }

    /// Returns the wire nibble encoding of this message type.
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Returns the legacy IEEE 1588v2 §13.3.2.10 `controlField` value for this message type.
    pub const fn control_field(self) -> u8 {
        match self {
            Self::Sync => 0x00,
            Self::DelayReq => 0x01,
            Self::FollowUp => 0x02,
            Self::DelayResp => 0x03,
        }
    }

    /// Returns `true` for event messages (`Sync` and `Delay_Req`, UDP port `319`).
    pub const fn is_event(self) -> bool {
        matches!(self, Self::Sync | Self::DelayReq)
    }

    /// Returns the minimum wire length in bytes of this message type.
    pub const fn wire_len(self) -> usize {
        match self {
            Self::Sync => PTP_SYNC_MSG_LEN,
            Self::DelayReq => PTP_DELAY_REQ_MSG_LEN,
            Self::FollowUp => PTP_FOLLOW_UP_MSG_LEN,
            Self::DelayResp => PTP_DELAY_RESP_MSG_LEN,
        }
    }
}

/// IEEE 1588v2 80-bit timestamp (48-bit unsigned seconds + 32-bit nanoseconds `< 1_000_000_000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PtpTimestamp {
    /// Whole seconds since the PTP epoch (`0..2^48`).
    pub seconds: u64,
    /// Sub-second nanoseconds (`0..1_000_000_000`).
    pub nanoseconds: u32,
}

impl PtpTimestamp {
    /// Zero PTP timestamp (`0` s, `0` ns).
    pub const ZERO: Self = Self {
        seconds: 0,
        nanoseconds: 0,
    };

    /// Constructs a validated PTP timestamp, returning `None` when `seconds >= 2^48` or
    /// `nanoseconds >= 1_000_000_000`.
    pub const fn new(seconds: u64, nanoseconds: u32) -> Option<Self> {
        if seconds > PTP_MAX_SECONDS || nanoseconds >= PTP_NS_PER_SEC {
            return None;
        }
        Some(Self {
            seconds,
            nanoseconds,
        })
    }

    /// Converts a monotonic or epoch nanosecond count into a [`PtpTimestamp`] without 64-bit
    /// division.
    pub const fn from_total_ns(total_ns: u64) -> Self {
        let (seconds, nanoseconds) = div_rem_1e9(total_ns);
        Self {
            seconds,
            nanoseconds,
        }
    }

    /// Converts this timestamp into total nanoseconds when representable in `u64` and
    /// `nanoseconds < 1_000_000_000`.
    pub const fn to_total_ns(self) -> Option<u64> {
        if self.nanoseconds >= PTP_NS_PER_SEC {
            return None;
        }
        let Some(sec_ns) = self.seconds.checked_mul(PTP_NS_PER_SEC as u64) else {
            return None;
        };
        sec_ns.checked_add(self.nanoseconds as u64)
    }

    /// Returns `true` when `seconds < 2^48` and `nanoseconds < 1_000_000_000`.
    pub const fn is_valid(self) -> bool {
        self.seconds <= PTP_MAX_SECONDS && self.nanoseconds < PTP_NS_PER_SEC
    }

    /// Computes the signed difference `a - b` in nanoseconds, returning `None` if either
    /// timestamp has invalid nanoseconds or if the result overflows `i64`.
    pub const fn diff_ns(a: Self, b: Self) -> Option<i64> {
        if a.nanoseconds >= PTP_NS_PER_SEC || b.nanoseconds >= PTP_NS_PER_SEC {
            return None;
        }
        let ns_raw = (a.nanoseconds as i64) - (b.nanoseconds as i64);
        let (sec, ns) = if a.seconds >= b.seconds {
            let ds = a.seconds - b.seconds;
            if ds > i64::MAX as u64 {
                return None;
            }
            let mut s = ds as i64;
            let mut n = ns_raw;
            if s > 0 && n < 0 {
                s -= 1;
                n += PTP_NS_PER_SEC as i64;
            }
            (s, n)
        } else {
            let ds = b.seconds - a.seconds;
            if ds > i64::MAX as u64 {
                return None;
            }
            let mut s = -(ds as i64);
            let mut n = ns_raw;
            if s < 0 && n > 0 {
                s += 1;
                n -= PTP_NS_PER_SEC as i64;
            }
            (s, n)
        };
        let Some(sec_ns) = sec.checked_mul(PTP_NS_PER_SEC as i64) else {
            return None;
        };
        sec_ns.checked_add(ns)
    }

    /// Encodes this timestamp as 48-bit big-endian seconds followed by 32-bit big-endian
    /// nanoseconds.
    pub fn encode(&self, out: &mut [u8; 10]) {
        let s = self.seconds.to_be_bytes();
        out[0] = s[2];
        out[1] = s[3];
        out[2] = s[4];
        out[3] = s[5];
        out[4] = s[6];
        out[5] = s[7];
        let ns = self.nanoseconds.to_be_bytes();
        out[6] = ns[0];
        out[7] = ns[1];
        out[8] = ns[2];
        out[9] = ns[3];
    }

    /// Decodes a 10-byte wire timestamp from `bytes`.
    ///
    /// Returns `Err(Status::BUFFER_TOO_SMALL)` when `bytes.len() < 10`, or
    /// `Err(Status::INVALID_ARGUMENT)` when `nanoseconds >= 1_000_000_000`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 10 {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        let seconds = u64::from_be_bytes([
            0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
        ]);
        let nanoseconds = u32::from_be_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        if nanoseconds >= PTP_NS_PER_SEC {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            seconds,
            nanoseconds,
        })
    }
}

/// IEEE 1588v2 10-byte `PortIdentity` (8-byte EUI-64 clock identity + 16-bit port number).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PtpPortIdentity {
    /// 8-byte IEEE EUI-64 clock identity.
    pub clock_id: [u8; 8],
    /// 1-based PTP port number on that clock.
    pub port_number: u16,
}

impl PtpPortIdentity {
    /// All-zero port identity.
    pub const ZERO: Self = Self {
        clock_id: [0; 8],
        port_number: 0,
    };

    /// Derives an IEEE 1588v2 §7.5.2.2.2 `PortIdentity` from a 6-byte Ethernet MAC address by
    /// inserting `0xFF, 0xFE` between the OUI and NIC octets.
    pub const fn from_mac(mac: MacAddr, port_number: u16) -> Self {
        let b = mac.octets();
        Self {
            clock_id: [b[0], b[1], b[2], 0xFF, 0xFE, b[3], b[4], b[5]],
            port_number,
        }
    }

    /// Encodes this port identity into 10 big-endian wire bytes.
    pub fn encode(&self, out: &mut [u8; 10]) {
        out[0..8].copy_from_slice(&self.clock_id);
        let p = self.port_number.to_be_bytes();
        out[8] = p[0];
        out[9] = p[1];
    }

    /// Decodes a 10-byte wire `PortIdentity` from `bytes`.
    ///
    /// Returns `Err(Status::BUFFER_TOO_SMALL)` when `bytes.len() < 10`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 10 {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        Ok(Self {
            clock_id: [
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ],
            port_number: u16::from_be_bytes([bytes[8], bytes[9]]),
        })
    }
}

/// Parsed 34-byte IEEE 1588v2 common message header (§13.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PtpHeader {
    /// PTPv2 message type.
    pub msg_type: PtpMessageType,
    /// PTP domain number (`0..=255`).
    pub domain_number: u8,
    /// Big-endian 16-bit header `flagField`.
    pub flags: u16,
    /// Whole-nanosecond portion of the signed `correctionField` (`raw_wire >> 16`).
    pub correction_ns: i64,
    /// Originating clock and port identity.
    pub source_port_identity: PtpPortIdentity,
    /// Per-message-type sequence identifier.
    pub sequence_id: u16,
    /// Legacy IEEE 1588v1/v2 `controlField`.
    pub control_field: u8,
    /// Signed base-2 logarithm of the nominal message interval.
    pub log_message_interval: i8,
}

impl PtpHeader {
    /// Constructs a header with zero flags, zero correction, standard `controlField`, and
    /// `log_message_interval = 0`.
    pub const fn new(
        msg_type: PtpMessageType,
        domain_number: u8,
        source_port_identity: PtpPortIdentity,
        sequence_id: u16,
    ) -> Self {
        Self {
            msg_type,
            domain_number,
            flags: 0,
            correction_ns: 0,
            source_port_identity,
            sequence_id,
            control_field: msg_type.control_field(),
            log_message_interval: 0,
        }
    }

    /// Returns `true` when [`PTP_FLAG_TWO_STEP`] is set in [`Self::flags`].
    pub const fn is_two_step(&self) -> bool {
        (self.flags & PTP_FLAG_TWO_STEP) != 0
    }
}

/// Supported IEEE 1588v2 PTPv2 messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PtpMessage {
    /// `Sync` message carrying an estimated or precise master transmit timestamp.
    Sync {
        /// Common 34-byte PTPv2 header.
        header: PtpHeader,
        /// Master origin timestamp (`t1` for one-step clocks).
        origin_timestamp: PtpTimestamp,
    },
    /// `Follow_Up` message carrying the precise master transmit timestamp of a two-step `Sync`.
    FollowUp {
        /// Common 34-byte PTPv2 header.
        header: PtpHeader,
        /// Precise master transmit timestamp (`t1`) paired with the preceding `Sync`.
        precise_origin_timestamp: PtpTimestamp,
    },
    /// `Delay_Req` message emitted by a slave clock to measure end-to-end path delay.
    DelayReq {
        /// Common 34-byte PTPv2 header.
        header: PtpHeader,
        /// Slave origin timestamp (`t3`).
        origin_timestamp: PtpTimestamp,
    },
    /// `Delay_Resp` message returned by a master with its receive timestamp of a `Delay_Req`.
    DelayResp {
        /// Common 34-byte PTPv2 header.
        header: PtpHeader,
        /// Master receive timestamp (`t4`) of the matched `Delay_Req`.
        receive_timestamp: PtpTimestamp,
        /// Port identity of the slave that sent the matched `Delay_Req`.
        requesting_port_identity: PtpPortIdentity,
    },
}

impl PtpMessage {
    /// Returns a reference to the common 34-byte header.
    pub const fn header(&self) -> &PtpHeader {
        match self {
            Self::Sync { header, .. }
            | Self::FollowUp { header, .. }
            | Self::DelayReq { header, .. }
            | Self::DelayResp { header, .. } => header,
        }
    }

    /// Returns the exact wire length in bytes of this message without trailing TLVs.
    pub const fn wire_len(&self) -> usize {
        match self {
            Self::Sync { .. } => PTP_SYNC_MSG_LEN,
            Self::FollowUp { .. } => PTP_FOLLOW_UP_MSG_LEN,
            Self::DelayReq { .. } => PTP_DELAY_REQ_MSG_LEN,
            Self::DelayResp { .. } => PTP_DELAY_RESP_MSG_LEN,
        }
    }

    const fn expected_type(&self) -> PtpMessageType {
        match self {
            Self::Sync { .. } => PtpMessageType::Sync,
            Self::FollowUp { .. } => PtpMessageType::FollowUp,
            Self::DelayReq { .. } => PtpMessageType::DelayReq,
            Self::DelayResp { .. } => PtpMessageType::DelayResp,
        }
    }

    const fn body_timestamp(&self) -> PtpTimestamp {
        match self {
            Self::Sync {
                origin_timestamp, ..
            } => *origin_timestamp,
            Self::FollowUp {
                precise_origin_timestamp,
                ..
            } => *precise_origin_timestamp,
            Self::DelayReq {
                origin_timestamp, ..
            } => *origin_timestamp,
            Self::DelayResp {
                receive_timestamp, ..
            } => *receive_timestamp,
        }
    }
}

/// Encodes a [`PtpMessage`] into `out` in IEEE 1588v2 network byte order.
///
/// Rejects mismatched `header.msg_type` or invalid timestamps with `Err(Status::INVALID_ARGUMENT)`,
/// and short buffers with `Err(Status::BUFFER_TOO_SMALL)`.
pub fn encode_ptp_message(msg: &PtpMessage, out: &mut [u8]) -> Result<usize> {
    let header = msg.header();
    if header.msg_type != msg.expected_type() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let ts = msg.body_timestamp();
    if !ts.is_valid() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let needed = msg.wire_len();
    if out.len() < needed {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    out[0] = header.msg_type.to_u8();
    out[1] = PTP_VERSION_2;
    out[2..4].copy_from_slice(&(needed as u16).to_be_bytes());
    out[4] = header.domain_number;
    out[5] = 0;
    out[6..8].copy_from_slice(&header.flags.to_be_bytes());
    let corr_wire = scale_correction_to_wire(header.correction_ns);
    out[8..16].copy_from_slice(&corr_wire.to_be_bytes());
    out[16..20].fill(0);

    let mut port_buf = [0u8; 10];
    header.source_port_identity.encode(&mut port_buf);
    out[20..30].copy_from_slice(&port_buf);
    out[30..32].copy_from_slice(&header.sequence_id.to_be_bytes());
    out[32] = header.control_field;
    out[33] = header.log_message_interval as u8;

    let mut ts_buf = [0u8; 10];
    ts.encode(&mut ts_buf);
    out[34..44].copy_from_slice(&ts_buf);

    if let PtpMessage::DelayResp {
        requesting_port_identity,
        ..
    } = msg
    {
        requesting_port_identity.encode(&mut port_buf);
        out[44..54].copy_from_slice(&port_buf);
    }

    Ok(needed)
}

/// Parses and validates an untrusted IEEE 1588v2 PTPv2 payload fail-closed.
///
/// Verifies `payload.len() >= PTP_HEADER_LEN`, version nibble `== 2`, a supported
/// [`PtpMessageType`], consistent `messageLength` (`required_len <= message_len <= payload.len()`),
/// and valid nanosecond bounds (`< 1_000_000_000`). Trailing Ethernet padding bytes beyond
/// `messageLength` are ignored.
pub fn parse_ptp_message(payload: &[u8]) -> Result<PtpMessage> {
    if payload.len() < PTP_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    let msg_type = PtpMessageType::from_u8(payload[0] & 0x0F).ok_or(Status::INVALID_ARGUMENT)?;
    if (payload[1] & 0x0F) != PTP_VERSION_2 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let msg_len = usize::from(u16::from_be_bytes([payload[2], payload[3]]));
    let required_len = msg_type.wire_len();
    if msg_len < required_len || msg_len > payload.len() {
        return Err(Status::INVALID_ARGUMENT);
    }

    let raw_corr = i64::from_be_bytes([
        payload[8],
        payload[9],
        payload[10],
        payload[11],
        payload[12],
        payload[13],
        payload[14],
        payload[15],
    ]);
    let source_port_identity =
        PtpPortIdentity::decode(&payload[20..30]).map_err(|_| Status::INVALID_ARGUMENT)?;

    let header = PtpHeader {
        msg_type,
        domain_number: payload[4],
        flags: u16::from_be_bytes([payload[6], payload[7]]),
        correction_ns: raw_corr >> 16,
        source_port_identity,
        sequence_id: u16::from_be_bytes([payload[30], payload[31]]),
        control_field: payload[32],
        log_message_interval: payload[33] as i8,
    };

    let ts = PtpTimestamp::decode(&payload[34..44]).map_err(|_| Status::INVALID_ARGUMENT)?;
    match msg_type {
        PtpMessageType::Sync => Ok(PtpMessage::Sync {
            header,
            origin_timestamp: ts,
        }),
        PtpMessageType::FollowUp => Ok(PtpMessage::FollowUp {
            header,
            precise_origin_timestamp: ts,
        }),
        PtpMessageType::DelayReq => Ok(PtpMessage::DelayReq {
            header,
            origin_timestamp: ts,
        }),
        PtpMessageType::DelayResp => {
            let requesting_port_identity =
                PtpPortIdentity::decode(&payload[44..54]).map_err(|_| Status::INVALID_ARGUMENT)?;
            Ok(PtpMessage::DelayResp {
                header,
                receive_timestamp: ts,
                requesting_port_identity,
            })
        }
    }
}

/// Encodes a Layer 2 Ethernet II PTPv2 frame (`ethertype = 0x88F7`) into `out`.
///
/// Returns `Ok(ETHERNET_HEADER_LEN + msg.wire_len())` on success, `Err(Status::BUFFER_TOO_SMALL)`
/// when `out` cannot hold the complete frame, or `Err(Status::INVALID_ARGUMENT)` when `msg` is
/// invalid.
pub fn build_ptp_l2_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    msg: &PtpMessage,
    out: &mut [u8],
) -> Result<usize> {
    let needed = ETHERNET_HEADER_LEN + msg.wire_len();
    if out.len() < needed {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    let msg_len = encode_ptp_message(msg, &mut out[ETHERNET_HEADER_LEN..needed])?;
    let eth = EthernetHeader {
        dst_mac,
        src_mac,
        ethertype: ETHERTYPE_PTP,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;
    Ok(ETHERNET_HEADER_LEN + msg_len)
}

/// Encodes an Ethernet II + IPv4 + UDP PTPv2 frame into `out`.
///
/// Uses [`PTP_UDP_EVENT_PORT`] (`319`) for `Sync` and `Delay_Req` and [`PTP_UDP_GENERAL_PORT`]
/// (`320`) for `Follow_Up` and `Delay_Resp`. Rejects unspecified `src_ip` or `dst_ip` with
/// `Err(Status::INVALID_ARGUMENT)` and short buffers with `Err(Status::BUFFER_TOO_SMALL)`.
pub fn build_ptp_udp_frame(
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_mac: MacAddr,
    dst_ip: Ipv4Addr,
    msg: &PtpMessage,
    out: &mut [u8],
) -> Result<usize> {
    if src_ip.is_unspecified() || dst_ip.is_unspecified() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let mut payload = [0u8; PTP_DELAY_RESP_MSG_LEN];
    let payload_len = encode_ptp_message(msg, &mut payload)?;
    let port = if msg.header().msg_type.is_event() {
        PTP_UDP_EVENT_PORT
    } else {
        PTP_UDP_GENERAL_PORT
    };
    let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, port, port);
    params.identification = msg.header().sequence_id;
    build_eth_ipv4_udp(&params, &payload[..payload_len], out)
}

/// Validated PTPv2 message parsed from a Layer 2 (`0x88F7`) or IPv4 UDP (`319`/`320`) Ethernet
/// frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParsedPtpFrame {
    /// Transport framing that carried this PTPv2 message.
    pub transport: PtpTransport,
    /// Source Ethernet MAC address.
    pub src_mac: MacAddr,
    /// Source IPv4 address for UDPv4 frames, or `None` for Layer 2 `0x88F7` frames.
    pub src_ip: Option<Ipv4Addr>,
    /// Validated PTPv2 message.
    pub message: PtpMessage,
}

/// Returns `true` when `frame` is a Layer 2 `0x88F7` frame or an IPv4 UDP frame targeting port
/// `319` or `320`.
pub(crate) fn is_ptp_candidate_frame(frame: &[u8]) -> bool {
    if frame.len() < ETHERNET_HEADER_LEN {
        return false;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    if ethertype == ETHERTYPE_PTP {
        return true;
    }
    if ethertype != ETHERTYPE_IPV4 {
        return false;
    }
    let ip = &frame[ETHERNET_HEADER_LEN..];
    if ip.len() < IPV4_MIN_HEADER_LEN || (ip[0] >> 4) != 4 {
        return false;
    }
    let ihl = usize::from(ip[0] & 0x0F) * 4;
    if ihl < IPV4_MIN_HEADER_LEN || ihl > ip.len() {
        return false;
    }
    if ip[9] != IP_PROTO_UDP {
        return false;
    }
    let udp = &ip[ihl..];
    if udp.len() < UDP_HEADER_LEN {
        return false;
    }
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    dst_port == PTP_UDP_EVENT_PORT || dst_port == PTP_UDP_GENERAL_PORT
}

/// Parses an untrusted Ethernet II frame carrying a Layer 2 (`0x88F7`) or IPv4 UDP (`319`/`320`)
/// PTPv2 message fail-closed.
///
/// For IPv4 UDP frames, verifies the IPv4 header checksum, rejects IPv4 fragments, validates the
/// UDP length and checksum, and enforces event messages on port `319` and general messages on
/// port `320`.
pub fn parse_ptp_ethernet_frame(frame: &[u8]) -> Result<ParsedPtpFrame> {
    let (eth, eth_payload) = EthernetHeader::parse(frame)?;
    match eth.ethertype {
        ETHERTYPE_PTP => {
            let message = parse_ptp_message(eth_payload)?;
            Ok(ParsedPtpFrame {
                transport: PtpTransport::Layer2,
                src_mac: eth.src_mac,
                src_ip: None,
                message,
            })
        }
        ETHERTYPE_IPV4 => {
            let parsed = parse_eth_ipv4_udp(frame).map_err(|_| Status::INVALID_ARGUMENT)?;
            if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
                return Err(Status::INVALID_ARGUMENT);
            }
            if parsed.udp.dst_port != PTP_UDP_EVENT_PORT
                && parsed.udp.dst_port != PTP_UDP_GENERAL_PORT
            {
                return Err(Status::INVALID_ARGUMENT);
            }
            let message = parse_ptp_message(parsed.payload)?;
            let expected_port = if message.header().msg_type.is_event() {
                PTP_UDP_EVENT_PORT
            } else {
                PTP_UDP_GENERAL_PORT
            };
            if parsed.udp.dst_port != expected_port {
                return Err(Status::INVALID_ARGUMENT);
            }
            Ok(ParsedPtpFrame {
                transport: PtpTransport::UdpIpv4,
                src_mac: parsed.eth.src_mac,
                src_ip: Some(parsed.ipv4.src_ip),
                message,
            })
        }
        _ => Err(Status::INVALID_ARGUMENT),
    }
}

/// Latest clock offset and mean path delay sample produced by [`PtpV2Client`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PtpClockSample {
    /// Port identity of the master clock that produced the latest `Sync` measurement.
    pub master_port: PtpPortIdentity,
    /// Sequence identifier of the PTPv2 message that triggered this update.
    pub sequence_id: u16,
    /// Instantaneous `offsetFromMaster` in nanoseconds (`T_slave - T_master`).
    pub offset_ns: i64,
    /// Instantaneous end-to-end `meanPathDelay` in nanoseconds (`(m2s + s2m) / 2`).
    pub mean_path_delay_ns: i64,
    /// Exponentially smoothed clock offset in nanoseconds.
    pub smoothed_offset_ns: i64,
    /// Exponentially smoothed mean path delay in nanoseconds.
    pub smoothed_delay_ns: i64,
    /// Monotonic local millisecond timestamp when this sample was recorded.
    pub updated_ms: u32,
}

/// Saturating protocol counters maintained by [`PtpV2Client`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PtpStats {
    /// Total valid `Sync` messages accepted for the configured domain.
    pub sync_received: u32,
    /// Total valid `Follow_Up` messages accepted for the configured domain.
    pub follow_up_received: u32,
    /// Total `Delay_Req` frames emitted by [`PtpV2Client::poll_tx`].
    pub delay_req_sent: u32,
    /// Total matched `Delay_Resp` messages accepted for this client.
    pub delay_resp_received: u32,
    /// Total clock sample updates produced.
    pub clock_updates: u32,
    /// Total valid PTPv2 frames discarded because `domainNumber` did not match.
    pub domain_mismatches: u32,
    /// Total malformed PTPv2 frames rejected fail-closed.
    pub malformed_frames: u32,
    /// Peak observed absolute clock offset `|offset_ns|` in nanoseconds.
    pub max_abs_offset_ns: u64,
}

impl PtpStats {
    /// Returns zeroed counters usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            sync_received: 0,
            follow_up_received: 0,
            delay_req_sent: 0,
            delay_resp_received: 0,
            clock_updates: 0,
            domain_mismatches: 0,
            malformed_frames: 0,
            max_abs_offset_ns: 0,
        }
    }
}

/// Outcome of processing an incoming Ethernet II frame in [`PtpV2Client::handle_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PtpRxEvent {
    /// Frame was not PTP, belonged to another domain/peer, or awaited a follow-up message.
    Ignored,
    /// Clock offset and/or mean path delay estimate was updated.
    ClockUpdated(PtpClockSample),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingSync {
    master_port: PtpPortIdentity,
    sequence_id: u16,
    rx_ts: PtpTimestamp,
    sync_correction_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingDelayReq {
    sequence_id: u16,
    tx_ts: PtpTimestamp,
}

/// Zero-allocation `#![no_std]` IEEE 1588v2 end-to-end (E2E) slave clock client.
///
/// Accepts both Layer 2 (`0x88F7`) and IPv4 UDP (`319`/`320`) PTPv2 frames, supports both
/// one-step `Sync` and two-step `Sync` + `Follow_Up` masters, schedules periodic `Delay_Req`
/// exchanges via [`Self::poll_tx`], matches `Delay_Resp` replies to compute `meanPathDelay` and
/// `offsetFromMaster`, and tracks constant-shift EMA estimates without heap allocation,
/// floating-point math, 64-bit division, or variable 64-bit shifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtpV2Client {
    local_mac: MacAddr,
    port_identity: PtpPortIdentity,
    transport: PtpTransport,
    domain_number: u8,
    local_ip: Option<Ipv4Addr>,
    delay_req_interval_ms: u32,
    sync_timeout_ms: u32,
    filter_shift: u8,
    next_delay_seq: u16,
    pending_sync: Option<PendingSync>,
    pending_delay_req: Option<PendingDelayReq>,
    last_m2s_ns: Option<i64>,
    last_sync_master: Option<PtpPortIdentity>,
    last_sync_ms: Option<u32>,
    next_delay_req_ms: Option<u32>,
    has_delay_measurement: bool,
    mean_path_delay_ns: i64,
    smoothed_offset_ns: i64,
    smoothed_delay_ns: i64,
    last_sample: Option<PtpClockSample>,
    stats: PtpStats,
}

impl PtpV2Client {
    /// Creates a Layer 2 PTPv2 slave client for `local_mac` on domain `0`, port `1`, with
    /// default cadence (`1_000` ms `Delay_Req`, `5_000` ms sync timeout, EMA shift `2`).
    pub const fn new(local_mac: MacAddr) -> Self {
        Self {
            local_mac,
            port_identity: PtpPortIdentity::from_mac(local_mac, 1),
            transport: PtpTransport::Layer2,
            domain_number: PTP_DEFAULT_DOMAIN,
            local_ip: None,
            delay_req_interval_ms: PTP_DEFAULT_DELAY_REQ_INTERVAL_MS,
            sync_timeout_ms: PTP_DEFAULT_SYNC_TIMEOUT_MS,
            filter_shift: PTP_DEFAULT_FILTER_SHIFT,
            next_delay_seq: 0,
            pending_sync: None,
            pending_delay_req: None,
            last_m2s_ns: None,
            last_sync_master: None,
            last_sync_ms: None,
            next_delay_req_ms: None,
            has_delay_measurement: false,
            mean_path_delay_ns: 0,
            smoothed_offset_ns: 0,
            smoothed_delay_ns: 0,
            last_sample: None,
            stats: PtpStats::zero(),
        }
    }

    /// Selects the wire transport used when transmitting `Delay_Req` frames.
    pub const fn with_transport(mut self, transport: PtpTransport) -> Self {
        self.transport = transport;
        self
    }

    /// Sets the IEEE 1588v2 domain number accepted and transmitted by this client.
    pub const fn with_domain(mut self, domain_number: u8) -> Self {
        self.domain_number = domain_number;
        self
    }

    /// Overrides the 16-bit port number in this client's [`PtpPortIdentity`].
    pub const fn with_port_number(mut self, port_number: u16) -> Self {
        self.port_identity.port_number = port_number;
        self
    }

    /// Configures the local IPv4 source address used for [`PtpTransport::UdpIpv4`] `Delay_Req`
    /// frames (`0.0.0.0` is normalized to `None`).
    pub const fn with_local_ip(mut self, local_ip: Option<Ipv4Addr>) -> Self {
        self.local_ip = match local_ip {
            Some(ip) if !ip.is_unspecified() => Some(ip),
            _ => None,
        };
        self
    }

    /// Sets the `Delay_Req` transmission interval in milliseconds (`0` is clamped to `1`).
    pub const fn with_delay_req_interval_ms(mut self, interval_ms: u32) -> Self {
        self.delay_req_interval_ms = clamp_nonzero_ms(interval_ms);
        self
    }

    /// Sets the sync lock timeout in milliseconds (`0` is clamped to `1`).
    pub const fn with_sync_timeout_ms(mut self, timeout_ms: u32) -> Self {
        self.sync_timeout_ms = clamp_nonzero_ms(timeout_ms);
        self
    }

    /// Sets the constant-shift EMA smoothing exponent clamped to `0..=4` (`0` disables smoothing).
    pub const fn with_filter_shift(mut self, shift: u8) -> Self {
        self.filter_shift = if shift > 4 { 4 } else { shift };
        self
    }

    /// Returns the local hardware Ethernet MAC address.
    pub const fn local_mac(&self) -> MacAddr {
        self.local_mac
    }

    /// Returns this client's IEEE 1588v2 [`PtpPortIdentity`].
    pub const fn port_identity(&self) -> PtpPortIdentity {
        self.port_identity
    }

    /// Returns the configured [`PtpTransport`] for outgoing `Delay_Req` frames.
    pub const fn transport(&self) -> PtpTransport {
        self.transport
    }

    /// Returns the configured PTPv2 domain number.
    pub const fn domain_number(&self) -> u8 {
        self.domain_number
    }

    /// Returns the configured non-unspecified local IPv4 address for UDPv4 transport, if any.
    pub const fn local_ip(&self) -> Option<Ipv4Addr> {
        self.local_ip
    }

    /// Updates the local IPv4 source address used for [`PtpTransport::UdpIpv4`] `Delay_Req`
    /// frames (`0.0.0.0` is normalized to `None`).
    pub fn set_local_ip(&mut self, local_ip: Option<Ipv4Addr>) {
        self.local_ip = match local_ip {
            Some(ip) if !ip.is_unspecified() => Some(ip),
            _ => None,
        };
    }

    /// Returns the most recent [`PtpClockSample`], or `None` before the first completed sync.
    pub const fn last_sample(&self) -> Option<PtpClockSample> {
        self.last_sample
    }

    /// Returns the latest instantaneous `offsetFromMaster` in nanoseconds, if available.
    pub const fn offset_ns(&self) -> Option<i64> {
        match self.last_sample {
            Some(sample) => Some(sample.offset_ns),
            None => None,
        }
    }

    /// Returns the latest instantaneous `meanPathDelay` in nanoseconds (`0` before the first
    /// `Delay_Resp`).
    pub const fn mean_path_delay_ns(&self) -> i64 {
        self.mean_path_delay_ns
    }

    /// Returns the exponentially smoothed clock offset in nanoseconds.
    pub const fn smoothed_offset_ns(&self) -> i64 {
        self.smoothed_offset_ns
    }

    /// Returns the exponentially smoothed mean path delay in nanoseconds.
    pub const fn smoothed_delay_ns(&self) -> i64 {
        self.smoothed_delay_ns
    }

    /// Returns `true` when a completed `Sync` has been observed within `sync_timeout_ms` of
    /// `now_ms` using wrap-safe 32-bit modular arithmetic.
    pub const fn is_locked(&self, now_ms: u32) -> bool {
        match self.last_sync_ms {
            Some(last_ms) => now_ms.wrapping_sub(last_ms) <= self.sync_timeout_ms,
            None => false,
        }
    }

    /// Returns a snapshot of cumulative saturating protocol counters.
    pub const fn stats(&self) -> PtpStats {
        self.stats
    }

    /// Clears pending handshake state, timers, and clock estimates while preserving
    /// configuration and cumulative statistics.
    pub fn reset(&mut self) {
        self.pending_sync = None;
        self.pending_delay_req = None;
        self.last_m2s_ns = None;
        self.last_sync_master = None;
        self.last_sync_ms = None;
        self.next_delay_req_ms = None;
        self.has_delay_measurement = false;
        self.mean_path_delay_ns = 0;
        self.smoothed_offset_ns = 0;
        self.smoothed_delay_ns = 0;
        self.last_sample = None;
    }

    /// Returns the monotonic millisecond timestamp when the next `Delay_Req` frame is due, or
    /// `None` when idle or when UDPv4 transport lacks a valid local IPv4 address.
    pub const fn next_action_ms(&self) -> Option<u32> {
        match self.transport {
            PtpTransport::Layer2 => self.next_delay_req_ms,
            PtpTransport::UdpIpv4 => match self.local_ip {
                Some(ip) if !ip.is_unspecified() => self.next_delay_req_ms,
                _ => None,
            },
        }
    }

    /// Inspects an untrusted incoming Ethernet II frame at monotonic millisecond timestamp
    /// `now_ms` and nanosecond receive timestamp `rx_ts_ns`.
    ///
    /// Non-PTP frames return `Ok(PtpRxEvent::Ignored)` without altering statistics. Corrupt
    /// Layer 2 `0x88F7` or IPv4 UDP `319`/`320` frames increment [`PtpStats::malformed_frames`]
    /// and return `Err(Status::INVALID_ARGUMENT)`.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        now_ms: u32,
        rx_ts_ns: u64,
    ) -> Result<PtpRxEvent> {
        if !is_ptp_candidate_frame(frame) {
            return Ok(PtpRxEvent::Ignored);
        }

        let parsed = match parse_ptp_ethernet_frame(frame) {
            Ok(p) => p,
            Err(err) => {
                self.stats.malformed_frames = self.stats.malformed_frames.saturating_add(1);
                return Err(err);
            }
        };

        let header = *parsed.message.header();
        if header.domain_number != self.domain_number {
            self.stats.domain_mismatches = self.stats.domain_mismatches.saturating_add(1);
            return Ok(PtpRxEvent::Ignored);
        }
        if header.source_port_identity == self.port_identity {
            return Ok(PtpRxEvent::Ignored);
        }

        match parsed.message {
            PtpMessage::Sync {
                header,
                origin_timestamp,
            } => {
                self.stats.sync_received = self.stats.sync_received.saturating_add(1);
                let rx_ts = PtpTimestamp::from_total_ns(rx_ts_ns);
                if header.is_two_step() {
                    self.pending_sync = Some(PendingSync {
                        master_port: header.source_port_identity,
                        sequence_id: header.sequence_id,
                        rx_ts,
                        sync_correction_ns: header.correction_ns,
                    });
                    return Ok(PtpRxEvent::Ignored);
                }
                self.pending_sync = None;
                let Some(raw_diff) = PtpTimestamp::diff_ns(rx_ts, origin_timestamp) else {
                    self.stats.malformed_frames = self.stats.malformed_frames.saturating_add(1);
                    return Err(Status::INVALID_ARGUMENT);
                };
                let m2s = raw_diff.saturating_sub(header.correction_ns);
                let sample = self.apply_m2s_measurement(
                    header.source_port_identity,
                    header.sequence_id,
                    m2s,
                    now_ms,
                );
                Ok(PtpRxEvent::ClockUpdated(sample))
            }
            PtpMessage::FollowUp {
                header,
                precise_origin_timestamp,
            } => {
                self.stats.follow_up_received = self.stats.follow_up_received.saturating_add(1);
                let Some(pending) = self.pending_sync else {
                    return Ok(PtpRxEvent::Ignored);
                };
                if pending.master_port != header.source_port_identity
                    || pending.sequence_id != header.sequence_id
                {
                    return Ok(PtpRxEvent::Ignored);
                }
                self.pending_sync = None;
                let Some(raw_diff) = PtpTimestamp::diff_ns(pending.rx_ts, precise_origin_timestamp)
                else {
                    self.stats.malformed_frames = self.stats.malformed_frames.saturating_add(1);
                    return Err(Status::INVALID_ARGUMENT);
                };
                let total_corr = pending
                    .sync_correction_ns
                    .saturating_add(header.correction_ns);
                let m2s = raw_diff.saturating_sub(total_corr);
                let sample = self.apply_m2s_measurement(
                    header.source_port_identity,
                    header.sequence_id,
                    m2s,
                    now_ms,
                );
                Ok(PtpRxEvent::ClockUpdated(sample))
            }
            PtpMessage::DelayReq { .. } => Ok(PtpRxEvent::Ignored),
            PtpMessage::DelayResp {
                header,
                receive_timestamp,
                requesting_port_identity,
            } => {
                if requesting_port_identity != self.port_identity {
                    return Ok(PtpRxEvent::Ignored);
                }
                let Some(pending_req) = self.pending_delay_req else {
                    return Ok(PtpRxEvent::Ignored);
                };
                if pending_req.sequence_id != header.sequence_id {
                    return Ok(PtpRxEvent::Ignored);
                }
                self.stats.delay_resp_received = self.stats.delay_resp_received.saturating_add(1);
                self.pending_delay_req = None;

                let Some(m2s) = self.last_m2s_ns else {
                    return Ok(PtpRxEvent::Ignored);
                };
                let Some(raw_s2m) = PtpTimestamp::diff_ns(receive_timestamp, pending_req.tx_ts)
                else {
                    self.stats.malformed_frames = self.stats.malformed_frames.saturating_add(1);
                    return Err(Status::INVALID_ARGUMENT);
                };
                let s2m = raw_s2m.saturating_sub(header.correction_ns);
                let delay_ns = avg_sum_i64(m2s, s2m);
                let offset_ns = avg_diff_i64(m2s, s2m);

                self.mean_path_delay_ns = delay_ns;
                if !self.has_delay_measurement {
                    self.smoothed_delay_ns = delay_ns;
                    self.has_delay_measurement = true;
                } else {
                    let delta = delay_ns.saturating_sub(self.smoothed_delay_ns);
                    self.smoothed_delay_ns = self
                        .smoothed_delay_ns
                        .saturating_add(shift_right_i64(delta, self.filter_shift));
                }

                let master_port = self.last_sync_master.unwrap_or(header.source_port_identity);
                let sample =
                    self.record_clock_sample(master_port, header.sequence_id, offset_ns, now_ms);
                Ok(PtpRxEvent::ClockUpdated(sample))
            }
        }
    }

    /// Emits a due `Delay_Req` frame over the configured [`PtpTransport`] into `out`.
    ///
    /// Returns `Ok(None)` before the first completed `Sync`, when sync lock has timed out, when
    /// `delay_req_interval_ms` has not elapsed, or when [`PtpTransport::UdpIpv4`] has no valid
    /// local IPv4 address. On `Err(Status::BUFFER_TOO_SMALL)`, sequence number, timers, and
    /// counters are preserved unchanged so a retry with a larger buffer succeeds cleanly.
    pub fn poll_tx(&mut self, now_ms: u32, tx_ts_ns: u64, out: &mut [u8]) -> Result<Option<usize>> {
        let Some(due_ms) = self.next_delay_req_ms else {
            return Ok(None);
        };
        if !self.is_locked(now_ms) {
            self.next_delay_req_ms = None;
            return Ok(None);
        }
        if !is_time_due(now_ms, due_ms) {
            return Ok(None);
        }

        let seq = self.next_delay_seq;
        let tx_ts = PtpTimestamp::from_total_ns(tx_ts_ns);
        let mut header = PtpHeader::new(
            PtpMessageType::DelayReq,
            self.domain_number,
            self.port_identity,
            seq,
        );
        header.log_message_interval = PTP_LOG_INTERVAL_UNSPECIFIED;
        let msg = PtpMessage::DelayReq {
            header,
            origin_timestamp: tx_ts,
        };

        let len = match self.transport {
            PtpTransport::Layer2 => {
                build_ptp_l2_frame(self.local_mac, PTP_L2_MULTICAST_MAC, &msg, out)?
            }
            PtpTransport::UdpIpv4 => {
                let Some(src_ip) = self.local_ip else {
                    return Ok(None);
                };
                if src_ip.is_unspecified() {
                    return Ok(None);
                }
                build_ptp_udp_frame(
                    self.local_mac,
                    src_ip,
                    PTP_IPV4_MULTICAST_MAC,
                    PTP_IPV4_MULTICAST_IP,
                    &msg,
                    out,
                )?
            }
        };

        self.next_delay_seq = seq.wrapping_add(1);
        self.pending_delay_req = Some(PendingDelayReq {
            sequence_id: seq,
            tx_ts,
        });
        self.next_delay_req_ms = Some(now_ms.wrapping_add(self.delay_req_interval_ms));
        self.stats.delay_req_sent = self.stats.delay_req_sent.saturating_add(1);
        Ok(Some(len))
    }

    fn apply_m2s_measurement(
        &mut self,
        master_port: PtpPortIdentity,
        sequence_id: u16,
        m2s_ns: i64,
        now_ms: u32,
    ) -> PtpClockSample {
        self.last_m2s_ns = Some(m2s_ns);
        self.last_sync_master = Some(master_port);
        self.last_sync_ms = Some(now_ms);
        if self.next_delay_req_ms.is_none() {
            self.next_delay_req_ms = Some(now_ms);
        }
        let offset_ns = m2s_ns.saturating_sub(self.mean_path_delay_ns);
        self.record_clock_sample(master_port, sequence_id, offset_ns, now_ms)
    }

    fn record_clock_sample(
        &mut self,
        master_port: PtpPortIdentity,
        sequence_id: u16,
        offset_ns: i64,
        now_ms: u32,
    ) -> PtpClockSample {
        if self.last_sample.is_none() {
            self.smoothed_offset_ns = offset_ns;
        } else {
            let delta = offset_ns.saturating_sub(self.smoothed_offset_ns);
            self.smoothed_offset_ns = self
                .smoothed_offset_ns
                .saturating_add(shift_right_i64(delta, self.filter_shift));
        }

        let abs_offset = offset_ns.unsigned_abs();
        if abs_offset > self.stats.max_abs_offset_ns {
            self.stats.max_abs_offset_ns = abs_offset;
        }
        self.stats.clock_updates = self.stats.clock_updates.saturating_add(1);

        let sample = PtpClockSample {
            master_port,
            sequence_id,
            offset_ns,
            mean_path_delay_ns: self.mean_path_delay_ns,
            smoothed_offset_ns: self.smoothed_offset_ns,
            smoothed_delay_ns: self.smoothed_delay_ns,
            updated_ms: now_ms,
        };
        self.last_sample = Some(sample);
        sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLAVE_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const MASTER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    const SLAVE_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const MASTER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 1);

    const MASTER_PORT: PtpPortIdentity = PtpPortIdentity::from_mac(MASTER_MAC, 1);

    const CONST_CLIENT: PtpV2Client = PtpV2Client::new(SLAVE_MAC)
        .with_transport(PtpTransport::UdpIpv4)
        .with_domain(4)
        .with_port_number(2)
        .with_local_ip(Some(SLAVE_IP))
        .with_delay_req_interval_ms(500)
        .with_sync_timeout_ms(2_500)
        .with_filter_shift(3);

    #[test]
    fn const_construction_and_defaults() {
        let base = PtpV2Client::new(SLAVE_MAC);
        assert_eq!(base.local_mac(), SLAVE_MAC);
        assert_eq!(
            base.port_identity(),
            PtpPortIdentity {
                clock_id: [0x02, 0x11, 0x22, 0xFF, 0xFE, 0x33, 0x44, 0x55],
                port_number: 1,
            }
        );
        assert_eq!(base.transport(), PtpTransport::Layer2);
        assert_eq!(base.domain_number(), PTP_DEFAULT_DOMAIN);
        assert_eq!(base.local_ip(), None);
        assert_eq!(base.last_sample(), None);
        assert_eq!(base.offset_ns(), None);
        assert_eq!(base.mean_path_delay_ns(), 0);
        assert_eq!(base.smoothed_offset_ns(), 0);
        assert_eq!(base.smoothed_delay_ns(), 0);
        assert!(!base.is_locked(0));
        assert_eq!(base.next_action_ms(), None);
        assert_eq!(base.stats(), PtpStats::zero());

        let custom = CONST_CLIENT;
        assert_eq!(custom.transport(), PtpTransport::UdpIpv4);
        assert_eq!(custom.domain_number(), 4);
        assert_eq!(custom.port_identity().port_number, 2);
        assert_eq!(custom.local_ip(), Some(SLAVE_IP));

        // Unspecified IP is normalized to None; zero intervals clamp to 1; shift clamps to 4.
        let clamped = PtpV2Client::new(SLAVE_MAC)
            .with_local_ip(Some(Ipv4Addr::UNSPECIFIED))
            .with_delay_req_interval_ms(0)
            .with_sync_timeout_ms(0)
            .with_filter_shift(9);
        assert_eq!(clamped.local_ip(), None);
        assert_eq!(clamped.delay_req_interval_ms, 1);
        assert_eq!(clamped.sync_timeout_ms, 1);
        assert_eq!(clamped.filter_shift, 4);
    }

    #[test]
    fn timestamp_div_rem_diff_and_wire_roundtrip() {
        for (total, exp_sec, exp_ns) in [
            (0u64, 0u64, 0u32),
            (1, 0, 1),
            (999_999_999, 0, 999_999_999),
            (1_000_000_000, 1, 0),
            (1_000_000_001, 1, 1),
            (1_764_315_142_123_456_789, 1_764_315_142, 123_456_789),
            (u64::MAX - 1, 18_446_744_073, 709_551_614),
            (u64::MAX, 18_446_744_073, 709_551_615),
        ] {
            let ts = PtpTimestamp::from_total_ns(total);
            assert!(ts.is_valid());
            assert_eq!(ts.seconds, exp_sec);
            assert_eq!(ts.nanoseconds, exp_ns);
            assert_eq!(ts.to_total_ns(), Some(total));
        }

        // Valid 48-bit boundary and rejection above 48-bit seconds or >= 1e9 ns.
        let max_ts = PtpTimestamp::new(PTP_MAX_SECONDS, PTP_NS_PER_SEC - 1).unwrap();
        let mut wire = [0u8; 10];
        max_ts.encode(&mut wire);
        assert_eq!(PtpTimestamp::decode(&wire), Ok(max_ts));
        assert_eq!(PtpTimestamp::new(1u64 << 48, 0), None);
        assert_eq!(PtpTimestamp::new(0, PTP_NS_PER_SEC), None);
        assert_eq!(
            PtpTimestamp::decode(&wire[..9]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        wire[6..10].copy_from_slice(&PTP_NS_PER_SEC.to_be_bytes());
        assert_eq!(PtpTimestamp::decode(&wire), Err(Status::INVALID_ARGUMENT));

        // Signed difference across second boundaries and overflow edges.
        let a = PtpTimestamp::new(100, 200_000_000).unwrap();
        let b = PtpTimestamp::new(99, 700_000_000).unwrap();
        assert_eq!(PtpTimestamp::diff_ns(a, b), Some(500_000_000));
        assert_eq!(PtpTimestamp::diff_ns(b, a), Some(-500_000_000));

        let edge_hi = PtpTimestamp::new(9_223_372_037, 0).unwrap();
        let edge_lo = PtpTimestamp::new(0, 500_000_000).unwrap();
        assert_eq!(
            PtpTimestamp::diff_ns(edge_hi, edge_lo),
            Some(9_223_372_036_500_000_000)
        );
        assert_eq!(
            PtpTimestamp::diff_ns(edge_lo, edge_hi),
            Some(-9_223_372_036_500_000_000)
        );
        let overflow_ts = PtpTimestamp::new(10_000_000_000, 0).unwrap();
        assert_eq!(PtpTimestamp::diff_ns(overflow_ts, PtpTimestamp::ZERO), None);
        assert_eq!(PtpTimestamp::diff_ns(PtpTimestamp::ZERO, overflow_ts), None);
    }

    #[test]
    fn wire_l2_and_udp_roundtrip_and_fail_closed_checks() {
        let mut hdr_sync = PtpHeader::new(PtpMessageType::Sync, 3, MASTER_PORT, 0x1234);
        hdr_sync.flags = PTP_FLAG_TWO_STEP;
        hdr_sync.correction_ns = -42_500;
        hdr_sync.log_message_interval = -3;
        let sync_msg = PtpMessage::Sync {
            header: hdr_sync,
            origin_timestamp: PtpTimestamp::new(1_700_000_000, 123_456_789).unwrap(),
        };

        let mut hdr_resp = PtpHeader::new(PtpMessageType::DelayResp, 3, MASTER_PORT, 0x5678);
        hdr_resp.correction_ns = 12_345;
        let resp_msg = PtpMessage::DelayResp {
            header: hdr_resp,
            receive_timestamp: PtpTimestamp::new(1_700_000_001, 987_654_321).unwrap(),
            requesting_port_identity: PtpPortIdentity::from_mac(SLAVE_MAC, 1),
        };

        // L2 Sync + Delay_Resp roundtrips.
        let mut l2_buf = [0u8; 128];
        let sync_l2_len =
            build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut l2_buf).unwrap();
        assert_eq!(sync_l2_len, PTP_L2_EVENT_FRAME_LEN);
        assert_eq!(
            &l2_buf[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8],
            &[0x02, 0x00]
        );
        let parsed_sync = parse_ptp_ethernet_frame(&l2_buf[..sync_l2_len]).unwrap();
        assert_eq!(parsed_sync.transport, PtpTransport::Layer2);
        assert_eq!(parsed_sync.src_mac, MASTER_MAC);
        assert_eq!(parsed_sync.src_ip, None);
        assert_eq!(parsed_sync.message, sync_msg);

        // Trailing Ethernet padding bytes beyond messageLength are accepted.
        assert_eq!(
            parse_ptp_ethernet_frame(&l2_buf[..64]).unwrap().message,
            sync_msg
        );

        let resp_l2_len =
            build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &resp_msg, &mut l2_buf).unwrap();
        assert_eq!(resp_l2_len, PTP_L2_DELAY_RESP_FRAME_LEN);
        assert_eq!(
            parse_ptp_ethernet_frame(&l2_buf[..resp_l2_len])
                .unwrap()
                .message,
            resp_msg
        );

        // UDPv4 Sync (port 319) + Delay_Resp (port 320) roundtrips.
        let mut udp_buf = [0u8; 128];
        let sync_udp_len = build_ptp_udp_frame(
            MASTER_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &sync_msg,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(sync_udp_len, PTP_UDP_EVENT_FRAME_LEN);
        let parsed_udp_sync = parse_ptp_ethernet_frame(&udp_buf[..sync_udp_len]).unwrap();
        assert_eq!(parsed_udp_sync.transport, PtpTransport::UdpIpv4);
        assert_eq!(parsed_udp_sync.src_ip, Some(MASTER_IP));
        assert_eq!(parsed_udp_sync.message, sync_msg);

        let resp_udp_len = build_ptp_udp_frame(
            MASTER_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &resp_msg,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(resp_udp_len, PTP_UDP_DELAY_RESP_FRAME_LEN);
        let parsed_udp_resp = parse_ptp_ethernet_frame(&udp_buf[..resp_udp_len]).unwrap();
        assert_eq!(parsed_udp_resp.transport, PtpTransport::UdpIpv4);
        assert_eq!(parsed_udp_resp.message, resp_msg);

        // Fail-closed rejections:
        // 1. Bad PTP version.
        let mut bad = [0u8; PTP_L2_EVENT_FRAME_LEN];
        build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut bad).unwrap();
        bad[ETHERNET_HEADER_LEN + 1] = 1;
        assert_eq!(
            parse_ptp_ethernet_frame(&bad),
            Err(Status::INVALID_ARGUMENT)
        );

        // 2. Truncated frame.
        build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut bad).unwrap();
        assert_eq!(
            parse_ptp_ethernet_frame(&bad[..PTP_L2_EVENT_FRAME_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 3. Invalid timestamp nanoseconds >= 1_000_000_000.
        bad[ETHERNET_HEADER_LEN + 40..ETHERNET_HEADER_LEN + 44]
            .copy_from_slice(&PTP_NS_PER_SEC.to_be_bytes());
        assert_eq!(
            parse_ptp_ethernet_frame(&bad),
            Err(Status::INVALID_ARGUMENT)
        );

        // 4. Event message (Sync) carried on general UDP port 320 is rejected.
        let mut raw_sync = [0u8; PTP_SYNC_MSG_LEN];
        encode_ptp_message(&sync_msg, &mut raw_sync).unwrap();
        let wrong_port_params = UdpFrameParams::new(
            MASTER_MAC,
            PTP_IPV4_MULTICAST_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_IP,
            PTP_UDP_GENERAL_PORT,
            PTP_UDP_GENERAL_PORT,
        );
        let wp_len = build_eth_ipv4_udp(&wrong_port_params, &raw_sync, &mut udp_buf).unwrap();
        assert_eq!(
            parse_ptp_ethernet_frame(&udp_buf[..wp_len]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 5. Unspecified IP rejected by UDP builder.
        assert_eq!(
            build_ptp_udp_frame(
                MASTER_MAC,
                Ipv4Addr::UNSPECIFIED,
                PTP_IPV4_MULTICAST_MAC,
                PTP_IPV4_MULTICAST_IP,
                &sync_msg,
                &mut udp_buf,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn one_step_sync_delay_req_and_delay_resp_exact_offset_and_delay() {
        // Slave ahead of master by +50_000 ns; symmetric path delay 10_000 ns;
        // transparent clock correction +1_000 ns on Sync and +500 ns on Delay_Resp.
        let mut client = PtpV2Client::new(SLAVE_MAC).with_filter_shift(0);
        let mut frame = [0u8; 128];

        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 0, MASTER_PORT, 10);
        sync_hdr.correction_ns = 1_000;
        let sync = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::from_total_ns(1_000_000_000),
        };
        let sync_len =
            build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &sync, &mut frame).unwrap();

        // t2 = t1 + d_ms + c_sync + offset = 1_000_000_000 + 10_000 + 1_000 + 50_000
        let ev1 = client
            .handle_ethernet_frame(&frame[..sync_len], 1_000, 1_000_061_000)
            .unwrap();
        let PtpRxEvent::ClockUpdated(s1) = ev1 else {
            panic!("expected ClockUpdated on 1-step Sync");
        };
        assert_eq!(s1.offset_ns, 60_000);
        assert_eq!(s1.mean_path_delay_ns, 0);
        assert_eq!(s1.smoothed_offset_ns, 60_000);
        assert_eq!(client.next_action_ms(), Some(1_000));
        assert!(client.is_locked(1_000));

        // Buffer-too-small preserves sequence ID, timers, and stats.
        let mut tiny = [0u8; PTP_L2_EVENT_FRAME_LEN - 1];
        assert_eq!(
            client.poll_tx(1_000, 1_001_000_000, &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(client.stats().delay_req_sent, 0);
        assert_eq!(client.next_action_ms(), Some(1_000));

        // Emit Delay_Req at slave time t3 = 1_001_000_000.
        let mut tx_buf = [0u8; 128];
        let req_len = client
            .poll_tx(1_000, 1_001_000_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(req_len, PTP_L2_EVENT_FRAME_LEN);
        let parsed_req = parse_ptp_ethernet_frame(&tx_buf[..req_len]).unwrap();
        let PtpMessage::DelayReq {
            header: req_hdr,
            origin_timestamp: req_ts,
        } = parsed_req.message
        else {
            panic!("expected DelayReq");
        };
        assert_eq!(req_hdr.sequence_id, 0);
        assert_eq!(req_hdr.source_port_identity, client.port_identity());
        assert_eq!(req_ts, PtpTimestamp::from_total_ns(1_001_000_000));
        assert_eq!(client.next_action_ms(), Some(2_000));

        // Master receives Delay_Req at t4 = t3 - offset + d_sm + c_delay
        // = 1_001_000_000 - 50_000 + 10_000 + 500 = 1_000_960_500.
        let mut resp_hdr = PtpHeader::new(PtpMessageType::DelayResp, 0, MASTER_PORT, 0);
        resp_hdr.correction_ns = 500;
        let resp = PtpMessage::DelayResp {
            header: resp_hdr,
            receive_timestamp: PtpTimestamp::from_total_ns(1_000_960_500),
            requesting_port_identity: client.port_identity(),
        };
        let resp_len =
            build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &resp, &mut frame).unwrap();

        let ev2 = client
            .handle_ethernet_frame(&frame[..resp_len], 1_005, 1_005_000_000)
            .unwrap();
        let PtpRxEvent::ClockUpdated(s2) = ev2 else {
            panic!("expected ClockUpdated on DelayResp");
        };
        assert_eq!(s2.mean_path_delay_ns, 10_000);
        assert_eq!(s2.offset_ns, 50_000);
        assert_eq!(s2.smoothed_delay_ns, 10_000);
        assert_eq!(s2.smoothed_offset_ns, 50_000);
        assert_eq!(client.stats().sync_received, 1);
        assert_eq!(client.stats().delay_req_sent, 1);
        assert_eq!(client.stats().delay_resp_received, 1);
        assert_eq!(client.stats().clock_updates, 2);
        assert_eq!(client.stats().max_abs_offset_ns, 60_000);

        // Next Sync with asymmetric path (d_ms = 12_000, d_sm = 8_000 -> offset_est = 52_000).
        let sync2 = PtpMessage::Sync {
            header: PtpHeader::new(PtpMessageType::Sync, 0, MASTER_PORT, 11),
            origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let sync2_len =
            build_ptp_l2_frame(MASTER_MAC, PTP_L2_MULTICAST_MAC, &sync2, &mut frame).unwrap();
        let ev3 = client
            .handle_ethernet_frame(&frame[..sync2_len], 2_000, 2_000_062_000)
            .unwrap();
        let PtpRxEvent::ClockUpdated(s3) = ev3 else {
            panic!("expected ClockUpdated on second Sync");
        };
        assert_eq!(s3.offset_ns, 52_000);
        assert_eq!(s3.mean_path_delay_ns, 10_000);
    }

    #[test]
    fn two_step_udp_ema_domain_mismatch_and_wraparound() {
        let mut client = PtpV2Client::new(SLAVE_MAC)
            .with_transport(PtpTransport::UdpIpv4)
            .with_domain(7)
            .with_local_ip(Some(SLAVE_IP))
            .with_delay_req_interval_ms(1_000)
            .with_sync_timeout_ms(5_000)
            .with_filter_shift(2);
        let mut frame = [0u8; 128];
        let mut tx_buf = [0u8; 128];

        // Wrong domain is ignored and increments domain_mismatches.
        let wrong_domain = PtpMessage::Sync {
            header: PtpHeader::new(PtpMessageType::Sync, 0, MASTER_PORT, 1),
            origin_timestamp: PtpTimestamp::from_total_ns(500_000_000),
        };
        let wd_len = build_ptp_udp_frame(
            MASTER_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &wrong_domain,
            &mut frame,
        )
        .unwrap();
        assert_eq!(
            client
                .handle_ethernet_frame(&frame[..wd_len], 100, 500_000_000)
                .unwrap(),
            PtpRxEvent::Ignored
        );
        assert_eq!(client.stats().domain_mismatches, 1);

        // Two-step Sync near u32::MAX wraparound: now_ms = u32::MAX - 500.
        let start_ms = u32::MAX - 500;
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 7, MASTER_PORT, 42);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        sync_hdr.correction_ns = 400;
        let sync = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let sync_len = build_ptp_udp_frame(
            MASTER_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &sync,
            &mut frame,
        )
        .unwrap();
        // Slave offset = -20_000 ns, path delay = 8_000 ns, c_sync = 400, c_fup = 600 -> total corr 1_000.
        // t1 = 5_000_000_000 -> t2 = 5_000_000_000 + 8_000 + 1_000 - 20_000 = 4_999_989_000.
        assert_eq!(
            client
                .handle_ethernet_frame(&frame[..sync_len], start_ms, 4_999_989_000)
                .unwrap(),
            PtpRxEvent::Ignored
        );
        assert_eq!(client.stats().sync_received, 1);
        assert_eq!(client.last_sample(), None);

        // Matching Follow_Up completes the 2-step Sync.
        let mut fup_hdr = PtpHeader::new(PtpMessageType::FollowUp, 7, MASTER_PORT, 42);
        fup_hdr.correction_ns = 600;
        let fup = PtpMessage::FollowUp {
            header: fup_hdr,
            precise_origin_timestamp: PtpTimestamp::from_total_ns(5_000_000_000),
        };
        let fup_len = build_ptp_udp_frame(
            MASTER_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &fup,
            &mut frame,
        )
        .unwrap();
        let PtpRxEvent::ClockUpdated(s1) = client
            .handle_ethernet_frame(&frame[..fup_len], start_ms, 4_999_990_000)
            .unwrap()
        else {
            panic!("expected ClockUpdated on Follow_Up");
        };
        // m2s = (4_999_989_000 - 5_000_000_000) - 1_000 = -12_000.
        assert_eq!(s1.offset_ns, -12_000);
        assert_eq!(s1.smoothed_offset_ns, -12_000);
        assert_eq!(client.next_action_ms(), Some(start_ms));

        // Emit UDPv4 Delay_Req at start_ms; next_due wraps across u32::MAX to 499.
        let req_len = client
            .poll_tx(start_ms, 5_001_000_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(req_len, PTP_UDP_EVENT_FRAME_LEN);
        assert_eq!(client.next_action_ms(), Some(499));

        // Master receives Delay_Req at t4 = 5_001_000_000 - (-20_000) + 8_000 = 5_001_028_000.
        // s2m = +28_000 -> delay = (-12_000 + 28_000)/2 = 8_000, offset = (-12_000 - 28_000)/2 = -20_000.
        let resp = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 7, MASTER_PORT, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(5_001_028_000),
            requesting_port_identity: client.port_identity(),
        };
        let resp_len = build_ptp_udp_frame(
            MASTER_MAC,
            MASTER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &resp,
            &mut frame,
        )
        .unwrap();
        let PtpRxEvent::ClockUpdated(s2) = client
            .handle_ethernet_frame(&frame[..resp_len], start_ms.wrapping_add(5), 5_001_050_000)
            .unwrap()
        else {
            panic!("expected ClockUpdated on DelayResp");
        };
        assert_eq!(s2.mean_path_delay_ns, 8_000);
        assert_eq!(s2.offset_ns, -20_000);
        assert_eq!(s2.smoothed_delay_ns, 8_000);
        // EMA shift=2: -12_000 + ((-20_000 - (-12_000)) >> 2) = -12_000 - 2_000 = -14_000.
        assert_eq!(s2.smoothed_offset_ns, -14_000);

        // Before wraparound due time (u32::MAX - 100), poll_tx returns None.
        assert_eq!(
            client.poll_tx(u32::MAX - 100, 5_001_400_000, &mut tx_buf),
            Ok(None)
        );
        // At wrapped due time 499, Delay_Req #1 fires and lock is still valid.
        assert!(client.is_locked(499));
        let req2_len = client
            .poll_tx(499, 5_002_000_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(req2_len, PTP_UDP_EVENT_FRAME_LEN);
        assert_eq!(client.stats().delay_req_sent, 2);

        // Exactly at sync_timeout_ms (5_000 ms after start_ms = 4_499): still locked.
        assert!(client.is_locked(4_499));
        // 1 ms past timeout (4_500): lock lost, poll_tx stops emitting Delay_Req.
        assert!(!client.is_locked(4_500));
        assert_eq!(client.poll_tx(4_500, 5_006_000_000, &mut tx_buf), Ok(None));
        assert_eq!(client.next_action_ms(), None);
    }
}
