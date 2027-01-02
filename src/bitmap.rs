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
    pub fn new_filled(width: u32, height: u32, rgba: [u8; 4]) -> Self {
        let count = (width as usize).saturating_mul(height as usize);
        let mut data = Vec::with_capacity(count * 4);
        for _ in 0..count {
            data.extend_from_slice(&rgba);
        }
        Self { width, height, data }
    }

    pub fn clone_image(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            data: self.data.clone(),
        }
    }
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

    /// Convert OpenGL bottom-up RGBA8 buffer (`glReadPixels`) into top-down opaque RGBA8.
    pub fn from_rgba_bottom_up(width: u32, height: u32, src: &[u8]) -> Self {
        let row_bytes = (width as usize) * 4;
        let mut rgba = vec![0u8; row_bytes * (height as usize)];
        for y in 0..(height as usize) {
            let src_y = (height as usize) - 1 - y;
            let s0 = src_y * row_bytes;
            let d0 = y * row_bytes;
            if s0 + row_bytes <= src.len() {
                rgba[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
                for px in rgba[d0..d0 + row_bytes].chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        Self {
            width,
            height,
            data: rgba,
        }
    }

    /// Overwrite a sub-rectangle of `self` with pixels from `src` (clamped to bounds).
    pub fn composite_at(&mut self, src: &RgbaImage, dst_x: u32, dst_y: u32) {
        self.composite_signed(src, dst_x as i32, dst_y as i32);
    }

    /// Overwrite a sub-rectangle of `self` with pixels from `src`, clipping
    /// negative `dst_x`/`dst_y` (e.g. Win11 DWM invisible borders at `x = -7`
    /// or partially off-screen windows) without shifting pixel coordinates.
    pub fn composite_signed(&mut self, src: &RgbaImage, dst_x: i32, dst_y: i32) {
        if self.width == 0 || self.height == 0 || src.width == 0 || src.height == 0 {
            return;
        }
        let src_x0 = if dst_x < 0 { (-dst_x) as i64 } else { 0 };
        let src_y0 = if dst_y < 0 { (-dst_y) as i64 } else { 0 };
        let dx0 = dst_x.max(0) as i64;
        let dy0 = dst_y.max(0) as i64;
        if src_x0 >= src.width as i64
            || src_y0 >= src.height as i64
            || dx0 >= self.width as i64
            || dy0 >= self.height as i64
        {
            return;
        }
        let copy_w = (src.width as i64 - src_x0).min(self.width as i64 - dx0) as usize;
        let copy_h = (src.height as i64 - src_y0).min(self.height as i64 - dy0) as usize;
        let row_bytes = copy_w * 4;
        for row in 0..copy_h {
            let sy = (src_y0 as usize) + row;
            let dy = (dy0 as usize) + row;
            let src_off = (sy * (src.width as usize) + (src_x0 as usize)) * 4;
            let dst_off = (dy * (self.width as usize) + (dx0 as usize)) * 4;
            self.data[dst_off..dst_off + row_bytes]
                .copy_from_slice(&src.data[src_off..src_off + row_bytes]);
        }
    }

    pub fn non_blank_ratio(&self) -> f32 {
        self.non_blank_ratio_in_rect(0, 0, self.width, self.height)
    }

    pub fn non_blank_ratio_in_rect(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> f32 {
        let rx0 = x0.min(self.width);
        let ry0 = y0.min(self.height);
        let rx1 = x1.min(self.width);
        let ry1 = y1.min(self.height);
        if rx1 <= rx0 || ry1 <= ry0 {
            return 0.0;
        }
        let rw = (rx1 - rx0) as usize;
        let rh = (ry1 - ry0) as usize;
        let total = rw * rh;
        let stride = (total / 20_000).max(1);
        let mut non_zero = 0usize;
        let mut sampled = 0usize;
        let mut i = 0usize;
        while i < total {
            let lx = (i % rw) as u32 + rx0;
            let ly = (i / rw) as u32 + ry0;
            let off = ((ly * self.width + lx) as usize) * 4;
            if self.data[off] != 0 || self.data[off + 1] != 0 || self.data[off + 2] != 0 {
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
        self.content_variance_ratio_in_rect(0, 0, self.width, self.height)
    }

    pub fn content_variance_ratio_in_rect(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> f32 {
        let rx0 = x0.min(self.width);
        let ry0 = y0.min(self.height);
        let rx1 = x1.min(self.width);
        let ry1 = y1.min(self.height);
        if rx1 <= rx0 || ry1 <= ry0 {
            return 0.0;
        }
        let rw = (rx1 - rx0) as usize;
        let rh = (ry1 - ry0) as usize;
        let total = rw * rh;
        let stride = (total / 20_000).max(1);
        let mut counts: std::collections::HashMap<u16, usize> = std::collections::HashMap::new();
        let mut sampled = 0usize;
        let mut max_count = 0usize;
        let mut i = 0usize;
        while i < total {
            let lx = (i % rw) as u32 + rx0;
            let ly = (i / rw) as u32 + ry0;
            let off = ((ly * self.width + lx) as usize) * 4;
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
        self.is_uniform_or_blank_in_rect(0, 0, self.width, self.height)
    }

    pub fn is_uniform_or_blank_in_rect(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> bool {
        self.non_blank_ratio_in_rect(x0, y0, x1, y1) < 0.005
            || self.content_variance_ratio_in_rect(x0, y0, x1, y1) < 0.005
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

    fn blend_pixel(&mut self, x: u32, y: u32, r: u8, g: u8, b: u8, alpha: f32) {
        if x < self.width && y < self.height {
            let off = ((y * self.width + x) as usize) * 4;
            let a = alpha.clamp(0.0, 1.0);
            let inv = 1.0 - a;
            self.data[off] = (self.data[off] as f32 * inv + r as f32 * a).round().clamp(0.0, 255.0) as u8;
            self.data[off + 1] = (self.data[off + 1] as f32 * inv + g as f32 * a).round().clamp(0.0, 255.0) as u8;
            self.data[off + 2] = (self.data[off + 2] as f32 * inv + b as f32 * a).round().clamp(0.0, 255.0) as u8;
            self.data[off + 3] = 255;
        }
    }

    /// Draw a translucent coordinate grid with edge numeric labels so VLMs can estimate coordinates accurately.
    pub fn draw_coord_grid(&mut self, normalized_1000: bool, step: u32) {
        if self.width < 16 || self.height < 16 {
            return;
        }
        let line_rgb = (0u8, 229u8, 255u8);
        let bg_rgb = (15u8, 23u8, 42u8);
        let alpha = 0.35f32;

        if normalized_1000 {
            for tick in (100..=900).step_by(100) {
                let gx = ((self.width as u64 * tick as u64) / 1000) as u32;
                let gy = ((self.height as u64 * tick as u64) / 1000) as u32;
                if gx < self.width {
                    for y in 0..self.height {
                        self.blend_pixel(gx, y, line_rgb.0, line_rgb.1, line_rgb.2, alpha);
                    }
                    let label = tick.to_string();
                    let lx = gx.saturating_sub(12).min(self.width.saturating_sub((label.len() as u32) * 4 + 4));
                    self.fill_rect(lx, 2, (lx + (label.len() as u32) * 4 + 2).min(self.width - 1), 10.min(self.height - 1), bg_rgb.0, bg_rgb.1, bg_rgb.2);
                    self.draw_ascii_text(lx + 1, 3, &label, 1, 255, 255, 255);
                }
                if gy < self.height {
                    for x in 0..self.width {
                        self.blend_pixel(x, gy, line_rgb.0, line_rgb.1, line_rgb.2, alpha);
                    }
                    let label = tick.to_string();
                    let ly = gy.saturating_sub(4).min(self.height.saturating_sub(9));
                    self.fill_rect(2, ly, ((label.len() as u32) * 4 + 4).min(self.width - 1), (ly + 7).min(self.height - 1), bg_rgb.0, bg_rgb.1, bg_rgb.2);
                    self.draw_ascii_text(3, ly + 1, &label, 1, 255, 255, 255);
                }
            }
        } else {
            let s = if step == 0 { 100 } else { step.max(20) };
            let mut gx = s;
            while gx < self.width {
                for y in 0..self.height {
                    self.blend_pixel(gx, y, line_rgb.0, line_rgb.1, line_rgb.2, alpha);
                }
                let label = gx.to_string();
                let lx = gx.saturating_add(2).min(self.width.saturating_sub((label.len() as u32) * 4 + 4));
                self.fill_rect(lx, 2, (lx + (label.len() as u32) * 4 + 2).min(self.width - 1), 10.min(self.height - 1), bg_rgb.0, bg_rgb.1, bg_rgb.2);
                self.draw_ascii_text(lx + 1, 3, &label, 1, 255, 255, 255);
                gx = gx.saturating_add(s);
            }
            let mut gy = s;
            while gy < self.height {
                for x in 0..self.width {
                    self.blend_pixel(x, gy, line_rgb.0, line_rgb.1, line_rgb.2, alpha);
                }
                let label = gy.to_string();
                let ly = gy.saturating_add(2).min(self.height.saturating_sub(9));
                self.fill_rect(2, ly, ((label.len() as u32) * 4 + 4).min(self.width - 1), (ly + 7).min(self.height - 1), bg_rgb.0, bg_rgb.1, bg_rgb.2);
                self.draw_ascii_text(3, ly + 1, &label, 1, 255, 255, 255);
                gy = gy.saturating_add(s);
            }
        }
    }

    /// Draw a high-contrast virtual cursor crosshair & ring at `(x, y)` clamped to bounds.
    pub fn draw_cursor_reticle(&mut self, x: i32, y: i32) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let cx = x.clamp(0, self.width as i32 - 1);
        let cy = y.clamp(0, self.height as i32 - 1);
        let arm = 12i32;
        let radius = 7i32;

        // Dark outer crosshair for contrast on light backgrounds
        for d in -arm..=arm {
            if d.abs() <= 2 {
                continue;
            }
            for off in -1..=1 {
                let px = cx + d;
                let py = cy + off;
                if px >= 0 && py >= 0 && (px as u32) < self.width && (py as u32) < self.height {
                    self.set_pixel(px as u32, py as u32, 0, 0, 0);
                }
                let px2 = cx + off;
                let py2 = cy + d;
                if px2 >= 0 && py2 >= 0 && (px2 as u32) < self.width && (py2 as u32) < self.height {
                    self.set_pixel(px2 as u32, py2 as u32, 0, 0, 0);
                }
            }
        }
        // Bright red/amber inner crosshair
        for d in -arm..=arm {
            if d.abs() <= 2 {
                continue;
            }
            let px = cx + d;
            if px >= 0 && (px as u32) < self.width {
                self.set_pixel(px as u32, cy as u32, 239, 68, 68);
            }
            let py = cy + d;
            if py >= 0 && (py as u32) < self.height {
                self.set_pixel(cx as u32, py as u32, 239, 68, 68);
            }
        }
        // Ring around cursor center
        for dy in -radius - 1..=radius + 1 {
            for dx in -radius - 1..=radius + 1 {
                let dist2 = dx * dx + dy * dy;
                let px = cx + dx;
                let py = cy + dy;
                if px < 0 || py < 0 || (px as u32) >= self.width || (py as u32) >= self.height {
                    continue;
                }
                if dist2 >= (radius - 1) * (radius - 1) && dist2 <= radius * radius {
                    self.set_pixel(px as u32, py as u32, 250, 204, 21);
                } else if dist2 > radius * radius && dist2 <= (radius + 1) * (radius + 1) {
                    self.set_pixel(px as u32, py as u32, 0, 0, 0);
                }
            }
        }
        // Center dot
        self.set_pixel(cx as u32, cy as u32, 255, 255, 255);
    }

    /// Fraction of sampled pixels that differ by Manhattan RGB distance > 24. Returns 1.0 if dimensions differ.
    pub fn diff_ratio(&self, other: &RgbaImage) -> f32 {
        if self.width != other.width || self.height != other.height {
            return 1.0;
        }
        let total = (self.width as usize).saturating_mul(self.height as usize);
        if total == 0 {
            return 0.0;
        }
        let stride = (total / 20_000).max(1);
        let mut changed = 0usize;
        let mut sampled = 0usize;
        let mut i = 0usize;
        while i < total {
            let off = i * 4;
            let dr = (self.data[off] as i32 - other.data[off] as i32).abs();
            let dg = (self.data[off + 1] as i32 - other.data[off + 1] as i32).abs();
            let db = (self.data[off + 2] as i32 - other.data[off + 2] as i32).abs();
            if dr + dg + db > 24 {
                changed += 1;
            }
            sampled += 1;
            i += stride;
        }
        if sampled == 0 {
            0.0
        } else {
            changed as f32 / sampled as f32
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

        // Simulated window with dark titlebar (rows 0..2) and pure white OpenGL client area (rows 2..10)
        let mut gl_white = vec![255, 255, 255, 255].repeat(100);
        for y in 0..2 {
            for x in 0..10 {
                let off = (y * 10 + x) * 4;
                gl_white[off] = 40;
                gl_white[off + 1] = 40;
                gl_white[off + 2] = 40;
            }
        }
        let img = RgbaImage { width: 10, height: 10, data: gl_white };
        assert!(!img.is_uniform_or_blank()); // fooled if checking whole window
        assert!(img.is_uniform_or_blank_in_rect(1, 2, 9, 9)); // client area IS white!
    }

    #[test]
    fn test_bottom_up_and_composite() {
        // 2x2 bottom-up RGBA: bottom row red, top row blue
        let raw = vec![
            255, 0, 0, 0,  255, 0, 0, 0,
            0, 0, 255, 0,  0, 0, 255, 0,
        ];
        let gl = RgbaImage::from_rgba_bottom_up(2, 2, &raw);
        assert_eq!(&gl.data[0..4], &[0, 0, 255, 255]); // top row is now blue, opaque
        assert_eq!(&gl.data[8..12], &[255, 0, 0, 255]); // bottom row is now red, opaque

        let mut base = RgbaImage { width: 4, height: 4, data: vec![255, 255, 255, 255].repeat(16) };
        base.composite_at(&gl, 1, 1);
        assert_eq!(&base.data[(1 * 4 + 1) * 4..(1 * 4 + 1) * 4 + 4], &[0, 0, 255, 255]);
        assert_eq!(&base.data[(2 * 4 + 1) * 4..(2 * 4 + 1) * 4 + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn test_new_filled_grid_reticle_and_diff() {
        let a = RgbaImage::new_filled(100, 100, [20, 20, 20, 255]);
        assert_eq!(a.data.len(), 100 * 100 * 4);
        assert_eq!(&a.data[0..4], &[20, 20, 20, 255]);
        assert_eq!(a.diff_ratio(&a), 0.0);

        let mut b = a.clone_image();
        b.draw_coord_grid(true, 100);
        assert!(a.diff_ratio(&b) > 0.01);

        let mut c = a.clone_image();
        c.draw_cursor_reticle(50, 50);
        assert!(a.diff_ratio(&c) > 0.001);
        assert_eq!(&c.data[(50 * 100 + 50) * 4..(50 * 100 + 50) * 4 + 4], &[255, 255, 255, 255]);

        let small = RgbaImage::new_filled(10, 10, [20, 20, 20, 255]);
        assert_eq!(a.diff_ratio(&small), 1.0);
    }

    #[test]
    fn test_composite_signed_negative_offsets() {
        let mut canvas = RgbaImage::new_filled(4, 4, [0, 0, 0, 255]);
        // 3x3 src: row 0 red, row 1 green, row 2 blue; col 0 dimmed, col 1 mid, col 2 bright
        let mut src = RgbaImage::new_filled(3, 3, [0, 0, 0, 255]);
        for y in 0..3u32 {
            for x in 0..3u32 {
                let off = ((y * 3 + x) * 4) as usize;
                src.data[off] = (y == 0) as u8 * ((x + 1) as u8 * 80);
                src.data[off + 1] = (y == 1) as u8 * ((x + 1) as u8 * 80);
                src.data[off + 2] = (y == 2) as u8 * ((x + 1) as u8 * 80);
                src.data[off + 3] = 255;
            }
        }
        // Clip 1 pixel off left and 1 pixel off top
        canvas.composite_signed(&src, -1, -1);
        // Canvas (0,0) should be src (1,1) = green 160
        assert_eq!(&canvas.data[0..4], &[0, 160, 0, 255]);
        // Canvas (1,0) should be src (2,1) = green 240
        assert_eq!(&canvas.data[4..8], &[0, 240, 0, 255]);
        // Canvas (2,0) untouched = black
        assert_eq!(&canvas.data[8..12], &[0, 0, 0, 255]);
        // Canvas (0,1) should be src (1,2) = blue 160
        assert_eq!(&canvas.data[(1 * 4) * 4..(1 * 4) * 4 + 4], &[0, 0, 160, 255]);
        // Right/bottom overflow safely clipped
        canvas.composite_signed(&src, 3, 3);
        assert_eq!(&canvas.data[(3 * 4 + 3) * 4..(3 * 4 + 3) * 4 + 4], &[80, 0, 0, 255]);
    }
}
