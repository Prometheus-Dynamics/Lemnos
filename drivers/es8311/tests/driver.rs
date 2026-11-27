use lemnos_driver_es8311::{
    ADDR_HIGH, AudioCodec, CHIP_ID, ClockConfig, ClockDividers, CodecConfig, DEFAULT_ADDRESS,
    Es8311, I2sFormat, PowerState, Status, VOLUME_0DB, VOLUME_MAX_DB_X10, VOLUME_MIN_DB_X10,
    WordLength, db_x10_to_volume_raw, reg, volume_raw_to_db_x10,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_codec(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::CHIP_ID1), &[0x83, 0x11, 0x00])
}

#[test]
fn validates_addresses_and_probes_chip_id_without_writing() {
    let bus = MockI2c::new();
    assert_eq!(
        Es8311::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Es8311::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Es8311::new(bus, ADDR_HIGH).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID1), &[0x12, 0x34]);
    let mut codec = Es8311::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    let cfg = CodecConfig::i2s_16bit(ClockConfig::from_mclk(12_288_000, 48_000).unwrap());

    assert_eq!(codec.chip_id(), Ok(0x1234));
    assert_eq!(codec.probe(), Err(Status::NO_DEVICE));
    assert_eq!(codec.init(cfg, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, u16::from(reg::RESET)), 0);
}

#[test]
fn init_programs_reset_clocks_i2s_power_volume_and_mute() {
    let bus = mock_codec(DEFAULT_ADDRESS);
    let clock = ClockConfig::from_mclk(12_288_000, 48_000).unwrap();
    let cfg = CodecConfig::i2s_16bit(clock);
    let mut codec = Es8311::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    assert_eq!(codec.chip_id(), Ok(CHIP_ID));
    assert_eq!(codec.chip_version(), Ok(0x00));
    codec.init(cfg, &mut delay).unwrap();

    // Soft reset waited 20 ms and left CSM_ON (0x80) in slave mode.
    assert_eq!(delay.total_ns, 20 * 1_000_000);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET)), 0x80);
    // Clocks enabled from MCLK pin (0x3F), 12.288 MHz / 48 kHz -> pre_div=1, pre_multi=0, lrck=0x00FF, bclk_div=4->3.
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_01)),
        0x3F
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_02)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_03)),
        0x10
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_04)),
        0x10
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_05)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_06)),
        0x03
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_07)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_08)),
        0xFF
    );
    // 16-bit I2S: (3 << 2) | 0 = 0x0C on both SDP_IN and SDP_OUT.
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::SDP_IN)), 0x0C);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::SDP_OUT)), 0x0C);
    // Analog/DAC/HP power-up regs.
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_0D)),
        0x01
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_0E)),
        0x02
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_12)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_13)),
        0x10
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ADC_1C)), 0x6A);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::DAC_37)), 0x08);
    // Volumes and mute.
    assert_eq!(codec.dac_volume_raw(), Ok(VOLUME_0DB));
    assert_eq!(codec.adc_volume_raw(), Ok(VOLUME_0DB));
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DAC_31)) & 0x60,
        0x00
    );
}

#[test]
fn volume_mute_mic_i2s_and_error_recovery_work_cleanly() {
    let bus = mock_codec(DEFAULT_ADDRESS);
    let mut codec = Es8311::with_default_address(bus.clone());

    codec.set_dac_mute(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DAC_31)) & 0x60,
        0x60
    );
    codec.set_dac_mute(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DAC_31)) & 0x60,
        0x00
    );

    codec.set_dac_volume_raw(0xA0).unwrap();
    assert_eq!(codec.dac_volume_raw(), Ok(0xA0));
    codec.set_adc_volume_raw(0xC8).unwrap();
    assert_eq!(codec.adc_volume_raw(), Ok(0xC8));

    codec
        .configure_i2s(
            I2sFormat::LeftJustified,
            WordLength::Bits24,
            WordLength::Bits32,
            true,
        )
        .unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET)) & 0x40,
        0x40
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::SDP_IN)), 0x01);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SDP_OUT)),
        (4 << 2) | 0x01
    );

    codec.set_adc_mute(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SDP_OUT)) & 0x40,
        0x40
    );
    codec.set_adc_mute(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SDP_OUT)) & 0x40,
        0x00
    );

    // SCLK-derived clock lookup (48 kHz * 16 * 2 = 1.536 MHz) and invalid divider rejection.
    let sclk_cfg = ClockConfig::from_sclk(48_000, WordLength::Bits16).unwrap();
    assert!(!sclk_cfg.mclk_from_mclk_pin);
    codec.configure_clocks(sclk_cfg).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_01)) & 0x80,
        0x80
    );

    let bad_clock = ClockConfig {
        dividers: ClockDividers {
            pre_div: 0,
            ..sclk_cfg.dividers
        },
        ..sclk_cfg
    };
    assert_eq!(
        codec.configure_clocks(bad_clock),
        Err(Status::INVALID_ARGUMENT)
    );

    // Mic config bounds.
    assert_eq!(
        codec.configure_mic(false, 16),
        Err(Status::INVALID_ARGUMENT)
    );
    codec.configure_mic(false, 0x0A).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_14)),
        0x1A
    );
    codec.configure_mic(true, 0x0A).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_14)),
        0x5A
    );

    // Bus error propagation and recovery.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(codec.set_dac_volume_raw(0x80), Err(Status::IO));
    assert!(codec.set_dac_volume_raw(0x80).is_ok());
}

#[test]
fn steady_state_volume_and_mute_allocate_nothing() {
    let bus = mock_codec(DEFAULT_ADDRESS);
    bus.set_logging(false);
    let mut codec = Es8311::with_default_address(bus);
    let mut delay = MockDelay::new();
    let cfg = CodecConfig::i2s_16bit(ClockConfig::from_mclk(12_288_000, 48_000).unwrap());
    codec.init(cfg, &mut delay).unwrap();

    // Warm up mock BTreeMap slots once before counting.
    codec.set_dac_volume_raw(0xB0).unwrap();
    codec.set_dac_mute(true).unwrap();
    codec.set_adc_volume_raw(0xB0).unwrap();
    codec.set_adc_mute(true).unwrap();

    let ((), count) = allocations(|| {
        for v in 0..100u8 {
            codec.set_dac_volume_raw(v).unwrap();
            codec.set_dac_mute(v % 2 == 0).unwrap();
            codec.set_adc_volume_raw(v).unwrap();
            codec.set_adc_mute(v % 2 == 1).unwrap();
        }
    });
    assert_eq!(count, 0, "steady-state ES8311 control writes allocated");
}

#[test]
fn volume_db_conversion_clamps_and_rounds_to_half_db_steps() {
    assert_eq!(db_x10_to_volume_raw(VOLUME_MIN_DB_X10), 0x00);
    assert_eq!(db_x10_to_volume_raw(-2000), 0x00);
    assert_eq!(db_x10_to_volume_raw(0), VOLUME_0DB);
    assert_eq!(db_x10_to_volume_raw(3), VOLUME_0DB + 1);
    assert_eq!(db_x10_to_volume_raw(-3), VOLUME_0DB - 1);
    assert_eq!(db_x10_to_volume_raw(VOLUME_MAX_DB_X10), 0xFF);
    assert_eq!(db_x10_to_volume_raw(1000), 0xFF);

    for raw in 0..=255u8 {
        let db = volume_raw_to_db_x10(raw);
        assert_eq!(db_x10_to_volume_raw(db), raw);
    }
}

#[test]
fn audio_codec_contract_polymorphic_controls_and_zero_alloc() {
    fn drive_codec<C: AudioCodec>(codec: &mut C) {
        assert_eq!(codec.set_playback_volume_db_x10(-120).unwrap(), -120);
        assert_eq!(codec.playback_volume_db_x10().unwrap(), -120);
        assert_eq!(codec.set_playback_volume_db_x10(3).unwrap(), 5);
        codec.set_playback_mute(true).unwrap();
        codec.set_playback_mute(false).unwrap();
        assert_eq!(codec.set_capture_volume_db_x10(-60).unwrap(), -60);
        assert_eq!(codec.capture_volume_db_x10().unwrap(), -60);
        codec.set_capture_mute(true).unwrap();
        codec.set_capture_mute(false).unwrap();
        assert_eq!(codec.set_sample_rate_hz(16_000).unwrap(), 16_000);
        assert_eq!(codec.set_sample_rate_hz(48_000).unwrap(), 48_000);
        codec.set_power_state(PowerState::Standby).unwrap();
        codec.set_power_state(PowerState::On).unwrap();
    }

    let bus = mock_codec(DEFAULT_ADDRESS);
    let mut codec = Es8311::with_default_address(bus.clone()).with_mclk_hz(12_288_000);
    assert_eq!(codec.mclk_hz(), Some(12_288_000));
    let mut delay = MockDelay::new();
    let cfg = CodecConfig::i2s_16bit(ClockConfig::from_mclk(12_288_000, 48_000).unwrap());
    codec.init(cfg, &mut delay).unwrap();

    // Fixed 12.288 MHz MCLK supports 16 kHz (pre_div=3) and 48 kHz (pre_div=1), rejects 0 and 44.1 kHz.
    assert_eq!(
        AudioCodec::set_sample_rate_hz(&mut codec, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        AudioCodec::set_sample_rate_hz(&mut codec, 44_100),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        AudioCodec::set_sample_rate_hz(&mut codec, 16_000),
        Ok(16_000)
    );
    // pre_div = 3 -> (3 - 1) << 5 = 0x40 in CLK_MANAGER_02.
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_02)),
        0x40
    );

    // Standby powers down DAC/analog/clocks while preserving master/slave & MCLK source bits.
    AudioCodec::set_power_state(&mut codec, PowerState::Standby).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_12)),
        0x02
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_13)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_0D)),
        0xFC
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET)) & 0x80,
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_01)) & 0x3F,
        0x00
    );
    AudioCodec::set_power_state(&mut codec, PowerState::On).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_12)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::SYSTEM_13)),
        0x10
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET)) & 0x80,
        0x80
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CLK_MANAGER_01)) & 0x3F,
        0x3F
    );

    // Clearing fixed MCLK enables 256*Fs mode (supports 44.1 kHz too).
    codec.set_mclk_hz(None);
    assert_eq!(
        AudioCodec::set_sample_rate_hz(&mut codec, 44_100),
        Ok(44_100)
    );

    // Re-set fixed MCLK, warm up mock register map, and prove 0 steady-state allocations via &mut dyn AudioCodec.
    codec.set_mclk_hz(Some(12_288_000));
    drive_codec(&mut codec);
    bus.set_logging(false);

    let ((), count) = allocations(|| {
        let dyn_codec: &mut dyn AudioCodec = &mut codec;
        drive_codec(&mut { dyn_codec });
    });
    assert_eq!(count, 0, "polymorphic AudioCodec control path allocated");
}
