use lemnos_contract_display::{Display, DisplayInfo, PixelFormat, Status, Window};
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789, cmd};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{CommandRecord, MockCommandBus, MockDelay};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Default)]
struct TestPin {
    log: Vec<bool>,
    fail: Option<ErrorKind>,
}

impl PinErrorType for TestPin {
    type Error = ErrorKind;
}

impl OutputPin for TestPin {
    fn set_low(&mut self) -> Result<(), ErrorKind> {
        if let Some(kind) = self.fail {
            return Err(kind);
        }
        self.log.push(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), ErrorKind> {
        if let Some(kind) = self.fail {
            return Err(kind);
        }
        self.log.push(true);
        Ok(())
    }
}

#[test]
fn rejects_invalid_panel_configs() {
    let bus = MockCommandBus::new();
    assert_eq!(
        St7789::new(bus.clone(), PanelConfig::new(0, 320)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        St7789::new(bus.clone(), PanelConfig::new(172, 0)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        St7789::new(bus.clone(), PanelConfig::new(241, 320)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        St7789::new(bus.clone(), PanelConfig::new(172, 320).with_offset(69, 0)).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        St7789::new(
            bus.clone(),
            PanelConfig::new(172, 320).with_offset(u16::MAX, 0)
        )
        .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(St7789::new(bus, PanelConfig::new(172, 320).with_offset(34, 0)).is_ok());
}

#[test]
fn init_and_hard_reset_send_datasheet_sequence() {
    let bus = MockCommandBus::new();
    let cfg = PanelConfig::new(172, 320)
        .with_offset(34, 0)
        .with_color_order(ColorOrder::Bgr)
        .with_invert(true)
        .with_rotation(Rotation::Deg90);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();

    panel.hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, [false, true]);
    assert_eq!(delay.total_ns, (10 + 120) * 1_000_000);

    delay = MockDelay::new();
    panel.init(&mut delay).unwrap();
    assert_eq!(delay.total_ns, (150 + 120 + 10 + 10) * 1_000_000);
    // Deg90 => MX=1, MV=1 (0x60), BGR => 0x08 -> 0x68.
    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::SWRESET, vec![]),
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::COLMOD, vec![0x55]),
            CommandRecord::Command(cmd::MADCTL, vec![0x68]),
            CommandRecord::Command(cmd::INVON, vec![]),
            CommandRecord::Command(cmd::NORON, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
        ]
    );
    assert_eq!(
        panel.info(),
        Ok(DisplayInfo {
            width: 320,
            height: 172,
            format: PixelFormat::Rgb565Be,
        })
    );
}

#[test]
fn init_with_setup_skips_swreset_and_injects_regs_before_dispon() {
    use lemnos_hal::CommandBus;

    let bus = MockCommandBus::new();
    let cfg = PanelConfig::new(172, 320)
        .with_offset(34, 0)
        .with_color_order(ColorOrder::Bgr)
        .with_invert(true);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    panel
        .init_with_setup(&mut delay, true, |bus| {
            bus.write_command(0xB2, &[0x0C, 0x0C, 0x00, 0x33, 0x33])?;
            bus.write_command(0xBB, &[0x35])
        })
        .unwrap();

    // No 150 ms SWRESET delay: only SLPOUT (120) + NORON (10) + DISPON (10).
    assert_eq!(delay.total_ns, (120 + 10 + 10) * 1_000_000);
    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::COLMOD, vec![0x55]),
            CommandRecord::Command(cmd::MADCTL, vec![0x08]),
            CommandRecord::Command(cmd::INVON, vec![]),
            CommandRecord::Command(0xB2, vec![0x0C, 0x0C, 0x00, 0x33, 0x33]),
            CommandRecord::Command(0xBB, vec![0x35]),
            CommandRecord::Command(cmd::NORON, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
        ]
    );

    // An error from the setup hook stops before DISPON and maps cleanly to Status.
    bus.clear_log();
    let err = panel
        .init_with_setup(&mut delay, true, |_| Err(ErrorKind::Timeout))
        .unwrap_err();
    assert_eq!(err, Status::TIMED_OUT);
    assert!(
        !bus.records()
            .iter()
            .any(|r| matches!(r, CommandRecord::Command(cmd::DISPON, _)))
    );
}

#[test]
fn rotations_and_offsets_cover_symmetric_and_asymmetric_panels() {
    // Symmetric 172x320 panel inside 240x320 GRAM (x_offset=34, y_offset=0).
    let base = PanelConfig::new(172, 320).with_offset(34, 0);
    assert_eq!(base.with_rotation(Rotation::Deg0).active_size(), (172, 320));
    assert_eq!(base.with_rotation(Rotation::Deg0).active_offsets(), (34, 0));
    assert_eq!(base.with_rotation(Rotation::Deg0).madctl(), 0x00);

    assert_eq!(
        base.with_rotation(Rotation::Deg90).active_size(),
        (320, 172)
    );
    assert_eq!(
        base.with_rotation(Rotation::Deg90).active_offsets(),
        (0, 34)
    );
    assert_eq!(base.with_rotation(Rotation::Deg90).madctl(), 0x60);

    assert_eq!(
        base.with_rotation(Rotation::Deg180).active_size(),
        (172, 320)
    );
    assert_eq!(
        base.with_rotation(Rotation::Deg180).active_offsets(),
        (34, 0)
    );
    assert_eq!(base.with_rotation(Rotation::Deg180).madctl(), 0xC0);

    assert_eq!(
        base.with_rotation(Rotation::Deg270).active_size(),
        (320, 172)
    );
    assert_eq!(
        base.with_rotation(Rotation::Deg270).active_offsets(),
        (0, 34)
    );
    assert_eq!(base.with_rotation(Rotation::Deg270).madctl(), 0xA0);

    // Asymmetric 240x240 panel inside 240x320 GRAM (top-aligned: y_offset=0, bottom gap=80).
    let square = PanelConfig::new(240, 240);
    assert_eq!(
        square.with_rotation(Rotation::Deg0).active_offsets(),
        (0, 0)
    );
    assert_eq!(
        square.with_rotation(Rotation::Deg90).active_offsets(),
        (0, 0)
    );
    assert_eq!(
        square.with_rotation(Rotation::Deg180).active_offsets(),
        (0, 80)
    );
    assert_eq!(
        square.with_rotation(Rotation::Deg270).active_offsets(),
        (80, 0)
    );

    // Mirror X flips MX bit cleanly.
    assert_eq!(base.with_mirror(true, false).madctl(), 0x40);
}

#[test]
fn set_window_and_streaming_write_pixels_enforce_bounds() {
    let bus = MockCommandBus::new();
    let cfg = PanelConfig::new(172, 320).with_offset(34, 0);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();

    // Writing before any window is open is refused.
    assert_eq!(
        panel.write_pixels(&[0xf8, 0x00]),
        Err(Status::INVALID_ARGUMENT)
    );
    // Out-of-bounds, empty, and overflowing windows are refused before touching the bus.
    assert_eq!(
        panel.set_window(Window::new(0, 0, 173, 1)),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        panel.set_window(Window::new(0, 0, 0, 1)),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        panel.set_window(Window::new(u16::MAX, 0, 2, 1)),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.records().is_empty());

    // Valid 2x2 window at (10, 20) -> CASET [44..=45], RASET [20..=21].
    panel.set_window(Window::new(10, 20, 2, 2)).unwrap();
    // Odd byte count is refused.
    assert_eq!(panel.write_pixels(&[0xaa]), Err(Status::INVALID_ARGUMENT));
    // Stream two rows of 2 pixels (4 bytes each).
    panel.write_pixels(&[0xf8, 0x00, 0x07, 0xe0]).unwrap();
    panel.write_pixels(&[0x00, 0x1f, 0xff, 0xff]).unwrap();
    // Writing past the end of the window is refused.
    assert_eq!(
        panel.write_pixels(&[0x00, 0x00]),
        Err(Status::INVALID_ARGUMENT)
    );

    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::CASET, vec![0x00, 44, 0x00, 45]),
            CommandRecord::Command(cmd::RASET, vec![0x00, 20, 0x00, 21]),
            CommandRecord::Command(cmd::RAMWR, vec![]),
            CommandRecord::Data(vec![0xf8, 0x00, 0x07, 0xe0]),
            CommandRecord::Data(vec![0x00, 0x1f, 0xff, 0xff]),
        ]
    );
}

#[test]
fn fill_color_and_bus_errors_behave_cleanly() {
    let bus = MockCommandBus::new();
    let cfg = PanelConfig::new(172, 320).with_offset(34, 0);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();

    // Fill 300 pixels (100x3 = 600 bytes -> 512-byte chunk + 88-byte tail).
    panel
        .fill_color(Window::new(0, 0, 100, 3), [0xf8, 0x00])
        .unwrap();
    let records = bus.records();
    assert_eq!(records.len(), 5);
    assert_eq!(records[3], CommandRecord::Data([0xf8, 0x00].repeat(256)));
    assert_eq!(records[4], CommandRecord::Data([0xf8, 0x00].repeat(44)));

    // Caller-supplied scratch buffer: rejects len < 2, rounds odd len down to even pixel bytes.
    bus.clear_log();
    let mut tiny = [0u8; 1];
    assert_eq!(
        panel.fill_color_with_buf(Window::new(0, 0, 4, 1), [0x07, 0xe0], &mut tiny),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.records().is_empty());

    let mut odd_scratch = [0u8; 7]; // usable = 6 bytes (3 pixels)
    panel
        .fill_color_with_buf(Window::new(0, 0, 5, 1), [0x07, 0xe0], &mut odd_scratch)
        .unwrap();
    let records = bus.records();
    assert_eq!(records.len(), 5);
    assert_eq!(records[3], CommandRecord::Data([0x07, 0xe0].repeat(3)));
    assert_eq!(records[4], CommandRecord::Data([0x07, 0xe0].repeat(2)));

    // A bus failure propagates as Status and invalidates the active window so the caller must
    // re-establish it instead of writing misaligned pixels.
    panel.set_window(Window::new(0, 0, 4, 1)).unwrap();
    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(panel.write_pixels(&[0x12, 0x34]), Err(Status::TIMED_OUT));
    assert_eq!(
        panel.write_pixels(&[0x12, 0x34]),
        Err(Status::INVALID_ARGUMENT)
    );

    // Recovery: a subsequent set_window + write_pixels succeeds (never gives up).
    panel.set_window(Window::new(0, 0, 1, 1)).unwrap();
    panel.write_pixels(&[0x12, 0x34]).unwrap();
}

#[test]
fn steady_state_window_and_pixel_writes_allocate_nothing() {
    let bus = MockCommandBus::new();
    bus.set_logging(false);
    let cfg = PanelConfig::new(172, 320).with_offset(34, 0);
    let mut panel = St7789::new(bus, cfg).unwrap();
    let row = [0x12u8; 172 * 2];

    // Warm up once before counting.
    panel.set_window(Window::full(172, 320)).unwrap();
    panel.write_pixels(&row).unwrap();

    let ((), count) = allocations(|| {
        panel.set_window(Window::full(172, 320)).unwrap();
        for _ in 0..320 {
            panel.write_pixels(&row).unwrap();
        }
        panel
            .fill_color(Window::new(0, 0, 172, 16), [0xf8, 0x00])
            .unwrap();
        let fb = [0x34u8; 172 * 2 * 16];
        panel
            .blit_window_strided(Window::new(10, 2, 40, 8), &fb, 172 * 2)
            .unwrap();
    });
    assert_eq!(count, 0, "steady-state ST7789 frame writes allocated");
}

#[test]
fn blit_window_strided_streams_only_dirty_rows_and_validates_bounds() {
    let bus = MockCommandBus::new();
    let cfg = PanelConfig::new(8, 6);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();

    // 8x6 RGB565BE framebuffer where pixel (x, y) = [y, x].
    let stride = 8 * 2;
    let mut fb = vec![0u8; stride * 6];
    for y in 0..6u8 {
        for x in 0..8u8 {
            let off = usize::from(y) * stride + usize::from(x) * 2;
            fb[off] = y;
            fb[off + 1] = x;
        }
    }

    // Sub-rect (x=2, y=1, w=3, h=2) streams 2 exact 6-byte row slices.
    panel
        .blit_window_strided(Window::new(2, 1, 3, 2), &fb, stride)
        .unwrap();
    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::CASET, vec![0x00, 0x02, 0x00, 0x04]),
            CommandRecord::Command(cmd::RASET, vec![0x00, 0x01, 0x00, 0x02]),
            CommandRecord::Command(cmd::RAMWR, vec![]),
            CommandRecord::Data(vec![1, 2, 1, 3, 1, 4]),
            CommandRecord::Data(vec![2, 2, 2, 3, 2, 4]),
        ]
    );
    bus.clear_log();

    // Full-width contiguous band (x=0, y=2, w=8, h=2) streams in a single Data transfer.
    panel
        .blit_window_strided(Window::new(0, 2, 8, 2), &fb, stride)
        .unwrap();
    let records = bus.records();
    assert_eq!(records.len(), 4);
    assert_eq!(
        records[3],
        CommandRecord::Data(fb[2 * stride..4 * stride].to_vec())
    );
    bus.clear_log();

    // Invalid stride (odd, too small) or short framebuffer rejected BEFORE touching the bus.
    assert_eq!(
        panel.blit_window_strided(Window::new(2, 1, 3, 2), &fb, stride - 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        panel.blit_window_strided(Window::new(2, 1, 3, 2), &fb, 8),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        panel.blit_window_strided(Window::new(2, 1, 3, 2), &fb[..stride * 2], stride),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        panel.blit_window_strided(Window::new(2, 1, 3, 2), &fb, usize::MAX),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.records().is_empty());
}
