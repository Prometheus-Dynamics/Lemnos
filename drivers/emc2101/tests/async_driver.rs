#![cfg(feature = "async")]

use lemnos_driver_emc2101::{
    AsyncFanControl, AsyncTempSensor, DEFAULT_ADDRESS, Emc2101, LUT_LEN, LutEntry, MANUFACTURER_ID,
    MAX_DUTY_PERMILLE, MAX_FAN_STEP, PRODUCT_ID_EMC2101, PRODUCT_ID_EMC2101_R, SensorConfig,
    Status, TempSource, Variant, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, MockOp, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_async_emc2101(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::INT_TEMP), &[28])
        .with_registers(addr, u16::from(reg::EXT_TEMP_HI), &[0x1C]) // +28.750 °C
        .with_registers(addr, u16::from(reg::EXT_TEMP_LO), &[0xC0])
        .with_registers(addr, u16::from(reg::STATUS), &[0x00])
        .with_registers(addr, u16::from(reg::CONFIG), &[0x00])
        .with_registers(addr, u16::from(reg::TACH_LO), &[0x08, 0x07]) // 0x0708 = 1800 -> 3000 RPM
        .with_registers(addr, u16::from(reg::FAN_CONFIG), &[0x00])
        .with_registers(addr, u16::from(reg::FAN_SETTING), &[0x00])
        .with_registers(addr, u16::from(reg::LUT_HYSTERESIS), &[0x04])
        .with_registers(addr, u16::from(reg::LUT_BASE), &[0u8; LUT_LEN * 2])
        .with_registers(addr, u16::from(reg::PRODUCT_ID), &[PRODUCT_ID_EMC2101])
        .with_registers(addr, u16::from(reg::MANUFACTURER_ID), &[MANUFACTURER_ID])
        .with_pending_polls(1)
}

async fn drive_fan_generic<F: AsyncFanControl>(fan: &mut F) -> (u16, Option<u32>) {
    fan.set_duty_permille_async(500).await.unwrap();
    let duty = fan.duty_permille_async().await.unwrap();
    let rpm = fan.read_rpm_async().await.unwrap();
    (duty, rpm)
}

async fn read_temp_generic<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
    let x100 = sensor.read_temp_c_x100_async().await.unwrap();
    let x10 = sensor.read_temp_c_x10_async().await.unwrap();
    (x100, x10)
}

#[test]
fn async_probe_init_pwm_tach_lut_temp_contracts_and_errors() {
    let bus = mock_async_emc2101(DEFAULT_ADDRESS);
    let cfg = SensorConfig::new()
        .with_enable_tach(true)
        .with_invert_pwm(true);
    let mut dev = Emc2101::new(bus.clone(), cfg).unwrap();

    block_on(async {
        assert_eq!(dev.init_async().await, Ok(Variant::Emc2101));
        assert_eq!(dev.variant(), Some(Variant::Emc2101));
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG)),
            reg::CFG_ALT_TACH
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_CONFIG)),
            reg::FAN_CFG_PROG | reg::FAN_CFG_POLARITY
        );

        // Probe EMC2101-R and bad IDs.
        let _ = bus.clone().with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::PRODUCT_ID),
            &[PRODUCT_ID_EMC2101_R],
        );
        assert_eq!(dev.probe_async().await, Ok(Variant::Emc2101R));
        let _ =
            bus.clone()
                .with_registers(DEFAULT_ADDRESS, u16::from(reg::MANUFACTURER_ID), &[0x01]);
        assert_eq!(dev.probe_async().await, Err(Status::NO_DEVICE));
        let _ = bus.clone().with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::MANUFACTURER_ID),
            &[MANUFACTURER_ID],
        );

        // Duty validation rejects before touching bus.
        bus.clear_log();
        assert_eq!(
            dev.set_duty_step_async(MAX_FAN_STEP + 1).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_duty_permille_async(MAX_DUTY_PERMILLE + 1).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        // Generic AsyncFanControl trait + TACH latching order.
        assert_eq!(drive_fan_generic(&mut dev).await, (508, Some(3_000)));
        bus.clear_log();
        assert_eq!(dev.read_tach_raw_async().await, Ok(1_800));
        let tach_xfers = bus.transfers();
        assert_eq!(tach_xfers[0].ops[0], MockOp::Write(vec![reg::TACH_LO]));
        assert_eq!(tach_xfers[1].ops[0], MockOp::Write(vec![reg::TACH_HI]));

        // Stalled tach -> Some(0), disabled tach -> None.
        let _ = bus
            .clone()
            .with_registers(DEFAULT_ADDRESS, u16::from(reg::TACH_LO), &[0xFF, 0xFF]);
        assert_eq!(dev.read_rpm_async().await, Ok(Some(0)));

        let mut no_tach =
            Emc2101::new(bus.clone(), SensorConfig::new().with_enable_tach(false)).unwrap();
        assert_eq!(no_tach.read_rpm_async().await, Ok(None));

        // 8-entry LUT validation & activation.
        let lut = [
            LutEntry::from_permille(25, 150).unwrap(),
            LutEntry::from_permille(35, 250).unwrap(),
            LutEntry::from_permille(45, 400).unwrap(),
            LutEntry::from_permille(55, 550).unwrap(),
            LutEntry::from_permille(65, 700).unwrap(),
            LutEntry::from_permille(75, 850).unwrap(),
            LutEntry::from_permille(85, 950).unwrap(),
            LutEntry::from_permille(95, 1_000).unwrap(),
        ];
        let mut bad_lut = lut;
        bad_lut[2].temp_c = 128;
        bus.clear_log();
        assert_eq!(
            dev.write_lut_async(&bad_lut, 4, true).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        dev.write_lut_async(&lut, 4, true).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_CONFIG)),
            reg::FAN_CFG_POLARITY
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::LUT_HYSTERESIS)),
            4
        );
        for (i, entry) in lut.iter().enumerate() {
            let base = u16::from(reg::LUT_BASE) + (i as u16) * 2;
            assert_eq!(bus.register(DEFAULT_ADDRESS, base), entry.temp_c);
            assert_eq!(bus.register(DEFAULT_ADDRESS, base + 1), entry.duty_step);
        }

        // External and internal temperatures + generic AsyncTempSensor.
        bus.clear_log();
        assert_eq!(dev.read_external_temp_mc_async().await, Ok(28_750));
        let temp_xfers = bus.transfers();
        assert_eq!(temp_xfers[0].ops[0], MockOp::Write(vec![reg::EXT_TEMP_HI]));
        assert_eq!(temp_xfers[1].ops[0], MockOp::Write(vec![reg::EXT_TEMP_LO]));
        assert_eq!(read_temp_generic(&mut dev).await, (2_875, 288));

        // Negative external temperature: -0.125 °C -> hi = 0xFF, lo = 0xE0.
        let _ = bus
            .clone()
            .with_registers(DEFAULT_ADDRESS, u16::from(reg::EXT_TEMP_HI), &[0xFF])
            .with_registers(DEFAULT_ADDRESS, u16::from(reg::EXT_TEMP_LO), &[0xE0]);
        assert_eq!(dev.read_external_temp_mc_async().await, Ok(-125));
        assert_eq!(read_temp_generic(&mut dev).await, (-13, -1));

        dev.set_temp_source(TempSource::Internal);
        assert_eq!(dev.read_internal_temp_mc_async().await, Ok(28_000));
        assert_eq!(read_temp_generic(&mut dev).await, (2_800, 280));

        // Status register + bus error recovery.
        let _ = bus.clone().with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::STATUS),
            &[reg::STATUS_TACH_LIMIT],
        );
        assert_eq!(dev.read_status_async().await, Ok(reg::STATUS_TACH_LIMIT));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_status_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_status_async().await, Ok(reg::STATUS_TACH_LIMIT));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_async_emc2101(DEFAULT_ADDRESS);
    let mut dev = Emc2101::with_default_address(bus.clone());
    let lut = [
        LutEntry::from_permille(30, 200).unwrap(),
        LutEntry::from_permille(40, 300).unwrap(),
        LutEntry::from_permille(50, 400).unwrap(),
        LutEntry::from_permille(60, 500).unwrap(),
        LutEntry::from_permille(70, 650).unwrap(),
        LutEntry::from_permille(80, 800).unwrap(),
        LutEntry::from_permille(90, 900).unwrap(),
        LutEntry::from_permille(100, 1_000).unwrap(),
    ];

    block_on(async {
        dev.init_async().await.unwrap();
        dev.set_duty_permille_async(500).await.unwrap();
        dev.read_duty_permille_async().await.unwrap();
        dev.read_rpm_async().await.unwrap();
        dev.write_lut_async(&lut, 4, true).await.unwrap();
        dev.read_internal_temp_mc_async().await.unwrap();
        dev.read_external_temp_mc_async().await.unwrap();
        dev.read_status_async().await.unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.probe_async().await.is_ok());
            assert!(dev.init_async().await.is_ok());
            assert!(dev.set_duty_step_async(32).await.is_ok());
            assert!(dev.read_duty_step_async().await.is_ok());
            assert!(dev.set_duty_permille_async(500).await.is_ok());
            assert!(dev.read_duty_permille_async().await.is_ok());
            assert!(dev.read_tach_raw_async().await.is_ok());
            assert!(dev.read_rpm_async().await.is_ok());
            assert!(dev.write_lut_async(&lut, 4, true).await.is_ok());
            assert!(dev.read_internal_temp_mc_async().await.is_ok());
            assert!(dev.read_external_temp_mc_async().await.is_ok());
            assert!(dev.read_status_async().await.is_ok());
            assert!(
                AsyncFanControl::set_duty_permille_async(&mut dev, 750)
                    .await
                    .is_ok()
            );
            assert!(AsyncFanControl::duty_permille_async(&mut dev).await.is_ok());
            assert!(AsyncFanControl::read_rpm_async(&mut dev).await.is_ok());
            assert!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncTempSensor::read_temp_c_x10_async(&mut dev)
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
}
