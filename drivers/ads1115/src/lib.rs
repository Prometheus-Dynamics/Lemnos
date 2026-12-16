//! Generic, board-agnostic Texas Instruments ADS1115 16-bit, 4-channel I2C delta-sigma ADC
//! driver with programmable gain amplifier (PGA) and comparator (`0x48..=0x4B`).
//!
//! Status: `untested on board`.
//!
//! All six PGA full-scale ranges (`±6.144 V` down to `±0.256 V`) convert signed 16-bit raw codes
//! into signed microvolts (`uV`) and millivolts (`mV`) using exact pure 32-bit integer arithmetic
//! (every PGA LSB is an exact dyadic fraction of a microvolt), with zero floating-point codegen,
//! zero 64-bit divisions, and zero steady-state heap allocations. Implements [`AdcChannel`] and
//! [`AsyncAdcChannel`].
//!
//! Register pointers (`0x00..=0x03`), `CONFIG` bitfields (`OS`, `MUX`, `PGA`, `MODE`, `DR`,
//! comparator settings), LSB scaling (`187.5 / 125 / 62.5 / 31.25 / 15.625 / 7.8125 uV`), and
//! conversion-ready threshold configuration (`LO_THRESH = 0x0000`, `HI_THRESH = 0x8000`) follow
//! the Texas Instruments ADS111x Datasheet (SBAS444E, Sections 9.3–9.6).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_adc::AsyncAdcChannel;
pub use lemnos_contract_adc::{AdcChannel, AdcSample};
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address when `ADDR` is tied to `GND` (default).
pub const ADDR_GND: u8 = 0x48;
/// 7-bit I2C address when `ADDR` is tied to `VDD`.
pub const ADDR_VDD: u8 = 0x49;
/// 7-bit I2C address when `ADDR` is tied to `SDA`.
pub const ADDR_SDA: u8 = 0x4A;
/// 7-bit I2C address when `ADDR` is tied to `SCL`.
pub const ADDR_SCL: u8 = 0x4B;
/// Default 7-bit I2C address (`ADDR_GND` = `0x48`).
pub const DEFAULT_ADDRESS: u8 = ADDR_GND;

/// Number of single-ended analog input channels (`AIN0..=AIN3`).
pub const CHANNEL_COUNT: u8 = 4;

/// Maximum status-register polls in delay-free [`AdcChannel::read_adc_fixed`].
const MAX_POLL_RETRIES: u32 = 1_000;
/// Maximum poll iterations in [`Ads1115::read_single_shot`] (200 x 1 ms > 125 ms @ 8 SPS).
const MAX_DELAYED_POLL_MS: u32 = 200;

/// ADS1115 8-bit register pointer addresses (TI SBAS444E Table 6).
pub mod reg {
    /// 16-bit signed two's complement conversion result register.
    pub const CONVERSION: u8 = 0x00;
    /// 16-bit operational status and configuration register.
    pub const CONFIG: u8 = 0x01;
    /// 16-bit signed comparator low threshold register.
    pub const LO_THRESH: u8 = 0x02;
    /// 16-bit signed comparator high threshold register.
    pub const HI_THRESH: u8 = 0x03;

    /// `CONFIG` bit 15: write `1` to start a single-shot conversion; reads `1` when idle/ready.
    pub const CONFIG_OS: u16 = 1 << 15;
    /// `CONFIG` bit 8: `1` = single-shot/power-down mode, `0` = continuous conversion mode.
    pub const CONFIG_MODE_SINGLE: u16 = 1 << 8;
    /// `CONFIG` bits 1..0 = `0b11`: disable comparator and set `ALERT/RDY` high-Z.
    pub const CONFIG_COMP_QUE_DISABLE: u16 = 0b11;
    /// `CONFIG` bits 1..0 = `0b00`: assert `ALERT/RDY` after one conversion.
    pub const CONFIG_COMP_QUE_ONE: u16 = 0b00;
}

/// Input multiplexer configuration (`CONFIG[14:12]`, TI SBAS444E Table 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Mux {
    /// Differential `AIN0 - AIN1`.
    Diff01 = 0b000,
    /// Differential `AIN0 - AIN3`.
    Diff03 = 0b001,
    /// Differential `AIN1 - AIN3`.
    Diff13 = 0b010,
    /// Differential `AIN2 - AIN3`.
    Diff23 = 0b011,
    /// Single-ended `AIN0 - GND`.
    #[default]
    Single0 = 0b100,
    /// Single-ended `AIN1 - GND`.
    Single1 = 0b101,
    /// Single-ended `AIN2 - GND`.
    Single2 = 0b110,
    /// Single-ended `AIN3 - GND`.
    Single3 = 0b111,
}

impl Mux {
    /// Maps single-ended channel index `0..=3` to [`Mux::Single0`]..=[`Mux::Single3`].
    pub const fn single_ended(channel: u8) -> Result<Self> {
        match channel {
            0 => Ok(Self::Single0),
            1 => Ok(Self::Single1),
            2 => Ok(Self::Single2),
            3 => Ok(Self::Single3),
            _ => Err(Status::INVALID_ARGUMENT),
        }
    }
}

/// Programmable Gain Amplifier full-scale range (`CONFIG[11:9]`, TI SBAS444E Table 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Gain {
    /// `±6.144 V` full-scale (`187.5 uV / LSB`). Note: input pins must remain within `VDD + 0.3 V`.
    Fs6_144V = 0b000,
    /// `±4.096 V` full-scale (`125.0 uV / LSB`).
    Fs4_096V = 0b001,
    /// `±2.048 V` full-scale (`62.5 uV / LSB`, ADS1115 power-on default).
    #[default]
    Fs2_048V = 0b010,
    /// `±1.024 V` full-scale (`31.25 uV / LSB`).
    Fs1_024V = 0b011,
    /// `±0.512 V` full-scale (`15.625 uV / LSB`).
    Fs0_512V = 0b100,
    /// `±0.256 V` full-scale (`7.8125 uV / LSB`).
    Fs0_256V = 0b101,
}

impl Gain {
    /// Full-scale range in millivolts (`6144`, `4096`, `2048`, `1024`, `512`, `256`).
    pub const fn full_scale_mv(self) -> u16 {
        match self {
            Self::Fs6_144V => 6_144,
            Self::Fs4_096V => 4_096,
            Self::Fs2_048V => 2_048,
            Self::Fs1_024V => 1_024,
            Self::Fs0_512V => 512,
            Self::Fs0_256V => 256,
        }
    }
}

/// Conversion data rate (`CONFIG[7:5]`, TI SBAS444E Table 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum DataRate {
    /// 8 samples per second (~125 ms / sample).
    Sps8 = 0b000,
    /// 16 samples per second (~62.5 ms / sample).
    Sps16 = 0b001,
    /// 32 samples per second (~31.25 ms / sample).
    Sps32 = 0b010,
    /// 64 samples per second (~15.63 ms / sample).
    Sps64 = 0b011,
    /// 128 samples per second (~7.81 ms / sample, power-on default).
    #[default]
    Sps128 = 0b100,
    /// 250 samples per second (~4.0 ms / sample).
    Sps250 = 0b101,
    /// 475 samples per second (~2.11 ms / sample).
    Sps475 = 0b110,
    /// 860 samples per second (~1.16 ms / sample).
    Sps860 = 0b111,
}

impl DataRate {
    /// Nominal single-conversion time in microseconds (rounded up).
    pub const fn conversion_us(self) -> u32 {
        match self {
            Self::Sps8 => 125_000,
            Self::Sps16 => 62_500,
            Self::Sps32 => 31_250,
            Self::Sps64 => 15_625,
            Self::Sps128 => 7_813,
            Self::Sps250 => 4_000,
            Self::Sps475 => 2_106,
            Self::Sps860 => 1_163,
        }
    }
}

/// Conversion operating mode (`CONFIG[8]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OperatingMode {
    /// Continuous conversion mode (`MODE = 0`).
    Continuous,
    /// Power-down single-shot mode (`MODE = 1`, power-on default).
    #[default]
    SingleShot,
}

/// ADS1115 configuration parameters encoded into the 16-bit `CONFIG` register (`0x01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdsConfig {
    /// Active input multiplexer selection.
    pub mux: Mux,
    /// Programmable gain full-scale range.
    pub gain: Gain,
    /// Single-shot vs continuous conversion mode.
    pub mode: OperatingMode,
    /// Sampling rate (`8..=860 SPS`).
    pub data_rate: DataRate,
    /// When `true`, asserts `ALERT/RDY` after one conversion (`COMP_QUE = 0b00`); otherwise
    /// comparator is disabled (`COMP_QUE = 0b11`).
    pub enable_alert_rdy: bool,
}

impl Default for AdsConfig {
    fn default() -> Self {
        Self {
            mux: Mux::Single0,
            gain: Gain::Fs4_096V,
            mode: OperatingMode::SingleShot,
            data_rate: DataRate::Sps128,
            enable_alert_rdy: false,
        }
    }
}

impl AdsConfig {
    /// Encodes this configuration into a 16-bit `CONFIG` word; sets bit 15 (`OS`) when `start_single` is `true`.
    pub const fn encode(self, start_single: bool) -> u16 {
        let os = if start_single { reg::CONFIG_OS } else { 0 };
        let mux = (self.mux as u16) << 12;
        let pga = (self.gain as u16) << 9;
        let mode = match self.mode {
            OperatingMode::Continuous => 0,
            OperatingMode::SingleShot => reg::CONFIG_MODE_SINGLE,
        };
        let dr = (self.data_rate as u16) << 5;
        let comp_que = if self.enable_alert_rdy {
            reg::CONFIG_COMP_QUE_ONE
        } else {
            reg::CONFIG_COMP_QUE_DISABLE
        };
        os | mux | pga | mode | dr | comp_que
    }
}

/// Converts a signed 16-bit ADS1115 conversion code into signed microvolts (`uV`) for `gain`
/// using pure 32-bit integer arithmetic with nearest-microvolt rounding.
///
/// Maximum intermediate magnitude is `32_768 * 375 = 12_288_000`, which fits in `i32` without
/// overflow and emits zero floating-point or 64-bit division instructions.
pub const fn raw_to_uv(raw: i16, gain: Gain) -> i32 {
    let r = raw as i32;
    match gain {
        // 187.5 uV/LSB = 375 / 2
        Gain::Fs6_144V => round_div_pow2(r * 375, 1),
        // 125 uV/LSB exact
        Gain::Fs4_096V => r * 125,
        // 62.5 uV/LSB = 125 / 2
        Gain::Fs2_048V => round_div_pow2(r * 125, 1),
        // 31.25 uV/LSB = 125 / 4
        Gain::Fs1_024V => round_div_pow2(r * 125, 2),
        // 15.625 uV/LSB = 125 / 8
        Gain::Fs0_512V => round_div_pow2(r * 125, 3),
        // 7.8125 uV/LSB = 125 / 16
        Gain::Fs0_256V => round_div_pow2(r * 125, 4),
    }
}

/// Converts a signed 16-bit ADS1115 code into a full [`AdcSample`].
pub const fn decode_sample(raw: i16, gain: Gain) -> AdcSample {
    AdcSample {
        raw: raw as i32,
        voltage_uv: raw_to_uv(raw, gain),
    }
}

const fn round_div_pow2(num: i32, shift: u32) -> i32 {
    let half = 1i32 << (shift - 1);
    let denom = 1i32 << shift;
    if num >= 0 {
        (num + half) / denom
    } else {
        (num - half) / denom
    }
}

/// Generic Texas Instruments ADS1115 16-bit 4-channel I2C ADC driver.
#[derive(Debug)]
pub struct Ads1115<I> {
    bus: I,
    address: u8,
    config: AdsConfig,
}

impl<I> Ads1115<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` (`0x48..=0x4B`) without touching
    /// hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x48..=0x4B`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(ADDR_GND..=ADDR_SCL).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            config: AdsConfig::default(),
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x48`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: AdsConfig {
                mux: Mux::Single0,
                gain: Gain::Fs4_096V,
                mode: OperatingMode::SingleShot,
                data_rate: DataRate::Sps128,
                enable_alert_rdy: false,
            },
        }
    }

    /// Sets the initial [`AdsConfig`] (applied on next conversion or [`write_config`](Self::write_config)).
    pub const fn with_config(mut self, config: AdsConfig) -> Self {
        self.config = config;
        self
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the cached [`AdsConfig`].
    pub const fn config(&self) -> AdsConfig {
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

impl<I: I2c> Ads1115<I> {
    /// Writes `config` to the 16-bit `CONFIG` register (`0x01`) and caches it.
    pub fn write_config(&mut self, config: AdsConfig) -> Result<()> {
        let word = config.encode(false);
        self.write_u16(reg::CONFIG, word)?;
        self.config = config;
        Ok(())
    }

    /// Reads the raw 16-bit `CONFIG` register (`0x01`).
    pub fn read_config(&mut self) -> Result<u16> {
        self.read_u16(reg::CONFIG)
    }

    /// Writes signed 16-bit comparator low and high threshold registers (`0x02`, `0x03`).
    pub fn set_thresholds(&mut self, lo: i16, hi: i16) -> Result<()> {
        self.write_u16(reg::LO_THRESH, lo as u16)?;
        self.write_u16(reg::HI_THRESH, hi as u16)
    }

    /// Configures `LO_THRESH = 0x0000` and `HI_THRESH = 0x8000` so `ALERT/RDY` pulses on every
    /// completed conversion (when `enable_alert_rdy` is set in [`AdsConfig`]).
    pub fn enable_conversion_ready_pin(&mut self) -> Result<()> {
        self.write_u16(reg::LO_THRESH, 0x0000)?;
        self.write_u16(reg::HI_THRESH, 0x8000)
    }

    /// Returns `true` when the ADC is idle / conversion complete (`CONFIG` bit 15 == 1).
    pub fn is_conversion_ready(&mut self) -> Result<bool> {
        Ok((self.read_config()? & reg::CONFIG_OS) != 0)
    }

    /// Reads the latest signed 16-bit raw code from `CONVERSION` (`0x00`).
    pub fn read_raw(&mut self) -> Result<i16> {
        Ok(self.read_u16(reg::CONVERSION)? as i16)
    }

    /// Reads `CONVERSION` (`0x00`) and scales it into [`AdcSample`] using the cached PGA gain.
    pub fn read_sample(&mut self) -> Result<AdcSample> {
        let raw = self.read_raw()?;
        Ok(decode_sample(raw, self.config.gain))
    }

    /// Starts one single-shot conversion on `mux` with the cached gain and data rate.
    pub fn start_single_shot(&mut self, mux: Mux) -> Result<()> {
        let mut cfg = self.config;
        cfg.mux = mux;
        cfg.mode = OperatingMode::SingleShot;
        self.write_u16(reg::CONFIG, cfg.encode(true))?;
        self.config = cfg;
        Ok(())
    }

    /// Starts continuous conversion mode on `mux` with the cached gain and data rate.
    pub fn start_continuous(&mut self, mux: Mux) -> Result<()> {
        let mut cfg = self.config;
        cfg.mux = mux;
        cfg.mode = OperatingMode::Continuous;
        self.write_u16(reg::CONFIG, cfg.encode(false))?;
        self.config = cfg;
        Ok(())
    }

    /// Runs a single-shot conversion on `mux`, waits for nominal conversion time and polls `OS`
    /// using `delay`, then reads and converts the result.
    pub fn read_single_shot<D: DelayNs>(&mut self, mux: Mux, delay: &mut D) -> Result<AdcSample> {
        self.start_single_shot(mux)?;
        delay.delay_us(self.config.data_rate.conversion_us());
        for _ in 0..MAX_DELAYED_POLL_MS {
            if self.is_conversion_ready()? {
                return self.read_sample();
            }
            delay.delay_ms(1);
        }
        Err(Status::TIMED_OUT)
    }

    /// Triggers a single-shot conversion on single-ended channel `0..=3`, polls `CONFIG.OS` up to
    /// a bounded retry limit without a delay object, and returns the decoded [`AdcSample`].
    pub fn read_channel_blocking_poll(&mut self, channel: u8) -> Result<AdcSample> {
        let mux = Mux::single_ended(channel)?;
        self.start_single_shot(mux)?;
        for _ in 0..MAX_POLL_RETRIES {
            if self.is_conversion_ready()? {
                return self.read_sample();
            }
        }
        Err(Status::TIMED_OUT)
    }

    fn read_u16(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write_u16(&mut self, register: u8, value: u16) -> Result<()> {
        let v = value.to_be_bytes();
        self.bus
            .write(self.address, &[register, v[0], v[1]])
            .map_err(i2c_status)
    }
}

impl<I: I2c> AdcChannel for Ads1115<I> {
    fn read_adc_fixed(&mut self, channel: u8) -> Result<AdcSample> {
        self.read_channel_blocking_poll(channel)
    }

    fn channel_count(&self) -> u8 {
        CHANNEL_COUNT
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ads1115<I> {
    /// Async twin of [`write_config`](Self::write_config).
    pub async fn write_config_async(&mut self, config: AdsConfig) -> Result<()> {
        let word = config.encode(false);
        self.write_u16_async(reg::CONFIG, word).await?;
        self.config = config;
        Ok(())
    }

    /// Async twin of [`read_config`](Self::read_config).
    pub async fn read_config_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::CONFIG).await
    }

    /// Async twin of [`set_thresholds`](Self::set_thresholds).
    pub async fn set_thresholds_async(&mut self, lo: i16, hi: i16) -> Result<()> {
        self.write_u16_async(reg::LO_THRESH, lo as u16).await?;
        self.write_u16_async(reg::HI_THRESH, hi as u16).await
    }

    /// Async twin of [`enable_conversion_ready_pin`](Self::enable_conversion_ready_pin).
    pub async fn enable_conversion_ready_pin_async(&mut self) -> Result<()> {
        self.write_u16_async(reg::LO_THRESH, 0x0000).await?;
        self.write_u16_async(reg::HI_THRESH, 0x8000).await
    }

    /// Async twin of [`is_conversion_ready`](Self::is_conversion_ready).
    pub async fn is_conversion_ready_async(&mut self) -> Result<bool> {
        Ok((self.read_config_async().await? & reg::CONFIG_OS) != 0)
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<i16> {
        Ok(self.read_u16_async(reg::CONVERSION).await? as i16)
    }

    /// Async twin of [`read_sample`](Self::read_sample).
    pub async fn read_sample_async(&mut self) -> Result<AdcSample> {
        let raw = self.read_raw_async().await?;
        Ok(decode_sample(raw, self.config.gain))
    }

    /// Async twin of [`start_single_shot`](Self::start_single_shot).
    pub async fn start_single_shot_async(&mut self, mux: Mux) -> Result<()> {
        let mut cfg = self.config;
        cfg.mux = mux;
        cfg.mode = OperatingMode::SingleShot;
        self.write_u16_async(reg::CONFIG, cfg.encode(true)).await?;
        self.config = cfg;
        Ok(())
    }

    /// Async twin of [`start_continuous`](Self::start_continuous).
    pub async fn start_continuous_async(&mut self, mux: Mux) -> Result<()> {
        let mut cfg = self.config;
        cfg.mux = mux;
        cfg.mode = OperatingMode::Continuous;
        self.write_u16_async(reg::CONFIG, cfg.encode(false)).await?;
        self.config = cfg;
        Ok(())
    }

    /// Async twin of [`read_single_shot`](Self::read_single_shot).
    pub async fn read_single_shot_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mux: Mux,
        delay: &mut D,
    ) -> Result<AdcSample> {
        self.start_single_shot_async(mux).await?;
        delay.delay_us(self.config.data_rate.conversion_us()).await;
        for _ in 0..MAX_DELAYED_POLL_MS {
            if self.is_conversion_ready_async().await? {
                return self.read_sample_async().await;
            }
            delay.delay_ms(1).await;
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`read_channel_blocking_poll`](Self::read_channel_blocking_poll).
    pub async fn read_channel_blocking_poll_async(&mut self, channel: u8) -> Result<AdcSample> {
        let mux = Mux::single_ended(channel)?;
        self.start_single_shot_async(mux).await?;
        for _ in 0..MAX_POLL_RETRIES {
            if self.is_conversion_ready_async().await? {
                return self.read_sample_async().await;
            }
        }
        Err(Status::TIMED_OUT)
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
        let v = value.to_be_bytes();
        self.bus
            .write(self.address, &[register, v[0], v[1]])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncAdcChannel for Ads1115<I> {
    async fn read_adc_fixed_async(&mut self, channel: u8) -> Result<AdcSample> {
        self.read_channel_blocking_poll_async(channel).await
    }

    fn channel_count(&self) -> u8 {
        CHANNEL_COUNT
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_integer_pga_scaling_covers_all_six_ranges() {
        // Full negative scale (-32768) is exact across every PGA gain.
        assert_eq!(raw_to_uv(i16::MIN, Gain::Fs6_144V), -6_144_000);
        assert_eq!(raw_to_uv(i16::MIN, Gain::Fs4_096V), -4_096_000);
        assert_eq!(raw_to_uv(i16::MIN, Gain::Fs2_048V), -2_048_000);
        assert_eq!(raw_to_uv(i16::MIN, Gain::Fs1_024V), -1_024_000);
        assert_eq!(raw_to_uv(i16::MIN, Gain::Fs0_512V), -512_000);
        assert_eq!(raw_to_uv(i16::MIN, Gain::Fs0_256V), -256_000);

        // Positive mid-scale and zero checks
        assert_eq!(raw_to_uv(0, Gain::Fs4_096V), 0);
        assert_eq!(raw_to_uv(16_000, Gain::Fs4_096V), 2_000_000);
        assert_eq!(decode_sample(26_400, Gain::Fs4_096V).voltage_mv(), 3_300);
        assert_eq!(raw_to_uv(1, Gain::Fs6_144V), 188); // 187.5 uV rounded
        assert_eq!(raw_to_uv(-1, Gain::Fs6_144V), -188);
        assert_eq!(raw_to_uv(16_384, Gain::Fs0_256V), 128_000);
    }

    #[test]
    fn config_encoding_matches_datasheet_bit_positions() {
        let cfg = AdsConfig {
            mux: Mux::Single2,
            gain: Gain::Fs4_096V,
            mode: OperatingMode::SingleShot,
            data_rate: DataRate::Sps250,
            enable_alert_rdy: false,
        };
        // OS=1 | MUX=110 | PGA=001 | MODE=1 | DR=101 | COMP_QUE=11
        // 1_110_001_1_101_00011 = 0xE3A3
        assert_eq!(cfg.encode(true), 0xE3A3);
        assert_eq!(cfg.encode(false), 0x63A3);
    }
}
