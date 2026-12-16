//! The test driver with one value that changes at every read and one that never changes: a sensor
//! reading next to a constant, such as a memory total.

use lemnos_core::{
    Config as DriverConfig, Description, Item, Lifecycle, MethodId, Result, contract, driver,
};

/// The constant `total` reads.
pub const TOTAL: u32 = 4096;

#[contract("steady", version = 1)]
pub trait Steady {
    /// A new value at every read.
    #[method(1)]
    #[reads]
    fn level(&mut self) -> Result<u32>;
    /// Always [`TOTAL`].
    #[method(2)]
    #[reads]
    fn total(&mut self) -> Result<u32>;
}

#[driver("steady", provides = [Steady])]
pub struct SteadyDevice {
    level: u32,
}

impl Lifecycle for SteadyDevice {
    type Needs = SteadyDeviceNeeds;

    fn start(_: SteadyDeviceNeeds, _: &DriverConfig<'_>) -> Result<Self> {
        Ok(Self { level: 0 })
    }

    fn describe(&self, out: &mut Description) {
        let id = |method| MethodId {
            contract: 0,
            method,
        };
        out.add(Item::value("level", id(1)).dimensionless());
        out.add(Item::value("total", id(2)).dimensionless());
    }
}

impl Steady for SteadyDevice {
    fn level(&mut self) -> Result<u32> {
        self.level += 1;
        Ok(self.level)
    }

    fn total(&mut self) -> Result<u32> {
        Ok(TOTAL)
    }
}
