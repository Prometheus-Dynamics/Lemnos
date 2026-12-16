//! Generic zero-allocation, zero-float `#![no_std]` power-monitor contract for bare-metal
//! firmware.
//!
//! [`PowerMonitor`] (and its opt-in `feature = "async"` [`AsyncPowerMonitor`] twin) returns
//! fixed-point integer telemetry (`bus_mv`, `shunt_uv`, `current_ma`, `power_mw`) so MCU
//! dashboards and safety loops can read any current/voltage monitor (`ina226`, `ina238`,
//! `ina260`, etc.) polymorphically without soft-float codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// One fixed-point power-rail measurement in integer units (zero float).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PowerSample {
    /// Bus voltage in millivolts (`mV`).
    pub bus_mv: u32,
    /// Shunt voltage in microvolts (`uV`, signed).
    pub shunt_uv: i32,
    /// Current in milliamperes (`mA`, signed; negative for reverse current).
    pub current_ma: i32,
    /// Power in milliwatts (`mW`).
    pub power_mw: u32,
}

/// Generic zero-allocation synchronous power-monitor trait.
pub trait PowerMonitor {
    /// Reads the latest fixed-point power-rail sample.
    fn read_power(&mut self) -> Result<PowerSample>;
}

impl<P: PowerMonitor + ?Sized> PowerMonitor for &mut P {
    fn read_power(&mut self) -> Result<PowerSample> {
        (**self).read_power()
    }
}

/// Async twin of [`PowerMonitor`] for interrupt- or DMA-driven I2C hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncPowerMonitor {
    /// Async counterpart to [`PowerMonitor::read_power`].
    async fn read_power_async(&mut self) -> Result<PowerSample>;
}

#[cfg(feature = "async")]
impl<P: AsyncPowerMonitor + ?Sized> AsyncPowerMonitor for &mut P {
    async fn read_power_async(&mut self) -> Result<PowerSample> {
        (**self).read_power_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_sample_defaults_to_zero() {
        let s = PowerSample::default();
        assert_eq!(
            (s.bus_mv, s.shunt_uv, s.current_ma, s.power_mw),
            (0, 0, 0, 0)
        );
    }
}
