#![cfg(feature = "async")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_vl53l1x::{
    AsyncDistanceSensor, DEFAULT_ADDRESS, DistanceMode, DistanceSample, MODEL_ID_VL53L1X,
    RangeStatus, Roi, SensorConfig, Status, TimingBudget, Vl53l1x, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn block_on<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(val) => val,
        Poll::Pending => panic!("sync mock future returned Pending"),
    }
}

fn mock_vl53l1x(addr: u8) -> MockI2c {
    let mut result = [0u8; 17];
    result[0] = 0xE0 | 9;
    result[3] = 220;
    result[7..9].copy_from_slice(&5u16.to_be_bytes());
    result[13..15].copy_from_slice(&615u16.to_be_bytes());
    result[15..17].copy_from_slice(&500u16.to_be_bytes());

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::FIRMWARE_SYSTEM_STATUS, &[0x01])
        .with_registers(
            addr,
            reg::IDENTIFICATION_MODEL_ID,
            &MODEL_ID_VL53L1X.to_be_bytes(),
        )
        .with_registers(addr, reg::GPIO_HV_MUX_CTRL, &[0x10])
        .with_registers(addr, reg::GPIO_TIO_HV_STATUS, &[0x00])
        .with_registers(addr, reg::OSC_CALIBRATE_VAL, &512u16.to_be_bytes())
        .with_registers(addr, reg::RESULT_RANGE_STATUS, &result)
}

async fn poll_distance<D: AsyncDistanceSensor>(sensor: &mut D) -> DistanceSample {
    sensor.read_distance_fixed_async().await.unwrap()
}

#[test]
fn async_lifecycle_and_contract_work() {
    let bus = mock_vl53l1x(DEFAULT_ADDRESS);
    let mut dev = Vl53l1x::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        dev.init_async(
            SensorConfig {
                distance_mode: DistanceMode::Long,
                timing_budget: TimingBudget::Ms100,
                inter_measurement_ms: 100,
                roi: Roi::default(),
                offset_mm: Some(10),
            },
            &mut delay,
        )
        .await
        .unwrap();
        dev.start_single_shot_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SYSTEM_MODE_START), 0x10);

        let sample = poll_distance(&mut dev).await;
        assert_eq!(
            sample,
            DistanceSample {
                distance_mm: 615,
                status: RangeStatus::Valid,
                signal_kcps: Some(4_000),
            }
        );

        let blocking = dev
            .read_distance_blocking_async(&mut delay, 5)
            .await
            .unwrap();
        assert_eq!(blocking, sample);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_distance_fixed_async().await, Err(Status::BUSY));
        dev.stop_ranging_async().await.unwrap();
    });
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_vl53l1x(DEFAULT_ADDRESS);
    let mut dev = Vl53l1x::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(dev.init_async(SensorConfig::default(), &mut delay)).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.start_ranging_async().await.is_ok());
            assert!(dev.data_ready_async().await.is_ok());
            assert!(
                AsyncDistanceSensor::read_distance_fixed_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(dev.stop_ranging_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
