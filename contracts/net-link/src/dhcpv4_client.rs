//! Zero-allocation `#![no_std]` RFC 2131 DHCPv4 client state machine.
//!
//! [`Dhcpv4ClientStateMachine`] drives `DHCPDISCOVER`, `DHCPOFFER`, `DHCPREQUEST`, `DHCPACK`,
//! `DHCPNAK`, T1 renewal, T2 rebinding, and lease expiry into caller-provided Ethernet II frame
//! buffers without heap allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp};
use crate::responder::StaticLinkResponder;
use crate::{
    DHCPV4_CLIENT_PORT, DHCPV4_HEADER_LEN, DHCPV4_MAGIC_COOKIE, DHCPV4_MIN_REPLY_LEN,
    DHCPV4_SERVER_PORT, Dhcpv4MessageType, Ipv4Addr, Ipv4Config, MacAddr,
};
use lemnos_core::{Result, Status};

/// Initial retry interval in milliseconds for DHCPv4 client retransmissions (`2_000` ms).
pub const DHCPV4_CLIENT_RETRY_BASE_MS: u64 = 2_000;

/// Maximum exponential-backoff retry interval in milliseconds (`16_000` ms).
pub const DHCPV4_CLIENT_RETRY_MAX_MS: u64 = 16_000;

/// Maximum `DHCPDISCOVER` attempts before transitioning to [`Dhcpv4ClientState::ExpiredFallback`].
pub const DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS: u8 = 4;

/// Maximum `DHCPREQUEST` attempts in [`Dhcpv4ClientState::Requesting`] before restarting discovery.
pub const DHCPV4_CLIENT_MAX_REQUEST_ATTEMPTS: u8 = 3;

/// Limited IPv4 broadcast address (`255.255.255.255`).
const IPV4_BROADCAST: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 255);

/// Fixed Ethernet II + IPv4 + UDP + minimum DHCPv4 frame length (`342` bytes).
const DHCPV4_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN;

/// BOOTP broadcast flag (`0x8000`) requesting broadcast server replies on L2.
const BOOTP_FLAG_BROADCAST: u16 = 0x8000;

/// Divides `n` by non-zero `d` using only 32-bit division and constant shifts so 32-bit targets
/// emit no 64-bit division helpers (`__udivdi3`, `__umoddi3`).
#[inline(always)]
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    let hi = (n >> 32) as u32;
    let lo = n as u32;

    let w3 = hi >> 16;
    let w2 = hi & 0xFFFF;
    let w1 = lo >> 16;
    let w0 = lo & 0xFFFF;

    let q3 = w3 / d32;
    let r3 = w3 % d32;

    let n2 = (r3 << 16) | w2;
    let q2 = n2 / d32;
    let r2 = n2 % d32;

    let n1 = (r2 << 16) | w1;
    let q1 = n1 / d32;
    let r1 = n1 % d32;

    let n0 = (r1 << 16) | w0;
    let q0 = n0 / d32;

    let q_hi = (q3 << 16) | q2;
    let q_lo = (q1 << 16) | q0;
    ((q_hi as u64) << 32) | (q_lo as u64)
}

/// Active IPv4 lease committed by a DHCPv4 server (`DHCPACK`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dhcpv4Lease {
    /// Assigned client IPv4 address (`yiaddr`).
    pub assigned_ip: Ipv4Addr,
    /// DHCPv4 server identifier IPv4 address (option 54).
    pub server_ip: Ipv4Addr,
    /// Assigned IPv4 subnet mask (option 1).
    pub subnet_mask: Ipv4Addr,
    /// Optional default router IPv4 address (option 3).
    pub router: Option<Ipv4Addr>,
    /// Optional DNS resolver IPv4 address (option 6).
    pub dns: Option<Ipv4Addr>,
    /// Lease duration in seconds (option 51).
    pub lease_secs: u32,
    /// Monotonic timestamp in milliseconds when the lease was committed.
    pub obtained_ms: u64,
    /// Monotonic timestamp in milliseconds for RFC 2131 T1 renewal (50% of lease).
    pub t1_renew_ms: u64,
    /// Monotonic timestamp in milliseconds for RFC 2131 T2 rebinding (87.5% of lease).
    pub t2_rebind_ms: u64,
    /// Monotonic timestamp in milliseconds when the lease expires (100% of lease).
    pub expires_ms: u64,
}

impl Dhcpv4Lease {
    /// Returns the CIDR prefix length as the count of contiguous leading one bits in
    /// [`Self::subnet_mask`].
    pub const fn prefix_len(self) -> u8 {
        self.subnet_mask.to_u32().leading_ones() as u8
    }

    /// Converts this committed lease into a static [`Ipv4Config`].
    pub const fn ipv4_config(self) -> Ipv4Config {
        Ipv4Config::Static {
            addr: self.assigned_ip,
            prefix_len: self.prefix_len(),
            gateway: self.router,
            dns: self.dns,
        }
    }

    /// Returns whole seconds remaining until [`Self::expires_ms`] at `now_ms`, clamped to
    /// [`Self::lease_secs`].
    pub const fn remaining_secs(self, now_ms: u64) -> u32 {
        let rem_ms = self.expires_ms.saturating_sub(now_ms);
        let secs = div_u64_by_u16(rem_ms, 1_000);
        let max_secs = self.lease_secs as u64;
        if secs > max_secs {
            self.lease_secs
        } else {
            secs as u32
        }
    }
}

/// Saturating lifecycle counters recorded by [`Dhcpv4ClientStateMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Dhcpv4ClientStats {
    /// Total leases committed from `DHCPACK` replies (initial acquire, renewal, or rebind).
    pub leases_obtained: u32,
    /// Total renewal `DHCPREQUEST` frames transmitted in [`Dhcpv4ClientState::Renewing`].
    pub renew_attempts: u32,
    /// Total rebind `DHCPREQUEST` frames transmitted in [`Dhcpv4ClientState::Rebinding`].
    pub rebind_attempts: u32,
    /// Total transitions into [`Dhcpv4ClientState::ExpiredFallback`].
    pub fallback_count: u32,
}

impl Dhcpv4ClientStats {
    /// Returns zeroed DHCPv4 client counters usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            leases_obtained: 0,
            renew_attempts: 0,
            rebind_attempts: 0,
            fallback_count: 0,
        }
    }
}

/// Phase of the RFC 2131 DHCPv4 client state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dhcpv4ClientState {
    /// Initial state before the first `DHCPDISCOVER` is transmitted.
    Init,
    /// Waiting for a `DHCPOFFER` after sending `attempts` `DHCPDISCOVER` frames.
    Selecting {
        /// Number of `DHCPDISCOVER` packets transmitted in this cycle.
        attempts: u8,
    },
    /// Waiting for a `DHCPACK` after selecting an offer and transmitting `DHCPREQUEST` frames.
    Requesting {
        /// IPv4 address offered by the server (`yiaddr`).
        offered_ip: Ipv4Addr,
        /// DHCPv4 server identifier IPv4 address (option 54).
        server_ip: Ipv4Addr,
        /// Number of `DHCPREQUEST` packets transmitted for this offer.
        attempts: u8,
    },
    /// Lease is committed and active until T1 renewal.
    Bound(Dhcpv4Lease),
    /// Lease is active past T1; sending renewal `DHCPREQUEST` frames to the leasing server.
    Renewing {
        /// Active lease being renewed.
        lease: Dhcpv4Lease,
        /// Number of renewal `DHCPREQUEST` packets transmitted.
        attempts: u8,
    },
    /// Lease is active past T2; broadcasting rebind `DHCPREQUEST` frames to any server.
    Rebinding {
        /// Active lease being rebound.
        lease: Dhcpv4Lease,
        /// Number of rebind `DHCPREQUEST` packets transmitted.
        attempts: u8,
    },
    /// Discovery timed out or the active lease expired; caller may activate link-local fallback.
    ExpiredFallback,
}

const fn initial_xid_from_mac(mac: MacAddr) -> u32 {
    let octets = mac.octets();
    let mut h: u32 = 0x811C_9DC5;
    let mut i = 0;
    while i < 6 {
        h ^= octets[i] as u32;
        h = h.wrapping_mul(0x0100_0193);
        i += 1;
    }
    if h == 0 { 1 } else { h }
}

const fn next_xid(xid: u32) -> u32 {
    let bumped = xid.wrapping_add(1);
    if bumped == 0 { 1 } else { bumped }
}

const fn retry_delay_ms(attempts: u8) -> u64 {
    let shift = attempts.saturating_sub(1);
    let clamped_shift = if shift > 3 { 3 } else { shift };
    let delay = DHCPV4_CLIENT_RETRY_BASE_MS << clamped_shift;
    if delay > DHCPV4_CLIENT_RETRY_MAX_MS {
        DHCPV4_CLIENT_RETRY_MAX_MS
    } else {
        delay
    }
}

const fn is_valid_subnet_mask(mask: Ipv4Addr) -> bool {
    let raw = mask.to_u32();
    if raw == 0 {
        return false;
    }
    let inv = !raw;
    (inv & inv.wrapping_add(1)) == 0
}

/// Timed RFC 2131 DHCPv4 client state machine.
///
/// Generates complete 342-byte Ethernet II + IPv4 + UDP + DHCPv4 frames into caller buffers and
/// parses untrusted `DHCPOFFER`, `DHCPACK`, and `DHCPNAK` UDP payloads without allocating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dhcpv4ClientStateMachine {
    mac: MacAddr,
    xid: u32,
    state: Dhcpv4ClientState,
    next_action_ms: u64,
    ip_id: u16,
    stats: Dhcpv4ClientStats,
}

impl Dhcpv4ClientStateMachine {
    /// Creates a new DHCPv4 client state machine in [`Dhcpv4ClientState::Init`] scheduled to start
    /// discovery at `start_ms`.
    pub const fn new(mac: MacAddr, start_ms: u64) -> Self {
        Self {
            mac,
            xid: initial_xid_from_mac(mac),
            state: Dhcpv4ClientState::Init,
            next_action_ms: start_ms,
            ip_id: 1,
            stats: Dhcpv4ClientStats::zero(),
        }
    }

    /// Returns a snapshot of cumulative DHCPv4 client lifecycle counters.
    pub const fn stats(&self) -> Dhcpv4ClientStats {
        self.stats
    }

    /// Resets all DHCPv4 client lifecycle counters to zero.
    pub fn reset_stats(&mut self) {
        self.stats = Dhcpv4ClientStats::zero();
    }

    /// Returns the local hardware MAC address.
    pub const fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Returns the current RFC 2131 client state.
    pub const fn state(&self) -> Dhcpv4ClientState {
        self.state
    }

    /// Returns the current non-zero DHCPv4 transaction identifier (`xid`).
    pub const fn xid(&self) -> u32 {
        self.xid
    }

    /// Returns the monotonic timestamp in milliseconds of the next scheduled transmit or timer
    /// transition (`u64::MAX` once in [`Dhcpv4ClientState::ExpiredFallback`]).
    pub const fn next_action_ms(&self) -> u64 {
        self.next_action_ms
    }

    /// Returns `Some(lease)` while a lease is active ([`Dhcpv4ClientState::Bound`],
    /// [`Dhcpv4ClientState::Renewing`], or [`Dhcpv4ClientState::Rebinding`]), and `None`
    /// otherwise.
    pub const fn active_lease(&self) -> Option<Dhcpv4Lease> {
        match self.state {
            Dhcpv4ClientState::Bound(lease)
            | Dhcpv4ClientState::Renewing { lease, .. }
            | Dhcpv4ClientState::Rebinding { lease, .. } => Some(lease),
            Dhcpv4ClientState::Init
            | Dhcpv4ClientState::Selecting { .. }
            | Dhcpv4ClientState::Requesting { .. }
            | Dhcpv4ClientState::ExpiredFallback => None,
        }
    }

    /// Returns `true` when the client is in [`Dhcpv4ClientState::ExpiredFallback`].
    pub const fn is_fallback(&self) -> bool {
        matches!(self.state, Dhcpv4ClientState::ExpiredFallback)
    }

    /// Bumps the transaction identifier and resets the state machine to [`Dhcpv4ClientState::Init`]
    /// scheduled at `now_ms`.
    pub fn restart(&mut self, now_ms: u64) {
        self.xid = next_xid(self.xid);
        self.state = Dhcpv4ClientState::Init;
        self.next_action_ms = now_ms;
    }

    /// Advances timers and encodes any due 342-byte Ethernet II + IPv4 + UDP + DHCPv4 client frame
    /// into `eth_reply_buf`.
    ///
    /// Returns `None` without advancing state when `eth_reply_buf.len() < 342`, when no transmit
    /// is due at `now_ms`, or when in [`Dhcpv4ClientState::ExpiredFallback`]. Also returns `None`
    /// when discovery exhausts [`DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS`] or an active lease expires,
    /// transitioning the state machine to [`Dhcpv4ClientState::ExpiredFallback`].
    pub fn poll_tx(&mut self, now_ms: u64, eth_reply_buf: &mut [u8]) -> Option<usize> {
        if eth_reply_buf.len() < DHCPV4_FRAME_LEN {
            return None;
        }

        match self.state {
            Dhcpv4ClientState::Init => {
                if now_ms < self.next_action_ms {
                    return None;
                }
                self.start_discover(now_ms, eth_reply_buf)
            }
            Dhcpv4ClientState::Selecting { attempts } => {
                if now_ms < self.next_action_ms {
                    return None;
                }
                if attempts >= DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
                    self.state = Dhcpv4ClientState::ExpiredFallback;
                    self.next_action_ms = u64::MAX;
                    self.stats.fallback_count = self.stats.fallback_count.saturating_add(1);
                    return None;
                }
                let next_attempts = attempts.saturating_add(1);
                let written = self.emit_discover(eth_reply_buf)?;
                self.state = Dhcpv4ClientState::Selecting {
                    attempts: next_attempts,
                };
                self.next_action_ms = now_ms.saturating_add(retry_delay_ms(next_attempts));
                Some(written)
            }
            Dhcpv4ClientState::Requesting {
                offered_ip,
                server_ip,
                attempts,
            } => {
                if now_ms < self.next_action_ms {
                    return None;
                }
                if attempts >= DHCPV4_CLIENT_MAX_REQUEST_ATTEMPTS {
                    return self.start_discover(now_ms, eth_reply_buf);
                }
                let next_attempts = attempts.saturating_add(1);
                let written = self.emit_selecting_request(offered_ip, server_ip, eth_reply_buf)?;
                self.state = Dhcpv4ClientState::Requesting {
                    offered_ip,
                    server_ip,
                    attempts: next_attempts,
                };
                self.next_action_ms = now_ms.saturating_add(retry_delay_ms(next_attempts));
                Some(written)
            }
            Dhcpv4ClientState::Bound(lease) => {
                if now_ms >= lease.expires_ms {
                    self.state = Dhcpv4ClientState::ExpiredFallback;
                    self.next_action_ms = u64::MAX;
                    self.stats.fallback_count = self.stats.fallback_count.saturating_add(1);
                    None
                } else if now_ms >= lease.t2_rebind_ms {
                    self.xid = next_xid(self.xid);
                    let written = self.emit_lease_request(lease, IPV4_BROADCAST, eth_reply_buf)?;
                    self.state = Dhcpv4ClientState::Rebinding { lease, attempts: 1 };
                    self.stats.rebind_attempts = self.stats.rebind_attempts.saturating_add(1);
                    self.next_action_ms = now_ms
                        .saturating_add(retry_delay_ms(1))
                        .min(lease.expires_ms);
                    Some(written)
                } else if now_ms >= lease.t1_renew_ms {
                    self.xid = next_xid(self.xid);
                    let written = self.emit_lease_request(lease, lease.server_ip, eth_reply_buf)?;
                    self.state = Dhcpv4ClientState::Renewing { lease, attempts: 1 };
                    self.stats.renew_attempts = self.stats.renew_attempts.saturating_add(1);
                    self.next_action_ms = now_ms
                        .saturating_add(retry_delay_ms(1))
                        .min(lease.t2_rebind_ms);
                    Some(written)
                } else {
                    None
                }
            }
            Dhcpv4ClientState::Renewing { lease, attempts } => {
                if now_ms >= lease.expires_ms {
                    self.state = Dhcpv4ClientState::ExpiredFallback;
                    self.next_action_ms = u64::MAX;
                    self.stats.fallback_count = self.stats.fallback_count.saturating_add(1);
                    None
                } else if now_ms >= lease.t2_rebind_ms {
                    self.xid = next_xid(self.xid);
                    let written = self.emit_lease_request(lease, IPV4_BROADCAST, eth_reply_buf)?;
                    self.state = Dhcpv4ClientState::Rebinding { lease, attempts: 1 };
                    self.stats.rebind_attempts = self.stats.rebind_attempts.saturating_add(1);
                    self.next_action_ms = now_ms
                        .saturating_add(retry_delay_ms(1))
                        .min(lease.expires_ms);
                    Some(written)
                } else if now_ms >= self.next_action_ms {
                    let next_attempts = attempts.saturating_add(1);
                    let written = self.emit_lease_request(lease, lease.server_ip, eth_reply_buf)?;
                    self.state = Dhcpv4ClientState::Renewing {
                        lease,
                        attempts: next_attempts,
                    };
                    self.stats.renew_attempts = self.stats.renew_attempts.saturating_add(1);
                    self.next_action_ms = now_ms
                        .saturating_add(retry_delay_ms(next_attempts))
                        .min(lease.t2_rebind_ms);
                    Some(written)
                } else {
                    None
                }
            }
            Dhcpv4ClientState::Rebinding { lease, attempts } => {
                if now_ms >= lease.expires_ms {
                    self.state = Dhcpv4ClientState::ExpiredFallback;
                    self.next_action_ms = u64::MAX;
                    self.stats.fallback_count = self.stats.fallback_count.saturating_add(1);
                    None
                } else if now_ms >= self.next_action_ms {
                    let next_attempts = attempts.saturating_add(1);
                    let written = self.emit_lease_request(lease, IPV4_BROADCAST, eth_reply_buf)?;
                    self.state = Dhcpv4ClientState::Rebinding {
                        lease,
                        attempts: next_attempts,
                    };
                    self.stats.rebind_attempts = self.stats.rebind_attempts.saturating_add(1);
                    self.next_action_ms = now_ms
                        .saturating_add(retry_delay_ms(next_attempts))
                        .min(lease.expires_ms);
                    Some(written)
                } else {
                    None
                }
            }
            Dhcpv4ClientState::ExpiredFallback => None,
        }
    }

    /// Parses an untrusted RFC 2131 DHCPv4 server UDP payload (`DHCPOFFER`, `DHCPACK`, or
    /// `DHCPNAK`) and advances the client state machine.
    ///
    /// Returns:
    /// - `Err(Status::INVALID_ARGUMENT)` for truncated headers, wrong BOOTP op/htype/hlen, invalid
    ///   magic cookie, truncated or malformed TLV options, or missing required lease options.
    /// - `Err(Status::NOT_FOUND)` when `xid` or `chaddr` does not match this client transaction.
    /// - `Err(Status::NOT_SUPPORTED)` when the message type is not valid in the current state.
    pub fn handle_dhcp_offer_or_ack(
        &mut self,
        now_ms: u64,
        udp_payload: &[u8],
    ) -> Result<Dhcpv4ClientState> {
        if udp_payload.len() < DHCPV4_HEADER_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        if udp_payload[0] != 2 || udp_payload[1] != 1 || udp_payload[2] != 6 {
            return Err(Status::INVALID_ARGUMENT);
        }
        if udp_payload[236..240] != DHCPV4_MAGIC_COOKIE {
            return Err(Status::INVALID_ARGUMENT);
        }

        let xid = u32::from_be_bytes([
            udp_payload[4],
            udp_payload[5],
            udp_payload[6],
            udp_payload[7],
        ]);
        let chaddr = MacAddr::new([
            udp_payload[28],
            udp_payload[29],
            udp_payload[30],
            udp_payload[31],
            udp_payload[32],
            udp_payload[33],
        ]);
        if xid != self.xid || chaddr != self.mac {
            return Err(Status::NOT_FOUND);
        }

        let yiaddr = Ipv4Addr::new(
            udp_payload[16],
            udp_payload[17],
            udp_payload[18],
            udp_payload[19],
        );

        let mut msg_type: Option<Dhcpv4MessageType> = None;
        let mut server_ip: Option<Ipv4Addr> = None;
        let mut lease_secs: Option<u32> = None;
        let mut subnet_mask: Option<Ipv4Addr> = None;
        let mut router: Option<Ipv4Addr> = None;
        let mut dns: Option<Ipv4Addr> = None;

        let mut pos = DHCPV4_HEADER_LEN;
        while pos < udp_payload.len() {
            let code = udp_payload[pos];
            if code == 0 {
                pos += 1;
                continue;
            }
            if code == 255 {
                break;
            }
            let Some(len_idx) = pos.checked_add(1) else {
                return Err(Status::INVALID_ARGUMENT);
            };
            if len_idx >= udp_payload.len() {
                return Err(Status::INVALID_ARGUMENT);
            }
            let opt_len = usize::from(udp_payload[len_idx]);
            let Some(val_start) = pos.checked_add(2) else {
                return Err(Status::INVALID_ARGUMENT);
            };
            let Some(end) = val_start.checked_add(opt_len) else {
                return Err(Status::INVALID_ARGUMENT);
            };
            if end > udp_payload.len() {
                return Err(Status::INVALID_ARGUMENT);
            }

            match code {
                53 => {
                    if opt_len != 1 {
                        return Err(Status::INVALID_ARGUMENT);
                    }
                    msg_type = Some(
                        Dhcpv4MessageType::from_u8(udp_payload[val_start])
                            .ok_or(Status::INVALID_ARGUMENT)?,
                    );
                }
                54 => {
                    if opt_len != 4 {
                        return Err(Status::INVALID_ARGUMENT);
                    }
                    server_ip = Some(Ipv4Addr::new(
                        udp_payload[val_start],
                        udp_payload[val_start + 1],
                        udp_payload[val_start + 2],
                        udp_payload[val_start + 3],
                    ));
                }
                51 => {
                    if opt_len != 4 {
                        return Err(Status::INVALID_ARGUMENT);
                    }
                    lease_secs = Some(u32::from_be_bytes([
                        udp_payload[val_start],
                        udp_payload[val_start + 1],
                        udp_payload[val_start + 2],
                        udp_payload[val_start + 3],
                    ]));
                }
                1 => {
                    if opt_len != 4 {
                        return Err(Status::INVALID_ARGUMENT);
                    }
                    subnet_mask = Some(Ipv4Addr::new(
                        udp_payload[val_start],
                        udp_payload[val_start + 1],
                        udp_payload[val_start + 2],
                        udp_payload[val_start + 3],
                    ));
                }
                3 => {
                    if opt_len < 4 || (opt_len & 3) != 0 {
                        return Err(Status::INVALID_ARGUMENT);
                    }
                    let addr = Ipv4Addr::new(
                        udp_payload[val_start],
                        udp_payload[val_start + 1],
                        udp_payload[val_start + 2],
                        udp_payload[val_start + 3],
                    );
                    if !addr.is_unspecified() {
                        router = Some(addr);
                    }
                }
                6 => {
                    if opt_len < 4 || (opt_len & 3) != 0 {
                        return Err(Status::INVALID_ARGUMENT);
                    }
                    let addr = Ipv4Addr::new(
                        udp_payload[val_start],
                        udp_payload[val_start + 1],
                        udp_payload[val_start + 2],
                        udp_payload[val_start + 3],
                    );
                    if !addr.is_unspecified() {
                        dns = Some(addr);
                    }
                }
                _ => {}
            }
            pos = end;
        }

        let Some(reply_type) = msg_type else {
            return Err(Status::INVALID_ARGUMENT);
        };

        match (self.state, reply_type) {
            (Dhcpv4ClientState::Selecting { .. }, Dhcpv4MessageType::Offer) => {
                let Some(sid) = server_ip else {
                    return Err(Status::INVALID_ARGUMENT);
                };
                if yiaddr.is_unspecified() || sid.is_unspecified() {
                    return Err(Status::INVALID_ARGUMENT);
                }
                self.state = Dhcpv4ClientState::Requesting {
                    offered_ip: yiaddr,
                    server_ip: sid,
                    attempts: 0,
                };
                self.next_action_ms = now_ms;
                Ok(self.state)
            }
            (
                Dhcpv4ClientState::Requesting { .. }
                | Dhcpv4ClientState::Renewing { .. }
                | Dhcpv4ClientState::Rebinding { .. },
                Dhcpv4MessageType::Ack,
            ) => {
                let Some(sid) = server_ip else {
                    return Err(Status::INVALID_ARGUMENT);
                };
                let Some(lease_secs) = lease_secs else {
                    return Err(Status::INVALID_ARGUMENT);
                };
                let Some(mask) = subnet_mask else {
                    return Err(Status::INVALID_ARGUMENT);
                };
                if yiaddr.is_unspecified()
                    || sid.is_unspecified()
                    || lease_secs == 0
                    || !is_valid_subnet_mask(mask)
                {
                    return Err(Status::INVALID_ARGUMENT);
                }

                let lease_base = u64::from(lease_secs);
                let t1_renew_ms = now_ms.saturating_add(lease_base.saturating_mul(500));
                let t2_rebind_ms = now_ms.saturating_add(lease_base.saturating_mul(875));
                let expires_ms = now_ms.saturating_add(lease_base.saturating_mul(1_000));
                let lease = Dhcpv4Lease {
                    assigned_ip: yiaddr,
                    server_ip: sid,
                    subnet_mask: mask,
                    router,
                    dns,
                    lease_secs,
                    obtained_ms: now_ms,
                    t1_renew_ms,
                    t2_rebind_ms,
                    expires_ms,
                };
                self.state = Dhcpv4ClientState::Bound(lease);
                self.next_action_ms = lease.t1_renew_ms;
                self.stats.leases_obtained = self.stats.leases_obtained.saturating_add(1);
                Ok(self.state)
            }
            (
                Dhcpv4ClientState::Requesting { .. }
                | Dhcpv4ClientState::Renewing { .. }
                | Dhcpv4ClientState::Rebinding { .. },
                Dhcpv4MessageType::Nak,
            ) => {
                self.xid = next_xid(self.xid);
                self.state = Dhcpv4ClientState::Init;
                self.next_action_ms = now_ms;
                Ok(self.state)
            }
            _ => Err(Status::NOT_SUPPORTED),
        }
    }

    /// Synchronizes `responder`'s MAC address, IPv4 address, and optional mDNS IPv4 address with
    /// this client's active lease.
    ///
    /// Returns `true` when an active lease is present and applied, and `false` otherwise.
    pub fn sync_responder(&self, responder: &mut StaticLinkResponder<'_>) -> bool {
        if let Some(lease) = self.active_lease() {
            responder.mac = self.mac;
            responder.ipv4 = lease.assigned_ip;
            if let Some(mdns) = responder.mdns.as_mut() {
                mdns.ipv4 = lease.assigned_ip;
            }
            true
        } else {
            false
        }
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.ip_id;
        self.ip_id = self.ip_id.wrapping_add(1);
        if self.ip_id == 0 {
            self.ip_id = 1;
        }
        id
    }

    fn start_discover(&mut self, now_ms: u64, eth_reply_buf: &mut [u8]) -> Option<usize> {
        self.xid = next_xid(self.xid);
        let written = self.emit_discover(eth_reply_buf)?;
        self.state = Dhcpv4ClientState::Selecting { attempts: 1 };
        self.next_action_ms = now_ms.saturating_add(retry_delay_ms(1));
        Some(written)
    }

    fn emit_discover(&mut self, eth_reply_buf: &mut [u8]) -> Option<usize> {
        let msg = Dhcpv4MessageType::Discover as u8;
        let options = [53, 1, msg, 55, 3, 1, 3, 6, 255];
        self.build_dhcp_frame(
            Ipv4Addr::UNSPECIFIED,
            IPV4_BROADCAST,
            Ipv4Addr::UNSPECIFIED,
            &options,
            eth_reply_buf,
        )
    }

    fn emit_selecting_request(
        &mut self,
        offered_ip: Ipv4Addr,
        server_ip: Ipv4Addr,
        eth_reply_buf: &mut [u8],
    ) -> Option<usize> {
        let mut options = [0u8; 21];
        options[0..3].copy_from_slice(&[53, 1, Dhcpv4MessageType::Request as u8]);
        options[3..5].copy_from_slice(&[50, 4]);
        options[5..9].copy_from_slice(&offered_ip.octets());
        options[9..11].copy_from_slice(&[54, 4]);
        options[11..15].copy_from_slice(&server_ip.octets());
        options[15..21].copy_from_slice(&[55, 3, 1, 3, 6, 255]);
        self.build_dhcp_frame(
            Ipv4Addr::UNSPECIFIED,
            IPV4_BROADCAST,
            Ipv4Addr::UNSPECIFIED,
            &options,
            eth_reply_buf,
        )
    }

    fn emit_lease_request(
        &mut self,
        lease: Dhcpv4Lease,
        dst_ip: Ipv4Addr,
        eth_reply_buf: &mut [u8],
    ) -> Option<usize> {
        let msg = Dhcpv4MessageType::Request as u8;
        let options = [53, 1, msg, 55, 3, 1, 3, 6, 255];
        self.build_dhcp_frame(
            lease.assigned_ip,
            dst_ip,
            lease.assigned_ip,
            &options,
            eth_reply_buf,
        )
    }

    fn build_dhcp_frame(
        &mut self,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        ciaddr: Ipv4Addr,
        options: &[u8],
        eth_reply_buf: &mut [u8],
    ) -> Option<usize> {
        if DHCPV4_HEADER_LEN.checked_add(options.len())? > DHCPV4_MIN_REPLY_LEN {
            return None;
        }
        let mut payload = [0u8; DHCPV4_MIN_REPLY_LEN];
        payload[0] = 1; // BOOTREQUEST
        payload[1] = 1; // Ethernet HTYPE
        payload[2] = 6; // MAC HLEN
        payload[3] = 0; // hops
        payload[4..8].copy_from_slice(&self.xid.to_be_bytes());
        payload[10..12].copy_from_slice(&BOOTP_FLAG_BROADCAST.to_be_bytes());
        payload[12..16].copy_from_slice(&ciaddr.octets());
        payload[28..34].copy_from_slice(&self.mac.octets());
        payload[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
        let opt_end = DHCPV4_HEADER_LEN + options.len();
        payload[DHCPV4_HEADER_LEN..opt_end].copy_from_slice(options);

        let mut params = UdpFrameParams::new(
            self.mac,
            MacAddr::BROADCAST,
            src_ip,
            dst_ip,
            DHCPV4_CLIENT_PORT,
            DHCPV4_SERVER_PORT,
        );
        params.identification = self.alloc_ip_id();
        build_eth_ipv4_udp(&params, &payload, eth_reply_buf).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::parse_eth_ipv4_udp;
    use crate::mdns::MdnsServiceConfig;
    use crate::{Dhcpv4OfferConfig, handle_dhcpv4_request};

    fn make_server_reply(
        xid: u32,
        mac: MacAddr,
        yiaddr: Ipv4Addr,
        options: &[u8],
        out: &mut [u8; DHCPV4_MIN_REPLY_LEN],
    ) -> usize {
        out.fill(0);
        out[0] = 2; // BOOTREPLY
        out[1] = 1; // Ethernet
        out[2] = 6; // MAC len
        out[4..8].copy_from_slice(&xid.to_be_bytes());
        out[16..20].copy_from_slice(&yiaddr.octets());
        out[28..34].copy_from_slice(&mac.octets());
        out[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
        let end = DHCPV4_HEADER_LEN + options.len();
        out[DHCPV4_HEADER_LEN..end].copy_from_slice(options);
        DHCPV4_MIN_REPLY_LEN
    }

    #[test]
    fn constants_and_const_constructors() {
        let retry_base = DHCPV4_CLIENT_RETRY_BASE_MS;
        let retry_max = DHCPV4_CLIENT_RETRY_MAX_MS;
        let max_discover = DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS;
        let max_request = DHCPV4_CLIENT_MAX_REQUEST_ATTEMPTS;
        let frame_len = DHCPV4_FRAME_LEN;

        assert_eq!(retry_base, 2_000);
        assert_eq!(retry_max, 16_000);
        assert_eq!(max_discover, 4);
        assert_eq!(max_request, 3);
        assert_eq!(frame_len, 342);

        const MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        const SM: Dhcpv4ClientStateMachine = Dhcpv4ClientStateMachine::new(MAC, 500);
        const LEASE: Dhcpv4Lease = Dhcpv4Lease {
            assigned_ip: Ipv4Addr::new(192, 168, 10, 42),
            server_ip: Ipv4Addr::new(192, 168, 10, 1),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(Ipv4Addr::new(192, 168, 10, 1)),
            dns: Some(Ipv4Addr::new(192, 168, 10, 2)),
            lease_secs: 600,
            obtained_ms: 1_000,
            t1_renew_ms: 301_000,
            t2_rebind_ms: 526_000,
            expires_ms: 601_000,
        };
        const PREFIX: u8 = LEASE.prefix_len();
        const CFG: Ipv4Config = LEASE.ipv4_config();

        let sm = SM;
        assert_eq!(sm.mac(), MAC);
        assert_eq!(sm.state(), Dhcpv4ClientState::Init);
        assert_ne!(sm.xid(), 0);
        assert_eq!(sm.next_action_ms(), 500);
        assert_eq!(sm.active_lease(), None);
        assert!(!sm.is_fallback());

        let prefix = PREFIX;
        let cfg = CFG;
        assert_eq!(prefix, 24);
        assert_eq!(
            cfg,
            Ipv4Config::Static {
                addr: Ipv4Addr::new(192, 168, 10, 42),
                prefix_len: 24,
                gateway: Some(Ipv4Addr::new(192, 168, 10, 1)),
                dns: Some(Ipv4Addr::new(192, 168, 10, 2)),
            }
        );

        let mut lease = LEASE;
        lease.subnet_mask = Ipv4Addr::new(255, 255, 255, 252);
        assert_eq!(lease.prefix_len(), 30);
        lease.subnet_mask = Ipv4Addr::new(255, 255, 0, 0);
        assert_eq!(lease.prefix_len(), 16);
        lease.subnet_mask = Ipv4Addr::new(255, 255, 255, 255);
        assert_eq!(lease.prefix_len(), 32);
        lease.subnet_mask = Ipv4Addr::UNSPECIFIED;
        assert_eq!(lease.prefix_len(), 0);
        lease.subnet_mask = Ipv4Addr::new(255, 0, 255, 0);
        assert_eq!(lease.prefix_len(), 8);
    }

    #[test]
    fn end_to_end_loopback_handshake_renew_rebind_and_expire() {
        let client_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let server_ip = Ipv4Addr::new(10, 42, 7, 1);
        let offered_ip = Ipv4Addr::new(10, 42, 7, 2);
        let subnet_mask = Ipv4Addr::new(255, 255, 255, 252);
        let dns_ip = Ipv4Addr::new(10, 42, 7, 1);
        let server_cfg = Dhcpv4OfferConfig::new(
            server_ip,
            offered_ip,
            subnet_mask,
            Some(server_ip),
            60, // 60 s lease -> T1=30_000 ms, T2=52_500 ms, Expire=60_000 ms
        )
        .with_dns(dns_ip);

        let mut client = Dhcpv4ClientStateMachine::new(client_mac, 1_000);
        let mut tx_frame = [0u8; 512];
        let mut server_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        // Before start_ms nothing is transmitted.
        assert_eq!(client.poll_tx(999, &mut tx_frame), None);
        assert_eq!(client.state(), Dhcpv4ClientState::Init);

        // 1. Init -> Selecting (DHCPDISCOVER).
        let init_xid = client.xid();
        let disc_len = client.poll_tx(1_000, &mut tx_frame).unwrap();
        assert_eq!(disc_len, DHCPV4_FRAME_LEN);
        assert_ne!(client.xid(), init_xid);
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 1 });
        assert_eq!(client.next_action_ms(), 3_000);

        let disc_parsed = parse_eth_ipv4_udp(&tx_frame[..disc_len]).unwrap();
        assert_eq!(disc_parsed.eth.src_mac, client_mac);
        assert_eq!(disc_parsed.eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(disc_parsed.ipv4.src_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(disc_parsed.ipv4.dst_ip, IPV4_BROADCAST);
        assert_eq!(disc_parsed.udp.src_port, DHCPV4_CLIENT_PORT);
        assert_eq!(disc_parsed.udp.dst_port, DHCPV4_SERVER_PORT);
        assert_eq!(disc_parsed.payload.len(), DHCPV4_MIN_REPLY_LEN);
        assert_eq!(disc_parsed.payload[0], 1);
        assert_eq!(disc_parsed.payload[1], 1);
        assert_eq!(disc_parsed.payload[2], 6);
        assert_eq!(&disc_parsed.payload[4..8], &client.xid().to_be_bytes());
        assert_eq!(&disc_parsed.payload[10..12], &0x8000u16.to_be_bytes());
        assert_eq!(&disc_parsed.payload[28..34], &client_mac.octets());
        assert_eq!(&disc_parsed.payload[236..240], &DHCPV4_MAGIC_COOKIE);
        assert_eq!(
            &disc_parsed.payload[240..249],
            &[53, 1, 1, 55, 3, 1, 3, 6, 255]
        );

        // 2. Server generates DHCPOFFER -> client transitions to Requesting.
        let offer_info =
            handle_dhcpv4_request(&server_cfg, disc_parsed.payload, &mut server_reply).unwrap();
        assert_eq!(offer_info.reply_type, Dhcpv4MessageType::Offer);

        let state_after_offer = client
            .handle_dhcp_offer_or_ack(1_050, &server_reply[..offer_info.reply_len])
            .unwrap();
        assert_eq!(
            state_after_offer,
            Dhcpv4ClientState::Requesting {
                offered_ip,
                server_ip,
                attempts: 0,
            }
        );
        assert_eq!(client.next_action_ms(), 1_050);

        // 3. Client emits DHCPREQUEST immediately at now_ms.
        let req_len = client.poll_tx(1_050, &mut tx_frame).unwrap();
        assert_eq!(req_len, DHCPV4_FRAME_LEN);
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Requesting {
                offered_ip,
                server_ip,
                attempts: 1,
            }
        );
        assert_eq!(client.next_action_ms(), 3_050);

        let req_parsed = parse_eth_ipv4_udp(&tx_frame[..req_len]).unwrap();
        assert_eq!(req_parsed.ipv4.src_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(req_parsed.ipv4.dst_ip, IPV4_BROADCAST);
        assert_eq!(&req_parsed.payload[240..243], &[53, 1, 3]);
        assert_eq!(&req_parsed.payload[243..249], &[50, 4, 10, 42, 7, 2]);
        assert_eq!(&req_parsed.payload[249..255], &[54, 4, 10, 42, 7, 1]);
        assert_eq!(&req_parsed.payload[255..261], &[55, 3, 1, 3, 6, 255]);

        // 4. Server generates DHCPACK -> client enters Bound.
        let ack_info =
            handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut server_reply).unwrap();
        assert_eq!(ack_info.reply_type, Dhcpv4MessageType::Ack);

        let bound_state = client
            .handle_dhcp_offer_or_ack(1_100, &server_reply[..ack_info.reply_len])
            .unwrap();
        let expected_lease = Dhcpv4Lease {
            assigned_ip: offered_ip,
            server_ip,
            subnet_mask,
            router: Some(server_ip),
            dns: Some(dns_ip),
            lease_secs: 60,
            obtained_ms: 1_100,
            t1_renew_ms: 31_100,
            t2_rebind_ms: 53_600,
            expires_ms: 61_100,
        };
        assert_eq!(bound_state, Dhcpv4ClientState::Bound(expected_lease));
        assert_eq!(client.active_lease(), Some(expected_lease));
        assert_eq!(client.next_action_ms(), 31_100);
        assert_eq!(expected_lease.prefix_len(), 30);
        assert_eq!(
            expected_lease.ipv4_config(),
            Ipv4Config::Static {
                addr: offered_ip,
                prefix_len: 30,
                gateway: Some(server_ip),
                dns: Some(dns_ip),
            }
        );

        // Before T1 nothing is transmitted.
        assert_eq!(client.poll_tx(31_099, &mut tx_frame), None);

        // 5. At T1, client enters Renewing and sends DHCPREQUEST to server_ip.
        let bound_xid = client.xid();
        let renew_len = client.poll_tx(31_100, &mut tx_frame).unwrap();
        assert_eq!(renew_len, DHCPV4_FRAME_LEN);
        assert_ne!(client.xid(), bound_xid);
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Renewing {
                lease: expected_lease,
                attempts: 1,
            }
        );
        assert_eq!(client.active_lease(), Some(expected_lease));
        let renew_parsed = parse_eth_ipv4_udp(&tx_frame[..renew_len]).unwrap();
        assert_eq!(renew_parsed.eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(renew_parsed.ipv4.src_ip, offered_ip);
        assert_eq!(renew_parsed.ipv4.dst_ip, server_ip);
        assert_eq!(&renew_parsed.payload[12..16], &offered_ip.octets());

        // Server ACKs renewal -> Bound with refreshed timestamps.
        let renew_ack =
            handle_dhcpv4_request(&server_cfg, renew_parsed.payload, &mut server_reply).unwrap();
        assert_eq!(renew_ack.reply_type, Dhcpv4MessageType::Ack);
        let renewed_state = client
            .handle_dhcp_offer_or_ack(31_200, &server_reply[..renew_ack.reply_len])
            .unwrap();
        let renewed_lease = Dhcpv4Lease {
            obtained_ms: 31_200,
            t1_renew_ms: 61_200,
            t2_rebind_ms: 83_700,
            expires_ms: 91_200,
            ..expected_lease
        };
        assert_eq!(renewed_state, Dhcpv4ClientState::Bound(renewed_lease));

        // 6. Advance to T1 -> Renewing (no reply) -> retransmit -> T2 -> Rebinding.
        assert_eq!(
            client.poll_tx(61_200, &mut tx_frame),
            Some(DHCPV4_FRAME_LEN)
        );
        assert_eq!(client.next_action_ms(), 63_200);
        assert_eq!(
            client.poll_tx(63_200, &mut tx_frame),
            Some(DHCPV4_FRAME_LEN)
        );
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Renewing {
                lease: renewed_lease,
                attempts: 2,
            }
        );
        assert_eq!(client.next_action_ms(), 67_200);

        let renew_xid = client.xid();
        let rebind_len = client.poll_tx(83_700, &mut tx_frame).unwrap();
        assert_eq!(rebind_len, DHCPV4_FRAME_LEN);
        assert_ne!(client.xid(), renew_xid);
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Rebinding {
                lease: renewed_lease,
                attempts: 1,
            }
        );
        assert_eq!(client.active_lease(), Some(renewed_lease));
        let rebind_parsed = parse_eth_ipv4_udp(&tx_frame[..rebind_len]).unwrap();
        assert_eq!(rebind_parsed.eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(rebind_parsed.ipv4.src_ip, offered_ip);
        assert_eq!(rebind_parsed.ipv4.dst_ip, IPV4_BROADCAST);
        assert_eq!(&rebind_parsed.payload[12..16], &offered_ip.octets());

        // Retransmit in Rebinding before expiry.
        assert_eq!(client.next_action_ms(), 85_700);
        assert_eq!(
            client.poll_tx(85_700, &mut tx_frame),
            Some(DHCPV4_FRAME_LEN)
        );
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Rebinding {
                lease: renewed_lease,
                attempts: 2,
            }
        );

        // 7. Lease expires -> ExpiredFallback.
        assert_eq!(client.poll_tx(91_200, &mut tx_frame), None);
        assert_eq!(client.state(), Dhcpv4ClientState::ExpiredFallback);
        assert!(client.is_fallback());
        assert_eq!(client.active_lease(), None);
        assert_eq!(client.next_action_ms(), u64::MAX);
        assert_eq!(client.poll_tx(100_000, &mut tx_frame), None);

        // 8. Restart recovers from ExpiredFallback to Init with fresh xid.
        let expired_xid = client.xid();
        client.restart(100_000);
        assert_eq!(client.state(), Dhcpv4ClientState::Init);
        assert_ne!(client.xid(), expired_xid);
        assert_eq!(client.next_action_ms(), 100_000);
        assert!(!client.is_fallback());
    }

    #[test]
    fn bound_jumps_directly_to_rebind_or_expired_when_clock_advances() {
        let mac = MacAddr::new([0x02, 0x10, 0x20, 0x30, 0x40, 0x50]);
        let server_ip = Ipv4Addr::new(192, 168, 1, 1);
        let offered_ip = Ipv4Addr::new(192, 168, 1, 50);
        let server_cfg = Dhcpv4OfferConfig::new(
            server_ip,
            offered_ip,
            Ipv4Addr::new(255, 255, 255, 0),
            Some(server_ip),
            20,
        );

        let mut client = Dhcpv4ClientStateMachine::new(mac, 0);
        let mut frame = [0u8; 512];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        let n = client.poll_tx(0, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let info = handle_dhcpv4_request(&server_cfg, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(10, &reply[..info.reply_len])
            .unwrap();
        let n = client.poll_tx(10, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let info = handle_dhcpv4_request(&server_cfg, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(20, &reply[..info.reply_len])
            .unwrap();

        let lease = client.active_lease().unwrap();
        assert_eq!(lease.t2_rebind_ms, 17_520);
        assert_eq!(lease.expires_ms, 20_020);

        // Jump straight from Bound to T2 -> Rebinding, then server ACKs rebind.
        let n = client.poll_tx(17_520, &mut frame).unwrap();
        assert!(matches!(
            client.state(),
            Dhcpv4ClientState::Rebinding { attempts: 1, .. }
        ));
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        assert_eq!(p.ipv4.dst_ip, IPV4_BROADCAST);
        let info = handle_dhcpv4_request(&server_cfg, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(17_600, &reply[..info.reply_len])
            .unwrap();
        assert!(matches!(client.state(), Dhcpv4ClientState::Bound(_)));

        // Jump straight from Bound past expiry -> ExpiredFallback.
        let lease2 = client.active_lease().unwrap();
        assert_eq!(client.poll_tx(lease2.expires_ms, &mut frame), None);
        assert_eq!(client.state(), Dhcpv4ClientState::ExpiredFallback);
    }

    #[test]
    fn four_discover_timeout_transitions_to_expired_fallback() {
        let mac = MacAddr::new([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]);
        let mut client = Dhcpv4ClientStateMachine::new(mac, 100);
        let mut frame = [0u8; 512];

        // Attempt 1: t=100, next=2_100 (+2s)
        assert_eq!(client.poll_tx(100, &mut frame), Some(DHCPV4_FRAME_LEN));
        let xid = client.xid();
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 1 });
        assert_eq!(client.next_action_ms(), 2_100);
        assert_eq!(client.poll_tx(2_099, &mut frame), None);

        // Attempt 2: t=2_100, next=6_100 (+4s)
        assert_eq!(client.poll_tx(2_100, &mut frame), Some(DHCPV4_FRAME_LEN));
        assert_eq!(client.xid(), xid);
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 2 });
        assert_eq!(client.next_action_ms(), 6_100);

        // Attempt 3: t=6_100, next=14_100 (+8s)
        assert_eq!(client.poll_tx(6_100, &mut frame), Some(DHCPV4_FRAME_LEN));
        assert_eq!(client.xid(), xid);
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 3 });
        assert_eq!(client.next_action_ms(), 14_100);

        // Attempt 4: t=14_100, next=30_100 (+16s)
        assert_eq!(client.poll_tx(14_100, &mut frame), Some(DHCPV4_FRAME_LEN));
        assert_eq!(client.xid(), xid);
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 4 });
        assert_eq!(client.next_action_ms(), 30_100);
        assert_eq!(client.poll_tx(30_099, &mut frame), None);
        assert!(!client.is_fallback());

        // Timeout after 4th discover -> ExpiredFallback.
        assert_eq!(client.poll_tx(30_100, &mut frame), None);
        assert_eq!(client.state(), Dhcpv4ClientState::ExpiredFallback);
        assert!(client.is_fallback());
        assert_eq!(client.poll_tx(60_000, &mut frame), None);
    }

    #[test]
    fn request_attempts_exhausted_restarts_discovery_with_new_xid() {
        let mac = MacAddr::new([0x02, 0x33, 0x44, 0x55, 0x66, 0x77]);
        let server_ip = Ipv4Addr::new(192, 168, 5, 1);
        let offered_ip = Ipv4Addr::new(192, 168, 5, 100);
        let mut client = Dhcpv4ClientStateMachine::new(mac, 0);
        let mut frame = [0u8; 512];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        assert_eq!(client.poll_tx(0, &mut frame), Some(DHCPV4_FRAME_LEN));
        let first_xid = client.xid();

        let opts = [53, 1, 2, 54, 4, 192, 168, 5, 1, 255];
        let len = make_server_reply(first_xid, mac, offered_ip, &opts, &mut reply);
        client.handle_dhcp_offer_or_ack(10, &reply[..len]).unwrap();

        // 3 REQUEST attempts: 10 (+2s), 2_010 (+4s), 6_010 (+8s) -> next=14_010.
        assert_eq!(client.poll_tx(10, &mut frame), Some(DHCPV4_FRAME_LEN));
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Requesting {
                offered_ip,
                server_ip,
                attempts: 1,
            }
        );
        assert_eq!(client.poll_tx(2_010, &mut frame), Some(DHCPV4_FRAME_LEN));
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Requesting {
                offered_ip,
                server_ip,
                attempts: 2,
            }
        );
        assert_eq!(client.poll_tx(6_010, &mut frame), Some(DHCPV4_FRAME_LEN));
        assert_eq!(
            client.state(),
            Dhcpv4ClientState::Requesting {
                offered_ip,
                server_ip,
                attempts: 3,
            }
        );
        assert_eq!(client.next_action_ms(), 14_010);

        // After 3 unanswered requests, emit fresh DHCPDISCOVER with bumped xid.
        let n = client.poll_tx(14_010, &mut frame).unwrap();
        assert_eq!(n, DHCPV4_FRAME_LEN);
        assert_ne!(client.xid(), first_xid);
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 1 });
        let parsed = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        assert_eq!(&parsed.payload[240..243], &[53, 1, 1]);
    }

    #[test]
    fn dhcp_nak_recovers_to_init_and_re_discovers() {
        let mac = MacAddr::new([0x02, 0x77, 0x88, 0x99, 0xAA, 0xBB]);
        let server_ip = Ipv4Addr::new(10, 0, 0, 1);
        let old_ip = Ipv4Addr::new(10, 0, 0, 10);
        let new_ip = Ipv4Addr::new(10, 0, 0, 20);
        let server_old = Dhcpv4OfferConfig::new(
            server_ip,
            old_ip,
            Ipv4Addr::new(255, 255, 255, 0),
            Some(server_ip),
            60,
        );
        let server_new = Dhcpv4OfferConfig::new(
            server_ip,
            new_ip,
            Ipv4Addr::new(255, 255, 255, 0),
            Some(server_ip),
            60,
        );

        let mut client = Dhcpv4ClientStateMachine::new(mac, 0);
        let mut frame = [0u8; 512];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        // Discover -> Offer (old_ip) -> Request (old_ip) -> Server (now offering new_ip) sends NAK.
        let n = client.poll_tx(0, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let offer = handle_dhcpv4_request(&server_old, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(10, &reply[..offer.reply_len])
            .unwrap();

        let n = client.poll_tx(10, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let nak = handle_dhcpv4_request(&server_new, p.payload, &mut reply).unwrap();
        assert_eq!(nak.reply_type, Dhcpv4MessageType::Nak);

        let xid_before_nak = client.xid();
        let st = client
            .handle_dhcp_offer_or_ack(20, &reply[..nak.reply_len])
            .unwrap();
        assert_eq!(st, Dhcpv4ClientState::Init);
        assert_ne!(client.xid(), xid_before_nak);
        assert_eq!(client.next_action_ms(), 20);

        // Next poll immediately emits a fresh DHCPDISCOVER and acquires new_ip.
        let n = client.poll_tx(20, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let offer2 = handle_dhcpv4_request(&server_new, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(30, &reply[..offer2.reply_len])
            .unwrap();
        let n = client.poll_tx(30, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let ack2 = handle_dhcpv4_request(&server_new, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(40, &reply[..ack2.reply_len])
            .unwrap();
        assert_eq!(client.active_lease().unwrap().assigned_ip, new_ip);

        // NAK during Renewing also resets cleanly to Init.
        let _ = client.poll_tx(30_040, &mut frame).unwrap();
        assert!(matches!(client.state(), Dhcpv4ClientState::Renewing { .. }));
        let nak_opts = [53, 1, 6, 54, 4, 10, 0, 0, 1, 255];
        let nak_len = make_server_reply(
            client.xid(),
            mac,
            Ipv4Addr::UNSPECIFIED,
            &nak_opts,
            &mut reply,
        );
        let st2 = client
            .handle_dhcp_offer_or_ack(30_050, &reply[..nak_len])
            .unwrap();
        assert_eq!(st2, Dhcpv4ClientState::Init);
        assert_eq!(client.active_lease(), None);
    }

    #[test]
    fn sync_responder_updates_ipv4_and_mdns_only_with_active_lease() {
        let mac = MacAddr::new([0x02, 0xDE, 0xAD, 0xBE, 0xEF, 0x01]);
        let initial_ip = Ipv4Addr::new(169, 254, 1, 1);
        let leased_ip = Ipv4Addr::new(192, 168, 20, 77);
        let server_ip = Ipv4Addr::new(192, 168, 20, 1);
        let server_cfg = Dhcpv4OfferConfig::new(
            server_ip,
            leased_ip,
            Ipv4Addr::new(255, 255, 255, 0),
            Some(server_ip),
            120,
        );

        let mdns = MdnsServiceConfig::new("node-beef01", "_http._tcp", 80, initial_ip);
        let mut responder = StaticLinkResponder::new(MacAddr::ZERO, initial_ip).with_mdns(mdns);
        let mut plain_responder = StaticLinkResponder::new(MacAddr::ZERO, initial_ip);

        let mut client = Dhcpv4ClientStateMachine::new(mac, 0);
        let mut frame = [0u8; 512];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        // No lease in Init, Selecting, or Requesting.
        assert!(!client.sync_responder(&mut responder));
        assert_eq!(responder.ipv4, initial_ip);
        assert_eq!(responder.mdns.unwrap().ipv4, initial_ip);

        let n = client.poll_tx(0, &mut frame).unwrap();
        assert!(!client.sync_responder(&mut responder));
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let offer = handle_dhcpv4_request(&server_cfg, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(10, &reply[..offer.reply_len])
            .unwrap();
        assert!(!client.sync_responder(&mut responder));

        // Acquire lease -> sync_responder returns true and updates mac, ipv4, and mdns.ipv4.
        let n = client.poll_tx(10, &mut frame).unwrap();
        let p = parse_eth_ipv4_udp(&frame[..n]).unwrap();
        let ack = handle_dhcpv4_request(&server_cfg, p.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(20, &reply[..ack.reply_len])
            .unwrap();

        assert!(client.sync_responder(&mut responder));
        assert_eq!(responder.mac, mac);
        assert_eq!(responder.ipv4, leased_ip);
        assert_eq!(responder.mdns.unwrap().ipv4, leased_ip);

        assert!(client.sync_responder(&mut plain_responder));
        assert_eq!(plain_responder.mac, mac);
        assert_eq!(plain_responder.ipv4, leased_ip);
        assert_eq!(plain_responder.mdns, None);

        // After expiry, sync_responder returns false.
        let exp = client.active_lease().unwrap().expires_ms;
        assert_eq!(client.poll_tx(exp, &mut frame), None);
        assert!(!client.sync_responder(&mut responder));
    }

    #[test]
    fn rejects_untrusted_malformed_and_mismatched_packets() {
        let mac = MacAddr::new([0x02, 0x12, 0x34, 0x56, 0x78, 0x9A]);
        let other_mac = MacAddr::new([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]);
        let offered_ip = Ipv4Addr::new(192, 168, 42, 10);

        let mut client = Dhcpv4ClientStateMachine::new(mac, 0);
        let mut tiny_buf = [0u8; DHCPV4_FRAME_LEN - 1];
        assert_eq!(client.poll_tx(0, &mut tiny_buf), None);
        assert_eq!(client.state(), Dhcpv4ClientState::Init);

        let mut frame = [0u8; 512];
        assert_eq!(client.poll_tx(0, &mut frame), Some(DHCPV4_FRAME_LEN));
        let xid = client.xid();
        let mut pkt = [0u8; DHCPV4_MIN_REPLY_LEN];

        // Too short (< 240 bytes).
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &pkt[..DHCPV4_HEADER_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wrong op / htype / hlen / magic cookie.
        let valid_offer_opts = [53, 1, 2, 54, 4, 192, 168, 42, 1, 255];
        make_server_reply(xid, mac, offered_ip, &valid_offer_opts, &mut pkt);

        let mut bad = pkt;
        bad[0] = 1;
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );

        bad = pkt;
        bad[1] = 2;
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );

        bad = pkt;
        bad[2] = 4;
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );

        bad = pkt;
        bad[236] ^= 0xFF;
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wrong xid or wrong chaddr -> NOT_FOUND.
        make_server_reply(xid ^ 1, mac, offered_ip, &valid_offer_opts, &mut bad);
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::NOT_FOUND)
        );

        make_server_reply(xid, other_mac, offered_ip, &valid_offer_opts, &mut bad);
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::NOT_FOUND)
        );

        // Missing option 53.
        make_server_reply(
            xid,
            mac,
            offered_ip,
            &[54, 4, 192, 168, 42, 1, 255],
            &mut bad,
        );
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );

        // Truncated option (missing length byte at slice end, and length past slice end).
        let mut short_opt = [0u8; DHCPV4_HEADER_LEN + 1];
        short_opt[..DHCPV4_HEADER_LEN].copy_from_slice(&pkt[..DHCPV4_HEADER_LEN]);
        short_opt[DHCPV4_HEADER_LEN] = 53;
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &short_opt),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut overflow_opt = [0u8; DHCPV4_HEADER_LEN + 3];
        overflow_opt[..DHCPV4_HEADER_LEN].copy_from_slice(&pkt[..DHCPV4_HEADER_LEN]);
        overflow_opt[DHCPV4_HEADER_LEN] = 54;
        overflow_opt[DHCPV4_HEADER_LEN + 1] = 4;
        overflow_opt[DHCPV4_HEADER_LEN + 2] = 10;
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &overflow_opt),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad option lengths (53, 54, 51, 1, 3, 6) and unknown option 53 type.
        for bad_opts in [
            &[53u8, 2, 2, 0, 255][..],
            &[53, 1, 99, 255][..],
            &[53, 1, 2, 54, 3, 10, 0, 0, 255][..],
            &[53, 1, 2, 51, 2, 0, 60, 255][..],
            &[53, 1, 2, 1, 3, 255, 255, 255, 255][..],
            &[53, 1, 2, 3, 3, 10, 0, 0, 255][..],
            &[53, 1, 2, 6, 5, 10, 0, 0, 1, 2, 255][..],
        ] {
            make_server_reply(xid, mac, offered_ip, bad_opts, &mut bad);
            assert_eq!(
                client.handle_dhcp_offer_or_ack(10, &bad),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Offer missing server_ip or unspecified yiaddr -> INVALID_ARGUMENT.
        make_server_reply(xid, mac, offered_ip, &[53, 1, 2, 255], &mut bad);
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );
        make_server_reply(xid, mac, Ipv4Addr::UNSPECIFIED, &valid_offer_opts, &mut bad);
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wrong message type in Selecting (Ack or Nak or Discover) -> NOT_SUPPORTED.
        let ack_opts = [53, 1, 5, 54, 4, 192, 168, 42, 1, 255];
        make_server_reply(xid, mac, offered_ip, &ack_opts, &mut bad);
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::NOT_SUPPORTED)
        );
        make_server_reply(xid, mac, offered_ip, &[53, 1, 6, 255], &mut bad);
        assert_eq!(
            client.handle_dhcp_offer_or_ack(10, &bad),
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(client.state(), Dhcpv4ClientState::Selecting { attempts: 1 });

        // Transition to Requesting via valid Offer.
        client.handle_dhcp_offer_or_ack(10, &pkt).unwrap();
        assert_eq!(client.poll_tx(10, &mut frame), Some(DHCPV4_FRAME_LEN));

        // Offer in Requesting -> NOT_SUPPORTED.
        assert_eq!(
            client.handle_dhcp_offer_or_ack(20, &pkt),
            Err(Status::NOT_SUPPORTED)
        );

        // ACK missing lease_secs, zero lease_secs, missing subnet_mask, or non-contiguous mask.
        for bad_ack_opts in [
            // Missing lease_secs (51)
            &[
                53u8, 1, 5, 54, 4, 192, 168, 42, 1, 1, 4, 255, 255, 255, 0, 255,
            ][..],
            // Zero lease_secs
            &[
                53, 1, 5, 54, 4, 192, 168, 42, 1, 51, 4, 0, 0, 0, 0, 1, 4, 255, 255, 255, 0, 255,
            ][..],
            // Missing subnet_mask (1)
            &[53, 1, 5, 54, 4, 192, 168, 42, 1, 51, 4, 0, 0, 0, 60, 255][..],
            // Unspecified subnet_mask (0.0.0.0)
            &[
                53, 1, 5, 54, 4, 192, 168, 42, 1, 51, 4, 0, 0, 0, 60, 1, 4, 0, 0, 0, 0, 255,
            ][..],
            // Non-contiguous subnet_mask (255.0.255.0)
            &[
                53, 1, 5, 54, 4, 192, 168, 42, 1, 51, 4, 0, 0, 0, 60, 1, 4, 255, 0, 255, 0, 255,
            ][..],
        ] {
            make_server_reply(xid, mac, offered_ip, bad_ack_opts, &mut bad);
            assert_eq!(
                client.handle_dhcp_offer_or_ack(20, &bad),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Valid ACK with PAD byte, 300 s lease, /24 mask, two routers, and two DNS servers.
        let multi_opts = [
            0, 53, 1, 5, 54, 4, 192, 168, 42, 1, 51, 4, 0, 0, 1, 44, 1, 4, 255, 255, 255, 0, 3, 8,
            192, 168, 42, 1, 192, 168, 42, 2, 6, 8, 1, 1, 1, 1, 8, 8, 8, 8, 255,
        ];
        make_server_reply(xid, mac, offered_ip, &multi_opts, &mut bad);
        client.handle_dhcp_offer_or_ack(100, &bad).unwrap();

        let lease = client.active_lease().unwrap();
        assert_eq!(lease.assigned_ip, offered_ip);
        assert_eq!(lease.server_ip, Ipv4Addr::new(192, 168, 42, 1));
        assert_eq!(lease.subnet_mask, Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(lease.router, Some(Ipv4Addr::new(192, 168, 42, 1)));
        assert_eq!(lease.dns, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(lease.lease_secs, 300);
        assert_eq!(lease.t1_renew_ms, 150_100);
        assert_eq!(lease.t2_rebind_ms, 262_600);
        assert_eq!(lease.expires_ms, 300_100);

        // ACK in Bound state -> NOT_SUPPORTED.
        assert_eq!(
            client.handle_dhcp_offer_or_ack(200, &bad),
            Err(Status::NOT_SUPPORTED)
        );
    }

    #[test]
    fn lease_remaining_secs_uses_chunked_division_and_clamps() {
        const BASE_MS: u64 = 5_000_000_000; // > 2^32 ms
        const LEASE: Dhcpv4Lease = Dhcpv4Lease {
            assigned_ip: Ipv4Addr::new(10, 20, 30, 40),
            server_ip: Ipv4Addr::new(10, 20, 30, 1),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(Ipv4Addr::new(10, 20, 30, 1)),
            dns: Some(Ipv4Addr::new(10, 20, 30, 2)),
            lease_secs: 3_600,
            obtained_ms: BASE_MS,
            t1_renew_ms: BASE_MS + 1_800_000,
            t2_rebind_ms: BASE_MS + 3_150_000,
            expires_ms: BASE_MS + 3_600_000,
        };
        const AT_START: u32 = LEASE.remaining_secs(BASE_MS);
        const BEFORE_OBTAINED: u32 = LEASE.remaining_secs(0);
        const MID_LEASE: u32 = LEASE.remaining_secs(BASE_MS + 1_234_999);
        const AT_EXPIRY: u32 = LEASE.remaining_secs(BASE_MS + 3_600_000);
        const PAST_EXPIRY: u32 = LEASE.remaining_secs(BASE_MS + 9_999_999);

        assert_eq!(AT_START, 3_600);
        assert_eq!(BEFORE_OBTAINED, 3_600);
        assert_eq!(MID_LEASE, 2_365);
        assert_eq!(AT_EXPIRY, 0);
        assert_eq!(PAST_EXPIRY, 0);
    }

    #[test]
    fn stats_track_acquire_renew_rebind_fallback_restart_and_reset() {
        let mac = MacAddr::new([0x02, 0x33, 0x44, 0x55, 0x66, 0x77]);
        let server_ip = Ipv4Addr::new(192, 168, 70, 1);
        let offered_ip = Ipv4Addr::new(192, 168, 70, 50);
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let cfg = Dhcpv4OfferConfig::new(server_ip, offered_ip, mask, Some(server_ip), 20);

        let mut client = Dhcpv4ClientStateMachine::new(mac, 1_000);
        assert_eq!(client.stats(), Dhcpv4ClientStats::zero());
        assert_eq!(client.stats(), Dhcpv4ClientStats::default());

        let mut frame = [0u8; 512];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        // 1. Exhaust discovery -> fallback_count = 1.
        let mut now_ms = 1_000;
        for _ in 0..DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
            assert_eq!(client.poll_tx(now_ms, &mut frame), Some(DHCPV4_FRAME_LEN));
            now_ms = client.next_action_ms();
        }
        assert_eq!(client.poll_tx(now_ms, &mut frame), None);
        assert!(client.is_fallback());
        assert_eq!(client.stats().fallback_count, 1);
        assert_eq!(client.stats().leases_obtained, 0);
        // Polling again while already in ExpiredFallback does not double-count.
        assert_eq!(client.poll_tx(now_ms + 5_000, &mut frame), None);
        assert_eq!(client.stats().fallback_count, 1);

        // 2. Restart preserves stats and acquires an initial lease (leases_obtained = 1).
        now_ms += 10_000;
        client.restart(now_ms);
        assert_eq!(client.stats().fallback_count, 1);

        let disc_len = client.poll_tx(now_ms, &mut frame).unwrap();
        let disc = parse_eth_ipv4_udp(&frame[..disc_len]).unwrap();
        let offer = handle_dhcpv4_request(&cfg, disc.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(now_ms + 10, &reply[..offer.reply_len])
            .unwrap();

        let req_len = client.poll_tx(now_ms + 10, &mut frame).unwrap();
        let req = parse_eth_ipv4_udp(&frame[..req_len]).unwrap();
        let ack = handle_dhcpv4_request(&cfg, req.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(now_ms + 20, &reply[..ack.reply_len])
            .unwrap();
        assert_eq!(client.stats().leases_obtained, 1);
        assert_eq!(client.stats().renew_attempts, 0);
        assert_eq!(client.stats().rebind_attempts, 0);

        // 3. T1 renewal transmits two renewal requests, then ACK commits lease #2.
        let lease1 = client.active_lease().unwrap();
        assert_eq!(
            client.poll_tx(lease1.t1_renew_ms, &mut frame),
            Some(DHCPV4_FRAME_LEN)
        );
        assert_eq!(client.stats().renew_attempts, 1);

        let renew2_ms = client.next_action_ms();
        let renew_len = client.poll_tx(renew2_ms, &mut frame).unwrap();
        assert_eq!(client.stats().renew_attempts, 2);

        let renew_parsed = parse_eth_ipv4_udp(&frame[..renew_len]).unwrap();
        let renew_ack = handle_dhcpv4_request(&cfg, renew_parsed.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(renew2_ms + 10, &reply[..renew_ack.reply_len])
            .unwrap();
        assert_eq!(client.stats().leases_obtained, 2);

        // 4. Advance through T1 -> T2 rebind retries, then ACK commits lease #3.
        let lease2 = client.active_lease().unwrap();
        assert_eq!(
            client.poll_tx(lease2.t1_renew_ms, &mut frame),
            Some(DHCPV4_FRAME_LEN)
        );
        assert_eq!(client.stats().renew_attempts, 3);

        let rebind1_len = client.poll_tx(lease2.t2_rebind_ms, &mut frame).unwrap();
        assert_eq!(client.stats().rebind_attempts, 1);
        let rebind2_ms = client.next_action_ms();
        let rebind2_len = client.poll_tx(rebind2_ms, &mut frame).unwrap();
        assert_eq!(rebind1_len, DHCPV4_FRAME_LEN);
        assert_eq!(client.stats().rebind_attempts, 2);

        let rebind_parsed = parse_eth_ipv4_udp(&frame[..rebind2_len]).unwrap();
        let rebind_ack = handle_dhcpv4_request(&cfg, rebind_parsed.payload, &mut reply).unwrap();
        client
            .handle_dhcp_offer_or_ack(rebind2_ms + 10, &reply[..rebind_ack.reply_len])
            .unwrap();
        assert_eq!(client.stats().leases_obtained, 3);

        // 5. Lease expiry directly from Bound -> fallback_count = 2.
        let lease3 = client.active_lease().unwrap();
        assert_eq!(client.poll_tx(lease3.expires_ms, &mut frame), None);
        assert!(client.is_fallback());
        assert_eq!(client.stats().fallback_count, 2);

        // 6. reset_stats clears all counters.
        client.reset_stats();
        assert_eq!(client.stats(), Dhcpv4ClientStats::zero());
    }
}
