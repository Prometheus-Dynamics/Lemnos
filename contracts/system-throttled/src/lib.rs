//! The `system.throttled/1` contract: firmware supply and thermal throttling state.
//!
//! A reader asks the firmware for its throttled word without clearing the sticky "occurred since
//! boot" bits (on the reference board's property mailbox, tag `0x00030046` with request value `0`,
//! unlike the kernel's hwmon driver which sends `0xffff` and clears them). A reader through this
//! contract never clears sticky bits.

#![no_std]

use lemnos_core::{Decode, Encode, Result, contract};

/// Bit 0: supply is under voltage now.
pub const BIT_UNDER_VOLTAGE_NOW: u32 = 1 << 0;
/// Bit 1: processor frequency is capped now.
pub const BIT_FREQUENCY_CAPPED_NOW: u32 = 1 << 1;
/// Bit 2: currently throttled.
pub const BIT_THROTTLED_NOW: u32 = 1 << 2;
/// Bit 3: soft temperature limit active now.
pub const BIT_SOFT_TEMPERATURE_LIMIT_NOW: u32 = 1 << 3;
/// Bit 16: under-voltage has occurred since boot (sticky).
pub const BIT_UNDER_VOLTAGE_OCCURRED: u32 = 1 << 16;
/// Bit 17: processor frequency capping has occurred since boot (sticky).
pub const BIT_FREQUENCY_CAPPED_OCCURRED: u32 = 1 << 17;
/// Bit 18: throttling has occurred since boot (sticky).
pub const BIT_THROTTLED_OCCURRED: u32 = 1 << 18;
/// Bit 19: soft temperature limit has occurred since boot (sticky).
pub const BIT_SOFT_TEMPERATURE_LIMIT_OCCURRED: u32 = 1 << 19;

/// Firmware throttled word and its named flags, now and since boot.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ThrottledState {
    /// Raw 32-bit firmware throttled word.
    pub raw: u32,
    /// Supply is under voltage now (bit 0).
    pub under_voltage_now: bool,
    /// Processor frequency is capped now (bit 1).
    pub frequency_capped_now: bool,
    /// Currently throttled (bit 2).
    pub throttled_now: bool,
    /// Soft temperature limit is active now (bit 3).
    pub soft_temperature_limit_now: bool,
    /// Under-voltage has occurred since boot (bit 16, sticky).
    pub under_voltage_occurred: bool,
    /// Processor frequency capping has occurred since boot (bit 17, sticky).
    pub frequency_capped_occurred: bool,
    /// Throttling has occurred since boot (bit 18, sticky).
    pub throttled_occurred: bool,
    /// Soft temperature limit has occurred since boot (bit 19, sticky).
    pub soft_temperature_limit_occurred: bool,
}

impl ThrottledState {
    /// Decodes a raw firmware throttled word into named flags.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self {
            raw,
            under_voltage_now: raw & BIT_UNDER_VOLTAGE_NOW != 0,
            frequency_capped_now: raw & BIT_FREQUENCY_CAPPED_NOW != 0,
            throttled_now: raw & BIT_THROTTLED_NOW != 0,
            soft_temperature_limit_now: raw & BIT_SOFT_TEMPERATURE_LIMIT_NOW != 0,
            under_voltage_occurred: raw & BIT_UNDER_VOLTAGE_OCCURRED != 0,
            frequency_capped_occurred: raw & BIT_FREQUENCY_CAPPED_OCCURRED != 0,
            throttled_occurred: raw & BIT_THROTTLED_OCCURRED != 0,
            soft_temperature_limit_occurred: raw & BIT_SOFT_TEMPERATURE_LIMIT_OCCURRED != 0,
        }
    }
}

#[contract("system.throttled", version = 1, kind = "system")]
pub trait SystemThrottled {
    /// Reads the firmware's current and sticky throttled state. Never clears sticky bits.
    #[method(1, reading = number)]
    #[reads]
    fn read(&mut self) -> Result<ThrottledState>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_raw_decodes_now_and_sticky_bits() {
        assert_eq!(ThrottledState::from_raw(0), ThrottledState::default());

        let uv = ThrottledState::from_raw(0x5_0005);
        assert_eq!(uv.raw, 0x5_0005);
        assert!(uv.under_voltage_now);
        assert!(!uv.frequency_capped_now);
        assert!(uv.throttled_now);
        assert!(!uv.soft_temperature_limit_now);
        assert!(uv.under_voltage_occurred);
        assert!(!uv.frequency_capped_occurred);
        assert!(uv.throttled_occurred);
        assert!(!uv.soft_temperature_limit_occurred);

        let thermal = ThrottledState::from_raw(0xa_000a);
        assert!(!thermal.under_voltage_now);
        assert!(thermal.frequency_capped_now);
        assert!(!thermal.throttled_now);
        assert!(thermal.soft_temperature_limit_now);
        assert!(!thermal.under_voltage_occurred);
        assert!(thermal.frequency_capped_occurred);
        assert!(!thermal.throttled_occurred);
        assert!(thermal.soft_temperature_limit_occurred);
    }
}
