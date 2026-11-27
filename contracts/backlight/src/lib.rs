//! Generic zero-allocation `#![no_std]` display backlight control contract.
//!
//! [`BacklightControl`] (and its opt-in `feature = "async"` [`AsyncBacklightControl`] twin) lets
//! bare-metal UIs and power managers adjust panel brightness (`0` = off, `255` = full)
//! polymorphically across I2C panel bridge MCUs, LED drivers, and PWM backlight controllers.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Generic zero-allocation synchronous display backlight trait.
pub trait BacklightControl {
    /// Sets backlight brightness (`0` = off, [`max_brightness`](Self::max_brightness) = full).
    fn set_brightness(&mut self, level: u8) -> Result<()>;

    /// Maximum supported brightness level (defaults to `255`).
    fn max_brightness(&self) -> u8 {
        u8::MAX
    }
}

impl<B: BacklightControl + ?Sized> BacklightControl for &mut B {
    fn set_brightness(&mut self, level: u8) -> Result<()> {
        (**self).set_brightness(level)
    }

    fn max_brightness(&self) -> u8 {
        (**self).max_brightness()
    }
}

/// Async twin of [`BacklightControl`] for interrupt- or DMA-driven hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncBacklightControl {
    /// Async counterpart to [`BacklightControl::set_brightness`].
    async fn set_brightness_async(&mut self, level: u8) -> Result<()>;

    /// Maximum supported brightness level (defaults to `255`).
    fn max_brightness(&self) -> u8 {
        u8::MAX
    }
}

#[cfg(feature = "async")]
impl<B: AsyncBacklightControl + ?Sized> AsyncBacklightControl for &mut B {
    async fn set_brightness_async(&mut self, level: u8) -> Result<()> {
        (**self).set_brightness_async(level).await
    }

    fn max_brightness(&self) -> u8 {
        (**self).max_brightness()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyBl(u8);
    impl BacklightControl for DummyBl {
        fn set_brightness(&mut self, level: u8) -> Result<()> {
            self.0 = level;
            Ok(())
        }
    }

    #[test]
    fn default_max_brightness_is_255() {
        let mut bl = DummyBl(0);
        assert_eq!(bl.max_brightness(), 255);
        bl.set_brightness(128).unwrap();
        assert_eq!(bl.0, 128);
    }
}
