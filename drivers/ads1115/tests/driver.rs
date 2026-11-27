use std::collections::VecDeque;

use lemnos_driver_ads1115::{
    ADDR_GND, ADDR_SCL, ADDR_SDA, ADDR_VDD, AdcChannel, AdcSample, Ads1115, AdsConfig, DataRate,
    Gain, Mux, OperatingMode, Status, reg,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};
use lemnos_hal::mock::MockDelay;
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
struct MockAdsBus {
    expected_addr: u8,
    regs: [u16; 4],
    busy_reads_remaining: u32,
    stuck_busy: bool,
    writes: Vec<(u8, u16)>,
    record_writes: bool,
    fail_queue: VecDeque<ErrorKind>,
}

impl MockAdsBus {
    fn new(addr: u8) -> Self {
        Self {
            expected_addr: addr,
            regs: [26_400u16, 0x8583, 0x8000, 0x7FFF],
            busy_reads_remaining: 0,
            stuck_busy: false,
            writes: Vec::new(),
            record_writes: true,
            fail_queue: VecDeque::new(),
        }
    }
}

impl ErrorType for MockAdsBus {
    type Error = MockErr;
}

impl I2c for MockAdsBus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    3 => {
                        let ptr = bytes[0];
                        let val = u16::from_be_bytes([bytes[1], bytes[2]]);
                        self.regs[ptr as usize] = val;
                        if self.record_writes {
                            self.writes.push((ptr, val));
                        }
                    }
                    other => panic!("unexpected ADS1115 write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 2);
                    let ptr = active_reg.expect("pointer must be written before read");
                    let mut val = self.regs[ptr as usize];
                    if ptr == reg::CONFIG {
                        if self.stuck_busy {
                            val &= !reg::CONFIG_OS;
                        } else if self.busy_reads_remaining > 0 {
                            self.busy_reads_remaining -= 1;
                            val &= !reg::CONFIG_OS;
                        } else {
                            val |= reg::CONFIG_OS;
                        }
                    }
                    buf.copy_from_slice(&val.to_be_bytes());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_hardware_address_range() {
    assert_eq!(
        Ads1115::new(MockAdsBus::new(0x47), 0x47).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ads1115::new(MockAdsBus::new(0x4C), 0x4C).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    for addr in [ADDR_GND, ADDR_VDD, ADDR_SDA, ADDR_SCL] {
        assert_eq!(
            Ads1115::new(MockAdsBus::new(addr), addr).unwrap().address(),
            addr
        );
    }
}

#[test]
fn single_shot_busy_polling_continuous_and_thresholds() {
    let mut bus = MockAdsBus::new(ADDR_GND);
    bus.busy_reads_remaining = 2; // First 2 OS reads return busy, 3rd returns ready
    let mut dev = Ads1115::with_default_address(bus).with_config(AdsConfig {
        mux: Mux::Single0,
        gain: Gain::Fs4_096V,
        mode: OperatingMode::SingleShot,
        data_rate: DataRate::Sps250,
        enable_alert_rdy: true,
    });
    let mut delay = MockDelay::new();

    // 26_400 * 125 uV = 3_300_000 uV (3300 mV)
    let sample = dev.read_single_shot(Mux::Single1, &mut delay).unwrap();
    assert_eq!(
        sample,
        AdcSample {
            raw: 26_400,
            voltage_uv: 3_300_000,
        }
    );
    assert_eq!(sample.voltage_mv(), 3_300);
    // 4000 us nominal + 2 * 1000 us busy polls = 6_000_000 ns
    assert_eq!(delay.total_ns, 6_000_000);

    // Stuck busy times out cleanly
    dev.bus_mut().stuck_busy = true;
    assert_eq!(
        dev.read_single_shot(Mux::Diff01, &mut delay),
        Err(Status::TIMED_OUT)
    );
    dev.bus_mut().stuck_busy = false;

    // Differential negative value under ±0.512V PGA
    dev.bus_mut().regs[reg::CONVERSION as usize] = (-8_000i16) as u16;
    dev.write_config(AdsConfig {
        mux: Mux::Diff23,
        gain: Gain::Fs0_512V,
        mode: OperatingMode::Continuous,
        data_rate: DataRate::Sps860,
        enable_alert_rdy: false,
    })
    .unwrap();
    dev.start_continuous(Mux::Diff23).unwrap();
    // -8000 * 15.625 uV = -125_000 uV (-125 mV)
    assert_eq!(
        dev.read_sample(),
        Ok(AdcSample {
            raw: -8_000,
            voltage_uv: -125_000,
        })
    );

    // Thresholds and ALERT/RDY pin setup
    dev.set_thresholds(-1_000, 2_000).unwrap();
    assert_eq!(dev.bus().regs[reg::LO_THRESH as usize] as i16, -1_000);
    assert_eq!(dev.bus().regs[reg::HI_THRESH as usize] as i16, 2_000);

    dev.enable_conversion_ready_pin().unwrap();
    assert_eq!(dev.bus().regs[reg::LO_THRESH as usize], 0x0000);
    assert_eq!(dev.bus().regs[reg::HI_THRESH as usize], 0x8000);
}

#[test]
fn polymorphic_adc_channel_bounds_and_error_recovery() {
    let mut bus = MockAdsBus::new(ADDR_GND);
    bus.regs[reg::CONVERSION as usize] = 16_000u16; // 2000 mV at Fs4_096V
    let mut dev = Ads1115::with_default_address(bus);

    {
        let adc: &mut dyn AdcChannel = &mut dev;
        assert_eq!(adc.channel_count(), 4);
        assert_eq!(adc.read_mv(0), Ok(2_000));
        assert_eq!(adc.read_mv(3), Ok(2_000));
        // Channel 4 rejected before touching bus
        assert_eq!(adc.read_adc_fixed(4), Err(Status::INVALID_ARGUMENT));
    }

    dev.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(dev.read_adc_fixed(1), Err(Status::BUSY));
    assert_eq!(dev.read_mv(1), Ok(2_000));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut bus = MockAdsBus::new(ADDR_GND);
    bus.record_writes = false;
    let mut dev = Ads1115::with_default_address(bus);
    let mut delay = MockDelay::new();

    let ((), allocs) = allocations(|| {
        assert!(dev.start_single_shot(Mux::Single0).is_ok());
        assert!(dev.is_conversion_ready().is_ok());
        assert!(dev.read_sample().is_ok());
        assert!(dev.read_single_shot(Mux::Single2, &mut delay).is_ok());
        assert!(AdcChannel::read_adc_fixed(&mut dev, 1).is_ok());
        assert!(AdcChannel::read_mv(&mut dev, 3).is_ok());
    });
    assert_eq!(allocs, 0);
}
