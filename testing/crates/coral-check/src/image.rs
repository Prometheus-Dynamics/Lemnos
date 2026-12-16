//! The check's input: an uncompressed 24-bit BMP scaled to the model's input, as RGB bytes.
//! This is the caller's own preparation of its input, done before the job; the accelerator does
//! the inference.

/// `width x height` RGB bytes, from a 24-bit uncompressed BMP, scaled bilinearly.
pub fn bmp_rgb(file: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
    let u32_at = |at: usize| -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            file.get(at..at + 4)
                .ok_or("BMP too short")?
                .try_into()
                .map_err(|_| "BMP too short")?,
        ))
    };
    if file.get(..2) != Some(b"BM") {
        return Err("not a BMP".into());
    }
    let data = u32_at(10)? as usize;
    let w = u32_at(18)? as i32;
    let h = u32_at(22)? as i32;
    let bpp = u16::from_le_bytes([file[28], file[29]]);
    let compression = u32_at(30)?;
    if bpp != 24 || compression != 0 || w <= 0 || h == 0 {
        return Err(format!(
            "BMP {w}x{h} {bpp} bpp, compression {compression}: not 24-bit raw"
        ));
    }
    let (w, bottom_up, h) = (w as usize, h > 0, h.unsigned_abs() as usize);
    let stride = (w * 3).div_ceil(4) * 4;
    if file.len() < data + stride * h {
        return Err("BMP pixel data short".into());
    }
    let pixel = |x: usize, y: usize, c: usize| -> f32 {
        let row = if bottom_up { h - 1 - y } else { y };
        // BMP stores blue, green, red.
        f32::from(file[data + row * stride + x * 3 + (2 - c)])
    };
    let mut out = Vec::with_capacity(width * height * 3);
    for oy in 0..height {
        let sy = ((oy as f32 + 0.5) * h as f32 / height as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let (y0, fy) = (sy.floor() as usize, sy.fract());
        let y1 = (y0 + 1).min(h - 1);
        for ox in 0..width {
            let sx = ((ox as f32 + 0.5) * w as f32 / width as f32 - 0.5).clamp(0.0, (w - 1) as f32);
            let (x0, fx) = (sx.floor() as usize, sx.fract());
            let x1 = (x0 + 1).min(w - 1);
            for c in 0..3 {
                let top = pixel(x0, y0, c) * (1.0 - fx) + pixel(x1, y0, c) * fx;
                let bottom = pixel(x0, y1, c) * (1.0 - fx) + pixel(x1, y1, c) * fx;
                out.push((top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    Ok(out)
}
