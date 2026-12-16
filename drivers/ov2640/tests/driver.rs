use std::collections::VecDeque;

use lemnos_driver_ov2640::{
    Bank, CameraConfig, DEFAULT_ADDRESS, ExposureMode, FrameSize, MANUFACTURER_ID, Ov2640,
    PID_VALUE, PixelFormat, REG_BANK_SEL, RegVal, Status, VER_REV_B, reg, unpack_exposure,
};
use lemnos_hal::i2c::{Error, ErrorKind, ErrorType, I2c, Operation};
use lemnos_hal::mock::MockDelay;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MockErr(ErrorKind);

impl Error for MockErr {
    fn kind(&self) -> ErrorKind {
        self.0
    }
}

#[derive(Debug)]
struct MockOv2640Bus {
    expected_addr: u8,
    bank: usize,
    banks: [[u8; 256]; 2],
    fail_queue: VecDeque<ErrorKind>,
}

impl MockOv2640Bus {
    fn new(addr: u8) -> Self {
        let mut banks = [[0u8; 256]; 2];
        banks[Bank::Sensor as usize][reg::sensor::PID as usize] = PID_VALUE;
        banks[Bank::Sensor as usize][reg::sensor::VER as usize] = VER_REV_B;
        banks[Bank::Sensor as usize][reg::sensor::MIDH as usize] = 0x7F;
        banks[Bank::Sensor as usize][reg::sensor::MIDL as usize] = 0xA2;
        Self {
            expected_addr: addr,
            bank: 0,
            banks,
            fail_queue: VecDeque::new(),
        }
    }

    fn reg(&self, bank: Bank, addr: u8) -> u8 {
        self.banks[bank as usize][addr as usize]
    }
}

impl ErrorType for MockOv2640Bus {
    type Error = MockErr;
}

impl I2c for MockOv2640Bus {
    fn transaction(
        &mut self,
        address: u8,
        operations: &mut [Operation<'_>],
    ) -> Result<(), MockErr> {
        if let Some(kind) = self.fail_queue.pop_front() {
            return Err(MockErr(kind));
        }
        if address != self.expected_addr {
            return Err(MockErr(ErrorKind::Other));
        }
        let mut active_reg: Option<u8> = None;
        for op in operations {
            match op {
                Operation::Write(bytes) => match bytes.len() {
                    1 => active_reg = Some(bytes[0]),
                    2 => {
                        if bytes[0] == REG_BANK_SEL {
                            self.bank = (bytes[1] & 0x01) as usize;
                        } else {
                            self.banks[self.bank][bytes[0] as usize] = bytes[1];
                        }
                    }
                    other => panic!("unexpected OV2640 SCCB write length: {other}"),
                },
                Operation::Read(buf) => {
                    assert_eq!(buf.len(), 1);
                    let r = active_reg.expect("register must precede read");
                    buf[0] = self.banks[self.bank][r as usize];
                }
            }
        }
        Ok(())
    }
}

#[test]
fn validates_address_probe_and_manufacturer_id() {
    assert_eq!(
        Ov2640::new(MockOv2640Bus::new(0x07), 0x07).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ov2640::new(MockOv2640Bus::new(0x78), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut bad_bus = MockOv2640Bus::new(DEFAULT_ADDRESS);
    bad_bus.banks[Bank::Sensor as usize][reg::sensor::PID as usize] = 0x99;
    let mut bad_cam = Ov2640::with_default_address(bad_bus);
    assert_eq!(bad_cam.probe(), Err(Status::NO_DEVICE));

    let mut cam = Ov2640::with_default_address(MockOv2640Bus::new(DEFAULT_ADDRESS));
    assert_eq!(cam.probe(), Ok(0x2642));
    assert_eq!(cam.manufacturer_id(), Ok(MANUFACTURER_ID));
}

#[test]
fn init_framesizes_formats_exposure_flips_and_test_pattern() {
    let mut cam = Ov2640::with_default_address(MockOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();

    // Reject out-of-range JPEG quality before touching hardware
    assert_eq!(
        cam.init(
            CameraConfig {
                jpeg_quality: 3,
                ..CameraConfig::default()
            },
            &mut delay
        ),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(delay.total_ns, 0);

    // Init UXGA JPEG with manual exposure & flips
    cam.init(
        CameraConfig {
            frame_size: FrameSize::Uxga,
            pixel_format: PixelFormat::Jpeg,
            jpeg_quality: 10,
            exposure: ExposureMode::Manual {
                exposure: 0x05A7,
                gain: 0x24,
            },
            hflip: true,
            vflip: true,
        },
        &mut delay,
    )
    .unwrap();
    assert_eq!(delay.total_ns, 10_000_000);
    assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::ZMOW), 0x90);
    assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::ZMOH), 0x2C);
    assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::ZMHH), 0x05);
    assert_eq!(
        cam.bus().reg(Bank::Dsp, reg::dsp::IMAGE_MODE),
        reg::dsp::IMAGE_MODE_JPEG
    );
    assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::QS), 10);
    assert_eq!(
        cam.bus().reg(Bank::Sensor, reg::sensor::COM8)
            & (reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN),
        0
    );
    assert_eq!(
        unpack_exposure(
            cam.bus().reg(Bank::Sensor, reg::sensor::REG45),
            cam.bus().reg(Bank::Sensor, reg::sensor::AEC),
            cam.bus().reg(Bank::Sensor, reg::sensor::COM1),
        ),
        0x05A7
    );
    assert_eq!(cam.bus().reg(Bank::Sensor, reg::sensor::GAIN), 0x24);
    assert_eq!(
        cam.bus().reg(Bank::Sensor, reg::sensor::REG04),
        reg::sensor::REG04_HFLIP | reg::sensor::REG04_VFLIP
    );

    // Switch through QQVGA, QVGA, VGA, SVGA and Grayscale / RGB565 / YUV422
    for (sz, zmow, zmoh) in [
        (FrameSize::Qqvga, 0x28, 0x1E),
        (FrameSize::Qvga, 0x50, 0x3C),
        (FrameSize::Vga, 0xA0, 0x78),
        (FrameSize::Svga, 0xC8, 0x96),
    ] {
        cam.set_frame_size(sz).unwrap();
        assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::ZMOW), zmow);
        assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::ZMOH), zmoh);
        assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::ZMHH), 0x00);
    }

    cam.set_pixel_format(PixelFormat::Grayscale).unwrap();
    assert_ne!(
        cam.bus().reg(Bank::Dsp, reg::dsp::CTRL2) & reg::dsp::CTRL2_SDE_EN,
        0
    );
    cam.set_pixel_format(PixelFormat::Rgb565).unwrap();
    assert_eq!(
        cam.bus().reg(Bank::Dsp, reg::dsp::CTRL2) & reg::dsp::CTRL2_SDE_EN,
        0
    );
    assert_eq!(
        cam.bus().reg(Bank::Dsp, reg::dsp::IMAGE_MODE),
        reg::dsp::IMAGE_MODE_RGB565
    );

    cam.set_exposure_mode(ExposureMode::Auto).unwrap();
    assert_eq!(
        cam.bus().reg(Bank::Sensor, reg::sensor::COM8)
            & (reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN),
        reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN
    );

    cam.set_test_pattern(true).unwrap();
    assert!(cam.test_pattern_enabled());
    assert_ne!(
        cam.bus().reg(Bank::Sensor, reg::sensor::COM7) & reg::sensor::COM7_COLOR_BAR,
        0
    );
    cam.set_standby(true).unwrap();
    assert_ne!(
        cam.bus().reg(Bank::Sensor, reg::sensor::COM2) & reg::sensor::COM2_STANDBY,
        0
    );
    cam.set_standby(false).unwrap();
    assert_eq!(
        cam.bus().reg(Bank::Sensor, reg::sensor::COM2) & reg::sensor::COM2_STANDBY,
        0
    );

    // Custom bank-switched table replay
    let custom = [
        RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
        RegVal::new(reg::dsp::QS, 20),
    ];
    cam.write_table(&custom).unwrap();
    assert_eq!(cam.bus().reg(Bank::Dsp, reg::dsp::QS), 20);

    // Bus error propagation
    cam.bus_mut()
        .fail_queue
        .push_back(ErrorKind::ArbitrationLoss);
    assert_eq!(cam.set_jpeg_quality(15), Err(Status::BUSY));
    assert!(cam.set_jpeg_quality(15).is_ok());
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let mut cam = Ov2640::with_default_address(MockOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.init(CameraConfig::default(), &mut delay).unwrap();

    let ((), allocs) = allocations(|| {
        assert!(cam.set_frame_size(FrameSize::Vga).is_ok());
        assert!(cam.set_pixel_format(PixelFormat::Jpeg).is_ok());
        assert!(cam.set_jpeg_quality(16).is_ok());
        assert!(
            cam.set_exposure_mode(ExposureMode::Manual {
                exposure: 400,
                gain: 0x10,
            })
            .is_ok()
        );
        assert!(cam.set_flips(true, false).is_ok());
        assert!(cam.set_test_pattern(true).is_ok());
        assert!(cam.set_standby(false).is_ok());
    });
    assert_eq!(allocs, 0);
}

#[test]
fn budget_capped_exposure_enforces_frame_headroom_without_allocating() {
    use lemnos_driver_ov2640::{EXPOSURE_MARGIN, EXPOSURE_MIN};

    let mut cam = Ov2640::with_default_address(MockOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.init(
        CameraConfig {
            frame_size: FrameSize::Vga,
            exposure: ExposureMode::Manual {
                exposure: 200,
                gain: 0x22,
            },
            ..CameraConfig::default()
        },
        &mut delay,
    )
    .unwrap();

    let period_us = cam.frame_period_us();
    assert!(period_us > 33_000);
    let max_us = cam.max_exposure_us(1_000);
    assert!(max_us <= period_us - 1_000);

    let applied = cam.set_budget_capped_exposure_us(100_000, 1_000).unwrap();
    assert!(applied <= FrameSize::Vga.timing().vts - EXPOSURE_MARGIN);
    assert!(FrameSize::Vga.timing().lines_to_exposure_us(applied) <= period_us - 1_000);
    assert_eq!(
        unpack_exposure(
            cam.bus().reg(Bank::Sensor, reg::sensor::REG45),
            cam.bus().reg(Bank::Sensor, reg::sensor::AEC),
            cam.bus().reg(Bank::Sensor, reg::sensor::COM1),
        ),
        applied
    );
    // Preserves existing manual gain.
    assert_eq!(cam.bus().reg(Bank::Sensor, reg::sensor::GAIN), 0x22);

    assert_eq!(
        cam.set_budget_capped_exposure_us(5_000, period_us + 100),
        Ok(EXPOSURE_MIN)
    );

    let ((), allocs) = allocations(|| {
        let _ = cam.set_budget_capped_exposure_us(50_000, 500).unwrap();
    });
    assert_eq!(allocs, 0, "OV2640 set_budget_capped_exposure_us allocated");
}

#[test]
fn generic_budget_capped_exposure_trait_clamps_and_allocates_nothing() {
    use lemnos_driver_ov2640::{BudgetCappedExposure, EXPOSURE_MARGIN};

    fn clamp_ae<C: BudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> (u32, u32, u32) {
        let frame_us = cam.frame_period_us().unwrap();
        let max_us = cam.max_exposure_us(guard_us).unwrap();
        let lines = cam
            .set_budget_capped_exposure_us(desired_us, guard_us)
            .unwrap();
        (frame_us, max_us, lines)
    }

    let mut cam = Ov2640::with_default_address(MockOv2640Bus::new(DEFAULT_ADDRESS));
    let mut delay = MockDelay::new();
    cam.init(CameraConfig::default(), &mut delay).unwrap();
    let vts = cam.config().frame_size.timing().vts;

    let (frame_us, max_us, lines) = clamp_ae(&mut cam, 100_000, 1_000);
    assert!(max_us <= frame_us - 1_000);
    assert!(lines <= u32::from(vts - EXPOSURE_MARGIN));

    let (_, allocs) = allocations(|| {
        let _ = clamp_ae(&mut cam, 100_000, 1_000);
    });
    assert_eq!(allocs, 0);
}
