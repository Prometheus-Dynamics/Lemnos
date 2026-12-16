//! Generic, board-agnostic Microchip ENC28J60 10BASE-T SPI Ethernet MAC+PHY controller driver
//! over [`lemnos_hal::spi::SpiDevice`] and [`lemnos_hal::asynch::spi::SpiDevice`].
//!
//! Status: `untested on board`.
//!
//! Implements the ENC28J60 SPI instruction set (`RCR`, `WCR`, `BFS`, `BFC`, `RBM`, `WBM`, `SRC`),
//! automatic 4-bank register selection (`ECON1.BSEL`), MAC/MII dummy-byte read handling, silicon
//! revision probing (`EREVID`), internal PHY MII register read/write (`MIREGADR`/`MICMD`/`MISTAT`/
//! `MIRD`/`MIWR`, `PHSTAT1`/`PHSTAT2`), 8 KiB SRAM RX/TX ring-buffer Ethernet II framing with
//! Microchip Rev B7 errata handling (`ERXST = 0x0000` and odd `ERXRDPT`), and
//! [`NetLinkSnapshot`] export. Zero heap allocations, zero floating-point arithmetic, and
//! `#![forbid(unsafe_code)]`.
//!
//! Register maps, SPI opcodes, MII PHY access timing, and RX/TX buffer layouts follow the
//! Microchip ENC28J60 datasheet (`DS39662E`) and Revision B7 Silicon Errata (`DS80349C`).

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::spi::{Error as SpiError, Operation, SpiDevice};

pub use lemnos_contract_net_link::{Ipv4Addr, LinkState, LinkTransport, MacAddr, NetLinkSnapshot};
pub use lemnos_core::{Result, Status};

/// Maximum standard Ethernet II frame payload + header without 4-byte FCS (`1514` bytes).
pub const MAX_FRAME_LEN: usize = 1514;
/// Maximum wire Ethernet frame length including 4-byte FCS (`1518` bytes).
pub const MAX_WIRE_FRAME_LEN: u16 = 1518;

/// Default 8 KiB SRAM RX ring start (`0x0000` per ENC28J60 Errata #5).
pub const RX_BUF_START: u16 = 0x0000;
/// Default 8 KiB SRAM RX ring end (`0x19FF`, 6,656 bytes).
pub const RX_BUF_END: u16 = 0x19FF;
/// Default 8 KiB SRAM TX buffer start (`0x1A00`, 1,536 bytes).
pub const TX_BUF_START: u16 = 0x1A00;
/// Default 8 KiB SRAM TX buffer end (`0x1FFF`).
pub const TX_BUF_END: u16 = 0x1FFF;

/// Hardware reset pulse and post-reset settle times (milliseconds).
const HARD_RESET_LOW_MS: u32 = 2;
const HARD_RESET_POST_MS: u32 = 10;

/// Soft-reset settle delay (ENC28J60 Errata #2: wait >= 1 ms after `SRC` before polling `CLKRDY`).
const SOFT_RESET_WAIT_MS: u32 = 2;
const CLKRDY_MAX_POLLS: u32 = 50;
const MII_BUSY_MAX_POLLS: u32 = 100;

/// ENC28J60 SPI instruction opcodes (`DS39662E` Table 4-1).
pub mod opcode {
    /// Read Control Register (`000aaaaa`).
    pub const RCR: u8 = 0x00;
    /// Read Buffer Memory (`00111010`).
    pub const RBM: u8 = 0x3A;
    /// Write Control Register (`010aaaaa`).
    pub const WCR: u8 = 0x40;
    /// Write Buffer Memory (`01111010`).
    pub const WBM: u8 = 0x7A;
    /// Bit Field Set (`100aaaaa`, ETH registers only).
    pub const BFS: u8 = 0x80;
    /// Bit Field Clear (`101aaaaa`, ETH registers only).
    pub const BFC: u8 = 0xA0;
    /// System Reset Command (`11111111`).
    pub const SRC: u8 = 0xFF;
}

/// Encoded ENC28J60 control register descriptor (`bank`, `addr`, and `is_mac_mii` dummy-byte flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Reg {
    /// Register bank (`0..=3`), or `None` for common registers (`0x1B..=0x1F`).
    pub bank: Option<u8>,
    /// 5-bit register offset (`0x00..=0x1F`).
    pub addr: u8,
    /// `true` for MAC/MII registers that return a leading dummy byte on `RCR`.
    pub is_mac_mii: bool,
}

impl Reg {
    const fn common(addr: u8) -> Self {
        Self {
            bank: None,
            addr,
            is_mac_mii: false,
        }
    }

    const fn eth(bank: u8, addr: u8) -> Self {
        Self {
            bank: Some(bank),
            addr,
            is_mac_mii: false,
        }
    }

    const fn mac(bank: u8, addr: u8) -> Self {
        Self {
            bank: Some(bank),
            addr,
            is_mac_mii: true,
        }
    }
}

/// ENC28J60 banked control registers (`DS39662E` Table 3-1).
pub mod reg {
    use super::Reg;

    // Common registers (accessible in all banks)
    /// Ethernet Interrupt Enable (`0x1B`).
    pub const EIE: Reg = Reg::common(0x1B);
    /// Ethernet Interrupt Request (`0x1C`).
    pub const EIR: Reg = Reg::common(0x1C);
    /// Ethernet Status (`0x1D`).
    pub const ESTAT: Reg = Reg::common(0x1D);
    /// Ethernet Control 2 (`0x1E`).
    pub const ECON2: Reg = Reg::common(0x1E);
    /// Ethernet Control 1 (`0x1F`).
    pub const ECON1: Reg = Reg::common(0x1F);

    // Bank 0: Buffer pointers
    /// Read Pointer Low/High (`0x00`/`0x01`).
    pub const ERDPTL: Reg = Reg::eth(0, 0x00);
    pub const ERDPTH: Reg = Reg::eth(0, 0x01);
    /// Write Pointer Low/High (`0x02`/`0x03`).
    pub const EWRPTL: Reg = Reg::eth(0, 0x02);
    pub const EWRPTH: Reg = Reg::eth(0, 0x03);
    /// TX Start Low/High (`0x04`/`0x05`).
    pub const ETXSTL: Reg = Reg::eth(0, 0x04);
    pub const ETXSTH: Reg = Reg::eth(0, 0x05);
    /// TX End Low/High (`0x06`/`0x07`).
    pub const ETXNDL: Reg = Reg::eth(0, 0x06);
    pub const ETXNDH: Reg = Reg::eth(0, 0x07);
    /// RX Start Low/High (`0x08`/`0x09`).
    pub const ERXSTL: Reg = Reg::eth(0, 0x08);
    pub const ERXSTH: Reg = Reg::eth(0, 0x09);
    /// RX End Low/High (`0x0A`/`0x0B`).
    pub const ERXNDL: Reg = Reg::eth(0, 0x0A);
    pub const ERXNDH: Reg = Reg::eth(0, 0x0B);
    /// RX Read Pointer Low/High (`0x0C`/`0x0D`).
    pub const ERXRDPTL: Reg = Reg::eth(0, 0x0C);
    pub const ERXRDPTH: Reg = Reg::eth(0, 0x0D);

    // Bank 1: RX filters & packet count
    /// Ethernet Receive Filter Control (`0x18`).
    pub const ERXFCON: Reg = Reg::eth(1, 0x18);
    /// Ethernet Packet Count (`0x19`).
    pub const EPKTCNT: Reg = Reg::eth(1, 0x19);

    // Bank 2: MAC & MII registers (dummy byte on RCR!)
    /// MAC Control 1 (`0x00`).
    pub const MACON1: Reg = Reg::mac(2, 0x00);
    /// MAC Control 3 (`0x02`).
    pub const MACON3: Reg = Reg::mac(2, 0x02);
    /// MAC Control 4 (`0x03`).
    pub const MACON4: Reg = Reg::mac(2, 0x03);
    /// MAC Back-to-Back Inter-Packet Gap (`0x04`).
    pub const MABBIPG: Reg = Reg::mac(2, 0x04);
    /// Non-Back-to-Back Inter-Packet Gap Low/High (`0x06`/`0x07`).
    pub const MAIPGL: Reg = Reg::mac(2, 0x06);
    pub const MAIPGH: Reg = Reg::mac(2, 0x07);
    /// Maximum Frame Length Low/High (`0x0A`/`0x0B`).
    pub const MAMXFLL: Reg = Reg::mac(2, 0x0A);
    pub const MAMXFLH: Reg = Reg::mac(2, 0x0B);
    /// MII Command (`0x12`).
    pub const MICMD: Reg = Reg::mac(2, 0x12);
    /// MII Register Address (`0x14`).
    pub const MIREGADR: Reg = Reg::mac(2, 0x14);
    /// MII Write Data Low/High (`0x16`/`0x17`).
    pub const MIWRL: Reg = Reg::mac(2, 0x16);
    pub const MIWRH: Reg = Reg::mac(2, 0x17);
    /// MII Read Data Low/High (`0x18`/`0x19`).
    pub const MIRDL: Reg = Reg::mac(2, 0x18);
    pub const MIRDH: Reg = Reg::mac(2, 0x19);

    // Bank 3: MAC address, MISTAT, and silicon revision
    /// MAC Address Byte 5 (`mac[4]`, `0x00`).
    pub const MAADR5: Reg = Reg::mac(3, 0x00);
    /// MAC Address Byte 6 (`mac[5]`, `0x01`).
    pub const MAADR6: Reg = Reg::mac(3, 0x01);
    /// MAC Address Byte 3 (`mac[2]`, `0x02`).
    pub const MAADR3: Reg = Reg::mac(3, 0x02);
    /// MAC Address Byte 4 (`mac[3]`, `0x03`).
    pub const MAADR4: Reg = Reg::mac(3, 0x03);
    /// MAC Address Byte 1 (`mac[0]`, `0x04`).
    pub const MAADR1: Reg = Reg::mac(3, 0x04);
    /// MAC Address Byte 2 (`mac[1]`, `0x05`).
    pub const MAADR2: Reg = Reg::mac(3, 0x05);
    /// MII Status (`0x0A`, `BUSY = 0x01`).
    pub const MISTAT: Reg = Reg::mac(3, 0x0A);
    /// Ethernet Revision ID (`0x12`, ETH register: e.g. `0x06` = Rev B7).
    pub const EREVID: Reg = Reg::eth(3, 0x12);
}

/// Bit masks for ENC28J60 control registers.
pub mod bits {
    /// `ESTAT.CLKRDY`: oscillator ready (`bit 0`).
    pub const ESTAT_CLKRDY: u8 = 1 << 0;
    /// `ECON2.AUTOINC`: auto-increment buffer pointers (`bit 7`).
    pub const ECON2_AUTOINC: u8 = 1 << 7;
    /// `ECON2.PKTDEC`: decrement `EPKTCNT` (`bit 6`).
    pub const ECON2_PKTDEC: u8 = 1 << 6;
    /// `ECON1.TXRST`: reset TX logic (`bit 7`).
    pub const ECON1_TXRST: u8 = 1 << 7;
    /// `ECON1.TXRTS`: transmit request to send (`bit 3`).
    pub const ECON1_TXRTS: u8 = 1 << 3;
    /// `ECON1.RXEN`: receive enable (`bit 2`).
    pub const ECON1_RXEN: u8 = 1 << 2;
    /// `ECON1.BSEL[1:0]`: bank select mask (`0x03`).
    pub const ECON1_BSEL_MASK: u8 = 0x03;

    /// `ERXFCON.UCEN` (unicast), `CRCEN` (CRC valid), `BCEN` (broadcast), `MCEN` (multicast).
    pub const ERXFCON_UCEN: u8 = 1 << 7;
    pub const ERXFCON_CRCEN: u8 = 1 << 5;
    pub const ERXFCON_MCEN: u8 = 1 << 1;
    pub const ERXFCON_BCEN: u8 = 1 << 0;

    /// `MACON1` bits: `MARXEN` | `RXPAUS` | `TXPAUS`.
    pub const MACON1_MARXEN: u8 = 1 << 0;
    pub const MACON1_RXPAUS: u8 = 1 << 2;
    pub const MACON1_TXPAUS: u8 = 1 << 3;

    /// `MACON3` bits: pad short frames to 60 B + append CRC + frame length check + full duplex.
    pub const MACON3_PADCFG0: u8 = 1 << 5;
    pub const MACON3_TXCRCEN: u8 = 1 << 4;
    pub const MACON3_FRMLNEN: u8 = 1 << 1;
    pub const MACON3_FULDPX: u8 = 1 << 0;

    /// `MACON4.DEFER`: defer transmission indefinitely on medium busy (`bit 6`).
    pub const MACON4_DEFER: u8 = 1 << 6;

    /// `MICMD.MIIRD`: trigger single MII PHY register read (`bit 0`).
    pub const MICMD_MIIRD: u8 = 1 << 0;
    /// `MISTAT.BUSY`: MII operation in progress (`bit 0`).
    pub const MISTAT_BUSY: u8 = 1 << 0;
}

/// Internal ENC28J60 PHY register addresses (accessed via `MIREGADR`/`MICMD`/`MIRD`/`MIWR`).
pub mod phy_reg {
    /// PHY Control 1 (`0x00`, `PDPXMD` bit 8 = full duplex).
    pub const PHCON1: u8 = 0x00;
    /// PHY Status 1 (`0x01`, `LLSTAT` bit 2 = latched-low link status).
    pub const PHSTAT1: u8 = 0x01;
    /// PHY ID 1 (`0x02`, `0x0083`).
    pub const PHID1: u8 = 0x02;
    /// PHY ID 2 (`0x03`, `0x1400`).
    pub const PHID2: u8 = 0x03;
    /// PHY Control 2 (`0x10`, `HDLDIS` bit 8 = disable half-duplex loopback).
    pub const PHCON2: u8 = 0x10;
    /// PHY Status 2 (`0x11`, `LSTAT` bit 10 = live link up, `DPXSTAT` bit 9 = full duplex).
    pub const PHSTAT2: u8 = 0x11;
}

/// Bit definitions for internal PHY registers.
pub mod phy_bits {
    /// `PHCON1.PDPXMD` (`bit 8`): full-duplex mode.
    pub const PHCON1_PDPXMD: u16 = 1 << 8;
    /// `PHCON2.HDLDIS` (`bit 8`): disable automatic loopback in half-duplex.
    pub const PHCON2_HDLDIS: u16 = 1 << 8;
    /// `PHSTAT1.LLSTAT` (`bit 2`): latched-low link status.
    pub const PHSTAT1_LLSTAT: u16 = 1 << 2;
    /// `PHSTAT2.LSTAT` (`bit 10`): live link status (`1` = up).
    pub const PHSTAT2_LSTAT: u16 = 1 << 10;
    /// `PHSTAT2.DPXSTAT` (`bit 9`): active duplex (`1` = full duplex, `0` = half duplex).
    pub const PHSTAT2_DPXSTAT: u16 = 1 << 9;
}

/// Decoded ENC28J60 internal 10BASE-T PHY status (`PHSTAT1` + `PHSTAT2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhyStatus {
    /// Raw `PHSTAT1` (`0x01`) register word.
    pub phstat1: u16,
    /// Raw `PHSTAT2` (`0x11`) register word.
    pub phstat2: u16,
    /// `true` when `PHSTAT2.LSTAT` (`bit 10`) is set.
    pub link_up: bool,
    /// `true` when `PHSTAT2.DPXSTAT` (`bit 9`) is set.
    pub full_duplex: bool,
}

impl PhyStatus {
    /// Decodes `PHSTAT1` and `PHSTAT2` register words.
    pub const fn decode(phstat1: u16, phstat2: u16) -> Self {
        let link_up = (phstat2 & phy_bits::PHSTAT2_LSTAT) != 0;
        let full_duplex = (phstat2 & phy_bits::PHSTAT2_DPXSTAT) != 0;
        Self {
            phstat1,
            phstat2,
            link_up,
            full_duplex,
        }
    }

    /// Exports this 10BASE-T PHY status as a [`NetLinkSnapshot`].
    pub const fn to_snapshot(
        self,
        id: &'static str,
        mac: Option<MacAddr>,
        ipv4: Option<Ipv4Addr>,
        prefix_len: u8,
    ) -> NetLinkSnapshot {
        let mut snap = NetLinkSnapshot::new(id, LinkTransport::EthernetRmii);
        snap.state = if self.link_up {
            LinkState::Up
        } else {
            LinkState::Down
        };
        snap.mac = match mac {
            Some(m) => Some(m.octets()),
            None => None,
        };
        snap.speed_mbps = if self.link_up { 10 } else { 0 };
        snap.full_duplex = self.link_up && self.full_duplex;
        snap.ipv4 = ipv4;
        snap.prefix_len = prefix_len;
        snap
    }
}

/// Initialization options for [`Enc28j60::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InitConfig {
    /// Station MAC address programmed into `MAADR1..=MAADR6`.
    pub mac: MacAddr,
    /// Enable full-duplex operation (`PHCON1.PDPXMD` + `MACON3.FULDPX`).
    pub full_duplex: bool,
    /// Accept multicast frames (`ERXFCON.MCEN`, needed for mDNS `224.0.0.251`).
    pub accept_multicast: bool,
}

impl InitConfig {
    /// Full-duplex 10BASE-T configuration accepting unicast, broadcast, and multicast frames.
    pub const fn new(mac: MacAddr) -> Self {
        Self {
            mac,
            full_duplex: true,
            accept_multicast: true,
        }
    }
}

/// Generic Microchip ENC28J60 10BASE-T SPI Ethernet MAC+PHY controller driver.
#[derive(Debug)]
pub struct Enc28j60<S> {
    spi: S,
    current_bank: Option<u8>,
    next_rx_ptr: u16,
    cached_mac: Option<MacAddr>,
}

impl<S> Enc28j60<S> {
    /// Creates a new ENC28J60 driver over `spi` without touching hardware yet.
    pub const fn new(spi: S) -> Self {
        Self {
            spi,
            current_bank: None,
            next_rx_ptr: RX_BUF_START,
            cached_mac: None,
        }
    }

    /// Borrows the underlying SPI device.
    pub fn spi(&self) -> &S {
        &self.spi
    }

    /// Mutably borrows the underlying SPI device.
    pub fn spi_mut(&mut self) -> &mut S {
        &mut self.spi
    }

    /// Consumes the driver and returns the underlying SPI device.
    pub fn release(self) -> S {
        self.spi
    }

    /// Pulses the active-low ENC28J60 `RESET` pin (`low 2 ms -> high 10 ms`).
    pub fn hard_reset<RST: OutputPin, D: DelayNs>(rst: &mut RST, delay: &mut D) -> Result<()> {
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_LOW_MS);
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_POST_MS);
        Ok(())
    }

    /// Async twin of [`hard_reset`](Self::hard_reset).
    #[cfg(feature = "async")]
    pub async fn hard_reset_async<RST: OutputPin, D: lemnos_hal::asynch::delay::DelayNs>(
        rst: &mut RST,
        delay: &mut D,
    ) -> Result<()> {
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_LOW_MS).await;
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_POST_MS).await;
        Ok(())
    }
}

impl<S: SpiDevice> Enc28j60<S> {
    /// Reads the 5-bit silicon revision ID from `EREVID` (`Bank 3, 0x12`).
    pub fn revision_id(&mut self) -> Result<u8> {
        self.read_reg(reg::EREVID)
    }

    /// Non-destructively verifies a non-zero, non-`0xFF` silicon revision in `EREVID`.
    ///
    /// Returns `NO_DEVICE` if the SPI bus reads `0x00` or `0xFF` (floating/absent chip).
    pub fn probe(&mut self) -> Result<u8> {
        let rev = self.revision_id()?;
        if rev == 0x00 || rev == 0xFF {
            return Err(Status::NO_DEVICE);
        }
        Ok(rev)
    }

    /// Sends the System Reset Command (`SRC = 0xFF`), waits 2 ms (Errata #2), and polls
    /// `ESTAT.CLKRDY` until the oscillator stabilizes.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        let cmd = [opcode::SRC];
        let mut ops = [Operation::Write(&cmd)];
        self.spi.transaction(&mut ops).map_err(spi_status)?;
        self.current_bank = Some(0);
        self.next_rx_ptr = RX_BUF_START;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        for _ in 0..CLKRDY_MAX_POLLS {
            if self.read_reg(reg::ESTAT)? & bits::ESTAT_CLKRDY != 0 {
                return Ok(());
            }
            delay.delay_ms(1);
        }
        Err(Status::TIMED_OUT)
    }

    /// Probes `EREVID`, soft-resets, configures the 8 KiB RX/TX ring buffers, programs MAC
    /// filters, MAC address, duplex, and enables Ethernet reception (`ECON1.RXEN`).
    pub fn init<D: DelayNs>(&mut self, config: &InitConfig, delay: &mut D) -> Result<u8> {
        let rev = self.probe()?;
        self.soft_reset(delay)?;

        // Configure 8 KiB SRAM RX ring (`0x0000..=0x19FF`) and TX buffer (`0x1A00..=0x1FFF`).
        self.next_rx_ptr = RX_BUF_START;
        self.write_reg_u16(reg::ERXSTL, reg::ERXSTH, RX_BUF_START)?;
        self.write_reg_u16(reg::ERXNDL, reg::ERXNDH, RX_BUF_END)?;
        self.write_reg_u16(reg::ERXRDPTL, reg::ERXRDPTH, RX_BUF_END)?;
        self.write_reg_u16(reg::ETXSTL, reg::ETXSTH, TX_BUF_START)?;
        self.write_reg_u16(reg::ETXNDL, reg::ETXNDH, TX_BUF_END)?;

        // Enable auto-increment on buffer pointers.
        self.bfs(reg::ECON2, bits::ECON2_AUTOINC)?;

        // RX filter: unicast + CRC check + broadcast (+ optional multicast for mDNS).
        let mut erxfcon = bits::ERXFCON_UCEN | bits::ERXFCON_CRCEN | bits::ERXFCON_BCEN;
        if config.accept_multicast {
            erxfcon |= bits::ERXFCON_MCEN;
        }
        self.write_reg(reg::ERXFCON, erxfcon)?;

        // MAC initialization (`DS39662E` §6.5).
        self.write_reg(
            reg::MACON1,
            bits::MACON1_MARXEN | bits::MACON1_RXPAUS | bits::MACON1_TXPAUS,
        )?;
        let mut macon3 = bits::MACON3_PADCFG0 | bits::MACON3_TXCRCEN | bits::MACON3_FRMLNEN;
        if config.full_duplex {
            macon3 |= bits::MACON3_FULDPX;
        }
        self.write_reg(reg::MACON3, macon3)?;
        self.write_reg(reg::MACON4, bits::MACON4_DEFER)?;
        self.write_reg_u16(reg::MAMXFLL, reg::MAMXFLH, MAX_WIRE_FRAME_LEN)?;
        self.write_reg(reg::MABBIPG, if config.full_duplex { 0x15 } else { 0x12 })?;
        self.write_reg(reg::MAIPGL, 0x12)?;
        self.write_reg(reg::MAIPGH, 0x0C)?;

        // Station MAC address.
        self.set_mac_address(config.mac)?;

        // Internal PHY duplex & half-duplex loopback disable.
        let phcon1 = if config.full_duplex {
            phy_bits::PHCON1_PDPXMD
        } else {
            0
        };
        self.write_phy(phy_reg::PHCON1, phcon1)?;
        self.write_phy(phy_reg::PHCON2, phy_bits::PHCON2_HDLDIS)?;

        // Enable packet reception.
        self.bfs(reg::ECON1, bits::ECON1_RXEN)?;
        Ok(rev)
    }

    /// Programs the 6-byte station MAC address into `MAADR1..=MAADR6`.
    pub fn set_mac_address(&mut self, mac: MacAddr) -> Result<()> {
        let b = mac.octets();
        self.write_reg(reg::MAADR1, b[0])?;
        self.write_reg(reg::MAADR2, b[1])?;
        self.write_reg(reg::MAADR3, b[2])?;
        self.write_reg(reg::MAADR4, b[3])?;
        self.write_reg(reg::MAADR5, b[4])?;
        self.write_reg(reg::MAADR6, b[5])?;
        self.cached_mac = Some(mac);
        Ok(())
    }

    /// Reads back the 6-byte station MAC address from `MAADR1..=MAADR6`.
    pub fn read_mac_address(&mut self) -> Result<MacAddr> {
        let b = [
            self.read_reg(reg::MAADR1)?,
            self.read_reg(reg::MAADR2)?,
            self.read_reg(reg::MAADR3)?,
            self.read_reg(reg::MAADR4)?,
            self.read_reg(reg::MAADR5)?,
            self.read_reg(reg::MAADR6)?,
        ];
        Ok(MacAddr::new(b))
    }

    /// Reads one 16-bit internal PHY register via MII (`MIREGADR`/`MICMD`/`MISTAT`/`MIRD`).
    pub fn read_phy(&mut self, phy_addr: u8) -> Result<u16> {
        if phy_addr > 0x1F {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::MIREGADR, phy_addr)?;
        self.write_reg(reg::MICMD, bits::MICMD_MIIRD)?;
        self.wait_mii_idle()?;
        self.write_reg(reg::MICMD, 0x00)?;
        let lo = self.read_reg(reg::MIRDL)?;
        let hi = self.read_reg(reg::MIRDH)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Writes one 16-bit internal PHY register via MII (`MIREGADR`/`MIWR`/`MISTAT`).
    pub fn write_phy(&mut self, phy_addr: u8, value: u16) -> Result<()> {
        if phy_addr > 0x1F {
            return Err(Status::INVALID_ARGUMENT);
        }
        let [lo, hi] = value.to_le_bytes();
        self.write_reg(reg::MIREGADR, phy_addr)?;
        self.write_reg(reg::MIWRL, lo)?;
        self.write_reg(reg::MIWRH, hi)?;
        self.wait_mii_idle()
    }

    /// Reads `PHSTAT1` (`0x01`) and `PHSTAT2` (`0x11`) and returns decoded link/duplex status.
    pub fn read_phy_status(&mut self) -> Result<PhyStatus> {
        let st1 = self.read_phy(phy_reg::PHSTAT1)?;
        let st2 = self.read_phy(phy_reg::PHSTAT2)?;
        Ok(PhyStatus::decode(st1, st2))
    }

    /// Polls `PHSTAT1`/`PHSTAT2` and exports a [`NetLinkSnapshot`].
    pub fn to_net_link_snapshot(
        &mut self,
        id: &'static str,
        ipv4: Option<Ipv4Addr>,
        prefix_len: u8,
    ) -> Result<NetLinkSnapshot> {
        let phy = self.read_phy_status()?;
        Ok(phy.to_snapshot(id, self.cached_mac, ipv4, prefix_len))
    }

    /// Returns the number of unprocessed RX frames queued in SRAM (`EPKTCNT`).
    pub fn pending_rx_packets(&mut self) -> Result<u8> {
        self.read_reg(reg::EPKTCNT)
    }

    /// Transmits one raw Ethernet II frame from the 8 KiB SRAM TX buffer (`0x1A00..=0x1FFF`).
    ///
    /// Returns `INVALID_ARGUMENT` if `frame` is empty or exceeds [`MAX_FRAME_LEN`] (`1514`), or
    /// `BUSY` if a previous transmission (`ECON1.TXRTS`) is still in progress.
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        if frame.is_empty() || frame.len() > MAX_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.read_reg(reg::ECON1)? & bits::ECON1_TXRTS != 0 {
            return Err(Status::BUSY);
        }
        self.write_reg_u16(reg::ETXSTL, reg::ETXSTH, TX_BUF_START)?;
        self.write_reg_u16(reg::EWRPTL, reg::EWRPTH, TX_BUF_START)?;
        // Per-packet control byte (0x00 = use MACON3 defaults) + Ethernet II frame.
        let hdr = [opcode::WBM, 0x00];
        let mut ops = [Operation::Write(&hdr), Operation::Write(frame)];
        self.spi.transaction(&mut ops).map_err(spi_status)?;
        let tx_end = TX_BUF_START + frame.len() as u16;
        self.write_reg_u16(reg::ETXNDL, reg::ETXNDH, tx_end)?;
        self.bfs(reg::ECON1, bits::ECON1_TXRTS)
    }

    /// Receives one raw Ethernet II frame from the 8 KiB SRAM RX ring buffer into `out`.
    ///
    /// Strips the trailing 4-byte Ethernet FCS when present, advances `ERXRDPT` using the
    /// ENC28J60 Errata #14 odd-pointer rule, and decrements `EPKTCNT` (`ECON2.PKTDEC`).
    /// Returns `Ok(None)` when `EPKTCNT == 0`, `Err(Status::BUFFER_TOO_SMALL)` if `out` cannot
    /// hold the frame (leaving `EPKTCNT` and `next_rx_ptr` intact), or `Err(Status::IO)` if the
    /// 6-byte hardware RX vector is corrupt.
    pub fn recv_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        if self.pending_rx_packets()? == 0 {
            return Ok(None);
        }
        self.write_reg_u16(reg::ERDPTL, reg::ERDPTH, self.next_rx_ptr)?;
        let mut hdr = [0u8; 6];
        self.read_buffer_mem(&mut hdr)?;
        let next_ptr = u16::from_le_bytes([hdr[0], hdr[1]]);
        let rx_len = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
        if next_ptr > RX_BUF_END || rx_len > MAX_WIRE_FRAME_LEN as usize {
            return Err(Status::IO);
        }
        let payload_len = rx_len.saturating_sub(4);
        if out.len() < payload_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if payload_len > 0 {
            self.read_buffer_mem(&mut out[..payload_len])?;
        }
        self.next_rx_ptr = next_ptr;
        // Errata #14: ERXRDPT must be odd (RX_BUF_END is 0x19FF, odd).
        let erxrdpt = if next_ptr == RX_BUF_START {
            RX_BUF_END
        } else {
            next_ptr - 1
        };
        self.write_reg_u16(reg::ERXRDPTL, reg::ERXRDPTH, erxrdpt)?;
        self.bfs(reg::ECON2, bits::ECON2_PKTDEC)?;
        Ok(Some(payload_len))
    }

    /// Reads one control register, automatically switching banks and discarding the leading dummy
    /// byte for MAC/MII registers.
    pub fn read_reg(&mut self, register: Reg) -> Result<u8> {
        if let Some(bank) = register.bank {
            self.select_bank(bank)?;
        }
        let cmd = [opcode::RCR | (register.addr & 0x1F)];
        if register.is_mac_mii {
            let mut rx = [0u8; 2];
            let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
            self.spi.transaction(&mut ops).map_err(spi_status)?;
            Ok(rx[1])
        } else {
            let mut rx = [0u8; 1];
            let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
            self.spi.transaction(&mut ops).map_err(spi_status)?;
            Ok(rx[0])
        }
    }

    /// Writes one control register, automatically switching banks when needed.
    pub fn write_reg(&mut self, register: Reg, value: u8) -> Result<()> {
        if let Some(bank) = register.bank {
            self.select_bank(bank)?;
        }
        let tx = [opcode::WCR | (register.addr & 0x1F), value];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn bfs(&mut self, register: Reg, mask: u8) -> Result<()> {
        if let Some(bank) = register.bank {
            self.select_bank(bank)?;
        }
        let tx = [opcode::BFS | (register.addr & 0x1F), mask];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn bfc(&mut self, register: Reg, mask: u8) -> Result<()> {
        if let Some(bank) = register.bank {
            self.select_bank(bank)?;
        }
        let tx = [opcode::BFC | (register.addr & 0x1F), mask];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn select_bank(&mut self, bank: u8) -> Result<()> {
        if self.current_bank == Some(bank) {
            return Ok(());
        }
        self.bfc(reg::ECON1, bits::ECON1_BSEL_MASK)?;
        if bank != 0 {
            self.bfs(reg::ECON1, bank & bits::ECON1_BSEL_MASK)?;
        }
        self.current_bank = Some(bank);
        Ok(())
    }

    fn write_reg_u16(&mut self, lo: Reg, hi: Reg, value: u16) -> Result<()> {
        let [b_lo, b_hi] = value.to_le_bytes();
        self.write_reg(lo, b_lo)?;
        self.write_reg(hi, b_hi)
    }

    fn read_buffer_mem(&mut self, out: &mut [u8]) -> Result<()> {
        let cmd = [opcode::RBM];
        let mut ops = [Operation::Write(&cmd), Operation::Read(out)];
        self.spi.transaction(&mut ops).map_err(spi_status)
    }

    fn wait_mii_idle(&mut self) -> Result<()> {
        for _ in 0..MII_BUSY_MAX_POLLS {
            if self.read_reg(reg::MISTAT)? & bits::MISTAT_BUSY == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }
}

#[cfg(feature = "async")]
impl<S: lemnos_hal::asynch::spi::SpiDevice> Enc28j60<S> {
    /// Async twin of [`revision_id`](Self::revision_id).
    pub async fn revision_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::EREVID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let rev = self.revision_id_async().await?;
        if rev == 0x00 || rev == 0xFF {
            return Err(Status::NO_DEVICE);
        }
        Ok(rev)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        let cmd = [opcode::SRC];
        let mut ops = [Operation::Write(&cmd)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)?;
        self.current_bank = Some(0);
        self.next_rx_ptr = RX_BUF_START;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        for _ in 0..CLKRDY_MAX_POLLS {
            if self.read_reg_async(reg::ESTAT).await? & bits::ESTAT_CLKRDY != 0 {
                return Ok(());
            }
            delay.delay_ms(1).await;
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &InitConfig,
        delay: &mut D,
    ) -> Result<u8> {
        let rev = self.probe_async().await?;
        self.soft_reset_async(delay).await?;

        self.next_rx_ptr = RX_BUF_START;
        self.write_reg_u16_async(reg::ERXSTL, reg::ERXSTH, RX_BUF_START)
            .await?;
        self.write_reg_u16_async(reg::ERXNDL, reg::ERXNDH, RX_BUF_END)
            .await?;
        self.write_reg_u16_async(reg::ERXRDPTL, reg::ERXRDPTH, RX_BUF_END)
            .await?;
        self.write_reg_u16_async(reg::ETXSTL, reg::ETXSTH, TX_BUF_START)
            .await?;
        self.write_reg_u16_async(reg::ETXNDL, reg::ETXNDH, TX_BUF_END)
            .await?;

        self.bfs_async(reg::ECON2, bits::ECON2_AUTOINC).await?;

        let mut erxfcon = bits::ERXFCON_UCEN | bits::ERXFCON_CRCEN | bits::ERXFCON_BCEN;
        if config.accept_multicast {
            erxfcon |= bits::ERXFCON_MCEN;
        }
        self.write_reg_async(reg::ERXFCON, erxfcon).await?;

        self.write_reg_async(
            reg::MACON1,
            bits::MACON1_MARXEN | bits::MACON1_RXPAUS | bits::MACON1_TXPAUS,
        )
        .await?;
        let mut macon3 = bits::MACON3_PADCFG0 | bits::MACON3_TXCRCEN | bits::MACON3_FRMLNEN;
        if config.full_duplex {
            macon3 |= bits::MACON3_FULDPX;
        }
        self.write_reg_async(reg::MACON3, macon3).await?;
        self.write_reg_async(reg::MACON4, bits::MACON4_DEFER)
            .await?;
        self.write_reg_u16_async(reg::MAMXFLL, reg::MAMXFLH, MAX_WIRE_FRAME_LEN)
            .await?;
        self.write_reg_async(reg::MABBIPG, if config.full_duplex { 0x15 } else { 0x12 })
            .await?;
        self.write_reg_async(reg::MAIPGL, 0x12).await?;
        self.write_reg_async(reg::MAIPGH, 0x0C).await?;

        self.set_mac_address_async(config.mac).await?;

        let phcon1 = if config.full_duplex {
            phy_bits::PHCON1_PDPXMD
        } else {
            0
        };
        self.write_phy_async(phy_reg::PHCON1, phcon1).await?;
        self.write_phy_async(phy_reg::PHCON2, phy_bits::PHCON2_HDLDIS)
            .await?;

        self.bfs_async(reg::ECON1, bits::ECON1_RXEN).await?;
        Ok(rev)
    }

    /// Async twin of [`set_mac_address`](Self::set_mac_address).
    pub async fn set_mac_address_async(&mut self, mac: MacAddr) -> Result<()> {
        let b = mac.octets();
        self.write_reg_async(reg::MAADR1, b[0]).await?;
        self.write_reg_async(reg::MAADR2, b[1]).await?;
        self.write_reg_async(reg::MAADR3, b[2]).await?;
        self.write_reg_async(reg::MAADR4, b[3]).await?;
        self.write_reg_async(reg::MAADR5, b[4]).await?;
        self.write_reg_async(reg::MAADR6, b[5]).await?;
        self.cached_mac = Some(mac);
        Ok(())
    }

    /// Async twin of [`read_mac_address`](Self::read_mac_address).
    pub async fn read_mac_address_async(&mut self) -> Result<MacAddr> {
        let b = [
            self.read_reg_async(reg::MAADR1).await?,
            self.read_reg_async(reg::MAADR2).await?,
            self.read_reg_async(reg::MAADR3).await?,
            self.read_reg_async(reg::MAADR4).await?,
            self.read_reg_async(reg::MAADR5).await?,
            self.read_reg_async(reg::MAADR6).await?,
        ];
        Ok(MacAddr::new(b))
    }

    /// Async twin of [`read_phy`](Self::read_phy).
    pub async fn read_phy_async(&mut self, phy_addr: u8) -> Result<u16> {
        if phy_addr > 0x1F {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::MIREGADR, phy_addr).await?;
        self.write_reg_async(reg::MICMD, bits::MICMD_MIIRD).await?;
        self.wait_mii_idle_async().await?;
        self.write_reg_async(reg::MICMD, 0x00).await?;
        let lo = self.read_reg_async(reg::MIRDL).await?;
        let hi = self.read_reg_async(reg::MIRDH).await?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Async twin of [`write_phy`](Self::write_phy).
    pub async fn write_phy_async(&mut self, phy_addr: u8, value: u16) -> Result<()> {
        if phy_addr > 0x1F {
            return Err(Status::INVALID_ARGUMENT);
        }
        let [lo, hi] = value.to_le_bytes();
        self.write_reg_async(reg::MIREGADR, phy_addr).await?;
        self.write_reg_async(reg::MIWRL, lo).await?;
        self.write_reg_async(reg::MIWRH, hi).await?;
        self.wait_mii_idle_async().await
    }

    /// Async twin of [`read_phy_status`](Self::read_phy_status).
    pub async fn read_phy_status_async(&mut self) -> Result<PhyStatus> {
        let st1 = self.read_phy_async(phy_reg::PHSTAT1).await?;
        let st2 = self.read_phy_async(phy_reg::PHSTAT2).await?;
        Ok(PhyStatus::decode(st1, st2))
    }

    /// Async twin of [`to_net_link_snapshot`](Self::to_net_link_snapshot).
    pub async fn to_net_link_snapshot_async(
        &mut self,
        id: &'static str,
        ipv4: Option<Ipv4Addr>,
        prefix_len: u8,
    ) -> Result<NetLinkSnapshot> {
        let phy = self.read_phy_status_async().await?;
        Ok(phy.to_snapshot(id, self.cached_mac, ipv4, prefix_len))
    }

    /// Async twin of [`pending_rx_packets`](Self::pending_rx_packets).
    pub async fn pending_rx_packets_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::EPKTCNT).await
    }

    /// Async twin of [`send_frame`](Self::send_frame).
    pub async fn send_frame_async(&mut self, frame: &[u8]) -> Result<()> {
        if frame.is_empty() || frame.len() > MAX_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.read_reg_async(reg::ECON1).await? & bits::ECON1_TXRTS != 0 {
            return Err(Status::BUSY);
        }
        self.write_reg_u16_async(reg::ETXSTL, reg::ETXSTH, TX_BUF_START)
            .await?;
        self.write_reg_u16_async(reg::EWRPTL, reg::EWRPTH, TX_BUF_START)
            .await?;
        let hdr = [opcode::WBM, 0x00];
        let mut ops = [Operation::Write(&hdr), Operation::Write(frame)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)?;
        let tx_end = TX_BUF_START + frame.len() as u16;
        self.write_reg_u16_async(reg::ETXNDL, reg::ETXNDH, tx_end)
            .await?;
        self.bfs_async(reg::ECON1, bits::ECON1_TXRTS).await
    }

    /// Async twin of [`recv_frame`](Self::recv_frame).
    pub async fn recv_frame_async(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        if self.pending_rx_packets_async().await? == 0 {
            return Ok(None);
        }
        self.write_reg_u16_async(reg::ERDPTL, reg::ERDPTH, self.next_rx_ptr)
            .await?;
        let mut hdr = [0u8; 6];
        self.read_buffer_mem_async(&mut hdr).await?;
        let next_ptr = u16::from_le_bytes([hdr[0], hdr[1]]);
        let rx_len = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
        if next_ptr > RX_BUF_END || rx_len > MAX_WIRE_FRAME_LEN as usize {
            return Err(Status::IO);
        }
        let payload_len = rx_len.saturating_sub(4);
        if out.len() < payload_len {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if payload_len > 0 {
            self.read_buffer_mem_async(&mut out[..payload_len]).await?;
        }
        self.next_rx_ptr = next_ptr;
        let erxrdpt = if next_ptr == RX_BUF_START {
            RX_BUF_END
        } else {
            next_ptr - 1
        };
        self.write_reg_u16_async(reg::ERXRDPTL, reg::ERXRDPTH, erxrdpt)
            .await?;
        self.bfs_async(reg::ECON2, bits::ECON2_PKTDEC).await?;
        Ok(Some(payload_len))
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: Reg) -> Result<u8> {
        if let Some(bank) = register.bank {
            self.select_bank_async(bank).await?;
        }
        let cmd = [opcode::RCR | (register.addr & 0x1F)];
        if register.is_mac_mii {
            let mut rx = [0u8; 2];
            let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
            self.spi.transaction(&mut ops).await.map_err(spi_status)?;
            Ok(rx[1])
        } else {
            let mut rx = [0u8; 1];
            let mut ops = [Operation::Write(&cmd), Operation::Read(&mut rx)];
            self.spi.transaction(&mut ops).await.map_err(spi_status)?;
            Ok(rx[0])
        }
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: Reg, value: u8) -> Result<()> {
        if let Some(bank) = register.bank {
            self.select_bank_async(bank).await?;
        }
        let tx = [opcode::WCR | (register.addr & 0x1F), value];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn bfs_async(&mut self, register: Reg, mask: u8) -> Result<()> {
        if let Some(bank) = register.bank {
            self.select_bank_async(bank).await?;
        }
        let tx = [opcode::BFS | (register.addr & 0x1F), mask];
        let mut ops = [Operation::Write(&tx)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn select_bank_async(&mut self, bank: u8) -> Result<()> {
        if self.current_bank == Some(bank) {
            return Ok(());
        }
        let clr = [
            opcode::BFC | (reg::ECON1.addr & 0x1F),
            bits::ECON1_BSEL_MASK,
        ];
        let mut clr_ops = [Operation::Write(&clr)];
        self.spi
            .transaction(&mut clr_ops)
            .await
            .map_err(spi_status)?;
        if bank != 0 {
            let set = [
                opcode::BFS | (reg::ECON1.addr & 0x1F),
                bank & bits::ECON1_BSEL_MASK,
            ];
            let mut set_ops = [Operation::Write(&set)];
            self.spi
                .transaction(&mut set_ops)
                .await
                .map_err(spi_status)?;
        }
        self.current_bank = Some(bank);
        Ok(())
    }

    async fn write_reg_u16_async(&mut self, lo: Reg, hi: Reg, value: u16) -> Result<()> {
        let [b_lo, b_hi] = value.to_le_bytes();
        self.write_reg_async(lo, b_lo).await?;
        self.write_reg_async(hi, b_hi).await
    }

    async fn read_buffer_mem_async(&mut self, out: &mut [u8]) -> Result<()> {
        let cmd = [opcode::RBM];
        let mut ops = [Operation::Write(&cmd), Operation::Read(out)];
        self.spi.transaction(&mut ops).await.map_err(spi_status)
    }

    async fn wait_mii_idle_async(&mut self) -> Result<()> {
        for _ in 0..MII_BUSY_MAX_POLLS {
            if self.read_reg_async(reg::MISTAT).await? & bits::MISTAT_BUSY == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }
}

fn spi_status<E: SpiError>(err: E) -> Status {
    status_of(ErrorKind::from_spi(err.kind()))
}

fn pin_status<E: DigitalError>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
