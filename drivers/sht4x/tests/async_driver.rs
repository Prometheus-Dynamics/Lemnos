#![cfg(feature = "async")]

mod common;

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use common::{Sht4xMockI2c, encode_words};
use lemnos_driver_sht4x::{
    AsyncHumiditySensor, AsyncTempSensor, DEFAULT_ADDRESS, HeaterPulse, HumiditySample,
    Measurement, Repeatability, Sht4x, Status, cmd,
};
use lemnos_hal::i2c::ErrorKind;
use lemnos_hal::mock::MockDelay;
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

async fn read_both<S: AsyncHumiditySensor + AsyncTempSensor>(
    sensor: &mut S,
) -> (HumiditySample, i16) {
    let hum = sensor.read_humidity_fixed_async().await.unwrap();
    let temp = sensor.read_temp_c_x100_async().await.unwrap();
    (hum, temp)
}

#[test]
fn async_lifecycle_heaters_crc_and_traits() {
    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    bus.measurement_frame = encode_words(26_214, 29_360);
    bus.serial_frame = encode_words(0xA55A, 0x5AA5);
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());

    block_on(async {
        dev.soft_reset_async().await.unwrap();
        assert_eq!(dev.read_serial_async().await, Ok(0xA55A_5AA5));

        let expected = Measurement {
            temp_mc: 25_000,
            rh_mpct: 50_001,
        };
        assert_eq!(
            dev.measure_with_async(Repeatability::High).await,
            Ok(expected)
        );
        assert_eq!(
            dev.measure_with_async(Repeatability::Medium).await,
            Ok(expected)
        );
        assert_eq!(
            dev.measure_with_async(Repeatability::Low).await,
            Ok(expected)
        );

        for pulse in [
            HeaterPulse::Mw200For1s,
            HeaterPulse::Mw200For100ms,
            HeaterPulse::Mw110For1s,
            HeaterPulse::Mw110For100ms,
            HeaterPulse::Mw20For1s,
            HeaterPulse::Mw20For100ms,
        ] {
            assert_eq!(dev.measure_with_heater_async(pulse).await, Ok(expected));
        }

        let (hum, temp) = read_both(&mut dev).await;
        assert_eq!(
            hum,
            HumiditySample {
                rh_pct_x100: 5_000,
                temp_c_x100: 2_500,
            }
        );
        assert_eq!(temp, 2_500);

        // Bus error & recovery.
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_humidity_fixed_async().await, Err(Status::BUSY));
        dev.bus_mut().fail_queue.push_back(ErrorKind::Bus);
        assert_eq!(dev.read_temp_c_x100_async().await, Err(Status::IO));

        // Corrupt both CRC words independently.
        dev.bus_mut().corrupt_word0_crc = true;
        assert_eq!(dev.measure_async().await, Err(Status::IO));
        assert_eq!(dev.read_serial_async().await, Err(Status::IO));
        dev.bus_mut().corrupt_word0_crc = false;

        dev.bus_mut().corrupt_word1_crc = true;
        assert_eq!(dev.measure_async().await, Err(Status::IO));
        assert_eq!(dev.read_serial_async().await, Err(Status::IO));
        dev.bus_mut().corrupt_word1_crc = false;

        assert_eq!(dev.measure_async().await, Ok(expected));
    });

    // Delay accounting:
    // soft_reset(1) + serial(1) + H/M/L(9+5+2) + 3*1100 + 3*110
    // + read_both(9+9) + 2x bad measure(9+9) + 2x bad serial(1+1) + final measure(9)
    let expected_ms: u64 = 1 + 1 + 9 + 5 + 2 + 3 * 1_100 + 3 * 110 + 9 + 9 + 9 + 1 + 9 + 1 + 9;
    assert_eq!(dev.delay().total_ns, expected_ms * 1_000_000);

    assert_eq!(
        dev.bus().commands,
        vec![
            cmd::SOFT_RESET,
            cmd::READ_SERIAL,
            cmd::MEASURE_HIGH,
            cmd::MEASURE_MEDIUM,
            cmd::MEASURE_LOW,
            cmd::HEATER_200MW_1S,
            cmd::HEATER_200MW_100MS,
            cmd::HEATER_110MW_1S,
            cmd::HEATER_110MW_100MS,
            cmd::HEATER_20MW_1S,
            cmd::HEATER_20MW_100MS,
            cmd::MEASURE_HIGH,
            cmd::MEASURE_HIGH,
            cmd::MEASURE_HIGH,
            cmd::READ_SERIAL,
            cmd::MEASURE_HIGH,
            cmd::READ_SERIAL,
            cmd::MEASURE_HIGH,
        ]
    );
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = Sht4xMockI2c::new(DEFAULT_ADDRESS);
    bus.record_commands = false;
    let mut dev = Sht4x::with_default_address(bus, MockDelay::new());

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.soft_reset_async().await.is_ok());
            assert!(dev.read_serial_async().await.is_ok());
            assert!(dev.measure_async().await.is_ok());
            assert!(dev.measure_with_async(Repeatability::Low).await.is_ok());
            assert!(
                dev.measure_with_heater_async(HeaterPulse::Mw110For100ms)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncHumiditySensor::read_humidity_fixed_async(&mut dev)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev)
                    .await
                    .is_ok()
            );
        });
    });
    assert_eq!(allocs, 0);
}
