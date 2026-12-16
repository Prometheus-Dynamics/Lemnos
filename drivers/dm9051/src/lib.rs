//! `#![no_std]` driver for the Davicom DM9051 10/100BASE-TX SPI Ethernet MAC and PHY.
//!
//! Register map, SPI framing opcodes, internal Clause 22 PHY access (`EPCR`/`EPAR`/`EPDRL`/`EPDRH`),
//! and SRAM packet header format follow the Davicom DM9051 datasheet and the open-source Linux
//! mainline `drivers/net/ethernet/davicom/dm9051.c` driver.
//!
//! Status: `untested on board` (verified with a stateful SRAM + PHY SPI mock and RV32IMC LTO audit).

#![no_std]
#![forbid(unsafe_code)]

use lemnos_contract_net_link::{
    Ipv4Addr, LinkState, LinkTransport, MacAddr, NetLinkCounters, NetLinkSnapshot,
};
use lemnos_core::{Result, Status};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::spi::{Error as SpiError, ErrorKind as SpiErrorKind, Operation, SpiDevice};

/// Expected Davicom vendor ID (`VIDH:VIDL = 0x0A46`).
pub const VENDOR_ID: u16 = 0x0A46;

/// Expected DM9051 product ID (`PIDH:PIDL = 0x9051`).
pub const PRODUCT_ID: u16 = 0x9051;

/// Internal 10/100BASE-TX PHY address on the DM9051 MII bus (`1`).
pub const INTERNAL_PHY_ADDR: u8 = 1;

/// Minimum Ethernet II frame length excluding FCS (14-byte header).
pub const MIN_FRAME_LEN: usize = 14;

/// Maximum Ethernet II TX frame length excluding FCS (including optional 802.1Q VLAN tag).
pub const MAX_TX_FRAME_LEN: usize = 1518;

/// Maximum Ethernet II RX frame length excluding the 4-byte FCS.
pub const MAX_RX_FRAME_LEN: usize = 1518;

/// Ethernet CRC-32 FCS trailer length in bytes.
pub const FCS_LEN: usize = 4;

/// DM9051 4-byte RX SRAM packet status header length (`[rx_rdy, rx_status, len_lo, len_hi]`).
pub const RX_HEADER_LEN: usize = 4;

/// `MRCMDX` byte indicating a valid packet is waiting in RX SRAM.
pub const RX_READY_BYTE: u8 = 0x01;

/// Maximum bounded poll iterations for `NCR.RST` self-clear.
const RESET_MAX_POLLS: usize = 50;

/// Maximum bounded poll iterations for `EPCR.ERRE` (internal PHY MII busy).
const MII_BUSY_MAX_POLLS: usize = 100;

/// Maximum bounded poll iterations for `TCR.TXREQ` completion.
const TX_WAIT_MAX_POLLS: usize = 256;

/// Stack chunk size used when draining oversized or corrupted RX packets from SRAM.
const DRAIN_CHUNK_LEN: usize = 64;

/// DM9051 SPI command byte direction bits (OR'd with 7-bit register address).
pub mod opcode {
    /// Register or memory read (`0x00 | addr`).
    pub const REG_READ: u8 = 0x00;
    /// Register or memory write (`0x80 | addr`).
    pub const REG_WRITE: u8 = 0x80;
}

/// DM9051 7-bit register addresses.
pub mod reg {
    /// Network Control Register.
    pub const NCR: u8 = 0x00;
    /// Network Status Register.
    pub const NSR: u8 = 0x01;
    /// TX Control Register.
    pub const TCR: u8 = 0x02;
    /// TX Status Register I.
    pub const TSR1: u8 = 0x03;
    /// TX Status Register II.
    pub const TSR2: u8 = 0x04;
    /// RX Control Register.
    pub const RCR: u8 = 0x05;
    /// RX Status Register.
    pub const RSR: u8 = 0x06;
    /// Receive Overflow Counter Register.
    pub const ROCR: u8 = 0x07;
    /// Flow Control Register.
    pub const FCR: u8 = 0x0A;
    /// EEPROM & PHY Control Register.
    pub const EPCR: u8 = 0x0B;
    /// EEPROM & PHY Address Register.
    pub const EPAR: u8 = 0x0C;
    /// EEPROM & PHY Low Byte Data Register.
    pub const EPDRL: u8 = 0x0D;
    /// EEPROM & PHY High Byte Data Register.
    pub const EPDRH: u8 = 0x0E;
    /// Physical Address Register byte 0 (`PAR0..=PAR5` occupy `0x10..=0x15`).
    pub const PAR0: u8 = 0x10;
    /// Multicast Address Hash Table byte 0 (`MAR0..=MAR7` occupy `0x16..=0x1D`).
    pub const MAR0: u8 = 0x16;
    /// General Purpose Control Register.
    pub const GPCR: u8 = 0x1E;
    /// General Purpose Register (`GPR.PHYPD` controls internal PHY power).
    pub const GPR: u8 = 0x1F;
    /// Vendor ID Low Byte (`0x46`).
    pub const VIDL: u8 = 0x28;
    /// Vendor ID High Byte (`0x0A`).
    pub const VIDH: u8 = 0x29;
    /// Product ID Low Byte (`0x51`).
    pub const PIDL: u8 = 0x2A;
    /// Product ID High Byte (`0x90`).
    pub const PIDH: u8 = 0x2B;
    /// Chip Revision Register.
    pub const CHIPR: u8 = 0x2C;
    /// TX Control Register 2.
    pub const TCR2: u8 = 0x30;
    /// Auto-TX Control Register.
    pub const ATCR: u8 = 0x31;
    /// Transmit Checksum Control Register.
    pub const TCSCR: u8 = 0x32;
    /// Receive Checksum Control Status Register.
    pub const RCSCSR: u8 = 0x33;
    /// Interrupt Pin Control Register.
    pub const INTCR: u8 = 0x39;
    /// Memory Pointer Control Register.
    pub const MPCR: u8 = 0x55;
    /// LED Mode Control Register.
    pub const LMCR: u8 = 0x58;
    /// Memory Data Bus Boundary Register.
    pub const MBNDRY: u8 = 0x5E;
    /// Memory Data Pre-Fetch Read Command Without Address Increment.
    pub const MRCMDX: u8 = 0x70;
    /// Memory Data Read Command Without Address Increment.
    pub const MRCMDX1: u8 = 0x71;
    /// Memory Data Read Command With Address Increment.
    pub const MRCMD: u8 = 0x72;
    /// Memory Data Read Address Low Byte.
    pub const MRRL: u8 = 0x74;
    /// Memory Data Read Address High Byte.
    pub const MRRH: u8 = 0x75;
    /// Memory Data Write Command Without Address Increment.
    pub const MWCMDX: u8 = 0x76;
    /// Memory Data Write Command With Address Increment.
    pub const MWCMD: u8 = 0x78;
    /// Memory Data Write Address Low Byte.
    pub const MWRL: u8 = 0x7A;
    /// Memory Data Write Address High Byte.
    pub const MWRH: u8 = 0x7B;
    /// TX Packet Length Low Byte.
    pub const TXPLL: u8 = 0x7C;
    /// TX Packet Length High Byte.
    pub const TXPLH: u8 = 0x7D;
    /// Interrupt Status Register (write 1 to clear).
    pub const ISR: u8 = 0x7E;
    /// Interrupt Mask Register.
    pub const IMR: u8 = 0x7F;
}

/// Internal DM9051 Clause 22 PHY register addresses (accessed via `EPCR`/`EPAR`/`EPDRL`/`EPDRH`).
pub mod phy_reg {
    /// Basic Mode Control Register.
    pub const BMCR: u8 = 0x00;
    /// Basic Mode Status Register (link bit is latched-low per IEEE 802.3).
    pub const BMSR: u8 = 0x01;
    /// PHY Identifier 1.
    pub const PHYID1: u8 = 0x02;
    /// PHY Identifier 2.
    pub const PHYID2: u8 = 0x03;
    /// Auto-Negotiation Advertisement Register.
    pub const ANAR: u8 = 0x04;
    /// Auto-Negotiation Link Partner Ability Register.
    pub const ANLPAR: u8 = 0x05;
    /// Davicom Specified Configuration and Status Register (speed/duplex decode).
    pub const DSCSR: u8 = 0x11;
}

/// DM9051 control and PHY register bit masks.
pub mod bits {
    /// `NCR`: Software reset (auto-clears).
    pub const NCR_RST: u8 = 0x01;
    /// `NCR`: Full-duplex mode.
    pub const NCR_FDX: u8 = 0x08;

    /// `NSR`: RX FIFO overflow.
    pub const NSR_RXOV: u8 = 0x02;
    /// `NSR`: TX packet I complete.
    pub const NSR_TX1END: u8 = 0x04;
    /// `NSR`: TX packet II complete.
    pub const NSR_TX2END: u8 = 0x08;
    /// `NSR`: Wakeup event status.
    pub const NSR_WAKEST: u8 = 0x20;
    /// `NSR`: Link status (`1` = link up, `0` = link down).
    pub const NSR_LINKST: u8 = 0x40;
    /// `NSR`: Media speed (`1` = 10 Mbps, `0` = 100 Mbps).
    pub const NSR_SPEED: u8 = 0x80;

    /// `TCR`: TX request (set to start transmit; auto-clears when done).
    pub const TCR_TXREQ: u8 = 0x01;

    /// `RCR`: Receiver enable.
    pub const RCR_RXEN: u8 = 0x01;
    /// `RCR`: Promiscuous mode.
    pub const RCR_PRMSC: u8 = 0x02;
    /// `RCR`: Pass all multicast frames.
    pub const RCR_ALL: u8 = 0x04;
    /// `RCR`: Pass runt frames (< 64 bytes).
    pub const RCR_RUNT: u8 = 0x08;
    /// `RCR`: Discard frames with CRC errors.
    pub const RCR_DIS_CRC: u8 = 0x10;
    /// `RCR`: Discard frames longer than 1522 bytes.
    pub const RCR_DIS_LONG: u8 = 0x20;
    /// `RCR`: Watchdog timer disable.
    pub const RCR_WTDIS: u8 = 0x40;

    /// `RSR`: FIFO overflow error.
    pub const RSR_FOE: u8 = 0x01;
    /// `RSR`: CRC error.
    pub const RSR_CE: u8 = 0x02;
    /// `RSR`: Alignment error.
    pub const RSR_AE: u8 = 0x04;
    /// `RSR`: Physical layer error.
    pub const RSR_PLE: u8 = 0x08;
    /// `RSR`: Receive watchdog timeout.
    pub const RSR_RWTO: u8 = 0x10;
    /// `RSR`: Late collision seen.
    pub const RSR_LCS: u8 = 0x20;
    /// `RSR`: Multicast frame indicator (informational, not an error).
    pub const RSR_MF: u8 = 0x40;
    /// `RSR`: Runt frame error.
    pub const RSR_RF: u8 = 0x80;
    /// `RSR`: Mask of all RX error flags (every bit except `RSR_MF`).
    pub const RSR_ERR_MASK: u8 = 0xBF;

    /// `FCR`: Flow control enable.
    pub const FCR_FLCE: u8 = 0x01;
    /// `FCR`: Back pressure mode.
    pub const FCR_BKPM: u8 = 0x04;
    /// `FCR`: Back pressure enable.
    pub const FCR_BKPA: u8 = 0x08;
    /// `FCR`: TX pause packet enable.
    pub const FCR_TXPEN: u8 = 0x10;
    /// `FCR`: RX pause packet status.
    pub const FCR_RXPS: u8 = 0x20;
    /// `FCR`: Recommended full-duplex/back-pressure flow control mask.
    pub const FCR_FLOW_ENABLE: u8 = FCR_RXPS | FCR_TXPEN | FCR_BKPA | FCR_FLCE;

    /// `EPCR`: EEPROM/PHY access in progress (`1` = busy).
    pub const EPCR_ERRE: u8 = 0x01;
    /// `EPCR`: EEPROM/PHY write command.
    pub const EPCR_ERPRW: u8 = 0x02;
    /// `EPCR`: EEPROM/PHY read command.
    pub const EPCR_ERPRR: u8 = 0x04;
    /// `EPCR`: Select PHY (`1`) instead of EEPROM (`0`).
    pub const EPCR_EPOS: u8 = 0x08;

    /// `EPAR`: Shift for internal PHY address bits `[7:6]`.
    pub const EPAR_PHY_ADDR_SHIFT: u8 = 6;

    /// `GPCR`: Configure GPIO0 as output (internal PHY power control).
    pub const GPCR_GEP_CNTL0: u8 = 0x01;
    /// `GPR`: Internal PHY power-down (`1` = powered down, `0` = active).
    pub const GPR_PHYPD: u8 = 0x01;

    /// `TCR2`: Retry late collision packet.
    pub const TCR2_RLCP: u8 = 0x40;
    /// `TCR2`: LED mode 1.
    pub const TCR2_LED: u8 = 0x80;

    /// `MPCR`: Reset TX memory pointer.
    pub const MPCR_RSTTX: u8 = 0x01;
    /// `MPCR`: Reset RX memory pointer.
    pub const MPCR_RSTRX: u8 = 0x02;

    /// `MBNDRY`: Select 8-bit memory data bus boundary.
    pub const MBNDRY_BYTE: u8 = 0x80;

    /// `ISR`: Packet received flag.
    pub const ISR_PR: u8 = 0x01;
    /// `ISR`: Packet transmitted flag.
    pub const ISR_PT: u8 = 0x02;
    /// `ISR`: RX overflow flag.
    pub const ISR_ROS: u8 = 0x04;
    /// `ISR`: RX overflow counter overflow flag.
    pub const ISR_ROO: u8 = 0x08;
    /// `ISR`: Link status change flag.
    pub const ISR_LNKCHG: u8 = 0x20;
    /// `ISR`: Write-1-to-clear mask for all status flags.
    pub const ISR_CLEAR_ALL: u8 = 0x3F;

    /// `IMR`: Pointer auto-return mode (wraps SRAM read/write pointers cleanly).
    pub const IMR_PAR: u8 = 0x80;

    /// PHY `BMCR`: Software reset.
    pub const BMCR_RESET: u16 = 0x8000;
    /// PHY `BMCR`: Auto-negotiation enable.
    pub const BMCR_AN_ENABLE: u16 = 0x1000;
    /// PHY `BMCR`: Restart auto-negotiation.
    pub const BMCR_AN_RESTART: u16 = 0x0200;

    /// PHY `BMSR`: Link status (`1` = up; latched-low per IEEE 802.3).
    pub const BMSR_LINK_STATUS: u16 = 0x0004;
    /// PHY `BMSR`: Auto-negotiation complete.
    pub const BMSR_AN_COMPLETE: u16 = 0x0020;

    /// PHY `DSCSR`: 100BASE-TX full duplex active.
    pub const DSCSR_100M_FDX: u16 = 0x8000;
    /// PHY `DSCSR`: 100BASE-TX half duplex active.
    pub const DSCSR_100M_HDX: u16 = 0x4000;
    /// PHY `DSCSR`: 10BASE-T full duplex active.
    pub const DSCSR_10M_FDX: u16 = 0x2000;
    /// PHY `DSCSR`: 10BASE-T half duplex active.
    pub const DSCSR_10M_HDX: u16 = 0x1000;
}

/// Chip identification registers read from `VIDL`/`VIDH`/`PIDL`/`PIDH`/`CHIPR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChipIdentity {
    /// 16-bit vendor ID (expected [`VENDOR_ID`] = `0x0A46`).
    pub vendor_id: u16,
    /// 16-bit product ID (expected [`PRODUCT_ID`] = `0x9051`).
    pub product_id: u16,
    /// 8-bit silicon revision (`CHIPR`).
    pub chip_rev: u8,
}

impl ChipIdentity {
    /// Returns `true` when `vendor_id` and `product_id` match a Davicom DM9051.
    pub const fn is_dm9051(self) -> bool {
        self.vendor_id == VENDOR_ID && self.product_id == PRODUCT_ID
    }
}

/// Negotiated Ethernet media speed reported by the internal DM9051 PHY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkSpeed {
    /// 10BASE-T (10 Mbps).
    Mbps10,
    /// 100BASE-TX (100 Mbps).
    Mbps100,
}

impl LinkSpeed {
    /// Returns the link speed in Mbps (`10` or `100`).
    pub const fn mbps(self) -> u16 {
        match self {
            Self::Mbps10 => 10,
            Self::Mbps100 => 100,
        }
    }
}

/// Decoded internal Clause 22 PHY status from `BMSR` (`0x01`) and `DSCSR` (`0x11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhyStatus {
    /// Live link status (`BMSR.LINK_STATUS`).
    pub link_up: bool,
    /// Auto-negotiation complete (`BMSR.AN_COMPLETE`).
    pub an_complete: bool,
    /// Negotiated link speed when `link_up` is `true` and a `DSCSR` mode bit is set.
    pub speed: Option<LinkSpeed>,
    /// Full-duplex mode when `link_up` is `true`.
    pub full_duplex: bool,
    /// Raw live `BMSR` (`0x01`) register word.
    pub bmsr: u16,
    /// Raw `DSCSR` (`0x11`) register word.
    pub dscsr: u16,
}

impl PhyStatus {
    /// Decodes a [`PhyStatus`] from live `BMSR` and `DSCSR` words.
    pub const fn from_regs(bmsr: u16, dscsr: u16) -> Self {
        let link_up = (bmsr & bits::BMSR_LINK_STATUS) != 0;
        let an_complete = (bmsr & bits::BMSR_AN_COMPLETE) != 0;
        let (speed, full_duplex) = if !link_up {
            (None, false)
        } else if (dscsr & bits::DSCSR_100M_FDX) != 0 {
            (Some(LinkSpeed::Mbps100), true)
        } else if (dscsr & bits::DSCSR_100M_HDX) != 0 {
            (Some(LinkSpeed::Mbps100), false)
        } else if (dscsr & bits::DSCSR_10M_FDX) != 0 {
            (Some(LinkSpeed::Mbps10), true)
        } else if (dscsr & bits::DSCSR_10M_HDX) != 0 {
            (Some(LinkSpeed::Mbps10), false)
        } else {
            (None, false)
        };
        Self {
            link_up,
            an_complete,
            speed,
            full_duplex,
            bmsr,
            dscsr,
        }
    }
}

/// Receiver filter configuration programmed into `RCR` and `MAR0..=MAR7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RxFilterConfig {
    /// Accept all Ethernet frames regardless of destination MAC (`RCR.PRMSC`).
    pub promiscuous: bool,
    /// Pass all multicast frames (`RCR.ALL`, needed for mDNS `224.0.0.251`).
    pub all_multicast: bool,
    /// Discard incoming frames that fail Ethernet CRC-32 (`RCR.DIS_CRC`).
    pub discard_crc_errors: bool,
    /// Discard incoming frames longer than 1522 bytes (`RCR.DIS_LONG`).
    pub discard_long_frames: bool,
}

impl RxFilterConfig {
    /// Standard RX filter: unicast + broadcast + multicast, dropping CRC and oversized errors.
    pub const fn new() -> Self {
        Self {
            promiscuous: false,
            all_multicast: true,
            discard_crc_errors: true,
            discard_long_frames: true,
        }
    }

    /// Encodes `RCR` filter bits without `RCR_RXEN`.
    pub const fn rcr_bits(self) -> u8 {
        let mut val = 0u8;
        if self.promiscuous {
            val |= bits::RCR_PRMSC;
        }
        if self.all_multicast {
            val |= bits::RCR_ALL;
        }
        if self.discard_crc_errors {
            val |= bits::RCR_DIS_CRC;
        }
        if self.discard_long_frames {
            val |= bits::RCR_DIS_LONG;
        }
        val
    }
}

impl Default for RxFilterConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Initialization parameters for [`Dm9051::init`] / [`Dm9051::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InitConfig {
    /// Local 6-byte Ethernet MAC address programmed into `PAR0..=PAR5`.
    pub mac: MacAddr,
    /// Receiver frame filtering policy.
    pub rx_filter: RxFilterConfig,
    /// Enables IEEE 802.3x pause and half-duplex back-pressure flow control (`FCR`).
    pub enable_flow_control: bool,
}

impl InitConfig {
    /// Creates a standard configuration for `mac` with multicast enabled and flow control on.
    pub const fn new(mac: MacAddr) -> Self {
        Self {
            mac,
            rx_filter: RxFilterConfig::new(),
            enable_flow_control: true,
        }
    }
}

/// Decoded 4-byte DM9051 RX SRAM packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RxPacketHeader {
    ready: u8,
    status: u8,
    raw_len: usize,
}

impl RxPacketHeader {
    const fn parse(bytes: [u8; RX_HEADER_LEN]) -> Self {
        Self {
            ready: bytes[0],
            status: bytes[1],
            raw_len: u16::from_le_bytes([bytes[2], bytes[3]]) as usize,
        }
    }

    const fn is_valid(self) -> bool {
        self.ready == RX_READY_BYTE
            && (self.status & bits::RSR_ERR_MASK) == 0
            && self.raw_len >= FCS_LEN
            && self.raw_len <= MAX_RX_FRAME_LEN + FCS_LEN
    }
}

/// Davicom DM9051 10/100BASE-TX SPI Ethernet MAC + PHY driver.
#[derive(Debug)]
pub struct Dm9051<S> {
    spi: S,
    mac: MacAddr,
    rx_filter: RxFilterConfig,
    counters: NetLinkCounters,
}

impl<S> Dm9051<S> {
    /// Wraps an owned SPI device handle without issuing any bus transfers.
    pub const fn new(spi: S) -> Self {
        Self {
            spi,
            mac: MacAddr::ZERO,
            rx_filter: RxFilterConfig::new(),
            counters: NetLinkCounters::zero(),
        }
    }

    /// Returns the last configured local MAC address.
    pub const fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Returns the accumulated RX/TX frame counters.
    pub const fn counters(&self) -> NetLinkCounters {
        self.counters
    }

    /// Resets the driver's local RX/TX frame counters to zero.
    pub fn reset_counters(&mut self) {
        self.counters = NetLinkCounters::zero();
    }

    /// Releases the underlying SPI device handle.
    pub fn free(self) -> S {
        self.spi
    }
}

fn spi_status<E: SpiError>(err: E) -> Status {
    match err.kind() {
        SpiErrorKind::ModeFault | SpiErrorKind::FrameFormat => Status::INVALID_ARGUMENT,
        SpiErrorKind::ChipSelectFault => Status::BUSY,
        _ => Status::IO,
    }
}

fn build_snapshot(
    name: &'static str,
    mac: MacAddr,
    phy: PhyStatus,
    ipv4: Option<Ipv4Addr>,
    prefix_len: u8,
    counters: NetLinkCounters,
) -> NetLinkSnapshot {
    let mut snap = NetLinkSnapshot::new(name, LinkTransport::EthernetRmii);
    snap.state = if phy.link_up {
        LinkState::Up
    } else {
        LinkState::Down
    };
    snap.speed_mbps = match phy.speed {
        Some(speed) => speed.mbps(),
        None => 0,
    };
    snap.full_duplex = phy.full_duplex;
    snap.mac = Some(mac.octets());
    snap.ipv4 = ipv4;
    snap.prefix_len = if ipv4.is_some() { prefix_len } else { 0 };
    snap.counters = counters;
    snap
}

fn mar_table(all_multicast: bool) -> [u8; 8] {
    if all_multicast {
        [0xFF; 8]
    } else {
        // Bit 63 (MAR7 bit 7) accepts Ethernet broadcast frames (ff:ff:ff:ff:ff:ff).
        [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80]
    }
}

impl<S: SpiDevice> Dm9051<S> {
    /// Reads `VIDL`, `VIDH`, `PIDL`, `PIDH`, and `CHIPR`.
    pub fn read_chip_identity(&mut self) -> Result<ChipIdentity> {
        let vid_lo = self.read_reg(reg::VIDL)?;
        let vid_hi = self.read_reg(reg::VIDH)?;
        let pid_lo = self.read_reg(reg::PIDL)?;
        let pid_hi = self.read_reg(reg::PIDH)?;
        let chip_rev = self.read_reg(reg::CHIPR)?;
        Ok(ChipIdentity {
            vendor_id: u16::from_le_bytes([vid_lo, vid_hi]),
            product_id: u16::from_le_bytes([pid_lo, pid_hi]),
            chip_rev,
        })
    }

    /// Probes the chip and verifies `VID == 0x0A46` and `PID == 0x9051`.
    pub fn probe(&mut self) -> Result<ChipIdentity> {
        let id = self.read_chip_identity()?;
        if !id.is_dm9051() {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Issues a software reset via `NCR.RST` and waits for it to self-clear.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::NCR, bits::NCR_RST)?;
        delay.delay_ms(1);
        for _ in 0..RESET_MAX_POLLS {
            if (self.read_reg(reg::NCR)? & bits::NCR_RST) == 0 {
                return Ok(());
            }
            delay.delay_us(100);
        }
        Err(Status::TIMED_OUT)
    }

    /// Probes, powers up the internal PHY, resets, configures MAC/multicast/RX/TX, and enables RX.
    pub fn init<D: DelayNs>(&mut self, config: &InitConfig, delay: &mut D) -> Result<ChipIdentity> {
        let id = self.probe()?;

        // Power up internal PHY (GPCR GPIO0 output, clear GPR.PHYPD).
        self.write_reg(reg::GPCR, bits::GPCR_GEP_CNTL0)?;
        self.write_reg(reg::GPR, 0x00)?;
        delay.delay_ms(2);

        self.soft_reset(delay)?;

        self.write_reg(reg::TCR, 0x00)?;
        self.write_reg(reg::ISR, bits::ISR_CLEAR_ALL)?;
        self.write_reg(reg::IMR, bits::IMR_PAR)?;
        self.write_reg(reg::MBNDRY, bits::MBNDRY_BYTE)?;
        self.write_reg(reg::TCR2, bits::TCR2_LED)?;
        self.write_reg(
            reg::FCR,
            if config.enable_flow_control {
                bits::FCR_FLOW_ENABLE
            } else {
                0x00
            },
        )?;

        self.write_mac(config.mac)?;
        let mar = mar_table(config.rx_filter.all_multicast);
        self.write_reg_burst(reg::MAR0, &mar)?;

        // Reset TX and RX SRAM pointers before enabling reception.
        self.write_reg(reg::MPCR, bits::MPCR_RSTTX | bits::MPCR_RSTRX)?;
        self.rx_filter = config.rx_filter;
        self.write_reg(reg::RCR, self.rx_filter.rcr_bits() | bits::RCR_RXEN)?;
        self.counters = NetLinkCounters::zero();

        Ok(id)
    }

    /// Reads the 6-byte local MAC address from `PAR0..=PAR5`.
    pub fn read_mac(&mut self) -> Result<MacAddr> {
        let mut octets = [0u8; 6];
        self.read_reg_burst(reg::PAR0, &mut octets)?;
        Ok(MacAddr::new(octets))
    }

    /// Programs the 6-byte local MAC address into `PAR0..=PAR5`.
    pub fn write_mac(&mut self, mac: MacAddr) -> Result<()> {
        let octets = mac.octets();
        self.write_reg_burst(reg::PAR0, &octets)?;
        self.mac = mac;
        Ok(())
    }

    /// Reads a 16-bit Clause 22 register (`0..=31`) from the internal DM9051 PHY.
    pub fn read_phy_reg(&mut self, phy_reg: u8) -> Result<u16> {
        if phy_reg >= 32 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let epar = (INTERNAL_PHY_ADDR << bits::EPAR_PHY_ADDR_SHIFT) | (phy_reg & 0x1F);
        self.write_reg(reg::EPAR, epar)?;
        self.write_reg(reg::EPCR, bits::EPCR_EPOS | bits::EPCR_ERPRR)?;
        self.wait_mii_idle()?;
        self.write_reg(reg::EPCR, 0x00)?;
        let lo = self.read_reg(reg::EPDRL)?;
        let hi = self.read_reg(reg::EPDRH)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Writes a 16-bit Clause 22 register (`0..=31`) on the internal DM9051 PHY.
    pub fn write_phy_reg(&mut self, phy_reg: u8, value: u16) -> Result<()> {
        if phy_reg >= 32 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let epar = (INTERNAL_PHY_ADDR << bits::EPAR_PHY_ADDR_SHIFT) | (phy_reg & 0x1F);
        let [lo, hi] = value.to_le_bytes();
        self.write_reg(reg::EPAR, epar)?;
        self.write_reg(reg::EPDRL, lo)?;
        self.write_reg(reg::EPDRH, hi)?;
        self.write_reg(reg::EPCR, bits::EPCR_EPOS | bits::EPCR_ERPRW)?;
        self.wait_mii_idle()?;
        self.write_reg(reg::EPCR, 0x00)
    }

    /// Reads live link, speed, and duplex status from internal PHY `BMSR` and `DSCSR`.
    ///
    /// Performs two `BMSR` reads to clear the IEEE 802.3 latched-low link bit.
    pub fn phy_status(&mut self) -> Result<PhyStatus> {
        let _ = self.read_phy_reg(phy_reg::BMSR)?;
        let bmsr = self.read_phy_reg(phy_reg::BMSR)?;
        let dscsr = self.read_phy_reg(phy_reg::DSCSR)?;
        Ok(PhyStatus::from_regs(bmsr, dscsr))
    }

    /// Returns `true` when the internal PHY reports link up.
    pub fn is_link_up(&mut self) -> Result<bool> {
        Ok(self.phy_status()?.link_up)
    }

    /// Reads the raw Network Status Register (`NSR`, `0x01`).
    pub fn read_nsr(&mut self) -> Result<u8> {
        self.read_reg(reg::NSR)
    }

    /// Resets the RX SRAM pointer and re-enables reception with the configured RX filter.
    pub fn reset_rx_pointer(&mut self) -> Result<()> {
        self.write_reg(reg::RCR, 0x00)?;
        self.write_reg(reg::MPCR, bits::MPCR_RSTRX)?;
        self.write_reg(reg::RCR, self.rx_filter.rcr_bits() | bits::RCR_RXEN)
    }

    /// Transmits a complete Ethernet II frame (excluding FCS) via `MWCMD`, `TXPLL`/`TXPLH`, and `TCR.TXREQ`.
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        if frame.len() < MIN_FRAME_LEN || frame.len() > MAX_TX_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.wait_tx_idle()?;

        self.write_memory_cmd(frame)?;
        let [len_lo, len_hi] = (frame.len() as u16).to_le_bytes();
        self.write_reg(reg::TXPLL, len_lo)?;
        self.write_reg(reg::TXPLH, len_hi)?;
        self.write_reg(reg::TCR, bits::TCR_TXREQ)?;

        self.wait_tx_idle()?;
        self.counters.record_tx(frame.len() as u32);
        Ok(())
    }

    /// Receives one Ethernet II frame (with 4-byte FCS stripped) from RX SRAM into `out`.
    ///
    /// Returns `Ok(None)` when no packet is waiting (`MRCMDX == 0x00`). Resets the RX SRAM
    /// pointer and returns `Err(Status::IO)` if `MRCMDX` reports a corrupt status byte (`> 0x01`).
    /// If the frame exceeds `out.len()`, drains the packet so the SRAM pointer stays synchronized
    /// and returns `Err(Status::BUFFER_TOO_SMALL)`.
    pub fn recv_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        // First MRCMDX read is a dummy pre-fetch per DM9051 SPI specification.
        let _ = self.read_reg(reg::MRCMDX)?;
        let rx_ready = self.read_reg(reg::MRCMDX)?;
        if rx_ready == 0x00 {
            return Ok(None);
        }
        if rx_ready != RX_READY_BYTE {
            self.counters.record_rx_error();
            let _ = self.reset_rx_pointer();
            return Err(Status::IO);
        }

        let mut hdr_bytes = [0u8; RX_HEADER_LEN];
        self.read_memory_cmd(&mut hdr_bytes)?;
        let hdr = RxPacketHeader::parse(hdr_bytes);
        if !hdr.is_valid() {
            self.counters.record_rx_error();
            if hdr.raw_len > 0 && hdr.raw_len <= MAX_RX_FRAME_LEN + FCS_LEN {
                let _ = self.drain_rx_memory(hdr.raw_len);
            } else {
                let _ = self.reset_rx_pointer();
            }
            return Err(Status::IO);
        }

        let payload_len = hdr.raw_len - FCS_LEN;
        if payload_len > out.len() {
            self.counters.record_rx_error();
            self.drain_rx_memory(hdr.raw_len)?;
            return Err(Status::BUFFER_TOO_SMALL);
        }

        if payload_len > 0 {
            self.read_memory_cmd(&mut out[..payload_len])?;
        }
        let mut fcs = [0u8; FCS_LEN];
        self.read_memory_cmd(&mut fcs)?;
        self.counters.record_rx(payload_len as u32);
        Ok(Some(payload_len))
    }

    /// Exports current link state, PHY speed/duplex, MAC, IPv4, and counters as a [`NetLinkSnapshot`].
    pub fn to_net_link_snapshot(
        &mut self,
        name: &'static str,
        ipv4: Option<Ipv4Addr>,
        prefix_len: u8,
    ) -> Result<NetLinkSnapshot> {
        let phy = self.phy_status()?;
        Ok(build_snapshot(
            name,
            self.mac,
            phy,
            ipv4,
            prefix_len,
            self.counters,
        ))
    }

    /// Reads a single 8-bit DM9051 register (`0x00..=0x7F`).
    pub fn read_reg(&mut self, addr: u8) -> Result<u8> {
        let cmd = [opcode::REG_READ | (addr & 0x7F)];
        let mut rx = [0u8; 1];
        let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
        self.spi.transaction(&mut ops).map_err(spi_status)?;
        Ok(rx[0])
    }

    /// Writes a single 8-bit DM9051 register (`0x00..=0x7F`).
    pub fn write_reg(&mut self, addr: u8, value: u8) -> Result<()> {
        let tx = [opcode::REG_WRITE | (addr & 0x7F), value];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn read_reg_burst(&mut self, start_addr: u8, out: &mut [u8]) -> Result<()> {
        let cmd = [opcode::REG_READ | (start_addr & 0x7F)];
        let mut ops = [Operation::Write(&cmd), Operation::Read(out)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn write_reg_burst(&mut self, start_addr: u8, data: &[u8]) -> Result<()> {
        let cmd = [opcode::REG_WRITE | (start_addr & 0x7F)];
        let mut ops = [Operation::Write(&cmd), Operation::Write(data)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn read_memory_cmd(&mut self, out: &mut [u8]) -> Result<()> {
        let cmd = [opcode::REG_READ | reg::MRCMD];
        let mut ops = [Operation::Write(&cmd), Operation::Read(out)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn write_memory_cmd(&mut self, data: &[u8]) -> Result<()> {
        let cmd = [opcode::REG_WRITE | reg::MWCMD];
        let mut ops = [Operation::Write(&cmd), Operation::Write(data)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn drain_rx_memory(&mut self, mut remaining: usize) -> Result<()> {
        let mut discard = [0u8; DRAIN_CHUNK_LEN];
        while remaining > 0 {
            let chunk = remaining.min(DRAIN_CHUNK_LEN);
            self.read_memory_cmd(&mut discard[..chunk])?;
            remaining -= chunk;
        }
        Ok(())
    }

    fn wait_mii_idle(&mut self) -> Result<()> {
        for _ in 0..MII_BUSY_MAX_POLLS {
            if (self.read_reg(reg::EPCR)? & bits::EPCR_ERRE) == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    fn wait_tx_idle(&mut self) -> Result<()> {
        for _ in 0..TX_WAIT_MAX_POLLS {
            if (self.read_reg(reg::TCR)? & bits::TCR_TXREQ) == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }
}

#[cfg(feature = "async")]
impl<S: lemnos_hal::asynch::spi::SpiDevice> Dm9051<S> {
    /// Async twin of [`Dm9051::read_chip_identity`].
    pub async fn read_chip_identity_async(&mut self) -> Result<ChipIdentity> {
        let vid_lo = self.read_reg_async(reg::VIDL).await?;
        let vid_hi = self.read_reg_async(reg::VIDH).await?;
        let pid_lo = self.read_reg_async(reg::PIDL).await?;
        let pid_hi = self.read_reg_async(reg::PIDH).await?;
        let chip_rev = self.read_reg_async(reg::CHIPR).await?;
        Ok(ChipIdentity {
            vendor_id: u16::from_le_bytes([vid_lo, vid_hi]),
            product_id: u16::from_le_bytes([pid_lo, pid_hi]),
            chip_rev,
        })
    }

    /// Async twin of [`Dm9051::probe`].
    pub async fn probe_async(&mut self) -> Result<ChipIdentity> {
        let id = self.read_chip_identity_async().await?;
        if !id.is_dm9051() {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Dm9051::soft_reset`].
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::NCR, bits::NCR_RST).await?;
        delay.delay_ms(1).await;
        for _ in 0..RESET_MAX_POLLS {
            if (self.read_reg_async(reg::NCR).await? & bits::NCR_RST) == 0 {
                return Ok(());
            }
            delay.delay_us(100).await;
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`Dm9051::init`].
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &InitConfig,
        delay: &mut D,
    ) -> Result<ChipIdentity> {
        let id = self.probe_async().await?;

        self.write_reg_async(reg::GPCR, bits::GPCR_GEP_CNTL0)
            .await?;
        self.write_reg_async(reg::GPR, 0x00).await?;
        delay.delay_ms(2).await;

        self.soft_reset_async(delay).await?;

        self.write_reg_async(reg::TCR, 0x00).await?;
        self.write_reg_async(reg::ISR, bits::ISR_CLEAR_ALL).await?;
        self.write_reg_async(reg::IMR, bits::IMR_PAR).await?;
        self.write_reg_async(reg::MBNDRY, bits::MBNDRY_BYTE).await?;
        self.write_reg_async(reg::TCR2, bits::TCR2_LED).await?;
        self.write_reg_async(
            reg::FCR,
            if config.enable_flow_control {
                bits::FCR_FLOW_ENABLE
            } else {
                0x00
            },
        )
        .await?;

        self.write_mac_async(config.mac).await?;
        let mar = mar_table(config.rx_filter.all_multicast);
        self.write_reg_burst_async(reg::MAR0, &mar).await?;

        self.write_reg_async(reg::MPCR, bits::MPCR_RSTTX | bits::MPCR_RSTRX)
            .await?;
        self.rx_filter = config.rx_filter;
        self.write_reg_async(reg::RCR, self.rx_filter.rcr_bits() | bits::RCR_RXEN)
            .await?;
        self.counters = NetLinkCounters::zero();

        Ok(id)
    }

    /// Async twin of [`Dm9051::read_mac`].
    pub async fn read_mac_async(&mut self) -> Result<MacAddr> {
        let mut octets = [0u8; 6];
        self.read_reg_burst_async(reg::PAR0, &mut octets).await?;
        Ok(MacAddr::new(octets))
    }

    /// Async twin of [`Dm9051::write_mac`].
    pub async fn write_mac_async(&mut self, mac: MacAddr) -> Result<()> {
        let octets = mac.octets();
        self.write_reg_burst_async(reg::PAR0, &octets).await?;
        self.mac = mac;
        Ok(())
    }

    /// Async twin of [`Dm9051::read_phy_reg`].
    pub async fn read_phy_reg_async(&mut self, phy_reg: u8) -> Result<u16> {
        if phy_reg >= 32 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let epar = (INTERNAL_PHY_ADDR << bits::EPAR_PHY_ADDR_SHIFT) | (phy_reg & 0x1F);
        self.write_reg_async(reg::EPAR, epar).await?;
        self.write_reg_async(reg::EPCR, bits::EPCR_EPOS | bits::EPCR_ERPRR)
            .await?;
        self.wait_mii_idle_async().await?;
        self.write_reg_async(reg::EPCR, 0x00).await?;
        let lo = self.read_reg_async(reg::EPDRL).await?;
        let hi = self.read_reg_async(reg::EPDRH).await?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Async twin of [`Dm9051::write_phy_reg`].
    pub async fn write_phy_reg_async(&mut self, phy_reg: u8, value: u16) -> Result<()> {
        if phy_reg >= 32 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let epar = (INTERNAL_PHY_ADDR << bits::EPAR_PHY_ADDR_SHIFT) | (phy_reg & 0x1F);
        let [lo, hi] = value.to_le_bytes();
        self.write_reg_async(reg::EPAR, epar).await?;
        self.write_reg_async(reg::EPDRL, lo).await?;
        self.write_reg_async(reg::EPDRH, hi).await?;
        self.write_reg_async(reg::EPCR, bits::EPCR_EPOS | bits::EPCR_ERPRW)
            .await?;
        self.wait_mii_idle_async().await?;
        self.write_reg_async(reg::EPCR, 0x00).await
    }

    /// Async twin of [`Dm9051::phy_status`].
    pub async fn phy_status_async(&mut self) -> Result<PhyStatus> {
        let _ = self.read_phy_reg_async(phy_reg::BMSR).await?;
        let bmsr = self.read_phy_reg_async(phy_reg::BMSR).await?;
        let dscsr = self.read_phy_reg_async(phy_reg::DSCSR).await?;
        Ok(PhyStatus::from_regs(bmsr, dscsr))
    }

    /// Async twin of [`Dm9051::is_link_up`].
    pub async fn is_link_up_async(&mut self) -> Result<bool> {
        Ok(self.phy_status_async().await?.link_up)
    }

    /// Async twin of [`Dm9051::read_nsr`].
    pub async fn read_nsr_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::NSR).await
    }

    /// Async twin of [`Dm9051::reset_rx_pointer`].
    pub async fn reset_rx_pointer_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::RCR, 0x00).await?;
        self.write_reg_async(reg::MPCR, bits::MPCR_RSTRX).await?;
        self.write_reg_async(reg::RCR, self.rx_filter.rcr_bits() | bits::RCR_RXEN)
            .await
    }

    /// Async twin of [`Dm9051::send_frame`].
    pub async fn send_frame_async(&mut self, frame: &[u8]) -> Result<()> {
        if frame.len() < MIN_FRAME_LEN || frame.len() > MAX_TX_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.wait_tx_idle_async().await?;

        self.write_memory_cmd_async(frame).await?;
        let [len_lo, len_hi] = (frame.len() as u16).to_le_bytes();
        self.write_reg_async(reg::TXPLL, len_lo).await?;
        self.write_reg_async(reg::TXPLH, len_hi).await?;
        self.write_reg_async(reg::TCR, bits::TCR_TXREQ).await?;

        self.wait_tx_idle_async().await?;
        self.counters.record_tx(frame.len() as u32);
        Ok(())
    }

    /// Async twin of [`Dm9051::recv_frame`].
    pub async fn recv_frame_async(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        let _ = self.read_reg_async(reg::MRCMDX).await?;
        let rx_ready = self.read_reg_async(reg::MRCMDX).await?;
        if rx_ready == 0x00 {
            return Ok(None);
        }
        if rx_ready != RX_READY_BYTE {
            self.counters.record_rx_error();
            let _ = self.reset_rx_pointer_async().await;
            return Err(Status::IO);
        }

        let mut hdr_bytes = [0u8; RX_HEADER_LEN];
        self.read_memory_cmd_async(&mut hdr_bytes).await?;
        let hdr = RxPacketHeader::parse(hdr_bytes);
        if !hdr.is_valid() {
            self.counters.record_rx_error();
            if hdr.raw_len > 0 && hdr.raw_len <= MAX_RX_FRAME_LEN + FCS_LEN {
                let _ = self.drain_rx_memory_async(hdr.raw_len).await;
            } else {
                let _ = self.reset_rx_pointer_async().await;
            }
            return Err(Status::IO);
        }

        let payload_len = hdr.raw_len - FCS_LEN;
        if payload_len > out.len() {
            self.counters.record_rx_error();
            self.drain_rx_memory_async(hdr.raw_len).await?;
            return Err(Status::BUFFER_TOO_SMALL);
        }

        if payload_len > 0 {
            self.read_memory_cmd_async(&mut out[..payload_len]).await?;
        }
        let mut fcs = [0u8; FCS_LEN];
        self.read_memory_cmd_async(&mut fcs).await?;
        self.counters.record_rx(payload_len as u32);
        Ok(Some(payload_len))
    }

    /// Async twin of [`Dm9051::to_net_link_snapshot`].
    pub async fn to_net_link_snapshot_async(
        &mut self,
        name: &'static str,
        ipv4: Option<Ipv4Addr>,
        prefix_len: u8,
    ) -> Result<NetLinkSnapshot> {
        let phy = self.phy_status_async().await?;
        Ok(build_snapshot(
            name,
            self.mac,
            phy,
            ipv4,
            prefix_len,
            self.counters,
        ))
    }

    /// Async twin of [`Dm9051::read_reg`].
    pub async fn read_reg_async(&mut self, addr: u8) -> Result<u8> {
        let cmd = [opcode::REG_READ | (addr & 0x7F)];
        let mut rx = [0u8; 1];
        let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)?;
        Ok(rx[0])
    }

    /// Async twin of [`Dm9051::write_reg`].
    pub async fn write_reg_async(&mut self, addr: u8, value: u8) -> Result<()> {
        let tx = [opcode::REG_WRITE | (addr & 0x7F), value];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn read_reg_burst_async(&mut self, start_addr: u8, out: &mut [u8]) -> Result<()> {
        let cmd = [opcode::REG_READ | (start_addr & 0x7F)];
        let mut ops = [Operation::Write(&cmd), Operation::Read(out)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn write_reg_burst_async(&mut self, start_addr: u8, data: &[u8]) -> Result<()> {
        let cmd = [opcode::REG_WRITE | (start_addr & 0x7F)];
        let mut ops = [Operation::Write(&cmd), Operation::Write(data)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn read_memory_cmd_async(&mut self, out: &mut [u8]) -> Result<()> {
        let cmd = [opcode::REG_READ | reg::MRCMD];
        let mut ops = [Operation::Write(&cmd), Operation::Read(out)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn write_memory_cmd_async(&mut self, data: &[u8]) -> Result<()> {
        let cmd = [opcode::REG_WRITE | reg::MWCMD];
        let mut ops = [Operation::Write(&cmd), Operation::Write(data)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn drain_rx_memory_async(&mut self, mut remaining: usize) -> Result<()> {
        let mut discard = [0u8; DRAIN_CHUNK_LEN];
        while remaining > 0 {
            let chunk = remaining.min(DRAIN_CHUNK_LEN);
            self.read_memory_cmd_async(&mut discard[..chunk]).await?;
            remaining -= chunk;
        }
        Ok(())
    }

    async fn wait_mii_idle_async(&mut self) -> Result<()> {
        for _ in 0..MII_BUSY_MAX_POLLS {
            if (self.read_reg_async(reg::EPCR).await? & bits::EPCR_ERRE) == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    async fn wait_tx_idle_async(&mut self) -> Result<()> {
        for _ in 0..TX_WAIT_MAX_POLLS {
            if (self.read_reg_async(reg::TCR).await? & bits::TCR_TXREQ) == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }
}
