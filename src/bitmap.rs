//! Zero-bloat RGBA image helpers: BGRA conversion, cropping, box downscaling,
//! Set-of-Marks (SoM) bounding-box + numbered tag annotation, and PNG encoding.

use crate::models::{CropRect, UiElement};
use anyhow::{Context, Result};
use std::path::Path;

pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RgbaImage {
    pub fn from_bgra_top_down(width: u32, height: u32, bgra: &[u8]) -> Self {
        let pixel_count = (width as usize) * (height as usize);
        let mut rgba = Vec::with_capacity(pixel_count * 4);
        for chunk in bgra.chunks_exact(4).take(pixel_count) {
            rgba.push(chunk[2]); // R
            rgba.push(chunk[1]); // G
            rgba.push(chunk[0]); // B
            rgba.push(255);      // A (PrintWindow/GDI frequently leaves alpha=0)
        }
        Self {
            width,
            height,
            data: rgba,
        }
    }

    pub fn non_blank_ratio(&self) -> f32 {
        let total = (self.width as usize) * (self.height as usize);
        if total == 0 {
            return 0.0;
        }
        // Sample up to ~20k pixels evenly for fast sanity diagnostics
        let stride = (total / 20_000).max(1);
        let mut non_zero = 0usize;
        let mut sampled = 0usize;
        let mut i = 0usize;
        while i < total {
            let off = i * 4;
            let r = self.data[off];
            let g = self.data[off + 1];
            let b = self.data[off + 2];
            if r != 0 || g != 0 || b != 0 {
                non_zero += 1;
            }
            sampled += 1;
            i += stride;
        }
        if sampled == 0 {
            0.0
        } else {
            non_zero as f32 / sampled as f32
        }
    }

    /// Fraction of sampled pixels differing from the most frequent quantized RGB bucket.
    /// Returns `0.0` for solid black, solid white, or any flat single-color frame.
    pub fn content_variance_ratio(&self) -> f32 {
        let total = (self.width as usize) * (self.height as usize);
        if total == 0 {
            return 0.0;
        }
        let stride = (total / 20_000).max(1);
        let mut counts: std::collections::HashMap<u16, usize> = std::collections::HashMap::new();
        let mut sampled = 0usize;
        let mut max_count = 0usize;
        let mut i = 0usize;
        while i < total {
            let off = i * 4;
            // 5-5-5 RGB quantization avoids noise sensitivity while distinguishing UI colors
            let rq = (self.data[off] >> 3) as u16;
            let gq = (self.data[off + 1] >> 3) as u16;
            let bq = (self.data[off + 2] >> 3) as u16;
            let key = (rq << 10) | (gq << 5) | bq;
            let c = counts.entry(key).or_insert(0);
            *c += 1;
            if *c > max_count {
                max_count = *c;
            }
            sampled += 1;
            i += stride;
        }
        if sampled == 0 {
            0.0
        } else {
            1.0 - (max_count as f32 / sampled as f32)
        }
    }

    /// True when the frame is effectively empty (all black) or flat single-color (e.g. white GL frame).
    pub fn is_uniform_or_blank(&self) -> bool {
        self.non_blank_ratio() < 0.005 || self.content_variance_ratio() < 0.005
    }

    pub fn crop(&self, rect: &CropRect) -> Self {
        let x0 = rect.x.min(self.width.saturating_sub(1));
        let y0 = rect.y.min(self.height.saturating_sub(1));
        let w = rect.w.max(1).min(self.width.saturating_sub(x0));
        let h = rect.h.max(1).min(self.height.saturating_sub(y0));
        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        for row in 0..h {
            let src_start = (((y0 + row) * self.width + x0) as usize) * 4;
            let src_end = src_start + (w as usize) * 4;
            let dst_start = ((row * w) as usize) * 4;
            let dst_end = dst_start + (w as usize) * 4;
            out[dst_start..dst_end].copy_from_slice(&self.data[src_start..src_end]);
        }
        Self {
            width: w,
            height: h,
            data: out,
        }
    }

    pub fn downscale(&self, factor: f32) -> Self {
        if !factor.is_finite() || factor <= 1.01 {
            return Self {
                width: self.width,
                height: self.height,
                data: self.data.clone(),
            };
        }
        let nw = ((self.width as f32) / factor).round().max(1.0) as u32;
        let nh = ((self.height as f32) / factor).round().max(1.0) as u32;
        let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
        for y in 0..nh {
            let sy0 = ((y as f32) * factor).floor() as u32;
            let sy1 = (((y + 1) as f32) * factor).ceil().min(self.height as f32) as u32;
            let sy1 = sy1.max(sy0 + 1).min(self.height);
            for x in 0..nw {
                let sx0 = ((x as f32) * factor).floor() as u32;
                let sx1 = (((x + 1) as f32) * factor).ceil().min(self.width as f32) as u32;
                let sx1 = sx1.max(sx0 + 1).min(self.width);
                let mut rs = 0u64;
                let mut gs = 0u64;
                let mut bs = 0u64;
                let mut cnt = 0u64;
                for sy in sy0..sy1 {
                    let row_off = (sy * self.width) as usize;
                    for sx in sx0..sx1 {
                        let off = (row_off + sx as usize) * 4;
                        rs += self.data[off] as u64;
                        gs += self.data[off + 1] as u64;
                        bs += self.data[off + 2] as u64;
                        cnt += 1;
                    }
                }
                let dst = ((y * nw + x) as usize) * 4;
                out[dst] = (rs / cnt) as u8;
                out[dst + 1] = (gs / cnt) as u8;
                out[dst + 2] = (bs / cnt) as u8;
                out[dst + 3] = 255;
            }
        }
        Self {
            width: nw,
            height: nh,
            data: out,
        }
    }

    pub fn draw_som_tags(&mut self, elements: &[UiElement]) {
        let palette: &[(u8, u8, u8)] = &[
            (239, 68, 68),   // red
            (37, 99, 235),   // blue
            (16, 185, 129),  // emerald
            (217, 119, 6),   // amber
            (147, 51, 234),  // purple
        ];
        for el in elements {
            if !el.visible || el.rect.w <= 2 || el.rect.h <= 2 {
                continue;
            }
            let (cr, cg, cb) = palette[el.tag % palette.len()];
            let x0 = el.rect.x.max(0) as u32;
            let y0 = el.rect.y.max(0) as u32;
            let x1 = (el.rect.x + el.rect.w).max(0).min(self.width as i32 - 1) as u32;
            let y1 = (el.rect.y + el.rect.h).max(0).min(self.height as i32 - 1) as u32;
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            self.draw_rect_outline(x0, y0, x1, y1, 2, cr, cg, cb);

            let label = format!("#{}", el.tag);
            let scale = 2u32;
            let text_w = (label.len() as u32) * 4 * scale;
            let pill_w = text_w + 6;
            let pill_h = 5 * scale + 4;
            let px = x0.min(self.width.saturating_sub(pill_w));
            let py = if y0 >= pill_h { y0 - pill_h } else { y0 };
            self.fill_rect(px, py, (px + pill_w).min(self.width - 1), (py + pill_h).min(self.height - 1), cr, cg, cb);
            self.draw_ascii_text(px + 3, py + 2, &label, scale, 255, 255, 255);
        }
    }

    fn set_pixel(&mut self, x: u32, y: u32, r: u8, g: u8, b: u8) {
        if x < self.width && y < self.height {
            let off = ((y * self.width + x) as usize) * 4;
            self.data[off] = r;
            self.data[off + 1] = g;
            self.data[off + 2] = b;
            self.data[off + 3] = 255;
        }
    }

    fn fill_rect(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, r: u8, g: u8, b: u8) {
        for y in y0..=y1.min(self.height.saturating_sub(1)) {
            for x in x0..=x1.min(self.width.saturating_sub(1)) {
                self.set_pixel(x, y, r, g, b);
            }
        }
    }

    fn draw_rect_outline(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, thickness: u32, r: u8, g: u8, b: u8) {
        for t in 0..thickness {
            let lx = x0.saturating_add(t).min(x1);
            let rx = x1.saturating_sub(t).max(x0);
            let ty = y0.saturating_add(t).min(y1);
            let by = y1.saturating_sub(t).max(y0);
            for x in x0..=x1 {
                self.set_pixel(x, ty, r, g, b);
                self.set_pixel(x, by, r, g, b);
            }
            for y in y0..=y1 {
                self.set_pixel(lx, y, r, g, b);
                self.set_pixel(rx, y, r, g, b);
            }
        }
    }

    fn draw_ascii_text(&mut self, x: u32, y: u32, text: &str, scale: u32, r: u8, g: u8, b: u8) {
        let mut cx = x;
        for ch in text.chars() {
            let glyph = glyph_3x5(ch);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..3u32 {
                    if (bits & (1 << (2 - col))) != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                self.set_pixel(
                                    cx + col * scale + sx,
                                    y + (row as u32) * scale + sy,
                                    r,
                                    g,
                                    b,
                                );
                            }
                        }
                    }
                }
            }
            cx += 4 * scale;
        }
    }

    pub fn encode_png(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut buf, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header().context("png write_header failed")?;
            writer
                .write_image_data(&self.data)
                .context("png write_image_data failed")?;
        }
        Ok(buf)
    }

    pub fn save_png(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = self.encode_png()?;
        std::fs::write(path, bytes).with_context(|| format!("failed writing PNG to {}", path.display()))
    }
}

/// Compact 3x5 bitmap glyphs for `#` and digits `0`..`9`.
fn glyph_3x5(ch: char) -> [u8; 5] {
    match ch {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        '#' => [0b101, 0b111, 0b101, 0b111, 0b101],
        _ => [0b000, 0b000, 0b000, 0b000, 0b000],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uniform_and_blank_detection() {
        let black = RgbaImage { width: 10, height: 10, data: vec![0, 0, 0, 255].repeat(100) };
        assert!(black.is_uniform_or_blank());
        assert_eq!(black.content_variance_ratio(), 0.0);

        // Pure white frame previously fooled non_blank_ratio == 1.0
        let white = RgbaImage { width: 10, height: 10, data: vec![255, 255, 255, 255].repeat(100) };
        assert_eq!(white.non_blank_ratio(), 1.0);
        assert!(white.is_uniform_or_blank());
        assert_eq!(white.content_variance_ratio(), 0.0);

        // Mixed UI-like frame
        let mut mixed_data = vec![255, 255, 255, 255].repeat(80);
        mixed_data.extend(vec![37, 99, 235, 255].repeat(20));
        let mixed = RgbaImage { width: 10, height: 10, data: mixed_data };
        assert!(!mixed.is_uniform_or_blank());
        assert!((mixed.content_variance_ratio() - 0.2).abs() < 0.01);
    }
}
