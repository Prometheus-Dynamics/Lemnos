#![cfg(feature = "async")]

use lemnos_driver_lis2dh12::{
    ALT_ADDRESS, AUTO_INC_BIT, AccelConfig, AccelSample, AsyncAccelerometer, ClickConfig,
    DEFAULT_ADDRESS, FifoConfig, FifoMode, FifoStatus, HighPassConfig, HighPassMode, IntChannel,
    InterruptConfig, Lis2dh12, OutputDataRate, PowerMode, Range, SelfTest, Status, WHO_AM_I, reg,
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

fn mock_lis2dh12(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x40];
    regs[usize::from(reg::WHO_AM_I)] = WHO_AM_I;
    regs[usize::from(reg::CTRL_REG0)] = reg::CTRL0_REQUIRED;
    regs[usize::from(reg::CTRL_REG1)] = reg::CTRL1_XYZ_EN;
    regs[usize::from(reg::STATUS_REG)] =
        reg::STATUS_ZYXDA | reg::STATUS_ZDA | reg::STATUS_YDA | reg::STATUS_XDA;
    regs[usize::from(reg::STATUS_REG_AUX)] = reg::AUX_TDA;
    regs[usize::from(reg::INT1_SRC)] = reg::INT_SRC_IA | reg::INT_SRC_YH;
    regs[usize::from(reg::INT2_SRC)] = reg::INT_SRC_IA | reg::INT_SRC_XL;
    regs[usize::from(reg::CLICK_SRC)] =
        reg::CLICK_SRC_IA | reg::CLICK_SRC_SCLICK | reg::CLICK_SRC_X;

    let sample = encode_xyz([16_000, -8_000, 4_096]);
    let temp = (9i16 << 6).to_le_bytes();

    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
        .with_registers(addr, u16::from(reg::OUT_X_L | AUTO_INC_BIT), &sample)
        .with_registers(addr, u16::from(reg::OUT_TEMP_L | AUTO_INC_BIT), &temp)
        .with_pending_polls(1)
}

#[test]
fn async_init_config_features_temp_and_rollback_match_sync() {
    let bus = mock_lis2dh12(DEFAULT_ADDRESS);
    let mut dev = Lis2dh12::with_default_address(bus.clone());

    block_on(async {
        assert_eq!(dev.read_who_am_i_async().await, Ok(WHO_AM_I));
        assert_eq!(dev.probe_async().await, Ok(WHO_AM_I));

        let cfg = AccelConfig {
            range: Range::G8,
            mode: PowerMode::HighRes,
            odr: OutputDataRate::Hz400,
            axes: reg::CTRL1_XYZ_EN,
            bdu: true,
            temp_enable: true,
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: true,
                watermark: 10,
            },
        };
        dev.init_async(cfg).await.unwrap();
        assert_eq!(dev.range(), Range::G8);
        assert_eq!(dev.power_mode(), PowerMode::HighRes);
        assert_eq!(dev.odr(), OutputDataRate::Hz400);
        assert!(dev.temp_enabled());
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG5)),
            reg::CTRL5_FIFO_EN
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::TEMP_CFG_REG)),
            reg::TEMP_CFG_ENABLE
        );

        assert_eq!(dev.data_ready_async().await, Ok(true));
        assert_eq!(dev.temp_data_ready_async().await, Ok(true));
        assert_eq!(dev.read_raw_async().await, Ok([16_000, -8_000, 4_096]));
        // HighRes +-8g = 4 mg/LSB -> [1000, -500, 256] * 4 = [4000, -2000, 1024] mg.
        assert_eq!(
            dev.read_accel_fixed_async().await,
            Ok(AccelSample::from_mg([4_000, -2_000, 1_024]))
        );
        assert_eq!(dev.read_temp_delta_c_x100_async().await, Ok(225));
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(2_725));

        // Switch to LowPower and ±16g (192 mg/LSB after >> 8) + 8-bit temp (1 °C/LSB).
        dev.set_power_mode_async(PowerMode::LowPower).await.unwrap();
        dev.set_range_async(Range::G16).await.unwrap();
        assert_eq!(
            dev.read_accel_fixed_async().await,
            Ok(AccelSample::from_mg([11_904, -6_144, 3_072]))
        );
        assert_eq!(dev.read_temp_delta_c_x100_async().await, Ok(200));
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(2_700));

        // LowPowerHz1620 valid in LowPower, blocks switching back to HighRes until ODR changes.
        dev.set_odr_async(OutputDataRate::LowPowerHz1620)
            .await
            .unwrap();
        assert_eq!(
            dev.set_power_mode_async(PowerMode::HighRes).await,
            Err(Status::INVALID_ARGUMENT)
        );
        dev.set_odr_async(OutputDataRate::Hz100).await.unwrap();
        dev.set_power_mode_async(PowerMode::HighRes).await.unwrap();

        dev.set_axes_async(reg::CTRL1_XYZ_EN).await.unwrap();
        dev.set_self_test_async(SelfTest::SelfTest0).await.unwrap();
        dev.set_bdu_async(false).await.unwrap();
        dev.set_temp_enabled_async(true).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_REG4)) & reg::CTRL4_BDU,
            reg::CTRL4_BDU
        );
        dev.set_sdo_pullup_disconnected_async(true).await.unwrap();
        dev.reboot_memory_async().await.unwrap();

        // High-pass filter + reference.
        dev.set_high_pass_async(HighPassConfig {
            mode: HighPassMode::Normal,
            cutoff: 1,
            fds: true,
            hp_click: true,
            hp_ia2: true,
            hp_ia1: true,
        })
        .await
        .unwrap();
        dev.set_reference_async(0x33).await.unwrap();
        assert_eq!(dev.read_reference_async().await, Ok(0x33));

        // Interrupts, click, and activity wake.
        dev.configure_interrupt_async(
            IntChannel::Int1,
            InterruptConfig {
                cfg: reg::INT_CFG_YHIE,
                threshold: 25,
                duration: 3,
                latched: true,
            },
        )
        .await
        .unwrap();
        dev.configure_interrupt_async(
            IntChannel::Int2,
            InterruptConfig {
                cfg: reg::INT_CFG_XLIE,
                threshold: 12,
                duration: 2,
                latched: false,
            },
        )
        .await
        .unwrap();
        dev.set_int1_pin_routing_async(reg::CTRL3_I1_IA1 | reg::CTRL3_I1_ZYXDA)
            .await
            .unwrap();
        dev.set_int2_pin_routing_async(reg::CTRL6_I2_IA2)
            .await
            .unwrap();
        dev.set_int_polarity_async(true).await.unwrap();

        let src1 = dev.read_int_source_async(IntChannel::Int1).await.unwrap();
        assert!(src1.active() && src1.y_high());
        let src2 = dev.read_int_source_async(IntChannel::Int2).await.unwrap();
        assert!(src2.active() && src2.x_low());

        dev.configure_click_async(ClickConfig {
            cfg: reg::CLICK_CFG_XS,
            threshold: 30,
            latched: true,
            time_limit: 15,
            time_latency: 25,
            time_window: 60,
        })
        .await
        .unwrap();
        let click = dev.read_click_source_async().await.unwrap();
        assert!(click.active() && click.single_click() && click.x());

        dev.set_activity_wake_async(18, 50).await.unwrap();
        dev.set_power_down_async().await.unwrap();
        assert_eq!(dev.odr(), OutputDataRate::PowerDown);

        // Error propagation + shadow rollback.
        let saved_c1 = dev.ctrl_reg1_shadow();
        let saved_c4 = dev.ctrl_reg4_shadow();
        let saved_c5 = dev.ctrl_reg5_shadow();
        let saved_fifo = dev.fifo_ctrl_shadow();
        let saved_temp = dev.temp_cfg_shadow();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.set_range_async(Range::G2).await, Err(Status::BUSY));
        assert_eq!(dev.ctrl_reg4_shadow(), saved_c4);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_odr_async(OutputDataRate::Hz50).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.ctrl_reg1_shadow(), saved_c1);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_fifo_config_async(FifoConfig {
                mode: FifoMode::Bypass,
                trigger_int2: false,
                watermark: 0,
            })
            .await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.ctrl_reg5_shadow(), saved_c5);
        assert_eq!(dev.fifo_ctrl_shadow(), saved_fifo);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.set_temp_enabled_async(false).await, Err(Status::BUSY));
        assert_eq!(dev.temp_cfg_shadow(), saved_temp);
    });

    // Wrong WHO_AM_I fails async probe.
    let bad_bus = mock_lis2dh12(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x00],
    );
    let mut bad_dev = Lis2dh12::with_default_address(bad_bus);
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
    });
}

#[test]
fn async_fifo_burst_generic_trait_and_zero_alloc_steady_state() {
    async fn read_generic<A: AsyncAccelerometer>(accel: &mut A) -> AccelSample {
        accel.read_accel_fixed_async().await.unwrap()
    }

    let bus = mock_lis2dh12(ALT_ADDRESS).with_fifo(
        ALT_ADDRESS,
        u16::from(reg::OUT_X_L | AUTO_INC_BIT),
        FifoLength::Frames {
            register: u16::from(reg::FIFO_SRC_REG),
            frame: 6,
        },
    );
    let mut dev = Lis2dh12::new(bus.clone(), ALT_ADDRESS).unwrap();

    block_on(async {
        dev.init_async(AccelConfig {
            range: Range::G4,
            mode: PowerMode::HighRes, // 2 mg/LSB after >> 4
            temp_enable: true,
            fifo: FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: false,
                watermark: 8,
            },
            ..AccelConfig::default()
        })
        .await
        .unwrap();
    });

    // Warm up FIFO and register read paths before counting allocations.
    bus.push_fifo(ALT_ADDRESS, &encode_xyz([500 << 4, 0, (-500i16) << 4]));
    block_on(async {
        let s = read_generic(&mut dev).await;
        assert_eq!(s, AccelSample::from_mg([1_000, 0, -1_000]));
        let _ = dev.read_fifo_status_async().await.unwrap();
        let _ = dev.read_status_async().await.unwrap();
        let _ = dev.read_temp_c_x100_async().await.unwrap();
        let _ = dev.read_int_source_async(IntChannel::Int1).await.unwrap();
        let _ = dev.read_click_source_async().await.unwrap();
    });

    bus.push_fifo(
        ALT_ADDRESS,
        &encode_xyz([200 << 4, (-400i16) << 4, 500 << 4]),
    );
    bus.push_fifo(ALT_ADDRESS, &encode_xyz([10 << 4, 20 << 4, 30 << 4]));
    bus.push_fifo(
        ALT_ADDRESS,
        &encode_xyz([(-50i16) << 4, 60 << 4, (-70i16) << 4]),
    );
    bus.set_logging(false);

    let mut out = [AccelSample::default(); 4];
    let ((status_before, temp, drained), allocs) = allocations(|| {
        block_on(async {
            let st = dev.read_fifo_status_async().await.unwrap();
            let first = read_generic(&mut dev).await;
            let n = dev.read_fifo_burst_async(&mut out).await.unwrap();
            let t = dev.read_temp_c_x100_async().await.unwrap();
            let _ = dev.read_status_async().await.unwrap();
            let _ = dev.read_int_source_async(IntChannel::Int1).await.unwrap();
            let _ = dev.read_click_source_async().await.unwrap();
            assert_eq!(first, AccelSample::from_mg([400, -800, 1_000]));
            (st, t, n)
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(
        status_before,
        FifoStatus {
            watermark: false,
            overrun: false,
            empty: false,
            entries: 3,
        }
    );
    assert_eq!(temp, 2_725);
    assert_eq!(drained, 2);
    assert_eq!(out[0], AccelSample::from_mg([20, 40, 60]));
    assert_eq!(out[1], AccelSample::from_mg([-100, 120, -140]));
}
