//! Generic, board-agnostic IEEE 802.3 Clause 22 Ethernet PHY driver over any
//! [`lemnos_hal::MdioBus`] (and opt-in `feature = "async"` [`lemnos_hal::AsyncMdioBus`]).
//!
//! Status: `untested on board`.
//!
//! Works with any Clause 22 RMII/MII 10/100 Mbps Ethernet PHY (such as IC+ IP101GRI, LAN8720A,
//! DP83848, KSZ8081, or RTL8201). The driver speaks only standard Clause 22 MDIO management
//! registers (`0..=31`). EMAC DMA descriptors, RMII/MII clock routing, reset/power-enable GPIO
//! ownership, and IP networking belong to the board or stack crate.
//!
//! Provenance: IEEE 802.3 Clause 22 standard (`BMCR`, `BMSR`, `PHYSID1`, `PHYSID2`, `ADVERTISE`,
//! `LPA`, `EXPANSION`, latched-low `BMSR.LSTATUS` double-read, 500 ms `BMCR.RESET` bound per
//! Clause 22.2.4.1.1, and Table 28B-3 auto-negotiation priority resolution). The built-in
//! [`PhyMatch::IP101G`] identifier (`0x0243` / `0x0C54`, mask `0xFFF0`) follows Linux v6.12
//! `drivers/net/phy/icplus.c`.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::mdio::{MAX_PHY_ADDR, MAX_REG_ADDR};
use lemnos_hal::{ErrorKind, HalError, MdioBus};

#[cfg(feature = "async")]
pub use lemnos_contract_net_phy::AsyncEthernetPhy;
pub use lemnos_contract_net_phy::{Duplex, EthernetPhy, LinkMode, LinkSpeed, LinkStatus, PhyId};
pub use lemnos_core::{Result, Status};

/// Hardware reset pulse and post-reset settle times (milliseconds).
const HARD_RESET_LOW_MS: u32 = 10;
const HARD_RESET_POST_MS: u32 = 50;

/// Software reset poll step and maximum wait (500 ms max per IEEE 802.3 Clause 22.2.4.1.1).
const SOFT_RESET_POLL_MS: u32 = 5;
const SOFT_RESET_MAX_POLLS: u32 = 100;

/// Standard IEEE 802.3 Clause 22 register addresses (`0..=31`).
pub mod reg {
    /// Basic Mode Control Register (`0x00`).
    pub const BMCR: u8 = 0x00;
    /// Basic Mode Status Register (`0x01`).
    pub const BMSR: u8 = 0x01;
    /// PHY Identifier 1 (`0x02`).
    pub const PHYSID1: u8 = 0x02;
    /// PHY Identifier 2 (`0x03`).
    pub const PHYSID2: u8 = 0x03;
    /// Auto-Negotiation Advertisement Register (`0x04`).
    pub const ADVERTISE: u8 = 0x04;
    /// Auto-Negotiation Link Partner Ability Register (`0x05`).
    pub const LPA: u8 = 0x05;
    /// Auto-Negotiation Expansion Register (`0x06`).
    pub const EXPANSION: u8 = 0x06;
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
    /// Bit 10: electrically isolate PHY from MII/RMII.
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

/// Identifier match rule for Clause 22 PHY discovery and probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhyMatch {
    /// Expected `PHYSID1` (`0x02`).
    pub id1: u16,
    /// Expected `PHYSID2` (`0x03`).
    pub id2: u16,
    /// Bitmask applied to both `id2` and the reported `PHYSID2` (for example `0xFFF0` to match
    /// all silicon revisions of a model).
    pub id2_mask: u16,
}

impl PhyMatch {
    /// IC+ IP101G / IP101GR / IP101GA family (`0x0243` / `0x0C5x`, any silicon revision).
    pub const IP101G: Self = Self {
        id1: 0x0243,
        id2: 0x0C54,
        id2_mask: 0xFFF0,
    };

    /// Wildcard matching any present PHY (`PHYSID1 != 0x0000 && PHYSID1 != 0xFFFF`).
    pub const ANY_PRESENT: Self = Self {
        id1: 0x0000,
        id2: 0x0000,
        id2_mask: 0x0000,
    };

    /// Returns `true` when `id` satisfies this match rule.
    ///
    /// For [`Self::ANY_PRESENT`], checks `id.id1 != 0x0000 && id.id1 != 0xFFFF`. Otherwise checks
    /// `id.matches_mask(self.id1, self.id2, self.id2_mask)`.
    pub const fn matches(self, id: PhyId) -> bool {
        if self.id1 == 0 && self.id2 == 0 && self.id2_mask == 0 {
            id.id1 != 0x0000 && id.id1 != 0xFFFF
        } else {
            id.matches_mask(self.id1, self.id2, self.id2_mask)
        }
    }
}

/// Generic IEEE 802.3 Clause 22 Ethernet PHY driver over any [`MdioBus`].
#[derive(Debug)]
pub struct Clause22Phy<B> {
    bus: B,
    address: u8,
}

impl<B> Clause22Phy<B> {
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

    /// Pulses an active-low PHY reset pin (`low 10 ms -> high 50 ms`).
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

impl<B: MdioBus> Clause22Phy<B> {
    /// Scans Clause 22 MDIO addresses `0..=31` and returns the first station matching `expected`
    /// (or [`PhyMatch::ANY_PRESENT`] when `expected` is `None`). Returns `NO_DEVICE` if none
    /// matches.
    pub fn scan(mut bus: B, expected: Option<PhyMatch>) -> Result<Self> {
        let matcher = match_or_any(expected);
        for address in 0..=MAX_PHY_ADDR {
            let mut candidate = Self { bus, address };
            if let Ok(id) = candidate.read_id()
                && matcher.matches(id)
            {
                return Ok(candidate);
            }
            bus = candidate.bus;
        }
        Err(Status::NO_DEVICE)
    }

    /// Reads `PHYSID1` (`0x02`) and `PHYSID2` (`0x03`).
    pub fn read_id(&mut self) -> Result<PhyId> {
        let id1 = self.read_reg(reg::PHYSID1)?;
        let id2 = self.read_reg(reg::PHYSID2)?;
        Ok(PhyId { id1, id2 })
    }

    /// Non-destructively verifies that the PHY matches `expected` (or [`PhyMatch::ANY_PRESENT`]
    /// when `expected` is `None`). Returns `NO_DEVICE` on mismatch.
    pub fn probe(&mut self, expected: Option<PhyMatch>) -> Result<PhyId> {
        let id = self.read_id()?;
        if !match_or_any(expected).matches(id) {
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

    /// Probes the PHY against `expected`, runs [`soft_reset`](Self::soft_reset), and starts
    /// 10/100 Mbps auto-negotiation.
    ///
    /// Returns `NO_DEVICE` without writing any register if `probe()` fails.
    pub fn init<D: DelayNs>(&mut self, expected: Option<PhyMatch>, delay: &mut D) -> Result<PhyId> {
        let id = self.probe(expected)?;
        self.soft_reset(delay)?;
        self.start_autoneg()?;
        Ok(id)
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
    ///
    /// Returns `Err(Status::NOT_SUPPORTED)` for [`LinkSpeed::Mbps1000`] because standard Clause 22
    /// 10/100 registers cannot force 1000BASE-T.
    pub fn force_mode(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        if speed == LinkSpeed::Mbps1000 {
            return Err(Status::NOT_SUPPORTED);
        }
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

    /// Enables or disables MII/RMII loopback mode (`BMCR.LOOPBACK`).
    pub fn set_loopback(&mut self, enable: bool) -> Result<()> {
        let cur = self.read_reg(reg::BMCR)?;
        let next = if enable {
            cur | bmcr::LOOPBACK
        } else {
            cur & !bmcr::LOOPBACK
        };
        self.write_reg(reg::BMCR, next)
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
            Some(forced_mode(bmcr))
        };

        Ok(LinkStatus {
            up: true,
            autoneg_complete,
            mode,
        })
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

impl<B: MdioBus> EthernetPhy for Clause22Phy<B> {
    fn read_id(&mut self) -> Result<PhyId> {
        Clause22Phy::read_id(self)
    }

    fn link_status(&mut self) -> Result<LinkStatus> {
        Clause22Phy::link_status(self)
    }

    fn start_autoneg(&mut self) -> Result<()> {
        Clause22Phy::start_autoneg(self)
    }

    fn force_mode(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        Clause22Phy::force_mode(self, speed, duplex)
    }

    fn set_power_down(&mut self, down: bool) -> Result<()> {
        Clause22Phy::set_power_down(self, down)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::AsyncMdioBus> Clause22Phy<B> {
    /// Async twin of [`scan`](Self::scan).
    pub async fn scan_async(mut bus: B, expected: Option<PhyMatch>) -> Result<Self> {
        let matcher = match_or_any(expected);
        for address in 0..=MAX_PHY_ADDR {
            let mut candidate = Self { bus, address };
            if let Ok(id) = candidate.read_id_async().await
                && matcher.matches(id)
            {
                return Ok(candidate);
            }
            bus = candidate.bus;
        }
        Err(Status::NO_DEVICE)
    }

    /// Async twin of [`read_id`](Self::read_id).
    pub async fn read_id_async(&mut self) -> Result<PhyId> {
        let id1 = self.read_reg_async(reg::PHYSID1).await?;
        let id2 = self.read_reg_async(reg::PHYSID2).await?;
        Ok(PhyId { id1, id2 })
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self, expected: Option<PhyMatch>) -> Result<PhyId> {
        let id = self.read_id_async().await?;
        if !match_or_any(expected).matches(id) {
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

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        expected: Option<PhyMatch>,
        delay: &mut D,
    ) -> Result<PhyId> {
        let id = self.probe_async(expected).await?;
        self.soft_reset_async(delay).await?;
        self.start_autoneg_async().await?;
        Ok(id)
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
        if speed == LinkSpeed::Mbps1000 {
            return Err(Status::NOT_SUPPORTED);
        }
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
            Some(forced_mode(bmcr))
        };

        Ok(LinkStatus {
            up: true,
            autoneg_complete,
            mode,
        })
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
impl<B: lemnos_hal::AsyncMdioBus> AsyncEthernetPhy for Clause22Phy<B> {
    async fn read_id_async(&mut self) -> Result<PhyId> {
        Clause22Phy::read_id_async(self).await
    }

    async fn link_status_async(&mut self) -> Result<LinkStatus> {
        Clause22Phy::link_status_async(self).await
    }

    async fn start_autoneg_async(&mut self) -> Result<()> {
        Clause22Phy::start_autoneg_async(self).await
    }

    async fn force_mode_async(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        Clause22Phy::force_mode_async(self, speed, duplex).await
    }

    async fn set_power_down_async(&mut self, down: bool) -> Result<()> {
        Clause22Phy::set_power_down_async(self, down).await
    }
}

const fn match_or_any(expected: Option<PhyMatch>) -> PhyMatch {
    match expected {
        Some(matcher) => matcher,
        None => PhyMatch::ANY_PRESENT,
    }
}

const fn forced_mode(bmcr: u16) -> LinkMode {
    LinkMode {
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
