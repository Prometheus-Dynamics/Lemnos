//! Daedalus `cdylib` plugin exposing `lemnosd` sensors, indicators, and runtime-discovered
//! devices as non-blocking graph nodes.
//!
//! Exported nodes (`liblemnos_daedalus_source.so`):
//!
//! Fast-path zero-alloc typed nodes:
//! - `lemnos.imu` -> `lemnos:imu_sample` ([`ImuSample`]): the newest sample only
//! - `lemnos.imu_batch` -> `lemnos:imu_batch` ([`ImuBatch`]): every stamped sample since the
//!   last tick, accelerometer and gyroscope apart (`lemnos:imu_reading`, [`ImuReading`]), each
//!   stamped on CLOCK_MONOTONIC, in the board's axes; the device's FIFO must be on
//! - `lemnos.orientation` -> `lemnos:orientation` ([`OrientationSample`])
//! - `lemnos.magnetometer` -> `lemnos:magnetometer` ([`MagSample`])
//! - `lemnos.power` -> `lemnos:power_sample` ([`PowerSample`])
//! - `lemnos.thermal` -> `lemnos:thermal_sample` ([`ThermalSample`])
//! - `lemnos.lights` (sink) <- `r: u8`, `g: u8`, `b: u8`, `pattern: &str` -> `updated: bool`
//!
//! Generic runtime-discovered nodes (driven solely by `lemnosd` `list()` + `describe()`):
//! - `lemnos.read` -> `(value_json: String, timestamp_ns: u64, valid: bool)`
//! - `lemnos.write` (sink) <- `payload_json: &str` -> `ok: bool`
//! - `lemnos.catalog` -> `devices_json: String`

mod dynamic;
mod feed;
mod nodes;
mod types;

pub use feed::IMU_BATCH_HOLD;
pub use nodes::{
    CATALOG_NODE, CatalogConfig, CatalogState, IMU_BATCH_NODE, IMU_NODE, ImuBatchConfig,
    ImuBatchState, ImuConfig, ImuState, LIGHTS_NODE, LightsConfig, LightsState, MAGNETOMETER_NODE,
    MagConfig, MagState, NODES, ORIENTATION_NODE, OrientationConfig, OrientationState, POWER_NODE,
    PowerConfig, PowerState, READ_DEVICE_NODE, ReadConfig, ReadState, THERMAL_NODE, ThermalConfig,
    ThermalState, WRITE_DEVICE_NODE, WriteConfig, WriteState,
};
pub use types::{
    ImuBatch, ImuReading, ImuSample, MagSample, OrientationSample, PowerSample, ThermalSample,
};
