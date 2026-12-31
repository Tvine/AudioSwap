//! Exercise the real resampler and renderer on non-constant stereo input.
//! Deterministic generated test signals, no device or media files required.
use super::*;
use std::f64::consts::TAU;

fn packet(n: u64, profile: usize) -> [u8; PCM] {
    let mut block = [0; PCM];
    for (j, pair) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let i = n * 240 + j as u64;
        let t = i as f64 / 48000.;
        let phi = TAU * (165. * t + 1.6 * (TAU * t * 0.85).sin());
        let v1 = (phi.sin() + 0.28 * (phi * 2.).sin() + 0.11 * (phi * 3.).sin()) * 12000.;
        let v2 = ((phi + 0.32).sin() + 0.26 * (phi * 2.15).sin()) * 9600.;
        let phi2 = TAU * t * 440.;
        let r = i.wrapping_mul(0xda942042e4dd58b5);
        let y = r ^ (r >> 32);
        let noise = (y.wrapping_mul(0x9e3779b97f4a7c15) >> 48) as i16 as f64;
        let a = match profile {
            0 => [phi2.sin() * 12000., phi2.cos() * 8000.],
            1 => [v1, v1 * 0.65 + noise * 0.008],
            2 => [v1, v2],
            3 => [noise * 0.25, v2],
            _ => unreachable!(),
        };
        *pair = scale_stereo(a.map(|s| s as f32), 1.).to_le_bytes();
    }
    block
}

#[test]
#[ignore = "320 stereo signal and delivery profiles with real filtering"]
fn stereo_signal_sweep() {
    // Measured on 0.3.5: 43, 43, 83, 85 underruns respectively. Allow
    // rounding differences and bound silence as well as event counts.
    for (profile, limit) in [55, 55, 58, 58].into_iter().enumerate() {
        let data: Vec<_> = (0..1800).map(|i| packet(i, profile)).collect();
        let mut empties = 0;
        let mut quiet = 0;
        let mut worst = 0;
        for cb in [4usize, 5, 10, 12, 16, 20, 24, 30] {
            for hold in [0usize, 30, 35, 40, 45, 50, 55, 60, 65, 75] {
                let ring = Ring::new(App::new(PathBuf::new()));
                let mut queue = Queue::with_fec(ring.clone(), true);
                let mut render = Renderer::default();
                let start = ring.origin;
                let mut n = 0;
                let mut out = vec![0; cb * 96];
                let mut prev = [0i16; 2];
                for time in (0..8600).step_by(cb) {
                    loop {
                        let sent = n / 2 * 10;
                        let due = sent
                            + if sent >= 2000 {
                                hold.saturating_sub((sent + 40) % 710)
                            } else {
                                0
                            };
                        if due > time {
                            break;
                        }
                        let now = start + Duration::from_millis(due as u64);
                        queue.push_at(n as u64, &data[n], now);
                        queue.tick(now);
                        n += 1;
                    }
                    render.render_at(&ring, &mut out, start + Duration::from_millis(time as u64));
                    if time > 300 {
                        for x in out.as_chunks::<2>().0 {
                            if x == &[0, 0] {
                                quiet += 1;
                            }
                            worst = worst
                                .max(x[0].abs_diff(prev[0]))
                                .max(x[1].abs_diff(prev[1]));
                            prev = *x;
                        }
                    } else {
                        prev = [out[out.len() - 2], out[out.len() - 1]];
                    }
                }
                let underruns = queue.diagnostics(true).underruns;
                if hold == 0 {
                    assert_eq!(underruns, 0);
                }
                empties += underruns;
                assert_eq!((queue.lost, queue.overflows), (0, 0));
            }
        }
        println!(
            "profile={profile} trials=80 underruns={empties} silent_frames={quiet} max_step={worst}"
        );
        assert!(empties <= limit);
        assert!(quiet < 40000);
        if profile < 3 {
            assert!(worst < 1200);
        }
    }
}

// A Bluetooth mixer may drain several callbacks together. Hold back the
// incoming audio once per second after the ordinary buffer has settled.
// Use the actual renderer, including stereo filtering and resampling.
#[test]
fn bluetooth_batched_callbacks_and_periodic_stalls() {
    let data: Vec<_> = (0..6400).map(|i| packet(i, 3)).collect();
    for (cb, calls) in [(4usize, 5usize), (5, 4), (10, 2), (20, 1), (24, 1), (30, 1)] {
        let ring = Ring::new(App::new(PathBuf::new()));
        ring.bluetooth.store(true, Relaxed);
        let mut queue = Queue::with_fec(ring.clone(), true);
        let mut render = Renderer::default();
        let start = ring.origin;
        let mut n = 0;
        let mut out = vec![0; cb * 96];
        let mut silence = 0;
        for t in (0..31_800).step_by(cb * calls) {
            loop {
                let sent = n / 2 * 10;
                let stall = if sent >= 24000 {
                    35usize.saturating_sub(sent % 1000)
                } else {
                    0
                };
                if sent + stall > t {
                    break;
                }
                let now = start + Duration::from_millis((sent + stall) as u64);
                queue.push_at(n as u64, &data[n], now);
                queue.tick(now);
                n += 1;
            }
            for _ in 0..calls {
                render.render_at(&ring, &mut out, start + Duration::from_millis(t as u64));
                if t > 1000 && out.iter().all(|&x| x == 0) {
                    silence += 1;
                }
            }
        }
        let empty = queue.diagnostics(true).underruns;
        println!(
            "BT batches={calls}x{cb}ms target={} empty={empty} silent_callbacks={silence}",
            ring.target.load(Relaxed)
        );
        assert_eq!((queue.lost, queue.overflows, empty, silence), (0, 0, 0, 0));
        assert!((50..=65).contains(&ring.target.load(Relaxed)));
    }
}
