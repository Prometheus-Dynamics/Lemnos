#[cfg(feature = "async")]
use lemnos_contract_camera_sensor::{AsyncBudgetCappedExposure, AsyncFrameRateVtsControl};
use lemnos_contract_camera_sensor::{
    BudgetCappedExposure, CoordinatedTransition, ExposureVtsCoordinator, FrameRateVtsControl,
    TransitionOrder,
};
use lemnos_core::{Result, Status};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    SetExposure(u32),
    SetVts(u16),
}

struct StrictSyncSensor {
    configured: bool,
    lo_vts: u16,
    hi_vts: u16,
    vts: u16,
    line_us: u32,
    margin_lines: u16,
    programmed_exposure_lines: u32,
    ops: [Option<Op>; 32],
    op_count: usize,
}

impl StrictSyncSensor {
    const fn new(lo_vts: u16, hi_vts: u16, start_vts: u16, line_us: u32, margin: u16) -> Self {
        Self {
            configured: true,
            lo_vts,
            hi_vts,
            vts: start_vts,
            line_us,
            margin_lines: margin,
            programmed_exposure_lines: (start_vts - margin) as u32,
            ops: [None; 32],
            op_count: 0,
        }
    }

    const fn unconfigured() -> Self {
        Self {
            configured: false,
            lo_vts: 0,
            hi_vts: 0,
            vts: 0,
            line_us: 22,
            margin_lines: 4,
            programmed_exposure_lines: 0,
            ops: [None; 32],
            op_count: 0,
        }
    }

    fn clear_ops(&mut self) {
        self.ops = [None; 32];
        self.op_count = 0;
    }

    fn push_op(&mut self, op: Op) {
        if self.op_count < self.ops.len() {
            self.ops[self.op_count] = Some(op);
        }
        self.op_count += 1;
    }

    fn ops(&self) -> &[Option<Op>] {
        let len = if self.op_count < self.ops.len() {
            self.op_count
        } else {
            self.ops.len()
        };
        &self.ops[..len]
    }

    fn cap_lines(&self, vblank_guard_us: u32) -> u32 {
        let period_us = u32::from(self.vts) * self.line_us;
        let hw_cap = u32::from(self.vts.saturating_sub(self.margin_lines));
        let budget_lines = period_us.saturating_sub(vblank_guard_us) / self.line_us;
        let cap = if budget_lines < hw_cap {
            budget_lines
        } else {
            hw_cap
        };
        if cap < 1 { 1 } else { cap }
    }
}

impl BudgetCappedExposure for StrictSyncSensor {
    fn frame_period_us(&self) -> Option<u32> {
        self.configured
            .then_some(u32::from(self.vts) * self.line_us)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        self.configured
            .then_some(self.cap_lines(vblank_guard_us) * self.line_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        if !self.configured {
            return Err(Status::INVALID_ARGUMENT);
        }
        let cap = self.cap_lines(vblank_guard_us);
        let desired_lines = desired_us / self.line_us;
        let applied = if desired_lines > cap {
            cap
        } else if desired_lines < 1 {
            1
        } else {
            desired_lines
        };
        let hw_limit = u32::from(self.vts.saturating_sub(self.margin_lines));
        assert!(
            applied <= hw_limit,
            "exposure {applied} exceeded VTS {} - margin {} ({hw_limit})",
            self.vts,
            self.margin_lines
        );
        self.programmed_exposure_lines = applied;
        self.push_op(Op::SetExposure(applied));
        Ok(applied)
    }
}

impl FrameRateVtsControl for StrictSyncSensor {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        if !self.configured {
            return (0, 0);
        }
        (self.lo_vts, self.hi_vts)
    }

    fn current_vts(&self) -> u16 {
        if !self.configured { 0 } else { self.vts }
    }

    fn frame_period_us(&self) -> u32 {
        if !self.configured {
            0
        } else {
            u32::from(self.vts) * self.line_us
        }
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        if !self.configured {
            return 0;
        }
        let lines = (target_period_us.saturating_add(self.line_us / 2)) / self.line_us;
        lines.clamp(u32::from(self.lo_vts), u32::from(self.hi_vts)) as u16
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        if !self.configured {
            return Err(Status::INVALID_ARGUMENT);
        }
        let applied = vts.clamp(self.lo_vts, self.hi_vts);
        let hw_limit = u32::from(applied.saturating_sub(self.margin_lines));
        assert!(
            self.programmed_exposure_lines <= hw_limit,
            "set_vts({applied}) violated invariant: exposure {} > {hw_limit}",
            self.programmed_exposure_lines
        );
        self.vts = applied;
        self.push_op(Op::SetVts(applied));
        Ok(applied)
    }
}

#[test]
fn sync_multi_step_shrink_and_lengthen_preserve_invariant() {
    let coord = ExposureVtsCoordinator::new(440);
    let mut sensor = StrictSyncSensor::new(680, 2_000, 780, 22, 4);

    // Multi-step shrink: 780 -> 756 -> 680 with oversized exposure request.
    let s1 = coord.transition_vts(&mut sensor, 756, 100_000).unwrap();
    assert_eq!(s1.order, TransitionOrder::ExposureThenVts);
    assert_eq!(s1.applied_vts, 756);
    assert_eq!(s1.applied_period_us, 756 * 22);
    assert_eq!(s1.clamped_exposure_us, 736 * 22);
    assert_eq!(s1.exposure_native, 736);
    assert_eq!(s1.as_tuple(), (756, 756 * 22, 736 * 22));
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetExposure(736)), Some(Op::SetVts(756))]
    );

    sensor.clear_ops();
    let s2 = coord.transition_vts(&mut sensor, 680, 100_000).unwrap();
    assert_eq!(s2.order, TransitionOrder::ExposureThenVts);
    assert_eq!(s2.applied_vts, 680);
    assert_eq!(s2.applied_period_us, 680 * 22);
    assert_eq!(s2.clamped_exposure_us, 660 * 22);
    assert_eq!(s2.exposure_native, 660);
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetExposure(660)), Some(Op::SetVts(680))]
    );

    // Multi-step lengthen: 680 -> 756 -> 780.
    sensor.clear_ops();
    let l1 = coord.transition_vts(&mut sensor, 756, 100_000).unwrap();
    assert_eq!(l1.order, TransitionOrder::VtsThenExposure);
    assert_eq!(l1.applied_vts, 756);
    assert_eq!(l1.clamped_exposure_us, 736 * 22);
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetVts(756)), Some(Op::SetExposure(736))]
    );

    sensor.clear_ops();
    let l2 = coord.transition_vts(&mut sensor, 780, 100_000).unwrap();
    assert_eq!(l2.order, TransitionOrder::VtsThenExposure);
    assert_eq!(l2.applied_vts, 780);
    assert_eq!(l2.clamped_exposure_us, 760 * 22);
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetVts(780)), Some(Op::SetExposure(760))]
    );
}

#[test]
fn sync_unchanged_vts_out_of_range_clamping_period_and_unconfigured() {
    let coord = ExposureVtsCoordinator::new(440);
    let mut sensor = StrictSyncSensor::new(680, 2_000, 780, 22, 4);

    // Unchanged VTS performs exposure write only (no VTS write).
    let same = coord.transition_vts(&mut sensor, 780, 8_800).unwrap();
    assert_eq!(
        same,
        CoordinatedTransition {
            applied_vts: 780,
            applied_period_us: 780 * 22,
            clamped_exposure_us: 8_800,
            exposure_native: 400,
            order: TransitionOrder::ExposureOnly,
        }
    );
    assert_eq!(sensor.ops(), &[Some(Op::SetExposure(400))]);

    // Out-of-range VTS above hi_vts clamps to 2_000.
    sensor.clear_ops();
    let hi = coord.transition_vts(&mut sensor, 9_999, 100_000).unwrap();
    assert_eq!(hi.order, TransitionOrder::VtsThenExposure);
    assert_eq!(hi.applied_vts, 2_000);
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetVts(2_000)), Some(Op::SetExposure(1_980))]
    );

    // Out-of-range VTS below lo_vts clamps to 680 and shrinks safely.
    sensor.clear_ops();
    let lo = coord.transition_vts(&mut sensor, 100, 100_000).unwrap();
    assert_eq!(lo.order, TransitionOrder::ExposureThenVts);
    assert_eq!(lo.applied_vts, 680);
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetExposure(660)), Some(Op::SetVts(680))]
    );

    // transition_target_period_us delegates cleanly (756 * 22 = 16_632 us).
    sensor.clear_ops();
    let by_period = coord
        .transition_target_period_us(&mut sensor, 756 * 22, 100_000)
        .unwrap();
    assert_eq!(by_period.order, TransitionOrder::VtsThenExposure);
    assert_eq!(by_period.applied_vts, 756);
    assert_eq!(
        sensor.ops(),
        &[Some(Op::SetVts(756)), Some(Op::SetExposure(736))]
    );

    // Unconfigured sensor fails before writing anything.
    let mut unconf = StrictSyncSensor::unconfigured();
    assert_eq!(
        coord.transition_vts(&mut unconf, 756, 10_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        coord.transition_target_period_us(&mut unconf, 16_667, 10_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(unconf.ops(), &[]);
}

#[test]
fn sync_transitions_allocate_nothing() {
    let coord = ExposureVtsCoordinator::new(440);
    let mut sensor = StrictSyncSensor::new(680, 2_000, 780, 22, 4);

    let ((), allocs) = allocations(|| {
        for _ in 0..32 {
            sensor.clear_ops();
            let _ = coord.transition_vts(&mut sensor, 756, 50_000).unwrap();
            let _ = coord.transition_vts(&mut sensor, 680, 50_000).unwrap();
            let _ = coord.transition_vts(&mut sensor, 680, 5_000).unwrap();
            let _ = coord
                .transition_target_period_us(&mut sensor, 780 * 22, 50_000)
                .unwrap();
        }
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
mod async_tests {
    use super::*;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
                return val;
            }
        }
    }

    struct StrictAsyncSensor {
        configured: bool,
        lo_vts: u16,
        hi_vts: u16,
        vts: u16,
        line_us: u32,
        margin_lines: u16,
        programmed_exposure_lines: u32,
        ops: [Option<Op>; 32],
        op_count: usize,
    }

    impl StrictAsyncSensor {
        const fn new(lo_vts: u16, hi_vts: u16, start_vts: u16, line_us: u32, margin: u16) -> Self {
            Self {
                configured: true,
                lo_vts,
                hi_vts,
                vts: start_vts,
                line_us,
                margin_lines: margin,
                programmed_exposure_lines: (start_vts - margin) as u32,
                ops: [None; 32],
                op_count: 0,
            }
        }

        const fn unconfigured() -> Self {
            Self {
                configured: false,
                lo_vts: 0,
                hi_vts: 0,
                vts: 0,
                line_us: 22,
                margin_lines: 4,
                programmed_exposure_lines: 0,
                ops: [None; 32],
                op_count: 0,
            }
        }

        fn clear_ops(&mut self) {
            self.ops = [None; 32];
            self.op_count = 0;
        }

        fn push_op(&mut self, op: Op) {
            if self.op_count < self.ops.len() {
                self.ops[self.op_count] = Some(op);
            }
            self.op_count += 1;
        }

        fn ops(&self) -> &[Option<Op>] {
            let len = if self.op_count < self.ops.len() {
                self.op_count
            } else {
                self.ops.len()
            };
            &self.ops[..len]
        }

        fn cap_lines(&self, vblank_guard_us: u32) -> u32 {
            let period_us = u32::from(self.vts) * self.line_us;
            let hw_cap = u32::from(self.vts.saturating_sub(self.margin_lines));
            let budget_lines = period_us.saturating_sub(vblank_guard_us) / self.line_us;
            let cap = if budget_lines < hw_cap {
                budget_lines
            } else {
                hw_cap
            };
            if cap < 1 { 1 } else { cap }
        }
    }

    impl AsyncBudgetCappedExposure for StrictAsyncSensor {
        fn frame_period_us(&self) -> Option<u32> {
            self.configured
                .then_some(u32::from(self.vts) * self.line_us)
        }

        fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
            self.configured
                .then_some(self.cap_lines(vblank_guard_us) * self.line_us)
        }

        async fn set_budget_capped_exposure_us_async(
            &mut self,
            desired_us: u32,
            vblank_guard_us: u32,
        ) -> Result<u32> {
            if !self.configured {
                return Err(Status::INVALID_ARGUMENT);
            }
            let cap = self.cap_lines(vblank_guard_us);
            let desired_lines = desired_us / self.line_us;
            let applied = if desired_lines > cap {
                cap
            } else if desired_lines < 1 {
                1
            } else {
                desired_lines
            };
            let hw_limit = u32::from(self.vts.saturating_sub(self.margin_lines));
            assert!(
                applied <= hw_limit,
                "async exposure {applied} exceeded VTS {} - margin {} ({hw_limit})",
                self.vts,
                self.margin_lines
            );
            self.programmed_exposure_lines = applied;
            self.push_op(Op::SetExposure(applied));
            Ok(applied)
        }
    }

    impl AsyncFrameRateVtsControl for StrictAsyncSensor {
        type Error = Status;

        fn vts_limits(&self) -> (u16, u16) {
            if !self.configured {
                return (0, 0);
            }
            (self.lo_vts, self.hi_vts)
        }

        fn current_vts(&self) -> u16 {
            if !self.configured { 0 } else { self.vts }
        }

        fn frame_period_us(&self) -> u32 {
            if !self.configured {
                0
            } else {
                u32::from(self.vts) * self.line_us
            }
        }

        fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
            if !self.configured {
                return 0;
            }
            let lines = (target_period_us.saturating_add(self.line_us / 2)) / self.line_us;
            lines.clamp(u32::from(self.lo_vts), u32::from(self.hi_vts)) as u16
        }

        async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
            if !self.configured {
                return Err(Status::INVALID_ARGUMENT);
            }
            let applied = vts.clamp(self.lo_vts, self.hi_vts);
            let hw_limit = u32::from(applied.saturating_sub(self.margin_lines));
            assert!(
                self.programmed_exposure_lines <= hw_limit,
                "async set_vts({applied}) violated invariant: exposure {} > {hw_limit}",
                self.programmed_exposure_lines
            );
            self.vts = applied;
            self.push_op(Op::SetVts(applied));
            Ok(applied)
        }
    }

    #[test]
    fn async_multi_step_shrink_lengthen_unchanged_and_clamping() {
        let coord = ExposureVtsCoordinator::new(440);
        let mut sensor = StrictAsyncSensor::new(680, 2_000, 780, 22, 4);

        block_on(async {
            // Shrink 780 -> 756 -> 680.
            let s1 = coord
                .transition_vts_async(&mut sensor, 756, 100_000)
                .await
                .unwrap();
            assert_eq!(s1.order, TransitionOrder::ExposureThenVts);
            assert_eq!(s1.as_tuple(), (756, 756 * 22, 736 * 22));
            assert_eq!(
                sensor.ops(),
                &[Some(Op::SetExposure(736)), Some(Op::SetVts(756))]
            );

            sensor.clear_ops();
            let s2 = coord
                .transition_vts_async(&mut sensor, 680, 100_000)
                .await
                .unwrap();
            assert_eq!(s2.order, TransitionOrder::ExposureThenVts);
            assert_eq!(s2.as_tuple(), (680, 680 * 22, 660 * 22));
            assert_eq!(
                sensor.ops(),
                &[Some(Op::SetExposure(660)), Some(Op::SetVts(680))]
            );

            // Unchanged VTS (via below-lo clamp) skips VTS write.
            sensor.clear_ops();
            let same = coord
                .transition_vts_async(&mut sensor, 100, 8_800)
                .await
                .unwrap();
            assert_eq!(same.order, TransitionOrder::ExposureOnly);
            assert_eq!(same.applied_vts, 680);
            assert_eq!(sensor.ops(), &[Some(Op::SetExposure(400))]);

            // Lengthen 680 -> 756 -> 780.
            sensor.clear_ops();
            let l1 = coord
                .transition_target_period_us_async(&mut sensor, 756 * 22, 100_000)
                .await
                .unwrap();
            assert_eq!(l1.order, TransitionOrder::VtsThenExposure);
            assert_eq!(l1.applied_vts, 756);
            assert_eq!(
                sensor.ops(),
                &[Some(Op::SetVts(756)), Some(Op::SetExposure(736))]
            );

            sensor.clear_ops();
            let l2 = coord
                .transition_vts_async(&mut sensor, 780, 100_000)
                .await
                .unwrap();
            assert_eq!(l2.order, TransitionOrder::VtsThenExposure);
            assert_eq!(l2.applied_vts, 780);
            assert_eq!(
                sensor.ops(),
                &[Some(Op::SetVts(780)), Some(Op::SetExposure(760))]
            );

            // Unconfigured sensor error.
            let mut unconf = StrictAsyncSensor::unconfigured();
            assert_eq!(
                coord.transition_vts_async(&mut unconf, 756, 10_000).await,
                Err(Status::INVALID_ARGUMENT)
            );
            assert_eq!(
                coord
                    .transition_target_period_us_async(&mut unconf, 16_667, 10_000)
                    .await,
                Err(Status::INVALID_ARGUMENT)
            );
            assert_eq!(unconf.ops(), &[]);
        });
    }

    #[test]
    fn async_transitions_allocate_nothing() {
        let coord = ExposureVtsCoordinator::new(440);
        let mut sensor = StrictAsyncSensor::new(680, 2_000, 780, 22, 4);

        let ((), allocs) = allocations(|| {
            block_on(async {
                for _ in 0..32 {
                    sensor.clear_ops();
                    let _ = coord
                        .transition_vts_async(&mut sensor, 756, 50_000)
                        .await
                        .unwrap();
                    let _ = coord
                        .transition_vts_async(&mut sensor, 680, 50_000)
                        .await
                        .unwrap();
                    let _ = coord
                        .transition_vts_async(&mut sensor, 680, 5_000)
                        .await
                        .unwrap();
                    let _ = coord
                        .transition_target_period_us_async(&mut sensor, 780 * 22, 50_000)
                        .await
                        .unwrap();
                }
            });
        });
        assert_eq!(allocs, 0);
    }
}
