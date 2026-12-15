//! The player's sample queue: absorbs network jitter, never lets the sound
//! fall behind.

/// Interleaved stereo samples waiting to be played.
#[derive(Debug)]
pub struct Jitter {
    q: std::collections::VecDeque<i16>,
    /// Frames to gather after running dry before playing again.
    start: usize,
    /// Beyond this many frames, the oldest are dropped down to `start`.
    max: usize,
    /// Ran dry: wait until `start` frames are queued.
    filling: bool,
}

impl Jitter {
    /// `start`/`max` in frames (see the fields).
    pub fn new(start: usize, max: usize) -> Jitter {
        Jitter { q: Default::default(), start, max: max.max(start), filling: true }
    }

    pub fn frames(&self) -> usize {
        self.q.len() / 2
    }

    pub fn push(&mut self, samples: &[i16]) {
        self.q.extend(samples);
        if self.frames() > self.max {
            let drop = (self.frames() - self.start) * 2;
            self.q.drain(..drop);
        }
    }

    /// Fills `out` (whole stereo frames) with queued samples times `gain`,
    /// silence where there are none. Returns the frames that were real sound.
    pub fn pull(&mut self, out: &mut [i16], gain: f32) -> usize {
        if self.filling && self.frames() >= self.start {
            self.filling = false;
        }
        let mut n = 0;
        if !self.filling {
            n = (out.len() / 2).min(self.frames());
            for (o, s) in out.iter_mut().zip(self.q.drain(..n * 2)) {
                *o = (s as f32 * gain).clamp(-32768.0, 32767.0) as i16;
            }
            if self.q.is_empty() {
                self.filling = true;
            }
        }
        out[n * 2..].fill(0);
        n
    }

    pub fn clear(&mut self) {
        self.q.clear();
        self.filling = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_start_then_plays_then_refills() {
        let mut j = Jitter::new(2, 10);
        let mut out = [9i16; 4];
        j.push(&[1, 1]);
        assert_eq!(j.pull(&mut out, 1.0), 0, "one frame is below start");
        assert_eq!(out, [0; 4]);
        j.push(&[2, 2]);
        assert_eq!(j.pull(&mut out, 1.0), 2);
        assert_eq!(out, [1, 1, 2, 2]);
        j.push(&[3, 3]);
        assert_eq!(j.pull(&mut out, 1.0), 0, "ran dry: gathers `start` again");
    }

    #[test]
    fn a_backlog_is_cut_to_start() {
        let mut j = Jitter::new(2, 4);
        j.push(&[1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
        assert_eq!(j.frames(), 2);
        let mut out = [0i16; 4];
        j.pull(&mut out, 1.0);
        assert_eq!(out, [4, 4, 5, 5], "the newest frames are kept");
    }

    #[test]
    fn gain_scales_and_clamps() {
        let mut j = Jitter::new(1, 10);
        j.push(&[1000, -30000]);
        let mut out = [0i16; 2];
        j.pull(&mut out, 0.5);
        assert_eq!(out, [500, -15000]);
        j.push(&[30000, -30000]);
        j.pull(&mut out, 2.0);
        assert_eq!(out, [32767, -32768]);
    }
}
