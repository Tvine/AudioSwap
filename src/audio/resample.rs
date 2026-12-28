//! Fractional delay for the receiver's clock correction. The wireless payload
//! is always 48 kHz PCM. Keep all coefficient generation off the AAudio thread.
use super::{Ring, smooth};
use std::f64::consts::PI;

pub(super) const RADIUS: u32 = 24;
const TAPS: usize = RADIUS as usize * 2;
const PHASES: usize = 256;

pub(super) struct Kernel(Box<[[f32; TAPS]]>);

impl Kernel {
    pub(super) fn new() -> Self {
        // Blackman-Harris-windowed sinc centred on the fractional sample. Normalise
        // each row to unity at DC. Interpolate adjacent rows at playback time.
        let rows = (0..=PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let row: [f64; TAPS] = std::array::from_fn(|i| {
                    let x = PI * (i as f64 + 1. - RADIUS as f64 - frac);
                    if x == 0. {
                        return 1.;
                    }
                    let angle = x / RADIUS as f64;
                    let window = 0.35875
                        + 0.48829 * angle.cos()
                        + 0.14128 * (2. * angle).cos()
                        + 0.01168 * (3. * angle).cos();
                    x.sin() * window / x
                });
                let norm = row.iter().sum::<f64>();
                row.map(|v| (v / norm) as f32)
            })
            .collect();
        Self(rows)
    }
}

impl Ring {
    #[inline]
    pub(super) fn interpolate(&self, pos: u32, fraction: f32, end: u32) -> [f32; 2] {
        let remaining = end.wrapping_sub(pos);
        if fraction == 0. || remaining < 2 {
            return self.sample(pos);
        }
        // Never read beyond the published write cursor. Crossfade to the
        // two-point estimate during the existing fade at the end of the ring.
        let linear = || {
            let a = self.sample(pos);
            let b = self.sample(pos.wrapping_add(1));
            [
                a[0] + (b[0] - a[0]) * fraction,
                a[1] + (b[1] - a[1]) * fraction,
            ]
        };
        if remaining <= RADIUS {
            return linear();
        }
        let phase = fraction * PHASES as f32;
        let index = phase as usize;
        let alpha = phase - index as f32;
        let row = &self.kernel.0[index];
        let next = &self.kernel.0[index + 1];
        let first = pos.wrapping_sub(RADIUS - 1);
        let mut sum = [0.; 2];
        for i in 0..TAPS {
            let coeff = row[i] + alpha * (next[i] - row[i]);
            let sample = self.sample(first.wrapping_add(i as u32));
            sum[0] += sample[0] * coeff;
            sum[1] += sample[1] * coeff;
        }
        if remaining < 2 * RADIUS {
            let t = smooth((remaining - RADIUS) as f32 / RADIUS as f32);
            let a = linear();
            for c in 0..2 {
                sum[c] = a[c] + (sum[c] - a[c]) * t;
            }
        }
        sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        App,
        audio::{SIZE, scale_stereo},
    };
    use std::{path::PathBuf, sync::atomic::Ordering::Relaxed};

    #[test]
    fn response_and_phase_survive_fractional_delays_through_20khz() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut worst_db = 0_f64;
        let mut worst_error = 0_f64;
        // A quadrature pair tests gain, phase and both channels together,
        // including taps from before the u32 wrap and off-table phases.
        for hz in [50, 440, 1000, 5000, 8000, 12000, 16000, 18000, 19000, 20000] {
            let ideal = |pos: f64| {
                let angle = pos * f64::from(hz) * 2. * PI / 48000.;
                [angle.sin() * 20000., angle.cos() * 20000.]
            };
            for i in -32_i32..128 {
                let sample = ideal(f64::from(i)).map(|v| v.round() as f32);
                ring.samples[(i as u32 % SIZE) as usize].store(scale_stereo(sample, 1.), Relaxed);
            }
            for step in 0..127 {
                let fraction = step as f32 / 127.;
                let mut power = 0.;
                for i in 0..64 {
                    let actual = ring.interpolate(i, fraction, 128).map(f64::from);
                    let reference = ideal(f64::from(i) + f64::from(fraction));
                    for ch in 0..2 {
                        power += actual[ch] * actual[ch];
                        worst_error = worst_error.max((actual[ch] - reference[ch]).abs());
                    }
                }
                let db = 10. * (power / (64. * 20000_f64.powi(2))).log10();
                worst_db = worst_db.max(db.abs());
            }
        }
        println!(
            "fractional PCM: worst gain change {worst_db:.6} dB, max error {worst_error:.3} LSB"
        );
        assert!(worst_db < 0.001);
        assert!(worst_error < 3.);
    }

    #[test]
    fn integer_positions_are_exact_and_no_channel_or_unpublished_data_leaks() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let slot = |i: i32| &ring.samples[(i as u32 % SIZE) as usize];
        for i in -32..96 {
            slot(i).store(scale_stereo([-32768., 0.], 1.), Relaxed);
        }
        for left in 1..=64 {
            slot(left).store(scale_stereo([32767., 32767.], 1.), Relaxed);
            let [l, r] = ring.interpolate(0, 0.63, left as u32);
            assert!((l + 32768.).abs() < 0.05 && r == 0., "remaining {left}");
            slot(left).store(scale_stereo([-32768., 0.], 1.), Relaxed);
        }
        slot(0).store(scale_stereo([32767., -32768.], 1.), Relaxed);
        assert_eq!(ring.interpolate(0, 0., 64), [32767., -32768.]);
    }
}
