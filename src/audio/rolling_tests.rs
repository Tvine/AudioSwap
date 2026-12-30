use super::*;
use repair::{Block, Encoder, REPAIR, Scheme};

fn frame(id: u64) -> Block {
    std::array::from_fn(|i| {
        let v = (id * PCM as u64 + i as u64).wrapping_mul(0xda942042e4dd58b5);
        ((v ^ (v >> 31)).wrapping_mul(0x9e3779b97f4a7c15) >> 56) as u8
    })
}

fn same_pcm(ring: &Ring, count: u64) {
    for n in 0..count {
        for (i, dst) in frame(n).as_chunks::<4>().0.iter().enumerate() {
            let at = (n as usize * FRAMES as usize + i) % SIZE as usize;
            assert_eq!(
                ring.samples[at].load(Relaxed).to_le_bytes(),
                *dst,
                "packet={n}, frame={i}"
            );
        }
    }
}

#[test]
fn scheduled_repairs_are_unique_across_strength_changes_and_idle_flushes() {
    use std::collections::BTreeSet;
    for pause in 0..=4 {
        let mut encoder = Encoder::with_scheme(Scheme::Sliding);
        let mut ids = BTreeSet::new();
        let mut expected = BTreeSet::new();
        for n in 0..128 {
            let extra = [0, 1, 2, 0, 2, 1][(n / 4) as usize % 6];
            if n % 4 == 3 {
                expected.extend((0..2 + u64::from(extra)).map(|k| REPAIR | (n - 3 + k)));
            }
            let mut verify = |(id, _): (u64, Block)| {
                assert_ne!(id & REPAIR, 0);
                assert!(ids.insert(id));
                let base = id & !REPAIR & !3;
                let end = if id & 2 == 0 { base + 3 } else { base + 1 };
                assert_eq!(Scheme::Sliding.last_data(id), Some(end));
                assert!(n >= end && n <= base + 7);
                if id & 2 != 0 {
                    assert_eq!(Scheme::Dual.last_data(id), None);
                    assert_eq!(Scheme::Pairs.last_data(id), None);
                }
            };
            encoder
                .encode(n, &frame(n), n % 8 < 4, extra)
                .for_each(&mut verify);
            if n % 4 == pause || n == 127 {
                encoder.flush().for_each(verify);
                assert!(encoder.flush().next().is_none());
            }
        }
        assert_eq!(ids, expected);
    }
}

#[test]
fn no_retries_recover_bursts_at_every_phase_including_history_wrap() {
    for fast in [false, true] {
        for mode in [AUTO, 1, 2] {
            for extra in [1, 2] {
                for start in [0, 1, 2, 3, 29, 30, 31, 32] {
                    for length in 1..=2 + u64::from(extra) {
                        let r = Ring::new(App::new(PathBuf::new()));
                        r.app.mode.store(mode, Relaxed);
                        let mut queue = Queue::with_scheme(r.clone(), Scheme::Sliding);
                        let mut encoder = Encoder::with_scheme(Scheme::Sliding);
                        for n in 0..48 {
                            let t = r.origin + Duration::from_millis(n / 2 * 10);
                            let block = frame(n);
                            // Drop the whole transmission opportunity, including any
                            // repair packet that was sent alongside the original.
                            let drop = (start..start + length).contains(&n);
                            if !drop {
                                queue.push_at(n, &block, t);
                            }
                            for (id, pcm) in encoder.encode(n, &block, fast, extra) {
                                if !drop {
                                    queue.push_at(id, &pcm, t);
                                    queue.push_at(id, &pcm, t);
                                }
                            }
                            queue.tick(t);
                        }
                        assert_eq!(
                            (
                                queue.cursor(),
                                queue.recovered,
                                queue.after_request,
                                queue.lost
                            ),
                            (48, length, 0, 0),
                            "fast={fast}, mode={mode}, level={extra}, start={start}, len={length}"
                        );
                        same_pcm(&r, 48);
                    }
                }
            }
        }
    }
}

#[test]
fn next_window_rescues_an_erased_group_without_guessing_free_variables() {
    let r = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_scheme(r.clone(), Scheme::Sliding);
    let mut encoder = Encoder::with_scheme(Scheme::Sliding);
    let t = r.origin;
    // Lose all four originals of the first group and the first window's
    // extra rows. P and Q alone cannot reconstruct any of the four.
    for n in 0..10 {
        if n >= 4 {
            q.push_at(n, &frame(n), t);
        }
        for (id, pcm) in encoder.encode(n, &frame(n), false, 2) {
            if n >= 6 {
                q.push_at(id, &pcm, t);
            }
        }
        if n < 9 {
            assert_eq!(q.cursor(), 0);
        }
    }
    assert_eq!((q.cursor(), q.recovered, q.lost), (10, 4, 0));
    same_pcm(&r, 10);
}

#[test]
fn delayed_rows_cannot_invent_audio_or_replay_an_old_group() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_scheme(ring.clone(), Scheme::Sliding);
    let mut encoder = Encoder::with_scheme(Scheme::Sliding);
    let mut saved = Vec::new();
    for n in 0..32 {
        q.push_at(n, &frame(n), ring.origin);
        saved.extend(encoder.encode(n, &frame(n), true, 2));
    }
    q.push_at(36, &frame(36), ring.origin);
    for (id, pcm) in saved.into_iter().rev() {
        q.push_at(id, &pcm, ring.origin);
    }
    assert_eq!((q.cursor(), q.frontier(), q.recovered), (32, 37, 0));
    q.tick(ring.origin + SECOND);
    assert_eq!((q.cursor(), q.lost), (37, 4));
}

#[test]
fn quiet_link_matches_the_old_four_plus_two_schedule_byte_for_byte() {
    let mut old = Encoder::with_scheme(Scheme::Dual);
    let mut new = Encoder::with_scheme(Scheme::Sliding);
    for n in 0..256 {
        let data = frame(n);
        let fast = n % 17 < 8;
        assert!(old.push(n, &data, fast).eq(new.encode(n, &data, fast, 0)));
    }
    assert!(old.flush().eq(new.flush()));
}

#[test]
fn every_subset_of_the_two_groups_decodes_only_exact_pcm() {
    let mut encoder = Encoder::with_scheme(Scheme::Sliding);
    let data: [Block; 8] = std::array::from_fn(|i| frame(i as u64));
    let mut rows = [[0u8; PCM]; 6];
    for n in 0..12 {
        for (id, pcm) in encoder.encode(n, &frame(n), true, 2) {
            match id & !REPAIR {
                k @ 0..=1 => rows[k as usize] = pcm,
                k @ 4..=7 => rows[k as usize - 2] = pcm,
                _ => (),
            }
        }
    }
    // Erase any subset of the eight originals and six parity packets.
    for mask in 0u16..(1 << 14) {
        let known = std::array::from_fn(|i| (mask & (1 << i) == 0).then_some(&data[i]));
        let parity = std::array::from_fn(|i| (mask & (256 << i) == 0).then_some(&rows[i]));
        for (i, slot) in known.iter().enumerate() {
            if slot.is_none() {
                let recovered = repair::sliding::recover(i, known, parity);
                if mask.count_ones() <= 2 {
                    assert!(recovered.is_some());
                }
                if let Some(pcm) = recovered {
                    assert_eq!(pcm, data[i], "mask={mask:014b} slot={i}");
                }
            }
        }
    }
}
