//! Generic, board-agnostic NXP LM75B (and compatible TI TMP75 / NXP PCT2075) 11-bit I2C digital
//! temperature sensor and thermal watchdog driver (`0x48..=0x4F`).
//!
//! Status: `untested on board`.
//!
//! Converts 11-bit two's complement temperature readings (`0.125 °C/LSB` = `125 m°C/LSB`,
//! left-justified in `TEMP[15:5]`) and 9-bit two's complement overtemperature (`TOS`) and
//! hysteresis (`THYST`) thresholds (`0.5 °C/LSB` = `500 m°C/LSB`, left-justified in bits `[15:7]`)
//! using pure 32-bit integer arithmetic, with zero floating-point operations, zero 64-bit
//! divisions, and zero steady-state allocations. Implements [`TempSensor`] (and
//! [`AsyncTempSensor`] under `feature = "async"`).
//!
//! Register pointers (`0x00..=0x03`), `CONF` bitfields, power-on defaults (`CONF = 0x00`,
//! `THYST = 0x4B00` = `+75.0 °C`, `TOS = 0x5000` = `+80.0 °C`), and temperature encoding follow
//! the NXP LM75B Datasheet (Rev. 6, Sections 7.4–7.5); compatible with TI TMP75 and NXP PCT2075
//! 11-bit I2C thermal watchdogs.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// Lowest valid 7-bit I2C address (`A2=0, A1=0, A0=0`).
pub const MIN_ADDRESS: u8 = 0x48;
/// Highest valid 7-bit I2C address (`A2=1, A1=1, A0=1`).
pub const MAX_ADDRESS: u8 = 0x4F;
/// Default 7-bit I2C address ([`MIN_ADDRESS`] = `0x48`).
pub const DEFAULT_ADDRESS: u8 = MIN_ADDRESS;

/// Minimum representable 9-bit threshold in `0.5 °C` steps (`-128.0 °C`).
pub const THRESHOLD_MIN_HALF_C: i16 = -256;
/// Maximum representable 9-bit threshold in `0.5 °C` steps (`+127.5 °C`).
pub const THRESHOLD_MAX_HALF_C: i16 = 255;
/// Minimum valid threshold in millidegrees Celsius (`-128.000 °C`).
pub const THRESHOLD_MIN_MC: i32 = -128_000;
/// Maximum valid threshold in millidegrees Celsius (`+127.500 °C`).
pub const THRESHOLD_MAX_MC: i32 = 127_500;

/// Returns `true` when `addr` is in the valid 7-bit LM75B address range (`0x48..=0x4F`).
pub const fn is_valid_address(addr: u8) -> bool {
    addr >= MIN_ADDRESS && addr <= MAX_ADDRESS
}

/// LM75B 8-bit register pointers, `CONF` bit masks, and power-on defaults
/// (NXP LM75B Datasheet, Rev. 6, Section 7.4).
pub mod reg {
    /// 16-bit big-endian temperature register (11-bit signed in bits `[15:5]`, `0.125 °C/LSB`).
    pub const TEMP: u8 = 0x00;
    /// 8-bit configuration register (power-on default `0x00`).
    pub const CONF: u8 = 0x01;
    /// 16-bit big-endian hysteresis register (9-bit signed in bits `[15:7]`, `0.5 °C/LSB`).
    pub const THYST: u8 = 0x02;
    /// 16-bit big-endian overtemperature shutdown register (9-bit signed in `[15:7]`, `0.5 °C/LSB`).
    pub const TOS: u8 = 0x03;

    /// `CONF[4:3]` mask for the `OS_F_QUE` consecutive fault queue field.
    pub const CONF_OS_F_QUE_MASK: u8 = 0b0001_1000;
    /// `CONF[2]` (`OS_POL`): `1` = OS active high, `0` = OS active low (default).
    pub const CONF_OS_POL_HIGH: u8 = 1 << 2;
    /// `CONF[1]` (`OS_COMP_INT`): `1` = OS interrupt mode, `0` = OS comparator mode (default).
    pub const CONF_OS_COMP_INT: u8 = 1 << 1;
    /// `CONF[0]` (`SHUTDOWN`): `1` = shutdown mode, `0` = normal operation (default).
    pub const CONF_SHUTDOWN: u8 = 1 << 0;

    /// Power-on default value of `CONF` (`0x00`: normal, comparator, active-low, 1-fault queue).
    pub const CONF_DEFAULT: u8 = 0x00;
    /// Power-on default value of `THYST` (`0x4B00`: `+75.0 °C`).
    pub const THYST_DEFAULT: u16 = 0x4B00;
    /// Power-on default value of `TOS` (`0x5000`: `+80.0 °C`).
    pub const TOS_DEFAULT: u16 = 0x5000;
}

/// Number of consecutive overtemperature faults required to assert the OS pin (`CONF[4:3]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum FaultQueue {
    /// 1 consecutive fault (`0x00`, power-on default).
    #[default]
    F1 = 0x00,
    /// 2 consecutive faults (`0x08`).
    F2 = 0x08,
    /// 4 consecutive faults (`0x10`).
    F4 = 0x10,
    /// 6 consecutive faults (`0x18`).
    F6 = 0x18,
}

/// Overtemperature shutdown (`OS`) output pin polarity (`CONF[2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OsPolarity {
    /// OS pin is active low (`0x00`, power-on default).
    #[default]
    ActiveLow = 0x00,
    /// OS pin is active high (`0x04`).
    ActiveHigh = 0x04,
}

/// Overtemperature shutdown (`OS`) operating mode (`CONF[1]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OsMode {
    /// Comparator mode (`0x00`, power-on default): asserts above `TOS`, clears below `THYST`.
    #[default]
    Comparator = 0x00,
    /// Interrupt mode (`0x02`): asserts on threshold crossing, clears on any register read.
    Interrupt = 0x02,
}

/// Decoded contents of the 8-bit LM75B `CONF` register (`0x01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Config {
    /// Consecutive overtemperature fault queue (`CONF[4:3]`).
    pub fault_queue: FaultQueue,
    /// OS output pin polarity (`CONF[2]`).
    pub os_polarity: OsPolarity,
    /// OS comparator vs interrupt mode (`CONF[1]`).
    pub os_mode: OsMode,
    /// `true` places the sensor in low-power shutdown (`CONF[0] = 1`).
    pub shutdown: bool,
}

/// Const power-on default configuration matching `CONF = 0x00`.
const DEFAULT_CONFIG: Config = Config {
    fault_queue: FaultQueue::F1,
    os_polarity: OsPolarity::ActiveLow,
    os_mode: OsMode::Comparator,
    shutdown: false,
};

impl Config {
    /// Returns the power-on default configuration (`CONF = 0x00`).
    pub const fn new() -> Self {
        DEFAULT_CONFIG
    }

    /// Encodes the 8-bit `CONF` register byte (`0x01`).
    pub const fn encode(self) -> u8 {
        let shut = if self.shutdown { reg::CONF_SHUTDOWN } else { 0 };
        (self.fault_queue as u8) | (self.os_polarity as u8) | (self.os_mode as u8) | shut
    }

    /// Decodes an 8-bit `CONF` register byte (`0x01`), ignoring reserved bits `[7:5]`.
    pub const fn decode(raw: u8) -> Self {
        let fault_queue = match raw & reg::CONF_OS_F_QUE_MASK {
            0x08 => FaultQueue::F2,
            0x10 => FaultQueue::F4,
            0x18 => FaultQueue::F6,
            _ => FaultQueue::F1,
        };
        let os_polarity = if (raw & reg::CONF_OS_POL_HIGH) != 0 {
            OsPolarity::ActiveHigh
        } else {
            OsPolarity::ActiveLow
        };
        let os_mode = if (raw & reg::CONF_OS_COMP_INT) != 0 {
            OsMode::Interrupt
        } else {
            OsMode::Comparator
        };
        let shutdown = (raw & reg::CONF_SHUTDOWN) != 0;
        Self {
            fault_queue,
            os_polarity,
            os_mode,
            shutdown,
        }
    }
}

/// Converts a raw 16-bit big-endian `TEMP` register word (11-bit two's complement in bits
/// `[15:5]`, `125 m°C/LSB`, bits `[4:0]` ignored) to integer millidegrees Celsius (`m°C`).
///
/// Pure 32-bit shift and multiply arithmetic with zero division and zero floating point.
/// Output range is `-128_000..=127_875` (`-128.000 °C..=+127.875 °C`).
pub const fn raw_to_millicelsius(raw: u16) -> i32 {
    let counts = (raw as i16) >> 5;
    (counts as i32) * 125
}

/// Converts a raw 16-bit big-endian `TEMP` register word to hundredths of a degree Celsius
/// (`°C * 100`), rounded half away from zero, using pure 32-bit shift and multiply arithmetic.
///
/// Since `125 m°C / 10 = 25 / 2 (°C * 100)` per 11-bit count, half-away-from-zero rounding
/// reduces to a shift by 1 with zero division. Output range is `-12_800..=12_788`.
pub const fn raw_to_temp_c_x100(raw: u16) -> i16 {
    let counts = (raw as i16) >> 5;
    let num = (counts as i32) * 25;
    let rounded = if num >= 0 {
        (num + 1) >> 1
    } else {
        -((-num + 1) >> 1)
    };
    rounded as i16
}

/// Encodes a signed threshold in `0.5 °C` steps (`-256..=255`, representing `-128.0 °C..=+127.5 °C`)
/// into the 16-bit left-justified `TOS`/`THYST` register format (bits `[15:7]`).
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if `half_c` is outside `-256..=255`.
pub const fn threshold_half_c_to_raw(half_c: i16) -> Result<u16> {
    if half_c < THRESHOLD_MIN_HALF_C || half_c > THRESHOLD_MAX_HALF_C {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok((half_c << 7) as u16)
}

/// Converts millidegrees Celsius (`m°C`) to a 16-bit `TOS`/`THYST` register word, rounding half
/// away from zero to the nearest `500 m°C` (`0.5 °C`) step.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if `mc` is outside `-128_000..=127_500`.
pub const fn millicelsius_to_threshold_raw(mc: i32) -> Result<u16> {
    if mc < THRESHOLD_MIN_MC || mc > THRESHOLD_MAX_MC {
        return Err(Status::INVALID_ARGUMENT);
    }
    let half_c = if mc >= 0 {
        (mc + 250) / 500
    } else {
        (mc - 250) / 500
    };
    threshold_half_c_to_raw(half_c as i16)
}

/// Decodes a raw 16-bit big-endian `TOS`/`THYST` register word (9-bit two's complement in bits
/// `[15:7]`, `500 m°C/LSB`, bits `[6:0]` ignored) to integer millidegrees Celsius (`m°C`).
pub const fn threshold_raw_to_millicelsius(raw: u16) -> i32 {
    (((raw as i16) >> 7) as i32) * 500
}

/// Generic NXP LM75B / TI TMP75 / NXP PCT2075 I2C temperature sensor and thermal watchdog driver.
#[derive(Debug)]
pub struct Lm75<I> {
    bus: I,
    address: u8,
    conf_shadow: u8,
}

impl<I> Lm75<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is outside `0x48..=0x4F`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            conf_shadow: reg::CONF_DEFAULT,
        })
    }

    /// Creates a new driver at [`DEFAULT_ADDRESS`] (`0x48`) without touching hardware yet.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            conf_shadow: reg::CONF_DEFAULT,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the cached [`Config`] derived from the `CONF` shadow register.
    pub const fn config(&self) -> Config {
        Config::decode(self.conf_shadow)
    }

    /// Returns the raw cached `CONF` shadow byte.
    pub const fn conf_shadow(&self) -> u8 {
        self.conf_shadow
    }

    /// Returns `true` when the cached `CONF` shadow has the `SHUTDOWN` bit set.
    pub const fn is_shutdown(&self) -> bool {
        (self.conf_shadow & reg::CONF_SHUTDOWN) != 0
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

impl<I: I2c> Lm75<I> {
    /// Initializes the sensor by writing `config` to `CONF` (`0x01`) and caching the shadow byte.
    pub fn init(&mut self, config: Config) -> Result<()> {
        self.write_config(config)
    }

    /// Reads `CONF` (`0x01`) from hardware, synchronizes the shadow byte, and returns [`Config`].
    ///
    /// Leaves the shadow byte unchanged if the I2C transfer fails.
    pub fn read_config(&mut self) -> Result<Config> {
        let raw = self.read_u8(reg::CONF)?;
        let cfg = Config::decode(raw);
        self.conf_shadow = cfg.encode();
        Ok(cfg)
    }

    /// Writes `config` to `CONF` (`0x01`) and updates the shadow byte only if the write succeeds.
    pub fn write_config(&mut self, config: Config) -> Result<()> {
        let encoded = config.encode();
        self.write_u8(reg::CONF, encoded)?;
        self.conf_shadow = encoded;
        Ok(())
    }

    /// Enables (`true`) or disables (`false`) shutdown mode via the cached `CONF` shadow byte.
    ///
    /// Leaves the shadow byte unchanged if the I2C write fails.
    pub fn set_shutdown(&mut self, shutdown: bool) -> Result<()> {
        let next = if shutdown {
            self.conf_shadow | reg::CONF_SHUTDOWN
        } else {
            self.conf_shadow & !reg::CONF_SHUTDOWN
        };
        self.write_u8(reg::CONF, next)?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Updates the OS comparator/interrupt operating mode via the cached `CONF` shadow byte.
    ///
    /// Leaves the shadow byte unchanged if the I2C write fails.
    pub fn set_os_mode(&mut self, mode: OsMode) -> Result<()> {
        let next = (self.conf_shadow & !reg::CONF_OS_COMP_INT) | (mode as u8);
        self.write_u8(reg::CONF, next)?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Updates the OS pin polarity via the cached `CONF` shadow byte.
    ///
    /// Leaves the shadow byte unchanged if the I2C write fails.
    pub fn set_os_polarity(&mut self, polarity: OsPolarity) -> Result<()> {
        let next = (self.conf_shadow & !reg::CONF_OS_POL_HIGH) | (polarity as u8);
        self.write_u8(reg::CONF, next)?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Updates the OS consecutive fault queue via the cached `CONF` shadow byte.
    ///
    /// Leaves the shadow byte unchanged if the I2C write fails.
    pub fn set_fault_queue(&mut self, fault_queue: FaultQueue) -> Result<()> {
        let next = (self.conf_shadow & !reg::CONF_OS_F_QUE_MASK) | (fault_queue as u8);
        self.write_u8(reg::CONF, next)?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Programs the overtemperature shutdown threshold (`TOS`, `0x03`) in `0.5 °C` steps.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `half_c` is out of range.
    pub fn set_tos_half_c(&mut self, half_c: i16) -> Result<()> {
        let raw = threshold_half_c_to_raw(half_c)?;
        self.write_u16(reg::TOS, raw)
    }

    /// Programs `TOS` (`0x03`) in millidegrees Celsius, rounded to the nearest `500 m°C`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `mc` is out of range.
    pub fn set_tos_mc(&mut self, mc: i32) -> Result<()> {
        let raw = millicelsius_to_threshold_raw(mc)?;
        self.write_u16(reg::TOS, raw)
    }

    /// Reads `TOS` (`0x03`) in millidegrees Celsius (`m°C`).
    pub fn read_tos_mc(&mut self) -> Result<i32> {
        Ok(threshold_raw_to_millicelsius(self.read_u16(reg::TOS)?))
    }

    /// Programs the hysteresis threshold (`THYST`, `0x02`) in `0.5 °C` steps.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `half_c` is out of range.
    pub fn set_thyst_half_c(&mut self, half_c: i16) -> Result<()> {
        let raw = threshold_half_c_to_raw(half_c)?;
        self.write_u16(reg::THYST, raw)
    }

    /// Programs `THYST` (`0x02`) in millidegrees Celsius, rounded to the nearest `500 m°C`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `mc` is out of range.
    pub fn set_thyst_mc(&mut self, mc: i32) -> Result<()> {
        let raw = millicelsius_to_threshold_raw(mc)?;
        self.write_u16(reg::THYST, raw)
    }

    /// Reads `THYST` (`0x02`) in millidegrees Celsius (`m°C`).
    pub fn read_thyst_mc(&mut self) -> Result<i32> {
        Ok(threshold_raw_to_millicelsius(self.read_u16(reg::THYST)?))
    }

    /// Programs both `THYST` (`0x02`) and `TOS` (`0x03`) in millidegrees Celsius (`m°C`).
    ///
    /// Rejects `thyst_mc >= tos_mc` or out-of-range values with `Err(Status::INVALID_ARGUMENT)`
    /// before touching the I2C bus.
    pub fn set_thresholds_mc(&mut self, thyst_mc: i32, tos_mc: i32) -> Result<()> {
        if thyst_mc >= tos_mc {
            return Err(Status::INVALID_ARGUMENT);
        }
        let thyst_raw = millicelsius_to_threshold_raw(thyst_mc)?;
        let tos_raw = millicelsius_to_threshold_raw(tos_mc)?;
        self.write_u16(reg::THYST, thyst_raw)?;
        self.write_u16(reg::TOS, tos_raw)
    }

    /// Reads the raw 16-bit big-endian `TEMP` register (`0x00`).
    pub fn read_temp_raw(&mut self) -> Result<u16> {
        self.read_u16(reg::TEMP)
    }

    /// Reads the current temperature in integer millidegrees Celsius (`m°C`).
    pub fn read_temp_mc(&mut self) -> Result<i32> {
        Ok(raw_to_millicelsius(self.read_temp_raw()?))
    }

    /// Reads the current temperature in hundredths of a degree Celsius (`°C * 100`).
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        Ok(raw_to_temp_c_x100(self.read_temp_raw()?))
    }

    fn read_u8(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn write_u8(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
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

impl<I: I2c> TempSensor for Lm75<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Lm75::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Lm75<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, config: Config) -> Result<()> {
        self.write_config_async(config).await
    }

    /// Async twin of [`read_config`](Self::read_config).
    pub async fn read_config_async(&mut self) -> Result<Config> {
        let raw = self.read_u8_async(reg::CONF).await?;
        let cfg = Config::decode(raw);
        self.conf_shadow = cfg.encode();
        Ok(cfg)
    }

    /// Async twin of [`write_config`](Self::write_config).
    pub async fn write_config_async(&mut self, config: Config) -> Result<()> {
        let encoded = config.encode();
        self.write_u8_async(reg::CONF, encoded).await?;
        self.conf_shadow = encoded;
        Ok(())
    }

    /// Async twin of [`set_shutdown`](Self::set_shutdown).
    pub async fn set_shutdown_async(&mut self, shutdown: bool) -> Result<()> {
        let next = if shutdown {
            self.conf_shadow | reg::CONF_SHUTDOWN
        } else {
            self.conf_shadow & !reg::CONF_SHUTDOWN
        };
        self.write_u8_async(reg::CONF, next).await?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Async twin of [`set_os_mode`](Self::set_os_mode).
    pub async fn set_os_mode_async(&mut self, mode: OsMode) -> Result<()> {
        let next = (self.conf_shadow & !reg::CONF_OS_COMP_INT) | (mode as u8);
        self.write_u8_async(reg::CONF, next).await?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Async twin of [`set_os_polarity`](Self::set_os_polarity).
    pub async fn set_os_polarity_async(&mut self, polarity: OsPolarity) -> Result<()> {
        let next = (self.conf_shadow & !reg::CONF_OS_POL_HIGH) | (polarity as u8);
        self.write_u8_async(reg::CONF, next).await?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Async twin of [`set_fault_queue`](Self::set_fault_queue).
    pub async fn set_fault_queue_async(&mut self, fault_queue: FaultQueue) -> Result<()> {
        let next = (self.conf_shadow & !reg::CONF_OS_F_QUE_MASK) | (fault_queue as u8);
        self.write_u8_async(reg::CONF, next).await?;
        self.conf_shadow = next;
        Ok(())
    }

    /// Async twin of [`set_tos_half_c`](Self::set_tos_half_c).
    pub async fn set_tos_half_c_async(&mut self, half_c: i16) -> Result<()> {
        let raw = threshold_half_c_to_raw(half_c)?;
        self.write_u16_async(reg::TOS, raw).await
    }

    /// Async twin of [`set_tos_mc`](Self::set_tos_mc).
    pub async fn set_tos_mc_async(&mut self, mc: i32) -> Result<()> {
        let raw = millicelsius_to_threshold_raw(mc)?;
        self.write_u16_async(reg::TOS, raw).await
    }

    /// Async twin of [`read_tos_mc`](Self::read_tos_mc).
    pub async fn read_tos_mc_async(&mut self) -> Result<i32> {
        Ok(threshold_raw_to_millicelsius(
            self.read_u16_async(reg::TOS).await?,
        ))
    }

    /// Async twin of [`set_thyst_half_c`](Self::set_thyst_half_c).
    pub async fn set_thyst_half_c_async(&mut self, half_c: i16) -> Result<()> {
        let raw = threshold_half_c_to_raw(half_c)?;
        self.write_u16_async(reg::THYST, raw).await
    }

    /// Async twin of [`set_thyst_mc`](Self::set_thyst_mc).
    pub async fn set_thyst_mc_async(&mut self, mc: i32) -> Result<()> {
        let raw = millicelsius_to_threshold_raw(mc)?;
        self.write_u16_async(reg::THYST, raw).await
    }

    /// Async twin of [`read_thyst_mc`](Self::read_thyst_mc).
    pub async fn read_thyst_mc_async(&mut self) -> Result<i32> {
        Ok(threshold_raw_to_millicelsius(
            self.read_u16_async(reg::THYST).await?,
        ))
    }

    /// Async twin of [`set_thresholds_mc`](Self::set_thresholds_mc).
    pub async fn set_thresholds_mc_async(&mut self, thyst_mc: i32, tos_mc: i32) -> Result<()> {
        if thyst_mc >= tos_mc {
            return Err(Status::INVALID_ARGUMENT);
        }
        let thyst_raw = millicelsius_to_threshold_raw(thyst_mc)?;
        let tos_raw = millicelsius_to_threshold_raw(tos_mc)?;
        self.write_u16_async(reg::THYST, thyst_raw).await?;
        self.write_u16_async(reg::TOS, tos_raw).await
    }

    /// Async twin of [`read_temp_raw`](Self::read_temp_raw).
    pub async fn read_temp_raw_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::TEMP).await
    }

    /// Async twin of [`read_temp_mc`](Self::read_temp_mc).
    pub async fn read_temp_mc_async(&mut self) -> Result<i32> {
        Ok(raw_to_millicelsius(self.read_temp_raw_async().await?))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Ok(raw_to_temp_c_x100(self.read_temp_raw_async().await?))
    }

    async fn read_u8_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn write_u8_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Lm75<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Lm75::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_validation_matches_hardware_range() {
        for addr in 0x00u8..=0xFF {
            let expected = (0x48..=0x4F).contains(&addr);
            assert_eq!(is_valid_address(addr), expected);
        }
    }

    #[test]
    fn raw_to_millicelsius_matches_datasheet_table_6() {
        // NXP LM75B Datasheet Rev. 6, Table 6 reference points.
        assert_eq!(raw_to_millicelsius(0x7FF0), 127_875); // +127.875 °C
        assert_eq!(raw_to_millicelsius(0x7FE0), 127_875); // +127.875 °C (low 5 bits zero)
        assert_eq!(raw_to_millicelsius(0x7D00), 125_000); // +125.000 °C
        assert_eq!(raw_to_millicelsius(0x1900), 25_000); // +25.000 °C
        assert_eq!(raw_to_millicelsius(0x0020), 125); // +0.125 °C
        assert_eq!(raw_to_millicelsius(0x0000), 0); // 0.000 °C
        assert_eq!(raw_to_millicelsius(0xFFE0), -125); // -0.125 °C
        assert_eq!(raw_to_millicelsius(0xE700), -25_000); // -25.000 °C
        assert_eq!(raw_to_millicelsius(0xC900), -55_000); // -55.000 °C
        assert_eq!(raw_to_millicelsius(0x8000), -128_000); // -128.000 °C

        // Low 5 bits [4:0] are ignored for both positive and negative values.
        assert_eq!(raw_to_millicelsius(0x191F), 25_000);
        assert_eq!(raw_to_millicelsius(0x001F), 0);
        assert_eq!(raw_to_millicelsius(0xFFFF), -125);
        assert_eq!(raw_to_millicelsius(0x801F), -128_000);
    }

    #[test]
    fn raw_to_temp_c_x100_rounds_half_away_from_zero() {
        assert_eq!(raw_to_temp_c_x100(0x7FF0), 12_788); // +127.875 °C -> +127.88 °C
        assert_eq!(raw_to_temp_c_x100(0x1900), 2_500); // +25.00 °C
        assert_eq!(raw_to_temp_c_x100(0x0060), 38); // +0.375 °C -> +0.38 °C
        assert_eq!(raw_to_temp_c_x100(0x0040), 25); // +0.250 °C -> +0.25 °C
        assert_eq!(raw_to_temp_c_x100(0x0020), 13); // +0.125 °C -> +0.13 °C
        assert_eq!(raw_to_temp_c_x100(0x0000), 0);
        assert_eq!(raw_to_temp_c_x100(0xFFE0), -13); // -0.125 °C -> -0.13 °C
        assert_eq!(raw_to_temp_c_x100(0xFFC0), -25); // -0.250 °C -> -0.25 °C
        assert_eq!(raw_to_temp_c_x100(0xFFA0), -38); // -0.375 °C -> -0.38 °C
        assert_eq!(raw_to_temp_c_x100(0xE700), -2_500); // -25.00 °C
        assert_eq!(raw_to_temp_c_x100(0xC900), -5_500); // -55.00 °C
        assert_eq!(raw_to_temp_c_x100(0x8000), -12_800); // -128.00 °C

        // Exhaustive check across all 2048 11-bit signed temperature codes.
        for counts in -1024i16..=1023i16 {
            let raw = (counts << 5) as u16;
            let mc = raw_to_millicelsius(raw);
            let expected = if mc >= 0 {
                ((mc + 5) / 10) as i16
            } else {
                ((mc - 5) / 10) as i16
            };
            assert_eq!(raw_to_temp_c_x100(raw), expected);
        }
    }

    #[test]
    fn threshold_conversions_match_datasheet_and_validate_range() {
        // Datasheet defaults and signed examples.
        assert_eq!(threshold_half_c_to_raw(160), Ok(0x5000)); // +80.0 °C (TOS default)
        assert_eq!(threshold_half_c_to_raw(150), Ok(0x4B00)); // +75.0 °C (THYST default)
        assert_eq!(threshold_half_c_to_raw(-51), Ok(0xE680)); // -25.5 °C
        assert_eq!(threshold_half_c_to_raw(-110), Ok(0xC900)); // -55.0 °C
        assert_eq!(threshold_half_c_to_raw(255), Ok(0x7F80)); // +127.5 °C
        assert_eq!(threshold_half_c_to_raw(-256), Ok(0x8000)); // -128.0 °C
        assert_eq!(threshold_half_c_to_raw(1), Ok(0x0080)); // +0.5 °C
        assert_eq!(threshold_half_c_to_raw(-1), Ok(0xFF80)); // -0.5 °C
        assert_eq!(threshold_half_c_to_raw(0), Ok(0x0000));
        assert_eq!(threshold_half_c_to_raw(256), Err(Status::INVALID_ARGUMENT));
        assert_eq!(threshold_half_c_to_raw(-257), Err(Status::INVALID_ARGUMENT));

        // Millicelsius rounding to nearest 500 m°C (half away from zero) and bounds.
        assert_eq!(millicelsius_to_threshold_raw(80_000), Ok(0x5000));
        assert_eq!(millicelsius_to_threshold_raw(75_000), Ok(0x4B00));
        assert_eq!(millicelsius_to_threshold_raw(-25_500), Ok(0xE680));
        assert_eq!(millicelsius_to_threshold_raw(-55_000), Ok(0xC900));
        assert_eq!(millicelsius_to_threshold_raw(249), Ok(0x0000));
        assert_eq!(millicelsius_to_threshold_raw(250), Ok(0x0080));
        assert_eq!(millicelsius_to_threshold_raw(-249), Ok(0x0000));
        assert_eq!(millicelsius_to_threshold_raw(-250), Ok(0xFF80));
        assert_eq!(millicelsius_to_threshold_raw(127_500), Ok(0x7F80));
        assert_eq!(millicelsius_to_threshold_raw(-128_000), Ok(0x8000));
        assert_eq!(
            millicelsius_to_threshold_raw(127_501),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            millicelsius_to_threshold_raw(-128_001),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            millicelsius_to_threshold_raw(i32::MAX),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            millicelsius_to_threshold_raw(i32::MIN),
            Err(Status::INVALID_ARGUMENT)
        );

        // Decoding ignores low 7 bits [6:0].
        assert_eq!(threshold_raw_to_millicelsius(reg::TOS_DEFAULT), 80_000);
        assert_eq!(threshold_raw_to_millicelsius(reg::THYST_DEFAULT), 75_000);
        assert_eq!(threshold_raw_to_millicelsius(0xE680), -25_500);
        assert_eq!(threshold_raw_to_millicelsius(0xC900), -55_000);
        assert_eq!(threshold_raw_to_millicelsius(0x7FFF), 127_500);
        assert_eq!(threshold_raw_to_millicelsius(0x807F), -128_000);
    }

    #[test]
    fn config_encode_decode_round_trip_and_reserved_masking() {
        assert_eq!(Config::default().encode(), reg::CONF_DEFAULT);
        assert_eq!(Config::new(), Config::default());

        let all_set = Config {
            fault_queue: FaultQueue::F6,
            os_polarity: OsPolarity::ActiveHigh,
            os_mode: OsMode::Interrupt,
            shutdown: true,
        };
        assert_eq!(all_set.encode(), 0x1F);
        assert_eq!(Config::decode(0x1F), all_set);
        // Reserved bits [7:5] are ignored on decode and never set on encode.
        assert_eq!(Config::decode(0xFF), all_set);
        assert_eq!(Config::decode(0xE0), Config::default());

        for raw in 0x00u8..=0xFF {
            let decoded = Config::decode(raw);
            assert_eq!(decoded.encode(), raw & 0x1F);
        }
    }
}
