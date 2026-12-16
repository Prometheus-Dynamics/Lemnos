#![cfg(feature = "async")]

use lemnos_driver_adxl345::{
    ALT_ADDRESS, AccelConfig, AccelSample, ActivityConfig, Adxl345, AsyncAccelerometer,
    DEFAULT_ADDRESS, DEVICE_ID, FifoConfig, FifoMode, FifoStatus, FreefallConfig, OutputDataRate,
    PowerConfig, Range, Status, TapConfig, WakeupRate, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{FifoLength, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn encode_xyz(xyz: [i16; 3]) -> [u8; 6] {
    let mut out = [0u8; 6];
    out[0..2].copy_from_slice(&xyz[0].to_le_bytes());
    out[2..4].copy_from_slice(&xyz[1].to_le_bytes());
    out[4..6].copy_from_slice(&xyz[2].to_le_bytes());
    out
}

fn mock_adxl345(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x3A];
    regs[usize::from(reg::DEVID)] = DEVICE_ID;
    regs[usize::from(reg::BW_RATE)] = OutputDataRate::Hz100 as u8;
    let sample = encode_xyz([250, -125, 64]);
    regs[usize::from(reg::DATAX0)..usize::from(reg::DATAX0) + 6].copy_from_slice(&sample);
    regs[usize::from(reg::ACT_TAP_STATUS)] = reg::ACT_Y_SOURCE | reg::TAP_X_SOURCE;
    regs[usize::from(reg::INT_SOURCE)] = reg::INT_DATA_READY | reg::INT_SINGLE_TAP;
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
        .with_pending_polls(1)
}

#[test]
fn async_init_config_fifo_features_and_rollback_match_sync() {
    let bus = mock_adxl345(DEFAULT_ADDRESS);
    let mut dev = Adxl345::with_default_address(bus.clone());

    block_on(async {
        assert_eq!(dev.read_device_id_async().await, Ok(DEVICE_ID));
        assert_eq!(dev.probe_async().await, Ok(DEVICE_ID));

        let cfg = AccelConfig {
            range: Range::G8,
            full_res: true,
            odr: OutputDataRate::Hz400,
            low_power: true,
            int_invert: true,
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: true,
                samples: 10,
            },
        };
        dev.init_async(cfg).await.unwrap();
        assert_eq!(dev.range(), Range::G8);
        assert!(dev.full_res());
        assert_eq!(dev.odr(), OutputDataRate::Hz400);
        assert!(dev.low_power());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
            reg::POWER_MEASURE
        );

        assert_eq!(dev.read_raw_async().await, Ok([250, -125, 64]));
        assert_eq!(
            dev.read_accel_fixed_async().await,
            Ok(AccelSample::from_mg([1_000, -500, 256]))
        );

        // Fixed 10-bit scaling at +-16g = 32 mg/LSB.
        dev.set_range_async(Range::G16, false).await.unwrap();
        assert_eq!(
            dev.read_accel_fixed_async().await,
            Ok(AccelSample::from_mg([8_000, -4_000, 2_048]))
        );

        dev.set_self_test_async(true).await.unwrap();
        dev.set_int_invert_async(false).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::DATA_FORMAT)),
            reg::FORMAT_SELF_TEST | (Range::G16 as u8)
        );

        dev.set_odr_async(OutputDataRate::Hz50, true).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::BW_RATE)),
            reg::BW_LOW_POWER | (OutputDataRate::Hz50 as u8)
        );
        assert_eq!(
            dev.set_odr_async(OutputDataRate::Hz1600, true).await,
            Err(Status::INVALID_ARGUMENT)
        );

        dev.set_standby_async().await.unwrap();
        dev.set_sleep_async(true, WakeupRate::Hz4).await.unwrap();
        dev.set_auto_sleep_async(true).await.unwrap();
        dev.set_measure_async(true).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
            reg::POWER_LINK
                | reg::POWER_AUTO_SLEEP
                | reg::POWER_MEASURE
                | reg::POWER_SLEEP
                | (WakeupRate::Hz4 as u8)
        );
        dev.set_power_config_async(PowerConfig {
            measure: true,
            ..PowerConfig::default()
        })
        .await
        .unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::POWER_CTL)),
            reg::POWER_MEASURE
        );

        dev.set_offsets_async(-5, 10, -20).await.unwrap();
        assert_eq!(dev.read_offsets_async().await, Ok([-5, 10, -20]));

        dev.configure_tap_async(TapConfig {
            threshold: 40,
            duration: 12,
            latent: 60,
            window: 160,
            axes_mask: reg::TAP_X_EN | reg::TAP_Y_EN,
        })
        .await
        .unwrap();
        dev.configure_activity_async(ActivityConfig {
            act_threshold: 24,
            inact_threshold: 8,
            inact_time_s: 5,
            act_inact_ctl: reg::ACT_X_EN | reg::INACT_Z_EN,
        })
        .await
        .unwrap();
        dev.configure_freefall_async(FreefallConfig {
            threshold: 0x06,
            time: 0x18,
        })
        .await
        .unwrap();
        dev.set_int_enable_async(reg::INT_DATA_READY | reg::INT_SINGLE_TAP)
            .await
            .unwrap();
        dev.set_int_map_async(reg::INT_SINGLE_TAP).await.unwrap();

        let src = dev.read_int_source_async().await.unwrap();
        assert!(src.data_ready());
        assert!(src.single_tap());
        let st = dev.read_act_tap_status_async().await.unwrap();
        assert!(st.act_y());
        assert!(st.tap_x());

        // Error propagation + shadow rollback.
        let saved_df = dev.data_format_shadow();
        let saved_bw = dev.bw_rate_shadow();
        let saved_fifo = dev.fifo_ctl_shadow();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_range_async(Range::G2, true).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.data_format_shadow(), saved_df);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_odr_async(OutputDataRate::Hz100, false).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.bw_rate_shadow(), saved_bw);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_fifo_config_async(FifoConfig {
                mode: FifoMode::Bypass,
                trigger_int2: false,
                samples: 0,
            })
            .await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.fifo_ctl_shadow(), saved_fifo);
    });

    // Wrong DEVID fails async probe.
    let bad_bus = mock_adxl345(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::DEVID),
        &[0x00],
    );
    let mut bad_dev = Adxl345::with_default_address(bad_bus);
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn async_fifo_burst_generic_trait_and_zero_alloc_steady_state() {
    async fn read_generic<A: AsyncAccelerometer>(accel: &mut A) -> AccelSample {
        accel.read_accel_fixed_async().await.unwrap()
    }

    let bus = mock_adxl345(ALT_ADDRESS).with_fifo(
        ALT_ADDRESS,
        u16::from(reg::DATAX0),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_STATUS),
            frame: 6,
        },
    );
    let mut dev = Adxl345::new(bus.clone(), ALT_ADDRESS).unwrap();

    block_on(async {
        dev.init_async(AccelConfig {
            range: Range::G16,
            full_res: true,
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: false,
                samples: 8,
            },
            ..AccelConfig::default()
        })
        .await
        .unwrap();
    });

    // Push 1 sample to warm up FIFO read paths, then push 3 for measured 0-alloc burst + generic read.
    bus.push_fifo(ALT_ADDRESS, &encode_xyz([250, 0, -250]));
    block_on(async {
        let s = read_generic(&mut dev).await;
        assert_eq!(s, AccelSample::from_mg([1_000, 0, -1_000]));
        let _ = dev.read_fifo_status_async().await.unwrap();
        let _ = dev.read_int_source_async().await.unwrap();
        let _ = dev.read_act_tap_status_async().await.unwrap();
    });

    bus.push_fifo(ALT_ADDRESS, &encode_xyz([100, -200, 250]));
    bus.push_fifo(ALT_ADDRESS, &encode_xyz([10, 20, 30]));
    bus.push_fifo(ALT_ADDRESS, &encode_xyz([-50, 60, -70]));
    bus.set_logging(false);

    let mut out = [AccelSample::default(); 4];
    let ((status_before, drained), allocs) = allocations(|| {
        block_on(async {
            let st = dev.read_fifo_status_async().await.unwrap();
            let first = read_generic(&mut dev).await;
            let n = dev.read_fifo_burst_async(&mut out).await.unwrap();
            let _ = dev.read_int_source_async().await.unwrap();
            let _ = dev.read_act_tap_status_async().await.unwrap();
            assert_eq!(first, AccelSample::from_mg([400, -800, 1_000]));
            (st, n)
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(
        status_before,
        FifoStatus {
            triggered: false,
            entries: 3,
        }
    );
    assert_eq!(drained, 2);
    assert_eq!(out[0], AccelSample::from_mg([40, 80, 120]));
    assert_eq!(out[1], AccelSample::from_mg([-200, 240, -280]));
}
