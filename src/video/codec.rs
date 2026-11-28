use anyhow::{bail, Context, Result};
use egui::{Color32, ColorImage};
use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange,
    RateControlMode, SpsPpsStrategy, UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};
use openh264::{OpenH264API, Timestamp};
use std::time::Instant;

pub struct VideoEncoder {
    encoder: Encoder,
    bitrate_kbps: u32,
    fps: u16,
    width: usize,
    height: usize,
    force_next_idr: bool,
    start_time: Instant,
    last_ts_ms: u64,
}

impl VideoEncoder {
    pub fn new(bitrate_kbps: u32, fps: u16) -> Result<Self> {
        let encoder = Self::build_encoder(bitrate_kbps, fps)?;
        Ok(Self {
            encoder,
            bitrate_kbps,
            fps,
            width: 0,
            height: 0,
            force_next_idr: true,
            start_time: Instant::now(),
            last_ts_ms: 0,
        })
    }

    fn build_encoder(bitrate_kbps: u32, fps: u16) -> Result<Encoder> {
        let bps = bitrate_kbps.saturating_mul(1000).clamp(500_000, 60_000_000);
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8) as u16;
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps))
            .max_frame_rate(FrameRate::from_hz(fps.max(15) as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(false)
            .num_threads(threads)
            .usage_type(UsageType::CameraVideoRealTime)
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .complexity(Complexity::Low)
            .background_detection(false)
            .scene_change_detect(false)
            .adaptive_quantization(false)
            .qp(QpRange::new(26, 46))
            .intra_frame_period(IntraFramePeriod::from_num_frames((fps as u32) * 2))
            .debug(false);

        Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("failed to initialize OpenH264 encoder")
    }

    pub fn update_params(&mut self, bitrate_kbps: u32, fps: u16) -> Result<()> {
        if self.bitrate_kbps != bitrate_kbps || self.fps != fps {
            self.encoder = Self::build_encoder(bitrate_kbps, fps)?;
            self.bitrate_kbps = bitrate_kbps;
            self.fps = fps;
            self.width = 0;
            self.height = 0;
            self.force_next_idr = true;
            self.start_time = Instant::now();
            self.last_ts_ms = 0;
        }
        Ok(())
    }

    pub fn request_keyframe(&mut self) {
        self.force_next_idr = true;
    }

    /// Encodes an I420 frame into Annex-B H.264 bytes and returns `(encoded_bytes, is_keyframe)`.
    /// Returns an empty vector if the encoder skipped the frame.
    pub fn encode_i420(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        width: usize,
        height: usize,
        force_idr: bool,
    ) -> Result<(Vec<u8>, bool)> {
        if width < 2 || height < 2 || (width & 1) != 0 || (height & 1) != 0 {
            bail!("invalid even dimensions {width}x{height} for H.264");
        }
        if self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.force_next_idr = true;
        }
        if force_idr || self.force_next_idr {
            self.encoder.force_intra_frame();
            self.force_next_idr = false;
        }

        let ts_ms = (self.start_time.elapsed().as_millis() as u64).max(self.last_ts_ms + 1);
        self.last_ts_ms = ts_ms;

        let slices = YUVSlices::new((y, u, v), (width, height), (width, width / 2, width / 2));
        let bs = self
            .encoder
            .encode_at(&slices, Timestamp::from_millis(ts_ms))
            .context("OpenH264 encode failed")?;

        let ft = bs.frame_type();
        if matches!(ft, FrameType::Skip | FrameType::Invalid) {
            return Ok((Vec::new(), false));
        }

        let is_keyframe = matches!(ft, FrameType::IDR | FrameType::I);
        let mut out = Vec::with_capacity(16 * 1024);
        bs.write_vec(&mut out);
        Ok((out, is_keyframe))
    }
}

/// Splits an Annex-B bitstream cleanly on both 4-byte (`00 00 00 01`) and 3-byte (`00 00 01`)
/// start codes without leaving stray `0x00` bytes on the preceding NAL unit.
fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::with_capacity(4);
    let mut i = 0;
    while i + 3 <= data.len() {
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push(i);
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let s = starts[idx];
        let e = if idx + 1 < starts.len() {
            starts[idx + 1]
        } else {
            data.len()
        };
        if e > s {
            out.push(&data[s..e]);
        }
    }
    out
}

pub struct VideoDecoder {
    decoder: Decoder,
    rgba_scratch: Vec<u8>,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        let cfg = DecoderConfig::new()
            .flush_after_decode(Flush::NoFlush)
            .debug(false);
        let decoder = Decoder::with_api_config(OpenH264API::from_source(), cfg)
            .context("failed to initialize OpenH264 decoder")?;
        Ok(Self {
            decoder,
            rgba_scratch: Vec::new(),
        })
    }

    pub fn decode_into_color_image(&mut self, annex_b: &[u8]) -> Result<Option<ColorImage>> {
        if annex_b.is_empty() {
            return Ok(None);
        }

        let nals = split_annex_b_nals(annex_b);
        if nals.len() <= 1 {
            let yuv_opt = self
                .decoder
                .decode(annex_b)
                .map_err(|e| anyhow::anyhow!("OpenH264 decode failed: {e}"))?;
            return Ok(yuv_opt.and_then(|y| Self::yuv_to_color_image(&y, &mut self.rgba_scratch)));
        }

        let mut last_img = None;
        let mut last_err = None;
        for nal in nals {
            match self.decoder.decode(nal) {
                Ok(Some(yuv)) => {
                    if let Some(img) = Self::yuv_to_color_image(&yuv, &mut self.rgba_scratch) {
                        last_img = Some(img);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    last_err = Some(anyhow::anyhow!("OpenH264 NAL decode failed: {e}"));
                }
            }
        }
        if last_img.is_none() {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        Ok(last_img)
    }

    fn yuv_to_color_image(
        yuv: &openh264::decoder::DecodedYUV<'_>,
        rgba_scratch: &mut Vec<u8>,
    ) -> Option<ColorImage> {
        let (w, h) = yuv.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let need = w * h * 4;
        if rgba_scratch.len() != need {
            rgba_scratch.resize(need, 255);
        }
        yuv.write_rgba8(rgba_scratch);
        let pixels = rgba_scratch
            .chunks_exact(4)
            .map(|c| Color32::from_rgba_premultiplied(c[0], c[1], c[2], c[3]))
            .collect();
        Some(ColorImage {
            size: [w, h],
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::yuv::{BgraToI420Converter, PixelFormat};

    #[test]
    fn h264_encode_decode_roundtrip() {
        let w = 320;
        let h = 180;
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                bgra[idx] = (x * 2) as u8;
                bgra[idx + 1] = (y * 2) as u8;
                bgra[idx + 2] = 180;
                bgra[idx + 3] = 255;
            }
        }

        let mut conv = BgraToI420Converter::new();
        let (y, u, v, dw, dh) = conv.convert(&bgra, w, h, w * 4, PixelFormat::Bgra8, 1280, 720);

        let mut enc = VideoEncoder::new(4000, 60).unwrap();
        let mut dec = VideoDecoder::new().unwrap();

        let (bitstream, is_idr) = enc.encode_i420(y, u, v, dw, dh, true).unwrap();
        assert!(is_idr);
        assert!(!bitstream.is_empty());

        let img = dec.decode_into_color_image(&bitstream).unwrap().unwrap();
        assert_eq!(img.size, [w, h]);
        assert_eq!(img.pixels.len(), w * h);
    }

    #[test]
    fn h264_1080p_high_entropy_large_idr_decodes_100pct() {
        let w = 1920usize;
        let h = 1080usize;
        let mut bgra = vec![0u8; w * h * 4];
        // Build high-entropy desktop-like texture so IDR is >50 KB
        let mut rng: u32 = 0x1234_5678;
        for y in 0..h {
            for x in 0..w {
                let p = (y * w + x) * 4;
                if (x & 15) == 0 || (y & 15) == 0 {
                    bgra[p] = 230;
                    bgra[p + 1] = 230;
                    bgra[p + 2] = 230;
                } else {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    bgra[p] = ((rng >> 0) & 0x7f) as u8;
                    bgra[p + 1] = ((rng >> 8) & 0x7f) as u8;
                    bgra[p + 2] = ((rng >> 16) & 0x7f) as u8;
                }
                bgra[p + 3] = 255;
            }
        }

        let mut conv = BgraToI420Converter::new();
        let mut enc = VideoEncoder::new(10_000, 60).unwrap();
        let mut dec = VideoDecoder::new().unwrap();

        let mut yuv_ns = 0u128;
        let mut enc_ns = 0u128;
        let mut dec_ns = 0u128;
        let mut encoded_ok = 0usize;
        let mut decoded_ok = 0usize;
        let mut idr_bytes = 0usize;

        for f in 0..30usize {
            let bx = (f * 40) % (w - 160);
            let by = (f * 24) % (h - 160);
            for yy in by..by + 160 {
                let row = yy * w * 4;
                for xx in bx..bx + 160 {
                    let p = row + xx * 4;
                    bgra[p] = ((f * 13) & 0xff) as u8;
                    bgra[p + 1] = 220;
                    bgra[p + 2] = 240;
                    bgra[p + 3] = 255;
                }
            }

            let t0 = Instant::now();
            let (y, u, v, dw, dh) =
                conv.convert(&bgra, w, h, w * 4, PixelFormat::Bgra8, 1920, 1080);
            yuv_ns += t0.elapsed().as_nanos();

            let t1 = Instant::now();
            let (bs, is_idr) = enc.encode_i420(y, u, v, dw, dh, f == 0).unwrap();
            enc_ns += t1.elapsed().as_nanos();
            if is_idr && idr_bytes == 0 {
                idr_bytes = bs.len();
            }

            if !bs.is_empty() {
                encoded_ok += 1;
                let t2 = Instant::now();
                if let Some(img) = dec.decode_into_color_image(&bs).unwrap() {
                    assert_eq!(img.size, [w, h]);
                    decoded_ok += 1;
                }
                dec_ns += t2.elapsed().as_nanos();
            }
        }

        let yuv_ms = (yuv_ns as f64 / 30.0) / 1e6;
        let enc_ms = (enc_ns as f64 / 30.0) / 1e6;
        let dec_ms = (dec_ns as f64 / 30.0) / 1e6;
        let effective_fps = 1000.0 / (yuv_ms + enc_ms).max(0.01);
        println!(
            "1080p high-entropy benchmark: idr_bytes={idr_bytes}, encoded={encoded_ok}/30, decoded={decoded_ok}/30, yuv_ms={yuv_ms:.2}, enc_ms={enc_ms:.2}, dec_ms={dec_ms:.2}, effective_fps={effective_fps:.1}"
        );
        assert!(idr_bytes > 40_000, "IDR should be large (>40KB), got {idr_bytes}");
        assert_eq!(encoded_ok, 30, "encoder skipped frames!");
        assert_eq!(decoded_ok, 30, "decoder missed frames!");
    }
}
