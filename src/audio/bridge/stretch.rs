//! A short waveform-similarity overlap-add search. A single stereo offset
//! preserves the relative timing of the channels. No FFT, locks, heap or
//! lookahead beyond the PCM already published at callback entry.
use super::{FADE, Ring};

// Move the splice away from a poor match at the callback boundary.
// The source cursor is held for exactly lag frames including the prefix.
pub(super) fn splice(
    ring: &Ring,
    pos: u32,
    available: u32,
    min: u32,
    max: u32,
) -> Option<(u32, u32, u32)> {
    // At most six candidate windows. Prefer a full 2 ms fade.
    for (offset, fade) in [
        (0, FADE),
        (48, FADE),
        (96, FADE),
        (0, 48),
        (48, 48),
        (96, 48),
    ] {
        let span = offset + fade;
        if available > span
            && let Some(lag) = find(ring, pos.wrapping_add(offset), min.max(span), max, fade)
        {
            return Some((lag, offset, fade));
        }
    }
    None
}

/// Search a 1–2 ms overlap at every possible sample offset. Sparse scoring
/// is only a shortlist: verify every sample of the winning splice.
fn find(ring: &Ring, pos: u32, min: u32, max: u32, fade: u32) -> Option<u32> {
    if min > max || min < fade {
        return None;
    }
    let mut power = [0.; 2];
    let mut dc = [0.; 2];
    for i in 0..fade {
        let v = ring.sample(pos.wrapping_add(i));
        for c in 0..2 {
            power[c] += v[c] * v[c];
            dc[c] += v[c];
        }
    }
    let floor = fade as f32 * 64. * 64.;
    if (0..2).all(|c| power[c] - dc[c] * dc[c] / (fade as f32) < floor) {
        return None;
    }
    let weights = power.map(|e| 1. / e.max(floor));
    let mut best = (f32::INFINITY, 0);
    // Prefer a longer match when several periods agree exactly.
    for lag in (min..=max).rev() {
        let mut err = 0.;
        for i in (0..fade).step_by(4) {
            let at = pos.wrapping_add(i);
            let a = ring.sample(at);
            let b = ring.sample(at.wrapping_sub(lag));
            err += (a[0] - b[0]).powi(2) * weights[0] + (a[1] - b[1]).powi(2) * weights[1];
            if err >= best.0 {
                break;
            }
        }
        if err < best.0 {
            best = (err, lag);
        }
    }
    let lag = best.1;
    let mut error = [0.; 2];
    let mut energy = [0.; 2];
    let mut peak = [0.; 2];
    let mut slope = [0.; 2];
    let mut edge = [0.; 2];
    let start = pos.wrapping_sub(lag);
    let mut prev = ring.sample(start.wrapping_sub(1));
    for i in 0..lag + fade {
        let v = ring.sample(start.wrapping_add(i));
        for c in 0..2 {
            if i < fade {
                error[c] += (ring.sample(pos.wrapping_add(i))[c] - v[c]).powi(2);
            }
            let diff = (v[c] - prev[c]).powi(2);
            slope[c] += diff;
            edge[c] = diff.max(edge[c]);
            energy[c] += v[c] * v[c];
            peak[c] = (v[c] * v[c]).max(peak[c]);
        }
        prev = v;
    }
    // Never replay an onset, including in the quieter channel. Compare
    // energy in the full insert with the actual audio at the splice.
    let len = (lag + fade) as f32;
    for c in 0..2 {
        if error[c] > 0.12 * power[c]
            || peak[c] * len > 10. * energy[c]
            || edge[c] * len > 16. * slope[c]
            || energy[c] * fade as f32 > 2.5 * power[c] * len
        {
            return None;
        }
    }
    Some(lag)
}
