use std::collections::VecDeque;

use lemnos_driver_ina3221::{
    ADDR_GND, ADDR_SCL, ADDR_SDA, ADDR_VS, Averaging, Channel, Config, ConversionTime,
    DEFAULT_ADDRESS, DIE_ID, Ina3221, MANUFACTURER_ID, OperatingMode, PowerMonitor, PowerSample,
    SHUNT_MAX_UV, SHUNT_MIN_UV, Status, reg,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, NoAcknowledgeSource, Operation};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MockErr(ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug)]
struct MockIna3221Bus {
    expected_addr: u8,
    regs: [u16; 256],
    writes: Vec<(u8, u16)>,
    record_writes: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockIna3221Bus {
    fn new(addr: u8) -> Self {
        let mut regs = [0u16; 256];
        regs[reg::CONFIGURATION as usize] = 0x7127;
        regs[reg::CH1_CRIT_LIMIT as usize] = 0x7FF8;
        regs[reg::CH1_WARN_LIMIT as usize] = 0x7FF8;
        regs[reg::CH2_CRIT_LIMIT as usize] = 0x7FF8;
        regs[reg::CH2_WARN_LIMIT as usize] = 0x7FF8;
        regs[reg::CH3_CRIT_LIMIT as usize] = 0x7FF8;
        regs[reg::CH3_WARN_LIMIT as usize] = 0x7FF8;
        regs[reg::POWER_VALID_UPPER as usize] = 0x2710;
        regs[reg::POWER_VALID_LOWER as usize] = 0x2328;
        regs[reg::MANUFACTURER_ID as usize] = MANUFACTURER_ID;
        regs[reg::DIE_ID as usize] = DIE_ID;
        Self {
            expected_addr: addr,
            regs,
            writes: Vec::new(),
            record_writes: true,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockIna3221Bus {
    type Error = MockErr;
}

impl I2c for MockIna3221Bus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::NoAcknowledge(
                NoAcknowledgeSource::Address,
            )));
        }
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    3 => {
                        let ptr = bytes[0];
                        let val = u16::from_be_bytes([bytes[1], bytes[2]]);
                        if self.record_writes {
                            self.writes.push((ptr, val));
                        }
                        if ptr == reg::CONFIGURATION && (val & reg::CFG_RST) != 0 {
                            self.regs[reg::CONFIGURATION as usize] = 0x7127;
                        } else {
                            self.regs[ptr as usize] = val;
                        }
                    }
                    other => panic!("unexpected INA3221 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("register pointer must precede read");
                    let val = self.regs[ptr as usize];
                    buf.copy_from_slice(&val.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_address_range_shunts_and_accessors() {
    assert_eq!(
        Ina3221::new(MockIna3221Bus::new(0x3F), 0x3F, [100, 100, 100]).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ina3221::new(MockIna3221Bus::new(0x44), 0x44, [100, 100, 100]).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ina3221::new(MockIna3221Bus::new(ADDR_GND), ADDR_GND, [0, 100, 100]).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ina3221::new(MockIna3221Bus::new(ADDR_GND), ADDR_GND, [100, 0, 100]).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ina3221::new(MockIna3221Bus::new(ADDR_GND), ADDR_GND, [100, 100, 0]).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    for addr in [ADDR_GND, ADDR_VS, ADDR_SDA, ADDR_SCL] {
        let dev = Ina3221::new(MockIna3221Bus::new(addr), addr, [50, 100, 200]).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.shunt_mohm(Channel::Ch1), 50);
        assert_eq!(dev.shunt_mohm(Channel::Ch2), 100);
        assert_eq!(dev.shunt_mohm(Channel::Ch3), 200);
        assert_eq!(dev.default_channel(), Channel::Ch1);
        let bus = dev.release();
        assert_eq!(bus.expected_addr, addr);
    }

    let mut default_dev = Ina3221::with_default_address(MockIna3221Bus::new(DEFAULT_ADDRESS));
    assert_eq!(default_dev.address(), ADDR_GND);
    assert_eq!(default_dev.shunt_mohm(Channel::Ch1), 100);
    assert_eq!(default_dev.shunt_mohm(Channel::Ch2), 100);
    assert_eq!(default_dev.shunt_mohm(Channel::Ch3), 100);
    assert_eq!(
        default_dev.set_shunt_mohm(Channel::Ch2, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(default_dev.shunt_mohm(Channel::Ch2), 100);
    default_dev.set_shunt_mohm(Channel::Ch2, 25).unwrap();
    assert_eq!(default_dev.shunt_mohm(Channel::Ch2), 25);
    default_dev.set_default_channel(Channel::Ch3);
    assert_eq!(default_dev.default_channel(), Channel::Ch3);
}

#[test]
fn probe_verifies_manufacturer_and_die_id() {
    let mut dev = Ina3221::with_default_address(MockIna3221Bus::new(ADDR_GND));
    assert_eq!(dev.probe(), Ok((MANUFACTURER_ID, DIE_ID)));

    dev.bus_mut().regs[reg::MANUFACTURER_ID as usize] = 0x1234;
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));

    dev.bus_mut().regs[reg::MANUFACTURER_ID as usize] = MANUFACTURER_ID;
    dev.bus_mut().regs[reg::DIE_ID as usize] = 0x3221;
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));
}

#[test]
fn init_reset_and_config_read_write() {
    let mut dev = Ina3221::with_default_address(MockIna3221Bus::new(ADDR_GND));

    dev.init(Config::default()).unwrap();
    assert_eq!(dev.bus().writes, vec![(reg::CONFIGURATION, 0x7127)]);
    assert_eq!(dev.read_config_raw(), Ok(0x7127));

    let custom = Config::new()
        .with_channels([true, true, false])
        .with_averaging(Averaging::Samples16)
        .with_bus_ct(ConversionTime::Us588)
        .with_shunt_ct(ConversionTime::Us332)
        .with_mode(OperatingMode::ShuntAndBusContinuous);
    dev.write_config(custom).unwrap();
    assert_eq!(dev.read_config_raw(), Ok(custom.encode()));

    dev.reset().unwrap();
    assert_eq!(
        dev.bus().writes.last().copied(),
        Some((reg::CONFIGURATION, reg::CFG_RST))
    );
    assert_eq!(dev.read_config_raw(), Ok(0x7127));
}

#[test]
fn reads_per_channel_shunt_bus_current_power_and_reverse_current() {
    let mut bus = MockIna3221Bus::new(ADDR_VS);
    // Ch1: 50 mOhm shunt, +25 mV shunt (625 * 40 uV -> +500 mA), 5.000 V bus (625 * 8 mV) -> 2500 mW.
    bus.regs[reg::CH1_SHUNT_V as usize] = 625u16 << 3;
    bus.regs[reg::CH1_BUS_V as usize] = 625u16 << 3;
    // Ch2: 100 mOhm shunt, -40 mV reverse shunt (-1000 * 40 uV -> -400 mA), 12.000 V bus (1500 * 8 mV) -> 4800 mW.
    bus.regs[reg::CH2_SHUNT_V as usize] = (-1_000i16 << 3) as u16;
    bus.regs[reg::CH2_BUS_V as usize] = 1_500u16 << 3;
    // Ch3: 200 mOhm shunt, +80 mV shunt (2000 * 40 uV -> +400 mA), 3.304 V bus (413 * 8 mV) -> 1322 mW.
    bus.regs[reg::CH3_SHUNT_V as usize] = 2_000u16 << 3;
    bus.regs[reg::CH3_BUS_V as usize] = 413u16 << 3;

    let mut dev = Ina3221::new(bus, ADDR_VS, [50, 100, 200]).unwrap();

    assert_eq!(dev.read_shunt_uv(Channel::Ch1), Ok(25_000));
    assert_eq!(dev.read_bus_mv(Channel::Ch1), Ok(5_000));
    assert_eq!(
        dev.read_channel_power(Channel::Ch1),
        Ok(PowerSample {
            bus_mv: 5_000,
            shunt_uv: 25_000,
            current_ma: 500,
            power_mw: 2_500,
        })
    );

    assert_eq!(dev.read_shunt_uv(Channel::Ch2), Ok(-40_000));
    assert_eq!(dev.read_bus_mv(Channel::Ch2), Ok(12_000));
    assert_eq!(
        dev.read_channel_power(Channel::Ch2),
        Ok(PowerSample {
            bus_mv: 12_000,
            shunt_uv: -40_000,
            current_ma: -400,
            power_mw: 4_800,
        })
    );

    assert_eq!(
        dev.read_channel_power(Channel::Ch3),
        Ok(PowerSample {
            bus_mv: 3_304,
            shunt_uv: 80_000,
            current_ma: 400,
            power_mw: 1_322,
        })
    );
}

#[test]
fn limits_mask_enable_and_shunt_sum_work() {
    let mut dev = Ina3221::with_default_address(MockIna3221Bus::new(ADDR_GND));

    // Out-of-range limits fail before any I2C write.
    assert_eq!(
        dev.set_warning_limit_uv(Channel::Ch1, SHUNT_MAX_UV + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_critical_limit_uv(Channel::Ch2, SHUNT_MIN_UV - 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(dev.bus().writes.is_empty());

    // Valid warning and critical limits on all three channels.
    dev.set_warning_limit_uv(Channel::Ch1, 40_020).unwrap(); // rounds to 1001 LSB
    dev.set_critical_limit_uv(Channel::Ch1, 80_000).unwrap(); // 2000 LSB
    dev.set_warning_limit_uv(Channel::Ch2, -20_000).unwrap(); // -500 LSB
    dev.set_critical_limit_uv(Channel::Ch2, SHUNT_MIN_UV)
        .unwrap();
    dev.set_warning_limit_uv(Channel::Ch3, 12_000).unwrap(); // 300 LSB
    dev.set_critical_limit_uv(Channel::Ch3, SHUNT_MAX_UV)
        .unwrap();

    assert_eq!(dev.bus().regs[reg::CH1_WARN_LIMIT as usize], 1_001u16 << 3);
    assert_eq!(dev.bus().regs[reg::CH1_CRIT_LIMIT as usize], 2_000u16 << 3);
    assert_eq!(
        dev.bus().regs[reg::CH2_WARN_LIMIT as usize],
        (-500i16 << 3) as u16
    );
    assert_eq!(dev.bus().regs[reg::CH2_CRIT_LIMIT as usize], 0x8000);
    assert_eq!(dev.bus().regs[reg::CH3_WARN_LIMIT as usize], 300u16 << 3);
    assert_eq!(dev.bus().regs[reg::CH3_CRIT_LIMIT as usize], 0x7FF8);

    // MASK_ENABLE write and full flag decoding.
    let latch_cfg = reg::MASK_WEN | reg::MASK_CEN;
    dev.write_mask_enable(latch_cfg).unwrap();
    assert_eq!(dev.bus().regs[reg::MASK_ENABLE as usize], latch_cfg);

    let all_flags = reg::MASK_CF1
        | reg::MASK_CF2
        | reg::MASK_CF3
        | reg::MASK_SF
        | reg::MASK_WF1
        | reg::MASK_WF2
        | reg::MASK_WF3
        | reg::MASK_PVF
        | reg::MASK_TCF
        | reg::MASK_CVRF;
    dev.bus_mut().regs[reg::MASK_ENABLE as usize] = all_flags;
    let status = dev.read_mask_enable().unwrap();
    assert!(status.crit_alert(Channel::Ch1));
    assert!(status.crit_alert(Channel::Ch2));
    assert!(status.crit_alert(Channel::Ch3));
    assert!(status.warn_alert(Channel::Ch1));
    assert!(status.warn_alert(Channel::Ch2));
    assert!(status.warn_alert(Channel::Ch3));
    assert!(status.summation_alert());
    assert!(status.power_valid());
    assert!(status.timing_control_alert());
    assert!(status.conversion_ready());

    // SHUNT_V_SUM: 15-bit signed in bits [15:1], 40 uV/LSB.
    dev.bus_mut().regs[reg::SHUNT_V_SUM as usize] = 1_250u16 << 1; // +50_000 uV
    assert_eq!(dev.read_shunt_sum_uv(), Ok(50_000));
    dev.bus_mut().regs[reg::SHUNT_V_SUM as usize] = (-2_500i16 << 1) as u16; // -100_000 uV
    assert_eq!(dev.read_shunt_sum_uv(), Ok(-100_000));
}

#[test]
fn polymorphic_power_monitor_and_bus_error_recovery() {
    let mut bus = MockIna3221Bus::new(ADDR_GND);
    bus.regs[reg::CH1_SHUNT_V as usize] = 250u16 << 3; // 10_000 uV -> 100 mA
    bus.regs[reg::CH1_BUS_V as usize] = 625u16 << 3; // 5_000 mV -> 500 mW
    bus.regs[reg::CH2_SHUNT_V as usize] = 500u16 << 3; // 20_000 uV -> 200 mA
    bus.regs[reg::CH2_BUS_V as usize] = 1_250u16 << 3; // 10_000 mV -> 2_000 mW
    bus.regs[reg::CH3_SHUNT_V as usize] = (-750i16 << 3) as u16; // -30_000 uV -> -300 mA
    bus.regs[reg::CH3_BUS_V as usize] = 500u16 << 3; // 4_000 mV -> 1_200 mW

    let mut dev = Ina3221::with_default_address(bus);

    // Ina3221 as &mut dyn PowerMonitor reads default_channel (Ch1, then Ch3).
    {
        let mon: &mut dyn PowerMonitor = &mut dev;
        assert_eq!(
            mon.read_power(),
            Ok(PowerSample {
                bus_mv: 5_000,
                shunt_uv: 10_000,
                current_ma: 100,
                power_mw: 500,
            })
        );
    }
    dev.set_default_channel(Channel::Ch3);
    {
        let mon: &mut dyn PowerMonitor = &mut dev;
        assert_eq!(
            mon.read_power(),
            Ok(PowerSample {
                bus_mv: 4_000,
                shunt_uv: -30_000,
                current_ma: -300,
                power_mw: 1_200,
            })
        );
    }

    // ChannelMonitor as &mut dyn PowerMonitor reads the selected rail.
    {
        let mut ch2 = dev.channel(Channel::Ch2);
        assert_eq!(ch2.channel(), Channel::Ch2);
        let mon: &mut dyn PowerMonitor = &mut ch2;
        assert_eq!(
            mon.read_power(),
            Ok(PowerSample {
                bus_mv: 10_000,
                shunt_uv: 20_000,
                current_ma: 200,
                power_mw: 2_000,
            })
        );
    }

    // Transient bus error propagates and next read recovers cleanly.
    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_channel_power(Channel::Ch1), Err(Status::BUSY));
    assert_eq!(dev.read_bus_mv(Channel::Ch1), Ok(5_000));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockIna3221Bus::new(ADDR_GND);
    bus.record_writes = false;
    bus.regs[reg::CH1_SHUNT_V as usize] = 500u16 << 3;
    bus.regs[reg::CH1_BUS_V as usize] = 625u16 << 3;
    let mut dev = Ina3221::with_default_address(bus);

    let ((), allocs) = allocations(|| {
        assert!(dev.probe().is_ok());
        assert!(dev.write_config(Config::default()).is_ok());
        assert!(dev.read_config_raw().is_ok());
        assert!(dev.read_shunt_uv(Channel::Ch1).is_ok());
        assert!(dev.read_bus_mv(Channel::Ch1).is_ok());
        assert!(dev.read_channel_power(Channel::Ch1).is_ok());
        assert!(dev.set_warning_limit_uv(Channel::Ch1, 40_000).is_ok());
        assert!(dev.set_critical_limit_uv(Channel::Ch1, 80_000).is_ok());
        assert!(dev.write_mask_enable(reg::MASK_WEN).is_ok());
        assert!(dev.read_mask_enable().is_ok());
        assert!(dev.read_shunt_sum_uv().is_ok());
        assert!(PowerMonitor::read_power(&mut dev).is_ok());
        let mut ch2 = dev.channel(Channel::Ch2);
        assert!(PowerMonitor::read_power(&mut ch2).is_ok());
        assert!(dev.reset().is_ok());
    });
    assert_eq!(allocs, 0);
}
