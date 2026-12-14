use std::collections::BTreeMap;

pub const MAX_FRAG_PAYLOAD: usize = 1100;
const HEADER_LEN: usize = 9;
const MAX_PENDING: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompleteFrame {
    pub frame_id: u32,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Split one encoded frame into datagrams: header
/// `frame_id:u32 LE, idx:u16 LE, count:u16 LE, flags:u8` + payload.
pub fn fragment(frame_id: u32, keyframe: bool, data: &[u8]) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(MAX_FRAG_PAYLOAD).collect()
    };
    let count = chunks.len() as u16;
    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, chunk)| {
            let mut d = Vec::with_capacity(HEADER_LEN + chunk.len());
            d.extend_from_slice(&frame_id.to_le_bytes());
            d.extend_from_slice(&(idx as u16).to_le_bytes());
            d.extend_from_slice(&count.to_le_bytes());
            d.push(keyframe as u8);
            d.extend_from_slice(chunk);
            d
        })
        .collect()
}

struct Pending {
    keyframe: bool,
    count: u16,
    parts: Vec<Option<Vec<u8>>>,
    received: u16,
}

pub struct Reassembler {
    pending: BTreeMap<u32, Pending>,
    /// Newest frame id handed out (or skipped past), if any.
    latest: Option<u32>,
    need_key: bool,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Reassembler {
    pub fn new() -> Self {
        Reassembler { pending: BTreeMap::new(), latest: None, need_key: false }
    }

    pub fn needs_keyframe(&self) -> bool {
        self.need_key
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.latest = None;
        self.need_key = false;
    }

    pub fn push(&mut self, datagram: &[u8]) -> Option<CompleteFrame> {
        if datagram.len() < HEADER_LEN {
            return None;
        }
        let frame_id = u32::from_le_bytes(datagram[0..4].try_into().ok()?);
        let idx = u16::from_le_bytes(datagram[4..6].try_into().ok()?);
        let count = u16::from_le_bytes(datagram[6..8].try_into().ok()?);
        let keyframe = datagram[8] & 1 != 0;
        let payload = &datagram[HEADER_LEN..];
        if count == 0 || idx >= count {
            return None;
        }
        if let Some(latest) = self.latest {
            if frame_id <= latest {
                return None;
            }
        }

        let p = self.pending.entry(frame_id).or_insert_with(|| Pending {
            keyframe,
            count,
            parts: vec![None; count as usize],
            received: 0,
        });
        if p.count != count {
            return None;
        }
        if p.parts[idx as usize].is_none() {
            p.parts[idx as usize] = Some(payload.to_vec());
            p.received += 1;
        }

        let complete = p.received == p.count;
        if complete {
            let p = self.pending.remove(&frame_id)?;
            return self.finish(frame_id, p);
        }

        // Keep at most MAX_PENDING incomplete frames; evicting the oldest
        // means that frame will never arrive, so a keyframe is needed.
        while self.pending.len() > MAX_PENDING {
            if let Some((&oldest, _)) = self.pending.iter().next() {
                self.pending.remove(&oldest);
                self.need_key = true;
            }
        }
        None
    }

    fn finish(&mut self, frame_id: u32, p: Pending) -> Option<CompleteFrame> {
        // Anything still pending that is older than this frame is dead.
        let older: Vec<u32> = self.pending.range(..frame_id).map(|(k, _)| *k).collect();
        let dropped_older = !older.is_empty();
        for k in older {
            self.pending.remove(&k);
        }

        let gap = match self.latest {
            Some(l) => frame_id > l + 1,
            None => false,
        };
        if gap || dropped_older {
            self.need_key = true;
        }
        self.latest = Some(frame_id);

        if p.keyframe {
            self.need_key = false;
        } else if self.need_key {
            return None;
        }
        let mut data = Vec::new();
        for part in p.parts.into_iter().flatten() {
            data.extend_from_slice(&part);
        }
        Some(CompleteFrame { frame_id, keyframe: p.keyframe, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(r: &mut Reassembler, ds: Vec<Vec<u8>>) -> Option<CompleteFrame> {
        let mut out = None;
        for d in ds {
            out = r.push(&d).or(out);
        }
        out
    }

    #[test]
    fn roundtrip_large_frame() {
        let data: Vec<u8> = (0..50_000u32).map(|i| i as u8).collect();
        let mut r = Reassembler::new();
        let mut out = None;
        for d in fragment(7, true, &data) {
            assert!(d.len() <= MAX_FRAG_PAYLOAD + 9);
            out = r.push(&d).or(out);
        }
        let f = out.unwrap();
        assert_eq!(f.frame_id, 7);
        assert!(f.keyframe);
        assert_eq!(f.data, data);
    }

    #[test]
    fn out_of_order_fragments_ok() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 3) as u8).collect();
        let mut ds = fragment(1, false, &data);
        ds.reverse();
        let mut r = Reassembler::new();
        let f = feed(&mut r, ds).unwrap();
        assert_eq!(f.data, data);
    }

    #[test]
    fn drops_stale_frames() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, fragment(8, true, &[8; 3000])).is_some());
        assert!(feed(&mut r, fragment(7, true, &[7; 3000])).is_none());
    }

    #[test]
    fn loss_requires_keyframe_then_recovers() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, fragment(1, true, &[1; 3000])).is_some());
        let mut f2 = fragment(2, false, &[2; 3000]);
        f2.pop();
        feed(&mut r, f2);
        assert!(feed(&mut r, fragment(3, false, &[3; 3000])).is_none());
        assert!(r.needs_keyframe());
        // Non-keyframes stay suppressed while a keyframe is outstanding.
        assert!(feed(&mut r, fragment(4, false, &[4; 3000])).is_none());
        assert!(feed(&mut r, fragment(5, true, &[5; 3000])).is_some());
        assert!(!r.needs_keyframe());
    }

    #[test]
    fn missing_whole_frame_requires_keyframe() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, fragment(1, true, &[1; 100])).is_some());
        assert!(feed(&mut r, fragment(3, false, &[3; 100])).is_none());
        assert!(r.needs_keyframe());
    }

    #[test]
    fn pending_is_capped_at_four() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, fragment(1, true, &[1; 100])).is_some());
        for id in 2..=8u32 {
            let mut f = fragment(id, false, &[0; 3000]);
            f.pop();
            feed(&mut r, f);
        }
        assert!(r.pending.len() <= 4);
        assert!(r.needs_keyframe());
    }

    #[test]
    fn reset_after_size_change() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, fragment(50, true, &[1; 3000])).is_some());
        r.reset();
        assert!(!r.needs_keyframe());
        let f = feed(&mut r, fragment(1, true, &[2; 3000])).unwrap();
        assert_eq!(f.frame_id, 1);
    }

    #[test]
    fn garbage_datagram_ignored() {
        let mut r = Reassembler::new();
        assert!(r.push(&[1, 2]).is_none());
        assert!(r.push(&[0; 9]).is_none()); // count == 0
    }
}
