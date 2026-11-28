//! `#![no_std]` driver for the Microchip KSZ8851SNL 10/100BASE-TX SPI Ethernet MAC and PHY.
//!
//! Register map, SPI command encoding (`OPC | BE[3:0] | A[7:2]`), QMU RX/TX FIFO framing, and
//! Port 1 PHY status bits follow the Microchip KSZ8851SNL datasheet and the open-source Linux
//! mainline `drivers/net/ethernet/micrel/ks8851_spi.c` driver.
//!
//! Status: `untested on board` (verified with a stateful register + QMU FIFO SPI mock and RV32IMC
//! LTO audit).

#![no_std]
#![forbid(unsafe_code)]

use lemnos_contract_net_link::{
    Ipv4Addr, LinkState, LinkTransport, MacAddr, NetLinkCounters, NetLinkSnapshot,
};
use lemnos_core::{Result, Status};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::spi::{Error as SpiError, ErrorKind as SpiErrorKind, Operation, SpiDevice};

/// Expected `CIDER & CIDER_MASK` chip family identifier (`0x8870`).
pub const CIDER_ID: u16 = 0x8870;

/// Mask for `CIDER` family/chip ID bits `[15:4]`.
pub const CIDER_MASK: u16 = 0xFFF0;

/// Minimum Ethernet II frame length excluding FCS (14-byte header).
pub const MIN_FRAME_LEN: usize = 14;

/// Maximum Ethernet II TX frame length excluding FCS (including optional 802.1Q VLAN tag).
pub const MAX_TX_FRAME_LEN: usize = 1518;

/// Maximum Ethernet II RX frame length excluding the 4-byte FCS.
pub const MAX_RX_FRAME_LEN: usize = 1518;

/// Ethernet CRC-32 FCS trailer length in bytes.
pub const FCS_LEN: usize = 4;

/// QMU TX packet header length in bytes (`[ctrl_lo, ctrl_hi, len_lo, len_hi]`).
pub const TX_HEADER_LEN: usize = 4;

/// QMU RX FIFO prefix length before packet payload: 4 dummy bytes + 4-byte RX frame header.
pub const RX_FIFO_PREFIX_LEN: usize = 8;

/// Maximum bounded poll iterations for `TXQCR.METFE` manual enqueue completion.
const TX_ENQUEUE_MAX_POLLS: usize = 128;

/// Stack chunk size used when draining trailing padding or discarded QMU RX bytes.
const DRAIN_CHUNK_LEN: usize = 64;

/// KSZ8851SNL SPI command opcodes.
pub mod opcode {
    /// Internal I/O register read (2-byte command word, bits `[15:14] = 0b00`).
    pub const REG_READ: u16 = 0x0000;
    /// Internal I/O register write (2-byte command word, bits `[15:14] = 0b01`).
    pub const REG_WRITE: u16 = 0x4000;
    /// QMU RXQ FIFO read (1-byte command `0x80`).
    pub const RXQ_READ: u8 = 0x80;
    /// QMU TXQ FIFO write (1-byte command `0xC0`).
    pub const TXQ_WRITE: u8 = 0xC0;
}

/// KSZ8851SNL 16-bit internal register byte addresses (all even-aligned).
pub mod reg {
    /// Chip Configuration Register.
    pub const CCR: u8 = 0x08;
    /// Host MAC Address Register Low (`mac[4..6]` big-endian).
    pub const MARL: u8 = 0x10;
    /// Host MAC Address Register Middle (`mac[2..4]` big-endian).
    pub const MARM: u8 = 0x12;
    /// Host MAC Address Register High (`mac[0..2]` big-endian).
    pub const MARH: u8 = 0x14;
    /// On-Chip Bus Control Register.
    pub const OBCR: u8 = 0x20;
    /// Global Reset Register.
    pub const GRR: u8 = 0x26;
    /// Transmit Control Register.
    pub const TXCR: u8 = 0x70;
    /// Transmit Status Register.
    pub const TXSR: u8 = 0x72;
    /// Receive Control Register 1.
    pub const RXCR1: u8 = 0x74;
    /// Receive Control Register 2.
    pub const RXCR2: u8 = 0x76;
    /// TXQ Memory Information Register (free TXQ bytes in bits `[12:0]`).
    pub const TXMIR: u8 = 0x78;
    /// RX Frame Header Status Register.
    pub const RXFHSR: u8 = 0x7C;
    /// RX Frame Header Byte Count Register (bits `[11:0]`).
    pub const RXFHBCR: u8 = 0x7E;
    /// TXQ Command Register.
    pub const TXQCR: u8 = 0x80;
    /// RXQ Command Register.
    pub const RXQCR: u8 = 0x82;
    /// TX Frame Data Pointer Register.
    pub const TXFDPR: u8 = 0x84;
    /// RX Frame Data Pointer Register.
    pub const RXFDPR: u8 = 0x86;
    /// Interrupt Enable Register.
    pub const IER: u8 = 0x90;
    /// Interrupt Status Register (write 1 to clear).
    pub const ISR: u8 = 0x92;
    /// RX Frame Count & Threshold Register (`[15:8]` = waiting frame count).
    pub const RXFCTR: u8 = 0x9C;
    /// TX Next Total Frames Size Register.
    pub const TXNTFSR: u8 = 0x9E;
    /// Chip ID and Enable Register (`0x887x`).
    pub const CIDER: u8 = 0xC0;
    /// Port 1 MII Basic Control Register (IEEE 802.3 BMCR).
    pub const P1MBCR: u8 = 0xE4;
    /// Port 1 MII Basic Status Register (IEEE 802.3 BMSR).
    pub const P1MBSR: u8 = 0xE6;
    /// PHY 1 Identifier Low.
    pub const PHY1ILR: u8 = 0xE8;
    /// PHY 1 Identifier High.
    pub const PHY1IHR: u8 = 0xEA;
    /// Port 1 Auto-Negotiation Advertisement Register.
    pub const P1ANAR: u8 = 0xEC;
    /// Port 1 Auto-Negotiation Link Partner Ability Register.
    pub const P1ANLPR: u8 = 0xEE;
    /// Port 1 Control Register.
    pub const P1CR: u8 = 0xF6;
    /// Port 1 Status Register (link, auto-neg, speed, duplex).
    pub const P1SR: u8 = 0xF8;
}

/// KSZ8851SNL register bit masks.
pub mod bits {
    /// `GRR`: Global soft reset.
    pub const GRR_GSR: u16 = 0x0001;
    /// `GRR`: QMU module soft reset.
    pub const GRR_QMU: u16 = 0x0002;

    /// `TXCR`: Transmit enable.
    pub const TXCR_TXE: u16 = 0x0001;
    /// `TXCR`: Transmit CRC enable.
    pub const TXCR_TXCE: u16 = 0x0002;
    /// `TXCR`: Transmit padding enable (< 60-byte frames).
    pub const TXCR_TXPE: u16 = 0x0004;
    /// `TXCR`: Transmit flow control enable.
    pub const TXCR_TXFCE: u16 = 0x0008;
    /// `TXCR`: Flush TXQ.
    pub const TXCR_FTXQ: u16 = 0x0010;
    /// `TXCR`: Standard transmit configuration (CRC + pad + flow control + enable).
    pub const TXCR_DEFAULT: u16 = TXCR_TXE | TXCR_TXCE | TXCR_TXPE | TXCR_TXFCE;

    /// `RXCR1`: Receive enable.
    pub const RXCR1_RXE: u16 = 0x0001;
    /// `RXCR1`: Receive all / promiscuous mode.
    pub const RXCR1_RXAE: u16 = 0x0010;
    /// `RXCR1`: Pass physical/unicast address matching MAC.
    pub const RXCR1_RXPAFMA: u16 = 0x0020;
    /// `RXCR1`: Receive broadcast frames.
    pub const RXCR1_RXBE: u16 = 0x0040;
    /// `RXCR1`: Receive multicast frames.
    pub const RXCR1_RXME: u16 = 0x0080;
    /// `RXCR1`: Receive unicast frames.
    pub const RXCR1_RXUE: u16 = 0x0100;
    /// `RXCR1`: Receive flow control enable.
    pub const RXCR1_RXFCE: u16 = 0x0400;
    /// `RXCR1`: Receive multicast address filtering with MAC address.
    pub const RXCR1_RXMAFMA: u16 = 0x0800;
    /// `RXCR1`: Flush RXQ.
    pub const RXCR1_FRXQ: u16 = 0x4000;

    /// `RXCR2`: Single-frame SPI RX data burst length (`SRDBL = 0b100 << 5`).
    pub const RXCR2_SRDBL_SINGLE: u16 = 0x0080;
    /// `RXCR2`: Receive source address filtering.
    pub const RXCR2_RXSAF: u16 = 0x0002;
    /// `RXCR2`: Standard RXCR2 configuration.
    pub const RXCR2_DEFAULT: u16 = RXCR2_SRDBL_SINGLE;

    /// `TXMIR`: Available TXQ memory byte count mask (`[12:0]`).
    pub const TXMIR_TXMA_MASK: u16 = 0x1FFF;

    /// `RXFHSR`: Frame valid bit.
    pub const RXFHSR_RXFV: u16 = 0x8000;
    /// `RXFHSR`: Frame too long error.
    pub const RXFHSR_RXFTL: u16 = 0x0004;
    /// `RXFHSR`: Runt frame error.
    pub const RXFHSR_RXRF: u16 = 0x0002;
    /// `RXFHSR`: CRC error.
    pub const RXFHSR_RXCE: u16 = 0x0001;
    /// `RXFHSR`: Combined fatal RX frame error mask (`RXCE | RXRF | RXFTL`).
    pub const RXFHSR_ERR_MASK: u16 = RXFHSR_RXCE | RXFHSR_RXRF | RXFHSR_RXFTL;

    /// `RXFHBCR`: Frame byte count mask (`[11:0]`).
    pub const RXFHBCR_MASK: u16 = 0x0FFF;

    /// `TXQCR`: Manual enqueue TXQ frame enable (auto-clears).
    pub const TXQCR_METFE: u16 = 0x0001;
    /// `TXQCR`: Auto-enqueue TXQ frame enable.
    pub const TXQCR_AETFE: u16 = 0x0004;

    /// `RXQCR`: Release RX error frame (auto-clears).
    pub const RXQCR_RRXEF: u16 = 0x0001;
    /// `RXQCR`: Start QMU DMA access (must be set during RXQ/TXQ SPI transfers).
    pub const RXQCR_SDA: u16 = 0x0008;
    /// `RXQCR`: Auto-dequeue RXQ frame enable.
    pub const RXQCR_ADRFE: u16 = 0x0010;
    /// `RXQCR`: RX frame count threshold enable.
    pub const RXQCR_RXFCTE: u16 = 0x0020;

    /// `TXFDPR`: TX frame data pointer auto-increment.
    pub const TXFDPR_TXFPAI: u16 = 0x4000;
    /// `RXFDPR`: RX frame data pointer auto-increment.
    pub const RXFDPR_RXFPAI: u16 = 0x4000;

    /// `ISR`: Clear all interrupt status flags.
    pub const ISR_CLEAR_ALL: u16 = 0xFFFF;

    /// `P1MBCR`: PHY soft reset.
    pub const P1MBCR_RESET: u16 = 0x8000;
    /// `P1MBCR`: Force 100 Mbps when auto-negotiation is disabled.
    pub const P1MBCR_FORCE_100: u16 = 0x2000;
    /// `P1MBCR`: Enable auto-negotiation.
    pub const P1MBCR_AN_ENABLE: u16 = 0x1000;
    /// `P1MBCR`: Restart auto-negotiation.
    pub const P1MBCR_AN_RESTART: u16 = 0x0200;
    /// `P1MBCR`: Force full-duplex when auto-negotiation is disabled.
    pub const P1MBCR_FORCE_FDX: u16 = 0x0100;

    /// `P1MBSR`: Auto-negotiation complete.
    pub const P1MBSR_AN_COMPLETE: u16 = 0x0020;
    /// `P1MBSR`: Link status (latched-low per IEEE 802.3).
    pub const P1MBSR_LINK_STATUS: u16 = 0x0004;

    /// `P1SR`: Operating speed (`1` = 100 Mbps, `0` = 10 Mbps).
    pub const P1SR_OP_SPEED: u16 = 0x0400;
    /// `P1SR`: Operating duplex (`1` = Full Duplex, `0` = Half Duplex).
    pub const P1SR_OP_DUPLEX: u16 = 0x0200;
    /// `P1SR`: Auto-negotiation complete.
    pub const P1SR_AN_DONE: u16 = 0x0040;
    /// `P1SR`: Live link good (`1` = Link Up, `0` = Link Down).
    pub const P1SR_LINK_GOOD: u16 = 0x0020;
}

/// Encodes the 2-byte big-endian SPI command header for a 16-bit KSZ8851 register access.
///
/// Even register addresses (`reg & 2 == 0`) set byte-enables `BE[1:0] = 0b0011`; odd 16-bit
/// words (`reg & 2 == 2`) set `BE[3:2] = 0b1100`.
pub const fn encode_reg16_cmd(op: u16, addr: u8) -> [u8; 2] {
    let byte_en = 0x03u16 << (addr & 2);
    let dword_addr = ((addr & 0xFC) as u16) << 2;
    (op | (byte_en << 10) | dword_addr).to_be_bytes()
}

/// Rounds `len` up to the next 4-byte DWORD multiple required by the KSZ8851 QMU FIFOs.
pub const fn dword_align(len: usize) -> usize {
    (len + 3) & !3
}

/// Decoded `CIDER` (`0xC0`) chip identification register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChipId {
    /// Raw 16-bit `CIDER` value.
    pub raw: u16,
    /// Silicon revision bits `[3:1]`.
    pub revision: u8,
}

impl ChipId {
    /// Decodes a raw `CIDER` word.
    pub const fn from_raw(raw: u16) -> Self {
        Self {
            raw,
            revision: ((raw >> 1) & 0x07) as u8,
        }
    }

    /// Returns `true` when `(raw & CIDER_MASK) == CIDER_ID` (`0x8870`).
    pub const fn is_ksz8851(self) -> bool {
        (self.raw & CIDER_MASK) == CIDER_ID
    }
}

/// Negotiated Ethernet media speed reported by KSZ8851 Port 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkSpeed {
    /// 10BASE-T (10 Mbps).
    Mbps10,
    /// 100BASE-TX (100 Mbps).
    Mbps100,
}

impl LinkSpeed {
    /// Returns the speed in Mbps (`10` or `100`).
    pub const fn mbps(self) -> u16 {
        match self {
            Self::Mbps10 => 10,
            Self::Mbps100 => 100,
        }
    }
}

/// Decoded Port 1 PHY status from `P1SR` (`0xF8`) and `P1MBSR` (`0xE6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhyStatus {
    /// Live link status (`P1SR.LINK_GOOD` and live `P1MBSR.LINK_STATUS`).
    pub link_up: bool,
    /// Auto-negotiation complete (`P1SR.AN_DONE` or `P1MBSR.AN_COMPLETE`).
    pub an_complete: bool,
    /// Negotiated media speed when `link_up` is `true`.
    pub speed: Option<LinkSpeed>,
    /// Full-duplex mode when `link_up` is `true`.
    pub full_duplex: bool,
    /// Raw `P1SR` (`0xF8`) register word.
    pub p1sr: u16,
    /// Raw live `P1MBSR` (`0xE6`) register word.
    pub p1mbsr: u16,
}

impl PhyStatus {
    /// Decodes a [`PhyStatus`] from `P1SR` and live `P1MBSR` words.
    pub const fn from_regs(p1sr: u16, p1mbsr: u16) -> Self {
        let link_up =
            (p1sr & bits::P1SR_LINK_GOOD) != 0 && (p1mbsr & bits::P1MBSR_LINK_STATUS) != 0;
        let an_complete =
            (p1sr & bits::P1SR_AN_DONE) != 0 || (p1mbsr & bits::P1MBSR_AN_COMPLETE) != 0;
        let (speed, full_duplex) = if !link_up {
            (None, false)
        } else {
            let speed = if (p1sr & bits::P1SR_OP_SPEED) != 0 {
                LinkSpeed::Mbps100
            } else {
                LinkSpeed::Mbps10
            };
            let full_duplex = (p1sr & bits::P1SR_OP_DUPLEX) != 0;
            (Some(speed), full_duplex)
        };
        Self {
            link_up,
            an_complete,
            speed,
            full_duplex,
            p1sr,
            p1mbsr,
        }
    }
}

/// Receiver frame filter configuration programmed into `RXCR1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RxFilterConfig {
    /// Receive all frames regardless of destination MAC (`RXCR1.RXAE`).
    pub promiscuous: bool,
    /// Receive all multicast frames (`RXCR1.RXME | RXCR1.RXMAFMA`, needed for mDNS).
    pub all_multicast: bool,
    /// Receive Ethernet broadcast frames (`RXCR1.RXBE`).
    pub broadcast: bool,
    /// Enable IEEE 802.3x receive pause flow control (`RXCR1.RXFCE`).
    pub flow_control: bool,
}

impl RxFilterConfig {
    /// Standard filter: matching unicast + broadcast + multicast + flow control.
    pub const fn new() -> Self {
        Self {
            promiscuous: false,
            all_multicast: true,
            broadcast: true,
            flow_control: true,
        }
    }

    /// Encodes `RXCR1` bits (including `RXCR1_RXE`).
    pub const fn rxcr1_bits(self) -> u16 {
        let mut val = bits::RXCR1_RXE | bits::RXCR1_RXUE | bits::RXCR1_RXPAFMA;
        if self.promiscuous {
            val |= bits::RXCR1_RXAE;
        }
        if self.all_multicast {
            val |= bits::RXCR1_RXME | bits::RXCR1_RXMAFMA;
        }
        if self.broadcast {
            val |= bits::RXCR1_RXBE;
        }
        if self.flow_control {
            val |= bits::RXCR1_RXFCE;
        }
        val
    }
}

impl Default for RxFilterConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Initialization parameters for [`Ksz8851::init`] / [`Ksz8851::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InitConfig {
    /// Local 6-byte Ethernet MAC address programmed into `MARH`/`MARM`/`MARL`.
    pub mac: MacAddr,
    /// Receiver frame filtering policy.
    pub rx_filter: RxFilterConfig,
    /// Enables IEEE 802.3x TX flow control (`TXCR.TXFCE`).
    pub tx_flow_control: bool,
}

impl InitConfig {
    /// Creates a standard configuration for `mac` with multicast and flow control enabled.
    pub const fn new(mac: MacAddr) -> Self {
        Self {
            mac,
            rx_filter: RxFilterConfig::new(),
            tx_flow_control: true,
        }
    }
}

/// Microchip KSZ8851SNL 10/100BASE-TX SPI Ethernet MAC + PHY driver.
#[derive(Debug)]
pub struct Ksz8851<S> {
    spi: S,
    mac: MacAddr,
    rxqcr_base: u16,
    tx_frame_id: u8,
    counters: NetLinkCounters,
}

impl<S> Ksz8851<S> {
    /// Wraps an owned SPI device handle without issuing any bus transfers.
    pub const fn new(spi: S) -> Self {
        Self {
            spi,
            mac: MacAddr::ZERO,
            rxqcr_base: bits::RXQCR_ADRFE | bits::RXQCR_RXFCTE,
            tx_frame_id: 0,
            counters: NetLinkCounters::zero(),
        }
    }

    /// Returns the last configured local MAC address.
    pub const fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Returns accumulated RX/TX frame counters.
    pub const fn counters(&self) -> NetLinkCounters {
        self.counters
    }

    /// Resets accumulated RX/TX frame counters to zero.
    pub fn reset_counters(&mut self) {
        self.counters = NetLinkCounters::zero();
    }

    /// Releases the underlying SPI device handle.
    pub fn free(self) -> S {
        self.spi
    }

    fn next_tx_frame_id(&mut self) -> u16 {
        let id = self.tx_frame_id & 0x3F;
        self.tx_frame_id = self.tx_frame_id.wrapping_add(1) & 0x3F;
        id as u16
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

impl<S: SpiDevice> Ksz8851<S> {
    /// Reads the raw `CIDER` (`0xC0`) register and decodes [`ChipId`].
    pub fn read_chip_id(&mut self) -> Result<ChipId> {
        Ok(ChipId::from_raw(self.read_reg16(reg::CIDER)?))
    }

    /// Probes the chip and verifies `(CIDER & 0xFFF0) == 0x8870`.
    pub fn probe(&mut self) -> Result<ChipId> {
        let id = self.read_chip_id()?;
        if !id.is_ksz8851() {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Issues a global soft reset via `GRR.GSR` (`0x26`) and waits for chip recovery.
    pub fn global_soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg16(reg::GRR, bits::GRR_GSR)?;
        delay.delay_ms(10);
        self.write_reg16(reg::GRR, 0x0000)?;
        delay.delay_ms(1);
        Ok(())
    }

    /// Probes `CIDER`, resets via `GRR`, programs MAC (`MARH`/`MARM`/`MARL`), configures QMU
    /// TX/RX pointers and filters, restarts Port 1 auto-negotiation, and enables TX/RX.
    pub fn init<D: DelayNs>(&mut self, config: &InitConfig, delay: &mut D) -> Result<ChipId> {
        let id = self.probe()?;
        self.global_soft_reset(delay)?;

        self.write_mac(config.mac)?;

        // Configure QMU pointers and single-frame auto-dequeue.
        self.write_reg16(reg::TXFDPR, bits::TXFDPR_TXFPAI)?;
        self.write_reg16(reg::RXFDPR, bits::RXFDPR_RXFPAI)?;
        self.write_reg16(reg::RXFCTR, 0x0001)?;
        self.rxqcr_base = bits::RXQCR_ADRFE | bits::RXQCR_RXFCTE;
        self.write_reg16(reg::RXQCR, self.rxqcr_base)?;
        self.write_reg16(reg::RXCR2, bits::RXCR2_DEFAULT)?;

        // Enable TX and RX paths.
        let mut txcr = bits::TXCR_TXE | bits::TXCR_TXCE | bits::TXCR_TXPE;
        if config.tx_flow_control {
            txcr |= bits::TXCR_TXFCE;
        }
        self.write_reg16(reg::TXCR, txcr)?;
        self.write_reg16(reg::RXCR1, config.rx_filter.rxcr1_bits())?;

        // Clear any pending interrupts and enable auto-negotiation on Port 1.
        self.write_reg16(reg::ISR, bits::ISR_CLEAR_ALL)?;
        self.write_reg16(reg::IER, 0x0000)?;
        self.write_reg16(
            reg::P1MBCR,
            bits::P1MBCR_AN_ENABLE | bits::P1MBCR_AN_RESTART,
        )?;

        self.counters = NetLinkCounters::zero();
        Ok(id)
    }

    /// Programs the 6-byte local MAC address into `MARH`, `MARM`, and `MARL`.
    pub fn write_mac(&mut self, mac: MacAddr) -> Result<()> {
        let b = mac.octets();
        self.write_reg16(reg::MARH, u16::from_be_bytes([b[0], b[1]]))?;
        self.write_reg16(reg::MARM, u16::from_be_bytes([b[2], b[3]]))?;
        self.write_reg16(reg::MARL, u16::from_be_bytes([b[4], b[5]]))?;
        self.mac = mac;
        Ok(())
    }

    /// Reads the 6-byte local MAC address from `MARH`, `MARM`, and `MARL`.
    pub fn read_mac(&mut self) -> Result<MacAddr> {
        let [b0, b1] = self.read_reg16(reg::MARH)?.to_be_bytes();
        let [b2, b3] = self.read_reg16(reg::MARM)?.to_be_bytes();
        let [b4, b5] = self.read_reg16(reg::MARL)?.to_be_bytes();
        Ok(MacAddr::new([b0, b1, b2, b3, b4, b5]))
    }

    /// Reads Port 1 link, auto-negotiation, speed, and duplex status from `P1SR` and `P1MBSR`.
    ///
    /// Reads `P1MBSR` twice to clear the IEEE 802.3 latched-low link status bit.
    pub fn phy_status(&mut self) -> Result<PhyStatus> {
        let _ = self.read_reg16(reg::P1MBSR)?;
        let p1mbsr = self.read_reg16(reg::P1MBSR)?;
        let p1sr = self.read_reg16(reg::P1SR)?;
        Ok(PhyStatus::from_regs(p1sr, p1mbsr))
    }

    /// Returns `true` when Port 1 reports link up.
    pub fn is_link_up(&mut self) -> Result<bool> {
        Ok(self.phy_status()?.link_up)
    }

    /// Returns the number of complete received frames waiting in the QMU RX FIFO (`RXFCTR[15:8]`).
    pub fn rx_frame_count(&mut self) -> Result<u8> {
        Ok((self.read_reg16(reg::RXFCTR)? >> 8) as u8)
    }

    /// Returns available free bytes in the QMU TX FIFO (`TXMIR[12:0]`).
    pub fn tx_free_bytes(&mut self) -> Result<u16> {
        Ok(self.read_reg16(reg::TXMIR)? & bits::TXMIR_TXMA_MASK)
    }

    /// Transmits one complete Ethernet II frame (excluding FCS) through the QMU TX FIFO.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `frame.len()` is outside `14..=1518`,
    /// `Err(Status::BUSY)` if TXQ lacks free space, or `Err(Status::TIMED_OUT)` if manual
    /// enqueue fails to clear `TXQCR.METFE`.
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        if frame.len() < MIN_FRAME_LEN || frame.len() > MAX_TX_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let aligned_len = dword_align(frame.len());
        let required = TX_HEADER_LEN + aligned_len;
        if (self.tx_free_bytes()? as usize) < required {
            self.counters.record_tx_error();
            return Err(Status::BUSY);
        }

        let ctrl = self.next_tx_frame_id();
        let [c_lo, c_hi] = ctrl.to_le_bytes();
        let [l_lo, l_hi] = (frame.len() as u16).to_le_bytes();
        let tx_hdr = [opcode::TXQ_WRITE, c_lo, c_hi, l_lo, l_hi];
        let pad_len = aligned_len - frame.len();
        let pad = [0u8; 3];

        self.write_reg16(reg::RXQCR, self.rxqcr_base | bits::RXQCR_SDA)?;
        let write_res = if pad_len > 0 {
            let mut ops = [
                Operation::Write(&tx_hdr),
                Operation::Write(frame),
                Operation::Write(&pad[..pad_len]),
            ];
            self.spi.transaction(&mut ops).map_err(spi_status)
        } else {
            let mut ops = [Operation::Write(&tx_hdr), Operation::Write(frame)];
            self.spi.transaction(&mut ops).map_err(spi_status)
        };
        let clear_res = self.write_reg16(reg::RXQCR, self.rxqcr_base);
        write_res?;
        clear_res?;

        self.write_reg16(reg::TXQCR, bits::TXQCR_METFE)?;
        for _ in 0..TX_ENQUEUE_MAX_POLLS {
            if (self.read_reg16(reg::TXQCR)? & bits::TXQCR_METFE) == 0 {
                self.counters.record_tx(frame.len() as u32);
                return Ok(());
            }
        }
        self.counters.record_tx_error();
        Err(Status::TIMED_OUT)
    }

    /// Receives one Ethernet II frame (with 4-byte FCS stripped) from the QMU RX FIFO into `out`.
    ///
    /// Returns `Ok(None)` when `RXFCTR` reports zero queued frames. Drops corrupted frames via
    /// `RXQCR.RRXEF` (`Err(Status::IO)`) and releases oversized frames (`Err(Status::BUFFER_TOO_SMALL)`)
    /// so subsequent frames stay aligned.
    pub fn recv_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        if self.rx_frame_count()? == 0 {
            return Ok(None);
        }

        let status = self.read_reg16(reg::RXFHSR)?;
        let raw_len = (self.read_reg16(reg::RXFHBCR)? & bits::RXFHBCR_MASK) as usize;

        if (status & bits::RXFHSR_RXFV) == 0
            || (status & bits::RXFHSR_ERR_MASK) != 0
            || !(FCS_LEN..=MAX_RX_FRAME_LEN + FCS_LEN).contains(&raw_len)
        {
            self.counters.record_rx_error();
            let _ = self.release_rx_error_frame();
            return Err(Status::IO);
        }

        let payload_len = raw_len - FCS_LEN;
        if payload_len > out.len() {
            self.counters.record_rx_error();
            let _ = self.release_rx_error_frame();
            return Err(Status::BUFFER_TOO_SMALL);
        }

        let aligned_len = dword_align(raw_len);
        let tail_len = aligned_len - payload_len; // 4-byte FCS + 0..=3 DWORD pad bytes (4..=7 bytes)

        self.write_reg16(reg::RXFDPR, bits::RXFDPR_RXFPAI)?;
        self.write_reg16(reg::RXQCR, self.rxqcr_base | bits::RXQCR_SDA)?;

        let cmd = [opcode::RXQ_READ];
        let mut prefix = [0u8; RX_FIFO_PREFIX_LEN];
        let mut tail = [0u8; 8];
        let read_res = {
            let mut ops = [
                Operation::Write(&cmd),
                Operation::Read(&mut prefix),
                Operation::Read(&mut out[..payload_len]),
                Operation::Read(&mut tail[..tail_len]),
            ];
            self.spi.transaction(&mut ops).map_err(spi_status)
        };
        let clear_res = self.write_reg16(reg::RXQCR, self.rxqcr_base);
        read_res?;
        clear_res?;

        self.counters.record_rx(payload_len as u32);
        Ok(Some(payload_len))
    }

    /// Releases the current frame at the head of the QMU RX FIFO via `RXQCR.RRXEF`.
    pub fn release_rx_error_frame(&mut self) -> Result<()> {
        self.write_reg16(reg::RXQCR, self.rxqcr_base | bits::RXQCR_RRXEF)
    }

    /// Exports current link state, speed, duplex, MAC, IPv4, and counters as a [`NetLinkSnapshot`].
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

    /// Reads one 16-bit internal KSZ8851 register (little-endian data phase).
    pub fn read_reg16(&mut self, addr: u8) -> Result<u16> {
        let cmd = encode_reg16_cmd(opcode::REG_READ, addr);
        let mut rx = [0u8; 2];
        let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
        self.spi.transaction(&mut ops).map_err(spi_status)?;
        Ok(u16::from_le_bytes(rx))
    }

    /// Writes one 16-bit internal KSZ8851 register (little-endian data phase).
    pub fn write_reg16(&mut self, addr: u8, value: u16) -> Result<()> {
        let cmd = encode_reg16_cmd(opcode::REG_WRITE, addr);
        let [lo, hi] = value.to_le_bytes();
        let tx = [cmd[0], cmd[1], lo, hi];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    /// Drains `len` raw bytes from the RXQ FIFO when `RXQCR.SDA` is already asserted.
    pub fn drain_rxq_bytes(&mut self, mut remaining: usize) -> Result<()> {
        let cmd = [opcode::RXQ_READ];
        let mut discard = [0u8; DRAIN_CHUNK_LEN];
        while remaining > 0 {
            let chunk = remaining.min(DRAIN_CHUNK_LEN);
            let mut ops = [
                Operation::Write(&cmd),
                Operation::Read(&mut discard[..chunk]),
            ];
            self.spi.transaction(&mut ops).map_err(spi_status)?;
            remaining -= chunk;
        }
        Ok(())
    }
}

#[cfg(feature = "async")]
impl<S: lemnos_hal::asynch::spi::SpiDevice> Ksz8851<S> {
    /// Async twin of [`Ksz8851::read_chip_id`].
    pub async fn read_chip_id_async(&mut self) -> Result<ChipId> {
        Ok(ChipId::from_raw(self.read_reg16_async(reg::CIDER).await?))
    }

    /// Async twin of [`Ksz8851::probe`].
    pub async fn probe_async(&mut self) -> Result<ChipId> {
        let id = self.read_chip_id_async().await?;
        if !id.is_ksz8851() {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Ksz8851::global_soft_reset`].
    pub async fn global_soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg16_async(reg::GRR, bits::GRR_GSR).await?;
        delay.delay_ms(10).await;
        self.write_reg16_async(reg::GRR, 0x0000).await?;
        delay.delay_ms(1).await;
        Ok(())
    }

    /// Async twin of [`Ksz8851::init`].
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &InitConfig,
        delay: &mut D,
    ) -> Result<ChipId> {
        let id = self.probe_async().await?;
        self.global_soft_reset_async(delay).await?;

        self.write_mac_async(config.mac).await?;

        self.write_reg16_async(reg::TXFDPR, bits::TXFDPR_TXFPAI)
            .await?;
        self.write_reg16_async(reg::RXFDPR, bits::RXFDPR_RXFPAI)
            .await?;
        self.write_reg16_async(reg::RXFCTR, 0x0001).await?;
        self.rxqcr_base = bits::RXQCR_ADRFE | bits::RXQCR_RXFCTE;
        self.write_reg16_async(reg::RXQCR, self.rxqcr_base).await?;
        self.write_reg16_async(reg::RXCR2, bits::RXCR2_DEFAULT)
            .await?;

        let mut txcr = bits::TXCR_TXE | bits::TXCR_TXCE | bits::TXCR_TXPE;
        if config.tx_flow_control {
            txcr |= bits::TXCR_TXFCE;
        }
        self.write_reg16_async(reg::TXCR, txcr).await?;
        self.write_reg16_async(reg::RXCR1, config.rx_filter.rxcr1_bits())
            .await?;

        self.write_reg16_async(reg::ISR, bits::ISR_CLEAR_ALL)
            .await?;
        self.write_reg16_async(reg::IER, 0x0000).await?;
        self.write_reg16_async(
            reg::P1MBCR,
            bits::P1MBCR_AN_ENABLE | bits::P1MBCR_AN_RESTART,
        )
        .await?;

        self.counters = NetLinkCounters::zero();
        Ok(id)
    }

    /// Async twin of [`Ksz8851::write_mac`].
    pub async fn write_mac_async(&mut self, mac: MacAddr) -> Result<()> {
        let b = mac.octets();
        self.write_reg16_async(reg::MARH, u16::from_be_bytes([b[0], b[1]]))
            .await?;
        self.write_reg16_async(reg::MARM, u16::from_be_bytes([b[2], b[3]]))
            .await?;
        self.write_reg16_async(reg::MARL, u16::from_be_bytes([b[4], b[5]]))
            .await?;
        self.mac = mac;
        Ok(())
    }

    /// Async twin of [`Ksz8851::read_mac`].
    pub async fn read_mac_async(&mut self) -> Result<MacAddr> {
        let [b0, b1] = self.read_reg16_async(reg::MARH).await?.to_be_bytes();
        let [b2, b3] = self.read_reg16_async(reg::MARM).await?.to_be_bytes();
        let [b4, b5] = self.read_reg16_async(reg::MARL).await?.to_be_bytes();
        Ok(MacAddr::new([b0, b1, b2, b3, b4, b5]))
    }

    /// Async twin of [`Ksz8851::phy_status`].
    pub async fn phy_status_async(&mut self) -> Result<PhyStatus> {
        let _ = self.read_reg16_async(reg::P1MBSR).await?;
        let p1mbsr = self.read_reg16_async(reg::P1MBSR).await?;
        let p1sr = self.read_reg16_async(reg::P1SR).await?;
        Ok(PhyStatus::from_regs(p1sr, p1mbsr))
    }

    /// Async twin of [`Ksz8851::is_link_up`].
    pub async fn is_link_up_async(&mut self) -> Result<bool> {
        Ok(self.phy_status_async().await?.link_up)
    }

    /// Async twin of [`Ksz8851::rx_frame_count`].
    pub async fn rx_frame_count_async(&mut self) -> Result<u8> {
        Ok((self.read_reg16_async(reg::RXFCTR).await? >> 8) as u8)
    }

    /// Async twin of [`Ksz8851::tx_free_bytes`].
    pub async fn tx_free_bytes_async(&mut self) -> Result<u16> {
        Ok(self.read_reg16_async(reg::TXMIR).await? & bits::TXMIR_TXMA_MASK)
    }

    /// Async twin of [`Ksz8851::send_frame`].
    pub async fn send_frame_async(&mut self, frame: &[u8]) -> Result<()> {
        if frame.len() < MIN_FRAME_LEN || frame.len() > MAX_TX_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let aligned_len = dword_align(frame.len());
        let required = TX_HEADER_LEN + aligned_len;
        if (self.tx_free_bytes_async().await? as usize) < required {
            self.counters.record_tx_error();
            return Err(Status::BUSY);
        }

        let ctrl = self.next_tx_frame_id();
        let [c_lo, c_hi] = ctrl.to_le_bytes();
        let [l_lo, l_hi] = (frame.len() as u16).to_le_bytes();
        let tx_hdr = [opcode::TXQ_WRITE, c_lo, c_hi, l_lo, l_hi];
        let pad_len = aligned_len - frame.len();
        let pad = [0u8; 3];

        self.write_reg16_async(reg::RXQCR, self.rxqcr_base | bits::RXQCR_SDA)
            .await?;
        let write_res = if pad_len > 0 {
            let mut ops = [
                Operation::Write(&tx_hdr),
                Operation::Write(frame),
                Operation::Write(&pad[..pad_len]),
            ];
            self.spi.transaction(&mut ops).await.map_err(spi_status)
        } else {
            let mut ops = [Operation::Write(&tx_hdr), Operation::Write(frame)];
            self.spi.transaction(&mut ops).await.map_err(spi_status)
        };
        let clear_res = self.write_reg16_async(reg::RXQCR, self.rxqcr_base).await;
        write_res?;
        clear_res?;

        self.write_reg16_async(reg::TXQCR, bits::TXQCR_METFE)
            .await?;
        for _ in 0..TX_ENQUEUE_MAX_POLLS {
            if (self.read_reg16_async(reg::TXQCR).await? & bits::TXQCR_METFE) == 0 {
                self.counters.record_tx(frame.len() as u32);
                return Ok(());
            }
        }
        self.counters.record_tx_error();
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`Ksz8851::recv_frame`].
    pub async fn recv_frame_async(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        if self.rx_frame_count_async().await? == 0 {
            return Ok(None);
        }

        let status = self.read_reg16_async(reg::RXFHSR).await?;
        let raw_len = (self.read_reg16_async(reg::RXFHBCR).await? & bits::RXFHBCR_MASK) as usize;

        if (status & bits::RXFHSR_RXFV) == 0
            || (status & bits::RXFHSR_ERR_MASK) != 0
            || !(FCS_LEN..=MAX_RX_FRAME_LEN + FCS_LEN).contains(&raw_len)
        {
            self.counters.record_rx_error();
            let _ = self.release_rx_error_frame_async().await;
            return Err(Status::IO);
        }

        let payload_len = raw_len - FCS_LEN;
        if payload_len > out.len() {
            self.counters.record_rx_error();
            let _ = self.release_rx_error_frame_async().await;
            return Err(Status::BUFFER_TOO_SMALL);
        }

        let aligned_len = dword_align(raw_len);
        let tail_len = aligned_len - payload_len;

        self.write_reg16_async(reg::RXFDPR, bits::RXFDPR_RXFPAI)
            .await?;
        self.write_reg16_async(reg::RXQCR, self.rxqcr_base | bits::RXQCR_SDA)
            .await?;

        let cmd = [opcode::RXQ_READ];
        let mut prefix = [0u8; RX_FIFO_PREFIX_LEN];
        let mut tail = [0u8; 8];
        let read_res = {
            let mut ops = [
                Operation::Write(&cmd),
                Operation::Read(&mut prefix),
                Operation::Read(&mut out[..payload_len]),
                Operation::Read(&mut tail[..tail_len]),
            ];
            self.spi.transaction(&mut ops).await.map_err(spi_status)
        };
        let clear_res = self.write_reg16_async(reg::RXQCR, self.rxqcr_base).await;
        read_res?;
        clear_res?;

        self.counters.record_rx(payload_len as u32);
        Ok(Some(payload_len))
    }

    /// Async twin of [`Ksz8851::release_rx_error_frame`].
    pub async fn release_rx_error_frame_async(&mut self) -> Result<()> {
        self.write_reg16_async(reg::RXQCR, self.rxqcr_base | bits::RXQCR_RRXEF)
            .await
    }

    /// Async twin of [`Ksz8851::to_net_link_snapshot`].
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

    /// Async twin of [`Ksz8851::read_reg16`].
    pub async fn read_reg16_async(&mut self, addr: u8) -> Result<u16> {
        let cmd = encode_reg16_cmd(opcode::REG_READ, addr);
        let mut rx = [0u8; 2];
        let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)?;
        Ok(u16::from_le_bytes(rx))
    }

    /// Async twin of [`Ksz8851::write_reg16`].
    pub async fn write_reg16_async(&mut self, addr: u8, value: u16) -> Result<()> {
        let cmd = encode_reg16_cmd(opcode::REG_WRITE, addr);
        let [lo, hi] = value.to_le_bytes();
        let tx = [cmd[0], cmd[1], lo, hi];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }
}
