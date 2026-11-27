//! Generic zero-allocation `#![no_std]` Ethernet PHY contract.
//!
//! [`EthernetPhy`] (and its opt-in `feature = "async"` [`AsyncEthernetPhy`] twin) provides
//! board-agnostic PHY identification, link-status polling, auto-negotiation, forced speed/duplex
//! configuration, and power-down control across Ethernet PHY drivers without heap allocation or
//! floating-point arithmetic.

#![no_std]
#![forbid(unsafe_code)]

pub use lemnos_core::{Result, Status};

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

    /// 22-bit IEEE OUI decoded from `PHYSID1` and `PHYSID2[15:10]`.
    pub const fn oui(self) -> u32 {
        ((self.id1 as u32) << 6) | ((self.id2 as u32) >> 10)
    }

    /// 6-bit manufacturer model number (`PHYSID2[9:4]`).
    pub const fn model(self) -> u8 {
        ((self.id2 >> 4) & 0x3F) as u8
    }

    /// 4-bit silicon revision number (`PHYSID2[3:0]`).
    pub const fn revision(self) -> u8 {
        (self.id2 & 0x0F) as u8
    }

    /// Returns `true` when `id1 == expected_id1` and `(id2 & id2_mask) == (expected_id2 & id2_mask)`.
    pub const fn matches_mask(self, expected_id1: u16, expected_id2: u16, id2_mask: u16) -> bool {
        self.id1 == expected_id1 && (self.id2 & id2_mask) == (expected_id2 & id2_mask)
    }
}

/// Ethernet link speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkSpeed {
    /// 10BASE-T (10 Mbps).
    Mbps10,
    /// 100BASE-TX (100 Mbps).
    Mbps100,
    /// 1000BASE-T (1000 Mbps).
    Mbps1000,
}

impl LinkSpeed {
    /// Link speed in megabits per second (`10`, `100`, or `1000`).
    pub const fn mbps(self) -> u16 {
        match self {
            Self::Mbps10 => 10,
            Self::Mbps100 => 100,
            Self::Mbps1000 => 1000,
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
    /// `true` when the live link state is up.
    pub up: bool,
    /// `true` when auto-negotiation has completed.
    pub autoneg_complete: bool,
    /// Resolved speed and duplex when `up` is `true` and resolution succeeded.
    pub mode: Option<LinkMode>,
}

/// Generic zero-allocation synchronous Ethernet PHY trait.
pub trait EthernetPhy {
    /// Reads the PHY's `PHYSID1`/`PHYSID2` identifier pair.
    fn read_id(&mut self) -> Result<PhyId>;

    /// Reads live link status, auto-negotiation completion, and resolved speed/duplex.
    fn link_status(&mut self) -> Result<LinkStatus>;

    /// Advertises supported link modes and enables + restarts auto-negotiation.
    fn start_autoneg(&mut self) -> Result<()>;

    /// Disables auto-negotiation and forces fixed `speed` and `duplex`.
    ///
    /// Returns `Err(Status::NOT_SUPPORTED)` when the PHY cannot force the requested mode.
    fn force_mode(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()>;

    /// Enters (`true`) or exits (`false`) PHY power-down mode.
    fn set_power_down(&mut self, down: bool) -> Result<()>;
}

impl<P: EthernetPhy + ?Sized> EthernetPhy for &mut P {
    fn read_id(&mut self) -> Result<PhyId> {
        (**self).read_id()
    }

    fn link_status(&mut self) -> Result<LinkStatus> {
        (**self).link_status()
    }

    fn start_autoneg(&mut self) -> Result<()> {
        (**self).start_autoneg()
    }

    fn force_mode(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        (**self).force_mode(speed, duplex)
    }

    fn set_power_down(&mut self, down: bool) -> Result<()> {
        (**self).set_power_down(down)
    }
}

/// Async twin of [`EthernetPhy`] for interrupt- or DMA-driven MDIO controllers.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncEthernetPhy {
    /// Async counterpart to [`EthernetPhy::read_id`].
    async fn read_id_async(&mut self) -> Result<PhyId>;

    /// Async counterpart to [`EthernetPhy::link_status`].
    async fn link_status_async(&mut self) -> Result<LinkStatus>;

    /// Async counterpart to [`EthernetPhy::start_autoneg`].
    async fn start_autoneg_async(&mut self) -> Result<()>;

    /// Async counterpart to [`EthernetPhy::force_mode`].
    async fn force_mode_async(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()>;

    /// Async counterpart to [`EthernetPhy::set_power_down`].
    async fn set_power_down_async(&mut self, down: bool) -> Result<()>;
}

#[cfg(feature = "async")]
impl<P: AsyncEthernetPhy + ?Sized> AsyncEthernetPhy for &mut P {
    async fn read_id_async(&mut self) -> Result<PhyId> {
        (**self).read_id_async().await
    }

    async fn link_status_async(&mut self) -> Result<LinkStatus> {
        (**self).link_status_async().await
    }

    async fn start_autoneg_async(&mut self) -> Result<()> {
        (**self).start_autoneg_async().await
    }

    async fn force_mode_async(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
        (**self).force_mode_async(speed, duplex).await
    }

    async fn set_power_down_async(&mut self, down: bool) -> Result<()> {
        (**self).set_power_down_async(down).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyPhy {
        id: PhyId,
        status: LinkStatus,
        autoneg_started: bool,
        power_down: bool,
    }

    impl DummyPhy {
        const fn new() -> Self {
            Self {
                id: PhyId {
                    id1: 0x0243,
                    id2: 0x0C54,
                },
                status: LinkStatus {
                    up: true,
                    autoneg_complete: true,
                    mode: Some(LinkMode {
                        speed: LinkSpeed::Mbps100,
                        duplex: Duplex::Full,
                    }),
                },
                autoneg_started: false,
                power_down: false,
            }
        }
    }

    impl EthernetPhy for DummyPhy {
        fn read_id(&mut self) -> Result<PhyId> {
            Ok(self.id)
        }

        fn link_status(&mut self) -> Result<LinkStatus> {
            Ok(self.status)
        }

        fn start_autoneg(&mut self) -> Result<()> {
            self.autoneg_started = true;
            self.power_down = false;
            Ok(())
        }

        fn force_mode(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
            if speed == LinkSpeed::Mbps1000 {
                return Err(Status::NOT_SUPPORTED);
            }
            self.autoneg_started = false;
            self.status.autoneg_complete = false;
            self.status.mode = Some(LinkMode { speed, duplex });
            Ok(())
        }

        fn set_power_down(&mut self, down: bool) -> Result<()> {
            self.power_down = down;
            Ok(())
        }
    }

    #[cfg(feature = "async")]
    impl AsyncEthernetPhy for DummyPhy {
        async fn read_id_async(&mut self) -> Result<PhyId> {
            self.read_id()
        }

        async fn link_status_async(&mut self) -> Result<LinkStatus> {
            self.link_status()
        }

        async fn start_autoneg_async(&mut self) -> Result<()> {
            self.start_autoneg()
        }

        async fn force_mode_async(&mut self, speed: LinkSpeed, duplex: Duplex) -> Result<()> {
            self.force_mode(speed, duplex)
        }

        async fn set_power_down_async(&mut self, down: bool) -> Result<()> {
            self.set_power_down(down)
        }
    }

    #[test]
    fn phy_id_decodes_fields_and_matches_mask() {
        const ID: PhyId = PhyId {
            id1: 0x0243,
            id2: 0x0C54,
        };
        assert_eq!(ID.raw(), 0x0243_0C54);
        assert_eq!(ID.oui(), 0x00_90C3);
        assert_eq!(ID.model(), 0x05);
        assert_eq!(ID.revision(), 0x04);
        assert!(ID.matches_mask(0x0243, 0x0C50, 0xFFF0));
        assert!(ID.matches_mask(0x0243, 0x0C54, 0xFFFF));
        assert!(!ID.matches_mask(0x0243, 0x0C55, 0xFFFF));
        assert!(!ID.matches_mask(0x0007, 0x0C54, 0xFFF0));

        assert_eq!(LinkSpeed::Mbps10.mbps(), 10);
        assert_eq!(LinkSpeed::Mbps100.mbps(), 100);
        assert_eq!(LinkSpeed::Mbps1000.mbps(), 1000);
    }

    #[test]
    fn ethernet_phy_and_blanket_mut_ref_work() {
        let mut dev = DummyPhy::new();
        {
            let mut phy: &mut dyn EthernetPhy = &mut dev;
            assert_eq!(phy.read_id().unwrap().raw(), 0x0243_0C54);
            let status = phy.link_status().unwrap();
            assert!(status.up && status.autoneg_complete);
            assert_eq!(
                status.mode,
                Some(LinkMode {
                    speed: LinkSpeed::Mbps100,
                    duplex: Duplex::Full,
                })
            );

            phy.start_autoneg().unwrap();
            assert_eq!(
                phy.force_mode(LinkSpeed::Mbps1000, Duplex::Full),
                Err(Status::NOT_SUPPORTED)
            );
            phy.force_mode(LinkSpeed::Mbps10, Duplex::Half).unwrap();
            assert_eq!(
                phy.link_status().unwrap().mode,
                Some(LinkMode {
                    speed: LinkSpeed::Mbps10,
                    duplex: Duplex::Half,
                })
            );

            // Exercise blanket `impl<P: EthernetPhy + ?Sized> EthernetPhy for &mut P`.
            let nested = &mut phy;
            nested.set_power_down(true).unwrap();
        }
        assert!(dev.power_down);
        assert!(!dev.autoneg_started);
        dev.start_autoneg().unwrap();
        assert!(dev.autoneg_started);
        assert!(!dev.power_down);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_ethernet_phy_and_blanket_mut_ref_work() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut fut = pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("sync test future returned Pending"),
            }
        }

        async fn drive<P: AsyncEthernetPhy>(mut phy: P) {
            assert_eq!(phy.read_id_async().await.unwrap().raw(), 0x0243_0C54);
            assert!(phy.link_status_async().await.unwrap().up);
            phy.start_autoneg_async().await.unwrap();
            assert_eq!(
                phy.force_mode_async(LinkSpeed::Mbps1000, Duplex::Full)
                    .await,
                Err(Status::NOT_SUPPORTED)
            );
            phy.force_mode_async(LinkSpeed::Mbps100, Duplex::Half)
                .await
                .unwrap();
            assert_eq!(
                phy.link_status_async().await.unwrap().mode,
                Some(LinkMode {
                    speed: LinkSpeed::Mbps100,
                    duplex: Duplex::Half,
                })
            );
            phy.set_power_down_async(true).await.unwrap();
        }

        let mut dev = DummyPhy::new();
        block_on(drive(&mut dev));
        assert!(dev.power_down);
        assert_eq!(
            dev.status.mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Half,
            })
        );
    }
}
