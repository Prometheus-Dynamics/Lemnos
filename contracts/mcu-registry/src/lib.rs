//! Generic zero-allocation `#![no_std]` device inventory, metric-slot table, and writable control
//! registry for microcontroller firmware.
//!
//! [`McuDeviceRegistry`] is the bare-metal counterpart to the daemon device table: firmware
//! registers attached peripherals ([`DeviceClass::Camera`], [`DeviceClass::Imu`],
//! [`DeviceClass::TempSensor`], [`DeviceClass::Display`], [`DeviceClass::Touch`],
//! [`DeviceClass::NetworkPhy`], [`DeviceClass::IoExpander`], and others) in a fixed-capacity
//! array with zero heap allocation, zero floating-point arithmetic, and zero 64-bit division.
//!
//! Each [`DeviceEntry`] holds:
//! - static identity (`id`, `class`, `driver_name`, `bus_label`),
//! - live [`DeviceHealth`],
//! - up to [`MAX_METRICS`] fixed-point read-only telemetry slots ([`MetricSlot`]), and
//! - up to [`MAX_CONTROLS`] range- and step-validated writable control descriptors
//!   ([`ControlDescriptor`]) with dirty tracking for deferred or immediate hardware apply.

#![no_std]
#![forbid(unsafe_code)]

pub use lemnos_core::{Result, Status};

/// Maximum number of read-only telemetry metric slots per registered device.
pub const MAX_METRICS: usize = 8;

/// Maximum number of writable control descriptors per registered device.
pub const MAX_CONTROLS: usize = 8;

/// Hardware class of a peripheral registered in [`McuDeviceRegistry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceClass {
    /// Image sensor / MIPI-CSI or DVP camera.
    Camera,
    /// 6-DOF or 9-DOF inertial measurement unit.
    Imu,
    /// Temperature sensor or thermal watchdog.
    TempSensor,
    /// Panel, OLED, or LCD display controller.
    Display,
    /// Capacitive or resistive touch controller.
    Touch,
    /// RMII / MII / MDIO Ethernet physical-layer transceiver.
    NetworkPhy,
    /// I2C / SPI GPIO or LED expander.
    IoExpander,
    /// Barometric pressure / altimeter sensor.
    Barometer,
    /// 3-axis magnetometer.
    Magnetometer,
    /// 3-axis accelerometer.
    Accelerometer,
    /// Voltage / current / power monitor or battery fuel gauge.
    PowerMonitor,
    /// Audio codec or amplifier.
    AudioCodec,
    /// Real-time clock.
    Rtc,
    /// PWM fan controller.
    Fan,
    /// Display backlight / LED driver.
    Backlight,
    /// Time-of-flight or optical rangefinder.
    Rangefinder,
    /// Relative humidity sensor.
    Humidity,
    /// Ambient light or RGBC color sensor.
    AmbientLight,
    /// Analog-to-digital converter.
    Adc,
    /// Digital-to-analog converter.
    Dac,
    /// Rotary or magnetic position encoder.
    Encoder,
    /// Voice-coil or lens focus actuator.
    Focus,
    /// Non-volatile EEPROM / FRAM storage.
    Eeprom,
    /// Unclassified peripheral.
    Generic,
}

impl DeviceClass {
    /// Canonical lowercase wire name for HTTP/JSON resource listings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Imu => "imu",
            Self::TempSensor => "temp_sensor",
            Self::Display => "display",
            Self::Touch => "touch",
            Self::NetworkPhy => "network_phy",
            Self::IoExpander => "io_expander",
            Self::Barometer => "barometer",
            Self::Magnetometer => "magnetometer",
            Self::Accelerometer => "accelerometer",
            Self::PowerMonitor => "power_monitor",
            Self::AudioCodec => "audio_codec",
            Self::Rtc => "rtc",
            Self::Fan => "fan",
            Self::Backlight => "backlight",
            Self::Rangefinder => "rangefinder",
            Self::Humidity => "humidity",
            Self::AmbientLight => "ambient_light",
            Self::Adc => "adc",
            Self::Dac => "dac",
            Self::Encoder => "encoder",
            Self::Focus => "focus",
            Self::Eeprom => "eeprom",
            Self::Generic => "generic",
        }
    }
}

/// Operational health reported for a registered device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DeviceHealth {
    /// Device registered but not yet probed or sampled.
    #[default]
    Unknown,
    /// Device responded normally on its latest check.
    Healthy,
    /// Device is operating with warnings or transient bus retries.
    Degraded,
    /// Device failed probe or reported a hardware fault.
    Faulted,
    /// Device is powered down or disconnected.
    Offline,
}

impl DeviceHealth {
    /// Canonical lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Faulted => "faulted",
            Self::Offline => "offline",
        }
    }
}

/// Identifier for a read-only fixed-point integer telemetry slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetricKey {
    /// Temperature in tenths of a degree Celsius (`253` = `25.3 °C`).
    TempCX10,
    /// Roll angle in tenths of a degree (`-125` = `-12.5°`).
    RollDegX10,
    /// Pitch angle in tenths of a degree (`42` = `4.2°`).
    PitchDegX10,
    /// Yaw angle in tenths of a degree (`1800` = `180.0°`).
    YawDegX10,
    /// Camera exposure time in microseconds.
    ExposureUs,
    /// Camera linear gain in Q8.8 fixed-point (`256` = `1.0x`).
    GainQ8,
    /// Frame rate in tenths of a hertz (`300` = `30.0 fps`).
    FpsX10,
    /// Ethernet link state (`0` = down, `1` = up).
    LinkUp,
    /// Ethernet link speed in Mbps (`0`, `10`, `100`, `1000`).
    LinkSpeedMbps,
    /// Ethernet duplex (`0` = half, `1` = full).
    LinkFullDuplex,
    /// Barometric pressure in whole pascals (`101_325` = `1013.25 hPa`).
    PressurePa,
    /// Relative humidity in millipercent (`50_000` = `50.000 %RH`).
    HumidityMpct,
    /// Bus voltage in millivolts.
    BusVoltageMv,
    /// Current in milliamps.
    CurrentMa,
    /// Fan or rotor speed in RPM.
    Rpm,
    /// Total frames captured or rendered.
    FrameCount,
    /// Cumulative bus or driver error count.
    ErrorCount,
    /// Caller-defined metric name.
    Custom(&'static str),
}

impl MetricKey {
    /// Canonical wire name for serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TempCX10 => "temp_c_x10",
            Self::RollDegX10 => "roll_deg_x10",
            Self::PitchDegX10 => "pitch_deg_x10",
            Self::YawDegX10 => "yaw_deg_x10",
            Self::ExposureUs => "exposure_us",
            Self::GainQ8 => "gain_q8",
            Self::FpsX10 => "fps_x10",
            Self::LinkUp => "link_up",
            Self::LinkSpeedMbps => "link_speed_mbps",
            Self::LinkFullDuplex => "link_full_duplex",
            Self::PressurePa => "pressure_pa",
            Self::HumidityMpct => "humidity_mpct",
            Self::BusVoltageMv => "bus_voltage_mv",
            Self::CurrentMa => "current_ma",
            Self::Rpm => "rpm",
            Self::FrameCount => "frame_count",
            Self::ErrorCount => "error_count",
            Self::Custom(name) => name,
        }
    }
}

/// One read-only integer telemetry value stored on a [`DeviceEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricSlot {
    /// Telemetry metric identifier.
    pub key: MetricKey,
    /// Latest fixed-point integer reading.
    pub value: i32,
}

/// Identifier for a writable control exposed by a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlKey {
    /// Camera exposure time in microseconds.
    ExposureUs,
    /// Camera linear gain in Q8.8 fixed-point (`256` = `1.0x`).
    GainQ8,
    /// Target frame rate in tenths of a hertz (`300` = `30.0 fps`).
    FpsX10,
    /// Horizontal mirror (`0` = normal, `1` = mirrored).
    HFlip,
    /// Vertical flip (`0` = normal, `1` = flipped).
    VFlip,
    /// Streaming enable (`0` = standby, `1` = streaming).
    Streaming,
    /// Built-in test pattern index (`0` = disabled).
    TestPattern,
    /// Display or LED brightness level.
    Brightness,
    /// PWM duty cycle in permille (`0..=1000`).
    DutyPermille,
    /// Lens focus position code.
    FocusPosition,
    /// Caller-defined control name.
    Custom(&'static str),
}

impl ControlKey {
    /// Canonical wire name for HTTP/JSON settings endpoints.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExposureUs => "exposure_us",
            Self::GainQ8 => "gain_q8",
            Self::FpsX10 => "fps_x10",
            Self::HFlip => "hflip",
            Self::VFlip => "vflip",
            Self::Streaming => "streaming",
            Self::TestPattern => "test_pattern",
            Self::Brightness => "brightness",
            Self::DutyPermille => "duty_permille",
            Self::FocusPosition => "focus_position",
            Self::Custom(name) => name,
        }
    }

    /// Parses a wire control name into a well-known [`ControlKey`].
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "exposure_us" => Some(Self::ExposureUs),
            "gain_q8" => Some(Self::GainQ8),
            "fps_x10" => Some(Self::FpsX10),
            "hflip" => Some(Self::HFlip),
            "vflip" => Some(Self::VFlip),
            "streaming" => Some(Self::Streaming),
            "test_pattern" => Some(Self::TestPattern),
            "brightness" => Some(Self::Brightness),
            "duty_permille" => Some(Self::DutyPermille),
            "focus_position" => Some(Self::FocusPosition),
            _ => None,
        }
    }
}

/// Range- and step-checked writable control descriptor attached to a [`DeviceEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlDescriptor {
    /// Control identifier.
    pub key: ControlKey,
    /// Inclusive minimum valid value.
    pub min: i32,
    /// Inclusive maximum valid value.
    pub max: i32,
    /// Step increment (`>= 1`).
    pub step: i32,
    /// Default value (must lie within `[min, max]`).
    pub default_val: i32,
    /// Current staged or applied value.
    pub current: i32,
    /// When `true`, writes return `Status::NOT_PERMITTED`.
    pub read_only: bool,
    /// Set to `true` when `current` was updated via [`McuDeviceRegistry::set_control`] and awaits
    /// hardware application.
    pub dirty: bool,
}

impl ControlDescriptor {
    /// Creates a writable control descriptor, validating `min <= max`, `step >= 1`, and
    /// `min <= default_val <= max`.
    pub const fn new(
        key: ControlKey,
        min: i32,
        max: i32,
        step: i32,
        default_val: i32,
    ) -> Result<Self> {
        if min > max || step <= 0 || default_val < min || default_val > max {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            key,
            min,
            max,
            step,
            default_val,
            current: default_val,
            read_only: false,
            dirty: false,
        })
    }

    /// Creates a boolean `0..=1` toggle control descriptor.
    pub const fn toggle(key: ControlKey, default_on: bool) -> Self {
        let def = if default_on { 1 } else { 0 };
        Self {
            key,
            min: 0,
            max: 1,
            step: 1,
            default_val: def,
            current: def,
            read_only: false,
            dirty: false,
        }
    }

    /// Marks this control read-only (status-only).
    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Validates `value` against `read_only`, `[min, max]`, and `step` using overflow-free
    /// unsigned 32-bit arithmetic.
    pub const fn validate(&self, value: i32) -> Result<i32> {
        if self.read_only {
            return Err(Status::NOT_PERMITTED);
        }
        if self.min > self.max || self.step <= 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        if value < self.min || value > self.max {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.step > 1 {
            let offset = value.abs_diff(self.min);
            #[allow(clippy::manual_is_multiple_of)]
            if offset % (self.step as u32) != 0 {
                return Err(Status::INVALID_ARGUMENT);
            }
        }
        Ok(value)
    }

    /// Clamps `value` to `[min, max]` and snaps down to the nearest valid step grid point.
    pub const fn clamp(&self, value: i32) -> i32 {
        if value <= self.min {
            return self.min;
        }
        if value >= self.max {
            return self.max;
        }
        if self.step <= 1 {
            return value;
        }
        let step_u = self.step as u32;
        let offset = value.abs_diff(self.min);
        let snapped = (offset / step_u) * step_u;
        self.min.wrapping_add_unsigned(snapped)
    }
}

/// Static registration parameters passed to [`McuDeviceRegistry::register`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// Unique stable resource ID (for example `"cam0"`, `"imu0"`, `"eth0"`).
    pub id: &'static str,
    /// Hardware class.
    pub class: DeviceClass,
    /// Driver identifier string (for example `"ov5647"`, `"qmi8658"`, `"ip101"`).
    pub driver_name: &'static str,
    /// Human-readable bus attachment label (for example `"i2c0@0x36"`, `"mdio@1"`).
    pub bus_label: &'static str,
    /// Initial health state.
    pub health: DeviceHealth,
}

impl DeviceDescriptor {
    /// Creates a descriptor with empty `bus_label` and [`DeviceHealth::Unknown`].
    pub const fn new(id: &'static str, class: DeviceClass, driver_name: &'static str) -> Self {
        Self {
            id,
            class,
            driver_name,
            bus_label: "",
            health: DeviceHealth::Unknown,
        }
    }

    /// Sets the bus attachment label.
    pub const fn with_bus_label(mut self, bus_label: &'static str) -> Self {
        self.bus_label = bus_label;
        self
    }

    /// Sets the initial health state.
    pub const fn with_health(mut self, health: DeviceHealth) -> Self {
        self.health = health;
        self
    }
}

/// One registered peripheral entry inside [`McuDeviceRegistry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceEntry {
    id: &'static str,
    class: DeviceClass,
    driver_name: &'static str,
    bus_label: &'static str,
    health: DeviceHealth,
    metrics: [MetricSlot; MAX_METRICS],
    metric_len: usize,
    controls: [ControlDescriptor; MAX_CONTROLS],
    control_len: usize,
}

const EMPTY_METRIC: MetricSlot = MetricSlot {
    key: MetricKey::Custom(""),
    value: 0,
};

const EMPTY_CONTROL: ControlDescriptor = ControlDescriptor {
    key: ControlKey::Custom(""),
    min: 0,
    max: 0,
    step: 1,
    default_val: 0,
    current: 0,
    read_only: true,
    dirty: false,
};

impl DeviceEntry {
    const fn empty() -> Self {
        Self {
            id: "",
            class: DeviceClass::Generic,
            driver_name: "",
            bus_label: "",
            health: DeviceHealth::Unknown,
            metrics: [EMPTY_METRIC; MAX_METRICS],
            metric_len: 0,
            controls: [EMPTY_CONTROL; MAX_CONTROLS],
            control_len: 0,
        }
    }

    const fn from_descriptor(desc: DeviceDescriptor) -> Self {
        Self {
            id: desc.id,
            class: desc.class,
            driver_name: desc.driver_name,
            bus_label: desc.bus_label,
            health: desc.health,
            metrics: [EMPTY_METRIC; MAX_METRICS],
            metric_len: 0,
            controls: [EMPTY_CONTROL; MAX_CONTROLS],
            control_len: 0,
        }
    }

    /// Unique resource ID.
    pub const fn id(&self) -> &'static str {
        self.id
    }

    /// Hardware class.
    pub const fn class(&self) -> DeviceClass {
        self.class
    }

    /// Driver name string.
    pub const fn driver_name(&self) -> &'static str {
        self.driver_name
    }

    /// Bus attachment label.
    pub const fn bus_label(&self) -> &'static str {
        self.bus_label
    }

    /// Current health state.
    pub const fn health(&self) -> DeviceHealth {
        self.health
    }

    /// Updates this device's health state.
    pub fn set_health(&mut self, health: DeviceHealth) {
        self.health = health;
    }

    /// Active read-only telemetry slots.
    pub fn metrics(&self) -> &[MetricSlot] {
        &self.metrics[..self.metric_len]
    }

    /// Looks up the latest integer value of metric `key`.
    pub fn metric(&self, key: MetricKey) -> Option<i32> {
        let mut i = 0;
        while i < self.metric_len {
            if self.metrics[i].key == key {
                return Some(self.metrics[i].value);
            }
            i += 1;
        }
        None
    }

    /// Looks up a metric by its wire name (for example `"temp_c_x10"`).
    pub fn metric_by_name(&self, name: &str) -> Option<i32> {
        let mut i = 0;
        while i < self.metric_len {
            if self.metrics[i].key.as_str() == name {
                return Some(self.metrics[i].value);
            }
            i += 1;
        }
        None
    }

    /// Updates an existing metric slot or inserts a new one. Returns `NO_MEMORY` if all
    /// [`MAX_METRICS`] slots are occupied.
    pub fn set_metric(&mut self, key: MetricKey, value: i32) -> Result<()> {
        let mut i = 0;
        while i < self.metric_len {
            if self.metrics[i].key == key {
                self.metrics[i].value = value;
                return Ok(());
            }
            i += 1;
        }
        if self.metric_len >= MAX_METRICS {
            return Err(Status::NO_MEMORY);
        }
        self.metrics[self.metric_len] = MetricSlot { key, value };
        self.metric_len += 1;
        Ok(())
    }

    /// Convenience accessor for `MetricKey::TempCX10`.
    pub fn temp_c_x10(&self) -> Option<i32> {
        self.metric(MetricKey::TempCX10)
    }

    /// Convenience accessor for `MetricKey::RollDegX10`.
    pub fn roll_deg_x10(&self) -> Option<i32> {
        self.metric(MetricKey::RollDegX10)
    }

    /// Convenience accessor for `MetricKey::PitchDegX10`.
    pub fn pitch_deg_x10(&self) -> Option<i32> {
        self.metric(MetricKey::PitchDegX10)
    }

    /// Convenience accessor for `MetricKey::ExposureUs`.
    pub fn exposure_us(&self) -> Option<i32> {
        self.metric(MetricKey::ExposureUs)
    }

    /// Convenience accessor for `MetricKey::GainQ8`.
    pub fn gain_q8(&self) -> Option<i32> {
        self.metric(MetricKey::GainQ8)
    }

    /// Convenience accessor for `MetricKey::FpsX10`.
    pub fn fps_x10(&self) -> Option<i32> {
        self.metric(MetricKey::FpsX10)
    }

    /// Active writable control descriptors.
    pub fn controls(&self) -> &[ControlDescriptor] {
        &self.controls[..self.control_len]
    }

    /// Looks up a control descriptor by [`ControlKey`].
    pub fn control(&self, key: ControlKey) -> Option<&ControlDescriptor> {
        let mut i = 0;
        while i < self.control_len {
            if self.controls[i].key == key {
                return Some(&self.controls[i]);
            }
            i += 1;
        }
        None
    }

    /// Looks up a control descriptor by wire name (for example `"exposure_us"`).
    pub fn control_by_name(&self, name: &str) -> Option<&ControlDescriptor> {
        let mut i = 0;
        while i < self.control_len {
            if self.controls[i].key.as_str() == name {
                return Some(&self.controls[i]);
            }
            i += 1;
        }
        None
    }

    /// Attaches a new writable control descriptor. Returns `INVALID_ARGUMENT` if descriptor bounds
    /// are malformed, `BUSY` if a control with the same key already exists, or `NO_MEMORY` if all
    /// [`MAX_CONTROLS`] slots are occupied.
    pub fn add_control(&mut self, desc: ControlDescriptor) -> Result<()> {
        if desc.min > desc.max
            || desc.step <= 0
            || desc.default_val < desc.min
            || desc.default_val > desc.max
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut i = 0;
        while i < self.control_len {
            if self.controls[i].key == desc.key {
                return Err(Status::BUSY);
            }
            i += 1;
        }
        if self.control_len >= MAX_CONTROLS {
            return Err(Status::NO_MEMORY);
        }
        self.controls[self.control_len] = desc;
        self.control_len += 1;
        Ok(())
    }
}

/// Range and default limits used by [`DeviceEntry::add_standard_camera_controls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraControlLimits {
    /// Minimum exposure time in microseconds.
    pub min_exposure_us: i32,
    /// Maximum exposure time in microseconds.
    pub max_exposure_us: i32,
    /// Default exposure time in microseconds.
    pub default_exposure_us: i32,
    /// Maximum Q8.8 linear gain (`256` = `1.0x`, `4096` = `16.0x`).
    pub max_gain_q8: i32,
    /// Minimum frame rate in tenths of a hertz (`50` = `5.0 fps`).
    pub min_fps_x10: i32,
    /// Maximum frame rate in tenths of a hertz (`600` = `60.0 fps`).
    pub max_fps_x10: i32,
    /// Default frame rate in tenths of a hertz (`300` = `30.0 fps`).
    pub default_fps_x10: i32,
}

impl DeviceEntry {
    /// Registers the standard 6 camera controls (`exposure_us`, `gain_q8`, `fps_x10`, `hflip`,
    /// `vflip`, `streaming`) in one call.
    pub fn add_standard_camera_controls(&mut self, limits: CameraControlLimits) -> Result<()> {
        let exp = ControlDescriptor::new(
            ControlKey::ExposureUs,
            limits.min_exposure_us,
            limits.max_exposure_us,
            1,
            limits.default_exposure_us,
        )?;
        let gain = ControlDescriptor::new(ControlKey::GainQ8, 256, limits.max_gain_q8, 1, 256)?;
        let fps = ControlDescriptor::new(
            ControlKey::FpsX10,
            limits.min_fps_x10,
            limits.max_fps_x10,
            1,
            limits.default_fps_x10,
        )?;
        self.add_control(exp)?;
        self.add_control(gain)?;
        self.add_control(fps)?;
        self.add_control(ControlDescriptor::toggle(ControlKey::HFlip, false))?;
        self.add_control(ControlDescriptor::toggle(ControlKey::VFlip, false))?;
        self.add_control(ControlDescriptor::toggle(ControlKey::Streaming, false))?;
        Ok(())
    }
}

impl DeviceEntry {
    /// Validates `value`, updates `control.current`, and marks `control.dirty = true` for
    /// deferred hardware application.
    pub fn set_control(&mut self, key: ControlKey, value: i32) -> Result<i32> {
        let idx = self.find_control_index(key).ok_or(Status::NOT_FOUND)?;
        let valid = self.controls[idx].validate(value)?;
        self.controls[idx].current = valid;
        self.controls[idx].dirty = true;
        Ok(valid)
    }

    /// Validates `value`, invokes `apply(key, value)` against hardware, and commits `current`
    /// (with `dirty = false`) only if `apply` succeeds. On failure, previous state is preserved.
    pub fn apply_control<F>(&mut self, key: ControlKey, value: i32, mut apply: F) -> Result<i32>
    where
        F: FnMut(ControlKey, i32) -> Result<i32>,
    {
        let idx = self.find_control_index(key).ok_or(Status::NOT_FOUND)?;
        let valid = self.controls[idx].validate(value)?;
        let applied = apply(key, valid)?;
        self.controls[idx].current = applied;
        self.controls[idx].dirty = false;
        Ok(applied)
    }

    /// Synchronizes `control.current` from hardware readback without setting `dirty`.
    pub fn sync_control_value(&mut self, key: ControlKey, actual: i32) -> Result<()> {
        let idx = self.find_control_index(key).ok_or(Status::NOT_FOUND)?;
        self.controls[idx].current = actual;
        self.controls[idx].dirty = false;
        Ok(())
    }

    fn find_control_index(&self, key: ControlKey) -> Option<usize> {
        let mut i = 0;
        while i < self.control_len {
            if self.controls[i].key == key {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn take_next_dirty(&mut self) -> Option<(ControlKey, i32)> {
        let mut i = 0;
        while i < self.control_len {
            if self.controls[i].dirty {
                self.controls[i].dirty = false;
                return Some((self.controls[i].key, self.controls[i].current));
            }
            i += 1;
        }
        None
    }
}

/// Fixed-capacity, zero-allocation `#![no_std]` device inventory and control registry.
#[derive(Debug, Clone)]
pub struct McuDeviceRegistry<const N: usize> {
    entries: [DeviceEntry; N],
    len: usize,
}

impl<const N: usize> Default for McuDeviceRegistry<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> McuDeviceRegistry<N> {
    /// Creates an empty fixed-capacity registry usable in `const` and `static` contexts.
    pub const fn new() -> Self {
        Self {
            entries: [DeviceEntry::empty(); N],
            len: 0,
        }
    }

    /// Maximum number of devices this registry can hold (`N`).
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Number of currently registered devices.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no devices are registered.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` when `len() == capacity()`.
    pub const fn is_full(&self) -> bool {
        self.len >= N
    }

    /// Registers one peripheral and returns its slot index.
    ///
    /// Returns `INVALID_ARGUMENT` if `desc.id` or `desc.driver_name` is empty, `BUSY` if a
    /// device with `desc.id` is already registered, or `NO_MEMORY` when full.
    pub fn register(&mut self, desc: DeviceDescriptor) -> Result<usize> {
        if desc.id.is_empty() || desc.driver_name.is_empty() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.find_index(desc.id).is_some() {
            return Err(Status::BUSY);
        }
        if self.len >= N {
            return Err(Status::NO_MEMORY);
        }
        let idx = self.len;
        self.entries[idx] = DeviceEntry::from_descriptor(desc);
        self.len += 1;
        Ok(idx)
    }

    /// Removes the device matching `id`, preserving the order of remaining entries.
    pub fn unregister(&mut self, id: &str) -> Result<()> {
        let idx = self.find_index(id).ok_or(Status::NOT_FOUND)?;
        let last = self.len - 1;
        let mut i = idx;
        while i < last {
            self.entries[i] = self.entries[i + 1];
            i += 1;
        }
        self.entries[last] = DeviceEntry::empty();
        self.len = last;
        Ok(())
    }

    /// Looks up a registered device by `id`.
    pub fn get(&self, id: &str) -> Option<&DeviceEntry> {
        self.find_index(id).map(|i| &self.entries[i])
    }

    /// Mutably looks up a registered device by `id`.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut DeviceEntry> {
        self.find_index(id).map(|i| &mut self.entries[i])
    }

    /// Returns the registered device at slot `index`.
    pub fn get_by_index(&self, index: usize) -> Option<&DeviceEntry> {
        if index < self.len {
            Some(&self.entries[index])
        } else {
            None
        }
    }

    /// Mutably returns the registered device at slot `index`.
    pub fn get_by_index_mut(&mut self, index: usize) -> Option<&mut DeviceEntry> {
        if index < self.len {
            Some(&mut self.entries[index])
        } else {
            None
        }
    }

    /// Slice of all currently registered devices.
    pub fn as_slice(&self) -> &[DeviceEntry] {
        &self.entries[..self.len]
    }

    /// Iterates over all registered devices.
    pub fn iter(&self) -> core::slice::Iter<'_, DeviceEntry> {
        self.as_slice().iter()
    }

    /// Iterates over registered devices matching `class`.
    pub fn iter_by_class(&self, class: DeviceClass) -> impl Iterator<Item = &DeviceEntry> {
        self.as_slice()
            .iter()
            .filter(move |entry| entry.class == class)
    }

    /// Counts registered devices matching `class`.
    pub fn count_by_class(&self, class: DeviceClass) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i < self.len {
            if self.entries[i].class == class {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Updates health for device `id`.
    pub fn set_health(&mut self, id: &str, health: DeviceHealth) -> Result<()> {
        let entry = self.get_mut(id).ok_or(Status::NOT_FOUND)?;
        entry.set_health(health);
        Ok(())
    }

    /// Sets a read-only telemetry metric on device `id`.
    pub fn set_metric(&mut self, id: &str, key: MetricKey, value: i32) -> Result<()> {
        let entry = self.get_mut(id).ok_or(Status::NOT_FOUND)?;
        entry.set_metric(key, value)
    }

    /// Attaches a writable control descriptor to device `id`.
    pub fn add_control(&mut self, id: &str, desc: ControlDescriptor) -> Result<()> {
        let entry = self.get_mut(id).ok_or(Status::NOT_FOUND)?;
        entry.add_control(desc)
    }

    /// Validates and stages a control update on device `id`, marking it dirty for deferred
    /// hardware application.
    pub fn set_control(&mut self, id: &str, key: ControlKey, value: i32) -> Result<i32> {
        let entry = self.get_mut(id).ok_or(Status::NOT_FOUND)?;
        entry.set_control(key, value)
    }

    /// Validates and stages a control update addressed by wire name (for example `"exposure_us"`).
    pub fn set_control_by_name(&mut self, id: &str, name: &str, value: i32) -> Result<i32> {
        let entry = self.get_mut(id).ok_or(Status::NOT_FOUND)?;
        let mut i = 0;
        while i < entry.control_len {
            if entry.controls[i].key.as_str() == name {
                let valid = entry.controls[i].validate(value)?;
                entry.controls[i].current = valid;
                entry.controls[i].dirty = true;
                return Ok(valid);
            }
            i += 1;
        }
        Err(Status::NOT_FOUND)
    }

    /// Validates and immediately applies a control update via `apply`, committing only on success.
    pub fn apply_control<F>(
        &mut self,
        id: &str,
        key: ControlKey,
        value: i32,
        apply: F,
    ) -> Result<i32>
    where
        F: FnMut(ControlKey, i32) -> Result<i32>,
    {
        let entry = self.get_mut(id).ok_or(Status::NOT_FOUND)?;
        entry.apply_control(key, value, apply)
    }

    /// Pops the next pending dirty control across all registered devices (`(device_id, key, val)`).
    pub fn take_next_dirty(&mut self) -> Option<(&'static str, ControlKey, i32)> {
        let mut i = 0;
        while i < self.len {
            if let Some((key, value)) = self.entries[i].take_next_dirty() {
                return Some((self.entries[i].id, key, value));
            }
            i += 1;
        }
        None
    }

    fn find_index(&self, id: &str) -> Option<usize> {
        let mut i = 0;
        while i < self.len {
            if self.entries[i].id == id {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_descriptor_validates_and_clamps_without_overflow() {
        assert_eq!(
            ControlDescriptor::new(ControlKey::ExposureUs, 100, 50, 1, 75).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
        assert_eq!(
            ControlDescriptor::new(ControlKey::ExposureUs, 0, 100, 0, 50).unwrap_err(),
            Status::INVALID_ARGUMENT
        );

        let desc = ControlDescriptor::new(ControlKey::ExposureUs, 100, 1000, 50, 500).unwrap();
        assert_eq!(desc.validate(100), Ok(100));
        assert_eq!(desc.validate(550), Ok(550));
        assert_eq!(desc.validate(525), Err(Status::INVALID_ARGUMENT));
        assert_eq!(desc.validate(99), Err(Status::INVALID_ARGUMENT));
        assert_eq!(desc.validate(1001), Err(Status::INVALID_ARGUMENT));
        assert_eq!(desc.clamp(50), 100);
        assert_eq!(desc.clamp(549), 500);
        assert_eq!(desc.clamp(2000), 1000);

        let ro = desc.with_read_only(true);
        assert_eq!(ro.validate(500), Err(Status::NOT_PERMITTED));

        // Signed extreme span without overflow.
        let wide = ControlDescriptor::new(ControlKey::Custom("bias"), -1000, 1000, 25, 0).unwrap();
        assert_eq!(wide.validate(-975), Ok(-975));
        assert_eq!(wide.clamp(-960), -975);
    }

    #[test]
    fn class_health_metric_and_control_wire_names() {
        assert_eq!(DeviceClass::Camera.as_str(), "camera");
        assert_eq!(DeviceClass::Imu.as_str(), "imu");
        assert_eq!(DeviceClass::TempSensor.as_str(), "temp_sensor");
        assert_eq!(DeviceClass::Display.as_str(), "display");
        assert_eq!(DeviceClass::Touch.as_str(), "touch");
        assert_eq!(DeviceClass::NetworkPhy.as_str(), "network_phy");
        assert_eq!(DeviceClass::IoExpander.as_str(), "io_expander");
        assert_eq!(DeviceHealth::Healthy.as_str(), "healthy");
        assert_eq!(MetricKey::TempCX10.as_str(), "temp_c_x10");
        assert_eq!(
            ControlKey::from_name("exposure_us"),
            Some(ControlKey::ExposureUs)
        );
        assert_eq!(ControlKey::from_name("unknown"), None);
    }
}
