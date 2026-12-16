//! Generic zero-allocation, zero-float `#![no_std]` battery fuel-gauge contract.
//!
//! [`BatteryGauge`] (and its opt-in `feature = "async"` [`AsyncBatteryGauge`] twin) returns
//! fixed-point integer telemetry (`voltage_mv`, `soc_centipct`, `charge_rate_centipct_per_hr`)
//! so firmware can read fuel-gauge ICs polymorphically without soft-float codegen or heap
//! allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Maximum state of charge in hundredths of a percent (`100.00%`).
const MAX_SOC_CENTIPCT: u16 = 10_000;

/// One fixed-point battery fuel-gauge reading in integer units (zero float).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatterySample {
    /// Pack or cell voltage in millivolts (`mV`).
    pub voltage_mv: u16,
    /// State of charge in hundredths of a percent (`0..=10_000`, e.g. `8_550` = `85.50%`).
    pub soc_centipct: u16,
    /// Optional signed charge/discharge rate in hundredths of `%/hr`
    /// (e.g. `+1_040` = `+10.40 %/hr`, `-2_080` = `-20.80 %/hr`).
    pub charge_rate_centipct_per_hr: Option<i32>,
}

impl BatterySample {
    /// Returns the state of charge rounded to whole percent (`0..=100`).
    ///
    /// Values above `10_000` (`100.00%`) are clamped to `100`.
    pub const fn soc_pct(self) -> u8 {
        let clamped = if self.soc_centipct > MAX_SOC_CENTIPCT {
            MAX_SOC_CENTIPCT
        } else {
            self.soc_centipct
        };
        (((clamped as u32) + 50) / 100) as u8
    }

    /// Returns the state of charge rounded to tenths of a percent (`0..=1_000` permille).
    ///
    /// Values above `10_000` (`100.00%`) are clamped to `1_000`.
    pub const fn soc_permille(self) -> u16 {
        let clamped = if self.soc_centipct > MAX_SOC_CENTIPCT {
            MAX_SOC_CENTIPCT
        } else {
            self.soc_centipct
        };
        (((clamped as u32) + 5) / 10) as u16
    }
}

/// Generic zero-allocation synchronous battery fuel-gauge trait.
pub trait BatteryGauge {
    /// Reads the latest fixed-point battery telemetry sample.
    fn read_battery_fixed(&mut self) -> Result<BatterySample>;
}

impl<B: BatteryGauge + ?Sized> BatteryGauge for &mut B {
    fn read_battery_fixed(&mut self) -> Result<BatterySample> {
        (**self).read_battery_fixed()
    }
}

/// Async twin of [`BatteryGauge`] for interrupt- or DMA-driven hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncBatteryGauge {
    /// Async counterpart to [`BatteryGauge::read_battery_fixed`].
    async fn read_battery_fixed_async(&mut self) -> Result<BatterySample>;
}

#[cfg(feature = "async")]
impl<B: AsyncBatteryGauge + ?Sized> AsyncBatteryGauge for &mut B {
    async fn read_battery_fixed_async(&mut self) -> Result<BatterySample> {
        (**self).read_battery_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubGauge {
        sample: BatterySample,
    }

    impl BatteryGauge for StubGauge {
        fn read_battery_fixed(&mut self) -> Result<BatterySample> {
            Ok(self.sample)
        }
    }

    #[cfg(feature = "async")]
    impl AsyncBatteryGauge for StubGauge {
        async fn read_battery_fixed_async(&mut self) -> Result<BatterySample> {
            Ok(self.sample)
        }
    }

    fn read_via_generic<B: BatteryGauge>(gauge: &mut B) -> Result<BatterySample> {
        gauge.read_battery_fixed()
    }

    #[test]
    fn sample_default_and_soc_helpers_round_and_clamp() {
        let zero = BatterySample::default();
        assert_eq!(zero.voltage_mv, 0);
        assert_eq!(zero.soc_centipct, 0);
        assert_eq!(zero.charge_rate_centipct_per_hr, None);
        assert_eq!(zero.soc_pct(), 0);
        assert_eq!(zero.soc_permille(), 0);

        let low = BatterySample {
            voltage_mv: 3_700,
            soc_centipct: 49,
            charge_rate_centipct_per_hr: Some(-2_080),
        };
        assert_eq!(low.soc_pct(), 0);
        assert_eq!(low.soc_permille(), 5);

        let mid = BatterySample {
            voltage_mv: 4_050,
            soc_centipct: 8_550,
            charge_rate_centipct_per_hr: Some(1_040),
        };
        assert_eq!(mid.soc_pct(), 86);
        assert_eq!(mid.soc_permille(), 855);

        let exact_half = BatterySample {
            voltage_mv: 3_800,
            soc_centipct: 50,
            charge_rate_centipct_per_hr: None,
        };
        assert_eq!(exact_half.soc_pct(), 1);
        assert_eq!(exact_half.soc_permille(), 5);

        let round_down_permille = BatterySample {
            voltage_mv: 3_800,
            soc_centipct: 4,
            charge_rate_centipct_per_hr: None,
        };
        assert_eq!(round_down_permille.soc_permille(), 0);

        let full = BatterySample {
            voltage_mv: 4_200,
            soc_centipct: 10_000,
            charge_rate_centipct_per_hr: Some(0),
        };
        assert_eq!(full.soc_pct(), 100);
        assert_eq!(full.soc_permille(), 1_000);

        let over = BatterySample {
            voltage_mv: 4_200,
            soc_centipct: 12_345,
            charge_rate_centipct_per_hr: None,
        };
        assert_eq!(over.soc_pct(), 100);
        assert_eq!(over.soc_permille(), 1_000);
    }

    #[test]
    fn dyn_battery_gauge_and_mut_ref_blanket_work() {
        let expected = BatterySample {
            voltage_mv: 4_120,
            soc_centipct: 8_550,
            charge_rate_centipct_per_hr: Some(1_040),
        };
        let mut stub = StubGauge { sample: expected };

        // Blanket impl for &mut B.
        let mut r = &mut stub;
        assert_eq!(read_via_generic(&mut r), Ok(expected));

        // Object-safe &mut dyn BatteryGauge dispatch.
        let dyn_gauge: &mut dyn BatteryGauge = &mut stub;
        assert_eq!(dyn_gauge.read_battery_fixed(), Ok(expected));
        assert_eq!(read_via_generic(&mut { dyn_gauge }), Ok(expected));
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_battery_gauge_blanket_works() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        let expected = BatterySample {
            voltage_mv: 3_950,
            soc_centipct: 7_240,
            charge_rate_centipct_per_hr: Some(-520),
        };
        let mut stub = StubGauge { sample: expected };
        let mut r = &mut stub;

        let mut fut = pin!(AsyncBatteryGauge::read_battery_fixed_async(&mut r));
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(res) => assert_eq!(res, Ok(expected)),
            Poll::Pending => panic!("stub future returned Pending"),
        }
    }
}
