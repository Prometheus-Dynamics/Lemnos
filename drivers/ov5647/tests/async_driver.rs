#![cfg(feature = "async")]

use lemnos_driver_ov5647::{
    CHIP_ID, DEFAULT_ADDRESS, Mode, Ov5647, SensorConfig, Status, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ov5647() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_H, &[0x56, 0x47])
        .with_pending_polls(1)
}

#[test]
fn async_configure_stream_and_controls_match_sync() {
    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(cam.chip_id_async().await.unwrap(), CHIP_ID);
        cam.configure_mode_async(Mode::Vga640x480Raw8, &mut delay)
            .await
            .unwrap();
        assert_eq!(cam.mode(), Some(Mode::Vga640x480Raw8));
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL0), 0x18);
        assert_eq!(bus.value(DEFAULT_ADDRESS, reg::VTS_HI, 2), 0x01F8);

        cam.set_test_pattern_async(TestPattern::ColorBars)
            .await
            .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ISP_CTRL3D), 0x80);

        cam.stream_on_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAD_OUT), 0x00);
        cam.stream_off_async().await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAD_OUT), 0x01);

        cam.set_manual_controls_async(true, true).await.unwrap();
        assert_eq!(cam.set_frame_rate_hz_x10_async(300).await.unwrap(), 300);
        assert_eq!(cam.vts(), 990);
        cam.set_exposure_async(256).await.unwrap();
        assert_eq!(cam.set_exposure_us_async(10_000).await.unwrap(), 297);
        cam.set_gain_async(32).await.unwrap();
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 32);
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(true).await.unwrap();
        assert_eq!(
            cam.read_manual_controls_async().await.unwrap(),
            (true, true)
        );
        assert_eq!(cam.read_exposure_lines_async().await.unwrap(), 297);
        assert!(cam.read_exposure_us_async().await.unwrap() > 9_000);
        assert_eq!(cam.read_gain_async().await.unwrap(), 32);
        assert_eq!(cam.read_gain_q8_async().await.unwrap(), 512);
        assert_eq!(cam.read_flips_async().await.unwrap(), (true, true));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_controls_allocate_nothing() {
    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Raw8, &mut delay)
            .await
            .unwrap();
        cam.set_exposure_async(100).await.unwrap();
        cam.set_gain_async(16).await.unwrap();
        cam.stream_on_async().await.unwrap();
        cam.stream_off_async().await.unwrap();
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            cam.set_exposure_async(200).await.unwrap();
            cam.set_gain_async(32).await.unwrap();
            cam.stream_on_async().await.unwrap();
            cam.stream_off_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_camera_control_trait_drives_ov5647() {
    use lemnos_driver_ov5647::AsyncCameraControl;

    async fn run_generic_async_ae<C: AsyncCameraControl>(cam: &mut C) {
        cam.stream_on_async().await.unwrap();
        assert_eq!(cam.set_frame_rate_hz_x10_async(300).await.unwrap(), 300);
        assert!(cam.set_exposure_us_async(10_000).await.unwrap() > 0);
        assert_eq!(cam.set_gain_q8_async(512).await.unwrap(), 32);
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(false).await.unwrap();
        cam.stream_off_async().await.unwrap();
    }

    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Vga640x480Raw8, &mut delay)
            .await
            .unwrap();
        run_generic_async_ae(&mut cam).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| block_on(run_generic_async_ae(&mut cam)));
    assert_eq!(allocs, 0);
}

#[test]
fn async_hd720p_budget_capped_exposure_preserves_vts_and_allocates_nothing() {
    use lemnos_driver_ov5647::{VBLANK_MIN, VTS_720P_45HZ, VTS_720P_50HZ};

    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let hd = Mode::Hd720pRaw8.info();

    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        cam.set_vts_async(VTS_720P_45HZ).await.unwrap();
        let frame_us = cam.frame_period_us().unwrap();
        let lines = cam
            .set_budget_capped_exposure_us_async(80_000, 1_000)
            .await
            .unwrap();
        assert_eq!(cam.vts(), VTS_720P_45HZ);
        assert!(lines <= VTS_720P_45HZ - VBLANK_MIN);
        assert!(hd.lines_to_exposure_us(lines) <= frame_us - 1_000);
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            cam.set_vts_async(VTS_720P_50HZ).await.unwrap();
            cam.set_budget_capped_exposure_us_async(60_000, 1_000)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov5647::{
        AsyncBudgetCappedExposure, AsyncCameraControl, VBLANK_MIN, VTS_720P_50HZ,
    };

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

    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        cam.set_vts_async(VTS_720P_50HZ).await.unwrap();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 100_000, 1_000).await;
        assert!(max_us <= frame_us - 1_000);
        assert!(lines <= u32::from(VTS_720P_50HZ - VBLANK_MIN));
        assert_eq!(cam.vts(), VTS_720P_50HZ);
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
    use lemnos_driver_ov5647::{AsyncFrameRateVtsControl, VTS_720P_50HZ, VTS_720P_60HZ};

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        let (vts_50, period_50) = dial_period_async(&mut cam, 20_000).await.unwrap();
        assert_eq!(vts_50, VTS_720P_50HZ);
        assert!((19_950..=20_050).contains(&period_50));
        let (vts_60, _) = dial_period_async(&mut cam, 16_667).await.unwrap();
        assert_eq!(vts_60, VTS_720P_60HZ);
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 20_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_driver_ov5647::{VBLANK_MIN, VTS_720P_50HZ, VTS_720P_60HZ};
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

    let is_exp = |r: u16| matches!(r, reg::EXP_HI | reg::EXP_MID | reg::EXP_LO);
    let is_vts = |r: u16| matches!(r, reg::VTS_HI | reg::VTS_LO);

    let bus = mock_ov5647();
    let mut cam = Ov5647::new(bus.clone(), SensorConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(1_000);

    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw8, &mut delay)
            .await
            .unwrap();
        cam.set_vts_async(VTS_720P_50HZ).await.unwrap();
        cam.set_budget_capped_exposure_us_async(100_000, 1_000)
            .await
            .unwrap();

        // Shrink 907 -> 756 -> 724: exposure before VTS.
        for target_vts in [VTS_720P_60HZ, 724u16] {
            bus.clear_log();
            let tr = coord
                .transition_vts_async(&mut cam, target_vts, 100_000)
                .await
                .unwrap();
            assert_eq!(tr.order, TransitionOrder::ExposureThenVts);
            assert_eq!(tr.applied_vts, target_vts);
            assert!(tr.exposure_native <= u32::from(target_vts - VBLANK_MIN));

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

        // Lengthen via target period to 50 Hz (20_000 us -> VTS 907): VTS before exposure.
        bus.clear_log();
        let up = coord
            .transition_target_period_us_async(&mut cam, 20_000, 100_000)
            .await
            .unwrap();
        assert_eq!(up.order, TransitionOrder::VtsThenExposure);
        assert_eq!(up.applied_vts, VTS_720P_50HZ);
        let up_regs = written_regs(&bus);
        let last_vts = up_regs.iter().rposition(|&r| is_vts(r)).unwrap();
        let first_exp = up_regs.iter().position(|&r| is_exp(r)).unwrap();
        assert!(last_vts < first_exp);
    });

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = coord
                .transition_vts_async(&mut cam, VTS_720P_60HZ, 50_000)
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
