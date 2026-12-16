use lemnos_driver_max17048::{
    AlertStatus, BatteryGauge, BatterySample, ChipModel, DEFAULT_ADDRESS, DEFAULT_RCOMP, Max17048,
    POR_COMMAND, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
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

fn mock_max17048(addr: u8) -> MockI2c {
    // Power-on defaults from MAX17048 Datasheet Rev. 6 Table 2:
    // VCELL = 47_360 (3.700 V on 1S, 7.400 V on 2S)
    // SOC = 0x5580 (85.50%)
    // MODE = 0x0000
    // VERSION = 0x0012
    // HIBRT = 0x8030
    // CONFIG = 0x971C (RCOMP = 0x97, SLEEP = 0, ALSC = 0, ALRT = 0, ATHD = 28 -> 4%)
    // VALRT = 0x00FF
    // CRATE = +50 (+10.40 %/hr)
    // VRESET_ID = 0x9600
    // STATUS = 0x0100 (RI set after POR)
    let bus = MockI2c::new().with_target(addr, AddressWidth::Bits8);
    let bus = set_reg_be(bus, addr, reg::VCELL, 47_360);
    let bus = set_reg_be(bus, addr, reg::SOC, 0x5580);
    let bus = set_reg_be(bus, addr, reg::MODE, 0x0000);
    let bus = set_reg_be(bus, addr, reg::VERSION, 0x0012);
    let bus = set_reg_be(bus, addr, reg::HIBRT, 0x8030);
    let bus = set_reg_be(bus, addr, reg::CONFIG, 0x971C);
    let bus = set_reg_be(bus, addr, reg::VALRT, 0x00FF);
    let bus = set_reg_be(bus, addr, reg::CRATE, 50u16);
    let bus = set_reg_be(bus, addr, reg::VRESET_ID, 0x9600);
    let bus = set_reg_be(bus, addr, reg::STATUS, 0x0100);
    set_reg_be(bus, addr, reg::CMD, 0x0000)
}

#[test]
fn address_validation_constructors_and_accessors() {
    let bus = mock_max17048(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Max17048::new(bus.clone(), bad, ChipModel::Max17048).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = Max17048::new(bus.clone(), 0x08, ChipModel::Max17048).unwrap();
    assert_eq!(dev_min.address(), 0x08);
    assert_eq!(dev_min.model(), ChipModel::Max17048);

    let dev_max = Max17048::new(bus.clone(), 0x77, ChipModel::Max17049).unwrap();
    assert_eq!(dev_max.address(), 0x77);
    assert_eq!(dev_max.model(), ChipModel::Max17049);

    let mut dev_default = Max17048::with_default_address(bus.clone());
    assert_eq!(dev_default.address(), DEFAULT_ADDRESS);
    assert_eq!(dev_default.model(), ChipModel::Max17048);
    assert!(dev_default.bus().transfers().is_empty());
    assert!(dev_default.bus_mut().transfers().is_empty());
    let returned = dev_default.release();
    assert!(returned.transfers().is_empty());

    let dev_2s = Max17048::new_max17049(bus);
    assert_eq!(dev_2s.address(), DEFAULT_ADDRESS);
    assert_eq!(dev_2s.model(), ChipModel::Max17049);
}

#[test]
fn reads_1s_and_2s_telemetry_and_polymorphic_contract() {
    let bus = mock_max17048(DEFAULT_ADDRESS);
    let mut dev = Max17048::with_default_address(bus.clone());

    assert_eq!(dev.read_version(), Ok(0x0012));
    assert_eq!(dev.read_vcell_mv(), Ok(3_700));
    assert_eq!(dev.read_soc_centipct(), Ok(8_550));
    assert_eq!(dev.read_charge_rate_centipct_per_hr(), Ok(1_040));

    let expected = BatterySample {
        voltage_mv: 3_700,
        soc_centipct: 8_550,
        charge_rate_centipct_per_hr: Some(1_040),
    };
    assert_eq!(dev.read_battery_fixed(), Ok(expected));
    assert_eq!(expected.soc_pct(), 86);
    assert_eq!(expected.soc_permille(), 855);

    // Polymorphic dispatch via &mut dyn BatteryGauge.
    {
        let dyn_gauge: &mut dyn BatteryGauge = &mut dev;
        assert_eq!(dyn_gauge.read_battery_fixed(), Ok(expected));
    }

    // Negative charge rate (discharging at -100 * 0.208 = -20.80 %/hr) and 2-cell scaling.
    let bus_2s = set_reg_be(
        mock_max17048(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        reg::CRATE,
        (-100i16) as u16,
    );
    let bus_2s = set_reg_be(bus_2s, DEFAULT_ADDRESS, reg::VCELL, 53_760);
    let mut dev_2s = Max17048::new_max17049(bus_2s);
    assert_eq!(
        dev_2s.read_battery_fixed(),
        Ok(BatterySample {
            voltage_mv: 8_400,
            soc_centipct: 8_550,
            charge_rate_centipct_per_hr: Some(-2_080),
        })
    );
}

#[test]
fn quick_start_reset_sleep_and_rcomp_preserve_other_bits() {
    let bus = mock_max17048(DEFAULT_ADDRESS);
    let mut dev = Max17048::with_default_address(bus.clone());

    // Enter sleep: sets MODE.EnSleep (bit 13) and CONFIG.SLEEP (bit 7).
    dev.set_sleep(true).unwrap();
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::MODE),
        reg::MODE_EN_SLEEP
    );
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG),
        0x971C | reg::CONFIG_SLEEP
    );

    // Quick-start while EnSleep is set preserves EnSleep and sets Quick-Start (bit 14).
    dev.quick_start().unwrap();
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::MODE),
        reg::MODE_EN_SLEEP | reg::MODE_QUICK_START
    );

    // Exit sleep: clears CONFIG.SLEEP and MODE.EnSleep (and Quick-Start).
    dev.set_sleep(false).unwrap();
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG), 0x971C);
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::MODE), 0x0000);

    // Update RCOMP without altering CONFIG low byte.
    dev.set_rcomp(0xA5).unwrap();
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG), 0xA51C);
    dev.set_rcomp(DEFAULT_RCOMP).unwrap();
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG), 0x971C);

    // Power-on reset writes POR_COMMAND (0x5400) to CMD (0xFE).
    dev.reset().unwrap();
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::CMD), POR_COMMAND);
}

#[test]
fn soc_and_voltage_alerts_and_status_clearing() {
    // Pre-populate CONFIG with ALSC + ALRT set, and STATUS with EnVr + RI + VL + HD set.
    let bus = set_reg_be(
        mock_max17048(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        reg::CONFIG,
        0x971C | reg::CONFIG_ALSC | reg::CONFIG_ALRT,
    );
    let initial_status_msb = reg::STATUS_ENVR | reg::STATUS_RI | reg::STATUS_VL | reg::STATUS_HD;
    let bus = set_reg_be(
        bus,
        DEFAULT_ADDRESS,
        reg::STATUS,
        u16::from(initial_status_msb) << 8,
    );
    let mut dev = Max17048::with_default_address(bus.clone());

    // Invalid SOC alert thresholds fail before touching bus.
    let before = bus.transfers().len();
    assert_eq!(
        dev.set_soc_alert_threshold_pct(0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_soc_alert_threshold_pct(33),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(bus.transfers().len(), before);

    // Valid SOC alert thresholds encode (32 - pct) into CONFIG[4:0], preserving upper bits.
    dev.set_soc_alert_threshold_pct(10).unwrap();
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG),
        0x9700 | reg::CONFIG_ALSC | reg::CONFIG_ALRT | 22
    );
    dev.set_soc_alert_threshold_pct(1).unwrap();
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_ATHD_MASK,
        31
    );
    dev.set_soc_alert_threshold_pct(32).unwrap();
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_ATHD_MASK,
        0
    );

    // Voltage alerts (1S): invalid inputs do not touch bus.
    let before_v = bus.transfers().len();
    assert_eq!(
        dev.set_voltage_alerts_mv(4_200, 3_200),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_voltage_alerts_mv(3_000, 5_101),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(bus.transfers().len(), before_v);

    dev.set_voltage_alerts_mv(3_200, 4_200).unwrap();
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::VALRT), 0xA0D2);

    // Voltage alerts (2S): accepts up to 10_200 mV and rejects 10_201 mV.
    let mut dev_2s = Max17048::new_max17049(bus.clone());
    assert_eq!(
        dev_2s.set_voltage_alerts_mv(6_000, 10_201),
        Err(Status::INVALID_ARGUMENT)
    );
    dev_2s.set_voltage_alerts_mv(6_400, 8_400).unwrap();
    assert_eq!(read_reg_be(&bus, DEFAULT_ADDRESS, reg::VALRT), 0xA0D2);

    // Read status & partial clear preserves unmasked flags and EnVr, while clearing CONFIG.ALRT.
    let st = dev.read_status().unwrap();
    assert_eq!(st, AlertStatus(initial_status_msb));
    assert!(st.any_alert());
    assert!(st.reset_indicator());
    assert!(st.voltage_low());
    assert!(st.soc_low());
    assert!(!st.voltage_high());
    assert!(!st.voltage_reset());
    assert!(!st.soc_change());

    dev.clear_status(reg::STATUS_RI).unwrap();
    let after_partial = dev.read_status().unwrap();
    assert!(!after_partial.reset_indicator());
    assert!(after_partial.voltage_low());
    assert!(after_partial.soc_low());
    assert_eq!(after_partial.0 & reg::STATUS_ENVR, reg::STATUS_ENVR);
    assert_eq!(
        read_reg_be(&bus, DEFAULT_ADDRESS, reg::CONFIG) & reg::CONFIG_ALRT,
        0
    );

    // Full clear (0xFF) clears remaining alerts while keeping EnVr (bit 6) intact.
    dev.clear_status(0xFF).unwrap();
    let after_full = dev.read_status().unwrap();
    assert!(!after_full.any_alert());
    assert_eq!(after_full.0, reg::STATUS_ENVR);
}

#[test]
fn propagates_i2c_errors_and_recovers() {
    let bus = mock_max17048(DEFAULT_ADDRESS);
    let mut dev = Max17048::with_default_address(bus.clone());

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_vcell_mv(), Err(Status::IO));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_battery_fixed(), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Failed);
    assert_eq!(dev.reset(), Err(Status::IO));

    // Subsequent call succeeds cleanly.
    assert_eq!(dev.read_vcell_mv(), Ok(3_700));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_max17048(DEFAULT_ADDRESS);
    let mut dev = Max17048::with_default_address(bus.clone());

    // Warm up MockI2c register map entries, then disable transfer logging.
    dev.read_battery_fixed().unwrap();
    dev.set_sleep(true).unwrap();
    dev.set_sleep(false).unwrap();
    dev.quick_start().unwrap();
    dev.set_rcomp(DEFAULT_RCOMP).unwrap();
    dev.set_soc_alert_threshold_pct(4).unwrap();
    dev.set_voltage_alerts_mv(3_200, 4_200).unwrap();
    dev.clear_status(0xFF).unwrap();
    dev.reset().unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert_eq!(dev.read_version(), Ok(0x0012));
        assert_eq!(dev.read_vcell_mv(), Ok(3_700));
        assert_eq!(dev.read_soc_centipct(), Ok(8_550));
        assert_eq!(dev.read_charge_rate_centipct_per_hr(), Ok(1_040));
        assert!(dev.read_battery_fixed().is_ok());
        assert!(dev.quick_start().is_ok());
        assert!(dev.set_sleep(true).is_ok());
        assert!(dev.set_sleep(false).is_ok());
        assert!(dev.set_rcomp(0x9A).is_ok());
        assert!(dev.set_soc_alert_threshold_pct(8).is_ok());
        assert!(dev.set_voltage_alerts_mv(3_100, 4_250).is_ok());
        assert!(dev.read_status().is_ok());
        assert!(dev.clear_status(reg::STATUS_RI).is_ok());
        assert!(dev.reset().is_ok());
        {
            let dyn_gauge: &mut dyn BatteryGauge = &mut dev;
            assert!(dyn_gauge.read_battery_fixed().is_ok());
        }
    });
    assert_eq!(allocs, 0);
}
