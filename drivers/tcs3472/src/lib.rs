//! Generic, board-agnostic ams TCS34725 / TCS34727 RGBC color and ambient light sensor driver
//! over I2C (`0x29`, command-bit register protocol with auto-increment burst reads).
//!
//! Status: `untested on board`.
//!
//! Reads synchronized 16-bit clear, red, green, and blue ADC channels in a single 8-byte
//! auto-increment transaction (`0xA0 | CDATAL`) and computes illuminance in integer millilux
//! (`mlux`, `0.001 lux` units) using pure 32-bit integer arithmetic with zero floating-point
//! codegen, zero 64-bit divisions, and zero steady-state allocations. Implements
//! [`AmbientLight`] and (under `feature = "async"`) `AsyncAmbientLight`.
//!
//! Register addresses (`0x00..=0x1B`), command-register bit encoding (`0x80`, `0xA0`, `0xE6`),
//! part IDs (`0x44`, `0x4D`), integration-time step (`2.4 ms`), 2.4 ms power-on warm-up delay,
//! and interrupt persistence table follow the ams TCS3472 Datasheet (DS000390). The RGB-to-lux
//! coefficients (`R = 0.136`, `G = 1.000`, `B = -0.444`, device factor `DF = 310`) follow the
//! ams DN40 illuminance calculation note.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_ambient_light::AsyncAmbientLight;
pub use lemnos_contract_ambient_light::{AmbientLight, LightSample};
pub use lemnos_core::{Result, Status};

/// Fixed 7-bit I2C address of the TCS34725 and TCS34727.
pub const DEFAULT_ADDRESS: u8 = 0x29;

/// `ID` register (`0x12`) value for the TCS34725.
pub const ID_TCS34725: u8 = 0x44;
/// `ID` register (`0x12`) value for the TCS34727.
pub const ID_TCS34727: u8 = 0x4D;

/// Command register select bit (repeated-byte protocol: `COMMAND = 1`, `TYPE = 0b00`).
pub const CMD_BIT: u8 = 0x80;
/// Command register auto-increment protocol (`COMMAND = 1`, `TYPE = 0b01`).
pub const CMD_AUTO_INC: u8 = 0xA0;
/// Special function command that clears the RGBC channel interrupt (`0x80 | 0x60 | 0x06`).
pub const CMD_CLEAR_INT: u8 = 0xE6;

/// Oscillator warm-up delay after setting `ENABLE.PON` (datasheet minimum is 2.4 ms).
const PON_WARMUP_MS: u32 = 3;

/// TCS3472 5-bit register addresses and control/status bit masks (DS000390 Table 3).
pub mod reg {
    /// Enable states and interrupts (`AIEN`, `WEN`, `AEN`, `PON`).
    pub const ENABLE: u8 = 0x00;
    /// RGBC integration time (`256 - cycles`, 2.4 ms per cycle).
    pub const ATIME: u8 = 0x01;
    /// Wait time (`256 - cycles`, 2.4 ms or 28.8 ms per cycle).
    pub const WTIME: u8 = 0x03;
    /// Clear interrupt low threshold, low byte.
    pub const AILTL: u8 = 0x04;
    /// Clear interrupt low threshold, high byte.
    pub const AILTH: u8 = 0x05;
    /// Clear interrupt high threshold, low byte.
    pub const AIHTL: u8 = 0x06;
    /// Clear interrupt high threshold, high byte.
    pub const AIHTH: u8 = 0x07;
    /// Interrupt persistence filter (`APERS[3:0]`).
    pub const PERS: u8 = 0x0C;
    /// Wait-long configuration (`WLONG`).
    pub const CONFIG: u8 = 0x0D;
    /// Analog gain control (`AGAIN[1:0]`).
    pub const CONTROL: u8 = 0x0F;
    /// Device part identifier (`0x44` = TCS34725, `0x4D` = TCS34727).
    pub const ID: u8 = 0x12;
    /// Device status (`AINT`, `AVALID`).
    pub const STATUS: u8 = 0x13;
    /// Clear data, low byte.
    pub const CDATAL: u8 = 0x14;
    /// Clear data, high byte.
    pub const CDATAH: u8 = 0x15;
    /// Red data, low byte.
    pub const RDATAL: u8 = 0x16;
    /// Red data, high byte.
    pub const RDATAH: u8 = 0x17;
    /// Green data, low byte.
    pub const GDATAL: u8 = 0x18;
    /// Green data, high byte.
    pub const GDATAH: u8 = 0x19;
    /// Blue data, low byte.
    pub const BDATAL: u8 = 0x1A;
    /// Blue data, high byte.
    pub const BDATAH: u8 = 0x1B;

    /// `ENABLE` bit 4: RGBC clear-channel interrupt enable.
    pub const ENABLE_AIEN: u8 = 0x10;
    /// `ENABLE` bit 3: wait timer enable.
    pub const ENABLE_WEN: u8 = 0x08;
    /// `ENABLE` bit 1: RGBC ADC enable.
    pub const ENABLE_AEN: u8 = 0x02;
    /// `ENABLE` bit 0: internal oscillator power on.
    pub const ENABLE_PON: u8 = 0x01;

    /// `CONFIG` bit 1: multiply wait time (`WTIME`) by 12x.
    pub const CONFIG_WLONG: u8 = 0x02;

    /// `STATUS` bit 4: clear-channel interrupt asserted.
    pub const STATUS_AINT: u8 = 0x10;
    /// `STATUS` bit 0: RGBC integration cycle completed.
    pub const STATUS_AVALID: u8 = 0x01;
}

/// Silicon variant decoded from `ID` (`0x12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Variant {
    /// TCS34725 (`ID = 0x44`, VDD I2C interface).
    Tcs34725 = ID_TCS34725,
    /// TCS34727 (`ID = 0x4D`, 1.8 V I2C interface).
    Tcs34727 = ID_TCS34727,
}

impl Variant {
    /// Decodes a raw `ID` register byte, returning [`Status::NO_DEVICE`] if unrecognized.
    pub const fn from_id(id: u8) -> Result<Self> {
        match id {
            ID_TCS34725 => Ok(Self::Tcs34725),
            ID_TCS34727 => Ok(Self::Tcs34727),
            _ => Err(Status::NO_DEVICE),
        }
    }

    /// Returns the expected `ID` register byte (`0x44` or `0x4D`).
    pub const fn id(self) -> u8 {
        self as u8
    }
}

/// RGBC analog gain selection (`CONTROL[1:0]`, DS000390 Table 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Gain {
    /// 1x gain (`0x00`).
    #[default]
    X1 = 0x00,
    /// 4x gain (`0x01`).
    X4 = 0x01,
    /// 16x gain (`0x02`).
    X16 = 0x02,
    /// 60x gain (`0x03`).
    X60 = 0x03,
}

impl Gain {
    /// Returns the numeric gain multiplier (`1`, `4`, `16`, or `60`).
    pub const fn multiplier(self) -> u16 {
        match self {
            Self::X1 => 1,
            Self::X4 => 4,
            Self::X16 => 16,
            Self::X60 => 60,
        }
    }

    /// Returns the raw `CONTROL` register byte (`0x00..=0x03`).
    pub const fn raw(self) -> u8 {
        self as u8
    }
}

/// Raw `ATIME` register value controlling the RGBC integration window.
///
/// Integration runs for `256 - raw` cycles of `2.4 ms` (`2.4 ms` at `0xFF` to `614.4 ms` at `0x00`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IntegrationTime(pub u8);

impl IntegrationTime {
    /// 1 cycle (`2.4 ms`, max count `1_024`).
    pub const MS_2_4: Self = Self(0xFF);
    /// 10 cycles (`24.0 ms`, max count `10_240`).
    pub const MS_24: Self = Self(0xF6);
    /// 21 cycles (`50.4 ms`, max count `21_504`).
    pub const MS_50: Self = Self(0xEB);
    /// 42 cycles (`100.8 ms`, max count `43_008`).
    pub const MS_101: Self = Self(0xD6);
    /// 64 cycles (`153.6 ms`, max count `65_535`).
    pub const MS_154: Self = Self(0xC0);
    /// 256 cycles (`614.4 ms`, max count `65_535`).
    pub const MS_614: Self = Self(0x00);

    /// Builds an `ATIME` register value from an integration cycle count in `1..=256`.
    ///
    /// Returns [`Status::INVALID_ARGUMENT`] if `cycles` is `0` or greater than `256`.
    pub const fn from_cycles(cycles: u16) -> Result<Self> {
        if cycles == 0 || cycles > 256 {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self((256 - cycles) as u8))
    }

    /// Returns the number of 2.4 ms integration cycles (`1..=256`).
    pub const fn cycles(self) -> u16 {
        256 - (self.0 as u16)
    }

    /// Returns the integration duration in microseconds (`2_400..=614_400`).
    pub const fn integration_us(self) -> u32 {
        (self.cycles() as u32) * 2_400
    }

    /// Returns the maximum possible 16-bit ADC count for this integration window.
    pub const fn max_count(self) -> u16 {
        let count = (self.cycles() as u32) * 1_024;
        if count > (u16::MAX as u32) {
            u16::MAX
        } else {
            count as u16
        }
    }
}

impl Default for IntegrationTime {
    fn default() -> Self {
        Self::MS_154
    }
}

/// Interrupt persistence filter (`PERS[3:0]`, DS000390 Table 10).
///
/// Only the low four bits (`0x0F`) are written to hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Persistence(pub u8);

impl Persistence {
    /// Every RGBC cycle generates an interrupt (`0x00`).
    pub const EVERY_CYCLE: Self = Self(0x00);
    /// 1 clear-channel value outside thresholds (`0x01`).
    pub const CYCLES_1: Self = Self(0x01);
    /// 2 consecutive out-of-range values (`0x02`).
    pub const CYCLES_2: Self = Self(0x02);
    /// 3 consecutive out-of-range values (`0x03`).
    pub const CYCLES_3: Self = Self(0x03);
    /// 5 consecutive out-of-range values (`0x04`).
    pub const CYCLES_5: Self = Self(0x04);
    /// 10 consecutive out-of-range values (`0x05`).
    pub const CYCLES_10: Self = Self(0x05);
    /// 15 consecutive out-of-range values (`0x06`).
    pub const CYCLES_15: Self = Self(0x06);
    /// 20 consecutive out-of-range values (`0x07`).
    pub const CYCLES_20: Self = Self(0x07);
    /// 25 consecutive out-of-range values (`0x08`).
    pub const CYCLES_25: Self = Self(0x08);
    /// 30 consecutive out-of-range values (`0x09`).
    pub const CYCLES_30: Self = Self(0x09);
    /// 35 consecutive out-of-range values (`0x0A`).
    pub const CYCLES_35: Self = Self(0x0A);
    /// 40 consecutive out-of-range values (`0x0B`).
    pub const CYCLES_40: Self = Self(0x0B);
    /// 45 consecutive out-of-range values (`0x0C`).
    pub const CYCLES_45: Self = Self(0x0C);
    /// 50 consecutive out-of-range values (`0x0D`).
    pub const CYCLES_50: Self = Self(0x0D);
    /// 55 consecutive out-of-range values (`0x0E`).
    pub const CYCLES_55: Self = Self(0x0E);
    /// 60 consecutive out-of-range values (`0x0F`).
    pub const CYCLES_60: Self = Self(0x0F);

    /// Creates a persistence setting masked to the valid 4-bit field (`0x0F`).
    pub const fn from_raw(raw: u8) -> Self {
        Self(raw & 0x0F)
    }

    /// Returns the masked 4-bit `PERS` register value (`0x00..=0x0F`).
    pub const fn raw(self) -> u8 {
        self.0 & 0x0F
    }

    /// Returns the out-of-range cycle count (`0` for every cycle, otherwise `1..=60`).
    pub const fn cycles(self) -> u8 {
        match self.raw() {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 3,
            n => (n - 3) * 5,
        }
    }
}

/// Configuration for [`Tcs3472::new`] and [`Tcs3472::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (default [`DEFAULT_ADDRESS`] = `0x29`).
    pub address: u8,
    /// RGBC integration time (`ATIME`, `0x01`).
    pub integration: IntegrationTime,
    /// Analog gain (`CONTROL`, `0x0F`).
    pub gain: Gain,
    /// Enable clear-channel threshold interrupts (`ENABLE.AIEN`).
    pub interrupt_enable: bool,
    /// Clear-channel interrupt persistence filter (`PERS`, `0x0C`).
    pub persistence: Persistence,
}

impl SensorConfig {
    /// Returns the default sensor configuration (`0x29`, `MS_154`, `Gain::X1`, interrupts off).
    pub const fn new() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            integration: IntegrationTime::MS_154,
            gain: Gain::X1,
            interrupt_enable: false,
            persistence: Persistence::EVERY_CYCLE,
        }
    }

    /// Sets the 7-bit I2C address.
    pub const fn with_address(mut self, address: u8) -> Self {
        self.address = address;
        self
    }

    /// Sets the RGBC integration time.
    pub const fn with_integration(mut self, integration: IntegrationTime) -> Self {
        self.integration = integration;
        self
    }

    /// Sets the analog gain.
    pub const fn with_gain(mut self, gain: Gain) -> Self {
        self.gain = gain;
        self
    }

    /// Sets whether `ENABLE.AIEN` is asserted on [`Tcs3472::init`].
    pub const fn with_interrupt_enable(mut self, enable: bool) -> Self {
        self.interrupt_enable = enable;
        self
    }

    /// Sets the interrupt persistence filter.
    pub const fn with_persistence(mut self, persistence: Persistence) -> Self {
        self.persistence = Persistence(persistence.0 & 0x0F);
        self
    }
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Synchronized 16-bit RGBC channel readings from a single burst transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RgbcSample {
    /// Broadband clear channel count (`CDATAL`/`CDATAH`).
    pub clear: u16,
    /// Red channel count (`RDATAL`/`RDATAH`).
    pub red: u16,
    /// Green channel count (`GDATAL`/`GDATAH`).
    pub green: u16,
    /// Blue channel count (`BDATAL`/`BDATAH`).
    pub blue: u16,
}

impl RgbcSample {
    /// Computes illuminance in integer millilux (`mlux`) from RGB channels using ams DN40
    /// open-air coefficients (`GA = 1`, `DF = 310`).
    ///
    /// Uses pure 32-bit integer arithmetic with zero floating-point operations and zero 64-bit
    /// divisions. Returns `0` when the weighted green response is non-positive.
    pub const fn millilux(self, integration: IntegrationTime, gain: Gain) -> u32 {
        let g_x1000_signed =
            136 * (self.red as i32) + 1_000 * (self.green as i32) - 444 * (self.blue as i32);
        if g_x1000_signed <= 0 {
            return 0;
        }
        let g_x1000 = g_x1000_signed as u32;
        let denom = (integration.cycles() as u32) * (gain.multiplier() as u32) * 6;
        let q = g_x1000 / denom;
        let r = g_x1000 % denom;
        q.saturating_mul(775)
            .saturating_add((r * 775 + denom / 2) / denom)
    }

    /// Computes illuminance rounded to whole lux (`lux`, pure 32-bit integer).
    pub const fn lux(self, integration: IntegrationTime, gain: Gain) -> u32 {
        self.millilux(integration, gain).saturating_add(500) / 1_000
    }

    /// Returns `[red, green, blue]` ratios relative to `clear` in permille (`0..=1_000`).
    ///
    /// Returns `[0, 0, 0]` when `clear == 0`.
    pub const fn rgb_ratios_permille(self) -> [u16; 3] {
        if self.clear == 0 {
            return [0, 0, 0];
        }
        let c = self.clear as u32;
        [
            ratio_permille(self.red, c),
            ratio_permille(self.green, c),
            ratio_permille(self.blue, c),
        ]
    }

    /// Returns `true` when the clear channel has reached or exceeded the integration limit.
    pub const fn is_saturated(self, integration: IntegrationTime) -> bool {
        self.clear >= integration.max_count()
    }
}

const fn ratio_permille(channel: u16, clear: u32) -> u16 {
    let scaled = ((channel as u32) * 1_000 + clear / 2) / clear;
    if scaled > 1_000 { 1_000 } else { scaled as u16 }
}

/// Decoded flags from `STATUS` (`0x13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StatusFlags(pub u8);

impl StatusFlags {
    /// Returns `true` when an RGBC integration cycle has finished (`STATUS.AVALID`).
    pub const fn is_valid(self) -> bool {
        (self.0 & reg::STATUS_AVALID) != 0
    }

    /// Returns `true` when the clear-channel threshold interrupt is asserted (`STATUS.AINT`).
    pub const fn interrupt_asserted(self) -> bool {
        (self.0 & reg::STATUS_AINT) != 0
    }
}

/// Generic ams TCS34725 / TCS34727 I2C color and ambient light sensor driver.
#[derive(Debug)]
pub struct Tcs3472<I> {
    bus: I,
    address: u8,
    variant: Option<Variant>,
    integration: IntegrationTime,
    gain: Gain,
    interrupt_enable: bool,
    persistence: Persistence,
}

impl<I> Tcs3472<I> {
    /// Creates a new driver on `bus` using `config` without touching hardware yet.
    ///
    /// Returns [`Status::INVALID_ARGUMENT`] if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address: config.address,
            variant: None,
            integration: config.integration,
            gain: config.gain,
            interrupt_enable: config.interrupt_enable,
            persistence: Persistence(config.persistence.raw()),
        })
    }

    /// Creates a driver with default settings at [`DEFAULT_ADDRESS`] (`0x29`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            variant: None,
            integration: IntegrationTime::MS_154,
            gain: Gain::X1,
            interrupt_enable: false,
            persistence: Persistence::EVERY_CYCLE,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the probed silicon variant, if [`probe`](Self::probe) or [`init`](Self::init) ran.
    pub const fn variant(&self) -> Option<Variant> {
        self.variant
    }

    /// Returns the active cached integration time.
    pub const fn integration(&self) -> IntegrationTime {
        self.integration
    }

    /// Returns the active cached analog gain.
    pub const fn gain(&self) -> Gain {
        self.gain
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

impl<I: I2c> Tcs3472<I> {
    /// Reads `ID` (`0x12`) and verifies a TCS34725 (`0x44`) or TCS34727 (`0x4D`).
    ///
    /// Returns [`Status::NO_DEVICE`] on any other part ID.
    pub fn probe(&mut self) -> Result<Variant> {
        let id = self.read_reg(reg::ID)?;
        let variant = Variant::from_id(id)?;
        self.variant = Some(variant);
        Ok(variant)
    }

    /// Probes the device, writes `ATIME`, `CONTROL`, and `PERS`, powers on the oscillator, waits
    /// 3 ms for warm-up (datasheet minimum 2.4 ms), and enables RGBC conversions.
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<Variant> {
        let variant = self.probe()?;
        self.write_reg(reg::ATIME, self.integration.0)?;
        self.write_reg(reg::CONTROL, self.gain.raw())?;
        self.write_reg(reg::PERS, self.persistence.raw())?;
        self.write_reg(reg::ENABLE, reg::ENABLE_PON)?;
        delay.delay_ms(PON_WARMUP_MS);
        let enable = reg::ENABLE_PON
            | reg::ENABLE_AEN
            | if self.interrupt_enable {
                reg::ENABLE_AIEN
            } else {
                0
            };
        self.write_reg(reg::ENABLE, enable)?;
        Ok(variant)
    }

    /// Powers down the sensor by clearing `ENABLE` (`0x00`).
    pub fn power_off(&mut self) -> Result<()> {
        self.write_reg(reg::ENABLE, 0x00)
    }

    /// Updates `ATIME` (`0x01`) and caches the new integration time.
    pub fn set_integration_time(&mut self, atime: IntegrationTime) -> Result<()> {
        self.write_reg(reg::ATIME, atime.0)?;
        self.integration = atime;
        Ok(())
    }

    /// Updates `CONTROL` (`0x0F`) and caches the new analog gain.
    pub fn set_gain(&mut self, gain: Gain) -> Result<()> {
        self.write_reg(reg::CONTROL, gain.raw())?;
        self.gain = gain;
        Ok(())
    }

    /// Programs the 16-bit clear-channel interrupt thresholds (`AILTL..=AIHTH`) in one 4-byte
    /// little-endian auto-increment burst.
    ///
    /// Returns [`Status::INVALID_ARGUMENT`] without touching the bus if `low > high`.
    pub fn set_interrupt_thresholds(&mut self, low: u16, high: u16) -> Result<()> {
        if low > high {
            return Err(Status::INVALID_ARGUMENT);
        }
        let lo = low.to_le_bytes();
        let hi = high.to_le_bytes();
        self.bus
            .write(
                self.address,
                &[CMD_AUTO_INC | reg::AILTL, lo[0], lo[1], hi[0], hi[1]],
            )
            .map_err(i2c_status)
    }

    /// Updates the clear-channel interrupt persistence filter (`PERS`, `0x0C`).
    pub fn set_persistence(&mut self, persistence: Persistence) -> Result<()> {
        let masked = Persistence(persistence.raw());
        self.write_reg(reg::PERS, masked.0)?;
        self.persistence = masked;
        Ok(())
    }

    /// Enables or disables the clear-channel interrupt (`ENABLE.AIEN`) via read-modify-write.
    pub fn set_interrupt_enabled(&mut self, enable: bool) -> Result<()> {
        let current = self.read_reg(reg::ENABLE)?;
        let next = if enable {
            current | reg::ENABLE_AIEN
        } else {
            current & !reg::ENABLE_AIEN
        };
        self.write_reg(reg::ENABLE, next)?;
        self.interrupt_enable = enable;
        Ok(())
    }

    /// Clears the latched RGBC interrupt using the special-function command byte (`0xE6`).
    pub fn clear_interrupt(&mut self) -> Result<()> {
        self.bus
            .write(self.address, &[CMD_CLEAR_INT])
            .map_err(i2c_status)
    }

    /// Reads `STATUS` (`0x13`).
    pub fn read_status(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg(reg::STATUS)?))
    }

    /// Reads clear, red, green, and blue 16-bit counts in one 8-byte auto-increment burst
    /// starting at `CDATAL` (`0x14`).
    pub fn read_rgbc(&mut self) -> Result<RgbcSample> {
        let mut buf = [0u8; 8];
        self.bus
            .write_read(self.address, &[CMD_AUTO_INC | reg::CDATAL], &mut buf)
            .map_err(i2c_status)?;
        Ok(RgbcSample {
            clear: u16::from_le_bytes([buf[0], buf[1]]),
            red: u16::from_le_bytes([buf[2], buf[3]]),
            green: u16::from_le_bytes([buf[4], buf[5]]),
            blue: u16::from_le_bytes([buf[6], buf[7]]),
        })
    }

    /// Reads an RGBC sample and converts it to a [`LightSample`] with `white_raw = Some(clear)`.
    pub fn read_light_fixed(&mut self) -> Result<LightSample> {
        let sample = self.read_rgbc()?;
        Ok(LightSample {
            millilux: sample.millilux(self.integration, self.gain),
            white_raw: Some(sample.clear),
        })
    }

    fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[CMD_BIT | register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[CMD_BIT | register, value])
            .map_err(i2c_status)
    }
}

impl<I: I2c> AmbientLight for Tcs3472<I> {
    fn read_light_fixed(&mut self) -> Result<LightSample> {
        Tcs3472::read_light_fixed(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Tcs3472<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<Variant> {
        let id = self.read_reg_async(reg::ID).await?;
        let variant = Variant::from_id(id)?;
        self.variant = Some(variant);
        Ok(variant)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<Variant> {
        let variant = self.probe_async().await?;
        self.write_reg_async(reg::ATIME, self.integration.0).await?;
        self.write_reg_async(reg::CONTROL, self.gain.raw()).await?;
        self.write_reg_async(reg::PERS, self.persistence.raw())
            .await?;
        self.write_reg_async(reg::ENABLE, reg::ENABLE_PON).await?;
        delay.delay_ms(PON_WARMUP_MS).await;
        let enable = reg::ENABLE_PON
            | reg::ENABLE_AEN
            | if self.interrupt_enable {
                reg::ENABLE_AIEN
            } else {
                0
            };
        self.write_reg_async(reg::ENABLE, enable).await?;
        Ok(variant)
    }

    /// Async twin of [`power_off`](Self::power_off).
    pub async fn power_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::ENABLE, 0x00).await
    }

    /// Async twin of [`set_integration_time`](Self::set_integration_time).
    pub async fn set_integration_time_async(&mut self, atime: IntegrationTime) -> Result<()> {
        self.write_reg_async(reg::ATIME, atime.0).await?;
        self.integration = atime;
        Ok(())
    }

    /// Async twin of [`set_gain`](Self::set_gain).
    pub async fn set_gain_async(&mut self, gain: Gain) -> Result<()> {
        self.write_reg_async(reg::CONTROL, gain.raw()).await?;
        self.gain = gain;
        Ok(())
    }

    /// Async twin of [`set_interrupt_thresholds`](Self::set_interrupt_thresholds).
    pub async fn set_interrupt_thresholds_async(&mut self, low: u16, high: u16) -> Result<()> {
        if low > high {
            return Err(Status::INVALID_ARGUMENT);
        }
        let lo = low.to_le_bytes();
        let hi = high.to_le_bytes();
        self.bus
            .write(
                self.address,
                &[CMD_AUTO_INC | reg::AILTL, lo[0], lo[1], hi[0], hi[1]],
            )
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`set_persistence`](Self::set_persistence).
    pub async fn set_persistence_async(&mut self, persistence: Persistence) -> Result<()> {
        let masked = Persistence(persistence.raw());
        self.write_reg_async(reg::PERS, masked.0).await?;
        self.persistence = masked;
        Ok(())
    }

    /// Async twin of [`set_interrupt_enabled`](Self::set_interrupt_enabled).
    pub async fn set_interrupt_enabled_async(&mut self, enable: bool) -> Result<()> {
        let current = self.read_reg_async(reg::ENABLE).await?;
        let next = if enable {
            current | reg::ENABLE_AIEN
        } else {
            current & !reg::ENABLE_AIEN
        };
        self.write_reg_async(reg::ENABLE, next).await?;
        self.interrupt_enable = enable;
        Ok(())
    }

    /// Async twin of [`clear_interrupt`](Self::clear_interrupt).
    pub async fn clear_interrupt_async(&mut self) -> Result<()> {
        self.bus
            .write(self.address, &[CMD_CLEAR_INT])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg_async(reg::STATUS).await?))
    }

    /// Async twin of [`read_rgbc`](Self::read_rgbc).
    pub async fn read_rgbc_async(&mut self) -> Result<RgbcSample> {
        let mut buf = [0u8; 8];
        self.bus
            .write_read(self.address, &[CMD_AUTO_INC | reg::CDATAL], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(RgbcSample {
            clear: u16::from_le_bytes([buf[0], buf[1]]),
            red: u16::from_le_bytes([buf[2], buf[3]]),
            green: u16::from_le_bytes([buf[4], buf[5]]),
            blue: u16::from_le_bytes([buf[6], buf[7]]),
        })
    }

    /// Async twin of [`read_light_fixed`](Self::read_light_fixed).
    pub async fn read_light_fixed_async(&mut self) -> Result<LightSample> {
        let sample = self.read_rgbc_async().await?;
        Ok(LightSample {
            millilux: sample.millilux(self.integration, self.gain),
            white_raw: Some(sample.clear),
        })
    }

    async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[CMD_BIT | register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[CMD_BIT | register, value])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncAmbientLight for Tcs3472<I> {
    async fn read_light_fixed_async(&mut self) -> Result<LightSample> {
        Tcs3472::read_light_fixed_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_decodes_known_ids_only() {
        assert_eq!(Variant::from_id(ID_TCS34725), Ok(Variant::Tcs34725));
        assert_eq!(Variant::from_id(ID_TCS34727), Ok(Variant::Tcs34727));
        assert_eq!(Variant::Tcs34725.id(), 0x44);
        assert_eq!(Variant::Tcs34727.id(), 0x4D);
        assert_eq!(Variant::from_id(0x00), Err(Status::NO_DEVICE));
        assert_eq!(Variant::from_id(0xFF), Err(Status::NO_DEVICE));
    }

    #[test]
    fn integration_time_cycles_us_and_max_count_match_datasheet() {
        assert_eq!(IntegrationTime::MS_2_4.cycles(), 1);
        assert_eq!(IntegrationTime::MS_2_4.integration_us(), 2_400);
        assert_eq!(IntegrationTime::MS_2_4.max_count(), 1_024);

        assert_eq!(IntegrationTime::MS_24.cycles(), 10);
        assert_eq!(IntegrationTime::MS_24.integration_us(), 24_000);
        assert_eq!(IntegrationTime::MS_24.max_count(), 10_240);

        assert_eq!(IntegrationTime::MS_50.cycles(), 21);
        assert_eq!(IntegrationTime::MS_50.integration_us(), 50_400);
        assert_eq!(IntegrationTime::MS_50.max_count(), 21_504);

        assert_eq!(IntegrationTime::MS_101.cycles(), 42);
        assert_eq!(IntegrationTime::MS_101.integration_us(), 100_800);
        assert_eq!(IntegrationTime::MS_101.max_count(), 43_008);

        assert_eq!(IntegrationTime::MS_154.cycles(), 64);
        assert_eq!(IntegrationTime::MS_154.integration_us(), 153_600);
        assert_eq!(IntegrationTime::MS_154.max_count(), 65_535);

        assert_eq!(IntegrationTime::MS_614.cycles(), 256);
        assert_eq!(IntegrationTime::MS_614.integration_us(), 614_400);
        assert_eq!(IntegrationTime::MS_614.max_count(), 65_535);

        assert_eq!(
            IntegrationTime::from_cycles(0),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            IntegrationTime::from_cycles(257),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(IntegrationTime::from_cycles(1), Ok(IntegrationTime::MS_2_4));
        assert_eq!(
            IntegrationTime::from_cycles(256),
            Ok(IntegrationTime::MS_614)
        );
    }

    #[test]
    fn persistence_masks_low_nibble_and_reports_cycles() {
        assert_eq!(Persistence::EVERY_CYCLE.raw(), 0);
        assert_eq!(Persistence::EVERY_CYCLE.cycles(), 0);
        assert_eq!(Persistence::CYCLES_1.cycles(), 1);
        assert_eq!(Persistence::CYCLES_3.cycles(), 3);
        assert_eq!(Persistence::CYCLES_5.cycles(), 5);
        assert_eq!(Persistence::CYCLES_60.cycles(), 60);
        assert_eq!(Persistence(0xFA).raw(), 0x0A);
        assert_eq!(Persistence::from_raw(0xFF), Persistence::CYCLES_60);
    }

    #[test]
    fn dn40_millilux_and_lux_match_exact_integer_reference() {
        // White light: R=1000, G=1000, B=1000 -> g_x1000 = 136_000 + 1_000_000 - 444_000 = 692_000.
        // At MS_154 (64 cycles), Gain::X1 (1): denom = 64 * 1 * 6 = 384.
        // Exact: 692_000 * 775 / 384 = 536_300_000 / 384 = 1_396_614.5833 -> 1_396_615 mlux (1_397 lux).
        let sample = RgbcSample {
            clear: 3_000,
            red: 1_000,
            green: 1_000,
            blue: 1_000,
        };
        assert_eq!(
            sample.millilux(IntegrationTime::MS_154, Gain::X1),
            1_396_615
        );
        assert_eq!(sample.lux(IntegrationTime::MS_154, Gain::X1), 1_397);

        // At MS_614 (256 cycles), Gain::X60 (60): denom = 92_160 (maximum denominator).
        // Exact: 692_000 * 775 / 92_160 = 5_819.227 -> 5_819 mlux (6 lux).
        assert_eq!(sample.millilux(IntegrationTime::MS_614, Gain::X60), 5_819);
        assert_eq!(sample.lux(IntegrationTime::MS_614, Gain::X60), 6);

        // Strong blue domination makes weighted G' <= 0 -> clamped to 0.
        let blue_only = RgbcSample {
            clear: 1_000,
            red: 10,
            green: 10,
            blue: 500,
        };
        assert_eq!(blue_only.millilux(IntegrationTime::MS_24, Gain::X4), 0);
        assert_eq!(blue_only.lux(IntegrationTime::MS_24, Gain::X4), 0);

        // Extreme max input at smallest denom (cycles = 1, gain = 1) saturates without overflow.
        let extreme = RgbcSample {
            clear: u16::MAX,
            red: u16::MAX,
            green: u16::MAX,
            blue: 0,
        };
        assert_eq!(
            extreme.millilux(IntegrationTime::MS_2_4, Gain::X1),
            u32::MAX
        );
    }

    #[test]
    fn rgb_ratios_and_saturation_checks_work() {
        let zero = RgbcSample::default();
        assert_eq!(zero.rgb_ratios_permille(), [0, 0, 0]);
        assert!(!zero.is_saturated(IntegrationTime::MS_2_4));

        let sample = RgbcSample {
            clear: 1_024,
            red: 512,
            green: 256,
            blue: 128,
        };
        assert_eq!(sample.rgb_ratios_permille(), [500, 250, 125]);
        assert!(sample.is_saturated(IntegrationTime::MS_2_4));
        assert!(!sample.is_saturated(IntegrationTime::MS_24));

        // Channel exceeding clear clamps cleanly to 1_000 permille.
        let noisy = RgbcSample {
            clear: 100,
            red: 150,
            green: 100,
            blue: 50,
        };
        assert_eq!(noisy.rgb_ratios_permille(), [1_000, 1_000, 500]);
    }

    #[test]
    fn const_config_builders_and_status_flags() {
        const CFG: SensorConfig = SensorConfig::new()
            .with_address(0x29)
            .with_integration(IntegrationTime::MS_50)
            .with_gain(Gain::X16)
            .with_interrupt_enable(true)
            .with_persistence(Persistence::CYCLES_5);
        assert_eq!(CFG.address, DEFAULT_ADDRESS);
        assert_eq!(CFG.integration, IntegrationTime::MS_50);
        assert_eq!(CFG.gain, Gain::X16);
        const {
            assert!(CFG.interrupt_enable);
        }
        assert_eq!(CFG.persistence, Persistence::CYCLES_5);
        assert_eq!(CFG.gain.multiplier(), 16);

        let flags = StatusFlags(reg::STATUS_AINT | reg::STATUS_AVALID);
        assert!(flags.is_valid());
        assert!(flags.interrupt_asserted());
        assert!(!StatusFlags(0).is_valid());
        assert!(!StatusFlags(0).interrupt_asserted());
    }
}
