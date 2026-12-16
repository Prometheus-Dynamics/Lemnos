//! Daedalus CPU nodes exported by `liblemnos_daedalus_source.so`.

use std::sync::Arc;

use daedalus_cpu_author::Ctx;
use daedalus_derive::{NodeConfig, Type};
use daedalus_macros::node;
use daedalus_registry::NodeRecord;

use crate::feed::{
    BatchFeed, CatalogFeed, DEFAULT_CATALOG_REFRESH_MS, DEFAULT_READ_PERIOD_US, DEFAULT_SOCKET,
    GenericReadFeed, GenericWriteWorker, LightsWorker, SampleFeed, run_imu_feed, run_mag_feed,
    run_orientation_feed, run_power_feed, run_thermal_feed,
};
use crate::types::{ImuBatch, ImuSample, MagSample, OrientationSample, PowerSample, ThermalSample};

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
    label = "IMU Sensor",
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

/// Configuration for [`IMU_BATCH_NODE`] (`lemnos.imu_batch`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:imu_batch_config")]
pub struct ImuBatchConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "imu", description = "Device id on lemnosd")]
    pub device: String,
}

impl Default for ImuBatchConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: "imu".to_owned(),
        }
    }
}

/// Persistent per-node state for [`IMU_BATCH_NODE`]: the feed, and the batch it refills in place.
#[derive(Default)]
pub struct ImuBatchState {
    feed: Option<BatchFeed>,
    batch: Arc<ImuBatch>,
}

impl std::fmt::Debug for ImuBatchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImuBatchState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Every stamped IMU sample since the last tick, from `lemnosd`'s `read_batch_stamped` on
/// `accelerometer/1` and `gyroscope/1`. The device needs its FIFO on (`fifo = true`). A background
/// thread reads the batches; the node never blocks. The batch it returns is refilled in place, so a
/// tick allocates nothing once its lists have grown, while the readers of the last one have let go.
#[node(
    id = "lemnos.imu_batch",
    label = "IMU Batches",
    summary = "Every stamped accelerometer and gyroscope sample since the last tick, kept apart",
    inputs(config = ImuBatchConfig),
    outputs(batch),
    state(ImuBatchState),
    metrics(samples = "count", lost = "count")
)]
fn imu_batch(config: &ImuBatchConfig, state: &mut ImuBatchState, ctx: &Ctx) -> Arc<ImuBatch> {
    let batch = Arc::make_mut(&mut state.batch);
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        batch.gyro.clear();
        batch.accel.clear();
        batch.lost = 0;
        batch.valid = false;
        return Arc::clone(&state.batch);
    }
    if !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, &config.device))
    {
        state.feed = Some(BatchFeed::spawn(
            config.socket.clone(),
            config.device.clone(),
        ));
    }
    if let Some(feed) = &state.feed {
        feed.take(batch);
    }
    ctx.metric(
        ImuBatchMetric::Samples,
        (batch.gyro.len() + batch.accel.len()) as u64,
    );
    if batch.lost > 0 {
        ctx.metric(ImuBatchMetric::Lost, u64::from(batch.lost));
    }
    Arc::clone(&state.batch)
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
    label = "IMU Orientation",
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
    label = "Magnetometer",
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
    label = "Power Monitor",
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
    label = "Temperature",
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
    label = "Board Lights",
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

/// Configuration for [`READ_DEVICE_NODE`] (`lemnos.read`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:read_config")]
pub struct ReadConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "", description = "Device id on lemnosd")]
    pub device: String,
    #[port(
        default = "",
        description = "Contract tag (e.g. temperature/1); empty auto-picks the first readable contract"
    )]
    pub contract: String,
    #[port(
        default = 50_000,
        min = 1_000,
        description = "Subscription period in microseconds (at least 1 ms)"
    )]
    pub period_us: u64,
}

impl Default for ReadConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: String::new(),
            contract: String::new(),
            period_us: DEFAULT_READ_PERIOD_US,
        }
    }
}

/// Persistent per-node state for [`READ_DEVICE_NODE`].
#[derive(Default)]
pub struct ReadState {
    feed: Option<GenericReadFeed>,
}

impl std::fmt::Debug for ReadState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking generic subscriber decoding any `lemnosd` device contract to self-describing JSON.
#[node(
    id = "lemnos.read",
    label = "Read Device",
    summary = "Subscribe to any lemnosd device/contract dynamically as JSON without blocking",
    inputs(config = ReadConfig),
    outputs(value_json, timestamp_ns, valid),
    state(ReadState),
    metrics(valid = "count")
)]
fn read_device(config: &ReadConfig, state: &mut ReadState, ctx: &Ctx) -> (String, u64, bool) {
    if config.socket.is_empty() || config.device.is_empty() {
        state.feed = None;
        return (String::new(), 0, false);
    }
    let needs_spawn = !state.feed.as_ref().is_some_and(|feed| {
        feed.matches(
            &config.socket,
            &config.device,
            &config.contract,
            config.period_us,
        )
    });
    if needs_spawn {
        state.feed = Some(GenericReadFeed::spawn(
            config.socket.clone(),
            config.device.clone(),
            config.contract.clone(),
            config.period_us,
        ));
    }
    let snap = state
        .feed
        .as_ref()
        .map_or_else(Default::default, GenericReadFeed::snapshot);
    if snap.valid {
        ctx.metric(ReadDeviceMetric::Valid, 1);
    }
    (snap.value_json, snap.timestamp_ns, snap.valid)
}

/// Configuration for [`WRITE_DEVICE_NODE`] (`lemnos.write`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:write_config")]
pub struct WriteConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(default = "", description = "Device id on lemnosd")]
    pub device: String,
    #[port(
        default = "",
        description = "Contract tag (empty searches contracts for the method)"
    )]
    pub contract: String,
    #[port(
        default = "",
        description = "Method name from describe() or numeric method id"
    )]
    pub method: String,
}

impl Default for WriteConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            device: String::new(),
            contract: String::new(),
            method: String::new(),
        }
    }
}

/// Persistent per-node state for [`WRITE_DEVICE_NODE`].
#[derive(Default)]
pub struct WriteState {
    worker: Option<GenericWriteWorker>,
    last_payload: String,
    has_sent: bool,
}

impl std::fmt::Debug for WriteState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteState")
            .field("active", &self.worker.is_some())
            .field("has_sent", &self.has_sent)
            .finish()
    }
}

/// Non-blocking change-only generic actuator/command sink calling any `lemnosd` method from JSON.
#[node(
    id = "lemnos.write",
    label = "Write Device",
    summary = "Invoke any lemnosd device method from JSON on change without blocking",
    inputs(
        config = WriteConfig,
        port(
            name = "payload_json",
            default = "",
            description = "JSON arguments matching the method parameters"
        )
    ),
    outputs(ok),
    state(WriteState),
    metrics(updates = "count")
)]
fn write_device(
    config: &WriteConfig,
    payload_json: &str,
    state: &mut WriteState,
    ctx: &Ctx,
) -> bool {
    if config.socket.is_empty() || config.device.is_empty() || config.method.is_empty() {
        state.worker = None;
        state.has_sent = false;
        return false;
    }
    let needs_spawn = !state.worker.as_ref().is_some_and(|w| {
        w.matches(
            &config.socket,
            &config.device,
            &config.contract,
            &config.method,
        )
    });
    if needs_spawn {
        state.worker = Some(GenericWriteWorker::spawn(
            config.socket.clone(),
            config.device.clone(),
            config.contract.clone(),
            config.method.clone(),
        ));
        state.has_sent = false;
    }
    let changed = !state.has_sent || state.last_payload != payload_json;
    if changed {
        state.last_payload.clear();
        state.last_payload.push_str(payload_json);
        state.has_sent = true;
        if let Some(worker) = state.worker.as_ref() {
            worker.submit(payload_json);
            ctx.metric(WriteDeviceMetric::Updates, 1);
        }
    }
    state
        .worker
        .as_ref()
        .is_some_and(GenericWriteWorker::last_ok)
}

/// Configuration for [`CATALOG_NODE`] (`lemnos.catalog`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("lemnos:catalog_config")]
pub struct CatalogConfig {
    #[port(
        default = "/run/lemnos/lemnosd.sock",
        description = "Path to the lemnosd Unix socket"
    )]
    pub socket: String,
    #[port(
        default = 1_000,
        min = 50,
        description = "Refresh interval in milliseconds, at least 50 (events refresh earlier)"
    )]
    pub refresh_ms: u64,
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            socket: DEFAULT_SOCKET.to_owned(),
            refresh_ms: DEFAULT_CATALOG_REFRESH_MS,
        }
    }
}

/// Persistent per-node state for [`CATALOG_NODE`].
#[derive(Default)]
pub struct CatalogState {
    feed: Option<CatalogFeed>,
}

impl std::fmt::Debug for CatalogState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

/// Non-blocking runtime discovery node listing all live `lemnosd` devices, contracts, and items.
#[node(
    id = "lemnos.catalog",
    label = "Device Catalog",
    summary = "List live lemnosd devices, contracts, methods, and items as JSON without blocking",
    inputs(config = CatalogConfig),
    outputs(devices_json),
    state(CatalogState)
)]
fn catalog(config: &CatalogConfig, state: &mut CatalogState) -> String {
    if config.socket.is_empty() {
        state.feed = None;
        return "[]".to_owned();
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|feed| feed.matches(&config.socket, config.refresh_ms));
    if needs_spawn {
        state.feed = Some(CatalogFeed::spawn(config.socket.clone(), config.refresh_ms));
    }
    state
        .feed
        .as_ref()
        .map_or_else(|| "[]".to_owned(), CatalogFeed::snapshot)
}

/// Every node exported by `lemnos-daedalus-source`.
pub const NODES: [&NodeRecord; 10] = [
    &IMU_NODE,
    &IMU_BATCH_NODE,
    &ORIENTATION_NODE,
    &MAGNETOMETER_NODE,
    &POWER_NODE,
    &THERMAL_NODE,
    &LIGHTS_NODE,
    &READ_DEVICE_NODE,
    &WRITE_DEVICE_NODE,
    &CATALOG_NODE,
];

daedalus_cpu_plugin::export_nodes!("lemnos-daedalus-source", NODES);
