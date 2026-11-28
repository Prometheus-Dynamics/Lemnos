//! Generic, board-agnostic Realtek RTL8201F / RTL8201FL / RTL8201FN 10/100 Mbps RMII Ethernet
//! PHY driver over an IEEE 802.3 Clause 22 [`lemnos_hal::MdioBus`].
//!
//! Status: `untested on board`.
//!
//! The driver speaks only Clause 22 MDIO management registers (`0..=31`) across Page 0 (standard
//! IEEE 802.3 registers) and Page 7 (`RMSR` RMII Mode Setting Register `0x10`). Every Page 7
//! transaction restores Page 0 (`PSR` `0x1F` = `0`) before returning so standard Clause 22
//! polling remains coherent. EMAC DMA descriptors, RMII pin routing, reset GPIO ownership, and
//! IP networking belong to the board or stack crate.
//!
//! Clause 22 register definitions (`BMCR`, `BMSR`, `PHYSID1/2`, `ADVERTISE`, `LPA`, IEEE 802.3
//! Table 28B-3 auto-negotiation priority resolution, and latched-low `BMSR.LSTATUS` double-read),
//! Realtek OUI/model identifiers (`0x001C` / `0xC816`, mask `0xFFF0`), Page Select Register
//! (`PSR`, `0x1F`), and Page 7 RMII Mode Setting Register (`RMSR`, `0x10`, `RG_RMII_CLKDIR` bit
//! 12, TX/RX timing offsets `[11:8]`/`[7:4]`, `RMII_MODE` bit 3) follow IEEE 802.3 Clause 22 and
//! the Realtek RTL8201F/FL/FN datasheet (Table 26).

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::mdio::{MAX_PHY_ADDR, MAX_REG_ADDR};
use lemnos_hal::{ErrorKind, HalError, MdioBus};

pub use lemnos_contract_net_link::{LinkState, LinkTransport, NetLinkSnapshot};
pub use lemnos_core::{Result, Status};

/// Common default 5-bit MDIO PHY address (`0` when strap is low; `1` when pulled high).
pub const DEFAULT_ADDRESS: u8 = 0;

/// Expected `PHYSID1` (`0x02`) for Realtek Ethernet PHYs (`0x001C`).
pub const PHY_ID1: u16 = 0x001C;

/// Expected `PHYSID2` (`0x03`) for Realtek RTL8201F / RTL8201FL (`0xC816`: model `0x01`, rev `6`).
pub const PHY_ID2_RTL8201F: u16 = 0xC816;

/// Mask applied to `PHYSID2` to match all silicon revisions of the RTL8201F family.
pub const PHY_ID2_MASK: u16 = 0xFFF0;

/// Combined 32-bit PHY identifier for RTL8201F (`0x001C_C816`).
pub const PHY_ID_RTL8201F: u32 = ((PHY_ID1 as u32) << 16) | (PHY_ID2_RTL8201F as u32);

/// Default Clause 22 register page (`0`).
pub const PAGE_DEFAULT: u16 = 0;

/// Realtek RTL8201F RMII / LED / Interrupt extended register page (`7`).
pub const PAGE_RMII: u16 = 7;

/// Hardware reset pulse and post-reset settle times (milliseconds, RTL8201F datasheet).
const HARD_RESET_LOW_MS: u32 = 10;
const HARD_RESET_POST_MS: u32 = 50;

/// Software reset poll step and maximum wait (500 ms max per IEEE 802.3 Clause 22.2.4.1.1).
const SOFT_RESET_POLL_MS: u32 = 5;
const SOFT_RESET_MAX_POLLS: u32 = 100;

/// IEEE 802.3 Clause 22 (Page 0) and Realtek RTL8201F extended (Page 7) register addresses.
pub mod reg {
    /// Basic Mode Control Register (`0x00`, Page 0).
    pub const BMCR: u8 = 0x00;
    /// Basic Mode Status Register (`0x01`, Page 0).
    pub const BMSR: u8 = 0x01;
    /// PHY Identifier 1 (`0x02`, Page 0; `0x001C` for Realtek).
    pub const PHYSID1: u8 = 0x02;
    /// PHY Identifier 2 (`0x03`, Page 0; `0xC816` for RTL8201F).
    pub const PHYSID2: u8 = 0x03;
    /// Auto-Negotiation Advertisement Register (`0x04`, Page 0).
    pub const ADVERTISE: u8 = 0x04;
    /// Auto-Negotiation Link Partner Ability Register (`0x05`, Page 0).
    pub const LPA: u8 = 0x05;
    /// Auto-Negotiation Expansion Register (`0x06`, Page 0).
    pub const EXPANSION: u8 = 0x06;
    /// RMII Mode Setting Register (`0x10`, Page 7).
    pub const RMSR: u8 = 0x10;
    /// Power Saving Mode Register (`0x18`, Page 0).
    pub const PSCR: u8 = 0x18;
    /// Page Select Register (`0x1F`, accessible from every page).
    pub const PSR: u8 = 0x1F;
}

/// Bit definitions for `BMCR` (`0x00`).
pub mod bmcr {
    /// Bit 15: software reset (self-clearing).
    pub const RESET: u16 = 1 << 15;
    /// Bit 14: MII/RMII loopback enable.
    pub const LOOPBACK: u16 = 1 << 14;
    /// Bit 13: speed select (`1` = 100 Mbps, `0` = 10 Mbps when auto-neg is disabled).
    pub const SPEED100: u16 = 1 << 13;
    /// Bit 12: auto-negotiation enable.
    pub const ANENABLE: u16 = 1 << 12;
    /// Bit 11: power down.
    pub const PDOWN: u16 = 1 << 11;
    /// Bit 10: electrically isolate PHY from RMII.
    pub const ISOLATE: u16 = 1 << 10;
    /// Bit 9: restart auto-negotiation (self-clearing).
    pub const ANRESTART: u16 = 1 << 9;
    /// Bit 8: duplex mode (`1` = full duplex, `0` = half duplex when auto-neg is disabled).
    pub const FULLDPLX: u16 = 1 << 8;
}

/// Bit definitions for `BMSR` (`0x01`).
pub mod bmsr {
    /// Bit 5: auto-negotiation process complete.
    pub const ANEGCOMPLETE: u16 = 1 << 5;
    /// Bit 3: PHY is able to perform auto-negotiation.
    pub const ANEGCAPABLE: u16 = 1 << 3;
    /// Bit 2: link status (`1` = up; latched low, read twice for live state).
    pub const LSTATUS: u16 = 1 << 2;
    /// Bit 1: jabber condition detected.
    pub const JCD: u16 = 1 << 1;
    /// Bit 0: extended register capabilities.
    pub const ERCAP: u16 = 1 << 0;
}

/// Bit definitions for `ADVERTISE` (`0x04`) and `LPA` (`0x05`).
pub mod advertise {
    /// Bits `[4:0]`: IEEE 802.3 CSMA/CD selector (`0x0001`).
    pub const CSMA: u16 = 0x0001;
    /// Bit 5: 10BASE-T half duplex.
    pub const HALF_10: u16 = 1 << 5;
    /// Bit 6: 10BASE-T full duplex.
    pub const FULL_10: u16 = 1 << 6;
    /// Bit 7: 100BASE-TX half duplex.
    pub const HALF_100: u16 = 1 << 7;
    /// Bit 8: 100BASE-TX full duplex.
    pub const FULL_100: u16 = 1 << 8;
    /// Bit 10: symmetric pause capability.
    pub const PAUSE_CAP: u16 = 1 << 10;
    /// Bit 11: asymmetric pause capability.
    pub const PAUSE_ASYM: u16 = 1 << 11;
    /// All standard 10/100 Mbps half/full duplex capabilities.
    pub const ALL_10_100: u16 = HALF_10 | FULL_10 | HALF_100 | FULL_100;
}

/// Bit definitions for Page 7 `RMSR` (`0x10`, RTL8201F datasheet Table 26).
pub mod rmsr {
    /// Bit 12 (`RG_RMII_CLKDIR`): `0` = PHY outputs 50 MHz REF_CLK, `1` = external 50 MHz input.
    pub const CLKDIR_INPUT: u16 = 1 << 12;
    /// Bits `[11:8]` (`RG_RMII_TX_OFFSET`): 4-bit RMII TX timing offset (~2 ns/step).
    pub const TX_OFFSET_MASK: u16 = 0x0F00;
    /// Shift for `RG_RMII_TX_OFFSET`.
    pub const TX_OFFSET_SHIFT: u8 = 8;
    /// Bits `[7:4]` (`RG_RMII_RX_OFFSET`): 4-bit RMII RX timing offset (~2 ns/step).
    pub const RX_OFFSET_MASK: u16 = 0x00F0;
    /// Shift for `RG_RMII_RX_OFFSET`.
    pub const RX_OFFSET_SHIFT: u8 = 4;
    /// Bit 3 (`RMII_MODE`): `1` = RMII mode, `0` = MII mode.
    pub const RMII_MODE: u16 = 1 << 3;
    /// Bit 2 (`RG_RMII_RXDV_SEL`): `0` = CRS_DV, `1` = RXDV.
    pub const RXDV_SEL: u16 = 1 << 2;
    /// Bit 1 (`RG_RMII_RXDSEL`): `0` = RMII data only, `1` = RMII data with SSD error.
    pub const RXDSEL_SSD: u16 = 1 << 1;
}

/// Direction of the 50 MHz RMII reference clock pin (`TXC / REF_CLK`) on RTL8201F.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RmiiClockDirection {
    /// PHY drives the 50 MHz reference clock out to the MAC (`RMSR` bit 12 = `0`).
    #[default]
    PhyOutput,
    /// External oscillator or MAC drives the 50 MHz reference clock into the PHY (`RMSR` bit 12 = `1`).
    ExternalInput,
}

/// Configuration for RTL8201F Page 7 `RMSR` (`0x10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RmiiConfig {
    /// Enable RMII interface mode (`RMSR` bit 3 = `1`; `false` selects MII).
    pub rmii_mode: bool,
    /// 50 MHz `TXC / REF_CLK` pin direction (`RMSR` bit 12).
    pub clock_dir: RmiiClockDirection,
    /// 4-bit RMII TX timing offset (`0..=15`, ~2 ns/step, datasheet default `15`).
    pub tx_offset: u8,
    /// 4-bit RMII RX timing offset (`0..=15`, ~2 ns/step, datasheet default `15`).
    pub rx_offset: u8,
    /// Select `RXDV` instead of `CRS_DV` on the CRS_DV pin (`RMSR` bit 2).
    pub rxdv_sel: bool,
    /// Include SSD error in RMII receive data (`RMSR` bit 1, datasheet default `true`).
    pub rxd_ssd: bool,
}

impl Default for RmiiConfig {
    fn default() -> Self {
        Self::rmii(RmiiClockDirection::PhyOutput)
    }
}

impl RmiiConfig {
    /// Standard RMII configuration with datasheet default TX/RX timing offsets (`15`).
    pub const fn rmii(clock_dir: RmiiClockDirection) -> Self {
        Self {
            rmii_mode: true,
            clock_dir,
            tx_offset: 0x0F,
            rx_offset: 0x0F,
            rxdv_sel: false,
            rxd_ssd: true,
        }
    }

    /// Sets the 4-bit RMII TX and RX timing offsets (`0..=15`).
    pub const fn with_offsets(mut self, tx_offset: u8, rx_offset: u8) -> Self {
        self.tx_offset = tx_offset;
        self.rx_offset = rx_offset;
        self
    }

    /// Validates that `tx_offset` and `rx_offset` fit in 4 bits (`0..=15`).
    pub const fn validate(self) -> Result<Self> {
        if self.tx_offset > 0x0F || self.rx_offset > 0x0F {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(self)
    }

    /// Encodes this configuration into a Page 7 `RMSR` (`0x10`) register word, preserving
    /// reserved bits from `current`.
    pub const fn encode_with(self, current: u16) -> Result<u16> {
        if self.tx_offset > 0x0F || self.rx_offset > 0x0F {
            return Err(Status::INVALID_ARGUMENT);
        }
        let managed = rmsr::CLKDIR_INPUT
            | rmsr::TX_OFFSET_MASK
            | rmsr::RX_OFFSET_MASK
            | rmsr::RMII_MODE
            | rmsr::RXDV_SEL
            | rmsr::RXDSEL_SSD;
        let mut val = current & !managed;
        if matches!(self.clock_dir, RmiiClockDirection::ExternalInput) {
            val |= rmsr::CLKDIR_INPUT;
        }
        val |= ((self.tx_offset as u16) & 0x0F) << rmsr::TX_OFFSET_SHIFT;
        val |= ((self.rx_offset as u16) & 0x0F) << rmsr::RX_OFFSET_SHIFT;
        if self.rmii_mode {
            val |= rmsr::RMII_MODE;
        }
        if self.rxdv_sel {
            val |= rmsr::RXDV_SEL;
        }
        if self.rxd_ssd {
            val |= rmsr::RXDSEL_SSD;
        }
        Ok(val)
    }

    /// Decodes a Page 7 `RMSR` (`0x10`) register word.
    pub const fn decode(raw: u16) -> Self {
        Self {
            rmii_mode: (raw & rmsr::RMII_MODE) != 0,
            clock_dir: if (raw & rmsr::CLKDIR_INPUT) != 0 {
                RmiiClockDirection::ExternalInput
            } else {
                RmiiClockDirection::PhyOutput
            },
            tx_offset: ((raw & rmsr::TX_OFFSET_MASK) >> rmsr::TX_OFFSET_SHIFT) as u8,
            rx_offset: ((raw & rmsr::RX_OFFSET_MASK) >> rmsr::RX_OFFSET_SHIFT) as u8,
            rxdv_sel: (raw & rmsr::RXDV_SEL) != 0,
            rxd_ssd: (raw & rmsr::RXDSEL_SSD) != 0,
        }
    }
}

/// Decoded IEEE 802.3 `PHYSID1` (`0x02`) and `PHYSID2` (`0x03`) pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhyId {
    /// `PHYSID1` (`0x02`).
    pub id1: u16,
    /// `PHYSID2` (`0x03`).
    pub id2: u16,
}

impl PhyId {
    /// Combined 32-bit identifier (`(id1 << 16) | id2`).
    pub const fn raw(self) -> u32 {
        ((self.id1 as u32) << 16) | (self.id2 as u32)
    }

    /// 22-bit IEEE OUI decoded from `PHYSID1` and `PHYSID2[15:10]` (`0x000732` for Realtek).
    pub const fn oui(self) -> u32 {
        ((self.id1 as u32) << 6) | ((self.id2 as u32) >> 10)
    }

    /// 6-bit manufacturer model number (`PHYSID2[9:4]`; `0x01` for RTL8201F).
    pub const fn model(self) -> u8 {
        ((self.id2 >> 4) & 0x3F) as u8
    }

    /// 4-bit silicon revision number (`PHYSID2[3:0]`; `0x06` for RTL8201F/FL).
    pub const fn revision(self) -> u8 {
        (self.id2 & 0x0F) as u8
    }

    /// Returns `true` if this identifier matches a Realtek RTL8201F / RTL8201FL / RTL8201FN PHY.
    pub const fn is_rtl8201f(self) -> bool {
        self.id1 == PHY_ID1 && (self.id2 & PHY_ID2_MASK) == (PHY_ID2_RTL8201F & PHY_ID2_MASK)
    }
}

/// Ethernet link speed supported by RTL8201F.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkSpeed {
    /// 10BASE-T (10 Mbps).
    Mbps10,
    /// 100BASE-TX (100 Mbps).
    Mbps100,
}

impl LinkSpeed {
    /// Link rate in megabits per second (`10` or `100`).
    pub const fn mbps(self) -> u16 {
        match self {
            Self::Mbps10 => 10,
            Self::Mbps100 => 100,
        }
    }
}

/// Ethernet duplex mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Duplex {
    /// Half-duplex.
    Half,
    /// Full-duplex.
    Full,
}

impl Duplex {
    /// Returns `true` for [`Duplex::Full`].
    pub const fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// Active resolved Ethernet speed and duplex pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkMode {
    /// Negotiated or forced speed.
    pub speed: LinkSpeed,
    /// Negotiated or forced duplex.
    pub duplex: Duplex,
}

/// Snapshot of Ethernet PHY link and auto-negotiation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkStatus {
    /// `true` when the live `BMSR.LSTATUS` bit is high.
    pub up: bool,
    /// `true` when `BMSR.ANEGCOMPLETE` is set.
    pub autoneg_complete: bool,
    /// Resolved speed and duplex when `up` is `true` and resolution succeeded.
    pub mode: Option<LinkMode>,
}

/// Converts a [`LinkStatus`] into a board-agnostic [`NetLinkSnapshot`] for
/// [`LinkTransport::EthernetRmii`].
pub const fn link_status_to_snapshot(
    id: &'static str,
    status: LinkStatus,
    mac: Option<[u8; 6]>,
) -> NetLinkSnapshot {
    let mut snap = NetLinkSnapshot::new(id, LinkTransport::EthernetRmii);
    snap.mac = mac;
    if status.up {
        match status.mode {
            Some(mode) => {
                snap.state = LinkState::Up;
                snap.speed_mbps = mode.speed.mbps();
                snap.full_duplex = mode.duplex.is_full();
            }
            None => {
                snap.state = if status.autoneg_complete {
                    LinkState::Up
                } else {
                    LinkState::Negotiating
                };
            }
        }
    } else {
        snap.state = LinkState::Down;
    }
    snap
}

/// Generic Realtek RTL8201F / RTL8201FL / RTL8201FN RMII Ethernet PHY driver over any [`MdioBus`].
#[derive(Debug)]
pub struct Rtl8201<B> {
    bus: B,
    address: u8,
}

impl<B> Rtl8201<B> {
    /// Creates a new driver targeting Clause 22 PHY `address` (`0..=31`). Does not touch MDIO yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address > 31`.
    pub fn new(bus: B, address: u8) -> Result<Self> {
        if address > MAX_PHY_ADDR {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self { bus, address })
    }

    /// Configured 5-bit MDIO PHY address (`0..=31`).
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Borrows the underlying MDIO bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// Mutably borrows the underlying MDIO bus.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying MDIO bus.
    pub fn release(self) -> B {
        self.bus
    }

    /// Pulses the active-low PHY reset pin (`low 10 ms -> high 50 ms`).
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

impl<B: MdioBus> Rtl8201<B> {
    /// Scans Clause 22 MDIO addresses `0..=31` and returns the first station matching the
    /// Realtek RTL8201F OUI/model (`0x001C` / `0xC81x`). Returns `NO_DEVICE` if none found.
    pub fn scan(mut bus: B) -> Result<Self> {
        for address in 0..=MAX_PHY_ADDR {
            let mut candidate = Self { bus, address };
            if let Ok(id) = candidate.read_id()
                && id.is_rtl8201f()
            {
                return Ok(candidate);
            }
            bus = candidate.bus;
        }
        Err(Status::NO_DEVICE)
    }

    /// Selects register `page` via `PSR` (`0x1F`).
    pub fn select_page(&mut self, page: u16) -> Result<()> {
        self.write_reg(reg::PSR, page)
    }

    /// Reads `PHYSID1` (`0x02`) and `PHYSID2` (`0x03`).
    pub fn read_id(&mut self) -> Result<PhyId> {
        let id1 = self.read_reg(reg::PHYSID1)?;
        let id2 = self.read_reg(reg::PHYSID2)?;
        Ok(PhyId { id1, id2 })
    }

    /// Non-destructively verifies that the PHY reports a Realtek RTL8201F identifier (`0x001C` /
    /// `0xC81x`). Returns `NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<PhyId> {
        let id = self.read_id()?;
        if !id.is_rtl8201f() {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Triggers a Clause 22 software reset (`BMCR.RESET`) and polls until the self-clearing bit
    /// drops (up to 500 ms). Returns `TIMED_OUT` if `BMCR.RESET` remains set.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::BMCR, bmcr::RESET)?;
        for _ in 0..SOFT_RESET_MAX_POLLS {
            delay.delay_ms(SOFT_RESET_POLL_MS);
            if self.read_reg(reg::BMCR)? & bmcr::RESET == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    /// Configures Page 7 `RMSR` (`0x10`) for RMII mode, reference clock direction, and TX/RX
    /// timing offsets, always restoring Page 0 (`PSR = 0`) before returning.
    pub fn configure_rmii(&mut self, config: RmiiConfig) -> Result<()> {
        config.validate()?;
        self.select_page(PAGE_RMII)?;
        let result = (|| {
            let cur = self.read_reg(reg::RMSR)?;
            let next = config.encode_with(cur)?;
            self.write_reg(reg::RMSR, next)
        })();
        let restore = self.select_page(PAGE_DEFAULT);
        result?;
        restore
    }

    /// Reads and decodes Page 7 `RMSR` (`0x10`), always restoring Page 0 (`PSR = 0`) before
    /// returning.
    pub fn read_rmii_config(&mut self) -> Result<RmiiConfig> {
        self.select_page(PAGE_RMII)?;
        let read = self.read_reg(reg::RMSR);
        let restore = self.select_page(PAGE_DEFAULT);
        let raw = read?;
        restore?;
        Ok(RmiiConfig::decode(raw))
    }

    /// Probes the PHY, runs [`soft_reset`](Self::soft_reset), applies `rmii` configuration via
    /// Page 7 `RMSR` (restoring Page 0), and starts 10/100 Mbps auto-negotiation.
    ///
    /// Returns `NO_DEVICE` without writing any register if `probe()` fails, or `INVALID_ARGUMENT`
    /// if `rmii` offsets are out of range (`> 15`).
    pub fn init_rmii<D: DelayNs>(&mut self, rmii: RmiiConfig, delay: &mut D) -> Result<PhyId> {
        rmii.validate()?;
        let id = self.probe()?;
        self.soft_reset(delay)?;
        self.configure_rmii(rmii)?;
        self.start_autoneg()?;
        Ok(id)
    }

    /// Convenience initializer using [`RmiiConfig::default`] (RMII enabled, PHY 50 MHz clock out).
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<PhyId> {
        self.init_rmii(RmiiConfig::default(), delay)
    }

    /// Advertises all 10/100 Mbps half/full duplex modes (`0x01E1`) and enables + restarts
    /// auto-negotiation in `BMCR`.
    pub fn start_autoneg(&mut self) -> Result<()> {
        self.write_reg(reg::ADVERTISE, advertise::CSMA | advertise::ALL_10_100)?;
        let cur = self.read_reg(reg::BMCR)?;
        let next = (cur & !(bmcr::PDOWN | bmcr::ISOLATE | bmcr::LOOPBACK))
            | bmcr::ANENABLE
            | bmcr::ANRESTART;
        self.write_reg(reg::BMCR, next)
    }

    /// Disables auto-negotiation and forces fixed `speed` and `duplex` in `BMCR`.
    pub fn force_mode(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        let cur = self.read_reg(reg::BMCR)?;
        let mut next = cur
            & !(bmcr::ANENABLE
                | bmcr::ANRESTART
                | bmcr::SPEED100
                | bmcr::FULLDPLX
                | bmcr::PDOWN
                | bmcr::ISOLATE);
        if speed == LinkSpeed::Mbps100 {
            next |= bmcr::SPEED100;
        }
        if duplex == Duplex::Full {
            next |= bmcr::FULLDPLX;
        }
        self.write_reg(reg::BMCR, next)
    }

    /// Enters or exits PHY power-down mode (`BMCR.PDOWN`).
    pub fn set_power_down(&mut self, down: bool) -> Result<()> {
        let cur = self.read_reg(reg::BMCR)?;
        let next = if down {
            cur | bmcr::PDOWN
        } else {
            cur & !bmcr::PDOWN
        };
        self.write_reg(reg::BMCR, next)
    }

    /// Enables or disables RMII loopback mode (`BMCR.LOOPBACK`).
    pub fn set_loopback(&mut self, enable: bool) -> Result<()> {
        let cur = self.read_reg(reg::BMCR)?;
        let next = if enable {
            cur | bmcr::LOOPBACK
        } else {
            cur & !bmcr::LOOPBACK
        };
        self.write_reg(reg::BMCR, next)
    }

    /// Reads the live carrier link-up bit (`BMSR.LSTATUS`) with the IEEE 802.3 double-read.
    pub fn is_link_up(&mut self) -> Result<bool> {
        let _latched = self.read_reg(reg::BMSR)?;
        let bmsr = self.read_reg(reg::BMSR)?;
        Ok((bmsr & bmsr::LSTATUS) != 0)
    }

    /// Reads live link status, auto-negotiation completion, and resolved speed/duplex.
    ///
    /// Performs two consecutive reads of `BMSR` (`0x01`) per IEEE 802.3 so a previously
    /// latched-low `LSTATUS` bit does not mask a recovered link.
    pub fn link_status(&mut self) -> Result<LinkStatus> {
        let _latched = self.read_reg(reg::BMSR)?;
        let bmsr = self.read_reg(reg::BMSR)?;
        let up = (bmsr & bmsr::LSTATUS) != 0;
        let autoneg_complete = (bmsr & bmsr::ANEGCOMPLETE) != 0;

        if !up {
            return Ok(LinkStatus {
                up: false,
                autoneg_complete,
                mode: None,
            });
        }

        let bmcr = self.read_reg(reg::BMCR)?;
        let mode = if bmcr & bmcr::ANENABLE != 0 {
            if autoneg_complete {
                let adv = self.read_reg(reg::ADVERTISE)?;
                let lpa = self.read_reg(reg::LPA)?;
                resolve_autoneg(adv & lpa)
            } else {
                None
            }
        } else {
            Some(LinkMode {
                speed: if bmcr & bmcr::SPEED100 != 0 {
                    LinkSpeed::Mbps100
                } else {
                    LinkSpeed::Mbps10
                },
                duplex: if bmcr & bmcr::FULLDPLX != 0 {
                    Duplex::Full
                } else {
                    Duplex::Half
                },
            })
        };

        Ok(LinkStatus {
            up: true,
            autoneg_complete,
            mode,
        })
    }

    /// Polls [`link_status`](Self::link_status) and exports a [`NetLinkSnapshot`] for
    /// [`LinkTransport::EthernetRmii`].
    pub fn to_net_link_snapshot(
        &mut self,
        id: &'static str,
        mac: Option<[u8; 6]>,
    ) -> Result<NetLinkSnapshot> {
        let status = self.link_status()?;
        Ok(link_status_to_snapshot(id, status, mac))
    }

    /// Reads one 16-bit Clause 22 register (`0..=31`).
    pub fn read_reg(&mut self, register: u8) -> Result<u16> {
        if register > MAX_REG_ADDR {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.bus.read(self.address, register).map_err(mdio_status)
    }

    /// Writes one 16-bit Clause 22 register (`0..=31`).
    pub fn write_reg(&mut self, register: u8, value: u16) -> Result<()> {
        if register > MAX_REG_ADDR {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.bus
            .write(self.address, register, value)
            .map_err(mdio_status)
    }
}

impl<B: MdioBus> lemnos_contract_net_phy::EthernetPhy for Rtl8201<B> {
    fn read_id(&mut self) -> Result<lemnos_contract_net_phy::PhyId> {
        Rtl8201::read_id(self).map(to_contract_phy_id)
    }

    fn link_status(&mut self) -> Result<lemnos_contract_net_phy::LinkStatus> {
        Rtl8201::link_status(self).map(to_contract_link_status)
    }

    fn start_autoneg(&mut self) -> Result<()> {
        Rtl8201::start_autoneg(self)
    }

    fn force_mode(
        &mut self,
        speed: lemnos_contract_net_phy::LinkSpeed,
        duplex: lemnos_contract_net_phy::Duplex,
    ) -> Result<()> {
        let Some(speed) = from_contract_link_speed(speed) else {
            return Err(Status::NOT_SUPPORTED);
        };
        Rtl8201::force_mode(self, speed, from_contract_duplex(duplex))
    }

    fn set_power_down(&mut self, down: bool) -> Result<()> {
        Rtl8201::set_power_down(self, down)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::AsyncMdioBus> Rtl8201<B> {
    /// Async twin of [`scan`](Self::scan).
    pub async fn scan_async(mut bus: B) -> Result<Self> {
        for address in 0..=MAX_PHY_ADDR {
            let mut candidate = Self { bus, address };
            if let Ok(id) = candidate.read_id_async().await
                && id.is_rtl8201f()
            {
                return Ok(candidate);
            }
            bus = candidate.bus;
        }
        Err(Status::NO_DEVICE)
    }

    /// Async twin of [`select_page`](Self::select_page).
    pub async fn select_page_async(&mut self, page: u16) -> Result<()> {
        self.write_reg_async(reg::PSR, page).await
    }

    /// Async twin of [`read_id`](Self::read_id).
    pub async fn read_id_async(&mut self) -> Result<PhyId> {
        let id1 = self.read_reg_async(reg::PHYSID1).await?;
        let id2 = self.read_reg_async(reg::PHYSID2).await?;
        Ok(PhyId { id1, id2 })
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<PhyId> {
        let id = self.read_id_async().await?;
        if !id.is_rtl8201f() {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::BMCR, bmcr::RESET).await?;
        for _ in 0..SOFT_RESET_MAX_POLLS {
            delay.delay_ms(SOFT_RESET_POLL_MS).await;
            if self.read_reg_async(reg::BMCR).await? & bmcr::RESET == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`configure_rmii`](Self::configure_rmii).
    pub async fn configure_rmii_async(&mut self, config: RmiiConfig) -> Result<()> {
        config.validate()?;
        self.select_page_async(PAGE_RMII).await?;
        let result = async {
            let cur = self.read_reg_async(reg::RMSR).await?;
            let next = config.encode_with(cur)?;
            self.write_reg_async(reg::RMSR, next).await
        }
        .await;
        let restore = self.select_page_async(PAGE_DEFAULT).await;
        result?;
        restore
    }

    /// Async twin of [`read_rmii_config`](Self::read_rmii_config).
    pub async fn read_rmii_config_async(&mut self) -> Result<RmiiConfig> {
        self.select_page_async(PAGE_RMII).await?;
        let read = self.read_reg_async(reg::RMSR).await;
        let restore = self.select_page_async(PAGE_DEFAULT).await;
        let raw = read?;
        restore?;
        Ok(RmiiConfig::decode(raw))
    }

    /// Async twin of [`init_rmii`](Self::init_rmii).
    pub async fn init_rmii_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        rmii: RmiiConfig,
        delay: &mut D,
    ) -> Result<PhyId> {
        rmii.validate()?;
        let id = self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.configure_rmii_async(rmii).await?;
        self.start_autoneg_async().await?;
        Ok(id)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<PhyId> {
        self.init_rmii_async(RmiiConfig::default(), delay).await
    }

    /// Async twin of [`start_autoneg`](Self::start_autoneg).
    pub async fn start_autoneg_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::ADVERTISE, advertise::CSMA | advertise::ALL_10_100)
            .await?;
        let cur = self.read_reg_async(reg::BMCR).await?;
        let next = (cur & !(bmcr::PDOWN | bmcr::ISOLATE | bmcr::LOOPBACK))
            | bmcr::ANENABLE
            | bmcr::ANRESTART;
        self.write_reg_async(reg::BMCR, next).await
    }

    /// Async twin of [`force_mode`](Self::force_mode).
    pub async fn force_mode_async(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        let cur = self.read_reg_async(reg::BMCR).await?;
        let mut next = cur
            & !(bmcr::ANENABLE
                | bmcr::ANRESTART
                | bmcr::SPEED100
                | bmcr::FULLDPLX
                | bmcr::PDOWN
                | bmcr::ISOLATE);
        if speed == LinkSpeed::Mbps100 {
            next |= bmcr::SPEED100;
        }
        if duplex == Duplex::Full {
            next |= bmcr::FULLDPLX;
        }
        self.write_reg_async(reg::BMCR, next).await
    }

    /// Async twin of [`set_power_down`](Self::set_power_down).
    pub async fn set_power_down_async(&mut self, down: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::BMCR).await?;
        let next = if down {
            cur | bmcr::PDOWN
        } else {
            cur & !bmcr::PDOWN
        };
        self.write_reg_async(reg::BMCR, next).await
    }

    /// Async twin of [`set_loopback`](Self::set_loopback).
    pub async fn set_loopback_async(&mut self, enable: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::BMCR).await?;
        let next = if enable {
            cur | bmcr::LOOPBACK
        } else {
            cur & !bmcr::LOOPBACK
        };
        self.write_reg_async(reg::BMCR, next).await
    }

    /// Async twin of [`is_link_up`](Self::is_link_up).
    pub async fn is_link_up_async(&mut self) -> Result<bool> {
        let _latched = self.read_reg_async(reg::BMSR).await?;
        let bmsr = self.read_reg_async(reg::BMSR).await?;
        Ok((bmsr & bmsr::LSTATUS) != 0)
    }

    /// Async twin of [`link_status`](Self::link_status).
    pub async fn link_status_async(&mut self) -> Result<LinkStatus> {
        let _latched = self.read_reg_async(reg::BMSR).await?;
        let bmsr = self.read_reg_async(reg::BMSR).await?;
        let up = (bmsr & bmsr::LSTATUS) != 0;
        let autoneg_complete = (bmsr & bmsr::ANEGCOMPLETE) != 0;

        if !up {
            return Ok(LinkStatus {
                up: false,
                autoneg_complete,
                mode: None,
            });
        }

        let bmcr = self.read_reg_async(reg::BMCR).await?;
        let mode = if bmcr & bmcr::ANENABLE != 0 {
            if autoneg_complete {
                let adv = self.read_reg_async(reg::ADVERTISE).await?;
                let lpa = self.read_reg_async(reg::LPA).await?;
                resolve_autoneg(adv & lpa)
            } else {
                None
            }
        } else {
            Some(LinkMode {
                speed: if bmcr & bmcr::SPEED100 != 0 {
                    LinkSpeed::Mbps100
                } else {
                    LinkSpeed::Mbps10
                },
                duplex: if bmcr & bmcr::FULLDPLX != 0 {
                    Duplex::Full
                } else {
                    Duplex::Half
                },
            })
        };

        Ok(LinkStatus {
            up: true,
            autoneg_complete,
            mode,
        })
    }

    /// Async twin of [`to_net_link_snapshot`](Self::to_net_link_snapshot).
    pub async fn to_net_link_snapshot_async(
        &mut self,
        id: &'static str,
        mac: Option<[u8; 6]>,
    ) -> Result<NetLinkSnapshot> {
        let status = self.link_status_async().await?;
        Ok(link_status_to_snapshot(id, status, mac))
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u16> {
        if register > MAX_REG_ADDR {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.bus
            .read(self.address, register)
            .await
            .map_err(mdio_status)
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u16) -> Result<()> {
        if register > MAX_REG_ADDR {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.bus
            .write(self.address, register, value)
            .await
            .map_err(mdio_status)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::AsyncMdioBus> lemnos_contract_net_phy::AsyncEthernetPhy for Rtl8201<B> {
    async fn read_id_async(&mut self) -> Result<lemnos_contract_net_phy::PhyId> {
        Rtl8201::read_id_async(self).await.map(to_contract_phy_id)
    }

    async fn link_status_async(&mut self) -> Result<lemnos_contract_net_phy::LinkStatus> {
        Rtl8201::link_status_async(self)
            .await
            .map(to_contract_link_status)
    }

    async fn start_autoneg_async(&mut self) -> Result<()> {
        Rtl8201::start_autoneg_async(self).await
    }

    async fn force_mode_async(
        &mut self,
        speed: lemnos_contract_net_phy::LinkSpeed,
        duplex: lemnos_contract_net_phy::Duplex,
    ) -> Result<()> {
        let Some(speed) = from_contract_link_speed(speed) else {
            return Err(Status::NOT_SUPPORTED);
        };
        Rtl8201::force_mode_async(self, speed, from_contract_duplex(duplex)).await
    }

    async fn set_power_down_async(&mut self, down: bool) -> Result<()> {
        Rtl8201::set_power_down_async(self, down).await
    }
}

const fn to_contract_phy_id(id: PhyId) -> lemnos_contract_net_phy::PhyId {
    lemnos_contract_net_phy::PhyId {
        id1: id.id1,
        id2: id.id2,
    }
}

const fn to_contract_link_speed(speed: LinkSpeed) -> lemnos_contract_net_phy::LinkSpeed {
    match speed {
        LinkSpeed::Mbps10 => lemnos_contract_net_phy::LinkSpeed::Mbps10,
        LinkSpeed::Mbps100 => lemnos_contract_net_phy::LinkSpeed::Mbps100,
    }
}

const fn to_contract_duplex(duplex: Duplex) -> lemnos_contract_net_phy::Duplex {
    match duplex {
        Duplex::Half => lemnos_contract_net_phy::Duplex::Half,
        Duplex::Full => lemnos_contract_net_phy::Duplex::Full,
    }
}

const fn to_contract_link_status(status: LinkStatus) -> lemnos_contract_net_phy::LinkStatus {
    let mode = match status.mode {
        Some(mode) => Some(lemnos_contract_net_phy::LinkMode {
            speed: to_contract_link_speed(mode.speed),
            duplex: to_contract_duplex(mode.duplex),
        }),
        None => None,
    };
    lemnos_contract_net_phy::LinkStatus {
        up: status.up,
        autoneg_complete: status.autoneg_complete,
        mode,
    }
}

const fn from_contract_link_speed(speed: lemnos_contract_net_phy::LinkSpeed) -> Option<LinkSpeed> {
    match speed {
        lemnos_contract_net_phy::LinkSpeed::Mbps10 => Some(LinkSpeed::Mbps10),
        lemnos_contract_net_phy::LinkSpeed::Mbps100 => Some(LinkSpeed::Mbps100),
        lemnos_contract_net_phy::LinkSpeed::Mbps1000 => None,
    }
}

const fn from_contract_duplex(duplex: lemnos_contract_net_phy::Duplex) -> Duplex {
    match duplex {
        lemnos_contract_net_phy::Duplex::Half => Duplex::Half,
        lemnos_contract_net_phy::Duplex::Full => Duplex::Full,
    }
}

/// Resolves the highest-priority common 10/100 Mbps mode per IEEE 802.3 Table 28B-3.
const fn resolve_autoneg(common: u16) -> Option<LinkMode> {
    if common & advertise::FULL_100 != 0 {
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Full,
        })
    } else if common & advertise::HALF_100 != 0 {
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    } else if common & advertise::FULL_10 != 0 {
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Full,
        })
    } else if common & advertise::HALF_10 != 0 {
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Half,
        })
    } else {
        None
    }
}

fn mdio_status<E: HalError>(err: E) -> Status {
    status_of(err.kind())
}

fn pin_status<E: DigitalError>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
