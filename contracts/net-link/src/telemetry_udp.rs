//! Zero-allocation `#![no_std]` UDP telemetry datagram framing, rate-limited emitter, and
//! multi-stream receiver.
//!
//! Encodes and validates raw or sequenced, Castagnoli CRC-32C protected telemetry payloads inside
//! complete Ethernet II + IPv4 + UDP frames, rate-limits bursts with a wrap-safe 32-bit monotonic
//! millisecond token bucket, and tracks per-stream sequence gaps, duplicates, and packet loss
//! without heap allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, IPV4_DEFAULT_TTL, UdpFrameParams, build_eth_ipv4_udp,
    encode_eth_ipv4_udp_in_place, parse_eth_ipv4_udp,
};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Maximum UDP telemetry payload length in bytes (`1472`).
///
/// Fits inside a standard 1500-byte Ethernet MTU without IPv4 fragmentation (`1500 - 20 - 8`).
pub const TELEMETRY_UDP_MAX_PAYLOAD_LEN: usize = 1_472;

/// Maximum wire length in bytes of a complete Ethernet II + IPv4 + UDP telemetry frame (`1514`).
pub const TELEMETRY_UDP_MAX_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + TELEMETRY_UDP_MAX_PAYLOAD_LEN;

/// Two-byte magic prefix for sequenced UDP telemetry datagrams (`b"LT"`).
pub const TELEMETRY_SEQ_MAGIC: [u8; 2] = *b"LT";

/// Wire format version for [`UdpTelemetryHeader`] (`1`).
pub const TELEMETRY_SEQ_VERSION: u8 = 1;

/// Fixed wire length in bytes of a [`UdpTelemetryHeader`] (`16`).
///
/// Big-endian packed layout:
/// - `[0..2]`: magic (`b"LT"`)
/// - `[2]`: version (`1`)
/// - `[3]`: `stream_id`
/// - `[4..8]`: `seq: u32`
/// - `[8..12]`: `timestamp_us: u32`
/// - `[12..16]`: `crc32c: u32` computed over `[0..12]` followed by the body bytes
pub const TELEMETRY_SEQ_HEADER_LEN: usize = 16;

/// Maximum body length in bytes carried after a [`UdpTelemetryHeader`] (`1456`).
pub const TELEMETRY_SEQ_MAX_BODY_LEN: usize =
    TELEMETRY_UDP_MAX_PAYLOAD_LEN - TELEMETRY_SEQ_HEADER_LEN;

/// Default token-bucket burst capacity for [`TelemetryRateLimiter`] (`16` datagrams).
pub const DEFAULT_TELEMETRY_BURST: u32 = 16;

/// Default token-bucket refill interval in milliseconds (`100` ms, 10 datagrams/second steady).
pub const DEFAULT_TELEMETRY_REFILL_INTERVAL_MS: u32 = 100;

/// Default maximum number of concurrent `(src_ip, stream_id)` streams tracked by
/// [`UdpTelemetryReceiver`].
pub const DEFAULT_TELEMETRY_RX_MAX_STREAMS: usize = 8;

/// Bitmask covering the IPv4 More Fragments flag (`0x2000`) and 13-bit fragment offset (`0x1FFF`).
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Half-range threshold for wrap-safe 32-bit modular sequence comparisons (`2^31`).
const SEQ_WRAP_HALF: u32 = 0x8000_0000;

/// Reflected Castagnoli CRC-32C generator polynomial (`0x82F6_3B78`, RFC 3720 / iSCSI).
const CRC32C_POLY_REFLECTED: u32 = 0x82F6_3B78;

const fn crc32c_nibble_entry(nibble: u32) -> u32 {
    let mut c = nibble;
    let mut bit = 0;
    while bit < 4 {
        if (c & 1) != 0 {
            c = (c >> 1) ^ CRC32C_POLY_REFLECTED;
        } else {
            c >>= 1;
        }
        bit += 1;
    }
    c
}

/// 16-entry (64-byte) Castagnoli CRC-32C nibble lookup table.
const CRC32C_NIBBLE_TABLE: [u32; 16] = [
    crc32c_nibble_entry(0),
    crc32c_nibble_entry(1),
    crc32c_nibble_entry(2),
    crc32c_nibble_entry(3),
    crc32c_nibble_entry(4),
    crc32c_nibble_entry(5),
    crc32c_nibble_entry(6),
    crc32c_nibble_entry(7),
    crc32c_nibble_entry(8),
    crc32c_nibble_entry(9),
    crc32c_nibble_entry(10),
    crc32c_nibble_entry(11),
    crc32c_nibble_entry(12),
    crc32c_nibble_entry(13),
    crc32c_nibble_entry(14),
    crc32c_nibble_entry(15),
];

/// Updates a running Castagnoli CRC-32C accumulator over `data` using the reflected polynomial
/// `0x82F6_3B78`.
///
/// Start a new checksum with `crc = !0u32` (`0xFFFF_FFFF`), fold any number of byte slices with
/// `crc32c_update`, and finalize with `!crc`.
pub const fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
    let mut i = 0;
    while i < data.len() {
        let b = data[i] as u32;
        crc = (crc >> 4) ^ CRC32C_NIBBLE_TABLE[((crc ^ b) & 0x0F) as usize];
        crc = (crc >> 4) ^ CRC32C_NIBBLE_TABLE[((crc ^ (b >> 4)) & 0x0F) as usize];
        i += 1;
    }
    crc
}

/// Computes the Castagnoli CRC-32C (RFC 3720 / iSCSI) checksum of `data`.
pub const fn crc32c(data: &[u8]) -> u32 {
    !crc32c_update(!0u32, data)
}

/// Encodes a complete Ethernet II + IPv4 + UDP telemetry datagram frame with explicit IPv4
/// identification into `out`.
///
/// Rejects unspecified `src_ip` or `dst_ip`, zero `src_port` or `dst_port`, or payloads longer
/// than [`TELEMETRY_UDP_MAX_PAYLOAD_LEN`] with `Err(Status::INVALID_ARGUMENT)`. Returns
/// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold `ETH_IPV4_UDP_HEADER_LEN + payload.len()`.
#[allow(clippy::too_many_arguments)]
pub fn build_udp_datagram_frame_with_id(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    ip_id: u16,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    if src_ip.is_unspecified()
        || dst_ip.is_unspecified()
        || src_port == 0
        || dst_port == 0
        || payload.len() > TELEMETRY_UDP_MAX_PAYLOAD_LEN
    {
        return Err(Status::INVALID_ARGUMENT);
    }

    let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port);
    params.ttl = IPV4_DEFAULT_TTL;
    params.identification = ip_id;
    build_eth_ipv4_udp(&params, payload, out)
}

/// Encodes a complete Ethernet II + IPv4 + UDP telemetry datagram frame into `out`.
///
/// Uses [`IPV4_DEFAULT_TTL`] and IPv4 identification `0`. Rejects unspecified `src_ip` or
/// `dst_ip`, zero `src_port` or `dst_port`, or payloads longer than
/// [`TELEMETRY_UDP_MAX_PAYLOAD_LEN`] with `Err(Status::INVALID_ARGUMENT)`. Returns
/// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold `ETH_IPV4_UDP_HEADER_LEN + payload.len()`.
#[allow(clippy::too_many_arguments)]
pub fn build_udp_datagram_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    build_udp_datagram_frame_with_id(
        src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port, 0, payload, out,
    )
}

/// Decoded 16-byte sequenced UDP telemetry framing header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UdpTelemetryHeader {
    /// Wire format version ([`TELEMETRY_SEQ_VERSION`]).
    pub version: u8,
    /// Caller-assigned telemetry stream identifier or flags octet.
    pub stream_id: u8,
    /// Wrapping 32-bit datagram sequence number.
    pub seq: u32,
    /// Sender timestamp in microseconds.
    pub timestamp_us: u32,
    /// Verified Castagnoli CRC-32C checksum covering header bytes `[0..12]` and body bytes.
    pub crc32c: u32,
}

/// Wrapping sequence counter and Castagnoli CRC-32C framer for UDP telemetry datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpTelemetrySeq {
    stream_id: u8,
    next_seq: u32,
}

impl UdpTelemetrySeq {
    /// Creates a new telemetry sequencer for `stream_id` starting at sequence `0`.
    pub const fn new(stream_id: u8) -> Self {
        Self {
            stream_id,
            next_seq: 0,
        }
    }

    /// Sets the initial sequence number to be assigned to the next encoded datagram.
    pub const fn with_initial_seq(mut self, next_seq: u32) -> Self {
        self.next_seq = next_seq;
        self
    }

    /// Returns the configured telemetry stream identifier.
    pub const fn stream_id(&self) -> u8 {
        self.stream_id
    }

    /// Returns the sequence number that will be written to the next encoded datagram.
    pub const fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Resets the sequence counter to `0` while preserving [`Self::stream_id`].
    pub fn reset(&mut self) {
        self.next_seq = 0;
    }

    /// Encodes a 16-byte [`UdpTelemetryHeader`] followed by `body` into `out`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `body.len() > TELEMETRY_SEQ_MAX_BODY_LEN` and
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < TELEMETRY_SEQ_HEADER_LEN + body.len()`,
    /// leaving [`Self::next_seq`] unchanged on error. On success, advances `next_seq` with
    /// wrapping 32-bit addition and returns `Ok(TELEMETRY_SEQ_HEADER_LEN + body.len())`.
    pub fn encode(&mut self, timestamp_us: u32, body: &[u8], out: &mut [u8]) -> Result<usize> {
        if body.len() > TELEMETRY_SEQ_MAX_BODY_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let total_len = TELEMETRY_SEQ_HEADER_LEN + body.len();
        if out.len() < total_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }

        out[0] = TELEMETRY_SEQ_MAGIC[0];
        out[1] = TELEMETRY_SEQ_MAGIC[1];
        out[2] = TELEMETRY_SEQ_VERSION;
        out[3] = self.stream_id;
        out[4..8].copy_from_slice(&self.next_seq.to_be_bytes());
        out[8..12].copy_from_slice(&timestamp_us.to_be_bytes());

        let checksum = !crc32c_update(crc32c_update(!0u32, &out[..12]), body);
        out[12..16].copy_from_slice(&checksum.to_be_bytes());
        out[TELEMETRY_SEQ_HEADER_LEN..total_len].copy_from_slice(body);

        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(total_len)
    }

    /// Parses and validates an untrusted sequenced UDP telemetry datagram.
    ///
    /// Enforces minimum length (`>= 16`), magic `b"LT"`, version `1`, and exact Castagnoli CRC-32C
    /// match over `[0..12]` followed by `[16..]`. Returns `Err(Status::INVALID_ARGUMENT)` on any
    /// framing error or corruption.
    pub fn parse(datagram: &[u8]) -> Result<(UdpTelemetryHeader, &[u8])> {
        if datagram.len() < TELEMETRY_SEQ_HEADER_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        if datagram[0] != TELEMETRY_SEQ_MAGIC[0] || datagram[1] != TELEMETRY_SEQ_MAGIC[1] {
            return Err(Status::INVALID_ARGUMENT);
        }
        let version = datagram[2];
        if version != TELEMETRY_SEQ_VERSION {
            return Err(Status::INVALID_ARGUMENT);
        }
        let stream_id = datagram[3];
        let seq = u32::from_be_bytes([datagram[4], datagram[5], datagram[6], datagram[7]]);
        let timestamp_us =
            u32::from_be_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
        let wire_crc = u32::from_be_bytes([datagram[12], datagram[13], datagram[14], datagram[15]]);
        let body = &datagram[TELEMETRY_SEQ_HEADER_LEN..];

        let computed_crc = !crc32c_update(crc32c_update(!0u32, &datagram[..12]), body);
        if wire_crc != computed_crc {
            return Err(Status::INVALID_ARGUMENT);
        }

        Ok((
            UdpTelemetryHeader {
                version,
                stream_id,
                seq,
                timestamp_us,
                crc32c: wire_crc,
            },
            body,
        ))
    }
}

/// Wrap-safe 32-bit monotonic millisecond token-bucket rate limiter for UDP telemetry emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryRateLimiter {
    burst: u32,
    refill_interval_ms: u32,
    tokens: u32,
    last_refill_ms: u32,
    initialized: bool,
    dropped: u32,
    emitted: u32,
}

impl TelemetryRateLimiter {
    /// Creates a token-bucket rate limiter with `burst` capacity and `refill_interval_ms`
    /// milliseconds per replenished token.
    ///
    /// Clamps `refill_interval_ms == 0` to `1` so division by zero is impossible. Setting
    /// `burst == 0` suppresses every emit attempt.
    pub const fn new(burst: u32, refill_interval_ms: u32) -> Self {
        let interval = if refill_interval_ms == 0 {
            1
        } else {
            refill_interval_ms
        };
        Self {
            burst,
            refill_interval_ms: interval,
            tokens: burst,
            last_refill_ms: 0,
            initialized: false,
            dropped: 0,
            emitted: 0,
        }
    }

    /// Creates a rate limiter with [`DEFAULT_TELEMETRY_BURST`] (`16`) and
    /// [`DEFAULT_TELEMETRY_REFILL_INTERVAL_MS`] (`100` ms).
    pub const fn default_limiter() -> Self {
        Self::new(
            DEFAULT_TELEMETRY_BURST,
            DEFAULT_TELEMETRY_REFILL_INTERVAL_MS,
        )
    }

    /// Attempts to consume one token at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Lazily anchors `last_refill_ms = now_ms` with a full bucket on the first call, then refills
    /// tokens using pure 32-bit integer division while preserving fractional millisecond remainders.
    /// Returns `true` when emission is permitted and `false` when rate-limited.
    pub fn try_acquire(&mut self, now_ms: u32) -> bool {
        if !self.initialized {
            self.last_refill_ms = now_ms;
            self.tokens = self.burst;
            self.initialized = true;
        } else {
            let elapsed = now_ms.wrapping_sub(self.last_refill_ms);
            let gained = elapsed / self.refill_interval_ms;
            if gained > 0 {
                let advance = gained.saturating_mul(self.refill_interval_ms);
                self.last_refill_ms = self.last_refill_ms.wrapping_add(advance);
                self.tokens = self.tokens.saturating_add(gained).min(self.burst);
            }
        }

        if self.tokens > 0 {
            self.tokens -= 1;
            self.emitted = self.emitted.saturating_add(1);
            true
        } else {
            self.dropped = self.dropped.saturating_add(1);
            false
        }
    }

    /// Returns the number of tokens currently available in the bucket.
    pub const fn available_tokens(&self) -> u32 {
        self.tokens
    }

    /// Returns the configured maximum burst capacity.
    pub const fn burst(&self) -> u32 {
        self.burst
    }

    /// Returns the configured token refill interval in milliseconds (`>= 1`).
    pub const fn refill_interval_ms(&self) -> u32 {
        self.refill_interval_ms
    }

    /// Returns the cumulative count of permitted emit attempts.
    pub const fn emitted_count(&self) -> u32 {
        self.emitted
    }

    /// Returns the cumulative count of rate-limited (dropped) emit attempts.
    pub const fn dropped_count(&self) -> u32 {
        self.dropped
    }

    /// Resets the bucket to its initial uninitialized full state and zeroes counters.
    pub fn reset(&mut self) {
        self.tokens = self.burst;
        self.last_refill_ms = 0;
        self.initialized = false;
        self.dropped = 0;
        self.emitted = 0;
    }
}

impl Default for TelemetryRateLimiter {
    fn default() -> Self {
        Self::default_limiter()
    }
}

/// Saturating frame counters and size telemetry for [`UdpTelemetryEmitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct UdpTelemetryStats {
    /// Total UDP telemetry frames successfully encoded.
    pub emitted: u32,
    /// Total emit attempts suppressed by the attached [`TelemetryRateLimiter`].
    pub rate_limited: u32,
    /// Total emit attempts that failed validation or encoding.
    pub encode_failed: u32,
    /// Cumulative wire bytes across all successfully encoded frames.
    pub tx_bytes: u64,
    /// Wire length in bytes of the most recently encoded frame (`0` before any emit).
    pub last_frame_len: u16,
    /// Maximum wire length in bytes observed across encoded frames (`0` before any emit).
    pub max_frame_len: u16,
}

impl UdpTelemetryStats {
    /// Returns zeroed emitter statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            emitted: 0,
            rate_limited: 0,
            encode_failed: 0,
            tx_bytes: 0,
            last_frame_len: 0,
            max_frame_len: 0,
        }
    }
}

/// Stateful zero-allocation UDP telemetry frame emitter with optional sequence framing and
/// token-bucket rate limiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpTelemetryEmitter {
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    next_ip_id: u16,
    seq: Option<UdpTelemetrySeq>,
    limiter: Option<TelemetryRateLimiter>,
    stats: UdpTelemetryStats,
}

impl UdpTelemetryEmitter {
    /// Creates a raw UDP telemetry emitter with no sequence header and no rate limiter.
    pub const fn new(
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
    ) -> Self {
        Self {
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            next_ip_id: 1,
            seq: None,
            limiter: None,
            stats: UdpTelemetryStats::zero(),
        }
    }

    /// Enables [`UdpTelemetrySeq`] framing with `stream_id` starting at sequence `0`.
    pub const fn with_seq(mut self, stream_id: u8) -> Self {
        self.seq = Some(UdpTelemetrySeq::new(stream_id));
        self
    }

    /// Attaches an explicit [`UdpTelemetrySeq`] instance.
    pub const fn with_telemetry_seq(mut self, seq: UdpTelemetrySeq) -> Self {
        self.seq = Some(seq);
        self
    }

    /// Attaches a [`TelemetryRateLimiter`] to cap bursty telemetry traffic.
    pub const fn with_rate_limiter(mut self, limiter: TelemetryRateLimiter) -> Self {
        self.limiter = Some(limiter);
        self
    }

    /// Updates the source IPv4 address used for subsequent frames.
    pub fn set_src_ip(&mut self, src_ip: Ipv4Addr) {
        self.src_ip = src_ip;
    }

    /// Updates the destination MAC and IPv4 address used for subsequent frames.
    pub fn set_dst(&mut self, dst_mac: MacAddr, dst_ip: Ipv4Addr) {
        self.dst_mac = dst_mac;
        self.dst_ip = dst_ip;
    }

    /// Updates the source and destination UDP ports used for subsequent frames.
    pub fn set_ports(&mut self, src_port: u16, dst_port: u16) {
        self.src_port = src_port;
        self.dst_port = dst_port;
    }

    /// Returns the configured source MAC address.
    pub const fn src_mac(&self) -> MacAddr {
        self.src_mac
    }

    /// Returns the configured destination MAC address.
    pub const fn dst_mac(&self) -> MacAddr {
        self.dst_mac
    }

    /// Returns the configured source IPv4 address.
    pub const fn src_ip(&self) -> Ipv4Addr {
        self.src_ip
    }

    /// Returns the configured destination IPv4 address.
    pub const fn dst_ip(&self) -> Ipv4Addr {
        self.dst_ip
    }

    /// Returns the configured UDP source port.
    pub const fn src_port(&self) -> u16 {
        self.src_port
    }

    /// Returns the configured UDP destination port.
    pub const fn dst_port(&self) -> u16 {
        self.dst_port
    }

    /// Returns a copy of cumulative emitter statistics.
    pub const fn stats(&self) -> UdpTelemetryStats {
        self.stats
    }

    /// Returns a shared reference to the attached [`UdpTelemetrySeq`], if any.
    pub const fn seq(&self) -> Option<&UdpTelemetrySeq> {
        match &self.seq {
            Some(seq) => Some(seq),
            None => None,
        }
    }

    /// Returns a shared reference to the attached [`TelemetryRateLimiter`], if any.
    pub const fn rate_limiter(&self) -> Option<&TelemetryRateLimiter> {
        match &self.limiter {
            Some(limiter) => Some(limiter),
            None => None,
        }
    }

    /// Resets cumulative emitter statistics to zero without modifying configuration, sequence
    /// state, or rate limiter state.
    pub fn reset_stats(&mut self) {
        self.stats = UdpTelemetryStats::zero();
    }

    /// Encodes one UDP telemetry frame into `out`, using [`UdpTelemetrySeq`] framing when
    /// configured via [`Self::with_seq`] or raw UDP otherwise.
    pub fn emit(
        &mut self,
        timestamp_us: u32,
        payload: &[u8],
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<usize> {
        if self.seq.is_some() {
            self.emit_framed(timestamp_us, payload, now_ms, out)
        } else {
            self.emit_raw(payload, now_ms, out)
        }
    }

    /// Encodes one raw Ethernet II + IPv4 + UDP telemetry frame carrying `payload` into `out` when
    /// permitted by the optional rate limiter at monotonic timestamp `now_ms`.
    ///
    /// Returns `Err(Status::BUSY)` and increments [`UdpTelemetryStats::rate_limited`] when
    /// suppressed by the rate limiter. Returns `Err(Status::INVALID_ARGUMENT)` or
    /// `Err(Status::BUFFER_TOO_SMALL)` and increments [`UdpTelemetryStats::encode_failed`] on
    /// validation or buffer errors.
    pub fn emit_raw(&mut self, payload: &[u8], now_ms: u32, out: &mut [u8]) -> Result<usize> {
        if !self.check_rate_limit(now_ms) {
            return Err(Status::BUSY);
        }

        match build_udp_datagram_frame_with_id(
            self.src_mac,
            self.dst_mac,
            self.src_ip,
            self.dst_ip,
            self.src_port,
            self.dst_port,
            self.next_ip_id,
            payload,
            out,
        ) {
            Ok(n) => {
                let _ = self.alloc_ip_id();
                self.record_emit(n);
                Ok(n)
            }
            Err(err) => {
                self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Encodes one sequenced, Castagnoli CRC-32C protected Ethernet II + IPv4 + UDP telemetry
    /// frame carrying `body` directly into `out` in place without an intermediate stack copy.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when no [`UdpTelemetrySeq`] is attached, when
    /// addressing or ports are invalid, or when `body.len() > TELEMETRY_SEQ_MAX_BODY_LEN`.
    /// Returns `Err(Status::BUSY)` when suppressed by the optional rate limiter, and
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the complete frame. Leaves sequence
    /// and IPv4 identification counters untouched on error.
    pub fn emit_framed(
        &mut self,
        timestamp_us: u32,
        body: &[u8],
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<usize> {
        if self.seq.is_none() {
            self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
            return Err(Status::INVALID_ARGUMENT);
        }
        if !self.check_rate_limit(now_ms) {
            return Err(Status::BUSY);
        }
        if self.src_ip.is_unspecified()
            || self.dst_ip.is_unspecified()
            || self.src_port == 0
            || self.dst_port == 0
            || body.len() > TELEMETRY_SEQ_MAX_BODY_LEN
        {
            self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
            return Err(Status::INVALID_ARGUMENT);
        }

        let payload_len = TELEMETRY_SEQ_HEADER_LEN + body.len();
        let frame_len = ETH_IPV4_UDP_HEADER_LEN + payload_len;
        if out.len() < frame_len {
            self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
            return Err(Status::BUFFER_TOO_SMALL);
        }

        let seq = match &mut self.seq {
            Some(seq) => seq,
            None => {
                self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
                return Err(Status::INVALID_ARGUMENT);
            }
        };
        let written = match seq.encode(
            timestamp_us,
            body,
            &mut out[ETH_IPV4_UDP_HEADER_LEN..frame_len],
        ) {
            Ok(n) => n,
            Err(err) => {
                self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
                return Err(err);
            }
        };

        let mut params = UdpFrameParams::new(
            self.src_mac,
            self.dst_mac,
            self.src_ip,
            self.dst_ip,
            self.src_port,
            self.dst_port,
        );
        params.ttl = IPV4_DEFAULT_TTL;
        params.identification = self.next_ip_id;

        match encode_eth_ipv4_udp_in_place(&params, written, out) {
            Ok(n) => {
                let _ = self.alloc_ip_id();
                self.record_emit(n);
                Ok(n)
            }
            Err(err) => {
                self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
                Err(err)
            }
        }
    }

    fn check_rate_limit(&mut self, now_ms: u32) -> bool {
        let allowed = match &mut self.limiter {
            Some(limiter) => limiter.try_acquire(now_ms),
            None => true,
        };
        if !allowed {
            self.stats.rate_limited = self.stats.rate_limited.saturating_add(1);
        }
        allowed
    }

    fn record_emit(&mut self, frame_len: usize) {
        let len_u16 = u16::try_from(frame_len).unwrap_or(u16::MAX);
        self.stats.emitted = self.stats.emitted.saturating_add(1);
        self.stats.tx_bytes = self.stats.tx_bytes.saturating_add(frame_len as u64);
        self.stats.last_frame_len = len_u16;
        if len_u16 > self.stats.max_frame_len {
            self.stats.max_frame_len = len_u16;
        }
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        if self.next_ip_id == 0 {
            self.next_ip_id = 1;
        }
        id
    }
}

/// Computes rounded packet loss in permille (`0..=1000`, where `1000` is 100.0%) from unique
/// forward-progressing `received` and skipped `lost` packet counts using pure 32-bit integer math.
///
/// Right-shifts both operands together when either exceeds `2_000_000` so `r + l` and
/// `l * 1_000 + total / 2` never overflow `u32` and never invoke 64-bit division.
const fn loss_permille_u32(received: u32, lost: u32) -> u16 {
    if lost == 0 {
        return 0;
    }
    if received == 0 {
        return 1_000;
    }
    let mut r = received;
    let mut l = lost;
    while l > 2_000_000 || r > 2_000_000 {
        r >>= 1;
        l >>= 1;
    }
    let total = r + l;
    if total == 0 {
        return 0;
    }
    let pm = (l * 1_000 + total / 2) / total;
    if pm > 1_000 { 1_000 } else { pm as u16 }
}

/// Sequence ordering classification of a validated sequenced UDP telemetry datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TelemetrySeqOrder {
    /// First valid packet observed for this `(src_ip, stream_id)` stream.
    Initial,
    /// Sequence number equals `last_seq.wrapping_add(1)`.
    InOrder,
    /// Forward sequence jump skipping `missed` (`>= 1`) intervening sequence numbers.
    Gap {
        /// Number of skipped sequence numbers (`delta - 1`).
        missed: u32,
    },
    /// Sequence number equals `last_seq`.
    Duplicate,
    /// Sequence number falls behind `last_seq` in wrap-safe 32-bit modular order.
    OutOfOrder,
}

/// Validated sequenced UDP telemetry packet emitted by [`UdpTelemetryReceiver::ingest_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TelemetryRxPacket<'a> {
    /// Source IPv4 address from the validated IPv4 header.
    pub src_ip: Ipv4Addr,
    /// Source UDP port from the validated UDP header.
    pub src_port: u16,
    /// Decoded and Castagnoli CRC-32C verified 16-byte sequenced telemetry header.
    pub header: UdpTelemetryHeader,
    /// Borrowed telemetry payload body following the 16-byte header.
    pub body: &'a [u8],
    /// Sequence ordering relative to prior packets on `(src_ip, header.stream_id)`.
    pub order: TelemetrySeqOrder,
}

/// Per-stream sequence and loss tracking state stored inline inside [`UdpTelemetryReceiver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TelemetryStreamState {
    /// Source IPv4 address identifying the sending peer.
    pub src_ip: Ipv4Addr,
    /// Telemetry stream identifier from [`UdpTelemetryHeader::stream_id`].
    pub stream_id: u8,
    /// Highest forward-progressing sequence number observed on this stream.
    pub last_seq: u32,
    /// Sender microsecond timestamp carried by the packet that set [`Self::last_seq`].
    pub last_timestamp_us: u32,
    /// Count of unique forward-progressing packets (`Initial`, `InOrder`, and `Gap`).
    pub received: u32,
    /// Cumulative count of skipped sequence numbers detected on forward gaps.
    pub lost_packets: u32,
    /// Count of packets whose sequence number matched [`Self::last_seq`].
    pub duplicates: u32,
    /// Count of packets whose sequence number fell behind [`Self::last_seq`].
    pub out_of_order: u32,
}

impl TelemetryStreamState {
    /// Zeroed placeholder state usable for stack-allocated
    /// [`UdpTelemetryReceiver::snapshot_streams`] buffers in `const` and `#![no_std]` contexts.
    pub const EMPTY: Self = Self {
        src_ip: Ipv4Addr::UNSPECIFIED,
        stream_id: 0,
        last_seq: 0,
        last_timestamp_us: 0,
        received: 0,
        lost_packets: 0,
        duplicates: 0,
        out_of_order: 0,
    };

    /// Returns packet loss rate in permille (`0..=1000`, where `1000` is 100.0%) using pure
    /// 32-bit integer arithmetic.
    pub const fn loss_permille(&self) -> u16 {
        loss_permille_u32(self.received, self.lost_packets)
    }
}

impl Default for TelemetryStreamState {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Saturating packet, rejection, and body-size statistics for [`UdpTelemetryReceiver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TelemetryRxStats {
    /// Total unique forward-progressing packets accepted (`Initial`, `InOrder`, and `Gap`).
    pub received: u32,
    /// Total skipped sequence numbers detected across all tracked streams.
    pub lost_packets: u32,
    /// Total duplicate packets accepted (`seq == last_seq`).
    pub duplicates: u32,
    /// Total out-of-order packets accepted (behind `last_seq`).
    pub out_of_order: u32,
    /// Total packets addressed to the receiver rejected due to Castagnoli CRC-32C mismatch.
    pub rejected_crc: u32,
    /// Total packets addressed to the receiver rejected due to invalid framing, magic, or version.
    pub rejected_format: u32,
    /// Total valid packets from unseen streams dropped because all `MAX_STREAMS` slots were full.
    pub dropped_stream_table_full: u32,
    /// Cumulative telemetry body bytes across all returned [`TelemetryRxPacket`] values.
    pub rx_bytes: u64,
    /// Body length in bytes of the most recently returned packet (`0` before any packet).
    pub last_body_len: u16,
    /// Maximum body length in bytes observed across returned packets (`0` before any packet).
    pub max_body_len: u16,
}

impl TelemetryRxStats {
    /// Returns zeroed receiver statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            received: 0,
            lost_packets: 0,
            duplicates: 0,
            out_of_order: 0,
            rejected_crc: 0,
            rejected_format: 0,
            dropped_stream_table_full: 0,
            rx_bytes: 0,
            last_body_len: 0,
            max_body_len: 0,
        }
    }

    /// Returns aggregate packet loss rate in permille (`0..=1000`, where `1000` is 100.0%) using
    /// pure 32-bit integer arithmetic.
    pub const fn loss_permille(&self) -> u16 {
        loss_permille_u32(self.received, self.lost_packets)
    }
}

/// Fixed-capacity zero-allocation receiver for sequenced, Castagnoli CRC-32C protected UDP
/// telemetry frames.
///
/// Validates incoming Ethernet II + IPv4 + UDP frames, filters by destination UDP port and
/// optional exact destination IPv4 address, verifies the 16-byte `"LT"` v1 header and CRC-32C
/// checksum, tracks up to `MAX_STREAMS` concurrent `(src_ip, stream_id)` streams inline, and
/// detects gaps, duplicates, and out-of-order deliveries with wrap-safe 32-bit sequence math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpTelemetryReceiver<const MAX_STREAMS: usize> {
    listen_port: u16,
    local_ip: Option<Ipv4Addr>,
    streams: [Option<TelemetryStreamState>; MAX_STREAMS],
    stats: TelemetryRxStats,
}

impl<const MAX_STREAMS: usize> UdpTelemetryReceiver<MAX_STREAMS> {
    /// Creates an empty UDP telemetry receiver listening on `listen_port` for any destination IPv4
    /// address.
    pub const fn new(listen_port: u16) -> Self {
        Self {
            listen_port,
            local_ip: None,
            streams: [None; MAX_STREAMS],
            stats: TelemetryRxStats::zero(),
        }
    }

    /// Restricts acceptance to frames whose IPv4 destination address matches `local_ip` exactly.
    pub const fn with_local_ip(mut self, local_ip: Ipv4Addr) -> Self {
        self.local_ip = Some(local_ip);
        self
    }

    /// Returns the configured UDP destination port.
    pub const fn listen_port(&self) -> u16 {
        self.listen_port
    }

    /// Returns the optional exact destination IPv4 address filter.
    pub const fn local_ip(&self) -> Option<Ipv4Addr> {
        self.local_ip
    }

    /// Returns the fixed maximum number of tracked `(src_ip, stream_id)` streams (`MAX_STREAMS`).
    pub const fn capacity(&self) -> usize {
        MAX_STREAMS
    }

    /// Returns a copy of cumulative receiver statistics.
    pub const fn stats(&self) -> TelemetryRxStats {
        self.stats
    }

    /// Returns the number of currently tracked `(src_ip, stream_id)` streams.
    pub fn stream_count(&self) -> usize {
        let mut count = 0usize;
        for slot in &self.streams {
            if slot.is_some() {
                count += 1;
            }
        }
        count
    }

    /// Looks up the current tracking state for `(src_ip, stream_id)`, if present.
    pub fn stream_state(&self, src_ip: Ipv4Addr, stream_id: u8) -> Option<TelemetryStreamState> {
        for slot in &self.streams {
            if let Some(s) = *slot
                && s.src_ip == src_ip
                && s.stream_id == stream_id
            {
                return Some(s);
            }
        }
        None
    }

    /// Copies up to `out.len()` active stream states into `out` and returns the count written.
    pub fn snapshot_streams(&self, out: &mut [TelemetryStreamState]) -> usize {
        let mut written = 0usize;
        for slot in &self.streams {
            if let Some(s) = *slot {
                if written >= out.len() {
                    break;
                }
                out[written] = s;
                written += 1;
            }
        }
        written
    }

    /// Clears all tracked streams while preserving configuration and cumulative statistics.
    pub fn clear_streams(&mut self) {
        self.streams = [None; MAX_STREAMS];
    }

    /// Resets cumulative receiver statistics to zero while preserving configuration and tracked
    /// streams.
    pub fn reset_stats(&mut self) {
        self.stats = TelemetryRxStats::zero();
    }

    /// Validates an untrusted Ethernet II frame and updates per-stream sequence and loss state.
    ///
    /// Silently returns `None` (without incrementing rejection counters) for frames that fail
    /// Ethernet/IPv4/UDP parsing or checksums, carry IPv4 fragments, target another UDP port, or
    /// do not match [`Self::local_ip`] exactly when configured.
    ///
    /// For UDP frames addressed to this receiver, validates the 16-byte `"LT"` v1 header
    /// (incrementing [`TelemetryRxStats::rejected_format`] on failure) and Castagnoli CRC-32C
    /// checksum (incrementing [`TelemetryRxStats::rejected_crc`] on failure). Tracks up to
    /// `MAX_STREAMS` distinct `(src_ip, stream_id)` pairs, incrementing
    /// [`TelemetryRxStats::dropped_stream_table_full`] and returning `None` when a new stream
    /// arrives with no free slot.
    pub fn ingest_ethernet_frame<'a>(&mut self, frame: &'a [u8]) -> Option<TelemetryRxPacket<'a>> {
        let Ok(parsed) = parse_eth_ipv4_udp(frame) else {
            return None;
        };
        if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
            return None;
        }
        if parsed.udp.dst_port != self.listen_port {
            return None;
        }
        if let Some(expected_ip) = self.local_ip
            && parsed.ipv4.dst_ip != expected_ip
        {
            return None;
        }

        let datagram = parsed.payload;
        if datagram.len() < TELEMETRY_SEQ_HEADER_LEN
            || datagram[0] != TELEMETRY_SEQ_MAGIC[0]
            || datagram[1] != TELEMETRY_SEQ_MAGIC[1]
            || datagram[2] != TELEMETRY_SEQ_VERSION
        {
            self.stats.rejected_format = self.stats.rejected_format.saturating_add(1);
            return None;
        }

        let stream_id = datagram[3];
        let seq = u32::from_be_bytes([datagram[4], datagram[5], datagram[6], datagram[7]]);
        let timestamp_us =
            u32::from_be_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
        let wire_crc = u32::from_be_bytes([datagram[12], datagram[13], datagram[14], datagram[15]]);
        let body = &datagram[TELEMETRY_SEQ_HEADER_LEN..];

        let computed_crc = !crc32c_update(crc32c_update(!0u32, &datagram[..12]), body);
        if wire_crc != computed_crc {
            self.stats.rejected_crc = self.stats.rejected_crc.saturating_add(1);
            return None;
        }

        let header = UdpTelemetryHeader {
            version: TELEMETRY_SEQ_VERSION,
            stream_id,
            seq,
            timestamp_us,
            crc32c: wire_crc,
        };

        let src_ip = parsed.ipv4.src_ip;
        let mut matched_idx: Option<usize> = None;
        let mut free_idx: Option<usize> = None;
        for (i, slot) in self.streams.iter().enumerate() {
            match slot {
                Some(s) if s.src_ip == src_ip && s.stream_id == stream_id => {
                    matched_idx = Some(i);
                    break;
                }
                None if free_idx.is_none() => {
                    free_idx = Some(i);
                }
                _ => {}
            }
        }

        let order = if let Some(idx) = matched_idx {
            let Some(s) = &mut self.streams[idx] else {
                return None;
            };
            let delta = seq.wrapping_sub(s.last_seq);
            if delta == 0 {
                s.duplicates = s.duplicates.saturating_add(1);
                self.stats.duplicates = self.stats.duplicates.saturating_add(1);
                TelemetrySeqOrder::Duplicate
            } else if delta == 1 {
                s.last_seq = seq;
                s.last_timestamp_us = timestamp_us;
                s.received = s.received.saturating_add(1);
                self.stats.received = self.stats.received.saturating_add(1);
                TelemetrySeqOrder::InOrder
            } else if delta < SEQ_WRAP_HALF {
                let missed = delta - 1;
                s.last_seq = seq;
                s.last_timestamp_us = timestamp_us;
                s.received = s.received.saturating_add(1);
                s.lost_packets = s.lost_packets.saturating_add(missed);
                self.stats.received = self.stats.received.saturating_add(1);
                self.stats.lost_packets = self.stats.lost_packets.saturating_add(missed);
                TelemetrySeqOrder::Gap { missed }
            } else {
                s.out_of_order = s.out_of_order.saturating_add(1);
                self.stats.out_of_order = self.stats.out_of_order.saturating_add(1);
                TelemetrySeqOrder::OutOfOrder
            }
        } else if let Some(idx) = free_idx {
            self.streams[idx] = Some(TelemetryStreamState {
                src_ip,
                stream_id,
                last_seq: seq,
                last_timestamp_us: timestamp_us,
                received: 1,
                lost_packets: 0,
                duplicates: 0,
                out_of_order: 0,
            });
            self.stats.received = self.stats.received.saturating_add(1);
            TelemetrySeqOrder::Initial
        } else {
            self.stats.dropped_stream_table_full =
                self.stats.dropped_stream_table_full.saturating_add(1);
            return None;
        };

        let body_len_u16 = u16::try_from(body.len()).unwrap_or(u16::MAX);
        self.stats.rx_bytes = self.stats.rx_bytes.saturating_add(body.len() as u64);
        self.stats.last_body_len = body_len_u16;
        if body_len_u16 > self.stats.max_body_len {
            self.stats.max_body_len = body_len_u16;
        }

        Some(TelemetryRxPacket {
            src_ip,
            src_port: parsed.udp.src_port,
            header,
            body,
            order,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, IP_PROTO_UDP, IPV4_MIN_HEADER_LEN};
    use crate::icmp::{internet_checksum, verify_internet_checksum};

    const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x10]);
    const DST_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x10]);
    const ALT_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x20]);
    const SRC_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 9, 1);
    const DST_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 9, 2);
    const ALT_SRC_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 10, 1);
    const ALT_DST_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 10, 2);
    const SRC_PORT: u16 = 49_200;
    const DST_PORT: u16 = 5_900;

    /// Pure bitwise reference Castagnoli CRC-32C for cross-checking the nibble lookup table.
    fn crc32c_bitwise_reference(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ CRC32C_POLY_REFLECTED;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    #[test]
    fn constants_and_const_constructors() {
        let max_payload = TELEMETRY_UDP_MAX_PAYLOAD_LEN;
        let max_frame = TELEMETRY_UDP_MAX_FRAME_LEN;
        let magic = TELEMETRY_SEQ_MAGIC;
        let version = TELEMETRY_SEQ_VERSION;
        let header_len = TELEMETRY_SEQ_HEADER_LEN;
        let max_body = TELEMETRY_SEQ_MAX_BODY_LEN;
        let default_burst = DEFAULT_TELEMETRY_BURST;
        let default_refill = DEFAULT_TELEMETRY_REFILL_INTERVAL_MS;

        assert_eq!(max_payload, 1_472);
        assert_eq!(max_frame, 1_514);
        assert_eq!(
            max_frame,
            ETH_IPV4_UDP_HEADER_LEN + TELEMETRY_UDP_MAX_PAYLOAD_LEN
        );
        assert_eq!(magic, *b"LT");
        assert_eq!(version, 1);
        assert_eq!(header_len, 16);
        assert_eq!(max_body, 1_456);
        assert_eq!(default_burst, 16);
        assert_eq!(default_refill, 100);

        const CONST_CRC: u32 = crc32c(b"123456789");
        const CONST_SEQ: UdpTelemetrySeq = UdpTelemetrySeq::new(7).with_initial_seq(42);
        const CONST_LIMITER: TelemetryRateLimiter = TelemetryRateLimiter::default_limiter();
        const CONST_CLAMPED: TelemetryRateLimiter = TelemetryRateLimiter::new(3, 0);
        const CONST_STATS: UdpTelemetryStats = UdpTelemetryStats::zero();
        const CONST_EMITTER: UdpTelemetryEmitter =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_seq(3)
                .with_rate_limiter(CONST_LIMITER);

        let const_crc = CONST_CRC;
        let seq = CONST_SEQ;
        let limiter = CONST_LIMITER;
        let clamped = CONST_CLAMPED;
        let emitter = CONST_EMITTER;

        assert_eq!(const_crc, 0xE306_9283);
        assert_eq!(seq.stream_id(), 7);
        assert_eq!(seq.next_seq(), 42);
        assert_eq!(limiter.burst(), DEFAULT_TELEMETRY_BURST);
        assert_eq!(
            limiter.refill_interval_ms(),
            DEFAULT_TELEMETRY_REFILL_INTERVAL_MS
        );
        assert_eq!(limiter.available_tokens(), DEFAULT_TELEMETRY_BURST);
        assert_eq!(TelemetryRateLimiter::default(), limiter);
        assert_eq!(clamped.burst(), 3);
        assert_eq!(clamped.refill_interval_ms(), 1);
        assert_eq!(UdpTelemetryStats::default(), CONST_STATS);
        assert_eq!(emitter.src_mac(), SRC_MAC);
        assert_eq!(emitter.dst_mac(), DST_MAC);
        assert_eq!(emitter.src_ip(), SRC_IP);
        assert_eq!(emitter.dst_ip(), DST_IP);
        assert_eq!(emitter.src_port(), SRC_PORT);
        assert_eq!(emitter.dst_port(), DST_PORT);
        assert_eq!(emitter.seq(), Some(&UdpTelemetrySeq::new(3)));
        assert_eq!(emitter.rate_limiter(), Some(&CONST_LIMITER));
        assert_eq!(emitter.stats(), CONST_STATS);
    }

    #[test]
    fn crc32c_rfc3720_vector_and_incremental_equivalence() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c_bitwise_reference(b"123456789"), 0xE306_9283);

        // Incremental split across every boundary matches single-shot crc32c.
        let sample = b"123456789";
        for split in 0..=sample.len() {
            let acc = crc32c_update(!0u32, &sample[..split]);
            let acc = crc32c_update(acc, &sample[split..]);
            assert_eq!(!acc, 0xE306_9283);
        }

        // Cross-check nibble table against bitwise reference across all 256 byte values.
        let mut all_bytes = [0u8; 256];
        for (i, slot) in all_bytes.iter_mut().enumerate() {
            *slot = i as u8;
        }
        assert_eq!(crc32c(&all_bytes), crc32c_bitwise_reference(&all_bytes));

        let multi = !crc32c_update(
            crc32c_update(crc32c_update(!0u32, &all_bytes[..17]), &all_bytes[17..193]),
            &all_bytes[193..],
        );
        assert_eq!(multi, crc32c(&all_bytes));
    }

    #[test]
    fn build_udp_datagram_frame_roundtrip_and_validation() {
        let payloads: [&[u8]; 3] = [b"", b"abc", b"lemnos-telemetry"];
        let mut frame = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];

        for payload in payloads {
            let n = build_udp_datagram_frame(
                SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT, payload, &mut frame,
            )
            .unwrap();
            assert_eq!(n, ETH_IPV4_UDP_HEADER_LEN + payload.len());
            assert!(verify_internet_checksum(
                &frame[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN]
            ));

            let parsed = parse_eth_ipv4_udp(&frame[..n]).unwrap();
            assert_eq!(parsed.eth.src_mac, SRC_MAC);
            assert_eq!(parsed.eth.dst_mac, DST_MAC);
            assert_eq!(parsed.eth.ethertype, ETHERTYPE_IPV4);
            assert_eq!(parsed.ipv4.src_ip, SRC_IP);
            assert_eq!(parsed.ipv4.dst_ip, DST_IP);
            assert_eq!(parsed.ipv4.ttl, IPV4_DEFAULT_TTL);
            assert_eq!(parsed.ipv4.protocol, IP_PROTO_UDP);
            assert_eq!(parsed.ipv4.identification, 0);
            assert_eq!(parsed.udp.src_port, SRC_PORT);
            assert_eq!(parsed.udp.dst_port, DST_PORT);
            assert_ne!(parsed.udp.checksum, 0);
            assert_eq!(parsed.payload, payload);
        }

        // Maximum-sized payload (1472B) fills exact 1514B Ethernet frame with explicit IPv4 ID.
        let max_payload = [0x5Au8; TELEMETRY_UDP_MAX_PAYLOAD_LEN];
        let max_len = build_udp_datagram_frame_with_id(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            SRC_PORT,
            DST_PORT,
            0x4321,
            &max_payload,
            &mut frame,
        )
        .unwrap();
        assert_eq!(max_len, TELEMETRY_UDP_MAX_FRAME_LEN);
        let parsed_max = parse_eth_ipv4_udp(&frame[..max_len]).unwrap();
        assert_eq!(parsed_max.ipv4.identification, 0x4321);
        assert_eq!(parsed_max.payload, &max_payload[..]);

        // Unspecified IPs, zero ports, oversized payload, and short buffers are rejected.
        assert_eq!(
            build_udp_datagram_frame(
                SRC_MAC,
                DST_MAC,
                Ipv4Addr::UNSPECIFIED,
                DST_IP,
                SRC_PORT,
                DST_PORT,
                b"x",
                &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_udp_datagram_frame(
                SRC_MAC,
                DST_MAC,
                SRC_IP,
                Ipv4Addr::UNSPECIFIED,
                SRC_PORT,
                DST_PORT,
                b"x",
                &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_udp_datagram_frame(
                SRC_MAC, DST_MAC, SRC_IP, DST_IP, 0, DST_PORT, b"x", &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_udp_datagram_frame(
                SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, 0, b"x", &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        let oversized = [0u8; TELEMETRY_UDP_MAX_PAYLOAD_LEN + 1];
        assert_eq!(
            build_udp_datagram_frame(
                SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT, &oversized, &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut short_buf = [0u8; ETH_IPV4_UDP_HEADER_LEN + 3];
        assert_eq!(
            build_udp_datagram_frame(
                SRC_MAC,
                DST_MAC,
                SRC_IP,
                DST_IP,
                SRC_PORT,
                DST_PORT,
                b"abcd",
                &mut short_buf,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }

    #[test]
    fn telemetry_seq_roundtrip_wrapping_and_fail_closed_validation() {
        let mut seq = UdpTelemetrySeq::new(5).with_initial_seq(u32::MAX);
        let mut datagram = [0u8; TELEMETRY_UDP_MAX_PAYLOAD_LEN];

        // Errors must leave next_seq untouched.
        let oversized_body = [0u8; TELEMETRY_SEQ_MAX_BODY_LEN + 1];
        assert_eq!(
            seq.encode(100, &oversized_body, &mut datagram),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(seq.next_seq(), u32::MAX);

        let mut short = [0u8; TELEMETRY_SEQ_HEADER_LEN + 2];
        assert_eq!(
            seq.encode(100, b"abc", &mut short),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(seq.next_seq(), u32::MAX);

        // First encode uses u32::MAX and wraps next_seq to 0.
        let n0 = seq.encode(0x0102_0304, b"sample-0", &mut datagram).unwrap();
        assert_eq!(n0, TELEMETRY_SEQ_HEADER_LEN + 8);
        assert_eq!(seq.next_seq(), 0);
        assert_eq!(&datagram[0..2], b"LT");
        assert_eq!(datagram[2], TELEMETRY_SEQ_VERSION);
        assert_eq!(datagram[3], 5);
        assert_eq!(&datagram[4..8], &u32::MAX.to_be_bytes());
        assert_eq!(&datagram[8..12], &0x0102_0304u32.to_be_bytes());

        let (hdr0, body0) = UdpTelemetrySeq::parse(&datagram[..n0]).unwrap();
        assert_eq!(hdr0.version, TELEMETRY_SEQ_VERSION);
        assert_eq!(hdr0.stream_id, 5);
        assert_eq!(hdr0.seq, u32::MAX);
        assert_eq!(hdr0.timestamp_us, 0x0102_0304);
        assert_eq!(body0, b"sample-0");

        // Every single 1-byte bit flip across header and body fails closed.
        for idx in 0..n0 {
            let mut corrupted = [0u8; TELEMETRY_SEQ_HEADER_LEN + 8];
            corrupted.copy_from_slice(&datagram[..n0]);
            corrupted[idx] ^= 0x01;
            assert_eq!(
                UdpTelemetrySeq::parse(&corrupted),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Second encode uses wrapped seq 0 with empty body.
        let n1 = seq.encode(999, b"", &mut datagram).unwrap();
        assert_eq!(n1, TELEMETRY_SEQ_HEADER_LEN);
        assert_eq!(seq.next_seq(), 1);
        let (hdr1, body1) = UdpTelemetrySeq::parse(&datagram[..n1]).unwrap();
        assert_eq!(hdr1.seq, 0);
        assert_eq!(hdr1.timestamp_us, 999);
        assert_eq!(body1, b"");

        // Max-sized body (1456B) fills exact 1472B UDP payload.
        let max_body = [0xA5u8; TELEMETRY_SEQ_MAX_BODY_LEN];
        let n_max = seq.encode(2_000, &max_body, &mut datagram).unwrap();
        assert_eq!(n_max, TELEMETRY_UDP_MAX_PAYLOAD_LEN);
        let (hdr_max, body_max) = UdpTelemetrySeq::parse(&datagram[..n_max]).unwrap();
        assert_eq!(hdr_max.seq, 1);
        assert_eq!(body_max, &max_body[..]);

        // Reset restores sequence to 0 while keeping stream_id.
        seq.reset();
        assert_eq!(seq.stream_id(), 5);
        assert_eq!(seq.next_seq(), 0);

        // Truncated, bad magic, and unsupported version are rejected.
        for short_len in 0..TELEMETRY_SEQ_HEADER_LEN {
            assert_eq!(
                UdpTelemetrySeq::parse(&datagram[..short_len]),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        let mut bad_ver = [0u8; TELEMETRY_SEQ_HEADER_LEN];
        bad_ver[0..2].copy_from_slice(b"LT");
        bad_ver[2] = 2;
        let bad_ver_crc = !crc32c_update(!0u32, &bad_ver[..12]);
        bad_ver[12..16].copy_from_slice(&bad_ver_crc.to_be_bytes());
        assert_eq!(
            UdpTelemetrySeq::parse(&bad_ver),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_magic = [0u8; TELEMETRY_SEQ_HEADER_LEN];
        bad_magic[0..2].copy_from_slice(b"LX");
        bad_magic[2] = TELEMETRY_SEQ_VERSION;
        let bad_magic_crc = !crc32c_update(!0u32, &bad_magic[..12]);
        bad_magic[12..16].copy_from_slice(&bad_magic_crc.to_be_bytes());
        assert_eq!(
            UdpTelemetrySeq::parse(&bad_magic),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn rate_limiter_burst_refill_remainder_and_wraparound() {
        let mut zero_burst = TelemetryRateLimiter::new(0, 100);
        assert!(!zero_burst.try_acquire(10));
        assert_eq!(zero_burst.emitted_count(), 0);
        assert_eq!(zero_burst.dropped_count(), 1);

        let mut lim = TelemetryRateLimiter::new(2, 100);
        let start = u32::MAX - 49;

        // Drain burst of 2 at start.
        assert!(lim.try_acquire(start));
        assert!(lim.try_acquire(start));
        assert_eq!(lim.available_tokens(), 0);
        assert!(!lim.try_acquire(start));

        // 99 ms elapsed across u32::MAX wraparound is still short of 100 ms.
        assert!(!lim.try_acquire(49));

        // 150 ms elapsed across wraparound: gains 1 token, retains 50 ms remainder.
        assert!(lim.try_acquire(100));
        assert!(!lim.try_acquire(100));

        // 50 ms more reaches 200 ms total: gains 1 token because remainder was preserved.
        assert!(lim.try_acquire(150));
        assert!(!lim.try_acquire(150));

        // Long idle refills up to burst capacity (2), never exceeding it.
        assert!(lim.try_acquire(10_000));
        assert_eq!(lim.available_tokens(), 1);
        assert!(lim.try_acquire(10_000));
        assert_eq!(lim.available_tokens(), 0);
        assert!(!lim.try_acquire(10_000));

        assert_eq!(lim.emitted_count(), 6);
        assert_eq!(lim.dropped_count(), 5);

        lim.reset();
        assert_eq!(lim.available_tokens(), 2);
        assert_eq!(lim.emitted_count(), 0);
        assert_eq!(lim.dropped_count(), 0);
    }

    #[test]
    fn emitter_raw_and_framed_roundtrip_throttling_and_stats() {
        let mut raw_emitter =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_rate_limiter(TelemetryRateLimiter::new(2, 100));

        let mut buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];

        // Calling emit_framed without with_seq fails closed without consuming a token.
        assert_eq!(
            raw_emitter.emit_framed(10, b"nope", 1_000, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(raw_emitter.stats().encode_failed, 1);
        assert_eq!(raw_emitter.rate_limiter().unwrap().available_tokens(), 2);

        // Raw emit succeeds twice, then throttles with BUSY.
        let r1 = raw_emitter.emit(0, b"ping", 1_000, &mut buf).unwrap();
        let p1 = parse_eth_ipv4_udp(&buf[..r1]).unwrap();
        assert_eq!(p1.ipv4.identification, 1);
        assert_eq!(p1.payload, b"ping");

        let r2 = raw_emitter
            .emit_raw(b"longer-payload", 1_000, &mut buf)
            .unwrap();
        let p2 = parse_eth_ipv4_udp(&buf[..r2]).unwrap();
        assert_eq!(p2.ipv4.identification, 2);
        assert_eq!(p2.payload, b"longer-payload");

        assert_eq!(
            raw_emitter.emit(0, b"dropped", 1_050, &mut buf),
            Err(Status::BUSY)
        );

        // Runtime destination/source/port updates apply on next permitted emit.
        raw_emitter.set_src_ip(ALT_SRC_IP);
        raw_emitter.set_dst(ALT_MAC, ALT_DST_IP);
        raw_emitter.set_ports(50_000, 6_000);
        let r3 = raw_emitter.emit(0, b"moved", 1_100, &mut buf).unwrap();
        let p3 = parse_eth_ipv4_udp(&buf[..r3]).unwrap();
        assert_eq!(p3.eth.dst_mac, ALT_MAC);
        assert_eq!(p3.ipv4.src_ip, ALT_SRC_IP);
        assert_eq!(p3.ipv4.dst_ip, ALT_DST_IP);
        assert_eq!(p3.udp.src_port, 50_000);
        assert_eq!(p3.udp.dst_port, 6_000);
        assert_eq!(p3.ipv4.identification, 3);
        assert_eq!(p3.payload, b"moved");

        assert_eq!(
            raw_emitter.stats(),
            UdpTelemetryStats {
                emitted: 3,
                rate_limited: 1,
                encode_failed: 1,
                tx_bytes: (r1 + r2 + r3) as u64,
                last_frame_len: r3 as u16,
                max_frame_len: r2 as u16,
            }
        );

        raw_emitter.reset_stats();
        assert_eq!(raw_emitter.stats(), UdpTelemetryStats::zero());

        // Sequenced + CRC-32C framed emitter round-trip.
        let mut framed_emitter =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_seq(9)
                .with_rate_limiter(TelemetryRateLimiter::new(2, 100));

        let f1 = framed_emitter
            .emit(12_345, b"frame-a", 500, &mut buf)
            .unwrap();
        assert_eq!(
            f1,
            ETH_IPV4_UDP_HEADER_LEN + TELEMETRY_SEQ_HEADER_LEN + b"frame-a".len()
        );
        let parsed_f1 = parse_eth_ipv4_udp(&buf[..f1]).unwrap();
        assert_eq!(parsed_f1.ipv4.identification, 1);
        let (hdr1, body1) = UdpTelemetrySeq::parse(parsed_f1.payload).unwrap();
        assert_eq!(hdr1.stream_id, 9);
        assert_eq!(hdr1.seq, 0);
        assert_eq!(hdr1.timestamp_us, 12_345);
        assert_eq!(body1, b"frame-a");

        // Short buffer error must not advance sequence number or IPv4 identification.
        let mut tiny = [0u8; 32];
        assert_eq!(
            framed_emitter.emit(12_400, b"too-small", 500, &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(framed_emitter.seq().unwrap().next_seq(), 1);

        // Rate-limited call returns BUSY and leaves sequence untouched.
        assert_eq!(
            framed_emitter.emit(12_500, b"busy", 500, &mut buf),
            Err(Status::BUSY)
        );
        assert_eq!(framed_emitter.seq().unwrap().next_seq(), 1);

        // Next permitted framed emit uses seq 1 and IPv4 ID 2.
        let f2 = framed_emitter
            .emit(12_600, b"frame-b-longer", 600, &mut buf)
            .unwrap();
        let parsed_f2 = parse_eth_ipv4_udp(&buf[..f2]).unwrap();
        assert_eq!(parsed_f2.ipv4.identification, 2);
        let (hdr2, body2) = UdpTelemetrySeq::parse(parsed_f2.payload).unwrap();
        assert_eq!(hdr2.stream_id, 9);
        assert_eq!(hdr2.seq, 1);
        assert_eq!(hdr2.timestamp_us, 12_600);
        assert_eq!(body2, b"frame-b-longer");

        assert_eq!(
            framed_emitter.stats(),
            UdpTelemetryStats {
                emitted: 2,
                rate_limited: 1,
                encode_failed: 1,
                tx_bytes: (f1 + f2) as u64,
                last_frame_len: f2 as u16,
                max_frame_len: f2 as u16,
            }
        );
    }

    #[test]
    fn receiver_constants_and_const_constructors() {
        const CONST_STREAM: TelemetryStreamState = TelemetryStreamState::EMPTY;
        const CONST_RX_STATS: TelemetryRxStats = TelemetryRxStats::zero();
        const CONST_RX: UdpTelemetryReceiver<DEFAULT_TELEMETRY_RX_MAX_STREAMS> =
            UdpTelemetryReceiver::new(DST_PORT).with_local_ip(DST_IP);
        const CONST_RX_ANY_IP: UdpTelemetryReceiver<4> = UdpTelemetryReceiver::new(DST_PORT);
        const CONST_STREAM_LOSS: u16 = CONST_STREAM.loss_permille();
        const CONST_STATS_LOSS: u16 = CONST_RX_STATS.loss_permille();

        let max_streams = DEFAULT_TELEMETRY_RX_MAX_STREAMS;
        let stream = CONST_STREAM;
        let stats = CONST_RX_STATS;
        let rx = CONST_RX;
        let rx_any = CONST_RX_ANY_IP;
        let stream_loss = CONST_STREAM_LOSS;
        let stats_loss = CONST_STATS_LOSS;

        assert_eq!(max_streams, 8);
        assert_eq!(stream, TelemetryStreamState::default());
        assert_eq!(stream.src_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(stream.stream_id, 0);
        assert_eq!(stream_loss, 0);
        assert_eq!(stats, TelemetryRxStats::default());
        assert_eq!(stats_loss, 0);
        assert_eq!(rx.listen_port(), DST_PORT);
        assert_eq!(rx.local_ip(), Some(DST_IP));
        assert_eq!(rx.capacity(), DEFAULT_TELEMETRY_RX_MAX_STREAMS);
        assert_eq!(rx.stats(), stats);
        assert_eq!(rx.stream_count(), 0);
        assert_eq!(rx_any.local_ip(), None);
        assert_eq!(rx_any.capacity(), 4);
    }

    #[test]
    fn receiver_loopback_order_gap_duplicate_out_of_order_and_wraparound() {
        let mut rx: UdpTelemetryReceiver<DEFAULT_TELEMETRY_RX_MAX_STREAMS> =
            UdpTelemetryReceiver::new(DST_PORT).with_local_ip(DST_IP);
        let mut em1 =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_seq(1);

        let mut f0 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut f1 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut f5 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut scratch = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];

        let n0 = em1.emit(1_000, b"pkt-0", 0, &mut f0).unwrap();
        let n1 = em1.emit(2_000, b"pkt-1-longer", 0, &mut f1).unwrap();
        // Drop seq 2, 3, 4 on the wire.
        let _ = em1.emit(3_000, b"drop-2", 0, &mut scratch).unwrap();
        let _ = em1.emit(4_000, b"drop-3", 0, &mut scratch).unwrap();
        let _ = em1.emit(5_000, b"drop-4", 0, &mut scratch).unwrap();
        let n5 = em1.emit(6_000, b"pkt-5", 0, &mut f5).unwrap();

        let p0 = rx.ingest_ethernet_frame(&f0[..n0]).unwrap();
        assert_eq!(p0.src_ip, SRC_IP);
        assert_eq!(p0.src_port, SRC_PORT);
        assert_eq!(p0.header.stream_id, 1);
        assert_eq!(p0.header.seq, 0);
        assert_eq!(p0.header.timestamp_us, 1_000);
        assert_eq!(p0.body, b"pkt-0");
        assert_eq!(p0.order, TelemetrySeqOrder::Initial);

        let p1 = rx.ingest_ethernet_frame(&f1[..n1]).unwrap();
        assert_eq!(p1.header.seq, 1);
        assert_eq!(p1.body, b"pkt-1-longer");
        assert_eq!(p1.order, TelemetrySeqOrder::InOrder);

        let p5 = rx.ingest_ethernet_frame(&f5[..n5]).unwrap();
        assert_eq!(p5.header.seq, 5);
        assert_eq!(p5.header.timestamp_us, 6_000);
        assert_eq!(p5.body, b"pkt-5");
        assert_eq!(p5.order, TelemetrySeqOrder::Gap { missed: 3 });

        // Replaying seq 5 classifies as Duplicate without moving last_seq.
        let p5_dup = rx.ingest_ethernet_frame(&f5[..n5]).unwrap();
        assert_eq!(p5_dup.order, TelemetrySeqOrder::Duplicate);

        // Replaying seq 1 and seq 0 classifies as OutOfOrder without regressing last_seq.
        let p1_ooo = rx.ingest_ethernet_frame(&f1[..n1]).unwrap();
        assert_eq!(p1_ooo.order, TelemetrySeqOrder::OutOfOrder);
        let p0_ooo = rx.ingest_ethernet_frame(&f0[..n0]).unwrap();
        assert_eq!(p0_ooo.order, TelemetrySeqOrder::OutOfOrder);

        let s1 = rx.stream_state(SRC_IP, 1).unwrap();
        assert_eq!(
            s1,
            TelemetryStreamState {
                src_ip: SRC_IP,
                stream_id: 1,
                last_seq: 5,
                last_timestamp_us: 6_000,
                received: 3,
                lost_packets: 3,
                duplicates: 1,
                out_of_order: 2,
            }
        );
        assert_eq!(s1.loss_permille(), 500);

        let expected_rx_bytes =
            (b"pkt-0".len() * 2 + b"pkt-1-longer".len() * 2 + b"pkt-5".len() * 2) as u64;
        assert_eq!(
            rx.stats(),
            TelemetryRxStats {
                received: 3,
                lost_packets: 3,
                duplicates: 1,
                out_of_order: 2,
                rejected_crc: 0,
                rejected_format: 0,
                dropped_stream_table_full: 0,
                rx_bytes: expected_rx_bytes,
                last_body_len: b"pkt-0".len() as u16,
                max_body_len: b"pkt-1-longer".len() as u16,
            }
        );
        assert_eq!(rx.stats().loss_permille(), 500);

        // Sequence wraparound across u32::MAX -> 0 is InOrder, and replaying u32::MAX is OutOfOrder.
        let mut em2 =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_telemetry_seq(UdpTelemetrySeq::new(2).with_initial_seq(u32::MAX - 1));
        let mut fw_pre = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut fw_max = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut fw_zero = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let nw_pre = em2.emit(10, b"a", 0, &mut fw_pre).unwrap();
        let nw_max = em2.emit(20, b"b", 0, &mut fw_max).unwrap();
        let nw_zero = em2.emit(30, b"c", 0, &mut fw_zero).unwrap();

        assert_eq!(
            rx.ingest_ethernet_frame(&fw_pre[..nw_pre]).unwrap().order,
            TelemetrySeqOrder::Initial
        );
        assert_eq!(
            rx.ingest_ethernet_frame(&fw_max[..nw_max]).unwrap().order,
            TelemetrySeqOrder::InOrder
        );
        assert_eq!(
            rx.ingest_ethernet_frame(&fw_zero[..nw_zero]).unwrap().order,
            TelemetrySeqOrder::InOrder
        );
        assert_eq!(
            rx.ingest_ethernet_frame(&fw_max[..nw_max]).unwrap().order,
            TelemetrySeqOrder::OutOfOrder
        );
        let s2 = rx.stream_state(SRC_IP, 2).unwrap();
        assert_eq!(s2.last_seq, 0);
        assert_eq!(s2.last_timestamp_us, 30);
        assert_eq!(s2.received, 3);
        assert_eq!(s2.lost_packets, 0);
        assert_eq!(s2.out_of_order, 1);

        // Sequence gap across wraparound: u32::MAX -> 2 skips 0 and 1 (missed = 2).
        let mut em3 =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_telemetry_seq(UdpTelemetrySeq::new(3).with_initial_seq(u32::MAX));
        let mut fg_max = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut fg_two = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let ng_max = em3.emit(100, b"x", 0, &mut fg_max).unwrap();
        let _ = em3.emit(101, b"skip0", 0, &mut scratch).unwrap();
        let _ = em3.emit(102, b"skip1", 0, &mut scratch).unwrap();
        let ng_two = em3.emit(103, b"y", 0, &mut fg_two).unwrap();

        assert_eq!(
            rx.ingest_ethernet_frame(&fg_max[..ng_max]).unwrap().order,
            TelemetrySeqOrder::Initial
        );
        assert_eq!(
            rx.ingest_ethernet_frame(&fg_two[..ng_two]).unwrap().order,
            TelemetrySeqOrder::Gap { missed: 2 }
        );
        let s3 = rx.stream_state(SRC_IP, 3).unwrap();
        assert_eq!(s3.last_seq, 2);
        assert_eq!(s3.received, 2);
        assert_eq!(s3.lost_packets, 2);
        assert_eq!(s3.loss_permille(), 500);
    }

    #[test]
    fn receiver_loss_permille_pure_u32_accuracy() {
        let cases: [(u32, u32, u16); 13] = [
            (0, 0, 0),
            (10, 0, 0),
            (0, 5, 1_000),
            (3, 1, 250),
            (1, 1, 500),
            (2, 1, 333),
            (1, 2, 667),
            (3_000_000_000, 1_000_000_000, 250),
            (u32::MAX, u32::MAX, 500),
            (u32::MAX, 1, 0),
            (1, u32::MAX, 1_000),
            (u32::MAX - 10, 0, 0),
            (0, u32::MAX, 1_000),
        ];

        for (received, lost_packets, expected) in cases {
            let stream = TelemetryStreamState {
                received,
                lost_packets,
                ..TelemetryStreamState::EMPTY
            };
            let stats = TelemetryRxStats {
                received,
                lost_packets,
                ..TelemetryRxStats::zero()
            };
            assert_eq!(stream.loss_permille(), expected);
            assert_eq!(stats.loss_permille(), expected);
        }
    }

    #[test]
    fn receiver_multi_stream_isolation_table_full_and_snapshot_clear_reset() {
        let mut rx: UdpTelemetryReceiver<2> = UdpTelemetryReceiver::new(DST_PORT);
        let mut em_a =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_seq(1);
        let mut em_b =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, ALT_SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_seq(1);
        let mut em_c =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
                .with_seq(2);

        let mut buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];

        // Two distinct peers using the same stream_id occupy two separate slots.
        let n_a0 = em_a.emit(100, b"a0", 0, &mut buf).unwrap();
        assert_eq!(
            rx.ingest_ethernet_frame(&buf[..n_a0]).unwrap().order,
            TelemetrySeqOrder::Initial
        );
        let n_b0 = em_b.emit(200, b"b0", 0, &mut buf).unwrap();
        assert_eq!(
            rx.ingest_ethernet_frame(&buf[..n_b0]).unwrap().order,
            TelemetrySeqOrder::Initial
        );
        assert_eq!(rx.stream_count(), 2);

        // Table is full: a third unseen stream is dropped without altering rx_bytes.
        let rx_bytes_before = rx.stats().rx_bytes;
        let n_c0 = em_c.emit(300, b"c0-dropped", 0, &mut buf).unwrap();
        assert!(rx.ingest_ethernet_frame(&buf[..n_c0]).is_none());
        assert_eq!(rx.stats().dropped_stream_table_full, 1);
        assert_eq!(rx.stats().rx_bytes, rx_bytes_before);
        assert_eq!(rx.stream_count(), 2);
        assert!(rx.stream_state(SRC_IP, 2).is_none());

        // Existing stream continues normally while table is full.
        let n_a1 = em_a.emit(110, b"a1", 0, &mut buf).unwrap();
        let pkt_a1 = rx.ingest_ethernet_frame(&buf[..n_a1]).unwrap();
        assert_eq!(pkt_a1.order, TelemetrySeqOrder::InOrder);
        assert_eq!(rx.stream_state(SRC_IP, 1).unwrap().received, 2);
        assert_eq!(rx.stream_state(ALT_SRC_IP, 1).unwrap().received, 1);

        // snapshot_streams respects output buffer length and copies active entries.
        let mut small = [TelemetryStreamState::EMPTY; 1];
        assert_eq!(rx.snapshot_streams(&mut small), 1);
        assert_eq!(small[0], rx.stream_state(SRC_IP, 1).unwrap());

        let mut full = [TelemetryStreamState::EMPTY; 4];
        assert_eq!(rx.snapshot_streams(&mut full), 2);
        assert_eq!(full[0], rx.stream_state(SRC_IP, 1).unwrap());
        assert_eq!(full[1], rx.stream_state(ALT_SRC_IP, 1).unwrap());
        assert_eq!(full[2], TelemetryStreamState::EMPTY);

        // Zero-capacity receiver drops every unseen stream cleanly.
        let mut zero_rx: UdpTelemetryReceiver<0> = UdpTelemetryReceiver::new(DST_PORT);
        assert!(zero_rx.ingest_ethernet_frame(&buf[..n_a1]).is_none());
        assert_eq!(zero_rx.stream_count(), 0);
        assert_eq!(zero_rx.stats().dropped_stream_table_full, 1);

        // clear_streams frees all slots while keeping stats.
        let stats_before_clear = rx.stats();
        rx.clear_streams();
        assert_eq!(rx.stream_count(), 0);
        assert_eq!(rx.stats(), stats_before_clear);
        assert!(rx.stream_state(SRC_IP, 1).is_none());

        let n_c1 = em_c.emit(310, b"c1-now-fits", 0, &mut buf).unwrap();
        assert_eq!(
            rx.ingest_ethernet_frame(&buf[..n_c1]).unwrap().order,
            TelemetrySeqOrder::Initial
        );
        assert_eq!(rx.stream_count(), 1);

        // reset_stats zeroes counters while preserving active streams.
        rx.reset_stats();
        assert_eq!(rx.stats(), TelemetryRxStats::zero());
        assert_eq!(rx.stream_count(), 1);
        assert!(rx.stream_state(SRC_IP, 2).is_some());
    }

    #[test]
    fn receiver_fail_closed_validation_and_ethernet_padding() {
        let mut rx: UdpTelemetryReceiver<4> =
            UdpTelemetryReceiver::new(DST_PORT).with_local_ip(DST_IP);
        let mut em = UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT)
            .with_seq(4);
        let mut buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];

        // 1. Traffic to another UDP port is silently ignored without touching rejected stats.
        let mut wrong_port_em =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, SRC_PORT, DST_PORT + 1)
                .with_seq(4);
        let n_wp = wrong_port_em.emit(10, b"other-port", 0, &mut buf).unwrap();
        assert!(rx.ingest_ethernet_frame(&buf[..n_wp]).is_none());
        assert_eq!(rx.stats(), TelemetryRxStats::zero());

        // 2. Traffic to another destination IP is silently ignored when local_ip is set.
        let mut wrong_ip_em =
            UdpTelemetryEmitter::new(SRC_MAC, DST_MAC, SRC_IP, ALT_DST_IP, SRC_PORT, DST_PORT)
                .with_seq(4);
        let n_wi = wrong_ip_em.emit(20, b"other-ip", 0, &mut buf).unwrap();
        assert!(rx.ingest_ethernet_frame(&buf[..n_wi]).is_none());
        assert_eq!(rx.stats(), TelemetryRxStats::zero());

        // Without local_ip filter, ALT_DST_IP is accepted.
        let mut rx_any: UdpTelemetryReceiver<4> = UdpTelemetryReceiver::new(DST_PORT);
        assert!(rx_any.ingest_ethernet_frame(&buf[..n_wi]).is_some());

        // 3. Fragmented IPv4 frames (MF flag or non-zero fragment offset) are rejected silently.
        let n_valid = em.emit(30, b"padded-ok", 0, &mut buf).unwrap();
        for frag_word in [0x2000u16, 0x0008u16] {
            let mut frag = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
            frag[..n_valid].copy_from_slice(&buf[..n_valid]);
            let ip_start = ETHERNET_HEADER_LEN;
            let ip_end = ip_start + IPV4_MIN_HEADER_LEN;
            frag[ip_start + 6..ip_start + 8].copy_from_slice(&frag_word.to_be_bytes());
            frag[ip_start + 10] = 0;
            frag[ip_start + 11] = 0;
            let csum = internet_checksum(&frag[ip_start..ip_end]).to_be_bytes();
            frag[ip_start + 10] = csum[0];
            frag[ip_start + 11] = csum[1];
            assert!(rx.ingest_ethernet_frame(&frag[..n_valid]).is_none());
        }
        assert_eq!(rx.stats(), TelemetryRxStats::zero());

        // 4. Bad IPv4 header checksum and bad UDP checksum are rejected silently.
        let mut bad_ip = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        bad_ip[..n_valid].copy_from_slice(&buf[..n_valid]);
        bad_ip[ETHERNET_HEADER_LEN + 10] ^= 0x01;
        assert!(rx.ingest_ethernet_frame(&bad_ip[..n_valid]).is_none());

        let mut bad_udp = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        bad_udp[..n_valid].copy_from_slice(&buf[..n_valid]);
        bad_udp[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 6] ^= 0x01;
        assert!(rx.ingest_ethernet_frame(&bad_udp[..n_valid]).is_none());
        assert_eq!(rx.stats(), TelemetryRxStats::zero());

        // 5. Truncated payload, bad magic, and bad version increment rejected_format.
        let mut fmt_frame = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let n_trunc = build_udp_datagram_frame(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            SRC_PORT,
            DST_PORT,
            b"LT\x01short",
            &mut fmt_frame,
        )
        .unwrap();
        assert!(rx.ingest_ethernet_frame(&fmt_frame[..n_trunc]).is_none());

        let mut bad_magic = [0u8; TELEMETRY_SEQ_HEADER_LEN];
        bad_magic[0..2].copy_from_slice(b"LX");
        bad_magic[2] = TELEMETRY_SEQ_VERSION;
        let n_bm = build_udp_datagram_frame(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            SRC_PORT,
            DST_PORT,
            &bad_magic,
            &mut fmt_frame,
        )
        .unwrap();
        assert!(rx.ingest_ethernet_frame(&fmt_frame[..n_bm]).is_none());

        let mut bad_ver = [0u8; TELEMETRY_SEQ_HEADER_LEN];
        bad_ver[0..2].copy_from_slice(b"LT");
        bad_ver[2] = TELEMETRY_SEQ_VERSION + 1;
        let n_bv = build_udp_datagram_frame(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            SRC_PORT,
            DST_PORT,
            &bad_ver,
            &mut fmt_frame,
        )
        .unwrap();
        assert!(rx.ingest_ethernet_frame(&fmt_frame[..n_bv]).is_none());
        assert_eq!(rx.stats().rejected_format, 3);
        assert_eq!(rx.stats().rejected_crc, 0);

        // 6. Single-bit flips in header fields [3..16] or body increment rejected_crc.
        let mut seq = UdpTelemetrySeq::new(4);
        let mut good_dgram = [0u8; TELEMETRY_SEQ_HEADER_LEN + 6];
        let dgram_len = seq.encode(42, b"verify", &mut good_dgram).unwrap();
        for flip_idx in [3usize, 7, 15, TELEMETRY_SEQ_HEADER_LEN + 2] {
            let mut bad_dgram = good_dgram;
            bad_dgram[flip_idx] ^= 0x01;
            let n_bad = build_udp_datagram_frame(
                SRC_MAC,
                DST_MAC,
                SRC_IP,
                DST_IP,
                SRC_PORT,
                DST_PORT,
                &bad_dgram[..dgram_len],
                &mut fmt_frame,
            )
            .unwrap();
            assert!(rx.ingest_ethernet_frame(&fmt_frame[..n_bad]).is_none());
        }
        assert_eq!(rx.stats().rejected_format, 3);
        assert_eq!(rx.stats().rejected_crc, 4);

        // 7. Trailing Ethernet padding beyond IPv4/UDP lengths is trimmed cleanly.
        let mut padded = [0xEEu8; 128];
        padded[..n_valid].copy_from_slice(&buf[..n_valid]);
        let pkt = rx.ingest_ethernet_frame(&padded).unwrap();
        assert_eq!(pkt.order, TelemetrySeqOrder::Initial);
        assert_eq!(pkt.header.stream_id, 4);
        assert_eq!(pkt.header.seq, 0);
        assert_eq!(pkt.header.timestamp_us, 30);
        assert_eq!(pkt.body, b"padded-ok");
    }
}
