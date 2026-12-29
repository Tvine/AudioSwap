//! Overlap-add for a short shortage of audio during continuous playback.
//! The output callback reads only published PCM and never rewinds the cursor.
use super::{FRAMES, Ring, match_period, smooth};
use std::sync::atomic::Ordering::Relaxed;

const SHORT: u32 = 2 * FRAMES;
pub(super) const MAX_BRIDGE: u32 = 4 * FRAMES;
// Allow two closely spaced stalls to share 30 ms of expansion. Recover
// one frame per 200 rendered frames (0.5%), independently of burst size.
const REPAY: u32 = 200;
const BUDGET: u32 = 6 * FRAMES;

#[derive(Default)]
pub(super) struct Bridge {
    pub(super) left: u32,
    pub(super) span: u32,
    overlap: u32,
    debt: u32,
    start: u32,
    tail: u32,
    inserted: u32,
}

// Extra time is only safe on a repeating signal. Compare the entire candidate
// with its previous occurrence. A strong left channel must never hide an
// unrelated sound on the right. Silence does not need stretching.
fn repeats(ring: &Ring, end: u32, period: u32) -> bool {
    let mut power = [0.; 2];
    let mut error = [0.; 2];
    for i in 1..=period {
        let pos = end.wrapping_sub(i);
        let a = ring.sample(pos);
        let b = ring.sample(pos.wrapping_sub(period));
        for c in 0..2 {
            let diff = a[c] - b[c];
            power[c] += a[c] * a[c];
            error[c] += diff * diff;
        }
    }
    // Require at most 10% RMS mismatch independently on both channels.
    power[0] + power[1] >= 64. * 64. * period as f32 && (0..2).all(|c| error[c] <= 0.01 * power[c])
}

fn peaks(ring: &Ring, end: u32, count: u32) -> [f32; 2] {
    let mut peaks = [0.0_f32; 2];
    for i in 1..=count {
        let v = ring.sample(end.wrapping_sub(i));
        for c in 0..2 {
            peaks[c] = peaks[c].max(v[c].abs());
        }
    }
    peaks
}

impl Bridge {
    pub(super) fn advance(&mut self, frames: u32) {
        self.debt = self.debt.saturating_sub(frames);
    }

    pub(super) fn prepare(&mut self, ring: &Ring, pos: u32, available: u32, count: u32) {
        let needed = (count + 96).saturating_sub(available);
        if self.left > 0 || needed == 0 || available < 2 {
            return;
        }
        let tail = pos.wrapping_add(available);
        let previous = if self.debt > 0 && self.tail == tail {
            if pos == self.start {
                return; // Never loop an identical piece of history.
            }
            self.inserted
        } else {
            0
        };
        let room = BUDGET.saturating_sub(self.debt.div_ceil(REPAY));
        let max = (MAX_BRIDGE - previous).min(room);
        if max < FRAMES {
            return;
        }

        let overlap = 96.min(available - 1);
        let seam = pos.wrapping_add(overlap);
        let limit = if needed <= SHORT { max.min(SHORT) } else { max };
        let lower = needed.clamp(FRAMES, limit);
        let mut period = match_period(ring, seam, lower, limit);
        if (self.debt > 0 || period > SHORT || needed > SHORT + 96) && !repeats(ring, seam, period)
        {
            // Keep the original short crossfade for a first, non-periodic
            // shortage within the 2 ms fade margin. Extra insertions require
            // a complete matching cycle, even if a shorter one would fit.
            if self.debt == 0 && needed <= SHORT + 96 {
                period = SHORT;
            } else {
                if lower == FRAMES {
                    return;
                }
                period = match_period(ring, seam, FRAMES, lower - 1);
                if !repeats(ring, seam, period) {
                    return;
                }
            }
        }
        let near = peaks(ring, seam, overlap + 48);
        let past = peaks(ring, pos, period);
        if (0..2).any(|c| past[c] > (3. * near[c]).max(64.)) {
            return;
        }
        self.overlap = overlap;
        self.span = period;
        self.left = period;
        self.start = pos;
        self.tail = tail;
        self.inserted = previous + period;
        self.debt += period * REPAY;
        ring.thin.store(true, Relaxed);
    }

    pub(super) fn sample(&mut self, ring: &Ring, pos: u32, fraction: f32, end: u32) -> [f32; 2] {
        let k = self.span - self.left;
        let before = pos.wrapping_sub(self.left);
        let mut sample = ring.interpolate(before, fraction, end);
        self.left -= 1;
        if k < self.overlap {
            let at = pos.wrapping_add(k);
            let current = ring.interpolate(at, fraction, end);
            let t = smooth((k + 1) as f32 / self.overlap as f32);
            for j in 0..2 {
                sample[j] = current[j] + (sample[j] - current[j]) * t;
            }
        }
        sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        App,
        audio::{SIZE, scale_stereo},
    };
    use std::{path::PathBuf, sync::Arc};

    fn signal(frame: impl Fn(i32) -> [f32; 2]) -> Arc<Ring> {
        let ring = Ring::new(App::new(PathBuf::new()));
        for i in -2400..2400 {
            ring.samples[(i as u32 % SIZE) as usize].store(scale_stereo(frame(i), 1.), Relaxed);
        }
        ring
    }

    #[test]
    fn longer_bridge_preserves_phase_on_both_channels_across_cursor_wrap() {
        let ring = signal(|i| {
            let phase = i.rem_euclid(120) as f32 * std::f32::consts::TAU / 120.;
            [phase.sin() * 12000., phase.cos() * 8000.]
        });
        let mut b = Bridge::default();
        b.prepare(&ring, 0, 240, 864);
        assert_eq!(b.span, 720);
        for i in 0..b.span {
            assert_eq!(b.sample(&ring, 0, 0., 240), ring.sample(i % 120));
        }
        assert_eq!(b.left, 0);
    }

    #[test]
    fn loud_channel_does_not_hide_an_impulse_or_unrelated_second_channel() {
        let ring = signal(|i| [16000., if i == -120 { 8000. } else { 0. }]);
        let mut b = Bridge::default();
        b.prepare(&ring, 0, 240, 240);
        assert_eq!(b.left, 0);
        let ring = signal(|i| {
            let v = (i as u32).wrapping_mul(0x9e3779b9);
            [
                16000.,
                ((v.wrapping_mul(v ^ (v >> 16)) >> 16) as i16) as f32 / 10.,
            ]
        });
        b.prepare(&ring, 0, 240, 864);
        assert_eq!(b.left, 0);
        assert!(!ring.thin.load(Relaxed));
    }

    #[test]
    fn limited_expansion_per_tail_and_per_second_of_playback() {
        let ring = signal(|_| [4000., -3000.]);
        let mut b = Bridge::default();
        let mut extend = |pos, available, count| {
            b.prepare(&ring, pos, available, count);
            let inserted = b.left;
            while b.left > 0 {
                b.sample(&ring, pos, 0., pos + available);
            }
            inserted
        };
        // One stalled input, several callbacks. Stop at 20 ms, even if the
        // cursor is still advancing on a repeating stereo signal.
        assert_eq!(extend(0, 576, 960), 480);
        assert_eq!(extend(240, 336, 720), 480);
        assert_eq!(extend(480, 96, 240), 0);
        // A separate shortage can use only the remaining 10 ms.
        assert_eq!(extend(480, 720, 1104), 480);
        assert_eq!(extend(960, 480, 720), 0);
        b.advance(FRAMES * REPAY - 1);
        b.prepare(&ring, 960, 480, 480);
        assert_eq!(b.left, 0);
        b.advance(1);
        b.prepare(&ring, 960, 480, 480);
        assert_eq!(b.left, FRAMES);
    }
}
