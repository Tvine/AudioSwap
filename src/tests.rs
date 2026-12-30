mod playout;

use super::*;
use audio::{Queue, Renderer, Ring};
use repair::Scheme;
use server::{Sender, Server};

#[test]
fn rejects_modified_packets_and_wrong_session() {
    let key = Session::new([1; 36]);
    let frame = key.seal(123, &[42; PCM]);
    for index in [0, 20, PACKET - 1] {
        let mut bad = frame;
        bad[index] ^= 1;
        assert!(key.open(&mut bad).is_none());
    }
    let mut copy = frame;
    assert!(Session::new([2; 36]).open(&mut copy).is_none());
    let mut copy = frame; // Failed in-place authentication may wipe its input.
    let (n, data) = key.open(&mut copy).unwrap();
    assert_eq!(n, 123);
    assert_eq!(data, [42; PCM]);
}

#[test]
fn reorder_loss_and_replay() {
    let ring = Ring::new(App::new(PathBuf::new()));
    ring.app.mode.store(1, Relaxed); // Legacy Video reorder window.
    let mut queue = Queue::new(ring.clone());
    for seq in [1, 0, 1, 3, 4, 5, 6, 2, 8, 9, 10, 11, 12, 7] {
        queue.push(seq, &[1; PCM]);
    }
    assert_eq!((queue.received, queue.lost), (12, 1));
    assert_eq!(ring.queued(), 13 * 240);
    let mut renderer = Renderer::default();
    let mut out = [0; 480];
    renderer.render(&ring, &mut out);
    assert_ne!(out, [0; 480]);
    for _ in 0..16 {
        renderer.render(&ring, &mut out)
    }
    assert_eq!(out, [0; 480]);
    queue.push(10000, &[2; PCM]);
    assert!(ring.queued() <= 242);
}

#[test]
fn clock_drift_30_minutes() {
    clock_drift(30 * 60);
}

#[test]
#[ignore = "52 simulated hours, including two frame-counter wraps"]
fn clock_drift_52_hours() {
    clock_drift(52 * 3600);
}

fn clock_drift(seconds: u64) {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut queue = Queue::new(ring.clone());
    let mut renderer = Renderer::default();
    let mut out = [0; 482];
    let start = Instant::now();
    for n in 0..seconds * 200 {
        let now = start + Duration::from_millis(n * 5);
        queue.push_at(n, &[20; PCM], now);
        queue.tick(now);
        // Switch between clocks about 200 ppm faster and slower every 15 minutes.
        let count = if n % 20 != 0 {
            480
        } else if (n / 180000).is_multiple_of(2) {
            482
        } else {
            478
        };
        renderer.render_at(&ring, &mut out[..count], now);
        if n > 100 {
            assert!((600..3000).contains(&ring.queued()), "at packet {n}");
            assert!(
                out[..count].iter().all(|&sample| sample > 4500),
                "at packet {n}"
            );
        }
    }
    assert_eq!(ring.target.load(Relaxed), 25);
    assert_eq!(
        (queue.received, queue.lost, queue.overflows),
        (seconds * 200, 0, 0)
    );
    assert_eq!(queue.diagnostics(true).underruns, 0);
    for (mode, ms) in [(0, 15), (2, 105), (1, 35)] {
        ring.app.mode.store(mode, Relaxed);
        renderer.render(&ring, &mut out);
        assert_eq!(ring.target.load(Relaxed), ms);
    }
}

pub(super) static NETWORK: Mutex<()> = Mutex::new(());
pub(super) fn wait(mut until: impl FnMut() -> bool) {
    for _ in 0..200 {
        if until() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("timeout");
}
fn tone(mut out: Sender) {
    while out.running() {
        let _ = out.send(&[48; PCM]);
        thread::sleep(Duration::from_millis(5));
    }
}
#[test]
fn pairing_and_audio() {
    let _exclusive = NETWORK.lock().unwrap();
    let dir = std::env::temp_dir().join(hex::encode(random().unwrap()));
    let pc = App::new(dir.join("host"));
    let server = Arc::new(Server::new(pc.clone(), "Office").unwrap());
    let host = server.clone();
    let server_thread = thread::spawn(move || host.run(tone).unwrap());
    wait(|| pc.status().listening);
    let probe = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
    probe.set_read_timeout(Some(SECOND)).unwrap();
    probe.send_to(FIND, ("127.0.0.1", PORT)).unwrap();
    let mut buf = [0; 512];
    let len = probe.recv(&mut buf).unwrap();
    let mut advertisement: Peer = serde_json::from_slice(&buf[..len]).unwrap();
    advertisement.ip = "127.0.0.1".into();
    assert_eq!(advertisement.name, "Office");
    for attempt in 0..4 {
        let phone = App::new(dir.join("phone"));
        let peer = advertisement.clone();
        let receiver = phone.clone();
        let t = thread::spawn(move || client::run(receiver, peer, "S23 FE", Ok));
        wait(|| !phone.status().code.is_empty() || phone.status().connected || !phone.running());
        if attempt != 2 {
            assert_ne!(pc.status().code, "", "{:?}", phone.status());
            assert_eq!(phone.status().code, pc.status().code);
            pc.answer.store(if attempt == 1 { 1 } else { 2 }, Release);
        }
        if attempt == 1 || attempt == 2 {
            wait(|| phone.status().received >= 10);
            assert_eq!(phone.status().lost, 0);
            assert!(phone.status().diagnostics.unwrap().retry_enabled);
            assert!(pc.status().connected);
            if attempt == 2 {
                pc.socket
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .shutdown(std::net::Shutdown::Both)
                    .unwrap();
                wait(|| !phone.status().connected);
                wait(|| phone.status().connected && phone.status().received >= 5);
                assert!(phone.status().code.is_empty());
            }
            phone.stop();
        }
        t.join().unwrap();
        if attempt == 0 || attempt == 3 {
            assert!(phone.status().message.contains("отклонил"));
        }
        wait(|| pc.status().name.is_empty());
        if attempt == 2 {
            let hash = server.trusted().into_keys().next().unwrap();
            server.trust(&hash, None).unwrap();
        }
    }
    pc.stop();
    server_thread.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn short_sound_after_silence() {
    let ring = Ring::new(App::new(PathBuf::new()));
    ring.app.mode.store(2, Relaxed);
    let mut queue = Queue::new(ring.clone());
    let mut renderer = Renderer::default();
    let mut out = [0; 480];
    for _ in 0..3 {
        renderer.render(&ring, &mut out);
    }
    queue.push(0, &[40; PCM]);
    for _ in 0..20 {
        renderer.render(&ring, &mut out);
        assert_eq!(out, [0; 480]);
    }
    renderer.render(&ring, &mut out);
    assert_ne!(out, [0; 480]);
    renderer.render(&ring, &mut out);
    assert_eq!(out, [0; 480]);
}

fn signal(seq: u64) -> [u8; PCM] {
    std::array::from_fn(|i| (seq.wrapping_mul(97) ^ (i as u64).wrapping_mul(73)) as u8)
}

#[test]
fn one_percent_single_packet_loss() {
    // Drop exactly 100 of 10,000 audio packets, rotating the position in each group.
    // Use real encrypted datagrams, deliver in WASAPI-sized batches and render between them.
    for (mode, dual) in (0..=AUTO).flat_map(|m| [(m, false), (m, true)]) {
        let ring = Ring::new(App::new(PathBuf::new()));
        ring.app.mode.store(mode, Relaxed);
        let mut queue = Queue::with_fec(ring.clone(), dual);
        let mut renderer = Renderer::default();
        let mut encoder = repair::Encoder::new(dual);
        let mut out = [0; 480];
        let key = Session::new([41 + mode; 36]);
        let mut silent = 0;
        // The entire run represents 50 seconds of playback regardless of
        // how long the host scheduler preempts the test process.
        let start = Instant::now();
        for n in 0..10_000 {
            let time = start + Duration::from_millis(n / 2 * 10);
            let frame = signal(n);
            let mut datagram = key.seal(n, &frame);
            if n % 100 != 48 + (n / 100) % 4 {
                let (id, pcm) = key.open(&mut datagram).unwrap();
                queue.push_at(id, pcm, time);
            }
            for (id, data) in
                encoder.push(n, &frame, repair::early(mode, ring.target.load(Relaxed)))
            {
                let mut wire = key.seal(id, &data);
                let (seq, pcm) = key.open(&mut wire).unwrap();
                queue.push_at(seq, pcm, time);
            }
            if n % 2 == 1 {
                queue.tick(time);
                for i in 0..2 {
                    renderer.render_at(&ring, &mut out, time + Duration::from_millis(i * 5));
                    if n >= 32 && out == [0; 480] {
                        silent += 1;
                    }
                }
            }
        }
        println!(
            "mode={mode} dual={dual} received={} recovered={} lost={} silent_callbacks={silent}",
            queue.received, queue.recovered, queue.lost
        );
        assert_eq!(
            (queue.received, queue.recovered, queue.lost),
            (9900, 100, 0)
        );
        assert_eq!(silent, 0);
    }
}

#[test]
fn unrecoverable_gap_is_counted_and_duplicate_parity_ignored() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::new(ring);
    let mut enc = repair::Encoder::new(false);
    for n in 0..32 {
        let block = signal(n);
        if !matches!(n, 0 | 2 | 5 | 12 | 13) {
            q.push(n, &block);
        }
        if let Some((id, pcm)) = enc.push(n, &block, false).next()
            && id != (repair::REPAIR | 5)
        {
            q.push(id, &pcm);
            q.push(id, &pcm);
        }
    }
    assert_eq!((q.received, q.recovered, q.lost), (27, 2, 3));
    q.push(0, &signal(0));
    assert_eq!((q.received, q.recovered, q.lost), (27, 2, 3));
}

#[test]
fn legacy_protocol_omits_repair_capability() {
    let join: Join =
        serde_json::from_str(r#"{"phone":"Android","port":48532,"token":"test"}"#).unwrap();
    assert!(
        !join.xor_pairs
            && !join.retry_v1
            && !join.live_v1
            && !join.push_v1
            && !join.fec_4_2
            && !join.sliding_v1
    );
    let stats: Stats =
        serde_json::from_str(r#"{"mode":1,"received":10,"lost":2,"buffer":35,"rtt":4}"#).unwrap();
    assert_eq!(stats.recovered, 0);
    assert!(stats.diagnostics.is_none() && stats.retry.is_empty() && stats.live_from.is_none());
}

#[test]
fn retry_deadline_duplicate_and_late_delivery() {
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut q = Queue::new(ring.clone());
    let t = Instant::now();
    let ms = Duration::from_millis(1);
    for id in [0, 3, 4] {
        q.push_at(id, &signal(id), t);
    }
    assert!(q.retries(t, 5).is_empty()); // let a reordered burst settle
    assert!(q.retries(t + ms, 40).is_empty()); // no useful time for a round trip
    let requests = q.retries(t + ms, 5);
    assert_eq!(requests.iter().map(|p| p.0).collect::<Vec<_>>(), [1, 2]);
    for &(id, _) in &requests {
        ring.mark_requested(id);
    }
    assert!(q.retries(t + 2 * ms, 5).is_empty());
    for id in [2, 2, 1, 1] {
        q.push_at(id, &signal(id), t + 6 * ms);
    }
    assert_eq!(
        (q.received, q.recovered, q.after_request, q.lost),
        (3, 2, 2, 0)
    );
    q.push_at(6, &signal(6), t + 10 * ms);
    assert_eq!(q.retries(t + 11 * ms, 5).len(), 1);
    q.tick(t + 50 * ms);
    q.push_at(5, &signal(5), t + 51 * ms);
    assert_eq!((q.received, q.lost, q.recovered), (4, 1, 2));
    assert_eq!(ring.queued(), 7 * 240);
    q.reset_output();
    assert_eq!(ring.queued(), 0);
    q.push_at(7, &signal(7), t + 52 * ms);
    assert_eq!(ring.queued(), 240);
}

#[test]
fn local_overflow_is_not_packet_loss() {
    let mut q = Queue::new(Ring::new(App::new(PathBuf::new())));
    for n in 0..100 {
        q.push(n, &signal(n));
    }
    assert_eq!(q.lost, 0);
    assert_eq!(q.received, 100);
    assert_eq!(q.overflows, 32);
}

#[test]
fn jitter_burst_then_stable_auto() {
    let start = Instant::now();
    let mut ctl = adaptive::Adaptive::new(start);
    let mut last = 35u32;
    for n in 0..24000 {
        // Groups of 10 packets (50 ms stalls) in the middle of a clean link.
        let batch = if (4400..6000).contains(&n) { 10 } else { 2 };
        let time = start + Duration::from_millis(n / batch * batch * 5);
        ctl.note(n, time);
        ctl.update(time, 25);
        assert!(ctl.target.abs_diff(last) <= 5 && (25..=65).contains(&ctl.target));
        last = ctl.target;
        if n == 4300 {
            assert_eq!(last, 25);
        }
        if n == 5900 {
            assert_eq!(last, 65);
        }
    }
    assert_eq!(last, 25);
}

#[test]
fn simulated_udp_and_deadline_retries() {
    for (rate, period, seed) in [
        (1u64, 5u64, 0u64),
        (3, 5, 0),
        (5, 5, 0),
        (1, 10, 7),
        (1, 12, 8),
        (1, 20, 11),
    ] {
        let mut baseline = 0;
        for (retry, fec) in [
            (false, Scheme::Pairs),
            (true, Scheme::Pairs),
            (true, Scheme::Dual),
            (true, Scheme::Sliding),
        ] {
            let (remaining, underruns, after_request) =
                simulate_udp(rate, period, seed, retry, fec, None);
            if retry {
                assert!(after_request > 0 && remaining < baseline);
                if fec == Scheme::Sliding {
                    assert!(remaining <= u64::from(rate == 5) * 2);
                }
                if rate == 1 {
                    assert!(remaining < 10);
                    assert_eq!(underruns, 0);
                }
            } else {
                baseline = remaining;
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LossBurst {
    length: u64,
    phase: u64,
    rtt_ms: u32,
    packets: u64,
    jitter: bool,
}

fn burst_matrix(
    rtts: &[u32],
    lengths: &[u64],
    periods: &[u64],
    phases: u64,
    jitter: bool,
) -> (u64, u32) {
    let (mut missed, mut empty, mut trials) = (0, 0, 0);
    for &rtt_ms in rtts {
        for &length in lengths {
            for &period in periods {
                for phase in 0..phases {
                    let burst = LossBurst {
                        length,
                        phase,
                        rtt_ms,
                        packets: 12_000,
                        jitter,
                    };
                    let (remaining, underruns, _) =
                        simulate_udp(1, period, 0, true, Scheme::Sliding, Some(burst));
                    missed += remaining;
                    empty += underruns;
                    trials += 1;
                    if length == 4 {
                        assert_eq!(underruns, 0);
                    }
                }
            }
        }
    }
    println!("{trials} trials, total missing packets {missed}, underruns {empty}");
    (missed, empty)
}

#[test]
#[ignore = "120 loss sequences at different FEC phases, callback sizes and retry round trips"]
fn burst_repair_matrix() {
    let (missed, empty) = burst_matrix(&[3, 8, 14], &[4, 8], &[4, 5, 10, 20, 30], 4, false);
    // Keep the total below 0.3.9 (193 and 31) with room for rounding.
    assert!(missed <= 190 && empty <= 23);
}

#[test]
#[ignore = "336 clustered losses with variable TLS delays and shifted output callbacks"]
fn jittered_repair_matrix() {
    // Same loss rate as above. 0.3.9 missed 1636 packets with 56 underruns.
    let (missed, empty) = burst_matrix(
        &[4, 9, 13, 18],
        &[3, 5, 6, 8],
        &[4, 6, 8, 12, 16, 24, 30],
        3,
        true,
    );
    assert!(missed <= 1300 && empty <= 47);
}

#[test]
fn clustered_udp_drops_keep_time_for_retries() {
    // At 1% in runs of eight, 0.3.5 missed 12, 4 and 2 out of 200 lost
    // originals. Reducing the reserve too soon raised that to 22, 11 and 2.
    for run in [1, 2, 4, 8] {
        for period in [5, 10, 20] {
            let burst = LossBurst {
                length: run,
                phase: 0,
                rtt_ms: 5,
                packets: 20_000,
                jitter: false,
            };
            let (remaining, underruns, _) =
                simulate_udp(1, period, 0, true, Scheme::Sliding, Some(burst));
            let limit = match run {
                1 | 2 => 0,
                4 => 2,
                _ => 4,
            };
            assert!(remaining <= limit);
            assert!(underruns <= u32::from(run == 8));
        }
    }
}

#[test]
#[ignore = "compare fixed and feedback-controlled FEC in Auto, with no retransmission"]
fn protection_without_retries() {
    let mut totals = [(0, 0); 2];
    for length in [2, 3, 4] {
        for period in [4, 5, 10, 20, 30] {
            for phase in 0..4 {
                let burst = LossBurst {
                    length,
                    phase,
                    rtt_ms: 0,
                    packets: 6000,
                    jitter: false,
                };
                for (i, scheme) in [Scheme::Dual, Scheme::Sliding].into_iter().enumerate() {
                    let (lost, empty, resent) =
                        simulate_udp(1, period, 0, false, scheme, Some(burst));
                    assert_eq!(resent, 0);
                    totals[i].0 += lost;
                    totals[i].1 += empty;
                }
            }
        }
    }
    println!("60 trials per scheme, 3600 dropped originals, no retries: (lost, empty) {totals:?}");
    assert!(totals[1].0 * 4 < totals[0].0);
    assert!(totals[1].1 <= totals[0].1);
    assert!(totals[1].0 <= 247);
    assert_eq!(totals[1].1, 0);
}

fn simulate_udp(
    rate: u64,
    period: u64,
    seed: u64,
    retry: bool,
    fec: Scheme,
    run: Option<LossBurst>,
) -> (u64, u32, u64) {
    use std::collections::VecDeque;
    let count = run.map_or(100_000, |b| b.packets);
    let rtt = run.map_or(5, |b| b.rtt_ms);
    // Avoid aligning every simulated reply and audio callback on the same
    // millisecond. Ordinary loss tests retain their original fixed schedule.
    let shift = run.filter(|b| b.jitter).map_or(0, |b| 5 * b.phase + 1);
    let ring = Ring::new(App::new(PathBuf::new()));
    if !retry && fec == Scheme::Pairs {
        ring.app.mode.store(1, Relaxed);
    }
    let mut queue = Queue::with_scheme(ring.clone(), fec);
    let mut render = Renderer::default();
    let mut encoder = repair::Encoder::with_scheme(fec);
    let mut feedback = repair::Feedback::default();
    let mut next_report = 0;
    let mut extra = 0;
    let mut protection = 0u64;
    let mut cache = history::History::new();
    let mut delivery = VecDeque::new();
    let key = Session::new([42; 36]);
    let drop_packet = |id: u64, stream: u64, sent_at: u64| {
        if let Some(LossBurst { length, phase, .. }) = run {
            // Erase all UDP packets during each outage, including
            // parity sent at the same time. Retries travel separately.
            return stream != 3
                && (sent_at % (length * 100)).wrapping_sub(50 * length + phase) < length;
        }
        // Independent repeatable loss for each packet kind.
        let mut x = seed.wrapping_mul(123456789) ^ id ^ stream.wrapping_mul(0x9e3779b97f4a7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        (x ^ (x >> 31)) % 100 < rate
    };
    let mut dropped = 0;
    let mut out = vec![0i16; period as usize * 96];
    let start = Instant::now();
    let mut requests = 0;
    for ms in 0..count * 5 + 80 {
        let now = start + Duration::from_millis(ms);
        if ms % 10 == 0 && ms < count * 5 {
            for id in ms / 5..ms / 5 + 2 {
                let frame = signal(id);
                let mut data = key.seal(id, &frame);
                cache.insert(id, data, now);
                if drop_packet(id, 1, id) {
                    dropped += 1;
                } else {
                    let (seq, raw) = key.open(&mut data).unwrap();
                    queue.push_at(seq, raw, now);
                }
                for (seq, parity) in encoder.encode(
                    id,
                    &frame,
                    repair::early(ring.app.mode.load(Relaxed), ring.target.load(Relaxed)),
                    extra,
                ) {
                    protection += 1;
                    let mut wire = key.seal(seq, &parity);
                    if drop_packet(seq, 2, id) {
                        continue;
                    }
                    let (id, pcm) = key.open(&mut wire).unwrap();
                    queue.push_at(id, pcm, now);
                }
            }
        }
        while delivery.front().is_some_and(|(due, _)| *due <= ms) {
            let (_, mut wire): (u64, [u8; PACKET]) = delivery.pop_front().unwrap();
            let (id, pcm) = key.open(&mut wire).unwrap();
            queue.push_at(id, pcm, now);
        }
        queue.tick(now);
        let sent_before = requests;
        if retry && queue.waiting() {
            for (id, _) in queue.retries(now, rtt) {
                ring.mark_requested(id);
                requests += 1;
                if let Some(wire) = cache.take(id, now) {
                    // A separate deterministic stream of losses on the retry path
                    // keeps primary and parity drops identical between runs.
                    if !drop_packet(id, 3, id) {
                        let mut due = ms + u64::from(rtt);
                        if shift != 0 {
                            // Vary the RTT by -2..+5 ms, keeping replies ordered
                            // like the TLS stream, including a coalesced wake-up.
                            let extra = (ms * 11 / 8) % 8;
                            let previous = delivery.back().map_or(0, |(t, _)| *t);
                            due = (due + extra - 2).max(previous);
                        }
                        delivery.push_back((due, wire));
                    }
                }
            }
        }
        // Approximate control reports at the normal cadence and on
        // immediate requests. The live transport also probes during silence.
        if fec == Scheme::Sliding && (ms >= next_report || requests > sent_before) {
            extra = feedback.update(now, queue.recovered, queue.lost, requests - sent_before);
            next_report = ms + 400;
        }
        if (ms + shift).is_multiple_of(period) {
            render.render_at(&ring, &mut out, now);
        }
    }
    println!(
        "burst_ms={period} drop={rate}% group={run:?} retry={retry} scheme={fec:?} original_drops={dropped} protection={protection} requests={requests} after_request={} fec={} remaining={} overflows={} underruns={}",
        queue.after_request,
        queue.recovered - queue.after_request,
        queue.lost,
        queue.overflows,
        queue.diagnostics(retry).underruns
    );
    assert_eq!(queue.received + queue.lost + queue.recovered, count);
    assert_eq!(queue.overflows, 0);
    if run.is_some() {
        assert_eq!(dropped, count / 100);
    }
    (
        queue.lost,
        queue.diagnostics(retry).underruns,
        queue.after_request,
    )
}

#[test]
fn retry_queue_backpressure_does_not_spend_a_request() {
    let (wake, read) = std::sync::mpsc::sync_channel(1);
    let mut q = Queue::new(Ring::new(App::new(PathBuf::new())));
    let t = Instant::now();
    let ms = Duration::from_millis(1);
    q.push_at(1, &signal(1), t);
    wake.send(audio::Request::Wake).unwrap();
    q.request_missing(t + ms, 5, &wake);
    assert!(matches!(read.recv().unwrap(), audio::Request::Wake));
    q.request_missing(t + 2 * ms, 5, &wake);
    let audio::Request::Retry(batch) = read.try_recv().unwrap() else {
        panic!("no retry")
    };
    assert_eq!(batch[0].0, 0);
    q.request_missing(t + 3 * ms, 5, &wake);
    assert!(read.try_recv().is_err());
}

#[test]
fn later_holes_keep_their_own_deadlines() {
    let mut q = Queue::new(Ring::new(App::new(PathBuf::new())));
    let t = Instant::now();
    let ms = Duration::from_millis(1);
    q.push_at(2, &signal(2), t);
    q.push_at(4, &signal(4), t + 20 * ms);
    q.tick(t + 36 * ms);
    assert_eq!(q.lost, 1);
    assert_eq!(q.retries(t + 36 * ms, 5)[0].0, 3);
    q.push_at(1, &signal(1), t + 37 * ms);
    q.push_at(3, &signal(3), t + 48 * ms);
    assert_eq!((q.lost, q.received, q.waiting()), (1, 4, false));
}

#[test]
fn notification_focus_keeps_volume_and_respects_interruptions() {
    let app = App::new(PathBuf::new());
    let ring = Ring::new(app.clone());
    let mut q = Queue::new(ring.clone());
    let mut render = Renderer::default();
    let mut out = [0; 480];
    app.volume.store(69, Relaxed);
    for seq in 0..8 {
        q.push(seq, &[40; PCM]);
    }
    let mut seq = 8;
    let mut play = |out: &mut [i16]| {
        q.push(seq, &[40; PCM]);
        seq += 1;
        render.render(&ring, out);
    };
    for _ in 0..6 {
        play(&mut out);
    }
    let level = out[479];
    assert!(level > 6000);
    for change in [-3, -3, 1, -3, 1] {
        app.focus_change(change);
        play(&mut out);
        assert!(out.iter().all(|v| (*v - level).abs() <= 2));
    }
    app.focus_change(-2);
    play(&mut out);
    assert!(out[0] > out[478] && out[478] < 200);
    app.focus_change(-3);
    for _ in 0..4 {
        play(&mut out);
    }
    assert_eq!(out, [0; 480]);
    app.focus_change(1);
    play(&mut out);
    assert!(out[0] < 200 && out[478] > 6000);
    assert_eq!(app.volume.load(Relaxed), 69);
    assert_eq!((q.lost, q.diagnostics(true).underruns), (0, 0));
    app.focus_change(-1);
    assert!(!app.audible.load(Acquire));
}

#[test]
fn slow_device_opens_do_not_block_audio_or_require_a_new_session() {
    use std::sync::mpsc;
    let _exclusive = NETWORK.lock().unwrap();
    let dir = std::env::temp_dir().join(hex::encode(random().unwrap()));
    let pc = App::new(dir.join("host"));
    let phone = App::new(dir.join("phone"));
    let server = Server::new(pc.clone(), "Office").unwrap();
    let host = thread::spawn(move || server.run(tone).unwrap());
    wait(|| pc.status().listening);
    let peer = Peer {
        ip: Ipv4Addr::LOCALHOST.to_string(),
        ..Peer::default()
    };
    let (opening, opened) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let receiver = phone.clone();
    let worker = thread::spawn(move || {
        client::run(receiver, peer, "S23 FE", |ring| {
            opening.send(ring.clone()).unwrap();
            gate.lock().unwrap().recv_timeout(8 * SECOND)?;
            Ok(ring)
        });
    });
    wait(|| !pc.status().code.is_empty());
    pc.answer.store(1, Release);
    let mut previous = None;
    for _ in 0..2 {
        let ring = opened.recv_timeout(4 * SECOND).unwrap();
        if let Some(old) = previous.take() {
            assert!(Arc::ptr_eq(&old, &ring));
        }
        let start = phone.status().received;
        // Hold the device open longer than the entire playback capacity.
        wait(|| phone.status().received >= start + 80);
        let status = phone.status();
        assert!(status.connected && status.code.is_empty());
        assert_eq!(status.diagnostics.unwrap().overflows, 0);
        release.send(()).unwrap();
        let mut out = [0; 480];
        Renderer::default().render(&ring, &mut out);
        assert!(out[479] > 8000);
        assert!(ring.queued() <= 65 * 48);
        ring.disconnected.store(true, Release);
        previous = Some(ring);
    }
    phone.stop();
    drop(release);
    worker.join().unwrap();
    pc.stop();
    host.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}
