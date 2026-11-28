#![cfg(feature = "async")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use lemnos_driver_ov9281::{
    AsyncCameraControl, DEFAULT_ADDRESS, Mode, Ov9281, RawFormat, Status, StrobeConfig,
    TestPattern, TriggerMode, reg,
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

fn mock_ov9281(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::CHIP_ID_HI, &[0x92, 0x81])
}

async fn run_ae_step<C: AsyncCameraControl>(cam: &mut C) -> (u32, u16, u32) {
    cam.stream_on_async().await.unwrap();
    let fps = cam.set_frame_rate_hz_x10_async(1_200).await.unwrap();
    let exp = cam.set_exposure_us_async(910).await.unwrap();
    let gain = cam.set_gain_q8_async(512).await.unwrap();
    cam.set_hflip_async(true).await.unwrap();
    cam.set_vflip_async(true).await.unwrap();
    cam.stream_off_async().await.unwrap();
    (exp, gain, fps)
}

#[test]
fn async_lifecycle_and_camera_control_work() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        cam.configure_mode_async(Mode::Hd1280x720, &mut delay)
            .await
            .unwrap();
        let (exp, gain, fps) = run_ae_step(&mut cam).await;
        assert_eq!(exp, 100);
        assert_eq!(gain, 0x20);
        assert_eq!(fps, 1_200);

        cam.set_test_pattern_async(TestPattern::Squares)
            .await
            .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::TEST_PATTERN), 0x82);

        let grouped = cam
            .set_exposure_and_gain_grouped_async(300, 0x30)
            .await
            .unwrap();
        assert_eq!(grouped, (300, 0x30));

        // Async RAW8 switch, strobe, FSIN trigger, and readbacks
        cam.set_raw_format_async(RawFormat::Raw8).await.unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PLL_CTRL_0D), 0x60);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::ANA_CORE_62), 0x07);

        cam.set_strobe_async(StrobeConfig::enabled(0x0000_0200))
            .await
            .unwrap();
        assert_eq!(cam.read_strobe_frame_span_async().await, Ok(0x0000_0200));

        cam.set_trigger_mode_async(TriggerMode::ExternalFsin {
            frames_per_trigger: 1,
            ext_vsync_sync: true,
        })
        .await
        .unwrap();
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PSV_CTRL), 0x01);
        assert_eq!(bus.register(DEFAULT_ADDRESS, reg::SC_CTRL_06), 0x08);
        cam.disable_strobe_async().await.unwrap();
        cam.set_trigger_mode_async(TriggerMode::FreeRunning)
            .await
            .unwrap();

        assert_eq!(cam.read_exposure_lines_async().await, Ok(300));
        assert_eq!(cam.read_exposure_us_async().await, Ok(2_730));
        assert_eq!(cam.read_gain_code_async().await, Ok(0x30));
        assert_eq!(cam.read_gain_q8_async().await, Ok(0x300));
        assert_eq!(cam.read_flips_async().await, Ok((true, true)));
        assert_eq!(cam.read_vts_async().await, Ok(916));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(cam.stream_on_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 5_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_with_format_async(Mode::Full1280x800, RawFormat::Raw8, &mut delay)
            .await
            .unwrap();
        cam.set_strobe_async(StrobeConfig::enabled(0x20))
            .await
            .unwrap();
        cam.set_trigger_mode_async(TriggerMode::ExternalFsin {
            frames_per_trigger: 1,
            ext_vsync_sync: false,
        })
        .await
        .unwrap();
        cam.set_trigger_mode_async(TriggerMode::FreeRunning)
            .await
            .unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(AsyncCameraControl::stream_on_async(&mut cam).await.is_ok());
            assert!(
                AsyncCameraControl::set_exposure_us_async(&mut cam, 1_820)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncCameraControl::set_gain_q8_async(&mut cam, 512)
                    .await
                    .is_ok()
            );
            assert!(
                AsyncCameraControl::set_frame_rate_hz_x10_async(&mut cam, 1_000)
                    .await
                    .is_ok()
            );
            assert!(cam.set_raw_format_async(RawFormat::Raw10).await.is_ok());
            assert!(
                cam.set_strobe_async(StrobeConfig::enabled(0x40))
                    .await
                    .is_ok()
            );
            assert!(cam.read_exposure_us_async().await.is_ok());
            assert!(cam.read_gain_q8_async().await.is_ok());
            assert!(cam.read_flips_async().await.is_ok());
            assert!(cam.read_strobe_frame_span_async().await.is_ok());
            assert!(
                cam.set_trigger_mode_async(TriggerMode::ExternalFsin {
                    frames_per_trigger: 1,
                    ext_vsync_sync: true,
                })
                .await
                .is_ok()
            );
            assert!(
                cam.set_trigger_mode_async(TriggerMode::FreeRunning)
                    .await
                    .is_ok()
            );
            assert!(AsyncCameraControl::stream_off_async(&mut cam).await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_budget_capped_exposure_protects_vts_and_allocates_nothing() {
    use lemnos_driver_ov9281::EXPOSURE_MARGIN;

    let mut cam = Ov9281::with_default_address(mock_ov9281(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Binned640x400, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let frame_us = cam.frame_period_us();
        let lines = cam
            .set_budget_capped_exposure_us_async(25_000, 400)
            .await
            .unwrap();
        assert_eq!(cam.vts(), vts);
        assert!(lines <= vts - EXPOSURE_MARGIN);
        assert!(cam.mode_info().lines_to_exposure_us(lines) <= frame_us - 400);
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            cam.set_budget_capped_exposure_us_async(25_000, 400)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov9281::{AsyncBudgetCappedExposure, EXPOSURE_MARGIN};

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

    let mut cam = Ov9281::with_default_address(mock_ov9281(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Binned640x400, &mut delay)
            .await
            .unwrap();
        let vts = cam.vts();
        let (frame_us, max_us, lines) = clamp_ae_async(&mut cam, 40_000, 400).await;
        assert!(max_us <= frame_us - 400);
        assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));
        assert_eq!(cam.vts(), vts);
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = clamp_ae_async(&mut cam, 40_000, 400).await;
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_frame_rate_vts_control_dials_period_and_allocates_nothing() {
    use lemnos_driver_ov9281::AsyncFrameRateVtsControl;

    async fn dial_period_async<C: AsyncFrameRateVtsControl<Error = Status>>(
        cam: &mut C,
        target_us: u32,
    ) -> Result<(u16, u32), Status> {
        let vts = cam.set_target_period_us_async(target_us).await?;
        Ok((vts, cam.frame_period_us()))
    }

    let mut cam = Ov9281::with_default_address(mock_ov9281(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    block_on(async {
        cam.configure_mode_async(Mode::Full1280x800, &mut delay)
            .await
            .unwrap();
        let (vts_60, period_60) = dial_period_async(&mut cam, 16_667).await.unwrap();
        assert_eq!(cam.current_vts(), vts_60);
        assert!((16_600..=16_750).contains(&period_60));
    });
    cam.bus_mut().set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = dial_period_async(&mut cam, 10_000).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_exposure_vts_coordinator_enforces_i2c_write_order_and_allocates_nothing() {
    use lemnos_contract_camera_sensor::{ExposureVtsCoordinator, TransitionOrder};
    use lemnos_driver_ov9281::EXPOSURE_MARGIN;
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
    let is_vts = |r: u16| r == reg::TIMING_VTS_HI || r == reg::TIMING_VTS_HI + 1;

    let bus = mock_ov9281(DEFAULT_ADDRESS);
    let mut cam = Ov9281::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let coord = ExposureVtsCoordinator::new(500);

    block_on(async {
        cam.configure_mode_async(Mode::Full1280x800, &mut delay)
            .await
            .unwrap();
        cam.set_vts_async(1_600).await.unwrap();
        cam.set_budget_capped_exposure_us_async(50_000, 500)
            .await
            .unwrap();

        // Shrink 1600 -> 1200 -> 910: exposure before VTS.
        for target_vts in [1_200u16, 910] {
            bus.clear_log();
            let tr = coord
                .transition_vts_async(&mut cam, target_vts, 50_000)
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
            .transition_vts_async(&mut cam, 910, 2_000)
            .await
            .unwrap();
        assert_eq!(same.order, TransitionOrder::ExposureOnly);
        let same_regs = written_regs(&bus);
        assert!(same_regs.iter().any(|&r| is_exp(r)));
        assert!(!same_regs.iter().any(|&r| is_vts(r)));

        // Lengthen via target period to 14_000 us: VTS before exposure.
        bus.clear_log();
        let up = coord
            .transition_target_period_us_async(&mut cam, 14_000, 50_000)
            .await
            .unwrap();
        assert_eq!(up.order, TransitionOrder::VtsThenExposure);
        assert!(up.applied_vts > 910);
        let up_regs = written_regs(&bus);
        let last_vts = up_regs.iter().rposition(|&r| is_vts(r)).unwrap();
        let first_exp = up_regs.iter().position(|&r| is_exp(r)).unwrap();
        assert!(last_vts < first_exp);
    });

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        block_on(async {
            let _ = coord
                .transition_vts_async(&mut cam, 910, 50_000)
                .await
                .unwrap();
            let _ = coord
                .transition_target_period_us_async(&mut cam, 14_000, 50_000)
                .await
                .unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
