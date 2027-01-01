//! Deterministic transport simulation. Unlike the queue-only UDP matrices,
//! run the socket timers, probe/retry worker, cache and cutover decision.
//! One virtual millisecond per step. Only the test controls the clock.
use super::*;
use crate::{
    audio::Renderer,
    history::History,
    repair::{Encoder, Scheme},
};
use std::sync::mpsc;

#[derive(Default, Debug)]
struct Outcome {
    lost: u64,
    empty: u32,
    silent: u32,
    probes: u32,
    switched: bool,
}

fn trial(block: u64, calls: u64, rtt: u32, phase: u64, bluetooth: bool, outage: u64) -> Outcome {
    simulate(block, calls, rtt, phase, bluetooth, outage, None)
}

fn simulate(
    block: u64,
    calls: u64,
    rtt: u32,
    phase: u64,
    bluetooth: bool,
    outage: u64,
    signal: Option<Signal>,
) -> Outcome {
    let ring = Ring::new(App::new(PathBuf::new()));
    ring.bluetooth.store(bluetooth, Relaxed);
    ring.retry_tail_ms.store(rtt, Relaxed);
    let mut render = Renderer::default();
    let mut out = vec![0; block as usize * 96];
    let features = Features {
        live: true,
        push: true,
        retry: true,
        fec: Scheme::Sliding,
    };
    let mut q = Queue::with_scheme(ring.clone(), features.fec);
    let mut encoder = Encoder::with_scheme(features.fec);
    let mut cache = History::new();
    let mut feedback = repair::Feedback::default();
    let mut strength = 0;
    let mut report = (0, 0);
    let session = Session::new([47; 36]);
    let (wake, requests) = mpsc::sync_channel(2);
    let start = Instant::now();
    let mut health = Health::new(start);
    let mut result = Outcome::default();
    let mut poll_at = 0;
    let mut report_at = 0;
    let mut sent = 0;
    let mut request: Option<(u64, Vec<u64>, Option<u64>)> = None;
    let mut response = None;
    let mut next_status = 0;
    let mut repairs = None;
    let mut source = 0;
    let mut next_live = None;
    let mut live = std::collections::VecDeque::new();
    let one_way = u64::from(rtt / 2);
    let back = u64::from(rtt) - one_way;
    // Allow Auto to reach its low-latency target before the first incident.
    // 40 ms per four seconds, including all parity in each erased interval.
    let first = 12100 + phase * 10;
    let source_frame = |seq: u64| match signal {
        Some(kind) => kind.frame(seq),
        None => [28 + (seq % 10) as u8; PCM],
    };
    let duration = if signal.is_some() { 12300 } else { 21100 };
    for ms in 0..duration {
        let now = start + Duration::from_millis(ms);
        let mut udp = false;
        if ms % 10 == 0 {
            let erased = ms >= first && (ms - first) % 4000 < outage;
            for _ in 0..2 {
                let seq = source;
                source += 1;
                let frame = source_frame(seq);
                cache.insert(seq, session.seal(seq, &frame), now);
                let parity = encoder.encode(
                    seq,
                    &frame,
                    repair::early(AUTO, ring.target.load(Relaxed)),
                    strength,
                );
                if !erased && next_live.is_none() {
                    health.on_udp(now, seq + 1, q.frontier());
                    q.push_at(seq, &frame, now);
                    for (id, data) in parity {
                        health.on_udp(now, features.fec.last_data(id).unwrap() + 1, q.frontier());
                        q.push_at(id, &data, now);
                    }
                    udp = true;
                }
            }
        }
        // Some trials also deliver late copies from before the gap.
        // They wake recv_from without carrying new audio. Stagger them
        // inside a read timeout, including after a successful TLS repair.
        if ms >= first && outage > 0 {
            let at = (ms - first) % 4000;
            if (phase >= 1 && at == 3) || (phase == 2 && (at == 16 || at == 29)) {
                let seq = (ms - at) / 5 - 1;
                health.on_udp(now, seq + 1, q.frontier());
                q.push_at(seq, &source_frame(seq), now);
                udp = true;
            }
        }
        if request.as_ref().is_some_and(|(due, _, _)| *due <= ms) {
            let (_, ids, wait) = request.take().unwrap();
            if wait == Some(cache.next) {
                request = Some((ms + 1, ids, wait));
            } else {
                let requested = if wait.is_some() { 0 } else { ids.len() };
                strength = feedback.update(now, report.0, report.1, requested);
                let mut bytes = vec![];
                for id in ids {
                    if let Some(packet) = cache.take(id, now) {
                        bytes.extend_from_slice(&packet);
                    }
                }
                response = Some((ms + back, cache.next, bytes));
            }
        }
        if response.as_ref().is_some_and(|(due, _, _)| *due <= ms) {
            let (_, next, bytes) = response.take().unwrap();
            ring.set_probe(None);
            sent = next;
            if !bytes.is_empty() {
                repairs = Some(Batch::Repair(bytes));
            }
        }
        if let Some((from, due)) = next_live
            && ms >= due
        {
            let mut bytes = Vec::new();
            let next = cache.live(from, now, &mut bytes, MAX_LIVE);
            if !bytes.is_empty() {
                live.push_back((ms + back, Batch::Stream(bytes)));
            }
            next_live = Some((next, due));
        }
        if udp || ms >= poll_at {
            if let Some(batch) = repairs.take() {
                batch.deliver_at(&session, &mut q, &ring, now);
            }
            while live.front().is_some_and(|(due, _)| *due <= ms) {
                live.pop_front()
                    .unwrap()
                    .1
                    .deliver_at(&session, &mut q, &ring, now);
            }
            q.tick(now);
            if !result.switched {
                let check = ms >= next_status;
                if check {
                    next_status = ms + 50;
                }
                result.switched = health.stalled(now, sent) || (check && health.repeating(now, &q));
            }
            poll_at = ms
                + if result.switched {
                    1
                } else {
                    health.poll(now, &mut q, features, rtt, &wake).as_millis() as u64
                };
        }
        if request.is_none() && response.is_none() && repairs.is_none() && next_live.is_none() {
            if result.switched {
                next_live = Some((q.cursor(), ms + one_way));
            } else if let Some(item) = requests
                .try_recv()
                .ok()
                .or_else(|| (ms >= report_at).then_some(Request::Wake))
            {
                let (ids, wait) = prepare(item, &requests, &ring, now);
                ring.set_probe(wait);
                result.probes += u32::from(wait.is_some());
                assert!(ids.len() <= MAX_RETRIES);
                report = (q.recovered, q.lost);
                request = Some((ms + one_way, ids, wait));
                report_at = ms + 400 + u64::from(rtt);
            }
        }
        if (ms + phase * 3).is_multiple_of(block * calls) {
            for _ in 0..calls {
                render.render_at(&ring, &mut out, now);
                if ms > 1000 && out.iter().all(|v| *v == 0) {
                    result.silent += 1;
                }
            }
        }
    }
    if outage == 0 {
        assert_eq!(ring.target.load(Relaxed), if bluetooth { 50 } else { 25 });
    }
    assert!(ring.target.load(Relaxed) <= 65);
    assert!(
        q.cursor() + MAX_LIVE as u64 >= source,
        "receiver stuck behind capture"
    );
    assert_eq!(q.overflows, 0);
    result.lost = q.lost;
    result.empty = q.diagnostics(true).underruns;
    result
}

const OUTPUTS: [(u64, u64, bool); 8] = [
    (4, 1, false),
    (5, 1, false),
    (10, 1, false),
    (4, 5, true),
    (5, 4, true),
    (10, 2, true),
    (20, 1, true),
    (30, 1, true),
];

#[test]
#[ignore = "UDP gaps with active recovery, control round trips and grouped Android callbacks"]
fn early_recovery_matrix() {
    let mut total = Outcome::default();
    let mut switches = 0;
    let mut runs = 0;
    for (block, calls, bt) in OUTPUTS {
        for rtt in [4, 9, 13, 18, 24] {
            for phase in 0..3 {
                let trial = trial(block, calls, rtt, phase, bt, 40);
                println!("block={block} calls={calls} bt={bt} rtt={rtt} phase={phase} {trial:?}");
                total.lost += trial.lost;
                total.empty += trial.empty;
                total.silent += trial.silent;
                total.probes += trial.probes;
                switches += u32::from(trial.switched);
                runs += 1;
            }
        }
    }
    println!("recovery trials={runs} switches={switches} {total:?}");
    // The same cases lost 8 packets on 0.4.2, all at a 24 ms round trip.
    // An overlap itself is never credited as an exact network repair.
    assert_eq!((runs, switches), (120, 0));
    assert_eq!((total.lost, total.empty, total.silent), (0, 0, 0));
    assert!(total.probes <= 1099);
}

#[test]
fn healthy_playback_needs_no_probes_and_prolonged_loss_switches() {
    for bt in [false, true] {
        for rtt in [18, 24] {
            let stable = trial(4, if bt { 5 } else { 1 }, rtt, 0, bt, 0);
            assert!(!stable.switched);
            assert_eq!(
                (stable.probes, stable.lost, stable.empty, stable.silent),
                (0, 0, 0, 0)
            );
        }
        let outage = trial(4, if bt { 5 } else { 1 }, 9, 2, bt, 500);
        assert!(outage.switched && outage.probes > 0);
        assert_eq!((outage.lost, outage.empty, outage.silent), (0, 0, 0));
    }
}

#[derive(Clone, Copy, Debug)]
enum Signal {
    Tone,
    Sweep,
    Noise,
    Impulses,
}

impl Signal {
    // Deterministic stereo stimuli. The noise and isolated events prevent
    // a phase-matched splice from succeeding on every delivery gap.
    fn frame(self, seq: u64) -> [u8; PCM] {
        let mut frame = [0; PCM];
        for (i, pair) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let idx = seq * 240 + i as u64;
            let t = idx as f64 / 48000.;
            let phase = (t * 137. + 0.7 * (t * 3.).sin()) * std::f64::consts::TAU;
            let [l, r] = match self {
                Self::Tone => {
                    let p = t * std::f64::consts::TAU * 200.;
                    [(p.sin() * 11000.) as i16, (p.cos() * 1600.) as i16]
                }
                Self::Sweep => {
                    let val = ((phase.sin() * 8500. + (phase * 3.).sin() * 1800.)
                        * (0.8 + 0.2 * (9. * t).sin())) as i16;
                    [val, -val / 2]
                }
                Self::Noise => {
                    let a = idx.wrapping_mul(0xda942042e4dd58b5);
                    let z = a.rotate_left(27) ^ a.wrapping_mul(a);
                    [(z as i16) / 10, ((z >> 32) as i16) / 10]
                }
                Self::Impulses => [
                    (phase.sin() * 10000.) as i16,
                    if idx.is_multiple_of(1399) { 28000 } else { 0 },
                ],
            };
            pair[..2].copy_from_slice(&l.to_le_bytes());
            pair[2..].copy_from_slice(&r.to_le_bytes());
        }
        frame
    }
}

#[test]
#[ignore = "96 short outages with stereo stimuli and a 24 ms round trip"]
fn signal_recovery_matrix() {
    let mut lost = 0;
    let mut bluetooth_lost = 0;
    let mut probes = 0;
    for kind in [Signal::Tone, Signal::Sweep, Signal::Noise, Signal::Impulses] {
        let mut missing = 0;
        for (block, calls, bt) in OUTPUTS {
            for phase in 0..3 {
                let t = simulate(block, calls, 24, phase, bt, 40, Some(kind));
                assert!(!t.switched);
                assert_eq!((t.empty, t.silent), (0, 0));
                missing += t.lost;
                if bt {
                    bluetooth_lost += t.lost;
                }
                probes += t.probes;
            }
        }
        println!("{kind:?} missing={missing}");
        lost += missing;
    }
    println!("signal trials=96 missing={lost} bluetooth={bluetooth_lost} probes={probes}");
    // 0.4.2 missed 24 packets, including 5 across the 60 Bluetooth cases.
    assert!(lost <= 11);
    assert_eq!(bluetooth_lost, 0);
    assert!(probes <= 192);
}
