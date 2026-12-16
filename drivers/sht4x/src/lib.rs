//! Generic Sensirion SHT4x (SHT40 / SHT41 / SHT45) digital humidity and temperature
//! sensor driver over I2C (`0x44` / `0x45` / `0x46`, single-byte commands).
//!
//! Status: `untested on board`.
//!
//! Every measurement and serial read checks Sensirion's CRC-8 checksum (polynomial `0x31`,
//! init `0xFF`, returning `Status::IO` on mismatch). Raw 16-bit ADC counts convert to
//! millicelsius (`temp_mc: i32`) and millipercent-RH (`rh_mpct: u32`) with pure 32-bit
//! integer arithmetic, zero floats, zero 64-bit divisions, and zero steady-state allocations.
//!
//! Implements [`HumiditySensor`] and [`TempSensor`], plus `AsyncHumiditySensor` and
//! `AsyncTempSensor` when the `async` feature is enabled.
//!
//! Command bytes, heater pulse durations, measurement times, CRC-8 parameters (test vector
//! `[0xBE, 0xEF] -> 0x92`), and conversion formulas (`T = -45 + 175 * S_T / 65535`,
//! `RH = -6 + 125 * S_RH / 65535`, clamped to `0..=100 %RH`) follow the Sensirion SHT4x
//! Datasheet (SHT40 / SHT41 / SHT45), Table 10.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_humidity::AsyncHumiditySensor;
pub use lemnos_contract_humidity::{HumiditySample, HumiditySensor};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// Standard 7-bit I2C address (SHT4x-AD1B).
pub const DEFAULT_ADDRESS: u8 = 0x44;
/// Alternate 7-bit I2C address (SHT4x-BD1B).
pub const ALT_ADDRESS: u8 = 0x45;
/// Second alternate 7-bit I2C address (SHT4x-CD1B).
pub const ALT_ADDRESS_46: u8 = 0x46;

/// Soft-reset wait time in milliseconds (datasheet: max 1 ms).
const SOFT_RESET_WAIT_MS: u32 = 1;
/// Serial-number read wait time in milliseconds.
const READ_SERIAL_WAIT_MS: u32 = 1;

/// Sensirion SHT4x single-byte I2C command codes (Sensirion SHT4x Datasheet Table 10).
pub mod cmd {
    /// Measure T & RH with high precision (wait 9 ms).
    pub const MEASURE_HIGH: u8 = 0xFD;
    /// Measure T & RH with medium precision (wait 5 ms).
    pub const MEASURE_MEDIUM: u8 = 0xF6;
    /// Measure T & RH with lowest precision (wait 2 ms).
    pub const MEASURE_LOW: u8 = 0xE0;
    /// Read 32-bit serial number (two 16-bit words, each followed by CRC-8; wait 1 ms).
    pub const READ_SERIAL: u8 = 0x89;
    /// Soft reset (wait 1 ms).
    pub const SOFT_RESET: u8 = 0x94;
    /// Activate heater with 200 mW for 1 s, then measure with high precision (wait 1100 ms).
    pub const HEATER_200MW_1S: u8 = 0x39;
    /// Activate heater with 200 mW for 0.1 s, then measure with high precision (wait 110 ms).
    pub const HEATER_200MW_100MS: u8 = 0x32;
    /// Activate heater with 110 mW for 1 s, then measure with high precision (wait 1100 ms).
    pub const HEATER_110MW_1S: u8 = 0x2F;
    /// Activate heater with 110 mW for 0.1 s, then measure with high precision (wait 110 ms).
    pub const HEATER_110MW_100MS: u8 = 0x24;
    /// Activate heater with 20 mW for 1 s, then measure with high precision (wait 1100 ms).
    pub const HEATER_20MW_1S: u8 = 0x1E;
    /// Activate heater with 20 mW for 0.1 s, then measure with high precision (wait 110 ms).
    pub const HEATER_20MW_100MS: u8 = 0x15;
}

/// Measurement repeatability (trades noise floor for conversion time and energy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Repeatability {
    /// High precision (9 ms wait, datasheet max 8.3 ms).
    #[default]
    High,
    /// Medium precision (5 ms wait, datasheet max 4.5 ms).
    Medium,
    /// Low precision (2 ms wait, datasheet max 1.6 ms).
    Low,
}

impl Repeatability {
    /// Returns the single-byte measurement command for this repeatability.
    pub const fn command(self) -> u8 {
        match self {
            Self::High => cmd::MEASURE_HIGH,
            Self::Medium => cmd::MEASURE_MEDIUM,
            Self::Low => cmd::MEASURE_LOW,
        }
    }

    /// Returns the conversion wait time in milliseconds.
    pub const fn delay_ms(self) -> u32 {
        match self {
            Self::High => 9,
            Self::Medium => 5,
            Self::Low => 2,
        }
    }
}

/// Integrated heater pulse power and duration (Sensirion SHT4x Datasheet Table 10).
///
/// The sensor turns the heater off automatically after the pulse and runs a high-precision
/// measurement right before the frame is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HeaterPulse {
    /// 200 mW for 1 s (1100 ms wait).
    Mw200For1s,
    /// 200 mW for 100 ms (110 ms wait).
    Mw200For100ms,
    /// 110 mW for 1 s (1100 ms wait).
    Mw110For1s,
    /// 110 mW for 100 ms (110 ms wait).
    Mw110For100ms,
    /// 20 mW for 1 s (1100 ms wait).
    Mw20For1s,
    /// 20 mW for 100 ms (110 ms wait).
    Mw20For100ms,
}

impl HeaterPulse {
    /// Returns the single-byte heater command for this pulse.
    pub const fn command(self) -> u8 {
        match self {
            Self::Mw200For1s => cmd::HEATER_200MW_1S,
            Self::Mw200For100ms => cmd::HEATER_200MW_100MS,
            Self::Mw110For1s => cmd::HEATER_110MW_1S,
            Self::Mw110For100ms => cmd::HEATER_110MW_100MS,
            Self::Mw20For1s => cmd::HEATER_20MW_1S,
            Self::Mw20For100ms => cmd::HEATER_20MW_100MS,
        }
    }

    /// Returns the total wait time in milliseconds (heater pulse plus measurement).
    pub const fn delay_ms(self) -> u32 {
        match self {
            Self::Mw200For1s | Self::Mw110For1s | Self::Mw20For1s => 1_100,
            Self::Mw200For100ms | Self::Mw110For100ms | Self::Mw20For100ms => 110,
        }
    }
}

/// One decoded SHT4x temperature and relative humidity reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Measurement {
    /// Temperature in millicelsius (`-45_000..=130_000`, where `25_000` = `+25.000 °C`).
    pub temp_mc: i32,
    /// Relative humidity in millipercent (`0..=100_000`, where `50_000` = `50.000% RH`).
    pub rh_mpct: u32,
}

impl Measurement {
    /// Converts this reading into a [`HumiditySample`] in hundredths of a degree and percent.
    ///
    /// Rounds `temp_mc` half away from zero to `temp_c_x100: i16`, and rounds `rh_mpct` to
    /// `rh_pct_x100: u16` clamped to `0..=10_000`.
    pub const fn to_humidity_sample(self) -> HumiditySample {
        let t_x100 = if self.temp_mc >= 0 {
            self.temp_mc.saturating_add(5) / 10
        } else {
            self.temp_mc.saturating_sub(5) / 10
        };
        let temp_c_x100 = if t_x100 > i16::MAX as i32 {
            i16::MAX
        } else if t_x100 < i16::MIN as i32 {
            i16::MIN
        } else {
            t_x100 as i16
        };

        let rh_x100 = self.rh_mpct.saturating_add(5) / 10;
        let rh_pct_x100 = if rh_x100 > 10_000 {
            10_000
        } else {
            rh_x100 as u16
        };

        HumiditySample {
            rh_pct_x100,
            temp_c_x100,
        }
    }
}

/// Computes Sensirion CRC-8 (polynomial `0x31`, initial value `0xFF`, final XOR `0x00`).
pub const fn crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0xFF;
    let mut i = 0;
    while i < data.len() {
        crc ^= data[i];
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x31;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        i += 1;
    }
    crc
}

/// Converts a raw 16-bit SHT4x temperature word to millicelsius (`-45_000..=130_000`)
/// using pure 32-bit integer arithmetic (`175_000 / 65_535 = 35_000 / 13_107`).
pub const fn raw_temp_to_mc(raw: u16) -> i32 {
    let scaled = ((raw as u32) * 35_000 + 6_553) / 13_107;
    (scaled as i32) - 45_000
}

/// Converts a raw 16-bit SHT4x humidity word to millipercent-RH (`0..=100_000`)
/// using pure 32-bit integer arithmetic (`125_000 / 65_535 = 25_000 / 13_107`).
///
/// Out-of-range raw counts are clamped to `0..=100_000` per the SHT4x datasheet.
pub const fn raw_rh_to_mpct(raw: u16) -> u32 {
    let scaled = ((raw as u32) * 25_000 + 6_553) / 13_107;
    let signed = (scaled as i32) - 6_000;
    if signed <= 0 {
        0
    } else if signed >= 100_000 {
        100_000
    } else {
        signed as u32
    }
}

/// Verifies both Sensirion CRC-8 bytes and decodes a 6-byte measurement frame
/// `[T_MSB, T_LSB, T_CRC, RH_MSB, RH_LSB, RH_CRC]` into a [`Measurement`].
///
/// Returns `Err(Status::IO)` if either CRC-8 byte does not match.
pub const fn decode_measurement(buf: [u8; 6]) -> Result<Measurement> {
    if crc8(&[buf[0], buf[1]]) != buf[2] || crc8(&[buf[3], buf[4]]) != buf[5] {
        return Err(Status::IO);
    }
    let raw_t = u16::from_be_bytes([buf[0], buf[1]]);
    let raw_rh = u16::from_be_bytes([buf[3], buf[4]]);
    Ok(Measurement {
        temp_mc: raw_temp_to_mc(raw_t),
        rh_mpct: raw_rh_to_mpct(raw_rh),
    })
}

/// Verifies both Sensirion CRC-8 bytes and decodes a 6-byte serial number frame
/// `[HI_MSB, HI_LSB, HI_CRC, LO_MSB, LO_LSB, LO_CRC]` into a 32-bit serial number.
///
/// Returns `Err(Status::IO)` if either CRC-8 byte does not match.
pub const fn decode_serial(buf: [u8; 6]) -> Result<u32> {
    if crc8(&[buf[0], buf[1]]) != buf[2] || crc8(&[buf[3], buf[4]]) != buf[5] {
        return Err(Status::IO);
    }
    let hi = u16::from_be_bytes([buf[0], buf[1]]) as u32;
    let lo = u16::from_be_bytes([buf[3], buf[4]]) as u32;
    Ok((hi << 16) | lo)
}

/// Generic Sensirion SHT40 / SHT41 / SHT45 I2C humidity and temperature sensor driver.
///
/// Owns both the I2C bus `I` and delay provider `D` so [`HumiditySensor`], [`TempSensor`],
/// and their async twins can issue a non-clock-stretched command, wait for conversion, and
/// read back the CRC-protected 6-byte frame directly.
#[derive(Debug)]
pub struct Sht4x<I, D> {
    bus: I,
    delay: D,
    address: u8,
    repeatability: Repeatability,
}

impl<I, D> Sht4x<I, D> {
    /// Creates a new driver on `bus` with `delay` at 7-bit I2C `address` without touching
    /// hardware yet.
    ///
    /// Standard addresses are [`DEFAULT_ADDRESS`] (`0x44`), [`ALT_ADDRESS`] (`0x45`), and
    /// [`ALT_ADDRESS_46`] (`0x46`). Returns `INVALID_ARGUMENT` if `address` is outside
    /// `0x08..=0x77`.
    pub fn new(bus: I, delay: D, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            delay,
            address,
            repeatability: Repeatability::High,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x44`) with [`Repeatability::High`].
    pub const fn with_default_address(bus: I, delay: D) -> Self {
        Self {
            bus,
            delay,
            address: DEFAULT_ADDRESS,
            repeatability: Repeatability::High,
        }
    }

    /// Sets the repeatability used by [`measure`](Self::measure) and sensor trait reads.
    pub const fn with_repeatability(mut self, rep: Repeatability) -> Self {
        self.repeatability = rep;
        self
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active repeatability setting.
    pub const fn repeatability(&self) -> Repeatability {
        self.repeatability
    }

    /// Updates the repeatability used by [`measure`](Self::measure) and sensor trait reads.
    pub fn set_repeatability(&mut self, rep: Repeatability) {
        self.repeatability = rep;
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Borrows the underlying delay provider.
    pub fn delay(&self) -> &D {
        &self.delay
    }

    /// Mutably borrows the underlying delay provider.
    pub fn delay_mut(&mut self) -> &mut D {
        &mut self.delay
    }

    /// Consumes the driver and returns the underlying I2C bus and delay provider.
    pub fn release(self) -> (I, D) {
        (self.bus, self.delay)
    }
}

impl<I: I2c, D: DelayNs> Sht4x<I, D> {
    /// Issues a software reset (`0x94`) and waits 1 ms.
    pub fn soft_reset(&mut self) -> Result<()> {
        self.write_cmd(cmd::SOFT_RESET)?;
        self.delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Reads and CRC-validates the 32-bit factory serial number (`0x89`).
    pub fn read_serial(&mut self) -> Result<u32> {
        let buf = self.cmd_delay_read6(cmd::READ_SERIAL, READ_SERIAL_WAIT_MS)?;
        decode_serial(buf)
    }

    /// Runs a measurement using the configured [`Repeatability`] and verifies both CRCs.
    pub fn measure(&mut self) -> Result<Measurement> {
        self.measure_with(self.repeatability)
    }

    /// Runs a measurement with an explicit [`Repeatability`] and verifies both CRCs.
    pub fn measure_with(&mut self, rep: Repeatability) -> Result<Measurement> {
        let buf = self.cmd_delay_read6(rep.command(), rep.delay_ms())?;
        decode_measurement(buf)
    }

    /// Runs a heater pulse followed by a high-precision measurement and verifies both CRCs.
    pub fn measure_with_heater(&mut self, pulse: HeaterPulse) -> Result<Measurement> {
        let buf = self.cmd_delay_read6(pulse.command(), pulse.delay_ms())?;
        decode_measurement(buf)
    }

    /// Runs a measurement using the configured repeatability and converts it to a
    /// [`HumiditySample`].
    pub fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
        self.measure().map(Measurement::to_humidity_sample)
    }

    fn write_cmd(&mut self, command: u8) -> Result<()> {
        self.bus.write(self.address, &[command]).map_err(i2c_status)
    }

    fn cmd_delay_read6(&mut self, command: u8, wait_ms: u32) -> Result<[u8; 6]> {
        self.write_cmd(command)?;
        self.delay.delay_ms(wait_ms);
        let mut buf = [0u8; 6];
        self.bus.read(self.address, &mut buf).map_err(i2c_status)?;
        Ok(buf)
    }
}

impl<I: I2c, D: DelayNs> HumiditySensor for Sht4x<I, D> {
    fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
        Sht4x::read_humidity_fixed(self)
    }
}

impl<I: I2c, D: DelayNs> TempSensor for Sht4x<I, D> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        self.read_humidity_fixed().map(|s| s.temp_c_x100)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c, D: lemnos_hal::asynch::delay::DelayNs> Sht4x<I, D> {
    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async(&mut self) -> Result<()> {
        self.write_cmd_async(cmd::SOFT_RESET).await?;
        self.delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`read_serial`](Self::read_serial).
    pub async fn read_serial_async(&mut self) -> Result<u32> {
        let buf = self
            .cmd_delay_read6_async(cmd::READ_SERIAL, READ_SERIAL_WAIT_MS)
            .await?;
        decode_serial(buf)
    }

    /// Async twin of [`measure`](Self::measure).
    pub async fn measure_async(&mut self) -> Result<Measurement> {
        self.measure_with_async(self.repeatability).await
    }

    /// Async twin of [`measure_with`](Self::measure_with).
    pub async fn measure_with_async(&mut self, rep: Repeatability) -> Result<Measurement> {
        let buf = self
            .cmd_delay_read6_async(rep.command(), rep.delay_ms())
            .await?;
        decode_measurement(buf)
    }

    /// Async twin of [`measure_with_heater`](Self::measure_with_heater).
    pub async fn measure_with_heater_async(&mut self, pulse: HeaterPulse) -> Result<Measurement> {
        let buf = self
            .cmd_delay_read6_async(pulse.command(), pulse.delay_ms())
            .await?;
        decode_measurement(buf)
    }

    /// Async twin of [`read_humidity_fixed`](Self::read_humidity_fixed).
    pub async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample> {
        self.measure_async()
            .await
            .map(Measurement::to_humidity_sample)
    }

    async fn write_cmd_async(&mut self, command: u8) -> Result<()> {
        self.bus
            .write(self.address, &[command])
            .await
            .map_err(i2c_status)
    }

    async fn cmd_delay_read6_async(&mut self, command: u8, wait_ms: u32) -> Result<[u8; 6]> {
        self.write_cmd_async(command).await?;
        self.delay.delay_ms(wait_ms).await;
        let mut buf = [0u8; 6];
        self.bus
            .read(self.address, &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c, D: lemnos_hal::asynch::delay::DelayNs> AsyncHumiditySensor
    for Sht4x<I, D>
{
    async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample> {
        Sht4x::read_humidity_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c, D: lemnos_hal::asynch::delay::DelayNs> AsyncTempSensor
    for Sht4x<I, D>
{
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        self.read_humidity_fixed_async()
            .await
            .map(|s| s.temp_c_x100)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc8_matches_sensirion_datasheet_vector() {
        assert_eq!(crc8(&[0xBE, 0xEF]), 0x92);
    }

    #[test]
    fn raw_temp_to_mc_exact_and_bounds() {
        assert_eq!(raw_temp_to_mc(0), -45_000);
        assert_eq!(raw_temp_to_mc(26_214), 25_000);
        assert_eq!(raw_temp_to_mc(u16::MAX), 130_000);
    }

    #[test]
    fn raw_rh_to_mpct_clamps_and_converts() {
        assert_eq!(raw_rh_to_mpct(0), 0);
        assert_eq!(raw_rh_to_mpct(3_145), 0);
        assert_eq!(raw_rh_to_mpct(3_146), 1);
        assert_eq!(raw_rh_to_mpct(29_360), 50_001);
        assert_eq!(raw_rh_to_mpct(55_574), 100_000);
        assert_eq!(raw_rh_to_mpct(u16::MAX), 100_000);
    }

    #[test]
    fn measurement_to_humidity_sample_rounds_and_clamps() {
        assert_eq!(
            Measurement {
                temp_mc: 25_004,
                rh_mpct: 50_004,
            }
            .to_humidity_sample(),
            HumiditySample {
                rh_pct_x100: 5_000,
                temp_c_x100: 2_500,
            }
        );
        assert_eq!(
            Measurement {
                temp_mc: 25_005,
                rh_mpct: 50_005,
            }
            .to_humidity_sample(),
            HumiditySample {
                rh_pct_x100: 5_001,
                temp_c_x100: 2_501,
            }
        );
        assert_eq!(
            Measurement {
                temp_mc: -1_255,
                rh_mpct: 120_000,
            }
            .to_humidity_sample(),
            HumiditySample {
                rh_pct_x100: 10_000,
                temp_c_x100: -126,
            }
        );
        assert_eq!(
            Measurement {
                temp_mc: -1_254,
                rh_mpct: 0,
            }
            .to_humidity_sample(),
            HumiditySample {
                rh_pct_x100: 0,
                temp_c_x100: -125,
            }
        );
    }

    #[test]
    fn decode_measurement_and_serial_check_both_crcs() {
        let t = 26_214u16.to_be_bytes();
        let rh = 29_360u16.to_be_bytes();
        let good = [t[0], t[1], crc8(&t), rh[0], rh[1], crc8(&rh)];
        assert_eq!(
            decode_measurement(good),
            Ok(Measurement {
                temp_mc: 25_000,
                rh_mpct: 50_001,
            })
        );

        let mut bad_t = good;
        bad_t[2] ^= 0x01;
        assert_eq!(decode_measurement(bad_t), Err(Status::IO));

        let mut bad_rh = good;
        bad_rh[5] ^= 0x80;
        assert_eq!(decode_measurement(bad_rh), Err(Status::IO));

        let hi = 0x1234u16.to_be_bytes();
        let lo = 0xABCDu16.to_be_bytes();
        let serial_frame = [hi[0], hi[1], crc8(&hi), lo[0], lo[1], crc8(&lo)];
        assert_eq!(decode_serial(serial_frame), Ok(0x1234_ABCD));

        let mut bad_hi = serial_frame;
        bad_hi[2] ^= 0x04;
        assert_eq!(decode_serial(bad_hi), Err(Status::IO));

        let mut bad_lo = serial_frame;
        bad_lo[5] ^= 0x40;
        assert_eq!(decode_serial(bad_lo), Err(Status::IO));
    }
}
