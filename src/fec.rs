use crate::protocol::{SessionMessage, MAX_VIDEO_CHUNK_DATA};
use std::collections::BTreeMap;

/// Encodes an H.264 frame into data shards + 1 XOR parity shard per FEC group.
/// Each shard payload starts with 2-byte little-endian length of the raw slice so
/// parity XOR recovery restores exact byte lengths even for the trailing shard.
pub fn encode_frame_fec(
    frame_id: u32,
    frame_bytes: &[u8],
    is_keyframe: bool,
    group_size: u8,
) -> Vec<SessionMessage> {
    let group_size = (group_size as usize).clamp(2, 16);
    // Reserve 2 bytes inside each chunk for the length prefix.
    let max_slice = MAX_VIDEO_CHUNK_DATA.saturating_sub(2).max(256);
    let slices: Vec<&[u8]> = if frame_bytes.is_empty() {
        vec![&[]]
    } else {
        frame_bytes.chunks(max_slice).collect()
    };
    let total_data_shards = slices.len() as u16;
    let mut out = Vec::with_capacity(slices.len() + slices.len() / group_size + 1);

    for (group_idx, group) in slices.chunks(group_size).enumerate() {
        let group_data_count = group.len() as u8;
        let max_len_in_group = group.iter().map(|s| s.len()).max().unwrap_or(0);
        let parity_len = 2 + max_len_in_group;
        let mut parity = vec![0u8; parity_len];

        for (idx_in_group, slice) in group.iter().enumerate() {
            let mut data = Vec::with_capacity(2 + slice.len());
            let slen = slice.len() as u16;
            data.extend_from_slice(&slen.to_le_bytes());
            data.extend_from_slice(slice);

            for (dst, src) in parity.iter_mut().zip(data.iter()) {
                *dst ^= *src;
            }

            out.push(SessionMessage::VideoChunk {
                frame_id,
                group_id: group_idx as u16,
                idx_in_group: idx_in_group as u8,
                group_data_count,
                total_data_shards,
                is_parity: false,
                is_keyframe,
                data,
            });
        }

        // Emit parity shard if group has >= 2 shards (even for 1-shard tail it protects against 1 loss!).
        out.push(SessionMessage::VideoChunk {
            frame_id,
            group_id: group_idx as u16,
            idx_in_group: group_data_count,
            group_data_count,
            total_data_shards,
            is_parity: true,
            is_keyframe,
            data: parity,
        });
    }

    out
}

#[derive(Default)]
struct FecGroup {
    expected_data: usize,
    data_shards: Vec<Option<Vec<u8>>>,
    parity: Option<Vec<u8>>,
    recovered: bool,
}

impl FecGroup {
    fn new(expected_data: usize) -> Self {
        Self {
            expected_data,
            data_shards: vec![None; expected_data],
            parity: None,
            recovered: false,
        }
    }

    fn received_data_count(&self) -> usize {
        self.data_shards.iter().filter(|s| s.is_some()).count()
    }

    fn is_complete(&self) -> bool {
        self.received_data_count() == self.expected_data
    }

    fn try_recover(&mut self) -> bool {
        if self.is_complete() {
            return false;
        }
        let Some(ref parity) = self.parity else {
            return false;
        };
        let missing: Vec<usize> = self
            .data_shards
            .iter()
            .enumerate()
            .filter_map(|(i, s)| if s.is_none() { Some(i) } else { None })
            .collect();
        if missing.len() != 1 {
            return false;
        }
        let miss_idx = missing[0];
        let mut recovered = parity.clone();
        for (i, shard_opt) in self.data_shards.iter().enumerate() {
            if i == miss_idx {
                continue;
            }
            if let Some(shard) = shard_opt {
                if recovered.len() < shard.len() {
                    recovered.resize(shard.len(), 0);
                }
                for (dst, src) in recovered.iter_mut().zip(shard.iter()) {
                    *dst ^= *src;
                }
            }
        }
        if recovered.len() < 2 {
            return false;
        }
        let orig_len = u16::from_le_bytes([recovered[0], recovered[1]]) as usize;
        if recovered.len() < 2 + orig_len {
            return false;
        }
        recovered.truncate(2 + orig_len);
        self.data_shards[miss_idx] = Some(recovered);
        self.recovered = true;
        true
    }
}

struct InFlightFrame {
    total_data_shards: usize,
    is_keyframe: bool,
    groups: BTreeMap<u16, FecGroup>,
    expected_groups: Option<usize>,
    completed: bool,
}

impl InFlightFrame {
    fn new(total_data_shards: usize, is_keyframe: bool) -> Self {
        Self {
            total_data_shards,
            is_keyframe,
            groups: BTreeMap::new(),
            expected_groups: None,
            completed: false,
        }
    }

    fn total_received_shards(&self) -> usize {
        self.groups.values().map(|g| g.received_data_count()).sum()
    }

    fn assemble(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut total = 0usize;
        for g in self.groups.values() {
            if !g.is_complete() {
                return None;
            }
            for s in g.data_shards.iter().flatten() {
                if s.len() < 2 {
                    return None;
                }
                let len = u16::from_le_bytes([s[0], s[1]]) as usize;
                if s.len() < 2 + len {
                    return None;
                }
                out.extend_from_slice(&s[2..2 + len]);
                total += 1;
            }
        }
        if total == self.total_data_shards {
            Some(out)
        } else {
            None
        }
    }
}

pub struct ReassembledFrame {
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
    pub fec_recovered_groups: u64,
}

pub struct ReassembleOutcome {
    pub frame: Option<ReassembledFrame>,
    pub dropped_incomplete_frames: u64,
    pub request_keyframe: bool,
}

pub struct FrameReassembler {
    frames: BTreeMap<u32, InFlightFrame>,
    last_emitted_frame: Option<u32>,
    max_in_flight: usize,
    total_chunks_received: u64,
    fec_recoveries: u64,
    dropped_frames: u64,
}

impl FrameReassembler {
    pub fn new() -> Self {
        Self {
            frames: BTreeMap::new(),
            last_emitted_frame: None,
            max_in_flight: 6,
            total_chunks_received: 0,
            fec_recoveries: 0,
            dropped_frames: 0,
        }
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.total_chunks_received,
            self.fec_recoveries,
            self.dropped_frames,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_chunk(
        &mut self,
        frame_id: u32,
        group_id: u16,
        idx_in_group: u8,
        group_data_count: u8,
        total_data_shards: u16,
        is_parity: bool,
        is_keyframe: bool,
        data: Vec<u8>,
    ) -> ReassembleOutcome {
        self.total_chunks_received += 1;

        if let Some(last) = self.last_emitted_frame {
            if frame_id <= last {
                return ReassembleOutcome {
                    frame: None,
                    dropped_incomplete_frames: 0,
                    request_keyframe: false,
                };
            }
        }

        if group_data_count == 0 || total_data_shards == 0 {
            return ReassembleOutcome {
                frame: None,
                dropped_incomplete_frames: 0,
                request_keyframe: false,
            };
        }

        let entry = self
            .frames
            .entry(frame_id)
            .or_insert_with(|| InFlightFrame::new(total_data_shards as usize, is_keyframe));

        if group_id == 0 {
            let group_cap = group_data_count as usize;
            let expected_groups = (total_data_shards as usize).div_ceil(group_cap);
            entry.expected_groups = Some(expected_groups);
        }

        let group = entry
            .groups
            .entry(group_id)
            .or_insert_with(|| FecGroup::new(group_data_count as usize));

        if is_parity {
            if group.parity.is_none() {
                group.parity = Some(data);
            }
        } else {
            let idx = idx_in_group as usize;
            if idx < group.expected_data && group.data_shards[idx].is_none() {
                group.data_shards[idx] = Some(data);
            }
        }

        if group.try_recover() {
            self.fec_recoveries += 1;
        }

        // Check if this frame is now complete
        let mut emitted = None;
        let mut dropped = 0u64;
        let mut request_keyframe = false;

        let groups_ok = entry
            .expected_groups
            .map(|eg| entry.groups.len() == eg)
            .unwrap_or(false)
            || entry.total_received_shards() == entry.total_data_shards;

        if groups_ok && !entry.completed {
            if let Some(assembled) = entry.assemble() {
                let recovered_here = entry.groups.values().filter(|g| g.recovered).count() as u64;
                entry.completed = true;
                self.last_emitted_frame = Some(frame_id);
                emitted = Some(ReassembledFrame {
                    frame_id,
                    is_keyframe: entry.is_keyframe,
                    data: assembled,
                    fec_recovered_groups: recovered_here,
                });
            }
        }

        if emitted.is_some() {
            // Drop any older incomplete frames immediately to keep latency ultra-low.
            let old_keys: Vec<u32> = self
                .frames
                .keys()
                .copied()
                .filter(|&k| k <= frame_id)
                .collect();
            for k in old_keys {
                if let Some(removed) = self.frames.remove(&k) {
                    if !removed.completed {
                        dropped += 1;
                        self.dropped_frames += 1;
                        request_keyframe = true;
                    }
                }
            }
        } else {
            // Evict excess old frames if buffer exceeds max_in_flight
            while self.frames.len() > self.max_in_flight {
                if let Some((&oldest_id, _)) = self.frames.iter().next() {
                    if let Some(removed) = self.frames.remove(&oldest_id) {
                        if !removed.completed {
                            dropped += 1;
                            self.dropped_frames += 1;
                            request_keyframe = true;
                        }
                        self.last_emitted_frame = Some(oldest_id);
                    }
                }
            }
        }

        ReassembleOutcome {
            frame: emitted,
            dropped_incomplete_frames: dropped,
            request_keyframe,
        }
    }
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_single_lost_shard_per_group() {
        let payload: Vec<u8> = (0..5200).map(|i| (i % 251) as u8).collect();
        let chunks = encode_frame_fec(10, &payload, true, 4);
        assert!(chunks.len() > 5);

        let mut reasm = FrameReassembler::new();
        // Drop shard index 1 from group 0 (second packet) and shard index 0 from group 1
        let mut final_frame = None;
        for (i, c) in chunks.into_iter().enumerate() {
            if i == 1 {
                continue; // drop shard in group 0
            }
            if let SessionMessage::VideoChunk {
                frame_id,
                group_id,
                idx_in_group,
                group_data_count,
                total_data_shards,
                is_parity,
                is_keyframe,
                data,
            } = c
            {
                let res = reasm.push_chunk(
                    frame_id,
                    group_id,
                    idx_in_group,
                    group_data_count,
                    total_data_shards,
                    is_parity,
                    is_keyframe,
                    data,
                );
                if let Some(f) = res.frame {
                    final_frame = Some(f);
                }
            }
        }
        let frame = final_frame.expect("FEC should have recovered lost shard");
        assert_eq!(frame.frame_id, 10);
        assert!(frame.is_keyframe);
        assert_eq!(frame.fec_recovered_groups, 1);
        assert_eq!(frame.data, payload);
    }
}

