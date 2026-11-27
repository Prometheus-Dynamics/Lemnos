//! Generic, board-agnostic Maxim Integrated MAX17048 (1-cell) and MAX17049 (2-cell)
//! ModelGauge Li+ battery fuel-gauge driver over I2C (`0x36`, 16-bit big-endian registers).
//!
//! Status: `untested on board`.
//!
//! All voltage, state-of-charge, charge-rate, and alert-threshold calculations use pure 32-bit
//! integer arithmetic with zero floating-point operations, zero 64-bit divisions, and zero
//! steady-state heap allocations. Implements [`BatteryGauge`] (and [`AsyncBatteryGauge`] under
//! `feature = "async"`).
//!
//! Register addresses, 16-bit big-endian layout, scaling (`VCELL`: `78.125 uV/LSB` on MAX17048
//! and `156.25 uV/LSB` on MAX17049; `SOC`: `1/256 %/LSB`; `CRATE`: `0.208 %/hr/LSB`; `VALRT`:
//! `20 mV/LSB` on MAX17048 and `40 mV/LSB` on MAX17049), `CONFIG`/`MODE`/`STATUS` bit fields,
//! and the power-on-reset command (`CMD = 0x5400`) follow the Maxim Integrated MAX17048 /
//! MAX17049 Datasheet (Rev. 6, 19-6107) and Linux v6.12
//! `drivers/power/supply/max17040_battery.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_battery::AsyncBatteryGauge;
pub use lemnos_contract_battery::{BatteryGauge, BatterySample};
pub use lemnos_core::{Result, Status};

/// Fixed 7-bit I2C address of the MAX17048 and MAX17049 (`0x36`).
pub const DEFAULT_ADDRESS: u8 = 0x36;

/// Value written to [`reg::CMD`] (`0xFE`) to trigger a full power-on reset.
pub const POR_COMMAND: u16 = 0x5400;

/// Power-on default `RCOMP` temperature-compensation byte in `CONFIG` MSB (`0x97`).
pub const DEFAULT_RCOMP: u8 = 0x97;

/// MAX17048 / MAX17049 16-bit big-endian register addresses and bit masks
/// (Maxim Integrated MAX17048 / MAX17049 Datasheet Rev. 6, Table 2).
pub mod reg {
    /// Cell voltage ADC measurement (`78.125 uV/LSB` 1S, `156.25 uV/LSB` 2S).
    pub const VCELL: u8 = 0x02;
    /// State of charge (`1/256 %` per LSB).
    pub const SOC: u8 = 0x04;
    /// Operating mode (`Quick-Start`, `EnSleep`, `HibStat`).
    pub const MODE: u8 = 0x06;
    /// Production IC version.
    pub const VERSION: u8 = 0x08;
    /// Hibernate entry and exit thresholds (`HibThr`, `ActThr`).
    pub const HIBRT: u8 = 0x0A;
    /// Configuration register (`RCOMP`, `SLEEP`, `ALSC`, `ALRT`, `ATHD`).
    pub const CONFIG: u8 = 0x0C;
    /// Voltage alert thresholds (MSB = `MIN`, LSB = `MAX`).
    pub const VALRT: u8 = 0x14;
    /// Approximate charge/discharge rate (signed `0.208 %/hr` per LSB).
    pub const CRATE: u8 = 0x16;
    /// Reset voltage threshold (MSB) and factory IC ID (LSB).
    pub const VRESET_ID: u8 = 0x18;
    /// Alert status flags (MSB bits 5..0) and `EnVr` enable (MSB bit 6).
    pub const STATUS: u8 = 0x1A;
    /// Command register (write [`crate::POR_COMMAND`] to power-on reset).
    pub const CMD: u8 = 0xFE;

    /// `MODE` bit 14: trigger a ModelGauge quick-start (write-only).
    pub const MODE_QUICK_START: u16 = 0x4000;
    /// `MODE` bit 13: enable sleep mode when `CONFIG.SLEEP` is set.
    pub const MODE_EN_SLEEP: u16 = 0x2000;
    /// `MODE` bit 12: hibernate status indicator (read-only).
    pub const MODE_HIB_STAT: u16 = 0x1000;

    /// `CONFIG` bit 7: force sleep mode (requires `MODE.EnSleep = 1`).
    pub const CONFIG_SLEEP: u16 = 0x0080;
    /// `CONFIG` bit 6: enable 1% SOC change alert.
    pub const CONFIG_ALSC: u16 = 0x0040;
    /// `CONFIG` bit 5: latched alert flag (write 0 to clear).
    pub const CONFIG_ALRT: u16 = 0x0020;
    /// `CONFIG` bits 4..0: empty alert threshold (`32 - pct`, 1..=32%).
    pub const CONFIG_ATHD_MASK: u16 = 0x001F;

    /// `STATUS` MSB bit 0: reset indicator (`RI`).
    pub const STATUS_RI: u8 = 1 << 0;
    /// `STATUS` MSB bit 1: voltage high alert (`VH`).
    pub const STATUS_VH: u8 = 1 << 1;
    /// `STATUS` MSB bit 2: voltage low alert (`VL`).
    pub const STATUS_VL: u8 = 1 << 2;
    /// `STATUS` MSB bit 3: voltage reset alert (`VR`).
    pub const STATUS_VR: u8 = 1 << 3;
    /// `STATUS` MSB bit 4: SOC low alert (`HD`).
    pub const STATUS_HD: u8 = 1 << 4;
    /// `STATUS` MSB bit 5: SOC 1% change alert (`SC`).
    pub const STATUS_SC: u8 = 1 << 5;
    /// `STATUS` MSB bit 6: enable voltage reset alert (`EnVr`).
    pub const STATUS_ENVR: u8 = 1 << 6;
    /// Bitmask covering all six clearable alert flags in `STATUS` MSB (`bits 5..0`).
    pub const STATUS_ALERT_MASK: u8 = 0x3F;
}

/// Fuel-gauge variant selecting 1-cell (`MAX17048`) or 2-cell (`MAX17049`) voltage scaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChipModel {
    /// 1-cell MAX17048 (`VCELL`: `78.125 uV/LSB`, `VALRT`: `20 mV/LSB`, max `5_100 mV`).
    #[default]
    Max17048,
    /// 2-cell MAX17049 (`VCELL`: `156.25 uV/LSB`, `VALRT`: `40 mV/LSB`, max `10_200 mV`).
    Max17049,
}

/// Decoded alert flags from the high byte of [`reg::STATUS`] (`0x1A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AlertStatus(pub u8);

impl AlertStatus {
    /// Bit 0 (`RI`): reset indicator, set after power-on reset until cleared.
    pub const fn reset_indicator(self) -> bool {
        (self.0 & reg::STATUS_RI) != 0
    }

    /// Bit 1 (`VH`): cell voltage exceeded `VALRT.MAX`.
    pub const fn voltage_high(self) -> bool {
        (self.0 & reg::STATUS_VH) != 0
    }

    /// Bit 2 (`VL`): cell voltage fell below `VALRT.MIN`.
    pub const fn voltage_low(self) -> bool {
        (self.0 & reg::STATUS_VL) != 0
    }

    /// Bit 3 (`VR`): voltage reset event occurred (when `EnVr` is enabled).
    pub const fn voltage_reset(self) -> bool {
        (self.0 & reg::STATUS_VR) != 0
    }

    /// Bit 4 (`HD`): SOC fell at or below the `CONFIG.ATHD` empty alert threshold.
    pub const fn soc_low(self) -> bool {
        (self.0 & reg::STATUS_HD) != 0
    }

    /// Bit 5 (`SC`): SOC changed by at least 1% (when `CONFIG.ALSC` is enabled).
    pub const fn soc_change(self) -> bool {
        (self.0 & reg::STATUS_SC) != 0
    }

    /// Returns `true` if any of the six alert flags (`bits 5..0`) is set.
    pub const fn any_alert(self) -> bool {
        (self.0 & reg::STATUS_ALERT_MASK) != 0
    }
}

/// Converts a raw 16-bit `VCELL` register word to millivolts using pure 32-bit integer arithmetic.
///
/// Exact datasheet scaling: `78.125 uV/LSB = 5/64 mV/LSB` for [`ChipModel::Max17048`] and
/// `156.25 uV/LSB = 5/32 mV/LSB` for [`ChipModel::Max17049`], rounded to the nearest millivolt.
pub const fn raw_vcell_to_mv(raw: u16, model: ChipModel) -> u16 {
    match model {
        ChipModel::Max17048 => (((raw as u32) * 5 + 32) / 64) as u16,
        ChipModel::Max17049 => (((raw as u32) * 5 + 16) / 32) as u16,
    }
}

/// Converts a raw 16-bit `SOC` register word (`1/256 %` per LSB) to hundredths of a percent
/// (`0..=10_000`), rounded to the nearest `0.01%` and clamped at `100.00%`.
pub const fn raw_soc_to_centipct(raw: u16) -> u16 {
    let v = ((raw as u32) * 100 + 128) / 256;
    if v > 10_000 { 10_000 } else { v as u16 }
}

/// Converts a raw signed 16-bit `CRATE` register word (`0.208 %/hr` per LSB) to hundredths of
/// `%/hr` using pure 32-bit integer arithmetic, rounded to the nearest `0.01 %/hr`.
pub const fn raw_crate_to_centipct_per_hr(raw: i16) -> i32 {
    let scaled = (raw as i32) * 208;
    if scaled >= 0 {
        (scaled + 5) / 10
    } else {
        (scaled - 5) / 10
    }
}

const fn encode_soc_alert_threshold(pct: u8) -> Result<u16> {
    if pct < 1 || pct > 32 {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok((32 - pct) as u16)
}

const fn encode_voltage_alerts(min_mv: u16, max_mv: u16, model: ChipModel) -> Result<u16> {
    let (step, limit) = match model {
        ChipModel::Max17048 => (20u16, 5_100u16),
        ChipModel::Max17049 => (40u16, 10_200u16),
    };
    if min_mv > max_mv || max_mv > limit {
        return Err(Status::INVALID_ARGUMENT);
    }
    let min_code = (min_mv / step) as u8;
    let max_code = (max_mv / step) as u8;
    Ok(u16::from_be_bytes([min_code, max_code]))
}

/// Generic Maxim Integrated MAX17048 / MAX17049 I2C battery fuel-gauge driver.
#[derive(Debug)]
pub struct Max17048<I> {
    bus: I,
    address: u8,
    model: ChipModel,
}

impl<I> Max17048<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` for `model` without touching hardware.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside the valid 7-bit range `0x08..=0x77`.
    pub fn new(bus: I, address: u8, model: ChipModel) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            model,
        })
    }

    /// Creates a 1-cell [`ChipModel::Max17048`] driver at [`DEFAULT_ADDRESS`] (`0x36`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            model: ChipModel::Max17048,
        }
    }

    /// Creates a 2-cell [`ChipModel::Max17049`] driver at [`DEFAULT_ADDRESS`] (`0x36`).
    pub const fn new_max17049(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            model: ChipModel::Max17049,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the configured chip model (1-cell MAX17048 or 2-cell MAX17049).
    pub const fn model(&self) -> ChipModel {
        self.model
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> I {
        self.bus
    }
}

impl<I: I2c> Max17048<I> {
    /// Reads the 16-bit production IC version register (`VERSION`, `0x08`).
    pub fn read_version(&mut self) -> Result<u16> {
        self.read_reg(reg::VERSION)
    }

    /// Reads cell or pack voltage in millivolts (`VCELL`, `0x02`).
    pub fn read_vcell_mv(&mut self) -> Result<u16> {
        let raw = self.read_reg(reg::VCELL)?;
        Ok(raw_vcell_to_mv(raw, self.model))
    }

    /// Reads state of charge in hundredths of a percent (`0..=10_000`, `SOC`, `0x04`).
    pub fn read_soc_centipct(&mut self) -> Result<u16> {
        let raw = self.read_reg(reg::SOC)?;
        Ok(raw_soc_to_centipct(raw))
    }

    /// Reads signed charge/discharge rate in hundredths of `%/hr` (`CRATE`, `0x16`).
    pub fn read_charge_rate_centipct_per_hr(&mut self) -> Result<i32> {
        let raw = self.read_reg(reg::CRATE)? as i16;
        Ok(raw_crate_to_centipct_per_hr(raw))
    }

    /// Reads `VCELL`, `SOC`, and `CRATE` into a fixed-point [`BatterySample`].
    pub fn read_battery_fixed(&mut self) -> Result<BatterySample> {
        let voltage_mv = self.read_vcell_mv()?;
        let soc_centipct = self.read_soc_centipct()?;
        let charge_rate = self.read_charge_rate_centipct_per_hr()?;
        Ok(BatterySample {
            voltage_mv,
            soc_centipct,
            charge_rate_centipct_per_hr: Some(charge_rate),
        })
    }

    /// Triggers a ModelGauge quick-start by setting `MODE.Quick-Start` (bit 14, `0x4000`)
    /// while preserving `MODE.EnSleep`.
    pub fn quick_start(&mut self) -> Result<()> {
        let mode = self.read_reg(reg::MODE)?;
        let next = (mode & reg::MODE_EN_SLEEP) | reg::MODE_QUICK_START;
        self.write_reg(reg::MODE, next)
    }

    /// Issues a power-on reset by writing [`POR_COMMAND`] (`0x5400`) to [`reg::CMD`] (`0xFE`).
    pub fn reset(&mut self) -> Result<()> {
        self.write_reg(reg::CMD, POR_COMMAND)
    }

    /// Enters (`enable = true`) or exits (`enable = false`) sleep mode by updating
    /// `MODE.EnSleep` (bit 13) and `CONFIG.SLEEP` (bit 7).
    pub fn set_sleep(&mut self, enable: bool) -> Result<()> {
        if enable {
            let mode = self.read_reg(reg::MODE)?;
            let next_mode = (mode & !reg::MODE_QUICK_START) | reg::MODE_EN_SLEEP;
            self.write_reg(reg::MODE, next_mode)?;

            let cfg = self.read_reg(reg::CONFIG)?;
            self.write_reg(reg::CONFIG, cfg | reg::CONFIG_SLEEP)
        } else {
            let cfg = self.read_reg(reg::CONFIG)?;
            self.write_reg(reg::CONFIG, cfg & !reg::CONFIG_SLEEP)?;

            let mode = self.read_reg(reg::MODE)?;
            let next_mode = mode & !(reg::MODE_EN_SLEEP | reg::MODE_QUICK_START);
            self.write_reg(reg::MODE, next_mode)
        }
    }

    /// Updates the temperature-compensation `RCOMP` byte (`CONFIG[15:8]`), preserving `CONFIG[7:0]`.
    pub fn set_rcomp(&mut self, rcomp: u8) -> Result<()> {
        let cfg = self.read_reg(reg::CONFIG)?;
        let next = ((rcomp as u16) << 8) | (cfg & 0x00FF);
        self.write_reg(reg::CONFIG, next)
    }

    /// Sets the low-SOC empty alert threshold (`pct` in `1..=32%`), encoded as `32 - pct` in
    /// `CONFIG[4:0]` (`ATHD`).
    ///
    /// Returns `INVALID_ARGUMENT` if `pct` is outside `1..=32`.
    pub fn set_soc_alert_threshold_pct(&mut self, pct: u8) -> Result<()> {
        let athd = encode_soc_alert_threshold(pct)?;
        let cfg = self.read_reg(reg::CONFIG)?;
        let next = (cfg & !reg::CONFIG_ATHD_MASK) | (athd & reg::CONFIG_ATHD_MASK);
        self.write_reg(reg::CONFIG, next)
    }

    /// Sets the low and high voltage alert thresholds (`VALRT`, `0x14`) in millivolts.
    ///
    /// Validates `min_mv <= max_mv` and `max_mv <= 5_100` (MAX17048, `20 mV/LSB`) or
    /// `max_mv <= 10_200` (MAX17049, `40 mV/LSB`), returning `INVALID_ARGUMENT` otherwise.
    pub fn set_voltage_alerts_mv(&mut self, min_mv: u16, max_mv: u16) -> Result<()> {
        let word = encode_voltage_alerts(min_mv, max_mv, self.model)?;
        self.write_reg(reg::VALRT, word)
    }

    /// Reads the alert flags from the high byte of `STATUS` (`0x1A`).
    pub fn read_status(&mut self) -> Result<AlertStatus> {
        let raw = self.read_reg(reg::STATUS)?;
        Ok(AlertStatus((raw >> 8) as u8))
    }

    /// Clears the alert flags selected by `mask` in `STATUS` MSB (preserving `EnVr` bit 6)
    /// and clears the latched `CONFIG.ALRT` bit (bit 5).
    pub fn clear_status(&mut self, mask: u8) -> Result<()> {
        let clear_bits = (mask & reg::STATUS_ALERT_MASK) as u16;
        let status = self.read_reg(reg::STATUS)?;
        let next_status = status & !(clear_bits << 8);
        self.write_reg(reg::STATUS, next_status)?;

        let cfg = self.read_reg(reg::CONFIG)?;
        self.write_reg(reg::CONFIG, cfg & !reg::CONFIG_ALRT)
    }

    fn read_reg(&mut self, reg_addr: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg_addr], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write_reg(&mut self, reg_addr: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.address, &[reg_addr, hi, lo])
            .map_err(i2c_status)
    }
}

impl<I: I2c> BatteryGauge for Max17048<I> {
    fn read_battery_fixed(&mut self) -> Result<BatterySample> {
        Max17048::read_battery_fixed(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Max17048<I> {
    /// Async twin of [`read_version`](Self::read_version).
    pub async fn read_version_async(&mut self) -> Result<u16> {
        self.read_reg_async(reg::VERSION).await
    }

    /// Async twin of [`read_vcell_mv`](Self::read_vcell_mv).
    pub async fn read_vcell_mv_async(&mut self) -> Result<u16> {
        let raw = self.read_reg_async(reg::VCELL).await?;
        Ok(raw_vcell_to_mv(raw, self.model))
    }

    /// Async twin of [`read_soc_centipct`](Self::read_soc_centipct).
    pub async fn read_soc_centipct_async(&mut self) -> Result<u16> {
        let raw = self.read_reg_async(reg::SOC).await?;
        Ok(raw_soc_to_centipct(raw))
    }

    /// Async twin of [`read_charge_rate_centipct_per_hr`](Self::read_charge_rate_centipct_per_hr).
    pub async fn read_charge_rate_centipct_per_hr_async(&mut self) -> Result<i32> {
        let raw = self.read_reg_async(reg::CRATE).await? as i16;
        Ok(raw_crate_to_centipct_per_hr(raw))
    }

    /// Async twin of [`read_battery_fixed`](Self::read_battery_fixed).
    pub async fn read_battery_fixed_async(&mut self) -> Result<BatterySample> {
        let voltage_mv = self.read_vcell_mv_async().await?;
        let soc_centipct = self.read_soc_centipct_async().await?;
        let charge_rate = self.read_charge_rate_centipct_per_hr_async().await?;
        Ok(BatterySample {
            voltage_mv,
            soc_centipct,
            charge_rate_centipct_per_hr: Some(charge_rate),
        })
    }

    /// Async twin of [`quick_start`](Self::quick_start).
    pub async fn quick_start_async(&mut self) -> Result<()> {
        let mode = self.read_reg_async(reg::MODE).await?;
        let next = (mode & reg::MODE_EN_SLEEP) | reg::MODE_QUICK_START;
        self.write_reg_async(reg::MODE, next).await
    }

    /// Async twin of [`reset`](Self::reset).
    pub async fn reset_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CMD, POR_COMMAND).await
    }

    /// Async twin of [`set_sleep`](Self::set_sleep).
    pub async fn set_sleep_async(&mut self, enable: bool) -> Result<()> {
        if enable {
            let mode = self.read_reg_async(reg::MODE).await?;
            let next_mode = (mode & !reg::MODE_QUICK_START) | reg::MODE_EN_SLEEP;
            self.write_reg_async(reg::MODE, next_mode).await?;

            let cfg = self.read_reg_async(reg::CONFIG).await?;
            self.write_reg_async(reg::CONFIG, cfg | reg::CONFIG_SLEEP)
                .await
        } else {
            let cfg = self.read_reg_async(reg::CONFIG).await?;
            self.write_reg_async(reg::CONFIG, cfg & !reg::CONFIG_SLEEP)
                .await?;

            let mode = self.read_reg_async(reg::MODE).await?;
            let next_mode = mode & !(reg::MODE_EN_SLEEP | reg::MODE_QUICK_START);
            self.write_reg_async(reg::MODE, next_mode).await
        }
    }

    /// Async twin of [`set_rcomp`](Self::set_rcomp).
    pub async fn set_rcomp_async(&mut self, rcomp: u8) -> Result<()> {
        let cfg = self.read_reg_async(reg::CONFIG).await?;
        let next = ((rcomp as u16) << 8) | (cfg & 0x00FF);
        self.write_reg_async(reg::CONFIG, next).await
    }

    /// Async twin of [`set_soc_alert_threshold_pct`](Self::set_soc_alert_threshold_pct).
    pub async fn set_soc_alert_threshold_pct_async(&mut self, pct: u8) -> Result<()> {
        let athd = encode_soc_alert_threshold(pct)?;
        let cfg = self.read_reg_async(reg::CONFIG).await?;
        let next = (cfg & !reg::CONFIG_ATHD_MASK) | (athd & reg::CONFIG_ATHD_MASK);
        self.write_reg_async(reg::CONFIG, next).await
    }

    /// Async twin of [`set_voltage_alerts_mv`](Self::set_voltage_alerts_mv).
    pub async fn set_voltage_alerts_mv_async(&mut self, min_mv: u16, max_mv: u16) -> Result<()> {
        let word = encode_voltage_alerts(min_mv, max_mv, self.model)?;
        self.write_reg_async(reg::VALRT, word).await
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<AlertStatus> {
        let raw = self.read_reg_async(reg::STATUS).await?;
        Ok(AlertStatus((raw >> 8) as u8))
    }

    /// Async twin of [`clear_status`](Self::clear_status).
    pub async fn clear_status_async(&mut self, mask: u8) -> Result<()> {
        let clear_bits = (mask & reg::STATUS_ALERT_MASK) as u16;
        let status = self.read_reg_async(reg::STATUS).await?;
        let next_status = status & !(clear_bits << 8);
        self.write_reg_async(reg::STATUS, next_status).await?;

        let cfg = self.read_reg_async(reg::CONFIG).await?;
        self.write_reg_async(reg::CONFIG, cfg & !reg::CONFIG_ALRT)
            .await
    }

    async fn read_reg_async(&mut self, reg_addr: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg_addr], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    async fn write_reg_async(&mut self, reg_addr: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.address, &[reg_addr, hi, lo])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBatteryGauge for Max17048<I> {
    async fn read_battery_fixed_async(&mut self) -> Result<BatterySample> {
        Max17048::read_battery_fixed_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcell_conversion_matches_datasheet_1s_and_2s() {
        assert_eq!(raw_vcell_to_mv(0, ChipModel::Max17048), 0);
        assert_eq!(raw_vcell_to_mv(0, ChipModel::Max17049), 0);

        // 3.700 V on MAX17048 -> 3700 * 64 / 5 = 47_360 (0xB900)
        assert_eq!(raw_vcell_to_mv(47_360, ChipModel::Max17048), 3_700);
        // 4.200 V on MAX17048 -> 4200 * 64 / 5 = 53_760 (0xD200)
        assert_eq!(raw_vcell_to_mv(53_760, ChipModel::Max17048), 4_200);
        // Full-scale u16::MAX -> ~5.120 V on MAX17048, ~10.240 V on MAX17049
        assert_eq!(raw_vcell_to_mv(u16::MAX, ChipModel::Max17048), 5_120);
        assert_eq!(raw_vcell_to_mv(u16::MAX, ChipModel::Max17049), 10_240);

        // 7.400 V and 8.400 V on MAX17049 (2-cell)
        assert_eq!(raw_vcell_to_mv(47_360, ChipModel::Max17049), 7_400);
        assert_eq!(raw_vcell_to_mv(53_760, ChipModel::Max17049), 8_400);
    }

    #[test]
    fn soc_conversion_rounds_and_clamps_to_10000() {
        assert_eq!(raw_soc_to_centipct(0x0000), 0);
        // 0x5580 = 85.50% (85 * 256 + 128)
        assert_eq!(raw_soc_to_centipct(0x5580), 8_550);
        // 0x6400 = 100.00%
        assert_eq!(raw_soc_to_centipct(0x6400), 10_000);
        // Values above 100% clamp cleanly to 10_000
        assert_eq!(raw_soc_to_centipct(0x6500), 10_000);
        assert_eq!(raw_soc_to_centipct(u16::MAX), 10_000);
        // Fractional rounding: 1/256 % = 0.390625 centipct -> rounds to 0; 2/256 % = 0.78125 -> 1
        assert_eq!(raw_soc_to_centipct(0x0001), 0);
        assert_eq!(raw_soc_to_centipct(0x0002), 1);
    }

    #[test]
    fn crate_conversion_handles_positive_negative_and_extremes() {
        assert_eq!(raw_crate_to_centipct_per_hr(0), 0);
        assert_eq!(raw_crate_to_centipct_per_hr(1), 21);
        assert_eq!(raw_crate_to_centipct_per_hr(-1), -21);
        assert_eq!(raw_crate_to_centipct_per_hr(50), 1_040);
        assert_eq!(raw_crate_to_centipct_per_hr(-100), -2_080);
        assert_eq!(raw_crate_to_centipct_per_hr(i16::MAX), 681_554);
        assert_eq!(raw_crate_to_centipct_per_hr(i16::MIN), -681_574);
    }

    #[test]
    fn alert_status_bit_decoders_match_datasheet() {
        let none = AlertStatus(0x00);
        assert!(!none.any_alert());
        assert!(!none.reset_indicator());
        assert!(!none.voltage_high());
        assert!(!none.voltage_low());
        assert!(!none.voltage_reset());
        assert!(!none.soc_low());
        assert!(!none.soc_change());

        // EnVr (bit 6) and reserved bit 7 are not alert flags
        assert!(!AlertStatus(0xC0).any_alert());

        assert!(AlertStatus(1 << 0).reset_indicator());
        assert!(AlertStatus(1 << 1).voltage_high());
        assert!(AlertStatus(1 << 2).voltage_low());
        assert!(AlertStatus(1 << 3).voltage_reset());
        assert!(AlertStatus(1 << 4).soc_low());
        assert!(AlertStatus(1 << 5).soc_change());

        for bit in 0..6 {
            assert!(AlertStatus(1 << bit).any_alert());
        }
    }

    #[test]
    fn threshold_encoders_validate_ranges() {
        assert_eq!(encode_soc_alert_threshold(0), Err(Status::INVALID_ARGUMENT));
        assert_eq!(encode_soc_alert_threshold(1), Ok(31));
        assert_eq!(encode_soc_alert_threshold(4), Ok(28));
        assert_eq!(encode_soc_alert_threshold(32), Ok(0));
        assert_eq!(
            encode_soc_alert_threshold(33),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(
            encode_voltage_alerts(0, 5_100, ChipModel::Max17048),
            Ok(0x00FF)
        );
        assert_eq!(
            encode_voltage_alerts(3_200, 4_200, ChipModel::Max17048),
            Ok(0xA0D2)
        );
        assert_eq!(
            encode_voltage_alerts(4_200, 3_200, ChipModel::Max17048),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            encode_voltage_alerts(0, 5_101, ChipModel::Max17048),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(
            encode_voltage_alerts(0, 10_200, ChipModel::Max17049),
            Ok(0x00FF)
        );
        assert_eq!(
            encode_voltage_alerts(6_400, 8_400, ChipModel::Max17049),
            Ok(0xA0D2)
        );
        assert_eq!(
            encode_voltage_alerts(0, 10_201, ChipModel::Max17049),
            Err(Status::INVALID_ARGUMENT)
        );
    }
}
