//! Conservative interpolation for one or two unrecoverable 5 ms packets.
//! Only the network producer runs this search, after exact repairs expire.
//! Never postpone a deadline to wait for the following packet.
mod predict;

use super::{FRAMES, PCM, Ring, repair, scale_stereo};

// Two periods of up to 20 ms must be available as contiguous genuine PCM.
pub(super) const HISTORY_BLOCKS: u8 = 8;

fn sample(packet: &repair::Block, frame: u32) -> [f32; 2] {
    let i = frame as usize * 4;
    [
        i16::from_le_bytes([packet[i], packet[i + 1]]) as f32,
        i16::from_le_bytes([packet[i + 2], packet[i + 3]]) as f32,
    ]
}

fn power([l, r]: [f32; 2]) -> f32 {
    l * l + r * r
}
fn distance(a: [f32; 2], b: [f32; 2]) -> f32 {
    power([a[0] - b[0], a[1] - b[1]])
}

fn consistent(ring: &Ring, w: u32, next: &repair::Block, lag: u32) -> bool {
    let pos = w.wrapping_sub(lag);
    // Compare the entire block before and after the gap to their earlier
    // occurrences, then verify the proposed fill against another cycle.
    // Test each channel separately so a loud tone cannot mask a transient
    // on the quieter side.
    let mut energy = [[0.; 2]; 3];
    let mut err = [[0.; 2]; 3];
    for i in 0..FRAMES {
        let at = pos.wrapping_add(i);
        let pairs = [
            (
                ring.sample(w.wrapping_add(i).wrapping_sub(FRAMES)),
                ring.sample(at.wrapping_sub(FRAMES)),
            ),
            (ring.sample(at), ring.sample(at.wrapping_sub(lag))),
            (sample(next, i), ring.sample(at.wrapping_add(FRAMES))),
        ];
        for (block, (reference, old)) in pairs.into_iter().enumerate() {
            for ch in 0..2 {
                let delta = reference[ch] - old[ch];
                err[block][ch] += delta * delta;
                energy[block][ch] += reference[ch] * reference[ch];
            }
        }
    }
    // Require a non-silent signal, at most 5% RMS prediction error, and
    // no energy spike in the replacement.
    let total = energy.map(|[left, right]| left + right);
    (0..3).all(|b| {
        total[b] >= 64. * 64. * FRAMES as f32 && (0..2).all(|c| err[b][c] <= 0.0025 * energy[b][c])
    }) && total[1] <= 2. * total[0].max(total[2])
}

pub(super) fn fill(ring: &Ring, w: u32, next: &repair::Block) -> Option<repair::Block> {
    periodic(ring, w, next).or_else(|| predict::predict(ring, w, next))
}

pub(super) fn pair(ring: &Ring, w: u32, next: &repair::Block) -> Option<[repair::Block; 2]> {
    predict::estimate(ring, w, next)
}

fn periodic(ring: &Ring, w: u32, next: &repair::Block) -> Option<repair::Block> {
    // Match both sides of the gap using one lag for both channels.
    let score = |lag: u32, limit: f32| {
        let start = w.wrapping_sub(lag);
        let mut err = 0.;
        for i in 0..24 {
            err += distance(
                ring.sample(w.wrapping_sub(i + 1)),
                ring.sample(start.wrapping_sub(i + 1)),
            );
            err += distance(sample(next, i), ring.sample(start.wrapping_add(FRAMES + i)));
            if err >= limit {
                break;
            }
        }
        err
    };
    let mut best = (f32::INFINITY, 0);
    for lag in 2 * FRAMES..=4 * FRAMES {
        let e = score(lag, best.0);
        if e < best.0 {
            best = (e, lag);
            if e == 0. {
                break;
            }
        }
    }
    let (error, lag) = best;
    let pos = w.wrapping_sub(lag);
    if !consistent(ring, w, next, lag) {
        return None;
    }
    // Interpolate the minimum of the error curve for non-integral periods.
    let left = score(lag + 1, f32::INFINITY);
    let right = score(lag - 1, f32::INFINITY);
    let curvature = left + right - 2. * error;
    let offset = if error > 0. && curvature > 0. {
        ((left - right) * 0.5 / curvature).clamp(-0.5, 0.5)
    } else {
        0.
    };
    let (start, frac) = if offset < -0.00001 {
        (pos.wrapping_sub(1), 1. + offset)
    } else {
        (pos, offset.max(0.))
    };
    let mut pcm = [0; PCM];
    for (i, pair) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let value = ring.interpolate(start.wrapping_add(i as u32), frac, w);
        *pair = scale_stereo(value.map(f32::round), 1.).to_le_bytes();
    }
    Some(pcm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        App, SECOND,
        audio::{Queue, SIZE},
    };
    use std::{f64::consts::TAU, path::PathBuf, sync::atomic::Ordering::Relaxed, time::Duration};

    fn packet(id: u32, hz: u32) -> repair::Block {
        let mut bytes = [0; PCM];
        for (i, dst) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let frame = id * FRAMES + i as u32;
            let phase = f64::from(frame) * f64::from(hz) * TAU / 48000.;
            let value = (phase.sin() * 14000.).round() as f32;
            *dst = scale_stereo([value, -value], 1.).to_le_bytes();
        }
        bytes
    }

    #[test]
    fn isolated_loss_on_a_periodic_signal_preserves_phase_and_real_packet_boundaries() {
        for hz in [50, 100, 220, 400, 440, 1000, 4000, 16000] {
            let r = Ring::new(App::new(PathBuf::new()));
            let mut q = Queue::new(r.clone());
            let start = r.origin;
            for n in 0..=12 {
                if n != 11 {
                    q.push_at(
                        n,
                        &packet(n as u32, hz),
                        start + Duration::from_millis(n * 5),
                    );
                }
            }
            q.tick(start + SECOND);
            // Predicted sound is still a lost packet in the statistics.
            assert_eq!((q.received, q.lost, q.recovered), (12, 1, 0));
            let original = packet(11, hz);
            let next = packet(12, hz);
            for i in 0..FRAMES {
                let [l, right] = r.sample(11 * FRAMES + i);
                assert_eq!(l, -right);
                assert!((l - sample(&original, i)[0]).abs() <= 4., "hz={hz}, i={i}");
                assert_eq!(r.sample(12 * FRAMES + i), sample(&next, i));
            }
        }
    }

    #[test]
    fn do_not_replay_a_transient_hidden_by_a_loud_opposite_channel() {
        let r = Ring::new(App::new(PathBuf::new()));
        // Constant left channel, quiet right channel with one earlier click.
        for i in 1..=8 * FRAMES {
            let value = if i == 2 * FRAMES - 37 { 1500. } else { 0. };
            r.samples[(SIZE - i) as usize].store(scale_stereo([24576., value], 1.), Relaxed);
        }
        let mut next = [0; PCM];
        for frame in next.as_chunks_mut::<4>().0 {
            *frame = scale_stereo([24576., 0.], 1.).to_le_bytes();
        }
        assert!(periodic(&r, 0, &next).is_none());
        assert!(periodic(&r, 0, &[0; PCM]).is_none());
    }

    #[test]
    fn silence_and_multiple_losses_cannot_loop_history() {
        let r = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(r.clone());
        for n in 0..10 {
            q.push(n, &packet(n as u32, 400));
        }
        q.push(13, &packet(13, 400));
        q.tick(r.origin + SECOND);
        assert_eq!(q.lost, 3);
        for i in 11 * FRAMES..13 * FRAMES {
            assert_eq!(r.sample(i), [0., 0.]);
        }
        let mut click = [0; PCM];
        click[PCM - 100..PCM - 96].copy_from_slice(&scale_stereo([0., 18000.], 1.).to_le_bytes());
        q.push(14, &click);
        q.push(16, &[0; PCM]);
        q.tick(r.origin + 2 * SECOND);
        assert_eq!(q.lost, 4);
        for i in 15 * FRAMES..17 * FRAMES {
            assert_eq!(r.sample(i), [0., 0.]);
        }
    }
}
