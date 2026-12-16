use core::f32::consts::PI;
use lemnos_driver_qmi8658::{
    ADDR_HIGH, ADDR_LOW, AccelRange, Accelerometer, DataReady, FixedSample, GyroRange, Gyroscope,
    ImuConfig, Odr, Qmi8658, Status, WHO_AM_I_ID, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const STANDARD_GRAVITY: f32 = 9.806_65;

fn assert_approx(actual: f32, expected: f32, tol: f32) {
    assert!(
        (actual - expected).abs() <= tol,
        "expected {expected} ± {tol}, got {actual}"
    );
}

fn mock_chip(address: u8) -> MockI2c {
    MockI2c::new()
        .with_target(address, AddressWidth::Bits8)
        .with_registers(address, u16::from(reg::WHO_AM_I), &[WHO_AM_I_ID, 0x79])
}

#[test]
fn rejects_invalid_i2c_addresses() {
    let bus = MockI2c::new();
    assert_eq!(
        Qmi8658::new(bus.clone(), ImuConfig::new(0x00)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Qmi8658::new(bus.clone(), ImuConfig::new(0x07)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Qmi8658::new(bus.clone(), ImuConfig::new(0x78)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_LOW)).is_ok());
    assert!(Qmi8658::new(bus, ImuConfig::new(ADDR_HIGH)).is_ok());
}

#[test]
fn init_refuses_wrong_who_am_i_without_writing() {
    let bus = MockI2c::new()
        .with_target(ADDR_HIGH, AddressWidth::Bits8)
        .with_registers(ADDR_HIGH, u16::from(reg::WHO_AM_I), &[0x99]);
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_HIGH)).unwrap();
    let mut delay = MockDelay::new();

    assert_eq!(imu.init(&mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::RESET)), 0);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL1)), 0);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL7)), 0);
}

#[test]
fn init_resets_and_writes_control_registers() {
    let bus = mock_chip(ADDR_HIGH);
    let cfg = ImuConfig::new(ADDR_HIGH)
        .with_accel(AccelRange::G4, Odr::Hz500)
        .with_gyro(GyroRange::Dps1024, Odr::Hz250)
        .with_ctrl5(0x11)
        .with_enabled(true, true);
    let mut imu = Qmi8658::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    imu.init(&mut delay).unwrap();
    assert_eq!(delay.total_ns, 15 * 1_000_000);
    assert_eq!(imu.who_am_i(), Ok(WHO_AM_I_ID));
    assert_eq!(imu.revision_id(), Ok(0x79));
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::RESET)), 0xB0);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL1)), 0x60);
    // G4 = 1 << 4 = 0x10, Hz500 = 0x04 -> 0x14.
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL2)), 0x14);
    // Dps1024 = 6 << 4 = 0x60, Hz250 = 0x05 -> 0x65.
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL3)), 0x65);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL5)), 0x11);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL7)), 0x03);
}

#[test]
fn reads_accel_gyro_burst_and_temperature_in_si_units() {
    // At ±8 g (4096 LSB/g): +4096 => +1 g, -2048 => -0.5 g, 0 => 0.
    // At ±512 dps (64 LSB/dps): +640 => +10 dps, -3200 => -50 dps, +128 => +2 dps.
    let mut axes = [0u8; 12];
    axes[0..2].copy_from_slice(&4096_i16.to_le_bytes());
    axes[2..4].copy_from_slice(&(-2048_i16).to_le_bytes());
    axes[4..6].copy_from_slice(&0_i16.to_le_bytes());
    axes[6..8].copy_from_slice(&640_i16.to_le_bytes());
    axes[8..10].copy_from_slice(&(-3200_i16).to_le_bytes());
    axes[10..12].copy_from_slice(&128_i16.to_le_bytes());

    // Temperature: +25.5 °C => 25 * 256 + 128 = 6528; test negative too (-10.25 °C => -2624).
    let bus = mock_chip(ADDR_LOW)
        .with_registers(ADDR_LOW, u16::from(reg::STATUS0), &[0x03])
        .with_registers(ADDR_LOW, u16::from(reg::TEMP_L), &6528_i16.to_le_bytes())
        .with_registers(ADDR_LOW, u16::from(reg::AX_L), &axes);

    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_LOW)).unwrap();

    assert_eq!(
        imu.data_ready(),
        Ok(DataReady {
            accel: true,
            gyro: true,
        })
    );

    // Through the Accelerometer and Gyroscope contracts.
    let accel = Accelerometer::read(&mut imu).unwrap();
    assert_approx(accel.x, STANDARD_GRAVITY, 1e-4);
    assert_approx(accel.y, -0.5 * STANDARD_GRAVITY, 1e-4);
    assert_approx(accel.z, 0.0, 1e-6);

    let gyro = Gyroscope::read(&mut imu).unwrap();
    let deg_to_rad = PI / 180.0;
    assert_approx(gyro.x, 10.0 * deg_to_rad, 1e-5);
    assert_approx(gyro.y, -50.0 * deg_to_rad, 1e-5);
    assert_approx(gyro.z, 2.0 * deg_to_rad, 1e-5);

    // Coherent single 12-byte burst read.
    bus.clear_log();
    let sample = imu.read_sample().unwrap();
    assert_eq!(bus.transfers().len(), 1);
    assert_eq!(sample.accel, accel);
    assert_eq!(sample.gyro, gyro);

    // Temperature positive & negative Q8.8.
    assert_approx(imu.read_temperature_c().unwrap(), 25.5, 1e-4);
    let bus_neg = bus.with_registers(ADDR_LOW, u16::from(reg::TEMP_L), &(-2624_i16).to_le_bytes());
    let mut imu_neg = Qmi8658::new(bus_neg, ImuConfig::new(ADDR_LOW)).unwrap();
    assert_approx(imu_neg.read_temperature_c().unwrap(), -10.25, 1e-4);

    // Batch methods return NOT_SUPPORTED without FIFO.
    let mut scratch = [0u8; 64];
    assert_eq!(
        Accelerometer::read_batch(&mut imu_neg, &mut scratch),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        Accelerometer::read_batch_stamped(&mut imu_neg, &mut scratch),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        Gyroscope::read_batch(&mut imu_neg, &mut scratch),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        Gyroscope::read_batch_stamped(&mut imu_neg, &mut scratch),
        Err(Status::NOT_SUPPORTED)
    );
}

#[test]
fn scales_all_ranges_accurately() {
    for (range, expected_1g_counts) in [
        (AccelRange::G2, 16_384_i16),
        (AccelRange::G4, 8_192_i16),
        (AccelRange::G8, 4_096_i16),
        (AccelRange::G16, 2_048_i16),
    ] {
        let mut bytes = [0u8; 6];
        bytes[4..6].copy_from_slice(&expected_1g_counts.to_le_bytes());
        let bus = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::AX_L), &bytes);
        let cfg = ImuConfig::new(ADDR_HIGH).with_accel(range, Odr::Hz250);
        let mut imu = Qmi8658::new(bus, cfg).unwrap();
        let a = imu.read_accel().unwrap();
        assert_approx(a.z, STANDARD_GRAVITY, 1e-4);
    }

    for (range, expected_1dps_counts) in [
        (GyroRange::Dps16, 2_048_i16),
        (GyroRange::Dps32, 1_024_i16),
        (GyroRange::Dps64, 512_i16),
        (GyroRange::Dps128, 256_i16),
        (GyroRange::Dps256, 128_i16),
        (GyroRange::Dps512, 64_i16),
        (GyroRange::Dps1024, 32_i16),
        (GyroRange::Dps2048, 16_i16),
    ] {
        let mut bytes = [0u8; 6];
        bytes[0..2].copy_from_slice(&expected_1dps_counts.to_le_bytes());
        let bus = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::GX_L), &bytes);
        let cfg = ImuConfig::new(ADDR_HIGH).with_gyro(range, Odr::Hz250);
        let mut imu = Qmi8658::new(bus, cfg).unwrap();
        let g = imu.read_gyro().unwrap();
        assert_approx(g.x, PI / 180.0, 1e-5);
    }
}

#[test]
fn propagates_bus_errors_and_recovers() {
    let bus = mock_chip(ADDR_HIGH);
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_HIGH)).unwrap();

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(imu.read_accel(), Err(Status::IO));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(imu.read_gyro(), Err(Status::BUSY));

    // Next read succeeds without giving up.
    assert!(imu.read_sample().is_ok());
}

#[test]
fn steady_state_reads_allocate_nothing() {
    let bus = mock_chip(ADDR_HIGH);
    bus.set_logging(false);
    let mut imu = Qmi8658::new(bus, ImuConfig::new(ADDR_HIGH)).unwrap();

    // Warm up once before counting.
    let _ = imu.read_sample().unwrap();

    let ((), count) = allocations(|| {
        for _ in 0..200 {
            let _ = imu.data_ready().unwrap();
            let _ = Accelerometer::read(&mut imu).unwrap();
            let _ = Gyroscope::read(&mut imu).unwrap();
            let _ = imu.read_sample().unwrap();
            let _ = imu.read_fixed().unwrap();
            let _ = imu.read_temperature_c().unwrap();
        }
    });
    assert_eq!(count, 0, "steady-state QMI8658 reads allocated");
}

#[test]
fn read_fixed_scales_all_axes_and_temperature_without_floats() {
    // 14 contiguous bytes from TEMP_L (0x33..=0x40):
    // temp = -10.5 C = -2688 = 0xF580 (LE: [0x80, 0xF5])
    // accel @ ±8g (4096 LSB/g): [+4096, -2048, 0] -> [+1000, -500, 0] mg
    // gyro @ ±512dps (64 LSB/dps): [+64, -128, +32] -> [+1000, -2000, +500] mdps
    let mut payload = [0u8; 14];
    payload[0..2].copy_from_slice(&(-2688_i16).to_le_bytes());
    payload[2..4].copy_from_slice(&4096_i16.to_le_bytes());
    payload[4..6].copy_from_slice(&(-2048_i16).to_le_bytes());
    payload[6..8].copy_from_slice(&0_i16.to_le_bytes());
    payload[8..10].copy_from_slice(&64_i16.to_le_bytes());
    payload[10..12].copy_from_slice(&(-128_i16).to_le_bytes());
    payload[12..14].copy_from_slice(&32_i16.to_le_bytes());

    let bus = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::TEMP_L), &payload);
    let mut imu = Qmi8658::new(bus, ImuConfig::new(ADDR_HIGH)).unwrap();
    assert_eq!(
        imu.read_fixed().unwrap(),
        FixedSample {
            accel_mg: [1_000, -500, 0],
            gyro_mdps: [1_000, -2_000, 500],
            temp_c_x10: -105,
        }
    );

    // Extreme i16::MIN values do not overflow at max full-scale ranges (±16g, ±2048dps).
    let mut extremes = [0u8; 14];
    extremes[0..2].copy_from_slice(&i16::MIN.to_le_bytes());
    extremes[2..4].copy_from_slice(&i16::MIN.to_le_bytes());
    extremes[8..10].copy_from_slice(&i16::MIN.to_le_bytes());
    let bus2 = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::TEMP_L), &extremes);
    let cfg2 = ImuConfig::new(ADDR_HIGH)
        .with_accel(AccelRange::G16, Odr::Hz250)
        .with_gyro(GyroRange::Dps2048, Odr::Hz250);
    let mut imu2 = Qmi8658::new(bus2, cfg2).unwrap();
    let fixed = imu2.read_fixed().unwrap();
    assert_eq!(fixed.accel_mg[0], -16_000);
    assert_eq!(fixed.gyro_mdps[0], -2_048_000);
    assert_eq!(fixed.temp_c_x10, -1_280);
}

#[test]
fn generic_imu6dof_trait_reads_qmi8658_without_alloc() {
    use lemnos_driver_qmi8658::{Imu6Dof, ImuFixedSample};

    fn poll_generic<M: Imu6Dof>(imu: &mut M) -> ImuFixedSample {
        imu.read_imu_fixed().unwrap()
    }

    let mut payload = [0u8; 14];
    // +25.25 C = 25.25 * 256 = 6464 (0x1940)
    payload[0..2].copy_from_slice(&(6464_i16).to_le_bytes());
    payload[6..8].copy_from_slice(&(4096_i16).to_le_bytes()); // +1.000 g on Z at ±8g
    payload[8..10].copy_from_slice(&(64_i16).to_le_bytes()); // +1.000 dps on X at ±512dps
    let bus = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::TEMP_L), &payload);
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_HIGH)).unwrap();
    let expected = ImuFixedSample {
        accel_mg: [0, 0, 1_000],
        gyro_mdps: [1_000, 0, 0],
        temp_c_x100: 2525,
    };
    assert_eq!(poll_generic(&mut imu), expected);
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| poll_generic(&mut imu));
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}

#[test]
fn generic_temp_sensor_trait_reads_qmi8658_without_alloc() {
    use lemnos_driver_qmi8658::TempSensor;

    fn read_generic<T: TempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100().unwrap(),
            sensor.read_temp_c_x10().unwrap(),
        )
    }

    // +25.25 °C = 6464 (Q8.8)
    let bus = mock_chip(ADDR_HIGH).with_registers(
        ADDR_HIGH,
        u16::from(reg::TEMP_L),
        &(6464_i16).to_le_bytes(),
    );
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_HIGH)).unwrap();
    assert_eq!(read_generic(&mut imu), (2525, 253));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        let dyn_sensor: &mut dyn TempSensor = &mut imu;
        read_generic(&mut { dyn_sensor })
    });
    assert_eq!(allocs, 0);
    assert_eq!(got, (2525, 253));
}

#[cfg(feature = "async")]
#[test]
fn generic_async_temp_sensor_reads_qmi8658_without_alloc() {
    use lemnos_driver_qmi8658::AsyncTempSensor;
    use lemnos_hal::mock::block_on;

    async fn read_generic_async<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100_async().await.unwrap(),
            sensor.read_temp_c_x10_async().await.unwrap(),
        )
    }

    let bus = mock_chip(ADDR_HIGH)
        .with_registers(
            ADDR_HIGH,
            u16::from(reg::TEMP_L),
            &(-2688_i16).to_le_bytes(), // -10.50 °C
        )
        .with_pending_polls(1);
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::new(ADDR_HIGH)).unwrap();
    assert_eq!(block_on(read_generic_async(&mut imu)), (-1050, -105));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(read_generic_async(&mut imu)));
    assert_eq!(allocs, 0);
    assert_eq!(got, (-1050, -105));
}

#[test]
fn read_fixed_6dof_matches_exact_64bit_rounding_across_all_ranges_without_alloc() {
    fn ref_round(raw: i16, div: i32) -> i32 {
        let num = i64::from(raw) * 1_000;
        let den = i64::from(div);
        let q = if num >= 0 {
            (num + den / 2) / den
        } else {
            (num - den / 2) / den
        };
        q as i32
    }

    let samples: [i16; 6] = [i16::MIN, -4097, -1, 0, 1, i16::MAX];
    let mut payload = [0u8; 12];
    for (i, v) in samples.iter().enumerate() {
        payload[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }
    let bus = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::AX_L), &payload);

    for ar in [
        AccelRange::G2,
        AccelRange::G4,
        AccelRange::G8,
        AccelRange::G16,
    ] {
        for gr in [
            GyroRange::Dps16,
            GyroRange::Dps32,
            GyroRange::Dps64,
            GyroRange::Dps128,
            GyroRange::Dps256,
            GyroRange::Dps512,
            GyroRange::Dps1024,
            GyroRange::Dps2048,
        ] {
            let cfg = ImuConfig::new(ADDR_HIGH)
                .with_accel(ar, Odr::Hz250)
                .with_gyro(gr, Odr::Hz250);
            let mut imu = Qmi8658::new(bus.clone(), cfg).unwrap();
            let (accel, gyro) = imu.read_fixed_6dof().unwrap();
            for i in 0..3 {
                assert_eq!(accel[i], ref_round(samples[i], ar.lsb_per_g_int()));
                assert_eq!(gyro[i], ref_round(samples[i + 3], gr.lsb_per_dps_int()));
            }
        }
    }

    bus.set_logging(false);
    let mut imu = Qmi8658::new(bus, ImuConfig::new(ADDR_HIGH)).unwrap();
    let (_, allocs) = allocations(|| {
        for _ in 0..100 {
            let _ = imu.read_fixed_6dof().unwrap();
        }
    });
    assert_eq!(allocs, 0);
}

/// A calibration a caller sets is what the SI reads and the contracts give; the raw counts are
/// left as the chip holds them, and clearing it reads uncorrected again.
#[test]
fn a_set_calibration_corrects_si_reads_and_names_its_id() {
    use lemnos_axis_cal::{Correction, Sensor};
    let mut bytes = [0u8; 12];
    bytes[4..6].copy_from_slice(&16_384_i16.to_le_bytes()); // 1 g on z at ±2 g
    let bus = mock_chip(ADDR_HIGH).with_registers(ADDR_HIGH, u16::from(reg::AX_L), &bytes);
    let cfg = ImuConfig::new(ADDR_HIGH).with_accel(AccelRange::G2, Odr::Hz250);
    let mut imu = Qmi8658::new(bus, cfg).unwrap();
    let cal = Correction::new(
        Sensor::Accel,
        [0.0, 0.0, 0.5],
        [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.5]],
    )
    .unwrap();
    assert_eq!(Accelerometer::calibration(&mut imu).unwrap(), 0);
    imu.set_calibration(Sensor::Accel, Some(cal));
    let want = 0.5 * (STANDARD_GRAVITY - 0.5);
    assert_approx(imu.read_accel().unwrap().z, want, 1e-4);
    assert_approx(Accelerometer::read(&mut imu).unwrap().z, want, 1e-4);
    assert_approx(imu.read_sample().unwrap().accel.z, want, 1e-4);
    assert_eq!(imu.read_raw_sample().unwrap().accel[2], 16_384);
    assert_eq!(Accelerometer::calibration(&mut imu).unwrap(), cal.id());
    assert_eq!(Gyroscope::calibration(&mut imu).unwrap(), 0);
    imu.set_calibration(Sensor::Accel, None);
    assert_approx(imu.read_accel().unwrap().z, STANDARD_GRAVITY, 1e-4);
    assert_eq!(Accelerometer::calibration(&mut imu).unwrap(), 0);
}
