//! Generic, board-agnostic Microchip MCP4725 12-bit, single-channel I2C voltage-output DAC
//! driver with non-volatile EEPROM (`0x60..=0x67`).
//!
//! Status: `untested on board`.
//!
//! Supports 2-byte Fast Mode writes, 3-byte DAC register writes, 3-byte DAC + EEPROM writes with
//! ready polling, 5-byte status readback, power-down modes, and pure 32-bit integer millivolt
//! scaling with zero floating-point codegen, zero 64-bit divisions, and zero steady-state heap
//! allocations. Implements [`DacChannel`] and [`AsyncDacChannel`] using Fast Mode writes so
//! normal output updates cause zero EEPROM wear.
//!
//! I2C addressing (`0x60..=0x67`), Fast Mode Write packets, DAC and EEPROM write commands
//! (`0x40`, `0x60`), power-down encodings (`Normal`, `1 kOhm`, `100 kOhm`, `500 kOhm`), and
//! 5-byte readback layout follow the Microchip MCP4725 Datasheet (DS22039D, Sections 5–7).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_dac::AsyncDacChannel;
pub use lemnos_contract_dac::DacChannel;
pub use lemnos_core::{Result, Status};

/// Lowest valid 7-bit I2C address (`0x60`, A2..A0 = `000`).
pub const ADDR_MIN: u8 = 0x60;
/// Highest valid 7-bit I2C address (`0x67`, A2..A0 = `111`).
pub const ADDR_MAX: u8 = 0x67;
/// Default 7-bit I2C address (`0x60`).
pub const DEFAULT_ADDRESS: u8 = 0x60;
/// Maximum valid 12-bit DAC code (`4095`, `0x0FFF`).
pub const MAX_RAW: u16 = 4095;
/// Number of output channels on an MCP4725 (`1`).
pub const CHANNEL_COUNT: u8 = 1;

/// Maximum poll iterations in [`Mcp4725::write_eeprom_and_wait`] (60 x 1 ms > 50 ms max EEPROM write).
const MAX_EEPROM_POLL_MS: u32 = 60;

/// MCP4725 3-byte write command prefixes (`C2..C0` in bits 7..5, DS22039D Table 6-1).
pub mod cmd {
    /// Write DAC input register only (`C2=0, C1=1, C0=0`).
    pub const WRITE_DAC: u8 = 0x40;
    /// Write DAC input register and non-volatile EEPROM (`C2=0, C1=1, C0=1`).
    pub const WRITE_DAC_AND_EEPROM: u8 = 0x60;
}

/// Output power-down mode (`PD1..PD0`, DS22039D Section 5.2, Table 5-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PowerDown {
    /// Normal operation; output buffer is enabled.
    #[default]
    Normal = 0b00,
    /// Power-down with 1 kOhm resistor to ground.
    PullDown1k = 0b01,
    /// Power-down with 100 kOhm resistor to ground.
    PullDown100k = 0b10,
    /// Power-down with 500 kOhm resistor to ground.
    PullDown500k = 0b11,
}

impl PowerDown {
    /// Decodes the two power-down mode bits (`bits & 0x03`).
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0b00 => Self::Normal,
            0b01 => Self::PullDown1k,
            0b10 => Self::PullDown100k,
            _ => Self::PullDown500k,
        }
    }
}

/// Decoded 5-byte MCP4725 status readback (DS22039D Figure 6-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceStatus {
    /// `true` when EEPROM write is complete and ready (`buf[0]` bit 7, `RDY/BSY`).
    pub eeprom_ready: bool,
    /// Power-on reset status bit (`buf[0]` bit 6, `POR`).
    pub power_on_reset: bool,
    /// Active DAC register power-down mode (`buf[0]` bits 2..1).
    pub dac_power_down: PowerDown,
    /// Active 12-bit DAC register code (`0..=4095`).
    pub dac_raw: u16,
    /// Non-volatile EEPROM power-down mode (`buf[3]` bits 6..5).
    pub eeprom_power_down: PowerDown,
    /// Non-volatile 12-bit EEPROM DAC code (`0..=4095`).
    pub eeprom_raw: u16,
}

/// Decodes a 5-byte I2C status readback packet (DS22039D Figure 6-3).
pub const fn decode_status(buf: [u8; 5]) -> DeviceStatus {
    let eeprom_ready = (buf[0] & 0x80) != 0;
    let power_on_reset = (buf[0] & 0x40) != 0;
    let dac_power_down = PowerDown::from_bits((buf[0] >> 1) & 0x03);
    let dac_raw = ((buf[1] as u16) << 4) | ((buf[2] as u16) >> 4);
    let eeprom_power_down = PowerDown::from_bits((buf[3] >> 5) & 0x03);
    let eeprom_raw = (((buf[3] & 0x0F) as u16) << 8) | (buf[4] as u16);

    DeviceStatus {
        eeprom_ready,
        power_on_reset,
        dac_power_down,
        dac_raw,
        eeprom_power_down,
        eeprom_raw,
    }
}

/// Converts a desired output voltage in millivolts (`mv`) against reference `vref_mv` into a
/// rounded 12-bit DAC code (`0..=4095`) using pure 32-bit integer arithmetic.
///
/// Returns `Status::INVALID_ARGUMENT` if `vref_mv == 0`, `mv > vref_mv`, or intermediate
/// arithmetic would overflow `u32`.
pub const fn mv_to_raw(mv: u32, vref_mv: u32) -> Result<u16> {
    if vref_mv == 0 || mv > vref_mv {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(scaled) = mv.checked_mul(MAX_RAW as u32) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let Some(rounded) = scaled.checked_add(vref_mv / 2) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    Ok((rounded / vref_mv) as u16)
}

/// Converts a 12-bit DAC code (`0..=4095`) into a rounded output voltage in millivolts (`mV`)
/// for reference `vref_mv` using pure 32-bit integer arithmetic.
///
/// Returns `Status::INVALID_ARGUMENT` if `raw > 4095` or intermediate arithmetic would overflow
/// `u32`.
pub const fn raw_to_mv(raw: u16, vref_mv: u32) -> Result<u32> {
    if raw > MAX_RAW {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(scaled) = (raw as u32).checked_mul(vref_mv) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let Some(rounded) = scaled.checked_add(2_047) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    Ok(rounded / (MAX_RAW as u32))
}

/// Encodes a 2-byte Fast Mode Write packet (DS22039D Figure 6-1).
///
/// Layout: `[0, 0, PD1, PD0, D11..D8]`, `[D7..D0]`.
/// Returns `Status::INVALID_ARGUMENT` if `raw > 4095`.
pub const fn encode_fast_write(raw: u16, pd: PowerDown) -> Result<[u8; 2]> {
    if raw > MAX_RAW {
        return Err(Status::INVALID_ARGUMENT);
    }
    let b0 = ((pd as u8) << 4) | (((raw >> 8) & 0x0F) as u8);
    let b1 = (raw & 0xFF) as u8;
    Ok([b0, b1])
}

/// Encodes a 3-byte Write DAC Register (`0x40`) or Write DAC & EEPROM (`0x60`) packet
/// (DS22039D Figure 6-2).
///
/// Layout: `[C2, C1, C0, 0, 0, PD1, PD0, 0]`, `[D11..D4]`, `[D3..D0, 0, 0, 0, 0]`.
/// Returns `Status::INVALID_ARGUMENT` if `raw > 4095`.
pub const fn encode_reg_write(write_eeprom: bool, raw: u16, pd: PowerDown) -> Result<[u8; 3]> {
    if raw > MAX_RAW {
        return Err(Status::INVALID_ARGUMENT);
    }
    let prefix = if write_eeprom {
        cmd::WRITE_DAC_AND_EEPROM
    } else {
        cmd::WRITE_DAC
    };
    let b0 = prefix | ((pd as u8) << 1);
    let b1 = ((raw >> 4) & 0xFF) as u8;
    let b2 = ((raw & 0x0F) << 4) as u8;
    Ok([b0, b1, b2])
}

/// Generic Microchip MCP4725 12-bit single-channel I2C DAC driver.
#[derive(Debug)]
pub struct Mcp4725<I> {
    bus: I,
    address: u8,
}

impl<I> Mcp4725<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` (`0x60..=0x67`) without touching
    /// hardware.
    ///
    /// Returns `Status::INVALID_ARGUMENT` if `address` is outside `0x60..=0x67`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(ADDR_MIN..=ADDR_MAX).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self { bus, address })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x60`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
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

impl<I: I2c> Mcp4725<I> {
    /// Updates the DAC register and power-down mode using a 2-byte Fast Mode Write (no EEPROM write).
    pub fn write_fast(&mut self, raw: u16, pd: PowerDown) -> Result<()> {
        let pkt = encode_fast_write(raw, pd)?;
        self.bus.write(self.address, &pkt).map_err(i2c_status)
    }

    /// Updates the DAC register and power-down mode using a 3-byte `WRITE_DAC` (`0x40`) command.
    pub fn write_dac(&mut self, raw: u16, pd: PowerDown) -> Result<()> {
        let pkt = encode_reg_write(false, raw, pd)?;
        self.bus.write(self.address, &pkt).map_err(i2c_status)
    }

    /// Writes the DAC register and non-volatile EEPROM using a 3-byte `WRITE_DAC_AND_EEPROM`
    /// (`0x60`) command without waiting for the internal EEPROM write cycle to finish.
    pub fn write_eeprom(&mut self, raw: u16, pd: PowerDown) -> Result<()> {
        let pkt = encode_reg_write(true, raw, pd)?;
        self.bus.write(self.address, &pkt).map_err(i2c_status)
    }

    /// Writes the DAC register and EEPROM, then polls [`read_status`](Self::read_status) every
    /// 1 ms up to 60 ms until `eeprom_ready` is `true`, returning `Status::TIMED_OUT` otherwise.
    pub fn write_eeprom_and_wait<D: DelayNs>(
        &mut self,
        raw: u16,
        pd: PowerDown,
        delay: &mut D,
    ) -> Result<()> {
        self.write_eeprom(raw, pd)?;
        for _ in 0..MAX_EEPROM_POLL_MS {
            if self.read_status()?.eeprom_ready {
                return Ok(());
            }
            delay.delay_ms(1);
        }
        Err(Status::TIMED_OUT)
    }

    /// Sets the DAC output voltage to `mv` millivolts (referenced to `vref_mv`) using a Fast Mode
    /// Write in [`PowerDown::Normal`] mode.
    pub fn set_voltage_mv(&mut self, mv: u32, vref_mv: u32) -> Result<()> {
        let raw = mv_to_raw(mv, vref_mv)?;
        self.write_fast(raw, PowerDown::Normal)
    }

    /// Sets the DAC power-down mode with code `0` using a Fast Mode Write.
    pub fn power_down(&mut self, pd: PowerDown) -> Result<()> {
        self.write_fast(0, pd)
    }

    /// Reads the 5-byte device status, active DAC register, and stored EEPROM contents.
    pub fn read_status(&mut self) -> Result<DeviceStatus> {
        let mut buf = [0u8; 5];
        self.bus.read(self.address, &mut buf).map_err(i2c_status)?;
        Ok(decode_status(buf))
    }
}

impl<I: I2c> DacChannel for Mcp4725<I> {
    fn set_raw(&mut self, channel: u8, raw: u16) -> Result<()> {
        if channel != 0 || raw > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_fast(raw, PowerDown::Normal)
    }

    fn max_raw(&self) -> u16 {
        MAX_RAW
    }

    fn channel_count(&self) -> u8 {
        CHANNEL_COUNT
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Mcp4725<I> {
    /// Async twin of [`write_fast`](Self::write_fast).
    pub async fn write_fast_async(&mut self, raw: u16, pd: PowerDown) -> Result<()> {
        let pkt = encode_fast_write(raw, pd)?;
        self.bus.write(self.address, &pkt).await.map_err(i2c_status)
    }

    /// Async twin of [`write_dac`](Self::write_dac).
    pub async fn write_dac_async(&mut self, raw: u16, pd: PowerDown) -> Result<()> {
        let pkt = encode_reg_write(false, raw, pd)?;
        self.bus.write(self.address, &pkt).await.map_err(i2c_status)
    }

    /// Async twin of [`write_eeprom`](Self::write_eeprom).
    pub async fn write_eeprom_async(&mut self, raw: u16, pd: PowerDown) -> Result<()> {
        let pkt = encode_reg_write(true, raw, pd)?;
        self.bus.write(self.address, &pkt).await.map_err(i2c_status)
    }

    /// Async twin of [`write_eeprom_and_wait`](Self::write_eeprom_and_wait).
    pub async fn write_eeprom_and_wait_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        raw: u16,
        pd: PowerDown,
        delay: &mut D,
    ) -> Result<()> {
        self.write_eeprom_async(raw, pd).await?;
        for _ in 0..MAX_EEPROM_POLL_MS {
            if self.read_status_async().await?.eeprom_ready {
                return Ok(());
            }
            delay.delay_ms(1).await;
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`set_voltage_mv`](Self::set_voltage_mv).
    pub async fn set_voltage_mv_async(&mut self, mv: u32, vref_mv: u32) -> Result<()> {
        let raw = mv_to_raw(mv, vref_mv)?;
        self.write_fast_async(raw, PowerDown::Normal).await
    }

    /// Async twin of [`power_down`](Self::power_down).
    pub async fn power_down_async(&mut self, pd: PowerDown) -> Result<()> {
        self.write_fast_async(0, pd).await
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<DeviceStatus> {
        let mut buf = [0u8; 5];
        self.bus
            .read(self.address, &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(decode_status(buf))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncDacChannel for Mcp4725<I> {
    async fn set_raw_async(&mut self, channel: u8, raw: u16) -> Result<()> {
        if channel != 0 || raw > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_fast_async(raw, PowerDown::Normal).await
    }

    fn max_raw(&self) -> u16 {
        MAX_RAW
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
    fn power_down_from_bits_masks_low_two_bits() {
        assert_eq!(PowerDown::from_bits(0b00), PowerDown::Normal);
        assert_eq!(PowerDown::from_bits(0b01), PowerDown::PullDown1k);
        assert_eq!(PowerDown::from_bits(0b10), PowerDown::PullDown100k);
        assert_eq!(PowerDown::from_bits(0b11), PowerDown::PullDown500k);
        assert_eq!(PowerDown::from_bits(0xFC), PowerDown::Normal);
        assert_eq!(PowerDown::from_bits(0xFF), PowerDown::PullDown500k);
    }

    #[test]
    fn encode_fast_write_matches_ds22039d_fig_6_1() {
        assert_eq!(
            encode_fast_write(0x000, PowerDown::Normal),
            Ok([0x00, 0x00])
        );
        assert_eq!(
            encode_fast_write(0xFFF, PowerDown::Normal),
            Ok([0x0F, 0xFF])
        );
        assert_eq!(
            encode_fast_write(0xABC, PowerDown::PullDown100k),
            Ok([0x2A, 0xBC])
        );
        assert_eq!(
            encode_fast_write(0x000, PowerDown::PullDown500k),
            Ok([0x30, 0x00])
        );
        assert_eq!(
            encode_fast_write(4096, PowerDown::Normal),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn encode_reg_write_matches_ds22039d_fig_6_2() {
        assert_eq!(
            encode_reg_write(false, 0xABC, PowerDown::PullDown1k),
            Ok([0x42, 0xAB, 0xC0])
        );
        assert_eq!(
            encode_reg_write(true, 0x123, PowerDown::PullDown500k),
            Ok([0x66, 0x12, 0x30])
        );
        assert_eq!(
            encode_reg_write(false, 0xFFF, PowerDown::Normal),
            Ok([0x40, 0xFF, 0xF0])
        );
        assert_eq!(
            encode_reg_write(true, 4096, PowerDown::Normal),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn decode_status_matches_ds22039d_fig_6_3() {
        // buf[0]: RDY=1 (bit 7), POR=1 (bit 6), PD=10 (bits 2..1) -> 0xC4
        // dac_raw = 0xABC -> buf[1] = 0xAB, buf[2] = 0xC0
        // eeprom_pd = 01 (bits 6..5 -> 0x20), eeprom_raw = 0x567 -> buf[3] = 0x25, buf[4] = 0x67
        let status = decode_status([0xC4, 0xAB, 0xC0, 0x25, 0x67]);
        assert_eq!(
            status,
            DeviceStatus {
                eeprom_ready: true,
                power_on_reset: true,
                dac_power_down: PowerDown::PullDown100k,
                dac_raw: 0xABC,
                eeprom_power_down: PowerDown::PullDown1k,
                eeprom_raw: 0x567,
            }
        );

        // Busy (RDY=0), POR=0, dac PD=11 (0x06), dac_raw=0x001, eeprom PD=11 (0x60), eeprom_raw=0xFFF
        let busy = decode_status([0x06, 0x00, 0x10, 0x6F, 0xFF]);
        assert_eq!(
            busy,
            DeviceStatus {
                eeprom_ready: false,
                power_on_reset: false,
                dac_power_down: PowerDown::PullDown500k,
                dac_raw: 0x001,
                eeprom_power_down: PowerDown::PullDown500k,
                eeprom_raw: 0xFFF,
            }
        );
    }

    #[test]
    fn voltage_conversion_rounding_and_error_guards() {
        assert_eq!(mv_to_raw(0, 3_300), Ok(0));
        assert_eq!(mv_to_raw(3_300, 3_300), Ok(4095));
        assert_eq!(mv_to_raw(1_650, 3_300), Ok(2048));
        assert_eq!(mv_to_raw(2_500, 5_000), Ok(2048));
        assert_eq!(mv_to_raw(1_000, 0), Err(Status::INVALID_ARGUMENT));
        assert_eq!(mv_to_raw(3_301, 3_300), Err(Status::INVALID_ARGUMENT));
        assert_eq!(
            mv_to_raw(2_000_000, 2_000_000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            mv_to_raw(1_048_832, u32::MAX),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(raw_to_mv(0, 3_300), Ok(0));
        assert_eq!(raw_to_mv(4095, 3_300), Ok(3_300));
        assert_eq!(raw_to_mv(2048, 3_300), Ok(1_650));
        assert_eq!(raw_to_mv(2048, 5_000), Ok(2_501));
        assert_eq!(raw_to_mv(4096, 3_300), Err(Status::INVALID_ARGUMENT));
        assert_eq!(raw_to_mv(4095, u32::MAX), Err(Status::INVALID_ARGUMENT));
        assert_eq!(raw_to_mv(1, u32::MAX), Err(Status::INVALID_ARGUMENT));
    }
}
