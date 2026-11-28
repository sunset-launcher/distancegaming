use openh264::formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer, YUVSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8,
    Rgba8,
}

/// Reusable BGRA/RGBA -> planar I420 converter.
/// Uses `openh264`'s SIMD converter directly on native 1:1 packed buffers,
/// and cached X/Y lookup tables (zero inner-loop divisions) when downscaling.
pub struct BgraToI420Converter {
    simd_yuv: Option<YUVBuffer>,
    scaled_buf: Vec<u8>,
    width: usize,
    height: usize,
    using_simd: bool,
    cached_dims: (usize, usize, usize, usize, usize),
    x_lut: Vec<usize>,
    y_lut: Vec<usize>,
}

impl BgraToI420Converter {
    pub fn new() -> Self {
        Self {
            simd_yuv: None,
            scaled_buf: Vec::new(),
            width: 0,
            height: 0,
            using_simd: false,
            cached_dims: (0, 0, 0, 0, 0),
            x_lut: Vec::new(),
            y_lut: Vec::new(),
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

        // Fast SIMD path when dimensions are already even and packed without downscale
        if dst_w == src_w && dst_h == src_h && src_stride == src_w * 4 && src.len() >= dst_w * dst_h * 4 {
            let need_new = self
                .simd_yuv
                .as_ref()
                .is_none_or(|b| b.dimensions() != (dst_w, dst_h));
            if need_new {
                self.simd_yuv = Some(YUVBuffer::new(dst_w, dst_h));
            }
            let yuv = self.simd_yuv.as_mut().unwrap();
            let packed = &src[..dst_w * dst_h * 4];
            match format {
                PixelFormat::Bgra8 => yuv.read_bgra8(BgraSliceU8::new(packed, (dst_w, dst_h))),
                PixelFormat::Rgba8 => yuv.read_rgba8(RgbaSliceU8::new(packed, (dst_w, dst_h))),
            }
            self.using_simd = true;
            return self.planes();
        }

        self.using_simd = false;
        let y_len = dst_w * dst_h;
        let uv_len = y_len / 4;
        let total = y_len + 2 * uv_len;
        if self.scaled_buf.len() != total {
            self.scaled_buf.resize(total, 0);
        }

        let dims_key = (src_w, src_h, src_stride, dst_w, dst_h);
        if self.cached_dims != dims_key {
            self.cached_dims = dims_key;
            self.x_lut.clear();
            self.x_lut.reserve(dst_w);
            for dx in 0..dst_w {
                self.x_lut.push((dx * src_w / dst_w) * 4);
            }
            self.y_lut.clear();
            self.y_lut.reserve(dst_h);
            for dy in 0..dst_h {
                self.y_lut.push((dy * src_h / dst_h) * src_stride);
            }
        }

        let (y_plane, uv_buf) = self.scaled_buf.split_at_mut(y_len);
        let (u_plane, v_plane) = uv_buf.split_at_mut(uv_len);
        let half_w = dst_w / 2;

        let (r_off, g_off, b_off) = match format {
            PixelFormat::Bgra8 => (2usize, 1usize, 0usize),
            PixelFormat::Rgba8 => (0usize, 1usize, 2usize),
        };

        for dy in 0..dst_h {
            let row = &src[self.y_lut[dy]..];
            let y_row = &mut y_plane[dy * dst_w..(dy + 1) * dst_w];

            for (dx, &p) in self.x_lut.iter().enumerate() {
                let r = row[p + r_off] as i32;
                let g = row[p + g_off] as i32;
                let b = row[p + b_off] as i32;
                y_row[dx] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
            }

            if (dy & 1) == 0 {
                let row2 = &src[self.y_lut[(dy + 1).min(dst_h - 1)]..];
                let uv_row = dy >> 1;
                let u_out = &mut u_plane[uv_row * half_w..(uv_row + 1) * half_w];
                let v_out = &mut v_plane[uv_row * half_w..(uv_row + 1) * half_w];

                for hx in 0..half_w {
                    let p0 = self.x_lut[hx * 2];
                    let p1 = self.x_lut[hx * 2 + 1];

                    let r = (row[p0 + r_off] as i32
                        + row[p1 + r_off] as i32
                        + row2[p0 + r_off] as i32
                        + row2[p1 + r_off] as i32)
                        >> 2;
                    let g = (row[p0 + g_off] as i32
                        + row[p1 + g_off] as i32
                        + row2[p0 + g_off] as i32
                        + row2[p1 + g_off] as i32)
                        >> 2;
                    let b = (row[p0 + b_off] as i32
                        + row[p1 + b_off] as i32
                        + row2[p0 + b_off] as i32
                        + row2[p1 + b_off] as i32)
                        >> 2;

                    u_out[hx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                    v_out[hx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                }
            }
        }

        self.planes()
    }

    pub fn planes(&self) -> (&[u8], &[u8], &[u8], usize, usize) {
        if self.using_simd {
            let yuv = self.simd_yuv.as_ref().unwrap();
            (yuv.y(), yuv.u(), yuv.v(), self.width, self.height)
        } else {
            let y_len = self.width * self.height;
            let uv_len = y_len / 4;
            let y = &self.scaled_buf[..y_len];
            let u = &self.scaled_buf[y_len..y_len + uv_len];
            let v = &self.scaled_buf[y_len + uv_len..];
            (y, u, v, self.width, self.height)
        }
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

    #[test]
    fn converts_unscaled_via_simd_path() {
        let w = 128;
        let h = 72;
        let rgba = vec![150u8; w * h * 4];
        let mut conv = BgraToI420Converter::new();
        let (y, u, v, dw, dh) = conv.convert(&rgba, w, h, w * 4, PixelFormat::Rgba8, 1920, 1080);
        assert_eq!((dw, dh), (128, 72));
        assert_eq!(y.len(), 128 * 72);
        assert_eq!(u.len(), 64 * 36);
        assert_eq!(v.len(), 64 * 36);
    }
}
