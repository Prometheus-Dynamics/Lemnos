use lemnos_contract_display::{
    DisplayBusKind, DisplayTimingError, DisplayTimingInfo, DisplayTimingMetrics,
    DisplayTimingProfile, PanelBusValidator,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

const RGB565_800X480_60: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::RgbParallel,
    800,
    480,
    40,
    40,
    48,
    32,
    13,
    3,
    29_400,
    16,
);

const MIPI_DSI_720X1280_60: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::MipiDsi,
    720,
    1280,
    40,
    40,
    20,
    16,
    16,
    4,
    64_627,
    24,
);

const SPI_ST7789_240X320_80MHZ: DisplayTimingProfile = DisplayTimingProfile::spi(240, 320, 80, 16);

const SPI_ST7789_240X320_40MHZ: DisplayTimingProfile = DisplayTimingProfile::spi(240, 320, 40, 16);

#[test]
fn compute_and_validate_allocate_nothing_across_bus_kinds() {
    let host_video = PanelBusValidator::new(200_000, 80_000, 400);
    let host_spi = PanelBusValidator::new(10_000, 80_000, 0);
    let host_tight_pclk = PanelBusValidator::new(200_000, 50_000, 0);
    let host_tight_scanout = PanelBusValidator::new(100_000, 80_000, 0);
    let host_tight_vblank = PanelBusValidator::new(200_000, 80_000, 1_000);

    let (results, allocs) = allocations(|| {
        let m_rgb = RGB565_800X480_60.compute().unwrap();
        let m_dsi = MIPI_DSI_720X1280_60.compute().unwrap();
        let m_spi80 = SPI_ST7789_240X320_80MHZ.compute().unwrap();
        let m_spi40 = SPI_ST7789_240X320_40MHZ.compute().unwrap();

        let v_rgb = host_video.validate(&RGB565_800X480_60).unwrap();
        let v_dsi = host_video.validate(&MIPI_DSI_720X1280_60).unwrap();
        let v_spi80 = host_spi.validate(&SPI_ST7789_240X320_80MHZ).unwrap();
        let v_spi40 = host_spi.validate(&SPI_ST7789_240X320_40MHZ).unwrap();

        let err_zero = host_video.validate(&DisplayTimingProfile::ZERO);
        let err_pclk = host_tight_pclk.validate(&MIPI_DSI_720X1280_60);
        let err_scanout = host_tight_scanout.validate(&MIPI_DSI_720X1280_60);
        let err_vblank = host_tight_vblank.validate(&MIPI_DSI_720X1280_60);

        (
            [m_rgb, m_dsi, m_spi80, m_spi40],
            [v_rgb, v_dsi, v_spi80, v_spi40],
            err_zero,
            err_pclk,
            err_scanout,
            err_vblank,
        )
    });

    assert_eq!(allocs, 0);

    let (computed, validated, err_zero, err_pclk, err_scanout, err_vblank) = results;
    assert_eq!(computed, validated);

    // RGB565 parallel 800x480@60
    assert_eq!(
        computed[0],
        DisplayTimingMetrics {
            htotal: 928,
            vtotal: 528,
            refresh_mhz: 60_002,
            hblank_us: 4,
            vblank_us: 1_515,
            frame_period_us: 16_666,
            scanout_kb_s: 46_082,
            peak_scanout_kb_s: 58_800,
        }
    );
    // MIPI-DSI 720x1280@60
    assert_eq!(
        computed[1],
        DisplayTimingMetrics {
            htotal: 820,
            vtotal: 1_316,
            refresh_mhz: 59_889,
            hblank_us: 2,
            vblank_us: 457,
            frame_period_us: 16_698,
            scanout_kb_s: 165_581,
            peak_scanout_kb_s: 193_881,
        }
    );
    // SPI 240x320 @ 80 MHz RGB565
    assert_eq!(
        computed[2],
        DisplayTimingMetrics {
            htotal: 240,
            vtotal: 320,
            refresh_mhz: 65_104,
            hblank_us: 0,
            vblank_us: 0,
            frame_period_us: 15_360,
            scanout_kb_s: 10_000,
            peak_scanout_kb_s: 10_000,
        }
    );
    // SPI 240x320 @ 40 MHz RGB565
    assert_eq!(
        computed[3],
        DisplayTimingMetrics {
            htotal: 240,
            vtotal: 320,
            refresh_mhz: 32_552,
            hblank_us: 0,
            vblank_us: 0,
            frame_period_us: 30_720,
            scanout_kb_s: 5_000,
            peak_scanout_kb_s: 5_000,
        }
    );

    assert_eq!(err_zero, Err(DisplayTimingError::ZeroGeometry));
    assert_eq!(
        err_pclk,
        Err(DisplayTimingError::PclkExceedsMax {
            pclk_khz: 64_627,
            max_pclk_khz: 50_000,
        })
    );
    assert_eq!(
        err_scanout,
        Err(DisplayTimingError::ScanoutExceedsMax {
            scanout_kb_s: 165_581,
            max_scanout_kb_s: 100_000,
        })
    );
    assert_eq!(
        err_vblank,
        Err(DisplayTimingError::VblankBelowRequired {
            vblank_us: 457,
            required_vblank_us: 1_000,
        })
    );
}

#[test]
fn const_validation_works_at_compile_time() {
    const HOST: PanelBusValidator = PanelBusValidator::new(150_000, 70_000, 500);
    const OK_RGB: Result<DisplayTimingMetrics, DisplayTimingError> =
        HOST.validate(&RGB565_800X480_60);
    const ERR_DSI: Result<DisplayTimingMetrics, DisplayTimingError> =
        HOST.validate(&MIPI_DSI_720X1280_60);
    const ERR_SPI: Result<DisplayTimingMetrics, DisplayTimingError> =
        HOST.validate(&SPI_ST7789_240X320_80MHZ);

    assert!(OK_RGB.is_ok());
    assert_eq!(
        ERR_DSI,
        Err(DisplayTimingError::ScanoutExceedsMax {
            scanout_kb_s: 165_581,
            max_scanout_kb_s: 150_000,
        })
    );
    assert_eq!(
        ERR_SPI,
        Err(DisplayTimingError::PclkExceedsMax {
            pclk_khz: 80_000,
            max_pclk_khz: 70_000,
        })
    );
}

struct MockPanel {
    timing: DisplayTimingProfile,
}

impl DisplayTimingInfo for MockPanel {
    fn display_timing(&self) -> DisplayTimingProfile {
        self.timing
    }
}

fn check_panel<P: DisplayTimingInfo>(
    panel: P,
    validator: &PanelBusValidator,
) -> (
    DisplayTimingProfile,
    Result<DisplayTimingMetrics, DisplayTimingError>,
    Result<DisplayTimingMetrics, DisplayTimingError>,
) {
    (
        panel.display_timing(),
        panel.timing_metrics(),
        panel.validate_bus(validator),
    )
}

#[test]
fn display_timing_info_trait_forwards_refs_and_allocates_nothing() {
    let mut panel = MockPanel {
        timing: RGB565_800X480_60,
    };
    let host_ok = PanelBusValidator::new(60_000, 40_000, 1_000);
    let host_tight = PanelBusValidator::new(40_000, 40_000, 1_000);
    let unconfigured = MockPanel {
        timing: DisplayTimingProfile::ZERO,
    };

    let (results, allocs) = allocations(|| {
        let via_ref = check_panel(&panel, &host_ok);
        let via_mut = check_panel(&mut panel, &host_ok);
        let (_, _, rejected) = check_panel(&panel, &host_tight);
        let (_, _, zero_err) = check_panel(&unconfigured, &host_ok);
        (via_ref, via_mut, rejected, zero_err)
    });

    assert_eq!(allocs, 0);

    let (via_ref, via_mut, rejected, zero_err) = results;
    let expected = RGB565_800X480_60.compute();
    assert_eq!(via_ref, (RGB565_800X480_60, expected, expected));
    assert_eq!(via_mut, (RGB565_800X480_60, expected, expected));
    assert_eq!(
        rejected,
        Err(DisplayTimingError::ScanoutExceedsMax {
            scanout_kb_s: 46_082,
            max_scanout_kb_s: 40_000,
        })
    );
    assert_eq!(zero_err, Err(DisplayTimingError::ZeroGeometry));
}
