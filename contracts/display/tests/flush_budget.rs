use lemnos_contract_display::{
    BandFlushPlanSummary, BandPlanError, DirtyRectBandPlanner, DisplayBusKind, DisplayFlushBudget,
    DisplayTimingError, DisplayTimingProfile, FlushBudgetError, FlushVerdict, Window,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

const DSI_800X1280_68_7HZ: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::MipiDsi,
    800,
    1280,
    20,
    20,
    20,
    12,
    20,
    4,
    77_752,
    16,
);

const RGB_800X480_25HZ: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::RgbParallel,
    800,
    480,
    40,
    40,
    48,
    32,
    13,
    3,
    12_250,
    16,
);

const SPI_ST7789_240X320_80MHZ: DisplayTimingProfile = DisplayTimingProfile::spi(240, 320, 80, 16);
const SPI_ST7789_240X320_40MHZ: DisplayTimingProfile = DisplayTimingProfile::spi(240, 320, 40, 16);

#[test]
fn dsi_68_7hz_ppa_evaluations_allocate_nothing() {
    let ((widget, full, slip, empty), allocs) = allocations(|| {
        let planner = DirtyRectBandPlanner::new(800, 1280, 16, 61_440, 16).unwrap();
        let fast = DisplayFlushBudget::from_ppa_mbps(&DSI_800X1280_68_7HZ, 1_600).unwrap();
        let slow = DisplayFlushBudget::from_throughput_kb_s(&DSI_800X1280_68_7HZ, 100_000).unwrap();

        let widget = fast.evaluate_rect(&planner, 13, 25, 190, 95).unwrap();
        let full = fast
            .evaluate_window(&planner, Window::full(800, 1280))
            .unwrap();
        let slip = slow.evaluate_rect(&planner, 0, 0, 800, 1280).unwrap();
        let empty = fast.evaluate_rect(&planner, 0, 0, 0, 0).unwrap();

        (widget, full, slip, empty)
    });

    assert_eq!(allocs, 0);
    assert_eq!(widget.verdict, FlushVerdict::FitsInVblank);
    assert_eq!(widget.total_transfer_us, 233);
    assert_eq!(widget.vblank_headroom_us, 165);

    assert_eq!(full.verdict, FlushVerdict::FitsInFrame);
    assert_eq!(full.slice_count, 40);
    assert_eq!(full.total_transfer_us, 10_240);
    assert_eq!(full.frame_headroom_us, 4_316);

    assert_eq!(slip.verdict, FlushVerdict::ExceedsFrameBudget);
    assert_eq!(slip.total_transfer_us, 20_480);
    assert_eq!(slip.frame_headroom_us, 0);

    assert_eq!(empty.verdict, FlushVerdict::FitsInVblank);
    assert_eq!(empty.slice_count, 0);
    assert_eq!(empty.total_transfer_us, 0);
}

#[test]
fn rgb_parallel_25hz_evaluations_allocate_nothing() {
    let ((widget, full, exceeded), allocs) = allocations(|| {
        let planner = DirtyRectBandPlanner::new(800, 480, 16, 61_440, 16).unwrap();
        let nominal = DisplayFlushBudget::from_throughput_kb_s(&RGB_800X480_25HZ, 50_000).unwrap();
        let slow = DisplayFlushBudget::from_throughput_kb_s(&RGB_800X480_25HZ, 16_000).unwrap();

        let widget = nominal.evaluate_rect(&planner, 16, 32, 320, 160).unwrap();
        let full = nominal
            .evaluate_window(&planner, Window::full(800, 480))
            .unwrap();
        let exceeded = slow.evaluate_rect(&planner, 0, 0, 800, 480).unwrap();

        (widget, full, exceeded)
    });

    assert_eq!(allocs, 0);
    assert_eq!(widget.verdict, FlushVerdict::FitsInVblank);
    assert_eq!(widget.total_transfer_us, 2_049);
    assert_eq!(widget.vblank_headroom_us, 1_587);

    assert_eq!(full.verdict, FlushVerdict::FitsInFrame);
    assert_eq!(full.slice_count, 15);
    assert_eq!(full.total_transfer_us, 15_360);
    assert_eq!(full.frame_headroom_us, 24_639);

    assert_eq!(exceeded.verdict, FlushVerdict::ExceedsFrameBudget);
    assert_eq!(exceeded.total_transfer_us, 48_000);
    assert_eq!(exceeded.frame_headroom_us, 0);
}

#[test]
fn spi_st7789_40_and_80mhz_and_error_paths_allocate_nothing() {
    let ((s80, s80_oh, s40, err_timing, err_zero, err_ovf, err_plan), allocs) = allocations(|| {
        let planner = DirtyRectBandPlanner::new(240, 320, 1, 4_096, 16).unwrap();
        let spi80 = DisplayFlushBudget::from_bus_kbps(&SPI_ST7789_240X320_80MHZ, 80_000).unwrap();
        let spi80_oh = spi80.with_band_overhead_us(10);
        let spi40 = DisplayFlushBudget::from_bus_kbps(&SPI_ST7789_240X320_40MHZ, 40_000).unwrap();

        let s80 = spi80.evaluate_iter(planner.plan_rect(0, 0, 240, 320).unwrap());
        let s80_oh = spi80_oh.evaluate_rect(&planner, 0, 0, 240, 320).unwrap();
        let s40 = spi40
            .evaluate_window(&planner, Window::full(240, 320))
            .unwrap();

        let err_timing = DisplayFlushBudget::from_bus_kbps(&DisplayTimingProfile::ZERO, 80_000);
        let err_zero = DisplayFlushBudget::from_bus_kbps(&SPI_ST7789_240X320_80MHZ, 0);
        let err_ovf = DisplayFlushBudget::from_throughput_kb_s(&SPI_ST7789_240X320_80MHZ, u32::MAX);
        let tiny = DirtyRectBandPlanner::new(240, 320, 16, 256, 16).unwrap();
        let err_plan = spi80.evaluate_rect(&tiny, 0, 0, 240, 320);

        (s80, s80_oh, s40, err_timing, err_zero, err_ovf, err_plan)
    });

    assert_eq!(allocs, 0);
    assert_eq!(
        s80,
        BandFlushPlanSummary {
            slice_count: 40,
            total_bytes: 153_600,
            max_slice_bytes: 3_840,
            worst_slice_us: 384,
            total_transfer_us: 15_360,
            frame_period_us: 15_360,
            vblank_us: 0,
            vblank_headroom_us: 0,
            frame_headroom_us: 0,
            verdict: FlushVerdict::FitsInFrame,
        }
    );
    assert_eq!(s80_oh.verdict, FlushVerdict::ExceedsFrameBudget);
    assert_eq!(s80_oh.total_transfer_us, 15_760);
    assert_eq!(s40.verdict, FlushVerdict::FitsInFrame);
    assert_eq!(s40.total_transfer_us, 30_720);

    assert_eq!(
        err_timing,
        Err(FlushBudgetError::InvalidTiming(
            DisplayTimingError::ZeroGeometry
        ))
    );
    assert_eq!(err_zero, Err(FlushBudgetError::ZeroThroughput));
    assert_eq!(err_ovf, Err(FlushBudgetError::ThroughputOverflow));
    assert_eq!(
        err_plan,
        Err(FlushBudgetError::InvalidBandPlan(
            BandPlanError::SliceTooSmall {
                required_bytes: 512,
                max_bytes_per_slice: 256,
            }
        ))
    );
}
