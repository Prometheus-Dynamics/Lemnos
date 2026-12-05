//! The MAC's MDIO master, as a [`MdioBus`], so the PHY drivers (`ip101`, `lan8720`, `mdio-phy`)
//! run on it.

use lemnos_hal::delay::DelayNs;
use lemnos_hal::mdio::{MAX_PHY_ADDR, MAX_REG_ADDR};
use lemnos_hal::{ErrorKind, HalError, MdioBus, Registers};

use crate::reg;

/// How many times a transfer's busy bit is looked at, 1 µs apart, before the transfer counts as
/// lost. A Clause 22 frame is 64 MDC cycles: 26 µs at 2.5 MHz, 51 µs at the slowest MDC the
/// divider table gives.
const POLLS: u32 = 1000;

/// The `MII_ADDR` clock-range field for a register clock of `csr_hz`: the divider that keeps MDC
/// at or under 2.5 MHz. `None` outside the 20 MHz to 800 MHz the core's table covers.
///
/// Source: Linux v7.3.5 `include/linux/stmmac.h` (`STMMAC_CSR_*`) and the rate table in
/// `drivers/net/ethernet/stmicro/stmmac/stmmac_mdio.c`.
pub const fn csr_range(csr_hz: u32) -> Option<u32> {
    match csr_hz {
        20_000_000..35_000_000 => Some(2),
        35_000_000..60_000_000 => Some(3),
        60_000_000..100_000_000 => Some(0),
        100_000_000..150_000_000 => Some(1),
        150_000_000..250_000_000 => Some(4),
        250_000_000..300_000_000 => Some(5),
        300_000_000..500_000_000 => Some(6),
        500_000_000..800_000_000 => Some(7),
        _ => None,
    }
}

/// The MDIO master in the MAC block. It touches only `MII_ADDR` and `MII_DATA`, so its window
/// may be a second view of the MAC block [`crate::Gmac`] also has: the PHY driver owns the
/// `Mdio` and the MAC driver owns the PHY driver.
#[derive(Debug)]
pub struct Mdio<R, D> {
    regs: R,
    delay: D,
    clock_range: u32,
}

impl<R: Registers, D: DelayNs> Mdio<R, D> {
    /// The MDIO master over `regs`, a window over the MAC block. `csr_hz` is the rate of the
    /// clock the MAC's registers run on, which MDC is divided from. `InvalidInput` when
    /// [`csr_range`] has no divider for it.
    pub fn new(regs: R, delay: D, csr_hz: u32) -> Result<Self, ErrorKind> {
        let clock_range = csr_range(csr_hz).ok_or(ErrorKind::InvalidInput)?;
        Ok(Self {
            regs,
            delay,
            clock_range,
        })
    }

    /// The window and the delay back.
    pub fn release(self) -> (R, D) {
        (self.regs, self.delay)
    }

    fn wait(&mut self) -> Result<(), ErrorKind> {
        for _ in 0..POLLS {
            let addr = self.regs.read32(reg::MII_ADDR).map_err(|e| e.kind())?;
            if addr & reg::MII_BUSY == 0 {
                return Ok(());
            }
            self.delay.delay_us(1);
        }
        Err(ErrorKind::Timeout)
    }

    fn start(&mut self, phy: u8, register: u8, write: bool) -> Result<(), ErrorKind> {
        if phy > MAX_PHY_ADDR || register > MAX_REG_ADDR {
            return Err(ErrorKind::InvalidInput);
        }
        let mut command = (u32::from(phy) << reg::MII_PHY_SHIFT)
            | (u32::from(register) << reg::MII_REG_SHIFT)
            | (self.clock_range << reg::MII_CR_SHIFT)
            | reg::MII_BUSY;
        if write {
            command |= reg::MII_WRITE;
        }
        self.regs
            .write32(reg::MII_ADDR, command)
            .map_err(|e| e.kind())
    }
}

impl<R: Registers, D: DelayNs> MdioBus for Mdio<R, D> {
    type Error = ErrorKind;

    fn read(&mut self, phy: u8, register: u8) -> Result<u16, ErrorKind> {
        self.wait()?;
        self.start(phy, register, false)?;
        self.wait()?;
        let data = self.regs.read32(reg::MII_DATA).map_err(|e| e.kind())?;
        Ok(data as u16)
    }

    fn write(&mut self, phy: u8, register: u8, value: u16) -> Result<(), ErrorKind> {
        self.wait()?;
        self.regs
            .write32(reg::MII_DATA, u32::from(value))
            .map_err(|e| e.kind())?;
        self.start(phy, register, true)?;
        self.wait()
    }
}
