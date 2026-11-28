//! Zero-allocation `#![no_std]` RFC 5424 and RFC 3164 UDP syslog emitter.
//!
//! Encodes sanitized ASCII syslog payloads into complete Ethernet II + IPv4 + UDP/514 frames and
//! rate-limits bursts with a wrap-safe 32-bit monotonic millisecond token bucket without heap
//! allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{ETH_IPV4_UDP_HEADER_LEN, IPV4_DEFAULT_TTL, UdpFrameParams, build_eth_ipv4_udp};
use crate::{Ipv4Addr, MacAddr};

/// Standard UDP destination port for syslog messages (`514`, RFC 5426).
pub const SYSLOG_UDP_PORT: u16 = 514;

/// Default ephemeral UDP source port used by [`build_syslog_frame`] and [`UdpSyslogEmitter`].
pub const DEFAULT_SYSLOG_SRC_PORT: u16 = 51_514;

/// Maximum UDP syslog payload length in bytes (`512`).
///
/// Fits within a standard 1500-byte Ethernet MTU and satisfies the RFC 5424 minimum receiver size
/// of 480 bytes.
pub const SYSLOG_MAX_PAYLOAD_LEN: usize = 512;

/// Maximum wire length in bytes of a complete Ethernet II + IPv4 + UDP + syslog frame (`554`).
pub const SYSLOG_MAX_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + SYSLOG_MAX_PAYLOAD_LEN;

/// Maximum sanitized hostname length in bytes (`64`).
pub const SYSLOG_MAX_HOSTNAME_LEN: usize = 64;

/// Maximum sanitized application name length in bytes (`32`).
pub const SYSLOG_MAX_APP_NAME_LEN: usize = 32;

/// Default token-bucket burst capacity for [`SyslogRateLimiter`] (`8` messages).
pub const DEFAULT_SYSLOG_BURST: u32 = 8;

/// Default token-bucket refill interval in milliseconds (`250` ms, 4 messages/second steady rate).
pub const DEFAULT_SYSLOG_REFILL_INTERVAL_MS: u32 = 250;

/// RFC 5424 / RFC 3164 syslog severity level (`0..=7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SyslogSeverity {
    /// System is unusable (`0`).
    Emergency = 0,
    /// Action must be taken immediately (`1`).
    Alert = 1,
    /// Critical conditions (`2`).
    Critical = 2,
    /// Error conditions (`3`).
    Error = 3,
    /// Warning conditions (`4`).
    Warning = 4,
    /// Normal but significant condition (`5`).
    Notice = 5,
    /// Informational messages (`6`).
    Informational = 6,
    /// Debug-level messages (`7`).
    Debug = 7,
}

impl SyslogSeverity {
    /// Returns the numeric RFC 5424 severity code (`0..=7`).
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// RFC 5424 / RFC 3164 syslog facility code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SyslogFacility {
    /// Kernel messages (`0`).
    Kernel = 0,
    /// User-level messages (`1`).
    User = 1,
    /// System daemons (`3`).
    Daemon = 3,
    /// Messages generated internally by syslogd (`5`).
    Syslog = 5,
    /// Local use 0 (`16`).
    Local0 = 16,
    /// Local use 1 (`17`).
    Local1 = 17,
    /// Local use 2 (`18`).
    Local2 = 18,
    /// Local use 3 (`19`).
    Local3 = 19,
    /// Local use 4 (`20`).
    Local4 = 20,
    /// Local use 5 (`21`).
    Local5 = 21,
    /// Local use 6 (`22`).
    Local6 = 22,
    /// Local use 7 (`23`).
    Local7 = 23,
}

impl SyslogFacility {
    /// Returns the numeric RFC 5424 facility code.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Computes the RFC 5424 PRI value `((facility as u8) << 3) | (severity as u8)`.
    pub const fn pri(self, severity: SyslogSeverity) -> u8 {
        ((self as u8) << 3) | (severity as u8)
    }
}

/// Wire text format for encoded UDP syslog payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SyslogFormat {
    /// RFC 5424 wire format without timestamp or structured data:
    /// `<PRI>1 - <hostname> <app_name> - - - <msg>`.
    #[default]
    Rfc5424,
    /// RFC 3164 BSD-style wire format without timestamp:
    /// `<PRI><hostname> <app_name>: <msg>`.
    Rfc3164,
}

const fn sanitize_token_byte(b: u8) -> u8 {
    if b.is_ascii_graphic() { b } else { b'_' }
}

const fn sanitize_msg_byte(b: u8) -> u8 {
    if b.is_ascii_graphic() || b == b' ' {
        b
    } else if b == b'\r' || b == b'\n' || b == b'\t' {
        b' '
    } else {
        b'?'
    }
}

const fn pri_decimal_len(pri: u8) -> usize {
    if pri >= 100 {
        3
    } else if pri >= 10 {
        2
    } else {
        1
    }
}

fn write_pri_decimal(pri: u8, out: &mut [u8], pos: &mut usize) {
    if pri >= 100 {
        out[*pos] = b'0' + (pri / 100);
        out[*pos + 1] = b'0' + ((pri / 10) % 10);
        out[*pos + 2] = b'0' + (pri % 10);
        *pos += 3;
    } else if pri >= 10 {
        out[*pos] = b'0' + (pri / 10);
        out[*pos + 1] = b'0' + (pri % 10);
        *pos += 2;
    } else {
        out[*pos] = b'0' + pri;
        *pos += 1;
    }
}

fn write_sanitized_token(token: &str, max_len: usize, out: &mut [u8], pos: &mut usize) {
    if token.is_empty() {
        out[*pos] = b'-';
        *pos += 1;
        return;
    }
    let bytes = token.as_bytes();
    let len = bytes.len().min(max_len);
    for &b in &bytes[..len] {
        out[*pos] = sanitize_token_byte(b);
        *pos += 1;
    }
}

/// Encodes a sanitized RFC 5424 or RFC 3164 syslog payload into `out`.
///
/// Sanitizes `hostname` and `app_name` strictly to printable non-whitespace ASCII (`0x21..=0x7E`),
/// replacing invalid bytes with `b'_'`, falling back to `"-"` when empty, and clamping to
/// [`SYSLOG_MAX_HOSTNAME_LEN`] and [`SYSLOG_MAX_APP_NAME_LEN`]. Sanitizes `msg` to printable ASCII
/// (`0x20..=0x7E`), mapping `\r`, `\n`, and `\t` to `b' '` and other control or non-ASCII bytes to
/// `b'?'` so a single datagram cannot inject forged multi-line entries.
///
/// Truncates `msg` cleanly to fit within `out.len().min(SYSLOG_MAX_PAYLOAD_LEN)`. Returns `None`
/// without modifying `out` when `out` cannot even hold the syslog header.
pub fn encode_syslog_payload(
    format: SyslogFormat,
    facility: SyslogFacility,
    severity: SyslogSeverity,
    hostname: &str,
    app_name: &str,
    msg: &str,
    out: &mut [u8],
) -> Option<usize> {
    let pri = facility.pri(severity);
    let pri_len = pri_decimal_len(pri);
    let host_len = if hostname.is_empty() {
        1
    } else {
        hostname.len().min(SYSLOG_MAX_HOSTNAME_LEN)
    };
    let app_len = if app_name.is_empty() {
        1
    } else {
        app_name.len().min(SYSLOG_MAX_APP_NAME_LEN)
    };

    let header_len = match format {
        // `<PRI>1 - <hostname> <app_name> - - - `
        SyslogFormat::Rfc5424 => 1 + pri_len + 5 + host_len + 1 + app_len + 7,
        // `<PRI><hostname> <app_name>: `
        SyslogFormat::Rfc3164 => 1 + pri_len + 1 + host_len + 1 + app_len + 2,
    };

    let limit = out.len().min(SYSLOG_MAX_PAYLOAD_LEN);
    if header_len > limit {
        return None;
    }

    let mut pos = 0usize;
    out[pos] = b'<';
    pos += 1;
    write_pri_decimal(pri, out, &mut pos);

    match format {
        SyslogFormat::Rfc5424 => {
            out[pos..pos + 5].copy_from_slice(b">1 - ");
            pos += 5;
            write_sanitized_token(hostname, SYSLOG_MAX_HOSTNAME_LEN, out, &mut pos);
            out[pos] = b' ';
            pos += 1;
            write_sanitized_token(app_name, SYSLOG_MAX_APP_NAME_LEN, out, &mut pos);
            out[pos..pos + 7].copy_from_slice(b" - - - ");
            pos += 7;
        }
        SyslogFormat::Rfc3164 => {
            out[pos] = b'>';
            pos += 1;
            write_sanitized_token(hostname, SYSLOG_MAX_HOSTNAME_LEN, out, &mut pos);
            out[pos] = b' ';
            pos += 1;
            write_sanitized_token(app_name, SYSLOG_MAX_APP_NAME_LEN, out, &mut pos);
            out[pos..pos + 2].copy_from_slice(b": ");
            pos += 2;
        }
    }

    debug_assert_eq!(pos, header_len);

    let msg_bytes = msg.as_bytes();
    let msg_len = msg_bytes.len().min(limit - pos);
    for &b in &msg_bytes[..msg_len] {
        out[pos] = sanitize_msg_byte(b);
        pos += 1;
    }

    Some(pos)
}

/// Encodes a complete Ethernet II + IPv4 + UDP syslog frame with explicit format, ports, and IPv4
/// identification into `out`.
///
/// Returns `None` when `src_ip` or `dst_ip` is [`Ipv4Addr::UNSPECIFIED`] (`0.0.0.0`) or when `out`
/// cannot hold the complete Ethernet + IPv4 + UDP frame.
#[allow(clippy::too_many_arguments)]
pub fn build_syslog_frame_with_format(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    ip_id: u16,
    format: SyslogFormat,
    severity: SyslogSeverity,
    facility: SyslogFacility,
    hostname: &str,
    app_name: &str,
    msg: &str,
    out: &mut [u8],
) -> Option<usize> {
    if src_ip.is_unspecified() || dst_ip.is_unspecified() {
        return None;
    }
    let mut payload_buf = [0u8; SYSLOG_MAX_PAYLOAD_LEN];
    let payload_len = encode_syslog_payload(
        format,
        facility,
        severity,
        hostname,
        app_name,
        msg,
        &mut payload_buf,
    )?;

    let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port);
    params.ttl = IPV4_DEFAULT_TTL;
    params.identification = ip_id;
    build_eth_ipv4_udp(&params, &payload_buf[..payload_len], out).ok()
}

/// Encodes a complete Ethernet II + IPv4 + UDP/514 RFC 5424 syslog frame into `out`.
///
/// Uses [`DEFAULT_SYSLOG_SRC_PORT`], [`SYSLOG_UDP_PORT`], [`IPV4_DEFAULT_TTL`], and IPv4
/// identification `0`. Returns `None` when `src_ip` or `dst_ip` is [`Ipv4Addr::UNSPECIFIED`] or
/// when `out` is too small.
#[allow(clippy::too_many_arguments)]
pub fn build_syslog_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    severity: SyslogSeverity,
    facility: SyslogFacility,
    hostname: &str,
    app_name: &str,
    msg: &str,
    out: &mut [u8],
) -> Option<usize> {
    build_syslog_frame_with_format(
        src_mac,
        dst_mac,
        src_ip,
        dst_ip,
        DEFAULT_SYSLOG_SRC_PORT,
        SYSLOG_UDP_PORT,
        0,
        SyslogFormat::Rfc5424,
        severity,
        facility,
        hostname,
        app_name,
        msg,
        out,
    )
}

/// Wrap-safe 32-bit monotonic millisecond token-bucket rate limiter for UDP syslog emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyslogRateLimiter {
    burst: u32,
    refill_interval_ms: u32,
    tokens: u32,
    last_refill_ms: u32,
    initialized: bool,
    dropped: u32,
    emitted: u32,
}

impl SyslogRateLimiter {
    /// Creates a token-bucket rate limiter with `burst` capacity and `refill_interval_ms`
    /// milliseconds per replenished token.
    ///
    /// Clamps `refill_interval_ms == 0` to `1` so division by zero is impossible. Setting
    /// `burst == 0` drops every emit attempt.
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

    /// Creates a rate limiter with [`DEFAULT_SYSLOG_BURST`] (`8`) and
    /// [`DEFAULT_SYSLOG_REFILL_INTERVAL_MS`] (`250` ms).
    pub const fn default_limiter() -> Self {
        Self::new(DEFAULT_SYSLOG_BURST, DEFAULT_SYSLOG_REFILL_INTERVAL_MS)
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

impl Default for SyslogRateLimiter {
    fn default() -> Self {
        Self::default_limiter()
    }
}

/// Saturating frame counters and size telemetry for [`UdpSyslogEmitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SyslogEmitterStats {
    /// Total syslog frames successfully encoded.
    pub emitted: u32,
    /// Total emit attempts suppressed by the attached [`SyslogRateLimiter`].
    pub rate_limited: u32,
    /// Total emit attempts that failed encoding (unspecified IP or small output buffer).
    pub encode_failed: u32,
    /// Wire length in bytes of the most recently encoded frame (`0` before any emit).
    pub last_frame_len: u16,
    /// Maximum wire length in bytes observed across encoded frames (`0` before any emit).
    pub max_frame_len: u16,
}

impl SyslogEmitterStats {
    /// Returns zeroed emitter statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            emitted: 0,
            rate_limited: 0,
            encode_failed: 0,
            last_frame_len: 0,
            max_frame_len: 0,
        }
    }
}

/// Stateful zero-allocation UDP syslog frame emitter with optional token-bucket rate limiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpSyslogEmitter<'a> {
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    facility: SyslogFacility,
    format: SyslogFormat,
    hostname: &'a str,
    app_name: &'a str,
    next_ip_id: u16,
    limiter: Option<SyslogRateLimiter>,
    stats: SyslogEmitterStats,
}

impl<'a> UdpSyslogEmitter<'a> {
    /// Creates a UDP syslog emitter using [`DEFAULT_SYSLOG_SRC_PORT`], [`SYSLOG_UDP_PORT`],
    /// [`SyslogFacility::Local0`], [`SyslogFormat::Rfc5424`], and no rate limiter.
    pub const fn new(
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        hostname: &'a str,
        app_name: &'a str,
    ) -> Self {
        Self {
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            src_port: DEFAULT_SYSLOG_SRC_PORT,
            dst_port: SYSLOG_UDP_PORT,
            facility: SyslogFacility::Local0,
            format: SyslogFormat::Rfc5424,
            hostname,
            app_name,
            next_ip_id: 1,
            limiter: None,
            stats: SyslogEmitterStats::zero(),
        }
    }

    /// Sets the syslog facility code used for emitted frames.
    pub const fn with_facility(mut self, facility: SyslogFacility) -> Self {
        self.facility = facility;
        self
    }

    /// Sets the syslog wire format (`Rfc5424` or `Rfc3164`) used for emitted frames.
    pub const fn with_format(mut self, format: SyslogFormat) -> Self {
        self.format = format;
        self
    }

    /// Sets the UDP source port used for emitted frames.
    pub const fn with_src_port(mut self, src_port: u16) -> Self {
        self.src_port = src_port;
        self
    }

    /// Sets the UDP destination port used for emitted frames.
    pub const fn with_dst_port(mut self, dst_port: u16) -> Self {
        self.dst_port = dst_port;
        self
    }

    /// Attaches a [`SyslogRateLimiter`] to suppress bursty syslog traffic.
    pub const fn with_rate_limiter(mut self, limiter: SyslogRateLimiter) -> Self {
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

    /// Returns the configured source IPv4 address.
    pub const fn src_ip(&self) -> Ipv4Addr {
        self.src_ip
    }

    /// Returns the configured destination IPv4 address.
    pub const fn dst_ip(&self) -> Ipv4Addr {
        self.dst_ip
    }

    /// Returns the configured destination MAC address.
    pub const fn dst_mac(&self) -> MacAddr {
        self.dst_mac
    }

    /// Returns the configured UDP source port.
    pub const fn src_port(&self) -> u16 {
        self.src_port
    }

    /// Returns the configured UDP destination port.
    pub const fn dst_port(&self) -> u16 {
        self.dst_port
    }

    /// Returns the configured syslog facility.
    pub const fn facility(&self) -> SyslogFacility {
        self.facility
    }

    /// Returns the configured syslog wire format.
    pub const fn format(&self) -> SyslogFormat {
        self.format
    }

    /// Returns a copy of cumulative emitter statistics.
    pub const fn stats(&self) -> SyslogEmitterStats {
        self.stats
    }

    /// Returns a shared reference to the attached rate limiter, if any.
    pub const fn rate_limiter(&self) -> Option<&SyslogRateLimiter> {
        match &self.limiter {
            Some(limiter) => Some(limiter),
            None => None,
        }
    }

    /// Resets cumulative emitter statistics to zero without modifying configuration or rate
    /// limiter state.
    pub fn reset_stats(&mut self) {
        self.stats = SyslogEmitterStats::zero();
    }

    /// Encodes one syslog Ethernet II + IPv4 + UDP frame into `out` when permitted by the optional
    /// rate limiter at monotonic timestamp `now_ms`.
    ///
    /// Checks the optional [`SyslogRateLimiter`] first; if rate-limited, increments
    /// [`SyslogEmitterStats::rate_limited`] and returns `None`. Otherwise encodes the frame with an
    /// incrementing IPv4 identification, updating [`SyslogEmitterStats::emitted`],
    /// [`SyslogEmitterStats::last_frame_len`], and [`SyslogEmitterStats::max_frame_len`] on
    /// success, or incrementing [`SyslogEmitterStats::encode_failed`] on failure.
    pub fn emit(
        &mut self,
        severity: SyslogSeverity,
        msg: &str,
        now_ms: u32,
        out: &mut [u8],
    ) -> Option<usize> {
        let allowed = match &mut self.limiter {
            Some(limiter) => limiter.try_acquire(now_ms),
            None => true,
        };
        if !allowed {
            self.stats.rate_limited = self.stats.rate_limited.saturating_add(1);
            return None;
        }

        let frame_len = build_syslog_frame_with_format(
            self.src_mac,
            self.dst_mac,
            self.src_ip,
            self.dst_ip,
            self.src_port,
            self.dst_port,
            self.next_ip_id,
            self.format,
            severity,
            self.facility,
            self.hostname,
            self.app_name,
            msg,
            out,
        );

        if let Some(n) = frame_len {
            let _ = self.alloc_ip_id();
            let len_u16 = u16::try_from(n).unwrap_or(u16::MAX);
            self.stats.emitted = self.stats.emitted.saturating_add(1);
            self.stats.last_frame_len = len_u16;
            if len_u16 > self.stats.max_frame_len {
                self.stats.max_frame_len = len_u16;
            }
            Some(n)
        } else {
            self.stats.encode_failed = self.stats.encode_failed.saturating_add(1);
            None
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

    const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    const DST_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const ALT_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    const SRC_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
    const DST_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 2);
    const ALT_SRC_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 8, 1);
    const ALT_DST_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 8, 2);

    #[test]
    fn constants_const_constructors_and_pri_values() {
        let udp_port = SYSLOG_UDP_PORT;
        let src_port = DEFAULT_SYSLOG_SRC_PORT;
        let max_payload = SYSLOG_MAX_PAYLOAD_LEN;
        let max_frame = SYSLOG_MAX_FRAME_LEN;
        let max_host = SYSLOG_MAX_HOSTNAME_LEN;
        let max_app = SYSLOG_MAX_APP_NAME_LEN;
        let default_burst = DEFAULT_SYSLOG_BURST;
        let default_refill = DEFAULT_SYSLOG_REFILL_INTERVAL_MS;

        assert_eq!(udp_port, 514);
        assert_eq!(src_port, 51_514);
        assert_eq!(max_payload, 512);
        assert_eq!(max_frame, 554);
        assert_eq!(max_frame, ETH_IPV4_UDP_HEADER_LEN + SYSLOG_MAX_PAYLOAD_LEN);
        assert_eq!(max_host, 64);
        assert_eq!(max_app, 32);
        assert_eq!(default_burst, 8);
        assert_eq!(default_refill, 250);

        const PRI_KERN_EMERG: u8 = SyslogFacility::Kernel.pri(SyslogSeverity::Emergency);
        const PRI_USER_WARN: u8 = SyslogFacility::User.pri(SyslogSeverity::Warning);
        const PRI_DAEMON_INFO: u8 = SyslogFacility::Daemon.pri(SyslogSeverity::Informational);
        const PRI_SYSLOG_NOTICE: u8 = SyslogFacility::Syslog.pri(SyslogSeverity::Notice);
        const PRI_LOCAL0_ERR: u8 = SyslogFacility::Local0.pri(SyslogSeverity::Error);
        const PRI_LOCAL7_DEBUG: u8 = SyslogFacility::Local7.pri(SyslogSeverity::Debug);

        let kern_emerg = PRI_KERN_EMERG;
        let user_warn = PRI_USER_WARN;
        let daemon_info = PRI_DAEMON_INFO;
        let syslog_notice = PRI_SYSLOG_NOTICE;
        let local0_err = PRI_LOCAL0_ERR;
        let local7_debug = PRI_LOCAL7_DEBUG;

        assert_eq!(kern_emerg, 0);
        assert_eq!(user_warn, 12);
        assert_eq!(daemon_info, 30);
        assert_eq!(syslog_notice, 45);
        assert_eq!(local0_err, 131);
        assert_eq!(local7_debug, 191);

        assert_eq!(SyslogSeverity::Emergency.as_u8(), 0);
        assert_eq!(SyslogSeverity::Alert.as_u8(), 1);
        assert_eq!(SyslogSeverity::Critical.as_u8(), 2);
        assert_eq!(SyslogSeverity::Error.as_u8(), 3);
        assert_eq!(SyslogSeverity::Warning.as_u8(), 4);
        assert_eq!(SyslogSeverity::Notice.as_u8(), 5);
        assert_eq!(SyslogSeverity::Informational.as_u8(), 6);
        assert_eq!(SyslogSeverity::Debug.as_u8(), 7);

        assert_eq!(SyslogFacility::Kernel.as_u8(), 0);
        assert_eq!(SyslogFacility::User.as_u8(), 1);
        assert_eq!(SyslogFacility::Daemon.as_u8(), 3);
        assert_eq!(SyslogFacility::Syslog.as_u8(), 5);
        assert_eq!(SyslogFacility::Local0.as_u8(), 16);
        assert_eq!(SyslogFacility::Local1.as_u8(), 17);
        assert_eq!(SyslogFacility::Local2.as_u8(), 18);
        assert_eq!(SyslogFacility::Local3.as_u8(), 19);
        assert_eq!(SyslogFacility::Local4.as_u8(), 20);
        assert_eq!(SyslogFacility::Local5.as_u8(), 21);
        assert_eq!(SyslogFacility::Local6.as_u8(), 22);
        assert_eq!(SyslogFacility::Local7.as_u8(), 23);

        assert_eq!(SyslogFormat::default(), SyslogFormat::Rfc5424);

        const CONST_LIMITER: SyslogRateLimiter = SyslogRateLimiter::default_limiter();
        const CONST_CLAMPED_LIMITER: SyslogRateLimiter = SyslogRateLimiter::new(4, 0);
        const CONST_STATS: SyslogEmitterStats = SyslogEmitterStats::zero();
        const CONST_EMITTER: UdpSyslogEmitter<'static> =
            UdpSyslogEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, "node-01", "lemnosd")
                .with_facility(SyslogFacility::Daemon)
                .with_format(SyslogFormat::Rfc3164)
                .with_src_port(52_000)
                .with_dst_port(1514)
                .with_rate_limiter(CONST_LIMITER);

        let limiter = CONST_LIMITER;
        let clamped_limiter = CONST_CLAMPED_LIMITER;
        let emitter = CONST_EMITTER;

        assert_eq!(limiter.burst(), DEFAULT_SYSLOG_BURST);
        assert_eq!(
            limiter.refill_interval_ms(),
            DEFAULT_SYSLOG_REFILL_INTERVAL_MS
        );
        assert_eq!(limiter.available_tokens(), DEFAULT_SYSLOG_BURST);
        assert_eq!(limiter.emitted_count(), 0);
        assert_eq!(limiter.dropped_count(), 0);
        assert_eq!(SyslogRateLimiter::default(), limiter);

        assert_eq!(clamped_limiter.burst(), 4);
        assert_eq!(clamped_limiter.refill_interval_ms(), 1);

        assert_eq!(SyslogEmitterStats::default(), CONST_STATS);
        assert_eq!(emitter.src_ip(), SRC_IP);
        assert_eq!(emitter.dst_ip(), DST_IP);
        assert_eq!(emitter.dst_mac(), DST_MAC);
        assert_eq!(emitter.src_port(), 52_000);
        assert_eq!(emitter.dst_port(), 1514);
        assert_eq!(emitter.facility(), SyslogFacility::Daemon);
        assert_eq!(emitter.format(), SyslogFormat::Rfc3164);
        assert_eq!(emitter.stats(), CONST_STATS);
        assert_eq!(emitter.rate_limiter(), Some(&limiter));
    }

    #[test]
    fn rfc5424_and_rfc3164_frame_roundtrip_decode() {
        let mut frame = [0u8; SYSLOG_MAX_FRAME_LEN];

        // RFC 5424 via build_syslog_frame.
        let len_5424 = build_syslog_frame(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            SyslogSeverity::Error,
            SyslogFacility::Local0,
            "node-0abcde",
            "lemnosd",
            "link carrier restored",
            &mut frame,
        )
        .unwrap();

        assert!(verify_internet_checksum(
            &frame[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN]
        ));
        let parsed = parse_eth_ipv4_udp(&frame[..len_5424]).unwrap();
        assert_eq!(parsed.eth.src_mac, SRC_MAC);
        assert_eq!(parsed.eth.dst_mac, DST_MAC);
        assert_eq!(parsed.eth.ethertype, ETHERTYPE_IPV4);
        assert_eq!(parsed.ipv4.src_ip, SRC_IP);
        assert_eq!(parsed.ipv4.dst_ip, DST_IP);
        assert_eq!(parsed.ipv4.protocol, IP_PROTO_UDP);
        assert_eq!(parsed.ipv4.ttl, IPV4_DEFAULT_TTL);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_SYSLOG_SRC_PORT);
        assert_eq!(parsed.udp.dst_port, SYSLOG_UDP_PORT);
        assert_ne!(parsed.udp.checksum, 0);
        assert_eq!(
            core::str::from_utf8(parsed.payload).unwrap(),
            "<131>1 - node-0abcde lemnosd - - - link carrier restored"
        );

        // RFC 3164 via build_syslog_frame_with_format with custom src_port and ip_id.
        let len_3164 = build_syslog_frame_with_format(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            54_321,
            SYSLOG_UDP_PORT,
            0x4242,
            SyslogFormat::Rfc3164,
            SyslogSeverity::Warning,
            SyslogFacility::Daemon,
            "node-0abcde",
            "netd",
            "arp table full",
            &mut frame,
        )
        .unwrap();

        let parsed_3164 = parse_eth_ipv4_udp(&frame[..len_3164]).unwrap();
        assert_eq!(parsed_3164.ipv4.identification, 0x4242);
        assert_eq!(parsed_3164.udp.src_port, 54_321);
        assert_eq!(parsed_3164.udp.dst_port, SYSLOG_UDP_PORT);
        assert_ne!(parsed_3164.udp.checksum, 0);
        assert_eq!(
            core::str::from_utf8(parsed_3164.payload).unwrap(),
            "<28>node-0abcde netd: arp table full"
        );
    }

    #[test]
    fn sanitization_empty_fallbacks_and_field_clamping() {
        let mut buf = [0u8; SYSLOG_MAX_PAYLOAD_LEN];

        // Control chars, spaces, NUL, DEL, and non-ASCII bytes in hostname, app_name, and msg.
        let len = encode_syslog_payload(
            SyslogFormat::Rfc5424,
            SyslogFacility::Local1,
            SyslogSeverity::Notice,
            "my host\r\n\0\x7F\u{00E9}",
            "app name\t\n!",
            "line1\r\nline2\t\0\x07\x7F\u{00E9}ok",
            &mut buf,
        )
        .unwrap();
        let text = core::str::from_utf8(&buf[..len]).unwrap();
        assert_eq!(
            text,
            "<141>1 - my_host______ app_name__! - - - line1  line2 ?????ok"
        );
        assert!(
            buf[..len]
                .iter()
                .all(|&b| b.is_ascii_graphic() || b == b' ')
        );
        assert!(!buf[..len].contains(&b'\r'));
        assert!(!buf[..len].contains(&b'\n'));
        assert!(!buf[..len].contains(&b'\0'));

        // Empty hostname and app_name fall back to "-".
        let len_empty = encode_syslog_payload(
            SyslogFormat::Rfc5424,
            SyslogFacility::Kernel,
            SyslogSeverity::Emergency,
            "",
            "",
            "boot",
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            core::str::from_utf8(&buf[..len_empty]).unwrap(),
            "<0>1 - - - - - - boot"
        );

        let len_empty_3164 = encode_syslog_payload(
            SyslogFormat::Rfc3164,
            SyslogFacility::Kernel,
            SyslogSeverity::Emergency,
            "",
            "",
            "boot",
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            core::str::from_utf8(&buf[..len_empty_3164]).unwrap(),
            "<0>- -: boot"
        );

        // Overlong hostname (>64) and app_name (>32) are clamped to their limits.
        let long_host = "hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhEXTRA";
        let long_app = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaEXTRA";
        let len_clamped = encode_syslog_payload(
            SyslogFormat::Rfc3164,
            SyslogFacility::User,
            SyslogSeverity::Informational,
            long_host,
            long_app,
            "ok",
            &mut buf,
        )
        .unwrap();
        let clamped = core::str::from_utf8(&buf[..len_clamped]).unwrap();
        // `<14>` (4) + 64 'h' + ' ' (1) + 32 'a' + ": " (2) + "ok" (2) = 105
        assert_eq!(len_clamped, 4 + 64 + 1 + 32 + 2 + 2);
        assert!(clamped.starts_with("<14>"));
        assert!(!clamped.contains("EXTRA"));
        assert!(clamped.ends_with(": ok"));
    }

    #[test]
    fn overlong_message_truncation_and_error_rejections() {
        let msg_bytes = [b'x'; 700];
        let long_msg = core::str::from_utf8(&msg_bytes).unwrap();

        // Payload is capped cleanly at SYSLOG_MAX_PAYLOAD_LEN even when caller provides a larger buffer.
        let mut big_payload = [0u8; 1024];
        let n = encode_syslog_payload(
            SyslogFormat::Rfc5424,
            SyslogFacility::Local0,
            SyslogSeverity::Informational,
            "h",
            "a",
            long_msg,
            &mut big_payload,
        )
        .unwrap();
        assert_eq!(n, SYSLOG_MAX_PAYLOAD_LEN);
        let text = core::str::from_utf8(&big_payload[..n]).unwrap();
        assert!(text.starts_with("<134>1 - h a - - - "));
        assert!(text[19..].bytes().all(|b| b == b'x'));

        // Truncates cleanly to caller buffer length when smaller than SYSLOG_MAX_PAYLOAD_LEN.
        let mut tight = [0u8; 22];
        let n_tight = encode_syslog_payload(
            SyslogFormat::Rfc5424,
            SyslogFacility::Local0,
            SyslogSeverity::Informational,
            "h",
            "a",
            "abcdef",
            &mut tight,
        )
        .unwrap();
        assert_eq!(n_tight, 22);
        assert_eq!(
            core::str::from_utf8(&tight[..n_tight]).unwrap(),
            "<134>1 - h a - - - abc"
        );

        // Exact header fit writes the header with an empty message.
        let mut exact_hdr = [0u8; 19];
        let n_hdr = encode_syslog_payload(
            SyslogFormat::Rfc5424,
            SyslogFacility::Local0,
            SyslogSeverity::Informational,
            "h",
            "a",
            "abcdef",
            &mut exact_hdr,
        )
        .unwrap();
        assert_eq!(n_hdr, 19);
        assert_eq!(
            core::str::from_utf8(&exact_hdr[..n_hdr]).unwrap(),
            "<134>1 - h a - - - "
        );

        // Buffer too small for the header returns None without touching out.
        let mut too_small = [0xAAu8; 18];
        assert_eq!(
            encode_syslog_payload(
                SyslogFormat::Rfc5424,
                SyslogFacility::Local0,
                SyslogSeverity::Informational,
                "h",
                "a",
                "abcdef",
                &mut too_small,
            ),
            None
        );
        assert_eq!(too_small, [0xAAu8; 18]);

        // Frame builder caps overlong messages to SYSLOG_MAX_FRAME_LEN and validates on parse.
        let mut frame = [0u8; SYSLOG_MAX_FRAME_LEN];
        let flen = build_syslog_frame(
            SRC_MAC,
            DST_MAC,
            SRC_IP,
            DST_IP,
            SyslogSeverity::Informational,
            SyslogFacility::Local0,
            "h",
            "a",
            long_msg,
            &mut frame,
        )
        .unwrap();
        assert_eq!(flen, SYSLOG_MAX_FRAME_LEN);
        let parsed = parse_eth_ipv4_udp(&frame[..flen]).unwrap();
        assert_eq!(parsed.payload.len(), SYSLOG_MAX_PAYLOAD_LEN);

        // Too-small frame buffer returns None.
        let mut tiny_frame = [0u8; ETH_IPV4_UDP_HEADER_LEN + 10];
        assert_eq!(
            build_syslog_frame(
                SRC_MAC,
                DST_MAC,
                SRC_IP,
                DST_IP,
                SyslogSeverity::Informational,
                SyslogFacility::Local0,
                "h",
                "a",
                "short",
                &mut tiny_frame,
            ),
            None
        );

        // Unspecified source or destination IP returns None.
        assert_eq!(
            build_syslog_frame(
                SRC_MAC,
                DST_MAC,
                Ipv4Addr::UNSPECIFIED,
                DST_IP,
                SyslogSeverity::Error,
                SyslogFacility::Local0,
                "h",
                "a",
                "msg",
                &mut frame,
            ),
            None
        );
        assert_eq!(
            build_syslog_frame(
                SRC_MAC,
                DST_MAC,
                SRC_IP,
                Ipv4Addr::UNSPECIFIED,
                SyslogSeverity::Error,
                SyslogFacility::Local0,
                "h",
                "a",
                "msg",
                &mut frame,
            ),
            None
        );
    }

    #[test]
    fn rate_limiter_burst_refill_fractional_remainder_wraparound_and_zero_burst() {
        let mut lim = SyslogRateLimiter::new(3, 250);
        assert_eq!(lim.available_tokens(), 3);

        // Exhaust burst at t = 1000 ms.
        assert!(lim.try_acquire(1_000));
        assert!(lim.try_acquire(1_000));
        assert!(lim.try_acquire(1_000));
        assert_eq!(lim.available_tokens(), 0);
        assert_eq!(lim.emitted_count(), 3);
        assert_eq!(lim.dropped_count(), 0);

        // Drops while empty and before refill_interval_ms elapses.
        assert!(!lim.try_acquire(1_000));
        assert!(!lim.try_acquire(1_249));
        assert_eq!(lim.dropped_count(), 2);

        // Partial refill at t = 1350 (elapsed 350 ms -> 1 token, 100 ms remainder preserved).
        assert!(lim.try_acquire(1_350));
        assert_eq!(lim.available_tokens(), 0);
        assert_eq!(lim.emitted_count(), 4);
        assert!(!lim.try_acquire(1_350));
        assert_eq!(lim.dropped_count(), 3);

        // Only 150 ms later (t = 1500), preserved 100 ms remainder yields another token.
        assert!(lim.try_acquire(1_500));
        assert_eq!(lim.emitted_count(), 5);

        // Large idle gap refills up to burst cap (3), not beyond.
        assert!(lim.try_acquire(10_000));
        assert_eq!(lim.available_tokens(), 2);
        assert!(lim.try_acquire(10_000));
        assert!(lim.try_acquire(10_000));
        assert_eq!(lim.available_tokens(), 0);
        assert!(!lim.try_acquire(10_000));

        // Wrap-safe u32::MAX -> 0 transition.
        let mut wrap_lim = SyslogRateLimiter::new(1, 250);
        assert!(wrap_lim.try_acquire(u32::MAX - 99));
        assert!(!wrap_lim.try_acquire(149));
        assert!(wrap_lim.try_acquire(150));
        assert_eq!(wrap_lim.emitted_count(), 2);
        assert_eq!(wrap_lim.dropped_count(), 1);

        // Reset restores uninitialized full bucket and zeroes counters.
        wrap_lim.reset();
        assert_eq!(wrap_lim.available_tokens(), 1);
        assert_eq!(wrap_lim.emitted_count(), 0);
        assert_eq!(wrap_lim.dropped_count(), 0);
        assert!(wrap_lim.try_acquire(42));
        assert_eq!(wrap_lim.emitted_count(), 1);

        // burst == 0 always drops.
        let mut zero_lim = SyslogRateLimiter::new(0, 100);
        assert_eq!(zero_lim.available_tokens(), 0);
        assert!(!zero_lim.try_acquire(0));
        assert!(!zero_lim.try_acquire(10_000));
        assert_eq!(zero_lim.emitted_count(), 0);
        assert_eq!(zero_lim.dropped_count(), 2);
    }

    #[test]
    fn udp_syslog_emitter_with_and_without_rate_limiter_and_stats() {
        let mut frame = [0u8; SYSLOG_MAX_FRAME_LEN];
        let mut emitter = UdpSyslogEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, "node-a", "svc");
        assert_eq!(emitter.rate_limiter(), None);

        // Without rate limiter: emits sequentially with incrementing IPv4 identification.
        let n1 = emitter
            .emit(SyslogSeverity::Informational, "ok", 10, &mut frame)
            .unwrap();
        let p1 = parse_eth_ipv4_udp(&frame[..n1]).unwrap();
        assert_eq!(p1.ipv4.identification, 1);
        assert_eq!(p1.udp.dst_port, SYSLOG_UDP_PORT);

        let n2 = emitter
            .emit(
                SyslogSeverity::Warning,
                "longer diagnostic message",
                10,
                &mut frame,
            )
            .unwrap();
        let p2 = parse_eth_ipv4_udp(&frame[..n2]).unwrap();
        assert_eq!(p2.ipv4.identification, 2);

        let n3 = emitter
            .emit(SyslogSeverity::Debug, "hi", 10, &mut frame)
            .unwrap();
        let p3 = parse_eth_ipv4_udp(&frame[..n3]).unwrap();
        assert_eq!(p3.ipv4.identification, 3);
        assert!(n2 > n3);

        assert_eq!(
            emitter.stats(),
            SyslogEmitterStats {
                emitted: 3,
                rate_limited: 0,
                encode_failed: 0,
                last_frame_len: n3 as u16,
                max_frame_len: n2 as u16,
            }
        );

        // Encode failure on undersized buffer increments encode_failed without advancing IP ID.
        let mut tiny = [0u8; 32];
        assert_eq!(
            emitter.emit(SyslogSeverity::Error, "fail", 10, &mut tiny),
            None
        );
        assert_eq!(emitter.stats().encode_failed, 1);

        // Runtime address updates take effect immediately and preserve IP ID continuity.
        emitter.set_src_ip(ALT_SRC_IP);
        emitter.set_dst(ALT_MAC, ALT_DST_IP);
        let n4 = emitter
            .emit(SyslogSeverity::Notice, "readdressed", 20, &mut frame)
            .unwrap();
        let p4 = parse_eth_ipv4_udp(&frame[..n4]).unwrap();
        assert_eq!(p4.ipv4.identification, 4);
        assert_eq!(p4.ipv4.src_ip, ALT_SRC_IP);
        assert_eq!(p4.ipv4.dst_ip, ALT_DST_IP);
        assert_eq!(p4.eth.dst_mac, ALT_MAC);

        emitter.reset_stats();
        assert_eq!(emitter.stats(), SyslogEmitterStats::zero());

        // With rate limiter and RFC 3164 format.
        let mut limited = UdpSyslogEmitter::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, "node-b", "app")
            .with_facility(SyslogFacility::Local3)
            .with_format(SyslogFormat::Rfc3164)
            .with_rate_limiter(SyslogRateLimiter::new(2, 250));

        assert!(
            limited
                .emit(SyslogSeverity::Informational, "first", 100, &mut frame)
                .is_some()
        );
        assert!(
            limited
                .emit(SyslogSeverity::Informational, "second", 100, &mut frame)
                .is_some()
        );
        assert_eq!(
            limited.emit(SyslogSeverity::Informational, "dropped", 100, &mut frame),
            None
        );
        assert_eq!(limited.stats().emitted, 2);
        assert_eq!(limited.stats().rate_limited, 1);
        assert_eq!(limited.rate_limiter().unwrap().dropped_count(), 1);

        let n_refill = limited
            .emit(SyslogSeverity::Warning, "refilled", 350, &mut frame)
            .unwrap();
        let p_refill = parse_eth_ipv4_udp(&frame[..n_refill]).unwrap();
        assert_eq!(p_refill.ipv4.identification, 3);
        assert_eq!(
            core::str::from_utf8(p_refill.payload).unwrap(),
            "<156>node-b app: refilled"
        );
        assert_eq!(
            limited.emit(SyslogSeverity::Warning, "dropped-again", 350, &mut frame),
            None
        );
        assert_eq!(limited.stats().emitted, 3);
        assert_eq!(limited.stats().rate_limited, 2);
        assert_eq!(limited.stats().encode_failed, 0);
    }
}
