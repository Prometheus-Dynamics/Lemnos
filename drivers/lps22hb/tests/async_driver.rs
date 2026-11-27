#![cfg(feature = "async")]

use lemnos_driver_lps22hb::{
    ALT_ADDRESS, AsyncBarometer, AsyncTempSensor, BaroSample, Config, DEFAULT_ADDRESS, FifoConfig,
    FifoMode, FifoStatus, InterruptConfig, LowPassFilter, Lps22hb, Measurement, OutputDataRate,
    Status, WHO_AM_I, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{FifoLength, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn encode_pt(raw_p: i32, raw_t: i16) -> [u8; 5] {
    let p = raw_p.to_le_bytes();
    let t = raw_t.to_le_bytes();
    [p[0], p[1], p[2], t[0], t[1]]
}

fn mock_lps22hb(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x38];
    regs[usize::from(reg::WHO_AM_I)] = WHO_AM_I;
    regs[usize::from(reg::CTRL_REG2)] = reg::CTRL2_IF_ADD_INC;
    regs[usize::from(reg::STATUS)] = reg::STATUS_P_DA | reg::STATUS_T_DA;
    regs[usize::from(reg::INT_SOURCE)] = reg::INT_SRC_IA | reg::INT_SRC_PL;
    regs[usize::from(reg::LPFP_RES)] = 0xA5;

    let sample = encode_pt(4_150_272, 2_525);
    regs[usize::from(reg::PRESS_OUT_XL)..usize::from(reg::PRESS_OUT_XL) + 5]
        .copy_from_slice(&sample);

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
        .with_pending_polls(1)
}

#[test]
fn async_init_config_features_and_rollback_match_sync() {
    let bus = mock_lps22hb(DEFAULT_ADDRESS);
    let mut dev = Lps22hb::with_default_address(bus.clone());

    block_on(async {
        assert_eq!(dev.read_who_am_i_async().await, Ok(WHO_AM_I));
        assert_eq!(dev.probe_async().await, Ok(WHO_AM_I));

        let cfg = Config {
            odr: OutputDataRate::Hz50,
            lpf: LowPassFilter::OdrDiv20,
            bdu: true,
            low_current: true,
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                watermark: 10,
                stop_on_watermark: true,
            },
        };
        dev.init_async(cfg).await.unwrap();
        assert_eq!(dev.odr(), OutputDataRate::Hz50);
        assert_eq!(dev.lpf(), LowPassFilter::OdrDiv20);
        assert!(dev.bdu_enabled());
        assert!(dev.low_current_enabled());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG2)),
            reg::CTRL2_FIFO_EN | reg::CTRL2_STOP_ON_FTH | reg::CTRL2_IF_ADD_INC
        );

        assert_eq!(dev.data_ready_async().await, Ok(true));
        assert_eq!(dev.pressure_data_ready_async().await, Ok(true));
        assert_eq!(dev.temp_data_ready_async().await, Ok(true));
        assert_eq!(dev.read_raw_pressure_async().await, Ok(4_150_272));
        assert_eq!(dev.read_pressure_pa_async().await, Ok(101_325));
        assert_eq!(dev.read_raw_temp_async().await, Ok(2_525));
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(2_525));
        assert_eq!(dev.read_temp_mc_async().await, Ok(25_250));
        assert_eq!(
            dev.read_measurement_async().await,
            Ok(Measurement {
                pressure_pa: 101_325,
                temp_c_x100: 2_525,
                temp_mc: 25_250,
            })
        );

        // Controls, offset, reference pressure, thresholds, interrupts, one-shot, reboot, reset.
        dev.set_odr_async(OutputDataRate::Hz75).await.unwrap();
        dev.set_low_pass_filter_async(LowPassFilter::OdrDiv9)
            .await
            .unwrap();
        assert_eq!(dev.reset_low_pass_filter_async().await, Ok(0xA5));
        dev.set_bdu_async(false).await.unwrap();
        dev.set_bdu_async(true).await.unwrap();
        dev.set_low_current_mode_async(false).await.unwrap();
        assert!(!dev.low_current_enabled());
        dev.set_power_down_async().await.unwrap();
        assert_eq!(dev.odr(), OutputDataRate::OneShot);
        dev.set_low_current_mode_async(true).await.unwrap();
        assert!(dev.low_current_enabled());

        dev.trigger_one_shot_async().await.unwrap();
        dev.reboot_memory_async().await.unwrap();

        dev.set_pressure_offset_rpds_async(-512).await.unwrap();
        assert_eq!(dev.read_pressure_offset_rpds_async().await, Ok(-512));

        assert_eq!(
            dev.set_reference_pressure_async(0x0080_0000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.set_reference_pressure_async(4_150_272).await.unwrap();
        assert_eq!(dev.read_reference_pressure_async().await, Ok(4_150_272));

        assert_eq!(
            dev.set_pressure_threshold_async(0x8000).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.set_pressure_threshold_async(12_000).await.unwrap();
        assert_eq!(dev.read_pressure_threshold_async().await, Ok(12_000));

        dev.set_interrupt_config_async(InterruptConfig {
            diff_en: true,
            latched: true,
            low_event: true,
            ..InterruptConfig::default()
        })
        .await
        .unwrap();
        dev.set_int_pin_routing_async(reg::CTRL3_DRDY | reg::CTRL3_INT_S_P_LOW)
            .await
            .unwrap();
        let src = dev.read_int_source_async().await.unwrap();
        assert!(src.active() && src.pressure_low() && !src.pressure_high());

        // Error propagation + shadow rollback.
        let saved_c1 = dev.ctrl_reg1_shadow();
        let saved_c2 = dev.ctrl_reg2_shadow();
        let saved_c3 = dev.ctrl_reg3_shadow();
        let saved_fifo = dev.fifo_ctrl_shadow();
        let saved_icfg = dev.interrupt_cfg_shadow();
        let saved_res = dev.res_conf_shadow();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_odr_async(OutputDataRate::Hz25).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_low_pass_filter_async(LowPassFilter::Disabled).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_low_current_mode_async(false).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.res_conf_shadow(), saved_res);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_fifo_config_async(FifoConfig::default()).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.ctrl_reg2_shadow(), saved_c2);
        assert_eq!(dev.fifo_ctrl_shadow(), saved_fifo);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_interrupt_config_async(InterruptConfig::default())
                .await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.interrupt_cfg_shadow(), saved_icfg);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.set_int_pin_routing_async(0x00).await, Err(Status::BUSY));
        assert_eq!(dev.ctrl_reg3_shadow(), saved_c3);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.soft_reset_async().await, Err(Status::BUSY));
        assert_eq!(dev.ctrl_reg2_shadow(), saved_c2);

        // Soft reset succeeds and clears shadows to defaults.
        dev.soft_reset_async().await.unwrap();
        assert_eq!(dev.ctrl_reg1_shadow(), 0x00);
        assert_eq!(dev.ctrl_reg2_shadow(), reg::CTRL2_IF_ADD_INC);
        assert_eq!(dev.ctrl_reg3_shadow(), 0x00);
        assert_eq!(dev.fifo_ctrl_shadow(), 0x00);
        assert_eq!(dev.interrupt_cfg_shadow(), 0x00);
        assert_eq!(dev.res_conf_shadow(), 0x00);
    });

    // Wrong WHO_AM_I fails async probe.
    let bad_bus = mock_lps22hb(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x00],
    );
    let mut bad_dev = Lps22hb::with_default_address(bad_bus);
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn async_fifo_burst_generic_contracts_and_zero_alloc_steady_state() {
    async fn read_baro_generic<B: AsyncBarometer>(baro: &mut B) -> BaroSample {
        baro.read_baro_fixed_async().await.unwrap()
    }

    async fn read_temp_generic<T: AsyncTempSensor>(temp: &mut T) -> i16 {
        temp.read_temp_c_x100_async().await.unwrap()
    }

    let bus = mock_lps22hb(ALT_ADDRESS).with_fifo(
        ALT_ADDRESS,
        u16::from(reg::PRESS_OUT_XL),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_STATUS),
            frame: 5,
        },
    );
    let mut dev = Lps22hb::new(bus.clone(), ALT_ADDRESS).unwrap();

    block_on(async {
        dev.init_async(Config {
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                watermark: 8,
                stop_on_watermark: false,
            },
            ..Config::default()
        })
        .await
        .unwrap();
    });

    // Warm up FIFO and register paths before counting allocations.
    bus.push_fifo(ALT_ADDRESS, &encode_pt(4_150_272, 2_525));
    block_on(async {
        let s = read_baro_generic(&mut dev).await;
        assert_eq!(
            s,
            BaroSample {
                pressure_pa: 101_325,
                temp_c_x100: 2_525,
            }
        );
        let _ = read_temp_generic(&mut dev).await;
        let _ = dev.read_fifo_status_async().await.unwrap();
        let _ = dev.status_async().await.unwrap();
        let _ = dev.read_int_source_async().await.unwrap();
    });

    bus.push_fifo(ALT_ADDRESS, &encode_pt(1_000 * 4_096, 2_100));
    bus.push_fifo(ALT_ADDRESS, &encode_pt(1_010 * 4_096, 2_200));
    bus.push_fifo(ALT_ADDRESS, &encode_pt(1_020 * 4_096, 2_300));
    bus.set_logging(false);

    let mut out = [Measurement::default(); 4];
    let ((status_before, temp, drained), allocs) = allocations(|| {
        block_on(async {
            let st = dev.read_fifo_status_async().await.unwrap();
            let first = read_baro_generic(&mut dev).await;
            let n = dev.read_fifo_burst_async(&mut out).await.unwrap();
            let t = read_temp_generic(&mut dev).await;
            let _ = dev.status_async().await.unwrap();
            let _ = dev.read_int_source_async().await.unwrap();
            assert_eq!(
                first,
                BaroSample {
                    pressure_pa: 100_000,
                    temp_c_x100: 2_100,
                }
            );
            (st, t, n)
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(
        status_before,
        FifoStatus {
            fth_reached: false,
            overrun: false,
            entries: 3,
        }
    );
    assert_eq!(temp, 2_525);
    assert_eq!(drained, 2);
    assert_eq!(
        out[0],
        Measurement {
            pressure_pa: 101_000,
            temp_c_x100: 2_200,
            temp_mc: 22_000,
        }
    );
    assert_eq!(
        out[1],
        Measurement {
            pressure_pa: 102_000,
            temp_c_x100: 2_300,
            temp_mc: 23_000,
        }
    );
}
