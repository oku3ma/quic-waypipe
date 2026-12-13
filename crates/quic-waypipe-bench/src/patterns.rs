use crate::cli::LoadPattern;

/// Axis-aligned integer rectangle in buffer pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    #[cfg(test)]
    pub const fn area(self) -> u64 {
        (self.w as u64) * (self.h as u64)
    }

    /// Clamp this rectangle to `[0..width, 0..height]`. Returns `None` if empty after clamping.
    pub fn clamp(self, width: u32, height: u32) -> Option<Self> {
        if self.x >= width || self.y >= height || self.w == 0 || self.h == 0 {
            return None;
        }
        let x2 = self.x.saturating_add(self.w).min(width);
        let y2 = self.y.saturating_add(self.h).min(height);
        if x2 <= self.x || y2 <= self.y {
            None
        } else {
            Some(Self {
                x: self.x,
                y: self.y,
                w: x2 - self.x,
                h: y2 - self.y,
            })
        }
    }
}

/// Fast CPU pattern renderer producing opaque `0xFF_RR_GG_BB` pixels.
pub struct PatternRenderer {
    sin_lut: [i16; 256],
    palette_lut: [u32; 256],
    last_partial_dims: Option<(u32, u32)>,
}

impl Default for PatternRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl PatternRenderer {
    pub fn new() -> Self {
        let mut sin_lut = [0i16; 256];
        let mut palette_lut = [0u32; 256];
        for i in 0..256 {
            let angle = (i as f64) * std::f64::consts::TAU / 256.0;
            sin_lut[i] = (angle.sin() * 127.0).round() as i16;

            let r = ((angle.sin() * 0.5 + 0.5) * 235.0 + 16.0) as u32;
            let g = (((angle + 2.094_395_1).sin() * 0.5 + 0.5) * 235.0 + 16.0) as u32;
            let b = (((angle + 4.188_790_2).sin() * 0.5 + 0.5) * 235.0 + 16.0) as u32;
            palette_lut[i] = 0xFF00_0000 | ((r & 0xFF) << 16) | ((g & 0xFF) << 8) | (b & 0xFF);
        }

        Self {
            sin_lut,
            palette_lut,
            last_partial_dims: None,
        }
    }

    /// Invalidate cached background state (e.g. when switching patterns or resizing).
    pub fn reset_background(&mut self) {
        self.last_partial_dims = None;
    }

    /// Compute the scrolling band rectangle for `LoadPattern::Partial`.
    pub fn partial_band_rect(width: u32, height: u32) -> Rect {
        let band_h = ((height * 14) / 100).max(48).min(height.saturating_sub(210).max(48));
        let max_y = height.saturating_sub(band_h);
        let band_y = ((height * 56) / 100).max(204).min(max_y);
        Rect::new(0, band_y, width, band_h.min(height))
    }

    /// Render the requested workload pattern into `buf` and return the dirty rectangles.
    pub fn render(
        &mut self,
        buf: &mut [u32],
        width: u32,
        height: u32,
        pattern: LoadPattern,
        frame_seq: u64,
        force_full: bool,
    ) -> Vec<Rect> {
        if width == 0 || height == 0 || buf.len() < (width as usize) * (height as usize) {
            return Vec::new();
        }

        match pattern {
            LoadPattern::Plasma => {
                self.last_partial_dims = None;
                self.render_plasma(buf, width, height, frame_seq);
                vec![Rect::new(0, 0, width, height)]
            }
            LoadPattern::Entropy => {
                self.last_partial_dims = None;
                self.render_entropy(buf, width, height, frame_seq);
                vec![Rect::new(0, 0, width, height)]
            }
            LoadPattern::Partial => self.render_partial(buf, width, height, frame_seq, force_full),
        }
    }

    fn render_plasma(&self, buf: &mut [u32], width: u32, height: u32, frame_seq: u64) {
        let t1 = (frame_seq.wrapping_mul(3) & 0xFF) as usize;
        let t2 = (frame_seq.wrapping_mul(5) & 0xFF) as usize;
        let t3 = (frame_seq.wrapping_mul(2) & 0xFF) as usize;
        let w = width as usize;
        let h = height as usize;

        for y in 0..h {
            let vy = (self.sin_lut[(y.wrapping_mul(2).wrapping_add(t2)) & 0xFF] as i32)
                + (self.sin_lut[(y.wrapping_add(t3)) & 0xFF] as i32);
            let base_phase = ((vy >> 1) + (frame_seq as i32 * 4)) as usize;
            let row = &mut buf[y * w..(y + 1) * w];
            for (x, px) in row.iter_mut().enumerate() {
                let vx = self.sin_lut[(x.wrapping_mul(2).wrapping_add(t1)) & 0xFF] as i32;
                let diag = self.sin_lut[((x + y).wrapping_add(t3)) & 0xFF] as i32;
                let idx = (base_phase.wrapping_add(((vx + diag) >> 1) as usize)) & 0xFF;
                *px = self.palette_lut[idx];
            }
        }
    }

    fn render_entropy(&self, buf: &mut [u32], width: u32, height: u32, frame_seq: u64) {
        let w = width as usize;
        let h = height as usize;
        let split_x = w / 2;
        let shift = (frame_seq as usize) * 3;
        let mut seed = ((frame_seq as u32).wrapping_mul(0x9E37_79B9)) ^ 0xA5A5_5A5A;
        if seed == 0 {
            seed = 0x1357_9BDF;
        }

        for y in 0..h {
            let row = &mut buf[y * w..(y + 1) * w];
            // Left half: high-entropy PRNG noise (stresses lz4/zstd & video encoder bpf).
            for px in &mut row[..split_x] {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *px = 0xFF00_0000 | (seed & 0x00FF_FFFF);
            }

            // Right half: moving 2px checkerboard + high-frequency color stripes.
            let cy = (y + shift) >> 1;
            let stripe = self.palette_lut[(y.wrapping_mul(7) + shift) & 0xFF];
            for (offset, px) in row[split_x..].iter_mut().enumerate() {
                let cx = (offset + shift) >> 1;
                *px = if ((cx ^ cy) & 1) == 0 {
                    stripe
                } else {
                    0xFF10_1218
                };
            }
        }
    }

    fn render_partial(
        &mut self,
        buf: &mut [u32],
        width: u32,
        height: u32,
        frame_seq: u64,
        force_full: bool,
    ) -> Vec<Rect> {
        let need_bg = force_full || self.last_partial_dims != Some((width, height));
        let w = width as usize;
        let h = height as usize;

        if need_bg {
            for y in 0..h {
                let row = &mut buf[y * w..(y + 1) * w];
                let y_grid = (y & 31) == 0;
                for (x, px) in row.iter_mut().enumerate() {
                    *px = if y_grid || (x & 31) == 0 {
                        0xFF20_2632
                    } else {
                        0xFF12_161E
                    };
                }
            }
            self.last_partial_dims = Some((width, height));
        }

        let band = Self::partial_band_rect(width, height);
        let bx0 = band.x as usize;
        let bx1 = (band.x + band.w) as usize;
        let by0 = band.y as usize;
        let by1 = (band.y + band.h) as usize;
        let scroll = (frame_seq as usize) * 8;

        for y in by0..by1 {
            let local_y = y - by0;
            let row = &mut buf[y * w + bx0..y * w + bx1];
            let is_text_line = (local_y % 14) >= 4 && (local_y % 14) <= 10;
            for (x, px) in row.iter_mut().enumerate() {
                let sx = x + scroll;
                if is_text_line && !(sx / 12).is_multiple_of(7) && ((sx % 6) < 4) {
                    let hue_idx = ((sx / 24) + (local_y * 3)) & 0xFF;
                    *px = self.palette_lut[hue_idx];
                } else if ((sx / 32) & 1) == 0 {
                    *px = 0xFF1C_2430;
                } else {
                    *px = 0xFF16_1C26;
                }
            }
        }

        if need_bg {
            vec![Rect::new(0, 0, width, height)]
        } else {
            vec![band]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plasma_and_entropy_change_every_frame_and_keep_opaque_alpha() {
        let mut renderer = PatternRenderer::new();
        let (w, h) = (320u32, 240u32);
        let mut buf_a = vec![0u32; (w * h) as usize];
        let mut buf_b = vec![0u32; (w * h) as usize];

        for pattern in [LoadPattern::Plasma, LoadPattern::Entropy] {
            let rects_a = renderer.render(&mut buf_a, w, h, pattern, 1, true);
            let rects_b = renderer.render(&mut buf_b, w, h, pattern, 2, false);
            assert_eq!(rects_a, vec![Rect::new(0, 0, w, h)]);
            assert_eq!(rects_b, vec![Rect::new(0, 0, w, h)]);

            let changed = buf_a
                .iter()
                .zip(buf_b.iter())
                .filter(|(a, b)| a != b)
                .count();
            assert!(
                changed > (w * h) as usize / 2,
                "{pattern:?} should modify most pixels every frame (changed={changed})"
            );
            assert!(
                buf_a.iter().all(|px| (px >> 24) == 0xFF),
                "{pattern:?} must keep alpha byte = 0xFF"
            );
        }
    }

    #[test]
    fn partial_pattern_updates_around_15_percent_after_initial_frame() {
        let mut renderer = PatternRenderer::new();
        let (w, h) = (1280u32, 720u32);
        let mut buf = vec![0u32; (w * h) as usize];

        let first = renderer.render(&mut buf, w, h, LoadPattern::Partial, 1, false);
        assert_eq!(first, vec![Rect::new(0, 0, w, h)]);

        let second = renderer.render(&mut buf, w, h, LoadPattern::Partial, 2, false);
        assert_eq!(second.len(), 1);
        let ratio = (second[0].area() as f64) / ((w as f64) * (h as f64));
        assert!(
            (0.08..=0.22).contains(&ratio),
            "partial band ratio {ratio:.3} should stay near 10-20%"
        );
        assert!(buf.iter().all(|px| (px >> 24) == 0xFF));
    }
}
