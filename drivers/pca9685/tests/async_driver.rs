#![cfg(feature = "async")]

use lemnos_driver_pca9685::{
    AsyncBacklightControl, DEFAULT_ADDRESS, DriverConfig, MAX_DUTY_U12, OutputDrive, Pca9685,
    Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, MockOp, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_async_pca(address: u8) -> MockI2c {
    MockI2c::new()
        .with_target(address, AddressWidth::Bits8)
        .with_registers(
            address,
            u16::from(reg::MODE1),
            &[reg::MODE1_SLEEP | reg::MODE1_ALLCALL],
        )
        .with_pending_polls(1)
}

fn read_channel_regs(bus: &MockI2c, address: u8, ch: u8) -> [u8; 4] {
    let base = u16::from(reg::channel_base_reg(ch));
    [
        bus.register(address, base),
        bus.register(address, base + 1),
        bus.register(address, base + 2),
        bus.register(address, base + 3),
    ]
}

async fn dim_generic_async<B: AsyncBacklightControl>(bl: &mut B) {
    assert_eq!(bl.max_brightness(), 255);
    bl.set_brightness_async(0).await.unwrap();
    bl.set_brightness_async(128).await.unwrap();
    bl.set_brightness_async(255).await.unwrap();
}

#[test]
fn async_init_channels_servo_sleep_wake_and_errors() {
    let bus = mock_async_pca(DEFAULT_ADDRESS);
    let mut dev = Pca9685::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        // Invalid config rejected before touching bus.
        assert_eq!(
            dev.init_async(
                DriverConfig {
                    osc_hz: 0,
                    ..DriverConfig::default()
                },
                &mut delay,
            )
            .await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        // Init at 50 Hz with OpenDrain + invert_outputs.
        dev.init_async(
            DriverConfig {
                freq_hz: 50,
                output_drive: OutputDrive::OpenDrain,
                invert_outputs: true,
                ..DriverConfig::default()
            },
            &mut delay,
        )
        .await
        .unwrap();
        assert_eq!(dev.prescale(), 121);
        assert_eq!(delay.total_ns, 500_000);
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE2)),
            reg::MODE2_INVRT
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::PRE_SCALE)),
            121
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE1)),
            reg::MODE1_RESTART | reg::MODE1_AI | reg::MODE1_ALLCALL
        );

        // Channel operations.
        dev.set_channel_raw_async(0, 0x0010, 0x0400).await.unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 0),
            [0x10, 0x00, 0x00, 0x04]
        );
        dev.set_channel_full_on_async(1).await.unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 1),
            [0x00, 0x10, 0x00, 0x00]
        );
        dev.set_channel_full_off_async(1).await.unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 1),
            [0x00, 0x00, 0x00, 0x10]
        );
        dev.set_channel_duty_u12_async(2, 0).await.unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 2),
            [0x00, 0x00, 0x00, 0x10]
        );
        dev.set_channel_duty_u12_async(2, MAX_DUTY_U12)
            .await
            .unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 2),
            [0x00, 0x10, 0x00, 0x00]
        );
        dev.set_channel_duty_u8_async(2, 128).await.unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 2),
            [0x00, 0x00, 0x08, 0x08]
        );

        // Servo pulse: 1500 us @ 50 Hz -> 307 ticks (0x0133).
        dev.set_channel_servo_us_async(3, 1500).await.unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 3),
            [0x00, 0x00, 0x33, 0x01]
        );

        // Sleep and wake.
        dev.sleep_async().await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE1)),
            reg::MODE1_AI | reg::MODE1_SLEEP | reg::MODE1_ALLCALL
        );
        dev.wake_async(&mut delay).await.unwrap();
        assert_eq!(delay.total_ns, 1_000_000);
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE1)),
            reg::MODE1_RESTART | reg::MODE1_AI | reg::MODE1_ALLCALL
        );

        // all_off single 5-byte write.
        bus.clear_log();
        dev.all_off_async().await.unwrap();
        let xfers = bus.transfers();
        assert_eq!(xfers.len(), 1);
        assert_eq!(
            xfers[0].ops,
            vec![MockOp::Write(vec![
                reg::ALL_LED_ON_L,
                0x00,
                0x00,
                0x00,
                0x10
            ])]
        );

        // Invalid channel/duty rejected without bus traffic.
        bus.clear_log();
        assert_eq!(
            dev.set_channel_duty_u12_async(16, 100).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_channel_duty_u12_async(0, 4096).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.set_prescale_async(2, &mut delay).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert!(bus.transfers().is_empty());

        // Bus error propagation.
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.all_off_async().await, Err(Status::BUSY));
        bus.fail_next(ErrorKind::Nack);
        assert_eq!(
            dev.set_pwm_freq_hz_async(200, &mut delay).await,
            Err(Status::IO)
        );
    });
}

#[test]
fn async_backlight_trait_and_steady_state_allocate_nothing() {
    let bus = mock_async_pca(DEFAULT_ADDRESS);
    let mut dev = Pca9685::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        dev.init_async(
            DriverConfig {
                freq_hz: 50,
                ..DriverConfig::default()
            },
            &mut delay,
        )
        .await
        .unwrap();

        // Normal AsyncBacklightControl on channel 4.
        {
            let mut bl = dev.backlight_channel(4).unwrap();
            dim_generic_async(&mut bl).await;
            assert_eq!(
                read_channel_regs(&bus, DEFAULT_ADDRESS, 4),
                [0x00, 0x10, 0x00, 0x00]
            );
        }

        // Inverted AsyncBacklightControl on channel 5.
        {
            let mut bl = dev.backlight_channel(5).unwrap().with_inverted(true);
            dim_generic_async(&mut bl).await;
            // Final brightness 255 inverted -> 0 -> full OFF.
            assert_eq!(
                read_channel_regs(&bus, DEFAULT_ADDRESS, 5),
                [0x00, 0x00, 0x00, 0x10]
            );
        }

        // Warm up remaining registers touched in the alloc-count closure.
        dev.set_channel_raw_async(0, 0, 500).await.unwrap();
        dev.set_channel_servo_us_async(1, 1500).await.unwrap();
        dev.all_off_async().await.unwrap();
    });

    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            dev.set_pwm_freq_hz_async(50, &mut delay).await.unwrap();
            dev.set_channel_raw_async(0, 10, 500).await.unwrap();
            dev.set_channel_duty_u12_async(0, 2048).await.unwrap();
            dev.set_channel_servo_us_async(1, 1500).await.unwrap();
            dev.sleep_async().await.unwrap();
            dev.wake_async(&mut delay).await.unwrap();
            {
                let mut bl = dev.backlight_channel(4).unwrap();
                dim_generic_async(&mut bl).await;
            }
            {
                let mut bl = dev.backlight_channel(5).unwrap().with_inverted(true);
                dim_generic_async(&mut bl).await;
            }
            dev.all_off_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}
