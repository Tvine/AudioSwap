//! Two interleaved XOR lanes per four audio packets: (0, 2) and (1, 3).
//! The high bit of the authenticated sequence number separates repair nonces
//! from audio nonces. Repair packets never occupy a position on the audio timeline.
use crate::PCM;

pub const REPAIR: u64 = 1 << 63;
pub type Block = [u8; PCM];

pub fn xor(a: &Block, b: &Block) -> Block {
    std::array::from_fn(|i| a[i] ^ b[i])
}

// A deferred repair costs another WASAPI batch. Send early for short
// playout deadlines, interleave across batches when there is headroom.
#[cfg(not(target_os = "android"))]
pub fn early(mode: u8, buffer_ms: u32) -> bool {
    mode == 0 || (mode == crate::AUTO && buffer_ms <= 45)
}

#[cfg(not(target_os = "android"))]
pub struct Encoder {
    first: [Block; 2],
    due: [Option<(u64, Block)>; 2],
}

#[cfg(not(target_os = "android"))]
impl Encoder {
    pub fn new() -> Self {
        Self {
            first: [[0; PCM]; 2],
            due: [None, None],
        }
    }

    pub fn push(&mut self, n: u64, pcm: &Block, fast: bool) -> Option<(u64, Block)> {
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
