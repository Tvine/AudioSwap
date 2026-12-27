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
    live: Arc<AtomicBool>,
    ready: std::sync::mpsc::SyncSender<()>,
    pub app: Arc<App>,
    alive: Arc<AtomicBool>,
}
impl Sender {
    pub fn running(&self) -> bool {
        self.app.running() && self.alive.load(Acquire)
    }
    fn transmit(&self, id: u64, pcm: &repair::Block) -> Result<()> {
        let bytes = self.session.seal(id, pcm);
        if id & repair::REPAIR == 0
            && let Some(cache) = &self.history
        {
            cache.lock().unwrap().insert(id, bytes, Instant::now());
        }
        if self.live.load(Acquire) {
            // There is no audio in this channel, just a coalesced wake-up.
            // A sleeping or congested TCP connection must never block WASAPI.
            let _ = self.ready.try_send(());
            return Ok(());
        }
        match self.udp.send(&bytes) {
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => Err(e.into()),
            _ => Ok(()),
        }
    }
    pub fn send(&mut self, pcm: &[u8; PCM]) -> Result<()> {
        let n = self.seq;
        ensure!(n < repair::REPAIR);
        self.seq += 1;
        self.transmit(n, pcm)?;
        if !self.live.load(Acquire)
            && let Some(encoder) = &mut self.repair
            && let Some((id, parity)) = encoder.push(n, pcm, self.early_repair.load(Relaxed))
        {
            self.transmit(id, &parity)?;
        }
        let peak = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| i16::from_le_bytes([p[0], p[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        self.app.set(|s| s.peak = u32::from(peak));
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
        let reply = if can_push {
            Reply::ReadyPush
        } else if can_switch {
            Reply::ReadyLive
        } else if join.retry_v1 {
            Reply::ReadyRetry
        } else {
            Reply::Ready
        };
        send(&mut tls, &reply)?;
        self.app.set(|s| s.connected = true);
        let alive = Arc::new(AtomicBool::new(true));
        let output = Sender {
            udp,
            session,
            seq: 0,
            history: history.clone(),
            live: live.clone(),
            ready,
            early_repair: early_repair.clone(),
            repair: join.xor_pairs.then(repair::Encoder::new),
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
                let mut reply = Reply::Pong;
                bytes.clear();
                if let Some(cache) = &history {
                    if stat.live_from.is_none() {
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
    fn udp_blackout_keeps_same_session_and_resumes_pcm() {
        verify_cutover(drop_udp::<true>);
    }

    #[test]
    fn recurring_udp_bursts_resume_without_repairing() {
        verify_cutover(drop_udp::<false>);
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

    fn verify_cutover(capture: fn(Sender)) {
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
    }
}
