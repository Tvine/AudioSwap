//! Two independent parity packets for each four PCM packets. The first is
//! XOR, the second is a weighted sum over GF(256), as in RAID-6 P+Q.
//! Operate on PCM bytes only. Authentication is separate and unchanged.
use super::Block;

// Precompute multiplications by the four weights (1, 2, 4, 8) and their
// XORs. The inverse tables use the same byte representation (0x11d).
const fn tables(inverse: bool) -> [[u8; 256]; 16] {
    let mut rows = [[0; 256]; 16];
    let mut weight = 1;
    while weight < 16 {
        let mut i = 0;
        while i < 256 {
            let mut product = 0;
            let mut a = i as u8;
            let mut b = weight;
            while b != 0 {
                if b & 1 != 0 {
                    product ^= a;
                }
                a = if a & 128 != 0 {
                    (a << 1) ^ 0x1d
                } else {
                    a << 1
                };
                b >>= 1;
            }
            if inverse {
                rows[weight][product as usize] = i as u8;
            } else {
                rows[weight][i] = product;
            }
            i += 1;
        }
        weight += 1;
    }
    rows
}
static MUL: [[u8; 256]; 16] = tables(false);
static DIV: [[u8; 256]; 16] = tables(true);

#[cfg(not(target_os = "android"))]
pub(super) fn accumulate([p, q]: &mut [Block; 2], slot: usize, pcm: &Block) {
    let weight = &MUL[1 << slot];
    for i in 0..pcm.len() {
        p[i] ^= pcm[i];
        q[i] ^= weight[pcm[i] as usize];
    }
}

// Return only the requested block. A missing companion can be reconstructed
// independently later, even if the group straddles the playback cursor.
pub(crate) fn recover(
    slot: usize,
    data: [Option<&Block>; 4],
    p: Option<&Block>,
    q: Option<&Block>,
) -> Option<Block> {
    if let Some(pcm) = data[slot] {
        return Some(*pcm);
    }
    let mut missing = data
        .iter()
        .enumerate()
        .filter_map(|(i, v)| (i != slot && v.is_none()).then_some(i));
    let other = missing.next();
    if missing.next().is_some() || (other.is_some() && (p.is_none() || q.is_none())) {
        return None;
    }
    if other.is_none()
        && let Some(p) = p
    {
        // One erasure with P available needs only XOR.
        let mut out = *p;
        for block in data.into_iter().flatten() {
            for (dst, src) in out.iter_mut().zip(block) {
                *dst ^= src;
            }
        }
        return Some(out);
    }
    let mut out = *q?;
    // With two erasures, subtract the other slot's weight times P from
    // Q to eliminate it. With only Q, just remove the known data terms.
    let factor = other.map_or(0, |j| 1 << j);
    if let (Some(p), Some(_)) = (p, other) {
        for (dst, &x) in out.iter_mut().zip(p) {
            *dst ^= MUL[factor][x as usize];
        }
    }
    for (i, block) in data.into_iter().enumerate() {
        if let Some(block) = block {
            let weight = &MUL[(1 << i) ^ factor];
            for (dst, &x) in out.iter_mut().zip(block) {
                *dst ^= weight[x as usize];
            }
        }
    }
    let scale = &DIV[(1 << slot) ^ factor];
    for x in &mut out {
        *x = scale[*x as usize];
    }
    Some(out)
}
