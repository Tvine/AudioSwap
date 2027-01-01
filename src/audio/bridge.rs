//! Overlap-add for a short shortage of audio during continuous playback.
//! The output callback reads only published PCM and never rewinds the cursor.
mod mixed;
mod stretch;
use super::{FRAMES, Ring, match_period, smooth};
use std::sync::atomic::Ordering::Relaxed;

pub(super) const FADE: u32 = 96; // 2 ms at 48 kHz
const SHORT: u32 = 2 * FRAMES;
pub(super) const MAX_BRIDGE: u32 = 4 * FRAMES;
// Allow two closely spaced stalls to share 30 ms of expansion. Recover
// one frame per 200 rendered frames (0.5%), independently of burst size.
const REPAY: u32 = super::DRIFT_DIVISOR;
const BUDGET: u32 = 6 * FRAMES;

#[derive(Default)]
pub(super) struct Bridge {
    pub(super) left: u32,
    pub(super) span: u32,
    overlap: u32,
    diffuse: [bool; 2],
    debt: u32,
    start: u32,
    tail: u32,
    inserted: u32,
    lead: u32,
    offset: u32,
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

    // One proactive insertion per delivery stall, debited against both
    // existing limits. Do not request a permanent buffer increase for it.
    pub(super) fn anticipate(&mut self, ring: &Ring, pos: u32, available: u32) -> bool {
        if self.left != 0 || self.debt != 0 || available < FADE {
            return false;
        }
        let Some((lag, offset, fade)) = stretch::splice(ring, pos, available, FADE, FRAMES) else {
            return false;
        };
        self.lead = lag;
        self.offset = offset;
        self.schedule(pos, available, lag, fade, 0, [false; 2]);
        true
    }

    // Keep the next two callbacks, one packet of scheduling margin and
    // the fade in reach. Never replace the immediate shortage path. Prefer
    // one capture period (10 ms), otherwise try a shorter matching cycle.
    // Both channels must repeat across the full insert. An advance spends
    // the same budget as anticipate(), without raising the Auto target.
    pub(super) fn cover_probe(&mut self, ring: &Ring, pos: u32, available: u32, count: u32) {
        let needed = (2 * count + FADE + FRAMES).saturating_sub(available);
        if self.left != 0 || self.debt != 0 || available < count + FADE || needed == 0 {
            return;
        }
        let seam = pos.wrapping_add(FADE);
        let mut lag = SHORT;
        if !repeats(ring, seam, lag) {
            if needed >= SHORT {
                return;
            }
            lag = match_period(ring, seam, needed.max(FRAMES), SHORT - 1);
            if !repeats(ring, seam, lag) {
                return;
            }
        }
        self.lead = lag;
        self.offset = 0;
        self.schedule(pos, available, lag, FADE, 0, [false; 2]);
    }

    fn schedule(
        &mut self,
        pos: u32,
        available: u32,
        period: u32,
        overlap: u32,
        previous: u32,
        diffuse: [bool; 2],
    ) {
        self.diffuse = diffuse;
        self.overlap = overlap;
        self.span = period;
        self.left = period;
        self.start = pos;
        self.tail = pos.wrapping_add(available);
        self.inserted = previous + period;
        self.debt += period * REPAY;
    }

    pub(super) fn prepare(&mut self, ring: &Ring, pos: u32, available: u32, count: u32) {
        let needed = (count + FADE).saturating_sub(available);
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

        self.offset = 0;
        let mut overlap = FADE.min(available - 1);
        let seam = pos.wrapping_add(overlap);
        // With small callbacks a second short splice can leave too little
        // budget for one more matching period. If the same tail is still
        // stalled, prefer using what remains (within one fade). As before,
        // fall back to a shorter cycle if the long one does not match.
        let follow = previous > 0 && previous != self.lead && count <= FRAMES;
        let limit = if !follow && needed <= SHORT {
            max.min(SHORT)
        } else {
            max
        };
        let preferred = if follow {
            needed.max(max.saturating_sub(FADE))
        } else {
            needed
        };
        let lower = preferred.clamp(FRAMES, limit);
        let mut diffuse = [false; 2];
        let mut period = match_period(ring, seam, lower, limit);
        let first = self.debt == 0 || self.lead > 0 && previous == self.lead;
        if (!first || period > SHORT || needed > SHORT + FADE) && !repeats(ring, seam, period) {
            // Keep the original short crossfade for a first, non-periodic
            // shortage within the 2 ms fade margin. Try the strict match
            // first, then check for a changing tone with steady background.
            if first && needed <= SHORT + FADE {
                period = SHORT;
            } else {
                if lower > FRAMES {
                    period = match_period(ring, seam, FRAMES, lower - 1);
                }
                if lower == FRAMES || !repeats(ring, seam, period) {
                    // Mixing uncorrelated channels needs at least 1 ms.
                    if overlap < 48 {
                        return;
                    }
                    if let Some(fit) = mixed::find(ring, seam, lower, limit) {
                        period = fit.period;
                        diffuse = fit.diffuse;
                    } else if let Some((lag, offset, fade)) =
                        stretch::splice(ring, pos, available, needed.max(FRAMES), max)
                    {
                        period = lag;
                        overlap = fade;
                        self.offset = offset;
                    } else {
                        return;
                    }
                }
            }
        }
        let near = peaks(ring, seam, overlap + 48);
        let past = peaks(ring, pos, period);
        if (0..2).any(|c| past[c] > (3. * near[c]).max(64.)) {
            return;
        }
        self.lead = 0;
        self.schedule(pos, available, period, overlap, previous, diffuse);
        ring.thin.store(true, Relaxed);
    }

    pub(super) fn sample(&mut self, ring: &Ring, pos: u32, fraction: f32, end: u32) -> [f32; 2] {
        let k = self.span - self.left;
        let before = pos.wrapping_sub(self.left);
        let mut sample = ring.interpolate(before, fraction, end);
        self.left -= 1;
        if k < self.offset + self.overlap {
            let at = pos.wrapping_add(k);
            let current = ring.interpolate(at, fraction, end);
            if k < self.offset {
                return current;
            }
            let t = smooth((k - self.offset + 1) as f32 / self.overlap as f32);
            for j in 0..2 {
                sample[j] = current[j] + (sample[j] - current[j]) * t;
                // Uncorrelated background loses energy with a linear mix.
                if self.diffuse[j] {
                    sample[j] /= (t * t + (1. - t) * (1. - t)).sqrt();
                }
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
    fn short_stereo_stretch_preserves_period_and_never_uses_an_onset() {
        // A voiced, multi-harmonic test signal with opposite channel polarity.
        let voiced = |i: i32| {
            let phase = i.rem_euclid(216) as f32 * std::f32::consts::TAU / 216.;
            let x = phase.sin() * 11000. + (3. * phase).sin() * 3400. + (7. * phase).cos() * 2600.;
            [x, -x * 0.125]
        };
        let ring = signal(voiced);
        let mut b = Bridge::default();
        assert!(b.anticipate(&ring, 0, 560));
        assert_eq!(b.span, 216);
        for i in 0..b.span {
            assert_eq!(b.sample(&ring, 0, 0., 560), ring.sample(i));
        }
        assert!(!b.anticipate(&ring, 240, 320));
        assert!(!ring.thin.load(Relaxed));
        b.advance(216 * REPAY);
        for side in 0..2 {
            let percussive = signal(|i| {
                let mut frame = voiced(i);
                if i == -20 {
                    frame[side] = 32000.;
                }
                frame
            });
            assert!(!b.anticipate(&percussive, 0, 560));
        }
        assert!(!b.anticipate(&signal(|_| [0.; 2]), 0, 560));
        assert!(!b.anticipate(&signal(tone_and_noise), 0, 560));
    }

    #[test]
    fn slow_probe_needs_recent_pressure_and_stable_auto_playout() {
        use crate::{AUTO, audio::Renderer};
        use std::time::Duration;
        // With this reserve the ordinary short splice isn't needed.
        for (mode, age, tail, pending, audible, frames, expected) in [
            (AUTO, 24, 24, true, true, 1190, SHORT),
            (AUTO, 19, 24, true, true, 1190, 0),
            (AUTO, 41, 24, true, true, 1190, 0),
            (AUTO, 24, 18, true, true, 1190, 0),
            (AUTO, 24, 24, false, true, 1190, 0),
            (AUTO, 24, 24, true, false, 1190, 0),
            (AUTO, 24, 24, true, true, 1440, 0),
            (1, 24, 24, true, true, 1190, 0),
        ] {
            let ring = signal(|i| {
                let x = i.rem_euclid(120) as f32 * std::f32::consts::TAU / 120.;
                [x.sin() * 11000., x.cos() * 1200.]
            });
            ring.app.mode.store(mode, Relaxed);
            ring.app.audible.store(audible, Relaxed);
            ring.write.store(frames, Relaxed);
            ring.set_probe(pending.then_some(42));
            ring.retry_tail_ms.store(tail, Relaxed);
            let mut renderer = Renderer {
                playing: true,
                stable: 12000,
                last_mode: mode,
                ..Default::default()
            };
            renderer.render_at(
                &ring,
                &mut [0; 960],
                ring.origin + Duration::from_millis(age),
            );
            assert_eq!(renderer.bridge.span, expected);
            assert!(!ring.thin.load(Relaxed));
        }
    }

    #[test]
    fn probe_splice_requires_two_matching_channels_and_shares_the_budget() {
        let voiced = |i: i32| {
            let x = i.rem_euclid(360) as f32 * std::f32::consts::TAU / 360.;
            [x.sin() * 9000., x.cos() * 1800.]
        };
        let mut b = Bridge::default();
        for side in 0..2 {
            let ring = signal(|i| {
                let mut frame = voiced(i);
                if i == -30 {
                    frame[side] = 32000.;
                }
                frame
            });
            b.cover_probe(&ring, 0, 1100, 480);
            assert_eq!(b.left, 0);
        }
        b.cover_probe(&signal(|_| [0.; 2]), 0, 1100, 480);
        b.cover_probe(&signal(tone_and_noise), 0, 1100, 480);
        assert_eq!(b.left, 0);
        let ring = signal(voiced);
        b.cover_probe(&ring, 0, 481, 480);
        assert_eq!(b.left, 0);
        b.cover_probe(&ring, 0, 1100, 480);
        assert_eq!(b.left, 360);
        for i in 0..360 {
            assert_eq!(b.sample(&ring, 0, 0., 1100), ring.sample(i));
        }
        b.cover_probe(&ring, 360, 1100, 480);
        assert_eq!(b.left, 0);
        assert!(!b.anticipate(&ring, 360, 1100));
        assert!(!ring.thin.load(Relaxed));
    }

    #[test]
    fn anticipate_only_when_auto_will_run_low_and_delivery_is_late() {
        use crate::{AUTO, audio::Renderer};
        use std::time::Duration;
        for (mode, age, available, inserted) in [
            (AUTO, 10, 480, false),
            (AUTO, 18, 480, true),
            (AUTO, 18, 1440, false),
            (1, 18, 480, false),
        ] {
            let ring = signal(|i| {
                let phase = i.rem_euclid(120) as f32 * std::f32::consts::TAU / 120.;
                [phase.sin() * 10000., phase.cos() * 3000.]
            });
            ring.app.mode.store(mode, Relaxed);
            ring.write.store(available, Relaxed);
            let mut renderer = Renderer {
                playing: true,
                stable: 12000,
                last_mode: mode,
                ..Default::default()
            };
            renderer.render_at(
                &ring,
                &mut [0; 480],
                ring.origin + Duration::from_millis(age),
            );
            let span = renderer.bridge.span;
            assert_eq!(span, if inserted { 240 } else { 0 });
            assert!(span <= FRAMES);
            assert_eq!(renderer.bridge.left, 0);
            assert!(!ring.thin.load(Relaxed));
        }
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

    fn tone_and_noise(i: i32) -> [f32; 2] {
        let phase = i.rem_euclid(120) as f32 * std::f32::consts::TAU / 120.;
        let r = (i as u64).wrapping_mul(0xda942042e4dd58b5);
        let y = (r ^ (r >> 32)).wrapping_mul(0x9e3779b97f4a7c15);
        [phase.sin() * 12000., (y >> 48) as i16 as f32 * 0.25]
    }

    #[test]
    fn background_does_not_change_pitch_or_fade_out_at_the_join() {
        for side in 0..2 {
            let ring = signal(|i| {
                let mut v = tone_and_noise(i);
                v.rotate_left(side);
                v
            });
            let mut b = Bridge::default();
            let (mut original, mut mixed) = (0., 0.);
            for start in (0..720).step_by(120) {
                b.prepare(&ring, start, 240, 864);
                assert_eq!(b.span, 720);
                assert!(b.diffuse[1 - side] && !b.diffuse[side]);
                for i in 0..b.span {
                    let v = b.sample(&ring, start, 0., start + 240);
                    assert_eq!(v[side], ring.sample(i % 120)[side]);
                    assert!(v[1 - side].abs() < 12000.);
                    if i < b.overlap {
                        original += ring.sample(start + i)[1 - side].powi(2);
                        mixed += v[1 - side].powi(2);
                    }
                }
                b.advance(720 * REPAY);
            }
            assert!((0.85..1.15).contains(&(mixed / original).sqrt()));
        }
    }

    #[test]
    fn reject_transients_on_either_side_and_a_short_background_fade() {
        for side in 0..2 {
            let ring = signal(|i| {
                let mut v = tone_and_noise(i);
                if i == -30 {
                    v[side] = 30000.;
                }
                v
            });
            let mut b = Bridge::default();
            b.prepare(&ring, 0, 240, 864);
            assert_eq!(b.left, 0);
            assert!(!ring.thin.load(Relaxed));
        }
        let mut b = Bridge::default();
        b.prepare(&signal(tone_and_noise), 0, 48, 672);
        assert_eq!(b.left, 0);
        b.prepare(&signal(|_| [0.; 2]), 0, 240, 864);
        assert_eq!(b.left, 0);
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
