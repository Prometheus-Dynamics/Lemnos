//! End-to-end integration tests for `lemnos-daedalus-source` (`liblemnos_daedalus_source.so`).
//!
//! Proves:
//! - all 6 nodes register cleanly with zero config faults;
//! - loading `liblemnos_daedalus_source.so` via `daedalus_loader::Loader` + `PluginSet` works and
//!   unloads (`library_closed == true`) cleanly with no dangling threads;
//! - every sensor source is non-blocking when `lemnosd` is absent (`valid == false` in < 5 ms),
//!   connects automatically once `lemnosd` starts, delivers exact SI/unit-converted `WireForm`
//!   samples for all 5 sensor types, and drops back to `valid == false` if `lemnosd` stops;
//! - `lemnos.lights` drives RGB pixels on change only and switches to `indicator/1` named patterns.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_backend::Backend;
use daedalus_loader::{Loader, PluginSet};
use daedalus_types::WireForm;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_fan_control::{FanControl, Settings as FanSettings, State as FanState};
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_contract_indicator::Indicator;
use lemnos_contract_magnetometer::Magnetometer;
use lemnos_contract_orientation::Orientation;
use lemnos_contract_pixels::Pixels;
use lemnos_contract_power_monitor::{PowerMonitor, PowerReading};
use lemnos_contract_temperature::Temperature;
use lemnos_core::{
    Config as LemnosConfig, Description, Item, Lifecycle, MethodId, Result as LemnosResult, Status,
    Unit, Vector3, driver,
};
use lemnos_daedalus_source::{
    ImuBatch, ImuReading, ImuSample, MagSample, NODES, OrientationSample, PowerSample,
    ThermalSample,
};
use lemnos_host::board::parse;
use lemnos_host::entry;
use lemnos_sim::SimBoard;
use lemnos_socket_dir::{scratch_dir, socket as socket_path};
use lemnos_test_options::options as test_options;
use lemnosd::{Config as ServiceConfig, Service};

/// The plugin library this test run built. `cargo test` writes it only under
/// `build/lemnos-daedalus-source/*/out/` beside an ancestor of the test program; `cargo build` also
/// copies it up beside that ancestor, and a test run does not refresh that copy, so an old one can
/// sit nearer than the one just built. So the newest under `build/` wins, and the copy is used
/// only when there is none.
fn plugin_cdylib() -> PathBuf {
    const NAME: &str = "liblemnos_daedalus_source.so";
    let exe = std::env::current_exe().expect("current_exe");
    let newest = |paths: Vec<PathBuf>| {
        paths
            .into_iter()
            .filter_map(|path| {
                let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
                Some((modified, path))
            })
            .max()
            .map(|(_, path)| path)
    };
    let built: Vec<PathBuf> = exe
        .ancestors()
        .filter_map(|ancestor| {
            std::fs::read_dir(ancestor.join("build/lemnos-daedalus-source")).ok()
        })
        .flat_map(|units| {
            units
                .flatten()
                .map(|unit| unit.path().join("out").join(NAME))
                .collect::<Vec<_>>()
        })
        .collect();
    newest(built)
        .or_else(|| newest(exe.ancestors().map(|a| a.join(NAME)).collect()))
        .unwrap_or_else(|| panic!("{NAME} not found near {}", exe.display()))
}

fn config_consts(socket: &str, device: &str) -> String {
    format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{socket}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "{device}"}}}}]}}}}"#
    )
}

fn take_wire<T: WireForm>(host: &mut LoadedHost, port: &str) -> T {
    let val = host
        .host()
        .take_value(port)
        .expect("take_value")
        .unwrap_or_else(|| panic!("port `{port}` emitted no value"));
    let bytes = val
        .bytes()
        .unwrap_or_else(|| panic!("port `{port}` value is not WireForm bytes"));
    T::read_cell(bytes).unwrap_or_else(|| panic!("decode WireForm `{port}`"))
}

/// Takes and drops one value from each of the dynamic graph's outputs that a step fills, so a loop
/// that steps without reading them all cannot fill an edge (64 deep) and stop the graph.
fn drain_outputs(host: &mut LoadedHost) {
    for port in [
        "devices_json",
        "fan_json",
        "fan_ts",
        "fan_valid",
        "temp_json",
        "temp_ts",
        "temp_valid",
        "hold_ok",
        "enable_ok",
    ] {
        let _ = host.host().take_value(port).expect("take_value");
    }
}

fn feed_lights(host: &mut LoadedHost, r: u8, g: u8, b: u8, pattern: &str) {
    let io = host.host();
    io.feed_inline("r", &[r]).unwrap();
    io.feed_inline("g", &[g]).unwrap();
    io.feed_inline("b", &[b]).unwrap();
    let pat = pattern.to_owned();
    let mut buf = [0u8; 64];
    let n = pat.write_cell(&mut buf);
    io.feed_inline("pattern", &buf[..n]).unwrap();
}

#[driver("fake-imu", provides = [Accelerometer, Gyroscope, Temperature])]
struct FakeImu {}

impl Lifecycle for FakeImu {
    type Needs = FakeImuNeeds;
    fn start(_: FakeImuNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self {})
    }
}

/// The stamped batches the fake IMU hands out: each call, up to three samples more, numbered on from
/// the last, `at_ns` a millisecond per number and x the number. The accelerometer's stamps say tick
/// time, the gyroscope's the model, so the test sees each mode carried.
static ACCEL_NEXT: AtomicU64 = AtomicU64::new(0);
static GYRO_NEXT: AtomicU64 = AtomicU64::new(0);

fn fake_batch(next: &AtomicU64, tick_time: bool, into: &mut [u8]) -> LemnosResult<usize> {
    use lemnos_core::{Encode, Writer};
    let room = into.len() / lemnos_contract_gyroscope::STAMPED_RECORD_LEN;
    let mut out = Writer::new(into);
    for _ in 0..room.min(3) {
        let k = next.fetch_add(1, Ordering::SeqCst);
        u8::from(tick_time).encode(&mut out)?;
        lemnos_contract_gyroscope::Sample {
            at_ns: 1_000_000 * (k + 1),
            value: Vector3 {
                x: k as f32,
                y: -(k as f32),
                z: 0.5,
            },
        }
        .encode(&mut out)?;
    }
    Ok(out.len())
}

impl Accelerometer for FakeImu {
    fn read(&mut self) -> LemnosResult<Vector3> {
        Ok(Vector3 {
            x: 0.25,
            y: -0.5,
            z: 9.81,
        })
    }
    fn read_batch(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Err(Status::NOT_SUPPORTED)
    }
    fn read_batch_stamped(&mut self, into: &mut [u8]) -> LemnosResult<usize> {
        fake_batch(&ACCEL_NEXT, true, into)
    }
    fn calibration(&mut self) -> LemnosResult<u32> {
        Ok(0)
    }
}

impl Gyroscope for FakeImu {
    fn read(&mut self) -> LemnosResult<Vector3> {
        Ok(Vector3 {
            x: 0.01,
            y: -0.02,
            z: 0.03,
        })
    }
    fn read_batch(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Err(Status::NOT_SUPPORTED)
    }
    fn read_batch_stamped(&mut self, into: &mut [u8]) -> LemnosResult<usize> {
        fake_batch(&GYRO_NEXT, false, into)
    }
    fn calibration(&mut self) -> LemnosResult<u32> {
        Ok(0)
    }
}

impl Temperature for FakeImu {
    fn read(&mut self) -> LemnosResult<f32> {
        Ok(31.5)
    }
}

#[driver("fake-ori", provides = [Orientation])]
struct FakeOri {}

impl Lifecycle for FakeOri {
    type Needs = FakeOriNeeds;
    fn start(_: FakeOriNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self {})
    }
}

impl Orientation for FakeOri {
    fn read(&mut self) -> LemnosResult<Vector3> {
        Ok(Vector3 {
            x: 0.1,
            y: -0.2,
            z: 0.5,
        })
    }
}

#[driver("fake-mag", provides = [Magnetometer])]
struct FakeMag {}

impl Lifecycle for FakeMag {
    type Needs = FakeMagNeeds;
    fn start(_: FakeMagNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self {})
    }
}

impl Magnetometer for FakeMag {
    fn read(&mut self) -> LemnosResult<Vector3> {
        // Tesla: (20, -10, 45) uT.
        Ok(Vector3 {
            x: 20e-6,
            y: -10e-6,
            z: 45e-6,
        })
    }
    fn read_stamped(&mut self) -> LemnosResult<lemnos_contract_magnetometer::Sample> {
        Err(Status::NOT_SUPPORTED)
    }
    fn calibration(&mut self) -> LemnosResult<u32> {
        Ok(0)
    }
}

#[driver("fake-power", provides = [PowerMonitor, Temperature])]
struct FakePower {}

impl Lifecycle for FakePower {
    type Needs = FakePowerNeeds;
    fn start(_: FakePowerNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self {})
    }
}

impl PowerMonitor for FakePower {
    fn read(&mut self) -> LemnosResult<PowerReading> {
        Ok(PowerReading {
            bus_v: 5.15,
            shunt_v: 0.004,
            current_a: 0.42,
            power_w: 2.163,
        })
    }
}

impl Temperature for FakePower {
    fn read(&mut self) -> LemnosResult<f32> {
        Ok(39.25)
    }
}

#[driver("fake-therm", provides = [Temperature])]
struct FakeTherm {}

impl Lifecycle for FakeTherm {
    type Needs = FakeThermNeeds;
    fn start(_: FakeThermNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self {})
    }
}

impl Temperature for FakeTherm {
    fn read(&mut self) -> LemnosResult<f32> {
        Ok(47.5)
    }
}

#[derive(Default)]
struct LightsLog {
    show_calls: AtomicU32,
    release_calls: AtomicU32,
    last_frame: Mutex<Vec<u8>>,
    last_state: Mutex<String>,
}

fn lights_log() -> &'static LightsLog {
    static LOG: OnceLock<LightsLog> = OnceLock::new();
    LOG.get_or_init(LightsLog::default)
}

#[driver("fake-lights", provides = [Indicator, Pixels])]
struct FakeLights {
    staged: Vec<u8>,
}

impl Lifecycle for FakeLights {
    type Needs = FakeLightsNeeds;
    fn start(_: FakeLightsNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self { staged: Vec::new() })
    }
}

impl Pixels for FakeLights {
    fn pixel_count(&mut self) -> LemnosResult<u16> {
        Ok(4)
    }
    fn set(&mut self, _offset: u16, pixels: &[u8]) -> LemnosResult<()> {
        self.staged.clear();
        self.staged.extend_from_slice(pixels);
        Ok(())
    }
    fn show(&mut self) -> LemnosResult<()> {
        *lights_log().last_frame.lock().unwrap() = self.staged.clone();
        lights_log().show_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Indicator for FakeLights {
    fn set(&mut self, state: &str, _progress: u16) -> LemnosResult<()> {
        *lights_log().last_state.lock().unwrap() = state.to_owned();
        Ok(())
    }
    fn states(&mut self, into: &mut [u8]) -> LemnosResult<usize> {
        let s = b"idle,connected,failed";
        into[..s.len()].copy_from_slice(s);
        Ok(s.len())
    }
    fn locate(&mut self, _seconds: u16) -> LemnosResult<()> {
        *lights_log().last_state.lock().unwrap() = "locate".to_owned();
        Ok(())
    }
    fn locating(&mut self) -> LemnosResult<bool> {
        Ok(false)
    }
    fn release(&mut self) -> LemnosResult<()> {
        lights_log().release_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn layer(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Ok(0)
    }
    fn state(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Ok(0)
    }
    fn pattern(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Ok(0)
    }
    fn brightness(&mut self) -> LemnosResult<u8> {
        Ok(255)
    }
    fn progress(&mut self) -> LemnosResult<Option<u16>> {
        Ok(None)
    }
    fn frame(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Ok(0)
    }
    fn hold_ceiling(&mut self, _: u8) -> LemnosResult<()> {
        Ok(())
    }
    fn release_ceiling(&mut self) -> LemnosResult<()> {
        Ok(())
    }
    fn ceiling(&mut self) -> LemnosResult<Option<u8>> {
        Ok(None)
    }
    fn ceiling_holder(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Ok(0)
    }
}

struct FanLog {
    hold_calls: AtomicU32,
    enable_calls: AtomicU32,
    state: Mutex<FanState>,
    enabled: Mutex<bool>,
}

impl Default for FanLog {
    fn default() -> Self {
        Self {
            hold_calls: AtomicU32::new(0),
            enable_calls: AtomicU32::new(0),
            state: Mutex::new(FanState {
                demand: 425,
                duty: 425,
                degraded: false,
                source: Some(2),
                held: false,
            }),
            enabled: Mutex::new(true),
        }
    }
}

fn fan_log() -> &'static FanLog {
    static LOG: OnceLock<FanLog> = OnceLock::new();
    LOG.get_or_init(FanLog::default)
}

#[driver("fake-fan-ctrl", provides = [FanControl])]
struct FakeFanCtrl {}

impl Lifecycle for FakeFanCtrl {
    type Needs = FakeFanCtrlNeeds;
    fn start(_: FakeFanCtrlNeeds, _: &LemnosConfig<'_>) -> LemnosResult<Self> {
        Ok(Self {})
    }

    fn describe(&self, out: &mut Description) {
        let state_method = MethodId {
            contract: 0,
            method: 1,
        };
        out.add(
            Item::value("duty", state_method)
                .unit(Unit::One, -3)
                .field("duty"),
        );
        out.add(
            Item::value("demand", state_method)
                .unit(Unit::One, -3)
                .field("demand"),
        );
    }
}

impl FanControl for FakeFanCtrl {
    fn state(&mut self) -> LemnosResult<FanState> {
        Ok(*fan_log().state.lock().unwrap())
    }
    fn settings(&mut self) -> LemnosResult<FanSettings> {
        Ok(FanSettings::default())
    }
    fn set_settings(&mut self, _: FanSettings) -> LemnosResult<()> {
        Ok(())
    }
    fn curve(&mut self, _: u8, _: &mut [u8]) -> LemnosResult<usize> {
        Ok(0)
    }
    fn set_curve(&mut self, _: u8, _: &[u8]) -> LemnosResult<()> {
        Ok(())
    }
    fn hold(&mut self, duty: i32, _ms: u32) -> LemnosResult<()> {
        let mut st = fan_log().state.lock().unwrap();
        st.duty = duty;
        st.held = true;
        fan_log().hold_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn release_hold(&mut self) -> LemnosResult<()> {
        fan_log().state.lock().unwrap().held = false;
        Ok(())
    }
    fn set_enabled(&mut self, enabled: bool) -> LemnosResult<()> {
        *fan_log().enabled.lock().unwrap() = enabled;
        fan_log().enable_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn start_fake_lemnosd(socket: PathBuf) -> Service {
    let board = parse(
        r#"
format = "lemnos.board"
schema_version = 1
[board]
id = "sim-board"
[[devices]]
id = "imu"
driver = "fake-imu"
[[devices]]
id = "orientation"
driver = "fake-ori"
[[devices]]
id = "magnetometer"
driver = "fake-mag"
[[devices]]
id = "power"
driver = "fake-power"
[[devices]]
id = "cpu-thermal"
driver = "fake-therm"
[[devices]]
id = "lights"
driver = "fake-lights"
[[devices]]
id = "fan-ctrl"
driver = "fake-fan-ctrl"
"#,
    )
    .expect("parse board");
    let mut opts = test_options();
    opts.read_floor = Duration::from_millis(10);
    Service::start(ServiceConfig {
        socket,
        name: "sim-board".to_owned(),
        board,
        drivers: vec![
            entry::<FakeImu>(),
            entry::<FakeOri>(),
            entry::<FakeMag>(),
            entry::<FakePower>(),
            entry::<FakeTherm>(),
            entry::<FakeLights>(),
            entry::<FakeFanCtrl>(),
        ],
        backend: Box::new(SimBoard::new()),
        options: opts,
    })
    .expect("start lemnosd")
}

#[test]
fn in_process_registry_and_cdylib_load_cleanly() {
    let mut reg = Registry::new();
    reg.register_all(&NODES).expect("register all 10 nodes");
    assert_eq!(
        reg.config_faults(),
        Vec::<String>::new(),
        "every node config must pass self-check"
    );
    let expected_ids = [
        "lemnos.imu",
        "lemnos.imu_batch",
        "lemnos.orientation",
        "lemnos.magnetometer",
        "lemnos.power",
        "lemnos.thermal",
        "lemnos.lights",
        "lemnos.read",
        "lemnos.write",
        "lemnos.catalog",
    ];
    for id in expected_ids {
        assert!(reg.entry(id).is_some(), "missing node {id}");
    }

    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(plugin_cdylib())
        .expect("open liblemnos_daedalus_source.so");
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add");
    for id in expected_ids {
        assert!(registry.entry(id).is_some(), "cdylib missing node {id}");
    }
    let taken = set
        .take_out("lemnos-daedalus-source", &mut registry, &mut backends)
        .expect("take out plugin");
    assert!(taken.library_closed);
}

fn scratch_guard() -> core::mem::DropGuard<PathBuf, fn(PathBuf)> {
    core::mem::DropGuard::new(scratch_dir().expect("scratch_dir"), |dir| {
        let _ = std::fs::remove_dir_all(dir);
    })
}

#[test]
fn loaded_cdylib_streams_all_sensors_non_blocking_and_drives_lights_on_change() {
    let dir = scratch_guard();
    let sock = socket_path(&dir, "lemnosd.sock").expect("socket path");
    let sock_str = sock.to_str().expect("utf8 path");

    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(plugin_cdylib())
        .expect("open liblemnos_daedalus_source.so");
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add");

    let graph_json = format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{
                  "imu": "lemnos:imu_sample",
                  "ori": "lemnos:orientation",
                  "mag": "lemnos:magnetometer",
                  "pwr": "lemnos:power_sample",
                  "therm": "lemnos:thermal_sample",
                  "r": "u8",
                  "g": "u8",
                  "b": "u8",
                  "pattern": "string"
                }}
              }},
              {{"id": "lemnos.imu", "consts": {}}},
              {{"id": "lemnos.orientation", "consts": {}}},
              {{"id": "lemnos.magnetometer", "consts": {}}},
              {{"id": "lemnos.power", "consts": {}}},
              {{"id": "lemnos.thermal", "consts": {}}},
              {{"id": "lemnos.lights", "consts": {}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "sample"}}, "to": {{"node": 0, "port": "imu"}}}},
              {{"from": {{"node": 2, "port": "sample"}}, "to": {{"node": 0, "port": "ori"}}}},
              {{"from": {{"node": 3, "port": "sample"}}, "to": {{"node": 0, "port": "mag"}}}},
              {{"from": {{"node": 4, "port": "sample"}}, "to": {{"node": 0, "port": "pwr"}}}},
              {{"from": {{"node": 5, "port": "sample"}}, "to": {{"node": 0, "port": "therm"}}}},
              {{"from": {{"node": 0, "port": "r"}}, "to": {{"node": 6, "port": "r"}}}},
              {{"from": {{"node": 0, "port": "g"}}, "to": {{"node": 6, "port": "g"}}}},
              {{"from": {{"node": 0, "port": "b"}}, "to": {{"node": 6, "port": "b"}}}},
              {{"from": {{"node": 0, "port": "pattern"}}, "to": {{"node": 6, "port": "pattern"}}}}
            ]
          }}
        }}"#,
        config_consts(sock_str, "imu"),
        config_consts(sock_str, "orientation"),
        config_consts(sock_str, "magnetometer"),
        config_consts(sock_str, "power"),
        config_consts(sock_str, "cpu-thermal"),
        config_consts(sock_str, "lights"),
    );

    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse graph").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load host");

    // 1. Before lemnosd exists: tick must be strictly non-blocking and emit valid == false.
    feed_lights(&mut host, 255, 64, 16, "");
    let t0 = Instant::now();
    host.step().expect("offline step");
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "tick stalled while lemnosd was absent: {:?}",
        t0.elapsed()
    );
    assert!(!take_wire::<ImuSample>(&mut host, "imu").valid);
    assert!(!take_wire::<OrientationSample>(&mut host, "ori").valid);
    assert!(!take_wire::<MagSample>(&mut host, "mag").valid);
    assert!(!take_wire::<PowerSample>(&mut host, "pwr").valid);
    assert!(!take_wire::<ThermalSample>(&mut host, "therm").valid);

    // 2. Start lemnosd: background feeds connect automatically and emit valid SI/unit samples.
    let service = start_fake_lemnosd(sock.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut imu, mut ori, mut mag, mut pwr, mut therm) = (
        ImuSample::default(),
        OrientationSample::default(),
        MagSample::default(),
        PowerSample::default(),
        ThermalSample::default(),
    );
    while Instant::now() < deadline {
        feed_lights(&mut host, 255, 64, 16, "");
        host.step().expect("online step");
        imu = take_wire(&mut host, "imu");
        ori = take_wire(&mut host, "ori");
        mag = take_wire(&mut host, "mag");
        pwr = take_wire(&mut host, "pwr");
        therm = take_wire(&mut host, "therm");
        if imu.valid
            && ori.valid
            && mag.valid
            && pwr.valid
            && therm.valid
            && lights_log().show_calls.load(Ordering::SeqCst) >= 1
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    assert!(imu.valid && imu.timestamp_ns > 0);
    assert!((imu.ax - 0.25).abs() < 1e-5);
    assert!((imu.ay + 0.5).abs() < 1e-5);
    assert!((imu.az - 9.81).abs() < 1e-4);
    assert!((imu.gx - 0.01).abs() < 1e-5);
    assert!((imu.gy + 0.02).abs() < 1e-5);
    assert!((imu.gz - 0.03).abs() < 1e-5);

    assert!(ori.valid && ori.timestamp_ns > 0);
    assert!((ori.roll - 0.1).abs() < 1e-5);
    assert!((ori.pitch + 0.2).abs() < 1e-5);
    assert!((ori.yaw - 0.5).abs() < 1e-5);
    let qnorm = ori.qw * ori.qw + ori.qx * ori.qx + ori.qy * ori.qy + ori.qz * ori.qz;
    assert!((qnorm - 1.0).abs() < 1e-9, "quaternion norm {qnorm}");

    assert!(mag.valid && mag.timestamp_ns > 0);
    assert!((mag.mx - 20.0).abs() < 1e-3, "mx={}", mag.mx);
    assert!((mag.my + 10.0).abs() < 1e-3, "my={}", mag.my);
    assert!((mag.mz - 45.0).abs() < 1e-3, "mz={}", mag.mz);

    assert!(pwr.valid && pwr.timestamp_ns > 0);
    assert!((pwr.voltage_v - 5.15).abs() < 1e-4);
    assert!((pwr.current_a - 0.42).abs() < 1e-4);
    assert!((pwr.power_w - 2.163).abs() < 1e-4);

    assert!(therm.valid && therm.timestamp_ns > 0);
    assert!((therm.temp_c - 47.5).abs() < 1e-4);

    // 3. Verify lights RGB frame landed and does NOT re-send across unchanged ticks.
    assert_eq!(
        *lights_log().last_frame.lock().unwrap(),
        vec![
            255, 64, 16, 0, 255, 64, 16, 0, 255, 64, 16, 0, 255, 64, 16, 0
        ]
    );
    let shows_before = lights_log().show_calls.load(Ordering::SeqCst);
    for _ in 0..20 {
        feed_lights(&mut host, 255, 64, 16, "");
        host.step().expect("unchanged lights step");
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        lights_log().show_calls.load(Ordering::SeqCst),
        shows_before,
        "lights must not re-write when RGB/pattern are unchanged"
    );

    // 4. Switch to named indicator pattern: releases pixels layer and sets state.
    feed_lights(&mut host, 255, 64, 16, "connected");
    host.step().expect("pattern step");
    let wait_pat = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_pat {
        if *lights_log().last_state.lock().unwrap() == "connected" {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*lights_log().last_state.lock().unwrap(), "connected");
    assert!(lights_log().release_calls.load(Ordering::SeqCst) >= 1);

    // 5. Stop lemnosd: feeds drop back to valid == false without blocking ticks.
    drop(service);
    let down_deadline = Instant::now() + Duration::from_secs(2);
    let mut imu_invalid = false;
    while Instant::now() < down_deadline {
        feed_lights(&mut host, 255, 64, 16, "connected");
        host.step().expect("post-stop step");
        if !take_wire::<ImuSample>(&mut host, "imu").valid {
            imu_invalid = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        imu_invalid,
        "imu must report valid == false after lemnosd stops"
    );

    // 6. Drop host (joins all background threads) and cleanly unload cdylib.
    drop(host);
    let taken = set
        .take_out("lemnos-daedalus-source", &mut registry, &mut backends)
        .expect("unload plugin");
    assert!(taken.library_closed);
}

fn feed_str(host: &mut LoadedHost, port: &str, value: &str) {
    let owned = value.to_owned();
    let mut buf = vec![0u8; value.len() + 32];
    let n = owned.write_cell(&mut buf);
    host.host().feed_shared(port, Arc::from(&buf[..n])).unwrap();
}

#[test]
fn loaded_cdylib_dynamic_catalog_read_and_write_nodes_work_end_to_end() {
    let dir = scratch_guard();
    let sock = socket_path(&dir, "lemnosd.sock").expect("socket path");
    let sock_str = sock.to_str().expect("utf8 path");

    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(plugin_cdylib())
        .expect("open liblemnos_daedalus_source.so");
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add");

    let catalog_consts = format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{sock_str}"}}}}, {{"name": "refresh_ms", "value": {{"type": "int", "value": 100}}}}]}}}}"#
    );
    let read_fan_consts = format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{sock_str}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "fan-ctrl"}}}}, {{"name": "contract", "value": {{"type": "str", "value": ""}}}}, {{"name": "period_us", "value": {{"type": "int", "value": 20000}}}}]}}}}"#
    );
    let read_temp_consts = format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{sock_str}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "cpu-thermal"}}}}, {{"name": "contract", "value": {{"type": "str", "value": "temperature/1"}}}}, {{"name": "period_us", "value": {{"type": "int", "value": 20000}}}}]}}}}"#
    );
    let write_hold_consts = format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{sock_str}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "fan-ctrl"}}}}, {{"name": "contract", "value": {{"type": "str", "value": "fan-control/1"}}}}, {{"name": "method", "value": {{"type": "str", "value": "hold"}}}}]}}}}"#
    );
    let write_enable_consts = format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{sock_str}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "fan-ctrl"}}}}, {{"name": "contract", "value": {{"type": "str", "value": ""}}}}, {{"name": "method", "value": {{"type": "str", "value": "8"}}}}]}}}}"#
    );

    let graph_json = format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{
                  "devices_json": "string",
                  "fan_json": "string",
                  "fan_ts": "u64",
                  "fan_valid": "bool",
                  "temp_json": "string",
                  "temp_ts": "u64",
                  "temp_valid": "bool",
                  "hold_payload": "string",
                  "hold_ok": "bool",
                  "enable_payload": "string",
                  "enable_ok": "bool"
                }}
              }},
              {{"id": "lemnos.catalog", "consts": {catalog_consts}}},
              {{"id": "lemnos.read", "consts": {read_fan_consts}}},
              {{"id": "lemnos.read", "consts": {read_temp_consts}}},
              {{"id": "lemnos.write", "consts": {write_hold_consts}}},
              {{"id": "lemnos.write", "consts": {write_enable_consts}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "devices_json"}}, "to": {{"node": 0, "port": "devices_json"}}}},
              {{"from": {{"node": 2, "port": "value_json"}}, "to": {{"node": 0, "port": "fan_json"}}}},
              {{"from": {{"node": 2, "port": "timestamp_ns"}}, "to": {{"node": 0, "port": "fan_ts"}}}},
              {{"from": {{"node": 2, "port": "valid"}}, "to": {{"node": 0, "port": "fan_valid"}}}},
              {{"from": {{"node": 3, "port": "value_json"}}, "to": {{"node": 0, "port": "temp_json"}}}},
              {{"from": {{"node": 3, "port": "timestamp_ns"}}, "to": {{"node": 0, "port": "temp_ts"}}}},
              {{"from": {{"node": 3, "port": "valid"}}, "to": {{"node": 0, "port": "temp_valid"}}}},
              {{"from": {{"node": 0, "port": "hold_payload"}}, "to": {{"node": 4, "port": "payload_json"}}}},
              {{"from": {{"node": 4, "port": "ok"}}, "to": {{"node": 0, "port": "hold_ok"}}}},
              {{"from": {{"node": 0, "port": "enable_payload"}}, "to": {{"node": 5, "port": "payload_json"}}}},
              {{"from": {{"node": 5, "port": "ok"}}, "to": {{"node": 0, "port": "enable_ok"}}}}
            ]
          }}
        }}"#
    );

    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse graph").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load host");

    // 1. Offline: strictly non-blocking, catalog == "[]", reads valid == false, writes ok == false.
    let hold_cmd = r#"{"duty": 750, "ms": 5000}"#;
    let enable_cmd = "false";
    feed_str(&mut host, "hold_payload", hold_cmd);
    feed_str(&mut host, "enable_payload", enable_cmd);
    let t0 = Instant::now();
    host.step().expect("offline step");
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "dynamic nodes stalled while lemnosd was absent: {:?}",
        t0.elapsed()
    );
    assert_eq!(take_wire::<String>(&mut host, "devices_json"), "[]");
    assert!(!take_wire::<bool>(&mut host, "fan_valid"));
    assert!(!take_wire::<bool>(&mut host, "temp_valid"));
    assert!(!take_wire::<bool>(&mut host, "hold_ok"));
    assert!(!take_wire::<bool>(&mut host, "enable_ok"));

    // 2. Start lemnosd: catalog discovers all devices, read decodes arbitrary contracts, write calls methods.
    let service = start_fake_lemnosd(sock.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut catalog_json, mut fan_json, mut temp_json) =
        (String::new(), String::new(), String::new());
    let (mut fan_ts, mut temp_ts) = (0u64, 0u64);
    let (mut fan_valid, mut temp_valid, mut hold_ok, mut enable_ok) = (false, false, false, false);

    while Instant::now() < deadline {
        feed_str(&mut host, "hold_payload", hold_cmd);
        feed_str(&mut host, "enable_payload", enable_cmd);
        host.step().expect("online step");
        catalog_json = take_wire(&mut host, "devices_json");
        fan_json = take_wire(&mut host, "fan_json");
        fan_ts = take_wire(&mut host, "fan_ts");
        fan_valid = take_wire(&mut host, "fan_valid");
        temp_json = take_wire(&mut host, "temp_json");
        temp_ts = take_wire(&mut host, "temp_ts");
        temp_valid = take_wire(&mut host, "temp_valid");
        hold_ok = take_wire(&mut host, "hold_ok");
        enable_ok = take_wire(&mut host, "enable_ok");
        if catalog_json.contains("\"fan-ctrl\"")
            && fan_valid
            && fan_json.contains("\"duty\":750")
            && temp_valid
            // The simulated board's clock starts at 0: a read made at once is stamped 0. Wait for
            // a stamped one, which is what is checked below.
            && temp_ts > 0
            && hold_ok
            && enable_ok
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    assert!(
        catalog_json.contains("\"name\":\"fan-ctrl\"")
            && catalog_json.contains("\"tag\":\"fan-control/1\"")
            && catalog_json.contains("\"name\":\"hold\"")
            && catalog_json.contains("\"name\":\"cpu-thermal\""),
        "unexpected catalog_json: {catalog_json}"
    );
    assert!(fan_valid && fan_ts > 0, "fan read did not become valid");
    assert!(
        fan_json.contains("\"contract\":\"fan-control/1\"")
            && fan_json.contains("\"duty\":750")
            && fan_json.contains("\"held\":true")
            && fan_json.contains("\"source\":2")
            && fan_json.contains("\"items\":{\"duty\":{\"value\":0.75}"),
        "unexpected fan_json: {fan_json}"
    );
    assert!(temp_valid && temp_ts > 0, "temp read did not become valid");
    assert!(
        temp_json.contains("\"contract\":\"temperature/1\"")
            && temp_json.contains("\"value\":47.5"),
        "unexpected temp_json: {temp_json}"
    );
    assert!(hold_ok && enable_ok);
    assert!(!*fan_log().enabled.lock().unwrap());

    // 3. Change-only write: 20 ticks with identical payloads must NOT re-call lemnosd.
    let holds_before = fan_log().hold_calls.load(Ordering::SeqCst);
    let enables_before = fan_log().enable_calls.load(Ordering::SeqCst);
    for _ in 0..20 {
        feed_str(&mut host, "hold_payload", hold_cmd);
        feed_str(&mut host, "enable_payload", enable_cmd);
        host.step().expect("unchanged write step");
        drain_outputs(&mut host);
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fan_log().hold_calls.load(Ordering::SeqCst), holds_before);
    assert_eq!(
        fan_log().enable_calls.load(Ordering::SeqCst),
        enables_before
    );

    // 4. Stop lemnosd: reads invalidate and catalog resets to "[]".
    drop(service);
    let down_deadline = Instant::now() + Duration::from_secs(2);
    let mut went_down = false;
    while Instant::now() < down_deadline {
        feed_str(&mut host, "hold_payload", hold_cmd);
        feed_str(&mut host, "enable_payload", enable_cmd);
        host.step().expect("post-stop step");
        let cat = take_wire::<String>(&mut host, "devices_json");
        let fv = take_wire::<bool>(&mut host, "fan_valid");
        // The rest are not looked at here, but each step fills them: lemnosd's going may take
        // many steps to read on a loaded machine.
        for port in [
            "fan_json",
            "fan_ts",
            "temp_json",
            "temp_ts",
            "temp_valid",
            "hold_ok",
            "enable_ok",
        ] {
            let _ = host.host().take_value(port).expect("take_value");
        }
        if cat == "[]" && !fv {
            went_down = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        went_down,
        "dynamic nodes must invalidate when lemnosd stops"
    );

    // 5. Drop host and cleanly unload cdylib.
    drop(host);
    let taken = set
        .take_out("lemnos-daedalus-source", &mut registry, &mut backends)
        .expect("unload plugin");
    assert!(taken.library_closed);
}

/// Checks one sensor's readings, gathered over many ticks: every sample the fake handed out, each
/// once, in order, with its stamp, value and mode.
fn every_sample_once_in_order(name: &str, readings: &[ImuReading], model: bool) {
    assert!(
        readings.len() >= 30,
        "{name}: only {} samples",
        readings.len()
    );
    let first = readings[0].x as u64;
    for (i, r) in readings.iter().enumerate() {
        let k = first + i as u64;
        assert_eq!(
            r.x as u64, k,
            "{name}: sample {i} is number {}, want {k}",
            r.x
        );
        assert_eq!(r.at_ns, 1_000_000 * (k + 1), "{name}: sample {k}'s stamp");
        assert_eq!(r.y, -(k as f64), "{name}: sample {k}'s y");
        assert_eq!(r.z, 0.5, "{name}: sample {k}'s z");
        assert_eq!(r.model, model, "{name}: sample {k}'s stamp mode");
    }
}

#[test]
fn loaded_cdylib_imu_batch_gives_every_stamped_sample_once_with_the_sensors_apart() {
    let dir = scratch_guard();
    let sock = socket_path(&dir, "lemnosd.sock").expect("socket path");
    let sock_str = sock.to_str().expect("utf8 path");

    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(plugin_cdylib())
        .expect("open liblemnos_daedalus_source.so");
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add");
    let graph_json = format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge", "port_types": {{"batch": "lemnos:imu_batch"}}}},
              {{"id": "lemnos.imu_batch", "consts": {}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "batch"}}, "to": {{"node": 0, "port": "batch"}}}}
            ]
          }}
        }}"#,
        config_consts(sock_str, "imu"),
    );
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse graph").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load host");

    // Without lemnosd the tick does not wait, and says the batches are not being read.
    let t0 = Instant::now();
    host.step().expect("offline step");
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "{:?}",
        t0.elapsed()
    );
    let offline = take_wire::<ImuBatch>(&mut host, "batch");
    assert!(!offline.valid && offline.gyro.is_empty() && offline.accel.is_empty());

    let service = start_fake_lemnosd(sock.clone());
    let (mut gyro, mut accel) = (Vec::new(), Vec::new());
    let deadline = Instant::now() + Duration::from_secs(10);
    while (gyro.len() < 60 || accel.len() < 60) && Instant::now() < deadline {
        host.step().expect("step");
        let batch = take_wire::<ImuBatch>(&mut host, "batch");
        assert_eq!(batch.lost, 0, "the graph kept up, so nothing was dropped");
        if batch.valid {
            gyro.extend_from_slice(&batch.gyro);
            accel.extend_from_slice(&batch.accel);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    every_sample_once_in_order("gyro", &gyro, true);
    every_sample_once_in_order("accel", &accel, false);
    drop(host);
    drop(service);
}
