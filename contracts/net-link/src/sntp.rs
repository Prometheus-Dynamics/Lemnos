//! Zero-allocation `#![no_std]` RFC 4330 SNTPv4 packet codec and timestamp arithmetic.
//!
//! Encodes and parses 48-byte NTPv4 client requests and server replies and computes RFC 4330 §5
//! clock offset and round-trip delay in microseconds using pure integer math without heap
//! allocation, floating-point instructions, 64-bit division, or `unsafe` code.

use lemnos_core::{Result, Status};

/// UDP port assigned to NTP and SNTP (RFC 4330).
pub const SNTP_PORT: u16 = 123;

/// Fixed wire length in bytes of an NTPv4 / SNTPv4 packet without extension fields.
pub const SNTP_PACKET_LEN: usize = 48;

/// NTP protocol version number 4 (RFC 4330).
pub const NTP_VERSION_4: u8 = 4;

/// Seconds between the NTP epoch (1900-01-01T00:00:00Z) and the Unix epoch (1970-01-01T00:00:00Z).
pub const NTP_UNIX_EPOCH_OFFSET_SECS: u32 = 2_208_988_800;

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

/// Splits a microsecond count into `(seconds, rem_microseconds)` without 64-bit division.
///
/// Uses the exact identity `1_000_000 = 64 * 15_625`.
const fn div_u64_by_1_000_000(n: u64) -> (u64, u32) {
    let secs = div_u64_by_u16(n >> 6, 15_625);
    let rem = n - secs * 1_000_000u64;
    (secs, rem as u32)
}

/// NTP association mode carried in bits 2..0 of byte 0 (RFC 4330 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NtpMode {
    /// Symmetric active (`1`).
    SymmetricActive = 1,
    /// Symmetric passive (`2`).
    SymmetricPassive = 2,
    /// Client request (`3`).
    Client = 3,
    /// Server reply (`4`).
    Server = 4,
    /// Broadcast or multicast server (`5`).
    Broadcast = 5,
}

impl NtpMode {
    /// Decodes a raw 3-bit NTP mode field.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::SymmetricActive),
            2 => Some(Self::SymmetricPassive),
            3 => Some(Self::Client),
            4 => Some(Self::Server),
            5 => Some(Self::Broadcast),
            _ => None,
        }
    }
}

/// 64-bit Q32.32 NTP timestamp (seconds since 1900-01-01T00:00:00Z and 2^-32 s fraction).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NtpTimestamp {
    /// Whole seconds since the NTP epoch.
    pub seconds: u32,
    /// Fractional second in units of `2^-32` seconds.
    pub fraction: u32,
}

impl NtpTimestamp {
    /// Zero NTP timestamp (`0.0`).
    pub const ZERO: Self = Self {
        seconds: 0,
        fraction: 0,
    };

    /// Constructs an NTP timestamp from whole seconds and `2^-32` s fraction ticks.
    pub const fn new(seconds: u32, fraction: u32) -> Self {
        Self { seconds, fraction }
    }

    /// Encodes this timestamp as eight big-endian bytes.
    pub const fn to_bytes(self) -> [u8; 8] {
        let s = self.seconds.to_be_bytes();
        let f = self.fraction.to_be_bytes();
        [s[0], s[1], s[2], s[3], f[0], f[1], f[2], f[3]]
    }

    /// Decodes an NTP timestamp from eight big-endian bytes.
    pub const fn from_bytes(bytes: [u8; 8]) -> Self {
        Self {
            seconds: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            fraction: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }

    /// Converts an NTP `2^-32` s fraction into rounded microseconds clamped to `0..=999_999`.
    pub const fn fraction_to_us(fraction: u32) -> u32 {
        let us = (((fraction as u64) * 1_000_000u64 + (1u64 << 31)) >> 32) as u32;
        if us > 999_999 { 999_999 } else { us }
    }

    /// Converts microseconds (clamped to `0..=999_999`) into rounded NTP `2^-32` s fraction ticks.
    ///
    /// Computes `((us << 32) / 1_000_000)` via `div_u64_by_u16(((us << 26) + 7_812), 15_625)`
    /// without 64-bit division.
    pub const fn us_to_fraction(us: u32) -> u32 {
        let clamped = if us > 999_999 { 999_999 } else { us };
        div_u64_by_u16(((clamped as u64) << 26) + 7_812, 15_625) as u32
    }

    /// Converts microseconds since the Unix epoch (1970-01-01T00:00:00Z) into an NTP era-0 timestamp.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when the resulting NTP second exceeds `u32::MAX`.
    pub const fn from_unix_us(unix_us: u64) -> Result<Self> {
        let (unix_secs, rem_us) = div_u64_by_1_000_000(unix_us);
        let ntp_secs = unix_secs + (NTP_UNIX_EPOCH_OFFSET_SECS as u64);
        if ntp_secs > u32::MAX as u64 {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            seconds: ntp_secs as u32,
            fraction: Self::us_to_fraction(rem_us),
        })
    }

    /// Converts an NTP era-0 timestamp into microseconds since the Unix epoch.
    ///
    /// Returns `None` when `self.seconds < NTP_UNIX_EPOCH_OFFSET_SECS`.
    pub const fn to_unix_us(self) -> Option<u64> {
        if self.seconds < NTP_UNIX_EPOCH_OFFSET_SECS {
            return None;
        }
        let unix_secs = (self.seconds - NTP_UNIX_EPOCH_OFFSET_SECS) as u64;
        let frac_us = ((self.fraction as u64) * 1_000_000u64 + (1u64 << 31)) >> 32;
        Some(unix_secs * 1_000_000u64 + frac_us)
    }

    /// Returns the signed difference `self - other` in microseconds using wrapping Q32.32 arithmetic.
    ///
    /// Saturates to `i64::MIN..=i64::MAX` and uses no 64-bit division.
    pub const fn diff_us(self, other: Self) -> i64 {
        let a = ((self.seconds as u64) << 32) | (self.fraction as u64);
        let b = ((other.seconds as u64) << 32) | (other.fraction as u64);
        let raw = a.wrapping_sub(b) as i64;
        let neg = raw < 0;
        let mag = if neg {
            (raw as u64).wrapping_neg()
        } else {
            raw as u64
        };
        let secs = mag >> 32;
        let frac = mag & 0xFFFF_FFFF;
        let frac_us = (frac * 1_000_000u64 + (1u64 << 31)) >> 32;
        let total_us = secs * 1_000_000u64 + frac_us;
        if neg {
            if total_us > (i64::MAX as u64) {
                i64::MIN
            } else {
                -(total_us as i64)
            }
        } else if total_us > i64::MAX as u64 {
            i64::MAX
        } else {
            total_us as i64
        }
    }
}

/// Parsed 48-byte RFC 4330 SNTPv4 packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SntpPacket {
    /// Leap indicator (`0..=3`; `3` marks an unsynchronized clock).
    pub leap: u8,
    /// NTP version number (`0..=7`; `4` for SNTPv4).
    pub version: u8,
    /// NTP association mode.
    pub mode: NtpMode,
    /// Clock stratum (`0` = kiss-o'-death / unspecified, `1..=15` = synchronized).
    pub stratum: u8,
    /// Maximum interval between successive messages as a signed log2 second value.
    pub poll: i8,
    /// Local clock precision as a signed log2 second value.
    pub precision: i8,
    /// Total round-trip delay to the primary reference source (NTP short format).
    pub root_delay: u32,
    /// Maximum error relative to the primary reference source (NTP short format).
    pub root_dispersion: u32,
    /// Four-octet reference clock or upstream source identifier.
    pub reference_id: [u8; 4],
    /// Time the system clock was last set or corrected.
    pub reference_ts: NtpTimestamp,
    /// Time at which the request departed the client (`t1`).
    pub originate_ts: NtpTimestamp,
    /// Time at which the request arrived at the server (`t2`).
    pub receive_ts: NtpTimestamp,
    /// Time at which the reply departed the server (`t3`) or request departed the client.
    pub transmit_ts: NtpTimestamp,
}

impl SntpPacket {
    /// Builds a minimal SNTPv4 client request packet carrying `transmit_ts`.
    pub const fn client_request(transmit_ts: NtpTimestamp) -> Self {
        Self {
            leap: 0,
            version: NTP_VERSION_4,
            mode: NtpMode::Client,
            stratum: 0,
            poll: 0,
            precision: 0,
            root_delay: 0,
            root_dispersion: 0,
            reference_id: [0; 4],
            reference_ts: NtpTimestamp::ZERO,
            originate_ts: NtpTimestamp::ZERO,
            receive_ts: NtpTimestamp::ZERO,
            transmit_ts,
        }
    }

    /// Builds an SNTPv4 server reply packet echoing `request_originate`.
    pub const fn server_reply(
        request_originate: NtpTimestamp,
        receive_ts: NtpTimestamp,
        transmit_ts: NtpTimestamp,
        stratum: u8,
        reference_id: [u8; 4],
    ) -> Self {
        Self {
            leap: 0,
            version: NTP_VERSION_4,
            mode: NtpMode::Server,
            stratum,
            poll: 0,
            precision: 0,
            root_delay: 0,
            root_dispersion: 0,
            reference_id,
            reference_ts: receive_ts,
            originate_ts: request_originate,
            receive_ts,
            transmit_ts,
        }
    }

    /// Encodes this packet into a 48-byte big-endian wire buffer.
    pub fn encode(&self, out: &mut [u8; SNTP_PACKET_LEN]) {
        out[0] =
            ((self.leap & 0x03) << 6) | ((self.version & 0x07) << 3) | ((self.mode as u8) & 0x07);
        out[1] = self.stratum;
        out[2] = self.poll as u8;
        out[3] = self.precision as u8;
        out[4..8].copy_from_slice(&self.root_delay.to_be_bytes());
        out[8..12].copy_from_slice(&self.root_dispersion.to_be_bytes());
        out[12..16].copy_from_slice(&self.reference_id);
        out[16..24].copy_from_slice(&self.reference_ts.to_bytes());
        out[24..32].copy_from_slice(&self.originate_ts.to_bytes());
        out[32..40].copy_from_slice(&self.receive_ts.to_bytes());
        out[40..48].copy_from_slice(&self.transmit_ts.to_bytes());
    }

    /// Parses an untrusted 48-byte (or longer) SNTPv4 packet without panicking.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `bytes` is shorter than
    /// [`SNTP_PACKET_LEN`] or carries an unknown mode value.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < SNTP_PACKET_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let b0 = bytes[0];
        let leap = (b0 >> 6) & 0x03;
        let version = (b0 >> 3) & 0x07;
        let mode = NtpMode::from_u8(b0 & 0x07).ok_or(Status::INVALID_ARGUMENT)?;

        Ok(Self {
            leap,
            version,
            mode,
            stratum: bytes[1],
            poll: bytes[2] as i8,
            precision: bytes[3] as i8,
            root_delay: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            root_dispersion: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            reference_id: [bytes[12], bytes[13], bytes[14], bytes[15]],
            reference_ts: NtpTimestamp::from_bytes([
                bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                bytes[23],
            ]),
            originate_ts: NtpTimestamp::from_bytes([
                bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
                bytes[31],
            ]),
            receive_ts: NtpTimestamp::from_bytes([
                bytes[32], bytes[33], bytes[34], bytes[35], bytes[36], bytes[37], bytes[38],
                bytes[39],
            ]),
            transmit_ts: NtpTimestamp::from_bytes([
                bytes[40], bytes[41], bytes[42], bytes[43], bytes[44], bytes[45], bytes[46],
                bytes[47],
            ]),
        })
    }
}

/// Clock synchronization sample derived from a validated SNTP server reply (RFC 4330 §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SntpSample {
    /// Estimated clock offset `((t2 - t1) + (t3 - t4)) / 2` in microseconds.
    pub offset_us: i64,
    /// Estimated round-trip delay `(t4 - t1) - (t3 - t2)` in microseconds.
    pub rtt_us: i64,
    /// Stratum reported by the responding server (`1..=15`).
    pub stratum: u8,
    /// Leap indicator reported by the responding server (`0..=2`).
    pub leap: u8,
    /// Server transmit timestamp (`t3`) converted to Unix microseconds when representable.
    pub server_time_us: Option<u64>,
}

/// Validates an untrusted SNTP server reply and computes its RFC 4330 §5 offset and RTT sample.
///
/// Rejects truncated packets, non-server modes, versions outside `3..=4`, unsynchronized clocks
/// (`leap == 3`), kiss-o'-death or out-of-range strata (`stratum == 0` or `stratum > 15`),
/// zero transmit timestamps, and mismatched `originate_ts` values with
/// `Err(Status::INVALID_ARGUMENT)`.
pub fn parse_sntp_server_reply(
    bytes: &[u8],
    expected_originate: NtpTimestamp,
    client_rx: NtpTimestamp,
) -> Result<SntpSample> {
    let pkt = SntpPacket::parse(bytes)?;
    if pkt.mode != NtpMode::Server
        || !matches!(pkt.version, 3..=4)
        || pkt.leap == 3
        || !matches!(pkt.stratum, 1..=15)
        || pkt.transmit_ts == NtpTimestamp::ZERO
        || pkt.originate_ts != expected_originate
    {
        return Err(Status::INVALID_ARGUMENT);
    }

    let d21 = pkt.receive_ts.diff_us(expected_originate);
    let d34 = pkt.transmit_ts.diff_us(client_rx);
    let offset_us = (d21 >> 1) + (d34 >> 1) + ((d21 & 1) & (d34 & 1));

    let d41 = client_rx.diff_us(expected_originate);
    let d32 = pkt.transmit_ts.diff_us(pkt.receive_ts);
    let rtt_us = d41.saturating_sub(d32);

    Ok(SntpSample {
        offset_us,
        rtt_us,
        stratum: pkt.stratum,
        leap: pkt.leap,
        server_time_us: pkt.transmit_ts.to_unix_us(),
    })
}

/// Parses an untrusted SNTP client request and encodes a server reply into `reply_buf`.
///
/// Requires `stratum` in `1..=15`, client mode (`3`), and NTP version `3` or `4`; rejects all
/// other inputs with `Err(Status::INVALID_ARGUMENT)` without modifying `reply_buf`.
pub fn handle_sntp_client_request(
    request: &[u8],
    server_rx: NtpTimestamp,
    server_tx: NtpTimestamp,
    stratum: u8,
    reference_id: [u8; 4],
    reply_buf: &mut [u8; SNTP_PACKET_LEN],
) -> Result<SntpPacket> {
    if !matches!(stratum, 1..=15) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let pkt = SntpPacket::parse(request)?;
    if pkt.mode != NtpMode::Client || !matches!(pkt.version, 3..=4) {
        return Err(Status::INVALID_ARGUMENT);
    }

    let reply =
        SntpPacket::server_reply(pkt.transmit_ts, server_rx, server_tx, stratum, reference_id);
    reply.encode(reply_buf);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_mode_from_u8_covers_all_values() {
        assert_eq!(NtpMode::from_u8(0), None);
        assert_eq!(NtpMode::from_u8(1), Some(NtpMode::SymmetricActive));
        assert_eq!(NtpMode::from_u8(2), Some(NtpMode::SymmetricPassive));
        assert_eq!(NtpMode::from_u8(3), Some(NtpMode::Client));
        assert_eq!(NtpMode::from_u8(4), Some(NtpMode::Server));
        assert_eq!(NtpMode::from_u8(5), Some(NtpMode::Broadcast));
        assert_eq!(NtpMode::from_u8(6), None);
        assert_eq!(NtpMode::from_u8(7), None);
        assert_eq!(NtpMode::from_u8(255), None);
    }

    #[test]
    fn chunked_division_matches_exact_quotient_and_remainder() {
        let samples: [u64; 10] = [
            0,
            1,
            63,
            64,
            999_999,
            1_000_000,
            1_000_001,
            u32::MAX as u64,
            1_764_315_142_987_654,
            u64::MAX,
        ];
        for n in samples {
            let (secs, rem) = div_u64_by_1_000_000(n);
            assert!(rem < 1_000_000);
            assert_eq!(secs * 1_000_000u64 + (rem as u64), n);
        }

        // Verify div_u64_by_u16 against divisor extremes including 1 and u16::MAX.
        for d in [1u16, 2, 7, 255, 15_625, 65_535] {
            for n in [0u64, 1, 65_535, 65_536, 0x0001_0000_FFFF_FFFF, u64::MAX] {
                let q = div_u64_by_u16(n, d);
                let prod = q * (d as u64);
                assert!(prod <= n);
                assert!(n - prod < (d as u64));
            }
        }
    }

    #[test]
    fn ntp_timestamp_bytes_round_trip() {
        let ts = NtpTimestamp::new(0x1234_5678, 0x9ABC_DEF0);
        let bytes = ts.to_bytes();
        assert_eq!(bytes, [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]);
        assert_eq!(NtpTimestamp::from_bytes(bytes), ts);
    }

    #[test]
    fn ntp_timestamp_fraction_round_trip_full_range() {
        assert_eq!(NtpTimestamp::us_to_fraction(0), 0);
        assert_eq!(NtpTimestamp::us_to_fraction(500_000), 0x8000_0000);
        assert_eq!(NtpTimestamp::fraction_to_us(0), 0);
        assert_eq!(NtpTimestamp::fraction_to_us(0x8000_0000), 500_000);
        assert_eq!(NtpTimestamp::fraction_to_us(u32::MAX), 999_999);
        assert_eq!(
            NtpTimestamp::us_to_fraction(1_000_000),
            NtpTimestamp::us_to_fraction(999_999)
        );
        assert_eq!(
            NtpTimestamp::us_to_fraction(u32::MAX),
            NtpTimestamp::us_to_fraction(999_999)
        );

        for us in 0..=999_999u32 {
            let frac = NtpTimestamp::us_to_fraction(us);
            assert_eq!(NtpTimestamp::fraction_to_us(frac), us);
        }
    }

    #[test]
    fn ntp_timestamp_unix_us_round_trip_and_bounds() {
        let epoch = NtpTimestamp::from_unix_us(0).unwrap();
        assert_eq!(epoch, NtpTimestamp::new(NTP_UNIX_EPOCH_OFFSET_SECS, 0));
        assert_eq!(epoch.to_unix_us(), Some(0));

        let pre_unix = NtpTimestamp::new(NTP_UNIX_EPOCH_OFFSET_SECS - 1, 0x8000_0000);
        assert_eq!(pre_unix.to_unix_us(), None);
        assert_eq!(NtpTimestamp::ZERO.to_unix_us(), None);

        let base_secs: u64 = 1_764_315_142;
        for rem_us in [0u64, 1, 123, 250_000, 500_000, 750_000, 999_998, 999_999] {
            let unix_us = base_secs * 1_000_000 + rem_us;
            let ts = NtpTimestamp::from_unix_us(unix_us).unwrap();
            assert_eq!(ts.to_unix_us(), Some(unix_us));
        }

        let max_unix_secs = (u32::MAX - NTP_UNIX_EPOCH_OFFSET_SECS) as u64;
        let max_unix_us = max_unix_secs * 1_000_000 + 999_999;
        let max_ts = NtpTimestamp::from_unix_us(max_unix_us).unwrap();
        assert_eq!(max_ts.seconds, u32::MAX);
        assert_eq!(max_ts.to_unix_us(), Some(max_unix_us));

        let overflow_us = (max_unix_secs + 1) * 1_000_000;
        assert_eq!(
            NtpTimestamp::from_unix_us(overflow_us),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            NtpTimestamp::from_unix_us(u64::MAX),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn ntp_timestamp_diff_us_signs_and_wraparound() {
        let a = NtpTimestamp::new(100, 0x8000_0000);
        let b = NtpTimestamp::new(100, 0);
        assert_eq!(a.diff_us(b), 500_000);
        assert_eq!(b.diff_us(a), -500_000);
        assert_eq!(a.diff_us(a), 0);

        // Wrapping across the 32-bit NTP era boundary.
        let before_wrap = NtpTimestamp::new(u32::MAX, 0x8000_0000);
        let after_wrap = NtpTimestamp::new(0, 0x4000_0000);
        assert_eq!(after_wrap.diff_us(before_wrap), 750_000);
        assert_eq!(before_wrap.diff_us(after_wrap), -750_000);

        // Exact half-era distance exercises the `i64::MIN` raw Q32.32 path without overflow.
        let half_era = NtpTimestamp::new(0x8000_0000, 0);
        let expected_half_era_us: i64 = -(1i64 << 31) * 1_000_000;
        assert_eq!(half_era.diff_us(NtpTimestamp::ZERO), expected_half_era_us);
    }

    #[test]
    fn sntp_packet_encode_parse_round_trip_and_errors() {
        let pkt = SntpPacket {
            leap: 1,
            version: NTP_VERSION_4,
            mode: NtpMode::Server,
            stratum: 2,
            poll: 6,
            precision: -20,
            root_delay: 0x0001_0203,
            root_dispersion: 0x0004_0506,
            reference_id: *b"GPS\0",
            reference_ts: NtpTimestamp::new(3_900_000_000, 0x1122_3344),
            originate_ts: NtpTimestamp::new(3_900_000_001, 0x5566_7788),
            receive_ts: NtpTimestamp::new(3_900_000_002, 0x99AA_BBCC),
            transmit_ts: NtpTimestamp::new(3_900_000_003, 0xDDEE_FF00),
        };
        let mut buf = [0u8; SNTP_PACKET_LEN];
        pkt.encode(&mut buf);
        assert_eq!(buf[0], (1 << 6) | (4 << 3) | 4);
        assert_eq!(SntpPacket::parse(&buf), Ok(pkt));

        // Trailing extension bytes beyond the 48-byte fixed header are accepted.
        let mut extended = [0u8; SNTP_PACKET_LEN + 12];
        extended[..SNTP_PACKET_LEN].copy_from_slice(&buf);
        extended[SNTP_PACKET_LEN..].fill(0xAA);
        assert_eq!(SntpPacket::parse(&extended), Ok(pkt));

        // Truncated packets fail closed.
        assert_eq!(
            SntpPacket::parse(&buf[..SNTP_PACKET_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(SntpPacket::parse(&[]), Err(Status::INVALID_ARGUMENT));

        // Invalid mode values fail closed.
        for bad_mode in [0u8, 6, 7] {
            let mut bad = buf;
            bad[0] = (4 << 3) | bad_mode;
            assert_eq!(SntpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));
        }
    }

    #[test]
    fn parse_sntp_server_reply_positive_negative_and_odd_offsets() {
        // Server ahead by +2_500 us, one-way 400 us, server processing 150 us -> RTT 800 us.
        let t1 = NtpTimestamp::from_unix_us(1_700_000_000_000_000).unwrap();
        let t2 = NtpTimestamp::from_unix_us(1_700_000_000_002_900).unwrap();
        let t3 = NtpTimestamp::from_unix_us(1_700_000_000_003_050).unwrap();
        let t4 = NtpTimestamp::from_unix_us(1_700_000_000_000_950).unwrap();

        let reply = SntpPacket::server_reply(t1, t2, t3, 2, *b"LOCL");
        let mut wire = [0u8; SNTP_PACKET_LEN];
        reply.encode(&mut wire);

        let sample = parse_sntp_server_reply(&wire, t1, t4).unwrap();
        assert_eq!(sample.offset_us, 2_500);
        assert_eq!(sample.rtt_us, 800);
        assert_eq!(sample.stratum, 2);
        assert_eq!(sample.leap, 0);
        assert_eq!(sample.server_time_us, Some(1_700_000_000_003_050));

        // Server behind by -3_750 us, one-way 300 us, processing 50 us -> RTT 600 us.
        let t1_neg = NtpTimestamp::from_unix_us(1_700_000_000_010_000).unwrap();
        let t2_neg = NtpTimestamp::from_unix_us(1_700_000_000_006_550).unwrap();
        let t3_neg = NtpTimestamp::from_unix_us(1_700_000_000_006_600).unwrap();
        let t4_neg = NtpTimestamp::from_unix_us(1_700_000_000_010_650).unwrap();

        let neg_reply = SntpPacket::server_reply(t1_neg, t2_neg, t3_neg, 1, *b"PPS\0");
        neg_reply.encode(&mut wire);

        let neg_sample = parse_sntp_server_reply(&wire, t1_neg, t4_neg).unwrap();
        assert_eq!(neg_sample.offset_us, -3_750);
        assert_eq!(neg_sample.rtt_us, 600);
        assert_eq!(neg_sample.stratum, 1);

        // Both d21 and d34 odd (+11 and +11 -> +11; -11 and -11 -> -11).
        let o_t1 = NtpTimestamp::from_unix_us(1_700_000_000_000_100).unwrap();
        let o_t2 = NtpTimestamp::from_unix_us(1_700_000_000_000_111).unwrap();
        let o_t3 = NtpTimestamp::from_unix_us(1_700_000_000_000_121).unwrap();
        let o_t4 = NtpTimestamp::from_unix_us(1_700_000_000_000_110).unwrap();
        SntpPacket::server_reply(o_t1, o_t2, o_t3, 1, *b"LOCL").encode(&mut wire);
        let odd_pos = parse_sntp_server_reply(&wire, o_t1, o_t4).unwrap();
        assert_eq!(odd_pos.offset_us, 11);
        assert_eq!(odd_pos.rtt_us, 0);

        let n_t2 = NtpTimestamp::from_unix_us(1_700_000_000_000_089).unwrap();
        let n_t3 = NtpTimestamp::from_unix_us(1_700_000_000_000_099).unwrap();
        SntpPacket::server_reply(o_t1, n_t2, n_t3, 1, *b"LOCL").encode(&mut wire);
        let odd_neg = parse_sntp_server_reply(&wire, o_t1, o_t4).unwrap();
        assert_eq!(odd_neg.offset_us, -11);
        assert_eq!(odd_neg.rtt_us, 0);
    }

    #[test]
    fn parse_sntp_server_reply_rejects_invalid_packets() {
        let t1 = NtpTimestamp::from_unix_us(1_700_000_000_000_000).unwrap();
        let t2 = NtpTimestamp::from_unix_us(1_700_000_000_001_000).unwrap();
        let t3 = NtpTimestamp::from_unix_us(1_700_000_000_001_100).unwrap();
        let t4 = NtpTimestamp::from_unix_us(1_700_000_000_000_500).unwrap();

        let base = SntpPacket::server_reply(t1, t2, t3, 2, *b"LOCL");
        let mut wire = [0u8; SNTP_PACKET_LEN];

        // Unsynchronized clock (leap == 3).
        let mut bad = base;
        bad.leap = 3;
        bad.encode(&mut wire);
        assert_eq!(
            parse_sntp_server_reply(&wire, t1, t4),
            Err(Status::INVALID_ARGUMENT)
        );

        // Kiss-o'-death (stratum == 0).
        let mut bad = base;
        bad.stratum = 0;
        bad.encode(&mut wire);
        assert_eq!(
            parse_sntp_server_reply(&wire, t1, t4),
            Err(Status::INVALID_ARGUMENT)
        );

        // Out-of-range stratum (stratum == 16).
        let mut bad = base;
        bad.stratum = 16;
        bad.encode(&mut wire);
        assert_eq!(
            parse_sntp_server_reply(&wire, t1, t4),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wrong originate timestamp.
        let mut bad = base;
        bad.originate_ts = NtpTimestamp::new(t1.seconds, t1.fraction.wrapping_add(1));
        bad.encode(&mut wire);
        assert_eq!(
            parse_sntp_server_reply(&wire, t1, t4),
            Err(Status::INVALID_ARGUMENT)
        );

        // Zero transmit timestamp.
        let mut bad = base;
        bad.transmit_ts = NtpTimestamp::ZERO;
        bad.encode(&mut wire);
        assert_eq!(
            parse_sntp_server_reply(&wire, t1, t4),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-server mode.
        let mut bad = base;
        bad.mode = NtpMode::Client;
        bad.encode(&mut wire);
        assert_eq!(
            parse_sntp_server_reply(&wire, t1, t4),
            Err(Status::INVALID_ARGUMENT)
        );

        // Unsupported versions (2 and 5).
        for bad_ver in [0u8, 2, 5, 7] {
            let mut bad = base;
            bad.version = bad_ver;
            bad.encode(&mut wire);
            assert_eq!(
                parse_sntp_server_reply(&wire, t1, t4),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // NTPv3 server reply is accepted.
        let mut v3 = base;
        v3.version = 3;
        v3.encode(&mut wire);
        assert!(parse_sntp_server_reply(&wire, t1, t4).is_ok());
    }

    #[test]
    fn handle_sntp_client_request_end_to_end_round_trip() {
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
        let t2 = NtpTimestamp::from_unix_us(1_764_315_142_005_200).unwrap();
        let t3 = NtpTimestamp::from_unix_us(1_764_315_142_005_300).unwrap();
        let t4 = NtpTimestamp::from_unix_us(1_764_315_142_000_500).unwrap();

        let req = SntpPacket::client_request(t1);
        let mut req_buf = [0u8; SNTP_PACKET_LEN];
        req.encode(&mut req_buf);

        let mut reply_buf = [0u8; SNTP_PACKET_LEN];
        let reply =
            handle_sntp_client_request(&req_buf, t2, t3, 1, *b"LOCL", &mut reply_buf).unwrap();
        assert_eq!(reply.mode, NtpMode::Server);
        assert_eq!(reply.version, NTP_VERSION_4);
        assert_eq!(reply.stratum, 1);
        assert_eq!(reply.originate_ts, t1);
        assert_eq!(reply.reference_ts, t2);
        assert_eq!(reply.receive_ts, t2);
        assert_eq!(reply.transmit_ts, t3);
        assert_eq!(reply.reference_id, *b"LOCL");

        let sample = parse_sntp_server_reply(&reply_buf, t1, t4).unwrap();
        assert_eq!(sample.offset_us, 5_000);
        assert_eq!(sample.rtt_us, 400);
        assert_eq!(sample.stratum, 1);
        assert_eq!(sample.leap, 0);
        assert_eq!(sample.server_time_us, Some(1_764_315_142_005_300));

        // Invalid strata (0 and 16) are rejected without modifying reply_buf.
        let mut untouched = [0xCCu8; SNTP_PACKET_LEN];
        assert_eq!(
            handle_sntp_client_request(&req_buf, t2, t3, 0, *b"LOCL", &mut untouched),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            handle_sntp_client_request(&req_buf, t2, t3, 16, *b"LOCL", &mut untouched),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(untouched, [0xCCu8; SNTP_PACKET_LEN]);

        // Server packet fed into client-request handler is rejected.
        assert_eq!(
            handle_sntp_client_request(&reply_buf, t2, t3, 1, *b"LOCL", &mut untouched),
            Err(Status::INVALID_ARGUMENT)
        );

        // NTPv2 request is rejected; NTPv3 request is accepted.
        let mut v2_req = req;
        v2_req.version = 2;
        v2_req.encode(&mut req_buf);
        assert_eq!(
            handle_sntp_client_request(&req_buf, t2, t3, 1, *b"LOCL", &mut untouched),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut v3_req = req;
        v3_req.version = 3;
        v3_req.encode(&mut req_buf);
        assert!(handle_sntp_client_request(&req_buf, t2, t3, 1, *b"LOCL", &mut reply_buf).is_ok());
    }
}
