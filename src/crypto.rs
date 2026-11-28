use anyhow::{bail, Result};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf;
use ring::hmac;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};

pub const AEAD_TAG_LEN: usize = 16;
const PBKDF2_ITERS: u32 = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    ClientToHost = 1,
    HostToClient = 2,
}

pub fn fill_random(buf: &mut [u8]) -> Result<()> {
    let rng = SystemRandom::new();
    rng.fill(buf)
        .map_err(|_| anyhow::anyhow!("CSPRNG failure"))
}

pub fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = fill_random(&mut b);
    u32::from_le_bytes(b)
}

pub fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = fill_random(&mut b);
    u64::from_le_bytes(b)
}

pub struct DerivedKeys {
    pub c2h_key: [u8; 32],
    pub h2c_key: [u8; 32],
    pub auth_key: [u8; 32],
}

pub fn derive_session_keys(
    password: &str,
    salt: &[u8; 16],
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
) -> DerivedKeys {
    let mut master = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ITERS).unwrap(),
        salt,
        password.as_bytes(),
        &mut master,
    );

    let mut info_salt = Vec::with_capacity(32);
    info_salt.extend_from_slice(client_nonce);
    info_salt.extend_from_slice(host_nonce);

    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &info_salt).extract(&master);

    let mut c2h_key = [0u8; 32];
    let mut h2c_key = [0u8; 32];
    let mut auth_key = [0u8; 32];

    expand_32(&prk, b"dg01-c2h", &mut c2h_key);
    expand_32(&prk, b"dg01-h2c", &mut h2c_key);
    expand_32(&prk, b"dg01-auth", &mut auth_key);

    DerivedKeys {
        c2h_key,
        h2c_key,
        auth_key,
    }
}

fn expand_32(prk: &hkdf::Prk, label: &'static [u8], out: &mut [u8; 32]) {
    struct Len32;
    impl hkdf::KeyType for Len32 {
        fn len(&self) -> usize {
            32
        }
    }
    let info = [label];
    let okm = prk.expand(&info, Len32).expect("valid hkdf length");
    okm.fill(out).expect("hkdf fill");
}

pub fn compute_auth_tag(
    auth_key: &[u8; 32],
    session_id: u32,
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, auth_key);
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(b"DG01-AUTH");
    ctx.update(&session_id.to_le_bytes());
    ctx.update(client_nonce);
    ctx.update(host_nonce);
    let tag = ctx.sign();
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

pub fn verify_auth_tag(
    auth_key: &[u8; 32],
    session_id: u32,
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
    tag: &[u8; 32],
) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, auth_key);
    let mut msg = Vec::with_capacity(9 + 4 + 32);
    msg.extend_from_slice(b"DG01-AUTH");
    msg.extend_from_slice(&session_id.to_le_bytes());
    msg.extend_from_slice(client_nonce);
    msg.extend_from_slice(host_nonce);
    hmac::verify(&key, &msg, tag).is_ok()
}

const REPLAY_WORDS: usize = 8; // 8 * 64 = 512 packets sliding window

struct ReplayWindow {
    max_seq: u64,
    bitmap: [u64; REPLAY_WORDS],
    initialized: bool,
}

impl ReplayWindow {
    fn new() -> Self {
        Self {
            max_seq: 0,
            bitmap: [0; REPLAY_WORDS],
            initialized: false,
        }
    }

    fn shift_left(&mut self, shift: usize) {
        if shift >= REPLAY_WORDS * 64 {
            self.bitmap = [0; REPLAY_WORDS];
            return;
        }
        let word_shift = shift / 64;
        let bit_shift = shift % 64;
        if word_shift > 0 {
            for i in (word_shift..REPLAY_WORDS).rev() {
                self.bitmap[i] = self.bitmap[i - word_shift];
            }
            for i in 0..word_shift {
                self.bitmap[i] = 0;
            }
        }
        if bit_shift > 0 {
            for i in (1..REPLAY_WORDS).rev() {
                self.bitmap[i] =
                    (self.bitmap[i] << bit_shift) | (self.bitmap[i - 1] >> (64 - bit_shift));
            }
            self.bitmap[0] <<= bit_shift;
        }
    }

    fn check_and_update(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.bitmap[0] = 1;
            return true;
        }
        if seq > self.max_seq {
            let shift = (seq - self.max_seq) as usize;
            self.shift_left(shift);
            self.bitmap[0] |= 1;
            self.max_seq = seq;
            true
        } else {
            let diff = (self.max_seq - seq) as usize;
            if diff >= REPLAY_WORDS * 64 {
                return false;
            }
            let word = diff / 64;
            let bit = diff % 64;
            let mask = 1u64 << bit;
            if (self.bitmap[word] & mask) != 0 {
                return false;
            }
            self.bitmap[word] |= mask;
            true
        }
    }
}

pub struct SessionCipher {
    tx_key: LessSafeKey,
    rx_key: LessSafeKey,
    tx_dir: Direction,
    rx_dir: Direction,
    tx_seq: AtomicU64,
    rx_window: parking_lot::Mutex<ReplayWindow>,
}

impl SessionCipher {
    pub fn new(keys: &DerivedKeys, is_host: bool) -> Result<Self> {
        let (tx_bytes, rx_bytes, tx_dir, rx_dir) = if is_host {
            (
                &keys.h2c_key,
                &keys.c2h_key,
                Direction::HostToClient,
                Direction::ClientToHost,
            )
        } else {
            (
                &keys.c2h_key,
                &keys.h2c_key,
                Direction::ClientToHost,
                Direction::HostToClient,
            )
        };

        let tx_unbound = UnboundKey::new(&CHACHA20_POLY1305, tx_bytes)
            .map_err(|_| anyhow::anyhow!("invalid tx key"))?;
        let rx_unbound = UnboundKey::new(&CHACHA20_POLY1305, rx_bytes)
            .map_err(|_| anyhow::anyhow!("invalid rx key"))?;

        Ok(Self {
            tx_key: LessSafeKey::new(tx_unbound),
            rx_key: LessSafeKey::new(rx_unbound),
            tx_dir,
            rx_dir,
            tx_seq: AtomicU64::new(1),
            rx_window: parking_lot::Mutex::new(ReplayWindow::new()),
        })
    }

    fn make_nonce(dir: Direction, seq: u64) -> Nonce {
        let mut n = [0u8; 12];
        n[0] = dir as u8;
        n[4..12].copy_from_slice(&seq.to_le_bytes());
        Nonce::assume_unique_for_key(n)
    }

    /// Encrypts `plaintext` in-place into `out`, returning `(seq, total_len)` where `out` contains `ciphertext || 16B tag`.
    pub fn encrypt_into(&self, aad: &[u8], plaintext: &[u8], out: &mut Vec<u8>) -> Result<u64> {
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        out.clear();
        out.extend_from_slice(plaintext);
        let nonce = Self::make_nonce(self.tx_dir, seq);
        self.tx_key
            .seal_in_place_append_tag(nonce, Aad::from(aad), out)
            .map_err(|_| anyhow::anyhow!("AEAD seal failed"))?;
        Ok(seq)
    }

    /// Decrypts `ciphertext_and_tag` using `seq` and `aad`, verifying replay protection.
    pub fn decrypt_vec(&self, seq: u64, aad: &[u8], ciphertext_and_tag: &[u8]) -> Result<Vec<u8>> {
        if ciphertext_and_tag.len() < AEAD_TAG_LEN {
            bail!("ciphertext too short");
        }
        {
            let mut win = self.rx_window.lock();
            if !win.check_and_update(seq) {
                bail!("replayed or stale packet seq={seq}");
            }
        }
        let mut buf = ciphertext_and_tag.to_vec();
        let nonce = Self::make_nonce(self.rx_dir, seq);
        let plain_len = self
            .rx_key
            .open_in_place(nonce, Aad::from(aad), &mut buf)
            .map_err(|_| anyhow::anyhow!("AEAD authentication failed"))?
            .len();
        buf.truncate(plain_len);
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_replay_protection() {
        let salt = [7u8; 16];
        let cn = [1u8; 16];
        let hn = [2u8; 16];
        let keys_c = derive_session_keys("secret-pass", &salt, &cn, &hn);
        let keys_h = derive_session_keys("secret-pass", &salt, &cn, &hn);

        assert_eq!(keys_c.c2h_key, keys_h.c2h_key);
        assert_eq!(keys_c.h2c_key, keys_h.h2c_key);

        let tag = compute_auth_tag(&keys_c.auth_key, 42, &cn, &hn);
        assert!(verify_auth_tag(&keys_h.auth_key, 42, &cn, &hn, &tag));
        assert!(!verify_auth_tag(&keys_h.auth_key, 43, &cn, &hn, &tag));

        let client = SessionCipher::new(&keys_c, false).unwrap();
        let host = SessionCipher::new(&keys_h, true).unwrap();

        let mut ct = Vec::new();
        let seq = client.encrypt_into(b"hdr", b"hello-udp", &mut ct).unwrap();
        let pt = host.decrypt_vec(seq, b"hdr", &ct).unwrap();
        assert_eq!(pt, b"hello-udp");

        // Replay must fail
        assert!(host.decrypt_vec(seq, b"hdr", &ct).is_err());

        // Wrong AAD must fail
        let seq2 = client.encrypt_into(b"hdr2", b"payload", &mut ct).unwrap();
        assert!(host.decrypt_vec(seq2, b"bad", &ct).is_err());

        // Large out-of-order window (200 packets behind) must still succeed
        let mut win = ReplayWindow::new();
        assert!(win.check_and_update(1));
        assert!(win.check_and_update(300));
        assert!(win.check_and_update(100)); // 200 behind
        assert!(!win.check_and_update(100)); // duplicate
        assert!(win.check_and_update(900));
        assert!(!win.check_and_update(300)); // >512 behind
    }
}

