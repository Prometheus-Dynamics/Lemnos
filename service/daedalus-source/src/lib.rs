//! Daedalus `cdylib` plugin exposing `lemnosd` sensors and indicator/pixel lights as non-blocking
//! graph nodes with zero steady-state tick allocations.
//!
//! Exported nodes (`liblemnos_daedalus_source.so`):
//!
//! - `lemnos.imu` -> `lemnos:imu_sample` ([`ImuSample`])
//! - `lemnos.orientation` -> `lemnos:orientation` ([`OrientationSample`])
//! - `lemnos.magnetometer` -> `lemnos:magnetometer` ([`MagSample`])
//! - `lemnos.power` -> `lemnos:power_sample` ([`PowerSample`])
//! - `lemnos.thermal` -> `lemnos:thermal_sample` ([`ThermalSample`])
//! - `lemnos.lights` (sink) <- `r: u8`, `g: u8`, `b: u8`, `pattern: &str`

mod feed;
mod nodes;
mod types;

pub use nodes::{
    IMU_NODE, ImuConfig, ImuState, LIGHTS_NODE, LightsConfig, LightsState, MAGNETOMETER_NODE,
    MagConfig, MagState, NODES, ORIENTATION_NODE, OrientationConfig, OrientationState, POWER_NODE,
    PowerConfig, PowerState, THERMAL_NODE, ThermalConfig, ThermalState,
};
pub use types::{ImuSample, MagSample, OrientationSample, PowerSample, ThermalSample};
