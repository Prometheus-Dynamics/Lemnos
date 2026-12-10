//! The BMM150's registers, factory trim, modes and compensation. The daemon driver in
//! `lib.rs` owns its bus and tick-driven power state; this module is the generic
//! `embedded-hal` I2C core shared by both the daemon driver and standalone `#![no_std]`
//! microcontroller firmware ([`Bmm150I2c`]).

#[cfg(feature = "async")]
pub use lemnos_contract_mag::AsyncMag3Axis;
pub use lemnos_contract_mag::{Mag3Axis, MagSample};
use lemnos_contract_magnetometer::Magnetometer;
use lemnos_core::{Status, Vector3, status_of};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;
use lemnos_hal::register::{AddressWidth, I2cRegisters, RegisterBus, RegisterError};
use lemnos_hal::{ErrorKind, HalError};

/// The value of the chip ID register.
pub const CHIP_ID: u8 = 0x32;

pub const REG_CHIP_ID: u16 = 0x40;
pub const REG_DATA: u16 = 0x42;
pub const REG_POWER: u16 = 0x4b;
pub const REG_OP_MODE: u16 = 0x4c;
pub const REG_REP_XY: u16 = 0x51;
pub const REG_REP_Z: u16 = 0x52;
pub const REG_TRIM_X1: u16 = 0x5d;
pub const REG_TRIM_Z4: u16 = 0x62;
pub const REG_TRIM_Z2: u16 = 0x68;

/// The chip's repetition presets: more repetitions mean less noise, more
/// current, and a lower maximum data rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Preset {
    /// 3 XY / 3 Z repetitions.
    LowPower,
    /// 9 XY / 15 Z repetitions.
    #[default]
    Regular,
    /// 15 XY / 27 Z repetitions.
    Enhanced,
    /// 47 XY / 83 Z repetitions.
    HighAccuracy,
}

impl Preset {
    /// The preset named `name` in the config (`low_power`, `regular`, `enhanced`, `high_accuracy`).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "low_power" => Some(Self::LowPower),
            "regular" => Some(Self::Regular),
            "enhanced" => Some(Self::Enhanced),
            "high_accuracy" => Some(Self::HighAccuracy),
            _ => None,
        }
    }

    /// `(REP_XY, REP_Z)` register values: `nXY = 1 + 2 × REP_XY`, `nZ = 1 + REP_Z`.
    pub fn registers(self) -> (u8, u8) {
        match self {
            Self::LowPower => (0x01, 0x02),
            Self::Regular => (0x04, 0x0e),
            Self::Enhanced => (0x07, 0x1a),
            Self::HighAccuracy => (0x17, 0x52),
        }
    }
}

/// Output data rate in normal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DataRate {
    Hz2,
    Hz6,
    Hz8,
    #[default]
    Hz10,
    Hz15,
    Hz20,
    Hz25,
    Hz30,
}

impl DataRate {
    /// The rate for a whole number of hertz, if the chip has one.
    pub fn from_hz(hz: i64) -> Option<Self> {
        match hz {
            2 => Some(Self::Hz2),
            6 => Some(Self::Hz6),
            8 => Some(Self::Hz8),
            10 => Some(Self::Hz10),
            15 => Some(Self::Hz15),
            20 => Some(Self::Hz20),
            25 => Some(Self::Hz25),
            30 => Some(Self::Hz30),
            _ => None,
        }
    }

    fn bits(self) -> u8 {
        match self {
            Self::Hz10 => 0b000,
            Self::Hz2 => 0b001,
            Self::Hz6 => 0b010,
            Self::Hz8 => 0b011,
            Self::Hz15 => 0b100,
            Self::Hz20 => 0b101,
            Self::Hz25 => 0b110,
            Self::Hz30 => 0b111,
        }
    }
}

/// Measurement settings applied at start-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Settings {
    pub preset: Preset,
    pub data_rate: DataRate,
}

impl Settings {
    /// The op-mode register: data rate in bits 5-3, normal mode (00) in bits 2-1.
    fn op_mode(self) -> u8 {
        self.data_rate.bits() << 3
    }
}

/// Why a chip operation failed. Every fault leaves the chip to be powered up
/// again on the next read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A register transfer failed.
    Bus(ErrorKind),
    /// The chip ID register did not read [`CHIP_ID`].
    WrongChip,
    /// The chip is powered down, and isn't Lemnos's to power up.
    PoweredDown,
}

impl<E: core::fmt::Debug> From<RegisterError<E>> for Fault {
    fn from(error: RegisterError<E>) -> Self {
        Self::Bus(error.kind())
    }
}

impl Fault {
    pub fn status(self) -> Status {
        match self {
            Self::Bus(kind) => status_of(kind),
            Self::WrongChip => Status::NOT_SUPPORTED,
            Self::PoweredDown => Status::AGAIN,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Bus(_) => "the chip did not answer on its bus, retrying",
            Self::WrongChip => "the chip answered another ID, retrying",
            Self::PoweredDown => "the chip is powered down by its owner, retrying",
        }
    }
}

/// Factory trim values, read at start-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trim {
    pub x1: i8,
    pub y1: i8,
    pub x2: i8,
    pub y2: i8,
    pub z1: u16,
    pub z2: i16,
    pub z3: i16,
    pub z4: i16,
    pub xy1: u8,
    pub xy2: i8,
    pub xyz1: u16,
}

impl Trim {
    /// Decodes the three trim blocks at 0x5D (2 bytes), 0x62 (4) and 0x68 (10).
    pub fn from_registers(x1y1: [u8; 2], z4x2y2: [u8; 4], rest: [u8; 10]) -> Self {
        Self {
            x1: x1y1[0] as i8,
            y1: x1y1[1] as i8,
            z4: i16::from_le_bytes([z4x2y2[0], z4x2y2[1]]),
            x2: z4x2y2[2] as i8,
            y2: z4x2y2[3] as i8,
            z2: i16::from_le_bytes([rest[0], rest[1]]),
            z1: u16::from_le_bytes([rest[2], rest[3]]),
            xyz1: u16::from_le_bytes([rest[4], rest[5] & 0x7f]),
            z3: i16::from_le_bytes([rest[6], rest[7]]),
            xy2: rest[8] as i8,
            xy1: rest[9],
        }
    }

    /// The Hall resistance X/Y compensation divides by: the sample's, or the
    /// trim reference when the sample has none.
    fn xy_reference(&self, raw: i16, rhall: u16) -> Option<u16> {
        if raw == RawSample::XY_OVERFLOW {
            return None;
        }
        let r0 = if rhall != 0 { rhall } else { self.xyz1 };
        (r0 != 0).then_some(r0)
    }

    fn z_compensable(&self, raw: i16, rhall: u16) -> bool {
        raw != RawSample::Z_OVERFLOW && self.z1 != 0 && self.z2 != 0 && self.xyz1 != 0 && rhall != 0
    }

    /// The X/Y compensation without its final `/ 16`, so the result keeps
    /// 1/16 µT resolution. Every intermediate fits `i32`.
    fn compensate_xy_fixed(&self, raw: i16, rhall: u16, a1: i8, a2: i8) -> Option<i32> {
        let r0 = self.xy_reference(raw, rhall)?;
        let r = i32::from(
            ((i32::from(self.xyz1) * 16384 / i32::from(r0)) as u16).wrapping_sub(0x4000) as i16,
        );
        let sensitivity =
            (i32::from(self.xy2) * (r * r / 128) + r * i32::from(self.xy1) * 128) / 512 + 0x10_0000;
        let gain = sensitivity * (i32::from(a2) + 0xa0) / 4096;
        Some(i32::from(raw) * gain / 8192 + i32::from(a1) * 8)
    }

    /// The Z compensation without its final `/ 16`.
    fn compensate_z_fixed(&self, raw: i16, rhall: u16) -> Option<i32> {
        if !self.z_compensable(raw, rhall) {
            return None;
        }
        let hall = i32::from(self.z3) * (i32::from(rhall) - i32::from(self.xyz1)) / 4;
        let offset = (i32::from(raw) - i32::from(self.z4)) * 32768;
        let gain =
            i32::from(self.z2) + (i32::from(self.z1) * (i32::from(rhall) * 2) + 32768) / 65536;
        (gain != 0).then(|| (offset - hall) / gain)
    }

    /// Converts a raw sample to 1/16 µT with integer arithmetic only. An axis
    /// is `None` when it overflowed or the trim cannot compensate it.
    pub fn compensate_fixed(&self, raw: RawSample) -> MagneticFieldFixed {
        MagneticFieldFixed {
            x_ut16: self.compensate_xy_fixed(raw.x, raw.rhall, self.x1, self.x2),
            y_ut16: self.compensate_xy_fixed(raw.y, raw.rhall, self.y1, self.y2),
            z_ut16: self.compensate_z_fixed(raw.z, raw.rhall),
        }
    }
}

/// The uncompensated data registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawSample {
    /// 13-bit X.
    pub x: i16,
    /// 13-bit Y.
    pub y: i16,
    /// 15-bit Z.
    pub z: i16,
    /// 14-bit Hall resistance.
    pub rhall: u16,
    /// Whether a new measurement was ready.
    pub data_ready: bool,
}

impl RawSample {
    /// The X/Y value the chip reports on overflow.
    pub const XY_OVERFLOW: i16 = -4096;
    /// The Z value the chip reports on overflow.
    pub const Z_OVERFLOW: i16 = -16384;

    /// Decodes the 8 data registers starting at 0x42.
    pub fn from_registers(bytes: [u8; 8]) -> Self {
        Self {
            x: i16::from_le_bytes([bytes[0], bytes[1]]) >> 3,
            y: i16::from_le_bytes([bytes[2], bytes[3]]) >> 3,
            z: i16::from_le_bytes([bytes[4], bytes[5]]) >> 1,
            rhall: u16::from_le_bytes([bytes[6], bytes[7]]) >> 2,
            data_ready: bytes[6] & 0x01 != 0,
        }
    }
}

/// A compensated field in 1/16 µT (divide by 16 for µT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MagneticFieldFixed {
    pub x_ut16: Option<i32>,
    pub y_ut16: Option<i32>,
    pub z_ut16: Option<i32>,
}

impl MagneticFieldFixed {
    /// Converts 1/16 µT axes to integer nanotesla (`nT`, `1 count = 62.5 nT`) with zero floats.
    /// Returns `None` if any axis overflowed or could not be compensated.
    pub const fn to_mag_sample(self) -> Option<MagSample> {
        match (self.x_ut16, self.y_ut16, self.z_ut16) {
            (Some(x), Some(y), Some(z)) => Some(MagSample {
                mag_nt: [ut16_to_nt(x), ut16_to_nt(y), ut16_to_nt(z)],
            }),
            _ => None,
        }
    }

    /// The field in tesla. An axis without a value is NaN.
    pub fn to_vector(self) -> Vector3 {
        Vector3 {
            x: tesla(self.x_ut16),
            y: tesla(self.y_ut16),
            z: tesla(self.z_ut16),
        }
    }
}

/// Converts 1/16 µT counts to rounded nanotesla (`counts * 125 / 2`), pure 32-bit integer math.
const fn ut16_to_nt(counts: i32) -> i32 {
    let scaled = counts.saturating_mul(125);
    if scaled >= 0 {
        scaled.saturating_add(1) / 2
    } else {
        scaled.saturating_sub(1) / 2
    }
}

/// One 1/16 µT count in tesla is `1 / 16 × 10^-6`.
fn tesla(ut16: Option<i32>) -> f32 {
    match ut16 {
        Some(counts) => counts as f32 / 16.0e6,
        None => f32::NAN,
    }
}

/// Minimum start-up wait after setting the power-control bit (`0x4B = 0x01`), in milliseconds.
pub const POWER_ON_MS: u32 = 3;

/// Powers the chip up. It needs about 3 ms before its registers answer, so
/// the caller waits before calling [`start_up`].
pub fn power_on<B: I2c>(bus: &mut B, address: u8) -> Result<(), Fault> {
    I2cRegisters::new(bus, address, AddressWidth::Bits8).write8(REG_POWER, 0x01)?;
    Ok(())
}

/// Checks the chip ID, reads the factory trim and starts normal mode with
/// `settings`.
pub fn start_up<B: I2c>(bus: &mut B, address: u8, settings: Settings) -> Result<Trim, Fault> {
    let mut regs = I2cRegisters::new(bus, address, AddressWidth::Bits8);
    let trim = identify(&mut regs)?;
    let (rep_xy, rep_z) = settings.preset.registers();
    regs.write8(REG_REP_XY, rep_xy)?;
    regs.write8(REG_REP_Z, rep_z)?;
    regs.write8(REG_OP_MODE, settings.op_mode())?;
    Ok(trim)
}

/// For a chip the operating system's driver runs: checks that it is powered and is the chip,
/// and reads its factory trim, with nothing written but register addresses. It measures as its
/// owner set it up.
pub fn attach<B: I2c>(bus: &mut B, address: u8) -> Result<Trim, Fault> {
    let mut regs = I2cRegisters::new(bus, address, AddressWidth::Bits8);
    if regs.read8(REG_POWER)? & 0x01 == 0 {
        return Err(Fault::PoweredDown);
    }
    identify(&mut regs)
}

/// Checks the chip ID and reads the factory trim.
fn identify<B: I2c>(regs: &mut I2cRegisters<&mut B>) -> Result<Trim, Fault> {
    if regs.read8(REG_CHIP_ID)? != CHIP_ID {
        return Err(Fault::WrongChip);
    }
    let (mut x1y1, mut z4x2y2, mut rest) = ([0u8; 2], [0u8; 4], [0u8; 10]);
    regs.read_burst(REG_TRIM_X1, &mut x1y1)?;
    regs.read_burst(REG_TRIM_Z4, &mut z4x2y2)?;
    regs.read_burst(REG_TRIM_Z2, &mut rest)?;
    Ok(Trim::from_registers(x1y1, z4x2y2, rest))
}

/// Whether the chip is out of suspend mode (the power control bit, 0x4B bit 0), read with nothing
/// written. In suspend mode, the state after power-on, only that register answers: the chip ID and
/// every other register read 0x00.
pub fn powered<B: I2c>(bus: &mut B, address: u8) -> Result<bool, Fault> {
    Ok(I2cRegisters::new(bus, address, AddressWidth::Bits8).read8(REG_POWER)? & 0x01 != 0)
}

/// The chip ID, read with nothing written. A self-test reads it this way, so a failed read
/// leaves the driver's own power-up state as it was.
pub fn chip_id<B: I2c>(bus: &mut B, address: u8) -> Result<u8, Fault> {
    Ok(I2cRegisters::new(bus, address, AddressWidth::Bits8).read8(REG_CHIP_ID)?)
}

/// Reads the data registers without compensation.
pub fn read_raw<B: I2c>(bus: &mut B, address: u8) -> Result<RawSample, Fault> {
    let mut bytes = [0u8; 8];
    I2cRegisters::new(bus, address, AddressWidth::Bits8).read_burst(REG_DATA, &mut bytes)?;
    Ok(RawSample::from_registers(bytes))
}

/// Standalone `#![no_std]` BMM150 driver owning an `embedded-hal` I2C bus (blocking or async).
///
/// Shares the exact register, trim, and Bosch integer compensation implementation with the
/// `lemnosd` daemon driver in the crate root.
#[derive(Debug)]
pub struct Bmm150I2c<B> {
    bus: B,
    address: u8,
    settings: Settings,
    trim: Option<Trim>,
    /// The unit's calibration, which [`Magnetometer`] readings go through.
    calibration: Option<lemnos_axis_cal::Correction>,
}

impl<B> Bmm150I2c<B> {
    /// Creates a driver at 7-bit `address` (`0x08..=0x77`, typically `0x10..=0x13`) without
    /// touching the bus yet. Call [`init`](Self::init) before reading samples.
    pub fn new(bus: B, address: u8, settings: Settings) -> Result<Self, Fault> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Fault::Bus(ErrorKind::InvalidInput));
        }
        Ok(Self {
            bus,
            address,
            settings,
            trim: None,
            calibration: None,
        })
    }

    /// Configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Measurement preset and output data rate.
    pub const fn settings(&self) -> Settings {
        self.settings
    }

    /// Cached factory trim loaded by [`init`](Self::init), if initialized.
    pub const fn trim(&self) -> Option<Trim> {
        self.trim
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> B {
        self.bus
    }
}

impl<B: I2c> Bmm150I2c<B> {
    /// Powers the chip up, waits [`POWER_ON_MS`] (3 ms), verifies chip ID `0x32`, loads factory
    /// trim, and starts normal mode with the configured [`Settings`].
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<Trim, Fault> {
        power_on(&mut self.bus, self.address)?;
        delay.delay_ms(POWER_ON_MS);
        let trim = start_up(&mut self.bus, self.address, self.settings)?;
        self.trim = Some(trim);
        Ok(trim)
    }

    /// Reads the chip ID register (`0x40`; expected [`CHIP_ID`] = `0x32`).
    pub fn chip_id(&mut self) -> Result<u8, Fault> {
        chip_id(&mut self.bus, self.address)
    }

    /// Reads raw uncompensated data registers (`0x42..=0x49`).
    pub fn read_raw(&mut self) -> Result<RawSample, Fault> {
        read_raw(&mut self.bus, self.address)
    }

    /// Reads and compensates the magnetic field in pure integer 1/16 µT units (zero float
    /// codegen). Returns `Err(Fault::PoweredDown)` if [`init`](Self::init) has not succeeded yet.
    pub fn read_fixed(&mut self) -> Result<MagneticFieldFixed, Fault> {
        let trim = self.trim.ok_or(Fault::PoweredDown)?;
        let raw = self.read_raw()?;
        Ok(trim.compensate_fixed(raw))
    }

    /// Reads and compensates the magnetic field in tesla (`Vector3`).
    pub fn read_tesla(&mut self) -> Result<Vector3, Fault> {
        Ok(self.read_fixed()?.to_vector())
    }
}

impl<B> Bmm150I2c<B> {
    /// Sets the unit's calibration, which every [`Magnetometer`] reading goes through from now
    /// on; `None` reads raw. [`read_tesla`](Self::read_tesla) and
    /// [`read_fixed`](Self::read_fixed) stay raw.
    pub fn set_calibration(&mut self, calibration: Option<lemnos_axis_cal::Correction>) {
        self.calibration = calibration;
    }
}

impl<B: I2c> Magnetometer for Bmm150I2c<B> {
    fn read(&mut self) -> lemnos_core::Result<Vector3> {
        let raw = self.read_tesla().map_err(Fault::status)?;
        let [x, y, z] = lemnos_axis_cal::apply(self.calibration.as_ref(), [raw.x, raw.y, raw.z]);
        Ok(Vector3 { x, y, z })
    }

    /// Not here: this type has no clock to stamp from.
    fn read_stamped(&mut self) -> lemnos_core::Result<lemnos_contract_magnetometer::Sample> {
        Err(lemnos_core::Status::NOT_SUPPORTED)
    }

    fn calibration(&mut self) -> lemnos_core::Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.calibration.as_ref()))
    }
}

/// Async twin of [`power_on`].
#[cfg(feature = "async")]
pub async fn power_on_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
) -> Result<(), Fault> {
    use lemnos_hal::asynch::RegisterBus as _;
    I2cRegisters::new(bus, address, AddressWidth::Bits8)
        .write8(REG_POWER, 0x01)
        .await?;
    Ok(())
}

/// Async twin of [`start_up`].
#[cfg(feature = "async")]
pub async fn start_up_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
    settings: Settings,
) -> Result<Trim, Fault> {
    use lemnos_hal::asynch::RegisterBus as _;
    let mut regs = I2cRegisters::new(bus, address, AddressWidth::Bits8);
    let trim = identify_async(&mut regs).await?;
    let (rep_xy, rep_z) = settings.preset.registers();
    regs.write8(REG_REP_XY, rep_xy).await?;
    regs.write8(REG_REP_Z, rep_z).await?;
    regs.write8(REG_OP_MODE, settings.op_mode()).await?;
    Ok(trim)
}

#[cfg(feature = "async")]
async fn identify_async<B: lemnos_hal::asynch::i2c::I2c>(
    regs: &mut I2cRegisters<&mut B>,
) -> Result<Trim, Fault> {
    use lemnos_hal::asynch::RegisterBus as _;
    if regs.read8(REG_CHIP_ID).await? != CHIP_ID {
        return Err(Fault::WrongChip);
    }
    let (mut x1y1, mut z4x2y2, mut rest) = ([0u8; 2], [0u8; 4], [0u8; 10]);
    regs.read_burst(REG_TRIM_X1, &mut x1y1).await?;
    regs.read_burst(REG_TRIM_Z4, &mut z4x2y2).await?;
    regs.read_burst(REG_TRIM_Z2, &mut rest).await?;
    Ok(Trim::from_registers(x1y1, z4x2y2, rest))
}

/// Async twin of [`chip_id`].
#[cfg(feature = "async")]
pub async fn chip_id_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
) -> Result<u8, Fault> {
    use lemnos_hal::asynch::RegisterBus as _;
    Ok(I2cRegisters::new(bus, address, AddressWidth::Bits8)
        .read8(REG_CHIP_ID)
        .await?)
}

/// Async twin of [`read_raw`].
#[cfg(feature = "async")]
pub async fn read_raw_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
) -> Result<RawSample, Fault> {
    use lemnos_hal::asynch::RegisterBus as _;
    let mut bytes = [0u8; 8];
    I2cRegisters::new(bus, address, AddressWidth::Bits8)
        .read_burst(REG_DATA, &mut bytes)
        .await?;
    Ok(RawSample::from_registers(bytes))
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> Bmm150I2c<B> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<Trim, Fault> {
        power_on_async(&mut self.bus, self.address).await?;
        delay.delay_ms(POWER_ON_MS).await;
        let trim = start_up_async(&mut self.bus, self.address, self.settings).await?;
        self.trim = Some(trim);
        Ok(trim)
    }

    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u8, Fault> {
        chip_id_async(&mut self.bus, self.address).await
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<RawSample, Fault> {
        read_raw_async(&mut self.bus, self.address).await
    }

    /// Async twin of [`read_fixed`](Self::read_fixed).
    pub async fn read_fixed_async(&mut self) -> Result<MagneticFieldFixed, Fault> {
        let trim = self.trim.ok_or(Fault::PoweredDown)?;
        let raw = self.read_raw_async().await?;
        Ok(trim.compensate_fixed(raw))
    }

    /// Async twin of [`read_tesla`](Self::read_tesla).
    pub async fn read_tesla_async(&mut self) -> Result<Vector3, Fault> {
        Ok(self.read_fixed_async().await?.to_vector())
    }
}

impl<B: I2c> Mag3Axis for Bmm150I2c<B> {
    fn read_mag_fixed(&mut self) -> lemnos_core::Result<MagSample> {
        self.read_fixed()
            .map_err(Fault::status)?
            .to_mag_sample()
            .ok_or(Status::IO)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncMag3Axis for Bmm150I2c<B> {
    async fn read_mag_fixed_async(&mut self) -> lemnos_core::Result<MagSample> {
        self.read_fixed_async()
            .await
            .map_err(Fault::status)?
            .to_mag_sample()
            .ok_or(Status::IO)
    }
}
