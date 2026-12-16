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
    for seq in [1, 0, 1, 3, 4, 2, 5, 6] {
        queue.push(seq, &[1; PCM]);
    }
    assert_eq!((queue.received, queue.lost), (6, 1));
    assert_eq!(ring.queued(), 7 * 240);
    let mut renderer = Renderer::default();
    let mut out = [0; 480];
    renderer.render(&ring, &mut out);
    assert_ne!(out, [0; 480]);
    for _ in 0..10 {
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
