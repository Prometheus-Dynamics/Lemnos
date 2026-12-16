//! Generic, board-agnostic Microchip EMC2101 / EMC2101-R SMBus/I2C PWM fan controller and
//! dual-channel temperature monitor driver (`0x4C` default 7-bit address).
//!
//! Status: `untested on board`.
//!
//! Controls 6-bit PWM fan duty (`0..=63` steps mapped from `0..=1_000` permille), reads 16-bit
//! tachometer counts converted to RPM, programs the 8-entry hardware temperature-to-fan-speed
//! lookup table (LUT) with hysteresis, and reads both the internal 8-bit sensor (1 °C/LSB) and
//! external 11-bit diode sensor (0.125 °C/LSB). Uses pure 32-bit integer arithmetic with zero
//! floating-point operations, zero 64-bit divisions, and zero steady-state allocations.
//! Implements [`FanControl`] and [`TempSensor`] (plus [`AsyncFanControl`] and [`AsyncTempSensor`]
//! under `feature = "async"`).
//!
//! Register addresses (`INT_TEMP = 0x00` through `REVISION = 0xFF`), bitfields (`CONFIG`,
//! `FAN_CONFIG`, `STATUS`), product/manufacturer IDs (`0x16` / `0x28`, `0x5D`), byte-latching
//! read order (`TACH_LO` before `TACH_HI`, `EXT_TEMP_HI` before `EXT_TEMP_LO`), and tachometer
//! conversion (`RPM = 5_400_000 / tach_count`, Eq. 5-1) follow the Microchip EMC2101 Datasheet
//! (DS20006053C).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_pwm_fan::AsyncFanControl;
pub use lemnos_contract_pwm_fan::{FanControl, MAX_DUTY_PERMILLE};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the EMC2101 (`0x4C`).
pub const DEFAULT_ADDRESS: u8 = 0x4C;
/// Product ID register value for the standard EMC2101 (`0x16`).
pub const PRODUCT_ID_EMC2101: u8 = 0x16;
/// Product ID register value for the EMC2101-R (`0x28`).
pub const PRODUCT_ID_EMC2101_R: u8 = 0x28;
/// Manufacturer ID register value for Microchip / SMSC (`0x5D`).
pub const MANUFACTURER_ID: u8 = 0x5D;
/// Maximum 6-bit fan duty step (`63` = 100%).
pub const MAX_FAN_STEP: u8 = 63;
/// Number of temperature/speed pairs in the hardware fan lookup table (`8`).
pub const LUT_LEN: usize = 8;
/// Tachometer RPM numerator (`5_400_000`, DS20006053C Eq. 5-1: 360 kHz tach clock, 2 pulses/rev).
pub const TACH_RPM_NUMERATOR: u32 = 5_400_000;

/// EMC2101 register addresses and bitfield masks (Microchip EMC2101 Datasheet, DS20006053C).
pub mod reg {
    /// Internal temperature high byte (signed 8-bit, `1 °C/LSB`).
    pub const INT_TEMP: u8 = 0x00;
    /// External diode temperature high byte (signed 8-bit integer part; reading latches `EXT_TEMP_LO`).
    pub const EXT_TEMP_HI: u8 = 0x01;
    /// Status flags register.
    pub const STATUS: u8 = 0x02;
    /// Main configuration register.
    pub const CONFIG: u8 = 0x03;
    /// Temperature conversion rate register.
    pub const CONV_RATE: u8 = 0x04;
    /// External diode temperature low byte (fractional bits `7..=5`, `0.125 °C/LSB`).
    pub const EXT_TEMP_LO: u8 = 0x10;
    /// Tachometer count low byte (reading latches `TACH_HI`).
    pub const TACH_LO: u8 = 0x46;
    /// Tachometer count high byte.
    pub const TACH_HI: u8 = 0x47;
    /// Tachometer minimum speed limit low byte.
    pub const TACH_LIMIT_LO: u8 = 0x48;
    /// Tachometer minimum speed limit high byte.
    pub const TACH_LIMIT_HI: u8 = 0x49;
    /// Fan configuration register (`PROG`, `POLARITY`, `CLK_SEL`, `CLK_OVR`).
    pub const FAN_CONFIG: u8 = 0x4A;
    /// Fan spin-up configuration register.
    pub const FAN_SPINUP: u8 = 0x4B;
    /// Direct 6-bit fan duty setting (`0..=63`).
    pub const FAN_SETTING: u8 = 0x4C;
    /// PWM base frequency register.
    pub const PWM_FREQ: u8 = 0x4D;
    /// PWM frequency divide register.
    pub const PWM_DIV: u8 = 0x4E;
    /// Fan lookup table temperature hysteresis in °C.
    pub const LUT_HYSTERESIS: u8 = 0x4F;
    /// First register of the 8-entry lookup table (`0x50..=0x5F`, pairs `[temp_i, speed_i]`).
    pub const LUT_BASE: u8 = 0x50;
    /// Product ID register (`0x16` EMC2101, `0x28` EMC2101-R).
    pub const PRODUCT_ID: u8 = 0xFD;
    /// Manufacturer ID register (`0x5D`).
    pub const MANUFACTURER_ID: u8 = 0xFE;
    /// Silicon revision register.
    pub const REVISION: u8 = 0xFF;

    /// `CONFIG` bit 2 (`ALT_TCH`): `1` configures the ALERT/TACH pin as tachometer input.
    pub const CFG_ALT_TACH: u8 = 0x04;
    /// `CONFIG` bit 4 (`DAC`): `0` selects PWM output mode, `1` selects DAC output mode.
    pub const CFG_DAC_MODE: u8 = 0x10;
    /// `CONFIG` bit 6 (`STANDBY`): `1` places the device in low-power standby mode.
    pub const CFG_STANDBY: u8 = 0x40;

    /// `FAN_CONFIG` bit 5 (`PROG`): `1` enables direct `FAN_SETTING` control and LUT writes; `0` activates the LUT.
    pub const FAN_CFG_PROG: u8 = 0x20;
    /// `FAN_CONFIG` bit 4 (`POLARITY`): `1` inverts PWM output polarity.
    pub const FAN_CFG_POLARITY: u8 = 0x10;
    /// `FAN_CONFIG` bit 3 (`CLK_SEL`): base PWM clock selection.
    pub const FAN_CFG_CLK_SEL: u8 = 0x08;
    /// `FAN_CONFIG` bit 2 (`CLK_OVR`): enables `PWM_DIV` clock divider override.
    pub const FAN_CFG_CLK_OVR: u8 = 0x04;

    /// `STATUS` bit 2 (`EXT_FAULT`): external temperature diode fault (open or short).
    pub const STATUS_EXT_FAULT: u8 = 0x04;
    /// `STATUS` bit 0 (`TACH`): tachometer count exceeded `TACH_LIMIT`.
    pub const STATUS_TACH_LIMIT: u8 = 0x01;
}

/// Silicon variant decoded from `PRODUCT_ID` (`0xFD`) and `MANUFACTURER_ID` (`0xFE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Variant {
    /// Standard EMC2101 (`PRODUCT_ID = 0x16`).
    Emc2101,
    /// EMC2101-R (`PRODUCT_ID = 0x28`).
    Emc2101R,
}

impl Variant {
    /// Decodes a silicon variant from `(product_id, mfg_id)`.
    ///
    /// Returns `Err(Status::NO_DEVICE)` if `mfg_id != 0x5D` or `product_id` is unrecognized.
    pub const fn from_ids(product_id: u8, mfg_id: u8) -> Result<Self> {
        if mfg_id != MANUFACTURER_ID {
            return Err(Status::NO_DEVICE);
        }
        match product_id {
            PRODUCT_ID_EMC2101 => Ok(Self::Emc2101),
            PRODUCT_ID_EMC2101_R => Ok(Self::Emc2101R),
            _ => Err(Status::NO_DEVICE),
        }
    }
}

/// Temperature channel read by [`TempSensor::read_temp_c_x100`] and
/// [`AsyncTempSensor::read_temp_c_x100_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TempSource {
    /// On-die internal temperature sensor (`INT_TEMP`, 1 °C resolution).
    Internal,
    /// Remote external diode temperature sensor (`EXT_TEMP`, 0.125 °C resolution).
    #[default]
    External,
}

/// One temperature-to-duty entry in the 8-entry hardware lookup table (`0x50..=0x5F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LutEntry {
    /// Temperature threshold in whole degrees Celsius (`0..=127`).
    pub temp_c: u8,
    /// 6-bit fan duty step (`0..=63`).
    pub duty_step: u8,
}

impl LutEntry {
    /// Maximum valid LUT temperature threshold in degrees Celsius (`127`, 7-bit register field).
    pub const MAX_TEMP_C: u8 = 127;

    /// Builds a validated LUT entry from `temp_c` (`0..=127`) and duty `permille` (`0..=1_000`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `temp_c > 127` or `permille > 1_000`.
    pub const fn from_permille(temp_c: u8, permille: u16) -> Result<Self> {
        if temp_c > Self::MAX_TEMP_C {
            return Err(Status::INVALID_ARGUMENT);
        }
        let duty_step = match permille_to_step(permille) {
            Ok(step) => step,
            Err(status) => return Err(status),
        };
        Ok(Self { temp_c, duty_step })
    }
}

/// Driver configuration for [`Emc2101::new`] and [`Emc2101::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x08..=0x77`, default `0x4C`).
    pub address: u8,
    /// Enable tachometer input on the ALERT/TACH pin (`CONFIG.ALT_TCH = 1`).
    pub enable_tach: bool,
    /// Invert PWM output polarity (`FAN_CONFIG.POLARITY = 1`).
    pub invert_pwm: bool,
    /// Temperature channel returned by [`TempSensor::read_temp_c_x100`].
    pub temp_source: TempSource,
}

impl SensorConfig {
    /// Default configuration: address `0x4C`, tachometer enabled, non-inverted PWM, external diode.
    pub const fn new() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            enable_tach: true,
            invert_pwm: false,
            temp_source: TempSource::External,
        }
    }

    /// Sets [`SensorConfig::address`].
    pub const fn with_address(mut self, address: u8) -> Self {
        self.address = address;
        self
    }

    /// Sets [`SensorConfig::enable_tach`].
    pub const fn with_enable_tach(mut self, enable_tach: bool) -> Self {
        self.enable_tach = enable_tach;
        self
    }

    /// Sets [`SensorConfig::invert_pwm`].
    pub const fn with_invert_pwm(mut self, invert_pwm: bool) -> Self {
        self.invert_pwm = invert_pwm;
        self
    }

    /// Sets [`SensorConfig::temp_source`].
    pub const fn with_temp_source(mut self, temp_source: TempSource) -> Self {
        self.temp_source = temp_source;
        self
    }
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts a fan duty cycle in permille (`0..=1_000`) to a rounded 6-bit EMC2101 fan step
/// (`0..=63`) using pure 32-bit integer arithmetic.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if `permille > 1_000`.
pub const fn permille_to_step(permille: u16) -> Result<u8> {
    if permille > MAX_DUTY_PERMILLE {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok((((permille as u32) * 63 + 500) / 1_000) as u8)
}

/// Converts a 6-bit EMC2101 fan duty step (`0..=63`) to rounded permille (`0..=1_000`) using
/// pure 32-bit integer arithmetic. Values above `63` are clamped to `63`.
pub const fn step_to_permille(step: u8) -> u16 {
    let s = if step > MAX_FAN_STEP {
        MAX_FAN_STEP
    } else {
        step
    };
    (((s as u32) * 1_000 + 31) / 63) as u16
}

/// Converts a raw 16-bit tachometer count (`TACH_HI << 8 | TACH_LO`) to rounded RPM using pure
/// 32-bit integer arithmetic (DS20006053C Eq. 5-1: `5_400_000 / count`).
///
/// Returns `0` when `count == 0` or `count == 0xFFFF` (fan stalled or below minimum speed).
pub const fn tach_count_to_rpm(count: u16) -> u32 {
    if count == 0 || count == 0xFFFF {
        0
    } else {
        (TACH_RPM_NUMERATOR + (count as u32) / 2) / (count as u32)
    }
}

/// Converts an 8-bit signed internal temperature register value (`INT_TEMP`, `1 °C/LSB`) to
/// millidegrees Celsius (`m°C`).
pub const fn int_temp_raw_to_mc(raw: u8) -> i32 {
    ((raw as i8) as i32) * 1_000
}

/// Converts an 11-bit signed external diode temperature pair (`EXT_TEMP_HI`, `EXT_TEMP_LO`,
/// `0.125 °C/LSB`) to exact millidegrees Celsius (`m°C`).
pub const fn ext_temp_raw_to_mc(hi: u8, lo: u8) -> i32 {
    ((((hi as i8) as i32) << 3) | ((lo >> 5) as i32)) * 125
}

/// Converts millidegrees Celsius (`m°C`) to hundredths of a degree Celsius (`°C * 100`), rounded
/// half away from zero, saturating to `i16::MIN..=i16::MAX`.
pub const fn mc_to_c_x100(mc: i32) -> i16 {
    let rounded = if mc >= 0 {
        mc.saturating_add(5) / 10
    } else {
        mc.saturating_sub(5) / 10
    };
    if rounded > (i16::MAX as i32) {
        i16::MAX
    } else if rounded < (i16::MIN as i32) {
        i16::MIN
    } else {
        rounded as i16
    }
}

const fn validate_lut(entries: &[LutEntry; LUT_LEN]) -> Result<()> {
    let mut i = 0;
    while i < LUT_LEN {
        if entries[i].temp_c > LutEntry::MAX_TEMP_C || entries[i].duty_step > MAX_FAN_STEP {
            return Err(Status::INVALID_ARGUMENT);
        }
        i += 1;
    }
    Ok(())
}

/// Generic Microchip EMC2101 / EMC2101-R I2C PWM fan controller and temperature sensor driver.
#[derive(Debug)]
pub struct Emc2101<I> {
    bus: I,
    config: SensorConfig,
    variant: Option<Variant>,
}

impl<I> Emc2101<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            config,
            variant: None,
        })
    }

    /// Creates a new driver with [`SensorConfig::new`] (`0x4C`, tachometer enabled, non-inverted
    /// PWM, external diode) without touching hardware.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            config: SensorConfig::new(),
            variant: None,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the silicon variant detected by the last successful [`probe`](Self::probe) or
    /// [`init`](Self::init), if any.
    pub const fn variant(&self) -> Option<Variant> {
        self.variant
    }

    /// Returns `true` if tachometer sensing is enabled in configuration.
    pub const fn tach_enabled(&self) -> bool {
        self.config.enable_tach
    }

    /// Returns the active [`TempSource`] used by [`TempSensor::read_temp_c_x100`].
    pub const fn temp_source(&self) -> TempSource {
        self.config.temp_source
    }

    /// Selects which temperature channel [`TempSensor::read_temp_c_x100`] reads.
    pub fn set_temp_source(&mut self, source: TempSource) {
        self.config.temp_source = source;
    }

    /// Returns a copy of the active [`SensorConfig`].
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

    const fn encode_config(&self) -> u8 {
        if self.config.enable_tach {
            reg::CFG_ALT_TACH
        } else {
            0
        }
    }

    const fn encode_fan_config(&self, prog: bool) -> u8 {
        let mut val = 0u8;
        if prog {
            val |= reg::FAN_CFG_PROG;
        }
        if self.config.invert_pwm {
            val |= reg::FAN_CFG_POLARITY;
        }
        val
    }
}

impl<I: I2c> Emc2101<I> {
    fn read_u8(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn write_u8(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .map_err(i2c_status)
    }

    /// Reads `PRODUCT_ID` (`0xFD`) and `MANUFACTURER_ID` (`0xFE`) and validates the chip.
    ///
    /// Returns `Err(Status::NO_DEVICE)` on ID mismatch.
    pub fn probe(&mut self) -> Result<Variant> {
        let product_id = self.read_u8(reg::PRODUCT_ID)?;
        let mfg_id = self.read_u8(reg::MANUFACTURER_ID)?;
        let variant = Variant::from_ids(product_id, mfg_id)?;
        self.variant = Some(variant);
        Ok(variant)
    }

    /// Probes the chip, writes `CONFIG` (enabling `ALT_TACH` when configured, PWM mode, active),
    /// and writes `FAN_CONFIG` (`PROG = 1` for direct PWM control plus configured polarity).
    pub fn init(&mut self) -> Result<Variant> {
        let variant = self.probe()?;
        self.write_u8(reg::CONFIG, self.encode_config())?;
        self.write_u8(reg::FAN_CONFIG, self.encode_fan_config(true))?;
        Ok(variant)
    }

    /// Writes a direct 6-bit fan duty step (`0..=63`) to `FAN_SETTING` (`0x4C`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `step > 63`.
    pub fn set_duty_step(&mut self, step: u8) -> Result<()> {
        if step > MAX_FAN_STEP {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u8(reg::FAN_SETTING, step)
    }

    /// Writes a fan duty cycle in permille (`0..=1_000`) to `FAN_SETTING` (`0x4C`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `permille > 1_000`.
    pub fn set_duty_permille(&mut self, permille: u16) -> Result<()> {
        let step = permille_to_step(permille)?;
        self.set_duty_step(step)
    }

    /// Reads the current 6-bit fan duty step from `FAN_SETTING` (`0x4C`, masked to `0..=63`).
    pub fn read_duty_step(&mut self) -> Result<u8> {
        Ok(self.read_u8(reg::FAN_SETTING)? & MAX_FAN_STEP)
    }

    /// Reads the current fan duty cycle in permille (`0..=1_000`).
    pub fn read_duty_permille(&mut self) -> Result<u16> {
        Ok(step_to_permille(self.read_duty_step()?))
    }

    /// Reads the raw 16-bit tachometer count (`TACH_LO` then `TACH_HI` per DS20006053C latching
    /// order so reading `TACH_LO` locks `TACH_HI`).
    pub fn read_tach_raw(&mut self) -> Result<u16> {
        let lo = self.read_u8(reg::TACH_LO)?;
        let hi = self.read_u8(reg::TACH_HI)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Reads fan speed in RPM, or `Ok(None)` if tachometer sensing is disabled in configuration.
    pub fn read_rpm(&mut self) -> Result<Option<u32>> {
        if !self.config.enable_tach {
            return Ok(None);
        }
        Ok(Some(tach_count_to_rpm(self.read_tach_raw()?)))
    }

    /// Programs all 8 hardware lookup table entries (`0x50..=0x5F`) and `LUT_HYSTERESIS` (`0x4F`).
    ///
    /// Validates every entry (`temp_c <= 127`, `duty_step <= 63`) before touching the I2C bus.
    /// Sets `FAN_CONFIG.PROG = 1` before writing the table, and clears `PROG = 0` after writing
    /// when `activate_lut` is `true`.
    pub fn write_lut(
        &mut self,
        entries: &[LutEntry; LUT_LEN],
        hysteresis_c: u8,
        activate_lut: bool,
    ) -> Result<()> {
        validate_lut(entries)?;
        let fan_cfg = self.read_u8(reg::FAN_CONFIG)?;
        self.write_u8(reg::FAN_CONFIG, fan_cfg | reg::FAN_CFG_PROG)?;
        for (i, entry) in entries.iter().enumerate() {
            let base = reg::LUT_BASE + (i as u8) * 2;
            self.write_u8(base, entry.temp_c)?;
            self.write_u8(base + 1, entry.duty_step)?;
        }
        self.write_u8(reg::LUT_HYSTERESIS, hysteresis_c)?;
        if activate_lut {
            self.write_u8(reg::FAN_CONFIG, fan_cfg & !reg::FAN_CFG_PROG)?;
        }
        Ok(())
    }

    /// Reads the internal die temperature (`INT_TEMP`, `0x00`) in millidegrees Celsius (`m°C`).
    pub fn read_internal_temp_mc(&mut self) -> Result<i32> {
        Ok(int_temp_raw_to_mc(self.read_u8(reg::INT_TEMP)?))
    }

    /// Reads the external diode temperature (`EXT_TEMP_HI` then `EXT_TEMP_LO` per DS20006053C
    /// latching order) in millidegrees Celsius (`m°C`).
    pub fn read_external_temp_mc(&mut self) -> Result<i32> {
        let hi = self.read_u8(reg::EXT_TEMP_HI)?;
        let lo = self.read_u8(reg::EXT_TEMP_LO)?;
        Ok(ext_temp_raw_to_mc(hi, lo))
    }

    /// Reads the selected [`TempSource`] temperature in hundredths of a degree Celsius (`°C * 100`).
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let mc = match self.config.temp_source {
            TempSource::Internal => self.read_internal_temp_mc()?,
            TempSource::External => self.read_external_temp_mc()?,
        };
        Ok(mc_to_c_x100(mc))
    }

    /// Reads the `STATUS` (`0x02`) register flags.
    pub fn read_status(&mut self) -> Result<u8> {
        self.read_u8(reg::STATUS)
    }
}

impl<I: I2c> FanControl for Emc2101<I> {
    fn set_duty_permille(&mut self, permille: u16) -> Result<()> {
        Emc2101::set_duty_permille(self, permille)
    }

    fn duty_permille(&mut self) -> Result<u16> {
        Emc2101::read_duty_permille(self)
    }

    fn read_rpm(&mut self) -> Result<Option<u32>> {
        Emc2101::read_rpm(self)
    }
}

impl<I: I2c> TempSensor for Emc2101<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Emc2101::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Emc2101<I> {
    async fn read_u8_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn write_u8_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<Variant> {
        let product_id = self.read_u8_async(reg::PRODUCT_ID).await?;
        let mfg_id = self.read_u8_async(reg::MANUFACTURER_ID).await?;
        let variant = Variant::from_ids(product_id, mfg_id)?;
        self.variant = Some(variant);
        Ok(variant)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self) -> Result<Variant> {
        let variant = self.probe_async().await?;
        self.write_u8_async(reg::CONFIG, self.encode_config())
            .await?;
        self.write_u8_async(reg::FAN_CONFIG, self.encode_fan_config(true))
            .await?;
        Ok(variant)
    }

    /// Async twin of [`set_duty_step`](Self::set_duty_step).
    pub async fn set_duty_step_async(&mut self, step: u8) -> Result<()> {
        if step > MAX_FAN_STEP {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u8_async(reg::FAN_SETTING, step).await
    }

    /// Async twin of [`set_duty_permille`](Self::set_duty_permille).
    pub async fn set_duty_permille_async(&mut self, permille: u16) -> Result<()> {
        let step = permille_to_step(permille)?;
        self.set_duty_step_async(step).await
    }

    /// Async twin of [`read_duty_step`](Self::read_duty_step).
    pub async fn read_duty_step_async(&mut self) -> Result<u8> {
        Ok(self.read_u8_async(reg::FAN_SETTING).await? & MAX_FAN_STEP)
    }

    /// Async twin of [`read_duty_permille`](Self::read_duty_permille).
    pub async fn read_duty_permille_async(&mut self) -> Result<u16> {
        Ok(step_to_permille(self.read_duty_step_async().await?))
    }

    /// Async twin of [`read_tach_raw`](Self::read_tach_raw).
    pub async fn read_tach_raw_async(&mut self) -> Result<u16> {
        let lo = self.read_u8_async(reg::TACH_LO).await?;
        let hi = self.read_u8_async(reg::TACH_HI).await?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Async twin of [`read_rpm`](Self::read_rpm).
    pub async fn read_rpm_async(&mut self) -> Result<Option<u32>> {
        if !self.config.enable_tach {
            return Ok(None);
        }
        Ok(Some(tach_count_to_rpm(self.read_tach_raw_async().await?)))
    }

    /// Async twin of [`write_lut`](Self::write_lut).
    pub async fn write_lut_async(
        &mut self,
        entries: &[LutEntry; LUT_LEN],
        hysteresis_c: u8,
        activate_lut: bool,
    ) -> Result<()> {
        validate_lut(entries)?;
        let fan_cfg = self.read_u8_async(reg::FAN_CONFIG).await?;
        self.write_u8_async(reg::FAN_CONFIG, fan_cfg | reg::FAN_CFG_PROG)
            .await?;
        for (i, entry) in entries.iter().enumerate() {
            let base = reg::LUT_BASE + (i as u8) * 2;
            self.write_u8_async(base, entry.temp_c).await?;
            self.write_u8_async(base + 1, entry.duty_step).await?;
        }
        self.write_u8_async(reg::LUT_HYSTERESIS, hysteresis_c)
            .await?;
        if activate_lut {
            self.write_u8_async(reg::FAN_CONFIG, fan_cfg & !reg::FAN_CFG_PROG)
                .await?;
        }
        Ok(())
    }

    /// Async twin of [`read_internal_temp_mc`](Self::read_internal_temp_mc).
    pub async fn read_internal_temp_mc_async(&mut self) -> Result<i32> {
        Ok(int_temp_raw_to_mc(self.read_u8_async(reg::INT_TEMP).await?))
    }

    /// Async twin of [`read_external_temp_mc`](Self::read_external_temp_mc).
    pub async fn read_external_temp_mc_async(&mut self) -> Result<i32> {
        let hi = self.read_u8_async(reg::EXT_TEMP_HI).await?;
        let lo = self.read_u8_async(reg::EXT_TEMP_LO).await?;
        Ok(ext_temp_raw_to_mc(hi, lo))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let mc = match self.config.temp_source {
            TempSource::Internal => self.read_internal_temp_mc_async().await?,
            TempSource::External => self.read_external_temp_mc_async().await?,
        };
        Ok(mc_to_c_x100(mc))
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<u8> {
        self.read_u8_async(reg::STATUS).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFanControl for Emc2101<I> {
    async fn set_duty_permille_async(&mut self, permille: u16) -> Result<()> {
        Emc2101::set_duty_permille_async(self, permille).await
    }

    async fn duty_permille_async(&mut self) -> Result<u16> {
        Emc2101::read_duty_permille_async(self).await
    }

    async fn read_rpm_async(&mut self) -> Result<Option<u32>> {
        Emc2101::read_rpm_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Emc2101<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Emc2101::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_decodes_known_ids_and_rejects_mismatches() {
        assert_eq!(
            Variant::from_ids(PRODUCT_ID_EMC2101, MANUFACTURER_ID),
            Ok(Variant::Emc2101)
        );
        assert_eq!(
            Variant::from_ids(PRODUCT_ID_EMC2101_R, MANUFACTURER_ID),
            Ok(Variant::Emc2101R)
        );
        assert_eq!(
            Variant::from_ids(0x00, MANUFACTURER_ID),
            Err(Status::NO_DEVICE)
        );
        assert_eq!(
            Variant::from_ids(PRODUCT_ID_EMC2101, 0x00),
            Err(Status::NO_DEVICE)
        );
        assert_eq!(Variant::from_ids(0xFF, 0xFF), Err(Status::NO_DEVICE));
    }

    #[test]
    fn permille_and_step_conversions_round_and_clamp() {
        assert_eq!(permille_to_step(0), Ok(0));
        assert_eq!(permille_to_step(500), Ok(32));
        assert_eq!(permille_to_step(1_000), Ok(63));
        assert_eq!(permille_to_step(1_001), Err(Status::INVALID_ARGUMENT));
        assert_eq!(permille_to_step(u16::MAX), Err(Status::INVALID_ARGUMENT));

        assert_eq!(step_to_permille(0), 0);
        assert_eq!(step_to_permille(31), 492);
        assert_eq!(step_to_permille(32), 508);
        assert_eq!(step_to_permille(63), 1_000);
        assert_eq!(step_to_permille(64), 1_000);
        assert_eq!(step_to_permille(u8::MAX), 1_000);
    }

    #[test]
    fn tach_count_to_rpm_matches_eq_5_1_and_handles_stalls() {
        assert_eq!(tach_count_to_rpm(0), 0);
        assert_eq!(tach_count_to_rpm(0xFFFF), 0);
        assert_eq!(tach_count_to_rpm(2_700), 2_000);
        assert_eq!(tach_count_to_rpm(1_800), 3_000);
        assert_eq!(tach_count_to_rpm(5_400), 1_000);
        assert_eq!(tach_count_to_rpm(1_000), 5_400);
        assert_eq!(tach_count_to_rpm(0xFFFE), 82);
        assert_eq!(tach_count_to_rpm(1), TACH_RPM_NUMERATOR);
    }

    #[test]
    fn internal_and_external_temperature_math_handles_positive_and_negative() {
        assert_eq!(int_temp_raw_to_mc(0x00), 0);
        assert_eq!(int_temp_raw_to_mc(25), 25_000);
        assert_eq!(int_temp_raw_to_mc(127), 127_000);
        assert_eq!(int_temp_raw_to_mc(0xFF), -1_000);
        assert_eq!(int_temp_raw_to_mc(0xC0), -64_000);
        assert_eq!(int_temp_raw_to_mc(0x80), -128_000);

        // External 11-bit signed (0.125 °C/LSB)
        assert_eq!(ext_temp_raw_to_mc(0x00, 0x00), 0);
        assert_eq!(ext_temp_raw_to_mc(0x00, 0x20), 125); // +0.125 °C
        assert_eq!(ext_temp_raw_to_mc(0x19, 0x20), 25_125); // +25.125 °C
        assert_eq!(ext_temp_raw_to_mc(0x19, 0xE0), 25_875); // +25.875 °C
        assert_eq!(ext_temp_raw_to_mc(0x19, 0x3F), 25_125); // lower 5 bits ignored
        assert_eq!(ext_temp_raw_to_mc(0x7F, 0xE0), 127_875); // +127.875 °C
        assert_eq!(ext_temp_raw_to_mc(0xFF, 0xE0), -125); // -0.125 °C
        assert_eq!(ext_temp_raw_to_mc(0xFF, 0x20), -875); // -0.875 °C
        assert_eq!(ext_temp_raw_to_mc(0xFF, 0x00), -1_000); // -1.000 °C
        assert_eq!(ext_temp_raw_to_mc(0xE6, 0xC0), -25_250); // -25.250 °C
        assert_eq!(ext_temp_raw_to_mc(0x80, 0x00), -128_000); // -128.000 °C
    }

    #[test]
    fn mc_to_c_x100_rounds_half_away_from_zero_and_saturates() {
        assert_eq!(mc_to_c_x100(0), 0);
        assert_eq!(mc_to_c_x100(4), 0);
        assert_eq!(mc_to_c_x100(5), 1);
        assert_eq!(mc_to_c_x100(-4), 0);
        assert_eq!(mc_to_c_x100(-5), -1);
        assert_eq!(mc_to_c_x100(25_125), 2_513);
        assert_eq!(mc_to_c_x100(-25_125), -2_513);
        assert_eq!(mc_to_c_x100(127_875), 12_788);
        assert_eq!(mc_to_c_x100(-128_000), -12_800);
        assert_eq!(mc_to_c_x100(i32::MAX), i16::MAX);
        assert_eq!(mc_to_c_x100(i32::MIN), i16::MIN);
    }

    #[test]
    fn lut_entry_and_sensor_config_const_builders_work() {
        const ENTRY: Result<LutEntry> = LutEntry::from_permille(45, 500);
        assert_eq!(
            ENTRY,
            Ok(LutEntry {
                temp_c: 45,
                duty_step: 32,
            })
        );
        assert_eq!(
            LutEntry::from_permille(128, 500),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            LutEntry::from_permille(45, 1_001),
            Err(Status::INVALID_ARGUMENT)
        );

        const CFG: SensorConfig = SensorConfig::new()
            .with_address(0x4D)
            .with_enable_tach(false)
            .with_invert_pwm(true)
            .with_temp_source(TempSource::Internal);
        assert_eq!(
            CFG,
            SensorConfig {
                address: 0x4D,
                enable_tach: false,
                invert_pwm: true,
                temp_source: TempSource::Internal,
            }
        );
        assert_eq!(SensorConfig::default(), SensorConfig::new());
    }
}
