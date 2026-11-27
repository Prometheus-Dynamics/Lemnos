//! Generic, board-agnostic Everest Semiconductor ES8311 low-power mono audio codec driver over
//! I2C (8-bit register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the codec's I2C control registers. I2S data pins (`MCLK`, `SCLK`,
//! `LRCK`, `DSDIN`, `ASDOUT`) and any external power-amplifier enable pin belong to the board
//! crate.
//!
//! Register addresses, chip ID (`0xFD`/`0xFE` = `0x83`/`0x11`), soft-reset sequence (`0x1F` ->
//! 20 ms -> `0x00` -> `0x80`), clock-divider coefficients, serial digital port (SDP) word-length
//! and I2S format encodings, and 0.5 dB DAC/ADC volume scaling (`0xBF` = 0 dB) follow the Everest
//! Semiconductor ES8311 datasheet and open-source Apache-2.0 ES8311 register reference.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_audio_codec::AsyncAudioCodec;
pub use lemnos_contract_audio_codec::{AudioCodec, PowerState};
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address with `CE` low (most common default).
pub const ADDR_LOW: u8 = 0x18;
/// 7-bit I2C address with `CE` high.
pub const ADDR_HIGH: u8 = 0x19;
/// Default 7-bit I2C address (`ADDR_LOW`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;

/// Expected 16-bit chip ID read from `CHIP_ID1` (`0xFD` = `0x83`) and `CHIP_ID2` (`0xFE` = `0x11`).
pub const CHIP_ID: u16 = 0x8311;

/// Digital volume register value corresponding to 0 dB unity gain (0.5 dB/step, range
/// `-95.5 dB` at `0x00` to `+32.0 dB` at `0xFF`).
pub const VOLUME_0DB: u8 = 0xBF;
/// Minimum representable digital volume in tenths of a decibel (`-95.5 dB` at `0x00`).
pub const VOLUME_MIN_DB_X10: i16 = -955;
/// Maximum representable digital volume in tenths of a decibel (`+32.0 dB` at `0xFF`).
pub const VOLUME_MAX_DB_X10: i16 = 320;

/// Converts a volume in tenths of a decibel (`-955..=320`) to the nearest ES8311 8-bit digital
/// volume register value (`0x00` = `-95.5 dB`, `0xBF` = `0.0 dB`, `0xFF` = `+32.0 dB`).
pub const fn db_x10_to_volume_raw(db_x10: i16) -> u8 {
    let clamped = if db_x10 < VOLUME_MIN_DB_X10 {
        VOLUME_MIN_DB_X10
    } else if db_x10 > VOLUME_MAX_DB_X10 {
        VOLUME_MAX_DB_X10
    } else {
        db_x10
    };
    let offset = (clamped - VOLUME_MIN_DB_X10) as u16;
    ((offset + 2) / 5) as u8
}

/// Converts an ES8311 8-bit digital volume register value to tenths of a decibel (`-955..=320`).
pub const fn volume_raw_to_db_x10(raw: u8) -> i16 {
    (raw as i16 - VOLUME_0DB as i16) * 5
}

/// Soft-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 20;

/// Bit flags for key registers.
const RESET_SOFT: u8 = 0x1F;
const RESET_CSM_ON: u8 = 1 << 7;
const RESET_MASTER_MODE: u8 = 1 << 6;

const CLK01_ENABLE_ALL: u8 = 0x3F;
const CLK01_MCLK_FROM_SCLK: u8 = 1 << 7;
const CLK01_INVERT_MCLK: u8 = 1 << 6;
const CLK06_INVERT_SCLK: u8 = 1 << 5;

const SDP_MUTE_BIT: u8 = 1 << 6;
const DAC_MUTE_BITS: u8 = (1 << 6) | (1 << 5);
const SYS14_DMIC_BIT: u8 = 1 << 6;

/// Everest ES8311 8-bit register map (ES8311 datasheet).
pub mod reg {
    /// Reset, CSM power-on, and serial port master/slave select.
    pub const RESET: u8 = 0x00;
    /// Clock manager: MCLK source/polarity and core clock enables.
    pub const CLK_MANAGER_01: u8 = 0x01;
    /// Clock manager: pre-divider and pre-multiplier.
    pub const CLK_MANAGER_02: u8 = 0x02;
    /// Clock manager: `fs_mode` and ADC oversampling ratio.
    pub const CLK_MANAGER_03: u8 = 0x03;
    /// Clock manager: DAC oversampling ratio.
    pub const CLK_MANAGER_04: u8 = 0x04;
    /// Clock manager: ADC and DAC clock dividers.
    pub const CLK_MANAGER_05: u8 = 0x05;
    /// Clock manager: BCLK polarity and divider.
    pub const CLK_MANAGER_06: u8 = 0x06;
    /// Clock manager: LRCK divider high bits.
    pub const CLK_MANAGER_07: u8 = 0x07;
    /// Clock manager: LRCK divider low byte.
    pub const CLK_MANAGER_08: u8 = 0x08;
    /// DAC serial digital audio port (`DSDIN`).
    pub const SDP_IN: u8 = 0x09;
    /// ADC serial digital audio port (`ASDOUT`).
    pub const SDP_OUT: u8 = 0x0A;
    /// System analog power-up control 1.
    pub const SYSTEM_0D: u8 = 0x0D;
    /// System analog PGA / ADC modulator power-up control 2.
    pub const SYSTEM_0E: u8 = 0x0E;
    /// System DAC enable / power-up.
    pub const SYSTEM_12: u8 = 0x12;
    /// System output driver / headphone switch control.
    pub const SYSTEM_13: u8 = 0x13;
    /// System analog MIC / DMIC select and PGA gain.
    pub const SYSTEM_14: u8 = 0x14;
    /// ADC volume ramp rate.
    pub const ADC_15: u8 = 0x15;
    /// ADC gain scale.
    pub const ADC_16: u8 = 0x16;
    /// ADC digital volume (`0x00` = -95.5 dB, `0xBF` = 0 dB, `0xFF` = +32 dB).
    pub const ADC_17: u8 = 0x17;
    /// ADC equalizer / DC-offset cancellation.
    pub const ADC_1C: u8 = 0x1C;
    /// DAC mute control (`DAC_DSMMUTE` bit 6, `DAC_DEMMUTE` bit 5).
    pub const DAC_31: u8 = 0x31;
    /// DAC digital volume (`0x00` = -95.5 dB, `0xBF` = 0 dB, `0xFF` = +32 dB).
    pub const DAC_32: u8 = 0x32;
    /// DAC ramp rate and equalizer bypass.
    pub const DAC_37: u8 = 0x37;
    /// Chip ID high byte (`0x83`).
    pub const CHIP_ID1: u8 = 0xFD;
    /// Chip ID low byte (`0x11`).
    pub const CHIP_ID2: u8 = 0xFE;
    /// Chip silicon version.
    pub const CHIP_VER: u8 = 0xFF;
}

/// Serial digital audio port (SDP) protocol (`SDP_IN` / `SDP_OUT` bits `[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum I2sFormat {
    /// Standard Philips I2S (`0b00`).
    #[default]
    I2s = 0x00,
    /// Left-justified (`0b01`).
    LeftJustified = 0x01,
    /// DSP / PCM (`0b11`).
    DspPcm = 0x03,
}

/// Serial digital audio port word length (`SDP_IN` / `SDP_OUT` bits `[4:2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WordLength {
    /// 16-bit samples (`wl = 3`).
    #[default]
    Bits16,
    /// 18-bit samples (`wl = 2`).
    Bits18,
    /// 20-bit samples (`wl = 1`).
    Bits20,
    /// 24-bit samples (`wl = 0`).
    Bits24,
    /// 32-bit samples (`wl = 4`).
    Bits32,
}

impl WordLength {
    /// Encoded `wl` field placed at bits `[4:2]` of `SDP_IN` / `SDP_OUT`.
    pub const fn code(self) -> u8 {
        match self {
            Self::Bits24 => 0,
            Self::Bits20 => 1,
            Self::Bits18 => 2,
            Self::Bits16 => 3,
            Self::Bits32 => 4,
        }
    }

    /// Number of bits per sample.
    pub const fn bits(self) -> u32 {
        match self {
            Self::Bits16 => 16,
            Self::Bits18 => 18,
            Self::Bits20 => 20,
            Self::Bits24 => 24,
            Self::Bits32 => 32,
        }
    }
}

/// Internal clock-divider tuple written to `CLK_MANAGER_02..=08`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClockDividers {
    /// Input pre-divider (`1..=8`).
    pub pre_div: u8,
    /// Pre-multiplier code (`0` = 1x, `1` = 2x, `2` = 4x, `3` = 8x).
    pub pre_multi: u8,
    /// ADC clock divider (`1..=16`).
    pub adc_div: u8,
    /// DAC clock divider (`1..=16`).
    pub dac_div: u8,
    /// `0` = single speed, `1` = double speed.
    pub fs_mode: u8,
    /// LRCK divider high 6 bits.
    pub lrck_h: u8,
    /// LRCK divider low byte.
    pub lrck_l: u8,
    /// BCLK divider (`1..=31`).
    pub bclk_div: u8,
    /// ADC oversampling ratio (`0x10` typical).
    pub adc_osr: u8,
    /// DAC oversampling ratio (`0x10` typical).
    pub dac_osr: u8,
}

impl ClockDividers {
    /// Looks up verified ES8311 clock divider coefficients for standard `(mclk_hz, sample_rate_hz)`
    /// pairs (8 kHz to 96 kHz, including `256 * Fs`, `12.288 MHz`, `11.2896 MHz`, `6.144 MHz`,
    /// `4.096 MHz`, `3.072 MHz`, `2.048 MHz`, `1.536 MHz`, `1.024 MHz`).
    pub const fn lookup(mclk_hz: u32, sample_rate_hz: u32) -> Option<Self> {
        let mut i = 0;
        while i < COEFF_TABLE.len() {
            let (m, r, div) = COEFF_TABLE[i];
            if m == mclk_hz && r == sample_rate_hz {
                return Some(div);
            }
            i += 1;
        }
        None
    }

    const fn is_valid(&self) -> bool {
        self.pre_div >= 1
            && self.pre_div <= 8
            && self.pre_multi <= 3
            && self.adc_div >= 1
            && self.adc_div <= 16
            && self.dac_div >= 1
            && self.dac_div <= 16
            && self.fs_mode <= 1
            && self.lrck_h <= 0x3F
            && self.bclk_div >= 1
            && self.bclk_div <= 31
    }
}

/// Builds a standard single-speed (256xFs) divider entry (`adc_div=1, dac_div=1, lrck=256,
/// bclk_div=4, osr=0x10`) for `(mclk, rate, pre_div, pre_multi)`.
const fn std_coeff(mclk: u32, rate: u32, pre_div: u8, pre_multi: u8) -> (u32, u32, ClockDividers) {
    (
        mclk,
        rate,
        ClockDividers {
            pre_div,
            pre_multi,
            adc_div: 1,
            dac_div: 1,
            fs_mode: 0,
            lrck_h: 0x00,
            lrck_l: 0xFF,
            bclk_div: 4,
            adc_osr: 0x10,
            dac_osr: 0x10,
        },
    )
}

/// Verified ES8311 MCLK / sample-rate divider table (Everest ES8311 datasheet / Apache-2.0 reference).
const COEFF_TABLE: &[(u32, u32, ClockDividers)] = &[
    // 8 kHz
    std_coeff(12_288_000, 8_000, 6, 0),
    std_coeff(6_144_000, 8_000, 3, 0),
    std_coeff(4_096_000, 8_000, 2, 0),
    std_coeff(2_048_000, 8_000, 1, 0),
    std_coeff(1_024_000, 8_000, 1, 1),
    // 16 kHz
    std_coeff(12_288_000, 16_000, 3, 0),
    std_coeff(8_192_000, 16_000, 2, 0),
    std_coeff(4_096_000, 16_000, 1, 0),
    std_coeff(2_048_000, 16_000, 1, 1),
    std_coeff(1_024_000, 16_000, 1, 2),
    // 22.05 kHz
    std_coeff(11_289_600, 22_050, 2, 0),
    std_coeff(5_644_800, 22_050, 1, 0),
    // 24 kHz
    std_coeff(12_288_000, 24_000, 2, 0),
    std_coeff(6_144_000, 24_000, 1, 0),
    // 32 kHz
    std_coeff(8_192_000, 32_000, 1, 0),
    std_coeff(4_096_000, 32_000, 1, 1),
    // 44.1 kHz
    std_coeff(11_289_600, 44_100, 1, 0),
    std_coeff(5_644_800, 44_100, 1, 1),
    // 48 kHz
    std_coeff(12_288_000, 48_000, 1, 0),
    std_coeff(6_144_000, 48_000, 1, 1),
    std_coeff(3_072_000, 48_000, 1, 2),
    std_coeff(1_536_000, 48_000, 1, 3),
    // 96 kHz
    std_coeff(24_576_000, 96_000, 1, 0),
    std_coeff(12_288_000, 96_000, 1, 1),
    std_coeff(6_144_000, 96_000, 1, 2),
];

/// Clock source and divider settings for [`Es8311::configure_clocks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClockConfig {
    /// `true` to take MCLK from the dedicated `MCLK` pin; `false` to derive it from `SCLK/BCLK`.
    pub mclk_from_mclk_pin: bool,
    /// Invert MCLK polarity (`CLK_MANAGER_01` bit 6).
    pub invert_mclk: bool,
    /// Invert SCLK/BCLK polarity (`CLK_MANAGER_06` bit 5).
    pub invert_sclk: bool,
    /// Divider coefficients for `CLK_MANAGER_02..=08`.
    pub dividers: ClockDividers,
}

impl ClockConfig {
    /// Builds a clock configuration for an external `MCLK` pin frequency and audio `sample_rate_hz`
    /// using [`ClockDividers::lookup`].
    pub const fn from_mclk(mclk_hz: u32, sample_rate_hz: u32) -> Option<Self> {
        let Some(dividers) = ClockDividers::lookup(mclk_hz, sample_rate_hz) else {
            return None;
        };
        Some(Self {
            mclk_from_mclk_pin: true,
            invert_mclk: false,
            invert_sclk: false,
            dividers,
        })
    }

    /// Builds a clock configuration deriving internal MCLK from `SCLK` (`sample_rate_hz * bits * 2`).
    pub const fn from_sclk(sample_rate_hz: u32, word_length: WordLength) -> Option<Self> {
        let mclk_hz = sample_rate_hz
            .saturating_mul(word_length.bits())
            .saturating_mul(2);
        let Some(dividers) = ClockDividers::lookup(mclk_hz, sample_rate_hz) else {
            return None;
        };
        Some(Self {
            mclk_from_mclk_pin: false,
            invert_mclk: false,
            invert_sclk: false,
            dividers,
        })
    }
}

/// Full initialization settings for [`Es8311::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodecConfig {
    /// Clock routing and divider coefficients.
    pub clock: ClockConfig,
    /// Serial digital audio port protocol.
    pub format: I2sFormat,
    /// DAC (`DSDIN`) sample word length.
    pub dac_bits: WordLength,
    /// ADC (`ASDOUT`) sample word length.
    pub adc_bits: WordLength,
    /// `false` = I2S slave (host drives BCLK/LRCK, typical); `true` = I2S master.
    pub master_mode: bool,
    /// Initial DAC digital volume (`0xBF` = 0 dB).
    pub dac_volume: u8,
    /// Initial DAC mute state (`false` = unmuted).
    pub dac_muted: bool,
    /// Initial ADC digital volume (`0xBF` = 0 dB).
    pub adc_volume: u8,
    /// Initial ADC mute state (`false` = unmuted).
    pub adc_muted: bool,
}

impl CodecConfig {
    /// Standard I2S slave configuration with 16-bit audio at 0 dB, unmuted.
    pub const fn i2s_16bit(clock: ClockConfig) -> Self {
        Self {
            clock,
            format: I2sFormat::I2s,
            dac_bits: WordLength::Bits16,
            adc_bits: WordLength::Bits16,
            master_mode: false,
            dac_volume: VOLUME_0DB,
            dac_muted: false,
            adc_volume: VOLUME_0DB,
            adc_muted: false,
        }
    }
}

/// Generic Everest Semiconductor ES8311 audio codec driver over I2C.
#[derive(Debug)]
pub struct Es8311<I> {
    bus: I,
    address: u8,
    mclk_hz: Option<u32>,
    mclk_from_mclk_pin: bool,
    invert_mclk: bool,
    invert_sclk: bool,
    dac_bits: WordLength,
}

impl<I> Es8311<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            mclk_hz: None,
            mclk_from_mclk_pin: true,
            invert_mclk: false,
            invert_sclk: false,
            dac_bits: WordLength::Bits16,
        })
    }

    /// Creates a driver at the default ES8311 address ([`DEFAULT_ADDRESS`] = `0x18`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            mclk_hz: None,
            mclk_from_mclk_pin: true,
            invert_mclk: false,
            invert_sclk: false,
            dac_bits: WordLength::Bits16,
        }
    }

    /// Configures a fixed external `MCLK` pin frequency in Hz for [`AudioCodec::set_sample_rate_hz`].
    ///
    /// Pass `0` to clear a fixed MCLK and fall back to `256 * Fs` (or SCLK-derived clocks when
    /// configured via [`ClockConfig::from_sclk`]).
    pub const fn with_mclk_hz(mut self, mclk_hz: u32) -> Self {
        self.mclk_hz = if mclk_hz == 0 { None } else { Some(mclk_hz) };
        self
    }

    /// Updates the fixed external `MCLK` pin frequency used by [`AudioCodec::set_sample_rate_hz`].
    pub fn set_mclk_hz(&mut self, mclk_hz: Option<u32>) {
        self.mclk_hz = mclk_hz.filter(|&hz| hz != 0);
    }

    /// Returns the configured fixed external `MCLK` pin frequency, if any.
    pub const fn mclk_hz(&self) -> Option<u32> {
        self.mclk_hz
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// The underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// The underlying I2C bus, mutably.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Gives the I2C bus back.
    pub fn release(self) -> I {
        self.bus
    }

    fn resolve_clock_for_rate(&self, rate_hz: u32) -> Result<ClockConfig> {
        if rate_hz == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut clock = if let Some(mclk_hz) = self.mclk_hz {
            ClockConfig::from_mclk(mclk_hz, rate_hz)
        } else if !self.mclk_from_mclk_pin {
            ClockConfig::from_sclk(rate_hz, self.dac_bits)
        } else {
            rate_hz
                .checked_mul(256)
                .and_then(|mclk_hz| ClockConfig::from_mclk(mclk_hz, rate_hz))
        }
        .ok_or(Status::NOT_SUPPORTED)?;
        clock.invert_mclk = self.invert_mclk;
        clock.invert_sclk = self.invert_sclk;
        Ok(clock)
    }
}

impl<I: I2c> Es8311<I> {
    /// Reads the 16-bit chip ID (`CHIP_ID1` `0xFD` = `0x83`, `CHIP_ID2` `0xFE` = `0x11`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::CHIP_ID1, &mut buf)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Reads the silicon version register (`CHIP_VER`, `0xFF`).
    pub fn chip_version(&mut self) -> Result<u8> {
        self.read_reg(reg::CHIP_VER)
    }

    /// Non-destructively verifies that the device reports [`CHIP_ID`] (`0x8311`). Returns
    /// `NO_DEVICE` if the chip ID does not match.
    pub fn probe(&mut self) -> Result<()> {
        if self.chip_id()? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Issues the ES8311 soft-reset and CSM power-on sequence (`0x1F` -> 20 ms -> `0x00` -> `0x80`).
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::RESET, RESET_SOFT)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::RESET, 0x00)?;
        self.write_reg(reg::RESET, RESET_CSM_ON)
    }

    /// Probes the codec, runs [`soft_reset`](Self::soft_reset), programs clocks, I2S format,
    /// analog/DAC/ADC power-up registers, and initial DAC/ADC volume and mute states.
    ///
    /// Returns `NO_DEVICE` without writing any register if `chip_id()` does not equal `0x8311`.
    pub fn init<D: DelayNs>(&mut self, config: CodecConfig, delay: &mut D) -> Result<()> {
        if !config.clock.dividers.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe()?;
        self.soft_reset(delay)?;
        self.configure_clocks(config.clock)?;
        self.configure_i2s(
            config.format,
            config.dac_bits,
            config.adc_bits,
            config.master_mode,
        )?;

        // Power up analog circuitry, PGA/ADC modulator, DAC, HP drive, and bypass equalizers.
        self.write_reg(reg::SYSTEM_0D, 0x01)?;
        self.write_reg(reg::SYSTEM_0E, 0x02)?;
        self.write_reg(reg::SYSTEM_12, 0x00)?;
        self.write_reg(reg::SYSTEM_13, 0x10)?;
        self.write_reg(reg::ADC_1C, 0x6A)?;
        self.write_reg(reg::DAC_37, 0x08)?;

        self.set_dac_volume_raw(config.dac_volume)?;
        self.set_dac_mute(config.dac_muted)?;
        self.set_adc_volume_raw(config.adc_volume)?;
        self.set_adc_mute(config.adc_muted)
    }

    /// Programs clock source, polarity, and dividers (`CLK_MANAGER_01..=08`).
    pub fn configure_clocks(&mut self, clock: ClockConfig) -> Result<()> {
        let d = clock.dividers;
        if !d.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }

        let mut reg01 = CLK01_ENABLE_ALL;
        if !clock.mclk_from_mclk_pin {
            reg01 |= CLK01_MCLK_FROM_SCLK;
        }
        if clock.invert_mclk {
            reg01 |= CLK01_INVERT_MCLK;
        }
        self.write_reg(reg::CLK_MANAGER_01, reg01)?;

        let reg02 = (self.read_reg(reg::CLK_MANAGER_02)? & 0x07)
            | ((d.pre_div - 1) << 5)
            | (d.pre_multi << 3);
        self.write_reg(reg::CLK_MANAGER_02, reg02)?;

        self.write_reg(reg::CLK_MANAGER_03, (d.fs_mode << 6) | (d.adc_osr & 0x3F))?;
        self.write_reg(reg::CLK_MANAGER_04, d.dac_osr)?;
        self.write_reg(
            reg::CLK_MANAGER_05,
            ((d.adc_div - 1) << 4) | (d.dac_div - 1),
        )?;

        let mut reg06 = self.read_reg(reg::CLK_MANAGER_06)? & 0xC0;
        if clock.invert_sclk {
            reg06 |= CLK06_INVERT_SCLK;
        }
        let bclk_field = if d.bclk_div < 19 {
            d.bclk_div - 1
        } else {
            d.bclk_div
        };
        reg06 |= bclk_field & 0x1F;
        self.write_reg(reg::CLK_MANAGER_06, reg06)?;

        let reg07 = (self.read_reg(reg::CLK_MANAGER_07)? & 0xC0) | (d.lrck_h & 0x3F);
        self.write_reg(reg::CLK_MANAGER_07, reg07)?;
        self.write_reg(reg::CLK_MANAGER_08, d.lrck_l)?;
        self.mclk_from_mclk_pin = clock.mclk_from_mclk_pin;
        self.invert_mclk = clock.invert_mclk;
        self.invert_sclk = clock.invert_sclk;
        Ok(())
    }

    /// Programs serial digital port format, word lengths, and master/slave mode (`0x00`, `0x09`, `0x0A`).
    pub fn configure_i2s(
        &mut self,
        format: I2sFormat,
        dac_bits: WordLength,
        adc_bits: WordLength,
        master_mode: bool,
    ) -> Result<()> {
        let cur00 = self.read_reg(reg::RESET)?;
        let next00 = if master_mode {
            cur00 | RESET_MASTER_MODE
        } else {
            cur00 & !RESET_MASTER_MODE
        };
        self.write_reg(reg::RESET, next00)?;

        let reg09 = (dac_bits.code() << 2) | (format as u8);
        let reg0a = (adc_bits.code() << 2) | (format as u8);
        self.write_reg(reg::SDP_IN, reg09)?;
        self.write_reg(reg::SDP_OUT, reg0a)?;
        self.dac_bits = dac_bits;
        Ok(())
    }

    /// Configures analog vs PDM digital microphone input and PGA gain (`SYSTEM_14`, `0x14`).
    ///
    /// `pga_gain` is a 4-bit gain code (`0..=10`, 3 dB/step; values above `15` are refused).
    pub fn configure_mic(&mut self, digital_mic: bool, pga_gain: u8) -> Result<()> {
        if pga_gain > 0x0F {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut reg14 = 0x10 | pga_gain;
        if digital_mic {
            reg14 |= SYS14_DMIC_BIT;
        }
        self.write_reg(reg::SYSTEM_14, reg14)
    }

    /// Sets raw DAC digital volume register (`DAC_32`, `0x32`; `0xBF` = 0 dB, 0.5 dB/step).
    pub fn set_dac_volume_raw(&mut self, volume: u8) -> Result<()> {
        self.write_reg(reg::DAC_32, volume)
    }

    /// Reads raw DAC digital volume register (`DAC_32`, `0x32`).
    pub fn dac_volume_raw(&mut self) -> Result<u8> {
        self.read_reg(reg::DAC_32)
    }

    /// Mutes or unmutes the DAC playback path (`DAC_31` bits `[6:5]`).
    pub fn set_dac_mute(&mut self, mute: bool) -> Result<()> {
        let cur = self.read_reg(reg::DAC_31)?;
        let next = if mute {
            cur | DAC_MUTE_BITS
        } else {
            cur & !DAC_MUTE_BITS
        };
        self.write_reg(reg::DAC_31, next)
    }

    /// Sets raw ADC digital volume register (`ADC_17`, `0x17`; `0xBF` = 0 dB, 0.5 dB/step).
    pub fn set_adc_volume_raw(&mut self, volume: u8) -> Result<()> {
        self.write_reg(reg::ADC_17, volume)
    }

    /// Reads raw ADC digital volume register (`ADC_17`, `0x17`).
    pub fn adc_volume_raw(&mut self) -> Result<u8> {
        self.read_reg(reg::ADC_17)
    }

    /// Mutes or unmutes the ADC serial output (`SDP_OUT` `0x0A` bit 6).
    pub fn set_adc_mute(&mut self, mute: bool) -> Result<()> {
        let cur = self.read_reg(reg::SDP_OUT)?;
        let next = if mute {
            cur | SDP_MUTE_BIT
        } else {
            cur & !SDP_MUTE_BIT
        };
        self.write_reg(reg::SDP_OUT, next)
    }

    /// Reprograms the clock dividers for `rate_hz` using the configured fixed MCLK (if set via
    /// [`with_mclk_hz`](Self::with_mclk_hz) / [`set_mclk_hz`](Self::set_mclk_hz)), SCLK-derived
    /// clocks (if previously configured with [`ClockConfig::from_sclk`]), or `256 * rate_hz`.
    pub fn set_sample_rate_hz(&mut self, rate_hz: u32) -> Result<u32> {
        let clock = self.resolve_clock_for_rate(rate_hz)?;
        self.configure_clocks(clock)?;
        Ok(rate_hz)
    }

    /// Transitions the codec between [`PowerState::On`] and [`PowerState::Standby`] while
    /// preserving clock dividers, SDP format, and volume/mute registers.
    pub fn set_power_state(&mut self, state: PowerState) -> Result<()> {
        match state {
            PowerState::On => {
                let cur00 = self.read_reg(reg::RESET)?;
                self.write_reg(reg::RESET, cur00 | RESET_CSM_ON)?;
                let cur01 = self.read_reg(reg::CLK_MANAGER_01)?;
                self.write_reg(reg::CLK_MANAGER_01, cur01 | CLK01_ENABLE_ALL)?;
                self.write_reg(reg::SYSTEM_0D, 0x01)?;
                self.write_reg(reg::SYSTEM_0E, 0x02)?;
                self.write_reg(reg::SYSTEM_12, 0x00)?;
                self.write_reg(reg::SYSTEM_13, 0x10)
            }
            PowerState::Standby => {
                self.write_reg(reg::SYSTEM_12, 0x02)?;
                self.write_reg(reg::SYSTEM_13, 0x00)?;
                self.write_reg(reg::SYSTEM_0E, 0xFF)?;
                self.write_reg(reg::SYSTEM_0D, 0xFC)?;
                let cur01 = self.read_reg(reg::CLK_MANAGER_01)?;
                self.write_reg(reg::CLK_MANAGER_01, cur01 & !CLK01_ENABLE_ALL)?;
                let cur00 = self.read_reg(reg::RESET)?;
                self.write_reg(reg::RESET, cur00 & !RESET_CSM_ON)
            }
        }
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

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Es8311<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::CHIP_ID1, &mut buf).await?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Async twin of [`chip_version`](Self::chip_version).
    pub async fn chip_version_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::CHIP_VER).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.chip_id_async().await? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::RESET, RESET_SOFT).await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::RESET, 0x00).await?;
        self.write_reg_async(reg::RESET, RESET_CSM_ON).await
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: CodecConfig,
        delay: &mut D,
    ) -> Result<()> {
        if !config.clock.dividers.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.configure_clocks_async(config.clock).await?;
        self.configure_i2s_async(
            config.format,
            config.dac_bits,
            config.adc_bits,
            config.master_mode,
        )
        .await?;

        self.write_reg_async(reg::SYSTEM_0D, 0x01).await?;
        self.write_reg_async(reg::SYSTEM_0E, 0x02).await?;
        self.write_reg_async(reg::SYSTEM_12, 0x00).await?;
        self.write_reg_async(reg::SYSTEM_13, 0x10).await?;
        self.write_reg_async(reg::ADC_1C, 0x6A).await?;
        self.write_reg_async(reg::DAC_37, 0x08).await?;

        self.set_dac_volume_raw_async(config.dac_volume).await?;
        self.set_dac_mute_async(config.dac_muted).await?;
        self.set_adc_volume_raw_async(config.adc_volume).await?;
        self.set_adc_mute_async(config.adc_muted).await
    }

    /// Async twin of [`configure_clocks`](Self::configure_clocks).
    pub async fn configure_clocks_async(&mut self, clock: ClockConfig) -> Result<()> {
        let d = clock.dividers;
        if !d.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }

        let mut reg01 = CLK01_ENABLE_ALL;
        if !clock.mclk_from_mclk_pin {
            reg01 |= CLK01_MCLK_FROM_SCLK;
        }
        if clock.invert_mclk {
            reg01 |= CLK01_INVERT_MCLK;
        }
        self.write_reg_async(reg::CLK_MANAGER_01, reg01).await?;

        let reg02 = (self.read_reg_async(reg::CLK_MANAGER_02).await? & 0x07)
            | ((d.pre_div - 1) << 5)
            | (d.pre_multi << 3);
        self.write_reg_async(reg::CLK_MANAGER_02, reg02).await?;

        self.write_reg_async(reg::CLK_MANAGER_03, (d.fs_mode << 6) | (d.adc_osr & 0x3F))
            .await?;
        self.write_reg_async(reg::CLK_MANAGER_04, d.dac_osr).await?;
        self.write_reg_async(
            reg::CLK_MANAGER_05,
            ((d.adc_div - 1) << 4) | (d.dac_div - 1),
        )
        .await?;

        let mut reg06 = self.read_reg_async(reg::CLK_MANAGER_06).await? & 0xC0;
        if clock.invert_sclk {
            reg06 |= CLK06_INVERT_SCLK;
        }
        let bclk_field = if d.bclk_div < 19 {
            d.bclk_div - 1
        } else {
            d.bclk_div
        };
        reg06 |= bclk_field & 0x1F;
        self.write_reg_async(reg::CLK_MANAGER_06, reg06).await?;

        let reg07 = (self.read_reg_async(reg::CLK_MANAGER_07).await? & 0xC0) | (d.lrck_h & 0x3F);
        self.write_reg_async(reg::CLK_MANAGER_07, reg07).await?;
        self.write_reg_async(reg::CLK_MANAGER_08, d.lrck_l).await?;
        self.mclk_from_mclk_pin = clock.mclk_from_mclk_pin;
        self.invert_mclk = clock.invert_mclk;
        self.invert_sclk = clock.invert_sclk;
        Ok(())
    }

    /// Async twin of [`configure_i2s`](Self::configure_i2s).
    pub async fn configure_i2s_async(
        &mut self,
        format: I2sFormat,
        dac_bits: WordLength,
        adc_bits: WordLength,
        master_mode: bool,
    ) -> Result<()> {
        let cur00 = self.read_reg_async(reg::RESET).await?;
        let next00 = if master_mode {
            cur00 | RESET_MASTER_MODE
        } else {
            cur00 & !RESET_MASTER_MODE
        };
        self.write_reg_async(reg::RESET, next00).await?;

        let reg09 = (dac_bits.code() << 2) | (format as u8);
        let reg0a = (adc_bits.code() << 2) | (format as u8);
        self.write_reg_async(reg::SDP_IN, reg09).await?;
        self.write_reg_async(reg::SDP_OUT, reg0a).await?;
        self.dac_bits = dac_bits;
        Ok(())
    }

    /// Async twin of [`configure_mic`](Self::configure_mic).
    pub async fn configure_mic_async(&mut self, digital_mic: bool, pga_gain: u8) -> Result<()> {
        if pga_gain > 0x0F {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut reg14 = 0x10 | pga_gain;
        if digital_mic {
            reg14 |= SYS14_DMIC_BIT;
        }
        self.write_reg_async(reg::SYSTEM_14, reg14).await
    }

    /// Async twin of [`set_dac_volume_raw`](Self::set_dac_volume_raw).
    pub async fn set_dac_volume_raw_async(&mut self, volume: u8) -> Result<()> {
        self.write_reg_async(reg::DAC_32, volume).await
    }

    /// Async twin of [`dac_volume_raw`](Self::dac_volume_raw).
    pub async fn dac_volume_raw_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::DAC_32).await
    }

    /// Async twin of [`set_dac_mute`](Self::set_dac_mute).
    pub async fn set_dac_mute_async(&mut self, mute: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::DAC_31).await?;
        let next = if mute {
            cur | DAC_MUTE_BITS
        } else {
            cur & !DAC_MUTE_BITS
        };
        self.write_reg_async(reg::DAC_31, next).await
    }

    /// Async twin of [`set_adc_volume_raw`](Self::set_adc_volume_raw).
    pub async fn set_adc_volume_raw_async(&mut self, volume: u8) -> Result<()> {
        self.write_reg_async(reg::ADC_17, volume).await
    }

    /// Async twin of [`adc_volume_raw`](Self::adc_volume_raw).
    pub async fn adc_volume_raw_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::ADC_17).await
    }

    /// Async twin of [`set_adc_mute`](Self::set_adc_mute).
    pub async fn set_adc_mute_async(&mut self, mute: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::SDP_OUT).await?;
        let next = if mute {
            cur | SDP_MUTE_BIT
        } else {
            cur & !SDP_MUTE_BIT
        };
        self.write_reg_async(reg::SDP_OUT, next).await
    }

    /// Async twin of [`set_sample_rate_hz`](Self::set_sample_rate_hz).
    pub async fn set_sample_rate_hz_async(&mut self, rate_hz: u32) -> Result<u32> {
        let clock = self.resolve_clock_for_rate(rate_hz)?;
        self.configure_clocks_async(clock).await?;
        Ok(rate_hz)
    }

    /// Async twin of [`set_power_state`](Self::set_power_state).
    pub async fn set_power_state_async(&mut self, state: PowerState) -> Result<()> {
        match state {
            PowerState::On => {
                let cur00 = self.read_reg_async(reg::RESET).await?;
                self.write_reg_async(reg::RESET, cur00 | RESET_CSM_ON)
                    .await?;
                let cur01 = self.read_reg_async(reg::CLK_MANAGER_01).await?;
                self.write_reg_async(reg::CLK_MANAGER_01, cur01 | CLK01_ENABLE_ALL)
                    .await?;
                self.write_reg_async(reg::SYSTEM_0D, 0x01).await?;
                self.write_reg_async(reg::SYSTEM_0E, 0x02).await?;
                self.write_reg_async(reg::SYSTEM_12, 0x00).await?;
                self.write_reg_async(reg::SYSTEM_13, 0x10).await
            }
            PowerState::Standby => {
                self.write_reg_async(reg::SYSTEM_12, 0x02).await?;
                self.write_reg_async(reg::SYSTEM_13, 0x00).await?;
                self.write_reg_async(reg::SYSTEM_0E, 0xFF).await?;
                self.write_reg_async(reg::SYSTEM_0D, 0xFC).await?;
                let cur01 = self.read_reg_async(reg::CLK_MANAGER_01).await?;
                self.write_reg_async(reg::CLK_MANAGER_01, cur01 & !CLK01_ENABLE_ALL)
                    .await?;
                let cur00 = self.read_reg_async(reg::RESET).await?;
                self.write_reg_async(reg::RESET, cur00 & !RESET_CSM_ON)
                    .await
            }
        }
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

impl<I: I2c> AudioCodec for Es8311<I> {
    fn set_playback_volume_db_x10(&mut self, db_x10: i16) -> Result<i16> {
        let raw = db_x10_to_volume_raw(db_x10);
        self.set_dac_volume_raw(raw)?;
        Ok(volume_raw_to_db_x10(raw))
    }

    fn playback_volume_db_x10(&mut self) -> Result<i16> {
        Ok(volume_raw_to_db_x10(self.dac_volume_raw()?))
    }

    fn set_playback_mute(&mut self, muted: bool) -> Result<()> {
        self.set_dac_mute(muted)
    }

    fn set_capture_volume_db_x10(&mut self, db_x10: i16) -> Result<i16> {
        let raw = db_x10_to_volume_raw(db_x10);
        self.set_adc_volume_raw(raw)?;
        Ok(volume_raw_to_db_x10(raw))
    }

    fn capture_volume_db_x10(&mut self) -> Result<i16> {
        Ok(volume_raw_to_db_x10(self.adc_volume_raw()?))
    }

    fn set_capture_mute(&mut self, muted: bool) -> Result<()> {
        self.set_adc_mute(muted)
    }

    fn set_sample_rate_hz(&mut self, rate_hz: u32) -> Result<u32> {
        Es8311::set_sample_rate_hz(self, rate_hz)
    }

    fn set_power_state(&mut self, state: PowerState) -> Result<()> {
        Es8311::set_power_state(self, state)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncAudioCodec for Es8311<I> {
    async fn set_playback_volume_db_x10_async(&mut self, db_x10: i16) -> Result<i16> {
        let raw = db_x10_to_volume_raw(db_x10);
        self.set_dac_volume_raw_async(raw).await?;
        Ok(volume_raw_to_db_x10(raw))
    }

    async fn playback_volume_db_x10_async(&mut self) -> Result<i16> {
        Ok(volume_raw_to_db_x10(self.dac_volume_raw_async().await?))
    }

    async fn set_playback_mute_async(&mut self, muted: bool) -> Result<()> {
        self.set_dac_mute_async(muted).await
    }

    async fn set_capture_volume_db_x10_async(&mut self, db_x10: i16) -> Result<i16> {
        let raw = db_x10_to_volume_raw(db_x10);
        self.set_adc_volume_raw_async(raw).await?;
        Ok(volume_raw_to_db_x10(raw))
    }

    async fn capture_volume_db_x10_async(&mut self) -> Result<i16> {
        Ok(volume_raw_to_db_x10(self.adc_volume_raw_async().await?))
    }

    async fn set_capture_mute_async(&mut self, muted: bool) -> Result<()> {
        self.set_adc_mute_async(muted).await
    }

    async fn set_sample_rate_hz_async(&mut self, rate_hz: u32) -> Result<u32> {
        Es8311::set_sample_rate_hz_async(self, rate_hz).await
    }

    async fn set_power_state_async(&mut self, state: PowerState) -> Result<()> {
        Es8311::set_power_state_async(self, state).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}
