//! Generic, board-agnostic STMicroelectronics VL53L1X Time-of-Flight laser rangefinder driver
//! over I2C (`0x29` default, 16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports model-ID probing (`0x010F == 0xEACC`), boot-state polling, Short/Long distance modes,
//! timing budget configuration (`15..=500 ms`), inter-measurement period calculation, SPAD Region of
//! Interest (`4x4..=16x16`) and optical center configuration, part-to-part offset calibration, live
//! I2C address reassignment, continuous and single-shot ranging, and 17-byte contiguous result
//! burst decoding with zero floating-point codegen, zero 64-bit divisions, and zero steady-state
//! allocations. Implements [`DistanceSensor`] and [`AsyncDistanceSensor`].
//!
//! Register addresses, model ID (`0xEACC`), timing-budget macro-period tables, distance-mode
//! VCSEL/WOI settings, ROI encoding, status decoding table, and 17-byte result burst layout are
//! transcribed from ST UM2510 (VL53L1X Ultra Lite Driver API user manual) and ST's open-source
//! `STSW-IMG009` `VL53L1X_ULD_API` (`VL53L1X_api.c`, v3.5.4).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_rangefinder::AsyncDistanceSensor;
pub use lemnos_contract_rangefinder::{DistanceSample, DistanceSensor, RangeStatus};
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the VL53L1X.
pub const DEFAULT_ADDRESS: u8 = 0x29;
/// Expected 16-bit big-endian identification word at [`reg::IDENTIFICATION_MODEL_ID`] (`0x010F`).
pub const MODEL_ID_VL53L1X: u16 = 0xEACC;
/// Default optical center SPAD index (`199`) when full 16x16 array is active.
pub const DEFAULT_ROI_CENTER_SPAD: u8 = 199;
/// Minimum valid ROI width or height in SPADs.
pub const MIN_ROI_DIM: u8 = 4;
/// Maximum valid ROI width or height in SPADs.
pub const MAX_ROI_DIM: u8 = 16;
/// Maximum inter-measurement period accepted by pure 32-bit calculation (60 s).
pub const MAX_INTER_MEASUREMENT_MS: u32 = 60_000;

/// Maximum boot-status polling iterations in [`Vl53l1x::wait_booted`].
const BOOT_POLL_ATTEMPTS: u32 = 50;
/// Maximum bytes copied per contiguous block write in [`Vl53l1x::write_register_block`].
const MAX_BLOCK_CHUNK: usize = 32;

/// VL53L1X 16-bit register map (ST UM2510 / `VL53L1X_ULD_API` `VL53L1X_api.c`).
pub mod reg {
    /// Software reset (`0x00` assert, `0x01` release).
    pub const SOFT_RESET: u16 = 0x0000;
    /// Live 7-bit I2C slave address register.
    pub const I2C_SLAVE_DEVICE_ADDRESS: u16 = 0x0001;
    /// Part-to-part range offset in `mm * 4` (16-bit signed BE).
    pub const ALGO_PART_TO_PART_RANGE_OFFSET_MM: u16 = 0x001E;
    /// Inner MM range offset (cleared when setting user offset).
    pub const MM_CONFIG_INNER_OFFSET_MM: u16 = 0x0020;
    /// Outer MM range offset (cleared when setting user offset).
    pub const MM_CONFIG_OUTER_OFFSET_MM: u16 = 0x0022;
    /// Start register of the 91-byte default ULD configuration block (`0x002D..=0x0087`).
    pub const DEFAULT_CONFIG_START: u16 = 0x002D;
    /// GPIO HV mux control (bit 4 selects interrupt active-low/high polarity).
    pub const GPIO_HV_MUX_CTRL: u16 = 0x0030;
    /// GPIO TIO HV status (bit 0 reports data-ready state).
    pub const GPIO_TIO_HV_STATUS: u16 = 0x0031;
    /// Range timing budget macro-period A (16-bit BE).
    pub const RANGE_CONFIG_TIMEOUT_MACROP_A_HI: u16 = 0x005E;
    /// Range VCSEL period A (8-bit).
    pub const RANGE_CONFIG_VCSEL_PERIOD_A: u16 = 0x0060;
    /// Range timing budget macro-period B (16-bit BE).
    pub const RANGE_CONFIG_TIMEOUT_MACROP_B_HI: u16 = 0x0061;
    /// Range VCSEL period B (8-bit).
    pub const RANGE_CONFIG_VCSEL_PERIOD_B: u16 = 0x0063;
    /// Range valid phase high limit (8-bit).
    pub const RANGE_CONFIG_VALID_PHASE_HIGH: u16 = 0x0069;
    /// Inter-measurement period in oscillator ticks (32-bit BE).
    pub const SYSTEM_INTERMEASUREMENT_PERIOD: u16 = 0x006C;
    /// SD0 WOI configuration (16-bit BE).
    pub const SD_CONFIG_WOI_SD0: u16 = 0x0078;
    /// SD0 initial phase configuration (16-bit BE).
    pub const SD_CONFIG_INITIAL_PHASE_SD0: u16 = 0x007A;
    /// User ROI optical center SPAD index (`0..=255`).
    pub const ROI_CONFIG_USER_ROI_CENTRE_SPAD: u16 = 0x007F;
    /// User ROI width/height (`((h - 1) << 4) | (w - 1)`).
    pub const ROI_CONFIG_USER_ROI_REQUESTED_GLOBAL_XY_SIZE: u16 = 0x0080;
    /// System interrupt clear (`0x01`).
    pub const SYSTEM_INTERRUPT_CLEAR: u16 = 0x0086;
    /// System mode start (`0x00` stop, `0x10` single-shot, `0x40` continuous).
    pub const SYSTEM_MODE_START: u16 = 0x0087;
    /// Start of 17-byte contiguous ranging result block (`0x0089..=0x0099`).
    pub const RESULT_RANGE_STATUS: u16 = 0x0089;
    /// Oscillator calibration value (`0x03FF` mask, 16-bit BE).
    pub const OSC_CALIBRATE_VAL: u16 = 0x00DE;
    /// Firmware system boot status (bit 0 == 1 when booted).
    pub const FIRMWARE_SYSTEM_STATUS: u16 = 0x00E5;
    /// 16-bit Model ID + Module Type (`0xEACC` for VL53L1X).
    pub const IDENTIFICATION_MODEL_ID: u16 = 0x010F;
    /// Factory optical center SPAD index.
    pub const ROI_CONFIG_MODE_ROI_CENTRE_SPAD: u16 = 0x013E;
}

/// Ranging distance mode (trades maximum range against ambient-light immunity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DistanceMode {
    /// Short distance mode (up to ~1.3 m, stronger ambient-light immunity, supports 15 ms budget).
    Short,
    /// Long distance mode (up to ~4.0 m, minimum timing budget 20 ms).
    #[default]
    Long,
}

/// Supported VL53L1X measurement timing budgets (ST UM2510 Table 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TimingBudget {
    /// 15 ms (valid in [`DistanceMode::Short`] only).
    Ms15,
    /// 20 ms.
    Ms20,
    /// 33 ms.
    Ms33,
    /// 50 ms.
    #[default]
    Ms50,
    /// 100 ms.
    Ms100,
    /// 200 ms.
    Ms200,
    /// 500 ms.
    Ms500,
}

impl TimingBudget {
    /// Duration in milliseconds.
    pub const fn as_ms(self) -> u32 {
        match self {
            Self::Ms15 => 15,
            Self::Ms20 => 20,
            Self::Ms33 => 33,
            Self::Ms50 => 50,
            Self::Ms100 => 100,
            Self::Ms200 => 200,
            Self::Ms500 => 500,
        }
    }

    /// Returns `(MACROP_A, MACROP_B)` timing-budget register values for `mode`, or
    /// `INVALID_ARGUMENT` if `Ms15` is requested in [`DistanceMode::Long`].
    pub const fn macrop_pair(self, mode: DistanceMode) -> Result<(u16, u16)> {
        match (mode, self) {
            (DistanceMode::Short, Self::Ms15) => Ok((0x001D, 0x0027)),
            (DistanceMode::Short, Self::Ms20) => Ok((0x0051, 0x006E)),
            (DistanceMode::Short, Self::Ms33) => Ok((0x00D6, 0x006E)),
            (DistanceMode::Short, Self::Ms50) => Ok((0x01AE, 0x01E8)),
            (DistanceMode::Short, Self::Ms100) => Ok((0x02E1, 0x0388)),
            (DistanceMode::Short, Self::Ms200) => Ok((0x03E1, 0x0496)),
            (DistanceMode::Short, Self::Ms500) => Ok((0x0591, 0x05C1)),
            (DistanceMode::Long, Self::Ms15) => Err(Status::INVALID_ARGUMENT),
            (DistanceMode::Long, Self::Ms20) => Ok((0x001E, 0x0022)),
            (DistanceMode::Long, Self::Ms33) => Ok((0x0060, 0x006E)),
            (DistanceMode::Long, Self::Ms50) => Ok((0x00AD, 0x00C6)),
            (DistanceMode::Long, Self::Ms100) => Ok((0x01CC, 0x01EA)),
            (DistanceMode::Long, Self::Ms200) => Ok((0x02D9, 0x02F8)),
            (DistanceMode::Long, Self::Ms500) => Ok((0x048F, 0x04A4)),
        }
    }
}

/// SPAD Region of Interest (`4..=16` in both X and Y, centered on `center_spad`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Roi {
    /// ROI width in SPADs (`4..=16`).
    pub width: u8,
    /// ROI height in SPADs (`4..=16`).
    pub height: u8,
    /// Center SPAD index (`0..=255`; [`DEFAULT_ROI_CENTER_SPAD`] = `199`).
    pub center_spad: u8,
}

impl Default for Roi {
    fn default() -> Self {
        Self {
            width: MAX_ROI_DIM,
            height: MAX_ROI_DIM,
            center_spad: DEFAULT_ROI_CENTER_SPAD,
        }
    }
}

impl Roi {
    /// Validates `width` and `height` (`4..=16`) and encodes the XY-size register byte.
    pub const fn encoded_xy_size(self) -> Result<u8> {
        if self.width < MIN_ROI_DIM
            || self.width > MAX_ROI_DIM
            || self.height < MIN_ROI_DIM
            || self.height > MAX_ROI_DIM
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(((self.height - 1) << 4) | (self.width - 1))
    }
}

/// Initialization settings for [`Vl53l1x::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// Short or Long ranging mode.
    pub distance_mode: DistanceMode,
    /// Per-measurement integration timing budget.
    pub timing_budget: TimingBudget,
    /// Inter-measurement period in milliseconds (must be `>= timing_budget.as_ms()`).
    pub inter_measurement_ms: u32,
    /// Active SPAD Region of Interest.
    pub roi: Roi,
    /// Optional part-to-part range offset in millimeters (`None` leaves chip calibration untouched).
    pub offset_mm: Option<i16>,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            distance_mode: DistanceMode::Long,
            timing_budget: TimingBudget::Ms50,
            inter_measurement_ms: 50,
            roi: Roi::default(),
            offset_mm: None,
        }
    }
}

/// Full decoded 17-byte VL53L1X ranging burst (`0x0089..=0x0099`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RangeResult {
    /// Measured target distance in millimeters (`mm`).
    pub distance_mm: u16,
    /// Normalized range validity status.
    pub status: RangeStatus,
    /// Crosstalk-corrected return signal rate in kilo-counts per second (`kcps`).
    pub signal_kcps: u16,
    /// Ambient light rate in kilo-counts per second (`kcps`).
    pub ambient_kcps: u16,
    /// Effective active SPAD count (integer part of 8.8 fixed-point readout).
    pub effective_spads: u8,
    /// Raw 5-bit VL53L1X range status code (`buf[0] & 0x1F`).
    pub raw_status: u8,
}

impl RangeResult {
    /// Converts to the contract [`DistanceSample`].
    pub const fn to_sample(self) -> DistanceSample {
        DistanceSample {
            distance_mm: self.distance_mm,
            status: self.status,
            signal_kcps: Some(self.signal_kcps),
        }
    }
}

/// Maps a raw 5-bit VL53L1X range status byte (`reg 0x0089 & 0x1F`) to [`RangeStatus`]
/// (ST `VL53L1X_ULD_API` `status_rtn[24]`).
pub const fn decode_range_status(raw: u8) -> RangeStatus {
    match raw & 0x1F {
        9 => RangeStatus::Valid,
        6 => RangeStatus::SigmaFail,
        4 => RangeStatus::SignalFail,
        5 => RangeStatus::HardwareFail,
        7 => RangeStatus::WrapTargetFail,
        8 | 12 | 13 => RangeStatus::OutOfBounds,
        other => RangeStatus::Unknown(other),
    }
}

/// Decodes a 17-byte burst read starting at [`reg::RESULT_RANGE_STATUS`] (`0x0089`) with pure
/// integer arithmetic.
pub const fn decode_result_burst(buf: [u8; 17]) -> RangeResult {
    let raw_status = buf[0] & 0x1F;
    let effective_spads = buf[3];
    let ambient_raw = u16::from_be_bytes([buf[7], buf[8]]);
    let distance_mm = u16::from_be_bytes([buf[13], buf[14]]);
    let signal_raw = u16::from_be_bytes([buf[15], buf[16]]);
    RangeResult {
        distance_mm,
        status: decode_range_status(raw_status),
        signal_kcps: signal_raw.saturating_mul(8),
        ambient_kcps: ambient_raw.saturating_mul(8),
        effective_spads,
        raw_status,
    }
}

/// Pure 32-bit inter-measurement register calculation (`round(period_ms * clock_pll * 1.075)`).
///
/// Uses `43 / 40 == 1.075` exactly with overflow-checked `u32` arithmetic.
pub const fn compute_inter_measurement_reg(period_ms: u32, osc_calibrate_val: u16) -> Result<u32> {
    if period_ms == 0 || period_ms > MAX_INTER_MEASUREMENT_MS {
        return Err(Status::INVALID_ARGUMENT);
    }
    let clock_pll = (osc_calibrate_val & 0x03FF) as u32;
    let Some(base) = period_ms.checked_mul(clock_pll) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let Some(scaled) = base.checked_mul(43) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    Ok((scaled + 20) / 40)
}

/// Generic STMicroelectronics VL53L1X I2C Time-of-Flight rangefinder driver.
#[derive(Debug)]
pub struct Vl53l1x<I> {
    bus: I,
    address: u8,
    distance_mode: DistanceMode,
    timing_budget: TimingBudget,
    int_active_low: bool,
}

impl<I> Vl53l1x<I> {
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
            distance_mode: DistanceMode::Long,
            timing_budget: TimingBudget::Ms50,
            int_active_low: true,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x29`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            distance_mode: DistanceMode::Long,
            timing_budget: TimingBudget::Ms50,
            int_active_low: true,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active [`DistanceMode`].
    pub const fn distance_mode(&self) -> DistanceMode {
        self.distance_mode
    }

    /// Returns the active [`TimingBudget`].
    pub const fn timing_budget(&self) -> TimingBudget {
        self.timing_budget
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

impl<I: I2c> Vl53l1x<I> {
    /// Reads the 16-bit model ID (`0x010F`) and verifies it matches [`MODEL_ID_VL53L1X`] (`0xEACC`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_u16(reg::IDENTIFICATION_MODEL_ID)?;
        if id != MODEL_ID_VL53L1X {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Returns `true` when firmware boot has completed (`FIRMWARE_SYSTEM_STATUS` bit 0 == 1).
    pub fn is_booted(&mut self) -> Result<bool> {
        Ok((self.read_u8(reg::FIRMWARE_SYSTEM_STATUS)? & 0x01) != 0)
    }

    /// Polls [`is_booted`](Self::is_booted) with 1 ms delays until booted or timed out.
    pub fn wait_booted<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        for _ in 0..BOOT_POLL_ATTEMPTS {
            if self.is_booted()? {
                return Ok(());
            }
            delay.delay_ms(1);
        }
        Err(Status::TIMED_OUT)
    }

    /// Pulses software reset (`0x0000 = 0`, 1 ms, `0x0000 = 1`, 1 ms) and waits for boot completion.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_u8(reg::SOFT_RESET, 0x00)?;
        delay.delay_ms(1);
        self.write_u8(reg::SOFT_RESET, 0x01)?;
        delay.delay_ms(1);
        self.wait_booted(delay)
    }

    /// Waits for boot, verifies [`MODEL_ID_VL53L1X`], caches interrupt polarity, and applies
    /// `config` (distance mode, timing budget, inter-measurement period, ROI, optional offset).
    pub fn init<D: DelayNs>(&mut self, config: SensorConfig, delay: &mut D) -> Result<()> {
        // Validate config before touching hardware.
        let _ = config.timing_budget.macrop_pair(config.distance_mode)?;
        let _ = config.roi.encoded_xy_size()?;
        if config.inter_measurement_ms < config.timing_budget.as_ms()
            || config.inter_measurement_ms > MAX_INTER_MEASUREMENT_MS
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        self.wait_booted(delay)?;
        self.probe()?;
        self.refresh_interrupt_polarity()?;
        self.set_distance_mode(config.distance_mode)?;
        self.set_timing_budget(config.timing_budget)?;
        self.set_inter_measurement_ms(config.inter_measurement_ms)?;
        self.set_roi(config.roi)?;
        if let Some(offset_mm) = config.offset_mm {
            self.set_offset_mm(offset_mm)?;
        }
        self.clear_interrupt()
    }

    /// Writes a caller-supplied contiguous register block (such as an ST ULD default tuning block
    /// starting at [`reg::DEFAULT_CONFIG_START`]) in zero-allocation stack chunks.
    pub fn write_register_block(&mut self, start_reg: u16, data: &[u8]) -> Result<()> {
        let mut offset: usize = 0;
        let mut buf = [0u8; 2 + MAX_BLOCK_CHUNK];
        while offset < data.len() {
            let reg_addr = start_reg
                .checked_add(offset as u16)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let chunk_len = (data.len() - offset).min(MAX_BLOCK_CHUNK);
            let r = reg_addr.to_be_bytes();
            buf[0] = r[0];
            buf[1] = r[1];
            buf[2..2 + chunk_len].copy_from_slice(&data[offset..offset + chunk_len]);
            self.bus
                .write(self.address, &buf[..2 + chunk_len])
                .map_err(i2c_status)?;
            offset += chunk_len;
        }
        Ok(())
    }

    /// Reassigns the sensor's live 7-bit I2C address (`0x08..=0x77`) and updates this driver.
    pub fn set_i2c_address(&mut self, new_address: u8) -> Result<()> {
        if !(0x08..=0x77).contains(&new_address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u8(reg::I2C_SLAVE_DEVICE_ADDRESS, new_address & 0x7F)?;
        self.address = new_address;
        Ok(())
    }

    /// Configures [`DistanceMode::Short`] or [`DistanceMode::Long`] VCSEL/phase/WOI registers.
    pub fn set_distance_mode(&mut self, mode: DistanceMode) -> Result<()> {
        match mode {
            DistanceMode::Short => {
                self.write_u8(reg::RANGE_CONFIG_VCSEL_PERIOD_A, 0x07)?;
                self.write_u8(reg::RANGE_CONFIG_VCSEL_PERIOD_B, 0x05)?;
                self.write_u8(reg::RANGE_CONFIG_VALID_PHASE_HIGH, 0x38)?;
                self.write_u16(reg::SD_CONFIG_WOI_SD0, 0x0705)?;
                self.write_u16(reg::SD_CONFIG_INITIAL_PHASE_SD0, 0x0606)?;
            }
            DistanceMode::Long => {
                self.write_u8(reg::RANGE_CONFIG_VCSEL_PERIOD_A, 0x0F)?;
                self.write_u8(reg::RANGE_CONFIG_VCSEL_PERIOD_B, 0x0D)?;
                self.write_u8(reg::RANGE_CONFIG_VALID_PHASE_HIGH, 0xB8)?;
                self.write_u16(reg::SD_CONFIG_WOI_SD0, 0x0F0D)?;
                self.write_u16(reg::SD_CONFIG_INITIAL_PHASE_SD0, 0x0E0E)?;
            }
        }
        self.distance_mode = mode;
        Ok(())
    }

    /// Configures the measurement timing budget for the currently selected [`DistanceMode`].
    ///
    /// Returns `INVALID_ARGUMENT` if [`TimingBudget::Ms15`] is requested in [`DistanceMode::Long`].
    pub fn set_timing_budget(&mut self, budget: TimingBudget) -> Result<()> {
        let (macrop_a, macrop_b) = budget.macrop_pair(self.distance_mode)?;
        self.write_u16(reg::RANGE_CONFIG_TIMEOUT_MACROP_A_HI, macrop_a)?;
        self.write_u16(reg::RANGE_CONFIG_TIMEOUT_MACROP_B_HI, macrop_b)?;
        self.timing_budget = budget;
        Ok(())
    }

    /// Configures the inter-measurement period in milliseconds using the chip's oscillator
    /// calibration register (`0x00DE`).
    pub fn set_inter_measurement_ms(&mut self, period_ms: u32) -> Result<()> {
        if period_ms < self.timing_budget.as_ms() || period_ms > MAX_INTER_MEASUREMENT_MS {
            return Err(Status::INVALID_ARGUMENT);
        }
        let osc_cal = self.read_u16(reg::OSC_CALIBRATE_VAL)?;
        let ticks = compute_inter_measurement_reg(period_ms, osc_cal)?;
        self.write_u32(reg::SYSTEM_INTERMEASUREMENT_PERIOD, ticks)
    }

    /// Configures the active SPAD Region of Interest (`4..=16` in X and Y, plus center SPAD).
    pub fn set_roi(&mut self, roi: Roi) -> Result<()> {
        let xy = roi.encoded_xy_size()?;
        self.write_u8(reg::ROI_CONFIG_USER_ROI_CENTRE_SPAD, roi.center_spad)?;
        self.write_u8(reg::ROI_CONFIG_USER_ROI_REQUESTED_GLOBAL_XY_SIZE, xy)
    }

    /// Sets the signed part-to-part range offset in millimeters (`-8192..=8191`).
    pub fn set_offset_mm(&mut self, offset_mm: i16) -> Result<()> {
        let scaled = offset_mm.checked_mul(4).ok_or(Status::INVALID_ARGUMENT)?;
        self.write_u16(reg::ALGO_PART_TO_PART_RANGE_OFFSET_MM, scaled as u16)?;
        self.write_u16(reg::MM_CONFIG_INNER_OFFSET_MM, 0)?;
        self.write_u16(reg::MM_CONFIG_OUTER_OFFSET_MM, 0)
    }

    /// Starts continuous autonomous ranging (`SYSTEM_MODE_START = 0x40`).
    pub fn start_ranging(&mut self) -> Result<()> {
        self.write_u8(reg::SYSTEM_MODE_START, 0x40)
    }

    /// Triggers one single-shot range measurement (`SYSTEM_MODE_START = 0x10`).
    pub fn start_single_shot(&mut self) -> Result<()> {
        self.write_u8(reg::SYSTEM_MODE_START, 0x10)
    }

    /// Stops ranging (`SYSTEM_MODE_START = 0x00`).
    pub fn stop_ranging(&mut self) -> Result<()> {
        self.write_u8(reg::SYSTEM_MODE_START, 0x00)
    }

    /// Clears the data-ready interrupt (`SYSTEM_INTERRUPT_CLEAR = 0x01`) to arm the next sample.
    pub fn clear_interrupt(&mut self) -> Result<()> {
        self.write_u8(reg::SYSTEM_INTERRUPT_CLEAR, 0x01)
    }

    /// Refreshes the cached interrupt polarity from `GPIO_HV_MUX_CTRL` bit 4.
    pub fn refresh_interrupt_polarity(&mut self) -> Result<()> {
        let mux = self.read_u8(reg::GPIO_HV_MUX_CTRL)?;
        self.int_active_low = (mux & 0x10) != 0;
        Ok(())
    }

    /// Returns `true` when a completed range measurement is ready to read.
    pub fn data_ready(&mut self) -> Result<bool> {
        let status = self.read_u8(reg::GPIO_TIO_HV_STATUS)? & 0x01;
        let expected = if self.int_active_low { 0 } else { 1 };
        Ok(status == expected)
    }

    /// Reads and decodes the 17-byte contiguous ranging result block (`0x0089..=0x0099`).
    pub fn read_result(&mut self) -> Result<RangeResult> {
        let mut buf = [0u8; 17];
        self.bus
            .write_read(
                self.address,
                &reg::RESULT_RANGE_STATUS.to_be_bytes(),
                &mut buf,
            )
            .map_err(i2c_status)?;
        Ok(decode_result_burst(buf))
    }

    /// Non-blocking poll: if data is ready, reads the 17-byte result, clears the interrupt, and
    /// returns the decoded [`DistanceSample`]; otherwise returns [`RangeStatus::NotReady`].
    pub fn read_distance_fixed(&mut self) -> Result<DistanceSample> {
        if !self.data_ready()? {
            return Ok(DistanceSample {
                distance_mm: 0,
                status: RangeStatus::NotReady,
                signal_kcps: None,
            });
        }
        let result = self.read_result()?;
        self.clear_interrupt()?;
        Ok(result.to_sample())
    }

    /// Polls [`data_ready`](Self::data_ready) with 1 ms delays up to `timeout_ms`, then reads the
    /// result and clears the interrupt.
    pub fn read_distance_blocking<D: DelayNs>(
        &mut self,
        delay: &mut D,
        timeout_ms: u32,
    ) -> Result<DistanceSample> {
        let mut elapsed = 0u32;
        loop {
            if self.data_ready()? {
                let result = self.read_result()?;
                self.clear_interrupt()?;
                return Ok(result.to_sample());
            }
            if elapsed >= timeout_ms {
                return Err(Status::TIMED_OUT);
            }
            delay.delay_ms(1);
            elapsed += 1;
        }
    }

    fn read_u8(&mut self, register: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &register.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn read_u16(&mut self, register: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &register.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write_u8(&mut self, register: u16, value: u8) -> Result<()> {
        let r = register.to_be_bytes();
        self.bus
            .write(self.address, &[r[0], r[1], value])
            .map_err(i2c_status)
    }

    fn write_u16(&mut self, register: u16, value: u16) -> Result<()> {
        let r = register.to_be_bytes();
        let v = value.to_be_bytes();
        self.bus
            .write(self.address, &[r[0], r[1], v[0], v[1]])
            .map_err(i2c_status)
    }

    fn write_u32(&mut self, register: u16, value: u32) -> Result<()> {
        let r = register.to_be_bytes();
        let v = value.to_be_bytes();
        self.bus
            .write(self.address, &[r[0], r[1], v[0], v[1], v[2], v[3]])
            .map_err(i2c_status)
    }
}

impl<I: I2c> DistanceSensor for Vl53l1x<I> {
    fn read_distance_fixed(&mut self) -> Result<DistanceSample> {
        Vl53l1x::read_distance_fixed(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Vl53l1x<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_u16_async(reg::IDENTIFICATION_MODEL_ID).await?;
        if id != MODEL_ID_VL53L1X {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`is_booted`](Self::is_booted).
    pub async fn is_booted_async(&mut self) -> Result<bool> {
        Ok((self.read_u8_async(reg::FIRMWARE_SYSTEM_STATUS).await? & 0x01) != 0)
    }

    /// Async twin of [`wait_booted`](Self::wait_booted).
    pub async fn wait_booted_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        for _ in 0..BOOT_POLL_ATTEMPTS {
            if self.is_booted_async().await? {
                return Ok(());
            }
            delay.delay_ms(1).await;
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_u8_async(reg::SOFT_RESET, 0x00).await?;
        delay.delay_ms(1).await;
        self.write_u8_async(reg::SOFT_RESET, 0x01).await?;
        delay.delay_ms(1).await;
        self.wait_booted_async(delay).await
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: SensorConfig,
        delay: &mut D,
    ) -> Result<()> {
        let _ = config.timing_budget.macrop_pair(config.distance_mode)?;
        let _ = config.roi.encoded_xy_size()?;
        if config.inter_measurement_ms < config.timing_budget.as_ms()
            || config.inter_measurement_ms > MAX_INTER_MEASUREMENT_MS
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        self.wait_booted_async(delay).await?;
        self.probe_async().await?;
        self.refresh_interrupt_polarity_async().await?;
        self.set_distance_mode_async(config.distance_mode).await?;
        self.set_timing_budget_async(config.timing_budget).await?;
        self.set_inter_measurement_ms_async(config.inter_measurement_ms)
            .await?;
        self.set_roi_async(config.roi).await?;
        if let Some(offset_mm) = config.offset_mm {
            self.set_offset_mm_async(offset_mm).await?;
        }
        self.clear_interrupt_async().await
    }

    /// Async twin of [`write_register_block`](Self::write_register_block).
    pub async fn write_register_block_async(&mut self, start_reg: u16, data: &[u8]) -> Result<()> {
        let mut offset: usize = 0;
        let mut buf = [0u8; 2 + MAX_BLOCK_CHUNK];
        while offset < data.len() {
            let reg_addr = start_reg
                .checked_add(offset as u16)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let chunk_len = (data.len() - offset).min(MAX_BLOCK_CHUNK);
            let r = reg_addr.to_be_bytes();
            buf[0] = r[0];
            buf[1] = r[1];
            buf[2..2 + chunk_len].copy_from_slice(&data[offset..offset + chunk_len]);
            self.bus
                .write(self.address, &buf[..2 + chunk_len])
                .await
                .map_err(i2c_status)?;
            offset += chunk_len;
        }
        Ok(())
    }

    /// Async twin of [`set_i2c_address`](Self::set_i2c_address).
    pub async fn set_i2c_address_async(&mut self, new_address: u8) -> Result<()> {
        if !(0x08..=0x77).contains(&new_address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u8_async(reg::I2C_SLAVE_DEVICE_ADDRESS, new_address & 0x7F)
            .await?;
        self.address = new_address;
        Ok(())
    }

    /// Async twin of [`set_distance_mode`](Self::set_distance_mode).
    pub async fn set_distance_mode_async(&mut self, mode: DistanceMode) -> Result<()> {
        match mode {
            DistanceMode::Short => {
                self.write_u8_async(reg::RANGE_CONFIG_VCSEL_PERIOD_A, 0x07)
                    .await?;
                self.write_u8_async(reg::RANGE_CONFIG_VCSEL_PERIOD_B, 0x05)
                    .await?;
                self.write_u8_async(reg::RANGE_CONFIG_VALID_PHASE_HIGH, 0x38)
                    .await?;
                self.write_u16_async(reg::SD_CONFIG_WOI_SD0, 0x0705).await?;
                self.write_u16_async(reg::SD_CONFIG_INITIAL_PHASE_SD0, 0x0606)
                    .await?;
            }
            DistanceMode::Long => {
                self.write_u8_async(reg::RANGE_CONFIG_VCSEL_PERIOD_A, 0x0F)
                    .await?;
                self.write_u8_async(reg::RANGE_CONFIG_VCSEL_PERIOD_B, 0x0D)
                    .await?;
                self.write_u8_async(reg::RANGE_CONFIG_VALID_PHASE_HIGH, 0xB8)
                    .await?;
                self.write_u16_async(reg::SD_CONFIG_WOI_SD0, 0x0F0D).await?;
                self.write_u16_async(reg::SD_CONFIG_INITIAL_PHASE_SD0, 0x0E0E)
                    .await?;
            }
        }
        self.distance_mode = mode;
        Ok(())
    }

    /// Async twin of [`set_timing_budget`](Self::set_timing_budget).
    pub async fn set_timing_budget_async(&mut self, budget: TimingBudget) -> Result<()> {
        let (macrop_a, macrop_b) = budget.macrop_pair(self.distance_mode)?;
        self.write_u16_async(reg::RANGE_CONFIG_TIMEOUT_MACROP_A_HI, macrop_a)
            .await?;
        self.write_u16_async(reg::RANGE_CONFIG_TIMEOUT_MACROP_B_HI, macrop_b)
            .await?;
        self.timing_budget = budget;
        Ok(())
    }

    /// Async twin of [`set_inter_measurement_ms`](Self::set_inter_measurement_ms).
    pub async fn set_inter_measurement_ms_async(&mut self, period_ms: u32) -> Result<()> {
        if period_ms < self.timing_budget.as_ms() || period_ms > MAX_INTER_MEASUREMENT_MS {
            return Err(Status::INVALID_ARGUMENT);
        }
        let osc_cal = self.read_u16_async(reg::OSC_CALIBRATE_VAL).await?;
        let ticks = compute_inter_measurement_reg(period_ms, osc_cal)?;
        self.write_u32_async(reg::SYSTEM_INTERMEASUREMENT_PERIOD, ticks)
            .await
    }

    /// Async twin of [`set_roi`](Self::set_roi).
    pub async fn set_roi_async(&mut self, roi: Roi) -> Result<()> {
        let xy = roi.encoded_xy_size()?;
        self.write_u8_async(reg::ROI_CONFIG_USER_ROI_CENTRE_SPAD, roi.center_spad)
            .await?;
        self.write_u8_async(reg::ROI_CONFIG_USER_ROI_REQUESTED_GLOBAL_XY_SIZE, xy)
            .await
    }

    /// Async twin of [`set_offset_mm`](Self::set_offset_mm).
    pub async fn set_offset_mm_async(&mut self, offset_mm: i16) -> Result<()> {
        let scaled = offset_mm.checked_mul(4).ok_or(Status::INVALID_ARGUMENT)?;
        self.write_u16_async(reg::ALGO_PART_TO_PART_RANGE_OFFSET_MM, scaled as u16)
            .await?;
        self.write_u16_async(reg::MM_CONFIG_INNER_OFFSET_MM, 0)
            .await?;
        self.write_u16_async(reg::MM_CONFIG_OUTER_OFFSET_MM, 0)
            .await
    }

    /// Async twin of [`start_ranging`](Self::start_ranging).
    pub async fn start_ranging_async(&mut self) -> Result<()> {
        self.write_u8_async(reg::SYSTEM_MODE_START, 0x40).await
    }

    /// Async twin of [`start_single_shot`](Self::start_single_shot).
    pub async fn start_single_shot_async(&mut self) -> Result<()> {
        self.write_u8_async(reg::SYSTEM_MODE_START, 0x10).await
    }

    /// Async twin of [`stop_ranging`](Self::stop_ranging).
    pub async fn stop_ranging_async(&mut self) -> Result<()> {
        self.write_u8_async(reg::SYSTEM_MODE_START, 0x00).await
    }

    /// Async twin of [`clear_interrupt`](Self::clear_interrupt).
    pub async fn clear_interrupt_async(&mut self) -> Result<()> {
        self.write_u8_async(reg::SYSTEM_INTERRUPT_CLEAR, 0x01).await
    }

    /// Async twin of [`refresh_interrupt_polarity`](Self::refresh_interrupt_polarity).
    pub async fn refresh_interrupt_polarity_async(&mut self) -> Result<()> {
        let mux = self.read_u8_async(reg::GPIO_HV_MUX_CTRL).await?;
        self.int_active_low = (mux & 0x10) != 0;
        Ok(())
    }

    /// Async twin of [`data_ready`](Self::data_ready).
    pub async fn data_ready_async(&mut self) -> Result<bool> {
        let status = self.read_u8_async(reg::GPIO_TIO_HV_STATUS).await? & 0x01;
        let expected = if self.int_active_low { 0 } else { 1 };
        Ok(status == expected)
    }

    /// Async twin of [`read_result`](Self::read_result).
    pub async fn read_result_async(&mut self) -> Result<RangeResult> {
        let mut buf = [0u8; 17];
        self.bus
            .write_read(
                self.address,
                &reg::RESULT_RANGE_STATUS.to_be_bytes(),
                &mut buf,
            )
            .await
            .map_err(i2c_status)?;
        Ok(decode_result_burst(buf))
    }

    /// Async twin of [`read_distance_fixed`](Self::read_distance_fixed).
    pub async fn read_distance_fixed_async(&mut self) -> Result<DistanceSample> {
        if !self.data_ready_async().await? {
            return Ok(DistanceSample {
                distance_mm: 0,
                status: RangeStatus::NotReady,
                signal_kcps: None,
            });
        }
        let result = self.read_result_async().await?;
        self.clear_interrupt_async().await?;
        Ok(result.to_sample())
    }

    /// Async twin of [`read_distance_blocking`](Self::read_distance_blocking).
    pub async fn read_distance_blocking_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
        timeout_ms: u32,
    ) -> Result<DistanceSample> {
        let mut elapsed = 0u32;
        loop {
            if self.data_ready_async().await? {
                let result = self.read_result_async().await?;
                self.clear_interrupt_async().await?;
                return Ok(result.to_sample());
            }
            if elapsed >= timeout_ms {
                return Err(Status::TIMED_OUT);
            }
            delay.delay_ms(1).await;
            elapsed += 1;
        }
    }

    async fn read_u8_async(&mut self, register: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &register.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn read_u16_async(&mut self, register: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &register.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    async fn write_u8_async(&mut self, register: u16, value: u8) -> Result<()> {
        let r = register.to_be_bytes();
        self.bus
            .write(self.address, &[r[0], r[1], value])
            .await
            .map_err(i2c_status)
    }

    async fn write_u16_async(&mut self, register: u16, value: u16) -> Result<()> {
        let r = register.to_be_bytes();
        let v = value.to_be_bytes();
        self.bus
            .write(self.address, &[r[0], r[1], v[0], v[1]])
            .await
            .map_err(i2c_status)
    }

    async fn write_u32_async(&mut self, register: u16, value: u32) -> Result<()> {
        let r = register.to_be_bytes();
        let v = value.to_be_bytes();
        self.bus
            .write(self.address, &[r[0], r[1], v[0], v[1], v[2], v[3]])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncDistanceSensor for Vl53l1x<I> {
    async fn read_distance_fixed_async(&mut self) -> Result<DistanceSample> {
        Vl53l1x::read_distance_fixed_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inter_measurement_roi_and_result_decoding_are_exact_integer_math() {
        assert_eq!(compute_inter_measurement_reg(50, 512), Ok(27_520));
        assert_eq!(
            compute_inter_measurement_reg(0, 512),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            compute_inter_measurement_reg(MAX_INTER_MEASUREMENT_MS + 1, 512),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(Roi::default().encoded_xy_size(), Ok(0xFF));
        assert_eq!(
            Roi {
                width: 8,
                height: 4,
                center_spad: 167,
            }
            .encoded_xy_size(),
            Ok(0x37)
        );
        assert_eq!(
            Roi {
                width: 3,
                height: 8,
                center_spad: 199,
            }
            .encoded_xy_size(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            TimingBudget::Ms15.macrop_pair(DistanceMode::Long),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            TimingBudget::Ms15.macrop_pair(DistanceMode::Short),
            Ok((0x001D, 0x0027))
        );

        let mut raw = [0u8; 17];
        raw[0] = 0xE0 | 9; // Valid (status 9)
        raw[3] = 200; // 200 effective SPADs
        raw[7..9].copy_from_slice(&12u16.to_be_bytes()); // 96 kcps ambient
        raw[13..15].copy_from_slice(&842u16.to_be_bytes()); // 842 mm
        raw[15..17].copy_from_slice(&400u16.to_be_bytes()); // 3200 kcps signal

        let res = decode_result_burst(raw);
        assert_eq!(
            res,
            RangeResult {
                distance_mm: 842,
                status: RangeStatus::Valid,
                signal_kcps: 3_200,
                ambient_kcps: 96,
                effective_spads: 200,
                raw_status: 9,
            }
        );
        assert_eq!(
            res.to_sample(),
            DistanceSample {
                distance_mm: 842,
                status: RangeStatus::Valid,
                signal_kcps: Some(3_200),
            }
        );
        assert_eq!(decode_range_status(6), RangeStatus::SigmaFail);
        assert_eq!(decode_range_status(4), RangeStatus::SignalFail);
        assert_eq!(decode_range_status(5), RangeStatus::HardwareFail);
        assert_eq!(decode_range_status(7), RangeStatus::WrapTargetFail);
        assert_eq!(decode_range_status(8), RangeStatus::OutOfBounds);
        assert_eq!(decode_range_status(12), RangeStatus::OutOfBounds);
        assert_eq!(decode_range_status(1), RangeStatus::Unknown(1));
    }
}
