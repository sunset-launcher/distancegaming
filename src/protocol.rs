use crate::config::StreamSettings;
use crate::crypto::SessionCipher;
use crate::input::keymap::KeyCode;
use anyhow::{bail, Result};

pub const MAGIC: [u8; 4] = *b"DG01";
pub const PROTOCOL_VERSION: u16 = 1;

/// Maximum unencrypted/plaintext inner payload per UDP datagram to keep total packet <= ~1200 bytes.
pub const MAX_UDP_PAYLOAD: usize = 1160;
/// Maximum video payload bytes inside a single VideoChunk packet.
pub const MAX_VIDEO_CHUNK_DATA: usize = 1100;

const PKT_HELLO: u8 = 0x01;
const PKT_CHALLENGE: u8 = 0x02;
const PKT_AUTH: u8 = 0x03;
const PKT_REJECT: u8 = 0x04;
const PKT_ENCRYPTED: u8 = 0xEE;

const MSG_HANDSHAKE_ACCEPT: u8 = 0x10;
const MSG_VIDEO_CHUNK: u8 = 0x11;
const MSG_KEYFRAME_REQ: u8 = 0x12;
const MSG_AUDIO_FRAME: u8 = 0x13;
const MSG_INPUT_BATCH: u8 = 0x14;
const MSG_PING: u8 = 0x15;
const MSG_PONG: u8 = 0x16;
const MSG_CONFIG_UPDATE: u8 = 0x17;
const MSG_DISCONNECT: u8 = 0x18;

#[derive(Debug, Clone)]
pub enum HandshakePacket {
    Hello {
        version: u16,
        client_nonce: [u8; 16],
    },
    Challenge {
        version: u16,
        session_id: u32,
        salt: [u8; 16],
        host_nonce: [u8; 16],
    },
    Auth {
        session_id: u32,
        client_nonce: [u8; 16],
        auth_tag: [u8; 32],
        settings: StreamSettings,
    },
    Reject {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseButton {
    Left = 1,
    Right = 2,
    Middle = 3,
    Back = 4,
    Forward = 5,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Left),
            2 => Some(Self::Right),
            3 => Some(Self::Middle),
            4 => Some(Self::Back),
            5 => Some(Self::Forward),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Normalized absolute pointer position in [0, 65535].
    MouseAbsMove { x: u16, y: u16 },
    /// Relative pointer delta in raw pixels/counts (for FPS Game Mode).
    MouseRelMove { dx: i16, dy: i16 },
    MouseButton { button: MouseButton, pressed: bool },
    MouseWheel { dx: i16, dy: i16 },
    Key { key: KeyCode, pressed: bool },
}

#[derive(Debug, Clone)]
pub struct SequencedInput {
    pub seq: u32,
    pub event: InputEvent,
}

#[derive(Debug, Clone)]
pub enum SessionMessage {
    HandshakeAccept {
        width: u16,
        height: u16,
        fps: u16,
        audio_active: bool,
    },
    VideoChunk {
        frame_id: u32,
        group_id: u16,
        idx_in_group: u8,
        group_data_count: u8,
        total_data_shards: u16,
        is_parity: bool,
        is_keyframe: bool,
        data: Vec<u8>,
    },
    KeyframeRequest {
        reason_code: u8,
    },
    AudioFrame {
        seq: u32,
        sample_rate: u32,
        channels: u8,
        samples_per_ch: u16,
        adpcm_data: Vec<u8>,
    },
    InputBatch {
        events: Vec<SequencedInput>,
    },
    Ping {
        client_ts_us: u64,
    },
    Pong {
        client_ts_us: u64,
    },
    StreamConfigUpdate(StreamSettings),
    Disconnect,
}

pub enum DecodedDatagram {
    Handshake(HandshakePacket),
    Encrypted {
        session_id: u32,
        seq: u64,
        aad: [u8; 17],
        ciphertext_offset: usize,
    },
}

pub fn encode_handshake(pkt: &HandshakePacket, out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&MAGIC);
    match pkt {
        HandshakePacket::Hello {
            version,
            client_nonce,
        } => {
            out.push(PKT_HELLO);
            out.extend_from_slice(&version.to_le_bytes());
            out.extend_from_slice(client_nonce);
        }
        HandshakePacket::Challenge {
            version,
            session_id,
            salt,
            host_nonce,
        } => {
            out.push(PKT_CHALLENGE);
            out.extend_from_slice(&version.to_le_bytes());
            out.extend_from_slice(&session_id.to_le_bytes());
            out.extend_from_slice(salt);
            out.extend_from_slice(host_nonce);
        }
        HandshakePacket::Auth {
            session_id,
            client_nonce,
            auth_tag,
            settings,
        } => {
            out.push(PKT_AUTH);
            out.extend_from_slice(&session_id.to_le_bytes());
            out.extend_from_slice(client_nonce);
            out.extend_from_slice(auth_tag);
            write_settings(settings, out);
        }
        HandshakePacket::Reject { reason } => {
            out.push(PKT_REJECT);
            let bytes = reason.as_bytes();
            let len = bytes.len().min(255) as u8;
            out.push(len);
            out.extend_from_slice(&bytes[..len as usize]);
        }
    }
}

pub fn inspect_datagram(buf: &[u8]) -> Result<DecodedDatagram> {
    if buf.len() < 5 || buf[..4] != MAGIC {
        bail!("invalid magic");
    }
    let kind = buf[4];
    let body = &buf[5..];
    match kind {
        PKT_HELLO => {
            if body.len() < 18 {
                bail!("truncated hello");
            }
            let version = u16::from_le_bytes([body[0], body[1]]);
            let mut client_nonce = [0u8; 16];
            client_nonce.copy_from_slice(&body[2..18]);
            Ok(DecodedDatagram::Handshake(HandshakePacket::Hello {
                version,
                client_nonce,
            }))
        }
        PKT_CHALLENGE => {
            if body.len() < 38 {
                bail!("truncated challenge");
            }
            let version = u16::from_le_bytes([body[0], body[1]]);
            let session_id = u32::from_le_bytes([body[2], body[3], body[4], body[5]]);
            let mut salt = [0u8; 16];
            salt.copy_from_slice(&body[6..22]);
            let mut host_nonce = [0u8; 16];
            host_nonce.copy_from_slice(&body[22..38]);
            Ok(DecodedDatagram::Handshake(HandshakePacket::Challenge {
                version,
                session_id,
                salt,
                host_nonce,
            }))
        }
        PKT_AUTH => {
            if body.len() < 4 + 16 + 32 + 11 {
                bail!("truncated auth");
            }
            let session_id = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let mut client_nonce = [0u8; 16];
            client_nonce.copy_from_slice(&body[4..20]);
            let mut auth_tag = [0u8; 32];
            auth_tag.copy_from_slice(&body[20..52]);
            let settings = read_settings(&body[52..])?;
            Ok(DecodedDatagram::Handshake(HandshakePacket::Auth {
                session_id,
                client_nonce,
                auth_tag,
                settings,
            }))
        }
        PKT_REJECT => {
            if body.is_empty() {
                bail!("truncated reject");
            }
            let len = body[0] as usize;
            if body.len() < 1 + len {
                bail!("truncated reject reason");
            }
            let reason = String::from_utf8_lossy(&body[1..1 + len]).into_owned();
            Ok(DecodedDatagram::Handshake(HandshakePacket::Reject {
                reason,
            }))
        }
        PKT_ENCRYPTED => {
            if buf.len() < 17 {
                bail!("truncated encrypted header");
            }
            let mut aad = [0u8; 17];
            aad.copy_from_slice(&buf[..17]);
            let session_id = u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
            let seq = u64::from_le_bytes([
                buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15], buf[16],
            ]);
            Ok(DecodedDatagram::Encrypted {
                session_id,
                seq,
                aad,
                ciphertext_offset: 17,
            })
        }
        _ => bail!("unknown packet type {kind:#x}"),
    }
}

pub fn seal_session_message(
    cipher: &SessionCipher,
    session_id: u32,
    msg: &SessionMessage,
    plain_scratch: &mut Vec<u8>,
    ct_scratch: &mut Vec<u8>,
    packet_out: &mut Vec<u8>,
) -> Result<()> {
    encode_session_message(msg, plain_scratch);
    // Reserve header first so we know seq? We need seq for AAD and header, so encrypt_into generates seq.
    // Use fixed AAD = MAGIC || PKT_ENCRYPTED || session_id so header seq doesn't create a circular dependency.
    let mut aad = [0u8; 9];
    aad[..4].copy_from_slice(&MAGIC);
    aad[4] = PKT_ENCRYPTED;
    aad[5..9].copy_from_slice(&session_id.to_le_bytes());

    let seq = cipher.encrypt_into(&aad, plain_scratch, ct_scratch)?;
    packet_out.clear();
    packet_out.reserve(17 + ct_scratch.len());
    packet_out.extend_from_slice(&aad);
    packet_out.extend_from_slice(&seq.to_le_bytes());
    packet_out.extend_from_slice(ct_scratch);
    Ok(())
}

pub fn open_session_message(
    cipher: &SessionCipher,
    buf: &[u8],
    session_id: u32,
    seq: u64,
    ciphertext_offset: usize,
) -> Result<SessionMessage> {
    let mut aad = [0u8; 9];
    aad[..4].copy_from_slice(&MAGIC);
    aad[4] = PKT_ENCRYPTED;
    aad[5..9].copy_from_slice(&session_id.to_le_bytes());

    let plain = cipher.decrypt_vec(seq, &aad, &buf[ciphertext_offset..])?;
    decode_session_message(&plain)
}

fn write_settings(s: &StreamSettings, out: &mut Vec<u8>) {
    out.extend_from_slice(&s.max_width.to_le_bytes());
    out.extend_from_slice(&s.max_height.to_le_bytes());
    out.extend_from_slice(&s.fps.to_le_bytes());
    out.extend_from_slice(&s.bitrate_kbps.to_le_bytes());
    out.push(u8::from(s.audio_enabled));
    out.push(s.fec_group_size);
}

fn read_settings(b: &[u8]) -> Result<StreamSettings> {
    if b.len() < 12 {
        bail!("truncated stream settings");
    }
    Ok(StreamSettings {
        max_width: u16::from_le_bytes([b[0], b[1]]),
        max_height: u16::from_le_bytes([b[2], b[3]]),
        fps: u16::from_le_bytes([b[4], b[5]]),
        bitrate_kbps: u32::from_le_bytes([b[6], b[7], b[8], b[9]]),
        audio_enabled: b[10] != 0,
        fec_group_size: b[11],
    }
    .sanitized())
}

pub fn encode_session_message(msg: &SessionMessage, out: &mut Vec<u8>) {
    out.clear();
    match msg {
        SessionMessage::HandshakeAccept {
            width,
            height,
            fps,
            audio_active,
        } => {
            out.push(MSG_HANDSHAKE_ACCEPT);
            out.extend_from_slice(&width.to_le_bytes());
            out.extend_from_slice(&height.to_le_bytes());
            out.extend_from_slice(&fps.to_le_bytes());
            out.push(u8::from(*audio_active));
        }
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
            out.push(MSG_VIDEO_CHUNK);
            out.extend_from_slice(&frame_id.to_le_bytes());
            out.extend_from_slice(&group_id.to_le_bytes());
            out.push(*idx_in_group);
            out.push(*group_data_count);
            out.extend_from_slice(&total_data_shards.to_le_bytes());
            let flags = u8::from(*is_parity) | (u8::from(*is_keyframe) << 1);
            out.push(flags);
            let len = data.len().min(u16::MAX as usize) as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&data[..len as usize]);
        }
        SessionMessage::KeyframeRequest { reason_code } => {
            out.push(MSG_KEYFRAME_REQ);
            out.push(*reason_code);
        }
        SessionMessage::AudioFrame {
            seq,
            sample_rate,
            channels,
            samples_per_ch,
            adpcm_data,
        } => {
            out.push(MSG_AUDIO_FRAME);
            out.extend_from_slice(&seq.to_le_bytes());
            out.extend_from_slice(&sample_rate.to_le_bytes());
            out.push(*channels);
            out.extend_from_slice(&samples_per_ch.to_le_bytes());
            let len = adpcm_data.len().min(u16::MAX as usize) as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&adpcm_data[..len as usize]);
        }
        SessionMessage::InputBatch { events } => {
            out.push(MSG_INPUT_BATCH);
            let count = events.len().min(64) as u8;
            out.push(count);
            for item in events.iter().take(count as usize) {
                out.extend_from_slice(&item.seq.to_le_bytes());
                match item.event {
                    InputEvent::MouseAbsMove { x, y } => {
                        out.push(1);
                        out.extend_from_slice(&x.to_le_bytes());
                        out.extend_from_slice(&y.to_le_bytes());
                    }
                    InputEvent::MouseRelMove { dx, dy } => {
                        out.push(2);
                        out.extend_from_slice(&dx.to_le_bytes());
                        out.extend_from_slice(&dy.to_le_bytes());
                    }
                    InputEvent::MouseButton { button, pressed } => {
                        out.push(3);
                        out.push(button as u8);
                        out.push(u8::from(pressed));
                    }
                    InputEvent::MouseWheel { dx, dy } => {
                        out.push(4);
                        out.extend_from_slice(&dx.to_le_bytes());
                        out.extend_from_slice(&dy.to_le_bytes());
                    }
                    InputEvent::Key { key, pressed } => {
                        out.push(5);
                        out.extend_from_slice(&(key as u16).to_le_bytes());
                        out.push(u8::from(pressed));
                    }
                }
            }
        }
        SessionMessage::Ping { client_ts_us } => {
            out.push(MSG_PING);
            out.extend_from_slice(&client_ts_us.to_le_bytes());
        }
        SessionMessage::Pong { client_ts_us } => {
            out.push(MSG_PONG);
            out.extend_from_slice(&client_ts_us.to_le_bytes());
        }
        SessionMessage::StreamConfigUpdate(s) => {
            out.push(MSG_CONFIG_UPDATE);
            write_settings(s, out);
        }
        SessionMessage::Disconnect => {
            out.push(MSG_DISCONNECT);
        }
    }
}

pub fn decode_session_message(b: &[u8]) -> Result<SessionMessage> {
    if b.is_empty() {
        bail!("empty message");
    }
    let kind = b[0];
    let p = &b[1..];
    match kind {
        MSG_HANDSHAKE_ACCEPT => {
            if p.len() < 7 {
                bail!("truncated HandshakeAccept");
            }
            Ok(SessionMessage::HandshakeAccept {
                width: u16::from_le_bytes([p[0], p[1]]),
                height: u16::from_le_bytes([p[2], p[3]]),
                fps: u16::from_le_bytes([p[4], p[5]]),
                audio_active: p[6] != 0,
            })
        }
        MSG_VIDEO_CHUNK => {
            if p.len() < 13 {
                bail!("truncated VideoChunk");
            }
            let frame_id = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let group_id = u16::from_le_bytes([p[4], p[5]]);
            let idx_in_group = p[6];
            let group_data_count = p[7];
            let total_data_shards = u16::from_le_bytes([p[8], p[9]]);
            let flags = p[10];
            let len = u16::from_le_bytes([p[11], p[12]]) as usize;
            if p.len() < 13 + len {
                bail!("truncated VideoChunk payload");
            }
            Ok(SessionMessage::VideoChunk {
                frame_id,
                group_id,
                idx_in_group,
                group_data_count,
                total_data_shards,
                is_parity: (flags & 1) != 0,
                is_keyframe: (flags & 2) != 0,
                data: p[13..13 + len].to_vec(),
            })
        }
        MSG_KEYFRAME_REQ => {
            if p.is_empty() {
                bail!("truncated KeyframeRequest");
            }
            Ok(SessionMessage::KeyframeRequest { reason_code: p[0] })
        }
        MSG_AUDIO_FRAME => {
            if p.len() < 13 {
                bail!("truncated AudioFrame");
            }
            let seq = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let sample_rate = u32::from_le_bytes([p[4], p[5], p[6], p[7]]);
            let channels = p[8];
            let samples_per_ch = u16::from_le_bytes([p[9], p[10]]);
            let len = u16::from_le_bytes([p[11], p[12]]) as usize;
            if p.len() < 13 + len {
                bail!("truncated AudioFrame data");
            }
            Ok(SessionMessage::AudioFrame {
                seq,
                sample_rate,
                channels,
                samples_per_ch,
                adpcm_data: p[13..13 + len].to_vec(),
            })
        }
        MSG_INPUT_BATCH => {
            if p.is_empty() {
                bail!("truncated InputBatch");
            }
            let count = p[0] as usize;
            let mut idx = 1;
            let mut events = Vec::with_capacity(count);
            for _ in 0..count {
                if p.len() < idx + 5 {
                    bail!("truncated input item");
                }
                let seq = u32::from_le_bytes([p[idx], p[idx + 1], p[idx + 2], p[idx + 3]]);
                let ev_kind = p[idx + 4];
                idx += 5;
                let event = match ev_kind {
                    1 => {
                        if p.len() < idx + 4 {
                            bail!("truncated MouseAbsMove");
                        }
                        let x = u16::from_le_bytes([p[idx], p[idx + 1]]);
                        let y = u16::from_le_bytes([p[idx + 2], p[idx + 3]]);
                        idx += 4;
                        InputEvent::MouseAbsMove { x, y }
                    }
                    2 => {
                        if p.len() < idx + 4 {
                            bail!("truncated MouseRelMove");
                        }
                        let dx = i16::from_le_bytes([p[idx], p[idx + 1]]);
                        let dy = i16::from_le_bytes([p[idx + 2], p[idx + 3]]);
                        idx += 4;
                        InputEvent::MouseRelMove { dx, dy }
                    }
                    3 => {
                        if p.len() < idx + 2 {
                            bail!("truncated MouseButton");
                        }
                        let button = MouseButton::from_u8(p[idx])
                            .ok_or_else(|| anyhow::anyhow!("invalid mouse button"))?;
                        let pressed = p[idx + 1] != 0;
                        idx += 2;
                        InputEvent::MouseButton { button, pressed }
                    }
                    4 => {
                        if p.len() < idx + 4 {
                            bail!("truncated MouseWheel");
                        }
                        let dx = i16::from_le_bytes([p[idx], p[idx + 1]]);
                        let dy = i16::from_le_bytes([p[idx + 2], p[idx + 3]]);
                        idx += 4;
                        InputEvent::MouseWheel { dx, dy }
                    }
                    5 => {
                        if p.len() < idx + 3 {
                            bail!("truncated Key");
                        }
                        let code = u16::from_le_bytes([p[idx], p[idx + 1]]);
                        let key = KeyCode::from_u16(code)
                            .ok_or_else(|| anyhow::anyhow!("unknown keycode {code}"))?;
                        let pressed = p[idx + 2] != 0;
                        idx += 3;
                        InputEvent::Key { key, pressed }
                    }
                    _ => bail!("unknown input event {ev_kind}"),
                };
                events.push(SequencedInput { seq, event });
            }
            Ok(SessionMessage::InputBatch { events })
        }
        MSG_PING => {
            if p.len() < 8 {
                bail!("truncated Ping");
            }
            Ok(SessionMessage::Ping {
                client_ts_us: u64::from_le_bytes(p[..8].try_into().unwrap()),
            })
        }
        MSG_PONG => {
            if p.len() < 8 {
                bail!("truncated Pong");
            }
            Ok(SessionMessage::Pong {
                client_ts_us: u64::from_le_bytes(p[..8].try_into().unwrap()),
            })
        }
        MSG_CONFIG_UPDATE => Ok(SessionMessage::StreamConfigUpdate(read_settings(p)?)),
        MSG_DISCONNECT => Ok(SessionMessage::Disconnect),
        _ => bail!("unknown session msg {kind:#x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{derive_session_keys, SessionCipher};

    #[test]
    fn wire_roundtrip_encrypted_messages() {
        let keys = derive_session_keys("pw", &[1; 16], &[2; 16], &[3; 16]);
        let client = SessionCipher::new(&keys, false).unwrap();
        let host = SessionCipher::new(&keys, true).unwrap();

        let msg = SessionMessage::InputBatch {
            events: vec![
                SequencedInput {
                    seq: 1,
                    event: InputEvent::MouseAbsMove { x: 32000, y: 16000 },
                },
                SequencedInput {
                    seq: 2,
                    event: InputEvent::Key {
                        key: KeyCode::W,
                        pressed: true,
                    },
                },
            ],
        };

        let mut plain = Vec::new();
        let mut ct = Vec::new();
        let mut pkt = Vec::new();
        seal_session_message(&client, 99, &msg, &mut plain, &mut ct, &mut pkt).unwrap();

        match inspect_datagram(&pkt).unwrap() {
            DecodedDatagram::Encrypted {
                session_id,
                seq,
                ciphertext_offset,
                ..
            } => {
                assert_eq!(session_id, 99);
                let out = open_session_message(&host, &pkt, session_id, seq, ciphertext_offset)
                    .unwrap();
                match out {
                    SessionMessage::InputBatch { events } => {
                        assert_eq!(events.len(), 2);
                        assert_eq!(events[1].seq, 2);
                    }
                    _ => panic!("wrong variant"),
                }
            }
            _ => panic!("expected encrypted"),
        }
    }
}

