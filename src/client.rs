mod output;
mod push;

use super::*;
use anyhow::Context;
use audio::{Queue, Request, Ring};
use rustls::{ClientConfig, RootCertStore};
use std::{io::ErrorKind, sync::atomic::AtomicU64};

pub fn discover() -> Result<Vec<Peer>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(150)))?;
    for dest in addresses()
        .into_iter()
        .filter_map(|a| a.broadcast)
        .chain([Ipv4Addr::BROADCAST])
    {
        let _ = socket.send_to(FIND, (dest, PORT));
    }
    let start = Instant::now();
    let mut peers = std::collections::BTreeMap::new();
    let mut packet = [0; 512];
    while start.elapsed() < Duration::from_millis(850) && peers.len() < 24 {
        if let Ok((size, SocketAddr::V4(addr))) = socket.recv_from(&mut packet)
            && addr.port() == PORT
            && local(*addr.ip())
            && let Ok(mut peer) = serde_json::from_slice::<Peer>(&packet[..size])
            && peer.fingerprint.len() == 64
            && hex::decode(&peer.fingerprint).is_ok()
        {
            peer.name = clean(&peer.name);
            peer.ip = addr.ip().to_string();
            peers.insert(peer.ip.clone(), peer);
        }
    }
    Ok(peers.into_values().collect())
}

// Keep platform errors and certificate contents out of the UI. A failure at
// one stage does not imply that the preceding network checks failed.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum JoinIssue {
    Address,
    Subnet,
    Refused,
    Unreachable,
    Permission,
    Timeout,
    Connect,
    ServerHello,
    Identity,
    Tls,
    Certificate,
    Request,
    Confirm,
    Denied,
    Storage,
    AudioPort,
}
impl JoinIssue {
    fn connect(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::ConnectionRefused => Self::Refused,
            ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable => Self::Unreachable,
            ErrorKind::PermissionDenied => Self::Permission,
            ErrorKind::TimedOut | ErrorKind::WouldBlock => Self::Timeout,
            _ => Self::Connect,
        }
    }

    fn retryable(self, established: bool) -> bool {
        match self {
            Self::Connect
            | Self::Refused
            | Self::Unreachable
            | Self::Timeout
            | Self::ServerHello => true,
            // A previously paired PC can move to a different address. The
            // discovery retry must still match its original fingerprint.
            Self::Subnet | Self::Identity | Self::Request => established,
            Self::Address
            | Self::Permission
            | Self::Tls
            | Self::Certificate
            | Self::Confirm
            | Self::Denied
            | Self::Storage
            | Self::AudioPort => false,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Address => "Проверьте формат IPv4. Пример — 192.168.1.10.",
            Self::Subnet => "Адрес ПК вне локальной подсети телефона. Проверьте Wi-Fi и IP.",
            Self::Refused => {
                "ПК отказал в подключении. Запустите AudioSwap и проверьте статус «Доступен»."
            }
            Self::Unreachable => {
                "Нет маршрута до ПК. Проверьте подключение к Wi-Fi и настройки VPN."
            }
            Self::Permission => {
                "Android запретил подключение. Проверьте доступ приложения к локальной сети."
            }
            Self::Timeout => {
                "ПК не ответил на TCP-порту 48531. Проверьте доступ AudioSwap в брандмауэре частной сети."
            }
            Self::Connect => {
                "Не удалось открыть соединение с ПК. Проверьте адрес и повторите попытку."
            }
            Self::ServerHello => {
                "ПК доступен, но не прислал сертификат. Проверьте, не подключён ли уже другой телефон."
            }
            Self::Identity => {
                "Сертификат ПК изменился. Проверьте, что выбран нужный компьютер, и повторите поиск."
            }
            Self::Tls => {
                "ПК доступен, но защищённое соединение прервалось. Обновите AudioSwap.exe до 0.1.1 или новее."
            }
            Self::Certificate => {
                "Не удалось проверить сертификат ПК. Проверьте дату и время на обоих устройствах."
            }
            Self::Request => "ПК не ответил на запрос сопряжения. Перезапустите AudioSwap на ПК.",
            Self::Confirm => "Нет ответа на подтверждение кода. Повторите подключение.",
            Self::Denied => "ПК отклонил запрос или истекли 45 секунд на подтверждение.",
            Self::Storage => {
                "Не удалось сохранить сопряжение. Проверьте свободное место на телефоне."
            }
            Self::AudioPort => "Телефон не смог открыть UDP-порт для звука. Повторите подключение.",
        }
    }
}
impl std::fmt::Display for JoinIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for JoinIssue {}

type Control = StreamOwned<ClientConnection, TcpStream>;
#[derive(Clone, Copy)]
struct Features {
    retry: bool,
    live: bool,
    push: bool,
    fec: repair::Scheme,
}

fn join(
    app: &App,
    peer: &mut Peer,
    phone: &str,
) -> Result<(Control, UdpSocket, Session, Features)> {
    let ip = peer.ip.parse::<Ipv4Addr>().context(JoinIssue::Address)?;
    ensure!(local(ip), JoinIssue::Subnet);
    let mut socket = TcpStream::connect_timeout(&(ip, PORT).into(), 4 * SECOND)
        .map_err(|e| JoinIssue::connect(e.kind()))?;
    *app.socket.lock().unwrap() = Some(socket.try_clone()?);
    ensure!(app.running());
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(4 * SECOND))?;
    socket.set_write_timeout(Some(3 * SECOND))?;
    let mut size = [0; 2];
    socket
        .read_exact(&mut size)
        .context(JoinIssue::ServerHello)?;
    let len = u16::from_be_bytes(size) as usize;
    ensure!((128..=2048).contains(&len), JoinIssue::ServerHello);
    let mut der = vec![0; len];
    socket
        .read_exact(&mut der)
        .context(JoinIssue::ServerHello)?;
    let id = hash(&der);
    ensure!(
        peer.fingerprint.is_empty() || peer.fingerprint == id,
        JoinIssue::Identity
    );
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(der))
        .context(JoinIssue::Certificate)?;
    let cfg = ClientConfig::builder_with_provider(tls_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut tls = StreamOwned::new(
        ClientConnection::new(Arc::new(cfg), "audioswap.local".try_into()?)?,
        socket,
    );
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock).map_err(|e| {
            if matches!(
                e.get_ref()
                    .and_then(|err| err.downcast_ref::<rustls::Error>()),
                Some(rustls::Error::InvalidCertificate(_))
            ) {
                JoinIssue::Certificate
            } else {
                JoinIssue::Tls
            }
        })?;
    }
    ensure!(
        tls.conn
            .peer_certificates()
            .and_then(|c| c.first())
            .is_some_and(|c| hash(c.as_ref()) == id),
        JoinIssue::Identity
    );
    let session = Session::new(tls.conn.export_keying_material([0; 36], LABEL, None)?);
    let path = app.dir.join(format!("{id}.token"));
    let token = if path.exists() {
        fs::read_to_string(&path).context(JoinIssue::Storage)?
    } else {
        hex::encode(random()?)
    };
    let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).context(JoinIssue::AudioPort)?;
    udp.set_read_timeout(Some(UDP_CHECK))?;
    send(
        &mut tls,
        &Join {
            phone: clean(phone),
            token: token.clone(),
            port: udp.local_addr()?.port(),
            xor_pairs: true,
            retry_v1: true,
            live_v1: true,
            push_v1: true,
            fec_4_2: true,
            sliding_v1: true,
        },
    )
    .context(JoinIssue::Request)?;
    let mut reply = receive(&mut tls).context(JoinIssue::Request)?;
    if matches!(reply, Reply::Compare) {
        app.set(|s| {
            s.code = session.code.clone();
            s.message = "Сверьте код на компьютере".into()
        });
        tls.sock.set_read_timeout(Some(48 * SECOND))?;
        reply = receive(&mut tls).context(JoinIssue::Confirm)?;
        tls.sock.set_read_timeout(Some(4 * SECOND))?;
    }
    let fec = match reply {
        Reply::ReadySliding => repair::Scheme::Sliding,
        Reply::ReadyFec => repair::Scheme::Dual,
        _ => repair::Scheme::Pairs,
    };
    let push = fec.dual() || matches!(reply, Reply::ReadyPush);
    let live = push || matches!(reply, Reply::ReadyLive);
    let retry_enabled = live || matches!(reply, Reply::ReadyRetry);
    if !retry_enabled && !matches!(reply, Reply::Ready) {
        bail!(JoinIssue::Denied)
    }
    peer.fingerprint = id;
    fs::create_dir_all(&app.dir).context(JoinIssue::Storage)?;
    if !path.exists() {
        settings(&path, token.as_bytes()).context(JoinIssue::Storage)?;
    }
    app.set(|s| {
        s.connected = true;
        s.code.clear();
        s.message = "В эфире".into();
    });
    Ok((
        tls,
        udp,
        session,
        Features {
            retry: retry_enabled,
            live,
            push,
            fec,
        },
    ))
}

pub trait Output {
    fn poll(&mut self, _now: Instant) {}
}
impl Output for Arc<Ring> {}

// Watch new loss, brief playout interruptions and sustained reliance on
// repairs. A high cumulative loss percentage by itself cannot cause a switch.
const UDP_CHECK: Duration = Duration::from_millis(40);
const CHECK_EARLY: Duration = Duration::from_millis(16);
const FAILOVER: Duration = Duration::from_millis(80);

enum Batch {
    Repair(Vec<u8>),
    Stream(Vec<u8>),
}

impl Batch {
    // At cutover the final UDP packets can outrun the first TLS record.
    // Keep the receiver's single cursor. Only a fresh authenticated PCM
    // block can complete a handoff, never a repair or a duplicate prefix.
    fn deliver(self, session: &Session, queue: &mut Queue, ring: &Ring) -> bool {
        let now = Instant::now();
        let ordered = matches!(self, Self::Stream(_));
        let (Self::Repair(mut bytes) | Self::Stream(mut bytes)) = self;
        let mut started = false;
        for packet in bytes.as_chunks_mut::<PACKET>().0 {
            if let Some((seq, pcm)) = session.open(packet) {
                if ordered && !started {
                    if seq < queue.cursor() {
                        continue;
                    }
                    queue.resume_at(seq, now);
                    started = true;
                } else if !ordered && seq >= queue.cursor() {
                    ring.mark_requested(seq);
                }
                queue.push_at(seq, pcm, now);
            }
        }
        started
    }
}

// One control worker owns these samples. Keep one unusually slow exchange
// from eliminating the next useful retry. The upper decile is only a
// reserve estimate; an individual reply never moves a playout deadline.
#[derive(Default)]
struct RetryTimes {
    times: [u32; 12],
    index: usize,
    len: usize,
}

impl RetryTimes {
    fn observe(&mut self, ms: u32) -> (u32, u32) {
        self.times[self.index] = ms.max(1);
        self.index = (self.index + 1) % self.times.len();
        self.len = (self.len + 1).min(self.times.len());
        let mut sorted = self.times;
        sorted[..self.len].sort_unstable();
        let typical = sorted[self.len / 2];
        let tail = sorted[(self.len * 9).div_ceil(10) - 1];
        // Do not assume the previous route's latency on a sudden slowdown.
        (
            ms.max(1).min(typical.saturating_add(2).max(ms / 2)),
            tail.min(65),
        )
    }
}

struct Health {
    last_bad: [Option<Instant>; 3],
    previous: (u64, u32),
    repairs: (u64, Instant),
    frontier: u64,
    progress: Instant,
    probe: Option<(Instant, u64)>,
}
impl Health {
    fn new(now: Instant) -> Self {
        Self {
            last_bad: [None; 3],
            previous: (0, 0),
            repairs: (0, now),
            frontier: 0,
            progress: now,
            probe: None,
        }
    }

    fn observe(&mut self, now: Instant, frontier: u64) {
        if frontier > self.frontier {
            self.frontier = frontier;
            self.progress = now;
            self.probe = None;
        }
    }

    // Before deciding whether to switch transports, use the working TLS
    // path to bridge a short UDP blackout. Probe again only after receiving
    // new audio. The heartbeat handles a parked probe during a pause.
    fn should_probe(&self, now: Instant, push: bool, from: u64) -> bool {
        let age = now.saturating_duration_since(self.progress);
        match self.probe {
            None => age >= if push { CHECK_EARLY } else { UDP_CHECK },
            Some((time, cursor)) => {
                push && from > cursor
                    && now.saturating_duration_since(time) >= Duration::from_millis(10)
            }
        }
    }

    fn timeout(&self, now: Instant, push: bool, waiting: bool) -> Duration {
        if waiting
            || (push
                && self.probe.is_some_and(|(time, _)| {
                    now.saturating_duration_since(self.progress) < FAILOVER
                        || now.saturating_duration_since(time) < CHECK_EARLY
                }))
        {
            Duration::from_millis(1)
        } else if push && self.probe.is_none() {
            CHECK_EARLY
        } else {
            UDP_CHECK
        }
    }

    fn stalled(&self, now: Instant, sent: u64) -> bool {
        // A stopped Windows source has no new sequence numbers. Require proof
        // of transmission over TLS before treating silence as a UDP outage.
        sent.saturating_sub(self.frontier) >= 4
            && now.saturating_duration_since(self.progress) >= FAILOVER
    }

    fn repeating(&mut self, now: Instant, q: &Queue) -> bool {
        let current = (q.lost, q.diagnostics(true).underruns);
        // Repeatedly repairing many packets via TLS is a sign that UDP
        // is unusable, even if the repairs have arrived just in time.
        let (base, start) = self.repairs;
        let recent = now.saturating_duration_since(start) <= SECOND;
        let pressure = recent && q.after_request.saturating_sub(base) >= MAX_RETRIES as u64;
        if pressure || !recent {
            self.repairs = (q.after_request, now);
        }
        if current == self.previous && !pressure {
            return false;
        }
        self.previous = current;
        self.last_bad.rotate_left(1);
        self.last_bad[2] = Some(now);
        self.last_bad[0].is_some_and(|start| now.duration_since(start) <= 4 * SECOND)
    }
}

fn stats(app: &App, retry_enabled: bool, live_from: Option<u64>, retry: Vec<u64>) -> Stats {
    let stat = app.status();
    let mode = app.mode.load(Relaxed);
    Stats {
        mode: if !retry_enabled && mode == AUTO {
            1
        } else {
            mode
        },
        received: stat.received,
        lost: stat.lost,
        recovered: stat.recovered,
        buffer: stat.buffer,
        rtt: stat.rtt,
        diagnostics: stat.diagnostics.filter(|_| retry_enabled),
        retry,
        live_from,
        wait_from: None,
    }
}

fn stream<P: Output>(
    app: &Arc<App>,
    mut tls: Control,
    udp: UdpSocket,
    session: Session,
    features: Features,
    open: &(impl Fn(Arc<Ring>) -> Result<P> + Sync),
) -> Result<()> {
    let Ok(ip) = tls.sock.peer_addr().map(|addr| addr.ip()) else {
        return Ok(()); // the connection vanished after pairing
    };
    let retry_enabled = features.retry;
    let ring = Ring::new(app.clone());
    ring.begin_output();
    let mut queue = Queue::with_scheme(ring.clone(), features.fec);
    let mut buf = [0; PACKET + 1];
    let rtt = std::sync::atomic::AtomicU32::new(8);
    let (wake, requests) = std::sync::mpsc::sync_channel::<Request>(2);
    let switch = AtomicU64::new(u64::MAX);
    let sent = AtomicU64::new(0);
    // Capacity one prevents a slow receiver from accumulating stale batches.
    let (batches, audio_rx) = std::sync::mpsc::sync_channel(1);
    thread::scope(|scope| {
        let (shutdown, stop) = std::sync::mpsc::channel();
        let device = ring.clone();
        let owner = scope.spawn(move || output::play(device, open, stop));
        let request = &switch;
        let produced = &sent;
        let ping = &rtt;
        let feedback = &ring;
        // A retry wakes the control thread immediately. No TCP operation is
        // ever performed on the UDP receiver or the audio callback thread.
        let heartbeat = scope.spawn(move || -> Result<()> {
            let mut pending = Request::Wake;
            let mut timings = RetryTimes::default();
            let mut live_from = None;
            let mut last_audio = Instant::now();
            while app.running() {
                let start = Instant::now();
                let from = request.load(Acquire);
                if live_from.is_none() && from != u64::MAX {
                    live_from = Some(from);
                }
                let mut wait_from = None;
                let retry = match pending {
                    Request::Retry(batch) if live_from.is_none() => batch
                        .into_iter()
                        .filter_map(|(id, deadline)| (deadline > start).then_some(id))
                        .inspect(|&id| feedback.mark_requested(id))
                        .collect(),
                    Request::Probe(seq) if live_from.is_none() && features.push => {
                        wait_from = Some(seq);
                        (seq..seq.saturating_add(MAX_RETRIES as u64)).collect()
                    }
                    _ => Vec::new(),
                };
                let mut stat = stats(app, retry_enabled, live_from, retry);
                stat.wait_from = wait_from;
                send(&mut tls, &stat)?;
                if features.push
                    && let Some(from) = live_from
                {
                    return push::receive_audio(&mut tls, app, from, start, batches);
                }
                let mut quiet = None;
                match receive::<Reply>(&mut tls)? {
                    Reply::Pong if !features.live => (),
                    Reply::Live { next, count } if features.live => {
                        let count = usize::from(count);
                        ensure!(count <= MAX_LIVE && next >= count as u64);
                        produced.store(next, Release);
                        quiet = wait_from.filter(|&from| from == next);
                        if let Some(from) = live_from {
                            ensure!(next - count as u64 >= from);
                            if count > 0 {
                                let mut bytes = vec![0; PACKET * count];
                                tls.read_exact(&mut bytes)?;
                                last_audio = Instant::now();
                                if batches.send(Batch::Stream(bytes)).is_err() {
                                    break;
                                }
                            }
                            live_from = Some(next);
                        } else if count > 0 {
                            ensure!(features.push && count <= MAX_RETRIES);
                            let mut bytes = vec![0; PACKET * count];
                            tls.read_exact(&mut bytes)?;
                            if batches.send(Batch::Repair(bytes)).is_err() {
                                break;
                            }
                        }
                    }
                    _ => bail!("Неверный ответ ПК"),
                }
                // A probe may include a deliberate wait for new PCM. It is
                // not a network RTT measurement.
                if wait_from.is_none() {
                    let ms = start.elapsed().as_micros().div_ceil(1000) as u32;
                    if features.fec == repair::Scheme::Sliding && app.mode.load(Relaxed) == AUTO {
                        let (trip, tail) = timings.observe(ms);
                        feedback.retry_tail_ms.store(tail, Relaxed);
                        ping.store(trip, Relaxed);
                    } else {
                        feedback.retry_tail_ms.store(0, Relaxed);
                        ping.store(ms, Relaxed);
                    }
                    app.set(|s| s.rtt = ms);
                }
                // Keep one request in flight. Back off by the time already
                // spent in I/O so a slow link cannot build a request backlog.
                let timeout = if quiet.is_some() {
                    // Older PCs ignore wait_from. Bound the polling rate
                    // there and rearm a long response without an extra gap.
                    Duration::from_millis(70).saturating_sub(start.elapsed())
                } else if live_from.is_some() {
                    let cadence = if last_audio.elapsed() < SECOND { 8 } else { 20 };
                    Duration::from_millis(cadence).saturating_sub(start.elapsed())
                } else {
                    Duration::from_millis(if features.live { 400 } else { 800 })
                };
                match requests.recv_timeout(timeout) {
                    Ok(batch) => pending = batch,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        pending = quiet.map_or(Request::Wake, Request::Probe);
                    }
                }
            }
            Ok(())
        });
        {
            let mut last = Instant::now();
            let mut timeout = if features.push {
                CHECK_EARLY
            } else {
                UDP_CHECK
            };
            let mut udp_failed = udp.set_read_timeout(Some(timeout)).is_err();
            let mut health = Health::new(last);
            let mut reliable = false;
            let mut draining = None;
            while app.running() && !heartbeat.is_finished() && !owner.is_finished() {
                // Continue draining UDP during the first TLS round trip.
                // Bound dual reception even if Windows pauses on cutover.
                if udp_failed || draining.is_some_and(|at: Instant| at.elapsed() >= FAILOVER) {
                    draining = None;
                }
                if reliable && draining.is_none() {
                    match audio_rx.recv_timeout(Duration::from_millis(70)) {
                        Ok(batch) => {
                            batch.deliver(&session, &mut queue, &ring);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                    }
                } else if !udp_failed {
                    match udp.recv_from(&mut buf) {
                        Ok((size, from)) if from.ip() == ip => {
                            if let Some((seq, pcm)) = session.open(&mut buf[..size]) {
                                // Only an authenticated UDP packet proves this
                                // path is alive. TLS repairs must not reset it.
                                if let Some(last) = features.fec.last_data(seq) {
                                    health.observe(Instant::now(), last + 1);
                                }
                                queue.push(seq, pcm)
                            }
                        }
                        Err(e)
                            if !matches!(
                                e.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::Interrupted
                            ) =>
                        {
                            udp_failed = true;
                        }
                        _ => {}
                    }
                    if (features.push || reliable)
                        && let Ok(batch) = audio_rx.try_recv()
                        && batch.deliver(&session, &mut queue, &ring)
                    {
                        draining = None;
                    }
                }
                let now = Instant::now();
                queue.tick(now);
                if udp_failed && !features.live {
                    // Older PCs need a new socket and session.
                    break;
                }
                if features.live && !reliable {
                    if udp_failed
                        || health.stalled(now, sent.load(Acquire))
                        || (now.duration_since(last) >= Duration::from_millis(50)
                            && health.repeating(now, &queue))
                    {
                        // Latch until this session ends. Probing a broken UDP
                        // path periodically would reintroduce the stutter.
                        reliable = true;
                        draining = (!udp_failed).then_some(now);
                        switch.store(queue.cursor(), Release);
                        let _ = wake.try_send(Request::Wake);
                    } else if health.should_probe(now, features.push, queue.frontier()) {
                        let request = if features.push {
                            Request::Probe(queue.frontier())
                        } else {
                            Request::Wake
                        };
                        if wake.try_send(request).is_ok() {
                            health.probe = Some((now, queue.frontier()));
                        }
                    }
                }
                if retry_enabled && !reliable && queue.waiting() {
                    queue.request_missing(now, rtt.load(Relaxed), &wake);
                }
                if !reliable || draining.is_some() {
                    let desired = health.timeout(now, features.push, queue.waiting() || reliable);
                    if timeout != desired {
                        timeout = desired;
                        udp_failed = udp.set_read_timeout(Some(timeout)).is_err();
                    }
                }
                if now.duration_since(last) >= Duration::from_millis(50) {
                    app.set(|s| {
                        s.diagnostics = Some(Diagnostics {
                            reliable: reliable && draining.is_none(),
                            ..queue.diagnostics(retry_enabled)
                        });
                        s.received = queue.received;
                        s.lost = queue.lost;
                        s.recovered = queue.recovered;
                        s.buffer = ring.target.load(Relaxed);
                        s.peak = ring.peak.load(Relaxed);
                        s.mode = app.mode.load(Relaxed);
                    });
                    last = Instant::now();
                }
            }
        }
        drop(shutdown);
        drop(audio_rx);
        drop(wake);
        // An output failure must interrupt the TLS reader even on a silent PC.
        app.close_control();
        let _ = heartbeat.join();
        owner.join().unwrap()
    })
}

pub fn run<P: Output>(
    app: Arc<App>,
    mut peer: Peer,
    phone: &str,
    open: impl Fn(Arc<Ring>) -> Result<P> + Sync,
) {
    let mut established = false;
    let mut attempts = 0_u32;
    let mut outage = Instant::now();
    while app.running() {
        app.set(|s| {
            *s = State {
                ip: peer.ip.clone(),
                name: peer.name.clone(),
                message: if established {
                    "Восстанавливаем связь…"
                } else {
                    "Подключение…"
                }
                .into(),
                ..State::default()
            }
        });
        match join(&app, &mut peer, phone) {
            Ok((tls, udp, session, features)) => {
                established = true;
                attempts = 0;
                if stream(&app, tls, udp, session, features, &open).is_err() {
                    app.set(|s| {
                        s.message =
                            "Не удалось запустить звук. Проверьте аудиовыход телефона".into()
                    });
                    break;
                }
                outage = Instant::now();
            }
            Err(err) => {
                // Drop our cloned TCP handle before retrying. Otherwise the
                // PC can still be waiting for the old connection to close.
                app.close_control();
                let issue = err
                    .downcast_ref::<JoinIssue>()
                    .copied()
                    .unwrap_or(JoinIssue::Connect);
                // One short retry for an initial transport failure, never
                // repeat a pairing dialog, denial or certificate failure.
                if !app.running()
                    || !issue.retryable(established)
                    || (!established && attempts > 0)
                    || outage.elapsed() >= 120 * SECOND
                    || !app.status().code.is_empty()
                {
                    app.set(|s| s.message = issue.to_string());
                    break;
                }
                attempts += 1;
                if established
                    && attempts.is_multiple_of(2)
                    && let Ok(list) = discover()
                    && let Some(found) =
                        list.into_iter().find(|p| p.fingerprint == peer.fingerprint)
                {
                    peer = found;
                }
            }
        }
        app.set(|s| {
            s.connected = false;
            s.code.clear();
            s.peak = 0;
            if established {
                s.message = "Восстанавливаем связь…".into();
            }
        });
        // Most transient drops clear quickly. Keep the 1.5 s backoff for
        // a missing PC and remain responsive to the user's Stop action.
        let delay_ms = match (established, attempts) {
            (false, _) | (true, 0) => 200,
            (true, 1) => 500,
            (true, 2) => 1000,
            _ => 1500,
        };
        for _ in 0..delay_ms / 50 {
            if !app.running() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    app.set(|s| {
        s.connected = false;
        s.code.clear();
        s.peak = 0;
    });
    app.stop();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_unreachable_pc_from_pairing_failures() {
        assert_eq!(
            JoinIssue::connect(ErrorKind::ConnectionRefused),
            JoinIssue::Refused
        );
        assert_eq!(JoinIssue::connect(ErrorKind::TimedOut), JoinIssue::Timeout);
        assert_eq!(
            JoinIssue::connect(ErrorKind::NetworkUnreachable),
            JoinIssue::Unreachable
        );
        assert_ne!(JoinIssue::Tls.message(), JoinIssue::Timeout.message());
    }

    #[test]
    fn only_transport_errors_are_retried_before_pairing() {
        for issue in [
            JoinIssue::Timeout,
            JoinIssue::ServerHello,
            JoinIssue::Unreachable,
        ] {
            assert!(issue.retryable(false) && issue.retryable(true));
        }
        for issue in [
            JoinIssue::Certificate,
            JoinIssue::Denied,
            JoinIssue::Storage,
            JoinIssue::Permission,
            JoinIssue::Confirm,
        ] {
            assert!(!issue.retryable(false) && !issue.retryable(true));
        }
        assert!(!JoinIssue::Identity.retryable(false));
        assert!(JoinIssue::Identity.retryable(true));
    }

    #[test]
    fn repeated_dropouts_trigger_but_prior_loss_and_source_pauses_do_not() {
        let start = Instant::now();
        let mut health = Health::new(start);
        let mut q = Queue::new(Ring::new(App::new(PathBuf::new())));
        q.push_at(0, &[1; PCM], start);
        assert!(!health.repeating(start, &q));
        q.lost = 400;
        assert!(!health.repeating(start + SECOND, &q));
        for n in 2..12 {
            assert!(!health.repeating(start + n * SECOND, &q));
        }
        for n in 12..15 {
            q.lost += 1;
            assert_eq!(health.repeating(start + n * SECOND, &q), n == 14);
        }
        let mut quiet = Health::new(start);
        quiet.observe(start, q.frontier());
        assert!(!quiet.should_probe(start, false, 1));
        assert!(quiet.should_probe(start + UDP_CHECK, false, 1));
        quiet.probe = Some((start + UDP_CHECK, 1));
        assert!(!quiet.should_probe(start + 2 * SECOND, false, 1));
        assert!(!quiet.stalled(start + 2 * SECOND, q.frontier()));
        assert!(!quiet.stalled(start + UDP_CHECK, 50));
        assert!(quiet.stalled(start + 2 * UDP_CHECK, 50));
        quiet.observe(start + 2 * UDP_CHECK, 51);
        assert!(!quiet.stalled(start + 3 * UDP_CHECK, 51));
        assert!(quiet.should_probe(start + 3 * UDP_CHECK, false, 51));
    }

    #[test]
    fn early_repairs_do_not_hide_udp_outages_or_keep_polling_a_paused_source() {
        let start = Instant::now();
        let mut h = Health::new(start);
        h.observe(start, 60);
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!h.should_probe(at(10), true, 60));
        assert!(h.should_probe(at(17), true, 60));
        h.probe = Some((at(17), 60));
        assert!(!h.should_probe(at(25), true, 64));
        assert!(h.should_probe(at(28), true, 64));
        assert!(!h.should_probe(at(55), true, 60));
        h.observe(at(60), 57); // stale UDP, no clock reset
        assert!(h.stalled(at(80), 76));
        assert!(!h.stalled(at(800), 60));
        assert!(!h.should_probe(at(800), true, 60));
        assert_eq!(h.timeout(at(800), true, false), UDP_CHECK);
        h.observe(at(810), 77);
        assert!(!h.stalled(at(815), 78));
        assert_eq!(h.timeout(at(815), true, false), CHECK_EARLY);
    }

    #[test]
    fn intermittent_repair_does_not_trigger_a_switch_but_continuous_repair_does() {
        let start = Instant::now();
        let mut h = Health::new(start);
        let mut q = Queue::new(Ring::new(App::new(PathBuf::new())));
        for n in 1..=16 {
            q.after_request += 1;
            assert!(!h.repeating(start + Duration::from_millis(n * 500), &q));
        }
        for n in 1..=3 {
            q.after_request += MAX_RETRIES as u64;
            assert_eq!(
                h.repeating(start + Duration::from_millis(8000 + n * 100), &q),
                n == 3
            );
        }
    }

    #[test]
    fn handover_keeps_one_cursor_across_udp_and_tls_overlap() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let session = Session::new([2; 36]);
        let packet = |seq| session.seal(seq, &[seq as u8; PCM]).to_vec();
        for n in [0, 1, 3] {
            q.push(n, &[n as u8; PCM]);
        }
        let mut bad = packet(2);
        bad[15] ^= 1;
        assert!(!Batch::Stream([packet(1), bad].concat()).deliver(&session, &mut q, &ring));
        assert_eq!(q.cursor(), 2);
        assert!(!Batch::Repair(packet(2)).deliver(&session, &mut q, &ring));
        assert_eq!(q.cursor(), 4);
        q.push(4, &[4; PCM]);
        assert!(!Batch::Stream([packet(2), packet(3)].concat()).deliver(&session, &mut q, &ring));
        assert!(
            Batch::Stream([packet(4), packet(5), packet(6)].concat())
                .deliver(&session, &mut q, &ring)
        );
        assert_eq!((q.cursor(), q.received, q.recovered, q.lost), (7, 6, 1, 0));
        assert_eq!(ring.queued(), 7 * (PCM as u32 / 4));
    }

    #[test]
    fn rtt_tail_resists_one_spike_and_forgets_the_old_route() {
        let mut times = RetryTimes::default();
        for _ in 0..12 {
            assert_eq!(times.observe(4), (4, 4));
        }
        assert_eq!(times.observe(18), (9, 4));
        assert_eq!(times.observe(16), (8, 16));
        for _ in 0..12 {
            times.observe(80);
        }
        assert_eq!(times.observe(80), (80, 65));
        for _ in 0..12 {
            times.observe(5);
        }
        assert_eq!(times.observe(5), (5, 5));
    }

    #[test]
    fn tls_repair_is_unordered_and_never_skips_an_earlier_hole() {
        let ring = Ring::new(App::new(PathBuf::new()));
        let mut q = Queue::new(ring.clone());
        let session = Session::new([2; 36]);
        let packet = |seq| session.seal(seq, &[seq as u8; PCM]).to_vec();
        q.push(3, &[3; PCM]);
        Batch::Repair([packet(2), packet(0)].concat()).deliver(&session, &mut q, &ring);
        assert_eq!((q.cursor(), q.lost, q.after_request), (1, 0, 1));
        Batch::Repair([packet(0), packet(1), packet(2)].concat()).deliver(&session, &mut q, &ring);
        assert_eq!(
            (q.cursor(), q.lost, q.received, q.recovered, q.after_request),
            (4, 0, 1, 3, 3)
        );
        Batch::Stream([packet(6), packet(7)].concat()).deliver(&session, &mut q, &ring);
        assert_eq!((q.cursor(), q.lost, q.received, q.recovered), (8, 2, 3, 3));
    }
}
