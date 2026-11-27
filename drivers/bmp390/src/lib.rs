//! Generic, board-agnostic Bosch Sensortec BMP390 / BMP388 24-bit I2C barometric pressure and
//! temperature sensor driver over `embedded-hal` (and `embedded-hal-async` under
//! `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! The driver performs Bosch's full 64-bit integer NVM trim compensation with zero floating-point
//! codegen, zero 64-bit division runtime helpers (using exact 32-bit chunked division for the
//! `/ 10` overflow-guard term), and zero steady-state heap allocations. It implements both
//! [`Barometer`] / [`AsyncBarometer`] and [`TempSensor`] / [`AsyncTempSensor`].
//!
//! Register addresses (`0x00`, `0x02..=0x09`, `0x10`, `0x19..=0x1F`, `0x31..=0x45`, `0x7E`),
//! chip IDs (`0x60` BMP390, `0x50` BMP388), 21-byte NVM calibration layout, and fixed-point
//! compensation equations are transcribed from the Bosch BMP390 / BMP388 datasheets, open-source
//! `boschsensortec/BMP3_SensorAPI` (`bmp3.c`), and Linux v6.12 `drivers/iio/pressure/bmp280-core.c`.

#![no_std]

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

/// 7-bit I2C address with `SDO` pulled low (default).
pub const ADDR_LOW: u8 = 0x76;
/// 7-bit I2C address with `SDO` pulled high.
pub const ADDR_HIGH: u8 = 0x77;
/// Default 7-bit I2C address (`ADDR_LOW` = `0x76`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;

/// Expected `CHIP_ID` (`0x00`) for a Bosch BMP390.
pub const CHIP_ID_BMP390: u8 = 0x60;
/// Expected `CHIP_ID` (`0x00`) for a Bosch BMP388.
pub const CHIP_ID_BMP388: u8 = 0x50;

/// Soft-reset command written to `CMD` (`0x7E`).
const CMD_SOFT_RESET: u8 = 0xB6;
/// Post-reset settle time in milliseconds (datasheet: 2 ms).
const SOFT_RESET_WAIT_MS: u32 = 2;

/// Compensated temperature clamp bounds in hundredths of a degree Celsius (`-40.00..=+85.00 °C`).
const MIN_TEMP_C_X100: i64 = -4_000;
const MAX_TEMP_C_X100: i64 = 8_500;
/// Compensated pressure clamp bounds in centipascals (`30_000.00..=125_000.00 Pa`).
const MIN_PRESS_PA_X100: i64 = 3_000_000;
const MAX_PRESS_PA_X100: i64 = 12_500_000;

/// `STATUS` (`0x03`) bit masks.
const STATUS_CMD_RDY: u8 = 1 << 4;
const STATUS_DRDY_PRESS: u8 = 1 << 5;
const STATUS_DRDY_TEMP: u8 = 1 << 6;

/// `PWR_CTRL` (`0x1B`) bit masks.
const PWR_PRESS_EN: u8 = 1 << 0;
const PWR_TEMP_EN: u8 = 1 << 1;

/// Bosch BMP390 / BMP388 8-bit register map (BMP390 datasheet Section 4.3).
pub mod reg {
    /// Chip identifier (`0x60` BMP390, `0x50` BMP388).
    pub const CHIP_ID: u8 = 0x00;
    /// Silicon revision identifier (BMP390).
    pub const REV_ID: u8 = 0x01;
    /// Error flags (`fatal_err`, `cmd_err`, `conf_err`).
    pub const ERR_REG: u8 = 0x02;
    /// Command ready and pressure/temperature data-ready flags.
    pub const STATUS: u8 = 0x03;
    /// Start of 6-byte raw data burst (`0x04..=0x06` pressure LE24, `0x07..=0x09` temp LE24).
    pub const DATA_0: u8 = 0x04;
    /// Sensor event flags (`por_detected`, `itf_act_pt`).
    pub const EVENT: u8 = 0x10;
    /// Interrupt pin configuration.
    pub const INT_CTRL: u8 = 0x19;
    /// Serial interface configuration.
    pub const IF_CONF: u8 = 0x1A;
    /// Pressure/temperature enables and power mode (`sleep`/`forced`/`normal`).
    pub const PWR_CTRL: u8 = 0x1B;
    /// Pressure (`[2:0]`) and temperature (`[5:3]`) oversampling.
    pub const OSR: u8 = 0x1C;
    /// Output data rate subdivision (`[4:0]`).
    pub const ODR: u8 = 0x1D;
    /// IIR low-pass filter coefficient (`[3:1]`).
    pub const CONFIG: u8 = 0x1F;
    /// Start of 21-byte NVM factory calibration block (`0x31..=0x45`).
    pub const CALIB_DATA: u8 = 0x31;
    /// Command register (`0xB6` = soft reset, `0xB0` = FIFO flush).
    pub const CMD: u8 = 0x7E;
}

/// Identified Bosch BMP3-family chip model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChipModel {
    /// Bosch BMP388 (`CHIP_ID = 0x50`).
    Bmp388,
    /// Bosch BMP390 (`CHIP_ID = 0x60`).
    Bmp390,
}

impl ChipModel {
    /// Maps a `CHIP_ID` byte (`0x50` or `0x60`) to its [`ChipModel`].
    pub const fn from_chip_id(id: u8) -> Option<Self> {
        match id {
            CHIP_ID_BMP388 => Some(Self::Bmp388),
            CHIP_ID_BMP390 => Some(Self::Bmp390),
            _ => None,
        }
    }
}

/// Pressure or temperature oversampling multiplier (`OSR` register `0x1C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Oversampling {
    /// 1x (no oversampling).
    X1 = 0x00,
    /// 2x oversampling.
    X2 = 0x01,
    /// 4x oversampling.
    #[default]
    X4 = 0x02,
    /// 8x oversampling.
    X8 = 0x03,
    /// 16x oversampling.
    X16 = 0x04,
    /// 32x oversampling.
    X32 = 0x05,
}

/// Output data rate subdivision (`ODR` register `0x1D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Odr {
    /// 200 Hz (5 ms period).
    Hz200 = 0x00,
    /// 100 Hz (10 ms period).
    Hz100 = 0x01,
    /// 50 Hz (20 ms period).
    #[default]
    Hz50 = 0x02,
    /// 25 Hz (40 ms period).
    Hz25 = 0x03,
    /// 12.5 Hz (80 ms period).
    Hz12_5 = 0x04,
    /// 6.25 Hz (160 ms period).
    Hz6_25 = 0x05,
    /// 3.125 Hz (320 ms period).
    Hz3_1 = 0x06,
    /// 1.56 Hz (640 ms period).
    Hz1_5 = 0x07,
}

/// IIR low-pass filter coefficient (`CONFIG` register `0x1F` bits `[3:1]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum IirFilter {
    /// Bypass filter (`0`).
    Off = 0x00,
    /// Coefficient 1.
    Coeff1 = 0x01,
    /// Coefficient 3.
    #[default]
    Coeff3 = 0x02,
    /// Coefficient 7.
    Coeff7 = 0x03,
    /// Coefficient 15.
    Coeff15 = 0x04,
    /// Coefficient 31.
    Coeff31 = 0x05,
    /// Coefficient 63.
    Coeff63 = 0x06,
    /// Coefficient 127.
    Coeff127 = 0x07,
}

/// Sensor operating power mode (`PWR_CTRL` register `0x1B` bits `[5:4]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PowerMode {
    /// Low-power sleep mode (no measurements).
    Sleep = 0x00,
    /// Single-shot forced measurement, then returns to sleep.
    Forced = 0x01,
    /// Continuous periodic measurements at the configured `ODR`.
    #[default]
    Normal = 0x03,
}

/// Decoded `STATUS` (`0x03`) flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusFlags(pub u8);

impl StatusFlags {
    /// Bit 4: command decoder is ready to accept a new command.
    pub const fn cmd_ready(self) -> bool {
        (self.0 & STATUS_CMD_RDY) != 0
    }

    /// Bit 5: fresh pressure sample is available.
    pub const fn press_ready(self) -> bool {
        (self.0 & STATUS_DRDY_PRESS) != 0
    }

    /// Bit 6: fresh temperature sample is available.
    pub const fn temp_ready(self) -> bool {
        (self.0 & STATUS_DRDY_TEMP) != 0
    }
}

/// Initialization settings passed to [`Bmp390::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Pressure oversampling (`OSR[2:0]`).
    pub press_osr: Oversampling,
    /// Temperature oversampling (`OSR[5:3]`).
    pub temp_osr: Oversampling,
    /// Output data rate (`ODR[4:0]`).
    pub odr: Odr,
    /// IIR low-pass filter coefficient (`CONFIG[3:1]`).
    pub iir: IirFilter,
    /// Operating power mode (`PWR_CTRL[5:4]`).
    pub mode: PowerMode,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            press_osr: Oversampling::X8,
            temp_osr: Oversampling::X1,
            odr: Odr::Hz50,
            iir: IirFilter::Coeff3,
            mode: PowerMode::Normal,
        }
    }
}

/// Raw 24-bit unsigned pressure and temperature ADC readings from `DATA_0..=DATA_5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawData {
    /// 24-bit unsigned pressure ADC count.
    pub pressure: u32,
    /// 24-bit unsigned temperature ADC count.
    pub temperature: u32,
}

impl RawData {
    /// Decodes the 6-byte burst from `DATA_0` (`0x04..=0x09`, little-endian 24-bit fields).
    pub const fn from_bytes(buf: [u8; 6]) -> Self {
        let pressure = (buf[0] as u32) | ((buf[1] as u32) << 8) | ((buf[2] as u32) << 16);
        let temperature = (buf[3] as u32) | ((buf[4] as u32) << 8) | ((buf[5] as u32) << 16);
        Self {
            pressure,
            temperature,
        }
    }
}

/// 21-byte factory NVM trim coefficients (`0x31..=0x45`, Bosch BMP390 datasheet Section 8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Calibration {
    pub t1: u16,
    pub t2: u16,
    pub t3: i8,
    pub p1: i16,
    pub p2: i16,
    pub p3: i8,
    pub p4: i8,
    pub p5: u16,
    pub p6: u16,
    pub p7: i8,
    pub p8: i8,
    pub p9: i16,
    pub p10: i8,
    pub p11: i8,
}

impl Calibration {
    /// Parses the 21-byte NVM burst starting at [`reg::CALIB_DATA`] (`0x31`).
    pub const fn from_bytes(b: [u8; 21]) -> Self {
        Self {
            t1: u16::from_le_bytes([b[0], b[1]]),
            t2: u16::from_le_bytes([b[2], b[3]]),
            t3: b[4] as i8,
            p1: i16::from_le_bytes([b[5], b[6]]),
            p2: i16::from_le_bytes([b[7], b[8]]),
            p3: b[9] as i8,
            p4: b[10] as i8,
            p5: u16::from_le_bytes([b[11], b[12]]),
            p6: u16::from_le_bytes([b[13], b[14]]),
            p7: b[15] as i8,
            p8: b[16] as i8,
            p9: i16::from_le_bytes([b[17], b[18]]),
            p10: b[19] as i8,
            p11: b[20] as i8,
        }
    }

    /// Computes Bosch's fixed-point linearized temperature `t_fine` from a 24-bit raw temperature
    /// reading (`drivers/iio/pressure/bmp280-core.c` `bmp380_calc_t_fine`). Zero float, zero div.
    pub const fn calc_t_fine(&self, adc_temp: u32) -> i32 {
        let var1 = (adc_temp as i64) - ((self.t1 as i64) << 8);
        let var2 = var1.wrapping_mul(self.t2 as i64);
        let var3 = var1.wrapping_mul(var1);
        let var4 = var3.wrapping_mul(self.t3 as i64);
        let var5 = var2.wrapping_shl(18).wrapping_add(var4);
        (var5 >> 32) as i32
    }

    /// Compensates a 24-bit raw temperature reading into hundredths of a degree Celsius
    /// (`°C * 100`, clamped to `-40.00..=+85.00 °C`), returning `(temp_c_x100, t_fine)`.
    pub const fn compensate_temp_c_x100(&self, adc_temp: u32) -> (i16, i32) {
        let t_fine = self.calc_t_fine(adc_temp);
        let comp = ((t_fine as i64).wrapping_mul(25)) >> 14;
        let clamped = if comp < MIN_TEMP_C_X100 {
            MIN_TEMP_C_X100
        } else if comp > MAX_TEMP_C_X100 {
            MAX_TEMP_C_X100
        } else {
            comp
        };
        (clamped as i16, t_fine)
    }

    /// Compensates a 24-bit raw pressure reading using `t_fine` into centipascals (`0.01 Pa`,
    /// clamped to `30_000.00..=125_000.00 Pa`). Uses 32-bit chunked division for `/ 10` so no
    /// 64-bit `__divdi3` helper is emitted on 32-bit MCUs.
    pub const fn compensate_press_pa_x100(&self, adc_press: u32, t_fine: i32) -> u32 {
        let tf = t_fine as i64;
        let p = adc_press as i64;

        let var1 = tf.wrapping_mul(tf);
        let var2 = var1 >> 6;
        let var3 = var2.wrapping_mul(tf) >> 8;
        let var4 = (self.p8 as i64).wrapping_mul(var3) >> 5;
        let var5 = (self.p7 as i64).wrapping_mul(var1).wrapping_shl(4);
        let var6 = (self.p6 as i64).wrapping_mul(tf).wrapping_shl(22);
        let offset = ((self.p5 as i64) << 47)
            .wrapping_add(var4)
            .wrapping_add(var5)
            .wrapping_add(var6);

        let var2 = (self.p4 as i64).wrapping_mul(var3) >> 5;
        let var4 = (self.p3 as i64).wrapping_mul(var1).wrapping_shl(2);
        let var5 = ((self.p2 as i64) - (1i64 << 14)).wrapping_mul(tf.wrapping_shl(21));
        let sensitivity = (((self.p1 as i64) - (1i64 << 14)) << 46)
            .wrapping_add(var2)
            .wrapping_add(var4)
            .wrapping_add(var5);

        let var1 = (sensitivity >> 24).wrapping_mul(p);
        let var2 = (self.p10 as i64).wrapping_mul(tf);
        let var3 = var2.wrapping_add((self.p9 as i64) << 16);
        let var4 = var3.wrapping_mul(p) >> 13;
        // Divide by 10 before multiplying by `p` (then * 10) per Bosch overflow guard,
        // using 32-bit chunked division to avoid `__divdi3` on RV32IMC.
        let var5 = (p.wrapping_mul(div_i64_by_10(var4)) >> 9).wrapping_mul(10);
        let var6 = p.wrapping_mul(p);
        let var2 = (self.p11 as i64).wrapping_mul(var6) >> 16;
        let var3 = var2.wrapping_mul(p) >> 7;
        let var4 = (offset >> 2)
            .wrapping_add(var1)
            .wrapping_add(var5)
            .wrapping_add(var3);

        let comp = ((var4 as u64).wrapping_mul(25) >> 40) as i64;
        let clamped = if comp < MIN_PRESS_PA_X100 {
            MIN_PRESS_PA_X100
        } else if comp > MAX_PRESS_PA_X100 {
            MAX_PRESS_PA_X100
        } else {
            comp
        };
        clamped as u32
    }

    /// Compensates a [`RawData`] reading into a compact fixed-point [`BaroSample`]
    /// (`pressure_pa` rounded to nearest pascal, `temp_c_x100` in hundredths of a °C).
    pub const fn compensate_sample(&self, raw: RawData) -> BaroSample {
        let (temp_c_x100, t_fine) = self.compensate_temp_c_x100(raw.temperature);
        let press_pa_x100 = self.compensate_press_pa_x100(raw.pressure, t_fine);
        BaroSample {
            pressure_pa: (press_pa_x100 + 50) / 100,
            temp_c_x100,
        }
    }
}

/// Exact signed truncating division `n / 10` using only 32-bit unsigned divisions, avoiding
/// `__divdi3` / `__udivdi3` runtime helpers on 32-bit MCUs.
const fn div_i64_by_10(n: i64) -> i64 {
    let mag = n.unsigned_abs();
    let q = div_u64_by_10(mag);
    if n < 0 {
        (0u64.wrapping_sub(q)) as i64
    } else {
        q as i64
    }
}

/// Exact unsigned `n / 10` via 3-step 16-bit chunking (pure 32-bit `divu`).
const fn div_u64_by_10(n: u64) -> u64 {
    const D: u32 = 10;
    if n <= u32::MAX as u64 {
        return ((n as u32) / D) as u64;
    }
    let hi = (n >> 32) as u32;
    let q_hi = hi / D;
    let r1 = hi % D;
    let mid = ((n >> 16) as u32) & 0xFFFF;
    let t1 = (r1 << 16) | mid;
    let q_mid = t1 / D;
    let r2 = t1 % D;
    let lo = (n as u32) & 0xFFFF;
    let t2 = (r2 << 16) | lo;
    let q_lo = t2 / D;
    ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64)
}

/// Generic Bosch BMP390 / BMP388 barometric pressure and temperature sensor driver over I2C.
#[derive(Debug)]
pub struct Bmp390<I> {
    bus: I,
    address: u8,
    model: Option<ChipModel>,
    calib: Option<Calibration>,
    config: SensorConfig,
}

impl<I> Bmp390<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            model: None,
            calib: None,
            config: SensorConfig::default(),
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x76`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            model: None,
            calib: None,
            config: SensorConfig {
                press_osr: Oversampling::X8,
                temp_osr: Oversampling::X1,
                odr: Odr::Hz50,
                iir: IirFilter::Coeff3,
                mode: PowerMode::Normal,
            },
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the identified chip model (`BMP390` or `BMP388`), if probed/initialized.
    pub const fn model(&self) -> Option<ChipModel> {
        self.model
    }

    /// Returns the cached NVM calibration parameters, if loaded via [`init`](Self::init) or
    /// [`read_calibration`](Self::read_calibration).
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

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> I {
        self.bus
    }

    const fn pwr_ctrl_value(mode: PowerMode) -> u8 {
        PWR_PRESS_EN | PWR_TEMP_EN | ((mode as u8) << 4)
    }
}

impl<I: I2c> Bmp390<I> {
    /// Reads the `CHIP_ID` (`0x00`) register.
    pub fn chip_id(&mut self) -> Result<u8> {
        self.read_reg(reg::CHIP_ID)
    }

    /// Non-destructively verifies that `CHIP_ID` is BMP390 (`0x60`) or BMP388 (`0x50`).
    /// Returns `NO_DEVICE` on mismatch without writing any register.
    pub fn probe(&mut self) -> Result<ChipModel> {
        let model = ChipModel::from_chip_id(self.chip_id()?).ok_or(Status::NO_DEVICE)?;
        self.model = Some(model);
        Ok(model)
    }

    /// Reads `STATUS` (`0x03`).
    pub fn read_status(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg(reg::STATUS)?))
    }

    /// Issues a software reset (`CMD = 0xB6`) and waits 2 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::CMD, CMD_SOFT_RESET)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Reads and caches the 21-byte factory NVM calibration block (`0x31..=0x45`).
    pub fn read_calibration(&mut self) -> Result<Calibration> {
        let mut buf = [0u8; 21];
        self.read_burst(reg::CALIB_DATA, &mut buf)?;
        let calib = Calibration::from_bytes(buf);
        self.calib = Some(calib);
        Ok(calib)
    }

    /// Probes the chip, runs [`soft_reset`](Self::soft_reset), loads the 21-byte NVM trim table,
    /// and programs `OSR`, `ODR`, `CONFIG` (IIR), and `PWR_CTRL`.
    pub fn init<D: DelayNs>(&mut self, config: SensorConfig, delay: &mut D) -> Result<ChipModel> {
        let model = self.probe()?;
        self.soft_reset(delay)?;
        self.read_calibration()?;
        self.config = config;

        let osr = (config.press_osr as u8) | ((config.temp_osr as u8) << 3);
        self.write_reg(reg::OSR, osr)?;
        self.write_reg(reg::ODR, config.odr as u8)?;
        self.write_reg(reg::CONFIG, (config.iir as u8) << 1)?;
        self.write_reg(reg::PWR_CTRL, Self::pwr_ctrl_value(config.mode))?;
        Ok(model)
    }

    /// Changes the sensor power mode (`Sleep`, `Forced`, or `Normal`) in `PWR_CTRL` (`0x1B`).
    pub fn set_power_mode(&mut self, mode: PowerMode) -> Result<()> {
        self.write_reg(reg::PWR_CTRL, Self::pwr_ctrl_value(mode))?;
        self.config.mode = mode;
        Ok(())
    }

    /// Reads the raw 6-byte pressure + temperature burst from `DATA_0` (`0x04..=0x09`).
    pub fn read_raw(&mut self) -> Result<RawData> {
        let mut buf = [0u8; 6];
        self.read_burst(reg::DATA_0, &mut buf)?;
        Ok(RawData::from_bytes(buf))
    }

    /// Reads and compensates pressure (`Pa`) and temperature (`°C * 100`) using cached NVM trim.
    ///
    /// Returns `FAILED_PRECONDITION` if [`init`](Self::init) / [`read_calibration`](Self::read_calibration)
    /// has not been called yet.
    pub fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let raw = self.read_raw()?;
        Ok(calib.compensate_sample(raw))
    }

    /// Reads and compensates temperature only (`°C * 100`), returning `FAILED_PRECONDITION` if
    /// calibration has not been loaded yet.
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let mut buf = [0u8; 3];
        self.read_burst(reg::DATA_0 + 3, &mut buf)?;
        let adc_temp = (buf[0] as u32) | ((buf[1] as u32) << 8) | ((buf[2] as u32) << 16);
        Ok(calib.compensate_temp_c_x100(adc_temp).0)
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst(register, &mut out)?;
        Ok(out[0])
    }

    /// Writes one 8-bit register.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    fn read_burst(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .map_err(i2c_status)
    }
}

impl<I: I2c> Barometer for Bmp390<I> {
    fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        Bmp390::read_baro_fixed(self)
    }
}

impl<I: I2c> TempSensor for Bmp390<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Bmp390::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Bmp390<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::CHIP_ID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<ChipModel> {
        let model =
            ChipModel::from_chip_id(self.chip_id_async().await?).ok_or(Status::NO_DEVICE)?;
        self.model = Some(model);
        Ok(model)
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg_async(reg::STATUS).await?))
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::CMD, CMD_SOFT_RESET).await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`read_calibration`](Self::read_calibration).
    pub async fn read_calibration_async(&mut self) -> Result<Calibration> {
        let mut buf = [0u8; 21];
        self.read_burst_async(reg::CALIB_DATA, &mut buf).await?;
        let calib = Calibration::from_bytes(buf);
        self.calib = Some(calib);
        Ok(calib)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: SensorConfig,
        delay: &mut D,
    ) -> Result<ChipModel> {
        let model = self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.read_calibration_async().await?;
        self.config = config;

        let osr = (config.press_osr as u8) | ((config.temp_osr as u8) << 3);
        self.write_reg_async(reg::OSR, osr).await?;
        self.write_reg_async(reg::ODR, config.odr as u8).await?;
        self.write_reg_async(reg::CONFIG, (config.iir as u8) << 1)
            .await?;
        self.write_reg_async(reg::PWR_CTRL, Self::pwr_ctrl_value(config.mode))
            .await?;
        Ok(model)
    }

    /// Async twin of [`set_power_mode`](Self::set_power_mode).
    pub async fn set_power_mode_async(&mut self, mode: PowerMode) -> Result<()> {
        self.write_reg_async(reg::PWR_CTRL, Self::pwr_ctrl_value(mode))
            .await?;
        self.config.mode = mode;
        Ok(())
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<RawData> {
        let mut buf = [0u8; 6];
        self.read_burst_async(reg::DATA_0, &mut buf).await?;
        Ok(RawData::from_bytes(buf))
    }

    /// Async twin of [`read_baro_fixed`](Self::read_baro_fixed).
    pub async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let raw = self.read_raw_async().await?;
        Ok(calib.compensate_sample(raw))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let mut buf = [0u8; 3];
        self.read_burst_async(reg::DATA_0 + 3, &mut buf).await?;
        let adc_temp = (buf[0] as u32) | ((buf[1] as u32) << 8) | ((buf[2] as u32) << 16);
        Ok(calib.compensate_temp_c_x100(adc_temp).0)
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst_async(register, &mut out).await?;
        Ok(out[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn read_burst_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBarometer for Bmp390<I> {
    async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        Bmp390::read_baro_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Bmp390<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Bmp390::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent Bosch datasheet f64 reference compensation to cross-check our fixed-point math.
    fn bosch_f64_reference(c: Calibration, raw: RawData) -> (f64, f64) {
        let par_t1 = (c.t1 as f64) / 2.0_f64.powi(-8);
        let par_t2 = (c.t2 as f64) / 2.0_f64.powi(30);
        let par_t3 = (c.t3 as f64) / 2.0_f64.powi(48);
        let dt = (raw.temperature as f64) - par_t1;
        let t_lin = dt * par_t2 + dt * dt * par_t3;

        let par_p1 = ((c.p1 as f64) - 16384.0) / 2.0_f64.powi(20);
        let par_p2 = ((c.p2 as f64) - 16384.0) / 2.0_f64.powi(29);
        let par_p3 = (c.p3 as f64) / 2.0_f64.powi(32);
        let par_p4 = (c.p4 as f64) / 2.0_f64.powi(37);
        let par_p5 = (c.p5 as f64) / 2.0_f64.powi(-3);
        let par_p6 = (c.p6 as f64) / 2.0_f64.powi(6);
        let par_p7 = (c.p7 as f64) / 2.0_f64.powi(8);
        let par_p8 = (c.p8 as f64) / 2.0_f64.powi(15);
        let par_p9 = (c.p9 as f64) / 2.0_f64.powi(48);
        let par_p10 = (c.p10 as f64) / 2.0_f64.powi(48);
        let par_p11 = (c.p11 as f64) / 2.0_f64.powi(65);

        let t2 = t_lin * t_lin;
        let t3 = t2 * t_lin;
        let p = raw.pressure as f64;
        let out1 = par_p5 + par_p6 * t_lin + par_p7 * t2 + par_p8 * t3;
        let out2 = p * (par_p1 + par_p2 * t_lin + par_p3 * t2 + par_p4 * t3);
        let out3 = p * p * (par_p9 + par_p10 * t_lin) + p * p * p * par_p11;
        (out1 + out2 + out3, t_lin)
    }

    #[test]
    fn fixed_point_compensation_matches_bosch_f64_reference() {
        // Representative Bosch BMP390 factory trim coefficients.
        let calib = Calibration {
            t1: 27_648,
            t2: 19_200,
            t3: -7,
            p1: 7_200,
            p2: 5_200,
            p3: 6,
            p4: 1,
            p5: 19_500,
            p6: 22_000,
            p7: 3,
            p8: -5,
            p9: 3_500,
            p10: 6,
            p11: -11,
        };
        let raw = RawData {
            pressure: 6_550_000,
            temperature: 8_400_000,
        };

        let sample = calib.compensate_sample(raw);
        let (ref_pa, ref_c) = bosch_f64_reference(calib, raw);
        let ref_c_x100 = (ref_c * 100.0).round() as i16;
        let ref_pa_u32 = ref_pa.round() as u32;

        assert!(
            (sample.temp_c_x100 - ref_c_x100).abs() <= 2,
            "temp fixed={} vs f64={}",
            sample.temp_c_x100,
            ref_c_x100
        );
        assert!(
            sample.pressure_pa.abs_diff(ref_pa_u32) <= 2,
            "press fixed={} vs f64={}",
            sample.pressure_pa,
            ref_pa_u32
        );
    }

    #[test]
    fn div_i64_by_10_matches_native_division() {
        for n in [
            0i64,
            9,
            10,
            -9,
            -10,
            -123_456_789_012_345,
            123_456_789_012_345,
            i64::MAX,
            i64::MIN + 1,
        ] {
            assert_eq!(div_i64_by_10(n), n / 10, "n={n}");
        }
    }
}
