mod push;

use super::*;
use history::History;
use rustls::{ServerConfig, ServerConnection, pki_types::PrivatePkcs8KeyDer};
use std::collections::BTreeMap;

pub struct Sender {
    udp: UdpSocket,
    session: Session,
    seq: u64,
    repair: Option<repair::Encoder>,
    history: Option<Arc<Mutex<History>>>,
    early_repair: Arc<AtomicBool>,
    extra: Arc<AtomicU8>,
    live: Arc<AtomicBool>,
    ready: std::sync::mpsc::SyncSender<()>,
    pub app: Arc<App>,
    alive: Arc<AtomicBool>,
}
impl Sender {
    pub fn running(&self) -> bool {
        self.app.running() && self.alive.load(Acquire)
    }
    fn transmit(&self, id: u64, pcm: &repair::Block) {
        let bytes = self.session.seal(id, pcm);
        if id & repair::REPAIR == 0
            && let Some(cache) = &self.history
        {
            cache.lock().unwrap().insert(id, bytes, Instant::now());
            // Coalesced notification for a parked probe or TCP playback.
            // No audio goes into this channel. Never wait on the network.
            let _ = self.ready.try_send(());
        }
        if self.live.load(Acquire) {
            return;
        }
        // A failed datagram is a network loss. Keep capturing WASAPI and
        // filling the repair cache so the phone can recover over TLS, even
        // when Winsock repeatedly reports a socket or routing error.
        if self.udp.send(&bytes).is_err() {
            self.app.trace.capture.send_errors.fetch_add(1, Relaxed);
        }
    }
    pub fn flush_repairs(&mut self) {
        if let Some(encoder) = &mut self.repair {
            for (id, parity) in encoder.flush() {
                self.transmit(id, &parity);
            }
        }
    }

    pub fn send(&mut self, pcm: &[u8; PCM]) -> Result<()> {
        let started = Instant::now();
        let n = self.seq;
        ensure!(n < repair::REPAIR);
        self.seq += 1;
        self.transmit(n, pcm);
        if !self.live.load(Acquire)
            && let Some(encoder) = &mut self.repair
        {
            for (id, parity) in encoder.encode(
                n,
                pcm,
                self.early_repair.load(Relaxed),
                self.extra.load(Relaxed),
            ) {
                self.transmit(id, &parity);
            }
        }
        let peak = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| i16::from_le_bytes([p[0], p[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        self.app.set(|s| s.peak = u32::from(peak));
        let c = &self.app.trace.capture;
        c.packets.store(self.seq, Relaxed);
        let us = started.elapsed().as_micros().min(u32::MAX as u128) as u32;
        c.max_send_us.fetch_max(us, Relaxed);
        if us >= 5000 {
            c.slow_sends.fetch_add(1, Relaxed);
        }
        Ok(())
    }
}
type Phones = BTreeMap<String, String>;
#[derive(Serialize, Deserialize)]
struct Identity {
    cert: Vec<u8>,
    key: Vec<u8>,
}
pub struct Server {
    tls: Arc<ServerConfig>,
    cert: Vec<u8>,
    app: Arc<App>,
    phones: Mutex<Phones>,
    name: String,
}

impl Server {
    pub fn new(app: Arc<App>, name: &str) -> Result<Self> {
        fs::create_dir_all(&app.dir)?;
        let file = app.dir.join("identity.json");
        let id: Identity = if file.exists() {
            serde_json::from_slice(&fs::read(file)?)?
        } else {
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["audioswap.local".into()])?;
            let id = Identity {
                cert: cert.der().to_vec(),
                key: signing_key.serialize_der(),
            };
            settings(&file, &serde_json::to_vec(&id)?)?;
            id
        };
        let tls = ServerConfig::builder_with_provider(tls_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(id.cert.clone())],
                PrivatePkcs8KeyDer::from(id.key).into(),
            )?;
        let path = app.dir.join("phones.json");
        let phones = if path.exists() {
            serde_json::from_slice(&fs::read(path)?)?
        } else {
            Phones::new()
        };
        Ok(Self {
            tls: Arc::new(tls),
            cert: id.cert,
            app,
            phones: Mutex::new(phones),
            name: clean(name),
        })
    }
    pub fn trusted(&self) -> Phones {
        self.phones.lock().unwrap().clone()
    }
    pub fn trust(&self, hash: &str, name: Option<String>) -> Result<()> {
        let mut phones = self.phones.lock().unwrap();
        let mut updated = phones.clone();
        if let Some(name) = name {
            updated.insert(hash.into(), name);
        } else {
            updated.remove(hash);
        }
        settings(
            &self.app.dir.join("phones.json"),
            &serde_json::to_vec(&updated)?,
        )?;
        *phones = updated;
        Ok(())
    }
    pub fn run(&self, capture: fn(Sender)) -> Result<()> {
        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
        let listener = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
        listener.set_nonblocking(true)?;
        udp.set_read_timeout(Some(Duration::from_millis(300)))?;
        self.app.set(|s| s.listening = true);
        let fingerprint = hash(&self.cert);
        thread::scope(|scope| {
            // Discovery is also served during a session so the phone can find a changed IP.
            scope.spawn(|| {
                let mut buf = [0; 64];
                while self.app.running() {
                    if let Ok((n, SocketAddr::V4(addr))) = udp.recv_from(&mut buf)
                        && buf[..n] == *FIND
                        && local(*addr.ip())
                    {
                        let ad = Peer {
                            ip: String::new(),
                            name: self.name.clone(),
                            fingerprint: fingerprint.clone(),
                        };
                        let _ = udp.send_to(&serde_json::to_vec(&ad).unwrap(), addr);
                    }
                }
            });
            while self.app.running() {
                match listener.accept() {
                    Ok((socket, SocketAddr::V4(peer))) if local(*peer.ip()) => {
                        *self.app.socket.lock().unwrap() = socket.try_clone().ok();
                        let res = self.connect(socket, *peer.ip(), capture);
                        self.app.finish_trace(if self.app.running() {
                            Event::Disconnected
                        } else {
                            Event::Stopped
                        });
                        self.app.socket.lock().unwrap().take();
                        self.app.set(|s| {
                            *s = State {
                                listening: true,
                                message: if res.is_err() {
                                    "Соединение прервано".into()
                                } else {
                                    String::new()
                                },
                                ..State::default()
                            }
                        });
                    }
                    Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                        self.app.stop();
                        return Err(e.into());
                    }
                    _ => thread::sleep(Duration::from_millis(80)),
                }
            }
            Ok(())
        })
    }

    fn report(&self, stat: Stats, mode: u8) {
        self.app.trace.receive_phone(stat.phone);
        self.app.mode.store(mode, Relaxed);
        self.app.set(|s| {
            s.mode = mode;
            s.diagnostics = stat.diagnostics;
            s.received = stat.received;
            s.lost = stat.lost;
            s.recovered = stat.recovered;
            s.buffer = stat.buffer;
            s.rtt = stat.rtt;
        });
    }

    fn connect(&self, mut tcp: TcpStream, ip: Ipv4Addr, capture: fn(Sender)) -> Result<()> {
        // Winsock inherits FIONBIO from our polling listener. TLS uses blocking
        // reads with deadlines, including while waiting for the first ClientHello.
        tcp.set_nonblocking(false)?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(4 * SECOND))?;
        tcp.set_write_timeout(Some(3 * SECOND))?;
        // Bootstrap the public certificate. Authentication is by pin + human code.
        tcp.write_all(&(self.cert.len() as u16).to_be_bytes())?;
        tcp.write_all(&self.cert)?;
        let mut tls = StreamOwned::new(ServerConnection::new(self.tls.clone())?, tcp);
        let join: Join = receive(&mut tls)?;
        ensure!(join.port >= 1024 && join.token.len() == 64 && hex::decode(&join.token).is_ok());
        let session = Session::new(tls.conn.export_keying_material([0; 36], LABEL, None)?);
        let id = hash(join.token.as_bytes());
        let phone = clean(&join.phone);
        ensure!(!phone.is_empty());
        self.app.set(|s| {
            s.name = phone.clone();
            s.ip = ip.to_string();
            s.message.clear();
        });
        if !self.trusted().contains_key(&id) {
            self.app.answer.store(0, Release);
            send(&mut tls, &Reply::Compare)?;
            self.app.set(|s| s.code = session.code.clone());
            let start = Instant::now();
            tls.sock.set_nonblocking(true)?;
            while self.app.running()
                && start.elapsed() < 45 * SECOND
                && self.app.answer.load(Acquire) == 0
            {
                // A cancelled phone must release the pairing prompt immediately.
                match tls.sock.peek(&mut [0u8; 1]) {
                    Ok(0) => return Ok(()),
                    Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => return Err(e.into()),
                    _ => {}
                }
                thread::sleep(Duration::from_millis(50));
            }
            tls.sock.set_nonblocking(false)?;
            self.app.set(|s| s.code.clear());
            if !self.app.running() || self.app.answer.load(Acquire) != 1 {
                send(&mut tls, &Reply::Denied)?;
                return Ok(());
            }
            self.trust(&id, Some(phone))?;
        }
        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        udp.connect((ip, join.port))?;
        udp.set_nonblocking(true)?;
        let history = join.retry_v1.then(|| Arc::new(Mutex::new(History::new())));
        let resend = udp.try_clone()?;
        let early_repair = Arc::new(AtomicBool::new(false));
        // Older phones only understand the original Ready variant.
        let can_switch = join.retry_v1 && join.live_v1;
        let can_push = can_switch && join.push_v1;
        let (ready, wake) = std::sync::mpsc::sync_channel(1);
        let live = Arc::new(AtomicBool::new(false));
        let (fec, reply) = if can_push && join.fec_4_2 && join.sliding_v1 {
            (repair::Scheme::Sliding, Reply::ReadySliding)
        } else if can_push && join.fec_4_2 {
            (repair::Scheme::Dual, Reply::ReadyFec)
        } else if can_push {
            (repair::Scheme::Pairs, Reply::ReadyPush)
        } else if can_switch {
            (repair::Scheme::Pairs, Reply::ReadyLive)
        } else if join.retry_v1 {
            (repair::Scheme::Pairs, Reply::ReadyRetry)
        } else {
            (repair::Scheme::Pairs, Reply::Ready)
        };
        send(&mut tls, &reply)?;
        self.app.begin_trace(&join.phone, join.log, false);
        self.app.set(|s| s.connected = true);
        self.app.trace.event(Event::Connected);
        let alive = Arc::new(AtomicBool::new(true));
        let extra = Arc::new(AtomicU8::new(0));
        let mut feedback = repair::Feedback::default();
        let output = Sender {
            udp,
            session,
            seq: 0,
            history: history.clone(),
            live: live.clone(),
            ready,
            early_repair: early_repair.clone(),
            extra: extra.clone(),
            repair: (fec.dual() || join.xor_pairs).then(|| repair::Encoder::with_scheme(fec)),
            app: self.app.clone(),
            alive: alive.clone(),
        };
        let audio = thread::spawn(move || capture(output));
        let mut bytes = Vec::with_capacity(MAX_LIVE * PACKET);
        let result = (|| -> Result<()> {
            while self.app.running()
                && !audio.is_finished()
                && self.phones.lock().unwrap().contains_key(&id)
            {
                let stat: Stats = receive(&mut tls)?;
                let mode = stat.mode.min(if join.retry_v1 { AUTO } else { 2 });
                early_repair.store(repair::early(mode, stat.buffer), Relaxed);
                if fec == repair::Scheme::Sliding {
                    let requested = if stat.wait_from.is_some() {
                        0
                    } else {
                        stat.retry.len()
                    };
                    let strength =
                        feedback.update(Instant::now(), stat.recovered, stat.lost, requested);
                    // The 15 ms game profile cannot wait for delayed rows.
                    extra.store(if mode == 0 { 0 } else { strength }, Relaxed);
                }
                let mut reply = Reply::Pong;
                bytes.clear();
                if let Some(cache) = &history {
                    if stat.live_from.is_none() {
                        if can_push
                            && let Some(from) = stat.wait_from
                            && stat.retry.first() == Some(&from)
                        {
                            // WASAPI can go silent during a pause. Hold this
                            // status reply until capture resumes or the next
                            // keepalive is due. Recheck after a stale wake-up.
                            let deadline = Instant::now() + Duration::from_millis(350);
                            while self.app.running() && cache.lock().unwrap().next == from {
                                let left = deadline.saturating_duration_since(Instant::now());
                                if left.is_zero() || wake.recv_timeout(left).is_err() {
                                    break;
                                }
                            }
                        }
                        for &id in stat.retry.iter().take(MAX_RETRIES) {
                            let packet = cache.lock().unwrap().take(id, Instant::now());
                            if let Some(packet) = packet {
                                if can_push {
                                    // Return the cached ciphertext on the working
                                    // path, even when UDP is completely blocked.
                                    bytes.extend_from_slice(&packet);
                                } else {
                                    let _ = resend.send(&packet);
                                }
                            }
                        }
                    }
                    if can_switch {
                        // Do not hold the capture thread's lock across network I/O.
                        let cache = cache.lock().unwrap();
                        if let Some(from) = stat.live_from {
                            live.store(true, Release);
                            if !can_push {
                                cache.live(from, Instant::now(), &mut bytes, MAX_LIVE);
                            }
                        }
                        reply = Reply::Live {
                            pc: if can_push && stat.live_from.is_some() {
                                None
                            } else {
                                self.app.trace.pc_report()
                            },
                            next: cache.next,
                            count: (bytes.len() / PACKET) as u8,
                        };
                    }
                }
                let from = stat.live_from;
                self.report(stat, mode);
                if can_push
                    && let Some(from) = from
                    && let Some(cache) = &history
                {
                    return self.push_audio(&mut tls, &id, cache, &wake, from, bytes);
                }
                if bytes.is_empty() {
                    send(&mut tls, &reply)?;
                } else {
                    // Write the response and its authenticated frames together.
                    let mut record = Vec::with_capacity(64 + bytes.len());
                    send(&mut record, &reply)?;
                    record.extend_from_slice(&bytes);
                    tls.write_all(&record)?;
                    tls.flush()?;
                }
            }
            Ok(())
        })();
        alive.store(false, Release);
        let _ = audio.join();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_accepted_socket_waits_for_client_hello() {
        let dir = std::env::temp_dir().join(hex::encode(random().unwrap()));
        let server = Server::new(App::new(dir.clone()), "PC").unwrap();
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut phone = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        // Winsock inherits nonblocking mode from the listener; emulate it on Linux.
        accepted.set_nonblocking(true).unwrap();
        thread::scope(|scope| {
            let handler =
                scope.spawn(|| server.connect(accepted, Ipv4Addr::LOCALHOST, |_| unreachable!()));
            let mut size = [0; 2];
            phone.read_exact(&mut size).unwrap();
            let mut cert = vec![0; u16::from_be_bytes(size) as usize];
            phone.read_exact(&mut cert).unwrap();
            assert_eq!(cert, server.cert);
            // Give the server time to reach its TLS read before the client responds.
            thread::sleep(Duration::from_millis(100));
            let closed_early = handler.is_finished();
            drop(phone);
            let error = handler.join().unwrap().unwrap_err();
            assert!(
                !closed_early,
                "server quit before TLS ClientHello: {error:#}"
            );
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dropped_initial_hello_retries_and_pairs_once() {
        use crate::tests::{NETWORK, wait};
        let _exclusive = NETWORK.lock().unwrap();
        let dir = std::env::temp_dir().join(hex::encode(random().unwrap()));
        let pc = App::new(dir.join("host"));
        let phone = App::new(dir.join("phone"));
        let host = Server::new(pc.clone(), "Office").unwrap();
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, PORT)).unwrap();
        let peer = Peer {
            ip: Ipv4Addr::LOCALHOST.to_string(),
            fingerprint: hash(&host.cert),
            ..Peer::default()
        };
        let receiver = phone.clone();
        let worker = thread::spawn(move || client::run(receiver, peer, "S23 FE", Ok));
        let server = thread::spawn(move || {
            drop(listener.accept().unwrap());
            let (socket, _) = listener.accept().unwrap();
            let _ = host.connect(socket, Ipv4Addr::LOCALHOST, |mut out| {
                while out.running() {
                    out.send(&[48; PCM]).unwrap();
                    thread::sleep(Duration::from_millis(5));
                }
            });
        });
        wait(|| !pc.status().code.is_empty() && !phone.status().code.is_empty());
        assert_eq!(phone.status().code, pc.status().code);
        pc.answer.store(1, Release);
        wait(|| phone.status().received >= 10);
        assert!(phone.status().connected);
        phone.stop();
        worker.join().unwrap();
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn udp_blackout_keeps_same_session_and_resumes_pcm() {
        verify_cutover(drop_udp::<true>);
    }

    #[test]
    fn recurring_udp_bursts_resume_without_repairing() {
        verify_cutover(drop_udp::<false>);
    }

    #[test]
    fn a_pause_with_udp_lost_on_resume_preserves_the_first_packets() {
        let after = verify_cutover(|mut out| {
            let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            while out.running() {
                if out.seq == 24 {
                    // A normal pause and resumption must stay on UDP.
                    thread::sleep(Duration::from_millis(450));
                }
                if out.seq == 48 {
                    // Longer than two parked probes. With no capture the
                    // sender must remain on UDP until new packets exist.
                    thread::sleep(Duration::from_millis(940));
                    assert!(!out.live.load(Acquire));
                    out.udp.connect(sink.local_addr().unwrap()).unwrap();
                }
                out.send(&[48; PCM]).unwrap();
                thread::sleep(Duration::from_millis(5));
            }
        });
        assert_eq!(after.lost, 0);
        assert!(after.diagnostics.unwrap().after_request > 0);
    }

    #[test]
    fn udp_send_errors_do_not_restart_capture_or_stop_tls_recovery() {
        verify_cutover(|mut out| {
            while out.running() {
                if out.seq == 48 {
                    // A bound, unconnected socket fails send() consistently
                    // on both Winsock and POSIX, unlike an unreachable host.
                    out.udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                    assert!(out.udp.send(&[0]).is_err());
                }
                out.send(&[48; PCM]).unwrap();
                thread::sleep(Duration::from_millis(5));
            }
        });
    }

    fn drop_udp<const PERMANENT: bool>(mut out: Sender) {
        let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let receiver = out.udp.peer_addr().unwrap();
        while out.running() {
            // After 48 healthy packets discard either all UDP or bursts of
            // ten packets in every twenty. TLS stays up throughout.
            if out.seq >= 48 && !out.live.load(Acquire) {
                let phase = (out.seq - 48) % 20;
                if phase == 0 {
                    out.udp.connect(sink.local_addr().unwrap()).unwrap();
                } else if !PERMANENT && phase == 10 {
                    out.udp.connect(receiver).unwrap();
                }
            }
            out.send(&[48; PCM]).unwrap();
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn verify_cutover(capture: fn(Sender)) -> State {
        use crate::audio::{Renderer, Ring};
        use crate::tests::{NETWORK, wait};
        let _exclusive = NETWORK.lock().unwrap();
        let dir = std::env::temp_dir().join(hex::encode(random().unwrap()));
        let pc = App::new(dir.join("host"));
        let phone = App::new(dir.join("phone"));
        let host = Server::new(pc.clone(), "Office").unwrap();
        let server = thread::spawn(move || host.run(capture).unwrap());
        wait(|| pc.status().listening);
        let peer = Peer {
            ip: "127.0.0.1".into(),
            ..Peer::default()
        };
        let (opened, rings) = std::sync::mpsc::channel::<Arc<Ring>>();
        let receiver = phone.clone();
        let worker = thread::spawn(move || {
            client::run(receiver, peer, "S23 FE", |r| {
                opened.send(r.clone()).unwrap();
                Ok(r)
            })
        });
        wait(|| !pc.status().code.is_empty());
        pc.answer.store(1, Release);
        let ring = rings.recv_timeout(4 * SECOND).unwrap();
        let mut render = Renderer::default();
        let mut out = [0; 480];
        wait(|| phone.status().received >= 10);
        assert!(!phone.status().diagnostics.unwrap().reliable);
        wait(|| {
            for _ in 0..5 {
                render.render(&ring, &mut out);
            }
            phone.status().diagnostics.is_some_and(|d| d.reliable)
        });
        let switched = phone.status().received;
        wait(|| {
            for _ in 0..5 {
                render.render(&ring, &mut out);
            }
            phone.status().received >= switched + 25 && out.iter().any(|&v| v > 100)
        });
        let at_switch = phone.status();
        wait(|| {
            for _ in 0..5 {
                render.render(&ring, &mut out);
            }
            phone.status().received >= at_switch.received + 80
        });
        let after = phone.status();
        println!("UDP disrupted at 48, after fallback: {after:?}");
        assert_eq!(after.lost, at_switch.lost);
        // The entire blackout can now fit in the history. In that case
        // there need not be a single missing sequence at cutover.
        assert!(after.received > 48 + 80);
        assert!(
            after.connected && after.code.is_empty() && pc.status().diagnostics.unwrap().reliable
        );
        assert!(rings.try_recv().is_err(), "unexpected re-open or reconnect");
        phone.stop();
        worker.join().unwrap();
        pc.stop();
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
        after
    }
}
