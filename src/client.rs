use crate::audio::adpcm::decode_stereo_ima_adpcm;
use crate::audio::jitter::AudioJitterBuffer;
use crate::audio::{create_audio_player, AudioPlayer};
use crate::config::{ClientConfig, StreamSettings};
use crate::crypto::{compute_auth_tag, derive_session_keys, fill_random, SessionCipher};
use crate::fec::FrameReassembler;
use crate::net::create_tuned_udp_socket;
use crate::protocol::{
    encode_handshake, inspect_datagram, open_session_message, seal_session_message,
    DecodedDatagram, HandshakePacket, InputEvent, SequencedInput, SessionMessage,
    PROTOCOL_VERSION,
};
use crate::video::codec::VideoDecoder;
use anyhow::{bail, Context, Result};
use egui::ColorImage;
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct DecodedFrameSnapshot {
    pub generation: u64,
    pub width: usize,
    pub height: usize,
    pub image: Arc<ColorImage>,
}

#[derive(Debug, Clone, Default)]
pub struct ClientStatsSnapshot {
    pub remote_addr: String,
    pub connected: bool,
    pub disconnect_reason: Option<String>,
    pub fps: f32,
    pub rx_fps: f32,
    pub rtt_ms: f32,
    pub bitrate_kbps: u32,
    pub packets_received: u64,
    pub fec_recoveries: u64,
    pub dropped_frames: u64,
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub audio_frames: u64,
    pub audio_active: bool,
}

struct EncodedQueue {
    frames: VecDeque<(bool, Vec<u8>)>,
    waiting_for_keyframe: bool,
    closed: bool,
}

struct ClientShared {
    sock: Arc<UdpSocket>,
    remote_addr: SocketAddr,
    session_id: u32,
    cipher: Arc<SessionCipher>,
    stop: AtomicBool,
    disconnected: Mutex<Option<String>>,
    audio_muted: AtomicBool,
    audio_active: AtomicBool,

    input_seq: AtomicU32,
    tx_lock: Mutex<()>,
    resend_queue: Mutex<VecDeque<(SequencedInput, Instant)>>,

    encoded_queue: (Mutex<EncodedQueue>, Condvar),
    decoded_frame: Mutex<Option<DecodedFrameSnapshot>>,
    audio_jitter: Mutex<AudioJitterBuffer>,

    rtt_us: AtomicU32,
    fps_x10: AtomicU32,
    rx_fps_x10: AtomicU32,
    kbps: AtomicU32,
    packets_rx: AtomicU64,
    fec_rec: AtomicU64,
    dropped_frames: AtomicU64,
    decoded_frames: AtomicU64,
    decode_errors: AtomicU64,
    audio_frames: AtomicU64,
    repaint_ctx: Option<egui::Context>,
}

pub struct ClientEngine {
    shared: Arc<ClientShared>,
    threads: Vec<JoinHandle<()>>,
    epoch: Instant,
}

impl ClientEngine {
    pub fn connect(config: ClientConfig, repaint_ctx: Option<egui::Context>) -> Result<Self> {
        let audio_player = if config.audio_playback {
            match create_audio_player() {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!("Audio playback unavailable ({e}); muted");
                    None
                }
            }
        } else {
            None
        };
        Self::connect_custom(config, repaint_ctx, audio_player)
    }

    pub fn connect_custom(
        config: ClientConfig,
        repaint_ctx: Option<egui::Context>,
        audio_player: Option<Box<dyn AudioPlayer>>,
    ) -> Result<Self> {
        let mut addrs = config
            .remote_addr
            .to_socket_addrs()
            .with_context(|| format!("не удалось распознать адрес {}", config.remote_addr))?;
        let remote_addr = addrs
            .find(|a| a.is_ipv4())
            .or_else(|| config.remote_addr.to_socket_addrs().ok()?.next())
            .context("адрес сервера не найден")?;

        let sock = Arc::new(create_tuned_udp_socket("0.0.0.0:0".parse().unwrap())?);
        sock.set_read_timeout(Some(Duration::from_millis(500)))?;

        let mut client_nonce = [0u8; 16];
        fill_random(&mut client_nonce)?;

        let mut hs_buf = Vec::with_capacity(128);
        let mut rx_buf = [0u8; 2048];

        // Phase 1: Hello -> Challenge
        encode_handshake(
            &HandshakePacket::Hello {
                version: PROTOCOL_VERSION,
                client_nonce,
            },
            &mut hs_buf,
        );

        let mut challenge = None;
        for _ in 0..4 {
            sock.send_to(&hs_buf, remote_addr)?;
            match sock.recv_from(&mut rx_buf) {
                Ok((n, _)) => {
                    if let Ok(DecodedDatagram::Handshake(pkt)) = inspect_datagram(&rx_buf[..n]) {
                        match pkt {
                            HandshakePacket::Challenge {
                                version,
                                session_id,
                                salt,
                                host_nonce,
                            } => {
                                if version != PROTOCOL_VERSION {
                                    bail!("Несовместимая версия протокола хоста ({version})");
                                }
                                challenge = Some((session_id, salt, host_nonce));
                                break;
                            }
                            HandshakePacket::Reject { reason } => bail!("{reason}"),
                            _ => {}
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        let Some((session_id, salt, host_nonce)) = challenge else {
            bail!(
                "Хост {} не отвечает по UDP (проверьте белый IP, порт и файрвол)",
                remote_addr
            );
        };

        // Phase 2: Auth -> HandshakeAccept
        let keys = derive_session_keys(&config.password, &salt, &client_nonce, &host_nonce);
        let auth_tag = compute_auth_tag(&keys.auth_key, session_id, &client_nonce, &host_nonce);
        let cipher = Arc::new(SessionCipher::new(&keys, false)?);

        encode_handshake(
            &HandshakePacket::Auth {
                session_id,
                client_nonce,
                auth_tag,
                settings: config.settings.sanitized(),
            },
            &mut hs_buf,
        );

        let mut accepted_audio = false;
        let mut accepted = false;
        for _ in 0..4 {
            sock.send_to(&hs_buf, remote_addr)?;
            match sock.recv_from(&mut rx_buf) {
                Ok((n, _)) => match inspect_datagram(&rx_buf[..n]) {
                    Ok(DecodedDatagram::Handshake(HandshakePacket::Reject { reason })) => {
                        bail!("{reason}");
                    }
                    Ok(DecodedDatagram::Encrypted {
                        session_id: sid,
                        seq,
                        ciphertext_offset,
                        ..
                    }) if sid == session_id => {
                        if let Ok(SessionMessage::HandshakeAccept { audio_active, .. }) =
                            open_session_message(&cipher, &rx_buf[..n], sid, seq, ciphertext_offset)
                        {
                            accepted_audio = audio_active;
                            accepted = true;
                            break;
                        }
                    }
                    _ => {}
                },
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        if !accepted {
            bail!("Таймаут подтверждения авторизации от хоста");
        }

        sock.set_read_timeout(Some(Duration::from_millis(20)))?;

        let shared = Arc::new(ClientShared {
            sock,
            remote_addr,
            session_id,
            cipher,
            stop: AtomicBool::new(false),
            disconnected: Mutex::new(None),
            audio_muted: AtomicBool::new(!config.audio_playback),
            audio_active: AtomicBool::new(accepted_audio),
            input_seq: AtomicU32::new(1),
            tx_lock: Mutex::new(()),
            resend_queue: Mutex::new(VecDeque::with_capacity(32)),
            encoded_queue: (
                Mutex::new(EncodedQueue {
                    frames: VecDeque::with_capacity(6),
                    waiting_for_keyframe: false,
                    closed: false,
                }),
                Condvar::new(),
            ),
            decoded_frame: Mutex::new(None),
            audio_jitter: Mutex::new(AudioJitterBuffer::new(2, 6)),
            rtt_us: AtomicU32::new(0),
            fps_x10: AtomicU32::new(0),
            rx_fps_x10: AtomicU32::new(0),
            kbps: AtomicU32::new(0),
            packets_rx: AtomicU64::new(0),
            fec_rec: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            audio_frames: AtomicU64::new(0),
            repaint_ctx,
        });

        let epoch = Instant::now();
        let mut threads = Vec::new();

        // 1. UDP Receive thread
        {
            let s = Arc::clone(&shared);
            let h = thread::Builder::new()
                .name("dg-client-rx".into())
                .spawn(move || client_rx_loop(s, epoch))?;
            threads.push(h);
        }

        // 2. H.264 Decode thread
        {
            let s = Arc::clone(&shared);
            let h = thread::Builder::new()
                .name("dg-client-vdec".into())
                .spawn(move || client_decode_loop(s))?;
            threads.push(h);
        }

        // 3. Audio Playback thread
        if let Some(player) = audio_player {
            let s = Arc::clone(&shared);
            let h = thread::Builder::new()
                .name("dg-client-audio".into())
                .spawn(move || client_audio_loop(s, player))?;
            threads.push(h);
        }

        // 4. Keepalive + Ping + Redundant discrete input thread
        {
            let s = Arc::clone(&shared);
            let h = thread::Builder::new()
                .name("dg-client-ping".into())
                .spawn(move || client_keepalive_loop(s, epoch))?;
            threads.push(h);
        }

        Ok(Self {
            shared,
            threads,
            epoch,
        })
    }

    pub fn send_input(&self, event: InputEvent) {
        self.send_input_batch(&[event]);
    }

    pub fn send_input_batch(&self, events: &[InputEvent]) {
        if events.is_empty() || self.shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let mut batch = Vec::with_capacity(events.len());
        let now = Instant::now();
        let mut resend = self.shared.resend_queue.lock();
        for &ev in events {
            let seq = self.shared.input_seq.fetch_add(1, Ordering::Relaxed);
            let item = SequencedInput { seq, event: ev };
            if matches!(ev, InputEvent::Key { .. } | InputEvent::MouseButton { .. }) {
                if resend.len() >= 32 {
                    resend.pop_front();
                }
                resend.push_back((item.clone(), now));
            }
            batch.push(item);
        }
        drop(resend);

        send_encrypted(&self.shared, &SessionMessage::InputBatch { events: batch });
    }

    pub fn request_keyframe(&self) {
        send_encrypted(
            &self.shared,
            &SessionMessage::KeyframeRequest { reason_code: 1 },
        );
    }

    pub fn update_settings(&self, settings: StreamSettings) {
        send_encrypted(
            &self.shared,
            &SessionMessage::StreamConfigUpdate(settings.sanitized()),
        );
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.shared.audio_muted.store(muted, Ordering::Relaxed);
        if muted {
            self.shared.audio_jitter.lock().clear();
        }
    }

    pub fn is_audio_muted(&self) -> bool {
        self.shared.audio_muted.load(Ordering::Relaxed)
    }

    pub fn latest_frame_if_newer(&self, last_gen: u64) -> Option<DecodedFrameSnapshot> {
        let guard = self.shared.decoded_frame.lock();
        if let Some(ref f) = *guard {
            if f.generation > last_gen {
                return Some(f.clone());
            }
        }
        None
    }

    pub fn stats(&self) -> ClientStatsSnapshot {
        let disc = self.shared.disconnected.lock().clone();
        ClientStatsSnapshot {
            remote_addr: self.shared.remote_addr.to_string(),
            connected: disc.is_none() && !self.shared.stop.load(Ordering::Relaxed),
            disconnect_reason: disc,
            fps: self.shared.fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
            rx_fps: self.shared.rx_fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
            rtt_ms: self.shared.rtt_us.load(Ordering::Relaxed) as f32 / 1000.0,
            bitrate_kbps: self.shared.kbps.load(Ordering::Relaxed),
            packets_received: self.shared.packets_rx.load(Ordering::Relaxed),
            fec_recoveries: self.shared.fec_rec.load(Ordering::Relaxed),
            dropped_frames: self.shared.dropped_frames.load(Ordering::Relaxed),
            decoded_frames: self.shared.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.shared.decode_errors.load(Ordering::Relaxed),
            audio_frames: self.shared.audio_frames.load(Ordering::Relaxed),
            audio_active: self.shared.audio_active.load(Ordering::Relaxed),
        }
    }

    pub fn uptime(&self) -> Duration {
        self.epoch.elapsed()
    }

    pub fn disconnect(&self) {
        if !self.shared.stop.swap(true, Ordering::Relaxed) {
            send_encrypted(&self.shared, &SessionMessage::Disconnect);
            let (lock, cv) = &self.shared.encoded_queue;
            lock.lock().closed = true;
            cv.notify_all();
        }
    }
}

impl Drop for ClientEngine {
    fn drop(&mut self) {
        self.disconnect();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn send_encrypted(shared: &ClientShared, msg: &SessionMessage) {
    let mut plain = Vec::with_capacity(256);
    let mut ct = Vec::with_capacity(280);
    let mut pkt = Vec::with_capacity(300);
    if seal_session_message(
        &shared.cipher,
        shared.session_id,
        msg,
        &mut plain,
        &mut ct,
        &mut pkt,
    )
    .is_ok()
    {
        let _g = shared.tx_lock.lock();
        let _ = shared.sock.send_to(&pkt, shared.remote_addr);
    }
}

fn client_rx_loop(shared: Arc<ClientShared>, epoch: Instant) {
    let mut buf = [0u8; 2048];
    let mut reasm = FrameReassembler::new();
    let mut pcm_scratch = Vec::with_capacity(1024);
    let mut last_rx = Instant::now();
    let mut last_pli = Instant::now() - Duration::from_secs(1);
    let mut stat_start = Instant::now();
    let mut stat_bytes = 0u64;
    let mut stat_rx_frames = 0u32;

    while !shared.stop.load(Ordering::Relaxed) {
        if last_rx.elapsed() > Duration::from_secs(6) {
            *shared.disconnected.lock() = Some("Потеряна связь с хостом (таймаут)".to_string());
            shared.stop.store(true, Ordering::Relaxed);
            break;
        }

        let (n, _) = match shared.sock.recv_from(&mut buf) {
            Ok(res) => res,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => continue,
        };

        let Ok(DecodedDatagram::Encrypted {
            session_id,
            seq,
            ciphertext_offset,
            ..
        }) = inspect_datagram(&buf[..n])
        else {
            continue;
        };
        if session_id != shared.session_id {
            continue;
        }
        let Ok(msg) =
            open_session_message(&shared.cipher, &buf[..n], session_id, seq, ciphertext_offset)
        else {
            continue;
        };

        last_rx = Instant::now();
        shared.packets_rx.fetch_add(1, Ordering::Relaxed);
        stat_bytes += n as u64;

        match msg {
            SessionMessage::VideoChunk {
                frame_id,
                group_id,
                idx_in_group,
                group_data_count,
                total_data_shards,
                is_parity,
                is_keyframe,
                data,
            } => {
                let outcome = reasm.push_chunk(
                    frame_id,
                    group_id,
                    idx_in_group,
                    group_data_count,
                    total_data_shards,
                    is_parity,
                    is_keyframe,
                    data,
                );
                let (_, fec_rec, dropped) = reasm.stats();
                shared.fec_rec.store(fec_rec, Ordering::Relaxed);
                shared.dropped_frames.store(dropped, Ordering::Relaxed);

                let mut need_pli = outcome.request_keyframe;

                if let Some(frame) = outcome.frame {
                    stat_rx_frames += 1;
                    let (lock, cv) = &shared.encoded_queue;
                    let mut q = lock.lock();
                    if frame.is_keyframe {
                        q.frames.clear();
                        q.waiting_for_keyframe = false;
                        q.frames.push_back((true, frame.data));
                        cv.notify_one();
                    } else if q.waiting_for_keyframe {
                        // Keep requesting an IDR keyframe until one arrives
                        need_pli = true;
                    } else if q.frames.len() >= 12 {
                        // Decoder genuinely fell far behind: reset cleanly and request IDR
                        q.frames.clear();
                        q.waiting_for_keyframe = true;
                        need_pli = true;
                    } else {
                        q.frames.push_back((false, frame.data));
                        cv.notify_one();
                    }
                }

                if need_pli && last_pli.elapsed() > Duration::from_millis(350) {
                    last_pli = Instant::now();
                    send_encrypted(
                        &shared,
                        &SessionMessage::KeyframeRequest { reason_code: 2 },
                    );
                }
            }
            SessionMessage::AudioFrame {
                seq,
                sample_rate: _,
                channels: _,
                samples_per_ch,
                adpcm_data,
            } => {
                shared.audio_active.store(true, Ordering::Relaxed);
                shared.audio_frames.fetch_add(1, Ordering::Relaxed);
                if !shared.audio_muted.load(Ordering::Relaxed)
                    && decode_stereo_ima_adpcm(&adpcm_data, samples_per_ch as usize, &mut pcm_scratch)
                        .is_ok()
                {
                    shared
                        .audio_jitter
                        .lock()
                        .push(seq, pcm_scratch.clone());
                }
            }
            SessionMessage::Pong { client_ts_us } => {
                let now_us = epoch.elapsed().as_micros() as u64;
                if now_us >= client_ts_us {
                    let sample = (now_us - client_ts_us) as u32;
                    let prev = shared.rtt_us.load(Ordering::Relaxed);
                    let smoothed = if prev == 0 {
                        sample
                    } else {
                        (prev * 3 + sample) / 4
                    };
                    shared.rtt_us.store(smoothed, Ordering::Relaxed);
                }
            }
            SessionMessage::Disconnect => {
                *shared.disconnected.lock() = Some("Хост завершил сессию".to_string());
                shared.stop.store(true, Ordering::Relaxed);
                break;
            }
            _ => {}
        }

        let elapsed = stat_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f32();
            shared
                .kbps
                .store(((stat_bytes as f32 * 8.0 / 1000.0) / secs) as u32, Ordering::Relaxed);
            shared
                .rx_fps_x10
                .store(((stat_rx_frames as f32 / secs) * 10.0) as u32, Ordering::Relaxed);
            stat_start = Instant::now();
            stat_bytes = 0;
            stat_rx_frames = 0;
        }
    }

    let (lock, cv) = &shared.encoded_queue;
    lock.lock().closed = true;
    cv.notify_all();
}

fn client_decode_loop(shared: Arc<ClientShared>) {
    let mut decoder = match VideoDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            *shared.disconnected.lock() = Some(format!("Ошибка декодера H.264: {e}"));
            shared.stop.store(true, Ordering::Relaxed);
            return;
        }
    };
    let mut gen = 0u64;
    let mut fps_start = Instant::now();
    let mut fps_count = 0u32;
    let mut last_diag = Instant::now();
    let mut last_pli = Instant::now() - Duration::from_secs(1);
    let mut consecutive_errs = 0u32;

    loop {
        let frame_bytes = {
            let (lock, cv) = &shared.encoded_queue;
            let mut q = lock.lock();
            while q.frames.is_empty() && !q.closed && !shared.stop.load(Ordering::Relaxed) {
                let res = cv.wait_for(&mut q, Duration::from_millis(500));
                if res.timed_out() && fps_start.elapsed() >= Duration::from_millis(1500) {
                    shared.fps_x10.store(0, Ordering::Relaxed);
                }
            }
            if q.closed || shared.stop.load(Ordering::Relaxed) {
                break;
            }
            q.frames.pop_front().map(|(_, b)| b)
        };

        let Some(bytes) = frame_bytes else {
            continue;
        };

        match decoder.decode_into_color_image(&bytes) {
            Ok(Some(img)) => {
                consecutive_errs = 0;
                gen += 1;
                shared.decoded_frames.fetch_add(1, Ordering::Relaxed);
                let [w, h] = img.size;
                *shared.decoded_frame.lock() = Some(DecodedFrameSnapshot {
                    generation: gen,
                    width: w,
                    height: h,
                    image: Arc::new(img),
                });
                if let Some(ref ctx) = shared.repaint_ctx {
                    ctx.request_repaint();
                }

                fps_count += 1;
                let el = fps_start.elapsed();
                if el >= Duration::from_secs(1) {
                    let dec_fps = fps_count as f32 / el.as_secs_f32();
                    shared
                        .fps_x10
                        .store((dec_fps * 10.0) as u32, Ordering::Relaxed);
                    if last_diag.elapsed() >= Duration::from_secs(5) {
                        tracing::info!(
                            "Client stream: dec={:.1} fps, rx={:.1} fps, rtt={:.1} ms, {} kbps, fec_rec={}, dropped={}, dec_err={}",
                            dec_fps,
                            shared.rx_fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
                            shared.rtt_us.load(Ordering::Relaxed) as f32 / 1000.0,
                            shared.kbps.load(Ordering::Relaxed),
                            shared.fec_rec.load(Ordering::Relaxed),
                            shared.dropped_frames.load(Ordering::Relaxed),
                            shared.decode_errors.load(Ordering::Relaxed)
                        );
                        last_diag = Instant::now();
                    }
                    fps_start = Instant::now();
                    fps_count = 0;
                }
            }
            Ok(None) => {}
            Err(e) => {
                shared.decode_errors.fetch_add(1, Ordering::Relaxed);
                consecutive_errs += 1;
                tracing::debug!("H.264 decode error (#{consecutive_errs}): {e}");
                if consecutive_errs >= 3 {
                    if let Ok(fresh) = VideoDecoder::new() {
                        decoder = fresh;
                    }
                    consecutive_errs = 0;
                }
                if last_pli.elapsed() > Duration::from_millis(350) {
                    last_pli = Instant::now();
                    send_encrypted(
                        &shared,
                        &SessionMessage::KeyframeRequest { reason_code: 3 },
                    );
                }
            }
        }
    }
}

fn client_audio_loop(shared: Arc<ClientShared>, mut player: Box<dyn AudioPlayer>) {
    while !shared.stop.load(Ordering::Relaxed) {
        if shared.audio_muted.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        let frame = shared.audio_jitter.lock().pop();
        if let Some(pcm) = frame {
            let _ = player.write_frame(&pcm);
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn client_keepalive_loop(shared: Arc<ClientShared>, epoch: Instant) {
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    while !shared.stop.load(Ordering::Relaxed) {
        if last_ping.elapsed() >= Duration::from_millis(400) {
            last_ping = Instant::now();
            send_encrypted(
                &shared,
                &SessionMessage::Ping {
                    client_ts_us: epoch.elapsed().as_micros() as u64,
                },
            );
        }

        // Re-send recent discrete key/button events once after ~6ms to prevent stuck keys on UDP loss.
        let due: Vec<SequencedInput> = {
            let mut q = shared.resend_queue.lock();
            let mut out = Vec::new();
            while let Some((_, ts)) = q.front() {
                if ts.elapsed() >= Duration::from_millis(6) {
                    if let Some((item, _)) = q.pop_front() {
                        out.push(item);
                    }
                } else {
                    break;
                }
            }
            out
        };
        if !due.is_empty() {
            send_encrypted(&shared, &SessionMessage::InputBatch { events: due });
        }

        thread::sleep(Duration::from_millis(5));
    }
}
