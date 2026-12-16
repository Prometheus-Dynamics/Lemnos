//! Generic, board-agnostic Microchip MCP23017 (`0x20..=0x27`) 16-bit I2C GPIO expander driver
//! over `embedded-hal` (and opt-in `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Register map (Bank-0 layout, `IOCON.BANK = 0`, `IOCON.SEQOP = 0`), reset defaults
//! (`IODIRA/B = 0xFF` all inputs, `OLATA/B = 0x00`, `IPOLA/B = 0x00`, `GPPUA/B = 0x00`,
//! `IOCON = 0x00`), and interrupt-on-change registers (`GPINTEN`, `DEFVAL`, `INTCON`, `INTF`,
//! `INTCAP`) follow the Microchip MCP23017 Datasheet (DS20001952C).
//!
//! Port A maps to pins `0..=7` (low byte) and Port B maps to pins `8..=15` (high byte).
//!
//! Implements [`IoExpander`] (and [`AsyncIoExpander`] under `feature = "async"`), translating
//! between the contract's `1 = output` direction mask and the hardware's `1 = input`
//! `IODIRA`/`IODIRB` registers.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_io_expander::AsyncIoExpander;
pub use lemnos_contract_io_expander::{IoExpander, PinDirection};
pub use lemnos_core::{Result, Status};

/// Base 7-bit I2C address of MCP23017 (`A2=0, A1=0, A0=0`).
pub const BASE_ADDRESS: u8 = 0x20;
/// Highest 7-bit I2C address of MCP23017 (`A2=1, A1=1, A0=1`).
pub const MAX_ADDRESS: u8 = 0x27;
/// Default 7-bit I2C address ([`BASE_ADDRESS`] = `0x20`).
pub const DEFAULT_ADDRESS: u8 = 0x20;
/// Number of GPIO pins (`GPA0..=GPA7` as `0..=7`, `GPB0..=GPB7` as `8..=15`).
pub const PIN_COUNT: u8 = 16;

/// Returns `true` when `address` is in the valid 7-bit MCP23017 range (`0x20..=0x27`).
pub const fn is_valid_address(address: u8) -> bool {
    address >= BASE_ADDRESS && address <= MAX_ADDRESS
}

/// Microchip MCP23017 Bank-0 (`IOCON.BANK = 0`) register addresses and `IOCON` bit masks
/// (DS20001952C).
pub mod reg {
    /// Port A I/O direction (`1` = input, `0` = output; reset `0xFF`).
    pub const IODIRA: u8 = 0x00;
    /// Port B I/O direction (`1` = input, `0` = output; reset `0xFF`).
    pub const IODIRB: u8 = 0x01;
    /// Port A input polarity inversion (`1` = invert `GPIOA` bit; reset `0x00`).
    pub const IPOLA: u8 = 0x02;
    /// Port B input polarity inversion (`1` = invert `GPIOB` bit; reset `0x00`).
    pub const IPOLB: u8 = 0x03;
    /// Port A interrupt-on-change enable (`1` = enabled; reset `0x00`).
    pub const GPINTENA: u8 = 0x04;
    /// Port B interrupt-on-change enable (`1` = enabled; reset `0x00`).
    pub const GPINTENB: u8 = 0x05;
    /// Port A default comparison value for interrupt-on-change (reset `0x00`).
    pub const DEFVALA: u8 = 0x06;
    /// Port B default comparison value for interrupt-on-change (reset `0x00`).
    pub const DEFVALB: u8 = 0x07;
    /// Port A interrupt control (`1` = compare against `DEFVALA`, `0` = previous value; reset `0x00`).
    pub const INTCONA: u8 = 0x08;
    /// Port B interrupt control (`1` = compare against `DEFVALB`, `0` = previous value; reset `0x00`).
    pub const INTCONB: u8 = 0x09;
    /// I/O expander configuration register (shared across Port A and Port B; reset `0x00`).
    pub const IOCONA: u8 = 0x0A;
    /// Mirror address of `IOCONA` (shared configuration register).
    pub const IOCONB: u8 = 0x0B;
    /// Port A internal 100 kOhm pull-up resistor enable (`1` = enabled; reset `0x00`).
    pub const GPPUA: u8 = 0x0C;
    /// Port B internal 100 kOhm pull-up resistor enable (`1` = enabled; reset `0x00`).
    pub const GPPUB: u8 = 0x0D;
    /// Port A interrupt flag register (read-only; `1` = pin caused interrupt).
    pub const INTFA: u8 = 0x0E;
    /// Port B interrupt flag register (read-only; `1` = pin caused interrupt).
    pub const INTFB: u8 = 0x0F;
    /// Port A interrupt capture register (read-only; reading clears pending Port A interrupts).
    pub const INTCAPA: u8 = 0x10;
    /// Port B interrupt capture register (read-only; reading clears pending Port B interrupts).
    pub const INTCAPB: u8 = 0x11;
    /// Port A general-purpose I/O port register (reads sampled pin levels; writes `OLATA`).
    pub const GPIOA: u8 = 0x12;
    /// Port B general-purpose I/O port register (reads sampled pin levels; writes `OLATB`).
    pub const GPIOB: u8 = 0x13;
    /// Port A output latch register (reset `0x00`).
    pub const OLATA: u8 = 0x14;
    /// Port B output latch register (reset `0x00`).
    pub const OLATB: u8 = 0x15;

    /// `IOCON.BANK` (bit 7): register addressing mode (`0` = paired Bank-0 layout).
    pub const IOCON_BANK: u8 = 0x80;
    /// `IOCON.MIRROR` (bit 6): internally OR `INTA` and `INTB` pins.
    pub const IOCON_MIRROR: u8 = 0x40;
    /// `IOCON.SEQOP` (bit 5): disable sequential address pointer increment.
    pub const IOCON_SEQOP: u8 = 0x20;
    /// `IOCON.DISSLW` (bit 4): disable SDA slew rate control.
    pub const IOCON_DISSLW: u8 = 0x10;
    /// `IOCON.HAEN` (bit 3): hardware address enable (SPI variant only; unused on MCP23017).
    pub const IOCON_HAEN: u8 = 0x08;
    /// `IOCON.ODR` (bit 2): configure `INTA`/`INTB` as open-drain outputs.
    pub const IOCON_ODR: u8 = 0x04;
    /// `IOCON.INTPOL` (bit 1): interrupt output polarity (`1` = active-high, `0` = active-low).
    pub const IOCON_INTPOL: u8 = 0x02;
}

/// Configuration for the MCP23017 `IOCON` register in Bank-0 sequential mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IoConfig {
    /// Internally connect `INTA` and `INTB` (`IOCON.MIRROR`).
    pub mirror_interrupts: bool,
    /// Configure `INTA`/`INTB` as open-drain outputs (`IOCON.ODR`).
    pub open_drain_int: bool,
    /// Drive `INTA`/`INTB` active-high when not open-drain (`IOCON.INTPOL`).
    pub int_active_high: bool,
    /// Disable SDA slew rate control (`IOCON.DISSLW`).
    pub disable_slew_rate: bool,
}

impl IoConfig {
    /// Creates the power-on default configuration (all options disabled).
    pub const fn new() -> Self {
        Self {
            mirror_interrupts: false,
            open_drain_int: false,
            int_active_high: false,
            disable_slew_rate: false,
        }
    }

    /// Sets `mirror_interrupts` (`IOCON.MIRROR`).
    pub const fn with_mirror_interrupts(mut self, enable: bool) -> Self {
        self.mirror_interrupts = enable;
        self
    }

    /// Sets `open_drain_int` (`IOCON.ODR`).
    pub const fn with_open_drain_int(mut self, enable: bool) -> Self {
        self.open_drain_int = enable;
        self
    }

    /// Sets `int_active_high` (`IOCON.INTPOL`).
    pub const fn with_int_active_high(mut self, active_high: bool) -> Self {
        self.int_active_high = active_high;
        self
    }

    /// Sets `disable_slew_rate` (`IOCON.DISSLW`).
    pub const fn with_disable_slew_rate(mut self, disable: bool) -> Self {
        self.disable_slew_rate = disable;
        self
    }

    /// Encodes the `IOCON` byte for Bank-0 sequential mode (`BANK = 0`, `SEQOP = 0`).
    ///
    /// Keeping `BANK = 0` and `SEQOP = 0` ensures 16-bit sequential Port A/B reads and writes
    /// remain valid.
    pub const fn encode_bank0(self) -> u8 {
        let mut value = 0u8;
        if self.mirror_interrupts {
            value |= reg::IOCON_MIRROR;
        }
        if self.open_drain_int {
            value |= reg::IOCON_ODR;
        }
        if self.int_active_high {
            value |= reg::IOCON_INTPOL;
        }
        if self.disable_slew_rate {
            value |= reg::IOCON_DISSLW;
        }
        value
    }
}

/// Interrupt trigger mode for a single MCP23017 input pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptMode {
    /// Trigger on any change from the previous pin value (`INTCON = 0`).
    OnChange,
    /// Trigger when the pin differs from `expected_high` (`INTCON = 1`, `DEFVAL = expected_high`).
    CompareDefval {
        /// Expected idle pin state (`true` = high, `false` = low).
        expected_high: bool,
    },
}

/// 16-bit interrupt-on-change configuration (`GPINTEN`, `INTCON`, `DEFVAL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InterruptConfig {
    /// Bitmask written to `GPINTENA`/`GPINTENB` (`1` = interrupt enabled).
    pub enable_mask: u16,
    /// Bitmask written to `INTCONA`/`INTCONB` (`1` = compare against `DEFVAL`, `0` = previous).
    pub compare_mask: u16,
    /// Bitmask written to `DEFVALA`/`DEFVALB` (expected pin level when `compare_mask` bit is `1`).
    pub defval_mask: u16,
}

impl InterruptConfig {
    /// Creates an empty configuration with all interrupts disabled.
    pub const fn new() -> Self {
        Self {
            enable_mask: 0,
            compare_mask: 0,
            defval_mask: 0,
        }
    }

    /// Enables and configures interrupt handling for `pin` (`0..=15`).
    ///
    /// Out-of-range pins (`pin >= 16`) leave the configuration unchanged.
    pub const fn with_pin(mut self, pin: u8, mode: InterruptMode) -> Self {
        if pin >= PIN_COUNT {
            return self;
        }
        let bit = 1u16 << pin;
        self.enable_mask |= bit;
        match mode {
            InterruptMode::OnChange => {
                self.compare_mask &= !bit;
                self.defval_mask &= !bit;
            }
            InterruptMode::CompareDefval { expected_high } => {
                self.compare_mask |= bit;
                if expected_high {
                    self.defval_mask |= bit;
                } else {
                    self.defval_mask &= !bit;
                }
            }
        }
        self
    }
}

/// Generic Microchip MCP23017 16-bit I2C GPIO expander driver.
#[derive(Debug)]
pub struct Mcp23017<I> {
    bus: I,
    address: u8,
    /// Shadow of hardware `IODIRA`/`IODIRB` (`1` = input, `0` = output; reset `0xFFFF`).
    iodir: u16,
    /// Shadow of hardware `OLATA`/`OLATB` (reset `0x0000`).
    olat: u16,
    /// Shadow of hardware `IPOLA`/`IPOLB` (reset `0x0000`).
    ipol: u16,
    /// Shadow of hardware `GPPUA`/`GPPUB` (reset `0x0000`).
    gppu: u16,
}

impl<I> Mcp23017<I> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x20..=0x27`) with power-on shadow
    /// defaults (`IODIR = 0xFFFF`, `OLAT = 0x0000`, `IPOL = 0x0000`, `GPPU = 0x0000`), without
    /// touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x20..=0x27`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            iodir: 0xFFFF,
            olat: 0x0000,
            ipol: 0x0000,
            gppu: 0x0000,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x20`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            iodir: 0xFFFF,
            olat: 0x0000,
            ipol: 0x0000,
            gppu: 0x0000,
        }
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Shadow of hardware `IODIRA`/`IODIRB` (`1` = input, `0` = output).
    pub const fn iodir_shadow(&self) -> u16 {
        self.iodir
    }

    /// Shadow of hardware `OLATA`/`OLATB`.
    pub const fn output_shadow(&self) -> u16 {
        self.olat
    }

    /// Shadow of hardware `GPPUA`/`GPPUB`.
    pub const fn pullup_shadow(&self) -> u16 {
        self.gppu
    }

    /// Shadow of hardware `IPOLA`/`IPOLB`.
    pub const fn polarity_shadow(&self) -> u16 {
        self.ipol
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

    const fn port_register(pin: u8, reg_a: u8, reg_b: u8) -> (u8, u8) {
        if pin < 8 {
            (reg_a, pin)
        } else {
            (reg_b, pin - 8)
        }
    }

    const fn port_byte(value: u16, pin: u8) -> u8 {
        if pin < 8 {
            value as u8
        } else {
            (value >> 8) as u8
        }
    }
}

impl<I: I2c> Mcp23017<I> {
    /// Glitch-free initialization in Bank-0 sequential mode.
    ///
    /// Writes `IOCONA` with `cfg.encode_bank0()`, writes `initial_outputs` to `OLATA`/`OLATB`,
    /// and then writes `!output_mask` to `IODIRA`/`IODIRB` so outputs drive their initial level
    /// immediately.
    pub fn init(&mut self, cfg: IoConfig, output_mask: u16, initial_outputs: u16) -> Result<()> {
        self.write_reg(reg::IOCONA, cfg.encode_bank0())?;
        self.write_port(initial_outputs)?;
        self.set_port_direction(output_mask)
    }

    /// Configures a single `pin` (`0..=15`) as input or output.
    ///
    /// Writes only the touched port register (`IODIRA` or `IODIRB`) and leaves the shadow
    /// unchanged on bus error.
    pub fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = match dir {
            PinDirection::Input => self.iodir | bit,
            PinDirection::Output => self.iodir & !bit,
        };
        let (register, _) = Self::port_register(pin, reg::IODIRA, reg::IODIRB);
        self.write_reg(register, Self::port_byte(next, pin))?;
        self.iodir = next;
        Ok(())
    }

    /// Sets all 16 pin directions (`bit n = 1` output, `bit n = 0` input).
    ///
    /// Writes `!output_mask` to `IODIRA`/`IODIRB` as a single sequential 2-byte transfer.
    pub fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        let next_iodir = !output_mask;
        self.write_pair(reg::IODIRA, next_iodir)?;
        self.iodir = next_iodir;
        Ok(())
    }

    /// Drives a single `pin` (`0..=15`) high (`true`) or low (`false`).
    ///
    /// Writes only `OLATA` or `OLATB` and leaves the shadow unchanged on bus error.
    pub fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = if high {
            self.olat | bit
        } else {
            self.olat & !bit
        };
        let (register, _) = Self::port_register(pin, reg::OLATA, reg::OLATB);
        self.write_reg(register, Self::port_byte(next, pin))?;
        self.olat = next;
        Ok(())
    }

    /// Writes all 16 output latches (`OLATA`/`OLATB`) in one sequential 2-byte transfer.
    pub fn write_port(&mut self, mask: u16) -> Result<()> {
        self.write_pair(reg::OLATA, mask)?;
        self.olat = mask;
        Ok(())
    }

    /// Atomically updates only the output bits selected by `mask` to `values`.
    ///
    /// Computes `new_olat = (olat & !mask) | (values & mask)` and writes only the port(s) whose
    /// byte changed (a single-byte write to `OLATA` or `OLATB`, or one sequential 2-byte write
    /// when both ports change). Leaves the shadow unchanged on bus error.
    pub fn write_masked(&mut self, mask: u16, values: u16) -> Result<()> {
        let next = (self.olat & !mask) | (values & mask);
        let [old_a, old_b] = self.olat.to_le_bytes();
        let [new_a, new_b] = next.to_le_bytes();
        match (new_a != old_a, new_b != old_b) {
            (true, true) => self.write_pair(reg::OLATA, next)?,
            (true, false) => self.write_reg(reg::OLATA, new_a)?,
            (false, true) => self.write_reg(reg::OLATB, new_b)?,
            (false, false) => return Ok(()),
        }
        self.olat = next;
        Ok(())
    }

    /// Reads all 16 sampled input pins (`GPIOA`/`GPIOB`) in one sequential 2-byte transfer.
    pub fn read_port(&mut self) -> Result<u16> {
        self.read_pair(reg::GPIOA)
    }

    /// Reads a single sampled input `pin` (`0..=15`) from `GPIOA` or `GPIOB`.
    pub fn read_pin(&mut self, pin: u8) -> Result<bool> {
        let _ = Self::validate_pin(pin)?;
        let (register, shift) = Self::port_register(pin, reg::GPIOA, reg::GPIOB);
        let byte = self.read_reg(register)?;
        Ok((byte & (1u8 << shift)) != 0)
    }

    /// Reads `GPIOA`/`GPIOB` and returns the sampled bits masked by `mask`.
    pub fn read_masked(&mut self, mask: u16) -> Result<u16> {
        Ok(self.read_port()? & mask)
    }

    /// Reads the 16-bit output latch registers (`OLATA`/`OLATB`) from hardware.
    pub fn read_olat(&mut self) -> Result<u16> {
        self.read_pair(reg::OLATA)
    }

    /// Configures internal 100 kOhm pull-up resistors (`GPPUA`/`GPPUB`; `1` = enabled).
    pub fn set_pullups(&mut self, pullup_mask: u16) -> Result<()> {
        self.write_pair(reg::GPPUA, pullup_mask)?;
        self.gppu = pullup_mask;
        Ok(())
    }

    /// Enables or disables the internal pull-up resistor on a single `pin` (`0..=15`).
    ///
    /// Writes only `GPPUA` or `GPPUB` and leaves the shadow unchanged on bus error.
    pub fn set_pin_pullup(&mut self, pin: u8, enable: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = if enable {
            self.gppu | bit
        } else {
            self.gppu & !bit
        };
        let (register, _) = Self::port_register(pin, reg::GPPUA, reg::GPPUB);
        self.write_reg(register, Self::port_byte(next, pin))?;
        self.gppu = next;
        Ok(())
    }

    /// Configures input polarity inversion (`IPOLA`/`IPOLB`; `1` = inverted `GPIO` reading).
    pub fn set_polarity(&mut self, invert_mask: u16) -> Result<()> {
        self.write_pair(reg::IPOLA, invert_mask)?;
        self.ipol = invert_mask;
        Ok(())
    }

    /// Configures interrupt-on-change across all 16 pins.
    ///
    /// Writes `DEFVALA`/`DEFVALB`, then `INTCONA`/`INTCONB`, then `GPINTENA`/`GPINTENB` so
    /// comparison modes are set before enabling interrupts.
    pub fn configure_interrupts(&mut self, cfg: InterruptConfig) -> Result<()> {
        self.write_pair(reg::DEFVALA, cfg.defval_mask)?;
        self.write_pair(reg::INTCONA, cfg.compare_mask)?;
        self.write_pair(reg::GPINTENA, cfg.enable_mask)
    }

    /// Reads the 16-bit interrupt flag registers (`INTFA`/`INTFB`).
    pub fn read_interrupt_flags(&mut self) -> Result<u16> {
        self.read_pair(reg::INTFA)
    }

    /// Reads the 16-bit interrupt capture registers (`INTCAPA`/`INTCAPB`).
    ///
    /// Reading `INTCAPA`/`INTCAPB` also clears pending interrupts on hardware.
    pub fn read_interrupt_capture(&mut self) -> Result<u16> {
        self.read_pair(reg::INTCAPA)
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

    /// Reads a consecutive Port A/B register pair starting at `reg_a` as little-endian `u16`.
    pub fn read_pair(&mut self, reg_a: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg_a], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_le_bytes(buf))
    }

    /// Writes a consecutive Port A/B register pair starting at `reg_a` as little-endian `u16`.
    pub fn write_pair(&mut self, reg_a: u8, value: u16) -> Result<()> {
        let [lo, hi] = value.to_le_bytes();
        self.bus
            .write(self.address, &[reg_a, lo, hi])
            .map_err(i2c_status)
    }
}

impl<I: I2c> IoExpander for Mcp23017<I> {
    fn pin_count(&self) -> u8 {
        PIN_COUNT
    }

    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Mcp23017::set_pin_direction(self, pin, dir)
    }

    fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        Mcp23017::set_port_direction(self, output_mask)
    }

    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        Mcp23017::write_pin(self, pin, high)
    }

    fn read_pin(&mut self, pin: u8) -> Result<bool> {
        Mcp23017::read_pin(self, pin)
    }

    fn write_port(&mut self, mask: u16) -> Result<()> {
        Mcp23017::write_port(self, mask)
    }

    fn read_port(&mut self) -> Result<u16> {
        Mcp23017::read_port(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Mcp23017<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(
        &mut self,
        cfg: IoConfig,
        output_mask: u16,
        initial_outputs: u16,
    ) -> Result<()> {
        self.write_reg_async(reg::IOCONA, cfg.encode_bank0())
            .await?;
        self.write_port_async(initial_outputs).await?;
        self.set_port_direction_async(output_mask).await
    }

    /// Async twin of [`set_pin_direction`](Self::set_pin_direction).
    pub async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = match dir {
            PinDirection::Input => self.iodir | bit,
            PinDirection::Output => self.iodir & !bit,
        };
        let (register, _) = Self::port_register(pin, reg::IODIRA, reg::IODIRB);
        self.write_reg_async(register, Self::port_byte(next, pin))
            .await?;
        self.iodir = next;
        Ok(())
    }

    /// Async twin of [`set_port_direction`](Self::set_port_direction).
    pub async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        let next_iodir = !output_mask;
        self.write_pair_async(reg::IODIRA, next_iodir).await?;
        self.iodir = next_iodir;
        Ok(())
    }

    /// Async twin of [`write_pin`](Self::write_pin).
    pub async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = if high {
            self.olat | bit
        } else {
            self.olat & !bit
        };
        let (register, _) = Self::port_register(pin, reg::OLATA, reg::OLATB);
        self.write_reg_async(register, Self::port_byte(next, pin))
            .await?;
        self.olat = next;
        Ok(())
    }

    /// Async twin of [`write_port`](Self::write_port).
    pub async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        self.write_pair_async(reg::OLATA, mask).await?;
        self.olat = mask;
        Ok(())
    }

    /// Async twin of [`write_masked`](Self::write_masked).
    pub async fn write_masked_async(&mut self, mask: u16, values: u16) -> Result<()> {
        let next = (self.olat & !mask) | (values & mask);
        let [old_a, old_b] = self.olat.to_le_bytes();
        let [new_a, new_b] = next.to_le_bytes();
        match (new_a != old_a, new_b != old_b) {
            (true, true) => self.write_pair_async(reg::OLATA, next).await?,
            (true, false) => self.write_reg_async(reg::OLATA, new_a).await?,
            (false, true) => self.write_reg_async(reg::OLATB, new_b).await?,
            (false, false) => return Ok(()),
        }
        self.olat = next;
        Ok(())
    }

    /// Async twin of [`read_port`](Self::read_port).
    pub async fn read_port_async(&mut self) -> Result<u16> {
        self.read_pair_async(reg::GPIOA).await
    }

    /// Async twin of [`read_pin`](Self::read_pin).
    pub async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        let _ = Self::validate_pin(pin)?;
        let (register, shift) = Self::port_register(pin, reg::GPIOA, reg::GPIOB);
        let byte = self.read_reg_async(register).await?;
        Ok((byte & (1u8 << shift)) != 0)
    }

    /// Async twin of [`read_masked`](Self::read_masked).
    pub async fn read_masked_async(&mut self, mask: u16) -> Result<u16> {
        Ok(self.read_port_async().await? & mask)
    }

    /// Async twin of [`read_olat`](Self::read_olat).
    pub async fn read_olat_async(&mut self) -> Result<u16> {
        self.read_pair_async(reg::OLATA).await
    }

    /// Async twin of [`set_pullups`](Self::set_pullups).
    pub async fn set_pullups_async(&mut self, pullup_mask: u16) -> Result<()> {
        self.write_pair_async(reg::GPPUA, pullup_mask).await?;
        self.gppu = pullup_mask;
        Ok(())
    }

    /// Async twin of [`set_pin_pullup`](Self::set_pin_pullup).
    pub async fn set_pin_pullup_async(&mut self, pin: u8, enable: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next = if enable {
            self.gppu | bit
        } else {
            self.gppu & !bit
        };
        let (register, _) = Self::port_register(pin, reg::GPPUA, reg::GPPUB);
        self.write_reg_async(register, Self::port_byte(next, pin))
            .await?;
        self.gppu = next;
        Ok(())
    }

    /// Async twin of [`set_polarity`](Self::set_polarity).
    pub async fn set_polarity_async(&mut self, invert_mask: u16) -> Result<()> {
        self.write_pair_async(reg::IPOLA, invert_mask).await?;
        self.ipol = invert_mask;
        Ok(())
    }

    /// Async twin of [`configure_interrupts`](Self::configure_interrupts).
    pub async fn configure_interrupts_async(&mut self, cfg: InterruptConfig) -> Result<()> {
        self.write_pair_async(reg::DEFVALA, cfg.defval_mask).await?;
        self.write_pair_async(reg::INTCONA, cfg.compare_mask)
            .await?;
        self.write_pair_async(reg::GPINTENA, cfg.enable_mask).await
    }

    /// Async twin of [`read_interrupt_flags`](Self::read_interrupt_flags).
    pub async fn read_interrupt_flags_async(&mut self) -> Result<u16> {
        self.read_pair_async(reg::INTFA).await
    }

    /// Async twin of [`read_interrupt_capture`](Self::read_interrupt_capture).
    pub async fn read_interrupt_capture_async(&mut self) -> Result<u16> {
        self.read_pair_async(reg::INTCAPA).await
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

    /// Async twin of [`read_pair`](Self::read_pair).
    pub async fn read_pair_async(&mut self, reg_a: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg_a], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_le_bytes(buf))
    }

    /// Async twin of [`write_pair`](Self::write_pair).
    pub async fn write_pair_async(&mut self, reg_a: u8, value: u16) -> Result<()> {
        let [lo, hi] = value.to_le_bytes();
        self.bus
            .write(self.address, &[reg_a, lo, hi])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncIoExpander for Mcp23017<I> {
    fn pin_count(&self) -> u8 {
        PIN_COUNT
    }

    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Mcp23017::set_pin_direction_async(self, pin, dir).await
    }

    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        Mcp23017::set_port_direction_async(self, output_mask).await
    }

    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        Mcp23017::write_pin_async(self, pin, high).await
    }

    async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        Mcp23017::read_pin_async(self, pin).await
    }

    async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        Mcp23017::write_port_async(self, mask).await
    }

    async fn read_port_async(&mut self) -> Result<u16> {
        Mcp23017::read_port_async(self).await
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
        assert!(!is_valid_address(0x1F));
        assert!(!is_valid_address(0x28));
    }

    #[test]
    fn encodes_iocon_keeping_bank0_and_sequential_mode() {
        const DEFAULT_ENC: u8 = IoConfig::new().encode_bank0();
        assert_eq!(DEFAULT_ENC, 0x00);

        const ALL_SET: u8 = IoConfig::new()
            .with_mirror_interrupts(true)
            .with_open_drain_int(true)
            .with_int_active_high(true)
            .with_disable_slew_rate(true)
            .encode_bank0();
        assert_eq!(
            ALL_SET,
            reg::IOCON_MIRROR | reg::IOCON_ODR | reg::IOCON_INTPOL | reg::IOCON_DISSLW
        );
        assert_eq!(ALL_SET & (reg::IOCON_BANK | reg::IOCON_SEQOP), 0);
    }

    #[test]
    fn builds_interrupt_config_and_ignores_out_of_range_pins() {
        const CFG: InterruptConfig = InterruptConfig::new()
            .with_pin(0, InterruptMode::OnChange)
            .with_pin(
                7,
                InterruptMode::CompareDefval {
                    expected_high: true,
                },
            )
            .with_pin(
                15,
                InterruptMode::CompareDefval {
                    expected_high: false,
                },
            )
            .with_pin(16, InterruptMode::OnChange)
            .with_pin(
                255,
                InterruptMode::CompareDefval {
                    expected_high: true,
                },
            );

        assert_eq!(CFG.enable_mask, (1 << 0) | (1 << 7) | (1 << 15));
        assert_eq!(CFG.compare_mask, (1 << 7) | (1 << 15));
        assert_eq!(CFG.defval_mask, 1 << 7);
    }
}
