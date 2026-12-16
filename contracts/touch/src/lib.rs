//! Generic zero-allocation `#![no_std]` touch controller contract for capacitive touch panels.
//!
//! [`TouchController`] (and its opt-in `feature = "async"` [`AsyncTouchController`] twin) lets
//! bare-metal UIs and input loops poll Goodix (`gt911`/`gt9271`), FocalTech (`ft5x06`/`ft6x36`),
//! and other multi-touch controllers polymorphically without heap allocation or per-chip logic.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Maximum simultaneous touch contacts stored inline in [`TouchReport`] (zero allocation).
pub const MAX_TOUCH_POINTS: usize = 10;

/// Contact lifecycle event reported for a [`TouchSample`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TouchEvent {
    /// Finger just touched the panel.
    Down = 0,
    /// Finger just lifted from the panel.
    Up = 1,
    /// Finger is held or moving in contact with the panel.
    Contact = 2,
    /// Controller does not report an explicit lifecycle event for this sample.
    #[default]
    Unknown = 3,
}

/// One decoded touch contact in controller coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchSample {
    /// Hardware tracking identifier (`0..=15`).
    pub id: u8,
    /// Contact lifecycle event (`Down`, `Up`, `Contact`, or `Unknown`).
    pub event: TouchEvent,
    /// X coordinate in controller counts.
    pub x: u16,
    /// Y coordinate in controller counts.
    pub y: u16,
    /// Contact size, area, or weight (`0` when not reported by the controller).
    pub size: u16,
}

/// Fixed-capacity snapshot of up to [`MAX_TOUCH_POINTS`] simultaneous contacts (zero allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchReport {
    count: u8,
    points: [TouchSample; MAX_TOUCH_POINTS],
}

impl TouchReport {
    /// An empty report with zero active contacts.
    pub const fn empty() -> Self {
        Self {
            count: 0,
            points: [TouchSample {
                id: 0,
                event: TouchEvent::Unknown,
                x: 0,
                y: 0,
                size: 0,
            }; MAX_TOUCH_POINTS],
        }
    }

    /// Appends `sample` if capacity remains, returning `false` when full.
    pub const fn push(&mut self, sample: TouchSample) -> bool {
        let idx = self.count as usize;
        if idx >= MAX_TOUCH_POINTS {
            return false;
        }
        self.points[idx] = sample;
        self.count += 1;
        true
    }

    /// Number of valid contacts in this report (`0..=MAX_TOUCH_POINTS`).
    pub const fn len(&self) -> usize {
        self.count as usize
    }

    /// Whether no contacts are active (`len() == 0`).
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Slice of active contacts (`0..=MAX_TOUCH_POINTS`).
    pub fn points(&self) -> &[TouchSample] {
        let len = (self.count as usize).min(MAX_TOUCH_POINTS);
        &self.points[..len]
    }
}

/// Generic zero-allocation synchronous capacitive touch controller trait.
pub trait TouchController {
    /// Maximum simultaneous touch contacts supported by this controller instance (`1..=10`).
    fn max_points(&self) -> usize;

    /// Polls the controller for a fresh touch report.
    ///
    /// Returns `Ok(None)` when the controller has no new scan ready, or `Ok(Some(report))` when
    /// fresh data was read (with `report.is_empty()` indicating all fingers released).
    fn poll_touch(&mut self) -> Result<Option<TouchReport>>;
}

impl<T: TouchController + ?Sized> TouchController for &mut T {
    fn max_points(&self) -> usize {
        (**self).max_points()
    }

    fn poll_touch(&mut self) -> Result<Option<TouchReport>> {
        (**self).poll_touch()
    }
}

/// Async twin of [`TouchController`] for interrupt- or DMA-driven I2C hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncTouchController {
    /// Maximum simultaneous touch contacts supported by this controller instance (`1..=10`).
    fn max_points(&self) -> usize;

    /// Async counterpart to [`TouchController::poll_touch`].
    async fn poll_touch_async(&mut self) -> Result<Option<TouchReport>>;
}

#[cfg(feature = "async")]
impl<T: AsyncTouchController + ?Sized> AsyncTouchController for &mut T {
    fn max_points(&self) -> usize {
        (**self).max_points()
    }

    async fn poll_touch_async(&mut self) -> Result<Option<TouchReport>> {
        (**self).poll_touch_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_enforces_fixed_capacity_without_alloc() {
        let mut r = TouchReport::empty();
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);
        for i in 0..MAX_TOUCH_POINTS {
            assert!(r.push(TouchSample {
                id: i as u8,
                event: TouchEvent::Contact,
                x: i as u16 * 10,
                y: i as u16 * 20,
                size: 16,
            }));
        }
        assert!(!r.push(TouchSample::default()));
        assert_eq!(r.len(), MAX_TOUCH_POINTS);
        assert_eq!(r.points()[9].x, 90);
    }
}
