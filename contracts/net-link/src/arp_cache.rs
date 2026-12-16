//! Zero-allocation `#![no_std]` RFC 826 ARP neighbor cache with wrap-safe TTL aging and LRU
//! eviction.
//!
//! Tracks IPv4-to-Ethernet MAC address mappings learned from incoming ARP requests, ARP replies,
//! and gratuitous ARP frames in a fixed-capacity inline table with zero heap allocation, zero
//! floating-point arithmetic, zero 64-bit division, and zero `unsafe` code.

use crate::frame::{ETHERNET_HEADER_LEN, EthernetHeader, build_eth_arp_frame};
use crate::link_local::{ARP_PACKET_LEN, ArpOpcode, ArpPacket, ETHERTYPE_ARP};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Default ARP neighbor entry time-to-live in milliseconds (5 minutes).
pub const DEFAULT_ARP_CACHE_TTL_MS: u32 = 300_000;

/// Default maximum number of entries in an [`ArpNeighborCache`].
pub const DEFAULT_ARP_CACHE_MAX_ENTRIES: usize = 16;

/// Wire length in bytes of a complete Ethernet II + RFC 826 ARP frame (`42`).
pub const ARP_FRAME_LEN: usize = ETHERNET_HEADER_LEN + ARP_PACKET_LEN;

const fn clamp_ttl_ms(ttl_ms: u32) -> u32 {
    if ttl_ms == 0 { 1 } else { ttl_ms }
}

const fn is_valid_neighbor_ip(ip: Ipv4Addr) -> bool {
    let b = ip.octets();
    let is_unspecified = b[0] == 0 && b[1] == 0 && b[2] == 0 && b[3] == 0;
    let is_broadcast = b[0] == 0xFF && b[1] == 0xFF && b[2] == 0xFF && b[3] == 0xFF;
    let is_multicast = (b[0] & 0xF0) == 0xE0;
    !is_unspecified && !is_broadcast && !is_multicast
}

const fn is_valid_neighbor_mac(mac: MacAddr) -> bool {
    let b = mac.octets();
    let is_zero = b[0] == 0 && b[1] == 0 && b[2] == 0 && b[3] == 0 && b[4] == 0 && b[5] == 0;
    let is_multicast_or_broadcast = (b[0] & 0x01) != 0;
    !is_zero && !is_multicast_or_broadcast
}

/// Cached ARP neighbor mapping stored inline inside [`ArpNeighborCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArpNeighborEntry {
    /// Learned peer IPv4 address.
    pub ip: Ipv4Addr,
    /// Learned peer Ethernet MAC address.
    pub mac: MacAddr,
    /// Monotonic timestamp in milliseconds when this entry was first learned.
    pub learned_at_ms: u32,
    /// Monotonic timestamp in milliseconds when this peer was last observed.
    pub last_seen_ms: u32,
    /// Monotonic timestamp in milliseconds when this entry was last observed or looked up.
    pub last_used_ms: u32,
    /// Entry time-to-live in milliseconds measured from [`Self::last_seen_ms`].
    pub ttl_ms: u32,
    /// `true` when the latest update came from a gratuitous ARP packet
    /// (`sender_ip == target_ip`).
    pub is_gratuitous: bool,
}

impl ArpNeighborEntry {
    /// Zeroed placeholder entry usable for stack-allocated [`ArpNeighborCache::snapshot`] buffers
    /// in `const` and `#![no_std]` contexts.
    pub const EMPTY: Self = Self {
        ip: Ipv4Addr::UNSPECIFIED,
        mac: MacAddr::ZERO,
        learned_at_ms: 0,
        last_seen_ms: 0,
        last_used_ms: 0,
        ttl_ms: 0,
        is_gratuitous: false,
    };

    /// Returns a zeroed placeholder entry equivalent to [`Self::EMPTY`].
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Returns `true` when this entry has expired at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Entries with `ttl_ms == 0` are always treated as expired.
    pub const fn is_expired(&self, now_ms: u32) -> bool {
        self.ttl_ms == 0 || now_ms.wrapping_sub(self.last_seen_ms) >= self.ttl_ms
    }

    /// Returns the remaining time-to-live in milliseconds at wrap-safe monotonic timestamp
    /// `now_ms`, or `0` once expired.
    pub const fn remaining_ttl_ms(&self, now_ms: u32) -> u32 {
        let elapsed = now_ms.wrapping_sub(self.last_seen_ms);
        self.ttl_ms.saturating_sub(elapsed)
    }

    /// Returns the wrap-safe elapsed age in milliseconds since [`Self::last_seen_ms`] at `now_ms`.
    pub const fn age_ms(&self, now_ms: u32) -> u32 {
        now_ms.wrapping_sub(self.last_seen_ms)
    }

    /// Returns `true` when this entry is active and within the final 25% of its TTL window at
    /// wrap-safe monotonic timestamp `now_ms`.
    pub const fn is_stale(&self, now_ms: u32) -> bool {
        !self.is_expired(now_ms) && self.remaining_ttl_ms(now_ms) <= (self.ttl_ms >> 2)
    }
}

impl Default for ArpNeighborEntry {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Outcome of inserting or ingesting an ARP observation into [`ArpNeighborCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArpCacheEvent {
    /// Observation was ignored (invalid IP or MAC, ARP probe, non-ARP or malformed Ethernet
    /// frame, or zero-capacity cache).
    Ignored,
    /// New neighbor entry inserted into the cache.
    Added {
        /// Inserted peer IPv4 address.
        ip: Ipv4Addr,
        /// Inserted peer Ethernet MAC address.
        mac: MacAddr,
        /// IPv4 address of the live LRU neighbor evicted to make room, if any.
        evicted: Option<Ipv4Addr>,
    },
    /// Existing neighbor entry updated with a different Ethernet MAC address.
    Updated {
        /// Peer IPv4 address whose MAC changed.
        ip: Ipv4Addr,
        /// Previously cached Ethernet MAC address.
        old_mac: MacAddr,
        /// Newly observed Ethernet MAC address.
        new_mac: MacAddr,
    },
    /// Existing neighbor entry refreshed with the same Ethernet MAC address.
    Refreshed {
        /// Refreshed peer IPv4 address.
        ip: Ipv4Addr,
        /// Confirmed Ethernet MAC address.
        mac: MacAddr,
    },
}

/// Zero-allocation iterator yielding active (non-expired) entries in an [`ArpNeighborCache`].
#[derive(Debug, Clone)]
pub struct ArpNeighborIter<'a, const MAX_ENTRIES: usize> {
    slots: &'a [Option<ArpNeighborEntry>; MAX_ENTRIES],
    index: usize,
    now_ms: u32,
}

impl<'a, const MAX_ENTRIES: usize> Iterator for ArpNeighborIter<'a, MAX_ENTRIES> {
    type Item = &'a ArpNeighborEntry;

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < MAX_ENTRIES {
            let idx = self.index;
            self.index += 1;
            if let Some(entry) = self.slots[idx].as_ref()
                && !entry.is_expired(self.now_ms)
            {
                return Some(entry);
            }
        }
        None
    }
}

impl<const MAX_ENTRIES: usize> core::iter::FusedIterator for ArpNeighborIter<'_, MAX_ENTRIES> {}

/// Fixed-capacity zero-allocation RFC 826 ARP neighbor cache.
///
/// Tracks up to `MAX_ENTRIES` IPv4-to-MAC mappings inline, ages entries against a caller-supplied
/// wrap-safe 32-bit monotonic millisecond clock, reuses expired slots before evicting live
/// entries, and evicts the least-recently-used live entry when full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArpNeighborCache<const MAX_ENTRIES: usize> {
    slots: [Option<ArpNeighborEntry>; MAX_ENTRIES],
    default_ttl_ms: u32,
}

impl<const MAX_ENTRIES: usize> ArpNeighborCache<MAX_ENTRIES> {
    /// Creates an empty neighbor cache using [`DEFAULT_ARP_CACHE_TTL_MS`].
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_ENTRIES],
            default_ttl_ms: DEFAULT_ARP_CACHE_TTL_MS,
        }
    }

    /// Creates an empty neighbor cache with a custom default TTL in milliseconds.
    ///
    /// A `ttl_ms` of `0` is clamped to `1` ms so newly learned entries remain valid for at least
    /// one millisecond tick.
    pub const fn with_ttl_ms(ttl_ms: u32) -> Self {
        Self {
            slots: [None; MAX_ENTRIES],
            default_ttl_ms: clamp_ttl_ms(ttl_ms),
        }
    }

    /// Returns the fixed maximum number of neighbor slots (`MAX_ENTRIES`).
    pub const fn capacity(&self) -> usize {
        MAX_ENTRIES
    }

    /// Returns the default TTL in milliseconds applied to newly learned or refreshed entries.
    pub const fn default_ttl_ms(&self) -> u32 {
        self.default_ttl_ms
    }

    /// Sets the default TTL in milliseconds applied to subsequent entries.
    ///
    /// A `ttl_ms` of `0` is clamped to `1` ms.
    pub fn set_default_ttl_ms(&mut self, ttl_ms: u32) {
        self.default_ttl_ms = clamp_ttl_ms(ttl_ms);
    }

    /// Returns the number of currently occupied slots (including entries not yet pruned).
    pub fn len(&self) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if slot.is_some() {
                count += 1;
            }
        }
        count
    }

    /// Returns `true` when no slots are currently occupied.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the number of active (non-expired) entries at wrap-safe monotonic timestamp
    /// `now_ms`.
    pub fn active_len(&self, now_ms: u32) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if let Some(entry) = slot
                && !entry.is_expired(now_ms)
            {
                count += 1;
            }
        }
        count
    }

    /// Counts `(active, stale, expired)` occupied slots at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// `stale` is the subset of `active` entries where [`ArpNeighborEntry::is_stale`] is `true`.
    pub fn count_states(&self, now_ms: u32) -> (usize, usize, usize) {
        let mut active = 0usize;
        let mut stale = 0usize;
        let mut expired = 0usize;
        for entry in self.slots.iter().flatten() {
            if entry.is_expired(now_ms) {
                expired += 1;
            } else {
                active += 1;
                if entry.is_stale(now_ms) {
                    stale += 1;
                }
            }
        }
        (active, stale, expired)
    }

    /// Returns the active (non-expired) entry with the smallest wrap-safe
    /// [`ArpNeighborEntry::age_ms`] at `now_ms`.
    ///
    /// Ties favor the lowest slot index deterministically.
    pub fn latest_active(&self, now_ms: u32) -> Option<&ArpNeighborEntry> {
        let mut best: Option<(&ArpNeighborEntry, u32)> = None;
        for slot in &self.slots {
            if let Some(entry) = slot.as_ref()
                && !entry.is_expired(now_ms)
            {
                let age = entry.age_ms(now_ms);
                match best {
                    None => best = Some((entry, age)),
                    Some((_, best_age)) if age < best_age => best = Some((entry, age)),
                    _ => {}
                }
            }
        }
        best.map(|(entry, _)| entry)
    }

    /// Removes every entry from the cache.
    pub fn clear(&mut self) {
        self.slots = [None; MAX_ENTRIES];
    }

    /// Clears all slots whose entry has expired at `now_ms` and returns the number removed.
    pub fn prune_expired(&mut self, now_ms: u32) -> usize {
        let mut removed = 0usize;
        for slot in &mut self.slots {
            if let Some(entry) = slot
                && entry.is_expired(now_ms)
            {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    /// Inserts or refreshes a neighbor entry using [`Self::default_ttl_ms`].
    ///
    /// Ignores invalid IPv4 addresses (`0.0.0.0`, `255.255.255.255`, `224.0.0.0/4`), invalid MAC
    /// addresses (`00:00:00:00:00:00`, `ff:ff:ff:ff:ff:ff`, multicast), and zero-capacity caches.
    pub fn upsert(
        &mut self,
        ip: Ipv4Addr,
        mac: MacAddr,
        now_ms: u32,
        is_gratuitous: bool,
    ) -> ArpCacheEvent {
        self.upsert_with_ttl(ip, mac, now_ms, self.default_ttl_ms, is_gratuitous)
    }

    /// Inserts or refreshes a neighbor entry with an explicit `ttl_ms` (`0` is clamped to `1` ms).
    ///
    /// Prunes expired entries first so stale slots are reused before any live entry is evicted.
    /// When all slots hold live entries, evicts the least-recently-used entry (largest
    /// `now_ms.wrapping_sub(last_used_ms)`, tie-breaking by oldest `last_seen_ms` and then lowest
    /// slot index).
    pub fn upsert_with_ttl(
        &mut self,
        ip: Ipv4Addr,
        mac: MacAddr,
        now_ms: u32,
        ttl_ms: u32,
        is_gratuitous: bool,
    ) -> ArpCacheEvent {
        if MAX_ENTRIES == 0 || !is_valid_neighbor_ip(ip) || !is_valid_neighbor_mac(mac) {
            return ArpCacheEvent::Ignored;
        }

        let ttl_ms = clamp_ttl_ms(ttl_ms);
        self.prune_expired(now_ms);

        for slot in &mut self.slots {
            if let Some(entry) = slot
                && entry.ip == ip
            {
                let old_mac = entry.mac;
                entry.mac = mac;
                entry.last_seen_ms = now_ms;
                entry.last_used_ms = now_ms;
                entry.ttl_ms = ttl_ms;
                entry.is_gratuitous = is_gratuitous;
                return if old_mac == mac {
                    ArpCacheEvent::Refreshed { ip, mac }
                } else {
                    ArpCacheEvent::Updated {
                        ip,
                        old_mac,
                        new_mac: mac,
                    }
                };
            }
        }

        let new_entry = ArpNeighborEntry {
            ip,
            mac,
            learned_at_ms: now_ms,
            last_seen_ms: now_ms,
            last_used_ms: now_ms,
            ttl_ms,
            is_gratuitous,
        };

        for slot in &mut self.slots {
            if slot.is_none() {
                *slot = Some(new_entry);
                return ArpCacheEvent::Added {
                    ip,
                    mac,
                    evicted: None,
                };
            }
        }

        let mut victim_idx = 0usize;
        let mut victim_used_age = 0u32;
        let mut victim_seen_age = 0u32;
        let mut have_victim = false;

        for (idx, slot) in self.slots.iter().enumerate() {
            if let Some(entry) = slot {
                let used_age = now_ms.wrapping_sub(entry.last_used_ms);
                let seen_age = now_ms.wrapping_sub(entry.last_seen_ms);
                let is_older = !have_victim
                    || used_age > victim_used_age
                    || (used_age == victim_used_age && seen_age > victim_seen_age);
                if is_older {
                    victim_idx = idx;
                    victim_used_age = used_age;
                    victim_seen_age = seen_age;
                    have_victim = true;
                }
            }
        }

        if let Some(victim_slot) = self.slots.get_mut(victim_idx) {
            let evicted_ip = victim_slot.map(|entry| entry.ip);
            *victim_slot = Some(new_entry);
            return ArpCacheEvent::Added {
                ip,
                mac,
                evicted: evicted_ip,
            };
        }

        ArpCacheEvent::Ignored
    }

    /// Resolves `ip` to its cached Ethernet MAC address at `now_ms`.
    ///
    /// Refreshes [`ArpNeighborEntry::last_used_ms`] on a live hit. If the matching entry has
    /// expired, clears its slot and returns `None`.
    pub fn lookup(&mut self, ip: Ipv4Addr, now_ms: u32) -> Option<MacAddr> {
        for slot in &mut self.slots {
            if let Some(entry) = slot
                && entry.ip == ip
            {
                if entry.is_expired(now_ms) {
                    *slot = None;
                    return None;
                }
                entry.last_used_ms = now_ms;
                return Some(entry.mac);
            }
        }
        None
    }

    /// Read-only lookup returning a copy of the active neighbor entry for `ip` at `now_ms`
    /// without mutating [`ArpNeighborEntry::last_used_ms`].
    pub fn peek(&self, ip: Ipv4Addr, now_ms: u32) -> Option<ArpNeighborEntry> {
        for slot in &self.slots {
            if let Some(entry) = slot
                && entry.ip == ip
            {
                if entry.is_expired(now_ms) {
                    return None;
                }
                return Some(*entry);
            }
        }
        None
    }

    /// Removes the cached entry for `ip`, if present, and returns it.
    pub fn remove(&mut self, ip: Ipv4Addr) -> Option<ArpNeighborEntry> {
        for slot in &mut self.slots {
            if let Some(entry) = slot
                && entry.ip == ip
            {
                return slot.take();
            }
        }
        None
    }

    /// Learns `(packet.sender_ip, packet.sender_mac)` from a parsed RFC 826 [`ArpPacket`].
    ///
    /// Accepts both [`ArpOpcode::Request`] and [`ArpOpcode::Reply`], marks gratuitous ARP packets
    /// (`sender_ip == target_ip`), and ignores ARP probes (`sender_ip == 0.0.0.0`) and invalid
    /// sender addresses.
    pub fn ingest_arp_packet(&mut self, packet: &ArpPacket, now_ms: u32) -> ArpCacheEvent {
        match packet.opcode {
            ArpOpcode::Request | ArpOpcode::Reply => {
                let is_gratuitous = packet.sender_ip == packet.target_ip;
                self.upsert(packet.sender_ip, packet.sender_mac, now_ms, is_gratuitous)
            }
        }
    }

    /// Parses an untrusted Ethernet II frame and learns its ARP sender mapping when
    /// `ethertype == ETHERTYPE_ARP`.
    ///
    /// Non-ARP, truncated, or malformed frames return [`ArpCacheEvent::Ignored`].
    pub fn ingest_ethernet_frame(&mut self, frame: &[u8], now_ms: u32) -> ArpCacheEvent {
        let Ok((eth, payload)) = EthernetHeader::parse(frame) else {
            return ArpCacheEvent::Ignored;
        };
        if eth.ethertype != ETHERTYPE_ARP {
            return ArpCacheEvent::Ignored;
        }
        let Ok(packet) = ArpPacket::parse(payload) else {
            return ArpCacheEvent::Ignored;
        };
        self.ingest_arp_packet(&packet, now_ms)
    }

    /// Returns a zero-allocation iterator over every active (non-expired) entry at `now_ms`.
    pub fn iter(&self, now_ms: u32) -> ArpNeighborIter<'_, MAX_ENTRIES> {
        ArpNeighborIter {
            slots: &self.slots,
            index: 0,
            now_ms,
        }
    }

    /// Copies up to `out.len()` active (non-expired) entries at `now_ms` into `out` and returns
    /// the number written.
    pub fn snapshot(&self, now_ms: u32, out: &mut [ArpNeighborEntry]) -> usize {
        let mut written = 0usize;
        for entry in self.iter(now_ms) {
            if written >= out.len() {
                break;
            }
            out[written] = *entry;
            written += 1;
        }
        written
    }
}

impl<const MAX_ENTRIES: usize> Default for ArpNeighborCache<MAX_ENTRIES> {
    fn default() -> Self {
        Self::new()
    }
}

/// Encodes a 42-byte broadcast Ethernet II + RFC 826 ARP request frame resolving `target_ip` into
/// `out`.
///
/// Writes a 14-byte Ethernet II header (`dst_mac = MacAddr::BROADCAST`, `src_mac`,
/// `ethertype = ETHERTYPE_ARP`) followed by a 28-byte ARP request (`opcode = Request`,
/// `sender_mac = src_mac`, `sender_ip = src_ip`, `target_mac = MacAddr::ZERO`, `target_ip`).
/// Returns `Ok(ARP_FRAME_LEN)` (`42`) on success, or `Err(Status::BUFFER_TOO_SMALL)` when
/// `out.len() < ARP_FRAME_LEN`.
pub fn build_arp_request_frame(
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    target_ip: Ipv4Addr,
    out: &mut [u8],
) -> Result<usize> {
    if out.len() < ARP_FRAME_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    let pkt = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: src_mac,
        sender_ip: src_ip,
        target_mac: MacAddr::ZERO,
        target_ip,
    };
    build_eth_arp_frame(src_mac, MacAddr::BROADCAST, &pkt, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::ETHERTYPE_IPV4;

    const MAC_A: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    const MAC_B: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x02]);
    const MAC_C: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x03]);
    const MAC_D: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x04]);

    const IP_A: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 1);
    const IP_B: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 2);
    const IP_C: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 3);
    const IP_D: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 4);

    #[test]
    fn constants_and_const_constructors() {
        let default_ttl = DEFAULT_ARP_CACHE_TTL_MS;
        let default_cap = DEFAULT_ARP_CACHE_MAX_ENTRIES;
        let frame_len = ARP_FRAME_LEN;
        assert_eq!(default_ttl, 300_000);
        assert_eq!(default_cap, 16);
        assert_eq!(frame_len, 42);
        assert_eq!(frame_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);

        const CONST_DEFAULT: ArpNeighborCache<DEFAULT_ARP_CACHE_MAX_ENTRIES> =
            ArpNeighborCache::new();
        const CONST_CLAMPED: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(0);
        const CONST_CUSTOM: ArpNeighborCache<8> = ArpNeighborCache::with_ttl_ms(12_345);
        const CONST_EMPTY_ENTRY: ArpNeighborEntry = ArpNeighborEntry::empty();
        const CONST_DEFAULT_CAP: usize = CONST_DEFAULT.capacity();
        const CONST_DEFAULT_TTL: u32 = CONST_DEFAULT.default_ttl_ms();
        const CONST_CLAMPED_TTL: u32 = CONST_CLAMPED.default_ttl_ms();
        const CONST_CUSTOM_TTL: u32 = CONST_CUSTOM.default_ttl_ms();
        const CONST_EMPTY_EXPIRED: bool = CONST_EMPTY_ENTRY.is_expired(0);
        const CONST_EMPTY_REMAINING: u32 = CONST_EMPTY_ENTRY.remaining_ttl_ms(0);

        let default_cap_val = CONST_DEFAULT_CAP;
        let default_ttl_val = CONST_DEFAULT_TTL;
        let clamped_ttl_val = CONST_CLAMPED_TTL;
        let custom_ttl_val = CONST_CUSTOM_TTL;
        let empty_expired = CONST_EMPTY_EXPIRED;
        let empty_remaining = CONST_EMPTY_REMAINING;

        assert_eq!(default_cap_val, 16);
        assert_eq!(default_ttl_val, 300_000);
        assert_eq!(CONST_CLAMPED.capacity(), 4);
        assert_eq!(clamped_ttl_val, 1);
        assert_eq!(CONST_CUSTOM.capacity(), 8);
        assert_eq!(custom_ttl_val, 12_345);
        assert_eq!(CONST_EMPTY_ENTRY, ArpNeighborEntry::EMPTY);
        assert_eq!(ArpNeighborEntry::default(), ArpNeighborEntry::EMPTY);
        assert!(empty_expired);
        assert_eq!(empty_remaining, 0);

        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::default();
        assert_eq!(cache.default_ttl_ms(), DEFAULT_ARP_CACHE_TTL_MS);
        cache.set_default_ttl_ms(0);
        assert_eq!(cache.default_ttl_ms(), 1);
        cache.set_default_ttl_ms(60_000);
        assert_eq!(cache.default_ttl_ms(), 60_000);
    }

    #[test]
    fn upsert_lookup_peek_remove_and_clear() {
        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(10_000);
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.active_len(100), 0);
        assert_eq!(cache.lookup(IP_A, 100), None);
        assert_eq!(cache.peek(IP_A, 100), None);
        assert_eq!(cache.remove(IP_A), None);

        assert_eq!(
            cache.upsert(IP_A, MAC_A, 100, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        assert!(!cache.is_empty());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.active_len(100), 1);

        // `peek` reads the entry without mutating `last_used_ms`.
        let peeked = cache.peek(IP_A, 250).unwrap();
        assert_eq!(peeked.ip, IP_A);
        assert_eq!(peeked.mac, MAC_A);
        assert_eq!(peeked.learned_at_ms, 100);
        assert_eq!(peeked.last_seen_ms, 100);
        assert_eq!(peeked.last_used_ms, 100);
        assert_eq!(peeked.ttl_ms, 10_000);
        assert!(!peeked.is_gratuitous);

        // `lookup` returns the MAC and advances `last_used_ms`.
        assert_eq!(cache.lookup(IP_A, 350), Some(MAC_A));
        let after_lookup = cache.peek(IP_A, 400).unwrap();
        assert_eq!(after_lookup.last_seen_ms, 100);
        assert_eq!(after_lookup.last_used_ms, 350);

        // `remove` deletes and returns the entry.
        let removed = cache.remove(IP_A).unwrap();
        assert_eq!(removed.ip, IP_A);
        assert_eq!(removed.mac, MAC_A);
        assert_eq!(cache.remove(IP_A), None);
        assert!(cache.is_empty());

        // `clear` empties all slots.
        assert_eq!(
            cache.upsert(IP_A, MAC_A, 500, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        assert_eq!(
            cache.upsert(IP_B, MAC_B, 510, true),
            ArpCacheEvent::Added {
                ip: IP_B,
                mac: MAC_B,
                evicted: None,
            }
        );
        assert_eq!(cache.len(), 2);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.active_len(520), 0);
    }

    #[test]
    fn mac_change_updates_and_same_mac_refreshes() {
        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(5_000);

        assert_eq!(
            cache.upsert(IP_A, MAC_A, 1_000, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );

        // Same MAC refreshes timestamps, TTL, and gratuitous flag while preserving `learned_at_ms`.
        assert_eq!(
            cache.upsert_with_ttl(IP_A, MAC_A, 2_000, 8_000, true),
            ArpCacheEvent::Refreshed {
                ip: IP_A,
                mac: MAC_A,
            }
        );
        let refreshed = cache.peek(IP_A, 2_000).unwrap();
        assert_eq!(refreshed.learned_at_ms, 1_000);
        assert_eq!(refreshed.last_seen_ms, 2_000);
        assert_eq!(refreshed.last_used_ms, 2_000);
        assert_eq!(refreshed.ttl_ms, 8_000);
        assert!(refreshed.is_gratuitous);

        // Different MAC emits `Updated` with old and new MACs and preserves `learned_at_ms`.
        assert_eq!(
            cache.upsert(IP_A, MAC_B, 3_000, false),
            ArpCacheEvent::Updated {
                ip: IP_A,
                old_mac: MAC_A,
                new_mac: MAC_B,
            }
        );
        let updated = cache.peek(IP_A, 3_000).unwrap();
        assert_eq!(updated.learned_at_ms, 1_000);
        assert_eq!(updated.mac, MAC_B);
        assert_eq!(updated.last_seen_ms, 3_000);
        assert_eq!(updated.last_used_ms, 3_000);
        assert_eq!(updated.ttl_ms, 5_000);
        assert!(!updated.is_gratuitous);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn wrap_safe_monotonic_ttl_aging_and_prune() {
        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(50);
        let start = u32::MAX - 20;

        assert_eq!(
            cache.upsert(IP_A, MAC_A, start, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );

        // Check exact remaining TTL across the u32::MAX -> 0 wrap boundary.
        let entry = cache.peek(IP_A, start).unwrap();
        assert!(!entry.is_expired(start));
        assert_eq!(entry.remaining_ttl_ms(start), 50);

        assert!(!entry.is_expired(u32::MAX));
        assert_eq!(entry.remaining_ttl_ms(u32::MAX), 30);

        assert!(!entry.is_expired(0));
        assert_eq!(entry.remaining_ttl_ms(0), 29);

        assert!(!entry.is_expired(28));
        assert_eq!(entry.remaining_ttl_ms(28), 1);

        // At elapsed == 50 (`now_ms == 29`), entry is expired.
        assert!(entry.is_expired(29));
        assert_eq!(entry.remaining_ttl_ms(29), 0);
        assert!(entry.is_expired(500));
        assert_eq!(entry.remaining_ttl_ms(500), 0);

        // `peek` hides expired entry without mutating slot occupancy.
        assert_eq!(cache.peek(IP_A, 29), None);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.active_len(29), 0);

        // `lookup` clears the expired slot and returns None.
        assert_eq!(cache.lookup(IP_A, 29), None);
        assert_eq!(cache.len(), 0);

        // `prune_expired` removes only expired entries across wraparound.
        assert_eq!(
            cache.upsert_with_ttl(IP_A, MAC_A, u32::MAX - 10, 20, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        assert_eq!(
            cache.upsert_with_ttl(IP_B, MAC_B, u32::MAX - 5, 100, false),
            ArpCacheEvent::Added {
                ip: IP_B,
                mac: MAC_B,
                evicted: None,
            }
        );
        // At now_ms = 9: IP_A elapsed = 20 (expired), IP_B elapsed = 15 (active).
        assert_eq!(cache.prune_expired(9), 1);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.lookup(IP_A, 9), None);
        assert_eq!(cache.lookup(IP_B, 9), Some(MAC_B));

        // Explicit zero-TTL entry is always treated as expired.
        let zero_ttl = ArpNeighborEntry {
            ip: IP_A,
            mac: MAC_A,
            learned_at_ms: 42,
            last_seen_ms: 42,
            last_used_ms: 42,
            ttl_ms: 0,
            is_gratuitous: false,
        };
        assert!(zero_ttl.is_expired(42));
        assert_eq!(zero_ttl.remaining_ttl_ms(42), 0);
    }

    #[test]
    fn lru_eviction_and_lookup_recency() {
        let mut cache: ArpNeighborCache<3> = ArpNeighborCache::with_ttl_ms(60_000);

        assert_eq!(
            cache.upsert(IP_A, MAC_A, 100, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        assert_eq!(
            cache.upsert(IP_B, MAC_B, 200, false),
            ArpCacheEvent::Added {
                ip: IP_B,
                mac: MAC_B,
                evicted: None,
            }
        );
        assert_eq!(
            cache.upsert(IP_C, MAC_C, 300, false),
            ArpCacheEvent::Added {
                ip: IP_C,
                mac: MAC_C,
                evicted: None,
            }
        );

        // Look up IP_A so it becomes most-recently-used; IP_B is now LRU.
        assert_eq!(cache.lookup(IP_A, 400), Some(MAC_A));
        // Peeking IP_B must not refresh its LRU timestamp.
        assert!(cache.peek(IP_B, 450).is_some());

        assert_eq!(
            cache.upsert(IP_D, MAC_D, 500, false),
            ArpCacheEvent::Added {
                ip: IP_D,
                mac: MAC_D,
                evicted: Some(IP_B),
            }
        );
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.peek(IP_B, 500), None);
        assert_eq!(cache.lookup(IP_A, 500), Some(MAC_A));
        assert_eq!(cache.lookup(IP_C, 500), Some(MAC_C));
        assert_eq!(cache.lookup(IP_D, 500), Some(MAC_D));

        // Tie-breaking: equal `last_used_ms` evicts oldest `last_seen_ms`; equal both evicts
        // lowest slot index.
        let mut tie_cache: ArpNeighborCache<2> = ArpNeighborCache::with_ttl_ms(60_000);
        let _ = tie_cache.upsert(IP_A, MAC_A, 100, false);
        let _ = tie_cache.upsert(IP_B, MAC_B, 200, false);
        // Both are looked up at t=300 -> same `last_used_ms`, but IP_A has older `last_seen_ms`.
        assert_eq!(tie_cache.lookup(IP_A, 300), Some(MAC_A));
        assert_eq!(tie_cache.lookup(IP_B, 300), Some(MAC_B));
        assert_eq!(
            tie_cache.upsert(IP_C, MAC_C, 350, false),
            ArpCacheEvent::Added {
                ip: IP_C,
                mac: MAC_C,
                evicted: Some(IP_A),
            }
        );

        // Identical timestamps on both slots -> lowest slot index (slot 0, IP_A) is evicted.
        let mut slot_tie: ArpNeighborCache<2> = ArpNeighborCache::with_ttl_ms(60_000);
        let _ = slot_tie.upsert(IP_A, MAC_A, 500, false);
        let _ = slot_tie.upsert(IP_B, MAC_B, 500, false);
        assert_eq!(
            slot_tie.upsert(IP_C, MAC_C, 500, false),
            ArpCacheEvent::Added {
                ip: IP_C,
                mac: MAC_C,
                evicted: Some(IP_A),
            }
        );

        // Wrap-safe LRU ordering across u32::MAX.
        let mut wrap_lru: ArpNeighborCache<2> = ArpNeighborCache::with_ttl_ms(60_000);
        let _ = wrap_lru.upsert(IP_A, MAC_A, u32::MAX - 50, false);
        let _ = wrap_lru.upsert(IP_B, MAC_B, u32::MAX - 10, false);
        assert_eq!(
            wrap_lru.upsert(IP_C, MAC_C, 10, false),
            ArpCacheEvent::Added {
                ip: IP_C,
                mac: MAC_C,
                evicted: Some(IP_A),
            }
        );
    }

    #[test]
    fn expired_slot_reused_before_live_eviction() {
        let mut cache: ArpNeighborCache<2> = ArpNeighborCache::with_ttl_ms(10_000);

        assert_eq!(
            cache.upsert_with_ttl(IP_A, MAC_A, 1_000, 100, false),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        assert_eq!(
            cache.upsert_with_ttl(IP_B, MAC_B, 1_050, 10_000, false),
            ArpCacheEvent::Added {
                ip: IP_B,
                mac: MAC_B,
                evicted: None,
            }
        );

        // At t=1_200, IP_A has expired while IP_B is still live. Inserting IP_C must reuse
        // IP_A's expired slot with `evicted: None` and leave IP_B intact.
        assert_eq!(
            cache.upsert(IP_C, MAC_C, 1_200, false),
            ArpCacheEvent::Added {
                ip: IP_C,
                mac: MAC_C,
                evicted: None,
            }
        );
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.peek(IP_A, 1_200), None);
        assert_eq!(cache.lookup(IP_B, 1_200), Some(MAC_B));
        assert_eq!(cache.lookup(IP_C, 1_200), Some(MAC_C));

        // Re-inserting an IP after it expired is reported as `Added` with fresh `learned_at_ms`.
        assert_eq!(
            cache.upsert(IP_B, MAC_B, 25_000, false),
            ArpCacheEvent::Added {
                ip: IP_B,
                mac: MAC_B,
                evicted: None,
            }
        );
        let readded = cache.peek(IP_B, 25_000).unwrap();
        assert_eq!(readded.learned_at_ms, 25_000);
    }

    #[test]
    fn zero_capacity_cache() {
        let mut cache: ArpNeighborCache<0> = ArpNeighborCache::new();
        assert_eq!(cache.capacity(), 0);
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
        assert_eq!(cache.active_len(0), 0);
        assert_eq!(cache.upsert(IP_A, MAC_A, 10, false), ArpCacheEvent::Ignored);
        assert_eq!(cache.lookup(IP_A, 10), None);
        assert_eq!(cache.peek(IP_A, 10), None);
        assert_eq!(cache.remove(IP_A), None);
        assert_eq!(cache.prune_expired(10), 0);
        assert_eq!(cache.iter(10).next(), None);

        let mut snap = [ArpNeighborEntry::EMPTY; 2];
        assert_eq!(cache.snapshot(10, &mut snap), 0);

        let pkt = ArpPacket::announce(MAC_A, IP_A);
        assert_eq!(cache.ingest_arp_packet(&pkt, 10), ArpCacheEvent::Ignored);

        let mut frame = [0u8; ARP_FRAME_LEN];
        let len = build_arp_request_frame(MAC_A, IP_A, IP_B, &mut frame).unwrap();
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..len], 10),
            ArpCacheEvent::Ignored
        );
    }

    #[test]
    fn ingest_arp_packet_and_ethernet_frame() {
        let mut cache: ArpNeighborCache<8> = ArpNeighborCache::with_ttl_ms(30_000);

        // 1. Standard ARP request -> learned with is_gratuitous = false.
        let req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: MAC_A,
            sender_ip: IP_A,
            target_mac: MacAddr::ZERO,
            target_ip: IP_B,
        };
        assert_eq!(
            cache.ingest_arp_packet(&req, 1_000),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        assert!(!cache.peek(IP_A, 1_000).unwrap().is_gratuitous);

        // 2. Standard ARP reply -> learned with is_gratuitous = false.
        let reply = ArpPacket::reply(MAC_B, IP_B, MAC_A, IP_A);
        assert_eq!(
            cache.ingest_arp_packet(&reply, 1_100),
            ArpCacheEvent::Added {
                ip: IP_B,
                mac: MAC_B,
                evicted: None,
            }
        );
        assert!(!cache.peek(IP_B, 1_100).unwrap().is_gratuitous);

        // 3. Gratuitous ARP announcement (Request with sender_ip == target_ip).
        let garp_req = ArpPacket::announce(MAC_C, IP_C);
        assert_eq!(
            cache.ingest_arp_packet(&garp_req, 1_200),
            ArpCacheEvent::Added {
                ip: IP_C,
                mac: MAC_C,
                evicted: None,
            }
        );
        assert!(cache.peek(IP_C, 1_200).unwrap().is_gratuitous);

        // 4. Gratuitous ARP reply (Reply with sender_ip == target_ip) updating MAC.
        let garp_reply = ArpPacket::reply(MAC_D, IP_C, MacAddr::BROADCAST, IP_C);
        assert_eq!(
            cache.ingest_arp_packet(&garp_reply, 1_300),
            ArpCacheEvent::Updated {
                ip: IP_C,
                old_mac: MAC_C,
                new_mac: MAC_D,
            }
        );
        assert!(cache.peek(IP_C, 1_300).unwrap().is_gratuitous);

        // 5. ARP probe (sender_ip == 0.0.0.0) must be ignored.
        let probe = ArpPacket::probe(MAC_D, IP_D);
        assert_eq!(
            cache.ingest_arp_packet(&probe, 1_400),
            ArpCacheEvent::Ignored
        );
        assert_eq!(cache.peek(IP_D, 1_400), None);

        // 6. Invalid sender IPs (unspecified, broadcast, multicast) and MACs (zero, broadcast,
        //    multicast) must be ignored.
        let invalid_ips = [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(255, 255, 255, 255),
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(224, 0, 0, 251),
            Ipv4Addr::new(239, 255, 255, 255),
        ];
        for bad_ip in invalid_ips {
            assert_eq!(
                cache.upsert(bad_ip, MAC_A, 1_500, false),
                ArpCacheEvent::Ignored
            );
        }

        let invalid_macs = [
            MacAddr::ZERO,
            MacAddr::BROADCAST,
            MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]),
            MacAddr::new([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]),
        ];
        for bad_mac in invalid_macs {
            assert_eq!(
                cache.upsert(IP_D, bad_mac, 1_500, false),
                ArpCacheEvent::Ignored
            );
        }

        // 7. Ethernet frame ingestion (valid, padded, non-ARP, truncated, malformed ARP).
        let mut frame = [0u8; 60];
        let written = build_eth_arp_frame(
            MAC_D,
            MacAddr::BROADCAST,
            &ArpPacket::announce(MAC_D, IP_D),
            &mut frame,
        )
        .unwrap();
        assert_eq!(written, ARP_FRAME_LEN);
        // 60-byte padded frame is accepted.
        assert_eq!(
            cache.ingest_ethernet_frame(&frame, 1_600),
            ArpCacheEvent::Added {
                ip: IP_D,
                mac: MAC_D,
                evicted: None,
            }
        );
        assert!(cache.peek(IP_D, 1_600).unwrap().is_gratuitous);

        // Truncated Ethernet header (< 14 bytes) and truncated ARP payload (< 42 bytes).
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..10], 1_700),
            ArpCacheEvent::Ignored
        );
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..ARP_FRAME_LEN - 1], 1_700),
            ArpCacheEvent::Ignored
        );

        // Non-ARP EtherType (IPv4) is ignored.
        let mut ipv4_eth = frame;
        ipv4_eth[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(
            cache.ingest_ethernet_frame(&ipv4_eth, 1_700),
            ArpCacheEvent::Ignored
        );

        // Malformed ARP opcode (99) is ignored.
        let mut bad_opcode = frame;
        bad_opcode[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
            .copy_from_slice(&99u16.to_be_bytes());
        assert_eq!(
            cache.ingest_ethernet_frame(&bad_opcode, 1_700),
            ArpCacheEvent::Ignored
        );
    }

    #[test]
    fn build_arp_request_frame_roundtrip_and_errors() {
        let mut tiny = [0u8; ARP_FRAME_LEN - 1];
        assert_eq!(
            build_arp_request_frame(MAC_A, IP_A, IP_B, &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            build_arp_request_frame(MAC_A, IP_A, IP_B, &mut []),
            Err(Status::BUFFER_TOO_SMALL)
        );

        let mut buf = [0xAAu8; 64];
        let written = build_arp_request_frame(MAC_A, IP_A, IP_B, &mut buf).unwrap();
        assert_eq!(written, ARP_FRAME_LEN);

        let (eth, payload) = EthernetHeader::parse(&buf[..written]).unwrap();
        assert_eq!(eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(eth.src_mac, MAC_A);
        assert_eq!(eth.ethertype, ETHERTYPE_ARP);

        let pkt = ArpPacket::parse(payload).unwrap();
        assert_eq!(
            pkt,
            ArpPacket {
                opcode: ArpOpcode::Request,
                sender_mac: MAC_A,
                sender_ip: IP_A,
                target_mac: MacAddr::ZERO,
                target_ip: IP_B,
            }
        );

        // Round-trip through `ingest_ethernet_frame`.
        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::new();
        assert_eq!(
            cache.ingest_ethernet_frame(&buf[..written], 5_000),
            ArpCacheEvent::Added {
                ip: IP_A,
                mac: MAC_A,
                evicted: None,
            }
        );
        let learned = cache.peek(IP_A, 5_000).unwrap();
        assert_eq!(learned.mac, MAC_A);
        assert!(!learned.is_gratuitous);
    }

    #[test]
    fn iter_and_snapshot() {
        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(10_000);
        let _ = cache.upsert_with_ttl(IP_A, MAC_A, 1_000, 10_000, false);
        let _ = cache.upsert_with_ttl(IP_B, MAC_B, 1_000, 500, false);
        let _ = cache.upsert_with_ttl(IP_C, MAC_C, 1_000, 10_000, true);

        // At t=2_000, IP_B has expired while IP_A and IP_C remain active.
        let mut it = cache.iter(2_000);
        let first = *it.next().unwrap();
        let second = *it.next().unwrap();
        assert_eq!(it.next(), None);
        assert_eq!(it.next(), None); // FusedIterator
        assert_eq!(first.ip, IP_A);
        assert_eq!(first.mac, MAC_A);
        assert_eq!(second.ip, IP_C);
        assert_eq!(second.mac, MAC_C);
        assert!(second.is_gratuitous);

        let mut full = [ArpNeighborEntry::EMPTY; 4];
        let count = cache.snapshot(2_000, &mut full);
        assert_eq!(count, 2);
        assert_eq!(full[0], first);
        assert_eq!(full[1], second);

        // Smaller output buffer truncates cleanly without panicking.
        let mut partial = [ArpNeighborEntry::EMPTY; 1];
        assert_eq!(cache.snapshot(2_000, &mut partial), 1);
        assert_eq!(partial[0], first);

        assert_eq!(cache.snapshot(2_000, &mut []), 0);
    }

    #[test]
    fn entry_age_and_stale_classification_including_wraparound() {
        const ENTRY: ArpNeighborEntry = ArpNeighborEntry {
            ip: IP_A,
            mac: MAC_A,
            learned_at_ms: 1_000,
            last_seen_ms: 1_000,
            last_used_ms: 1_000,
            ttl_ms: 1_000,
            is_gratuitous: false,
        };
        const CONST_AGE: u32 = ENTRY.age_ms(1_750);
        const CONST_STALE: bool = ENTRY.is_stale(1_750);
        let const_age = CONST_AGE;
        let const_stale = CONST_STALE;
        assert_eq!(const_age, 750);
        assert!(const_stale);

        // Fresh before 75% elapsed (remaining > 250 ms).
        assert_eq!(ENTRY.age_ms(1_000), 0);
        assert!(!ENTRY.is_stale(1_000));
        assert_eq!(ENTRY.age_ms(1_749), 749);
        assert!(!ENTRY.is_stale(1_749));

        // Stale at final 25% of TTL (remaining <= 250 ms and not expired).
        assert!(ENTRY.is_stale(1_750));
        assert!(ENTRY.is_stale(1_999));

        // Expired at elapsed >= ttl_ms is not stale.
        assert!(ENTRY.is_expired(2_000));
        assert!(!ENTRY.is_stale(2_000));

        // Zero-TTL entry is expired and never stale.
        assert!(!ArpNeighborEntry::EMPTY.is_stale(0));
        assert_eq!(ArpNeighborEntry::EMPTY.age_ms(42), 42);

        // 1 ms TTL entry has ttl_ms >> 2 == 0, so it is never stale while active.
        let one_ms = ArpNeighborEntry { ttl_ms: 1, ..ENTRY };
        assert!(!one_ms.is_expired(1_000));
        assert!(!one_ms.is_stale(1_000));
        assert!(one_ms.is_expired(1_001));
        assert!(!one_ms.is_stale(1_001));

        // Wraparound across u32::MAX -> 0.
        let wrapped = ArpNeighborEntry {
            ip: IP_B,
            mac: MAC_B,
            learned_at_ms: u32::MAX - 99,
            last_seen_ms: u32::MAX - 99,
            last_used_ms: u32::MAX - 99,
            ttl_ms: 200,
            is_gratuitous: true,
        };
        // At now_ms = 49: age = 149, remaining = 51 > 50 -> fresh.
        assert_eq!(wrapped.age_ms(49), 149);
        assert!(!wrapped.is_stale(49));
        // At now_ms = 50: age = 150, remaining = 50 <= 50 -> stale.
        assert_eq!(wrapped.age_ms(50), 150);
        assert!(wrapped.is_stale(50));
        // At now_ms = 100: age = 200 -> expired.
        assert_eq!(wrapped.age_ms(100), 200);
        assert!(wrapped.is_expired(100));
        assert!(!wrapped.is_stale(100));
    }

    #[test]
    fn count_states_and_latest_active_selection() {
        let mut empty_zero: ArpNeighborCache<0> = ArpNeighborCache::new();
        assert_eq!(empty_zero.count_states(1_000), (0, 0, 0));
        assert_eq!(empty_zero.latest_active(1_000), None);
        assert_eq!(
            empty_zero.upsert(IP_A, MAC_A, 1_000, false),
            ArpCacheEvent::Ignored
        );

        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(1_000);
        assert_eq!(cache.count_states(1_000), (0, 0, 0));
        assert_eq!(cache.latest_active(1_000), None);

        // Slot 0: IP_A at t=1_000, ttl=1_000 -> stale at t=1_800 (rem=200 <= 250).
        let _ = cache.upsert_with_ttl(IP_A, MAC_A, 1_000, 1_000, false);
        // Slot 1: IP_B at t=1_000, ttl=700 -> still active at t=1_600, expired at t=1_800.
        let _ = cache.upsert_with_ttl(IP_B, MAC_B, 1_000, 700, false);
        // Slot 2: IP_C at t=1_600, ttl=1_000 -> fresh at t=1_800 (age=200, rem=800).
        let _ = cache.upsert_with_ttl(IP_C, MAC_C, 1_600, 1_000, true);

        assert_eq!(cache.count_states(1_800), (2, 1, 1));
        let latest = cache.latest_active(1_800).unwrap();
        assert_eq!(latest.ip, IP_C);
        assert_eq!(latest.mac, MAC_C);
        assert!(latest.is_gratuitous);

        // Insert IP_D at t=1_600 into slot 3 (while IP_B is still live at t=1_600); tie-break
        // favors lowest slot index (slot 2 = IP_C < slot 3 = IP_D).
        let _ = cache.upsert_with_ttl(IP_D, MAC_D, 1_600, 1_000, false);
        assert_eq!(cache.count_states(1_800), (3, 1, 1));
        assert_eq!(cache.latest_active(1_800).unwrap().ip, IP_C);

        // Insert another entry at the same timestamp into a strictly higher slot to verify lowest
        // slot wins in both orders.
        let mut tie_cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(10_000);
        let _ = tie_cache.upsert(IP_A, MAC_A, 5_000, false); // slot 0
        let _ = tie_cache.upsert(IP_B, MAC_B, 5_000, true); // slot 1
        assert_eq!(tie_cache.count_states(5_100), (2, 0, 0));
        assert_eq!(tie_cache.latest_active(5_100).unwrap().ip, IP_A);

        // Wraparound latest_active: u32::MAX - 5 vs 10 at now_ms = 20 -> age 26 vs age 10.
        let mut wrap_cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(100);
        let _ = wrap_cache.upsert(IP_A, MAC_A, u32::MAX - 5, false);
        let _ = wrap_cache.upsert(IP_B, MAC_B, 10, true);
        assert_eq!(wrap_cache.count_states(20), (2, 0, 0));
        assert_eq!(wrap_cache.latest_active(20).unwrap().ip, IP_B);
        assert_eq!(wrap_cache.latest_active(20).unwrap().age_ms(20), 10);

        // All expired returns None.
        assert_eq!(wrap_cache.count_states(500), (0, 0, 2));
        assert_eq!(wrap_cache.latest_active(500), None);
    }
}
