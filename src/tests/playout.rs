//! Offline simulation, with no sound card or network dependency. Send two
//! 5 ms packets every 10 ms as in WASAPI. Delay both capture batches and
//! playout callbacks. A nonzero constant signal makes gaps and jumps measurable.
use super::*;

#[test]
#[ignore = "504 simulated Wi-Fi, device scheduling and clock scenarios"]
fn playout_matrix() {
    // columns: callback, one-way extra latency, period, unbatched jitter, callback catch-up, clock ppm
    let mut profiles = vec![];
    for callback in [4usize, 5, 10, 12, 16, 20, 24, 30] {
        for hold in [0usize, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60, 65, 75] {
            for interval in [340usize, 710, 1530] {
                profiles.push((callback, hold, interval, 0usize, 0usize, 0i64));
            }
        }
        for extra in [0, 2, 7] {
            for lag in [10, 20, 30, 40] {
                for ppm in [-350i64, 350] {
                    profiles.push((callback, 20, 840, extra, lag, ppm));
                }
            }
        }
    }
    let duration = 32_000;
    let from = 4_000;
    let mut total_empty = 0;
    let mut total_silent = 0;
    let mut largest_step = 0;
    assert_eq!(profiles.len(), 504);
    for (cb, hold, interval, jitter, lag, ppm) in profiles {
        let start = Instant::now();
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let mut render = Renderer::default();
        let mut out = vec![0; cb * 96];
        let mut n = 0usize;
        let mut cb_index = 0i64;
        let mut cursor = 0usize;
        let mut quiet = 0usize;
        let mut dips = 0usize;
        let mut longest = 0usize;
        let mut current_run = 0usize;
        let mut avg_q = 0usize;
        let mut callbacks = 0usize;
        let mut max_jump = 0i32;
        let mut prev = 0i32;

        let mut low_n = 0;
        let mut target = 0;
        let mut late_run = 0usize;

        while cursor < duration {
            let tx_time = n / 2 * 10;
            let tx_due = tx_time
                + if tx_time < from {
                    0
                } else {
                    hold.saturating_sub((tx_time + 40) % interval)
                }
                + if jitter == 0 {
                    0
                } else {
                    ((n * 107 + 35) * 53) % (jitter + 1)
                };
            let play_time = (cb_index * (cb as i64) * 1_000_000 / (1_000_000 + ppm)) as usize;
            let play_due = play_time + lag.saturating_sub((play_time + 15) % 770);
            let due = tx_due.min(play_due).max(cursor);
            let now = start + Duration::from_millis(due as u64);
            cursor = due;
            if tx_due <= play_due {
                q.push_at(n as u64, &[64; PCM], now);
                q.tick(now);
                n += 1;
            } else {
                render.render_at(&ring, &mut out, now);
                cb_index += 1;
                if cursor >= from {
                    target += ring.target.load(Relaxed) as usize;
                    avg_q += ring.queued() as usize;
                    callbacks += 1;
                    for v in out.iter().step_by(2).copied() {
                        let x = i32::from(v);
                        if x == 0 {
                            quiet += 1;
                            current_run += 1;
                            longest = longest.max(current_run);
                            if cursor > from + 6000 {
                                late_run += 1;
                            }
                        } else {
                            current_run = 0;
                        }
                        if x < 12_000 {
                            dips += 1;
                        }

                        max_jump = max_jump.max((x - prev).abs());
                        prev = x;
                    }
                } else {
                    low_n = q.diagnostics(true).underruns;
                    prev = i32::from(out[out.len() - 2]);
                }
            }
        }
        let empty = q.diagnostics(true).underruns - low_n;
        let queue_ms = avg_q / callbacks / 48;
        let target_ms = target / callbacks;
        println!(
            "callback={cb} hold={hold} interval={interval} jitter={jitter} lag={lag} ppm={ppm} empty={empty} silent_frames={quiet} low_frames={dips} longest={longest} silent_after_settling={late_run} queue_ms={queue_ms} target_ms={target_ms} max_step={max_jump}"
        );
        assert_eq!((q.lost, q.overflows), (0, 0));
        assert!((25..=65).contains(&target_ms));
        if hold == 0 {
            assert_eq!((empty, quiet, dips), (0, 0, 0));
        }
        total_empty += empty;
        total_silent += quiet;
        largest_step = largest_step.max(max_jump);
    }
    println!(
        "504 trials, total underruns {total_empty}, silent frames {total_silent}, max step {largest_step}"
    );
    // Leave room for small rounding differences across floating point targets.
    // 0.3.1 measured 3567 underruns, over 667000 silent frames, max step 14495.
    // 0.3.2 measured 556 underruns and 294775 silent frames.
    // 0.3.4 measured 247 underruns and 198958 silent frames.
    assert!(total_empty < 160);
    assert!(total_silent < 115_000);
    assert!(largest_step < 600);
}
