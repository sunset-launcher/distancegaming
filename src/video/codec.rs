use anyhow::{bail, Context, Result};
use egui::{Color32, ColorImage};
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange,
    RateControlMode, SpsPpsStrategy, UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};
use openh264::OpenH264API;

pub struct VideoEncoder {
    encoder: Encoder,
    bitrate_kbps: u32,
    fps: u16,
    width: usize,
    height: usize,
    force_next_idr: bool,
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
            .skip_frames(true)
            .num_threads(threads)
            .max_slice_len(14_000)
            .usage_type(UsageType::CameraVideoRealTime)
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .complexity(Complexity::Low)
            .background_detection(false)
            .scene_change_detect(false)
            .adaptive_quantization(false)
            .qp(QpRange::new(22, 42))
            .intra_frame_period(IntraFramePeriod::from_num_frames((fps as u32) * 5))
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
        }
        Ok(())
    }

    pub fn request_keyframe(&mut self) {
        self.force_next_idr = true;
    }

    /// Encodes an I420 frame into Annex-B H.264 bytes and returns `(encoded_bytes, is_keyframe)`.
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

        let slices = YUVSlices::new((y, u, v), (width, height), (width, width / 2, width / 2));
        let bs = self
            .encoder
            .encode(&slices)
            .context("OpenH264 encode failed")?;
        let is_keyframe = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        let mut out = Vec::with_capacity(16 * 1024);
        bs.write_vec(&mut out);
        Ok((out, is_keyframe))
    }
}

pub struct VideoDecoder {
    decoder: Decoder,
    rgba_scratch: Vec<u8>,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        let cfg = DecoderConfig::new().debug(false);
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

        if let Ok(Some(yuv)) = self.decoder.decode(annex_b) {
            return Ok(Self::yuv_to_color_image(&yuv, &mut self.rgba_scratch));
        }

        let mut last_img = None;
        for nal in openh264::nal_units(annex_b) {
            if let Ok(Some(yuv)) = self.decoder.decode(nal) {
                if let Some(img) = Self::yuv_to_color_image(&yuv, &mut self.rgba_scratch) {
                    last_img = Some(img);
                }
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
}
