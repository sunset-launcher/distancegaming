use super::{AudioCapturer, AudioPlayer, AUDIO_SAMPLES_PER_CH};
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

fn detect_default_monitor() -> Option<String> {
    let out = Command::new("pactl")
        .args(["get-default-sink"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sink.is_empty() {
        None
    } else {
        Some(format!("{sink}.monitor"))
    }
}

pub struct LinuxAudioCapturer {
    child: Child,
    stdout: ChildStdout,
    backend: &'static str,
    raw_buf: Vec<u8>,
}

impl LinuxAudioCapturer {
    pub fn new() -> Result<Self> {
        let monitor = detect_default_monitor();

        let try_parec = || -> Result<(Child, &'static str)> {
            let mut cmd = Command::new("parec");
            cmd.args([
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10",
            ]);
            if let Some(ref dev) = monitor {
                cmd.arg(format!("--device={dev}"));
            }
            cmd.stdout(Stdio::piped()).stderr(Stdio::null());
            let child = cmd.spawn().context("spawn parec")?;
            Ok((child, "PulseAudio(parec monitor)"))
        };

        let try_pw = || -> Result<(Child, &'static str)> {
            let mut cmd = Command::new("pw-record");
            cmd.args([
                "--format=s16",
                "--rate=48000",
                "--channels=2",
                "-P",
                "{ stream.capture.sink=true }",
                "-",
            ]);
            cmd.stdout(Stdio::piped()).stderr(Stdio::null());
            let child = cmd.spawn().context("spawn pw-record")?;
            Ok((child, "PipeWire(pw-record)"))
        };

        let (mut child, backend) = try_parec().or_else(|_| try_pw())?;
        let stdout = child
            .stdout
            .take()
            .context("audio capture child stdout missing")?;

        Ok(Self {
            child,
            stdout,
            backend,
            raw_buf: vec![0u8; AUDIO_SAMPLES_PER_CH * 2 * 2],
        })
    }
}

impl AudioCapturer for LinuxAudioCapturer {
    fn backend_name(&self) -> &'static str {
        self.backend
    }

    fn read_frame(&mut self, out_pcm: &mut Vec<i16>) -> Result<bool> {
        self.stdout
            .read_exact(&mut self.raw_buf)
            .context("audio capture stream closed")?;
        out_pcm.clear();
        out_pcm.reserve(AUDIO_SAMPLES_PER_CH * 2);
        for chunk in self.raw_buf.chunks_exact(2) {
            out_pcm.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(true)
    }
}

impl Drop for LinuxAudioCapturer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct LinuxAudioPlayer {
    child: Child,
    stdin: ChildStdin,
    backend: &'static str,
    raw_buf: Vec<u8>,
}

impl LinuxAudioPlayer {
    pub fn new() -> Result<Self> {
        let try_pacat = || -> Result<(Child, &'static str)> {
            let mut cmd = Command::new("pacat");
            cmd.args([
                "--playback",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=15",
            ]);
            cmd.stdin(Stdio::piped()).stderr(Stdio::null());
            let child = cmd.spawn().context("spawn pacat")?;
            Ok((child, "PulseAudio(pacat)"))
        };

        let try_pw = || -> Result<(Child, &'static str)> {
            let mut cmd = Command::new("pw-play");
            cmd.args(["--format=s16", "--rate=48000", "--channels=2", "-"]);
            cmd.stdin(Stdio::piped()).stderr(Stdio::null());
            let child = cmd.spawn().context("spawn pw-play")?;
            Ok((child, "PipeWire(pw-play)"))
        };

        let (mut child, backend) = try_pacat().or_else(|_| try_pw())?;
        let stdin = child
            .stdin
            .take()
            .context("audio player child stdin missing")?;
        Ok(Self {
            child,
            stdin,
            backend,
            raw_buf: Vec::with_capacity(AUDIO_SAMPLES_PER_CH * 4),
        })
    }
}

impl AudioPlayer for LinuxAudioPlayer {
    fn backend_name(&self) -> &'static str {
        self.backend
    }

    fn write_frame(&mut self, pcm: &[i16]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.raw_buf.clear();
        self.raw_buf.reserve(pcm.len() * 2);
        for &s in pcm {
            self.raw_buf.extend_from_slice(&s.to_le_bytes());
        }
        if let Err(e) = self.stdin.write_all(&self.raw_buf) {
            bail!("audio playback write failed: {e}");
        }
        Ok(())
    }
}

impl Drop for LinuxAudioPlayer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

