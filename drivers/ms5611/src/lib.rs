//! Generic TE Connectivity MS5611-01BA03 24-bit I2C barometric pressure and temperature
//! sensor driver over `embedded-hal` (and `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Reads and CRC-4 validates the 8-word factory calibration PROM, triggers D1 (pressure)
//! and D2 (temperature) conversions at the configured oversampling ratio, and applies full
//! first-order and second-order low-temperature (`< 20 °C` and `< -15 °C`) compensation
//! using pure 64-bit integer shifts and multiplies — zero floating-point codegen, zero
//! 64-bit division runtime helpers, and zero steady-state heap allocations.
//!
//! Implements [`Barometer`] and [`TempSensor`], plus `AsyncBarometer` and
//! `AsyncTempSensor` when the `async` feature is enabled.
//!
//! I2C command bytes, conversion times, PROM layout, compensation equations, and CRC-4
//! verification follow the TE Connectivity MS5611-01BA03 Datasheet and TE Connectivity
//! Application Note AN520.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_barometer::AsyncBarometer;
pub use lemnos_contract_barometer::{BaroSample, Barometer};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address (`CSB` pin tied low).
pub const DEFAULT_ADDRESS: u8 = 0x77;
/// Alternate 7-bit I2C address (`CSB` pin tied high).
pub const ALT_ADDRESS: u8 = 0x76;

/// Returns `true` if `addr` is a valid 7-bit I2C address for an MS5611 (`0x76` or `0x77`).
pub const fn is_valid_address(addr: u8) -> bool {
    addr == ALT_ADDRESS || addr == DEFAULT_ADDRESS
}

/// Post-reset settle time in milliseconds (MS5611-01BA03 datasheet max: 2.8 ms).
const RESET_WAIT_MS: u32 = 3;

/// TE Connectivity MS5611-01BA03 single-byte I2C command codes (datasheet Command Table).
pub mod cmd {
    /// Reset the sensor and reload factory PROM into internal registers (wait 3 ms).
    pub const RESET: u8 = 0x1E;
    /// Read the 24-bit big-endian conversion result from the ADC.
    pub const ADC_READ: u8 = 0x00;
    /// Base command for PROM read (`0xA0 + 2 * idx` for `idx` in `0..=7`).
    pub const PROM_READ_BASE: u8 = 0xA0;
    /// Base command for D1 (digital pressure) conversion (`0x40 + osr_offset`).
    pub const CONVERT_D1_BASE: u8 = 0x40;
    /// Base command for D2 (digital temperature) conversion (`0x50 + osr_offset`).
    pub const CONVERT_D2_BASE: u8 = 0x50;

    /// Returns the PROM read command byte for word `index` (`0..=7`).
    pub const fn prom_read(index: u8) -> u8 {
        PROM_READ_BASE + ((index & 0x07) << 1)
    }
}

/// ADC oversampling ratio (trades noise floor for conversion time and energy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Oversampling {
    /// OSR = 256 (datasheet max conversion time: 600 us).
    Osr256 = 0x00,
    /// OSR = 512 (datasheet max conversion time: 1170 us).
    Osr512 = 0x02,
    /// OSR = 1024 (datasheet max conversion time: 2280 us).
    Osr1024 = 0x04,
    /// OSR = 2048 (datasheet max conversion time: 4540 us).
    Osr2048 = 0x06,
    /// OSR = 4096 (highest resolution; datasheet max conversion time: 9040 us).
    #[default]
    Osr4096 = 0x08,
}

impl Oversampling {
    /// Returns the single-byte D1 (pressure) conversion command for this OSR.
    pub const fn d1_command(self) -> u8 {
        cmd::CONVERT_D1_BASE | (self as u8)
    }

    /// Returns the single-byte D2 (temperature) conversion command for this OSR.
    pub const fn d2_command(self) -> u8 {
        cmd::CONVERT_D2_BASE | (self as u8)
    }

    /// Returns the conversion wait duration in microseconds (slightly above datasheet max).
    pub const fn conversion_delay_us(self) -> u32 {
        match self {
            Self::Osr256 => 650,
            Self::Osr512 => 1_200,
            Self::Osr1024 => 2_300,
            Self::Osr2048 => 4_600,
            Self::Osr4096 => 9_100,
        }
    }
}

/// Computes the 4-bit CRC over an 8-word MS5611 PROM per TE Application Note AN520.
///
/// The low byte of `prom[7]` (containing the stored 4-bit CRC in bits `3..=0`) is masked
/// to `0x00` before computing the remainder with polynomial `0x3000`.
pub const fn crc4(prom: &[u16; 8]) -> u8 {
    let mut n_rem: u16 = 0;
    let mut cnt: usize = 0;
    while cnt < 16 {
        let word_idx = cnt >> 1;
        let word = if word_idx == 7 {
            prom[7] & 0xFF00
        } else {
            prom[word_idx]
        };
        if (cnt & 1) == 1 {
            n_rem ^= word & 0x00FF;
        } else {
            n_rem ^= word >> 8;
        }
        let mut bit = 0;
        while bit < 8 {
            if (n_rem & 0x8000) != 0 {
                n_rem = (n_rem << 1) ^ 0x3000;
            } else {
                n_rem <<= 1;
            }
            bit += 1;
        }
        cnt += 1;
    }
    ((n_rem >> 12) & 0x000F) as u8
}

/// Factory calibration coefficients (`C1..=C6`) loaded from the MS5611 PROM (`0xA0..=0xAE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Calibration {
    /// `C1`: pressure sensitivity (`SENS_T1`).
    pub c1: u16,
    /// `C2`: pressure offset (`OFF_T1`).
    pub c2: u16,
    /// `C3`: temperature coefficient of pressure sensitivity (`TCS`).
    pub c3: u16,
    /// `C4`: temperature coefficient of pressure offset (`TCO`).
    pub c4: u16,
    /// `C5`: reference temperature (`T_REF`).
    pub c5: u16,
    /// `C6`: temperature coefficient of the temperature (`TEMPSENS`).
    pub c6: u16,
}

/// One compensated MS5611 pressure and temperature reading in integer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Measurement {
    /// Compensated atmospheric pressure in pascals (`1 Pa = 0.01 mbar`, e.g. `100_009`).
    pub pressure_pa: u32,
    /// Compensated temperature in hundredths of a degree Celsius (`2007` = `+20.07 °C`).
    pub temp_c_x100: i16,
    /// Compensated temperature in millicelsius (`20_079` = `+20.079 °C`).
    pub temp_mc: i32,
}

impl Measurement {
    /// Converts this reading into a [`BaroSample`].
    pub const fn to_baro_sample(self) -> BaroSample {
        BaroSample {
            pressure_pa: self.pressure_pa,
            temp_c_x100: self.temp_c_x100,
        }
    }
}

impl Calibration {
    /// Validates CRC-4 and bus-stuck guards on the 8 raw PROM words and extracts `C1..=C6`.
    ///
    /// Returns `Err(Status::IO)` if the AN520 CRC-4 check fails or if all six calibration
    /// words `C1..=C6` are `0x0000` or `0xFFFF` (bus stuck low or high).
    pub const fn from_prom(prom: [u16; 8]) -> Result<Self> {
        let c1 = prom[1];
        let c2 = prom[2];
        let c3 = prom[3];
        let c4 = prom[4];
        let c5 = prom[5];
        let c6 = prom[6];

        if (c1 | c2 | c3 | c4 | c5 | c6) == 0 || (c1 & c2 & c3 & c4 & c5 & c6) == 0xFFFF {
            return Err(Status::IO);
        }

        let stored_crc = (prom[7] & 0x000F) as u8;
        if crc4(&prom) != stored_crc {
            return Err(Status::IO);
        }

        Ok(Self {
            c1,
            c2,
            c3,
            c4,
            c5,
            c6,
        })
    }

    /// Applies exact first-order and second-order low-temperature compensation (`< 20 °C`
    /// and `< -15 °C`) to raw 24-bit ADC counts `d1` (pressure) and `d2` (temperature).
    ///
    /// Uses only 64-bit integer additions, subtractions, multiplications, and arithmetic
    /// right shifts — zero floats and zero 64-bit divisions.
    pub const fn compensate(&self, d1: u32, d2: u32) -> Measurement {
        let d1_24 = (d1 & 0x00FF_FFFF) as i64;
        let d2_24 = (d2 & 0x00FF_FFFF) as i64;

        let d_t = d2_24 - ((self.c5 as i64) << 8);
        let mut temp_c_x100 = 2_000 + ((d_t * (self.c6 as i64)) >> 23);
        let mut off = ((self.c2 as i64) << 16) + (((self.c4 as i64) * d_t) >> 7);
        let mut sens = ((self.c1 as i64) << 15) + (((self.c3 as i64) * d_t) >> 8);

        let mut t2: i64 = 0;
        if temp_c_x100 < 2_000 {
            t2 = (d_t * d_t) >> 31;
            let dt_low = temp_c_x100 - 2_000;
            let dt_low_sq = dt_low * dt_low;
            let mut off2 = (5 * dt_low_sq) >> 1;
            let mut sens2 = (5 * dt_low_sq) >> 2;

            if temp_c_x100 < -1_500 {
                let dt_very_low = temp_c_x100 + 1_500;
                let dt_vl_sq = dt_very_low * dt_very_low;
                off2 += 7 * dt_vl_sq;
                sens2 += (11 * dt_vl_sq) >> 1;
            }

            temp_c_x100 -= t2;
            off -= off2;
            sens -= sens2;
        }

        let p_pa = (((d1_24 * sens) >> 21) - off) >> 15;
        let temp_mc = 20_000 + ((d_t * (self.c6 as i64) * 10) >> 23) - (t2 * 10);

        Measurement {
            pressure_pa: clamp_u32(p_pa),
            temp_c_x100: clamp_i16(temp_c_x100),
            temp_mc: clamp_i32(temp_mc),
        }
    }

    /// Compensates raw 24-bit temperature count `d2` alone (including second-order `T2`
    /// below `20.00 °C`), returning `(temp_c_x100, temp_mc)`.
    pub const fn compensate_temperature(&self, d2: u32) -> (i16, i32) {
        let d2_24 = (d2 & 0x00FF_FFFF) as i64;
        let d_t = d2_24 - ((self.c5 as i64) << 8);
        let mut temp_c_x100 = 2_000 + ((d_t * (self.c6 as i64)) >> 23);
        let mut t2: i64 = 0;

        if temp_c_x100 < 2_000 {
            t2 = (d_t * d_t) >> 31;
            temp_c_x100 -= t2;
        }

        let temp_mc = 20_000 + ((d_t * (self.c6 as i64) * 10) >> 23) - (t2 * 10);
        (clamp_i16(temp_c_x100), clamp_i32(temp_mc))
    }
}

const fn clamp_i16(v: i64) -> i16 {
    if v < i16::MIN as i64 {
        i16::MIN
    } else if v > i16::MAX as i64 {
        i16::MAX
    } else {
        v as i16
    }
}

const fn clamp_i32(v: i64) -> i32 {
    if v < i32::MIN as i64 {
        i32::MIN
    } else if v > i32::MAX as i64 {
        i32::MAX
    } else {
        v as i32
    }
}

const fn clamp_u32(v: i64) -> u32 {
    if v <= 0 {
        0
    } else if v > u32::MAX as i64 {
        u32::MAX
    } else {
        v as u32
    }
}

const fn decode_adc24(buf: [u8; 3]) -> u32 {
    ((buf[0] as u32) << 16) | ((buf[1] as u32) << 8) | (buf[2] as u32)
}

/// Generic TE Connectivity MS5611-01BA03 I2C barometric pressure and temperature driver.
///
/// Owns both the I2C bus `I` and delay provider `D` so [`Barometer`], [`TempSensor`], and
/// their async twins can trigger conversions, wait for completion, and read ADC results
/// directly.
#[derive(Debug)]
pub struct Ms5611<I, D> {
    bus: I,
    delay: D,
    address: u8,
    osr: Oversampling,
    calib: Option<Calibration>,
}

impl<I, D> Ms5611<I, D> {
    /// Creates a new driver on `bus` with `delay` at 7-bit I2C `address` without touching
    /// hardware yet.
    ///
    /// Valid addresses are [`DEFAULT_ADDRESS`] (`0x77`) and [`ALT_ADDRESS`] (`0x76`).
    /// Returns `INVALID_ARGUMENT` for any other address.
    pub fn new(bus: I, delay: D, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            delay,
            address,
            osr: Oversampling::Osr4096,
            calib: None,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x77`) with [`Oversampling::Osr4096`].
    pub const fn with_default_address(bus: I, delay: D) -> Self {
        Self {
            bus,
            delay,
            address: DEFAULT_ADDRESS,
            osr: Oversampling::Osr4096,
            calib: None,
        }
    }

    /// Sets the oversampling ratio used by subsequent ADC conversions.
    pub const fn with_oversampling(mut self, osr: Oversampling) -> Self {
        self.osr = osr;
        self
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active oversampling ratio.
    pub const fn oversampling(&self) -> Oversampling {
        self.osr
    }

    /// Updates the oversampling ratio used by subsequent ADC conversions.
    pub fn set_oversampling(&mut self, osr: Oversampling) {
        self.osr = osr;
    }

    /// Returns the cached factory PROM calibration coefficients, if [`init`](Self::init)
    /// has succeeded.
    pub const fn calibration(&self) -> Option<Calibration> {
        self.calib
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

impl<I: I2c, D: DelayNs> Ms5611<I, D> {
    /// Sends the reset command (`0x1E`) and waits 3 ms for PROM reload.
    pub fn reset(&mut self) -> Result<()> {
        self.write_cmd(cmd::RESET)?;
        self.delay.delay_ms(RESET_WAIT_MS);
        Ok(())
    }

    /// Reads all 8 big-endian 16-bit words from the factory PROM (`0xA0..=0xAE`).
    pub fn read_prom(&mut self) -> Result<[u16; 8]> {
        let mut prom = [0u16; 8];
        for (idx, slot) in prom.iter_mut().enumerate() {
            let mut buf = [0u8; 2];
            self.bus
                .write_read(self.address, &[cmd::prom_read(idx as u8)], &mut buf)
                .map_err(i2c_status)?;
            *slot = u16::from_be_bytes(buf);
        }
        Ok(prom)
    }

    /// Resets the device, reads the factory PROM, validates CRC-4, and caches the
    /// [`Calibration`] coefficients.
    pub fn init(&mut self) -> Result<Calibration> {
        self.reset()?;
        let prom = self.read_prom()?;
        let calib = Calibration::from_prom(prom)?;
        self.calib = Some(calib);
        Ok(calib)
    }

    /// Starts a D1 (pressure) conversion at the active [`Oversampling`], waits for
    /// completion, and returns the raw 24-bit ADC count.
    pub fn read_raw_d1(&mut self) -> Result<u32> {
        self.convert_and_read(self.osr.d1_command())
    }

    /// Starts a D2 (temperature) conversion at the active [`Oversampling`], waits for
    /// completion, and returns the raw 24-bit ADC count.
    pub fn read_raw_d2(&mut self) -> Result<u32> {
        self.convert_and_read(self.osr.d2_command())
    }

    /// Runs D1 and D2 conversions and returns the compensated [`Measurement`].
    ///
    /// Returns `FAILED_PRECONDITION` if [`init`](Self::init) has not been called yet.
    pub fn read_measurement(&mut self) -> Result<Measurement> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let d1 = self.read_raw_d1()?;
        let d2 = self.read_raw_d2()?;
        Ok(calib.compensate(d1, d2))
    }

    /// Runs D1 and D2 conversions and returns a [`BaroSample`].
    ///
    /// Returns `FAILED_PRECONDITION` if [`init`](Self::init) has not been called yet.
    pub fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        self.read_measurement().map(Measurement::to_baro_sample)
    }

    /// Runs only a D2 (temperature) conversion and returns compensated temperature in
    /// hundredths of a degree Celsius (`°C * 100`).
    ///
    /// Returns `FAILED_PRECONDITION` if [`init`](Self::init) has not been called yet.
    pub fn read_temperature_only(&mut self) -> Result<i16> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let d2 = self.read_raw_d2()?;
        Ok(calib.compensate_temperature(d2).0)
    }

    /// Runs only a D2 (temperature) conversion and returns compensated temperature in
    /// millicelsius (`°C * 1000`).
    ///
    /// Returns `FAILED_PRECONDITION` if [`init`](Self::init) has not been called yet.
    pub fn read_temperature_mc(&mut self) -> Result<i32> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let d2 = self.read_raw_d2()?;
        Ok(calib.compensate_temperature(d2).1)
    }

    fn write_cmd(&mut self, command: u8) -> Result<()> {
        self.bus.write(self.address, &[command]).map_err(i2c_status)
    }

    fn convert_and_read(&mut self, command: u8) -> Result<u32> {
        self.write_cmd(command)?;
        self.delay.delay_us(self.osr.conversion_delay_us());
        let mut buf = [0u8; 3];
        self.bus
            .write_read(self.address, &[cmd::ADC_READ], &mut buf)
            .map_err(i2c_status)?;
        Ok(decode_adc24(buf))
    }
}

impl<I: I2c, D: DelayNs> Barometer for Ms5611<I, D> {
    fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        Ms5611::read_baro_fixed(self)
    }
}

impl<I: I2c, D: DelayNs> TempSensor for Ms5611<I, D> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        self.read_temperature_only()
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c, D: lemnos_hal::asynch::delay::DelayNs> Ms5611<I, D> {
    /// Async twin of [`reset`](Self::reset).
    pub async fn reset_async(&mut self) -> Result<()> {
        self.write_cmd_async(cmd::RESET).await?;
        self.delay.delay_ms(RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`read_prom`](Self::read_prom).
    pub async fn read_prom_async(&mut self) -> Result<[u16; 8]> {
        let mut prom = [0u16; 8];
        for (idx, slot) in prom.iter_mut().enumerate() {
            let mut buf = [0u8; 2];
            self.bus
                .write_read(self.address, &[cmd::prom_read(idx as u8)], &mut buf)
                .await
                .map_err(i2c_status)?;
            *slot = u16::from_be_bytes(buf);
        }
        Ok(prom)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self) -> Result<Calibration> {
        self.reset_async().await?;
        let prom = self.read_prom_async().await?;
        let calib = Calibration::from_prom(prom)?;
        self.calib = Some(calib);
        Ok(calib)
    }

    /// Async twin of [`read_raw_d1`](Self::read_raw_d1).
    pub async fn read_raw_d1_async(&mut self) -> Result<u32> {
        self.convert_and_read_async(self.osr.d1_command()).await
    }

    /// Async twin of [`read_raw_d2`](Self::read_raw_d2).
    pub async fn read_raw_d2_async(&mut self) -> Result<u32> {
        self.convert_and_read_async(self.osr.d2_command()).await
    }

    /// Async twin of [`read_measurement`](Self::read_measurement).
    pub async fn read_measurement_async(&mut self) -> Result<Measurement> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let d1 = self.read_raw_d1_async().await?;
        let d2 = self.read_raw_d2_async().await?;
        Ok(calib.compensate(d1, d2))
    }

    /// Async twin of [`read_baro_fixed`](Self::read_baro_fixed).
    pub async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        self.read_measurement_async()
            .await
            .map(Measurement::to_baro_sample)
    }

    /// Async twin of [`read_temperature_only`](Self::read_temperature_only).
    pub async fn read_temperature_only_async(&mut self) -> Result<i16> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let d2 = self.read_raw_d2_async().await?;
        Ok(calib.compensate_temperature(d2).0)
    }

    /// Async twin of [`read_temperature_mc`](Self::read_temperature_mc).
    pub async fn read_temperature_mc_async(&mut self) -> Result<i32> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let d2 = self.read_raw_d2_async().await?;
        Ok(calib.compensate_temperature(d2).1)
    }

    async fn write_cmd_async(&mut self, command: u8) -> Result<()> {
        self.bus
            .write(self.address, &[command])
            .await
            .map_err(i2c_status)
    }

    async fn convert_and_read_async(&mut self, command: u8) -> Result<u32> {
        self.write_cmd_async(command).await?;
        self.delay.delay_us(self.osr.conversion_delay_us()).await;
        let mut buf = [0u8; 3];
        self.bus
            .write_read(self.address, &[cmd::ADC_READ], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(decode_adc24(buf))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c, D: lemnos_hal::asynch::delay::DelayNs> AsyncBarometer
    for Ms5611<I, D>
{
    async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        Ms5611::read_baro_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c, D: lemnos_hal::asynch::delay::DelayNs> AsyncTempSensor
    for Ms5611<I, D>
{
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        self.read_temperature_only_async().await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc4_matches_an520_official_vector() {
        let prom = [
            0x3132, 0x3334, 0x3536, 0x3738, 0x3940, 0x4142, 0x4344, 0x4500,
        ];
        assert_eq!(crc4(&prom), 0x0B);

        // Stored CRC in low nibble must not affect computed CRC.
        let mut with_crc = prom;
        with_crc[7] = 0x450B;
        assert_eq!(crc4(&with_crc), 0x0B);
        assert!(Calibration::from_prom(with_crc).is_ok());

        // Single-bit flip in CRC nibble fails validation.
        let mut bad_crc = with_crc;
        bad_crc[7] ^= 0x0001;
        assert_eq!(Calibration::from_prom(bad_crc), Err(Status::IO));
    }

    #[test]
    fn from_prom_rejects_stuck_bus_zero_and_ffff() {
        assert_eq!(Calibration::from_prom([0x0000; 8]), Err(Status::IO));
        let mut stuck_hi = [0xFFFF; 8];
        stuck_hi[7] = 0xFF00 | (crc4(&stuck_hi) as u16);
        assert_eq!(Calibration::from_prom(stuck_hi), Err(Status::IO));
    }

    #[test]
    fn compensation_matches_ms5611_datasheet_worked_example() {
        let calib = Calibration {
            c1: 40_127,
            c2: 36_924,
            c3: 23_317,
            c4: 23_282,
            c5: 33_464,
            c6: 28_312,
        };
        let m = calib.compensate(9_085_466, 8_569_150);
        assert_eq!(m.temp_c_x100, 2_007);
        assert_eq!(m.temp_mc, 20_079);
        assert_eq!(m.pressure_pa, 100_009);
        assert_eq!(
            m.to_baro_sample(),
            BaroSample {
                pressure_pa: 100_009,
                temp_c_x100: 2_007,
            }
        );

        assert_eq!(calib.compensate_temperature(8_569_150), (2_007, 20_079));
    }

    #[test]
    fn second_order_low_and_very_low_temperature_compensation() {
        let calib = Calibration {
            c1: 40_127,
            c2: 36_924,
            c3: 23_317,
            c4: 23_282,
            c5: 33_464,
            c6: 28_312,
        };

        // Below 20 C, above -15 C: second-order branch 1 active.
        let d2_cold = ((calib.c5 as u32) << 8) - 592_000;
        let cold = calib.compensate(8_500_000, d2_cold);
        assert_eq!(cold.temp_c_x100, -162);
        assert_eq!(cold.temp_mc, -1_611);
        assert_eq!(cold.pressure_pa, 85_095);
        assert_eq!(calib.compensate_temperature(d2_cold), (-162, -1_611));

        // Below -15 C: both second-order branches active.
        let d2_very_cold = ((calib.c5 as u32) << 8) - 1_330_000;
        let very_cold = calib.compensate(8_000_000, d2_very_cold);
        assert_eq!(very_cold.temp_c_x100, -3_312);
        assert_eq!(very_cold.temp_mc, -33_119);
        assert_eq!(very_cold.pressure_pa, 70_692);
        assert_eq!(
            calib.compensate_temperature(d2_very_cold),
            (-3_312, -33_119)
        );
    }

    #[test]
    fn extreme_inputs_never_overflow_or_underflow() {
        let calib = Calibration {
            c1: u16::MAX,
            c2: u16::MAX,
            c3: u16::MAX,
            c4: u16::MAX,
            c5: u16::MAX,
            c6: u16::MAX,
        };
        let _ = calib.compensate(0, 0);
        let _ = calib.compensate(u32::MAX, u32::MAX);
        let _ = calib.compensate(0x00FF_FFFF, 0);
        let _ = calib.compensate(0, 0x00FF_FFFF);
    }

    #[test]
    fn address_and_command_constants() {
        assert!(is_valid_address(DEFAULT_ADDRESS));
        assert!(is_valid_address(ALT_ADDRESS));
        assert!(!is_valid_address(0x00));
        assert!(!is_valid_address(0x75));
        assert!(!is_valid_address(0x78));

        assert_eq!(cmd::prom_read(0), 0xA0);
        assert_eq!(cmd::prom_read(7), 0xAE);
        assert_eq!(Oversampling::Osr256.d1_command(), 0x40);
        assert_eq!(Oversampling::Osr512.d1_command(), 0x42);
        assert_eq!(Oversampling::Osr1024.d1_command(), 0x44);
        assert_eq!(Oversampling::Osr2048.d1_command(), 0x46);
        assert_eq!(Oversampling::Osr4096.d1_command(), 0x48);
        assert_eq!(Oversampling::Osr256.d2_command(), 0x50);
        assert_eq!(Oversampling::Osr512.d2_command(), 0x52);
        assert_eq!(Oversampling::Osr1024.d2_command(), 0x54);
        assert_eq!(Oversampling::Osr2048.d2_command(), 0x56);
        assert_eq!(Oversampling::Osr4096.d2_command(), 0x58);
    }
}
