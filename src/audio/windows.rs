use super::{AudioCapturer, AudioPlayer, AUDIO_SAMPLE_RATE};
use anyhow::{Context, Result};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

struct ComGuard;
impl ComGuard {
    fn init() -> Self {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        Self
    }
}

pub struct WindowsAudioCapturer {
    _com: ComGuard,
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    src_rate: u32,
    src_channels: u16,
    is_float: bool,
    bits_per_sample: u16,
    accum_stereo: Vec<i16>,
}

unsafe impl Send for WindowsAudioCapturer {}

impl WindowsAudioCapturer {
    pub fn new() -> Result<Self> {
        let com = ComGuard::init();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("MMDeviceEnumerator failed")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint failed")?;
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .context("Activate IAudioClient failed")?;
            let mix_fmt_ptr = audio_client.GetMixFormat().context("GetMixFormat failed")?;
            let mix_fmt = *mix_fmt_ptr;
            let src_rate = mix_fmt.nSamplesPerSec;
            let src_channels = mix_fmt.nChannels;
            let bits_per_sample = mix_fmt.wBitsPerSample;
            // WAVE_FORMAT_IEEE_FLOAT = 3, WAVE_FORMAT_EXTENSIBLE = 0xFFFE (usually float 32-bit in WASAPI mix format)
            let is_float = mix_fmt.wFormatTag == 3 || (mix_fmt.wFormatTag == 0xFFFE && bits_per_sample == 32);

            // 20ms buffer in 100ns units
            let hns_duration = 200_000i64;
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    hns_duration,
                    0,
                    mix_fmt_ptr,
                    None,
                )
                .context("WASAPI loopback Initialize failed")?;
            CoTaskMemFree(Some(mix_fmt_ptr as *const _));

            let capture_client: IAudioCaptureClient = audio_client
                .GetService()
                .context("GetService IAudioCaptureClient failed")?;
            audio_client.Start().context("WASAPI loopback Start failed")?;

            Ok(Self {
                _com: com,
                audio_client,
                capture_client,
                src_rate,
                src_channels,
                is_float,
                bits_per_sample,
                accum_stereo: Vec::with_capacity(2048),
            })
        }
    }
}

impl AudioCapturer for WindowsAudioCapturer {
    fn backend_name(&self) -> &'static str {
        "WASAPI(Loopback)"
    }

    fn read_frame(&mut self, out_pcm: &mut Vec<i16>) -> Result<bool> {
        let want_samples = super::AUDIO_SAMPLES_PER_CH * 2;
        for _ in 0..10 {
            if self.accum_stereo.len() >= want_samples {
                out_pcm.clear();
                out_pcm.extend_from_slice(&self.accum_stereo[..want_samples]);
                self.accum_stereo.drain(..want_samples);
                return Ok(true);
            }
            unsafe {
                let packet_len = self.capture_client.GetNextPacketSize().unwrap_or(0);
                if packet_len == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    continue;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture_client
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                    .context("WASAPI GetBuffer failed")?;

                let ch = self.src_channels.max(1) as usize;
                let frames_usize = frames as usize;

                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    self.accum_stereo.resize(self.accum_stereo.len() + frames_usize * 2, 0);
                } else if self.is_float && self.bits_per_sample == 32 {
                    let floats = std::slice::from_raw_parts(data_ptr as *const f32, frames_usize * ch);
                    convert_float_to_48k_stereo(floats, ch, self.src_rate, &mut self.accum_stereo);
                } else if self.bits_per_sample == 16 {
                    let ints = std::slice::from_raw_parts(data_ptr as *const i16, frames_usize * ch);
                    for f in 0..frames_usize {
                        let l = ints[f * ch];
                        let r = if ch >= 2 { ints[f * ch + 1] } else { l };
                        self.accum_stereo.push(l);
                        self.accum_stereo.push(r);
                    }
                }
                let _ = self.capture_client.ReleaseBuffer(frames);
            }
        }
        Ok(false)
    }
}

impl Drop for WindowsAudioCapturer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}

fn convert_float_to_48k_stereo(src: &[f32], ch: usize, src_rate: u32, out: &mut Vec<i16>) {
    let frames = src.len() / ch;
    if frames == 0 {
        return;
    }
    if src_rate == AUDIO_SAMPLE_RATE {
        for f in 0..frames {
            let l = (src[f * ch].clamp(-1.0, 1.0) * 32767.0) as i16;
            let r = if ch >= 2 {
                (src[f * ch + 1].clamp(-1.0, 1.0) * 32767.0) as i16
            } else {
                l
            };
            out.push(l);
            out.push(r);
        }
    } else {
        let dst_frames = (frames as u64 * AUDIO_SAMPLE_RATE as u64 / src_rate.max(1) as u64) as usize;
        for df in 0..dst_frames {
            let sf = (df * frames / dst_frames.max(1)).min(frames - 1);
            let l = (src[sf * ch].clamp(-1.0, 1.0) * 32767.0) as i16;
            let r = if ch >= 2 {
                (src[sf * ch + 1].clamp(-1.0, 1.0) * 32767.0) as i16
            } else {
                l
            };
            out.push(l);
            out.push(r);
        }
    }
}

pub struct WindowsAudioPlayer {
    _com: ComGuard,
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    buffer_frames: u32,
    dst_rate: u32,
    dst_channels: u16,
    is_float: bool,
}

unsafe impl Send for WindowsAudioPlayer {}

impl WindowsAudioPlayer {
    pub fn new() -> Result<Self> {
        let com = ComGuard::init();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let mix_fmt_ptr = audio_client.GetMixFormat()?;
            let mix_fmt: WAVEFORMATEX = *mix_fmt_ptr;
            let dst_rate = mix_fmt.nSamplesPerSec;
            let dst_channels = mix_fmt.nChannels;
            let is_float =
                mix_fmt.wFormatTag == 3 || (mix_fmt.wFormatTag == 0xFFFE && mix_fmt.wBitsPerSample == 32);

            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                300_000, // 30ms
                0,
                mix_fmt_ptr,
                None,
            )?;
            CoTaskMemFree(Some(mix_fmt_ptr as *const _));

            let buffer_frames = audio_client.GetBufferSize()?;
            let render_client: IAudioRenderClient = audio_client.GetService()?;
            audio_client.Start()?;
            Ok(Self {
                _com: com,
                audio_client,
                render_client,
                buffer_frames,
                dst_rate,
                dst_channels,
                is_float,
            })
        }
    }
}

impl AudioPlayer for WindowsAudioPlayer {
    fn backend_name(&self) -> &'static str {
        "WASAPI(Render)"
    }

    fn write_frame(&mut self, pcm: &[i16]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let src_frames = pcm.len() / 2;
        let out_frames = if self.dst_rate == AUDIO_SAMPLE_RATE {
            src_frames
        } else {
            (src_frames as u64 * self.dst_rate as u64 / AUDIO_SAMPLE_RATE as u64) as usize
        };
        if out_frames == 0 {
            return Ok(());
        }
        unsafe {
            let padding = self.audio_client.GetCurrentPadding().unwrap_or(0);
            let avail = self.buffer_frames.saturating_sub(padding) as usize;
            let to_write = out_frames.min(avail);
            if to_write == 0 {
                return Ok(());
            }
            let ptr = self.render_client.GetBuffer(to_write as u32)?;
            let ch = self.dst_channels.max(1) as usize;
            if self.is_float {
                let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, to_write * ch);
                for f in 0..to_write {
                    let sf = (f * src_frames / out_frames.max(1)).min(src_frames - 1);
                    let l = pcm[sf * 2] as f32 / 32768.0;
                    let r = pcm[sf * 2 + 1] as f32 / 32768.0;
                    dst[f * ch] = l;
                    if ch >= 2 {
                        dst[f * ch + 1] = r;
                    }
                    for c in 2..ch {
                        dst[f * ch + c] = 0.0;
                    }
                }
            } else {
                let dst = std::slice::from_raw_parts_mut(ptr as *mut i16, to_write * ch);
                for f in 0..to_write {
                    let sf = (f * src_frames / out_frames.max(1)).min(src_frames - 1);
                    dst[f * ch] = pcm[sf * 2];
                    if ch >= 2 {
                        dst[f * ch + 1] = pcm[sf * 2 + 1];
                    }
                    for c in 2..ch {
                        dst[f * ch + c] = 0;
                    }
                }
            }
            self.render_client.ReleaseBuffer(to_write as u32, 0)?;
        }
        Ok(())
    }
}

impl Drop for WindowsAudioPlayer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}

