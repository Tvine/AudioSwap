//! Fallback for a changing pitched sound mixed with a steady background.
//! Choose one lag for both channels. A candidate selected by its smooth
//! component still has to pass the full-resolution checks on both sides.
use super::{FRAMES, Ring};

pub(super) struct Match {
    pub period: u32,
    pub diffuse: [bool; 2],
}

const WINDOW: u32 = 192;

// Use the 4 ms ending at the crossfade, including the last played samples.
// Reject DC, quiet channels and rough waveforms as pitch references.
fn weights(ring: &Ring, end: u32) -> [f32; 2] {
    let mut dc = [0.; 2];
    let mut energy = [0.; 2];
    let mut roughness = [0.; 2];
    let mut prev = ring.sample(end.wrapping_sub(WINDOW + 1));
    for i in (1..=WINDOW).rev() {
        let v = ring.sample(end.wrapping_sub(i));
        for c in 0..2 {
            dc[c] += v[c];
            energy[c] += v[c] * v[c];
            let diff = v[c] - prev[c];
            roughness[c] += diff * diff;
        }
        prev = v;
    }
    std::array::from_fn(|c| {
        let ac = energy[c] - dc[c] * dc[c] / WINDOW as f32;
        if ac > (128. * 128. * WINDOW as f32).max(0.1 * energy[c]) && roughness[c] < 0.4 * ac {
            1. / ac
        } else {
            0.
        }
    })
}

// Score decimated samples at every fourth lag, then refine within one step.
// This caps the work even on an AAudio thread with a short callback period.
fn candidate(ring: &Ring, end: u32, weights: [f32; 2], min: u32, max: u32) -> u32 {
    let mut best = (f32::INFINITY, min);
    let check = |lag: u32, best: &mut (f32, u32)| {
        let mut err = 0.;
        for i in (1..=WINDOW).step_by(6) {
            let at = end.wrapping_sub(i);
            let a = ring.sample(at);
            let b = ring.sample(at.wrapping_sub(lag));
            for c in 0..2 {
                let diff = a[c] - b[c];
                err += weights[c] * diff * diff;
            }
            if err >= best.0 {
                return;
            }
        }
        *best = (err, lag);
    };
    for lag in (min..=max).step_by(4) {
        check(lag, &mut best);
    }
    for lag in (best.1 - 3).max(min)..=(best.1 + 3).min(max) {
        check(lag, &mut best);
    }
    best.1
}

#[derive(Default)]
struct Channel {
    recent: f32,
    older: f32,
    error: f32,
    difference_energy: f32,
    steepest: f32,
    peak: f32,
    // Quarter-block energies over both cycles. Reject bursts even when
    // average energy and the strongest channel look stable.
    power: [f32; 8],
}

impl Channel {
    fn steady_background(&self, period: u32) -> bool {
        let total = self.recent + self.older;
        let mean = total / (period * 2) as f32;
        mean >= 64. * 64.
            && self.peak < 22000.
            && self.peak * self.peak < mean * 12.
            && (1.45 * total..=2.55 * total).contains(&self.difference_energy)
            && (0.8 * total..=1.2 * total).contains(&self.error)
            && self
                .power
                .iter()
                .all(|p| (0.06 * total..=0.20 * total).contains(p))
    }
}

fn validate(ring: &Ring, end: u32, period: u32, weights: [f32; 2]) -> Option<Match> {
    let mut channels = [Channel::default(), Channel::default()];
    let mut prev = ring.sample(end.wrapping_sub(period + 1));
    let mut old = ring.sample(end.wrapping_sub(2 * period + 1));
    for i in 0..period {
        let pos = end.wrapping_sub(period).wrapping_add(i);
        let a = ring.sample(pos);
        let b = ring.sample(pos.wrapping_sub(period));
        let part = (i * 4 / period) as usize;
        for c in 0..2 {
            let ch = &mut channels[c];
            let (x, y) = (a[c], b[c]);
            ch.recent += x * x;
            ch.older += y * y;
            ch.error += (x - y) * (x - y);
            ch.difference_energy += (x - prev[c]) * (x - prev[c]) + (y - old[c]) * (y - old[c]);
            ch.steepest = ch.steepest.max((x - prev[c]).abs()).max((y - old[c]).abs());
            ch.peak = ch.peak.max(x.abs()).max(y.abs());
            ch.power[part] += x * x;
            ch.power[part + 4] += y * y;
        }
        prev = a;
        old = b;
    }
    let mut diffuse = [false; 2];
    let mut pitched = false;
    for (c, ch) in channels.iter().enumerate() {
        let total = ch.recent + ch.older;
        if total == 0. {
            continue;
        }
        // Reject an isolated edge above roughly five times the RMS
        // difference, even on an otherwise strongly periodic signal.
        if ch.steepest * ch.steepest * period as f32 > 12. * ch.difference_energy {
            return None;
        }
        // Require 2 dot(x,y) / (energy(x)+energy(y)) >= 0.90.
        if ch.error <= 0.10 * total && ch.peak * ch.peak * period as f32 <= 8. * total {
            pitched |= weights[c] > 0.;
        } else if ch.steady_background(period) {
            diffuse[c] = true;
        } else {
            return None;
        }
    }
    pitched.then_some(Match { period, diffuse })
}

pub(super) fn find(ring: &Ring, end: u32, lower: u32, max: u32) -> Option<Match> {
    let w = weights(ring, end);
    if w == [0.; 2] {
        return None;
    }
    // Prefer covering the full shortage. If that fails, try the remaining
    // ranges above and below 10 ms separately without rescanning a range.
    let best = candidate(ring, end, w, lower, max);
    if let Some(m) = validate(ring, end, best, w) {
        return Some(m);
    }
    if lower == FRAMES {
        return None;
    }
    if lower > 2 * FRAMES {
        let mid = candidate(ring, end, w, 2 * FRAMES, lower - 1);
        if let Some(m) = validate(ring, end, mid, w) {
            return Some(m);
        }
    }
    let shorter = candidate(ring, end, w, FRAMES, lower.min(2 * FRAMES) - 1);
    validate(ring, end, shorter, w)
}
