#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8,
    Rgba8,
}

/// Reusable BGRA/RGBA -> planar I420 converter with optional aspect-preserving downscaling
/// and even-dimension clamping required by H.264.
pub struct BgraToI420Converter {
    buf: Vec<u8>,
    width: usize,
    height: usize,
}

impl BgraToI420Converter {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            width: 0,
            height: 0,
        }
    }

    pub fn compute_target_dims(
        src_w: usize,
        src_h: usize,
        max_w: usize,
        max_h: usize,
    ) -> (usize, usize) {
        if src_w < 2 || src_h < 2 {
            return (0, 0);
        }
        let mut w = src_w;
        let mut h = src_h;
        if w > max_w || h > max_h {
            let sx = max_w as f64 / w as f64;
            let sy = max_h as f64 / h as f64;
            let scale = sx.min(sy);
            w = ((w as f64 * scale).round() as usize).max(2);
            h = ((h as f64 * scale).round() as usize).max(2);
        }
        (w & !1, h & !1)
    }

    /// Converts `src` (`src_w x src_h`, `src_stride` bytes per row) into I420 planar data.
    /// Returns `(y_plane, u_plane, v_plane, dst_w, dst_h)`.
    pub fn convert(
        &mut self,
        src: &[u8],
        src_w: usize,
        src_h: usize,
        src_stride: usize,
        format: PixelFormat,
        max_w: usize,
        max_h: usize,
    ) -> (&[u8], &[u8], &[u8], usize, usize) {
        let (dst_w, dst_h) = Self::compute_target_dims(src_w, src_h, max_w, max_h);
        assert!(dst_w >= 2 && dst_h >= 2, "invalid dimensions for I420");
        self.width = dst_w;
        self.height = dst_h;

        let y_len = dst_w * dst_h;
        let uv_len = y_len / 4;
        let total = y_len + 2 * uv_len;
        if self.buf.len() != total {
            self.buf.resize(total, 0);
        }

        let (y_plane, uv_buf) = self.buf.split_at_mut(y_len);
        let (u_plane, v_plane) = uv_buf.split_at_mut(uv_len);

        let same_size = dst_w == src_w && dst_h == src_h;
        let half_w = dst_w / 2;

        // Precompute integer source coordinate maps when scaling.
        let (r_off, g_off, b_off) = match format {
            PixelFormat::Bgra8 => (2usize, 1usize, 0usize),
            PixelFormat::Rgba8 => (0usize, 1usize, 2usize),
        };

        for dy in 0..dst_h {
            let sy = if same_size { dy } else { dy * src_h / dst_h };
            let row_start = sy * src_stride;
            let row = &src[row_start..];
            let y_row = &mut y_plane[dy * dst_w..(dy + 1) * dst_w];

            if same_size {
                for dx in 0..dst_w {
                    let p = dx * 4;
                    let r = row[p + r_off] as i32;
                    let g = row[p + g_off] as i32;
                    let b = row[p + b_off] as i32;
                    let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
                    y_row[dx] = y.clamp(0, 255) as u8;
                }
            } else {
                for dx in 0..dst_w {
                    let sx = dx * src_w / dst_w;
                    let p = sx * 4;
                    let r = row[p + r_off] as i32;
                    let g = row[p + g_off] as i32;
                    let b = row[p + b_off] as i32;
                    let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
                    y_row[dx] = y.clamp(0, 255) as u8;
                }
            }

            if (dy & 1) == 0 {
                let sy2 = if same_size {
                    (dy + 1).min(src_h - 1)
                } else {
                    ((dy + 1) * src_h / dst_h).min(src_h - 1)
                };
                let row2 = &src[sy2 * src_stride..];
                let uv_row = dy / 2;
                let u_out = &mut u_plane[uv_row * half_w..(uv_row + 1) * half_w];
                let v_out = &mut v_plane[uv_row * half_w..(uv_row + 1) * half_w];

                for hx in 0..half_w {
                    let dx0 = hx * 2;
                    let dx1 = dx0 + 1;
                    let (sx0, sx1) = if same_size {
                        (dx0, dx1)
                    } else {
                        (dx0 * src_w / dst_w, dx1 * src_w / dst_w)
                    };
                    let p00 = sx0 * 4;
                    let p01 = sx1 * 4;

                    let r = (row[p00 + r_off] as i32
                        + row[p01 + r_off] as i32
                        + row2[p00 + r_off] as i32
                        + row2[p01 + r_off] as i32)
                        >> 2;
                    let g = (row[p00 + g_off] as i32
                        + row[p01 + g_off] as i32
                        + row2[p00 + g_off] as i32
                        + row2[p01 + g_off] as i32)
                        >> 2;
                    let b = (row[p00 + b_off] as i32
                        + row[p01 + b_off] as i32
                        + row2[p00 + b_off] as i32
                        + row2[p01 + b_off] as i32)
                        >> 2;

                    let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                    let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                    u_out[hx] = u.clamp(0, 255) as u8;
                    v_out[hx] = v.clamp(0, 255) as u8;
                }
            }
        }

        (y_plane, u_plane, v_plane, dst_w, dst_h)
    }
}

impl Default for BgraToI420Converter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_and_downscales_even_dims() {
        let w = 128;
        let h = 72;
        let bgra = vec![200u8; w * h * 4];
        let mut conv = BgraToI420Converter::new();
        let (y, u, v, dw, dh) = conv.convert(&bgra, w, h, w * 4, PixelFormat::Bgra8, 64, 64);
        assert_eq!((dw, dh), (64, 36));
        assert_eq!(y.len(), 64 * 36);
        assert_eq!(u.len(), 32 * 18);
        assert_eq!(v.len(), 32 * 18);
    }
}

