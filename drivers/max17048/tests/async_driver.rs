#![cfg(feature = "async")]

use lemnos_driver_max17048::{
    AlertStatus, AsyncBatteryGauge, BatterySample, DEFAULT_ADDRESS, DEFAULT_RCOMP, Max17048,
    POR_COMMAND, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn set_reg_be(bus: MockI2c, addr: u8, reg_addr: u8, value: u16) -> MockI2c {
    bus.with_registers(addr, u16::from(reg_addr), &value.to_be_bytes())
}

fn read_reg_be(bus: &MockI2c, addr: u8, reg_addr: u8) -> u16 {
    let hi = bus.register(addr, u16::from(reg_addr));
    let lo = bus.register(addr, u16::from(reg_addr) + 1);
    u16::from_be_bytes([hi, lo])
}

fn mock_async_max17048(addr: u8) -> MockI2c {
    let bus = MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_pending_polls(1);
    let bus = set_reg_be(bus, addr, reg::VCELL, 53_760);
    let bus = set_reg_be(bus, addr, reg::SOC, 0x5580);
    let bus = set_reg_be(bus, addr, reg::MODE, 0x0000);
    let bus = set_reg_be(bus, addr, reg::VERSION, 0x0012);
    let bus = set_reg_be(bus, addr, reg::CONFIG, 0x971C | reg::CONFIG_ALRT);
    let bus = set_reg_be(bus, addr, reg::VALRT, 0x00FF);
    let bus = set_reg_be(bus, addr, reg::CRATE, (-100i16) as u16);
    let bus = set_reg_be(
        bus,
        addr,
        reg::STATUS,
        u16::from(reg::STATUS_ENVR | reg::STATUS_RI | reg::STATUS_VH) << 8,
    );
    set_reg_be(bus, addr, reg::CMD, 0x0000)
}

async fn read_generic_async<B: AsyncBatteryGauge>(gauge: &mut B) -> BatterySample {
    gauge.read_battery_fixed_async().await.unwrap()
}

#[test]
fn async_reads_controls_alerts_and_errors() {
    let bus = mock_async_max17048(DEFAULT_ADDRESS);
    let mut dev = Max17048::with_default_address(bus.clone());

    block_on(async {
        assert_eq!(dev.read_version_async().await, Ok(0x0012));
        assert_eq!(dev.read_vcell_mv_async().await, Ok(4_200));
        assert_eq!(dev.read_soc_centipct_async().await, Ok(8_550));
        assert_eq!(
            dev.read_charge_rate_centipct_per_hr_async().await,
            Ok(-2_080)
        );

        let expected = BatterySample {
            voltage_mv: 4_200,
            soc_centipct: 8_550,
            charge_rate_centipct_per_hr: Some(-2_080),
        };
        assert_eq!(dev.read_battery_fixed_async().await, Ok(expected));
        assert_eq!(read_generic_async(&mut dev).await, expected);

        // 2-cell scaling over async I2C.
        let mut dev_2s = Max17048::new_max17049(bus.clone());
        assert_eq!(dev_2s.read_vcell_mv_async().await, Ok(8_400));

        // Sleep / quick-start / RCOMP / thresholds / alerts / reset.
        dev.set_sleep_async(true).await.unwrap();
        assert_eq!(
            read_reg_be(&bus, DEFAULT_ADDRESS, reg::MODE),
            reg::MODE_EN_SLEEP
        );
        assert_eq!(
            read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_SLEEP,
            reg::CONFIG_SLEEP
        );

        dev.quick_start_async().await.unwrap();
        assert_eq!(
            read_reg_be(&bus, DEFAULT_ADDRESS, reg::MODE),
            reg::MODE_EN_SLEEP | reg::MODE_QUICK_START
        );

        dev.set_sleep_async(false).await.unwrap();
        assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::MODE), 0x0000);
        assert_eq!(
            read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_SLEEP,
            0
        );

        dev.set_rcomp_async(0xA2).await.unwrap();
        assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) >> 8, 0xA2);

        assert_eq!(
            dev.set_soc_alert_threshold_pct_async(0).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.set_soc_alert_threshold_pct_async(12).await.unwrap();
        assert_eq!(
            read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_ATHD_MASK,
            20
        );

        assert_eq!(
            dev.set_voltage_alerts_mv_async(4_000, 3_500).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.set_voltage_alerts_mv_async(3_200, 4_200).await.unwrap();
        assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::VALRT), 0xA0D2);

        let st = dev.read_status_async().await.unwrap();
        assert_eq!(
            st,
            AlertStatus(reg::STATUS_ENVR | reg::STATUS_RI | reg::STATUS_VH)
        );
        dev.clear_status_async(reg::STATUS_RI).await.unwrap();
        let st2 = dev.read_status_async().await.unwrap();
        assert!(!st2.reset_indicator());
        assert!(st2.voltage_high());
        assert_eq!(st2.0 & reg::STATUS_ENVR, reg::STATUS_ENVR);
        assert_eq!(
            read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_ALRT,
            0
        );

        dev.reset_async().await.unwrap();
        assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::CMD), POR_COMMAND);

        // Bus error propagation & recovery.
        bus.fail_next(ErrorKind::Nack);
        assert_eq!(dev.read_battery_fixed_async().await, Err(Status::IO));
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_vcell_mv_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_vcell_mv_async().await, Ok(4_200));
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_async_max17048(DEFAULT_ADDRESS);
    let mut dev = Max17048::with_default_address(bus.clone());

    block_on(async {
        dev.read_battery_fixed_async().await.unwrap();
        dev.set_sleep_async(true).await.unwrap();
        dev.set_sleep_async(false).await.unwrap();
        dev.quick_start_async().await.unwrap();
        dev.set_rcomp_async(DEFAULT_RCOMP).await.unwrap();
        dev.set_soc_alert_threshold_pct_async(4).await.unwrap();
        dev.set_voltage_alerts_mv_async(3_200, 4_200).await.unwrap();
        dev.clear_status_async(0xFF).await.unwrap();
        dev.reset_async().await.unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert_eq!(dev.read_version_async().await, Ok(0x0012));
            assert_eq!(dev.read_vcell_mv_async().await, Ok(4_200));
            assert_eq!(dev.read_soc_centipct_async().await, Ok(8_550));
            assert_eq!(
                dev.read_charge_rate_centipct_per_hr_async().await,
                Ok(-2_080)
            );
            assert!(dev.read_battery_fixed_async().await.is_ok());
            assert!(
                AsyncBatteryGauge::read_battery_fixed_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(dev.quick_start_async().await.is_ok());
            assert!(dev.set_sleep_async(true).await.is_ok());
            assert!(dev.set_sleep_async(false).await.is_ok());
            assert!(dev.set_rcomp_async(0x98).await.is_ok());
            assert!(dev.set_soc_alert_threshold_pct_async(6).await.is_ok());
            assert!(dev.set_voltage_alerts_mv_async(3_000, 4_200).await.is_ok());
            assert!(dev.read_status_async().await.is_ok());
            assert!(dev.clear_status_async(reg::STATUS_VH).await.is_ok());
            assert!(dev.reset_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
