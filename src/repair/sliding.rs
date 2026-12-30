//! Two adjacent 4+2 groups share additional equations R and S. Each
//! rolling window covers six consecutive PCM blocks and advances by four.
//! The first window is zero-padded on the left. Never include concealed PCM.
use super::{
    Block,
    dual::{INV, MUL},
};

// Columns are the previous four data slots followed by the current four.
// The first two powers of (1, 2, 4, 8) give P/Q. R/S use the next two
// powers over the previous group, and independent rows on the new pair.
const ROWS: [[u8; 8]; 6] = [
    [1, 1, 1, 1, 0, 0, 0, 0],
    [1, 2, 4, 8, 0, 0, 0, 0],
    [0, 0, 0, 0, 1, 1, 1, 1],
    [0, 0, 0, 0, 1, 2, 4, 8],
    [1, 4, 16, 64, 1, 1, 0, 0],
    [1, 8, 64, 58, 1, 2, 0, 0],
];

fn add(dst: &mut [u8], src: &[u8], weight: u8) {
    match weight {
        0 => (),
        1 => {
            for (x, y) in dst.iter_mut().zip(src) {
                *x ^= y;
            }
        }
        _ => {
            let row = &MUL[weight as usize];
            for (x, &y) in dst.iter_mut().zip(src) {
                *x ^= row[y as usize];
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
pub(super) struct Window {
    current: [Block; 2],
    following: [Block; 2],
    pub(super) pending: [Option<(u64, Block)>; 4],
}

#[cfg(not(target_os = "android"))]
impl Default for Window {
    fn default() -> Self {
        Self {
            current: [[0; crate::PCM]; 2],
            following: [[0; crate::PCM]; 2],
            pending: [None; 4],
        }
    }
}

#[cfg(not(target_os = "android"))]
impl Window {
    pub(super) fn push(&mut self, n: u64, pcm: &Block) -> Option<(u64, Block)> {
        let slot = (n % 4) as usize;
        if slot == 0 {
            self.current = std::mem::replace(&mut self.following, [[0; crate::PCM]; 2]);
        }
        for (i, weights) in ROWS[4..].iter().enumerate() {
            add(&mut self.current[i], pcm, weights[4 + slot]);
            add(&mut self.following[i], pcm, weights[slot]);
        }
        self.pending[slot].take()
    }

    // Freeze the plan once per group. With a short buffer send P now
    // so an isolated erasure needn't wait for a retry. With more room,
    // separate P from the originals to protect against a whole batch loss.
    // Send R, [S], [P], Q on consecutive originals of the next group.
    pub(super) fn schedule(
        &mut self,
        base: u64,
        local: &[Block; 2],
        extra: u8,
        fast: bool,
    ) -> Option<(u64, Block)> {
        debug_assert!(self.pending.iter().all(Option::is_none));
        let count = usize::from(extra.min(2));
        for i in 0..count {
            self.pending[i] = Some((base + 2 + i as u64, self.current[i]));
        }
        let p = Some((base, local[0]));
        if !fast {
            self.pending[count] = p;
        }
        self.pending[count + usize::from(!fast)] = Some((base + 1, local[1]));
        if fast { p } else { None }
    }
}

// Eliminate only the tiny coefficient matrix. Rows carry a linear
// combination of the received parity packets. Touch their 960-byte payloads
// only once a unique solution for the requested slot has been proven.
pub(crate) fn recover(
    slot: usize,
    data: [Option<&Block>; 8],
    repairs: [Option<&Block>; 6],
) -> Option<Block> {
    let mut rows = [[0u8; 14]; 6];
    let mut count = 0;
    for (i, repair) in repairs.iter().enumerate() {
        if repair.is_some() {
            rows[count][..8].copy_from_slice(&ROWS[i]);
            rows[count][8 + i] = 1;
            count += 1;
        }
    }
    let mut rank = 0;
    let mut wanted = None;
    for (col, value) in data.iter().enumerate() {
        if value.is_some() {
            continue;
        }
        let Some(pivot) = (rank..count).find(|&r| rows[r][col] != 0) else {
            if col == slot {
                return None;
            }
            continue;
        };
        rows.swap(rank, pivot);
        let divisor = rows[rank][col];
        let scale = &MUL[INV[divisor as usize] as usize];
        let normalized = rows[rank].map(|x| scale[x as usize]);
        rows[rank] = normalized;
        for (i, row) in rows[..count].iter_mut().enumerate() {
            if i != rank {
                let weight = row[col];
                add(row, &normalized, weight);
            }
        }
        if col == slot {
            wanted = Some(rank);
        }
        rank += 1;
    }
    let weights = &rows[wanted?];
    let mut pcm = [0; crate::PCM];
    for (i, packet) in data.into_iter().chain(repairs).enumerate() {
        if i != slot && weights[i] != 0 {
            // A nonzero free variable makes the solution ambiguous.
            add(&mut pcm, packet?, weights[i]);
        }
    }
    Some(pcm)
}
