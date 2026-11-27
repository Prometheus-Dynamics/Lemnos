//! Generic, board-agnostic Texas Instruments TMP117 high-precision (±0.1 °C) 16-bit I2C digital
//! temperature sensor driver (`0x48..=0x4B`, 16-bit big-endian registers).
//!
//! Status: `untested on board`.
//!
//! Converts signed 16-bit two's complement temperature, alert-limit, and offset registers
//! (`7.8125 m°C/LSB` = `125 / 16 m°C/LSB`) to integer millidegrees Celsius (`m°C`) and hundredths
//! of a degree Celsius (`°C * 100`) using pure 32-bit integer arithmetic, with zero
//! floating-point operations, zero 64-bit divisions, and zero steady-state allocations.
//! Implements [`TempSensor`] (and [`AsyncTempSensor`] under `feature = "async"`).
//!
//! Register pointers (`0x00..=0x0F`), 16-bit big-endian layout, `CONFIGURATION` bitfields,
//! `DEVICE_ID` (`0x0117` masked by `0x0FFF`), `EEPROM_UL` unlock/busy polling, soft-reset timing
//! (2 ms), and temperature scaling (`7.8125 m°C/LSB`) follow the Texas Instruments TMP117
//! Datasheet (SNOS987, Rev. B, Sections 7.5–7.6) and Linux v6.12
//! `drivers/iio/temperature/tmp117.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address when `ADD0` is tied to `GND` (default).
pub const ADDR_GND: u8 = 0x48;
/// 7-bit I2C address when `ADD0` is tied to `V+`.
pub const ADDR_VPLUS: u8 = 0x49;
/// 7-bit I2C address when `ADD0` is tied to `SDA`.
pub const ADDR_SDA: u8 = 0x4A;
/// 7-bit I2C address when `ADD0` is tied to `SCL`.
pub const ADDR_SCL: u8 = 0x4B;
/// Default 7-bit I2C address (`ADDR_GND` = `0x48`).
pub const DEFAULT_ADDRESS: u8 = ADDR_GND;

/// Expected TMP117 device ID (`DEVICE_ID[11:0]`).
pub const DEVICE_ID_VALUE: u16 = 0x0117;
/// Mask for the 12-bit device ID field in `DEVICE_ID` (`bits 11..=0`; bits `15..=12` are Rev).
pub const DEVICE_ID_MASK: u16 = 0x0FFF;

/// Soft-reset completion time in milliseconds (TI SNOS987, Section 7.6.2: 2 ms).
const SOFT_RESET_WAIT_MS: u32 = 2;
/// Maximum EEPROM busy-poll timeout in milliseconds (datasheet EEPROM program time: 7 ms typ).
const EEPROM_READY_TIMEOUT_MS: u32 = 20;

/// TMP117 8-bit register pointer addresses and 16-bit bitfield masks
/// (TI SNOS987, Rev. B, Section 7.6).
pub mod reg {
    /// 16-bit signed two's complement temperature result (`7.8125 m°C/LSB`).
    pub const TEMP_RESULT: u8 = 0x00;
    /// 16-bit configuration and status flags register (reset default `0x0220`).
    pub const CONFIGURATION: u8 = 0x01;
    /// 16-bit signed high-temperature limit register (`7.8125 m°C/LSB`).
    pub const THIGH_LIMIT: u8 = 0x02;
    /// 16-bit signed low-temperature limit register (`7.8125 m°C/LSB`).
    pub const TLOW_LIMIT: u8 = 0x03;
    /// 16-bit EEPROM unlock and busy-status register.
    pub const EEPROM_UL: u8 = 0x04;
    /// General-purpose non-volatile EEPROM word 1.
    pub const EEPROM1: u8 = 0x05;
    /// General-purpose non-volatile EEPROM word 2.
    pub const EEPROM2: u8 = 0x06;
    /// 16-bit signed user temperature offset register (`7.8125 m°C/LSB`).
    pub const TEMP_OFFSET: u8 = 0x07;
    /// General-purpose non-volatile EEPROM word 3.
    pub const EEPROM3: u8 = 0x08;
    /// 16-bit device ID (`bits 11..=0 = 0x0117`) and silicon revision (`bits 15..=12`).
    pub const DEVICE_ID: u8 = 0x0F;

    /// `CONFIGURATION` bit 15: high alert flag (`HIGH_Alert`, read-only).
    pub const CFG_HIGH_ALERT: u16 = 1 << 15;
    /// `CONFIGURATION` bit 14: low alert flag (`LOW_Alert`, read-only).
    pub const CFG_LOW_ALERT: u16 = 1 << 14;
    /// `CONFIGURATION` bit 13: data ready flag (`Data_Ready`, read-only).
    pub const CFG_DATA_READY: u16 = 1 << 13;
    /// `CONFIGURATION` bit 12: EEPROM busy flag (`EEPROM_Busy`, read-only).
    pub const CFG_EEPROM_BUSY: u16 = 1 << 12;
    /// `CONFIGURATION` bit 4: `1` = Therm mode, `0` = Alert mode (`T/nA`).
    pub const CFG_THERM_MODE: u16 = 1 << 4;
    /// `CONFIGURATION` bit 3: ALERT pin polarity (`1` = active high, `0` = active low, `POL`).
    pub const CFG_POL_HIGH: u16 = 1 << 3;
    /// `CONFIGURATION` bit 2: ALERT pin source (`1` = Data Ready, `0` = Alert flags, `DR/Alert`).
    pub const CFG_DR_ALERT: u16 = 1 << 2;
    /// `CONFIGURATION` bit 1: write `1` to trigger a 2 ms software reset (`Soft_Reset`).
    pub const CFG_SOFT_RESET: u16 = 1 << 1;

    /// `EEPROM_UL` bit 15: write `1` to unlock EEPROM for programming (`EUN`).
    pub const EEPROM_UNLOCK_BIT: u16 = 1 << 15;
    /// `EEPROM_UL` bit 14: `1` while EEPROM is busy programming or reloading (`EEPROM_Busy`).
    pub const EEPROM_BUSY_BIT: u16 = 1 << 14;
}

/// Conversion operating mode (`CONFIGURATION[11:10]`, `MOD[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ConversionMode {
    /// Continuous conversion mode (`0b00`, power-on default).
    #[default]
    Continuous = 0b00,
    /// Low-power shutdown mode (`0b01`).
    Shutdown = 0b01,
    /// Single one-shot conversion, returning to shutdown upon completion (`0b11`).
    OneShot = 0b11,
}

/// Hardware conversion averaging (`CONFIGURATION[6:5]`, `AVG[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Averaging {
    /// No averaging (1 conversion, `0b00`).
    Avg1 = 0b00,
    /// 8 averaged conversions (`0b01`, power-on default).
    #[default]
    Avg8 = 0b01,
    /// 32 averaged conversions (`0b10`).
    Avg32 = 0b10,
    /// 64 averaged conversions (`0b11`).
    Avg64 = 0b11,
}

/// Conversion cycle period (`CONFIGURATION[9:7]`, `CONV[2:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ConversionCycle {
    /// 15.5 ms cycle (`0b000`).
    Ms15_5 = 0,
    /// 125 ms cycle (`0b001`).
    Ms125 = 1,
    /// 250 ms cycle (`0b010`).
    Ms250 = 2,
    /// 500 ms cycle (`0b011`).
    Ms500 = 3,
    /// 1 s cycle (`0b100`, power-on default).
    #[default]
    S1 = 4,
    /// 4 s cycle (`0b101`).
    S4 = 5,
    /// 8 s cycle (`0b110`).
    S8 = 6,
    /// 16 s cycle (`0b111`).
    S16 = 7,
}

/// Configuration register settings for [`Tmp117::init`] and [`Tmp117::write_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SensorConfig {
    /// Conversion operating mode (`MOD[1:0]`).
    pub mode: ConversionMode,
    /// Hardware averaging count (`AVG[1:0]`).
    pub averaging: Averaging,
    /// Conversion cycle period (`CONV[2:0]`).
    pub cycle: ConversionCycle,
    /// `true` selects Therm mode (`T/nA = 1`); `false` selects Alert mode (`T/nA = 0`).
    pub therm_mode: bool,
    /// `true` makes the ALERT pin active high (`POL = 1`); `false` active low (`POL = 0`).
    pub alert_active_high: bool,
    /// `true` routes Data Ready to the ALERT pin (`DR/Alert = 1`); `false` routes Alert flags.
    pub dr_alert: bool,
}

/// Const default matching the TMP117 factory power-on `CONFIGURATION` value (`0x0220`).
const DEFAULT_CONFIG: SensorConfig = SensorConfig {
    mode: ConversionMode::Continuous,
    averaging: Averaging::Avg8,
    cycle: ConversionCycle::S1,
    therm_mode: false,
    alert_active_high: false,
    dr_alert: false,
};

impl SensorConfig {
    /// Encodes the 16-bit `CONFIGURATION` register word (`0x01`).
    pub const fn encode(self) -> u16 {
        let mode = (self.mode as u16) << 10;
        let cycle = (self.cycle as u16) << 7;
        let avg = (self.averaging as u16) << 5;
        let therm = if self.therm_mode {
            reg::CFG_THERM_MODE
        } else {
            0
        };
        let pol = if self.alert_active_high {
            reg::CFG_POL_HIGH
        } else {
            0
        };
        let dr = if self.dr_alert { reg::CFG_DR_ALERT } else { 0 };
        mode | cycle | avg | therm | pol | dr
    }
}

/// Status flags decoded from the `CONFIGURATION` register (`0x01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StatusFlags(pub u16);

impl StatusFlags {
    /// Bit 15: temperature exceeded `THIGH_LIMIT`.
    pub const fn high_alert(self) -> bool {
        (self.0 & reg::CFG_HIGH_ALERT) != 0
    }

    /// Bit 14: temperature fell below `TLOW_LIMIT`.
    pub const fn low_alert(self) -> bool {
        (self.0 & reg::CFG_LOW_ALERT) != 0
    }

    /// Bit 13: a new conversion result is ready in `TEMP_RESULT`.
    pub const fn data_ready(self) -> bool {
        (self.0 & reg::CFG_DATA_READY) != 0
    }

    /// Bit 12: EEPROM is busy programming or resetting.
    pub const fn eeprom_busy(self) -> bool {
        (self.0 & reg::CFG_EEPROM_BUSY) != 0
    }
}

/// Converts a raw signed 16-bit TMP117 register value (`7.8125 m°C/LSB` = `125 / 16 m°C/LSB`)
/// to millidegrees Celsius (`m°C`), rounded half away from zero, using pure 32-bit arithmetic.
///
/// Maximum intermediate magnitude is `32_768 * 125 + 8 = 4_096_008`, well within `i32`.
pub const fn raw_to_mc(raw: i16) -> i32 {
    let num = (raw as i32) * 125;
    if num >= 0 {
        (num + 8) / 16
    } else {
        (num - 8) / 16
    }
}

/// Converts a raw signed 16-bit TMP117 register value (`0.78125 (°C * 100)/LSB` = `25 / 32`)
/// to hundredths of a degree Celsius (`°C * 100`), rounded half away from zero, using pure
/// 32-bit arithmetic.
///
/// Output range is `-25_600..=25_599` (`-256.00 °C..=+255.99 °C`), which fits cleanly in `i16`.
pub const fn raw_to_c_x100(raw: i16) -> i16 {
    let num = (raw as i32) * 25;
    let rounded = if num >= 0 {
        (num + 16) / 32
    } else {
        (num - 16) / 32
    };
    rounded as i16
}

/// Converts millidegrees Celsius (`m°C`) to a raw signed 16-bit TMP117 register code
/// (`16 / 125 LSB/m°C`), rounded half away from zero, using overflow-checked 32-bit arithmetic.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if `mc` overflows or maps outside `i16::MIN..=i16::MAX`.
pub const fn mc_to_raw(mc: i32) -> Result<i16> {
    let Some(scaled) = mc.checked_mul(16) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let num = if scaled >= 0 {
        match scaled.checked_add(62) {
            Some(v) => v,
            None => return Err(Status::INVALID_ARGUMENT),
        }
    } else {
        match scaled.checked_sub(62) {
            Some(v) => v,
            None => return Err(Status::INVALID_ARGUMENT),
        }
    };
    let raw = num / 125;
    if raw < (i16::MIN as i32) || raw > (i16::MAX as i32) {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(raw as i16)
}

/// Generic Texas Instruments TMP117 I2C high-precision temperature sensor driver.
#[derive(Debug)]
pub struct Tmp117<I> {
    bus: I,
    address: u8,
    config: SensorConfig,
}

impl<I> Tmp117<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside the hardware-selectable range
    /// `0x48..=0x4B` ([`ADDR_GND`]..=[`ADDR_SCL`]).
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(ADDR_GND..=ADDR_SCL).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            config: DEFAULT_CONFIG,
        })
    }

    /// Creates a new driver at [`DEFAULT_ADDRESS`] (`0x48`) without touching hardware yet.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: DEFAULT_CONFIG,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the last written (or power-on default) [`SensorConfig`].
    pub const fn config(&self) -> SensorConfig {
        self.config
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

impl<I: I2c> Tmp117<I> {
    /// Reads `DEVICE_ID` (`0x0F`), verifies `(id & 0x0FFF) == 0x0117`, and returns the 4-bit
    /// silicon revision `(id >> 12) as u8`.
    ///
    /// Returns `Err(Status::NO_DEVICE)` if the masked device ID does not match [`DEVICE_ID_VALUE`].
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.read_u16(reg::DEVICE_ID)?;
        if (id & DEVICE_ID_MASK) != DEVICE_ID_VALUE {
            return Err(Status::NO_DEVICE);
        }
        Ok((id >> 12) as u8)
    }

    /// Triggers a software reset (`CONFIGURATION.Soft_Reset = 1`) and waits 2 ms for reset
    /// completion.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_u16(reg::CONFIGURATION, reg::CFG_SOFT_RESET)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.config = DEFAULT_CONFIG;
        Ok(())
    }

    /// Probes the device ID, performs a software reset, and writes `config` to `CONFIGURATION`.
    pub fn init<D: DelayNs>(&mut self, config: SensorConfig, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_config(config)
    }

    /// Writes `config` to `CONFIGURATION` (`0x01`) and updates the cached configuration.
    pub fn write_config(&mut self, config: SensorConfig) -> Result<()> {
        self.write_u16(reg::CONFIGURATION, config.encode())?;
        self.config = config;
        Ok(())
    }

    /// Reads the `CONFIGURATION` register (`0x01`) and returns its decoded [`StatusFlags`].
    pub fn read_status(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_u16(reg::CONFIGURATION)?))
    }

    /// Triggers a single one-shot conversion (`MOD = 0b11`) while preserving all other cached
    /// configuration bits (`cycle`, `averaging`, `therm_mode`, `alert_active_high`, `dr_alert`).
    pub fn trigger_one_shot(&mut self) -> Result<()> {
        let mut cfg = self.config;
        cfg.mode = ConversionMode::OneShot;
        self.write_u16(reg::CONFIGURATION, cfg.encode())?;
        self.config = cfg;
        Ok(())
    }

    /// Programs `TLOW_LIMIT` (`0x03`) and `THIGH_LIMIT` (`0x02`) in millidegrees Celsius (`m°C`).
    ///
    /// Rejects `low_mc > high_mc` or out-of-range values with `Err(Status::INVALID_ARGUMENT)`
    /// before touching the I2C bus.
    pub fn set_limits_mc(&mut self, low_mc: i32, high_mc: i32) -> Result<()> {
        if low_mc > high_mc {
            return Err(Status::INVALID_ARGUMENT);
        }
        let low_raw = mc_to_raw(low_mc)?;
        let high_raw = mc_to_raw(high_mc)?;
        self.write_u16(reg::TLOW_LIMIT, low_raw as u16)?;
        self.write_u16(reg::THIGH_LIMIT, high_raw as u16)
    }

    /// Programs the user temperature offset register (`TEMP_OFFSET`, `0x07`) in millidegrees
    /// Celsius (`m°C`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `offset_mc` is out of
    /// range.
    pub fn set_offset_mc(&mut self, offset_mc: i32) -> Result<()> {
        let raw = mc_to_raw(offset_mc)?;
        self.write_u16(reg::TEMP_OFFSET, raw as u16)
    }

    /// Reads the user temperature offset register (`TEMP_OFFSET`, `0x07`) in millidegrees Celsius.
    pub fn read_offset_mc(&mut self) -> Result<i32> {
        let raw = self.read_u16(reg::TEMP_OFFSET)? as i16;
        Ok(raw_to_mc(raw))
    }

    /// Unlocks EEPROM for programming by writing `EEPROM_UNLOCK_BIT` to `EEPROM_UL` (`0x04`).
    pub fn unlock_eeprom(&mut self) -> Result<()> {
        self.write_u16(reg::EEPROM_UL, reg::EEPROM_UNLOCK_BIT)
    }

    /// Polls `EEPROM_UL` (`0x04`) until `EEPROM_BUSY_BIT` clears, sleeping 1 ms between polls up
    /// to 20 ms before returning `Err(Status::TIMED_OUT)`.
    pub fn wait_eeprom_ready<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        for _ in 0..EEPROM_READY_TIMEOUT_MS {
            if (self.read_u16(reg::EEPROM_UL)? & reg::EEPROM_BUSY_BIT) == 0 {
                return Ok(());
            }
            delay.delay_ms(1);
        }
        if (self.read_u16(reg::EEPROM_UL)? & reg::EEPROM_BUSY_BIT) == 0 {
            return Ok(());
        }
        Err(Status::TIMED_OUT)
    }

    /// Reads the raw signed 16-bit temperature code from `TEMP_RESULT` (`0x00`).
    pub fn read_raw(&mut self) -> Result<i16> {
        Ok(self.read_u16(reg::TEMP_RESULT)? as i16)
    }

    /// Reads the current temperature in integer millidegrees Celsius (`m°C`).
    pub fn read_temp_mc(&mut self) -> Result<i32> {
        Ok(raw_to_mc(self.read_raw()?))
    }

    /// Reads the current temperature in hundredths of a degree Celsius (`°C * 100`).
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        Ok(raw_to_c_x100(self.read_raw()?))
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

impl<I: I2c> TempSensor for Tmp117<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Tmp117::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Tmp117<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let id = self.read_u16_async(reg::DEVICE_ID).await?;
        if (id & DEVICE_ID_MASK) != DEVICE_ID_VALUE {
            return Err(Status::NO_DEVICE);
        }
        Ok((id >> 12) as u8)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_u16_async(reg::CONFIGURATION, reg::CFG_SOFT_RESET)
            .await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.config = DEFAULT_CONFIG;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: SensorConfig,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.write_config_async(config).await
    }

    /// Async twin of [`write_config`](Self::write_config).
    pub async fn write_config_async(&mut self, config: SensorConfig) -> Result<()> {
        self.write_u16_async(reg::CONFIGURATION, config.encode())
            .await?;
        self.config = config;
        Ok(())
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_u16_async(reg::CONFIGURATION).await?))
    }

    /// Async twin of [`trigger_one_shot`](Self::trigger_one_shot).
    pub async fn trigger_one_shot_async(&mut self) -> Result<()> {
        let mut cfg = self.config;
        cfg.mode = ConversionMode::OneShot;
        self.write_u16_async(reg::CONFIGURATION, cfg.encode())
            .await?;
        self.config = cfg;
        Ok(())
    }

    /// Async twin of [`set_limits_mc`](Self::set_limits_mc).
    pub async fn set_limits_mc_async(&mut self, low_mc: i32, high_mc: i32) -> Result<()> {
        if low_mc > high_mc {
            return Err(Status::INVALID_ARGUMENT);
        }
        let low_raw = mc_to_raw(low_mc)?;
        let high_raw = mc_to_raw(high_mc)?;
        self.write_u16_async(reg::TLOW_LIMIT, low_raw as u16)
            .await?;
        self.write_u16_async(reg::THIGH_LIMIT, high_raw as u16)
            .await
    }

    /// Async twin of [`set_offset_mc`](Self::set_offset_mc).
    pub async fn set_offset_mc_async(&mut self, offset_mc: i32) -> Result<()> {
        let raw = mc_to_raw(offset_mc)?;
        self.write_u16_async(reg::TEMP_OFFSET, raw as u16).await
    }

    /// Async twin of [`read_offset_mc`](Self::read_offset_mc).
    pub async fn read_offset_mc_async(&mut self) -> Result<i32> {
        let raw = self.read_u16_async(reg::TEMP_OFFSET).await? as i16;
        Ok(raw_to_mc(raw))
    }

    /// Async twin of [`unlock_eeprom`](Self::unlock_eeprom).
    pub async fn unlock_eeprom_async(&mut self) -> Result<()> {
        self.write_u16_async(reg::EEPROM_UL, reg::EEPROM_UNLOCK_BIT)
            .await
    }

    /// Async twin of [`wait_eeprom_ready`](Self::wait_eeprom_ready).
    pub async fn wait_eeprom_ready_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        for _ in 0..EEPROM_READY_TIMEOUT_MS {
            if (self.read_u16_async(reg::EEPROM_UL).await? & reg::EEPROM_BUSY_BIT) == 0 {
                return Ok(());
            }
            delay.delay_ms(1).await;
        }
        if (self.read_u16_async(reg::EEPROM_UL).await? & reg::EEPROM_BUSY_BIT) == 0 {
            return Ok(());
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<i16> {
        Ok(self.read_u16_async(reg::TEMP_RESULT).await? as i16)
    }

    /// Async twin of [`read_temp_mc`](Self::read_temp_mc).
    pub async fn read_temp_mc_async(&mut self) -> Result<i32> {
        Ok(raw_to_mc(self.read_raw_async().await?))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Ok(raw_to_c_x100(self.read_raw_async().await?))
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Tmp117<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Tmp117::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_to_mc_exact_and_rounded_positive_negative() {
        // Exact multiples of 16 LSBs (125 m°C) and 128 LSBs (1 °C)
        assert_eq!(raw_to_mc(0), 0);
        assert_eq!(raw_to_mc(16), 125);
        assert_eq!(raw_to_mc(-16), -125);
        assert_eq!(raw_to_mc(128), 1_000);
        assert_eq!(raw_to_mc(-128), -1_000);
        // Datasheet Table 7-5 reference points
        assert_eq!(raw_to_mc(0x0C80), 25_000); // +25.000 °C (3200 LSB)
        assert_eq!(raw_to_mc(-3_200), -25_000); // -25.000 °C (0xF380)
        assert_eq!(raw_to_mc(0x4000), 128_000); // +128.000 °C
        assert_eq!(raw_to_mc(-256), -2_000); // -2.000 °C (0xFF00)
        // Fractional rounding (half away from zero)
        assert_eq!(raw_to_mc(1), 8); // +7.8125 m°C -> +8
        assert_eq!(raw_to_mc(-1), -8); // -7.8125 m°C -> -8
        assert_eq!(raw_to_mc(4), 31); // +31.25 m°C -> +31
        assert_eq!(raw_to_mc(-4), -31); // -31.25 m°C -> -31
        assert_eq!(raw_to_mc(8), 63); // +62.5 m°C -> +63
        assert_eq!(raw_to_mc(-8), -63); // -62.5 m°C -> -63
        // Full 16-bit signed extremes
        assert_eq!(raw_to_mc(i16::MAX), 255_992); // +255.9921875 °C
        assert_eq!(raw_to_mc(i16::MIN), -256_000); // -256.000 °C
    }

    #[test]
    fn raw_to_c_x100_exact_and_rounded() {
        assert_eq!(raw_to_c_x100(0), 0);
        assert_eq!(raw_to_c_x100(1), 1); // +0.0078125 °C -> +0.01 °C
        assert_eq!(raw_to_c_x100(-1), -1); // -0.0078125 °C -> -0.01 °C
        assert_eq!(raw_to_c_x100(16), 13); // +0.125 °C -> +0.13 °C
        assert_eq!(raw_to_c_x100(-16), -13); // -0.125 °C -> -0.13 °C
        assert_eq!(raw_to_c_x100(32), 25); // +0.25 °C
        assert_eq!(raw_to_c_x100(128), 100); // +1.00 °C
        assert_eq!(raw_to_c_x100(3_200), 2_500); // +25.00 °C
        assert_eq!(raw_to_c_x100(-3_200), -2_500); // -25.00 °C
        assert_eq!(raw_to_c_x100(i16::MAX), 25_599); // +255.99 °C
        assert_eq!(raw_to_c_x100(i16::MIN), -25_600); // -256.00 °C
    }

    #[test]
    fn mc_to_raw_rounds_and_checks_overflow() {
        assert_eq!(mc_to_raw(0), Ok(0));
        assert_eq!(mc_to_raw(3), Ok(0));
        assert_eq!(mc_to_raw(4), Ok(1));
        assert_eq!(mc_to_raw(-3), Ok(0));
        assert_eq!(mc_to_raw(-4), Ok(-1));
        assert_eq!(mc_to_raw(125), Ok(16));
        assert_eq!(mc_to_raw(-125), Ok(-16));
        assert_eq!(mc_to_raw(25_000), Ok(3_200));
        assert_eq!(mc_to_raw(-25_000), Ok(-3_200));
        assert_eq!(mc_to_raw(255_992), Ok(i16::MAX));
        assert_eq!(mc_to_raw(255_996), Ok(i16::MAX));
        assert_eq!(mc_to_raw(255_997), Err(Status::INVALID_ARGUMENT));
        assert_eq!(mc_to_raw(-256_000), Ok(i16::MIN));
        assert_eq!(mc_to_raw(-256_003), Ok(i16::MIN));
        assert_eq!(mc_to_raw(-256_004), Err(Status::INVALID_ARGUMENT));
        assert_eq!(mc_to_raw(i32::MAX), Err(Status::INVALID_ARGUMENT));
        assert_eq!(mc_to_raw(i32::MIN), Err(Status::INVALID_ARGUMENT));
        assert_eq!(mc_to_raw(i32::MAX / 16), Err(Status::INVALID_ARGUMENT));
        assert_eq!(mc_to_raw(i32::MIN / 16), Err(Status::INVALID_ARGUMENT));
    }

    #[test]
    fn sensor_config_encoding_matches_datasheet_bits() {
        // Power-on default matches TI SNOS987 Table 7-6 reset value 0x0220.
        assert_eq!(SensorConfig::default().encode(), 0x0220);

        let cfg = SensorConfig {
            mode: ConversionMode::OneShot, // 0b11 << 10 = 0x0C00
            cycle: ConversionCycle::S16,   // 0b111 << 7 = 0x0380
            averaging: Averaging::Avg64,   // 0b11 << 5 = 0x0060
            therm_mode: true,              // 1 << 4 = 0x0010
            alert_active_high: true,       // 1 << 3 = 0x0008
            dr_alert: true,                // 1 << 2 = 0x0004
        };
        assert_eq!(cfg.encode(), 0x0FFC);

        let shutdown = SensorConfig {
            mode: ConversionMode::Shutdown, // 0b01 << 10 = 0x0400
            cycle: ConversionCycle::Ms15_5, // 0b000 << 7 = 0x0000
            averaging: Averaging::Avg1,     // 0b00 << 5 = 0x0000
            therm_mode: false,
            alert_active_high: false,
            dr_alert: false,
        };
        assert_eq!(shutdown.encode(), 0x0400);
    }

    #[test]
    fn status_flags_decode_individual_bits() {
        let empty = StatusFlags(0x0220);
        assert!(!empty.high_alert());
        assert!(!empty.low_alert());
        assert!(!empty.data_ready());
        assert!(!empty.eeprom_busy());

        assert!(StatusFlags(reg::CFG_HIGH_ALERT).high_alert());
        assert!(StatusFlags(reg::CFG_LOW_ALERT).low_alert());
        assert!(StatusFlags(reg::CFG_DATA_READY).data_ready());
        assert!(StatusFlags(reg::CFG_EEPROM_BUSY).eeprom_busy());

        let all = StatusFlags(
            reg::CFG_HIGH_ALERT | reg::CFG_LOW_ALERT | reg::CFG_DATA_READY | reg::CFG_EEPROM_BUSY,
        );
        assert!(all.high_alert());
        assert!(all.low_alert());
        assert!(all.data_ready());
        assert!(all.eeprom_busy());
    }
}
