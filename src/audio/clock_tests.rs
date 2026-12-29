//! Continuous drift and time-varying Wi-Fi delays. All scheduling uses
//! virtual time. The actual renderer, filter and packet queue run unchanged.
use super::*;

struct ResultRow {
    underruns: u32,
    silent: u64,
    rms_ppm: f64,
}

fn simulate(burst_ms: u64, ppm: i64, lag_ms: u64, period_ms: u64) -> ResultRow {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut queue = Queue::new(ring.clone());
    let mut render = Renderer::default();
    let mut out = vec![0; burst_ms as usize * 96];
    let (length, warmup) = if period_ms == 0 {
        (90000, 35000)
    } else {
        (60000, 3000)
    };
    let start = Instant::now();
    let mut batch = 0u64;
    let mut samples = 0;
    let mut sum = 0.;
    let mut silent = 0;
    for i in 0..length / burst_ms {
        let us = 1350 + i * burst_ms * 1_000_000_000 / (1_000_000 + ppm) as u64;
        loop {
            let at = batch * 10000;
            let lag = if period_ms == 0 {
                // Deterministic sub-batch variation, including a clean link.
                ((batch * 1103515245 + 12345) % (1 << 31)) * lag_ms * 1000 / (1 << 31)
            } else {
                (lag_ms * 1000).saturating_sub((at + 40000) % (period_ms * 1000))
            };
            if at + lag > us {
                break;
            }
            let arrived = start + Duration::from_micros(at + lag);
            for offset in 0..2 {
                queue.push_at(batch * 2 + offset, &[64; PCM], arrived);
                queue.tick(arrived);
            }
            batch += 1;
        }
        let position =
            |renderer: &Renderer| f64::from(ring.read.load(Relaxed)) + f64::from(renderer.fraction);
        let before = position(&render);
        render.render_at(&ring, &mut out, start + Duration::from_micros(us));
        if us >= warmup * 1000 {
            silent += out.iter().step_by(2).filter(|&&v| v == 0).count() as u64;
            // Rate error is meaningful only on the ordinary, unbroken link.
            if period_ms == 0 {
                let speed = (position(&render) - before) / (48 * burst_ms) as f64;
                let error = (speed - 1.) * 1e6 + ppm as f64;
                sum += error * error;
                samples += 1;
            }
        }
    }
    assert_eq!((queue.lost, queue.overflows), (0, 0));
    ResultRow {
        underruns: queue.diagnostics(true).underruns,
        silent,
        rms_ppm: (sum / f64::from(samples.max(1))).sqrt(),
    }
}

#[test]
#[ignore = "240 combinations of capture phase, clock drift, burst and link delay"]
fn clock_and_delay_sweep() {
    let mut empty = 0;
    let mut silence = 0;
    let mut rate = [0.; 3];
    for burst in [4, 5, 10, 12, 16, 20, 24, 30] {
        for ppm in [-550, 0, 350] {
            for (i, jitter) in [0, 2, 5].into_iter().enumerate() {
                let result = simulate(burst, ppm, jitter, 0);
                assert_eq!((result.underruns, result.silent), (0, 0));
                rate[i] += result.rms_ppm / 24.;
            }
            for (lag, period) in [
                (15, 600),
                (25, 650),
                (35, 910),
                (45, 920),
                (55, 860),
                (65, 810),
                (75, 990),
            ] {
                let result = simulate(burst, ppm, lag, period);
                empty += result.underruns;
                silence += result.silent;
            }
        }
    }
    println!("mean RMS speed error in ppm for 0/2/5 ms jitter: {rate:.2?}");
    println!("240 trials, total underruns {empty}, silent frames after warm-up {silence}");
    // 0.3.2 measured 336 ppm on the clean link, 1048 underruns and
    // 185690 silent frames overall. Allow for cross-platform rounding.
    assert!(rate[0] < 5. && rate[1] < 20. && rate[2] < 30.);
    // 0.3.4 measured 227 underruns and 12994 silent frames.
    assert!(empty < 125 && silence < 5000);
}

#[test]
#[ignore = "buffer recovery after a ten-second train of late capture batches"]
fn reserve_after_wifi_recovers() {
    // At 20 s the link starts holding groups of packets for up to 65 ms,
    // then clears at 30 s. Measure both target and real queue depth. A
    // short display value alone does not ensure better video sync.
    for cb in [5u64, 10, 20, 30] {
        let floor = adaptive::floor_ms(cb as u32 * 48);
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut queue = Queue::with_fec(ring.clone(), true);
        let mut render = Renderer::default();
        let mut out = vec![0; cb as usize * 96];
        let mut n = 0;
        let mut empty = 0;
        let mut samples = 0;
        let mut depth = 0u64;
        let mut highest = 0;
        for t in (0..100_000u64).step_by(cb as usize) {
            loop {
                let sent = n / 2 * 10;
                let late = if (20_000..30_000).contains(&sent) {
                    65u64.saturating_sub((sent + 40) % 710)
                } else {
                    0
                };
                if sent + late > t {
                    break;
                }
                let now = ring.origin + Duration::from_millis(sent + late);
                queue.push_at(n, &[64; PCM], now);
                queue.tick(now);
                n += 1;
            }
            render.render_at(&ring, &mut out, ring.origin + Duration::from_millis(t));
            let target = ring.target.load(Relaxed);
            assert!((floor..=65).contains(&target));
            highest = highest.max(target);
            if t < 31_000 {
                empty = queue.diagnostics(true).underruns;
            } else {
                assert!(out.iter().all(|&x| x > 12000));
            }
            if t >= 90_000 {
                assert_eq!(target, floor);
                depth += u64::from(ring.queued());
                samples += 1;
            }
        }
        let avg = depth as f64 / (48 * samples) as f64;
        println!(
            "recovery callback_ms={cb} peak_ms={highest} settled_target_ms={floor} mean_queue_ms={avg:.1}"
        );
        assert_eq!(highest, 65);
        assert!(avg < 30.);
        assert_eq!(queue.diagnostics(true).underruns, empty);
        assert_eq!((queue.lost, queue.overflows), (0, 0));
    }
}
