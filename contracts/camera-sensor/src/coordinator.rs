//! Coordinated exposure and `VTS` transitions for bare-metal image sensors.
//!
//! When a sensor shrinks `VTS` to raise frame rate, exposure must be clamped before `VTS` is
//! shortened so exposure never exceeds `VTS - margin`. When `VTS` grows to lower frame rate,
//! `VTS` is lengthened before exposure is relaxed so the new exposure fits inside the frame.
//! When `VTS` stays the same, only exposure is written.

use lemnos_core::{Result, Status};

#[cfg(feature = "async")]
use crate::control::{AsyncBudgetCappedExposure, AsyncFrameRateVtsControl};
use crate::control::{BudgetCappedExposure, FrameRateVtsControl};

/// Divides a `u64` by a `u16` using four 16-bit chunks of `u32` division.
///
/// Avoids 64-bit division helpers (`__udivdi3`, `__umoddi3`) and variable 64-bit shifts on
/// 32-bit targets. Returns `0` when `d == 0`.
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    if d == 0 {
        return 0;
    }
    let d32 = d as u32;
    let c3 = ((n >> 48) & 0xFFFF) as u32;
    let c2 = ((n >> 32) & 0xFFFF) as u32;
    let c1 = ((n >> 16) & 0xFFFF) as u32;
    let c0 = (n & 0xFFFF) as u32;

    let q3 = c3 / d32;
    let r3 = c3 % d32;

    let num2 = (r3 << 16) | c2;
    let q2 = num2 / d32;
    let r2 = num2 % d32;

    let num1 = (r2 << 16) | c1;
    let q1 = num1 / d32;
    let r1 = num1 % d32;

    let num0 = (r1 << 16) | c0;
    let q0 = num0 / d32;

    ((q3 as u64) << 48) | ((q2 as u64) << 32) | ((q1 as u64) << 16) | (q0 as u64)
}

/// Write order chosen by [`ExposureVtsCoordinator`] for one transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TransitionOrder {
    /// Target `VTS` equals current `VTS`: only exposure was written.
    #[default]
    ExposureOnly = 0,
    /// Target `VTS` is shorter than current `VTS`: exposure was clamped before shortening `VTS`.
    ExposureThenVts = 1,
    /// Target `VTS` is longer than current `VTS`: `VTS` was lengthened before relaxing exposure.
    VtsThenExposure = 2,
}

/// Outcome of one coordinated `VTS` and exposure transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CoordinatedTransition {
    /// Applied vertical total size (`VTS`) in lines.
    pub applied_vts: u16,
    /// Applied frame period in microseconds at `applied_vts`.
    pub applied_period_us: u32,
    /// Exposure target in microseconds after clamping to the frame budget.
    pub clamped_exposure_us: u32,
    /// Sensor-native exposure count returned by the driver.
    pub exposure_native: u32,
    /// Register write order used for this transition.
    pub order: TransitionOrder,
}

impl CoordinatedTransition {
    /// Returns `(applied_vts, applied_period_us, clamped_exposure_us)`.
    pub const fn as_tuple(self) -> (u16, u32, u32) {
        (
            self.applied_vts,
            self.applied_period_us,
            self.clamped_exposure_us,
        )
    }
}

/// Coordinates `VTS` changes with budget-capped exposure updates across any sensor driver.
///
/// Keeps exposure within `frame_period_us - vblank_guard_us` and the sensor's hardware margin
/// before shortening `VTS`, and lengthens `VTS` before expanding exposure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExposureVtsCoordinator {
    vblank_guard_us: u32,
}

impl ExposureVtsCoordinator {
    /// Creates a coordinator with the given vertical-blanking guard in microseconds.
    pub const fn new(vblank_guard_us: u32) -> Self {
        Self { vblank_guard_us }
    }

    /// Returns the vertical-blanking guard in microseconds.
    pub const fn vblank_guard_us(self) -> u32 {
        self.vblank_guard_us
    }

    /// Returns a copy with an updated vertical-blanking guard in microseconds.
    pub const fn with_vblank_guard_us(self, vblank_guard_us: u32) -> Self {
        Self { vblank_guard_us }
    }

    /// Updates the vertical-blanking guard in microseconds in place.
    pub fn set_vblank_guard_us(&mut self, vblank_guard_us: u32) {
        self.vblank_guard_us = vblank_guard_us;
    }

    /// Transitions `cam` to `target_vts` (clamped to `cam.vts_limits()`) and `desired_exposure_us`.
    ///
    /// Returns [`Status::INVALID_ARGUMENT`] when `cam` has no configured mode or invalid limits.
    pub fn transition_vts<C>(
        &self,
        cam: &mut C,
        target_vts: u16,
        desired_exposure_us: u32,
    ) -> Result<CoordinatedTransition>
    where
        C: BudgetCappedExposure + FrameRateVtsControl<Error = Status> + ?Sized,
    {
        let (lo_vts, hi_vts) = cam.vts_limits();
        let cur_vts = cam.current_vts();
        if lo_vts == 0 || hi_vts == 0 || lo_vts > hi_vts || cur_vts == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let cur_period_us =
            <C as BudgetCappedExposure>::frame_period_us(cam).ok_or(Status::INVALID_ARGUMENT)?;
        if cur_period_us == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let cur_cap_us = cam
            .max_exposure_us(self.vblank_guard_us)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let clamped_target_vts = target_vts.clamp(lo_vts, hi_vts);

        if clamped_target_vts < cur_vts {
            let cur_overhead_us = cur_period_us.saturating_sub(cur_cap_us);
            let est_new_period_us = div_u64_by_u16(
                u64::from(cur_period_us) * u64::from(clamped_target_vts),
                cur_vts,
            ) as u32;
            let pre_shrink_cap_us = est_new_period_us.saturating_sub(cur_overhead_us);
            let pre_shrink_exp_us = if desired_exposure_us < pre_shrink_cap_us {
                desired_exposure_us
            } else {
                pre_shrink_cap_us
            };

            let mut exposure_native =
                cam.set_budget_capped_exposure_us(pre_shrink_exp_us, self.vblank_guard_us)?;
            let applied_vts = cam.set_vts(clamped_target_vts)?;
            let applied_period_us = <C as FrameRateVtsControl>::frame_period_us(cam);
            let exact_cap_us = cam
                .max_exposure_us(self.vblank_guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let clamped_exposure_us = if pre_shrink_exp_us > exact_cap_us {
                exposure_native =
                    cam.set_budget_capped_exposure_us(exact_cap_us, self.vblank_guard_us)?;
                exact_cap_us
            } else {
                pre_shrink_exp_us
            };

            Ok(CoordinatedTransition {
                applied_vts,
                applied_period_us,
                clamped_exposure_us,
                exposure_native,
                order: TransitionOrder::ExposureThenVts,
            })
        } else if clamped_target_vts > cur_vts {
            let applied_vts = cam.set_vts(clamped_target_vts)?;
            let applied_period_us = <C as FrameRateVtsControl>::frame_period_us(cam);
            let exact_cap_us = cam
                .max_exposure_us(self.vblank_guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let clamped_exposure_us = if desired_exposure_us < exact_cap_us {
                desired_exposure_us
            } else {
                exact_cap_us
            };
            let exposure_native =
                cam.set_budget_capped_exposure_us(clamped_exposure_us, self.vblank_guard_us)?;

            Ok(CoordinatedTransition {
                applied_vts,
                applied_period_us,
                clamped_exposure_us,
                exposure_native,
                order: TransitionOrder::VtsThenExposure,
            })
        } else {
            let clamped_exposure_us = if desired_exposure_us < cur_cap_us {
                desired_exposure_us
            } else {
                cur_cap_us
            };
            let exposure_native =
                cam.set_budget_capped_exposure_us(clamped_exposure_us, self.vblank_guard_us)?;

            Ok(CoordinatedTransition {
                applied_vts: cur_vts,
                applied_period_us: cur_period_us,
                clamped_exposure_us,
                exposure_native,
                order: TransitionOrder::ExposureOnly,
            })
        }
    }

    /// Computes `target_vts` for `target_period_us` and runs [`Self::transition_vts`].
    pub fn transition_target_period_us<C>(
        &self,
        cam: &mut C,
        target_period_us: u32,
        desired_exposure_us: u32,
    ) -> Result<CoordinatedTransition>
    where
        C: BudgetCappedExposure + FrameRateVtsControl<Error = Status> + ?Sized,
    {
        let target_vts = cam.vts_for_target_period_us(target_period_us);
        if target_vts == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.transition_vts(cam, target_vts, desired_exposure_us)
    }

    /// Async counterpart to [`Self::transition_vts`].
    #[cfg(feature = "async")]
    pub async fn transition_vts_async<C>(
        &self,
        cam: &mut C,
        target_vts: u16,
        desired_exposure_us: u32,
    ) -> Result<CoordinatedTransition>
    where
        C: AsyncBudgetCappedExposure + AsyncFrameRateVtsControl<Error = Status> + ?Sized,
    {
        let (lo_vts, hi_vts) = cam.vts_limits();
        let cur_vts = cam.current_vts();
        if lo_vts == 0 || hi_vts == 0 || lo_vts > hi_vts || cur_vts == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let cur_period_us = <C as AsyncBudgetCappedExposure>::frame_period_us(cam)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if cur_period_us == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let cur_cap_us = cam
            .max_exposure_us(self.vblank_guard_us)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let clamped_target_vts = target_vts.clamp(lo_vts, hi_vts);

        if clamped_target_vts < cur_vts {
            let cur_overhead_us = cur_period_us.saturating_sub(cur_cap_us);
            let est_new_period_us = div_u64_by_u16(
                u64::from(cur_period_us) * u64::from(clamped_target_vts),
                cur_vts,
            ) as u32;
            let pre_shrink_cap_us = est_new_period_us.saturating_sub(cur_overhead_us);
            let pre_shrink_exp_us = if desired_exposure_us < pre_shrink_cap_us {
                desired_exposure_us
            } else {
                pre_shrink_cap_us
            };

            let mut exposure_native = cam
                .set_budget_capped_exposure_us_async(pre_shrink_exp_us, self.vblank_guard_us)
                .await?;
            let applied_vts = cam.set_vts_async(clamped_target_vts).await?;
            let applied_period_us = <C as AsyncFrameRateVtsControl>::frame_period_us(cam);
            let exact_cap_us = cam
                .max_exposure_us(self.vblank_guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let clamped_exposure_us = if pre_shrink_exp_us > exact_cap_us {
                exposure_native = cam
                    .set_budget_capped_exposure_us_async(exact_cap_us, self.vblank_guard_us)
                    .await?;
                exact_cap_us
            } else {
                pre_shrink_exp_us
            };

            Ok(CoordinatedTransition {
                applied_vts,
                applied_period_us,
                clamped_exposure_us,
                exposure_native,
                order: TransitionOrder::ExposureThenVts,
            })
        } else if clamped_target_vts > cur_vts {
            let applied_vts = cam.set_vts_async(clamped_target_vts).await?;
            let applied_period_us = <C as AsyncFrameRateVtsControl>::frame_period_us(cam);
            let exact_cap_us = cam
                .max_exposure_us(self.vblank_guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let clamped_exposure_us = if desired_exposure_us < exact_cap_us {
                desired_exposure_us
            } else {
                exact_cap_us
            };
            let exposure_native = cam
                .set_budget_capped_exposure_us_async(clamped_exposure_us, self.vblank_guard_us)
                .await?;

            Ok(CoordinatedTransition {
                applied_vts,
                applied_period_us,
                clamped_exposure_us,
                exposure_native,
                order: TransitionOrder::VtsThenExposure,
            })
        } else {
            let clamped_exposure_us = if desired_exposure_us < cur_cap_us {
                desired_exposure_us
            } else {
                cur_cap_us
            };
            let exposure_native = cam
                .set_budget_capped_exposure_us_async(clamped_exposure_us, self.vblank_guard_us)
                .await?;

            Ok(CoordinatedTransition {
                applied_vts: cur_vts,
                applied_period_us: cur_period_us,
                clamped_exposure_us,
                exposure_native,
                order: TransitionOrder::ExposureOnly,
            })
        }
    }

    /// Async counterpart to [`Self::transition_target_period_us`].
    #[cfg(feature = "async")]
    pub async fn transition_target_period_us_async<C>(
        &self,
        cam: &mut C,
        target_period_us: u32,
        desired_exposure_us: u32,
    ) -> Result<CoordinatedTransition>
    where
        C: AsyncBudgetCappedExposure + AsyncFrameRateVtsControl<Error = Status> + ?Sized,
    {
        let target_vts = cam.vts_for_target_period_us(target_period_us);
        if target_vts == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.transition_vts_async(cam, target_vts, desired_exposure_us)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MockOp {
        SetExposure(u32),
        SetVts(u16),
    }

    struct StrictMockSensor {
        configured: bool,
        lo_vts: u16,
        hi_vts: u16,
        vts: u16,
        line_us: u32,
        margin_lines: u16,
        exposure_lines: u32,
        ops: [Option<MockOp>; 16],
        op_count: usize,
    }

    impl StrictMockSensor {
        const fn new(lo_vts: u16, hi_vts: u16, start_vts: u16, line_us: u32, margin: u16) -> Self {
            Self {
                configured: true,
                lo_vts,
                hi_vts,
                vts: start_vts,
                line_us,
                margin_lines: margin,
                exposure_lines: (start_vts - margin) as u32,
                ops: [None; 16],
                op_count: 0,
            }
        }

        const fn unconfigured() -> Self {
            Self {
                configured: false,
                lo_vts: 0,
                hi_vts: 0,
                vts: 0,
                line_us: 20,
                margin_lines: 4,
                exposure_lines: 0,
                ops: [None; 16],
                op_count: 0,
            }
        }

        fn push_op(&mut self, op: MockOp) {
            if self.op_count < self.ops.len() {
                self.ops[self.op_count] = Some(op);
            }
            self.op_count += 1;
        }

        fn clear_ops(&mut self) {
            self.ops = [None; 16];
            self.op_count = 0;
        }

        fn ops_slice(&self) -> &[Option<MockOp>] {
            let n = if self.op_count < self.ops.len() {
                self.op_count
            } else {
                self.ops.len()
            };
            &self.ops[..n]
        }

        fn cap_lines(&self, vblank_guard_us: u32) -> u32 {
            let period_us = u32::from(self.vts) * self.line_us;
            let hw_cap = u32::from(self.vts.saturating_sub(self.margin_lines));
            let budget_us = period_us.saturating_sub(vblank_guard_us);
            let budget_lines = budget_us / self.line_us;
            let cap = if budget_lines < hw_cap {
                budget_lines
            } else {
                hw_cap
            };
            if cap < 1 { 1 } else { cap }
        }
    }

    impl BudgetCappedExposure for StrictMockSensor {
        fn frame_period_us(&self) -> Option<u32> {
            if !self.configured {
                return None;
            }
            Some(u32::from(self.vts) * self.line_us)
        }

        fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
            if !self.configured {
                return None;
            }
            Some(self.cap_lines(vblank_guard_us) * self.line_us)
        }

        fn set_budget_capped_exposure_us(
            &mut self,
            desired_us: u32,
            vblank_guard_us: u32,
        ) -> Result<u32> {
            if !self.configured {
                return Err(Status::INVALID_ARGUMENT);
            }
            let cap_lines = self.cap_lines(vblank_guard_us);
            let desired_lines = desired_us / self.line_us;
            let applied = if desired_lines > cap_lines {
                cap_lines
            } else if desired_lines < 1 {
                1
            } else {
                desired_lines
            };
            assert!(
                applied <= u32::from(self.vts.saturating_sub(self.margin_lines)),
                "exposure {applied} exceeded VTS {} - margin {}",
                self.vts,
                self.margin_lines
            );
            self.exposure_lines = applied;
            self.push_op(MockOp::SetExposure(applied));
            Ok(applied)
        }
    }

    impl FrameRateVtsControl for StrictMockSensor {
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
            let clamped = lines.clamp(u32::from(self.lo_vts), u32::from(self.hi_vts));
            clamped as u16
        }

        fn set_vts(&mut self, vts: u16) -> Result<u16> {
            if !self.configured {
                return Err(Status::INVALID_ARGUMENT);
            }
            let applied = vts.clamp(self.lo_vts, self.hi_vts);
            assert!(
                self.exposure_lines <= u32::from(applied.saturating_sub(self.margin_lines)),
                "set_vts({applied}) called while exposure {} > {}",
                self.exposure_lines,
                applied.saturating_sub(self.margin_lines)
            );
            self.vts = applied;
            self.push_op(MockOp::SetVts(applied));
            Ok(applied)
        }
    }

    #[test]
    fn div_u64_by_u16_matches_exact_division() {
        assert_eq!(div_u64_by_u16(12345, 0), 0);
        for &(n, d) in &[
            (0u64, 1u16),
            (1, 1),
            (65_535, 65_535),
            (1_000_000, 780),
            (33_333 * 680, 780),
            (u64::from(u32::MAX) * u64::from(u16::MAX), 1),
            (u64::from(u32::MAX) * u64::from(u16::MAX), 65_535),
            (u64::MAX, 1),
            (u64::MAX, 2),
            (u64::MAX, 756),
            (u64::MAX, u16::MAX),
            (0xDEAD_BEEF_CAFE_BABE, 31_337),
        ] {
            assert_eq!(div_u64_by_u16(n, d), n / u64::from(d));
        }
    }

    #[test]
    fn coordinator_accessors_and_unconfigured_rejection() {
        let mut coord = ExposureVtsCoordinator::new(500);
        assert_eq!(coord.vblank_guard_us(), 500);
        let coord2 = coord.with_vblank_guard_us(1_000);
        assert_eq!(coord2.vblank_guard_us(), 1_000);
        coord.set_vblank_guard_us(800);
        assert_eq!(coord.vblank_guard_us(), 800);

        let mut unconf = StrictMockSensor::unconfigured();
        assert_eq!(
            coord.transition_vts(&mut unconf, 700, 10_000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            coord.transition_target_period_us(&mut unconf, 15_000, 10_000),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn shrink_lengthen_and_unchanged_enforce_write_order() {
        let coord = ExposureVtsCoordinator::new(400);
        let mut sensor = StrictMockSensor::new(680, 4000, 780, 20, 4);

        // Shrink 780 -> 756 -> 680 with huge desired exposure.
        let r1 = coord.transition_vts(&mut sensor, 756, 50_000).unwrap();
        assert_eq!(r1.order, TransitionOrder::ExposureThenVts);
        assert_eq!(r1.as_tuple(), (756, 15_120, 14_720));
        assert_eq!(
            sensor.ops_slice(),
            &[Some(MockOp::SetExposure(736)), Some(MockOp::SetVts(756))]
        );

        sensor.clear_ops();
        let r2 = coord.transition_vts(&mut sensor, 680, 50_000).unwrap();
        assert_eq!(r2.order, TransitionOrder::ExposureThenVts);
        assert_eq!(r2.as_tuple(), (680, 13_600, 13_200));
        assert_eq!(
            sensor.ops_slice(),
            &[Some(MockOp::SetExposure(660)), Some(MockOp::SetVts(680))]
        );

        // Unchanged VTS (also via below-min clamp) skips VTS write.
        sensor.clear_ops();
        let r3 = coord.transition_vts(&mut sensor, 500, 10_000).unwrap();
        assert_eq!(r3.order, TransitionOrder::ExposureOnly);
        assert_eq!(r3.as_tuple(), (680, 13_600, 10_000));
        assert_eq!(sensor.ops_slice(), &[Some(MockOp::SetExposure(500))]);

        // Lengthen 680 -> 780 writes VTS first, then relaxes exposure.
        sensor.clear_ops();
        let r4 = coord.transition_vts(&mut sensor, 780, 50_000).unwrap();
        assert_eq!(r4.order, TransitionOrder::VtsThenExposure);
        assert_eq!(r4.as_tuple(), (780, 15_600, 15_200));
        assert_eq!(
            sensor.ops_slice(),
            &[Some(MockOp::SetVts(780)), Some(MockOp::SetExposure(760))]
        );
    }
}
