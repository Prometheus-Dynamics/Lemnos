//! IEEE 802.3 Clause 22 MDIO / SMI management bus trait.
//!
//! Clause 22 addresses up to 32 stations (`phy` in `0..=31`), each exposing 32 16-bit registers
//! (`reg` in `0..=31`). [`MdioBus`] models those 16-bit register reads and writes without
//! allocation or knowledge of what device sits behind the bus.

use crate::HalError;

/// Maximum valid 5-bit IEEE 802.3 Clause 22 station (PHY) address (`0..=31`).
pub const MAX_PHY_ADDR: u8 = 31;

/// Maximum valid 5-bit IEEE 802.3 Clause 22 register address (`0..=31`).
pub const MAX_REG_ADDR: u8 = 31;

/// Returns `true` when `phy` and `reg` are valid 5-bit Clause 22 addresses (`0..=31`).
pub const fn is_valid_clause22(phy: u8, reg: u8) -> bool {
    phy <= MAX_PHY_ADDR && reg <= MAX_REG_ADDR
}

/// An IEEE 802.3 Clause 22 MDIO / SMI management bus.
pub trait MdioBus {
    /// Bus or controller error.
    type Error: HalError;

    /// Reads one 16-bit register `reg` (`0..=31`) from station `phy` (`0..=31`).
    fn read(&mut self, phy: u8, reg: u8) -> Result<u16, Self::Error>;

    /// Writes `value` to 16-bit register `reg` (`0..=31`) on station `phy` (`0..=31`).
    fn write(&mut self, phy: u8, reg: u8, value: u16) -> Result<(), Self::Error>;
}

impl<B: MdioBus + ?Sized> MdioBus for &mut B {
    type Error = B::Error;

    fn read(&mut self, phy: u8, reg: u8) -> Result<u16, Self::Error> {
        (**self).read(phy, reg)
    }

    fn write(&mut self, phy: u8, reg: u8, value: u16) -> Result<(), Self::Error> {
        (**self).write(phy, reg, value)
    }
}

/// The async twin of [`MdioBus`], for interrupt-driven Clause 22 MDIO/SMI controllers.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncMdioBus {
    /// Bus or controller error.
    type Error: HalError;

    /// Reads one 16-bit register `reg` (`0..=31`) from station `phy` (`0..=31`) asynchronously.
    async fn read(&mut self, phy: u8, reg: u8) -> Result<u16, Self::Error>;

    /// Writes `value` to 16-bit register `reg` (`0..=31`) on station `phy` (`0..=31`)
    /// asynchronously.
    async fn write(&mut self, phy: u8, reg: u8, value: u16) -> Result<(), Self::Error>;
}

#[cfg(feature = "async")]
impl<B: AsyncMdioBus + ?Sized> AsyncMdioBus for &mut B {
    type Error = B::Error;

    async fn read(&mut self, phy: u8, reg: u8) -> Result<u16, Self::Error> {
        (**self).read(phy, reg).await
    }

    async fn write(&mut self, phy: u8, reg: u8, value: u16) -> Result<(), Self::Error> {
        (**self).write(phy, reg, value).await
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use crate::ErrorKind;
    use crate::mock::{MdioRecord, MockMdioBus};
    use alloc::vec;

    #[test]
    fn validates_clause22_5bit_ranges() {
        assert!(is_valid_clause22(0, 0));
        assert!(is_valid_clause22(MAX_PHY_ADDR, MAX_REG_ADDR));
        assert!(!is_valid_clause22(32, 0));
        assert!(!is_valid_clause22(0, 32));
    }

    #[test]
    fn mut_ref_and_mock_mdio_bus_read_write_and_validate() {
        fn rw<B: MdioBus>(mut bus: B) -> Result<(u16, u16, u16), B::Error> {
            let id1 = bus.read(1, 2)?;
            let id2 = bus.read(1, 3)?;
            bus.write(1, 0, 0x1200)?;
            let absent = bus.read(7, 2)?;
            Ok((id1, id2, absent))
        }

        let mut mock = MockMdioBus::new()
            .with_register(1, 2, 0x0243)
            .with_register(1, 3, 0x0C54);
        let (id1, id2, absent) = rw(&mut mock).unwrap();
        assert_eq!((id1, id2, absent), (0x0243, 0x0C54, 0xFFFF));
        assert_eq!(mock.register(1, 0), 0x1200);
        assert_eq!(
            mock.records(),
            vec![
                MdioRecord::Read { phy: 1, reg: 2 },
                MdioRecord::Read { phy: 1, reg: 3 },
                MdioRecord::Write {
                    phy: 1,
                    reg: 0,
                    value: 0x1200,
                },
                MdioRecord::Read { phy: 7, reg: 2 },
            ]
        );

        assert_eq!(
            MdioBus::read(&mut mock, 32, 0),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(
            MdioBus::write(&mut mock, 1, 32, 0),
            Err(ErrorKind::InvalidInput)
        );

        mock.queue_reads(1, 1, &[0x7849, 0x786D]);
        assert_eq!(MdioBus::read(&mut mock, 1, 1), Ok(0x7849));
        assert_eq!(MdioBus::read(&mut mock, 1, 1), Ok(0x786D));
        assert_eq!(MdioBus::read(&mut mock, 1, 1), Ok(0x0000));

        mock.fail_next(ErrorKind::Timeout);
        assert_eq!(MdioBus::read(&mut mock, 1, 2), Err(ErrorKind::Timeout));
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_mdio_mock_and_blocking_wrapper_work() {
        use crate::asynch::Blocking;
        use crate::mock::block_on;

        let mut mock = MockMdioBus::new()
            .with_register(1, 2, 0x0243)
            .with_pending_polls(1);
        let id1 = block_on(async {
            AsyncMdioBus::write(&mut mock, 1, 0, 0x1000).await.unwrap();
            AsyncMdioBus::read(&mut mock, 1, 2).await.unwrap()
        });
        assert_eq!(id1, 0x0243);
        assert_eq!(mock.register(1, 0), 0x1000);

        let mut wrapped = Blocking::new(MockMdioBus::new().with_register(1, 3, 0x0c54));
        let id2 = block_on(AsyncMdioBus::read(&mut wrapped, 1, 3)).unwrap();
        assert_eq!(id2, 0x0c54);
    }
}
