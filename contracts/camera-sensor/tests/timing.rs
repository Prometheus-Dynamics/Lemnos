use lemnos_contract_camera_sensor::{
    MipiTimingError, MipiTimingMetrics, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

const OV5647_720P_60: SensorClockProfile = SensorClockProfile {
    xclk_hz: 25_000_000,
    pll_mult: 98,
    pll_prediv: 3,
    pll_sysdiv: 10,
    hts: 1800,
    vts: 756,
    active_height: 720,
    bpp: 10,
    lanes: 2,
};

const OV5647_720P_50: SensorClockProfile = SensorClockProfile {
    vts: 907,
    ..OV5647_720P_60
};

const IMX219_720P_30: SensorClockProfile = SensorClockProfile {
    xclk_hz: 24_000_000,
    pll_mult: 76,
    pll_prediv: 2,
    pll_sysdiv: 5,
    hts: 3448,
    vts: 1763,
    active_height: 720,
    bpp: 10,
    lanes: 2,
};

const SC2336_1080P_30: SensorClockProfile = SensorClockProfile {
    xclk_hz: 24_000_000,
    pll_mult: 99,
    pll_prediv: 2,
    pll_sysdiv: 16,
    hts: 2200,
    vts: 1125,
    active_height: 1080,
    bpp: 10,
    lanes: 2,
};

#[test]
fn compute_and_validate_allocate_nothing_across_profiles() {
    let rx_high_speed = MipiTimingValidator::new(1_000, 750, 2);
    let rx_tight_rate = MipiTimingValidator::new(408, 500, 2);
    let rx_tight_vblank = MipiTimingValidator::new(1_000, 1_000, 2);
    let rx_one_lane = MipiTimingValidator::new(1_000, 500, 1);

    let (results, allocs) = allocations(|| {
        let m_ov60 = OV5647_720P_60.compute().unwrap();
        let m_ov50 = OV5647_720P_50.compute().unwrap();
        let m_imx = IMX219_720P_30.compute().unwrap();
        let m_sc = SC2336_1080P_30.compute().unwrap();

        let v_ov60 = rx_high_speed.validate(&OV5647_720P_60).unwrap();
        let v_ov50 = rx_high_speed.validate(&OV5647_720P_50).unwrap();
        let v_imx = rx_high_speed.validate(&IMX219_720P_30).unwrap();
        let v_sc = rx_high_speed.validate(&SC2336_1080P_30).unwrap();

        let err_rate = rx_tight_rate.validate(&OV5647_720P_60);
        let err_vblank = rx_tight_vblank.validate(&OV5647_720P_60);
        let err_lanes = rx_one_lane.validate(&SC2336_1080P_30);

        (
            [m_ov60, m_ov50, m_imx, m_sc],
            [v_ov60, v_ov50, v_imx, v_sc],
            err_rate,
            err_vblank,
            err_lanes,
        )
    });

    assert_eq!(allocs, 0);

    let (computed, validated, err_rate, err_vblank, err_lanes) = results;
    assert_eq!(computed, validated);

    // OV5647 720p@60
    assert_eq!(
        computed[0],
        MipiTimingMetrics {
            pixel_clock_hz: 81_666_667,
            line_time_ns: 22_041,
            frame_period_us: 16_663,
            fps_x10: 600,
            vblank_lines: 36,
            vblank_us: 793,
            mipi_lane_mbps: 409,
            mipi_lane_kbps: 408_333,
        }
    );
    // OV5647 720p@50
    assert_eq!(
        computed[1],
        MipiTimingMetrics {
            pixel_clock_hz: 81_666_667,
            line_time_ns: 22_041,
            frame_period_us: 19_991,
            fps_x10: 500,
            vblank_lines: 187,
            vblank_us: 4_122,
            mipi_lane_mbps: 409,
            mipi_lane_kbps: 408_333,
        }
    );
    // IMX219 720p@30
    assert_eq!(
        computed[2],
        MipiTimingMetrics {
            pixel_clock_hz: 182_400_000,
            line_time_ns: 18_904,
            frame_period_us: 33_327,
            fps_x10: 300,
            vblank_lines: 1043,
            vblank_us: 19_716,
            mipi_lane_mbps: 912,
            mipi_lane_kbps: 912_000,
        }
    );
    // SC2336 1080p@30
    assert_eq!(
        computed[3],
        MipiTimingMetrics {
            pixel_clock_hz: 74_250_000,
            line_time_ns: 29_630,
            frame_period_us: 33_333,
            fps_x10: 300,
            vblank_lines: 45,
            vblank_us: 1_333,
            mipi_lane_mbps: 372,
            mipi_lane_kbps: 371_250,
        }
    );

    assert_eq!(
        err_rate,
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 409,
            max_lane_mbps: 408,
        })
    );
    assert_eq!(
        err_vblank,
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 793,
            required_vblank_us: 1_000,
        })
    );
    assert_eq!(
        err_lanes,
        Err(MipiTimingError::TooManyLanes {
            requested_lanes: 2,
            max_lanes: 1,
        })
    );
}

#[test]
fn const_validation_works_at_compile_time() {
    const RX: MipiTimingValidator = MipiTimingValidator::new(500, 1_000, 2);
    const OK_OV50: Result<MipiTimingMetrics, MipiTimingError> = RX.validate(&OV5647_720P_50);
    const OK_SC: Result<MipiTimingMetrics, MipiTimingError> = RX.validate(&SC2336_1080P_30);
    const ERR_OV60: Result<MipiTimingMetrics, MipiTimingError> = RX.validate(&OV5647_720P_60);
    const ERR_IMX: Result<MipiTimingMetrics, MipiTimingError> = RX.validate(&IMX219_720P_30);

    assert!(OK_OV50.is_ok());
    assert!(OK_SC.is_ok());
    assert_eq!(
        ERR_OV60,
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 793,
            required_vblank_us: 1_000,
        })
    );
    assert_eq!(
        ERR_IMX,
        Err(MipiTimingError::LaneRateExceedsMax {
            lane_mbps: 912,
            max_lane_mbps: 500,
        })
    );
}

#[test]
fn sensor_timing_info_trait_and_zero_profile_allocate_nothing() {
    struct MockSensor {
        profile: Option<SensorClockProfile>,
    }

    impl SensorTimingInfo for MockSensor {
        fn clock_profile(&self) -> SensorClockProfile {
            self.profile.unwrap_or(SensorClockProfile::ZERO)
        }
    }

    fn inspect<S: SensorTimingInfo>(
        sensor: S,
        rx: &MipiTimingValidator,
    ) -> (
        SensorClockProfile,
        Result<MipiTimingMetrics, MipiTimingError>,
        Result<MipiTimingMetrics, MipiTimingError>,
    ) {
        (
            sensor.clock_profile(),
            sensor.timing_metrics(),
            sensor.validate_timing(rx),
        )
    }

    let rx = MipiTimingValidator::new(500, 1_000, 2);
    let mut sensor = MockSensor { profile: None };

    let (results, allocs) = allocations(|| {
        let zero_ref = inspect(&sensor, &rx);
        let zero_mut = inspect(&mut sensor, &rx);
        let zero_dyn = inspect(&sensor as &dyn SensorTimingInfo, &rx);

        sensor.profile = Some(OV5647_720P_60);
        let ov60_ref = inspect(&sensor, &rx);

        sensor.profile = Some(OV5647_720P_50);
        let ov50_mut = inspect(&mut sensor, &rx);
        let ov50_dyn = inspect(&sensor as &dyn SensorTimingInfo, &rx);

        (zero_ref, zero_mut, zero_dyn, ov60_ref, ov50_mut, ov50_dyn)
    });

    assert_eq!(allocs, 0);

    let (zero_ref, zero_mut, zero_dyn, ov60_ref, ov50_mut, ov50_dyn) = results;
    for (p, m, v) in [zero_ref, zero_mut, zero_dyn] {
        assert_eq!(p, SensorClockProfile::ZERO);
        assert_eq!(m, Err(MipiTimingError::ZeroXclk));
        assert_eq!(v, Err(MipiTimingError::ZeroXclk));
    }

    assert_eq!(ov60_ref.0, OV5647_720P_60);
    assert_eq!(ov60_ref.1.unwrap().fps_x10, 600);
    assert_eq!(
        ov60_ref.2,
        Err(MipiTimingError::VblankBelowRequired {
            vblank_us: 793,
            required_vblank_us: 1_000,
        })
    );

    assert_eq!(ov50_mut.0, OV5647_720P_50);
    assert_eq!(ov50_mut.1, OV5647_720P_50.compute());
    assert_eq!(ov50_mut.2, OV5647_720P_50.compute());
    assert_eq!(ov50_dyn, ov50_mut);
}
