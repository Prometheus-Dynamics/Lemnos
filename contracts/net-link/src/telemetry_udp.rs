//! Zero-allocation `#![no_std]` UDP telemetry datagram framing and rate-limited emitter.
//!
//! Encodes raw or sequenced, Castagnoli CRC-32C protected telemetry payloads into complete
//! Ethernet II + IPv4 + UDP frames and rate-limits bursts with a wrap-safe 32-bit monotonic
//! millisecond token bucket without heap allocation, floating-point math, 64-bit division, or
//! `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, IPV4_DEFAULT_TTL, UdpFrameParams, build_eth_ipv4_udp,
    encode_eth_ipv4_udp_in_place,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, IP_PROTO_UDP, IPV4_MIN_HEADER_LEN, parse_eth_ipv4_udp,
    };
    use crate::icmp::verify_internet_checksum;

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
}
