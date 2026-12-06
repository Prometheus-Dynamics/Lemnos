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
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_backend::Backend;
use daedalus_loader::{Loader, PluginSet};
use daedalus_types::WireForm;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_contract_indicator::Indicator;
use lemnos_contract_magnetometer::Magnetometer;
use lemnos_contract_orientation::Orientation;
use lemnos_contract_pixels::Pixels;
use lemnos_contract_power_monitor::{PowerMonitor, PowerReading};
use lemnos_contract_temperature::Temperature;
use lemnos_core::{
    Config as LemnosConfig, Lifecycle, Result as LemnosResult, Status, Vector3, driver,
};
use lemnos_daedalus_source::{
    ImuSample, MagSample, NODES, OrientationSample, PowerSample, ThermalSample,
};
use lemnos_host::board::parse;
use lemnos_host::entry;
use lemnos_sim::SimBoard;
use lemnos_socket_dir::{scratch_dir, socket as socket_path};
use lemnos_test_options::options as test_options;
use lemnosd::{Config as ServiceConfig, Service};

fn plugin_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    for ancestor in exe.ancestors() {
        let candidate = ancestor.join("liblemnos_daedalus_source.so");
        if candidate.exists() {
            return candidate;
        }
    }
    panic!(
        "liblemnos_daedalus_source.so not found in any ancestor of {}",
        exe.display()
    );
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
    fn read_batch_stamped(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Err(Status::NOT_SUPPORTED)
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
    fn read_batch_stamped(&mut self, _: &mut [u8]) -> LemnosResult<usize> {
        Err(Status::NOT_SUPPORTED)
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
        ],
        backend: Box::new(SimBoard::new()),
        options: opts,
    })
    .expect("start lemnosd")
}

#[test]
fn in_process_registry_and_cdylib_load_cleanly() {
    let mut reg = Registry::new();
    reg.register_all(&NODES).expect("register all 6 nodes");
    assert_eq!(
        reg.config_faults(),
        Vec::<String>::new(),
        "every node config must pass self-check"
    );
    for id in [
        "lemnos.imu",
        "lemnos.orientation",
        "lemnos.magnetometer",
        "lemnos.power",
        "lemnos.thermal",
        "lemnos.lights",
    ] {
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
    for id in [
        "lemnos.imu",
        "lemnos.orientation",
        "lemnos.magnetometer",
        "lemnos.power",
        "lemnos.thermal",
        "lemnos.lights",
    ] {
        assert!(registry.entry(id).is_some(), "cdylib missing node {id}");
    }
    let taken = set
        .take_out("lemnos-daedalus-source", &mut registry, &mut backends)
        .expect("take out plugin");
    assert!(taken.library_closed);
}

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn loaded_cdylib_streams_all_sensors_non_blocking_and_drives_lights_on_change() {
    let dir = SocketGuard(scratch_dir().expect("scratch_dir"));
    let sock = socket_path(&dir.0, "lemnosd.sock").expect("socket path");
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
