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
        if let Some(encoder) = &mut self.repair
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
        let reply = if join.retry_v1 {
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
            early_repair: early_repair.clone(),
            repair: join.xor_pairs.then(repair::Encoder::new),
            app: self.app.clone(),
            alive: alive.clone(),
        };
        let audio = thread::spawn(move || capture(output));
        let result = (|| -> Result<()> {
            while self.app.running()
                && !audio.is_finished()
                && self.phones.lock().unwrap().contains_key(&id)
            {
                let stat: Stats = receive(&mut tls)?;
                let mode = stat.mode.min(if join.retry_v1 { AUTO } else { 2 });
                early_repair.store(mode == 0 || (mode == AUTO && stat.buffer <= 25), Relaxed);
                if let Some(cache) = &history {
                    for &id in stat.retry.iter().take(MAX_RETRIES) {
                        let packet = cache.lock().unwrap().take(id, Instant::now());
                        if let Some(packet) = packet {
                            // A retry is best effort. Never block capture on the network.
                            let _ = resend.send(&packet);
                        }
                    }
                }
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
                send(&mut tls, &Reply::Pong)?;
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
}
