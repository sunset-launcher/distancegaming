use super::{FrameMeta, ScreenCapturer};
use crate::video::yuv::PixelFormat;
use anyhow::Result;

/// Animated synthetic test-pattern capturer for testing and headless benchmarks.
pub struct MockCapturer {
    width: usize,
    height: usize,
    tick: u32,
}

impl MockCapturer {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            tick: 0,
        }
    }
}

impl ScreenCapturer for MockCapturer {
    fn backend_name(&self) -> &'static str {
        "MockPattern"
    }

    fn capture_frame(&mut self, out_buf: &mut Vec<u8>) -> Result<Option<FrameMeta>> {
        let w = self.width;
        let h = self.height;
        let stride = w * 4;
        let need = stride * h;
        if out_buf.len() != need {
            out_buf.resize(need, 255);
        }

        let t = self.tick;
        self.tick = self.tick.wrapping_add(1);
        let box_x = ((t as usize * 7) % (w - 80)).max(0);
        let box_y = ((t as usize * 5) % (h - 80)).max(0);

        for y in 0..h {
            let row = &mut out_buf[y * stride..(y + 1) * stride];
            let in_y = y >= box_y && y < box_y + 80;
            for x in 0..w {
                let p = x * 4;
                if in_y && x >= box_x && x < box_x + 80 {
                    // Bright moving square (BGRA)
                    row[p] = 40;
                    row[p + 1] = 240;
                    row[p + 2] = 250;
                    row[p + 3] = 255;
                } else {
                    row[p] = ((x + t as usize) & 0xFF) as u8;
                    row[p + 1] = ((y + (t as usize / 2)) & 0xFF) as u8;
                    row[p + 2] = 60;
                    row[p + 3] = 255;
                }
            }
        }

        Ok(Some(FrameMeta {
            width: w,
            height: h,
            stride,
            format: PixelFormat::Bgra8,
        }))
    }
}

