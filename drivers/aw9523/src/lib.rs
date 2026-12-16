//! Generic, board-agnostic Awinic AW9523B (`0x58..=0x5B`) 16-bit I2C GPIO expander and
//! constant-current LED driver over `embedded-hal` (and opt-in `embedded-hal-async` under
//! `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Register map, chip ID (`0x23`), `GCR` push-pull / current-range bits, non-contiguous
//! LED dimming register mapping (`0x20..=0x2F`), and soft reset (`0x7F`) follow the Awinic
//! AW9523B Datasheet (Table 3).
//!
//! Port 0 maps to pins `0..=7` (low byte) and Port 1 maps to pins `8..=15` (high byte).
//! Each register is accessed individually over I2C because AW9523B does not auto-increment
//! register addresses across ports.
//!
//! Implements [`IoExpander`] (and [`AsyncIoExpander`] under `feature = "async"`), translating
//! between the contract's `1 = output` direction mask and the hardware's `1 = input`
//! `CONFIG_P0`/`CONFIG_P1` registers.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_io_expander::AsyncIoExpander;
pub use lemnos_contract_io_expander::{IoExpander, PinDirection};
pub use lemnos_core::{Result, Status};

/// Base 7-bit I2C address of AW9523B (`AD1=0, AD0=0`).
pub const BASE_ADDRESS: u8 = 0x58;
/// Highest 7-bit I2C address of AW9523B (`AD1=1, AD0=1`).
pub const MAX_ADDRESS: u8 = 0x5B;
/// Default 7-bit I2C address ([`BASE_ADDRESS`] = `0x58`).
pub const DEFAULT_ADDRESS: u8 = 0x58;
/// Number of GPIO / LED pins (`P0_0..=P0_7` as `0..=7`, `P1_0..=P1_7` as `8..=15`).
pub const PIN_COUNT: u8 = 16;
/// Fixed device identifier read from [`reg::ID`] (`0x10`).
pub const CHIP_ID: u8 = 0x23;

/// Returns `true` when `addr` is in the valid 7-bit AW9523B range (`0x58..=0x5B`).
pub const fn is_valid_address(addr: u8) -> bool {
    addr >= BASE_ADDRESS && addr <= MAX_ADDRESS
}

/// Awinic AW9523B register addresses and bit masks (Awinic AW9523B Datasheet, Table 3).
pub mod reg {
    /// Port 0 sampled input register (`P0_0..=P0_7`).
    pub const INPUT_P0: u8 = 0x00;
    /// Port 1 sampled input register (`P1_0..=P1_7`).
    pub const INPUT_P1: u8 = 0x01;
    /// Port 0 output register (`P0_0..=P0_7`).
    pub const OUTPUT_P0: u8 = 0x02;
    /// Port 1 output register (`P1_0..=P1_7`).
    pub const OUTPUT_P1: u8 = 0x03;
    /// Port 0 direction register (`1` = input, `0` = output).
    pub const CONFIG_P0: u8 = 0x04;
    /// Port 1 direction register (`1` = input, `0` = output).
    pub const CONFIG_P1: u8 = 0x05;
    /// Port 0 interrupt mask register (`0` = enabled, `1` = disabled).
    pub const INT_P0: u8 = 0x06;
    /// Port 1 interrupt mask register (`0` = enabled, `1` = disabled).
    pub const INT_P1: u8 = 0x07;
    /// Chip ID register (reads [`crate::CHIP_ID`] = `0x23`).
    pub const ID: u8 = 0x10;
    /// Global control register (`bit 4` = `P0MOD`, `bits [1:0]` = `ISEL`).
    pub const GCR: u8 = 0x11;
    /// Port 0 pin mode register (`0` = LED constant-current mode, `1` = GPIO mode).
    pub const LED_MODE_P0: u8 = 0x12;
    /// Port 1 pin mode register (`0` = LED constant-current mode, `1` = GPIO mode).
    pub const LED_MODE_P1: u8 = 0x13;
    /// Base address of the 16 LED dimming registers (`0x20..=0x2F`).
    pub const DIM_BASE: u8 = 0x20;
    /// Software reset register (write `0x00` to trigger reset).
    pub const SOFT_RESET: u8 = 0x7F;

    /// `GCR.P0MOD` (bit 4): `0` = Port 0 open-drain, `1` = Port 0 push-pull.
    pub const GCR_P0_PUSH_PULL: u8 = 0x10;
}

/// Maps logical `pin` (`0..=15`) to its AW9523B LED dimming register (`0x20..=0x2F`).
///
/// The dimming registers are non-contiguous across ports (Awinic AW9523B Datasheet, Table 3):
/// - `0..=7` (`P0_0..=P0_7`) -> `0x24..=0x2B`
/// - `8..=11` (`P1_0..=P1_3`) -> `0x20..=0x23`
/// - `12..=15` (`P1_4..=P1_7`) -> `0x2C..=0x2F`
///
/// Returns `None` when `pin >= 16`.
pub const fn pin_to_dim_reg(pin: u8) -> Option<u8> {
    match pin {
        0..=7 => Some(0x24 + pin),
        8..=11 => Some(0x20 + (pin - 8)),
        12..=15 => Some(0x2C + (pin - 12)),
        _ => None,
    }
}

/// Port 0 GPIO output driver mode (`GCR.P0MOD`, bit 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Port0Mode {
    /// Open-drain output on Port 0 (`GCR.P0MOD = 0`; hardware reset state).
    OpenDrain,
    /// Push-pull output on Port 0 (`GCR.P0MOD = 1`).
    PushPull,
}

/// Maximum constant-current LED drive range (`GCR.ISEL`, bits `[1:0]`).
///
/// Full-scale current (`IMAX`) is 37 mA (Awinic AW9523B Datasheet, Table 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CurrentRange {
    /// `4/4` of `IMAX` (37,000 uA; `ISEL = 0b00`).
    Full = 0x00,
    /// `3/4` of `IMAX` (27,750 uA; `ISEL = 0b01`).
    ThreeQuarters = 0x01,
    /// `2/4` of `IMAX` (18,500 uA; `ISEL = 0b10`).
    Half = 0x02,
    /// `1/4` of `IMAX` (9,250 uA; `ISEL = 0b11`).
    Quarter = 0x03,
}

impl CurrentRange {
    /// Encodes `ISEL` bits `[1:0]` for [`reg::GCR`].
    pub const fn gcr_bits(self) -> u8 {
        self as u8
    }

    /// Maximum LED sink current in microamperes for this range.
    pub const fn max_current_ua(self) -> u32 {
        match self {
            Self::Full => 37_000,
            Self::ThreeQuarters => 27_750,
            Self::Half => 18_500,
            Self::Quarter => 9_250,
        }
    }
}

/// Per-pin function mode in `LED_MODE_P0`/`LED_MODE_P1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinMode {
    /// Digital GPIO mode (`LED_MODE` bit = `1`).
    Gpio,
    /// Constant-current LED dimming mode (`LED_MODE` bit = `0`).
    Led,
}

/// Configuration for the AW9523B Global Control Register ([`reg::GCR`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalConfig {
    /// Port 0 output driver mode (`GCR.P0MOD`).
    pub port0_mode: Port0Mode,
    /// Constant-current LED range (`GCR.ISEL`).
    pub current_range: CurrentRange,
}

impl GlobalConfig {
    /// Creates the default configuration: Port 0 push-pull and full 37 mA LED current range.
    pub const fn new() -> Self {
        Self {
            port0_mode: Port0Mode::PushPull,
            current_range: CurrentRange::Full,
        }
    }

    /// Sets `port0_mode` (`GCR.P0MOD`).
    pub const fn with_port0_mode(mut self, mode: Port0Mode) -> Self {
        self.port0_mode = mode;
        self
    }

    /// Sets `current_range` (`GCR.ISEL`).
    pub const fn with_current_range(mut self, range: CurrentRange) -> Self {
        self.current_range = range;
        self
    }

    /// Encodes the [`reg::GCR`] register byte.
    pub const fn encode_gcr(self) -> u8 {
        let p0 = match self.port0_mode {
            Port0Mode::OpenDrain => 0x00,
            Port0Mode::PushPull => reg::GCR_P0_PUSH_PULL,
        };
        p0 | self.current_range.gcr_bits()
    }
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Generic Awinic AW9523B 16-bit I2C GPIO expander and LED driver.
#[derive(Debug)]
pub struct Aw9523<I> {
    bus: I,
    address: u8,
    /// Shadow of `CONFIG_P0`/`CONFIG_P1` (`1` = input, `0` = output; reset `0xFFFF`).
    config: u16,
    /// Shadow of `OUTPUT_P0`/`OUTPUT_P1` (reset `0x0000`).
    output: u16,
    /// Shadow of `LED_MODE_P0`/`LED_MODE_P1` (`1` = GPIO, `0` = LED; reset `0xFFFF`).
    led_mode: u16,
    /// Shadow of `INT_P0`/`INT_P1` (`0` = enabled, `1` = disabled; reset `0xFFFF`).
    int_mask: u16,
    /// Shadow of `GCR` (reset `0x00`).
    gcr: u8,
}

impl<I> Aw9523<I> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x58..=0x5B`) with power-on shadow
    /// defaults, without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x58..=0x5B`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            config: 0xFFFF,
            output: 0x0000,
            led_mode: 0xFFFF,
            int_mask: 0xFFFF,
            gcr: 0x00,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x58`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: 0xFFFF,
            output: 0x0000,
            led_mode: 0xFFFF,
            int_mask: 0xFFFF,
            gcr: 0x00,
        }
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Shadow of `OUTPUT_P0`/`OUTPUT_P1`.
    pub const fn output_shadow(&self) -> u16 {
        self.output
    }

    /// Shadow of `CONFIG_P0`/`CONFIG_P1` (`1` = input, `0` = output).
    pub const fn config_shadow(&self) -> u16 {
        self.config
    }

    /// Shadow of `LED_MODE_P0`/`LED_MODE_P1` (`1` = GPIO, `0` = LED).
    pub const fn led_mode_shadow(&self) -> u16 {
        self.led_mode
    }

    /// Shadow of `INT_P0`/`INT_P1` (`0` = enabled, `1` = disabled).
    pub const fn int_mask_shadow(&self) -> u16 {
        self.int_mask
    }

    /// Shadow of `GCR`.
    pub const fn gcr_shadow(&self) -> u8 {
        self.gcr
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

    const fn validate_pin(pin: u8) -> Result<u16> {
        if pin >= PIN_COUNT {
            Err(Status::INVALID_ARGUMENT)
        } else {
            Ok(1u16 << pin)
        }
    }

    const fn port_register(pin: u8, reg_p0: u8, reg_p1: u8) -> (u8, u8) {
        if pin < 8 {
            (reg_p0, pin)
        } else {
            (reg_p1, pin - 8)
        }
    }

    const fn port_byte(value: u16, pin: u8) -> u8 {
        if pin < 8 {
            value as u8
        } else {
            (value >> 8) as u8
        }
    }

    fn reset_shadows(&mut self) {
        self.config = 0xFFFF;
        self.output = 0x0000;
        self.led_mode = 0xFFFF;
        self.int_mask = 0xFFFF;
        self.gcr = 0x00;
    }
}

impl<I: I2c> Aw9523<I> {
    /// Reads the chip ID register ([`reg::ID`]).
    pub fn read_chip_id(&mut self) -> Result<u8> {
        self.read_reg(reg::ID)
    }

    /// Probes the device by reading [`reg::ID`] and verifying it equals [`CHIP_ID`] (`0x23`).
    ///
    /// Returns `Err(Status::NO_DEVICE)` if the chip ID does not match.
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`0x00` to [`reg::SOFT_RESET`]) and resets all shadow registers
    /// to power-on defaults.
    pub fn soft_reset(&mut self) -> Result<()> {
        self.write_reg(reg::SOFT_RESET, 0x00)?;
        self.reset_shadows();
        Ok(())
    }

    /// Probes the chip and performs glitch-free GPIO initialization.
    ///
    /// Order:
    /// 1. Probe [`reg::ID`] (`0x23`).
    /// 2. Write `cfg` to [`reg::GCR`].
    /// 3. Set all 16 pins to GPIO mode (`LED_MODE_P0/P1 = 0xFFFF`).
    /// 4. Write `initial_outputs` to `OUTPUT_P0/P1` before enabling outputs.
    /// 5. Write `!output_mask` to `CONFIG_P0/P1`.
    pub fn init(
        &mut self,
        cfg: GlobalConfig,
        output_mask: u16,
        initial_outputs: u16,
    ) -> Result<()> {
        let _ = self.probe()?;
        self.set_global_config(cfg)?;
        self.set_led_mode_mask(0x0000)?;
        self.write_port(initial_outputs)?;
        self.set_port_direction(output_mask)
    }

    /// Writes `cfg` to [`reg::GCR`]. Leaves the shadow unchanged on bus error.
    pub fn set_global_config(&mut self, cfg: GlobalConfig) -> Result<()> {
        let encoded = cfg.encode_gcr();
        self.write_reg(reg::GCR, encoded)?;
        self.gcr = encoded;
        Ok(())
    }

    /// Configures a single `pin` (`0..=15`) as GPIO or constant-current LED output.
    ///
    /// Writes only the touched port register (`LED_MODE_P0` or `LED_MODE_P1`) and leaves the
    /// shadow unchanged on bus error.
    pub fn set_pin_mode(&mut self, pin: u8, mode: PinMode) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = match mode {
            PinMode::Gpio => self.led_mode | bit,
            PinMode::Led => self.led_mode & !bit,
        };
        let (register, _) = Self::port_register(pin, reg::LED_MODE_P0, reg::LED_MODE_P1);
        self.write_reg(register, Self::port_byte(next, pin))?;
        self.led_mode = next;
        Ok(())
    }

    /// Selects LED constant-current mode for pins where `led_mask` has bit `n = 1`
    /// (`0` = GPIO mode).
    ///
    /// Writes `!led_mask` to `LED_MODE_P0`/`LED_MODE_P1` and leaves the shadow unchanged on
    /// bus error.
    pub fn set_led_mode_mask(&mut self, led_mask: u16) -> Result<()> {
        let next = !led_mask;
        self.write_port_pair(reg::LED_MODE_P0, reg::LED_MODE_P1, next)?;
        self.led_mode = next;
        Ok(())
    }

    /// Sets the 8-bit constant-current dimming level (`0..=255`) for `pin` (`0..=15`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `pin >= 16`.
    pub fn set_led_dim(&mut self, pin: u8, level: u8) -> Result<()> {
        let register = pin_to_dim_reg(pin).ok_or(Status::INVALID_ARGUMENT)?;
        self.write_reg(register, level)
    }

    /// Sets dimming levels for all 16 pins (`0..=15`) using [`pin_to_dim_reg`].
    pub fn set_all_led_dim(&mut self, levels: &[u8; 16]) -> Result<()> {
        let mut pin = 0u8;
        while pin < PIN_COUNT {
            self.set_led_dim(pin, levels[pin as usize])?;
            pin += 1;
        }
        Ok(())
    }

    /// Configures a single `pin` (`0..=15`) as input or output.
    ///
    /// Writes only `CONFIG_P0` or `CONFIG_P1` and leaves the shadow unchanged on bus error.
    pub fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = match dir {
            PinDirection::Input => self.config | bit,
            PinDirection::Output => self.config & !bit,
        };
        let (register, _) = Self::port_register(pin, reg::CONFIG_P0, reg::CONFIG_P1);
        self.write_reg(register, Self::port_byte(next, pin))?;
        self.config = next;
        Ok(())
    }

    /// Sets all 16 pin directions (`bit n = 1` output, `bit n = 0` input).
    ///
    /// Writes `!output_mask` to `CONFIG_P0`/`CONFIG_P1` and leaves the shadow unchanged on bus
    /// error.
    pub fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        let next = !output_mask;
        self.write_port_pair(reg::CONFIG_P0, reg::CONFIG_P1, next)?;
        self.config = next;
        Ok(())
    }

    /// Drives a single `pin` (`0..=15`) high (`true`) or low (`false`).
    ///
    /// Writes only `OUTPUT_P0` or `OUTPUT_P1` and leaves the shadow unchanged on bus error.
    pub fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = if high {
            self.output | bit
        } else {
            self.output & !bit
        };
        let (register, _) = Self::port_register(pin, reg::OUTPUT_P0, reg::OUTPUT_P1);
        self.write_reg(register, Self::port_byte(next, pin))?;
        self.output = next;
        Ok(())
    }

    /// Writes all 16 output bits (`OUTPUT_P0`/`OUTPUT_P1`). Leaves the shadow unchanged on
    /// bus error.
    pub fn write_port(&mut self, mask: u16) -> Result<()> {
        self.write_port_pair(reg::OUTPUT_P0, reg::OUTPUT_P1, mask)?;
        self.output = mask;
        Ok(())
    }

    /// Atomically updates only the output bits selected by `mask` to `values`.
    ///
    /// Writes only the port register(s) whose byte changed. Performs zero bus transfers when
    /// no bit changes. Leaves the shadow unchanged on bus error.
    pub fn write_masked(&mut self, mask: u16, values: u16) -> Result<()> {
        let next = (self.output & !mask) | (values & mask);
        let [old_p0, old_p1] = self.output.to_le_bytes();
        let [new_p0, new_p1] = next.to_le_bytes();
        if new_p0 != old_p0 {
            self.write_reg(reg::OUTPUT_P0, new_p0)?;
        }
        if new_p1 != old_p1 {
            self.write_reg(reg::OUTPUT_P1, new_p1)?;
        }
        self.output = next;
        Ok(())
    }

    /// Reads all 16 sampled input pins from `INPUT_P0` and `INPUT_P1`.
    pub fn read_port(&mut self) -> Result<u16> {
        let p0 = self.read_reg(reg::INPUT_P0)?;
        let p1 = self.read_reg(reg::INPUT_P1)?;
        Ok(u16::from_le_bytes([p0, p1]))
    }

    /// Reads a single sampled input `pin` (`0..=15`) from `INPUT_P0` or `INPUT_P1`.
    pub fn read_pin(&mut self, pin: u8) -> Result<bool> {
        let _ = Self::validate_pin(pin)?;
        let (register, shift) = Self::port_register(pin, reg::INPUT_P0, reg::INPUT_P1);
        let byte = self.read_reg(register)?;
        Ok((byte & (1u8 << shift)) != 0)
    }

    /// Reads `INPUT_P0`/`INPUT_P1` and returns the sampled bits masked by `mask`.
    pub fn read_masked(&mut self, mask: u16) -> Result<u16> {
        Ok(self.read_port()? & mask)
    }

    /// Enables interrupts for pins where `enable_mask` has bit `n = 1`.
    ///
    /// Writes `!enable_mask` to `INT_P0`/`INT_P1` (`0` = enabled, `1` = disabled) and leaves
    /// the shadow unchanged on bus error.
    pub fn set_interrupt_enable_mask(&mut self, enable_mask: u16) -> Result<()> {
        let next = !enable_mask;
        self.write_port_pair(reg::INT_P0, reg::INT_P1, next)?;
        self.int_mask = next;
        Ok(())
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut byte)
            .map_err(i2c_status)?;
        Ok(byte[0])
    }

    /// Writes one 8-bit register.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    fn write_port_pair(&mut self, reg_p0: u8, reg_p1: u8, value: u16) -> Result<()> {
        let [p0, p1] = value.to_le_bytes();
        self.write_reg(reg_p0, p0)?;
        self.write_reg(reg_p1, p1)
    }
}

impl<I: I2c> IoExpander for Aw9523<I> {
    fn pin_count(&self) -> u8 {
        PIN_COUNT
    }

    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Aw9523::set_pin_direction(self, pin, dir)
    }

    fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        Aw9523::set_port_direction(self, output_mask)
    }

    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        Aw9523::write_pin(self, pin, high)
    }

    fn read_pin(&mut self, pin: u8) -> Result<bool> {
        Aw9523::read_pin(self, pin)
    }

    fn write_port(&mut self, mask: u16) -> Result<()> {
        Aw9523::write_port(self, mask)
    }

    fn read_port(&mut self) -> Result<u16> {
        Aw9523::read_port(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Aw9523<I> {
    /// Async twin of [`read_chip_id`](Self::read_chip_id).
    pub async fn read_chip_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::ID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SOFT_RESET, 0x00).await?;
        self.reset_shadows();
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(
        &mut self,
        cfg: GlobalConfig,
        output_mask: u16,
        initial_outputs: u16,
    ) -> Result<()> {
        let _ = self.probe_async().await?;
        self.set_global_config_async(cfg).await?;
        self.set_led_mode_mask_async(0x0000).await?;
        self.write_port_async(initial_outputs).await?;
        self.set_port_direction_async(output_mask).await
    }

    /// Async twin of [`set_global_config`](Self::set_global_config).
    pub async fn set_global_config_async(&mut self, cfg: GlobalConfig) -> Result<()> {
        let encoded = cfg.encode_gcr();
        self.write_reg_async(reg::GCR, encoded).await?;
        self.gcr = encoded;
        Ok(())
    }

    /// Async twin of [`set_pin_mode`](Self::set_pin_mode).
    pub async fn set_pin_mode_async(&mut self, pin: u8, mode: PinMode) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = match mode {
            PinMode::Gpio => self.led_mode | bit,
            PinMode::Led => self.led_mode & !bit,
        };
        let (register, _) = Self::port_register(pin, reg::LED_MODE_P0, reg::LED_MODE_P1);
        self.write_reg_async(register, Self::port_byte(next, pin))
            .await?;
        self.led_mode = next;
        Ok(())
    }

    /// Async twin of [`set_led_mode_mask`](Self::set_led_mode_mask).
    pub async fn set_led_mode_mask_async(&mut self, led_mask: u16) -> Result<()> {
        let next = !led_mask;
        self.write_port_pair_async(reg::LED_MODE_P0, reg::LED_MODE_P1, next)
            .await?;
        self.led_mode = next;
        Ok(())
    }

    /// Async twin of [`set_led_dim`](Self::set_led_dim).
    pub async fn set_led_dim_async(&mut self, pin: u8, level: u8) -> Result<()> {
        let register = pin_to_dim_reg(pin).ok_or(Status::INVALID_ARGUMENT)?;
        self.write_reg_async(register, level).await
    }

    /// Async twin of [`set_all_led_dim`](Self::set_all_led_dim).
    pub async fn set_all_led_dim_async(&mut self, levels: &[u8; 16]) -> Result<()> {
        let mut pin = 0u8;
        while pin < PIN_COUNT {
            self.set_led_dim_async(pin, levels[pin as usize]).await?;
            pin += 1;
        }
        Ok(())
    }

    /// Async twin of [`set_pin_direction`](Self::set_pin_direction).
    pub async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = match dir {
            PinDirection::Input => self.config | bit,
            PinDirection::Output => self.config & !bit,
        };
        let (register, _) = Self::port_register(pin, reg::CONFIG_P0, reg::CONFIG_P1);
        self.write_reg_async(register, Self::port_byte(next, pin))
            .await?;
        self.config = next;
        Ok(())
    }

    /// Async twin of [`set_port_direction`](Self::set_port_direction).
    pub async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        let next = !output_mask;
        self.write_port_pair_async(reg::CONFIG_P0, reg::CONFIG_P1, next)
            .await?;
        self.config = next;
        Ok(())
    }

    /// Async twin of [`write_pin`](Self::write_pin).
    pub async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = if high {
            self.output | bit
        } else {
            self.output & !bit
        };
        let (register, _) = Self::port_register(pin, reg::OUTPUT_P0, reg::OUTPUT_P1);
        self.write_reg_async(register, Self::port_byte(next, pin))
            .await?;
        self.output = next;
        Ok(())
    }

    /// Async twin of [`write_port`](Self::write_port).
    pub async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        self.write_port_pair_async(reg::OUTPUT_P0, reg::OUTPUT_P1, mask)
            .await?;
        self.output = mask;
        Ok(())
    }

    /// Async twin of [`write_masked`](Self::write_masked).
    pub async fn write_masked_async(&mut self, mask: u16, values: u16) -> Result<()> {
        let next = (self.output & !mask) | (values & mask);
        let [old_p0, old_p1] = self.output.to_le_bytes();
        let [new_p0, new_p1] = next.to_le_bytes();
        if new_p0 != old_p0 {
            self.write_reg_async(reg::OUTPUT_P0, new_p0).await?;
        }
        if new_p1 != old_p1 {
            self.write_reg_async(reg::OUTPUT_P1, new_p1).await?;
        }
        self.output = next;
        Ok(())
    }

    /// Async twin of [`read_port`](Self::read_port).
    pub async fn read_port_async(&mut self) -> Result<u16> {
        let p0 = self.read_reg_async(reg::INPUT_P0).await?;
        let p1 = self.read_reg_async(reg::INPUT_P1).await?;
        Ok(u16::from_le_bytes([p0, p1]))
    }

    /// Async twin of [`read_pin`](Self::read_pin).
    pub async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        let _ = Self::validate_pin(pin)?;
        let (register, shift) = Self::port_register(pin, reg::INPUT_P0, reg::INPUT_P1);
        let byte = self.read_reg_async(register).await?;
        Ok((byte & (1u8 << shift)) != 0)
    }

    /// Async twin of [`read_masked`](Self::read_masked).
    pub async fn read_masked_async(&mut self, mask: u16) -> Result<u16> {
        Ok(self.read_port_async().await? & mask)
    }

    /// Async twin of [`set_interrupt_enable_mask`](Self::set_interrupt_enable_mask).
    pub async fn set_interrupt_enable_mask_async(&mut self, enable_mask: u16) -> Result<()> {
        let next = !enable_mask;
        self.write_port_pair_async(reg::INT_P0, reg::INT_P1, next)
            .await?;
        self.int_mask = next;
        Ok(())
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut byte)
            .await
            .map_err(i2c_status)?;
        Ok(byte[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_port_pair_async(&mut self, reg_p0: u8, reg_p1: u8, value: u16) -> Result<()> {
        let [p0, p1] = value.to_le_bytes();
        self.write_reg_async(reg_p0, p0).await?;
        self.write_reg_async(reg_p1, p1).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncIoExpander for Aw9523<I> {
    fn pin_count(&self) -> u8 {
        PIN_COUNT
    }

    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Aw9523::set_pin_direction_async(self, pin, dir).await
    }

    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        Aw9523::set_port_direction_async(self, output_mask).await
    }

    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        Aw9523::write_pin_async(self, pin, high).await
    }

    async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        Aw9523::read_pin_async(self, pin).await
    }

    async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        Aw9523::write_port_async(self, mask).await
    }

    async fn read_port_async(&mut self) -> Result<u16> {
        Aw9523::read_port_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_address_range() {
        for addr in BASE_ADDRESS..=MAX_ADDRESS {
            assert!(is_valid_address(addr));
        }
        assert!(!is_valid_address(0x57));
        assert!(!is_valid_address(0x5C));
    }

    #[test]
    fn maps_all_16_pins_to_non_contiguous_dim_registers() {
        const EXPECTED: [u8; 16] = [
            0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, // P0_0..=P0_7
            0x20, 0x21, 0x22, 0x23, // P1_0..=P1_3
            0x2C, 0x2D, 0x2E, 0x2F, // P1_4..=P1_7
        ];
        for (pin, &expected_reg) in EXPECTED.iter().enumerate() {
            assert_eq!(pin_to_dim_reg(pin as u8), Some(expected_reg));
        }
        assert_eq!(pin_to_dim_reg(16), None);
        assert_eq!(pin_to_dim_reg(255), None);
    }

    #[test]
    fn encodes_global_config_and_current_ranges() {
        const DEFAULT_GCR: u8 = GlobalConfig::new().encode_gcr();
        assert_eq!(DEFAULT_GCR, reg::GCR_P0_PUSH_PULL);
        assert_eq!(GlobalConfig::default(), GlobalConfig::new());

        assert_eq!(CurrentRange::Full.gcr_bits(), 0x00);
        assert_eq!(CurrentRange::ThreeQuarters.gcr_bits(), 0x01);
        assert_eq!(CurrentRange::Half.gcr_bits(), 0x02);
        assert_eq!(CurrentRange::Quarter.gcr_bits(), 0x03);

        assert_eq!(CurrentRange::Full.max_current_ua(), 37_000);
        assert_eq!(CurrentRange::ThreeQuarters.max_current_ua(), 27_750);
        assert_eq!(CurrentRange::Half.max_current_ua(), 18_500);
        assert_eq!(CurrentRange::Quarter.max_current_ua(), 9_250);

        const OD_QUARTER: u8 = GlobalConfig::new()
            .with_port0_mode(Port0Mode::OpenDrain)
            .with_current_range(CurrentRange::Quarter)
            .encode_gcr();
        assert_eq!(OD_QUARTER, 0x03);

        const PP_HALF: u8 = GlobalConfig::new()
            .with_port0_mode(Port0Mode::PushPull)
            .with_current_range(CurrentRange::Half)
            .encode_gcr();
        assert_eq!(PP_HALF, 0x12);
    }
}
