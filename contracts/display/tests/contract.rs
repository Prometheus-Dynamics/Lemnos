use lemnos_contract_display::{Display, DisplayInfo, PixelFormat, Window};
use lemnos_core::{
    Bound, Caller, Contract, Decode, Encode, LOCAL_ARGS, REPLY_INLINE, Reader, Reply, Result,
    Status, Writer,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const INFO: lemnos_core::ContractInfo = <dyn Display as Contract>::INFO;

struct Direct<T> {
    driver: T,
    args: [u8; LOCAL_ARGS],
}

impl<T: Display> Caller for Direct<T> {
    fn args(&mut self) -> &mut [u8] {
        &mut self.args
    }

    fn call(&mut self, method: u16, args_len: usize, reply: &mut [u8]) -> Result<usize> {
        let mut writer = Reply::new(reply);
        let status = self
            .driver
            .__serve(method, &self.args[..args_len], &mut writer);
        if status.is_ok() {
            Ok(writer.len())
        } else {
            Err(status)
        }
    }
}

fn round_trip<T: Encode + for<'a> Decode<'a> + PartialEq + core::fmt::Debug>(value: T) {
    let mut buffer = [0u8; REPLY_INLINE];
    let mut writer = Writer::new(&mut buffer);
    value.encode(&mut writer).unwrap();
    let used = writer.len();
    let mut reader = Reader::new(&buffer[..used]);
    assert_eq!(T::decode(&mut reader), Ok(value));
    assert_eq!(reader.remaining(), 0);
    for short in 0..used {
        assert_eq!(
            T::decode(&mut Reader::new(&buffer[..short])).err(),
            Some(Status::INVALID_ARGUMENT)
        );
    }
}

#[test]
fn tag_and_method_numbers_are_stable() {
    assert_eq!(INFO.tag.as_str(), "display/1");
    let ids: Vec<_> = INFO.methods.iter().map(|m| (m.name, m.id)).collect();
    assert_eq!(ids, [("info", 1), ("set_window", 2), ("write_pixels", 3)]);
}

#[test]
fn types_round_trip_and_refuse_unknown_format() {
    for fmt in [
        PixelFormat::Rgb565Be,
        PixelFormat::Rgb565Le,
        PixelFormat::Rgb888,
    ] {
        round_trip(fmt);
        round_trip(DisplayInfo {
            width: 172,
            height: 320,
            format: fmt,
        });
    }
    round_trip(Window::new(10, 20, 100, 50));

    let bad = [99u8];
    assert_eq!(
        PixelFormat::decode(&mut Reader::new(&bad)),
        Err(Status::INVALID_ARGUMENT)
    );
}

#[test]
fn window_checks_bounds_and_overflow() {
    assert!(Window::full(172, 320).fits_in(172, 320));
    assert_eq!(Window::full(172, 320).end_inclusive(), Some((171, 319)));
    assert_eq!(
        Window::full(172, 320).checked_pixel_bytes(PixelFormat::Rgb565Be),
        Some(172 * 320 * 2)
    );
    assert_eq!(
        DisplayInfo {
            width: 320,
            height: 240,
            format: PixelFormat::Rgb888,
        }
        .checked_frame_bytes(),
        Some(320 * 240 * 3)
    );

    assert!(!Window::new(0, 0, 0, 10).fits_in(172, 320));
    assert!(!Window::new(0, 0, 10, 0).fits_in(172, 320));
    assert_eq!(Window::new(0, 0, 0, 10).end_inclusive(), None);

    // Overflow in x + width or y + height must be rejected without wrapping.
    assert!(!Window::new(u16::MAX, 0, 2, 1).fits_in(u16::MAX, u16::MAX));
    assert!(!Window::new(0, u16::MAX, 1, 2).fits_in(u16::MAX, u16::MAX));
    assert_eq!(Window::new(u16::MAX, 0, 2, 1).end_inclusive(), None);
    assert!(!Window::new(170, 0, 3, 1).fits_in(172, 320));
}

struct MockDisplay {
    info: DisplayInfo,
    remaining: usize,
    written: usize,
}

impl Display for MockDisplay {
    fn info(&mut self) -> Result<DisplayInfo> {
        Ok(self.info)
    }

    fn set_window(&mut self, window: Window) -> Result<()> {
        if !window.fits_in(self.info.width, self.info.height) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.remaining = window
            .checked_pixel_bytes(self.info.format)
            .ok_or(Status::INVALID_ARGUMENT)?;
        Ok(())
    }

    fn write_pixels(&mut self, pixels: &[u8]) -> Result<()> {
        let bpp = self.info.format.bytes_per_pixel();
        if !pixels.len().is_multiple_of(bpp) || pixels.len() > self.remaining {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.remaining -= pixels.len();
        self.written += pixels.len();
        Ok(())
    }
}

#[test]
fn bound_calls_work_without_allocating() {
    let mut display = Bound::new(Direct {
        driver: MockDisplay {
            info: DisplayInfo {
                width: 172,
                height: 320,
                format: PixelFormat::Rgb565Be,
            },
            remaining: 0,
            written: 0,
        },
        args: [0; LOCAL_ARGS],
    });

    // Warm up and verify behavior.
    let info = display.info().unwrap();
    assert_eq!(info.width, 172);
    assert_eq!(info.height, 320);
    assert_eq!(info.format, PixelFormat::Rgb565Be);
    assert_eq!(
        display.set_window(Window::new(0, 0, 0, 1)),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        display.write_pixels(&[0xaa, 0xbb]),
        Err(Status::INVALID_ARGUMENT)
    );

    let chunk = [0xf8u8, 0x00, 0x07, 0xe0, 0x00, 0x1f, 0xff, 0xff];
    let ((), count) = allocations(|| {
        for _ in 0..100 {
            let _ = display.info().unwrap();
            display.set_window(Window::new(0, 0, 4, 2)).unwrap();
            display.write_pixels(&chunk).unwrap();
            display.write_pixels(&chunk).unwrap();
        }
    });
    assert_eq!(count, 0, "steady-state Display contract calls allocated");
}
