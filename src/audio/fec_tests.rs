use super::*;
use repair::{Block, Encoder, REPAIR};

fn group(base: u64) -> Vec<(u64, Block)> {
    let mut encoder = Encoder::new(true);
    let mut packets = vec![];
    for n in base..base + 4 {
        let data = std::array::from_fn(|i| {
            (i as u8).wrapping_mul(73).rotate_left((n % 8) as u32) ^ (n * 97) as u8
        });
        packets.push((n, data));
        packets.extend(encoder.push(n, &data, true));
    }
    assert_eq!(packets.len(), 6);
    packets
}

#[test]
fn any_two_missing_datagrams_preserve_every_pcm_byte() {
    let packets = group(0);
    for mode in 0..=AUTO {
        let ring = Ring::new(App::new(PathBuf::new()));
        ring.app.mode.store(mode, Relaxed);
        for mask in (0u8..64).filter(|m| m.count_ones() <= 2) {
            for order in [[0, 1, 2, 3, 4, 5], [5, 4, 3, 2, 1, 0], [1, 4, 0, 5, 2, 3]] {
                let mut queue = Queue::with_fec(ring.clone(), true);
                let now = Instant::now();
                ring.write.store(0, Relaxed);
                ring.samples[..4 * FRAMES as usize]
                    .iter()
                    .for_each(|s| s.store(0, Relaxed));
                for index in order {
                    if mask & (1 << index) == 0 {
                        let (id, pcm) = &packets[index];
                        queue.push_at(*id, pcm, now);
                        queue.push_at(*id, pcm, now);
                    }
                }
                queue.tick(now + SECOND);
                assert_eq!(
                    (
                        queue.received + queue.recovered,
                        queue.lost,
                        queue.overflows
                    ),
                    (4, 0, 0),
                    "mode={mode} mask={mask:b} order={order:?}"
                );
                for (i, chunk) in packets[..4]
                    .iter()
                    .flat_map(|(_, data)| data.as_chunks::<4>().0.iter().copied())
                    .enumerate()
                {
                    assert_eq!(
                        ring.samples[i].load(Relaxed).to_le_bytes(),
                        chunk,
                        "mode={mode} mask={mask:b} order={order:?} frame={i}"
                    );
                }
            }
        }
    }
}

#[test]
fn late_original_unlocks_remaining_group_without_replay() {
    let packets = group(0);
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(ring, true);
    let now = Instant::now();
    for &(id, ref pcm) in &packets[3..] {
        q.push_at(id, pcm, now);
    }
    assert_eq!(q.cursor(), 0);
    let deadline = q.gap(0).unwrap().deadline;
    q.tick(deadline);
    assert_eq!((q.cursor(), q.lost), (1, 1));
    q.push_at(0, &packets[0].1, deadline);
    assert_eq!((q.cursor(), q.lost, q.received, q.recovered), (4, 1, 1, 2));
}

#[test]
fn old_parity_cannot_repair_a_new_group_in_the_same_slots() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(ring, true);
    let now = Instant::now();
    for (id, pcm) in group(0).into_iter().rev() {
        q.push_at(id, &pcm, now);
    }
    let base = HISTORY as u64;
    for n in 4..base {
        q.push_at(n, &[0; PCM], now);
    }
    for (id, pcm) in group(base).iter().skip(2).take(2) {
        q.push_at(*id, pcm, now);
    }
    q.push_at(REPAIR, &[1; PCM], now);
    q.push_at(REPAIR | (base + 2), &[1; PCM], now);
    assert_eq!(q.cursor(), base);
    q.tick(now + SECOND);
    assert_eq!((q.cursor(), q.lost), (base + 4, 2));
}

#[test]
fn changing_send_schedule_keeps_unique_parity_ids_and_weights() {
    let mut enc = Encoder::new(true);
    let mut ids = Vec::new();
    for n in 0..=128 {
        for (id, block) in enc.push(n, &[0x80; PCM], n % 8 < 4) {
            let base = id & !REPAIR & !3;
            assert_eq!(n, base + if base.is_multiple_of(8) { 3 } else { 4 });
            assert_eq!(repair::Scheme::Dual.last_data(id), Some(base + 3));
            assert_eq!(block, [if id & 1 == 0 { 0 } else { 0xd3 }; PCM]);
            ids.push(id);
        }
    }
    assert_eq!(
        ids,
        (0..32)
            .flat_map(|i| [REPAIR + 4 * i, REPAIR + 4 * i + 1])
            .collect::<Vec<_>>()
    );
}

#[test]
fn retry_can_arrive_after_one_full_callback_and_unlock_two_more_blocks() {
    let packets = group(0);
    let r = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(r.clone(), true);
    let t = r.origin;
    let ms = Duration::from_millis;
    r.playing.store(true, Release);
    r.write.store(u64::from(FRAMES + 78), Release);
    for i in [2, 4, 5] {
        let (id, pcm) = &packets[i];
        q.push_at(*id, pcm, t);
    }
    let retry = q.retries(t + ms(1), 5);
    assert_eq!(retry.first().unwrap().0, 0);
    r.mark_requested(0);
    q.tick(t + ms(4));
    assert_eq!(q.cursor(), 0);
    // One callback consumed its audio before the reply came back.
    r.read.store(FRAMES, Release);
    r.rendered_us.store(5000, Release);
    q.push_at(0, &packets[0].1, t + ms(6));
    assert_eq!(
        (q.after_request, q.recovered, q.received, q.lost),
        (1, 3, 1, 0)
    );
}

#[test]
fn no_retry_budget_when_a_callback_would_exhaust_the_queue() {
    let r = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(r.clone(), true);
    r.playing.store(true, Release);
    r.write.store(u64::from(FRAMES), Release);
    q.push_at(1, &[10; PCM], r.origin);
    assert!(q.retries(r.origin + Duration::from_millis(1), 5).is_empty());
    q.tick(r.origin + Duration::from_millis(3));
    assert_eq!((q.cursor(), q.lost), (2, 1));
}

#[test]
fn retry_uses_scheduled_frames_only_while_the_same_output_is_playing() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(ring.clone(), true);
    let t = ring.origin;
    let ms = Duration::from_millis;
    ring.playing.store(true, Release);
    ring.write.store(200, Release);
    q.push_at(1, &[45; PCM], t);
    assert!(q.retries(t + ms(1), 5).is_empty());
    // 200 source frames and 60 scheduled output frames cover the next
    // 240-frame callback. At 1 ms, 9 ms remain for a 5 ms round trip.
    ring.bridge_left.store(60, Relaxed);
    assert_eq!(ring.remaining(t + ms(1), 0), ms(9));
    assert_eq!(q.retries(t + ms(1), 5)[0].0, 0);
    ring.app.mode.store(1, Relaxed);
    assert!(q.retries(t + ms(1), 5).is_empty());
    ring.app.mode.store(AUTO, Relaxed);
    ring.begin_output();
    assert_eq!(ring.bridge_left.load(Relaxed), 0);
}

#[test]
fn clock_margin_leaves_one_complete_callback_before_releasing_a_gap() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(ring.clone(), true);
    let t = ring.origin;
    let ms = Duration::from_millis;
    ring.playing.store(true, Release);
    ring.write.store(u64::from(FRAMES + 3), Release);
    q.push_at(1, &[33; PCM], t);
    assert!(q.retries(t + ms(1), 5).is_empty());
    ring.write.store(u64::from(FRAMES + 4), Release);
    assert_eq!(q.retries(t + ms(1), 5)[0].0, 0);
    ring.mark_requested(0);
    q.tick(t + ms(4));
    assert_eq!(q.cursor(), 0);
    ring.read.store(FRAMES + 2, Release);
    ring.rendered_us.store(5000, Release);
    q.push_at(0, &[44; PCM], t + ms(6));
    assert_eq!((q.after_request, q.received, q.lost), (1, 1, 0));
}

#[test]
fn burst_across_a_capture_batch_is_requested_on_the_first_tick() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(ring.clone(), true);
    let time = ring.origin;
    let ms = Duration::from_millis;
    for id in 0..3 {
        q.push_at(id, &[id as u8; PCM], time);
    }
    // One of a pair arrived before the break. The next 8 were lost.
    // The following clump crosses the original seven-packet window.
    let arrival = time + ms(40);
    q.push_at(11, &[11; PCM], arrival);
    let deadline = q.gap(3).unwrap().deadline;
    q.tick(arrival);
    let requested = q.retries(arrival, 8);
    assert_eq!(
        requested.iter().map(|p| p.0).collect::<Vec<_>>(),
        (3..11).collect::<Vec<_>>()
    );
    assert_eq!(q.adaptive.target, 60);
    for &(id, _) in &requested {
        ring.mark_requested(id);
    }
    for id in 12..16 {
        q.push_at(id, &[id as u8; PCM], arrival + ms(2));
    }
    assert!(q.retries(arrival + ms(2), 8).is_empty());
    assert_eq!(q.gap(3).unwrap().deadline, deadline);
    for id in (3..11).rev() {
        q.push_at(id, &[id as u8; PCM], arrival + ms(8));
    }
    assert_eq!((q.received, q.after_request, q.lost), (8, 8, 0));
    for n in 0..16 {
        assert_eq!(ring.sample(n * FRAMES), [(n * 257) as f32; 2]);
    }
}

#[test]
fn urgent_retry_never_blocks_playback_or_overrides_a_gap_deadline() {
    let ms = Duration::from_millis;
    for late in [false, true] {
        let r = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::with_fec(r.clone(), true);
        let t = r.origin;
        q.push_at(0, &[1; PCM], t);
        q.push_at(1, &[2; PCM], t);
        r.playing.store(true, Release);
        r.burst.store(2 * FRAMES, Relaxed);
        r.rendered_us.store(30_000, Release);
        let arrival = t + ms(30);
        q.push_at(6, &[7; PCM], arrival);
        q.tick(arrival);
        assert_eq!(r.remaining(arrival, 0), ms(10));
        let retry = q.retries(arrival, 8);
        assert_eq!(retry[0], (2, arrival + ms(1)));
        for &(id, _) in &retry {
            r.mark_requested(id);
        }
        let due = arrival + ms(8);
        if late {
            q.tick(due);
            assert_eq!(q.lost, 1);
        }
        for id in 2..6 {
            q.push_at(id, &[id as u8; PCM], due);
        }
        q.tick(due);
        assert_eq!((q.cursor(), q.lost), (7, u64::from(late)));
    }
}

#[test]
fn reordered_clump_without_time_gap_keeps_normal_grace_and_bounded_history() {
    let r = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::with_fec(r.clone(), true);
    let t = r.origin;
    q.push_at(0, &[1; PCM], t);
    q.push_at(9, &[1; PCM], t);
    assert!(q.retries(t, 3).is_empty());
    for id in 10..=MAX_LIVE as u64 {
        q.push_at(id, &[1; PCM], t);
    }
    assert_eq!(q.cursor(), 1);
    q.push_at(MAX_LIVE as u64 + 1, &[1; PCM], t);
    assert_eq!((q.cursor(), q.lost), (2, 1));
    q.tick(t + SECOND);
    assert_eq!((q.cursor(), q.lost), (MAX_LIVE as u64 + 2, 8));
}
