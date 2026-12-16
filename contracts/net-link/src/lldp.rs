//! Zero-allocation `#![no_std]` IEEE 802.1AB Link Layer Discovery Protocol (LLDP) advertiser,
//! frame codec, and neighbor table.
//!
//! Encodes, parses, and tracks raw Ethernet II LLDP frames (`EtherType 0x88CC`, destination
//! `01:80:c2:00:00:0e`) with Chassis ID, Port ID, Time To Live, optional System Name, optional
//! System Description, optional IPv4 Management Address, and End Of LLDPDU TLVs without heap
//! allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{ETHERNET_HEADER_LEN, EthernetHeader};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// IEEE 802 EtherType for Link Layer Discovery Protocol (`0x88CC`, IEEE 802.1AB).
pub const ETHERTYPE_LLDP: u16 = 0x88CC;

/// IEEE 802.1AB Nearest Bridge multicast destination MAC (`01:80:c2:00:00:0e`).
pub const LLDP_NEAREST_BRIDGE_MAC: MacAddr = MacAddr::new([0x01, 0x80, 0xC2, 0x00, 0x00, 0x0E]);

/// LLDP TLV type code for End Of LLDPDU (`0`).
pub const LLDP_TLV_END: u8 = 0;

/// LLDP TLV type code for Chassis ID (`1`).
pub const LLDP_TLV_CHASSIS_ID: u8 = 1;

/// LLDP TLV type code for Port ID (`2`).
pub const LLDP_TLV_PORT_ID: u8 = 2;

/// LLDP TLV type code for Time To Live (`3`).
pub const LLDP_TLV_TTL: u8 = 3;

/// LLDP TLV type code for Port Description (`4`).
pub const LLDP_TLV_PORT_DESC: u8 = 4;

/// LLDP TLV type code for System Name (`5`).
pub const LLDP_TLV_SYSTEM_NAME: u8 = 5;

/// LLDP TLV type code for System Description (`6`).
pub const LLDP_TLV_SYSTEM_DESC: u8 = 6;

/// LLDP TLV type code for Management Address (`8`).
pub const LLDP_TLV_MGMT_ADDR: u8 = 8;

/// Chassis ID subtype for a 6-octet IEEE 802 MAC address (`4`, IEEE 802.1AB §8.5.2).
pub const LLDP_CHASSIS_SUBTYPE_MAC: u8 = 4;

/// Port ID subtype for a 6-octet IEEE 802 MAC address (`3`, IEEE 802.1AB §8.5.3).
pub const LLDP_PORT_SUBTYPE_MAC: u8 = 3;

/// Port ID subtype for an interface name string (`5`, IEEE 802.1AB §8.5.3).
pub const LLDP_PORT_SUBTYPE_IF_NAME: u8 = 5;

/// IANA Address Family Number for IPv4 (`1`).
pub const LLDP_IANA_ADDR_FAMILY_IPV4: u8 = 1;

/// Management Address interface numbering subtype for `ifIndex` (`2`, IEEE 802.1AB §8.5.9).
pub const LLDP_IF_NUMBERING_IF_INDEX: u8 = 2;

/// Maximum inline byte length for string and ID fields stored in [`LldpAdvertiser`] and
/// [`LldpNeighbor`] (`64`).
pub const LLDP_MAX_STR_LEN: usize = 64;

/// Default inline neighbor capacity for [`LldpNeighborTable`] (`8`).
pub const DEFAULT_LLDP_MAX_NEIGHBORS: usize = 8;

/// Default periodic LLDP transmit interval in milliseconds (`30_000` ms, IEEE 802.1AB
/// `msgTxInterval = 30 s`).
pub const DEFAULT_LLDP_TX_INTERVAL_MS: u32 = 30_000;

/// Minimum allowed periodic LLDP transmit interval in milliseconds (`1_000` ms).
pub const MIN_LLDP_TX_INTERVAL_MS: u32 = 1_000;

/// Default LLDP Time To Live in seconds (`120` s, IEEE 802.1AB `msgTxHold * msgTxInterval`).
pub const DEFAULT_LLDP_TTL_SECS: u16 = 120;

/// Minimum valid Ethernet II LLDP frame length in bytes (`28`: 14-byte Ethernet header + 4-byte
/// minimum Chassis ID TLV + 4-byte minimum Port ID TLV + 4-byte TTL TLV + 2-byte End Of LLDPDU).
pub const LLDP_MIN_FRAME_LEN: usize = ETHERNET_HEADER_LEN + 4 + 4 + 4 + 2;

/// Maximum 9-bit LLDP TLV information string length in bytes (`511`).
const LLDP_MAX_TLV_LEN: usize = 511;

/// IEEE 802.1AB maximum string length in bytes for Port ID, System Name, and System Description.
const LLDP_MAX_WIRE_STR_LEN: usize = 255;

/// Wire value length in bytes of an IPv4 Management Address TLV with zero-length OID (`12`).
const LLDP_MGMT_IPV4_VALUE_LEN: usize = 12;

/// Half-range threshold for wrap-safe 32-bit modular time comparisons (`2^31`).
const WRAP_HALF_MS: u32 = 0x8000_0000;

const fn is_time_due(now_ms: u32, due_ms: u32) -> bool {
    now_ms.wrapping_sub(due_ms) < WRAP_HALF_MS
}

const fn truncated_utf8_len(bytes: &[u8]) -> usize {
    let mut len = if bytes.len() > LLDP_MAX_STR_LEN {
        LLDP_MAX_STR_LEN
    } else {
        bytes.len()
    };
    // Back up across UTF-8 continuation bytes so truncation never splits a code point.
    if len < bytes.len() {
        while len > 0 && (bytes[len] & 0xC0) == 0x80 {
            len -= 1;
        }
    }
    len
}

const fn copy_str_const(s: &str) -> ([u8; LLDP_MAX_STR_LEN], u8) {
    let bytes = s.as_bytes();
    let len = truncated_utf8_len(bytes);
    let mut buf = [0u8; LLDP_MAX_STR_LEN];
    let mut i = 0;
    while i < len {
        buf[i] = bytes[i];
        i += 1;
    }
    (buf, len as u8)
}

const fn copy_bytes_const(src: &[u8]) -> ([u8; LLDP_MAX_STR_LEN], u8) {
    let len = if src.len() > LLDP_MAX_STR_LEN {
        LLDP_MAX_STR_LEN
    } else {
        src.len()
    };
    let mut buf = [0u8; LLDP_MAX_STR_LEN];
    let mut i = 0;
    while i < len {
        buf[i] = src[i];
        i += 1;
    }
    (buf, len as u8)
}

fn copy_utf8_bytes(src: &[u8]) -> ([u8; LLDP_MAX_STR_LEN], u8) {
    if let Ok(s) = core::str::from_utf8(src) {
        copy_str_const(s)
    } else {
        ([0u8; LLDP_MAX_STR_LEN], 0)
    }
}

fn truncated_chassis_id(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(LLDP_MAX_STR_LEN)]
}

fn truncated_port_id(subtype: u8, bytes: &[u8]) -> &[u8] {
    if subtype == LLDP_PORT_SUBTYPE_IF_NAME
        && let Ok(s) = core::str::from_utf8(bytes)
    {
        return &bytes[..truncated_utf8_len(s.as_bytes())];
    }
    &bytes[..bytes.len().min(LLDP_MAX_STR_LEN)]
}

fn write_tlv_header(tlv_type: u8, value_len: usize, out: &mut [u8], pos: &mut usize) -> Result<()> {
    if tlv_type > 0x7F || value_len > LLDP_MAX_TLV_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    let end = pos.checked_add(2).ok_or(Status::BUFFER_TOO_SMALL)?;
    if end > out.len() {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    let hdr = ((tlv_type as u16) << 9) | (value_len as u16);
    out[*pos..end].copy_from_slice(&hdr.to_be_bytes());
    *pos = end;
    Ok(())
}

fn write_bytes(bytes: &[u8], out: &mut [u8], pos: &mut usize) -> Result<()> {
    let end = pos
        .checked_add(bytes.len())
        .ok_or(Status::BUFFER_TOO_SMALL)?;
    if end > out.len() {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    out[*pos..end].copy_from_slice(bytes);
    *pos = end;
    Ok(())
}

fn read_tlv<'a>(buf: &'a [u8], pos: &mut usize) -> Result<(u8, &'a [u8])> {
    let hdr_end = pos.checked_add(2).ok_or(Status::INVALID_ARGUMENT)?;
    if hdr_end > buf.len() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let hdr = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    let tlv_type = (hdr >> 9) as u8;
    let tlv_len = (hdr & 0x01FF) as usize;
    *pos = hdr_end;
    let val_end = pos.checked_add(tlv_len).ok_or(Status::INVALID_ARGUMENT)?;
    if val_end > buf.len() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let value = &buf[*pos..val_end];
    *pos = val_end;
    Ok((tlv_type, value))
}

/// Zero-copy view of a validated IEEE 802.1AB Ethernet II LLDP frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LldpFrameRef<'a> {
    /// Source MAC address from the Ethernet II header.
    pub src_mac: MacAddr,
    /// Destination MAC address from the Ethernet II header.
    pub dst_mac: MacAddr,
    /// Chassis ID subtype octet from the mandatory Chassis ID TLV.
    pub chassis_id_subtype: u8,
    /// Chassis ID value bytes (excluding the subtype octet).
    pub chassis_id: &'a [u8],
    /// Port ID subtype octet from the mandatory Port ID TLV.
    pub port_id_subtype: u8,
    /// Port ID value bytes (excluding the subtype octet).
    pub port_id: &'a [u8],
    /// Time To Live in seconds from the mandatory TTL TLV (`0` denotes a shutdown LLDPDU).
    pub ttl_secs: u16,
    /// Optional Port Description TLV bytes, if present.
    pub port_desc: Option<&'a [u8]>,
    /// Optional System Name TLV bytes, if present.
    pub system_name: Option<&'a [u8]>,
    /// Optional System Description TLV bytes, if present.
    pub system_desc: Option<&'a [u8]>,
    /// Optional IPv4 Management Address extracted from a Management Address TLV.
    pub mgmt_ipv4: Option<Ipv4Addr>,
    /// Optional `ifIndex` interface number accompanying [`Self::mgmt_ipv4`].
    pub mgmt_if_index: Option<u32>,
}

impl<'a> LldpFrameRef<'a> {
    /// Returns `true` when this frame is an IEEE 802.1AB shutdown LLDPDU (`ttl_secs == 0`).
    pub const fn is_shutdown(&self) -> bool {
        self.ttl_secs == 0
    }

    /// Returns the Chassis ID as a [`MacAddr`] when subtype is [`LLDP_CHASSIS_SUBTYPE_MAC`] and
    /// length is `6`.
    pub const fn chassis_mac(&self) -> Option<MacAddr> {
        if self.chassis_id_subtype == LLDP_CHASSIS_SUBTYPE_MAC && self.chassis_id.len() == 6 {
            Some(MacAddr::new([
                self.chassis_id[0],
                self.chassis_id[1],
                self.chassis_id[2],
                self.chassis_id[3],
                self.chassis_id[4],
                self.chassis_id[5],
            ]))
        } else {
            None
        }
    }

    /// Returns the Port ID as a [`MacAddr`] when subtype is [`LLDP_PORT_SUBTYPE_MAC`] and length
    /// is `6`.
    pub const fn port_mac(&self) -> Option<MacAddr> {
        if self.port_id_subtype == LLDP_PORT_SUBTYPE_MAC && self.port_id.len() == 6 {
            Some(MacAddr::new([
                self.port_id[0],
                self.port_id[1],
                self.port_id[2],
                self.port_id[3],
                self.port_id[4],
                self.port_id[5],
            ]))
        } else {
            None
        }
    }

    /// Returns the Port ID as UTF-8 when subtype is [`LLDP_PORT_SUBTYPE_IF_NAME`].
    pub fn port_id_str(&self) -> Option<&'a str> {
        if self.port_id_subtype == LLDP_PORT_SUBTYPE_IF_NAME {
            core::str::from_utf8(self.port_id).ok()
        } else {
            None
        }
    }

    /// Returns the optional Port Description TLV decoded as UTF-8, if present and valid.
    pub fn port_desc_str(&self) -> Option<&'a str> {
        self.port_desc.and_then(|b| core::str::from_utf8(b).ok())
    }

    /// Returns the optional System Name TLV decoded as UTF-8, if present and valid.
    pub fn system_name_str(&self) -> Option<&'a str> {
        self.system_name.and_then(|b| core::str::from_utf8(b).ok())
    }

    /// Returns the optional System Description TLV decoded as UTF-8, if present and valid.
    pub fn system_desc_str(&self) -> Option<&'a str> {
        self.system_desc.and_then(|b| core::str::from_utf8(b).ok())
    }
}

/// Encodes a complete Ethernet II IEEE 802.1AB LLDP frame directly into `out`.
///
/// Writes:
/// 1. Ethernet II header (`dst = 01:80:c2:00:00:0e`, `src = src_mac`, `ethertype = 0x88CC`).
/// 2. Mandatory Chassis ID TLV (subtype 4, 6-byte `src_mac`).
/// 3. Mandatory Port ID TLV (subtype 5 interface name when `port_id_name` is non-empty, else
///    subtype 3 6-byte `src_mac`).
/// 4. Mandatory Time To Live TLV (`ttl_secs`, big-endian; `0` encodes a shutdown LLDPDU).
/// 5. Optional System Name TLV when `system_name` is `Some` and non-empty.
/// 6. Optional System Description TLV when `system_desc` is `Some` and non-empty.
/// 7. Optional Management Address TLV (IPv4 + `ifIndex`) when `mgmt_ipv4` is `Some`.
/// 8. Mandatory End Of LLDPDU TLV (`0x00, 0x00`).
///
/// Rejects string fields longer than `255` bytes or an unspecified `mgmt_ipv4` (`0.0.0.0`) with
/// `Err(Status::INVALID_ARGUMENT)`, and buffers too small for the encoded frame with
/// `Err(Status::BUFFER_TOO_SMALL)`.
#[allow(clippy::too_many_arguments)]
pub fn build_lldp_frame(
    src_mac: MacAddr,
    port_id_name: Option<&str>,
    ttl_secs: u16,
    system_name: Option<&str>,
    system_desc: Option<&str>,
    mgmt_ipv4: Option<Ipv4Addr>,
    mgmt_if_index: u32,
    out: &mut [u8],
) -> Result<usize> {
    let port_bytes = match port_id_name {
        Some(name) if !name.is_empty() => {
            if name.len() > LLDP_MAX_WIRE_STR_LEN {
                return Err(Status::INVALID_ARGUMENT);
            }
            Some(name.as_bytes())
        }
        _ => None,
    };
    let sys_name_bytes = match system_name {
        Some(name) if !name.is_empty() => {
            if name.len() > LLDP_MAX_WIRE_STR_LEN {
                return Err(Status::INVALID_ARGUMENT);
            }
            Some(name.as_bytes())
        }
        _ => None,
    };
    let sys_desc_bytes = match system_desc {
        Some(desc) if !desc.is_empty() => {
            if desc.len() > LLDP_MAX_WIRE_STR_LEN {
                return Err(Status::INVALID_ARGUMENT);
            }
            Some(desc.as_bytes())
        }
        _ => None,
    };
    if let Some(ip) = mgmt_ipv4
        && ip.is_unspecified()
    {
        return Err(Status::INVALID_ARGUMENT);
    }

    // Compute exact required frame size up front so BUFFER_TOO_SMALL never leaves a partial write.
    let mut required = ETHERNET_HEADER_LEN;
    required += 2 + 1 + 6; // Chassis ID (MAC)
    required += match port_bytes {
        Some(b) => 2 + 1 + b.len(),
        None => 2 + 1 + 6,
    };
    required += 2 + 2; // TTL
    if let Some(b) = sys_name_bytes {
        required += 2 + b.len();
    }
    if let Some(b) = sys_desc_bytes {
        required += 2 + b.len();
    }
    if mgmt_ipv4.is_some() {
        required += 2 + LLDP_MGMT_IPV4_VALUE_LEN;
    }
    required += 2; // End Of LLDPDU

    if out.len() < required {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac: LLDP_NEAREST_BRIDGE_MAC,
        src_mac,
        ethertype: ETHERTYPE_LLDP,
    };
    let mut pos = eth.encode(out)?;

    // 1. Mandatory Chassis ID TLV (subtype 4 = MAC address).
    write_tlv_header(LLDP_TLV_CHASSIS_ID, 7, out, &mut pos)?;
    write_bytes(&[LLDP_CHASSIS_SUBTYPE_MAC], out, &mut pos)?;
    write_bytes(&src_mac.octets(), out, &mut pos)?;

    // 2. Mandatory Port ID TLV (subtype 5 = interface name, or subtype 3 = MAC address).
    match port_bytes {
        Some(b) => {
            write_tlv_header(LLDP_TLV_PORT_ID, 1 + b.len(), out, &mut pos)?;
            write_bytes(&[LLDP_PORT_SUBTYPE_IF_NAME], out, &mut pos)?;
            write_bytes(b, out, &mut pos)?;
        }
        None => {
            write_tlv_header(LLDP_TLV_PORT_ID, 7, out, &mut pos)?;
            write_bytes(&[LLDP_PORT_SUBTYPE_MAC], out, &mut pos)?;
            write_bytes(&src_mac.octets(), out, &mut pos)?;
        }
    }

    // 3. Mandatory Time To Live TLV.
    write_tlv_header(LLDP_TLV_TTL, 2, out, &mut pos)?;
    write_bytes(&ttl_secs.to_be_bytes(), out, &mut pos)?;

    // 4. Optional System Name TLV.
    if let Some(b) = sys_name_bytes {
        write_tlv_header(LLDP_TLV_SYSTEM_NAME, b.len(), out, &mut pos)?;
        write_bytes(b, out, &mut pos)?;
    }

    // 5. Optional System Description TLV.
    if let Some(b) = sys_desc_bytes {
        write_tlv_header(LLDP_TLV_SYSTEM_DESC, b.len(), out, &mut pos)?;
        write_bytes(b, out, &mut pos)?;
    }

    // 6. Optional Management Address TLV (IEEE 802.1AB §8.5.9, IPv4 + ifIndex + empty OID).
    if let Some(ip) = mgmt_ipv4 {
        let octets = ip.octets();
        let if_bytes = mgmt_if_index.to_be_bytes();
        let value = [
            5, // addr_str_len = 1-byte IANA family + 4-byte IPv4
            LLDP_IANA_ADDR_FAMILY_IPV4,
            octets[0],
            octets[1],
            octets[2],
            octets[3],
            LLDP_IF_NUMBERING_IF_INDEX,
            if_bytes[0],
            if_bytes[1],
            if_bytes[2],
            if_bytes[3],
            0, // oid_len = 0
        ];
        write_tlv_header(LLDP_TLV_MGMT_ADDR, value.len(), out, &mut pos)?;
        write_bytes(&value, out, &mut pos)?;
    }

    // 7. Mandatory End Of LLDPDU TLV.
    write_tlv_header(LLDP_TLV_END, 0, out, &mut pos)?;

    Ok(pos)
}

/// Parses and validates an untrusted Ethernet II IEEE 802.1AB LLDP frame fail-closed.
///
/// Returns `Err(Status::NOT_SUPPORTED)` when the Ethernet header is valid but carries an EtherType
/// other than [`ETHERTYPE_LLDP`] (`0x88CC`).
///
/// Returns `Err(Status::INVALID_ARGUMENT)` when:
/// - the frame is shorter than [`LLDP_MIN_FRAME_LEN`],
/// - the first three TLVs are not Chassis ID, Port ID, and TTL in exact IEEE 802.1AB order,
/// - Chassis ID or Port ID has length `< 2` or `> 256`, or TTL has length `!= 2`,
/// - a mandatory TLV appears again later in the LLDPDU,
/// - any TLV header or value is truncated,
/// - a Management Address TLV fails internal length validation,
/// - End Of LLDPDU has non-zero length, or is missing before the end of the frame.
///
/// Trailing Ethernet padding bytes after a valid End Of LLDPDU TLV are ignored cleanly.
pub fn parse_lldp_frame(frame: &[u8]) -> Result<LldpFrameRef<'_>> {
    let (eth, payload) = EthernetHeader::parse(frame)?;
    if eth.ethertype != ETHERTYPE_LLDP {
        return Err(Status::NOT_SUPPORTED);
    }
    if frame.len() < LLDP_MIN_FRAME_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }

    let mut pos = 0usize;

    // TLV 1: Mandatory Chassis ID (type 1, length 2..=256).
    let (t1, v1) = read_tlv(payload, &mut pos)?;
    if t1 != LLDP_TLV_CHASSIS_ID || !(2..=256).contains(&v1.len()) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let chassis_id_subtype = v1[0];
    let chassis_id = &v1[1..];

    // TLV 2: Mandatory Port ID (type 2, length 2..=256).
    let (t2, v2) = read_tlv(payload, &mut pos)?;
    if t2 != LLDP_TLV_PORT_ID || !(2..=256).contains(&v2.len()) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let port_id_subtype = v2[0];
    let port_id = &v2[1..];

    // TLV 3: Mandatory Time To Live (type 3, length 2).
    let (t3, v3) = read_tlv(payload, &mut pos)?;
    if t3 != LLDP_TLV_TTL || v3.len() != 2 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let ttl_secs = u16::from_be_bytes([v3[0], v3[1]]);

    let mut port_desc: Option<&[u8]> = None;
    let mut system_name: Option<&[u8]> = None;
    let mut system_desc: Option<&[u8]> = None;
    let mut mgmt_ipv4: Option<Ipv4Addr> = None;
    let mut mgmt_if_index: Option<u32> = None;
    let mut saw_end = false;

    while pos < payload.len() {
        let (tlv_type, val) = read_tlv(payload, &mut pos)?;
        match tlv_type {
            LLDP_TLV_END => {
                if !val.is_empty() {
                    return Err(Status::INVALID_ARGUMENT);
                }
                saw_end = true;
                break;
            }
            LLDP_TLV_CHASSIS_ID | LLDP_TLV_PORT_ID | LLDP_TLV_TTL => {
                return Err(Status::INVALID_ARGUMENT);
            }
            LLDP_TLV_PORT_DESC => {
                if port_desc.is_none() {
                    port_desc = Some(val);
                }
            }
            LLDP_TLV_SYSTEM_NAME => {
                if system_name.is_none() {
                    system_name = Some(val);
                }
            }
            LLDP_TLV_SYSTEM_DESC => {
                if system_desc.is_none() {
                    system_desc = Some(val);
                }
            }
            LLDP_TLV_MGMT_ADDR => {
                // IEEE 802.1AB §8.5.9:
                // [0]: addr_str_len (2..=32, includes 1-byte subtype + 1..=31-byte address)
                // [1..1+addr_str_len]: subtype + address
                // [if_off]: if_numbering (1 byte)
                // [if_off+1..if_off+5]: if_number (4 bytes big-endian)
                // [if_off+5]: oid_len (1 byte)
                // [if_off+6..if_off+6+oid_len]: OID bytes
                if val.len() < 9 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                let addr_str_len = val[0] as usize;
                if !(2..=32).contains(&addr_str_len) {
                    return Err(Status::INVALID_ARGUMENT);
                }
                let if_off = 1usize
                    .checked_add(addr_str_len)
                    .ok_or(Status::INVALID_ARGUMENT)?;
                let oid_len_off = if_off.checked_add(5).ok_or(Status::INVALID_ARGUMENT)?;
                if oid_len_off >= val.len() {
                    return Err(Status::INVALID_ARGUMENT);
                }
                let oid_len = val[oid_len_off] as usize;
                let total_len = oid_len_off
                    .checked_add(1)
                    .and_then(|n| n.checked_add(oid_len))
                    .ok_or(Status::INVALID_ARGUMENT)?;
                if total_len != val.len() {
                    return Err(Status::INVALID_ARGUMENT);
                }
                if mgmt_ipv4.is_none() && addr_str_len == 5 && val[1] == LLDP_IANA_ADDR_FAMILY_IPV4
                {
                    mgmt_ipv4 = Some(Ipv4Addr::new(val[2], val[3], val[4], val[5]));
                    if val[if_off] == LLDP_IF_NUMBERING_IF_INDEX {
                        mgmt_if_index = Some(u32::from_be_bytes([
                            val[if_off + 1],
                            val[if_off + 2],
                            val[if_off + 3],
                            val[if_off + 4],
                        ]));
                    }
                }
            }
            // Unknown optional TLVs are skipped cleanly per IEEE 802.1AB §9.2.7.7.
            _ => {}
        }
    }

    if !saw_end {
        return Err(Status::INVALID_ARGUMENT);
    }

    Ok(LldpFrameRef {
        src_mac: eth.src_mac,
        dst_mac: eth.dst_mac,
        chassis_id_subtype,
        chassis_id,
        port_id_subtype,
        port_id,
        ttl_secs,
        port_desc,
        system_name,
        system_desc,
        mgmt_ipv4,
        mgmt_if_index,
    })
}

/// Saturating transmit statistics for [`LldpAdvertiser`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LldpStats {
    /// Total LLDP frames encoded and transmitted (including shutdown frames).
    pub frames_sent: u32,
    /// Total IEEE 802.1AB `TTL = 0` shutdown LLDP frames transmitted.
    pub shutdown_frames_sent: u32,
    /// Cumulative Ethernet wire bytes across all transmitted LLDP frames.
    pub bytes_sent: u32,
    /// Maximum encoded LLDP frame length in bytes observed so far.
    pub max_frame_len: u16,
}

impl LldpStats {
    /// Returns zeroed LLDP statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            frames_sent: 0,
            shutdown_frames_sent: 0,
            bytes_sent: 0,
            max_frame_len: 0,
        }
    }
}

/// Zero-allocation `#![no_std]` IEEE 802.1AB LLDP periodic and shutdown advertiser.
///
/// Stores optional interface name, system name, and system description inline in fixed
/// [`LLDP_MAX_STR_LEN`]-byte arrays so instances are `'static` and `Copy`. Uses wrap-safe,
/// jitter-free 32-bit millisecond scheduling and emits immediate refresh advertisements when the
/// management IPv4 address changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LldpAdvertiser {
    src_mac: MacAddr,
    port_name: [u8; LLDP_MAX_STR_LEN],
    port_name_len: u8,
    system_name: [u8; LLDP_MAX_STR_LEN],
    system_name_len: u8,
    system_desc: [u8; LLDP_MAX_STR_LEN],
    system_desc_len: u8,
    mgmt_ipv4: Option<Ipv4Addr>,
    mgmt_if_index: u32,
    tx_interval_ms: u32,
    ttl_secs: u16,
    enabled: bool,
    shut_down: bool,
    next_due_ms: Option<u32>,
    shutdown_pending: bool,
    stats: LldpStats,
}

impl LldpAdvertiser {
    /// Creates an enabled LLDP advertiser for `src_mac` with [`DEFAULT_LLDP_TX_INTERVAL_MS`]
    /// (`30_000` ms), [`DEFAULT_LLDP_TTL_SECS`] (`120` s), and `mgmt_if_index = 1`.
    pub const fn new(src_mac: MacAddr) -> Self {
        Self {
            src_mac,
            port_name: [0u8; LLDP_MAX_STR_LEN],
            port_name_len: 0,
            system_name: [0u8; LLDP_MAX_STR_LEN],
            system_name_len: 0,
            system_desc: [0u8; LLDP_MAX_STR_LEN],
            system_desc_len: 0,
            mgmt_ipv4: None,
            mgmt_if_index: 1,
            tx_interval_ms: DEFAULT_LLDP_TX_INTERVAL_MS,
            ttl_secs: DEFAULT_LLDP_TTL_SECS,
            enabled: true,
            shut_down: false,
            next_due_ms: None,
            shutdown_pending: false,
            stats: LldpStats::zero(),
        }
    }

    /// Sets the periodic transmit interval in milliseconds, clamping values below
    /// [`MIN_LLDP_TX_INTERVAL_MS`] (`1_000` ms).
    pub const fn with_tx_interval_ms(mut self, interval_ms: u32) -> Self {
        self.tx_interval_ms = if interval_ms < MIN_LLDP_TX_INTERVAL_MS {
            MIN_LLDP_TX_INTERVAL_MS
        } else {
            interval_ms
        };
        self
    }

    /// Sets the advertised Time To Live in seconds, clamping `0` to `1`.
    pub const fn with_ttl_secs(mut self, ttl_secs: u16) -> Self {
        self.ttl_secs = if ttl_secs == 0 { 1 } else { ttl_secs };
        self
    }

    /// Sets the optional IPv4 management address (`0.0.0.0` is normalized to `None`).
    pub const fn with_mgmt_ipv4(mut self, ip: Option<Ipv4Addr>) -> Self {
        self.mgmt_ipv4 = match ip {
            Some(addr) if !addr.is_unspecified() => Some(addr),
            _ => None,
        };
        self
    }

    /// Sets the `ifIndex` value encoded in the Management Address TLV.
    pub const fn with_mgmt_if_index(mut self, if_index: u32) -> Self {
        self.mgmt_if_index = if_index;
        self
    }

    /// Enables or disables periodic LLDP advertising.
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Sets the optional interface name carried in the Port ID TLV (subtype 5).
    ///
    /// Copies up to [`LLDP_MAX_STR_LEN`] bytes on a UTF-8 code-point boundary. An empty string
    /// reverts the Port ID TLV to the 6-byte hardware MAC address (subtype 3).
    pub const fn with_port_name(mut self, name: &str) -> Self {
        let (buf, len) = copy_str_const(name);
        self.port_name = buf;
        self.port_name_len = len;
        self
    }

    /// Sets the optional System Name TLV string, copying up to [`LLDP_MAX_STR_LEN`] bytes on a
    /// UTF-8 code-point boundary.
    pub const fn with_system_name(mut self, name: &str) -> Self {
        let (buf, len) = copy_str_const(name);
        self.system_name = buf;
        self.system_name_len = len;
        self
    }

    /// Sets the optional System Description TLV string, copying up to [`LLDP_MAX_STR_LEN`] bytes
    /// on a UTF-8 code-point boundary.
    pub const fn with_system_desc(mut self, desc: &str) -> Self {
        let (buf, len) = copy_str_const(desc);
        self.system_desc = buf;
        self.system_desc_len = len;
        self
    }

    /// Updates the optional IPv4 management address at `now_ms`.
    ///
    /// Normalizes `0.0.0.0` to `None`. When the stored address changes and the advertiser is
    /// enabled and not shutting down, schedules an immediate refresh at `now_ms`.
    pub fn set_mgmt_ipv4(&mut self, ip: Option<Ipv4Addr>, now_ms: u32) {
        let normalized = match ip {
            Some(addr) if !addr.is_unspecified() => Some(addr),
            _ => None,
        };
        if self.mgmt_ipv4 != normalized {
            self.mgmt_ipv4 = normalized;
            if self.enabled && !self.shut_down && !self.shutdown_pending {
                self.next_due_ms = Some(now_ms);
            }
        }
    }

    /// Enables or disables periodic LLDP advertising.
    ///
    /// Disabling clears the active periodic timer. Re-enabling clears any previous shutdown latch
    /// so the next [`Self::poll_tx`] emits an advertisement immediately.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.shut_down = false;
        } else {
            self.next_due_ms = None;
        }
    }

    /// Schedules an immediate normal LLDP advertisement at `now_ms` when enabled.
    pub fn trigger_refresh(&mut self, now_ms: u32) {
        if self.enabled {
            self.shut_down = false;
            self.next_due_ms = Some(now_ms);
        }
    }

    /// Queues an IEEE 802.1AB `TTL = 0` shutdown LLDPDU for immediate emission on the next
    /// [`Self::poll_tx`] and pauses periodic advertising until [`Self::on_link_up`],
    /// [`Self::trigger_refresh`], or [`Self::set_enabled`]`(true)` is called.
    pub fn schedule_shutdown(&mut self) {
        self.shutdown_pending = true;
        self.shut_down = true;
        self.next_due_ms = None;
    }

    /// Resets any shutdown latch and schedules an immediate advertisement at `now_ms` when
    /// enabled.
    pub fn on_link_up(&mut self, now_ms: u32) {
        self.shutdown_pending = false;
        self.shut_down = false;
        if self.enabled {
            self.next_due_ms = Some(now_ms);
        }
    }

    /// Clears the management IPv4 address, any pending shutdown frame, and the periodic timer on
    /// carrier loss.
    pub fn on_link_down(&mut self) {
        self.mgmt_ipv4 = None;
        self.shutdown_pending = false;
        self.shut_down = false;
        self.next_due_ms = None;
    }

    /// Encodes an LLDP frame immediately into `out` without altering timers or statistics.
    ///
    /// Pass `ttl_override = Some(0)` to build a shutdown LLDPDU, or `None` to use the configured
    /// [`Self::ttl_secs`].
    pub fn build_frame_now(&self, ttl_override: Option<u16>, out: &mut [u8]) -> Result<usize> {
        let ttl = ttl_override.unwrap_or(self.ttl_secs);
        build_lldp_frame(
            self.src_mac,
            self.port_name(),
            ttl,
            self.system_name(),
            self.system_desc(),
            self.mgmt_ipv4,
            self.mgmt_if_index,
            out,
        )
    }

    /// Polls the LLDP transmit schedule at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// - When a shutdown LLDPDU is queued, emits a `TTL = 0` frame immediately, clears
    ///   `shutdown_pending`, updates [`LldpStats`], and returns `Ok(Some(len))`.
    /// - Otherwise returns `Ok(None)` when disabled, shut down, or not yet due.
    /// - When due (or on first poll), emits a normal advertisement, advances `next_due_ms` without
    ///   cumulative drift (re-anchoring to `now_ms + tx_interval_ms` if stalled past a full
    ///   interval), updates [`LldpStats`], and returns `Ok(Some(len))`.
    /// - Returns `Err(Status::BUFFER_TOO_SMALL)` without clearing `shutdown_pending` or advancing
    ///   the schedule when `out` cannot hold the frame.
    pub fn poll_tx(&mut self, now_ms: u32, out: &mut [u8]) -> Result<Option<usize>> {
        if self.shutdown_pending {
            let written = self.build_frame_now(Some(0), out)?;
            self.shutdown_pending = false;
            self.record_tx(written, true);
            return Ok(Some(written));
        }

        if !self.enabled || self.shut_down {
            return Ok(None);
        }

        let Some(due) = self.next_due_ms else {
            let written = self.build_frame_now(None, out)?;
            self.record_tx(written, false);
            self.next_due_ms = Some(now_ms.wrapping_add(self.tx_interval_ms));
            return Ok(Some(written));
        };

        if !is_time_due(now_ms, due) {
            return Ok(None);
        }

        let written = self.build_frame_now(None, out)?;
        self.record_tx(written, false);
        let next = due.wrapping_add(self.tx_interval_ms);
        self.next_due_ms = Some(if is_time_due(now_ms, next) {
            now_ms.wrapping_add(self.tx_interval_ms)
        } else {
            next
        });
        Ok(Some(written))
    }

    /// Returns the next pending transmit deadline in milliseconds, `Some(0)` when a shutdown or
    /// initial frame is ready immediately, or `None` when idle or disabled.
    pub const fn next_action_ms(&self) -> Option<u32> {
        if self.shutdown_pending {
            return Some(0);
        }
        if !self.enabled || self.shut_down {
            return None;
        }
        match self.next_due_ms {
            Some(due) => Some(due),
            None => Some(0),
        }
    }

    /// Returns a snapshot of cumulative transmit statistics.
    pub const fn stats(&self) -> LldpStats {
        self.stats
    }

    /// Resets cumulative transmit statistics to zero.
    pub fn reset_stats(&mut self) {
        self.stats = LldpStats::zero();
    }

    /// Returns the local source Ethernet MAC address.
    pub const fn src_mac(&self) -> MacAddr {
        self.src_mac
    }

    /// Returns the configured IPv4 management address, if any.
    pub const fn mgmt_ipv4(&self) -> Option<Ipv4Addr> {
        self.mgmt_ipv4
    }

    /// Returns the configured Management Address `ifIndex`.
    pub const fn mgmt_if_index(&self) -> u32 {
        self.mgmt_if_index
    }

    /// Returns the configured periodic transmit interval in milliseconds.
    pub const fn tx_interval_ms(&self) -> u32 {
        self.tx_interval_ms
    }

    /// Returns the configured Time To Live in seconds.
    pub const fn ttl_secs(&self) -> u16 {
        self.ttl_secs
    }

    /// Returns `true` when periodic LLDP advertising is enabled.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` when a `TTL = 0` shutdown LLDPDU is queued for transmission.
    pub const fn is_shutdown_pending(&self) -> bool {
        self.shutdown_pending
    }

    /// Returns the configured Port ID interface name, or `None` when MAC Port ID is used.
    pub fn port_name(&self) -> Option<&str> {
        if self.port_name_len == 0 {
            None
        } else {
            core::str::from_utf8(&self.port_name[..self.port_name_len as usize]).ok()
        }
    }

    /// Returns the configured System Name string, if any.
    pub fn system_name(&self) -> Option<&str> {
        if self.system_name_len == 0 {
            None
        } else {
            core::str::from_utf8(&self.system_name[..self.system_name_len as usize]).ok()
        }
    }

    /// Returns the configured System Description string, if any.
    pub fn system_desc(&self) -> Option<&str> {
        if self.system_desc_len == 0 {
            None
        } else {
            core::str::from_utf8(&self.system_desc[..self.system_desc_len as usize]).ok()
        }
    }

    fn record_tx(&mut self, written: usize, is_shutdown: bool) {
        self.stats.frames_sent = self.stats.frames_sent.saturating_add(1);
        if is_shutdown {
            self.stats.shutdown_frames_sent = self.stats.shutdown_frames_sent.saturating_add(1);
        }
        let bytes = u32::try_from(written).unwrap_or(u32::MAX);
        self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(bytes);
        let frame_len = u16::try_from(written).unwrap_or(u16::MAX);
        if frame_len > self.stats.max_frame_len {
            self.stats.max_frame_len = frame_len;
        }
    }
}

/// Snapshot of one active IEEE 802.1AB LLDP neighbor learned by [`LldpNeighborTable`].
///
/// Stores Chassis ID, Port ID, System Name, and System Description inline in fixed
/// [`LLDP_MAX_STR_LEN`]-byte arrays so entries are `Copy` and require no heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LldpNeighbor {
    src_mac: MacAddr,
    chassis_id_subtype: u8,
    chassis_id: [u8; LLDP_MAX_STR_LEN],
    chassis_id_len: u8,
    port_id_subtype: u8,
    port_id: [u8; LLDP_MAX_STR_LEN],
    port_id_len: u8,
    system_name: [u8; LLDP_MAX_STR_LEN],
    system_name_len: u8,
    system_desc: [u8; LLDP_MAX_STR_LEN],
    system_desc_len: u8,
    mgmt_ipv4: Option<Ipv4Addr>,
    mgmt_if_index: Option<u32>,
    ttl_secs: u16,
    last_seen_ms: u32,
    expires_at_ms: u32,
}

impl LldpNeighbor {
    /// Empty neighbor sentinel for stack-allocated [`LldpNeighborTable::snapshot`] buffers.
    pub const EMPTY: Self = Self {
        src_mac: MacAddr::ZERO,
        chassis_id_subtype: 0,
        chassis_id: [0u8; LLDP_MAX_STR_LEN],
        chassis_id_len: 0,
        port_id_subtype: 0,
        port_id: [0u8; LLDP_MAX_STR_LEN],
        port_id_len: 0,
        system_name: [0u8; LLDP_MAX_STR_LEN],
        system_name_len: 0,
        system_desc: [0u8; LLDP_MAX_STR_LEN],
        system_desc_len: 0,
        mgmt_ipv4: None,
        mgmt_if_index: None,
        ttl_secs: 0,
        last_seen_ms: 0,
        expires_at_ms: 0,
    };

    fn from_parsed(
        parsed: &LldpFrameRef<'_>,
        chassis_bytes: &[u8],
        port_bytes: &[u8],
        now_ms: u32,
    ) -> Self {
        let (chassis_id, chassis_id_len) = copy_bytes_const(chassis_bytes);
        let (port_id, port_id_len) = copy_bytes_const(port_bytes);
        let (system_name, system_name_len) = match parsed.system_name {
            Some(b) => copy_utf8_bytes(b),
            None => ([0u8; LLDP_MAX_STR_LEN], 0),
        };
        let (system_desc, system_desc_len) = match parsed.system_desc {
            Some(b) => copy_utf8_bytes(b),
            None => ([0u8; LLDP_MAX_STR_LEN], 0),
        };
        // Max u16 TTL is 65_535 s -> 65_535_000 ms, well below WRAP_HALF_MS (2^31 ms).
        let ttl_ms = (parsed.ttl_secs as u32).saturating_mul(1_000);
        Self {
            src_mac: parsed.src_mac,
            chassis_id_subtype: parsed.chassis_id_subtype,
            chassis_id,
            chassis_id_len,
            port_id_subtype: parsed.port_id_subtype,
            port_id,
            port_id_len,
            system_name,
            system_name_len,
            system_desc,
            system_desc_len,
            mgmt_ipv4: parsed.mgmt_ipv4,
            mgmt_if_index: parsed.mgmt_if_index,
            ttl_secs: parsed.ttl_secs,
            last_seen_ms: now_ms,
            expires_at_ms: now_ms.wrapping_add(ttl_ms),
        }
    }

    /// Returns the source Ethernet MAC address from the neighbor's LLDP frame.
    pub const fn src_mac(&self) -> MacAddr {
        self.src_mac
    }

    /// Returns the Chassis ID subtype octet.
    pub const fn chassis_id_subtype(&self) -> u8 {
        self.chassis_id_subtype
    }

    /// Returns the stored Chassis ID bytes (excluding the subtype octet).
    pub fn chassis_id(&self) -> &[u8] {
        &self.chassis_id[..self.chassis_id_len as usize]
    }

    /// Returns the Chassis ID as a [`MacAddr`] when subtype is [`LLDP_CHASSIS_SUBTYPE_MAC`] and
    /// length is `6`.
    pub const fn chassis_mac(&self) -> Option<MacAddr> {
        if self.chassis_id_subtype == LLDP_CHASSIS_SUBTYPE_MAC && self.chassis_id_len == 6 {
            Some(MacAddr::new([
                self.chassis_id[0],
                self.chassis_id[1],
                self.chassis_id[2],
                self.chassis_id[3],
                self.chassis_id[4],
                self.chassis_id[5],
            ]))
        } else {
            None
        }
    }

    /// Returns the Port ID subtype octet.
    pub const fn port_id_subtype(&self) -> u8 {
        self.port_id_subtype
    }

    /// Returns the stored Port ID bytes (excluding the subtype octet).
    pub fn port_id(&self) -> &[u8] {
        &self.port_id[..self.port_id_len as usize]
    }

    /// Returns the Port ID as a [`MacAddr`] when subtype is [`LLDP_PORT_SUBTYPE_MAC`] and length
    /// is `6`.
    pub const fn port_mac(&self) -> Option<MacAddr> {
        if self.port_id_subtype == LLDP_PORT_SUBTYPE_MAC && self.port_id_len == 6 {
            Some(MacAddr::new([
                self.port_id[0],
                self.port_id[1],
                self.port_id[2],
                self.port_id[3],
                self.port_id[4],
                self.port_id[5],
            ]))
        } else {
            None
        }
    }

    /// Returns the Port ID as UTF-8 when subtype is [`LLDP_PORT_SUBTYPE_IF_NAME`].
    pub fn port_id_str(&self) -> Option<&str> {
        if self.port_id_subtype == LLDP_PORT_SUBTYPE_IF_NAME && self.port_id_len > 0 {
            core::str::from_utf8(self.port_id()).ok()
        } else {
            None
        }
    }

    /// Returns the optional System Name string, if present and valid UTF-8.
    pub fn system_name(&self) -> Option<&str> {
        if self.system_name_len == 0 {
            None
        } else {
            core::str::from_utf8(&self.system_name[..self.system_name_len as usize]).ok()
        }
    }

    /// Returns the optional System Description string, if present and valid UTF-8.
    pub fn system_desc(&self) -> Option<&str> {
        if self.system_desc_len == 0 {
            None
        } else {
            core::str::from_utf8(&self.system_desc[..self.system_desc_len as usize]).ok()
        }
    }

    /// Returns the optional IPv4 Management Address advertised by this neighbor.
    pub const fn mgmt_ipv4(&self) -> Option<Ipv4Addr> {
        self.mgmt_ipv4
    }

    /// Returns the optional `ifIndex` accompanying [`Self::mgmt_ipv4`].
    pub const fn mgmt_if_index(&self) -> Option<u32> {
        self.mgmt_if_index
    }

    /// Returns the advertised Time To Live in seconds.
    pub const fn ttl_secs(&self) -> u16 {
        self.ttl_secs
    }

    /// Returns the monotonic millisecond timestamp when this neighbor was last heard.
    pub const fn last_seen_ms(&self) -> u32 {
        self.last_seen_ms
    }

    /// Returns the wrap-safe 32-bit monotonic millisecond deadline when this entry expires.
    pub const fn expires_at_ms(&self) -> u32 {
        self.expires_at_ms
    }

    /// Returns `true` when this neighbor entry has expired at wrap-safe monotonic time `now_ms`.
    pub const fn is_expired(&self, now_ms: u32) -> bool {
        is_time_due(now_ms, self.expires_at_ms)
    }

    /// Returns the remaining lifetime in milliseconds at `now_ms`, or `0` if expired.
    pub const fn remaining_ttl_ms(&self, now_ms: u32) -> u32 {
        if self.is_expired(now_ms) {
            0
        } else {
            self.expires_at_ms.wrapping_sub(now_ms)
        }
    }
}

/// Outcome of processing an incoming LLDP frame in [`LldpNeighborTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LldpNeighborEvent {
    /// Inserted a new neighbor into the given slot index.
    Added(usize),
    /// Refreshed an existing neighbor at the given slot index.
    Updated(usize),
    /// Removed an existing neighbor at the given slot index on a `TTL = 0` shutdown LLDPDU.
    Evicted(usize),
    /// Frame was non-LLDP, own-MAC echo, malformed, shutdown for an unknown peer, or table has
    /// zero capacity.
    Ignored,
}

/// Saturating receive statistics and live occupancy gauge for [`LldpNeighborTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LldpNeighborStats {
    /// Total valid LLDP frames accepted (including shutdown LLDPDUs).
    pub frames_accepted: u32,
    /// Total Ethernet frames carrying [`ETHERTYPE_LLDP`] rejected as malformed.
    pub frames_rejected: u32,
    /// Total new neighbors inserted into the table.
    pub neighbors_added: u32,
    /// Total existing neighbors refreshed in place.
    pub neighbors_updated: u32,
    /// Total neighbors removed by a `TTL = 0` shutdown LLDPDU.
    pub neighbors_evicted_shutdown: u32,
    /// Total live neighbors evicted when the table was full.
    pub neighbors_evicted_capacity: u32,
    /// Total neighbors removed after their TTL elapsed.
    pub neighbors_expired: u32,
    /// Current number of occupied neighbor slots.
    pub active_neighbors: u16,
}

impl LldpNeighborStats {
    /// Returns zeroed neighbor table statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            frames_accepted: 0,
            frames_rejected: 0,
            neighbors_added: 0,
            neighbors_updated: 0,
            neighbors_evicted_shutdown: 0,
            neighbors_evicted_capacity: 0,
            neighbors_expired: 0,
            active_neighbors: 0,
        }
    }
}

/// Fixed-capacity zero-allocation IEEE 802.1AB LLDP neighbor table.
///
/// Tracks up to `MAX_NEIGHBORS` active link-layer neighbors inline, keyed by IEEE 802.1AB
/// §9.2.5.12 MSAP identifier `(chassis_id_subtype, chassis_id, port_id_subtype, port_id)`.
/// Ages entries using wrap-safe 32-bit millisecond deadlines, evicts immediately on `TTL = 0`
/// shutdown frames, and evicts the oldest entry deterministically when full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LldpNeighborTable<const MAX_NEIGHBORS: usize = DEFAULT_LLDP_MAX_NEIGHBORS> {
    slots: [Option<LldpNeighbor>; MAX_NEIGHBORS],
    stats: LldpNeighborStats,
}

impl<const MAX_NEIGHBORS: usize> LldpNeighborTable<MAX_NEIGHBORS> {
    /// Creates an empty LLDP neighbor table usable in `const` and `static` contexts.
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_NEIGHBORS],
            stats: LldpNeighborStats::zero(),
        }
    }

    /// Returns the fixed maximum number of neighbor slots (`MAX_NEIGHBORS`).
    pub const fn capacity(&self) -> usize {
        MAX_NEIGHBORS
    }

    /// Ingests a pre-validated [`LldpFrameRef`] at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Ignores frames whose `src_mac` matches `local_mac`. Prunes expired entries before lookup
    /// and insertion. A `TTL = 0` shutdown frame evicts a matching neighbor immediately. When
    /// full, evicts the entry with the largest wrap-safe elapsed age since `last_seen_ms`
    /// (breaking ties by lowest slot index).
    pub fn ingest_parsed(
        &mut self,
        parsed: &LldpFrameRef<'_>,
        local_mac: Option<MacAddr>,
        now_ms: u32,
    ) -> LldpNeighborEvent {
        if local_mac == Some(parsed.src_mac) {
            return LldpNeighborEvent::Ignored;
        }

        let _ = self.prune_expired(now_ms);

        let chassis_bytes = truncated_chassis_id(parsed.chassis_id);
        let port_bytes = truncated_port_id(parsed.port_id_subtype, parsed.port_id);

        let existing_idx = self.find_slot(
            parsed.chassis_id_subtype,
            chassis_bytes,
            parsed.port_id_subtype,
            port_bytes,
        );

        if parsed.ttl_secs == 0 {
            self.stats.frames_accepted = self.stats.frames_accepted.saturating_add(1);
            if let Some(idx) = existing_idx {
                self.slots[idx] = None;
                self.stats.neighbors_evicted_shutdown =
                    self.stats.neighbors_evicted_shutdown.saturating_add(1);
                self.recompute_active_neighbors();
                return LldpNeighborEvent::Evicted(idx);
            }
            return LldpNeighborEvent::Ignored;
        }

        if MAX_NEIGHBORS == 0 {
            return LldpNeighborEvent::Ignored;
        }

        self.stats.frames_accepted = self.stats.frames_accepted.saturating_add(1);
        let entry = LldpNeighbor::from_parsed(parsed, chassis_bytes, port_bytes, now_ms);

        if let Some(idx) = existing_idx {
            self.slots[idx] = Some(entry);
            self.stats.neighbors_updated = self.stats.neighbors_updated.saturating_add(1);
            return LldpNeighborEvent::Updated(idx);
        }

        let mut free_idx: Option<usize> = None;
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.is_none() {
                free_idx = Some(i);
                break;
            }
        }

        let target_idx = if let Some(idx) = free_idx {
            idx
        } else {
            let mut oldest_idx = 0usize;
            let mut oldest_age = 0u32;
            for (i, slot) in self.slots.iter().enumerate() {
                if let Some(existing) = slot {
                    let age = now_ms.wrapping_sub(existing.last_seen_ms);
                    if i == 0 || age > oldest_age {
                        oldest_idx = i;
                        oldest_age = age;
                    }
                }
            }
            self.stats.neighbors_evicted_capacity =
                self.stats.neighbors_evicted_capacity.saturating_add(1);
            oldest_idx
        };

        self.slots[target_idx] = Some(entry);
        self.stats.neighbors_added = self.stats.neighbors_added.saturating_add(1);
        self.recompute_active_neighbors();
        LldpNeighborEvent::Added(target_idx)
    }

    /// Inspects an untrusted incoming Ethernet II frame and updates the neighbor table.
    ///
    /// Frames shorter than [`ETHERNET_HEADER_LEN`] or carrying an EtherType other than
    /// [`ETHERTYPE_LLDP`] return [`LldpNeighborEvent::Ignored`] without modifying statistics.
    /// Malformed LLDP frames increment [`LldpNeighborStats::frames_rejected`] and return
    /// [`LldpNeighborEvent::Ignored`].
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        local_mac: Option<MacAddr>,
        now_ms: u32,
    ) -> LldpNeighborEvent {
        if frame.len() < ETHERNET_HEADER_LEN {
            return LldpNeighborEvent::Ignored;
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        if ethertype != ETHERTYPE_LLDP {
            return LldpNeighborEvent::Ignored;
        }
        match parse_lldp_frame(frame) {
            Ok(parsed) => self.ingest_parsed(&parsed, local_mac, now_ms),
            Err(_) => {
                self.stats.frames_rejected = self.stats.frames_rejected.saturating_add(1);
                LldpNeighborEvent::Ignored
            }
        }
    }

    /// Removes all entries whose TTL has expired at `now_ms` and returns the number pruned.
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
        if removed > 0 {
            let delta = u32::try_from(removed).unwrap_or(u32::MAX);
            self.stats.neighbors_expired = self.stats.neighbors_expired.saturating_add(delta);
            self.recompute_active_neighbors();
        }
        removed
    }

    /// Removes all stored neighbors and zeroes [`LldpNeighborStats::active_neighbors`] while
    /// preserving cumulative counters.
    pub fn clear(&mut self) {
        self.slots = [None; MAX_NEIGHBORS];
        self.stats.active_neighbors = 0;
    }

    /// Resets cumulative statistics to zero while preserving the live `active_neighbors` count.
    pub fn reset_stats(&mut self) {
        self.stats = LldpNeighborStats::zero();
        self.recompute_active_neighbors();
    }

    /// Returns the number of non-expired neighbors at wrap-safe monotonic time `now_ms`.
    pub fn len(&self, now_ms: u32) -> usize {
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

    /// Returns `true` when no non-expired neighbors exist at `now_ms`.
    pub fn is_empty(&self, now_ms: u32) -> bool {
        self.len(now_ms) == 0
    }

    /// Copies up to `out.len()` non-expired neighbors at `now_ms` into `out` and returns the
    /// number of entries written.
    pub fn snapshot(&self, now_ms: u32, out: &mut [LldpNeighbor]) -> usize {
        let mut written = 0usize;
        for slot in &self.slots {
            if written >= out.len() {
                break;
            }
            if let Some(entry) = slot
                && !entry.is_expired(now_ms)
            {
                out[written] = *entry;
                written += 1;
            }
        }
        written
    }

    /// Finds the first non-expired neighbor at `now_ms` whose Chassis ID MAC matches `mac`.
    pub fn find_by_chassis_mac(&self, mac: MacAddr, now_ms: u32) -> Option<&LldpNeighbor> {
        for slot in &self.slots {
            if let Some(entry) = slot
                && !entry.is_expired(now_ms)
                && entry.chassis_mac() == Some(mac)
            {
                return Some(entry);
            }
        }
        None
    }

    /// Finds the first non-expired neighbor at `now_ms` whose Management IPv4 matches `ip`.
    pub fn find_by_mgmt_ipv4(&self, ip: Ipv4Addr, now_ms: u32) -> Option<&LldpNeighbor> {
        for slot in &self.slots {
            if let Some(entry) = slot
                && !entry.is_expired(now_ms)
                && entry.mgmt_ipv4() == Some(ip)
            {
                return Some(entry);
            }
        }
        None
    }

    /// Finds the first non-expired neighbor at `now_ms` whose System Name equals `name`.
    pub fn find_by_system_name(&self, name: &str, now_ms: u32) -> Option<&LldpNeighbor> {
        for slot in &self.slots {
            if let Some(entry) = slot
                && !entry.is_expired(now_ms)
                && entry.system_name() == Some(name)
            {
                return Some(entry);
            }
        }
        None
    }

    /// Iterates over all non-expired neighbors at `now_ms`.
    pub fn iter(&self, now_ms: u32) -> impl Iterator<Item = &LldpNeighbor> {
        self.slots
            .iter()
            .flatten()
            .filter(move |entry| !entry.is_expired(now_ms))
    }

    /// Returns a copy of cumulative receive statistics and live occupancy.
    pub const fn stats(&self) -> LldpNeighborStats {
        self.stats
    }

    fn find_slot(
        &self,
        chassis_id_subtype: u8,
        chassis_id: &[u8],
        port_id_subtype: u8,
        port_id: &[u8],
    ) -> Option<usize> {
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(entry) = slot
                && entry.chassis_id_subtype == chassis_id_subtype
                && entry.chassis_id() == chassis_id
                && entry.port_id_subtype == port_id_subtype
                && entry.port_id() == port_id
            {
                return Some(i);
            }
        }
        None
    }

    fn recompute_active_neighbors(&mut self) {
        let mut count = 0usize;
        for slot in &self.slots {
            if slot.is_some() {
                count += 1;
            }
        }
        self.stats.active_neighbors = u16::try_from(count).unwrap_or(u16::MAX);
    }
}

impl<const MAX_NEIGHBORS: usize> Default for LldpNeighborTable<MAX_NEIGHBORS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::ETHERTYPE_IPV4;

    const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const MGMT_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const ALT_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);

    #[test]
    fn const_construction_and_clamping() {
        const ADV: LldpAdvertiser = LldpAdvertiser::new(SRC_MAC)
            .with_tx_interval_ms(50)
            .with_ttl_secs(0)
            .with_mgmt_ipv4(Some(Ipv4Addr::UNSPECIFIED))
            .with_mgmt_if_index(3)
            .with_port_name("eth0")
            .with_system_name("node-01")
            .with_system_desc("lemnos-mcu")
            .with_enabled(true);
        const STATS: LldpStats = ADV.stats();
        const NEXT: Option<u32> = ADV.next_action_ms();

        let stats = STATS;
        let next = NEXT;
        assert_eq!(ADV.src_mac(), SRC_MAC);
        assert_eq!(ADV.tx_interval_ms(), MIN_LLDP_TX_INTERVAL_MS);
        assert_eq!(ADV.ttl_secs(), 1);
        assert_eq!(ADV.mgmt_ipv4(), None);
        assert_eq!(ADV.mgmt_if_index(), 3);
        assert_eq!(ADV.port_name(), Some("eth0"));
        assert_eq!(ADV.system_name(), Some("node-01"));
        assert_eq!(ADV.system_desc(), Some("lemnos-mcu"));
        assert!(ADV.is_enabled());
        assert!(!ADV.is_shutdown_pending());
        assert_eq!(stats, LldpStats::zero());
        assert_eq!(next, Some(0));
    }

    #[test]
    fn build_and_parse_full_and_minimal_frames_roundtrip() {
        let mut buf = [0u8; 256];

        // Full frame with port interface name, system name, system desc, and IPv4 management addr.
        let full_len = build_lldp_frame(
            SRC_MAC,
            Some("eth0"),
            DEFAULT_LLDP_TTL_SECS,
            Some("node-01"),
            Some("lemnos-mcu rmii0"),
            Some(MGMT_IP),
            2,
            &mut buf,
        )
        .unwrap();

        let parsed = parse_lldp_frame(&buf[..full_len]).unwrap();
        assert_eq!(parsed.src_mac, SRC_MAC);
        assert_eq!(parsed.dst_mac, LLDP_NEAREST_BRIDGE_MAC);
        assert_eq!(parsed.chassis_id_subtype, LLDP_CHASSIS_SUBTYPE_MAC);
        assert_eq!(parsed.chassis_mac(), Some(SRC_MAC));
        assert_eq!(parsed.port_id_subtype, LLDP_PORT_SUBTYPE_IF_NAME);
        assert_eq!(parsed.port_id_str(), Some("eth0"));
        assert_eq!(parsed.port_mac(), None);
        assert_eq!(parsed.ttl_secs, DEFAULT_LLDP_TTL_SECS);
        assert!(!parsed.is_shutdown());
        assert_eq!(parsed.port_desc_str(), None);
        assert_eq!(parsed.system_name_str(), Some("node-01"));
        assert_eq!(parsed.system_desc_str(), Some("lemnos-mcu rmii0"));
        assert_eq!(parsed.mgmt_ipv4, Some(MGMT_IP));
        assert_eq!(parsed.mgmt_if_index, Some(2));

        // Minimal frame (MAC port ID, no optional TLVs) + trailing Ethernet 60-byte zero padding.
        let mut padded = [0u8; 64];
        let min_len = build_lldp_frame(SRC_MAC, None, 0, None, None, None, 1, &mut padded).unwrap();
        // 14 (Eth) + 9 (Chassis MAC) + 9 (Port MAC) + 4 (TTL) + 2 (End) = 38 bytes.
        assert_eq!(min_len, 38);
        assert_eq!(padded[min_len - 2..min_len], [0x00, 0x00]);
        // Parse with 60-byte Ethernet padding trailing after End Of LLDPDU.
        let parsed_padded = parse_lldp_frame(&padded[..60]).unwrap();
        assert_eq!(parsed_padded.chassis_mac(), Some(SRC_MAC));
        assert_eq!(parsed_padded.port_id_subtype, LLDP_PORT_SUBTYPE_MAC);
        assert_eq!(parsed_padded.port_mac(), Some(SRC_MAC));
        assert_eq!(parsed_padded.port_id_str(), None);
        assert!(parsed_padded.is_shutdown());
        assert_eq!(parsed_padded.system_name, None);
        assert_eq!(parsed_padded.system_desc, None);
        assert_eq!(parsed_padded.mgmt_ipv4, None);
        assert_eq!(parsed_padded.mgmt_if_index, None);

        // Buffer too small fails cleanly; oversized strings and 0.0.0.0 fail with INVALID_ARGUMENT.
        assert_eq!(
            build_lldp_frame(SRC_MAC, None, 120, None, None, None, 1, &mut buf[..37]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            build_lldp_frame(
                SRC_MAC,
                None,
                120,
                None,
                None,
                Some(Ipv4Addr::UNSPECIFIED),
                1,
                &mut buf
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        let too_long = [b'a'; 256];
        let too_long_str = core::str::from_utf8(&too_long).unwrap();
        assert_eq!(
            build_lldp_frame(
                SRC_MAC,
                Some(too_long_str),
                120,
                None,
                None,
                None,
                1,
                &mut buf
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_lldp_frame(
                SRC_MAC,
                None,
                120,
                Some(too_long_str),
                None,
                None,
                1,
                &mut buf
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_lldp_frame(
                SRC_MAC,
                None,
                120,
                None,
                Some(too_long_str),
                None,
                1,
                &mut buf
            ),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn parse_rejects_malformed_and_skips_unknown_optional_tlvs() {
        let mut buf = [0u8; 128];
        let base_len = build_lldp_frame(
            SRC_MAC,
            Some("eth0"),
            120,
            Some("node-01"),
            None,
            Some(MGMT_IP),
            1,
            &mut buf,
        )
        .unwrap();

        // 1. Non-LLDP EtherType -> NOT_SUPPORTED.
        let mut non_lldp = buf;
        non_lldp[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(
            parse_lldp_frame(&non_lldp[..base_len]),
            Err(Status::NOT_SUPPORTED)
        );

        // 2. Too short -> INVALID_ARGUMENT.
        assert_eq!(
            parse_lldp_frame(&buf[..LLDP_MIN_FRAME_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 3. Wrong mandatory TLV order (Port ID before Chassis ID).
        let mut bad_order = [0u8; 64];
        bad_order[..14].copy_from_slice(&buf[..14]);
        let mut p = 14;
        // Put Port ID first (type 2, len 2)
        bad_order[p..p + 2].copy_from_slice(&((2u16 << 9) | 2).to_be_bytes());
        bad_order[p + 2..p + 4].copy_from_slice(&[LLDP_PORT_SUBTYPE_IF_NAME, b'0']);
        p += 4;
        // Chassis ID second (type 1, len 2)
        bad_order[p..p + 2].copy_from_slice(&((1u16 << 9) | 2).to_be_bytes());
        bad_order[p + 2..p + 4].copy_from_slice(&[7, b'a']);
        p += 4;
        // TTL (type 3, len 2)
        bad_order[p..p + 2].copy_from_slice(&((3u16 << 9) | 2).to_be_bytes());
        bad_order[p + 2..p + 4].copy_from_slice(&120u16.to_be_bytes());
        p += 4;
        // End (0, 0)
        bad_order[p..p + 2].copy_from_slice(&[0, 0]);
        p += 2;
        assert_eq!(
            parse_lldp_frame(&bad_order[..p]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 4. Missing End Of LLDPDU TLV -> INVALID_ARGUMENT.
        assert_eq!(
            parse_lldp_frame(&buf[..base_len - 2]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 5. End Of LLDPDU with non-zero length -> INVALID_ARGUMENT.
        let mut bad_end = buf;
        bad_end[base_len - 2..base_len].copy_from_slice(&[0x00, 0x01]);
        bad_end[base_len] = 0xAA;
        assert_eq!(
            parse_lldp_frame(&bad_end[..base_len + 1]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 6. Duplicate mandatory TTL TLV -> INVALID_ARGUMENT.
        let mut dup_ttl = buf;
        let end_pos = base_len - 2;
        dup_ttl[end_pos..end_pos + 4].copy_from_slice(&[0x06, 0x02, 0x00, 0x3C]);
        dup_ttl[end_pos + 4..end_pos + 6].copy_from_slice(&[0x00, 0x00]);
        assert_eq!(
            parse_lldp_frame(&dup_ttl[..end_pos + 6]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 7. Malformed Management Address TLV (oid_len overflows TLV value length) -> INVALID_ARGUMENT.
        let mut bad_mgmt = [0u8; 64];
        bad_mgmt[..14].copy_from_slice(&buf[..14]);
        let mut m = 14;
        // Minimal valid Chassis (type 1, len 2), Port (type 2, len 2), TTL (type 3, len 2).
        bad_mgmt[m..m + 4].copy_from_slice(&[0x02, 0x02, 7, b'c']);
        m += 4;
        bad_mgmt[m..m + 4].copy_from_slice(&[0x04, 0x02, 5, b'p']);
        m += 4;
        bad_mgmt[m..m + 4].copy_from_slice(&[0x06, 0x02, 0x00, 0x78]);
        m += 4;
        // Mgmt Addr TLV (type 8, len 12) with oid_len = 5 (does not match TLV length 12).
        bad_mgmt[m..m + 2].copy_from_slice(&((8u16 << 9) | 12).to_be_bytes());
        bad_mgmt[m + 2..m + 14].copy_from_slice(&[5, 1, 192, 168, 1, 1, 2, 0, 0, 0, 1, 5]);
        m += 14;
        bad_mgmt[m..m + 2].copy_from_slice(&[0, 0]);
        m += 2;
        assert_eq!(
            parse_lldp_frame(&bad_mgmt[..m]),
            Err(Status::INVALID_ARGUMENT)
        );

        // 8. Unknown optional TLVs (System Capabilities type 7, Org-Specific type 127) + Port Desc
        //    (type 4) are skipped/parsed cleanly, including minimum 28-byte frame without them.
        let mut with_unknown = [0u8; 96];
        with_unknown[..14].copy_from_slice(&buf[..14]);
        let mut u = 14;
        with_unknown[u..u + 4].copy_from_slice(&[0x02, 0x02, 7, b'c']);
        u += 4;
        with_unknown[u..u + 4].copy_from_slice(&[0x04, 0x02, 5, b'p']);
        u += 4;
        with_unknown[u..u + 4].copy_from_slice(&[0x06, 0x02, 0x00, 0x78]);
        u += 4;
        // Port Desc (type 4, len 4): "rmii"
        with_unknown[u..u + 2].copy_from_slice(&((4u16 << 9) | 4).to_be_bytes());
        with_unknown[u + 2..u + 6].copy_from_slice(b"rmii");
        u += 6;
        // System Capabilities (type 7, len 4)
        with_unknown[u..u + 2].copy_from_slice(&((7u16 << 9) | 4).to_be_bytes());
        with_unknown[u + 2..u + 6].copy_from_slice(&[0x00, 0x14, 0x00, 0x14]);
        u += 6;
        // Org-Specific (type 127, len 5)
        with_unknown[u..u + 2].copy_from_slice(&((127u16 << 9) | 5).to_be_bytes());
        with_unknown[u + 2..u + 7].copy_from_slice(&[0x00, 0x80, 0xC2, 0x01, 0x00]);
        u += 7;
        // End Of LLDPDU
        with_unknown[u..u + 2].copy_from_slice(&[0, 0]);
        u += 2;
        let parsed_unknown = parse_lldp_frame(&with_unknown[..u]).unwrap();
        assert_eq!(parsed_unknown.chassis_id, b"c");
        assert_eq!(parsed_unknown.port_id_str(), Some("p"));
        assert_eq!(parsed_unknown.port_desc_str(), Some("rmii"));
        assert_eq!(parsed_unknown.ttl_secs, 120);
    }

    #[test]
    fn advertiser_schedule_ip_refresh_shutdown_and_wraparound() {
        let mut adv = LldpAdvertiser::new(SRC_MAC)
            .with_port_name("eth0")
            .with_system_name("node-01")
            .with_system_desc("lemnos-mcu")
            .with_tx_interval_ms(5_000)
            .with_ttl_secs(60);
        let mut buf = [0u8; 256];

        // 1. Initial poll emits immediately without management IPv4.
        assert_eq!(adv.next_action_ms(), Some(0));
        let len1 = adv.poll_tx(1_000, &mut buf).unwrap().unwrap();
        let f1 = parse_lldp_frame(&buf[..len1]).unwrap();
        assert_eq!(f1.ttl_secs, 60);
        assert_eq!(f1.mgmt_ipv4, None);
        assert_eq!(adv.next_action_ms(), Some(6_000));
        assert_eq!(adv.poll_tx(5_999, &mut buf), Ok(None));

        // 2. Management IPv4 arrives -> schedules immediate refresh at t = 2_000.
        adv.set_mgmt_ipv4(Some(MGMT_IP), 2_000);
        assert_eq!(adv.next_action_ms(), Some(2_000));
        // Duplicate IPv4 set does not disturb schedule after emit.
        let len2 = adv.poll_tx(2_000, &mut buf).unwrap().unwrap();
        let f2 = parse_lldp_frame(&buf[..len2]).unwrap();
        assert_eq!(f2.mgmt_ipv4, Some(MGMT_IP));
        assert_eq!(f2.mgmt_if_index, Some(1));
        assert_eq!(adv.next_action_ms(), Some(7_000));
        adv.set_mgmt_ipv4(Some(MGMT_IP), 2_500);
        assert_eq!(adv.next_action_ms(), Some(7_000));

        // 3. Periodic cadence fires at 7_000 (5 ms late -> still anchors to 12_000, zero drift).
        let len3 = adv.poll_tx(7_005, &mut buf).unwrap().unwrap();
        assert_eq!(len3, len2);
        assert_eq!(adv.next_action_ms(), Some(12_000));

        // 4. Buffer too small during shutdown preserves shutdown_pending until retry succeeds.
        adv.schedule_shutdown();
        assert!(adv.is_shutdown_pending());
        assert_eq!(adv.next_action_ms(), Some(0));
        assert_eq!(
            adv.poll_tx(8_000, &mut buf[..16]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert!(adv.is_shutdown_pending());
        let sd_len = adv.poll_tx(8_000, &mut buf).unwrap().unwrap();
        let f_sd = parse_lldp_frame(&buf[..sd_len]).unwrap();
        assert!(f_sd.is_shutdown());
        assert_eq!(f_sd.ttl_secs, 0);
        assert!(!adv.is_shutdown_pending());
        // Remains silent after shutdown until re-armed.
        assert_eq!(adv.next_action_ms(), None);
        assert_eq!(adv.poll_tx(50_000, &mut buf), Ok(None));

        assert_eq!(adv.stats().frames_sent, 4);
        assert_eq!(adv.stats().shutdown_frames_sent, 1);
        assert_eq!(adv.stats().max_frame_len, len2 as u16);

        // 5. Link-up across u32::MAX wraparound resumes cleanly.
        adv.reset_stats();
        assert_eq!(adv.stats(), LldpStats::zero());
        let t0 = u32::MAX - 1_000;
        adv.on_link_up(t0);
        adv.set_mgmt_ipv4(Some(ALT_IP), t0);
        assert_eq!(adv.next_action_ms(), Some(t0));
        assert!(adv.poll_tx(t0, &mut buf).unwrap().is_some());
        let expected_next = t0.wrapping_add(5_000);
        assert_eq!(expected_next, 3_999);
        assert_eq!(adv.next_action_ms(), Some(3_999));
        assert_eq!(adv.poll_tx(u32::MAX, &mut buf), Ok(None));
        assert_eq!(adv.poll_tx(3_998, &mut buf), Ok(None));
        assert!(adv.poll_tx(3_999, &mut buf).unwrap().is_some());
        assert_eq!(adv.stats().frames_sent, 2);
    }

    #[test]
    fn utf8_const_truncation_preserves_char_boundary() {
        // 63 ASCII bytes + 3-byte UTF-8 character ('€') = 66 bytes; must truncate to 63 bytes.
        let s = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa€";
        assert_eq!(s.len(), 66);
        let adv = LldpAdvertiser::new(SRC_MAC).with_system_desc(s);
        let stored = adv.system_desc().unwrap();
        assert_eq!(stored.len(), 63);
        assert!(stored.bytes().all(|b| b == b'a'));
    }

    #[test]
    fn neighbor_table_const_init_add_update_lookup_and_shutdown() {
        const EMPTY_TABLE: LldpNeighborTable = LldpNeighborTable::new();
        const EMPTY_STATS: LldpNeighborStats = EMPTY_TABLE.stats();
        const EMPTY_ENTRY: LldpNeighbor = LldpNeighbor::EMPTY;
        const SW_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
        const SW_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 1);
        const SW_IP_V2: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 2);

        let empty_stats = EMPTY_STATS;
        assert_eq!(empty_stats, LldpNeighborStats::zero());
        assert_eq!(EMPTY_TABLE.capacity(), DEFAULT_LLDP_MAX_NEIGHBORS);
        assert_eq!(EMPTY_ENTRY.src_mac(), MacAddr::ZERO);
        assert_eq!(EMPTY_ENTRY.chassis_mac(), None);
        assert_eq!(EMPTY_ENTRY.port_mac(), None);
        assert_eq!(EMPTY_ENTRY.port_id_str(), None);
        assert_eq!(EMPTY_ENTRY.system_name(), None);
        assert_eq!(EMPTY_ENTRY.system_desc(), None);
        assert_eq!(EMPTY_ENTRY.mgmt_ipv4(), None);
        assert_eq!(EMPTY_ENTRY.mgmt_if_index(), None);

        let mut table: LldpNeighborTable<4> = LldpNeighborTable::default();
        assert!(table.is_empty(1_000));
        assert_eq!(table.len(1_000), 0);

        let mut buf = [0u8; 256];
        let len1 = build_lldp_frame(
            SW_MAC,
            Some("Gi0/1"),
            120,
            Some("sw-poe-01"),
            Some("managed-poe-switch"),
            Some(SW_IP),
            7,
            &mut buf,
        )
        .unwrap();

        // 1. Add neighbor.
        assert_eq!(
            table.handle_ethernet_frame(&buf[..len1], Some(SRC_MAC), 1_000),
            LldpNeighborEvent::Added(0)
        );
        assert_eq!(table.len(1_000), 1);
        assert!(!table.is_empty(1_000));
        let n = table.find_by_chassis_mac(SW_MAC, 1_000).unwrap();
        assert_eq!(n.src_mac(), SW_MAC);
        assert_eq!(n.chassis_id_subtype(), LLDP_CHASSIS_SUBTYPE_MAC);
        assert_eq!(n.chassis_id(), &SW_MAC.octets());
        assert_eq!(n.chassis_mac(), Some(SW_MAC));
        assert_eq!(n.port_id_subtype(), LLDP_PORT_SUBTYPE_IF_NAME);
        assert_eq!(n.port_id(), b"Gi0/1");
        assert_eq!(n.port_mac(), None);
        assert_eq!(n.port_id_str(), Some("Gi0/1"));
        assert_eq!(n.system_name(), Some("sw-poe-01"));
        assert_eq!(n.system_desc(), Some("managed-poe-switch"));
        assert_eq!(n.mgmt_ipv4(), Some(SW_IP));
        assert_eq!(n.mgmt_if_index(), Some(7));
        assert_eq!(n.ttl_secs(), 120);
        assert_eq!(n.last_seen_ms(), 1_000);
        assert_eq!(n.expires_at_ms(), 121_000);
        assert!(!n.is_expired(120_999));
        assert_eq!(n.remaining_ttl_ms(11_000), 110_000);
        assert!(n.is_expired(121_000));
        assert_eq!(n.remaining_ttl_ms(121_000), 0);

        assert_eq!(
            table.find_by_mgmt_ipv4(SW_IP, 1_000).unwrap().system_name(),
            Some("sw-poe-01")
        );
        assert_eq!(
            table
                .find_by_system_name("sw-poe-01", 1_000)
                .unwrap()
                .mgmt_ipv4(),
            Some(SW_IP)
        );

        // 2. Refresh same MSAP key (chassis + port) updates in place without adding a second slot.
        let len2 = build_lldp_frame(
            SW_MAC,
            Some("Gi0/1"),
            60,
            Some("sw-poe-01"),
            Some("managed-poe-switch-v2"),
            Some(SW_IP_V2),
            8,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..len2], Some(SRC_MAC), 5_000),
            LldpNeighborEvent::Updated(0)
        );
        assert_eq!(table.len(5_000), 1);
        let updated = table.find_by_mgmt_ipv4(SW_IP_V2, 5_000).unwrap();
        assert_eq!(updated.system_desc(), Some("managed-poe-switch-v2"));
        assert_eq!(updated.ttl_secs(), 60);
        assert_eq!(updated.expires_at_ms(), 65_000);

        // 3. Same chassis MAC with a different port ID (MAC subtype) takes a separate MSAP slot.
        let len3 = build_lldp_frame(
            SW_MAC,
            None,
            30,
            Some("sw-poe-01-alt"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..len3], Some(SRC_MAC), 6_000),
            LldpNeighborEvent::Added(1)
        );
        assert_eq!(table.len(6_000), 2);
        let mut snap = [LldpNeighbor::EMPTY; 4];
        assert_eq!(table.snapshot(6_000, &mut snap), 2);
        assert_eq!(snap[1].port_mac(), Some(SW_MAC));
        assert_eq!(table.iter(6_000).count(), 2);

        // 4. Own-MAC echo, non-LLDP frame, and malformed LLDP frame.
        let own_len = build_lldp_frame(
            SRC_MAC,
            Some("eth0"),
            120,
            Some("node-01"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..own_len], Some(SRC_MAC), 6_500),
            LldpNeighborEvent::Ignored
        );
        assert_eq!(table.stats().frames_accepted, 3);
        assert_eq!(table.stats().frames_rejected, 0);

        let mut non_lldp = [0u8; 64];
        non_lldp[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(
            table.handle_ethernet_frame(&non_lldp, Some(SRC_MAC), 6_500),
            LldpNeighborEvent::Ignored
        );
        assert_eq!(
            table.handle_ethernet_frame(&[0u8; 8], Some(SRC_MAC), 6_500),
            LldpNeighborEvent::Ignored
        );
        assert_eq!(table.stats().frames_rejected, 0);

        let mut malformed_lldp = [0u8; 32];
        malformed_lldp[12..14].copy_from_slice(&ETHERTYPE_LLDP.to_be_bytes());
        assert_eq!(
            table.handle_ethernet_frame(&malformed_lldp, Some(SRC_MAC), 6_500),
            LldpNeighborEvent::Ignored
        );
        assert_eq!(table.stats().frames_rejected, 1);

        // 5. TTL=0 shutdown frame evicts known neighbor; unknown shutdown returns Ignored.
        let sd_len =
            build_lldp_frame(SW_MAC, Some("Gi0/1"), 0, None, None, None, 1, &mut buf).unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..sd_len], Some(SRC_MAC), 7_000),
            LldpNeighborEvent::Evicted(0)
        );
        assert_eq!(table.len(7_000), 1);
        assert_eq!(table.stats().active_neighbors, 1);
        assert_eq!(table.stats().neighbors_evicted_shutdown, 1);
        assert_eq!(
            table.handle_ethernet_frame(&buf[..sd_len], Some(SRC_MAC), 7_010),
            LldpNeighborEvent::Ignored
        );
        assert_eq!(table.stats().frames_accepted, 5);

        // 6. reset_stats preserves active_neighbors; clear preserves cumulative counters.
        table.reset_stats();
        assert_eq!(table.stats().frames_accepted, 0);
        assert_eq!(table.stats().active_neighbors, 1);
        table.clear();
        assert_eq!(table.stats().active_neighbors, 0);
        assert!(table.is_empty(7_010));
    }

    #[test]
    fn neighbor_table_expiry_wraparound_capacity_eviction_and_zero_cap() {
        let mut table: LldpNeighborTable<2> = LldpNeighborTable::new();
        let mut buf = [0u8; 256];

        let mac_a = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x01]);
        let mac_b = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x02]);
        let mac_c = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x03]);
        let mac_d = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x04]);

        // Insert across u32::MAX wraparound.
        let t0 = u32::MAX - 2_000;
        let la = build_lldp_frame(
            mac_a,
            Some("Gi0/1"),
            10,
            Some("sw-a"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..la], None, t0),
            LldpNeighborEvent::Added(0)
        );
        let lb = build_lldp_frame(
            mac_b,
            Some("Gi0/2"),
            20,
            Some("sw-b"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..lb], None, t0.wrapping_add(1_000)),
            LldpNeighborEvent::Added(1)
        );

        // At t = 5_000 (7_001 ms after t0), both are still live; A is older than B.
        let t_mid = 5_000u32;
        assert_eq!(table.len(t_mid), 2);
        let lc = build_lldp_frame(
            mac_c,
            Some("Gi0/3"),
            30,
            Some("sw-c"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        // Full table evicts oldest entry (slot 0 = mac_a).
        assert_eq!(
            table.handle_ethernet_frame(&buf[..lc], None, t_mid),
            LldpNeighborEvent::Added(0)
        );
        assert_eq!(table.find_by_chassis_mac(mac_a, t_mid), None);
        assert!(table.find_by_chassis_mac(mac_b, t_mid).is_some());
        assert!(table.find_by_chassis_mac(mac_c, t_mid).is_some());
        assert_eq!(table.stats().neighbors_evicted_capacity, 1);

        // Tie-break on identical last_seen_ms chooses lowest slot index (slot 0).
        let lb2 = build_lldp_frame(
            mac_b,
            Some("Gi0/2"),
            20,
            Some("sw-b"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..lb2], None, 6_000),
            LldpNeighborEvent::Updated(1)
        );
        let lc2 = build_lldp_frame(
            mac_c,
            Some("Gi0/3"),
            30,
            Some("sw-c"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..lc2], None, 6_000),
            LldpNeighborEvent::Updated(0)
        );
        let ld = build_lldp_frame(
            mac_d,
            Some("Gi0/4"),
            15,
            Some("sw-d"),
            None,
            None,
            1,
            &mut buf,
        )
        .unwrap();
        assert_eq!(
            table.handle_ethernet_frame(&buf[..ld], None, 7_000),
            LldpNeighborEvent::Added(0)
        );
        assert_eq!(table.stats().neighbors_evicted_capacity, 2);

        // Expire slot 0 (7_000 + 15_000 = 22_000) while slot 1 (6_000 + 20_000 = 26_000) lives.
        assert_eq!(table.len(22_000), 1);
        assert_eq!(table.find_by_chassis_mac(mac_d, 22_000), None);
        assert_eq!(table.prune_expired(22_000), 1);
        assert_eq!(table.stats().neighbors_expired, 1);
        assert_eq!(table.stats().active_neighbors, 1);

        // Zero-capacity table ignores inserts safely without panicking.
        let mut zero: LldpNeighborTable<0> = LldpNeighborTable::new();
        assert_eq!(
            zero.handle_ethernet_frame(&buf[..ld], None, 22_000),
            LldpNeighborEvent::Ignored
        );
        assert_eq!(zero.len(22_000), 0);

        // Oversized UTF-8 port ID (> 64 bytes) truncates cleanly on char boundary and matches.
        let long_port = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa€";
        let lp = build_lldp_frame(
            mac_a,
            Some(long_port),
            60,
            Some(long_port),
            Some(long_port),
            None,
            1,
            &mut buf,
        )
        .unwrap();
        let mut trunc_tbl: LldpNeighborTable<2> = LldpNeighborTable::new();
        assert_eq!(
            trunc_tbl.handle_ethernet_frame(&buf[..lp], None, 100),
            LldpNeighborEvent::Added(0)
        );
        assert_eq!(
            trunc_tbl.handle_ethernet_frame(&buf[..lp], None, 200),
            LldpNeighborEvent::Updated(0)
        );
        let entry = trunc_tbl.find_by_chassis_mac(mac_a, 200).unwrap();
        assert_eq!(entry.port_id_str().unwrap().len(), 63);
        assert_eq!(entry.system_name().unwrap().len(), 63);
        assert_eq!(entry.system_desc().unwrap().len(), 63);
    }
}
