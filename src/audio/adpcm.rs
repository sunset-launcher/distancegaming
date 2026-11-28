use anyhow::{bail, Result};

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442,
    11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

#[derive(Clone, Copy)]
struct AdpcmState {
    predictor: i32,
    index: i32,
}

impl AdpcmState {
    fn encode_nibble(&mut self, sample: i16) -> u8 {
        let mut diff = sample as i32 - self.predictor;
        let sign = if diff < 0 {
            diff = -diff;
            8u8
        } else {
            0u8
        };

        let step = STEP_TABLE[self.index as usize];
        let mut delta = 0u8;
        let mut vpdiff = step >> 3;

        if diff >= step {
            delta |= 4;
            diff -= step;
            vpdiff += step;
        }
        if diff >= (step >> 1) {
            delta |= 2;
            diff -= step >> 1;
            vpdiff += step >> 1;
        }
        if diff >= (step >> 2) {
            delta |= 1;
            vpdiff += step >> 2;
        }

        if sign != 0 {
            self.predictor -= vpdiff;
        } else {
            self.predictor += vpdiff;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);

        let nibble = delta | sign;
        self.index = (self.index + INDEX_TABLE[nibble as usize] as i32).clamp(0, 88);
        nibble
    }

    fn decode_nibble(&mut self, nibble: u8) -> i16 {
        let step = STEP_TABLE[self.index as usize];
        let mut vpdiff = step >> 3;
        if (nibble & 4) != 0 {
            vpdiff += step;
        }
        if (nibble & 2) != 0 {
            vpdiff += step >> 1;
        }
        if (nibble & 1) != 0 {
            vpdiff += step >> 2;
        }
        if (nibble & 8) != 0 {
            self.predictor -= vpdiff;
        } else {
            self.predictor += vpdiff;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.index = (self.index + INDEX_TABLE[(nibble & 0x0F) as usize] as i32).clamp(0, 88);
        self.predictor as i16
    }
}

fn pick_initial_index(s0: i16, s1: i16) -> i32 {
    let delta = (s1 as i32 - s0 as i32).abs();
    STEP_TABLE
        .iter()
        .position(|&step| step >= delta / 2)
        .unwrap_or(88) as i32
}

/// Encodes interleaved stereo PCM (`[L0, R0, L1, R1, ...]`) into a self-contained
/// stateless IMA-ADPCM packet: 8-byte header (`L pred+idx, R pred+idx`) + packed L/R nibbles.
/// For 480 stereo samples (10 ms @ 48 kHz) this outputs 487 bytes.
pub fn encode_stereo_ima_adpcm(pcm: &[i16], out: &mut Vec<u8>) {
    out.clear();
    if pcm.len() < 2 {
        return;
    }
    let samples_per_ch = pcm.len() / 2;
    out.reserve(8 + samples_per_ch);

    let l0 = pcm[0];
    let r0 = pcm[1];
    let idx_l = if samples_per_ch > 1 {
        pick_initial_index(l0, pcm[2])
    } else {
        0
    };
    let idx_r = if samples_per_ch > 1 {
        pick_initial_index(r0, pcm[3])
    } else {
        0
    };

    let mut state_l = AdpcmState {
        predictor: l0 as i32,
        index: idx_l,
    };
    let mut state_r = AdpcmState {
        predictor: r0 as i32,
        index: idx_r,
    };

    out.extend_from_slice(&l0.to_le_bytes());
    out.push(idx_l as u8);
    out.push(0);
    out.extend_from_slice(&r0.to_le_bytes());
    out.push(idx_r as u8);
    out.push(0);

    for i in 1..samples_per_ch {
        let nl = state_l.encode_nibble(pcm[i * 2]);
        let nr = state_r.encode_nibble(pcm[i * 2 + 1]);
        out.push((nl & 0x0F) | ((nr & 0x0F) << 4));
    }
}

pub fn decode_stereo_ima_adpcm(data: &[u8], samples_per_ch: usize, out: &mut Vec<i16>) -> Result<()> {
    out.clear();
    if samples_per_ch == 0 {
        return Ok(());
    }
    if data.len() < 8 {
        bail!("IMA-ADPCM frame too short");
    }
    let expected_bytes = 8 + (samples_per_ch - 1);
    if data.len() < expected_bytes {
        bail!(
            "IMA-ADPCM truncated: got {}, need {}",
            data.len(),
            expected_bytes
        );
    }

    let l0 = i16::from_le_bytes([data[0], data[1]]);
    let idx_l = (data[2] as i32).clamp(0, 88);
    let r0 = i16::from_le_bytes([data[4], data[5]]);
    let idx_r = (data[6] as i32).clamp(0, 88);

    let mut state_l = AdpcmState {
        predictor: l0 as i32,
        index: idx_l,
    };
    let mut state_r = AdpcmState {
        predictor: r0 as i32,
        index: idx_r,
    };

    out.reserve(samples_per_ch * 2);
    out.push(l0);
    out.push(r0);

    for &byte in &data[8..8 + (samples_per_ch - 1)] {
        let nl = byte & 0x0F;
        let nr = (byte >> 4) & 0x0F;
        out.push(state_l.decode_nibble(nl));
        out.push(state_r.decode_nibble(nr));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_stereo_roundtrip_sine() {
        let mut pcm = Vec::with_capacity(480 * 2);
        for i in 0..480 {
            let s = ((i as f32 * 0.1).sin() * 14000.0) as i16;
            pcm.push(s);
            pcm.push(-s);
        }
        let mut encoded = Vec::new();
        encode_stereo_ima_adpcm(&pcm, &mut encoded);
        assert_eq!(encoded.len(), 8 + 479);

        let mut decoded = Vec::new();
        decode_stereo_ima_adpcm(&encoded, 480, &mut decoded).unwrap();
        assert_eq!(decoded.len(), pcm.len());

        let max_err = pcm
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (*a as i32 - *b as i32).abs())
            .max()
            .unwrap();
        assert!(max_err < 1200, "max_err too high: {max_err}");
    }
}

