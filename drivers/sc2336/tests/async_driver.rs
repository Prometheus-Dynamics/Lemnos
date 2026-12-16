#![cfg(feature = "async")]

use lemnos_driver_sc2336::{
    AsyncCameraControl, CHIP_ID, DEFAULT_ADDRESS, Mode, RegVal, Sc2336, Status, TestPattern, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_sc2336() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits16)
        .with_registers(DEFAULT_ADDRESS, reg::CHIP_ID_HI, &[0xCB, 0x3A])
        .with_registers(DEFAULT_ADDRESS, reg::FLIP_MIRROR, &[0x00])
        .with_registers(DEFAULT_ADDRESS, reg::TEST_PATTERN, &[0x00])
        .with_pending_polls(1)
}

#[test]
fn async_init_controls_and_polymorphic_camera_control_allocate_nothing() {
    async fn run_ae_async<C: AsyncCameraControl>(cam: &mut C) {
        cam.stream_on_async().await.unwrap();
        assert_eq!(cam.set_exposure_us_async(10_000).await.unwrap(), 338);
        assert_eq!(cam.set_gain_q8_async(1024).await.unwrap(), 1024);
        assert_eq!(cam.set_frame_rate_hz_x10_async(300).await.unwrap(), 300);
        cam.set_hflip_async(true).await.unwrap();
        cam.set_vflip_async(true).await.unwrap();
        cam.stream_off_async().await.unwrap();
    }

    let bus = mock_sc2336();
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let table = [RegVal::new(0x36E9, 0x80)];

    block_on(async {
        assert_eq!(cam.chip_id_async().await, Ok(CHIP_ID));
        cam.init_with_table_async(&table, Mode::Hd1080pRaw10.info(), &mut delay)
            .await
            .unwrap();
        let (exp, gain) = cam
            .set_exposure_and_gain_atomic_async(400, 512)
            .await
            .unwrap();
        assert_eq!((exp, gain), (400, 512));
        cam.set_test_pattern_async(TestPattern::ColorBars)
            .await
            .unwrap();
        run_ae_async(&mut cam).await;

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 10_000_000);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(run_ae_async(&mut cam));
    });
    assert_eq!(allocs, 0, "async SC2336 AsyncCameraControl loop allocated");
}

#[test]
fn async_budget_capped_exposure_enforces_headroom_and_allocates_nothing() {
    let bus = mock_sc2336();
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw10, &mut delay)
            .await
            .unwrap();
        let period_us = cam.frame_period_us();
        assert_eq!(period_us, 33_333);
        let max_us = cam.max_exposure_us(800);
        assert!(max_us <= period_us - 800);

        let lines = cam
            .set_budget_capped_exposure_us_async(100_000, 800)
            .await
            .unwrap();
        assert!(Mode::Hd720pRaw10.info().lines_to_exposure_us(lines) <= period_us - 800);

        let small = cam
            .set_budget_capped_exposure_us_async(4_000, 800)
            .await
            .unwrap();
        assert_eq!(small, Mode::Hd720pRaw10.info().exposure_us_to_lines(4_000));
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = cam
                .set_budget_capped_exposure_us_async(50_000, 500)
                .await
                .unwrap();
        });
    });
    assert_eq!(
        allocs, 0,
        "async SC2336 set_budget_capped_exposure_us_async allocated"
    );
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_sc2336::{AsyncBudgetCappedExposure, AsyncCameraControl, EXPOSURE_MARGIN};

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

    let bus = mock_sc2336();
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw10, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 80_000, 800).await;
        assert!(max_us <= frame_us - 800);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 80_000, 800).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_sc2336::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let bus = mock_sc2336();
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw10, &mut delay)
            .await
            .unwrap();
        let (vts_20, period_20) = dial_period_async(&mut cam, 50_000).await.unwrap();
        assert_eq!(cam.current_vts(), vts_20);
        assert!((49_800..=50_200).contains(&period_20));
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 40_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_driver_sc2336::EXPOSURE_MARGIN;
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

    let is_exp = |r: u16| matches!(r, reg::EXPOSURE_HI | reg::EXPOSURE_MID | reg::EXPOSURE_LO);
    let is_vts = |r: u16| matches!(r, reg::VTS_HI | reg::VTS_LO);

    let bus = mock_sc2336();
    let mut cam = Sc2336::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(1_000);

    let lo_vts = Mode::Hd720pRaw10.info().min_vts();
    assert_eq!(lo_vts, 765);

    block_on(async {
        cam.configure_mode_async(Mode::Hd720pRaw10, &mut delay)
            .await
            .unwrap();
        cam.set_vts_async(1_125).await.unwrap();
        cam.set_budget_capped_exposure_us_async(100_000, 1_000)
            .await
            .unwrap();

        // Shrink 1125 -> 900 -> 765: exposure before VTS.
        for target_vts in [900u16, lo_vts] {
            bus.clear_log();
            let tr = coord
                .transition_vts_async(&mut cam, target_vts, 100_000)
                .await
                .unwrap();
            assert_eq!(tr.order, TransitionOrder::ExposureThenVts);
            assert_eq!(tr.applied_vts, target_vts);
            assert!(tr.exposure_native <= u32::from(target_vts - EXPOSURE_MARGIN));

            let regs = written_regs(&bus);
            let last_exp = regs.iter().rposition(|&r| is_exp(r)).unwrap();
            let first_vts = regs.iter().position(|&r| is_vts(r)).unwrap();
            assert!(last_exp < first_vts);
        }

        // Unchanged VTS: exposure only.
        bus.clear_log();
        let same = coord
            .transition_vts_async(&mut cam, lo_vts, 8_000)
            .await
            .unwrap();
        assert_eq!(same.order, TransitionOrder::ExposureOnly);
        let same_regs = written_regs(&bus);
        assert!(same_regs.iter().any(|&r| is_exp(r)));
        assert!(!same_regs.iter().any(|&r| is_vts(r)));

        // Lengthen via target period to 40_000 us (900 lines): VTS before exposure.
        bus.clear_log();
        let up = coord
            .transition_target_period_us_async(&mut cam, 40_000, 100_000)
            .await
            .unwrap();
        assert_eq!(up.order, TransitionOrder::VtsThenExposure);
        assert_eq!(up.applied_vts, 900);
        let up_regs = written_regs(&bus);
        let last_vts = up_regs.iter().rposition(|&r| is_vts(r)).unwrap();
        let first_exp = up_regs.iter().position(|&r| is_exp(r)).unwrap();
        assert!(last_vts < first_exp);
    });

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = coord
                .transition_vts_async(&mut cam, lo_vts, 50_000)
                .await
                .unwrap();
            let _ = coord
                .transition_target_period_us_async(&mut cam, 40_000, 50_000)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
