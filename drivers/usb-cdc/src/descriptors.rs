//! The descriptor set of the composite device: a CDC-ACM serial port on interfaces 0 and 1 and
//! a CDC-NCM network link on interfaces 2 and 3, each pair grouped by an interface association,
//! in the layout [`lemnos_hal::usb_descriptors`] defines.
//!
//! Sources: USB CDC 1.20 (class codes, functional descriptors), its PSTN subclass 1.2 (ACM) and
//! NCM subclass 1.0 (NCM), as Linux v7.3.5 `include/uapi/linux/usb/cdc.h` numbers them.

use lemnos_core::{Result, Status};

/// The serial port's notification endpoint, then its data endpoints.
pub const ACM_NOTIFY: u8 = 0x81;
pub const ACM_OUT: u8 = 0x02;
pub const ACM_IN: u8 = 0x82;
/// The network link's notification endpoint, then its data endpoints.
pub const NCM_NOTIFY: u8 = 0x83;
pub const NCM_OUT: u8 = 0x04;
pub const NCM_IN: u8 = 0x84;

/// Interface numbers.
pub const ACM_CONTROL: u8 = 0;
pub const ACM_DATA: u8 = 1;
pub const NCM_CONTROL: u8 = 2;
pub const NCM_DATA: u8 = 3;

/// Bytes the descriptor set takes at most: both speeds and the longest strings allowed.
pub const MAX_DESCRIPTORS: usize = 768;

/// The longest manufacturer, product or serial text, in characters.
pub const MAX_TEXT: usize = 63;

/// The largest NTB either side sends, and the largest datagram it carries.
pub const NTB_MAX: u32 = 2048;
pub const MAX_DATAGRAM: u16 = 1514;

const STRING_MAC: u8 = 4;
const CLASS_COMM: u8 = 0x02;
const CLASS_DATA: u8 = 0x0a;
const SUBCLASS_ACM: u8 = 0x02;
const SUBCLASS_NCM: u8 = 0x0d;
const PROTOCOL_NTB: u8 = 0x01;
const CS_INTERFACE: u8 = 0x24;
const ASSOCIATION: u8 = 0x0b;

/// What the host is told about the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub vendor_id: u16,
    pub product_id: u16,
    /// `bcdDevice`.
    pub release: u16,
    pub manufacturer: &'static str,
    pub product: &'static str,
    pub serial: &'static str,
    /// The MAC address the host's side of the network link takes (the NCM function's
    /// `iMACAddress`).
    pub host_mac: [u8; 6],
    /// What the device draws from the bus, in mA, at most 500.
    pub max_power_ma: u16,
}

struct Writer<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        let end = self.at + bytes.len();
        self.out
            .get_mut(self.at..end)
            .ok_or(Status::INVALID_ARGUMENT)?
            .copy_from_slice(bytes);
        self.at = end;
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<()> {
        let units = text.encode_utf16().count();
        if units == 0 || units > MAX_TEXT {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.put(&[(2 + units * 2) as u8, 3])?;
        for unit in text.encode_utf16() {
            self.put(&unit.to_le_bytes())?;
        }
        Ok(())
    }
}

fn endpoint(address: u8, attributes: u8, max_packet: u16, interval: u8) -> [u8; 7] {
    let [lo, hi] = max_packet.to_le_bytes();
    [7, 5, address, attributes, lo, hi, interval]
}

/// One configuration, at high speed when `high`.
fn configuration(w: &mut Writer<'_>, identity: &Identity, high: bool) -> Result<()> {
    let start = w.at;
    let bulk = if high { 512 } else { 64 };
    // 16 ms between notifications: 16 frames at full speed, 2^(8-1) microframes at high speed.
    let interval = if high { 8 } else { 16 };
    let power = (identity.max_power_ma.min(500) / 2) as u8;
    w.put(&[9, 2, 0, 0, 4, 1, 0, 0x80, power])?;

    // The serial port.
    w.put(&[
        8,
        ASSOCIATION,
        ACM_CONTROL,
        2,
        CLASS_COMM,
        SUBCLASS_ACM,
        0,
        0,
    ])?;
    w.put(&[9, 4, ACM_CONTROL, 0, 1, CLASS_COMM, SUBCLASS_ACM, 0, 0])?;
    w.put(&[5, CS_INTERFACE, 0x00, 0x20, 0x01])?; // header, CDC 1.20
    w.put(&[5, CS_INTERFACE, 0x01, 0x00, ACM_DATA])?; // call management
    w.put(&[4, CS_INTERFACE, 0x02, 0x02])?; // ACM: line coding and serial state
    w.put(&[5, CS_INTERFACE, 0x06, ACM_CONTROL, ACM_DATA])?; // union
    w.put(&endpoint(ACM_NOTIFY, 3, 16, interval))?;
    w.put(&[9, 4, ACM_DATA, 0, 2, CLASS_DATA, 0, 0, 0])?;
    w.put(&endpoint(ACM_OUT, 2, bulk, 0))?;
    w.put(&endpoint(ACM_IN, 2, bulk, 0))?;

    // The network link.
    w.put(&[
        8,
        ASSOCIATION,
        NCM_CONTROL,
        2,
        CLASS_COMM,
        SUBCLASS_NCM,
        0,
        0,
    ])?;
    w.put(&[9, 4, NCM_CONTROL, 0, 1, CLASS_COMM, SUBCLASS_NCM, 0, 0])?;
    w.put(&[5, CS_INTERFACE, 0x00, 0x20, 0x01])?; // header
    w.put(&[5, CS_INTERFACE, 0x06, NCM_CONTROL, NCM_DATA])?; // union
    let [seg_lo, seg_hi] = MAX_DATAGRAM.to_le_bytes();
    // Ethernet networking: the MAC string, no statistics, the segment size, no filters.
    w.put(&[
        13,
        CS_INTERFACE,
        0x0f,
        STRING_MAC,
        0,
        0,
        0,
        0,
        seg_lo,
        seg_hi,
        0,
        0,
        0,
    ])?;
    w.put(&[6, CS_INTERFACE, 0x1a, 0x00, 0x01, 0x00])?; // NCM 1.0, no optional requests
    w.put(&endpoint(NCM_NOTIFY, 3, 16, interval))?;
    // Alternate setting 0 has no endpoints: the host selects 1 to bring the link up.
    w.put(&[9, 4, NCM_DATA, 0, 0, CLASS_DATA, 0, PROTOCOL_NTB, 0])?;
    w.put(&[9, 4, NCM_DATA, 1, 2, CLASS_DATA, 0, PROTOCOL_NTB, 0])?;
    w.put(&endpoint(NCM_OUT, 2, bulk, 0))?;
    w.put(&endpoint(NCM_IN, 2, bulk, 0))?;

    let total = (w.at - start) as u16;
    w.out[start + 2..start + 4].copy_from_slice(&total.to_le_bytes());
    Ok(())
}

/// Writes the descriptor set into `out` and returns its length: the configuration at full
/// speed, and at high speed too when `high_speed`. `INVALID_ARGUMENT` for an empty text or one
/// longer than [`MAX_TEXT`], or an `out` too small ([`MAX_DESCRIPTORS`] is always enough).
pub fn write(identity: &Identity, high_speed: bool, out: &mut [u8]) -> Result<usize> {
    let mut w = Writer { out, at: 0 };
    let [vid_lo, vid_hi] = identity.vendor_id.to_le_bytes();
    let [pid_lo, pid_hi] = identity.product_id.to_le_bytes();
    let [rel_lo, rel_hi] = identity.release.to_le_bytes();
    // A composite device whose functions are grouped by interface associations.
    w.put(&[
        18, 1, 0x00, 0x02, 0xef, 0x02, 0x01, 64, vid_lo, vid_hi, pid_lo, pid_hi, rel_lo, rel_hi, 1,
        2, 3, 1,
    ])?;
    configuration(&mut w, identity, false)?;
    if high_speed {
        configuration(&mut w, identity, true)?;
    }
    w.put(&[4, 3, 0x09, 0x04])?; // English (United States)
    w.text(identity.manufacturer)?;
    w.text(identity.product)?;
    w.text(identity.serial)?;
    let mut mac = [0u8; 12];
    for (i, byte) in identity.host_mac.iter().enumerate() {
        mac[i * 2] = HEX[usize::from(byte >> 4)];
        mac[i * 2 + 1] = HEX[usize::from(byte & 0xf)];
    }
    // Twelve upper-case hex digits, as CDC 1.20 table 41 asks.
    w.text(core::str::from_utf8(&mac).map_err(|_| Status::INVALID_ARGUMENT)?)?;
    Ok(w.at)
}

const HEX: [u8; 16] = *b"0123456789ABCDEF";
