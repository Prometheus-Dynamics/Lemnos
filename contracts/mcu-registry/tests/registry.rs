use lemnos_contract_mcu_registry::{
    CameraControlLimits, ControlDescriptor, ControlKey, DeviceClass, DeviceDescriptor,
    DeviceHealth, MAX_CONTROLS, MAX_METRICS, McuDeviceRegistry, MetricKey, Status,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn register_query_filter_and_unregister_devices() {
    let mut reg: McuDeviceRegistry<8> = McuDeviceRegistry::new();
    assert!(reg.is_empty());
    assert_eq!(reg.capacity(), 8);

    // Reject empty ID or driver name.
    assert_eq!(
        reg.register(DeviceDescriptor::new("", DeviceClass::Camera, "ov5647"))
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        reg.register(DeviceDescriptor::new("cam0", DeviceClass::Camera, ""))
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let cam_idx = reg
        .register(
            DeviceDescriptor::new("cam0", DeviceClass::Camera, "ov5647")
                .with_bus_label("i2c0@0x36")
                .with_health(DeviceHealth::Healthy),
        )
        .unwrap();
    assert_eq!(cam_idx, 0);

    // Duplicate ID rejected.
    assert_eq!(
        reg.register(DeviceDescriptor::new("cam0", DeviceClass::Camera, "imx219"))
            .unwrap_err(),
        Status::BUSY
    );

    reg.register(
        DeviceDescriptor::new("imu0", DeviceClass::Imu, "qmi8658")
            .with_bus_label("i2c0@0x6b")
            .with_health(DeviceHealth::Healthy),
    )
    .unwrap();
    reg.register(
        DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101")
            .with_bus_label("mdio@1")
            .with_health(DeviceHealth::Healthy),
    )
    .unwrap();
    reg.register(
        DeviceDescriptor::new("temp0", DeviceClass::TempSensor, "tmp117")
            .with_bus_label("i2c0@0x48"),
    )
    .unwrap();
    reg.register(DeviceDescriptor::new(
        "disp0",
        DeviceClass::Display,
        "jd9365",
    ))
    .unwrap();
    reg.register(DeviceDescriptor::new("touch0", DeviceClass::Touch, "gt911"))
        .unwrap();
    reg.register(DeviceDescriptor::new(
        "exio0",
        DeviceClass::IoExpander,
        "aw9523",
    ))
    .unwrap();
    reg.register(DeviceDescriptor::new("cam1", DeviceClass::Camera, "ov9782"))
        .unwrap();

    assert!(reg.is_full());
    assert_eq!(reg.len(), 8);
    assert_eq!(reg.count_by_class(DeviceClass::Camera), 2);
    assert_eq!(
        reg.register(DeviceDescriptor::new("extra", DeviceClass::Generic, "none"))
            .unwrap_err(),
        Status::NO_MEMORY
    );

    // Unregister compacts without losing ordering.
    reg.unregister("temp0").unwrap();
    assert_eq!(reg.len(), 7);
    assert!(reg.get("temp0").is_none());
    assert_eq!(reg.unregister("temp0").unwrap_err(), Status::NOT_FOUND);
    assert_eq!(reg.get("eth0").unwrap().driver_name(), "ip101");
    assert_eq!(reg.get("disp0").unwrap().bus_label(), "");
}

#[test]
fn metrics_camera_controls_dirty_queue_and_immediate_apply() {
    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg.register(
        DeviceDescriptor::new("cam0", DeviceClass::Camera, "ov5647")
            .with_bus_label("i2c0@0x36")
            .with_health(DeviceHealth::Healthy),
    )
    .unwrap();
    reg.register(
        DeviceDescriptor::new("imu0", DeviceClass::Imu, "qmi8658")
            .with_health(DeviceHealth::Healthy),
    )
    .unwrap();

    // Standard camera controls + telemetry slots.
    reg.get_mut("cam0")
        .unwrap()
        .add_standard_camera_controls(CameraControlLimits {
            min_exposure_us: 100,
            max_exposure_us: 33_000,
            default_exposure_us: 10_000,
            max_gain_q8: 4_096,
            min_fps_x10: 50,
            max_fps_x10: 600,
            default_fps_x10: 300,
        })
        .unwrap();
    reg.set_metric("cam0", MetricKey::ExposureUs, 10_000)
        .unwrap();
    reg.set_metric("cam0", MetricKey::GainQ8, 256).unwrap();
    reg.set_metric("cam0", MetricKey::FpsX10, 300).unwrap();

    reg.set_metric("imu0", MetricKey::TempCX10, 264).unwrap();
    reg.set_metric("imu0", MetricKey::RollDegX10, -15).unwrap();
    reg.set_metric("imu0", MetricKey::PitchDegX10, 32).unwrap();

    let cam = reg.get("cam0").unwrap();
    assert_eq!(cam.exposure_us(), Some(10_000));
    assert_eq!(cam.gain_q8(), Some(256));
    assert_eq!(cam.fps_x10(), Some(300));
    assert_eq!(cam.metric_by_name("exposure_us"), Some(10_000));
    assert_eq!(cam.control_by_name("gain_q8").unwrap().max, 4_096);

    let imu = reg.get("imu0").unwrap();
    assert_eq!(imu.temp_c_x10(), Some(264));
    assert_eq!(imu.roll_deg_x10(), Some(-15));
    assert_eq!(imu.pitch_deg_x10(), Some(32));

    // Stage settings by name (HTTP PATCH /v1/cameras/{id}/settings flow) and drain dirty queue.
    assert_eq!(
        reg.set_control_by_name("cam0", "exposure_us", 16_000)
            .unwrap(),
        16_000
    );
    assert_eq!(
        reg.set_control("cam0", ControlKey::GainQ8, 512).unwrap(),
        512
    );
    assert_eq!(
        reg.set_control("cam0", ControlKey::GainQ8, 99_999)
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        reg.take_next_dirty(),
        Some(("cam0", ControlKey::ExposureUs, 16_000))
    );
    assert_eq!(
        reg.take_next_dirty(),
        Some(("cam0", ControlKey::GainQ8, 512))
    );
    assert_eq!(reg.take_next_dirty(), None);

    // Immediate hardware apply with rollback on error.
    assert_eq!(
        reg.apply_control("cam0", ControlKey::FpsX10, 600, |_k, _v| Err(Status::BUSY))
            .unwrap_err(),
        Status::BUSY
    );
    assert_eq!(
        reg.get("cam0")
            .unwrap()
            .control(ControlKey::FpsX10)
            .unwrap()
            .current,
        300
    );
    assert_eq!(
        reg.apply_control("cam0", ControlKey::FpsX10, 600, |_k, v| Ok(v))
            .unwrap(),
        600
    );
    assert_eq!(
        reg.get("cam0")
            .unwrap()
            .control(ControlKey::FpsX10)
            .unwrap()
            .current,
        600
    );
}

#[test]
fn enforces_fixed_metric_and_control_capacities() {
    let mut reg: McuDeviceRegistry<1> = McuDeviceRegistry::new();
    reg.register(DeviceDescriptor::new("dev0", DeviceClass::Generic, "dummy"))
        .unwrap();
    let entry = reg.get_mut("dev0").unwrap();

    const NAMES: [&str; 9] = ["k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8"];
    for name in &NAMES[..MAX_METRICS] {
        entry.set_metric(MetricKey::Custom(name), 1).unwrap();
    }
    assert_eq!(
        entry.set_metric(MetricKey::Custom(NAMES[MAX_METRICS]), 1),
        Err(Status::NO_MEMORY)
    );

    for name in &NAMES[..MAX_CONTROLS] {
        entry
            .add_control(ControlDescriptor::new(ControlKey::Custom(name), 0, 10, 1, 0).unwrap())
            .unwrap();
    }
    assert_eq!(
        entry.add_control(
            ControlDescriptor::new(ControlKey::Custom(NAMES[MAX_CONTROLS]), 0, 10, 1, 0).unwrap()
        ),
        Err(Status::NO_MEMORY)
    );
}

#[test]
fn steady_state_registry_operations_allocate_nothing() {
    let mut reg: McuDeviceRegistry<8> = McuDeviceRegistry::new();
    let (res, allocs) = allocations(|| -> Result<(), Status> {
        reg.register(
            DeviceDescriptor::new("cam0", DeviceClass::Camera, "ov5647")
                .with_bus_label("i2c0@0x36")
                .with_health(DeviceHealth::Healthy),
        )?;
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101")
                .with_bus_label("mdio@1")
                .with_health(DeviceHealth::Healthy),
        )?;
        reg.get_mut("cam0")
            .unwrap()
            .add_standard_camera_controls(CameraControlLimits {
                min_exposure_us: 100,
                max_exposure_us: 33_000,
                default_exposure_us: 10_000,
                max_gain_q8: 4_096,
                min_fps_x10: 50,
                max_fps_x10: 600,
                default_fps_x10: 300,
            })?;
        reg.set_metric("cam0", MetricKey::ExposureUs, 10_000)?;
        reg.set_metric("eth0", MetricKey::LinkUp, 1)?;
        reg.set_metric("eth0", MetricKey::LinkSpeedMbps, 100)?;
        reg.set_control("cam0", ControlKey::ExposureUs, 8_000)?;
        let _ = reg.take_next_dirty();
        let _ = reg.count_by_class(DeviceClass::Camera);
        reg.set_health("cam0", DeviceHealth::Degraded)?;
        Ok(())
    });
    res.unwrap();
    assert_eq!(allocs, 0, "McuDeviceRegistry must allocate nothing");
}
