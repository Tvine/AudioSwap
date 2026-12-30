//! Negotiated sliding protection, fixed 4+2 parity, or legacy XOR pairs.
//! The high bit of the authenticated sequence number separates repair nonces
//! from audio nonces. Repair packets never occupy a position on the audio timeline.
pub(crate) mod dual;
#[cfg(not(target_os = "android"))]
mod feedback;
pub(crate) mod sliding;
use crate::PCM;
#[cfg(not(target_os = "android"))]
pub(crate) use feedback::Feedback;

pub const REPAIR: u64 = 1 << 63;
pub type Block = [u8; PCM];

pub fn xor(a: &Block, b: &Block) -> Block {
    std::array::from_fn(|i| a[i] ^ b[i])
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Scheme {
    Pairs,
    Dual,
    Sliding,
}
impl Scheme {
    pub fn dual(self) -> bool {
        self != Self::Pairs
    }

    // Only the negotiated extension uses the two previously reserved
    // repair IDs. R/S end at the first two PCM blocks of this group.
    pub fn last_data(self, id: u64) -> Option<u64> {
        let n = id & !REPAIR;
        if id & REPAIR == 0 {
            Some(n)
        } else if n & 2 != 0 {
            (self == Self::Sliding).then_some((n & !3) + 1)
        } else if self.dual() {
            Some(n | 3)
        } else {
            Some(n + 2)
        }
    }
}

// A deferred repair costs another WASAPI batch. Send early for short
// playout deadlines, interleave across batches when there is headroom.
#[cfg(not(target_os = "android"))]
pub fn early(mode: u8, buffer_ms: u32) -> bool {
    mode == 0 || (mode == crate::AUTO && buffer_ms <= 45)
}

#[cfg(not(target_os = "android"))]
pub struct Encoder {
    scheme: Scheme,
    window: Option<Box<sliding::Window>>,
    first: [Block; 2],
    due: [Option<(u64, Block)>; 2],
}

#[cfg(not(target_os = "android"))]
impl Encoder {
    #[cfg(test)]
    pub fn new(dual: bool) -> Self {
        Self::with_scheme(if dual { Scheme::Dual } else { Scheme::Pairs })
    }

    pub fn with_scheme(scheme: Scheme) -> Self {
        Self {
            scheme,
            window: (scheme == Scheme::Sliding).then(Box::default),
            first: [[0; PCM]; 2],
            due: [None, None],
        }
    }

    #[cfg(test)]
    pub fn push(
        &mut self,
        n: u64,
        pcm: &Block,
        fast: bool,
    ) -> impl Iterator<Item = (u64, Block)> + use<> {
        self.encode(n, pcm, fast, 0)
    }

    pub fn encode(
        &mut self,
        n: u64,
        pcm: &Block,
        fast: bool,
        extra: u8,
    ) -> impl Iterator<Item = (u64, Block)> + use<> {
        let delayed = self.window.as_mut().and_then(|w| w.push(n, pcm));
        let packets = if self.scheme.dual() {
            let index = (n % 4) as usize;
            if index == 0 {
                self.first = [[0; PCM]; 2];
            }
            dual::accumulate(&mut self.first, index, pcm);
            if index == 3 {
                let base = REPAIR | (n - 3);
                if let Some(window) = &mut self.window
                    && extra > 0
                {
                    self.due[0] = window.schedule(base, &self.first, extra, fast);
                } else {
                    self.due = [Some((base, self.first[0])), Some((base + 1, self.first[1]))];
                }
            }
            // Even when the mode changes mid-group, a deferred pair must
            // leave before the next pair can overwrite it.
            if index == 0 || (index == 3 && fast) {
                std::mem::take(&mut self.due)
            } else {
                [None, None]
            }
        } else {
            [self.pair(n, pcm, fast), None]
        };
        delayed.into_iter().chain(packets.into_iter().flatten())
    }

    // A final group may still have repairs scheduled for the next WASAPI
    // batch when the endpoint stops. Keep partial groups intact for resume.
    pub fn flush(&mut self) -> impl Iterator<Item = (u64, Block)> + use<> {
        let pending = self.window.as_mut().map(|w| std::mem::take(&mut w.pending));
        pending
            .into_iter()
            .flatten()
            .chain(std::mem::take(&mut self.due))
            .flatten()
    }

    fn pair(&mut self, n: u64, pcm: &Block, fast: bool) -> Option<(u64, Block)> {
        let lane = (n & 1) as usize;
        if n & 2 == 0 {
            self.first[lane] = *pcm;
            return self.due[lane].take();
        }
        let parity = (REPAIR | (n - 2), xor(&self.first[lane], pcm));
        if fast {
            Some(parity)
        } else {
            // WASAPI usually produces two packets together. Transmit parity with
            // the next batch so dropping either data batch remains repairable.
            self.due[lane] = Some(parity);
            None
        }
    }
}

#[test]
fn idle_flush_never_reissues_a_repair_or_breaks_a_partial_group() {
    for dual in [false, true] {
        let mut normal = Encoder::new(dual);
        let mut paused = Encoder::new(dual);
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        for n in 0..24 {
            let frame = [n as u8; PCM];
            expected.extend(normal.push(n, &frame, false));
            actual.extend(paused.push(n, &frame, false));
            if n == 2 || n % 4 == 3 {
                actual.extend(paused.flush());
                assert!(paused.flush().next().is_none());
            }
            if n % 4 == 3 {
                assert_eq!(actual.len(), (n as usize).div_ceil(2));
            }
        }
        expected.extend(normal.push(24, &[0; PCM], false));
        expected.extend(normal.push(25, &[0; PCM], false));
        assert_eq!(actual, expected);
    }
}
