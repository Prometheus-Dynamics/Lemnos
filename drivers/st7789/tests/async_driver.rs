#![cfg(feature = "async")]

use lemnos_driver_st7789::{
    ColorOrder, DisplayInfo, PanelConfig, PixelFormat, Rotation, St7789, Status, Window, cmd,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{CommandRecord, MockCommandBus, MockDelay, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn async_init_and_streaming_pixels_suspend_across_awaits() {
    let bus = MockCommandBus::new().with_pending_polls(2);
    let cfg = PanelConfig::new(172, 320)
        .with_offset(34, 0)
        .with_color_order(ColorOrder::Bgr)
        .with_invert(true)
        .with_rotation(Rotation::Deg90);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    block_on(panel.init_async(&mut delay)).unwrap();
    assert_eq!(delay.total_ns, (150 + 120 + 10 + 10) * 1_000_000);
    assert_eq!(
        panel.display_info(),
        DisplayInfo {
            width: 320,
            height: 172,
            format: PixelFormat::Rgb565Be,
        }
    );

    bus.clear_log();
    let row_a = [0xf8u8, 0x00, 0x07, 0xe0];
    let row_b = [0x00u8, 0x1f, 0xff, 0xff];
    block_on(async {
        panel.set_window_async(Window::new(0, 0, 2, 2)).await?;
        panel.write_pixels_async(&row_a).await?;
        panel.write_pixels_async(&row_b).await
    })
    .unwrap();

    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::CASET, vec![0x00, 0, 0x00, 1]),
            CommandRecord::Command(cmd::RASET, vec![0x00, 34, 0x00, 35]),
            CommandRecord::Command(cmd::RAMWR, vec![]),
            CommandRecord::Data(row_a.to_vec()),
            CommandRecord::Data(row_b.to_vec()),
        ]
    );

    // Overrunning the window or encountering a bus error invalidates remaining bytes cleanly.
    assert_eq!(
        block_on(panel.write_pixels_async(&[0xaa, 0xbb])),
        Err(Status::INVALID_ARGUMENT)
    );
    block_on(panel.set_window_async(Window::new(0, 0, 2, 1))).unwrap();
    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(
        block_on(panel.write_pixels_async(&[0x12, 0x34])),
        Err(Status::TIMED_OUT)
    );
    assert_eq!(
        block_on(panel.write_pixels_async(&[0x12, 0x34])),
        Err(Status::INVALID_ARGUMENT)
    );
}

#[test]
fn async_steady_state_frame_writes_allocate_nothing() {
    let bus = MockCommandBus::new().with_pending_polls(1);
    bus.set_logging(false);
    let cfg = PanelConfig::new(172, 320).with_offset(34, 0);
    let mut panel = St7789::new(bus, cfg).unwrap();
    let row = [0x12u8; 172 * 2];
    let mut scratch = [0u8; 256];

    block_on(async {
        panel
            .set_window_async(Window::full(172, 320))
            .await
            .unwrap();
        panel.write_pixels_async(&row).await.unwrap();
    });

    let ((), count) = allocations(|| {
        block_on(async {
            panel
                .set_window_async(Window::full(172, 320))
                .await
                .unwrap();
            for _ in 0..320 {
                panel.write_pixels_async(&row).await.unwrap();
            }
            panel
                .fill_color_with_buf_async(Window::new(0, 0, 172, 8), [0xf8, 0x00], &mut scratch)
                .await
                .unwrap();
            let fb = [0x34u8; 172 * 2 * 8];
            panel
                .blit_window_strided_async(Window::new(8, 1, 32, 4), &fb, 172 * 2)
                .await
                .unwrap();
        });
    });
    assert_eq!(count, 0, "async steady-state ST7789 frame writes allocated");
}

#[test]
fn async_blit_window_strided_streams_dirty_rows() {
    let bus = MockCommandBus::new().with_pending_polls(1);
    let mut panel = St7789::new(bus.clone(), PanelConfig::new(6, 4)).unwrap();
    let stride = 6 * 2;
    let mut fb = vec![0u8; stride * 4];
    for y in 0..4u8 {
        for x in 0..6u8 {
            let off = usize::from(y) * stride + usize::from(x) * 2;
            fb[off] = y;
            fb[off + 1] = x;
        }
    }

    block_on(panel.blit_window_strided_async(Window::new(1, 1, 2, 2), &fb, stride)).unwrap();
    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::CASET, vec![0x00, 0x01, 0x00, 0x02]),
            CommandRecord::Command(cmd::RASET, vec![0x00, 0x01, 0x00, 0x02]),
            CommandRecord::Command(cmd::RAMWR, vec![]),
            CommandRecord::Data(vec![1, 1, 1, 2]),
            CommandRecord::Data(vec![2, 1, 2, 2]),
        ]
    );
}

#[test]
fn async_init_with_setup_skips_swreset_and_injects_regs_before_dispon() {
    use lemnos_hal::AsyncCommandBus;

    let bus = MockCommandBus::new().with_pending_polls(1);
    let cfg = PanelConfig::new(172, 320)
        .with_offset(34, 0)
        .with_invert(true);
    let mut panel = St7789::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    block_on(panel.init_with_setup_async(&mut delay, true, async |bus| {
        bus.write_command(0xB7, &[0x35]).await?;
        bus.write_command(0xC0, &[0x2C]).await
    }))
    .unwrap();

    assert_eq!(delay.total_ns, (120 + 10 + 10) * 1_000_000);
    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::COLMOD, vec![0x55]),
            CommandRecord::Command(cmd::MADCTL, vec![0x00]),
            CommandRecord::Command(cmd::INVON, vec![]),
            CommandRecord::Command(0xB7, vec![0x35]),
            CommandRecord::Command(0xC0, vec![0x2C]),
            CommandRecord::Command(cmd::NORON, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
        ]
    );
}
