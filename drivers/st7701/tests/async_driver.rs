#![cfg(feature = "async")]

use lemnos_driver_st7701::{CommandBank, InitCmd, PanelConfig, RgbFormat, St7701, Status, cmd};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{CommandRecord, MockCommandBus, MockDelay, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn async_init_and_controls_match_sync() {
    let bus = MockCommandBus::new().with_pending_polls(1);
    let cfg = PanelConfig {
        format: RgbFormat::Rgb565,
        invert: false,
        madctl: Some(0x00),
        skip_swreset: false,
    };
    let mut panel = St7701::new(bus.clone(), cfg);
    let mut delay = MockDelay::new();
    let bk0 = CommandBank::Bk0.cmd2bkx_params();
    let table = [InitCmd::with_delay(cmd::CMD2BKX_SEL, &bk0, 5)];

    block_on(async {
        panel.init_async(&table, &mut delay).await.unwrap();
        panel.set_display_on_async(false).await.unwrap();
        panel.set_display_on_async(true).await.unwrap();
        panel.set_sleep_async(true, &mut delay).await.unwrap();
        panel.set_all_pixels_async(true).await.unwrap();

        bus.fail_next(ErrorKind::Timeout);
        assert_eq!(
            panel.set_display_on_async(true).await,
            Err(Status::TIMED_OUT)
        );
    });

    assert_eq!(
        bus.records(),
        vec![
            CommandRecord::Command(cmd::SWRESET, vec![]),
            CommandRecord::Command(cmd::CMD2BKX_SEL, bk0.to_vec()),
            CommandRecord::Command(
                cmd::CMD2BKX_SEL,
                CommandBank::Command1.cmd2bkx_params().to_vec()
            ),
            CommandRecord::Command(cmd::COLMOD, vec![0x50]),
            CommandRecord::Command(cmd::MADCTL, vec![0x00]),
            CommandRecord::Command(cmd::INVOFF, vec![]),
            CommandRecord::Command(cmd::SLPOUT, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
            CommandRecord::Command(cmd::DISPOFF, vec![]),
            CommandRecord::Command(cmd::DISPON, vec![]),
            CommandRecord::Command(cmd::SLPIN, vec![]),
            CommandRecord::Command(cmd::ALLPON, vec![]),
        ]
    );
    assert_eq!(delay.total_ns, 385_000_000);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = MockCommandBus::new().with_pending_polls(1);
    bus.set_logging(false);
    let mut panel = St7701::new(bus, PanelConfig::default());
    let mut delay = MockDelay::new();

    let (_, allocs) = allocations(|| {
        block_on(async {
            panel.init_async(&[], &mut delay).await.unwrap();
            panel.set_display_on_async(false).await.unwrap();
            panel.set_display_on_async(true).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
