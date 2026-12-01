//! The INA2xx register layer: chip identity, calibration, and the conversion of
//! raw register values into integer units. It holds no bus; each operation is
//! given one.
//!
//! The calibration follows the datasheets: the current LSB is the maximum
//! current / 2^15 (rounded to whole nanoamperes), and the INA238 picks its
//! ±40.96 mV shunt range whenever maximum current × shunt fits, for four times
//! the resolution. All of it is integer arithmetic.
//!
//! Every chip is read in one I2C transaction per poll. The datasheets do not
//! auto-increment the pointer on reads, so each register is addressed
//! explicitly.

use core::fmt;
#[cfg(feature = "async")]
pub use lemnos_contract_power::AsyncPowerMonitor;
pub use lemnos_contract_power::{PowerMonitor, PowerSample};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
use lemnos_core::{Status, status_of};
use lemnos_hal::i2c::{Error as I2cError, I2c, Operation};
use lemnos_hal::register::{
    AddressWidth, Endian, I2cRegisters, RegWrite, RegisterBus, RegisterError, decode_value,
};
use lemnos_hal::{ErrorKind, HalError};

/// The default 7-bit address (A0 and A1 tied to ground).
pub const DEFAULT_ADDRESS: u8 = 0x40;
/// The manufacturer ID every supported chip reports ("TI").
pub const MANUFACTURER_TI: u16 = 0x5449;

/// A supported chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Model {
    /// INA226: external shunt, ±81.92 mV shunt range.
    Ina226,
    /// INA238: external shunt, ±163.84 mV or ±40.96 mV shunt range, die
    /// temperature.
    Ina238,
    /// INA260: integrated 2 mΩ shunt; [`Calibration`] is ignored.
    Ina260,
}

impl Model {
    pub(crate) fn manufacturer_register(self) -> u8 {
        match self {
            Self::Ina238 => 0x3e,
            Self::Ina226 | Self::Ina260 => 0xfe,
        }
    }

    pub(crate) fn device_register(self) -> u8 {
        match self {
            Self::Ina238 => 0x3f,
            Self::Ina226 | Self::Ina260 => 0xff,
        }
    }

    /// Whether `device_id` (the chip's device or die ID register) belongs to
    /// this model. The INA238 keeps a revision in the low four bits.
    pub fn matches_device_id(self, device_id: u16) -> bool {
        match self {
            Self::Ina226 => device_id == 0x2260,
            Self::Ina238 => device_id >> 4 == 0x238,
            Self::Ina260 => device_id == 0x2270,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ina226 => "INA226",
            Self::Ina238 => "INA238",
            Self::Ina260 => "INA260",
        }
    }
}

/// The external shunt and the largest current to measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Calibration {
    /// Shunt resistance in micro-ohms.
    pub shunt_micro_ohms: u32,
    /// Largest expected current in microamperes; sets the current resolution.
    pub max_current_micro_amps: u32,
}

impl Calibration {
    pub const fn from_micro(shunt_micro_ohms: u32, max_current_micro_amps: u32) -> Self {
        Self {
            shunt_micro_ohms,
            max_current_micro_amps,
        }
    }
}

/// A [`Calibration`] the chip cannot be calibrated for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigError(pub &'static str);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "INA2xx configuration: {}", self.0)
    }
}

impl core::error::Error for ConfigError {}

impl HalError for ConfigError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Configuration
    }
}

/// One measurement in integer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingFixed {
    pub bus_voltage_uv: u32,
    pub shunt_voltage_nv: i32,
    pub current_na: i64,
    pub power_nw: u64,
    /// Only the INA238 measures it.
    pub die_temperature_mc: Option<i32>,
}

/// One measurement in compact integer dashboard units (millivolts, microvolts, milliamps,
/// milliwatts, and tenths of a degree Celsius), derived purely with integer rounding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadingMilli {
    /// Bus voltage in millivolts (`mV`).
    pub bus_mv: u32,
    /// Shunt voltage in microvolts (`uV`, signed).
    pub shunt_uv: i32,
    /// Current in milliamperes (`mA`, signed).
    pub current_ma: i32,
    /// Power in milliwatts (`mW`).
    pub power_mw: u32,
    /// Die temperature in tenths of a degree Celsius (`°C * 10`, INA238 only).
    pub die_temp_c_x10: Option<i16>,
}

impl ReadingMilli {
    /// Converts this reading into a contract-level fixed-point [`PowerSample`].
    pub const fn to_power_sample(self) -> PowerSample {
        PowerSample {
            bus_mv: self.bus_mv,
            shunt_uv: self.shunt_uv,
            current_ma: self.current_ma,
            power_mw: self.power_mw,
        }
    }
}

impl ReadingFixed {
    /// Bus voltage rounded to the nearest millivolt (`mV`).
    pub const fn bus_mv(self) -> u32 {
        (self.bus_voltage_uv.saturating_add(500)) / 1_000
    }

    /// Shunt voltage rounded to the nearest microvolt (`uV`, signed).
    pub const fn shunt_uv(self) -> i32 {
        round_div_i32(self.shunt_voltage_nv, 1_000)
    }

    /// Current rounded to the nearest milliampere (`mA`, signed).
    pub const fn current_ma(self) -> i32 {
        let mag = self.current_na.unsigned_abs();
        let ma = div_u64_by_1_000_000(mag.saturating_add(500_000));
        if self.current_na < 0 {
            if ma >= (i32::MIN.unsigned_abs() as u64) {
                i32::MIN
            } else {
                -(ma as i32)
            }
        } else if ma > i32::MAX as u64 {
            i32::MAX
        } else {
            ma as i32
        }
    }

    /// Power rounded to the nearest milliwatt (`mW`).
    pub const fn power_mw(self) -> u32 {
        let mw = div_u64_by_1_000_000(self.power_nw.saturating_add(500_000));
        if mw > u32::MAX as u64 {
            u32::MAX
        } else {
            mw as u32
        }
    }

    /// Die temperature rounded to tenths of a degree Celsius (`°C * 10`, INA238 only).
    pub const fn die_temp_c_x10(self) -> Option<i16> {
        match self.die_temperature_mc {
            Some(mc) => Some(round_div_i32(mc, 100) as i16),
            None => None,
        }
    }

    /// Die temperature rounded to hundredths of a degree Celsius (`°C * 100`, INA238 only).
    pub const fn die_temp_c_x100(self) -> Option<i16> {
        match self.die_temperature_mc {
            Some(mc) => Some(round_div_i32(mc, 10) as i16),
            None => None,
        }
    }

    /// Converts all fields into compact integer [`ReadingMilli`] units with zero floats.
    pub const fn to_milli(self) -> ReadingMilli {
        ReadingMilli {
            bus_mv: self.bus_mv(),
            shunt_uv: self.shunt_uv(),
            current_ma: self.current_ma(),
            power_mw: self.power_mw(),
            die_temp_c_x10: self.die_temp_c_x10(),
        }
    }
}

/// Exact `n / 1_000_000` using only 32-bit unsigned divisions (`1_000_000 = 64 * 15_625`),
/// avoiding 64-bit `__udivdi3` runtime helpers on 32-bit MCUs.
pub(crate) const fn div_u64_by_1_000_000(n: u64) -> u64 {
    const D: u32 = 15_625;
    let m = n >> 6;
    if m <= u32::MAX as u64 {
        return ((m as u32) / D) as u64;
    }
    let hi = (m >> 32) as u32;
    let q_hi = hi / D;
    let r1 = hi % D;
    let mid = ((m >> 16) as u32) & 0xFFFF;
    let t1 = (r1 << 16) | mid;
    let q_mid = t1 / D;
    let r2 = t1 % D;
    let lo = (m as u32) & 0xFFFF;
    let t2 = (r2 << 16) | lo;
    let q_lo = t2 / D;
    ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64)
}

/// Exact truncating `n / 1_000_000` for signed `i64` using only 32-bit unsigned divisions,
/// avoiding `__divdi3` on 32-bit ARM and RISC-V targets.
pub(crate) const fn div_i64_by_1_000_000(n: i64) -> i64 {
    let q = div_u64_by_1_000_000(n.unsigned_abs()) as i64;
    if n < 0 { -q } else { q }
}

/// Signed half-away-from-zero division by an even positive 32-bit divisor, with zero overflow.
const fn round_div_i32(num: i32, den: u32) -> i32 {
    let mag = num.unsigned_abs();
    let q = (mag / den) + if mag % den >= den / 2 { 1 } else { 0 };
    if num < 0 { -(q as i32) } else { q as i32 }
}

/// The error of an INA2xx operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error<E> {
    /// The register transfer failed.
    Register(RegisterError<E>),
    /// The chip at the address is not the configured model.
    WrongChip {
        model: Model,
        manufacturer: u16,
        device: u16,
    },
}

impl<E> From<RegisterError<E>> for Error<E> {
    fn from(error: RegisterError<E>) -> Self {
        Self::Register(error)
    }
}

impl<E: fmt::Debug> HalError for Error<E> {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Register(error) => HalError::kind(error),
            Self::WrongChip { .. } => ErrorKind::Unsupported,
        }
    }
}

impl<E: fmt::Debug> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register(error) => write!(f, "INA2xx: {error}"),
            Self::WrongChip {
                model,
                manufacturer,
                device,
            } => write!(
                f,
                "expected an {}, found manufacturer 0x{manufacturer:04x} device 0x{device:04x}",
                model.name()
            ),
        }
    }
}

impl<E: fmt::Debug> core::error::Error for Error<E> {}

/// The span and step of each reading, in nano-units. See [`Setup::spans`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Spans {
    pub(crate) bus_lsb_nv: i64,
    pub(crate) bus_max_nv: i64,
    pub(crate) shunt_lsb_nv: Option<i64>,
    pub(crate) shunt_max_nv: Option<i64>,
    pub(crate) current_lsb_na: i64,
    pub(crate) current_max_na: i64,
    pub(crate) power_lsb_nw: i64,
    pub(crate) power_max_nw: i64,
}

/// Register writes and scale factors derived from a model and [`Calibration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Setup {
    pub(crate) model: Model,
    writes: [RegWrite; 3],
    len: usize,
    current_lsb_na: u32,
    shunt_lsb_nv: u32,
    /// The external shunt, for a chip calibrated by someone else (0 for the INA260).
    shunt_micro_ohms: u32,
}

/// INA226 config: 16-sample averaging, 1.1 ms conversions, continuous shunt and bus.
pub(crate) const INA226_CONFIG: u16 = 0x4527;
/// INA260 config: as INA226 (bits 14-12 read back as 0b110).
pub(crate) const INA260_CONFIG: u16 = 0x6527;
/// INA238 ADC config: continuous shunt, bus and temperature, 1052 µs, 16 samples.
pub(crate) const INA238_ADC_CONFIG: u16 = 0xfb6a;
pub(crate) const INA238_ADCRANGE: u16 = 1 << 4;
/// INA238 shunt ranges, in picovolts (µA × µΩ).
const INA238_RANGE_PV: u64 = 163_840_000_000;
const INA238_LOW_RANGE_PV: u64 = 40_960_000_000;
/// INA260 integrated shunt: 1.25 mA per count.
const INA260_CURRENT_LSB_NA: u32 = 1_250_000;

impl Setup {
    pub(crate) fn new(model: Model, calibration: Calibration) -> Result<Self, ConfigError> {
        // Unused slots stay as no-op padding; `len` says how many to send.
        const PAD: RegWrite = RegWrite::word(0, 0);
        let shunt = u64::from(calibration.shunt_micro_ohms);
        // max / 2^15, from µA to nA, rounded.
        let current_lsb = || {
            let lsb = (u64::from(calibration.max_current_micro_amps) * 1000 + (1 << 14)) >> 15;
            if shunt == 0 || lsb == 0 {
                return Err(ConfigError(
                    "shunt and maximum current must be positive (at least 33 µA)",
                ));
            }
            u32::try_from(lsb).map_err(|_| ConfigError("maximum current too large"))
        };
        let (writes, len, current_lsb_na, shunt_lsb_nv) = match model {
            Model::Ina226 => {
                let lsb = current_lsb()?;
                // CAL = 0.00512 / (LSB_A × R_Ω) = 5.12e12 / (LSB_nA × R_µΩ).
                let cal = round_cal(5_120_000_000_000, u64::from(lsb) * shunt)?;
                (
                    [
                        RegWrite::word(0x00, INA226_CONFIG),
                        RegWrite::word(0x05, cal),
                        PAD,
                    ],
                    2,
                    lsb,
                    2_500,
                )
            }
            Model::Ina238 => {
                let lsb = current_lsb()?;
                let full_scale = u64::from(calibration.max_current_micro_amps) * shunt;
                if full_scale > INA238_RANGE_PV {
                    return Err(ConfigError(
                        "maximum current × shunt exceeds the 163.84 mV shunt range",
                    ));
                }
                let low_range = full_scale <= INA238_LOW_RANGE_PV;
                let gain = if low_range { 4 } else { 1 };
                // CAL = 819.2e6 × LSB_A × R_Ω × gain = LSB_nA × R_µΩ × gain × 8192 / 1e10.
                let cal = round_cal(u64::from(lsb) * shunt * gain * 8192, 10_000_000_000)?;
                (
                    [
                        RegWrite::word(0x00, if low_range { INA238_ADCRANGE } else { 0 }),
                        RegWrite::word(0x01, INA238_ADC_CONFIG),
                        RegWrite::word(0x02, cal),
                    ],
                    3,
                    lsb,
                    if low_range { 1_250 } else { 5_000 },
                )
            }
            // The integrated 2 mΩ shunt: 1.25 mA × 2 mΩ = 2.5 µV per current count.
            Model::Ina260 => (
                [RegWrite::word(0x00, INA260_CONFIG), PAD, PAD],
                1,
                INA260_CURRENT_LSB_NA,
                2_500,
            ),
        };
        Ok(Self {
            model,
            writes,
            len,
            current_lsb_na,
            shunt_lsb_nv,
            shunt_micro_ohms: if model == Model::Ina260 {
                0
            } else {
                calibration.shunt_micro_ohms
            },
        })
    }

    pub(crate) fn writes(&self) -> &[RegWrite] {
        &self.writes[..self.len]
    }

    /// The span each reading can take, as the chip's register scale puts it: each full-scale
    /// register count times its scale. `None` for a reading the model has no register for.
    /// Every value is in nano-units of its item's base unit (volts, amperes, watts).
    pub(crate) fn spans(&self, attached: bool) -> Spans {
        let current = i64::from(self.current_lsb_na);
        let (bus_lsb_nv, power_lsb_nw, shunt) = match self.model {
            Model::Ina226 => (1_250_000, 25 * current, Some(i64::from(self.shunt_lsb_nv))),
            Model::Ina238 => (3_125_000, current / 5, Some(i64::from(self.shunt_lsb_nv))),
            Model::Ina260 => (1_250_000, 10_000_000, None),
        };
        // An attached chip's shunt range is the one its owner set, which the model can't see.
        let shunt = if attached { None } else { shunt };
        Spans {
            // Bus voltage is unsigned: 15 bits of counts above zero.
            bus_lsb_nv,
            bus_max_nv: 32_767 * bus_lsb_nv,
            shunt_lsb_nv: shunt,
            shunt_max_nv: shunt.map(|lsb| 32_767 * lsb),
            current_lsb_na: current,
            current_max_na: 32_767 * current,
            power_lsb_nw,
            power_max_nw: 65_535 * power_lsb_nw,
        }
    }

    /// The registers the readings need, in read order: (pointer, bytes).
    pub(crate) fn registers(&self) -> &'static [(u16, u8)] {
        match self.model {
            // shunt, bus, power, current
            Model::Ina226 => &[(0x01, 2), (0x02, 2), (0x03, 2), (0x04, 2)],
            // shunt, bus, die temperature, current, power (24-bit)
            Model::Ina238 => &[(0x04, 2), (0x05, 2), (0x06, 2), (0x07, 2), (0x08, 3)],
            // current, bus, power
            Model::Ina260 => &[(0x01, 2), (0x02, 2), (0x03, 2)],
        }
    }

    /// Converts raw register values, in [`Setup::registers`] order.
    pub(crate) fn reading_fixed(&self, raw: &[u32]) -> ReadingFixed {
        let signed = |value: u32| i64::from(value as u16 as i16);
        let lsb = i64::from(self.current_lsb_na);
        let shunt = |value: u32| (signed(value) * i64::from(self.shunt_lsb_nv)) as i32;
        match self.model {
            Model::Ina226 => ReadingFixed {
                shunt_voltage_nv: shunt(raw[0]),
                bus_voltage_uv: raw[1] * 1_250,
                power_nw: u64::from(raw[2]) * 25 * lsb as u64,
                current_na: signed(raw[3]) * lsb,
                die_temperature_mc: None,
            },
            Model::Ina238 => ReadingFixed {
                shunt_voltage_nv: shunt(raw[0]),
                bus_voltage_uv: raw[1] * 3_125,
                die_temperature_mc: Some(i32::from((raw[2] as u16 as i16) >> 4) * 125),
                current_na: signed(raw[3]) * lsb,
                // POWER × 0.2 × current LSB.
                power_nw: div_u64(u64::from(raw[4]) * lsb as u64, 5),
            },
            Model::Ina260 => ReadingFixed {
                current_na: signed(raw[0]) * lsb,
                shunt_voltage_nv: shunt(raw[0]),
                bus_voltage_uv: raw[1] * 1_250,
                power_nw: u64::from(raw[2]) * 10_000_000,
                die_temperature_mc: None,
            },
        }
    }

    /// A reading of a chip someone else set up, whose shunt range is `config`'s (the INA238's
    /// CONFIG register; ignored for the others). Its current and power registers are scaled by a
    /// calibration this driver didn't write, so for an external shunt both come from the shunt
    /// voltage and the board's shunt instead; the INA260's are fixed and read as they are.
    pub(crate) fn reading_of_owned(&self, raw: &[u32], config: u16) -> ReadingFixed {
        let mut reading = self.reading_fixed(raw);
        if self.model == Model::Ina260 || self.shunt_micro_ohms == 0 {
            return reading;
        }
        let shunt_lsb_nv: i64 = match self.model {
            Model::Ina238 if config & INA238_ADCRANGE != 0 => 1_250,
            Model::Ina238 => 5_000,
            _ => 2_500,
        };
        let shunt_nv = i64::from(raw[0] as u16 as i16) * shunt_lsb_nv;
        // nV / µΩ is mA, so ×10^6 for nA.
        let magnitude = div_u64(
            shunt_nv.unsigned_abs() * 1_000_000,
            u64::from(self.shunt_micro_ohms),
        ) as i64;
        let current_na = if shunt_nv < 0 { -magnitude } else { magnitude };
        reading.shunt_voltage_nv = shunt_nv as i32;
        reading.current_na = current_na;
        // µV × µA is pW.
        reading.power_nw = div_u64(
            u64::from(reading.bus_voltage_uv)
                .saturating_mul(div_u64(current_na.unsigned_abs(), 1_000)),
            1_000,
        );
        reading
    }

    pub(crate) fn check_ids<E>(&self, manufacturer: u16, device: u16) -> Result<(), Error<E>> {
        if manufacturer == MANUFACTURER_TI && self.model.matches_device_id(device) {
            Ok(())
        } else {
            Err(Error::WrongChip {
                model: self.model,
                manufacturer,
                device,
            })
        }
    }
}

/// `n / d` for `d != 0`. On 32-bit targets a shift-and-subtract loop of a
/// few dozen bytes stands in for the compiler's 64-bit division routine
/// (about 800 bytes on Cortex-M); 64-bit targets divide natively.
fn div_u64(n: u64, d: u64) -> u64 {
    #[cfg(target_pointer_width = "64")]
    {
        n / d
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let (mut quotient, mut remainder) = (0u64, 0u64);
        for bit in (0..64).rev() {
            remainder = (remainder << 1) | ((n >> bit) & 1);
            if remainder >= d {
                remainder -= d;
                quotient |= 1 << bit;
            }
        }
        quotient
    }
}

/// `numerator / denominator`, rounded, as a 15-bit calibration register.
fn round_cal(numerator: u64, denominator: u64) -> Result<u16, ConfigError> {
    let cal = match numerator.checked_add(denominator / 2) {
        Some(n) if denominator != 0 => div_u64(n, denominator),
        _ => 0,
    };
    match u16::try_from(cal) {
        Ok(cal @ 1..=0x7fff) => Ok(cal),
        _ => Err(ConfigError(
            "calibration out of range; adjust the shunt or maximum current",
        )),
    }
}

/// Most registers one poll reads (the INA238 reads five).
pub(crate) const MAX_POLL_REGISTERS: usize = 5;
/// Data bytes of one poll: the INA238's four 16-bit registers and its 24-bit power.
pub(crate) const POLL_BYTES: usize = 11;

/// The pointer byte of each register of a poll.
pub(crate) fn poll_pointers(registers: &[(u16, u8)], pointers: &mut [u8; MAX_POLL_REGISTERS]) {
    for (pointer, &(register, _)) in pointers.iter_mut().zip(registers) {
        *pointer = register as u8;
    }
}

/// Builds one poll's transaction: for each register, a write of its pointer
/// and a read of its bytes. Returns the number of operations used.
pub(crate) fn poll_operations<'a>(
    registers: &[(u16, u8)],
    pointers: &'a [u8],
    data: &'a mut [u8],
    ops: &mut [Operation<'a>],
) -> usize {
    let mut rest = data;
    for (i, &(_, bytes)) in registers.iter().enumerate() {
        let (chunk, tail) = core::mem::take(&mut rest).split_at_mut(usize::from(bytes));
        rest = tail;
        ops[2 * i] = Operation::Write(&pointers[i..i + 1]);
        ops[2 * i + 1] = Operation::Read(chunk);
    }
    2 * registers.len()
}

/// The raw values of a poll's data, in `registers` order (big-endian, as the
/// datasheets send them).
pub(crate) fn poll_decode(registers: &[(u16, u8)], data: &[u8; POLL_BYTES]) -> [u32; 5] {
    let mut raw = [0u32; 5];
    let mut offset = 0;
    for (slot, &(_, bytes)) in raw.iter_mut().zip(registers) {
        let n = usize::from(bytes);
        *slot = decode_value(&data[offset..offset + n], Endian::Big);
        offset += n;
    }
    raw
}

/// One INA2xx at a 7-bit address. It holds no bus: [`ids`](Self::ids),
/// [`init`](Self::init) and [`read_fixed`](Self::read_fixed) take one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ina {
    model: Model,
    address: u8,
    pub(crate) setup: Setup,
    /// Set by [`attach`](Self::attach): the chip is someone else's, read with the shunt range
    /// it was found in (the INA238's CONFIG register).
    owned: Option<u16>,
}

impl Ina {
    /// A chip at 7-bit `address`. Validates `calibration` (ignored for the
    /// INA260) without touching the bus.
    pub fn new(model: Model, address: u8, calibration: Calibration) -> Result<Self, ConfigError> {
        Ok(Self {
            model,
            address,
            setup: Setup::new(model, calibration)?,
            owned: None,
        })
    }

    pub fn model(&self) -> Model {
        self.model
    }

    pub fn address(&self) -> u8 {
        self.address
    }

    /// Reads the manufacturer and device IDs.
    /// Whether the chip is someone else's, set up by its owner ([`attach`](Self::attach)).
    pub(crate) fn attached(&self) -> bool {
        self.owned.is_some()
    }

    /// The bind's one ID read: the manufacturer ID, which every supported chip reports. Nothing is
    /// written.
    pub fn manufacturer<B: I2c>(&self, bus: &mut B) -> Result<u16, Error<B::Error>> {
        let mut regs = I2cRegisters::new(bus, self.address, AddressWidth::Bits8);
        Ok(regs.read(u16::from(self.model.manufacturer_register()), 2)? as u16)
    }

    pub fn ids<B: I2c>(&self, bus: &mut B) -> Result<(u16, u16), Error<B::Error>> {
        let mut regs = I2cRegisters::new(bus, self.address, AddressWidth::Bits8);
        let manufacturer = regs.read(u16::from(self.model.manufacturer_register()), 2)?;
        let device = regs.read(u16::from(self.model.device_register()), 2)?;
        Ok((manufacturer as u16, device as u16))
    }

    /// Verifies the chip and starts continuous conversion with the
    /// calibration.
    pub fn init<B: I2c>(&self, bus: &mut B) -> Result<(), Error<B::Error>> {
        let (manufacturer, device) = self.ids(bus)?;
        self.setup.check_ids(manufacturer, device)?;
        // One register per transfer: these chips do not auto-increment the
        // pointer on writes, so adjacent registers cannot share a message.
        let mut regs = I2cRegisters::new(bus, self.address, AddressWidth::Bits8);
        regs.write_sequence(self.setup.writes())?;
        Ok(())
    }

    /// Verifies a chip the operating system's driver runs, and reads the one setting the
    /// readings' scale depends on (the INA238's shunt range), with nothing written but register
    /// addresses: its configuration and calibration stay the owner's. Later reads use what it
    /// found.
    pub fn attach<B: I2c>(&mut self, bus: &mut B) -> Result<(), Error<B::Error>> {
        let (manufacturer, device) = self.ids(bus)?;
        self.setup.check_ids(manufacturer, device)?;
        let config = match self.model {
            Model::Ina238 => {
                I2cRegisters::new(bus, self.address, AddressWidth::Bits8).read(0x00, 2)? as u16
            }
            Model::Ina226 | Model::Ina260 => 0,
        };
        self.owned = Some(config);
        Ok(())
    }

    /// Reads the latest conversion in integer units, in one I2C transaction.
    pub fn read_fixed<B: I2c>(&self, bus: &mut B) -> Result<ReadingFixed, Error<B::Error>> {
        let registers = self.setup.registers();
        let mut pointers = [0u8; MAX_POLL_REGISTERS];
        poll_pointers(registers, &mut pointers);
        let mut data = [0u8; POLL_BYTES];
        let mut ops: [Operation<'_>; 2 * MAX_POLL_REGISTERS] =
            core::array::from_fn(|_| Operation::Write(&[]));
        let len = poll_operations(registers, &pointers, &mut data, &mut ops);
        bus.transaction(self.address, &mut ops[..len])
            .map_err(|error| {
                Error::Register(RegisterError::bus(
                    ErrorKind::from_i2c(I2cError::kind(&error)),
                    error,
                ))
            })?;
        let raw = poll_decode(registers, &data);
        Ok(match self.owned {
            Some(config) => self.setup.reading_of_owned(&raw, config),
            None => self.setup.reading_fixed(&raw),
        })
    }

    /// Reads the latest conversion in compact integer [`ReadingMilli`] units (`mV`, `uV`, `mA`,
    /// `mW`, optional `°C * 10`) with zero float codegen.
    pub fn read_milli<B: I2c>(&self, bus: &mut B) -> Result<ReadingMilli, Error<B::Error>> {
        Ok(self.read_fixed(bus)?.to_milli())
    }

    /// Async twin of [`manufacturer`](Self::manufacturer).
    #[cfg(feature = "async")]
    pub async fn manufacturer_async<B: lemnos_hal::asynch::i2c::I2c>(
        &self,
        bus: &mut B,
    ) -> Result<u16, Error<B::Error>> {
        use lemnos_hal::asynch::RegisterBus as _;
        let mut regs = I2cRegisters::new(bus, self.address, AddressWidth::Bits8);
        Ok(regs
            .read(u16::from(self.model.manufacturer_register()), 2)
            .await? as u16)
    }

    /// Async twin of [`ids`](Self::ids).
    #[cfg(feature = "async")]
    pub async fn ids_async<B: lemnos_hal::asynch::i2c::I2c>(
        &self,
        bus: &mut B,
    ) -> Result<(u16, u16), Error<B::Error>> {
        use lemnos_hal::asynch::RegisterBus as _;
        let mut regs = I2cRegisters::new(bus, self.address, AddressWidth::Bits8);
        let manufacturer = regs
            .read(u16::from(self.model.manufacturer_register()), 2)
            .await?;
        let device = regs
            .read(u16::from(self.model.device_register()), 2)
            .await?;
        Ok((manufacturer as u16, device as u16))
    }

    /// Async twin of [`init`](Self::init).
    #[cfg(feature = "async")]
    pub async fn init_async<B: lemnos_hal::asynch::i2c::I2c>(
        &self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        use lemnos_hal::asynch::RegisterBus as _;
        let (manufacturer, device) = self.ids_async(bus).await?;
        self.setup.check_ids(manufacturer, device)?;
        let mut regs = I2cRegisters::new(bus, self.address, AddressWidth::Bits8);
        regs.write_sequence(self.setup.writes()).await?;
        Ok(())
    }

    /// Async twin of [`attach`](Self::attach).
    #[cfg(feature = "async")]
    pub async fn attach_async<B: lemnos_hal::asynch::i2c::I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        use lemnos_hal::asynch::RegisterBus as _;
        let (manufacturer, device) = self.ids_async(bus).await?;
        self.setup.check_ids(manufacturer, device)?;
        let config = match self.model {
            Model::Ina238 => {
                I2cRegisters::new(bus, self.address, AddressWidth::Bits8)
                    .read(0x00, 2)
                    .await? as u16
            }
            Model::Ina226 | Model::Ina260 => 0,
        };
        self.owned = Some(config);
        Ok(())
    }

    /// Async twin of [`read_fixed`](Self::read_fixed).
    #[cfg(feature = "async")]
    pub async fn read_fixed_async<B: lemnos_hal::asynch::i2c::I2c>(
        &self,
        bus: &mut B,
    ) -> Result<ReadingFixed, Error<B::Error>> {
        let registers = self.setup.registers();
        let mut pointers = [0u8; MAX_POLL_REGISTERS];
        poll_pointers(registers, &mut pointers);
        let mut data = [0u8; POLL_BYTES];
        let mut ops: [Operation<'_>; 2 * MAX_POLL_REGISTERS] =
            core::array::from_fn(|_| Operation::Write(&[]));
        let len = poll_operations(registers, &pointers, &mut data, &mut ops);
        bus.transaction(self.address, &mut ops[..len])
            .await
            .map_err(|error| {
                Error::Register(RegisterError::bus(
                    ErrorKind::from_i2c(I2cError::kind(&error)),
                    error,
                ))
            })?;
        let raw = poll_decode(registers, &data);
        Ok(match self.owned {
            Some(config) => self.setup.reading_of_owned(&raw, config),
            None => self.setup.reading_fixed(&raw),
        })
    }

    /// Async twin of [`read_milli`](Self::read_milli).
    #[cfg(feature = "async")]
    pub async fn read_milli_async<B: lemnos_hal::asynch::i2c::I2c>(
        &self,
        bus: &mut B,
    ) -> Result<ReadingMilli, Error<B::Error>> {
        Ok(self.read_fixed_async(bus).await?.to_milli())
    }
}

/// Standalone `#![no_std]` INA2xx driver owning an I2C bus and implementing [`PowerMonitor`]
/// (and [`AsyncPowerMonitor`] under `feature = "async"`).
#[derive(Debug)]
pub struct InaI2c<B> {
    bus: B,
    chip: Ina,
}

impl<B> InaI2c<B> {
    /// Creates a standalone driver on `bus` for `model` at `address` with `calibration`.
    pub fn new(
        bus: B,
        model: Model,
        address: u8,
        calibration: Calibration,
    ) -> Result<Self, ConfigError> {
        Ok(Self {
            bus,
            chip: Ina::new(model, address, calibration)?,
        })
    }

    /// Wraps an already-constructed [`Ina`] together with `bus`.
    pub const fn from_chip(bus: B, chip: Ina) -> Self {
        Self { bus, chip }
    }

    /// The underlying register-level [`Ina`].
    pub const fn chip(&self) -> &Ina {
        &self.chip
    }

    /// The underlying register-level [`Ina`], mutably.
    pub fn chip_mut(&mut self) -> &mut Ina {
        &mut self.chip
    }

    /// The underlying I2C bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// The underlying I2C bus, mutably.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Gives the I2C bus back.
    pub fn release(self) -> B {
        self.bus
    }
}

impl<B: I2c> InaI2c<B> {
    /// Verifies manufacturer/device IDs and writes the configuration and calibration registers.
    pub fn init(&mut self) -> Result<(), Error<B::Error>> {
        self.chip.init(&mut self.bus)
    }

    /// Verifies IDs without writing registers (for host-owned chips).
    pub fn attach(&mut self) -> Result<(), Error<B::Error>> {
        self.chip.attach(&mut self.bus)
    }

    /// Reads the latest conversion in fixed-point nano/micro units.
    pub fn read_fixed(&mut self) -> Result<ReadingFixed, Error<B::Error>> {
        self.chip.read_fixed(&mut self.bus)
    }

    /// Reads the latest conversion in compact milli/micro integer units.
    pub fn read_milli(&mut self) -> Result<ReadingMilli, Error<B::Error>> {
        self.chip.read_milli(&mut self.bus)
    }

    /// Reads the INA238 die temperature register (`0x06`) in hundredths of a degree Celsius
    /// (`°C * 100`). Returns `Err(Status::NOT_SUPPORTED)` for INA226 / INA260.
    pub fn read_die_temp_c_x100(&mut self) -> lemnos_core::Result<i16> {
        if self.chip.model() != Model::Ina238 {
            return Err(Status::NOT_SUPPORTED);
        }
        let raw = I2cRegisters::new(&mut self.bus, self.chip.address(), AddressWidth::Bits8)
            .read(0x06, 2)
            .map_err(|err| status_of(HalError::kind(&err)))?;
        let mc = i32::from((raw as u16 as i16) >> 4) * 125;
        Ok(round_div_i32(mc, 10) as i16)
    }
}

impl<B: I2c> PowerMonitor for InaI2c<B> {
    fn read_power(&mut self) -> lemnos_core::Result<PowerSample> {
        self.read_milli()
            .map(ReadingMilli::to_power_sample)
            .map_err(|err| status_of(err.kind()))
    }
}

impl<B: I2c> TempSensor for InaI2c<B> {
    fn read_temp_c_x100(&mut self) -> lemnos_core::Result<i16> {
        self.read_die_temp_c_x100()
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> InaI2c<B> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self) -> Result<(), Error<B::Error>> {
        self.chip.init_async(&mut self.bus).await
    }

    /// Async twin of [`attach`](Self::attach).
    pub async fn attach_async(&mut self) -> Result<(), Error<B::Error>> {
        self.chip.attach_async(&mut self.bus).await
    }

    /// Async twin of [`read_fixed`](Self::read_fixed).
    pub async fn read_fixed_async(&mut self) -> Result<ReadingFixed, Error<B::Error>> {
        self.chip.read_fixed_async(&mut self.bus).await
    }

    /// Async twin of [`read_milli`](Self::read_milli).
    pub async fn read_milli_async(&mut self) -> Result<ReadingMilli, Error<B::Error>> {
        self.chip.read_milli_async(&mut self.bus).await
    }

    /// Async twin of [`read_die_temp_c_x100`](Self::read_die_temp_c_x100).
    pub async fn read_die_temp_c_x100_async(&mut self) -> lemnos_core::Result<i16> {
        use lemnos_hal::asynch::RegisterBus as _;
        if self.chip.model() != Model::Ina238 {
            return Err(Status::NOT_SUPPORTED);
        }
        let raw = I2cRegisters::new(&mut self.bus, self.chip.address(), AddressWidth::Bits8)
            .read(0x06, 2)
            .await
            .map_err(|err| status_of(HalError::kind(&err)))?;
        let mc = i32::from((raw as u16 as i16) >> 4) * 125;
        Ok(round_div_i32(mc, 10) as i16)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncPowerMonitor for InaI2c<B> {
    async fn read_power_async(&mut self) -> lemnos_core::Result<PowerSample> {
        self.read_milli_async()
            .await
            .map(ReadingMilli::to_power_sample)
            .map_err(|err| status_of(err.kind()))
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for InaI2c<B> {
    async fn read_temp_c_x100_async(&mut self) -> lemnos_core::Result<i16> {
        self.read_die_temp_c_x100_async().await
    }
}

#[cfg(test)]
#[test]
fn div_u64_matches_native_division() {
    for (n, d) in [
        (0, 1),
        (7, 7),
        (u64::MAX, 3),
        (5_120_000_000_000, 610_350_000),
        (1 << 40, 10_000_000_000),
    ] {
        assert_eq!(div_u64(n, d), n / d);
    }
}

#[cfg(test)]
#[test]
fn chunked_div_and_rounding_match_native() {
    for n in [
        0u64,
        1,
        499_999,
        500_000,
        999_999,
        1_000_000,
        1_500_000,
        (u32::MAX as u64) << 6,
        ((u32::MAX as u64) << 6) + 63,
        ((u32::MAX as u64) << 6) + 64,
        123_456_789_012_345_678,
        u64::MAX - 1,
        u64::MAX,
    ] {
        assert_eq!(div_u64_by_1_000_000(n), n / 1_000_000, "n={n}");
    }
    for num in [
        0i32,
        499,
        500,
        -499,
        -500,
        -1_500,
        1_499,
        i32::MAX,
        i32::MIN,
    ] {
        let expected = if num >= 0 {
            ((num as i64 + 500) / 1_000) as i32
        } else {
            ((num as i64 - 500) / 1_000) as i32
        };
        assert_eq!(round_div_i32(num, 1_000), expected, "num={num}");
    }
    for n in [
        0i64,
        1,
        -1,
        999_999,
        -999_999,
        1_000_000,
        -1_000_000,
        4_340_000_000,
        -8_191_750_000,
        i64::MAX,
        i64::MIN,
    ] {
        assert_eq!(div_i64_by_1_000_000(n), n / 1_000_000, "signed n={n}");
    }
}
