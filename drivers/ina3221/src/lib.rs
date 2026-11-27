//! Generic, board-agnostic Texas Instruments INA3221 three-channel high-side I2C current and
//! bus-voltage monitor driver (`0x40..=0x43`, 16-bit big-endian registers).
//!
//! Status: `untested on board`.
//!
//! Converts signed 13-bit shunt-voltage registers (`40 uV/LSB` in bits `[15:3]`), 13-bit
//! bus-voltage registers (`8 mV/LSB` in bits `[15:3]`), and the 15-bit shunt-voltage summation
//! register (`40 uV/LSB` in bits `[15:1]`) into integer microvolts, millivolts, milliamperes,
//! and milliwatts using pure 32-bit arithmetic. Zero floating-point operations, zero 64-bit
//! divisions, and zero steady-state allocations.
//!
//! Implements [`PowerMonitor`] (and [`AsyncPowerMonitor`] under `feature = "async"`) both on
//! [`Ina3221`] (reading its configured default channel) and on [`ChannelMonitor`] (returned by
//! [`Ina3221::channel`] for reading any specific rail polymorphically).
//!
//! Register pointers (`0x00..=0x11`, `0xFE`, `0xFF`), 16-bit big-endian layout, `CONFIGURATION`
//! bitfields (reset default `0x7127`), `MASK_ENABLE` flags, shunt/bus LSB weights, and ID
//! constants (`0x5449` / `0x3220`) follow the Texas Instruments INA3221 Datasheet (SBOS576B).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_power::AsyncPowerMonitor;
pub use lemnos_contract_power::{PowerMonitor, PowerSample};
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address when `A0` is tied to `GND` (default).
pub const ADDR_GND: u8 = 0x40;
/// 7-bit I2C address when `A0` is tied to `VS`.
pub const ADDR_VS: u8 = 0x41;
/// 7-bit I2C address when `A0` is tied to `SDA`.
pub const ADDR_SDA: u8 = 0x42;
/// 7-bit I2C address when `A0` is tied to `SCL`.
pub const ADDR_SCL: u8 = 0x43;
/// Default 7-bit I2C address (`ADDR_GND` = `0x40`).
pub const DEFAULT_ADDRESS: u8 = ADDR_GND;

/// Expected `MANUFACTURER_ID` register (`0xFE`) value: ASCII `"TI"` (`0x5449`).
pub const MANUFACTURER_ID: u16 = 0x5449;
/// Expected `DIE_ID` register (`0xFF`) value (`0x3220`).
pub const DIE_ID: u16 = 0x3220;

/// Shunt-voltage register resolution in microvolts per LSB (`40 uV/LSB`).
pub const SHUNT_LSB_UV: i32 = 40;
/// Bus-voltage register resolution in millivolts per LSB (`8 mV/LSB`).
pub const BUS_LSB_MV: u32 = 8;
/// Minimum representable shunt voltage in microvolts (`-4096 * 40 uV = -163_840 uV`).
pub const SHUNT_MIN_UV: i32 = -163_840;
/// Maximum representable shunt voltage in microvolts (`4095 * 40 uV = 163_800 uV`).
pub const SHUNT_MAX_UV: i32 = 163_800;

/// Default shunt resistance per channel in milliohms (`100 mOhm` = `0.1 Ohm`).
const DEFAULT_SHUNT_MOHM: u32 = 100;

/// INA3221 8-bit register pointers and 16-bit register bit masks (TI SBOS576B).
pub mod reg {
    /// Configuration register (`0x00`, reset default `0x7127`).
    pub const CONFIGURATION: u8 = 0x00;
    /// Channel 1 shunt-voltage register (`0x01`, signed 13-bit in `[15:3]`, `40 uV/LSB`).
    pub const CH1_SHUNT_V: u8 = 0x01;
    /// Channel 1 bus-voltage register (`0x02`, signed 13-bit in `[15:3]`, `8 mV/LSB`).
    pub const CH1_BUS_V: u8 = 0x02;
    /// Channel 2 shunt-voltage register (`0x03`, signed 13-bit in `[15:3]`, `40 uV/LSB`).
    pub const CH2_SHUNT_V: u8 = 0x03;
    /// Channel 2 bus-voltage register (`0x04`, signed 13-bit in `[15:3]`, `8 mV/LSB`).
    pub const CH2_BUS_V: u8 = 0x04;
    /// Channel 3 shunt-voltage register (`0x05`, signed 13-bit in `[15:3]`, `40 uV/LSB`).
    pub const CH3_SHUNT_V: u8 = 0x05;
    /// Channel 3 bus-voltage register (`0x06`, signed 13-bit in `[15:3]`, `8 mV/LSB`).
    pub const CH3_BUS_V: u8 = 0x06;
    /// Channel 1 critical-alert shunt limit (`0x07`, `40 uV/LSB` in `[15:3]`).
    pub const CH1_CRIT_LIMIT: u8 = 0x07;
    /// Channel 1 warning-alert shunt limit (`0x08`, `40 uV/LSB` in `[15:3]`).
    pub const CH1_WARN_LIMIT: u8 = 0x08;
    /// Channel 2 critical-alert shunt limit (`0x09`, `40 uV/LSB` in `[15:3]`).
    pub const CH2_CRIT_LIMIT: u8 = 0x09;
    /// Channel 2 warning-alert shunt limit (`0x0A`, `40 uV/LSB` in `[15:3]`).
    pub const CH2_WARN_LIMIT: u8 = 0x0A;
    /// Channel 3 critical-alert shunt limit (`0x0B`, `40 uV/LSB` in `[15:3]`).
    pub const CH3_CRIT_LIMIT: u8 = 0x0B;
    /// Channel 3 warning-alert shunt limit (`0x0C`, `40 uV/LSB` in `[15:3]`).
    pub const CH3_WARN_LIMIT: u8 = 0x0C;
    /// Shunt-voltage sum register (`0x0D`, signed 15-bit in `[15:1]`, `40 uV/LSB`).
    pub const SHUNT_V_SUM: u8 = 0x0D;
    /// Shunt-voltage sum limit register (`0x0E`, signed 15-bit in `[15:1]`, `40 uV/LSB`).
    pub const SHUNT_V_SUM_LIMIT: u8 = 0x0E;
    /// Mask/Enable status and alert latch register (`0x0F`).
    pub const MASK_ENABLE: u8 = 0x0F;
    /// Power-valid upper bus-voltage limit register (`0x10`, `8 mV/LSB` in `[15:3]`).
    pub const POWER_VALID_UPPER: u8 = 0x10;
    /// Power-valid lower bus-voltage limit register (`0x11`, `8 mV/LSB` in `[15:3]`).
    pub const POWER_VALID_LOWER: u8 = 0x11;
    /// Manufacturer ID register (`0xFE`, reads `0x5449`).
    pub const MANUFACTURER_ID: u8 = 0xFE;
    /// Die ID register (`0xFF`, reads `0x3220`).
    pub const DIE_ID: u8 = 0xFF;

    /// `CONFIGURATION` bit 15: write `1` to reset all registers to power-on defaults.
    pub const CFG_RST: u16 = 0x8000;
    /// `CONFIGURATION` bit 14: enable Channel 1 conversions.
    pub const CFG_CH1_EN: u16 = 0x4000;
    /// `CONFIGURATION` bit 13: enable Channel 2 conversions.
    pub const CFG_CH2_EN: u16 = 0x2000;
    /// `CONFIGURATION` bit 12: enable Channel 3 conversions.
    pub const CFG_CH3_EN: u16 = 0x1000;

    /// `MASK_ENABLE` bit 11: warning-alert latch enable (`WEN`).
    pub const MASK_WEN: u16 = 0x0800;
    /// `MASK_ENABLE` bit 10: critical-alert latch enable (`CEN`).
    pub const MASK_CEN: u16 = 0x0400;
    /// `MASK_ENABLE` bit 9: Channel 1 critical-alert flag (`CF1`).
    pub const MASK_CF1: u16 = 0x0200;
    /// `MASK_ENABLE` bit 8: Channel 2 critical-alert flag (`CF2`).
    pub const MASK_CF2: u16 = 0x0100;
    /// `MASK_ENABLE` bit 7: Channel 3 critical-alert flag (`CF3`).
    pub const MASK_CF3: u16 = 0x0080;
    /// `MASK_ENABLE` bit 6: summation-alert flag (`SF`).
    pub const MASK_SF: u16 = 0x0040;
    /// `MASK_ENABLE` bit 5: Channel 1 warning-alert flag (`WF1`).
    pub const MASK_WF1: u16 = 0x0020;
    /// `MASK_ENABLE` bit 4: Channel 2 warning-alert flag (`WF2`).
    pub const MASK_WF2: u16 = 0x0010;
    /// `MASK_ENABLE` bit 3: Channel 3 warning-alert flag (`WF3`).
    pub const MASK_WF3: u16 = 0x0008;
    /// `MASK_ENABLE` bit 2: power-valid flag (`PVF`).
    pub const MASK_PVF: u16 = 0x0004;
    /// `MASK_ENABLE` bit 1: timing-control alert flag (`TCF`).
    pub const MASK_TCF: u16 = 0x0002;
    /// `MASK_ENABLE` bit 0: conversion-ready flag (`CVRF`).
    pub const MASK_CVRF: u16 = 0x0001;
}

/// INA3221 measurement channel (`Ch1`, `Ch2`, or `Ch3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Channel {
    /// Channel 1 (register pair `0x01` / `0x02`).
    #[default]
    Ch1 = 0,
    /// Channel 2 (register pair `0x03` / `0x04`).
    Ch2 = 1,
    /// Channel 3 (register pair `0x05` / `0x06`).
    Ch3 = 2,
}

impl Channel {
    /// Returns the zero-based array index (`0`, `1`, or `2`).
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Returns the shunt-voltage register pointer for this channel.
    pub const fn shunt_reg(self) -> u8 {
        match self {
            Channel::Ch1 => reg::CH1_SHUNT_V,
            Channel::Ch2 => reg::CH2_SHUNT_V,
            Channel::Ch3 => reg::CH3_SHUNT_V,
        }
    }

    /// Returns the bus-voltage register pointer for this channel.
    pub const fn bus_reg(self) -> u8 {
        match self {
            Channel::Ch1 => reg::CH1_BUS_V,
            Channel::Ch2 => reg::CH2_BUS_V,
            Channel::Ch3 => reg::CH3_BUS_V,
        }
    }

    /// Returns the critical-alert limit register pointer for this channel.
    pub const fn crit_limit_reg(self) -> u8 {
        match self {
            Channel::Ch1 => reg::CH1_CRIT_LIMIT,
            Channel::Ch2 => reg::CH2_CRIT_LIMIT,
            Channel::Ch3 => reg::CH3_CRIT_LIMIT,
        }
    }

    /// Returns the warning-alert limit register pointer for this channel.
    pub const fn warn_limit_reg(self) -> u8 {
        match self {
            Channel::Ch1 => reg::CH1_WARN_LIMIT,
            Channel::Ch2 => reg::CH2_WARN_LIMIT,
            Channel::Ch3 => reg::CH3_WARN_LIMIT,
        }
    }
}

/// Hardware sample averaging count (`CONFIGURATION[11:9]`, `AVG[2:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Averaging {
    /// 1 sample (no averaging, power-on default).
    #[default]
    Samples1 = 0,
    /// 4 averaged samples.
    Samples4 = 1,
    /// 16 averaged samples.
    Samples16 = 2,
    /// 64 averaged samples.
    Samples64 = 3,
    /// 128 averaged samples.
    Samples128 = 4,
    /// 256 averaged samples.
    Samples256 = 5,
    /// 512 averaged samples.
    Samples512 = 6,
    /// 1024 averaged samples.
    Samples1024 = 7,
}

/// ADC conversion time for bus (`VBUS_CT[2:0]`) or shunt (`VSH_CT[2:0]`) measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ConversionTime {
    /// 140 us conversion time.
    Us140 = 0,
    /// 204 us conversion time.
    Us204 = 1,
    /// 332 us conversion time.
    Us332 = 2,
    /// 588 us conversion time.
    Us588 = 3,
    /// 1100 us (1.1 ms) conversion time (power-on default).
    #[default]
    Us1100 = 4,
    /// 2116 us (2.116 ms) conversion time.
    Us2116 = 5,
    /// 4156 us (4.156 ms) conversion time.
    Us4156 = 6,
    /// 8244 us (8.244 ms) conversion time.
    Us8244 = 7,
}

/// Operating mode (`CONFIGURATION[2:0]`, `MODE[2:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OperatingMode {
    /// Power-down (`0b000`).
    PowerDown = 0,
    /// Shunt voltage, single-shot triggered (`0b001`).
    ShuntTriggered = 1,
    /// Bus voltage, single-shot triggered (`0b010`).
    BusTriggered = 2,
    /// Shunt and bus voltage, single-shot triggered (`0b011`).
    ShuntAndBusTriggered = 3,
    /// Power-down alternate encoding (`0b100`).
    PowerDownAlt = 4,
    /// Shunt voltage, continuous (`0b101`).
    ShuntContinuous = 5,
    /// Bus voltage, continuous (`0b110`).
    BusContinuous = 6,
    /// Shunt and bus voltage, continuous (`0b111`, power-on default).
    #[default]
    ShuntAndBusContinuous = 7,
}

/// Configuration register settings for [`Ina3221::init`] and [`Ina3221::write_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Config {
    /// Per-channel enable flags (`[Ch1, Ch2, Ch3]`).
    pub ch_enable: [bool; 3],
    /// Hardware sample averaging count (`AVG[2:0]`).
    pub averaging: Averaging,
    /// Bus-voltage ADC conversion time (`VBUS_CT[2:0]`).
    pub bus_ct: ConversionTime,
    /// Shunt-voltage ADC conversion time (`VSH_CT[2:0]`).
    pub shunt_ct: ConversionTime,
    /// ADC operating mode (`MODE[2:0]`).
    pub mode: OperatingMode,
}

impl Config {
    /// Creates the power-on default configuration (all 3 channels enabled, 1 sample, 1100 us
    /// bus/shunt conversion times, continuous shunt and bus mode -> `0x7127`).
    pub const fn new() -> Self {
        Self {
            ch_enable: [true, true, true],
            averaging: Averaging::Samples1,
            bus_ct: ConversionTime::Us1100,
            shunt_ct: ConversionTime::Us1100,
            mode: OperatingMode::ShuntAndBusContinuous,
        }
    }

    /// Sets all three channel enable flags at once.
    pub const fn with_channels(mut self, ch_enable: [bool; 3]) -> Self {
        self.ch_enable = ch_enable;
        self
    }

    /// Sets a single channel's enable flag.
    pub const fn with_channel_enabled(mut self, ch: Channel, enabled: bool) -> Self {
        self.ch_enable[ch.index()] = enabled;
        self
    }

    /// Sets the hardware sample averaging count.
    pub const fn with_averaging(mut self, averaging: Averaging) -> Self {
        self.averaging = averaging;
        self
    }

    /// Sets the bus-voltage conversion time.
    pub const fn with_bus_ct(mut self, bus_ct: ConversionTime) -> Self {
        self.bus_ct = bus_ct;
        self
    }

    /// Sets the shunt-voltage conversion time.
    pub const fn with_shunt_ct(mut self, shunt_ct: ConversionTime) -> Self {
        self.shunt_ct = shunt_ct;
        self
    }

    /// Sets the operating mode.
    pub const fn with_mode(mut self, mode: OperatingMode) -> Self {
        self.mode = mode;
        self
    }

    /// Encodes this configuration into the 16-bit `CONFIGURATION` register word (`0x00`).
    pub const fn encode(self) -> u16 {
        let ch1 = if self.ch_enable[0] {
            reg::CFG_CH1_EN
        } else {
            0
        };
        let ch2 = if self.ch_enable[1] {
            reg::CFG_CH2_EN
        } else {
            0
        };
        let ch3 = if self.ch_enable[2] {
            reg::CFG_CH3_EN
        } else {
            0
        };
        let avg = (self.averaging as u16) << 9;
        let bus_ct = (self.bus_ct as u16) << 6;
        let shunt_ct = (self.shunt_ct as u16) << 3;
        let mode = self.mode as u16;
        ch1 | ch2 | ch3 | avg | bus_ct | shunt_ct | mode
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// Decoded flags from the `MASK_ENABLE` register (`0x0F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MaskEnableStatus(pub u16);

impl MaskEnableStatus {
    /// Returns `true` if the critical-alert flag (`CF1`, `CF2`, or `CF3`) is set for `ch`.
    pub const fn crit_alert(self, ch: Channel) -> bool {
        let mask = match ch {
            Channel::Ch1 => reg::MASK_CF1,
            Channel::Ch2 => reg::MASK_CF2,
            Channel::Ch3 => reg::MASK_CF3,
        };
        (self.0 & mask) != 0
    }

    /// Returns `true` if the warning-alert flag (`WF1`, `WF2`, or `WF3`) is set for `ch`.
    pub const fn warn_alert(self, ch: Channel) -> bool {
        let mask = match ch {
            Channel::Ch1 => reg::MASK_WF1,
            Channel::Ch2 => reg::MASK_WF2,
            Channel::Ch3 => reg::MASK_WF3,
        };
        (self.0 & mask) != 0
    }

    /// Returns `true` if the shunt-voltage summation alert flag (`SF`, bit 6) is set.
    pub const fn summation_alert(self) -> bool {
        (self.0 & reg::MASK_SF) != 0
    }

    /// Returns `true` if the power-valid flag (`PVF`, bit 2) is set.
    pub const fn power_valid(self) -> bool {
        (self.0 & reg::MASK_PVF) != 0
    }

    /// Returns `true` if the timing-control alert flag (`TCF`, bit 1) is set.
    pub const fn timing_control_alert(self) -> bool {
        (self.0 & reg::MASK_TCF) != 0
    }

    /// Returns `true` if the conversion-ready flag (`CVRF`, bit 0) is set.
    pub const fn conversion_ready(self) -> bool {
        (self.0 & reg::MASK_CVRF) != 0
    }
}

/// Converts a raw 16-bit channel shunt-voltage register value to signed microvolts (`uV`).
///
/// The INA3221 stores a 13-bit signed two's-complement value in bits `[15:3]` at `40 uV/LSB`
/// (SBOS576B Table 7). Lower reserved bits `[2:0]` are ignored.
pub const fn raw_shunt_to_uv(raw: u16) -> i32 {
    (((raw as i16) >> 3) as i32) * SHUNT_LSB_UV
}

/// Converts a signed shunt voltage in microvolts (`uV`) to a packed 16-bit INA3221 register word
/// (`40 uV/LSB` in bits `[15:3]`), rounded half away from zero.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if `uv` is outside [`SHUNT_MIN_UV`]..=[`SHUNT_MAX_UV`].
pub const fn uv_to_shunt_raw(uv: i32) -> Result<u16> {
    if uv < SHUNT_MIN_UV || uv > SHUNT_MAX_UV {
        return Err(Status::INVALID_ARGUMENT);
    }
    let ticks = if uv >= 0 {
        (uv + (SHUNT_LSB_UV / 2)) / SHUNT_LSB_UV
    } else {
        (uv - (SHUNT_LSB_UV / 2)) / SHUNT_LSB_UV
    };
    Ok(((ticks as i16) << 3) as u16)
}

/// Converts a raw 16-bit `SHUNT_V_SUM` (`0x0D`) register value to signed microvolts (`uV`).
///
/// Per SBOS576B Table 17, `SHUNT_V_SUM` holds a 15-bit signed two's-complement value in bits
/// `[15:1]` at `40 uV/LSB`. Bit 0 is reserved and ignored.
pub const fn raw_shunt_sum_to_uv(raw: u16) -> i32 {
    (((raw as i16) >> 1) as i32) * SHUNT_LSB_UV
}

/// Converts a raw 16-bit bus-voltage register value to millivolts (`mV`).
///
/// The INA3221 stores a 13-bit signed value in bits `[15:3]` at `8 mV/LSB` (SBOS576B Table 8).
/// Negative codes clamp to `0 mV`.
pub const fn raw_bus_to_mv(raw: u16) -> u32 {
    let ticks = (raw as i16) >> 3;
    if ticks <= 0 {
        0
    } else {
        (ticks as u32) * BUS_LSB_MV
    }
}

/// Computes signed rail current in milliamperes (`mA`) from `shunt_uv` (`uV`) and `shunt_mohm`
/// (`mOhm`), rounded half away from zero using pure 32-bit integer arithmetic.
///
/// Since `1 uV / 1 mOhm = 1 mA`, no extra scaling factor is needed. Returns `0` if
/// `shunt_mohm == 0`.
pub const fn shunt_uv_to_current_ma(shunt_uv: i32, shunt_mohm: u32) -> i32 {
    if shunt_mohm == 0 {
        return 0;
    }
    let abs_uv = shunt_uv.unsigned_abs();
    let q = abs_uv / shunt_mohm;
    let r = abs_uv % shunt_mohm;
    // Half away from zero: 2 * r >= shunt_mohm without overflowing u32.
    let rounded = if r >= shunt_mohm - r { q + 1 } else { q };
    if shunt_uv < 0 {
        if rounded > (i32::MAX as u32) {
            i32::MIN
        } else {
            -(rounded as i32)
        }
    } else if rounded > (i32::MAX as u32) {
        i32::MAX
    } else {
        rounded as i32
    }
}

/// Computes unsigned rail power in milliwatts (`mW`) from `bus_mv` (`mV`) and `current_ma` (`mA`),
/// rounded half away from zero using pure 32-bit integer arithmetic (zero overflow, zero 64-bit
/// division).
pub const fn compute_power_mw(bus_mv: u32, current_ma: i32) -> u32 {
    let abs_ma = current_ma.unsigned_abs();
    let q = abs_ma / 1_000;
    let r = abs_ma % 1_000;
    let bq = bus_mv / 1_000;
    let br = bus_mv % 1_000;
    q.saturating_mul(bus_mv)
        .saturating_add(r.saturating_mul(bq))
        .saturating_add((r * br + 500) / 1_000)
}

/// Generic Texas Instruments INA3221 three-channel I2C power-monitor driver.
#[derive(Debug)]
pub struct Ina3221<I> {
    bus: I,
    address: u8,
    shunt_mohm: [u32; 3],
    default_channel: Channel,
}

impl<I> Ina3221<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` with per-channel shunt resistances
    /// (`[Ch1, Ch2, Ch3]` in milliohms) without touching hardware yet.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is outside `0x40..=0x43`
    /// ([`ADDR_GND`]..=[`ADDR_SCL`]) or if any shunt resistance is `0`.
    pub fn new(bus: I, address: u8, shunt_mohm: [u32; 3]) -> Result<Self> {
        if !(ADDR_GND..=ADDR_SCL).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        if shunt_mohm[0] == 0 || shunt_mohm[1] == 0 || shunt_mohm[2] == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            shunt_mohm,
            default_channel: Channel::Ch1,
        })
    }

    /// Creates a new driver at [`DEFAULT_ADDRESS`] (`0x40`) with `100 mOhm` (`0.1 Ohm`) shunts
    /// on all three channels and [`Channel::Ch1`] as default channel.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            shunt_mohm: [DEFAULT_SHUNT_MOHM; 3],
            default_channel: Channel::Ch1,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the configured shunt resistance in milliohms for `ch`.
    pub const fn shunt_mohm(&self, ch: Channel) -> u32 {
        self.shunt_mohm[ch.index()]
    }

    /// Updates the shunt resistance in milliohms for `ch`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `mohm == 0`.
    pub fn set_shunt_mohm(&mut self, ch: Channel, mohm: u32) -> Result<()> {
        if mohm == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.shunt_mohm[ch.index()] = mohm;
        Ok(())
    }

    /// Returns the channel read by [`PowerMonitor::read_power`] (and
    /// [`AsyncPowerMonitor::read_power_async`]) on this driver.
    pub const fn default_channel(&self) -> Channel {
        self.default_channel
    }

    /// Sets the channel read by [`PowerMonitor::read_power`] (and
    /// [`AsyncPowerMonitor::read_power_async`]) on this driver.
    pub fn set_default_channel(&mut self, ch: Channel) {
        self.default_channel = ch;
    }

    /// Returns a borrowed per-channel adapter implementing [`PowerMonitor`] (and
    /// [`AsyncPowerMonitor`] under `feature = "async"`) for `ch`.
    pub fn channel(&mut self, ch: Channel) -> ChannelMonitor<'_, I> {
        ChannelMonitor {
            driver: self,
            channel: ch,
        }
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

/// Borrowed single-channel view over an [`Ina3221`] that implements [`PowerMonitor`] (and
/// [`AsyncPowerMonitor`] under `feature = "async"`).
#[derive(Debug)]
pub struct ChannelMonitor<'a, I> {
    driver: &'a mut Ina3221<I>,
    channel: Channel,
}

impl<I> ChannelMonitor<'_, I> {
    /// Returns the INA3221 channel this view monitors.
    pub const fn channel(&self) -> Channel {
        self.channel
    }
}

impl<I: I2c> Ina3221<I> {
    /// Reads `MANUFACTURER_ID` (`0xFE`) and `DIE_ID` (`0xFF`) and verifies they match
    /// [`MANUFACTURER_ID`] (`0x5449`) and [`DIE_ID`] (`0x3220`).
    ///
    /// Returns `Err(Status::NO_DEVICE)` if either register does not match.
    pub fn probe(&mut self) -> Result<(u16, u16)> {
        let mfr = self.read_u16(reg::MANUFACTURER_ID)?;
        let die = self.read_u16(reg::DIE_ID)?;
        if mfr != MANUFACTURER_ID || die != DIE_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok((mfr, die))
    }

    /// Triggers a chip reset by writing [`reg::CFG_RST`] to `CONFIGURATION` (`0x00`).
    pub fn reset(&mut self) -> Result<()> {
        self.write_u16(reg::CONFIGURATION, reg::CFG_RST)
    }

    /// Probes the device IDs and writes `cfg` to `CONFIGURATION` (`0x00`).
    pub fn init(&mut self, cfg: Config) -> Result<()> {
        self.probe()?;
        self.write_config(cfg)
    }

    /// Writes `cfg` to `CONFIGURATION` (`0x00`).
    pub fn write_config(&mut self, cfg: Config) -> Result<()> {
        self.write_u16(reg::CONFIGURATION, cfg.encode())
    }

    /// Reads the raw 16-bit `CONFIGURATION` register (`0x00`).
    pub fn read_config_raw(&mut self) -> Result<u16> {
        self.read_u16(reg::CONFIGURATION)
    }

    /// Reads the shunt voltage on `ch` in signed microvolts (`uV`).
    pub fn read_shunt_uv(&mut self, ch: Channel) -> Result<i32> {
        Ok(raw_shunt_to_uv(self.read_u16(ch.shunt_reg())?))
    }

    /// Reads the bus voltage on `ch` in millivolts (`mV`).
    pub fn read_bus_mv(&mut self, ch: Channel) -> Result<u32> {
        Ok(raw_bus_to_mv(self.read_u16(ch.bus_reg())?))
    }

    /// Reads shunt and bus voltage on `ch` and computes a complete [`PowerSample`].
    pub fn read_channel_power(&mut self, ch: Channel) -> Result<PowerSample> {
        let shunt_uv = self.read_shunt_uv(ch)?;
        let bus_mv = self.read_bus_mv(ch)?;
        let current_ma = shunt_uv_to_current_ma(shunt_uv, self.shunt_mohm(ch));
        let power_mw = compute_power_mw(bus_mv, current_ma);
        Ok(PowerSample {
            bus_mv,
            shunt_uv,
            current_ma,
            power_mw,
        })
    }

    /// Programs the warning-alert shunt limit register for `ch` in microvolts (`uV`).
    ///
    /// Validates `uv` against [`SHUNT_MIN_UV`]..=[`SHUNT_MAX_UV`] before touching the bus.
    pub fn set_warning_limit_uv(&mut self, ch: Channel, uv: i32) -> Result<()> {
        let raw = uv_to_shunt_raw(uv)?;
        self.write_u16(ch.warn_limit_reg(), raw)
    }

    /// Programs the critical-alert shunt limit register for `ch` in microvolts (`uV`).
    ///
    /// Validates `uv` against [`SHUNT_MIN_UV`]..=[`SHUNT_MAX_UV`] before touching the bus.
    pub fn set_critical_limit_uv(&mut self, ch: Channel, uv: i32) -> Result<()> {
        let raw = uv_to_shunt_raw(uv)?;
        self.write_u16(ch.crit_limit_reg(), raw)
    }

    /// Reads the `MASK_ENABLE` register (`0x0F`) and returns its decoded [`MaskEnableStatus`].
    pub fn read_mask_enable(&mut self) -> Result<MaskEnableStatus> {
        Ok(MaskEnableStatus(self.read_u16(reg::MASK_ENABLE)?))
    }

    /// Writes `val` to the `MASK_ENABLE` register (`0x0F`).
    pub fn write_mask_enable(&mut self, val: u16) -> Result<()> {
        self.write_u16(reg::MASK_ENABLE, val)
    }

    /// Reads `SHUNT_V_SUM` (`0x0D`) in signed microvolts (`uV`).
    pub fn read_shunt_sum_uv(&mut self) -> Result<i32> {
        Ok(raw_shunt_sum_to_uv(self.read_u16(reg::SHUNT_V_SUM)?))
    }

    fn read_u16(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write_u16(&mut self, register: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.address, &[register, hi, lo])
            .map_err(i2c_status)
    }
}

impl<I: I2c> PowerMonitor for Ina3221<I> {
    fn read_power(&mut self) -> Result<PowerSample> {
        self.read_channel_power(self.default_channel)
    }
}

impl<I: I2c> PowerMonitor for ChannelMonitor<'_, I> {
    fn read_power(&mut self) -> Result<PowerSample> {
        self.driver.read_channel_power(self.channel)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ina3221<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<(u16, u16)> {
        let mfr = self.read_u16_async(reg::MANUFACTURER_ID).await?;
        let die = self.read_u16_async(reg::DIE_ID).await?;
        if mfr != MANUFACTURER_ID || die != DIE_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok((mfr, die))
    }

    /// Async twin of [`reset`](Self::reset).
    pub async fn reset_async(&mut self) -> Result<()> {
        self.write_u16_async(reg::CONFIGURATION, reg::CFG_RST).await
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, cfg: Config) -> Result<()> {
        self.probe_async().await?;
        self.write_config_async(cfg).await
    }

    /// Async twin of [`write_config`](Self::write_config).
    pub async fn write_config_async(&mut self, cfg: Config) -> Result<()> {
        self.write_u16_async(reg::CONFIGURATION, cfg.encode()).await
    }

    /// Async twin of [`read_config_raw`](Self::read_config_raw).
    pub async fn read_config_raw_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::CONFIGURATION).await
    }

    /// Async twin of [`read_shunt_uv`](Self::read_shunt_uv).
    pub async fn read_shunt_uv_async(&mut self, ch: Channel) -> Result<i32> {
        Ok(raw_shunt_to_uv(self.read_u16_async(ch.shunt_reg()).await?))
    }

    /// Async twin of [`read_bus_mv`](Self::read_bus_mv).
    pub async fn read_bus_mv_async(&mut self, ch: Channel) -> Result<u32> {
        Ok(raw_bus_to_mv(self.read_u16_async(ch.bus_reg()).await?))
    }

    /// Async twin of [`read_channel_power`](Self::read_channel_power).
    pub async fn read_channel_power_async(&mut self, ch: Channel) -> Result<PowerSample> {
        let shunt_uv = self.read_shunt_uv_async(ch).await?;
        let bus_mv = self.read_bus_mv_async(ch).await?;
        let current_ma = shunt_uv_to_current_ma(shunt_uv, self.shunt_mohm(ch));
        let power_mw = compute_power_mw(bus_mv, current_ma);
        Ok(PowerSample {
            bus_mv,
            shunt_uv,
            current_ma,
            power_mw,
        })
    }

    /// Async twin of [`set_warning_limit_uv`](Self::set_warning_limit_uv).
    pub async fn set_warning_limit_uv_async(&mut self, ch: Channel, uv: i32) -> Result<()> {
        let raw = uv_to_shunt_raw(uv)?;
        self.write_u16_async(ch.warn_limit_reg(), raw).await
    }

    /// Async twin of [`set_critical_limit_uv`](Self::set_critical_limit_uv).
    pub async fn set_critical_limit_uv_async(&mut self, ch: Channel, uv: i32) -> Result<()> {
        let raw = uv_to_shunt_raw(uv)?;
        self.write_u16_async(ch.crit_limit_reg(), raw).await
    }

    /// Async twin of [`read_mask_enable`](Self::read_mask_enable).
    pub async fn read_mask_enable_async(&mut self) -> Result<MaskEnableStatus> {
        Ok(MaskEnableStatus(
            self.read_u16_async(reg::MASK_ENABLE).await?,
        ))
    }

    /// Async twin of [`write_mask_enable`](Self::write_mask_enable).
    pub async fn write_mask_enable_async(&mut self, val: u16) -> Result<()> {
        self.write_u16_async(reg::MASK_ENABLE, val).await
    }

    /// Async twin of [`read_shunt_sum_uv`](Self::read_shunt_sum_uv).
    pub async fn read_shunt_sum_uv_async(&mut self) -> Result<i32> {
        Ok(raw_shunt_sum_to_uv(
            self.read_u16_async(reg::SHUNT_V_SUM).await?,
        ))
    }

    async fn read_u16_async(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    async fn write_u16_async(&mut self, register: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.address, &[register, hi, lo])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncPowerMonitor for Ina3221<I> {
    async fn read_power_async(&mut self) -> Result<PowerSample> {
        self.read_channel_power_async(self.default_channel).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncPowerMonitor for ChannelMonitor<'_, I> {
    async fn read_power_async(&mut self) -> Result<PowerSample> {
        self.driver.read_channel_power_async(self.channel).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_register_mapping_matches_datasheet() {
        assert_eq!(Channel::Ch1.index(), 0);
        assert_eq!(Channel::Ch1.shunt_reg(), reg::CH1_SHUNT_V);
        assert_eq!(Channel::Ch1.bus_reg(), reg::CH1_BUS_V);
        assert_eq!(Channel::Ch1.crit_limit_reg(), reg::CH1_CRIT_LIMIT);
        assert_eq!(Channel::Ch1.warn_limit_reg(), reg::CH1_WARN_LIMIT);

        assert_eq!(Channel::Ch2.index(), 1);
        assert_eq!(Channel::Ch2.shunt_reg(), reg::CH2_SHUNT_V);
        assert_eq!(Channel::Ch2.bus_reg(), reg::CH2_BUS_V);
        assert_eq!(Channel::Ch2.crit_limit_reg(), reg::CH2_CRIT_LIMIT);
        assert_eq!(Channel::Ch2.warn_limit_reg(), reg::CH2_WARN_LIMIT);

        assert_eq!(Channel::Ch3.index(), 2);
        assert_eq!(Channel::Ch3.shunt_reg(), reg::CH3_SHUNT_V);
        assert_eq!(Channel::Ch3.bus_reg(), reg::CH3_BUS_V);
        assert_eq!(Channel::Ch3.crit_limit_reg(), reg::CH3_CRIT_LIMIT);
        assert_eq!(Channel::Ch3.warn_limit_reg(), reg::CH3_WARN_LIMIT);
    }

    #[test]
    fn config_default_and_builders_encode_expected_words() {
        // Power-on reset default per TI SBOS576B Table 5 is 0x7127.
        assert_eq!(Config::default().encode(), 0x7127);
        assert_eq!(Config::new().encode(), 0x7127);

        let custom = Config::new()
            .with_channels([true, false, true])
            .with_averaging(Averaging::Samples64) // 3 << 9 = 0x0600
            .with_bus_ct(ConversionTime::Us2116) // 5 << 6 = 0x0140
            .with_shunt_ct(ConversionTime::Us588) // 3 << 3 = 0x0018
            .with_mode(OperatingMode::ShuntAndBusTriggered); // 3
        // 0x4000 | 0x1000 | 0x0600 | 0x0140 | 0x0018 | 0x0003 = 0x575B
        assert_eq!(custom.encode(), 0x575B);

        let ch_toggle = Config::new()
            .with_channel_enabled(Channel::Ch1, false)
            .with_channel_enabled(Channel::Ch3, false)
            .with_averaging(Averaging::Samples1024)
            .with_bus_ct(ConversionTime::Us140)
            .with_shunt_ct(ConversionTime::Us140)
            .with_mode(OperatingMode::PowerDown);
        // 0x2000 | (7 << 9 = 0x0E00) = 0x2E00
        assert_eq!(ch_toggle.encode(), 0x2E00);
    }

    #[test]
    fn raw_shunt_and_uv_conversions_handle_extremes_and_rounding() {
        assert_eq!(raw_shunt_to_uv(0x0000), 0);
        assert_eq!(raw_shunt_to_uv(0x0007), 0); // reserved low bits ignored
        assert_eq!(raw_shunt_to_uv(0x0008), 40);
        assert_eq!(raw_shunt_to_uv(0xFFF8), -40);
        assert_eq!(raw_shunt_to_uv(0x0FA0), 20_000); // 500 * 40 uV = 20 mV
        assert_eq!(raw_shunt_to_uv(0x7FF8), SHUNT_MAX_UV); // +163.80 mV
        assert_eq!(raw_shunt_to_uv(0x8000), SHUNT_MIN_UV); // -163.84 mV

        assert_eq!(uv_to_shunt_raw(0), Ok(0x0000));
        assert_eq!(uv_to_shunt_raw(19), Ok(0x0000));
        assert_eq!(uv_to_shunt_raw(20), Ok(0x0008));
        assert_eq!(uv_to_shunt_raw(-19), Ok(0x0000));
        assert_eq!(uv_to_shunt_raw(-20), Ok(0xFFF8));
        assert_eq!(uv_to_shunt_raw(40_000), Ok(1_000u16 << 3));
        assert_eq!(uv_to_shunt_raw(-40_000), Ok((-1_000i16 << 3) as u16));
        assert_eq!(uv_to_shunt_raw(SHUNT_MAX_UV), Ok(0x7FF8));
        assert_eq!(uv_to_shunt_raw(SHUNT_MIN_UV), Ok(0x8000));

        assert_eq!(
            uv_to_shunt_raw(SHUNT_MAX_UV + 1),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            uv_to_shunt_raw(SHUNT_MIN_UV - 1),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(uv_to_shunt_raw(i32::MAX), Err(Status::INVALID_ARGUMENT));
        assert_eq!(uv_to_shunt_raw(i32::MIN), Err(Status::INVALID_ARGUMENT));
    }

    #[test]
    fn raw_shunt_sum_and_bus_conversions_match_datasheet() {
        assert_eq!(raw_shunt_sum_to_uv(0x0000), 0);
        assert_eq!(raw_shunt_sum_to_uv(0x0001), 0); // bit 0 reserved
        assert_eq!(raw_shunt_sum_to_uv(0x0002), 40);
        assert_eq!(raw_shunt_sum_to_uv(0xFFFE), -40);
        assert_eq!(raw_shunt_sum_to_uv(0x7FFE), 655_320);
        assert_eq!(raw_shunt_sum_to_uv(0x8000), -655_360);

        assert_eq!(raw_bus_to_mv(0x0000), 0);
        assert_eq!(raw_bus_to_mv(0x0007), 0);
        assert_eq!(raw_bus_to_mv(0x0008), 8);
        assert_eq!(raw_bus_to_mv(0x1388), 5_000); // 625 << 3 = 0x1388 -> 5.000 V
        assert_eq!(raw_bus_to_mv(0x7FF8), 32_760); // 4095 * 8 mV = 32.760 V
        assert_eq!(raw_bus_to_mv(0x8000), 0); // negative clamped to 0
        assert_eq!(raw_bus_to_mv(0xFFF8), 0);
    }

    #[test]
    fn current_and_power_math_is_pure_32bit_and_overflow_safe() {
        assert_eq!(shunt_uv_to_current_ma(10_000, 0), 0);
        assert_eq!(shunt_uv_to_current_ma(0, 100), 0);
        assert_eq!(shunt_uv_to_current_ma(40_000, 100), 400);
        assert_eq!(shunt_uv_to_current_ma(-40_000, 100), -400);
        // Half away from zero (even and odd divisors).
        assert_eq!(shunt_uv_to_current_ma(50, 100), 1);
        assert_eq!(shunt_uv_to_current_ma(49, 100), 0);
        assert_eq!(shunt_uv_to_current_ma(-50, 100), -1);
        assert_eq!(shunt_uv_to_current_ma(-49, 100), 0);
        assert_eq!(shunt_uv_to_current_ma(2, 3), 1);
        assert_eq!(shunt_uv_to_current_ma(1, 3), 0);
        assert_eq!(shunt_uv_to_current_ma(-2, 3), -1);
        assert_eq!(shunt_uv_to_current_ma(-1, 3), 0);
        assert_eq!(shunt_uv_to_current_ma(i32::MIN, 1), i32::MIN);
        assert_eq!(shunt_uv_to_current_ma(i32::MAX, u32::MAX), 0); // (2^31 - 1) / (2^32 - 1) < 0.5
        assert_eq!(shunt_uv_to_current_ma(i32::MIN, u32::MAX), -1); // -2^31 / (2^32 - 1) < -0.5

        assert_eq!(compute_power_mw(0, 1_000), 0);
        assert_eq!(compute_power_mw(5_000, 0), 0);
        assert_eq!(compute_power_mw(5_000, 1_200), 6_000);
        assert_eq!(compute_power_mw(3_300, -250), 825);
        assert_eq!(compute_power_mw(500, 1), 1); // 0.5 mW -> 1 mW
        assert_eq!(compute_power_mw(499, 1), 0);
        assert_eq!(compute_power_mw(12_000, 1_638), 19_656);
        assert_eq!(compute_power_mw(u32::MAX, i32::MIN), u32::MAX);
    }

    #[test]
    fn mask_enable_status_decodes_each_flag() {
        let empty = MaskEnableStatus(0);
        for ch in [Channel::Ch1, Channel::Ch2, Channel::Ch3] {
            assert!(!empty.crit_alert(ch));
            assert!(!empty.warn_alert(ch));
        }
        assert!(!empty.summation_alert());
        assert!(!empty.power_valid());
        assert!(!empty.timing_control_alert());
        assert!(!empty.conversion_ready());

        assert!(MaskEnableStatus(reg::MASK_CF1).crit_alert(Channel::Ch1));
        assert!(MaskEnableStatus(reg::MASK_CF2).crit_alert(Channel::Ch2));
        assert!(MaskEnableStatus(reg::MASK_CF3).crit_alert(Channel::Ch3));
        assert!(MaskEnableStatus(reg::MASK_WF1).warn_alert(Channel::Ch1));
        assert!(MaskEnableStatus(reg::MASK_WF2).warn_alert(Channel::Ch2));
        assert!(MaskEnableStatus(reg::MASK_WF3).warn_alert(Channel::Ch3));
        assert!(MaskEnableStatus(reg::MASK_SF).summation_alert());
        assert!(MaskEnableStatus(reg::MASK_PVF).power_valid());
        assert!(MaskEnableStatus(reg::MASK_TCF).timing_control_alert());
        assert!(MaskEnableStatus(reg::MASK_CVRF).conversion_ready());
    }
}
