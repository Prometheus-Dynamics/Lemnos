//! Daedalus CPU nodes exported by `liblemnos_daedalus_source.so`.

use daedalus_cpu_author::Ctx;
use daedalus_derive::{NodeConfig, Type};
use daedalus_macros::node;
use daedalus_registry::NodeRecord;

use crate::feed::{
    DEFAULT_SOCKET, LightsWorker, SampleFeed, run_imu_feed, run_mag_feed, run_orientation_feed,
    run_power_feed, run_thermal_feed,
};
use crate::types::{ImuSample, MagSample, OrientationSample, PowerSample, ThermalSample};

/// Configuration for [`IMU_NODE`] (`lemnos.imu`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:imu_config")]
pub struct ImuConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "imu", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for ImuConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "imu".to_owned(),
        }
    }
}

/// Persistent per-node state for [`IMU_NODE`].
#[derive(Default)]
pub struct ImuState {
    feed: Option<SampleFeed<ImuSample>>,
}

impl std::fmt::Debug for ImuState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImuState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking latest IMU sample from `lemnosd` (`accelerometer/1` + `gyroscope/1`).
#[node(
    id = "lemnos.imu",
    summary = "Read latest 6-axis IMU sample from lemnosd without blocking",
    inputs(config = ImuConfig),
    outputs(sample),
    state(ImuState),
    metrics(valid = "count")
)]
fn imu(config: &ImuConfig, state: &mut ImuState, ctx: &Ctx) -> ImuSample {
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        return ImuSample::default();
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, &config.device));
    if needs_spawn {
        state.feed = Some(SampleFeed::spawn(
            "lemnos-daedalus-imu",
            config.socket.clone(),
            config.device.clone(),
            run_imu_feed,
        ));
    }
    let sample = state
        .feed
        .as_ref()
        .map_or_else(ImuSample::default, SampleFeed::snapshot);
    if sample.valid {
        ctx.metric(ImuMetric::Valid, 1);
    }
    sample
}

/// Configuration for [`ORIENTATION_NODE`] (`lemnos.orientation`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:orientation_config")]
pub struct OrientationConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "orientation", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for OrientationConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "orientation".to_owned(),
        }
    }
}

/// Persistent per-node state for [`ORIENTATION_NODE`].
#[derive(Default)]
pub struct OrientationState {
    feed: Option<SampleFeed<OrientationSample>>,
}

impl std::fmt::Debug for OrientationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrientationState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking latest fused orientation from `lemnosd` (`orientation/1`).
#[node(
    id = "lemnos.orientation",
    summary = "Read latest fused orientation from lemnosd without blocking",
    inputs(config = OrientationConfig),
    outputs(sample),
    state(OrientationState),
    metrics(valid = "count")
)]
fn orientation(
    config: &OrientationConfig,
    state: &mut OrientationState,
    ctx: &Ctx,
) -> OrientationSample {
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        return OrientationSample::default();
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, &config.device));
    if needs_spawn {
        state.feed = Some(SampleFeed::spawn(
            "lemnos-daedalus-ori",
            config.socket.clone(),
            config.device.clone(),
            run_orientation_feed,
        ));
    }
    let sample = state
        .feed
        .as_ref()
        .map_or_else(OrientationSample::default, SampleFeed::snapshot);
    if sample.valid {
        ctx.metric(OrientationMetric::Valid, 1);
    }
    sample
}

/// Configuration for [`MAGNETOMETER_NODE`] (`lemnos.magnetometer`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:mag_config")]
pub struct MagConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "magnetometer", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for MagConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "magnetometer".to_owned(),
        }
    }
}

/// Persistent per-node state for [`MAGNETOMETER_NODE`].
#[derive(Default)]
pub struct MagState {
    feed: Option<SampleFeed<MagSample>>,
}

impl std::fmt::Debug for MagState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MagState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking latest magnetometer field (µT) from `lemnosd` (`magnetometer/1`).
#[node(
    id = "lemnos.magnetometer",
    summary = "Read latest magnetometer field (uT) from lemnosd without blocking",
    inputs(config = MagConfig),
    outputs(sample),
    state(MagState),
    metrics(valid = "count")
)]
fn magnetometer(config: &MagConfig, state: &mut MagState, ctx: &Ctx) -> MagSample {
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        return MagSample::default();
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, &config.device));
    if needs_spawn {
        state.feed = Some(SampleFeed::spawn(
            "lemnos-daedalus-mag",
            config.socket.clone(),
            config.device.clone(),
            run_mag_feed,
        ));
    }
    let sample = state
        .feed
        .as_ref()
        .map_or_else(MagSample::default, SampleFeed::snapshot);
    if sample.valid {
        ctx.metric(MagnetometerMetric::Valid, 1);
    }
    sample
}

/// Configuration for [`POWER_NODE`] (`lemnos.power`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:power_config")]
pub struct PowerConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "power", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "power".to_owned(),
        }
    }
}

/// Persistent per-node state for [`POWER_NODE`].
#[derive(Default)]
pub struct PowerState {
    feed: Option<SampleFeed<PowerSample>>,
}

impl std::fmt::Debug for PowerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking latest power rail reading from `lemnosd` (`power-monitor/1`).
#[node(
    id = "lemnos.power",
    summary = "Read latest power rail telemetry from lemnosd without blocking",
    inputs(config = PowerConfig),
    outputs(sample),
    state(PowerState),
    metrics(valid = "count")
)]
fn power(config: &PowerConfig, state: &mut PowerState, ctx: &Ctx) -> PowerSample {
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        return PowerSample::default();
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, &config.device));
    if needs_spawn {
        state.feed = Some(SampleFeed::spawn(
            "lemnos-daedalus-pwr",
            config.socket.clone(),
            config.device.clone(),
            run_power_feed,
        ));
    }
    let sample = state
        .feed
        .as_ref()
        .map_or_else(PowerSample::default, SampleFeed::snapshot);
    if sample.valid {
        ctx.metric(PowerMetric::Valid, 1);
    }
    sample
}

/// Configuration for [`THERMAL_NODE`] (`lemnos.thermal`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:thermal_config")]
pub struct ThermalConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "cpu-thermal", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for ThermalConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "cpu-thermal".to_owned(),
        }
    }
}

/// Persistent per-node state for [`THERMAL_NODE`].
#[derive(Default)]
pub struct ThermalState {
    feed: Option<SampleFeed<ThermalSample>>,
}

impl std::fmt::Debug for ThermalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThermalState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking latest temperature reading (°C) from `lemnosd` (`temperature/1`).
#[node(
    id = "lemnos.thermal",
    summary = "Read latest temperature (C) from lemnosd without blocking",
    inputs(config = ThermalConfig),
    outputs(sample),
    state(ThermalState),
    metrics(valid = "count")
)]
fn thermal(config: &ThermalConfig, state: &mut ThermalState, ctx: &Ctx) -> ThermalSample {
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        return ThermalSample::default();
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, &config.device));
    if needs_spawn {
        state.feed = Some(SampleFeed::spawn(
            "lemnos-daedalus-therm",
            config.socket.clone(),
            config.device.clone(),
            run_thermal_feed,
        ));
    }
    let sample = state
        .feed
        .as_ref()
        .map_or_else(ThermalSample::default, SampleFeed::snapshot);
    if sample.valid {
        ctx.metric(ThermalMetric::Valid, 1);
    }
    sample
}

/// Configuration for [`LIGHTS_NODE`] (`lemnos.lights`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:lights_config")]
pub struct LightsConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "lights", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for LightsConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "lights".to_owned(),
        }
    }
}

/// Persistent per-node state for [`LIGHTS_NODE`].
#[derive(Default)]
pub struct LightsState {
    worker: Option<LightsWorker>,
    last_rgb: Option<(u8, u8, u8)>,
    last_pattern: String,
    has_sent: bool,
}

impl std::fmt::Debug for LightsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LightsState")
            .field("active", &self.worker.is_some())
            .field("last_rgb", &self.last_rgb)
            .finish()
    }
}

/// Non-blocking sink node driving board indicator states (`pattern`) or solid RGB pixels on change.
/// Emits `updated = true` on ticks where a new command was submitted to `lemnosd`.
#[node(
    id = "lemnos.lights",
    summary = "Drive board lights via lemnosd on change without blocking",
    inputs(
        config = LightsConfig,
        port(name = "r", default = 0, description = "Red channel (0..=255)"),
        port(name = "g", default = 0, description = "Green channel (0..=255)"),
        port(name = "b", default = 0, description = "Blue channel (0..=255)"),
        port(
            name = "pattern",
            default = "",
            description = "Indicator state name (empty = drive RGB pixels)"
        )
    ),
    outputs(updated),
    state(LightsState),
    metrics(updates = "count")
)]
fn lights(
    config: &LightsConfig,
    r: u8,
    g: u8,
    b: u8,
    pattern: &str,
    state: &mut LightsState,
    ctx: &Ctx,
) -> bool {
    if config.socket.is_empty() || config.device.is_empty() {
        state.worker = None;
        state.has_sent = false;
        return false;
    }
    let needs_spawn = !state
        .worker
        .as_ref()
        .is_some_and(|w| w.matches(&config.socket, &config.device));
    if needs_spawn {
        state.worker = Some(LightsWorker::spawn(
            config.socket.clone(),
            config.device.clone(),
        ));
        state.has_sent = false;
    }
    let changed =
        !state.has_sent || state.last_rgb != Some((r, g, b)) || state.last_pattern != pattern;
    if !changed {
        return false;
    }
    state.last_rgb = Some((r, g, b));
    state.last_pattern.clear();
    state.last_pattern.push_str(pattern);
    state.has_sent = true;
    if let Some(worker) = state.worker.as_ref() {
        worker.submit(r, g, b, pattern);
        ctx.metric(LightsMetric::Updates, 1);
        return true;
    }
    false
}

/// Every node exported by `lemnos-daedalus-source`.
pub const NODES: [&NodeRecord; 6] = [
    &IMU_NODE,
    &ORIENTATION_NODE,
    &MAGNETOMETER_NODE,
    &POWER_NODE,
    &THERMAL_NODE,
    &LIGHTS_NODE,
];

daedalus_cpu_plugin::export_nodes!("lemnos-daedalus-source", NODES);
