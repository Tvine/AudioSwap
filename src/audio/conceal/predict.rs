//! Last resort for a 5–10 ms hole with no common stereo period.
//! The network worker has both neighbours already. Never wait for more PCM
//! or put a prediction back into the packet cache.
use super::{FRAMES, PCM, Ring, repair, sample};
use crate::audio::smooth;

const N: usize = FRAMES as usize;
const ORDER: usize = 8;
// Spaced taps cover 1.83 ms of history. Adjacent taps on a 48 kHz signal
// are almost identical at low frequencies. Still fit and predict every frame.
const STRIDE: usize = 11;
type Block = [f64; N];

fn energy(x: &Block) -> f64 {
    x.iter().map(|s| s * s).sum()
}

// Fit a short linear predictor by regularised least squares on 15 ms of
// genuine PCM. Factor the 8x8 covariance matrix in place using Cholesky.
fn fit(history: &[f64]) -> Option<[f64; ORDER]> {
    let mut gram = [[0.; ORDER]; ORDER];
    let mut rhs = [0.; ORDER];
    for i in ORDER * STRIDE..history.len() {
        let taps: [f64; ORDER] = std::array::from_fn(|j| history[i - (j + 1) * STRIDE]);
        for (j, row) in gram.iter_mut().enumerate() {
            rhs[j] += history[i] * taps[j];
            for k in 0..=j {
                row[k] += taps[j] * taps[k];
            }
        }
    }
    let ridge = 1e-7 * gram[0][0];
    for j in 0..ORDER {
        for k in 0..j {
            let factor = gram[j][k] / gram[k][k];
            gram[j][k] = factor;
            for i in k + 1..=j {
                gram[j][i] -= factor * gram[i][k];
            }
            rhs[j] -= factor * rhs[k];
        }
        let pivot = (gram[j][j] + ridge).sqrt();
        if !pivot.is_normal() {
            return None;
        }
        gram[j][j] = pivot;
        rhs[j] /= pivot;
    }
    for j in (0..ORDER).rev() {
        for i in j + 1..ORDER {
            rhs[j] -= gram[i][j] * rhs[i];
        }
        rhs[j] /= gram[j][j];
    }
    Some(rhs)
}

fn extend(taps: &[f64; ORDER], prev: &Block) -> Option<Block> {
    let mut out = [0.; N];
    for i in 0..N {
        let mut y = 0.;
        for (j, a) in taps.iter().enumerate() {
            let at = N + i - (j + 1) * STRIDE;
            y += a * if at < N { prev[at] } else { out[at - N] };
        }
        if !(-32768.0..=32767.0).contains(&y) {
            return None;
        }
        out[i] = y;
    }
    Some(out)
}

// Both relative RMS and instantaneous error matter. A short click in a
// quiet channel must not pass just because the other channel is loud.
fn agrees(a: &Block, b: &Block) -> bool {
    let power = energy(a);
    let mut error = 0.;
    for (&x, &y) in a.iter().zip(b) {
        let d = (x - y).powi(2);
        if d > 0.04 * power / N as f64 {
            return false;
        }
        error += d;
    }
    error <= 0.0025 * power
}

fn channel<const K: usize>(history: &[f64; 4 * N], mut next: Block) -> Option<[Block; K]> {
    let last: &Block = history[3 * N..].try_into().unwrap();
    let level = energy(last).max(energy(&next));
    if level == 0. {
        return Some([[0.; N]; K]);
    }
    if energy(last).min(energy(&next)) < 64. * 64. * N as f64 {
        return None;
    }
    let taps = fit(&history[..3 * N])?;
    // Hold out the last intact packet, and also predict through the hole
    // into the first real packet on the far side. Reject abrupt changes.
    let before = history[2 * N..3 * N].try_into().unwrap();
    if !agrees(last, &extend(&taps, before)?) {
        return None;
    }
    let mut forward = [[0.; N]; K];
    let mut prev = *last;
    for block in &mut forward {
        *block = extend(&taps, &prev)?;
        if energy(block) > 2. * level {
            return None;
        }
        prev = *block;
    }
    if !agrees(&next, &extend(&taps, &prev)?) {
        return None;
    }
    // Predict independently from the far side. Require agreement in
    // every block, then blend across the entire gap, not each packet.
    next.reverse();
    for (index, block) in forward.iter_mut().enumerate().rev() {
        next = extend(&taps, &next)?;
        let mut backward = next;
        backward.reverse();
        if !agrees(block, &backward) {
            return None;
        }
        for (i, y) in block.iter_mut().enumerate() {
            let t = smooth((index * N + i) as f32 / (K * N - 1) as f32);
            *y += f64::from(t) * (backward[i] - *y);
        }
    }
    Some(forward)
}

pub(super) fn predict(ring: &Ring, w: u32, next: &repair::Block) -> Option<repair::Block> {
    Some(estimate::<1>(ring, w, next)?[0])
}

pub(super) fn estimate<const K: usize>(
    ring: &Ring,
    w: u32,
    next: &repair::Block,
) -> Option<[repair::Block; K]> {
    let estimate = |ch| {
        let history = std::array::from_fn(|i| {
            let at = w.wrapping_sub(4 * FRAMES - i as u32);
            f64::from(ring.sample(at)[ch])
        });
        channel::<K>(
            &history,
            std::array::from_fn(|i| f64::from(sample(next, i as u32)[ch])),
        )
    };
    let channels = [estimate(0)?, estimate(1)?];
    if channels.iter().flatten().all(|x| energy(x) == 0.) {
        return None;
    }
    let mut out = [[0; PCM]; K];
    for (index, block) in out.iter_mut().enumerate() {
        for (i, dst) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *dst = (channels[i % 2][index][i / 2].round() as i16).to_le_bytes();
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        App, SECOND,
        audio::{Queue, SIZE, scale_stereo},
    };
    use std::{f64::consts::TAU, path::PathBuf, sync::atomic::Ordering::Relaxed};

    fn signal(n: u32, hz: [[f64; 2]; 2]) -> repair::Block {
        let mut pcm = [0; PCM];
        for (i, dst) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let time = TAU * f64::from(n * FRAMES + i as u32) / 48000.;
            let frame = hz.map(|[a, b]| {
                (12000. * (time * a).sin() + 2800. * (time * b).sin()).round() as f32
            });
            *dst = scale_stereo(frame, 1.).to_le_bytes();
        }
        pcm
    }

    #[test]
    fn unrelated_stereo_partials_survive_an_isolated_loss() {
        for hz in [
            [[165., 330.], [389., 941.]],
            [[261., 523.], [740., 2840.]],
            [[170., 857.], [1750., 6867.]],
            [[220., 372.], [0., 0.]],
        ] {
            let ring = Ring::new(App::new(PathBuf::new()));
            let mut queue = Queue::with_fec(ring.clone(), true);
            for n in 0..8 {
                queue.push_at(n, &signal(n as u32, hz), ring.origin);
            }
            let missing = signal(8, hz);
            let next = signal(9, hz);
            assert!(super::super::periodic(&ring, 8 * FRAMES, &next).is_none());
            queue.push_at(9, &next, ring.origin);
            queue.tick(ring.origin + SECOND);
            assert_eq!((queue.received, queue.recovered, queue.lost), (9, 0, 1));
            let mut peak = 0_f32;
            for i in 0..FRAMES {
                let frame = ring.sample(8 * FRAMES + i);
                for (x, y) in frame.into_iter().zip(sample(&missing, i)) {
                    peak = peak.max((x - y).abs());
                }
                assert_eq!(ring.sample(9 * FRAMES + i), sample(&next, i));
            }
            println!("stereo prediction {hz:?}, peak error {peak} LSB");
            assert!(peak < 35., "peak error {peak} at {hz:?}");
        }
    }

    #[test]
    fn two_missing_packets_use_both_neighbours_but_never_count_as_recovered() {
        let hz = [[165., 330.], [389., 941.]];
        for late in [false, true] {
            let ring = Ring::new(App::new(PathBuf::new()));
            let mut queue = Queue::with_fec(ring.clone(), true);
            for n in 0..8 {
                queue.push_at(n, &signal(n as u32, hz), ring.origin);
            }
            let mut changed = signal(10, hz);
            changed[482..484].copy_from_slice(&i16::MIN.to_le_bytes());
            assert!(super::super::pair(&ring, 8 * FRAMES, &changed).is_none());
            queue.push_at(10, &signal(10, hz), ring.origin);
            queue.commit(None, false, ring.origin);
            assert!(queue.pending_prediction.is_some());
            let exact = [77; PCM];
            if late {
                queue.push_at(9, &exact, ring.origin);
            }
            queue.tick(ring.origin + SECOND);
            assert!(queue.pending_prediction.is_none());
            assert!(Queue::lookup(&queue.data, 8).is_none());
            assert_eq!(Queue::lookup(&queue.data, 9), late.then_some(&exact));
            assert_eq!(queue.lost, if late { 1 } else { 2 });
            assert_eq!((queue.cursor(), queue.recovered), (11, 0));
            for n in 8..=10 {
                let real = n == 10 || (n == 9 && late);
                let reference = if n == 9 && late { exact } else { signal(n, hz) };
                for i in 0..FRAMES {
                    let actual = ring.sample(n * FRAMES + i);
                    for (x, y) in actual.into_iter().zip(sample(&reference, i)) {
                        if real {
                            assert_eq!(x, y);
                        } else {
                            assert!((x - y).abs() < 60., "{x} vs {y}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reject_silence_clicks_and_changes_in_only_one_channel() {
        let ring = Ring::new(App::new(PathBuf::new()));
        assert!(predict(&ring, 0, &[0; PCM]).is_none());
        let hz = [[261., 523.], [740., 2840.]];
        for n in 0..4 {
            let block = signal(n, hz);
            for i in 0..FRAMES {
                let pos = SIZE - 4 * FRAMES + n * FRAMES + i;
                ring.samples[pos as usize].store(scale_stereo(sample(&block, i), 1.), Relaxed);
            }
        }
        let next = signal(5, hz);
        assert!(predict(&ring, 0, &next).is_some());
        assert!(predict(&ring, 0, &signal(5, [hz[0], [750., 2860.]])).is_none());
        assert!(predict(&ring, 0, &[0; PCM]).is_none());
        let mut click = next;
        click[22..24].copy_from_slice(&i16::MIN.to_le_bytes());
        assert!(predict(&ring, 0, &click).is_none());
        ring.samples[(SIZE - 8) as usize].store(scale_stereo([0., 32000.], 1.), Relaxed);
        assert!(predict(&ring, 0, &next).is_none());
    }
}
