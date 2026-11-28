pub mod adpcm;
pub mod jitter;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;

use anyhow::Result;
use std::f32::consts::PI;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
/// 10 ms at 48 kHz
pub const AUDIO_SAMPLES_PER_CH: usize = 480;

pub trait AudioCapturer: Send {
    fn backend_name(&self) -> &'static str;
    /// Blocks briefly up to ~20ms to read `AUDIO_SAMPLES_PER_CH` interleaved stereo i16 samples.
    fn read_frame(&mut self, out_pcm: &mut Vec<i16>) -> Result<bool>;
}

pub trait AudioPlayer: Send {
    fn backend_name(&self) -> &'static str;
    fn write_frame(&mut self, pcm: &[i16]) -> Result<()>;
}

/// Synthetic sine-wave capturer for testing audio transport end-to-end without hardware.
pub struct MockAudioCapturer {
    phase: f32,
}

impl MockAudioCapturer {
    pub fn new() -> Self {
        Self { phase: 0.0 }
    }
}

impl Default for MockAudioCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioCapturer for MockAudioCapturer {
    fn backend_name(&self) -> &'static str {
        "MockAudio(440Hz)"
    }

    fn read_frame(&mut self, out_pcm: &mut Vec<i16>) -> Result<bool> {
        out_pcm.clear();
        out_pcm.reserve(AUDIO_SAMPLES_PER_CH * 2);
        let step = 2.0 * PI * 440.0 / AUDIO_SAMPLE_RATE as f32;
        for _ in 0..AUDIO_SAMPLES_PER_CH {
            let s = (self.phase.sin() * 6000.0) as i16;
            out_pcm.push(s);
            out_pcm.push(s);
            self.phase = (self.phase + step) % (2.0 * PI);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        Ok(true)
    }
}

pub fn create_audio_capturer(use_mock: bool) -> Result<Box<dyn AudioCapturer>> {
    if use_mock {
        return Ok(Box::new(MockAudioCapturer::new()));
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::LinuxAudioCapturer::new()?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsAudioCapturer::new()?))
    }
}

pub fn create_audio_player() -> Result<Box<dyn AudioPlayer>> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::LinuxAudioPlayer::new()?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsAudioPlayer::new()?))
    }
}

