#![cfg(feature = "async")]

use lemnos_driver_lsm6dso::{
    ADDR_HIGH, AccelRange, AsyncImu6Dof, AsyncTempSensor, DEFAULT_ADDRESS, DataStatus, GyroRange,
    ImuConfig, ImuFixedSample, Lsm6dso, Odr, RawSample, Status, WHO_AM_I_VALUE, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::asynch::delay::DelayNs as AsyncDelayNs;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_async_lsm6dso(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_pending_polls(1)
        .with_registers(addr, u16::from(reg::WHO_AM_I), &[WHO_AM_I_VALUE])
        .with_registers(addr, u16::from(reg::CTRL1_XL), &[0x00])
        .with_registers(addr, u16::from(reg::CTRL2_G), &[0x00])
        .with_registers(addr, u16::from(reg::CTRL3_C), &[reg::CTRL3_IF_INC])
        .with_registers(addr, u16::from(reg::CTRL4_C), &[0x00])
        .with_registers(
            addr,
            u16::from(reg::STATUS_REG),
            &[reg::STATUS_XLDA | reg::STATUS_GDA | reg::STATUS_TDA],
        )
        .with_registers(addr, u16::from(reg::OUT_TEMP_L), &[0u8; 14])
}

fn load_burst(bus: MockI2c, addr: u8, temp: i16, gyro: [i16; 3], accel: [i16; 3]) -> MockI2c {
    let mut bytes = [0u8; 14];
    bytes[0..2].copy_from_slice(&temp.to_le_bytes());
    bytes[2..4].copy_from_slice(&gyro[0].to_le_bytes());
    bytes[4..6].copy_from_slice(&gyro[1].to_le_bytes());
    bytes[6..8].copy_from_slice(&gyro[2].to_le_bytes());
    bytes[8..10].copy_from_slice(&accel[0].to_le_bytes());
    bytes[10..12].copy_from_slice(&accel[1].to_le_bytes());
    bytes[12..14].copy_from_slice(&accel[2].to_le_bytes());
    bus.with_registers(addr, u16::from(reg::OUT_TEMP_L), &bytes)
}

struct AsyncResetClearingDelay {
    inner: MockDelay,
    bus: MockI2c,
    addr: u8,
    clear_on_call: u32,
    pending_calls: u32,
}

impl AsyncResetClearingDelay {
    fn new(bus: MockI2c, addr: u8, clear_on_call: u32) -> Self {
        Self {
            inner: MockDelay::new(),
            bus,
            addr,
            clear_on_call,
            pending_calls: 0,
        }
    }
}

impl AsyncDelayNs for AsyncResetClearingDelay {
    async fn delay_ns(&mut self, ns: u32) {
        AsyncDelayNs::delay_ns(&mut self.inner, ns).await;
        let ctrl3 = self.bus.register(self.addr, u16::from(reg::CTRL3_C));
        if (ctrl3 & reg::CTRL3_SW_RESET) != 0 {
            self.pending_calls += 1;
            if self.pending_calls >= self.clear_on_call {
                let _ = self.bus.clone().with_registers(
                    self.addr,
                    u16::from(reg::CTRL3_C),
                    &[ctrl3 & !reg::CTRL3_SW_RESET],
                );
                self.pending_calls = 0;
            }
        }
    }
}

async fn read_imu_generic<M: AsyncImu6Dof>(imu: &mut M) -> ImuFixedSample {
    imu.read_imu_fixed_async().await.unwrap()
}

async fn read_temp_generic<T: AsyncTempSensor>(temp: &mut T) -> (i16, i16) {
    let x100 = temp.read_temp_c_x100_async().await.unwrap();
    let x10 = temp.read_temp_c_x10_async().await.unwrap();
    (x100, x10)
}

#[test]
fn async_probe_reset_init_reads_contracts_and_error_recovery() {
    // Wrong WHO_AM_I fails probe_async and init_async without resetting or delaying.
    let bad_bus = mock_async_lsm6dso(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x00],
    );
    let mut bad_dev = Lsm6dso::with_default_address(bad_bus.clone());
    let mut bad_delay = AsyncResetClearingDelay::new(bad_bus.clone(), DEFAULT_ADDRESS, 1);
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
        assert_eq!(
            bad_dev
                .init_async(ImuConfig::default(), &mut bad_delay)
                .await,
            Err(Status::NO_DEVICE)
        );
    });
    assert_eq!(bad_delay.inner.total_ns, 0);
    assert_eq!(
        bad_bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL1_XL)),
        0x00
    );

    // Stuck reset times out after 20 ms in async mode.
    let bus = load_burst(
        mock_async_lsm6dso(ADDR_HIGH),
        ADDR_HIGH,
        64,                 // +25.25 °C (25_250 m°C)
        [2, -4, 100],       // at Dps500 (17.5 mdps/LSB): 35, -70, 1750 mdps
        [1_000, -2_000, 0], // at G4 (0.122 mg/LSB): 122, -244, 0 mg
    );
    let mut dev = Lsm6dso::new(bus.clone(), ADDR_HIGH).unwrap();
    let mut stuck_delay = MockDelay::new();
    block_on(async {
        assert_eq!(
            dev.soft_reset_async(&mut stuck_delay).await,
            Err(Status::TIMED_OUT)
        );
    });
    assert_eq!(stuck_delay.calls, 20);
    assert_eq!(stuck_delay.total_ns, 20_000_000);

    // Valid async init, burst reads, status, contracts, power-down, and error recovery.
    let mut delay = AsyncResetClearingDelay::new(bus.clone(), ADDR_HIGH, 2);
    let cfg = ImuConfig {
        accel_range: AccelRange::G4,
        gyro_range: GyroRange::Dps500,
        accel_odr: Odr::Hz208,
        gyro_odr: Odr::Hz416,
    };
    let expected = ImuFixedSample {
        accel_mg: [122, -244, 0],
        gyro_mdps: [35, -70, 1_750],
        temp_c_x100: 2_525,
    };

    block_on(async {
        dev.init_async(cfg, &mut delay).await.unwrap();
        assert_eq!(dev.config(), cfg);
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::CTRL3_C)),
            reg::CTRL3_BDU | reg::CTRL3_IF_INC
        );
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::CTRL1_XL)),
            cfg.ctrl1_xl()
        );
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::CTRL2_G)),
            cfg.ctrl2_g()
        );

        assert_eq!(
            dev.read_status_async().await,
            Ok(DataStatus(
                reg::STATUS_XLDA | reg::STATUS_GDA | reg::STATUS_TDA
            ))
        );
        assert_eq!(
            dev.read_raw_async().await,
            Ok(RawSample {
                temp: 64,
                gyro: [2, -4, 100],
                accel: [1_000, -2_000, 0],
            })
        );
        assert_eq!(dev.read_imu_fixed_async().await, Ok(expected));
        assert_eq!(read_imu_generic(&mut dev).await, expected);
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(2_525));
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_250));
        assert_eq!(read_temp_generic(&mut dev).await, (2_525, 253));

        dev.set_power_down_async().await.unwrap();
        assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL1_XL)), 0x00);
        assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::CTRL2_G)), 0x00);

        // Bus error propagation and recovery.
        bus.fail_next(ErrorKind::Nack);
        assert_eq!(dev.read_imu_fixed_async().await, Err(Status::IO));
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_temp_mc_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_250));
    });

    assert_eq!(delay.inner.calls, 2);
    assert_eq!(delay.inner.total_ns, 2_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = load_burst(
        mock_async_lsm6dso(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        -6_400, // 0.00 °C
        [0, 4, 0],
        [1_000, 0, -1_000],
    );
    let mut dev = Lsm6dso::with_default_address(bus.clone());
    let mut delay = AsyncResetClearingDelay::new(bus.clone(), DEFAULT_ADDRESS, 1);

    block_on(async {
        dev.init_async(ImuConfig::default(), &mut delay)
            .await
            .unwrap();
        dev.probe_async().await.unwrap();
        dev.soft_reset_async(&mut delay).await.unwrap();
        dev.read_status_async().await.unwrap();
        dev.read_raw_async().await.unwrap();
        dev.read_imu_fixed_async().await.unwrap();
        dev.read_temp_c_x100_async().await.unwrap();
        dev.read_temp_mc_async().await.unwrap();
        dev.set_power_down_async().await.unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.probe_async().await.is_ok());
            assert!(dev.soft_reset_async(&mut delay).await.is_ok());
            assert!(
                dev.init_async(ImuConfig::default(), &mut delay)
                    .await
                    .is_ok()
            );
            assert!(dev.read_status_async().await.unwrap().accel_ready());
            assert!(dev.read_raw_async().await.is_ok());
            assert!(dev.read_imu_fixed_async().await.is_ok());
            assert!(AsyncImu6Dof::read_imu_fixed_async(&mut dev).await.is_ok());
            assert_eq!(dev.read_temp_c_x100_async().await, Ok(0));
            assert_eq!(dev.read_temp_mc_async().await, Ok(0));
            assert_eq!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev).await,
                Ok(0)
            );
            assert_eq!(
                AsyncTempSensor::read_temp_c_x10_async(&mut dev).await,
                Ok(0)
            );
            assert!(dev.set_power_down_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
