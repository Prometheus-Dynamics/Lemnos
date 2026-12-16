#![cfg(feature = "async")]

mod common;

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use common::{DATASHEET_COEFFS, DATASHEET_D1, DATASHEET_D2, Ms5611MockI2c, prom_with_crc};
use lemnos_driver_ms5611::{
    AsyncBarometer, AsyncTempSensor, BaroSample, DEFAULT_ADDRESS, Measurement, Ms5611,
    Oversampling, Status, cmd,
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

async fn read_both<S: AsyncBarometer + AsyncTempSensor>(sensor: &mut S) -> (BaroSample, i16) {
    let baro = sensor.read_baro_fixed_async().await.unwrap();
    let temp = sensor.read_temp_c_x100_async().await.unwrap();
    (baro, temp)
}

#[test]
fn async_lifecycle_osr_crc_and_traits() {
    let mut dev =
        Ms5611::with_default_address(Ms5611MockI2c::new(DEFAULT_ADDRESS), MockDelay::new());

    block_on(async {
        // Before init -> FAILED_PRECONDITION.
        assert_eq!(
            dev.read_measurement_async().await,
            Err(Status::FAILED_PRECONDITION)
        );
        assert_eq!(
            dev.read_temperature_only_async().await,
            Err(Status::FAILED_PRECONDITION)
        );

        // Corrupt CRC rejected on init_async.
        dev.bus_mut().prom[7] ^= 0x0002;
        assert_eq!(dev.init_async().await, Err(Status::IO));
        assert_eq!(dev.calibration(), None);

        // Restore valid PROM and initialize.
        dev.bus_mut().prom = prom_with_crc(DATASHEET_COEFFS);
        let calib = dev.init_async().await.unwrap();
        assert_eq!(calib.c1, DATASHEET_COEFFS[0]);
        assert_eq!(calib.c6, DATASHEET_COEFFS[5]);

        assert_eq!(dev.read_raw_d1_async().await, Ok(DATASHEET_D1));
        assert_eq!(dev.read_raw_d2_async().await, Ok(DATASHEET_D2));

        let expected = Measurement {
            pressure_pa: 100_009,
            temp_c_x100: 2_007,
            temp_mc: 20_079,
        };
        for osr in [
            Oversampling::Osr256,
            Oversampling::Osr512,
            Oversampling::Osr1024,
            Oversampling::Osr2048,
            Oversampling::Osr4096,
        ] {
            dev.set_oversampling(osr);
            assert_eq!(dev.read_measurement_async().await, Ok(expected));
        }

        let (baro, temp) = read_both(&mut dev).await;
        assert_eq!(
            baro,
            BaroSample {
                pressure_pa: 100_009,
                temp_c_x100: 2_007,
            }
        );
        assert_eq!(temp, 2_007);
        assert_eq!(dev.read_temperature_mc_async().await, Ok(20_079));

        // Bus error & clean recovery.
        dev.bus_mut()
            .fail_queue
            .push_back(ErrorKind::ArbitrationLoss);
        assert_eq!(dev.read_baro_fixed_async().await, Err(Status::BUSY));
        dev.bus_mut().fail_queue.push_back(ErrorKind::Bus);
        assert_eq!(dev.read_temp_c_x100_async().await, Err(Status::IO));

        assert_eq!(dev.read_measurement_async().await, Ok(expected));
    });

    // Verify last two commands are D2 + ADC_READ from final read_measurement_async.
    let len = dev.bus().commands.len();
    assert_eq!(
        &dev.bus().commands[len - 4..],
        &[
            Oversampling::Osr4096.d1_command(),
            cmd::ADC_READ,
            Oversampling::Osr4096.d2_command(),
            cmd::ADC_READ,
        ]
    );

    // Delay accounting:
    // 2x reset (6 ms)
    // + raw D1 + raw D2 at OSR 4096 (2 * 9100 us)
    // + 5 OSR measurements (2 * (650 + 1200 + 2300 + 4600 + 9100) us)
    // + read_both (2 + 1 = 3 * 9100 us)
    // + read_temperature_mc_async (1 * 9100 us)
    // + final read_measurement_async (2 * 9100 us)
    let expected_us: u64 = 2 * 3_000
        + 2 * 9_100
        + 2 * (650 + 1_200 + 2_300 + 4_600 + 9_100)
        + 3 * 9_100
        + 9_100
        + 2 * 9_100;
    assert_eq!(dev.delay().total_ns, expected_us * 1_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let mut bus = Ms5611MockI2c::new(DEFAULT_ADDRESS);
    bus.record_commands = false;
    let mut dev = Ms5611::with_default_address(bus, MockDelay::new());
    block_on(dev.init_async()).unwrap();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.reset_async().await.is_ok());
            assert!(dev.read_prom_async().await.is_ok());
            assert!(dev.read_raw_d1_async().await.is_ok());
            assert!(dev.read_raw_d2_async().await.is_ok());
            assert!(dev.read_measurement_async().await.is_ok());
            assert!(dev.read_temperature_only_async().await.is_ok());
            assert!(dev.read_temperature_mc_async().await.is_ok());
            assert!(
                AsyncBarometer::read_baro_fixed_async(&mut dev)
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
