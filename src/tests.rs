use super::*;
use audio::{Queue, Renderer, Ring};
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
    let ring = Ring::new(App::new(PathBuf::new()));
    let mut queue = Queue::new(ring.clone());
    let mut renderer = Renderer::default();
    let mut out = [0; 482];
    for n in 0..360000 {
        queue.push(n, &[20; PCM]);
        // Receiver first faster, then slower by about 200 ppm.
        let count = if n % 20 != 0 {
            480
        } else if n < 180000 {
            482
        } else {
            478
        };
        renderer.render(&ring, &mut out[..count]);
        if n > 100 {
            assert!((600..3000).contains(&ring.queued()));
        }
    }
    for (mode, ms) in [(0, 15), (2, 105), (1, 35)] {
        ring.app.mode.store(mode, Relaxed);
        renderer.render(&ring, &mut out);
        assert_eq!(ring.target.load(Relaxed), ms);
    }
}

fn wait(until: impl Fn() -> bool) {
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
    for mode in 0..=2 {
        let ring = Ring::new(App::new(PathBuf::new()));
        ring.app.mode.store(mode, Relaxed);
        let mut queue = Queue::new(ring.clone());
        let mut renderer = Renderer::default();
        let mut encoder = repair::Encoder::new();
        let mut out = [0; 480];
        let key = Session::new([41 + mode; 36]);
        let mut silent = 0;
        for n in 0..10_000 {
            let frame = signal(n);
            let mut datagram = key.seal(n, &frame);
            if n % 100 != 48 + (n / 100) % 4 {
                let (id, pcm) = key.open(&mut datagram).unwrap();
                queue.push(id, pcm);
            }
            if let Some((id, data)) = encoder.push(n, &frame, mode == 0) {
                let mut wire = key.seal(id, &data);
                let (seq, pcm) = key.open(&mut wire).unwrap();
                queue.push(seq, pcm);
            }
            if n % 2 == 1 {
                for _ in 0..2 {
                    renderer.render(&ring, &mut out);
                    if n >= 32 && out == [0; 480] {
                        silent += 1;
                    }
                }
            }
        }
        println!(
            "mode={mode} received={} recovered={} lost={} silent_callbacks={silent}",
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
    let mut enc = repair::Encoder::new();
    for n in 0..32 {
        let block = signal(n);
        if !matches!(n, 0 | 2 | 5 | 12 | 13) {
            q.push(n, &block);
        }
        if let Some((id, pcm)) = enc.push(n, &block, false)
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
    assert!(!join.xor_pairs);
    let stats: Stats =
        serde_json::from_str(r#"{"mode":1,"received":10,"lost":2,"buffer":35,"rtt":4}"#).unwrap();
    assert_eq!(stats.recovered, 0);
}
