#![cfg(feature = "async")]

use lemnos_driver_es8311::{
    AsyncAudioCodec, CHIP_ID, ClockConfig, CodecConfig, DEFAULT_ADDRESS, Es8311, PowerState,
    Status, VOLUME_0DB, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_codec() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CHIP_ID1),
            &[0x83, 0x11, 0x01],
        )
        .with_pending_polls(1)
}

#[test]
fn async_init_and_controls_match_sync() {
    let bus = mock_codec();
    let mut codec = Es8311::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let cfg = CodecConfig::i2s_16bit(ClockConfig::from_mclk(12_288_000, 48_000).unwrap());

    block_on(async {
        assert_eq!(codec.chip_id_async().await.unwrap(), CHIP_ID);
        assert_eq!(codec.chip_version_async().await.unwrap(), 0x01);
        codec.init_async(cfg, &mut delay).await.unwrap();
        assert_eq!(codec.dac_volume_raw_async().await.unwrap(), VOLUME_0DB);

        codec.configure_mic_async(false, 6).await.unwrap();
        codec.set_dac_volume_raw_async(0xA0).await.unwrap();
        assert_eq!(codec.dac_volume_raw_async().await.unwrap(), 0xA0);
        codec.set_dac_mute_async(true).await.unwrap();
        codec.set_adc_volume_raw_async(0xB0).await.unwrap();
        assert_eq!(codec.adc_volume_raw_async().await.unwrap(), 0xB0);
        codec.set_adc_mute_async(true).await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(codec.dac_volume_raw_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 20_000_000);
}

#[test]
fn async_steady_state_volume_and_mute_allocate_nothing() {
    let bus = mock_codec();
    let mut codec = Es8311::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let cfg = CodecConfig::i2s_16bit(ClockConfig::from_mclk(12_288_000, 48_000).unwrap());
    block_on(codec.init_async(cfg, &mut delay)).unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            codec.set_dac_volume_raw_async(0xB8).await.unwrap();
            assert_eq!(codec.dac_volume_raw_async().await.unwrap(), 0xB8);
            codec.set_dac_mute_async(true).await.unwrap();
            codec.set_dac_mute_async(false).await.unwrap();
            codec.set_adc_mute_async(true).await.unwrap();
            codec.set_adc_mute_async(false).await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn async_audio_codec_contract_polymorphic_and_zero_alloc() {
    async fn drive_async<C: AsyncAudioCodec>(codec: &mut C) {
        assert_eq!(
            codec.set_playback_volume_db_x10_async(-100).await.unwrap(),
            -100
        );
        assert_eq!(codec.playback_volume_db_x10_async().await.unwrap(), -100);
        codec.set_playback_mute_async(true).await.unwrap();
        codec.set_playback_mute_async(false).await.unwrap();
        assert_eq!(
            codec.set_capture_volume_db_x10_async(-30).await.unwrap(),
            -30
        );
        assert_eq!(codec.capture_volume_db_x10_async().await.unwrap(), -30);
        codec.set_capture_mute_async(true).await.unwrap();
        codec.set_capture_mute_async(false).await.unwrap();
        assert_eq!(
            codec.set_sample_rate_hz_async(16_000).await.unwrap(),
            16_000
        );
        codec
            .set_power_state_async(PowerState::Standby)
            .await
            .unwrap();
        codec.set_power_state_async(PowerState::On).await.unwrap();
    }

    let bus = mock_codec();
    let mut codec = Es8311::with_default_address(bus.clone()).with_mclk_hz(12_288_000);
    let mut delay = MockDelay::new();
    let cfg = CodecConfig::i2s_16bit(ClockConfig::from_mclk(12_288_000, 48_000).unwrap());
    block_on(codec.init_async(cfg, &mut delay)).unwrap();
    block_on(drive_async(&mut codec));
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(drive_async(&mut codec));
    });
    assert_eq!(allocs, 0, "polymorphic AsyncAudioCodec path allocated");
}
