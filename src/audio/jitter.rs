use std::collections::BTreeMap;

/// Sequence-ordered low-latency jitter buffer holding ~20-50ms of 10ms audio frames.
pub struct AudioJitterBuffer {
    queue: BTreeMap<u32, Vec<i16>>,
    next_play_seq: Option<u32>,
    target_prebuffer_frames: usize,
    max_frames: usize,
    primed: bool,
}

impl AudioJitterBuffer {
    pub fn new(target_prebuffer_frames: usize, max_frames: usize) -> Self {
        Self {
            queue: BTreeMap::new(),
            next_play_seq: None,
            target_prebuffer_frames: target_prebuffer_frames.max(1),
            max_frames: max_frames.max(target_prebuffer_frames + 2),
            primed: false,
        }
    }

    pub fn push(&mut self, seq: u32, pcm: Vec<i16>) {
        if let Some(next) = self.next_play_seq {
            if seq < next {
                return;
            }
        }
        self.queue.insert(seq, pcm);
        while self.queue.len() > self.max_frames {
            if let Some((&oldest, _)) = self.queue.iter().next() {
                self.queue.remove(&oldest);
                self.next_play_seq = Some(oldest + 1);
            }
        }
        if !self.primed && self.queue.len() >= self.target_prebuffer_frames {
            self.primed = true;
            if self.next_play_seq.is_none() {
                self.next_play_seq = self.queue.keys().next().copied();
            }
        }
    }

    pub fn pop(&mut self) -> Option<Vec<i16>> {
        if !self.primed {
            return None;
        }
        if self.queue.is_empty() {
            self.primed = false;
            self.next_play_seq = None;
            return None;
        }
        let (&first_seq, _) = self.queue.iter().next()?;
        let frame = self.queue.remove(&first_seq)?;
        self.next_play_seq = Some(first_seq + 1);
        Some(frame)
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.next_play_seq = None;
        self.primed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_out_of_order_frames_and_bounds_latency() {
        let mut jb = AudioJitterBuffer::new(2, 5);
        assert!(jb.pop().is_none());
        jb.push(2, vec![2; 4]);
        assert!(jb.pop().is_none());
        jb.push(1, vec![1; 4]);
        assert_eq!(jb.pop().unwrap(), vec![1; 4]);
        assert_eq!(jb.pop().unwrap(), vec![2; 4]);
    }
}

