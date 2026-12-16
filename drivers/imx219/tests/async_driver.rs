#![cfg(feature = "async")]

use lemnos_driver_imx219::{
    CHIP_ID, DEFAULT_ADDRESS, Imx219, Mode, SensorConfig, Status, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_imx219() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_H, &[0x02, 0x19])
        .with_pending_polls(1)
}

#[test]
fn async_configure_stream_and_controls_match_sync() {
    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.chip_id_async().await.unwrap(), CHIP_ID);
        cam.configure_mode_async(Mode::Hd1080pRaw10, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.mode(), Some(Mode::Hd1080pRaw10));
        assert_eq!(bus.value(DEFAULT_ADDRESS, reg::X_OUTPUT_SIZE_H, 2), 1920);
        assert_eq!(bus.value(DEFAULT_ADDRESS, reg::Y_OUTPUT_SIZE_H, 2), 1080);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_MODE_H), 0x00);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BINNING_MODE_V), 0x00);
        assert_eq!(
            bus.value(DEFAULT_ADDRESS, reg::CSI_DATA_FORMAT_A_H, 2),
            0x0A0A
        );
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::OPPXCK_DIV), 10);
        assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_H, 2), 1763);

        cam.set_test_pattern_async(TestPattern::GreyColorBars)
            .await
            .unwrap();
        assert_eq!(bus.value(DEFAULT_ADDRESS, reg::TEST_PATTERN_H, 2), 3);
        cam.set_test_pattern_color_async(0x03FF, 0x03FF, 0x03FF, 0x03FF)
            .await
            .unwrap();

        cam.stream_on_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x01);
        cam.stream_off_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::MODE_SELECT), 0x00);

        assert_eq!(cam.set_frame_rate_hz_x10_async(250).await.unwrap(), 250);
        assert_eq!(cam.set_exposure_us_async(10_000).await.unwrap(), 529);
        assert_eq!(cam.set_analog_gain_q8_async(1024).await.unwrap(), 192);
        cam.set_digital_gain_async(0x0180).await.unwrap();
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(true).await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ORIENTATION), 0x03);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_controls_allocate_nothing() {
    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Raw8, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_async(100).await.unwrap();
        cam.set_analog_gain_async(64).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            cam.set_exposure_us_async(5_000).await.unwrap();
            cam.set_analog_gain_q8_async(512).await.unwrap();
            cam.set_digital_gain_async(0x0200).await.unwrap();
            cam.set_frame_rate_hz_x10_async(600).await.unwrap();
            cam.set_flip_async(false, true).await.unwrap();
            cam.stream_on_async().await.unwrap();
            cam.stream_off_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_camera_control_trait_drives_imx219() {
    use lemnos_driver_imx219::AsyncCameraControl;

    async fn run_generic_async_ae<C: AsyncCameraControl>(cam: &mut C) {
        cam.stream_on_async().await.unwrap();
        assert_eq!(cam.set_frame_rate_hz_x10_async(600).await.unwrap(), 600);
        assert_eq!(cam.set_exposure_us_async(10_000).await.unwrap(), 529);
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 128);
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(false).await.unwrap();
        cam.stream_off_async().await.unwrap();
    }

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        run_generic_async_ae(&mut cam).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| block_on(run_generic_async_ae(&mut cam)));
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_preserves_vts_and_allocates_nothing() {
    use lemnos_driver_imx219::EXPOSURE_OFFSET;

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let info = Mode::Hd720pRaw8.info();

    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.set_frame_rate_hz_x10_async(600).await.unwrap(), 600);
        let vts = cam.vts();
        let frame_us = cam.frame_period_us().unwrap();
        let lines = cam
            .set_budget_capped_exposure_us_async(100_000, 1_000)
            .await
            .unwrap();
        assert_eq!(cam.vts(), vts);
        assert!(lines <= vts - EXPOSURE_OFFSET);
        assert!(info.lines_to_exposure_us(lines) <= frame_us - 1_000);
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            cam.set_budget_capped_exposure_us_async(80_000, 1_000)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_imx219::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_OFFSET};

    async fn clamp_ae_async<C: AsyncCameraControl + AsyncBudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let lines = cam
            .set_budget_capped_exposure_us_async(desired_us, guard_us)
            .await
            .unwrap();
        (frame_us, max_us, lines)
    }

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.set_frame_rate_hz_x10_async(600).await.unwrap(), 600);
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 100_000, 1_000).await;
        assert!(max_us <= frame_us - 1_000);
        assert!(lines <= u32::from(vts - EXPOSURE_OFFSET));
        assert_eq!(cam.vts(), vts);
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 100_000, 1_000).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_imx219::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        let (vts_50, period_50) = dial_period_async(&mut cam, 20_000).await.unwrap();
        assert_eq!(cam.current_vts(), vts_50);
        assert!((19_950..=20_050).contains(&period_50));
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 16_667).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_driver_imx219::EXPOSURE_OFFSET;
    use lemnos_hal::mock::MockOp;

    fn written_regs(bus: &MockI2c) -> Vec<u16> {
        let mut regs = Vec::new();
        for xfer in bus.transfers() {
            for op in xfer.ops {
                if let MockOp::Write(bytes) = op
                    && bytes.len() >= 3
                {
                    let base = u16::from_be_bytes([bytes[0], bytes[1]]);
                    for off in 0..(bytes.len() - 2) {
                        regs.push(base.wrapping_add(off as u16));
                    }
                }
            }
        }
        regs
    }

    let is_exp = |r: u16| matches!(r, reg::EXPOSURE_H | reg::EXPOSURE_L);
    let is_vts = |r: u16| matches!(r, reg::VTS_H | reg::VTS_L);

    let bus = mock_imx219();
    let mut cam = Imx219::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(1_000);

    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        cam.set_budget_capped_exposure_us_async(100_000, 1_000)
            .await
            .unwrap();

        // Shrink 1763 -> 882 -> 724: exposure before VTS.
        for target_vts in [882u16, 724] {
            bus.clear_log();
            let tr = coord
                .transition_vts_async(&mut cam, target_vts, 100_000)
                .await
                .unwrap();
            assert_eq!(tr.order, TransitionOrder::ExposureThenVts);
            assert_eq!(tr.applied_vts, target_vts);
            assert!(tr.exposure_native <= u32::from(target_vts - EXPOSURE_OFFSET));

            let regs = written_regs(&bus);
            let last_exp = regs.iter().rposition(|&r| is_exp(r)).unwrap();
            let first_vts = regs.iter().position(|&r| is_vts(r)).unwrap();
            assert!(last_exp < first_vts);
        }

        // Unchanged VTS: exposure only.
        bus.clear_log();
        let same = coord
            .transition_vts_async(&mut cam, 724, 5_000)
            .await
            .unwrap();
        assert_eq!(same.order, TransitionOrder::ExposureOnly);
        let same_regs = written_regs(&bus);
        assert!(same_regs.iter().any(|&r| is_exp(r)));
        assert!(!same_regs.iter().any(|&r| is_vts(r)));

        // Lengthen via target period (~20_000 us): VTS before exposure.
        bus.clear_log();
        let up = coord
            .transition_target_period_us_async(&mut cam, 20_000, 100_000)
            .await
            .unwrap();
        assert_eq!(up.order, TransitionOrder::VtsThenExposure);
        assert!(up.applied_vts > 724);
        let up_regs = written_regs(&bus);
        let last_vts = up_regs.iter().rposition(|&r| is_vts(r)).unwrap();
        let first_exp = up_regs.iter().position(|&r| is_exp(r)).unwrap();
        assert!(last_vts < first_exp);
    });

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = coord
                .transition_vts_async(&mut cam, 882, 50_000)
                .await
                .unwrap();
            let _ = coord
                .transition_target_period_us_async(&mut cam, 20_000, 50_000)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
