//! Generic, board-agnostic NXP PCA9685 16-channel, 12-bit I2C PWM, servo, and LED controller
//! driver over `embedded-hal` (and opt-in `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! All frequency prescaler, servo pulse width, and duty-cycle calculations use pure 32-bit
//! integer arithmetic with zero floating-point operations, zero 64-bit divisions, and zero
//! steady-state heap allocations. Individual channels can also be exposed as display backlights
//! via [`Pca9685::backlight_channel`], implementing [`BacklightControl`] (and
//! [`AsyncBacklightControl`] under `feature = "async"`).
//!
//! Register addresses, `MODE1`/`MODE2` control bits, the sleep -> `PRE_SCALE` -> wake -> 500 us
//! -> restart sequence, full-ON/full-OFF bit 12 encodings, and the prescaler formula
//! (`round(osc_clock / (4096 * update_rate)) - 1`, valid `3..=255`) follow the NXP PCA9685
//! Datasheet (Rev. 4, Sections 7.1–7.3).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_backlight::AsyncBacklightControl;
pub use lemnos_contract_backlight::BacklightControl;
pub use lemnos_core::{Result, Status};

/// Lowest 7-bit I2C hardware address selectable via `A5:A0` (`0b100_0000`).
pub const ADDR_MIN: u8 = 0x40;

/// Highest 7-bit I2C hardware address selectable via `A5:A0` (`0b111_1111`).
pub const ADDR_MAX: u8 = 0x7F;

/// Default 7-bit I2C address with `A5:A0` tied low (`0x40`).
pub const DEFAULT_ADDRESS: u8 = ADDR_MIN;

/// Number of independent 12-bit PWM channels on a PCA9685 (`LED0`..=`LED15`).
pub const CHANNEL_COUNT: u8 = 16;

/// Maximum 12-bit PWM counter value (`0..=4095`).
pub const MAX_DUTY_U12: u16 = 4095;

/// Nominal internal oscillator frequency in Hz (25 MHz, NXP PCA9685 Datasheet Rev. 4 Section 7.3.5).
pub const DEFAULT_OSC_HZ: u32 = 25_000_000;

/// Minimum hardware-supported `PRE_SCALE` register value (datasheet Section 7.3.5: ~1526 Hz at 25 MHz).
pub const MIN_PRESCALE: u8 = 3;

/// Maximum hardware-supported `PRE_SCALE` register value (datasheet Section 7.3.5: ~24 Hz at 25 MHz).
pub const MAX_PRESCALE: u8 = 255;

/// Minimum accepted oscillator frequency in Hz for [`Pca9685::init`] and [`Pca9685::with_osc_hz`].
const MIN_OSC_HZ: u32 = 1_000_000;

/// Maximum accepted external clock frequency in Hz (datasheet Section 7.3.1: 50 MHz max `EXTCLK`).
const MAX_OSC_HZ: u32 = 50_000_000;

/// Power-on default `PRE_SCALE` value (`0x1E` = 30, ~200 Hz at 25 MHz).
const DEFAULT_PRESCALE: u8 = 30;

/// Oscillator stabilization delay after clearing `MODE1.SLEEP` (datasheet Section 7.3.1.1: 500 us max).
const OSC_STABILIZE_US: u32 = 500;

/// Bit 4 of `LEDn_ON_H` / `LEDn_OFF_H` (bit 12 of the 13-bit channel field): forces full ON or OFF.
const FULL_ON_OFF_BIT: u8 = 0x10;

/// PCA9685 register addresses and control bit masks (NXP PCA9685 Datasheet Rev. 4, Tables 4–7).
pub mod reg {
    /// Mode register 1 (`RESTART`, `EXTCLK`, `AI`, `SLEEP`, sub-addresses, `ALLCALL`).
    pub const MODE1: u8 = 0x00;
    /// Mode register 2 (`INVRT`, `OCH`, `OUTDRV`, `OUTNE`).
    pub const MODE2: u8 = 0x01;
    /// Base register of channel 0 (`LED0_ON_L`; each channel occupies 4 consecutive bytes).
    pub const LED0_ON_L: u8 = 0x06;
    /// Broadcast load register for all 16 channels (`ALL_LED_ON_L`..=`ALL_LED_OFF_H`).
    pub const ALL_LED_ON_L: u8 = 0xFA;
    /// PWM output frequency prescaler register (writable only while `MODE1.SLEEP = 1`).
    pub const PRE_SCALE: u8 = 0xFE;

    /// `MODE1` bit 7: restart active PWM channels after waking from sleep.
    pub const MODE1_RESTART: u8 = 0x80;
    /// `MODE1` bit 6: use external clock pin instead of internal 25 MHz oscillator.
    pub const MODE1_EXTCLK: u8 = 0x40;
    /// `MODE1` bit 5: enable register auto-increment for multi-byte transfers.
    pub const MODE1_AI: u8 = 0x20;
    /// `MODE1` bit 4: low-power mode (internal oscillator off).
    pub const MODE1_SLEEP: u8 = 0x10;
    /// `MODE1` bit 0: respond to LED All Call I2C address.
    pub const MODE1_ALLCALL: u8 = 0x01;

    /// `MODE2` bit 4: invert output logic state when output enable is active.
    pub const MODE2_INVRT: u8 = 0x10;
    /// `MODE2` bit 3: update outputs on I2C ACK (`1`) rather than STOP (`0`).
    pub const MODE2_OCH: u8 = 0x08;
    /// `MODE2` bit 2: totem-pole output structure (`1`) vs. open-drain (`0`).
    pub const MODE2_OUTDRV: u8 = 0x04;

    /// Returns the base register address (`LEDn_ON_L`) for channel `ch` (`0x06 + 4 * ch`).
    pub const fn channel_base_reg(ch: u8) -> u8 {
        LED0_ON_L.wrapping_add(ch.wrapping_mul(4))
    }
}

/// Computes the `PRE_SCALE` register value for `freq_hz` at reference clock `osc_hz` using pure
/// 32-bit integer arithmetic: `round(osc_hz / (4096 * freq_hz)) - 1` (NXP PCA9685 Datasheet
/// Rev. 4, Section 7.3.5).
///
/// Returns `Err(Status::INVALID_ARGUMENT)` if either frequency is zero, `4096 * freq_hz`
/// overflows `u32`, or the rounded prescaler falls outside [`MIN_PRESCALE`]`..=`[`MAX_PRESCALE`]
/// (`3..=255`).
pub const fn prescale_for_freq_hz(osc_hz: u32, freq_hz: u32) -> Result<u8> {
    if osc_hz == 0 || freq_hz == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(denom) = freq_hz.checked_mul(4096) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let quot = osc_hz / denom;
    let rem = osc_hz % denom;
    let rounded = if rem >= denom - rem {
        match quot.checked_add(1) {
            Some(v) => v,
            None => return Err(Status::INVALID_ARGUMENT),
        }
    } else {
        quot
    };
    if rounded < (MIN_PRESCALE as u32) + 1 || rounded > (MAX_PRESCALE as u32) + 1 {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok((rounded - 1) as u8)
}

/// Returns the rounded actual PWM update frequency in Hz produced by `osc_hz` and `prescale`
/// (`round(osc_hz / (4096 * (prescale + 1)))`) using pure 32-bit integer arithmetic.
pub const fn actual_freq_hz(osc_hz: u32, prescale: u8) -> u32 {
    let denom = 4096u32 * (prescale as u32 + 1);
    let quot = osc_hz / denom;
    let rem = osc_hz % denom;
    if rem >= denom - rem {
        quot.saturating_add(1)
    } else {
        quot
    }
}

/// Converts a servo pulse width in microseconds (`pulse_us`) into 12-bit PCA9685 ticks
/// (`0..=4095`) for the given oscillator clock `osc_hz` and active `prescale`, using pure 32-bit
/// integer arithmetic.
///
/// Computes `osc_khz = round(osc_hz / 1000)`, `den = 1000 * (prescale + 1)`, and
/// `ticks = round(pulse_us * osc_khz / den)`. Returns `Err(Status::INVALID_ARGUMENT)` if
/// `osc_hz` is zero (or rounds to 0 kHz), intermediate multiplication overflows `u32`, or the
/// resulting tick count exceeds [`MAX_DUTY_U12`] (`4095`).
pub const fn pulse_us_to_ticks(pulse_us: u32, osc_hz: u32, prescale: u8) -> Result<u16> {
    if osc_hz == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let osc_khz = (osc_hz / 1000) + if (osc_hz % 1000) >= 500 { 1 } else { 0 };
    if osc_khz == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let den = 1000u32 * (prescale as u32 + 1);
    let Some(num) = pulse_us.checked_mul(osc_khz) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let Some(rounded_num) = num.checked_add(den / 2) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let ticks = rounded_num / den;
    if ticks > MAX_DUTY_U12 as u32 {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(ticks as u16)
}

/// Maps an 8-bit brightness or duty level (`0..=255`) onto the 12-bit PCA9685 range (`0..=4095`)
/// with nearest-integer rounding using pure 32-bit arithmetic.
pub const fn duty_u8_to_u12(level: u8) -> u16 {
    (((level as u32) * (MAX_DUTY_U12 as u32) + 127) / 255) as u16
}

/// Output stage drive configuration written to `MODE2.OUTDRV` (bit 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OutputDrive {
    /// Totem-pole push-pull output (`MODE2.OUTDRV = 1`, power-on default).
    #[default]
    TotemPole,
    /// Open-drain output (`MODE2.OUTDRV = 0`).
    OpenDrain,
}

/// Hardware initialisation parameters passed to [`Pca9685::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DriverConfig {
    /// Desired PWM update frequency in Hz (default `200`).
    pub freq_hz: u32,
    /// Reference oscillator clock in Hz (`1_000_000..=50_000_000`, default [`DEFAULT_OSC_HZ`]).
    pub osc_hz: u32,
    /// Output stage topology (`MODE2.OUTDRV`, default [`OutputDrive::TotemPole`]).
    pub output_drive: OutputDrive,
    /// Invert output logic state via `MODE2.INVRT` (default `false`).
    pub invert_outputs: bool,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            freq_hz: 200,
            osc_hz: DEFAULT_OSC_HZ,
            output_drive: OutputDrive::TotemPole,
            invert_outputs: false,
        }
    }
}

impl DriverConfig {
    const fn mode2_byte(self) -> u8 {
        let mut value = 0u8;
        if matches!(self.output_drive, OutputDrive::TotemPole) {
            value |= reg::MODE2_OUTDRV;
        }
        if self.invert_outputs {
            value |= reg::MODE2_INVRT;
        }
        value
    }
}

const fn validate_osc_hz(osc_hz: u32) -> Result<()> {
    if osc_hz < MIN_OSC_HZ || osc_hz > MAX_OSC_HZ {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

const fn validate_channel(ch: u8) -> Result<()> {
    if ch >= CHANNEL_COUNT {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

const fn encode_channel_raw(ch: u8, on: u16, off: u16) -> [u8; 5] {
    [
        reg::channel_base_reg(ch),
        (on & 0xFF) as u8,
        ((on >> 8) & 0x0F) as u8,
        (off & 0xFF) as u8,
        ((off >> 8) & 0x0F) as u8,
    ]
}

const fn encode_channel_full_on(ch: u8) -> [u8; 5] {
    [reg::channel_base_reg(ch), 0x00, FULL_ON_OFF_BIT, 0x00, 0x00]
}

const fn encode_channel_full_off(ch: u8) -> [u8; 5] {
    [reg::channel_base_reg(ch), 0x00, 0x00, 0x00, FULL_ON_OFF_BIT]
}

const fn encode_all_off() -> [u8; 5] {
    [reg::ALL_LED_ON_L, 0x00, 0x00, 0x00, FULL_ON_OFF_BIT]
}

/// Generic zero-allocation NXP PCA9685 16-channel 12-bit I2C PWM/servo/LED driver.
#[derive(Debug)]
pub struct Pca9685<I> {
    bus: I,
    address: u8,
    osc_hz: u32,
    prescale: u8,
}

impl<I> Pca9685<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is outside
    /// [`ADDR_MIN`]`..=`[`ADDR_MAX`] (`0x40..=0x7F`).
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(ADDR_MIN..=ADDR_MAX).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            osc_hz: DEFAULT_OSC_HZ,
            prescale: DEFAULT_PRESCALE,
        })
    }

    /// Creates a new driver at [`DEFAULT_ADDRESS`] (`0x40`) with [`DEFAULT_OSC_HZ`] (25 MHz).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            osc_hz: DEFAULT_OSC_HZ,
            prescale: DEFAULT_PRESCALE,
        }
    }

    /// Sets the calibrated or external reference oscillator frequency in Hz.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `osc_hz` is outside `1_000_000..=50_000_000`.
    pub fn with_osc_hz(mut self, osc_hz: u32) -> Result<Self> {
        validate_osc_hz(osc_hz)?;
        self.osc_hz = osc_hz;
        Ok(self)
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the configured reference oscillator frequency in Hz.
    pub const fn osc_hz(&self) -> u32 {
        self.osc_hz
    }

    /// Returns the active `PRE_SCALE` register value tracked by the driver.
    pub const fn prescale(&self) -> u8 {
        self.prescale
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

    /// Wraps one PWM channel (`0..16`) as a [`BacklightControl`] (and [`AsyncBacklightControl`]
    /// under `feature = "async"`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `channel >= 16`.
    pub fn backlight_channel(&mut self, channel: u8) -> Result<Pca9685Backlight<'_, I>> {
        validate_channel(channel)?;
        Ok(Pca9685Backlight {
            driver: self,
            channel,
            inverted: false,
        })
    }
}

impl<I: I2c> Pca9685<I> {
    /// Initialises the PCA9685 with `config`: validates `config.osc_hz` (`1_000_000..=50_000_000`)
    /// and target frequency, writes `MODE2`, enables auto-increment (`MODE1.AI = 1`), and applies
    /// the prescaler via the NXP sleep -> `PRE_SCALE` -> wake -> 500 us -> restart sequence.
    pub fn init<D: DelayNs>(&mut self, config: DriverConfig, delay: &mut D) -> Result<()> {
        validate_osc_hz(config.osc_hz)?;
        let prescale = prescale_for_freq_hz(config.osc_hz, config.freq_hz)?;
        self.write_reg(reg::MODE2, config.mode2_byte())?;
        self.set_prescale(prescale, delay)?;
        self.osc_hz = config.osc_hz;
        Ok(())
    }

    /// Sets the global PWM update frequency in Hz using the configured [`osc_hz`](Self::osc_hz).
    pub fn set_pwm_freq_hz<D: DelayNs>(&mut self, freq_hz: u32, delay: &mut D) -> Result<()> {
        let prescale = prescale_for_freq_hz(self.osc_hz, freq_hz)?;
        self.set_prescale(prescale, delay)
    }

    /// Writes `PRE_SCALE` (`3..=255`) using the NXP datasheet sequence: read `MODE1`, enter sleep
    /// with `AI = 1`, write `PRE_SCALE`, clear `SLEEP`, wait 500 us for oscillator stabilization,
    /// and write `RESTART = 1`.
    pub fn set_prescale<D: DelayNs>(&mut self, prescale: u8, delay: &mut D) -> Result<()> {
        if prescale < MIN_PRESCALE {
            return Err(Status::INVALID_ARGUMENT);
        }
        let old_mode1 = self.read_reg(reg::MODE1)?;
        let awake = (old_mode1 & !(reg::MODE1_RESTART | reg::MODE1_SLEEP)) | reg::MODE1_AI;
        let asleep = awake | reg::MODE1_SLEEP;
        self.write_reg(reg::MODE1, asleep)?;
        self.write_reg(reg::PRE_SCALE, prescale)?;
        self.write_reg(reg::MODE1, awake)?;
        delay.delay_us(OSC_STABILIZE_US);
        self.write_reg(reg::MODE1, awake | reg::MODE1_RESTART)?;
        self.prescale = prescale;
        Ok(())
    }

    /// Puts the PCA9685 into low-power sleep mode by setting `MODE1.SLEEP = 1` (oscillator off).
    pub fn sleep(&mut self) -> Result<()> {
        let old_mode1 = self.read_reg(reg::MODE1)?;
        let asleep = (old_mode1 & !reg::MODE1_RESTART) | reg::MODE1_SLEEP;
        self.write_reg(reg::MODE1, asleep)
    }

    /// Wakes the PCA9685 from sleep: clears `MODE1.SLEEP`, waits 500 us for the oscillator to
    /// stabilize, and writes `MODE1.RESTART = 1` to resume active PWM channels.
    pub fn wake<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        let old_mode1 = self.read_reg(reg::MODE1)?;
        let awake = old_mode1 & !(reg::MODE1_RESTART | reg::MODE1_SLEEP);
        self.write_reg(reg::MODE1, awake)?;
        delay.delay_us(OSC_STABILIZE_US);
        self.write_reg(reg::MODE1, awake | reg::MODE1_RESTART)
    }

    /// Writes raw 12-bit `on` and `off` counter thresholds (`0..=4095`) for channel `ch` (`0..16`)
    /// in a single 5-byte auto-incrementing I2C write.
    pub fn set_channel_raw(&mut self, ch: u8, on: u16, off: u16) -> Result<()> {
        validate_channel(ch)?;
        if on > MAX_DUTY_U12 || off > MAX_DUTY_U12 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_bytes(&encode_channel_raw(ch, on, off))
    }

    /// Forces channel `ch` (`0..16`) continuously ON via `LEDn_ON_H` bit 4.
    pub fn set_channel_full_on(&mut self, ch: u8) -> Result<()> {
        validate_channel(ch)?;
        self.write_bytes(&encode_channel_full_on(ch))
    }

    /// Forces channel `ch` (`0..16`) continuously OFF via `LEDn_OFF_H` bit 4.
    pub fn set_channel_full_off(&mut self, ch: u8) -> Result<()> {
        validate_channel(ch)?;
        self.write_bytes(&encode_channel_full_off(ch))
    }

    /// Sets channel `ch` (`0..16`) to a 12-bit duty cycle (`0..=4095`): `0` uses full OFF,
    /// `4095` uses full ON, and `1..=4094` writes `on = 0, off = duty`.
    pub fn set_channel_duty_u12(&mut self, ch: u8, duty: u16) -> Result<()> {
        validate_channel(ch)?;
        if duty > MAX_DUTY_U12 {
            return Err(Status::INVALID_ARGUMENT);
        }
        if duty == 0 {
            self.write_bytes(&encode_channel_full_off(ch))
        } else if duty == MAX_DUTY_U12 {
            self.write_bytes(&encode_channel_full_on(ch))
        } else {
            self.write_bytes(&encode_channel_raw(ch, 0, duty))
        }
    }

    /// Sets channel `ch` (`0..16`) from an 8-bit duty level (`0..=255`) scaled via
    /// [`duty_u8_to_u12`].
    pub fn set_channel_duty_u8(&mut self, ch: u8, level: u8) -> Result<()> {
        self.set_channel_duty_u12(ch, duty_u8_to_u12(level))
    }

    /// Sets channel `ch` (`0..16`) to an RC servo pulse width in microseconds using the active
    /// oscillator frequency and prescaler via [`pulse_us_to_ticks`].
    pub fn set_channel_servo_us(&mut self, ch: u8, pulse_us: u32) -> Result<()> {
        validate_channel(ch)?;
        let ticks = pulse_us_to_ticks(pulse_us, self.osc_hz, self.prescale)?;
        self.set_channel_duty_u12(ch, ticks)
    }

    /// Forces all 16 channels OFF simultaneously via a single 5-byte write to `ALL_LED_ON_L`
    /// (`[0xFA, 0x00, 0x00, 0x00, 0x10]`).
    pub fn all_off(&mut self) -> Result<()> {
        self.write_bytes(&encode_all_off())
    }

    fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.bus.write(self.address, bytes).map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Pca9685<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: DriverConfig,
        delay: &mut D,
    ) -> Result<()> {
        validate_osc_hz(config.osc_hz)?;
        let prescale = prescale_for_freq_hz(config.osc_hz, config.freq_hz)?;
        self.write_reg_async(reg::MODE2, config.mode2_byte())
            .await?;
        self.set_prescale_async(prescale, delay).await?;
        self.osc_hz = config.osc_hz;
        Ok(())
    }

    /// Async twin of [`set_pwm_freq_hz`](Self::set_pwm_freq_hz).
    pub async fn set_pwm_freq_hz_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        freq_hz: u32,
        delay: &mut D,
    ) -> Result<()> {
        let prescale = prescale_for_freq_hz(self.osc_hz, freq_hz)?;
        self.set_prescale_async(prescale, delay).await
    }

    /// Async twin of [`set_prescale`](Self::set_prescale).
    pub async fn set_prescale_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        prescale: u8,
        delay: &mut D,
    ) -> Result<()> {
        if prescale < MIN_PRESCALE {
            return Err(Status::INVALID_ARGUMENT);
        }
        let old_mode1 = self.read_reg_async(reg::MODE1).await?;
        let awake = (old_mode1 & !(reg::MODE1_RESTART | reg::MODE1_SLEEP)) | reg::MODE1_AI;
        let asleep = awake | reg::MODE1_SLEEP;
        self.write_reg_async(reg::MODE1, asleep).await?;
        self.write_reg_async(reg::PRE_SCALE, prescale).await?;
        self.write_reg_async(reg::MODE1, awake).await?;
        delay.delay_us(OSC_STABILIZE_US).await;
        self.write_reg_async(reg::MODE1, awake | reg::MODE1_RESTART)
            .await?;
        self.prescale = prescale;
        Ok(())
    }

    /// Async twin of [`sleep`](Self::sleep).
    pub async fn sleep_async(&mut self) -> Result<()> {
        let old_mode1 = self.read_reg_async(reg::MODE1).await?;
        let asleep = (old_mode1 & !reg::MODE1_RESTART) | reg::MODE1_SLEEP;
        self.write_reg_async(reg::MODE1, asleep).await
    }

    /// Async twin of [`wake`](Self::wake).
    pub async fn wake_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        let old_mode1 = self.read_reg_async(reg::MODE1).await?;
        let awake = old_mode1 & !(reg::MODE1_RESTART | reg::MODE1_SLEEP);
        self.write_reg_async(reg::MODE1, awake).await?;
        delay.delay_us(OSC_STABILIZE_US).await;
        self.write_reg_async(reg::MODE1, awake | reg::MODE1_RESTART)
            .await
    }

    /// Async twin of [`set_channel_raw`](Self::set_channel_raw).
    pub async fn set_channel_raw_async(&mut self, ch: u8, on: u16, off: u16) -> Result<()> {
        validate_channel(ch)?;
        if on > MAX_DUTY_U12 || off > MAX_DUTY_U12 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_bytes_async(&encode_channel_raw(ch, on, off))
            .await
    }

    /// Async twin of [`set_channel_full_on`](Self::set_channel_full_on).
    pub async fn set_channel_full_on_async(&mut self, ch: u8) -> Result<()> {
        validate_channel(ch)?;
        self.write_bytes_async(&encode_channel_full_on(ch)).await
    }

    /// Async twin of [`set_channel_full_off`](Self::set_channel_full_off).
    pub async fn set_channel_full_off_async(&mut self, ch: u8) -> Result<()> {
        validate_channel(ch)?;
        self.write_bytes_async(&encode_channel_full_off(ch)).await
    }

    /// Async twin of [`set_channel_duty_u12`](Self::set_channel_duty_u12).
    pub async fn set_channel_duty_u12_async(&mut self, ch: u8, duty: u16) -> Result<()> {
        validate_channel(ch)?;
        if duty > MAX_DUTY_U12 {
            return Err(Status::INVALID_ARGUMENT);
        }
        if duty == 0 {
            self.write_bytes_async(&encode_channel_full_off(ch)).await
        } else if duty == MAX_DUTY_U12 {
            self.write_bytes_async(&encode_channel_full_on(ch)).await
        } else {
            self.write_bytes_async(&encode_channel_raw(ch, 0, duty))
                .await
        }
    }

    /// Async twin of [`set_channel_duty_u8`](Self::set_channel_duty_u8).
    pub async fn set_channel_duty_u8_async(&mut self, ch: u8, level: u8) -> Result<()> {
        self.set_channel_duty_u12_async(ch, duty_u8_to_u12(level))
            .await
    }

    /// Async twin of [`set_channel_servo_us`](Self::set_channel_servo_us).
    pub async fn set_channel_servo_us_async(&mut self, ch: u8, pulse_us: u32) -> Result<()> {
        validate_channel(ch)?;
        let ticks = pulse_us_to_ticks(pulse_us, self.osc_hz, self.prescale)?;
        self.set_channel_duty_u12_async(ch, ticks).await
    }

    /// Async twin of [`all_off`](Self::all_off).
    pub async fn all_off_async(&mut self) -> Result<()> {
        self.write_bytes_async(&encode_all_off()).await
    }

    async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_bytes_async(&mut self, bytes: &[u8]) -> Result<()> {
        self.bus
            .write(self.address, bytes)
            .await
            .map_err(i2c_status)
    }
}

/// Borrowed single-channel backlight adapter returned by [`Pca9685::backlight_channel`].
#[derive(Debug)]
pub struct Pca9685Backlight<'a, I> {
    driver: &'a mut Pca9685<I>,
    channel: u8,
    inverted: bool,
}

impl<I> Pca9685Backlight<'_, I> {
    /// Inverts brightness polarity (`level` -> `255 - level`) for active-low backlight circuits.
    pub const fn with_inverted(mut self, inverted: bool) -> Self {
        self.inverted = inverted;
        self
    }

    /// Returns the bound PCA9685 PWM channel index (`0..16`).
    pub const fn channel(&self) -> u8 {
        self.channel
    }

    /// Returns whether brightness polarity is inverted.
    pub const fn is_inverted(&self) -> bool {
        self.inverted
    }

    const fn effective_level(&self, level: u8) -> u8 {
        if self.inverted {
            u8::MAX - level
        } else {
            level
        }
    }
}

impl<I: I2c> BacklightControl for Pca9685Backlight<'_, I> {
    fn set_brightness(&mut self, level: u8) -> Result<()> {
        let effective = self.effective_level(level);
        self.driver.set_channel_duty_u8(self.channel, effective)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBacklightControl for Pca9685Backlight<'_, I> {
    async fn set_brightness_async(&mut self, level: u8) -> Result<()> {
        let effective = self.effective_level(level);
        self.driver
            .set_channel_duty_u8_async(self.channel, effective)
            .await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prescale_and_actual_freq_match_datasheet() {
        // NXP PCA9685 Datasheet Rev. 4 Section 7.3.5: 25 MHz @ 200 Hz -> 30, 50 Hz -> 121.
        assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 200), Ok(30));
        assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 50), Ok(121));
        assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 1526), Ok(MIN_PRESCALE));
        assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 24), Ok(253));

        // Boundary / invalid inputs.
        assert_eq!(prescale_for_freq_hz(0, 200), Err(Status::INVALID_ARGUMENT));
        assert_eq!(
            prescale_for_freq_hz(DEFAULT_OSC_HZ, 0),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            prescale_for_freq_hz(DEFAULT_OSC_HZ, 2000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            prescale_for_freq_hz(DEFAULT_OSC_HZ, 23),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            prescale_for_freq_hz(DEFAULT_OSC_HZ, u32::MAX),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, 30), 197);
        assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, 121), 50);
        assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, MIN_PRESCALE), 1526);
        assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, MAX_PRESCALE), 24);
    }

    #[test]
    fn servo_pulse_and_duty_scaling_math() {
        // At 25 MHz, prescale 121 (~50.03 Hz): 1000 us -> 205, 1500 us -> 307, 2000 us -> 410.
        assert_eq!(pulse_us_to_ticks(0, DEFAULT_OSC_HZ, 121), Ok(0));
        assert_eq!(pulse_us_to_ticks(1000, DEFAULT_OSC_HZ, 121), Ok(205));
        assert_eq!(pulse_us_to_ticks(1500, DEFAULT_OSC_HZ, 121), Ok(307));
        assert_eq!(pulse_us_to_ticks(2000, DEFAULT_OSC_HZ, 121), Ok(410));

        // Out-of-range pulse (> 1 period, > 4095 ticks) or overflow or zero clock.
        assert_eq!(
            pulse_us_to_ticks(20_000, DEFAULT_OSC_HZ, 121),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            pulse_us_to_ticks(u32::MAX, DEFAULT_OSC_HZ, 121),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            pulse_us_to_ticks(1500, 0, 121),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(duty_u8_to_u12(0), 0);
        assert_eq!(duty_u8_to_u12(1), 16);
        assert_eq!(duty_u8_to_u12(128), 2056);
        assert_eq!(duty_u8_to_u12(255), MAX_DUTY_U12);

        assert_eq!(reg::channel_base_reg(0), 0x06);
        assert_eq!(reg::channel_base_reg(15), 0x42);
    }
}
