//! Dirty-rectangle band planning for bounded DMA and pixel-accelerator transfers.
//!
//! Splits a dirty rectangle into aligned, bounded-byte [`DirtyBand`] tiles without heap
//! allocation, floating-point math, `core::fmt`, or 64-bit division. Callers stream each
//! band through a small scratch buffer or hardware pixel accelerator while respecting
//! coordinate alignment and maximum slice byte limits.

/// Error returned when a [`DirtyRectBandPlanner`] configuration or dirty rectangle cannot
/// be planned into valid bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BandPlanError {
    /// Display width or height is zero.
    ZeroScreenGeometry,
    /// Pixel alignment is zero.
    ZeroAlignment,
    /// Maximum byte budget per slice is zero.
    ZeroMaxBytes,
    /// Bits per pixel is not one of `8`, `16`, `24`, or `32`.
    UnsupportedBpp(u8),
    /// Even one aligned tile (clamped to the aligned dirty region) exceeds the slice budget.
    SliceTooSmall {
        /// Bytes required by one unit tile (or one pixel during planner construction).
        required_bytes: u32,
        /// Configured byte limit per slice.
        max_bytes_per_slice: u32,
    },
}

/// One aligned, bounded-byte sub-rectangle emitted by [`DirtyBandIter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DirtyBand {
    /// Left column in display coordinates.
    pub x: u16,
    /// Top row in display coordinates.
    pub y: u16,
    /// Width of this band in pixels.
    pub width: u16,
    /// Height of this band in pixels.
    pub height: u16,
    /// Total pixel bytes covered by this band (`width * height * bytes_per_pixel`).
    pub byte_len: u32,
}

impl DirtyBand {
    /// Converts this band into a display contract [`Window`](crate::Window).
    pub const fn to_window(self) -> crate::Window {
        crate::Window::new(self.x, self.y, self.width, self.height)
    }
}

/// Rounds `value` up to a multiple of `align`, clamping to `limit`.
const fn align_up_clamped(value: u16, align: u16, limit: u16) -> u16 {
    let v = value as u32;
    let a = align as u32;
    let lim = limit as u32;
    let rem = v % a;
    let aligned = if rem == 0 { v } else { v + (a - rem) };
    if aligned > lim { limit } else { aligned as u16 }
}

/// Clamps a `u32` value into `u16::MAX`.
const fn clamp_u32_to_u16(value: u32) -> u16 {
    if value > u16::MAX as u32 {
        u16::MAX
    } else {
        value as u16
    }
}

/// Computes `ceil(n / d)` using `u32` arithmetic without overflow.
const fn div_ceil_u32(n: u32, d: u32) -> u32 {
    if n == 0 || d == 0 { 0 } else { (n - 1) / d + 1 }
}

/// Plans a display dirty rectangle into aligned, bounded-byte [`DirtyBand`] tiles.
///
/// The planner clamps the dirty rectangle to the display bounds, aligns its outer edges to
/// `align_px` while staying inside the display, and picks the widest and tallest step sizes
/// that keep every emitted band within `max_bytes_per_slice`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DirtyRectBandPlanner {
    /// Display width in pixels.
    pub screen_w: u16,
    /// Display height in pixels.
    pub screen_h: u16,
    /// Coordinate and tile-step alignment in pixels.
    pub align_px: u16,
    /// Maximum pixel bytes allowed in a single band.
    pub max_bytes_per_slice: u32,
    /// Bits per pixel (`8`, `16`, `24`, or `32`).
    pub bpp: u8,
}

impl DirtyRectBandPlanner {
    /// Creates and validates a band planner.
    ///
    /// Rejects zero screen dimensions, zero alignment, zero slice byte budget, unsupported
    /// bit depths, and budgets smaller than a single pixel.
    pub const fn new(
        screen_w: u16,
        screen_h: u16,
        align_px: u16,
        max_bytes_per_slice: u32,
        bpp: u8,
    ) -> core::result::Result<Self, BandPlanError> {
        if screen_w == 0 || screen_h == 0 {
            return Err(BandPlanError::ZeroScreenGeometry);
        }
        if align_px == 0 {
            return Err(BandPlanError::ZeroAlignment);
        }
        if max_bytes_per_slice == 0 {
            return Err(BandPlanError::ZeroMaxBytes);
        }
        match bpp {
            8 | 16 | 24 | 32 => {}
            _ => return Err(BandPlanError::UnsupportedBpp(bpp)),
        }
        let bpp_bytes = (bpp / 8) as u32;
        if max_bytes_per_slice < bpp_bytes {
            return Err(BandPlanError::SliceTooSmall {
                required_bytes: bpp_bytes,
                max_bytes_per_slice,
            });
        }
        Ok(Self {
            screen_w,
            screen_h,
            align_px,
            max_bytes_per_slice,
            bpp,
        })
    }

    /// Bytes occupied by one pixel (`bpp / 8`).
    pub const fn bytes_per_pixel(self) -> u32 {
        (self.bpp / 8) as u32
    }

    /// Plans the rectangle `(x, y, width, height)` into a row-major [`DirtyBandIter`].
    ///
    /// Returns an empty iterator when the rectangle has zero area or lies completely outside
    /// the display. Returns [`BandPlanError::SliceTooSmall`] when even one aligned unit tile
    /// (clamped to the aligned dirty region) exceeds `max_bytes_per_slice`.
    pub const fn plan_rect(
        &self,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> core::result::Result<DirtyBandIter, BandPlanError> {
        if self.screen_w == 0 || self.screen_h == 0 {
            return Err(BandPlanError::ZeroScreenGeometry);
        }
        if self.align_px == 0 {
            return Err(BandPlanError::ZeroAlignment);
        }
        if self.max_bytes_per_slice == 0 {
            return Err(BandPlanError::ZeroMaxBytes);
        }
        match self.bpp {
            8 | 16 | 24 | 32 => {}
            _ => return Err(BandPlanError::UnsupportedBpp(self.bpp)),
        }
        let bpp_bytes = self.bytes_per_pixel();
        if self.max_bytes_per_slice < bpp_bytes {
            return Err(BandPlanError::SliceTooSmall {
                required_bytes: bpp_bytes,
                max_bytes_per_slice: self.max_bytes_per_slice,
            });
        }

        if width == 0 || height == 0 || x >= self.screen_w || y >= self.screen_h {
            return Ok(DirtyBandIter::empty());
        }

        // Add in `u32` so `x + width` and `y + height` never wrap at `u16::MAX`.
        let raw_x1_u32 = (x as u32) + (width as u32);
        let raw_y1_u32 = (y as u32) + (height as u32);
        let raw_x1 = if raw_x1_u32 > self.screen_w as u32 {
            self.screen_w
        } else {
            raw_x1_u32 as u16
        };
        let raw_y1 = if raw_y1_u32 > self.screen_h as u32 {
            self.screen_h
        } else {
            raw_y1_u32 as u16
        };

        let x0 = (x / self.align_px) * self.align_px;
        let y0 = (y / self.align_px) * self.align_px;
        let x1 = align_up_clamped(raw_x1, self.align_px, self.screen_w);
        let y1 = align_up_clamped(raw_y1, self.align_px, self.screen_h);
        let region_w = x1 - x0;
        let region_h = y1 - y0;

        let align_u32 = self.align_px as u32;
        let region_w_u32 = region_w as u32;
        let region_h_u32 = region_h as u32;
        let row_bytes = region_w_u32 * bpp_bytes;
        let req_h = if region_h < self.align_px {
            region_h_u32
        } else {
            align_u32
        };

        let full_width_raw_rows = self.max_bytes_per_slice / row_bytes;
        let (step_w, step_h) = if full_width_raw_rows >= req_h {
            let h = if full_width_raw_rows >= region_h_u32 {
                region_h
            } else if align_u32 > 1 {
                ((full_width_raw_rows / align_u32) * align_u32) as u16
            } else {
                clamp_u32_to_u16(full_width_raw_rows)
            };
            (region_w, h)
        } else {
            let unit_w = if region_w < self.align_px {
                region_w_u32
            } else {
                align_u32
            };
            let unit_h = req_h;
            let unit_row_bytes = unit_w * bpp_bytes;
            let fits_unit = match unit_row_bytes.checked_mul(unit_h) {
                Some(unit_bytes) => unit_bytes <= self.max_bytes_per_slice,
                None => false,
            };
            if !fits_unit {
                return Err(BandPlanError::SliceTooSmall {
                    required_bytes: unit_row_bytes.saturating_mul(unit_h),
                    max_bytes_per_slice: self.max_bytes_per_slice,
                });
            }

            let raw_w = self.max_bytes_per_slice / (unit_h * bpp_bytes);
            let tile_w_u32 = if raw_w >= region_w_u32 {
                region_w_u32
            } else if align_u32 > 1 {
                (raw_w / align_u32) * align_u32
            } else {
                raw_w
            };
            let w = clamp_u32_to_u16(tile_w_u32);

            let tile_row_bytes = (w as u32) * bpp_bytes;
            let raw_rows = self.max_bytes_per_slice / tile_row_bytes;
            let h = if raw_rows >= region_h_u32 {
                region_h
            } else if align_u32 > 1 {
                ((raw_rows / align_u32) * align_u32) as u16
            } else {
                clamp_u32_to_u16(raw_rows)
            };
            (w, h)
        };

        Ok(DirtyBandIter {
            x0,
            x1,
            y1,
            cur_x: x0,
            cur_y: y0,
            step_w,
            step_h,
            bpp_bytes: bpp_bytes as u8,
        })
    }

    /// Plans a [`Window`](crate::Window) into a row-major [`DirtyBandIter`].
    pub const fn plan_window(
        &self,
        window: crate::Window,
    ) -> core::result::Result<DirtyBandIter, BandPlanError> {
        self.plan_rect(window.x, window.y, window.width, window.height)
    }
}

/// Zero-allocation, row-major iterator over [`DirtyBand`] tiles covering an aligned dirty region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyBandIter {
    x0: u16,
    x1: u16,
    y1: u16,
    cur_x: u16,
    cur_y: u16,
    step_w: u16,
    step_h: u16,
    bpp_bytes: u8,
}

impl DirtyBandIter {
    /// Returns an iterator that yields zero bands.
    pub const fn empty() -> Self {
        Self {
            x0: 0,
            x1: 0,
            y1: 0,
            cur_x: 0,
            cur_y: 0,
            step_w: 0,
            step_h: 0,
            bpp_bytes: 0,
        }
    }

    /// Exact number of bands not yet yielded by this iterator.
    pub const fn remaining_bands(&self) -> usize {
        if self.cur_y >= self.y1
            || self.cur_x >= self.x1
            || self.x0 >= self.x1
            || self.step_w == 0
            || self.step_h == 0
        {
            return 0;
        }

        let cur_row_rem_w = (self.x1 - self.cur_x) as u32;
        let cur_row_bands = div_ceil_u32(cur_row_rem_w, self.step_w as u32);

        let rem_h = (self.y1 - self.cur_y) as u32;
        let step_h = self.step_h as u32;
        let later_rows_bands = if rem_h > step_h {
            let later_h = rem_h - step_h;
            let later_band_rows = div_ceil_u32(later_h, step_h);
            let cols_per_row = div_ceil_u32((self.x1 - self.x0) as u32, self.step_w as u32);
            later_band_rows * cols_per_row
        } else {
            0
        };

        (cur_row_bands + later_rows_bands) as usize
    }
}

impl Iterator for DirtyBandIter {
    type Item = DirtyBand;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cur_y >= self.y1 || self.cur_x >= self.x1 || self.step_w == 0 || self.step_h == 0 {
            return None;
        }

        let x = self.cur_x;
        let y = self.cur_y;
        let rem_w = self.x1 - x;
        let rem_h = self.y1 - y;
        let width = if rem_w < self.step_w {
            rem_w
        } else {
            self.step_w
        };
        let height = if rem_h < self.step_h {
            rem_h
        } else {
            self.step_h
        };
        let byte_len = (width as u32) * (height as u32) * (self.bpp_bytes as u32);

        if rem_w > self.step_w {
            self.cur_x = x + self.step_w;
        } else {
            self.cur_x = self.x0;
            if rem_h > self.step_h {
                self.cur_y = y + self.step_h;
            } else {
                self.cur_y = self.y1;
            }
        }

        Some(DirtyBand {
            x,
            y,
            width,
            height,
            byte_len,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.remaining_bands();
        (remaining, Some(remaining))
    }
}

impl core::iter::FusedIterator for DirtyBandIter {}

impl ExactSizeIterator for DirtyBandIter {
    fn len(&self) -> usize {
        self.remaining_bands()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Window;

    fn assert_exact_cover(
        planner: DirtyRectBandPlanner,
        rect: (u16, u16, u16, u16),
        expected_region: (u16, u16, u16, u16),
    ) -> usize {
        let mut iter = planner.plan_rect(rect.0, rect.1, rect.2, rect.3).unwrap();
        let initial_len = iter.len();
        assert_eq!(iter.size_hint(), (initial_len, Some(initial_len)));

        let mut count = 0usize;
        let mut area_px = 0u64;
        let mut total_bytes = 0u64;
        let (rx0, ry0, rx1, ry1) = expected_region;
        let mut prev: Option<DirtyBand> = None;

        while let Some(band) = iter.next() {
            count += 1;
            assert_eq!(iter.len(), initial_len - count);
            assert_eq!(iter.remaining_bands(), initial_len - count);
            assert_eq!(
                iter.size_hint(),
                (initial_len - count, Some(initial_len - count))
            );

            assert!(band.width > 0 && band.height > 0);
            assert_eq!(band.x % planner.align_px, 0);
            assert_eq!(band.y % planner.align_px, 0);
            assert!(band.x >= rx0 && band.y >= ry0);
            assert!(u32::from(band.x) + u32::from(band.width) <= u32::from(rx1));
            assert!(u32::from(band.y) + u32::from(band.height) <= u32::from(ry1));

            // Row-major tiling continuity proves bands are disjoint and cover every pixel.
            if let Some(p) = prev {
                let p_x_end = p.x + p.width;
                let p_y_end = p.y + p.height;
                if band.y == p.y {
                    assert_eq!(band.x, p_x_end);
                    assert_eq!(band.height, p.height);
                } else {
                    assert_eq!(p_x_end, rx1);
                    assert_eq!(band.x, rx0);
                    assert_eq!(band.y, p_y_end);
                }
            } else {
                assert_eq!(band.x, rx0);
                assert_eq!(band.y, ry0);
            }
            prev = Some(band);

            let expected_bytes =
                u32::from(band.width) * u32::from(band.height) * planner.bytes_per_pixel();
            assert_eq!(band.byte_len, expected_bytes);
            assert!(band.byte_len <= planner.max_bytes_per_slice);
            assert_eq!(
                band.to_window(),
                Window::new(band.x, band.y, band.width, band.height)
            );
            assert!(band.to_window().fits_in(planner.screen_w, planner.screen_h));

            area_px += u64::from(band.width) * u64::from(band.height);
            total_bytes += u64::from(band.byte_len);
        }

        if let Some(last) = prev {
            assert_eq!(last.x + last.width, rx1);
            assert_eq!(last.y + last.height, ry1);
        }

        // Fused check after exhaustion.
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next(), None);
        assert_eq!(count, initial_len);

        let expected_area = u64::from(rx1 - rx0) * u64::from(ry1 - ry0);
        assert_eq!(area_px, expected_area);
        assert_eq!(
            total_bytes,
            expected_area * u64::from(planner.bytes_per_pixel())
        );
        count
    }

    #[test]
    fn ppa_16px_aligned_full_screen_and_partial_widget() {
        let planner = DirtyRectBandPlanner::new(800, 480, 16, 61_440, 16).unwrap();

        // Full screen: 15 exact 800x32 bands of 51_200 B each.
        let mut iter = planner.plan_window(Window::full(800, 480)).unwrap();
        assert_eq!(iter.len(), 15);
        for i in 0..15u16 {
            let band = iter.next().unwrap();
            assert_eq!(
                band,
                DirtyBand {
                    x: 0,
                    y: i * 32,
                    width: 800,
                    height: 32,
                    byte_len: 51_200,
                }
            );
            assert_eq!(iter.len(), usize::from(14 - i));
        }
        assert_eq!(iter.next(), None);
        assert_eq!(
            assert_exact_cover(planner, (0, 0, 800, 480), (0, 0, 800, 480)),
            15
        );

        // Unaligned partial widget rect (13, 25, 190, 95) -> 1 aligned band (0, 16, 208, 112, 46_592).
        let mut partial = planner.plan_rect(13, 25, 190, 95).unwrap();
        assert_eq!(partial.len(), 1);
        assert_eq!(
            partial.next(),
            Some(DirtyBand {
                x: 0,
                y: 16,
                width: 208,
                height: 112,
                byte_len: 46_592,
            })
        );
        assert_eq!(partial.len(), 0);
        assert_eq!(partial.next(), None);
        assert_eq!(
            assert_exact_cover(planner, (13, 25, 190, 95), (0, 16, 208, 128)),
            1
        );
    }

    #[test]
    fn spi_lcd_horizontal_scanline_strips() {
        let planner = DirtyRectBandPlanner::new(240, 320, 1, 4_096, 16).unwrap();
        let mut iter = planner.plan_rect(0, 0, 240, 320).unwrap();
        assert_eq!(iter.len(), 40);

        for i in 0..40u16 {
            let band = iter.next().unwrap();
            assert_eq!(
                band,
                DirtyBand {
                    x: 0,
                    y: i * 8,
                    width: 240,
                    height: 8,
                    byte_len: 3_840,
                }
            );
        }
        assert_eq!(iter.next(), None);
        assert_eq!(
            assert_exact_cover(planner, (0, 0, 240, 320), (0, 0, 240, 320)),
            40
        );
    }

    #[test]
    fn tiling_fallback_unaligned_and_16px_aligned() {
        // Wide 800x480 RGB565 with small 1_024 B buffer -> 2 tiles per row (512 + 288) x 480 rows.
        let small = DirtyRectBandPlanner::new(800, 480, 1, 1_024, 16).unwrap();
        let mut iter = small.plan_rect(0, 0, 800, 480).unwrap();
        assert_eq!(iter.len(), 960);
        assert_eq!(
            iter.next(),
            Some(DirtyBand {
                x: 0,
                y: 0,
                width: 512,
                height: 1,
                byte_len: 1_024,
            })
        );
        assert_eq!(
            iter.next(),
            Some(DirtyBand {
                x: 512,
                y: 0,
                width: 288,
                height: 1,
                byte_len: 576,
            })
        );
        assert_eq!(
            iter.next(),
            Some(DirtyBand {
                x: 0,
                y: 1,
                width: 512,
                height: 1,
                byte_len: 1_024,
            })
        );
        assert_eq!(
            assert_exact_cover(small, (0, 0, 800, 480), (0, 0, 800, 480)),
            960
        );

        // 16px-aligned 800x480 RGB565 with 8_192 B buffer -> 4 tiles per band row (256, 256, 256, 32) x 30 band rows = 120.
        let aligned = DirtyRectBandPlanner::new(800, 480, 16, 8_192, 16).unwrap();
        let mut aiter = aligned.plan_rect(0, 0, 800, 480).unwrap();
        assert_eq!(aiter.len(), 120);
        assert_eq!(
            aiter.next(),
            Some(DirtyBand {
                x: 0,
                y: 0,
                width: 256,
                height: 16,
                byte_len: 8_192,
            })
        );
        assert_eq!(
            aiter.next(),
            Some(DirtyBand {
                x: 256,
                y: 0,
                width: 256,
                height: 16,
                byte_len: 8_192,
            })
        );
        assert_eq!(
            aiter.next(),
            Some(DirtyBand {
                x: 512,
                y: 0,
                width: 256,
                height: 16,
                byte_len: 8_192,
            })
        );
        assert_eq!(
            aiter.next(),
            Some(DirtyBand {
                x: 768,
                y: 0,
                width: 32,
                height: 16,
                byte_len: 1_024,
            })
        );
        assert_eq!(
            aiter.next(),
            Some(DirtyBand {
                x: 0,
                y: 16,
                width: 256,
                height: 16,
                byte_len: 8_192,
            })
        );
        assert_eq!(
            assert_exact_cover(aligned, (0, 0, 800, 480), (0, 0, 800, 480)),
            120
        );
    }

    #[test]
    fn screen_clamping_overflow_safety_and_empty_rects() {
        let planner = DirtyRectBandPlanner::new(320, 240, 16, 16_384, 16).unwrap();

        // Empty dimensions.
        for rect in [(0, 0, 0, 10), (0, 0, 10, 0), (0, 0, 0, 0)] {
            let mut it = planner.plan_rect(rect.0, rect.1, rect.2, rect.3).unwrap();
            assert_eq!(it.len(), 0);
            assert_eq!(it.next(), None);
        }

        // Completely outside screen bounds.
        for rect in [(320, 0, 10, 10), (0, 240, 10, 10), (500, 500, 100, 100)] {
            let mut it = planner.plan_rect(rect.0, rect.1, rect.2, rect.3).unwrap();
            assert_eq!(it.len(), 0);
            assert_eq!(it.next(), None);
        }

        // Partially outside screen bounds.
        assert_eq!(
            assert_exact_cover(planner, (300, 220, 100, 100), (288, 208, 320, 240)),
            1
        );

        // `u16::MAX` addition must saturate/clamp instead of wrapping.
        let mut max_it = planner.plan_rect(305, 225, u16::MAX, u16::MAX).unwrap();
        assert_eq!(max_it.len(), 1);
        assert_eq!(
            max_it.next(),
            Some(DirtyBand {
                x: 304,
                y: 224,
                width: 16,
                height: 16,
                byte_len: 512,
            })
        );

        // Full `u16::MAX` screen with `u16::MAX` rect must not overflow.
        let huge = DirtyRectBandPlanner::new(u16::MAX, u16::MAX, 1, u32::MAX, 32).unwrap();
        let huge_iter = huge.plan_rect(0, 0, u16::MAX, u16::MAX).unwrap();
        assert_eq!(huge_iter.len(), 4);
    }

    #[test]
    fn non_multiple_of_align_screen_dimensions() {
        let planner = DirtyRectBandPlanner::new(135, 240, 16, 4_096, 16).unwrap();

        // Full screen aligns right edge to 135 (clamped, not 144).
        // row_bytes = 135 * 2 = 270; 4096 / 270 = 15 < 16 -> 2D tiling:
        // unit_w = 16, unit_h = 16, unit_bytes = 512 <= 4096.
        // raw_w = 4096 / 32 = 128 -> step_w = 128, tile_row_bytes = 256, raw_rows = 16 -> step_h = 16.
        // Columns: 128 + 7 = 2; rows: 240 / 16 = 15 -> 30 bands.
        assert_eq!(
            assert_exact_cover(planner, (0, 0, 135, 240), (0, 0, 135, 240)),
            30
        );

        // Right-edge sliver (130, 5, 5, 10) -> aligned (128, 0) to (135, 16), size 7x16.
        let mut edge = planner.plan_rect(130, 5, 5, 10).unwrap();
        assert_eq!(edge.len(), 1);
        assert_eq!(
            edge.next(),
            Some(DirtyBand {
                x: 128,
                y: 0,
                width: 7,
                height: 16,
                byte_len: 224,
            })
        );

        // Screen smaller than align_px in both axes.
        let tiny = DirtyRectBandPlanner::new(10, 12, 16, 240, 16).unwrap();
        assert_eq!(assert_exact_cover(tiny, (1, 1, 9, 11), (0, 0, 10, 12)), 1);
    }

    #[test]
    fn all_supported_bpp_depths_and_const_planning() {
        const P8: DirtyRectBandPlanner = match DirtyRectBandPlanner::new(64, 64, 8, 512, 8) {
            Ok(p) => p,
            Err(_) => panic!("valid 8bpp planner"),
        };
        const P24: DirtyRectBandPlanner = match DirtyRectBandPlanner::new(64, 64, 8, 1_536, 24) {
            Ok(p) => p,
            Err(_) => panic!("valid 24bpp planner"),
        };
        const P32: DirtyRectBandPlanner = match DirtyRectBandPlanner::new(64, 64, 8, 2_048, 32) {
            Ok(p) => p,
            Err(_) => panic!("valid 32bpp planner"),
        };
        const ITER8: DirtyBandIter = match P8.plan_rect(0, 0, 64, 64) {
            Ok(it) => it,
            Err(_) => panic!("valid 8bpp plan"),
        };

        assert_eq!(P8.bytes_per_pixel(), 1);
        assert_eq!(P24.bytes_per_pixel(), 3);
        assert_eq!(P32.bytes_per_pixel(), 4);
        assert_eq!(ITER8.remaining_bands(), 8);

        assert_eq!(assert_exact_cover(P8, (0, 0, 64, 64), (0, 0, 64, 64)), 8);
        assert_eq!(assert_exact_cover(P24, (0, 0, 64, 64), (0, 0, 64, 64)), 8);
        assert_eq!(assert_exact_cover(P32, (0, 0, 64, 64), (0, 0, 64, 64)), 8);
    }

    #[test]
    fn error_variants_cover_every_invalid_case() {
        assert_eq!(
            DirtyRectBandPlanner::new(0, 480, 16, 4_096, 16),
            Err(BandPlanError::ZeroScreenGeometry)
        );
        assert_eq!(
            DirtyRectBandPlanner::new(800, 0, 16, 4_096, 16),
            Err(BandPlanError::ZeroScreenGeometry)
        );
        assert_eq!(
            DirtyRectBandPlanner::new(800, 480, 0, 4_096, 16),
            Err(BandPlanError::ZeroAlignment)
        );
        assert_eq!(
            DirtyRectBandPlanner::new(800, 480, 16, 0, 16),
            Err(BandPlanError::ZeroMaxBytes)
        );
        for bad_bpp in [0u8, 1, 4, 12, 15, 18, 25, 48, 64] {
            assert_eq!(
                DirtyRectBandPlanner::new(800, 480, 16, 4_096, bad_bpp),
                Err(BandPlanError::UnsupportedBpp(bad_bpp))
            );
        }

        // Smaller than one pixel during construction.
        assert_eq!(
            DirtyRectBandPlanner::new(800, 480, 1, 1, 16),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: 2,
                max_bytes_per_slice: 1,
            })
        );
        assert_eq!(
            DirtyRectBandPlanner::new(800, 480, 1, 2, 24),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: 3,
                max_bytes_per_slice: 2,
            })
        );
        assert_eq!(
            DirtyRectBandPlanner::new(800, 480, 1, 3, 32),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: 4,
                max_bytes_per_slice: 3,
            })
        );

        // Smaller than one 16x16 aligned tile during planning (16 * 16 * 2 = 512 B).
        let tight = DirtyRectBandPlanner::new(800, 480, 16, 511, 16).unwrap();
        assert_eq!(
            tight.plan_rect(0, 0, 800, 480),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: 512,
                max_bytes_per_slice: 511,
            })
        );

        // Smaller than a clamped non-multiple edge unit (7 * 16 * 2 = 224 B).
        let tight_edge = DirtyRectBandPlanner::new(135, 240, 16, 223, 16).unwrap();
        assert_eq!(
            tight_edge.plan_rect(130, 0, 5, 16),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: 224,
                max_bytes_per_slice: 223,
            })
        );

        // Overflowing unit block against u32::MAX must also report SliceTooSmall, never panic.
        let overflow_unit =
            DirtyRectBandPlanner::new(u16::MAX, u16::MAX, u16::MAX, u32::MAX, 32).unwrap();
        assert_eq!(
            overflow_unit.plan_rect(0, 0, u16::MAX, u16::MAX),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: u32::MAX,
                max_bytes_per_slice: u32::MAX,
            })
        );

        // Invalid struct literals are rejected by `plan_rect` without panicking.
        assert_eq!(
            DirtyRectBandPlanner {
                screen_w: 0,
                screen_h: 240,
                align_px: 16,
                max_bytes_per_slice: 4_096,
                bpp: 16,
            }
            .plan_rect(0, 0, 10, 10),
            Err(BandPlanError::ZeroScreenGeometry)
        );
        assert_eq!(
            DirtyRectBandPlanner {
                screen_w: 320,
                screen_h: 240,
                align_px: 0,
                max_bytes_per_slice: 4_096,
                bpp: 16,
            }
            .plan_rect(0, 0, 10, 10),
            Err(BandPlanError::ZeroAlignment)
        );
        assert_eq!(
            DirtyRectBandPlanner {
                screen_w: 320,
                screen_h: 240,
                align_px: 16,
                max_bytes_per_slice: 0,
                bpp: 16,
            }
            .plan_rect(0, 0, 10, 10),
            Err(BandPlanError::ZeroMaxBytes)
        );
        assert_eq!(
            DirtyRectBandPlanner {
                screen_w: 320,
                screen_h: 240,
                align_px: 16,
                max_bytes_per_slice: 4_096,
                bpp: 12,
            }
            .plan_rect(0, 0, 10, 10),
            Err(BandPlanError::UnsupportedBpp(12))
        );
        assert_eq!(
            DirtyRectBandPlanner {
                screen_w: 320,
                screen_h: 240,
                align_px: 1,
                max_bytes_per_slice: 1,
                bpp: 16,
            }
            .plan_rect(0, 0, 10, 10),
            Err(BandPlanError::SliceTooSmall {
                required_bytes: 2,
                max_bytes_per_slice: 1,
            })
        );
    }
}
