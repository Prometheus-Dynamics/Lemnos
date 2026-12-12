//! Proves steady-state ticks of all `lemnos-daedalus-source` nodes perform zero heap allocations.

use daedalus::prelude::*;
use daedalus_cpu::CpuBackend;
use lemnos_daedalus_source::NODES;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn config_consts(socket: &str, device: &str) -> String {
    format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{socket}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "{device}"}}}}]}}}}"#
    )
}

#[test]
fn steady_state_sensor_and_lights_ticks_allocate_nothing() {
    let mut registry = Registry::new();
    registry.register_all(&NODES).expect("register nodes");

    // Use a non-existent socket path: background feeds stay in backoff without interfering, and
    // steady-state ticks read the local snapshot + compare cached sink inputs.
    let sock = "/tmp/lemnos-daedalus-alloc-unused.sock";
    let lights_consts = format!(
        r#"{{"config": {{"type": "struct", "value": [{{"name": "socket", "value": {{"type": "str", "value": "{sock}"}}}}, {{"name": "device", "value": {{"type": "str", "value": "lights"}}}}]}}, "r": {{"type": "int", "value": 10}}, "g": {{"type": "int", "value": 20}}, "b": {{"type": "int", "value": 30}}, "pattern": {{"type": "str", "value": ""}}}}"#
    );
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
                  "updated": "bool"
                }}
              }},
              {{"id": "lemnos.imu", "consts": {}}},
              {{"id": "lemnos.orientation", "consts": {}}},
              {{"id": "lemnos.magnetometer", "consts": {}}},
              {{"id": "lemnos.power", "consts": {}}},
              {{"id": "lemnos.thermal", "consts": {}}},
              {{"id": "lemnos.lights", "consts": {lights_consts}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "sample"}}, "to": {{"node": 0, "port": "imu"}}}},
              {{"from": {{"node": 2, "port": "sample"}}, "to": {{"node": 0, "port": "ori"}}}},
              {{"from": {{"node": 3, "port": "sample"}}, "to": {{"node": 0, "port": "mag"}}}},
              {{"from": {{"node": 4, "port": "sample"}}, "to": {{"node": 0, "port": "pwr"}}}},
              {{"from": {{"node": 5, "port": "sample"}}, "to": {{"node": 0, "port": "therm"}}}},
              {{"from": {{"node": 6, "port": "updated"}}, "to": {{"node": 0, "port": "updated"}}}}
            ]
          }}
        }}"#,
        config_consts(sock, "imu"),
        config_consts(sock, "orientation"),
        config_consts(sock, "magnetometer"),
        config_consts(sock, "power"),
        config_consts(sock, "cpu-thermal"),
    );

    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &[&CpuBackend], &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    // Warmup tick spawns workers and initializes all state caches.
    host.step().expect("warmup");
    let _ = host.host().take_value("imu");
    let _ = host.host().take_value("ori");
    let _ = host.host().take_value("mag");
    let _ = host.host().take_value("pwr");
    let _ = host.host().take_value("therm");
    let _ = host.host().take_value("updated");

    // Thread-local `allocations` counts strictly allocations on the Daedalus tick thread.
    let ((), delta) = allocations(|| {
        for _ in 0..200 {
            host.step().expect("steady step");
            let _ = host.host().take_value("imu");
            let _ = host.host().take_value("ori");
            let _ = host.host().take_value("mag");
            let _ = host.host().take_value("pwr");
            let _ = host.host().take_value("therm");
            let _ = host.host().take_value("updated");
        }
    });
    assert_eq!(
        delta, 0,
        "expected 0 heap allocations across 200 steady-state ticks, got {delta}"
    );
}

#[test]
fn steady_state_imu_batch_ticks_allocate_nothing() {
    // The batch node refills the one batch it keeps; once the host has let go of the last one,
    // a tick allocates nothing.
    let mut registry = Registry::new();
    registry.register_all(&NODES).expect("register nodes");
    let sock = "/tmp/lemnos-daedalus-alloc-unused.sock";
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
        config_consts(sock, "imu"),
    );
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &[&CpuBackend], &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");
    host.step().expect("warmup");
    let _ = host.host().take_value("batch");
    let ((), delta) = allocations(|| {
        for _ in 0..200 {
            host.step().expect("steady step");
            let _ = host.host().take_value("batch");
        }
    });
    assert_eq!(
        delta, 0,
        "expected 0 heap allocations across 200 steady-state batch ticks, got {delta}"
    );
}
