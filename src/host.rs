use crate::audio::{
    adpcm::encode_stereo_ima_adpcm, create_audio_capturer, AudioCapturer, AUDIO_CHANNELS,
    AUDIO_SAMPLES_PER_CH, AUDIO_SAMPLE_RATE,
};
use crate::capture::{create_capturer, FrameMeta, ScreenCapturer};
use crate::config::{HostConfig, StreamSettings};
use crate::crypto::{derive_session_keys, fill_random, random_u32, verify_auth_tag, SessionCipher};
use crate::fec::encode_frame_fec;
use crate::input::{create_injector, InputInjector};
use crate::net::create_tuned_udp_socket;
use crate::protocol::{
    encode_handshake, inspect_datagram, open_session_message, seal_session_message,
    DecodedDatagram, HandshakePacket, SessionMessage, PROTOCOL_VERSION,
};
use crate::video::codec::VideoEncoder;
use crate::video::yuv::BgraToI420Converter;
use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct HostStatsSnapshot {
    pub local_addr: String,
    pub capture_backend: String,
    pub input_backend: String,
    pub audio_backend: String,
    pub connected_client: Option<String>,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub frames_sent: u64,
    pub packets_sent: u64,
}

struct PendingChallenge {
    session_id: u32,
    salt: [u8; 16],
    host_nonce: [u8; 16],
    created_at: Instant,
}

struct ActiveSession {
    session_id: u32,
    peer_addr: SocketAddr,
    cipher: Arc<SessionCipher>,
    settings: StreamSettings,
    last_seen: Instant,
}

struct CaptureSlot {
    buf: Vec<u8>,
    meta: Option<FrameMeta>,
    settings: StreamSettings,
    peer_addr: Option<SocketAddr>,
    session_id: u32,
    cipher: Option<Arc<SessionCipher>>,
    ready: bool,
    closed: bool,
}

struct HostShared {
    password: String,
    active: RwLock<Option<ActiveSession>>,
    stop: AtomicBool,
    force_idr: AtomicBool,
    capture_slot: (Mutex<CaptureSlot>, Condvar),
    capture_backend: String,
    input_backend: String,
    audio_backend: String,
    fps_x10: AtomicU32,
    kbps: AtomicU32,
    frames_sent: AtomicU64,
    packets_sent: AtomicU64,
}

pub struct HostEngine {
    local_addr: SocketAddr,
    shared: Arc<HostShared>,
    threads: Vec<JoinHandle<()>>,
}

impl HostEngine {
    pub fn start(config: HostConfig) -> Result<Self> {
        let capturer = create_capturer(config.monitor_index, config.use_mock_capture)?;
        let injector = create_injector();
        let audio = if config.settings.audio_enabled {
            match create_audio_capturer(config.use_mock_capture) {
                Ok(a) => Some(a),
                Err(e) => {
                    tracing::warn!("Audio capture unavailable ({e}); continuing video-only");
                    None
                }
            }
        } else {
            None
        };
        Self::start_custom(config, capturer, injector, audio)
    }

    pub fn start_custom(
        config: HostConfig,
        capturer: Box<dyn ScreenCapturer>,
        injector: Box<dyn InputInjector>,
        audio_capturer: Option<Box<dyn AudioCapturer>>,
    ) -> Result<Self> {
        let bind_addr: SocketAddr = format!("{}:{}", config.bind_ip, config.port)
            .parse()
            .context("invalid host bind address")?;
        let sock = Arc::new(create_tuned_udp_socket(bind_addr)?);
        let local_addr = sock.local_addr()?;

        let capture_backend = capturer.backend_name().to_string();
        let input_backend = injector.backend_name().to_string();
        let audio_backend = audio_capturer
            .as_ref()
            .map(|a| a.backend_name().to_string())
            .unwrap_or_else(|| "Disabled".to_string());

        let default_settings = config.settings.sanitized();
        let shared = Arc::new(HostShared {
            password: config.password.clone(),
            active: RwLock::new(None),
            stop: AtomicBool::new(false),
            force_idr: AtomicBool::new(true),
            capture_slot: (
                Mutex::new(CaptureSlot {
                    buf: Vec::with_capacity(1920 * 1080 * 4),
                    meta: None,
                    settings: default_settings,
                    peer_addr: None,
                    session_id: 0,
                    cipher: None,
                    ready: false,
                    closed: false,
                }),
                Condvar::new(),
            ),
            capture_backend,
            input_backend,
            audio_backend,
            fps_x10: AtomicU32::new(0),
            kbps: AtomicU32::new(0),
            frames_sent: AtomicU64::new(0),
            packets_sent: AtomicU64::new(0),
        });

        let mut threads = Vec::new();

        // 1. UDP Receive & Control Thread
        {
            let sock = Arc::clone(&sock);
            let shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name("dg-host-rx".into())
                .spawn(move || {
                    host_rx_loop(sock, shared, injector, default_settings);
                })?;
            threads.push(handle);
        }

        // 2a. Screen Capture Thread
        {
            let shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name("dg-host-cap".into())
                .spawn(move || {
                    host_capture_loop(shared, capturer);
                })?;
            threads.push(handle);
        }

        // 2b. Video Encode + FEC + UDP Send Thread (runs concurrently with capture)
        {
            let sock = Arc::clone(&sock);
            let shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name("dg-host-enc".into())
                .spawn(move || {
                    host_encode_loop(sock, shared, default_settings);
                })?;
            threads.push(handle);
        }

        // 3. Audio Capture + Encode + Send Thread
        if let Some(audio) = audio_capturer {
            let sock = Arc::clone(&sock);
            let shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name("dg-host-audio".into())
                .spawn(move || {
                    host_audio_loop(sock, shared, audio);
                })?;
            threads.push(handle);
        }

        tracing::info!(
            "Host started on UDP {} (capture={}, input={}, audio={})",
            local_addr,
            shared.capture_backend,
            shared.input_backend,
            shared.audio_backend
        );

        Ok(Self {
            local_addr,
            shared,
            threads,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn stats(&self) -> HostStatsSnapshot {
        let client = self
            .shared
            .active
            .read()
            .as_ref()
            .map(|s| s.peer_addr.to_string());
        HostStatsSnapshot {
            local_addr: self.local_addr.to_string(),
            capture_backend: self.shared.capture_backend.clone(),
            input_backend: self.shared.input_backend.clone(),
            audio_backend: self.shared.audio_backend.clone(),
            connected_client: client,
            fps: self.shared.fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
            bitrate_kbps: self.shared.kbps.load(Ordering::Relaxed),
            frames_sent: self.shared.frames_sent.load(Ordering::Relaxed),
            packets_sent: self.shared.packets_sent.load(Ordering::Relaxed),
        }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let (lock, cv) = &self.shared.capture_slot;
        lock.lock().closed = true;
        cv.notify_all();
    }
}

impl Drop for HostEngine {
    fn drop(&mut self) {
        self.stop();
        // Send Disconnect best-effort if connected
        if let Some(sess) = self.shared.active.read().as_ref() {
            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                let mut plain = Vec::new();
                let mut ct = Vec::new();
                let mut pkt = Vec::new();
                if seal_session_message(
                    &sess.cipher,
                    sess.session_id,
                    &SessionMessage::Disconnect,
                    &mut plain,
                    &mut ct,
                    &mut pkt,
                )
                .is_ok()
                {
                    let _ = sock.send_to(&pkt, sess.peer_addr);
                }
            }
        }
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn host_rx_loop(
    sock: Arc<UdpSocket>,
    shared: Arc<HostShared>,
    mut injector: Box<dyn InputInjector>,
    default_settings: StreamSettings,
) {
    let mut buf = [0u8; 2048];
    let mut challenges: HashMap<SocketAddr, PendingChallenge> = HashMap::new();
    let mut seen_input_seqs: VecDeque<u32> = VecDeque::with_capacity(256);
    let mut out_hs = Vec::with_capacity(128);
    let mut plain = Vec::with_capacity(64);
    let mut ct = Vec::with_capacity(96);
    let mut pkt = Vec::with_capacity(128);

    let tx_lock = Mutex::new(());

    while !shared.stop.load(Ordering::Relaxed) {
        // Expire idle session after 6s without client packets
        {
            let mut active = shared.active.write();
            if let Some(ref s) = *active {
                if s.last_seen.elapsed() > Duration::from_secs(6) {
                    tracing::info!("Client {} timed out", s.peer_addr);
                    *active = None;
                }
            }
        }

        let (n, peer) = match sock.recv_from(&mut buf) {
            Ok(res) => res,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => continue,
        };

        let Ok(decoded) = inspect_datagram(&buf[..n]) else {
            continue;
        };

        match decoded {
            DecodedDatagram::Handshake(hs) => match hs {
                HandshakePacket::Hello {
                    version,
                    client_nonce: _,
                } => {
                    if version != PROTOCOL_VERSION {
                        encode_handshake(
                            &HandshakePacket::Reject {
                                reason: format!("Protocol version mismatch ({version})"),
                            },
                            &mut out_hs,
                        );
                        let _ = sock.send_to(&out_hs, peer);
                        continue;
                    }
                    if challenges.len() > 32 {
                        challenges.retain(|_, c| c.created_at.elapsed() < Duration::from_secs(10));
                    }
                    let session_id = random_u32();
                    let mut salt = [0u8; 16];
                    let mut host_nonce = [0u8; 16];
                    let _ = fill_random(&mut salt);
                    let _ = fill_random(&mut host_nonce);
                    challenges.insert(
                        peer,
                        PendingChallenge {
                            session_id,
                            salt,
                            host_nonce,
                            created_at: Instant::now(),
                        },
                    );
                    encode_handshake(
                        &HandshakePacket::Challenge {
                            version: PROTOCOL_VERSION,
                            session_id,
                            salt,
                            host_nonce,
                        },
                        &mut out_hs,
                    );
                    let _ = sock.send_to(&out_hs, peer);
                }
                HandshakePacket::Auth {
                    session_id,
                    client_nonce,
                    auth_tag,
                    settings,
                } => {
                    let Some(ch) = challenges.get(&peer) else {
                        continue;
                    };
                    if ch.session_id != session_id
                        || ch.created_at.elapsed() > Duration::from_secs(15)
                    {
                        continue;
                    }
                    let keys = derive_session_keys(
                        &shared.password,
                        &ch.salt,
                        &client_nonce,
                        &ch.host_nonce,
                    );
                    if !verify_auth_tag(
                        &keys.auth_key,
                        session_id,
                        &client_nonce,
                        &ch.host_nonce,
                        &auth_tag,
                    ) {
                        encode_handshake(
                            &HandshakePacket::Reject {
                                reason: "Неверный пароль".to_string(),
                            },
                            &mut out_hs,
                        );
                        let _ = sock.send_to(&out_hs, peer);
                        continue;
                    }
                    let Ok(cipher) = SessionCipher::new(&keys, true) else {
                        continue;
                    };
                    let cipher = Arc::new(cipher);
                    let eff_settings = StreamSettings {
                        max_width: settings.max_width.min(default_settings.max_width),
                        max_height: settings.max_height.min(default_settings.max_height),
                        fps: settings.fps,
                        bitrate_kbps: settings.bitrate_kbps,
                        audio_enabled: settings.audio_enabled && default_settings.audio_enabled,
                        fec_group_size: settings.fec_group_size,
                    }
                    .sanitized();

                    let accept = SessionMessage::HandshakeAccept {
                        width: eff_settings.max_width,
                        height: eff_settings.max_height,
                        fps: eff_settings.fps,
                        audio_active: shared.audio_backend != "Disabled"
                            && eff_settings.audio_enabled,
                    };
                    if seal_session_message(
                        &cipher,
                        session_id,
                        &accept,
                        &mut plain,
                        &mut ct,
                        &mut pkt,
                    )
                    .is_ok()
                    {
                        let _g = tx_lock.lock();
                        let _ = sock.send_to(&pkt, peer);
                    }

                    seen_input_seqs.clear();
                    *shared.active.write() = Some(ActiveSession {
                        session_id,
                        peer_addr: peer,
                        cipher,
                        settings: eff_settings,
                        last_seen: Instant::now(),
                    });
                    shared.force_idr.store(true, Ordering::Relaxed);
                    challenges.remove(&peer);
                    tracing::info!("Authenticated client {peer} (session {session_id})");
                }
                _ => {}
            },
            DecodedDatagram::Encrypted {
                session_id,
                seq,
                ciphertext_offset,
                ..
            } => {
                let session_snapshot = {
                    let mut guard = shared.active.write();
                    let Some(ref mut s) = *guard else {
                        continue;
                    };
                    if s.session_id != session_id || s.peer_addr != peer {
                        continue;
                    }
                    s.last_seen = Instant::now();
                    (Arc::clone(&s.cipher), s.peer_addr, s.session_id)
                };

                let Ok(msg) = open_session_message(
                    &session_snapshot.0,
                    &buf[..n],
                    session_id,
                    seq,
                    ciphertext_offset,
                ) else {
                    continue;
                };

                match msg {
                    SessionMessage::InputBatch { events } => {
                        for item in events {
                            if seen_input_seqs.contains(&item.seq) {
                                continue;
                            }
                            if seen_input_seqs.len() >= 256 {
                                seen_input_seqs.pop_front();
                            }
                            seen_input_seqs.push_back(item.seq);
                            let _ = injector.inject(item.event);
                        }
                    }
                    SessionMessage::KeyframeRequest { reason_code } => {
                        tracing::debug!("Received KeyframeRequest (reason={reason_code})");
                        shared.force_idr.store(true, Ordering::Relaxed);
                    }
                    SessionMessage::Ping { client_ts_us } => {
                        let pong = SessionMessage::Pong { client_ts_us };
                        if seal_session_message(
                            &session_snapshot.0,
                            session_snapshot.2,
                            &pong,
                            &mut plain,
                            &mut ct,
                            &mut pkt,
                        )
                        .is_ok()
                        {
                            let _ = sock.send_to(&pkt, session_snapshot.1);
                        }
                    }
                    SessionMessage::StreamConfigUpdate(new_s) => {
                        let mut guard = shared.active.write();
                        if let Some(ref mut s) = *guard {
                            if s.session_id == session_id {
                                s.settings = new_s.sanitized();
                                shared.force_idr.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    SessionMessage::Disconnect => {
                        tracing::info!("Client {peer} disconnected cleanly");
                        *shared.active.write() = None;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn host_capture_loop(shared: Arc<HostShared>, mut capturer: Box<dyn ScreenCapturer>) {
    let mut local_buf = Vec::with_capacity(1920 * 1080 * 4);
    let mut next_deadline = Instant::now();

    while !shared.stop.load(Ordering::Relaxed) {
        let session_info = {
            let guard = shared.active.read();
            guard
                .as_ref()
                .map(|s| (Arc::clone(&s.cipher), s.peer_addr, s.session_id, s.settings))
        };

        let Some((cipher, peer_addr, session_id, settings)) = session_info else {
            thread::sleep(Duration::from_millis(40));
            next_deadline = Instant::now();
            continue;
        };

        let frame_interval = Duration::from_secs_f64(1.0 / (settings.fps.max(15) as f64));
        let now = Instant::now();
        if next_deadline > now {
            thread::sleep(next_deadline - now);
        }
        next_deadline = (next_deadline + frame_interval).max(Instant::now());

        let meta = match capturer.capture_frame(&mut local_buf) {
            Ok(Some(m)) => m,
            Ok(None) => continue,
            Err(e) => {
                tracing::debug!("Screen capture error: {e}");
                thread::sleep(Duration::from_millis(8));
                continue;
            }
        };

        let (lock, cv) = &shared.capture_slot;
        let mut slot = lock.lock();
        if slot.closed {
            break;
        }
        std::mem::swap(&mut slot.buf, &mut local_buf);
        slot.meta = Some(meta);
        slot.settings = settings;
        slot.peer_addr = Some(peer_addr);
        slot.session_id = session_id;
        slot.cipher = Some(cipher);
        slot.ready = true;
        cv.notify_one();
    }
}

fn host_encode_loop(
    sock: Arc<UdpSocket>,
    shared: Arc<HostShared>,
    initial_settings: StreamSettings,
) {
    let mut conv = BgraToI420Converter::new();
    let mut encoder = match VideoEncoder::new(initial_settings.bitrate_kbps, initial_settings.fps) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("Failed to initialize H.264 encoder: {e}");
            return;
        }
    };

    let mut local_buf = Vec::with_capacity(1920 * 1080 * 4);
    let mut plain = Vec::with_capacity(1200);
    let mut ct = Vec::with_capacity(1220);
    let mut pkt = Vec::with_capacity(1240);

    let mut frame_id = 1u32;
    let mut stat_win_start = Instant::now();
    let mut stat_frames = 0u32;
    let mut stat_skipped = 0u32;
    let mut stat_bytes = 0u64;
    let mut stat_enc_us = 0u64;
    let mut last_diag = Instant::now();

    while !shared.stop.load(Ordering::Relaxed) {
        let (meta, settings, peer_addr, session_id, cipher) = {
            let (lock, cv) = &shared.capture_slot;
            let mut slot = lock.lock();
            while !slot.ready && !slot.closed && !shared.stop.load(Ordering::Relaxed) {
                cv.wait(&mut slot);
            }
            if slot.closed || shared.stop.load(Ordering::Relaxed) {
                break;
            }
            std::mem::swap(&mut local_buf, &mut slot.buf);
            slot.ready = false;
            let Some(meta) = slot.meta.take() else {
                continue;
            };
            let Some(peer_addr) = slot.peer_addr else {
                continue;
            };
            let Some(cipher) = slot.cipher.take() else {
                continue;
            };
            (meta, slot.settings, peer_addr, slot.session_id, cipher)
        };

        let _ = encoder.update_params(settings.bitrate_kbps, settings.fps);

        let t_enc = Instant::now();
        let (y, u, v, w, h) = conv.convert(
            &local_buf,
            meta.width,
            meta.height,
            meta.stride,
            meta.format,
            settings.max_width as usize,
            settings.max_height as usize,
        );

        let force_idr = shared.force_idr.swap(false, Ordering::Relaxed);
        let Ok((encoded, is_keyframe)) = encoder.encode_i420(y, u, v, w, h, force_idr) else {
            continue;
        };
        stat_enc_us += t_enc.elapsed().as_micros() as u64;
        if encoded.is_empty() {
            stat_skipped += 1;
            continue;
        }

        let chunks = encode_frame_fec(frame_id, &encoded, is_keyframe, settings.fec_group_size);
        frame_id = frame_id.wrapping_add(1);

        let total_chunks = chunks.len();
        let mut sent_bytes = 0u64;
        let mut sent_pkts = 0u64;
        for (idx, chunk) in chunks.into_iter().enumerate() {
            if seal_session_message(&cipher, session_id, &chunk, &mut plain, &mut ct, &mut pkt)
                .is_ok()
            {
                if sock.send_to(&pkt, peer_addr).is_ok() {
                    sent_bytes += pkt.len() as u64;
                    sent_pkts += 1;
                }
            }
            // Gentle busy-spin pacing on large IDR bursts to prevent Wi-Fi/router UDP tail-drop
            if total_chunks > 24 && (idx & 7) == 7 {
                let until = Instant::now() + Duration::from_micros(25);
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
        }

        shared.frames_sent.fetch_add(1, Ordering::Relaxed);
        shared.packets_sent.fetch_add(sent_pkts, Ordering::Relaxed);

        stat_frames += 1;
        stat_bytes += sent_bytes;
        let elapsed = stat_win_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f32();
            shared
                .fps_x10
                .store(((stat_frames as f32 / secs) * 10.0) as u32, Ordering::Relaxed);
            shared
                .kbps
                .store(((stat_bytes as f32 * 8.0 / 1000.0) / secs) as u32, Ordering::Relaxed);
            if last_diag.elapsed() >= Duration::from_secs(5) {
                let avg_ms = if stat_frames > 0 {
                    stat_enc_us as f32 / (stat_frames as f32 * 1000.0)
                } else {
                    0.0
                };
                let avg_kb = if stat_frames > 0 {
                    (stat_bytes as f32 / stat_frames as f32) / 1024.0
                } else {
                    0.0
                };
                tracing::info!(
                    "Host stream: {:.1} fps ({}x{}), avg_yuv+enc={:.2} ms, avg_frame={:.1} KB, skipped={}, {} kbps",
                    stat_frames as f32 / secs,
                    w,
                    h,
                    avg_ms,
                    avg_kb,
                    stat_skipped,
                    ((stat_bytes as f32 * 8.0 / 1000.0) / secs) as u32
                );
                last_diag = Instant::now();
            }
            stat_win_start = Instant::now();
            stat_frames = 0;
            stat_skipped = 0;
            stat_bytes = 0;
            stat_enc_us = 0;
        }
    }
}

fn host_audio_loop(
    sock: Arc<UdpSocket>,
    shared: Arc<HostShared>,
    mut audio: Box<dyn AudioCapturer>,
) {
    let mut pcm = Vec::with_capacity(AUDIO_SAMPLES_PER_CH * 2);
    let mut adpcm = Vec::with_capacity(512);
    let mut plain = Vec::with_capacity(600);
    let mut ct = Vec::with_capacity(640);
    let mut pkt = Vec::with_capacity(680);
    let mut seq = 1u32;

    while !shared.stop.load(Ordering::Relaxed) {
        match audio.read_frame(&mut pcm) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!("Audio capture stopped: {e}");
                break;
            }
        }

        let session_info = {
            let guard = shared.active.read();
            guard.as_ref().and_then(|s| {
                if s.settings.audio_enabled {
                    Some((Arc::clone(&s.cipher), s.peer_addr, s.session_id))
                } else {
                    None
                }
            })
        };

        let Some((cipher, peer_addr, session_id)) = session_info else {
            continue;
        };

        encode_stereo_ima_adpcm(&pcm, &mut adpcm);
        let msg = SessionMessage::AudioFrame {
            seq,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            samples_per_ch: (pcm.len() / 2) as u16,
            adpcm_data: adpcm.clone(),
        };
        seq = seq.wrapping_add(1);

        if seal_session_message(&cipher, session_id, &msg, &mut plain, &mut ct, &mut pkt).is_ok()
        {
            if sock.send_to(&pkt, peer_addr).is_ok() {
                shared.packets_sent.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
