use super::*;
use anyhow::Context;
use audio::{Queue, Ring};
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
    udp.set_read_timeout(Some(Duration::from_millis(70)))?;
    send(
        &mut tls,
        &Join {
            phone: clean(phone),
            token: token.clone(),
            port: udp.local_addr()?.port(),
            xor_pairs: true,
            retry_v1: true,
            live_v1: true,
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
    let live = matches!(reply, Reply::ReadyLive);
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
        },
    ))
}

pub trait Output {
    fn poll(&mut self, _now: Instant) {}
}
impl Output for Arc<Ring> {}

// Sample actual uncorrected loss and short playout interruptions, not the
// cumulative loss percentage. An isolated burst should not switch transports.
struct Health {
    last_bad: [Option<Instant>; 3],
    previous: (u64, u32),
    frontier: u64,
    progress: Instant,
}
impl Health {
    fn new(now: Instant) -> Self {
        Self {
            last_bad: [None; 3],
            previous: (0, 0),
            frontier: 0,
            progress: now,
        }
    }
    fn failing(&mut self, now: Instant, q: &Queue, sent: u64) -> bool {
        let frontier = q.frontier();
        if frontier != self.frontier {
            self.frontier = frontier;
            self.progress = now;
        }
        // A stopped Windows source has no new sequence numbers. Require proof
        // of transmission over TLS before treating silence as a UDP outage.
        if sent.saturating_sub(frontier) >= 4
            && now.duration_since(self.progress) >= Duration::from_millis(220)
        {
            return true;
        }
        let current = (q.lost, q.diagnostics(true).underruns);
        if current == self.previous {
            return false;
        }
        self.previous = current;
        self.last_bad.rotate_left(1);
        self.last_bad[2] = Some(now);
        self.last_bad[0].is_some_and(|start| now.duration_since(start) <= 4 * SECOND)
    }
}

fn stream<P: Output>(
    app: &Arc<App>,
    mut tls: Control,
    udp: UdpSocket,
    session: Session,
    features: Features,
    open: &impl Fn(Arc<Ring>) -> Result<P>,
) -> Result<()> {
    let ip = tls.sock.peer_addr()?.ip();
    let retry_enabled = features.retry;
    let ring = Ring::new(app.clone());
    let mut player = Some(open(ring.clone())?);
    let mut queue = Queue::new(ring.clone());
    let mut buf = [0; PACKET + 1];
    let rtt = std::sync::atomic::AtomicU32::new(8);
    let (wake, requests) = std::sync::mpsc::sync_channel::<audio::RetryBatch>(2);
    let switch = AtomicU64::new(u64::MAX);
    let sent = AtomicU64::new(0);
    // Capacity one prevents a slow receiver from accumulating stale batches.
    let (batches, audio_rx) = std::sync::mpsc::sync_channel(1);
    thread::scope(|scope| {
        let request = &switch;
        let produced = &sent;
        let ping = &rtt;
        let feedback = &ring;
        // A retry wakes the control thread immediately. No TCP operation is
        // ever performed on the UDP receiver or the audio callback thread.
        let heartbeat = scope.spawn(move || -> Result<()> {
            let mut pending = Vec::new();
            let mut live_from = None;
            let mut last_audio = Instant::now();
            while app.running() {
                let stat = app.status();
                let mode = app.mode.load(Relaxed);
                let start = Instant::now();
                let from = request.load(Acquire);
                if live_from.is_none() && from != u64::MAX {
                    live_from = Some(from);
                }
                if live_from.is_some() {
                    pending.clear();
                }
                let retry = pending
                    .drain(..)
                    .filter_map(|(id, deadline)| (deadline > start).then_some(id))
                    .inspect(|&id| feedback.mark_requested(id))
                    .collect();
                send(
                    &mut tls,
                    &Stats {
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
                    },
                )?;
                match receive::<Reply>(&mut tls)? {
                    Reply::Pong if !features.live => (),
                    Reply::Live { next, count } if features.live => {
                        let count = usize::from(count);
                        ensure!(count <= MAX_LIVE && next >= count as u64);
                        produced.store(next, Release);
                        if let Some(from) = live_from {
                            ensure!(next - count as u64 >= from);
                            if count > 0 {
                                let mut bytes = vec![0; PACKET * count];
                                tls.read_exact(&mut bytes)?;
                                last_audio = Instant::now();
                                if batches.send(bytes).is_err() {
                                    break;
                                }
                            }
                            live_from = Some(next);
                        } else {
                            ensure!(count == 0);
                        }
                    }
                    _ => bail!("Неверный ответ ПК"),
                }
                let ms = start.elapsed().as_micros().div_ceil(1000) as u32;
                ping.store(ms, Relaxed);
                app.set(|s| s.rtt = ms);
                // Keep one request in flight. Back off by the time already
                // spent in I/O so a slow link cannot build a request backlog.
                let timeout = if live_from.is_some() {
                    let cadence = if last_audio.elapsed() < SECOND { 8 } else { 20 };
                    Duration::from_millis(cadence).saturating_sub(start.elapsed())
                } else {
                    Duration::from_millis(if features.live { 400 } else { 800 })
                };
                match requests.recv_timeout(timeout) {
                    Ok(batch) => pending = batch,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                }
            }
            Ok(())
        });
        let result = (|| -> Result<()> {
            let mut last = Instant::now();
            let mut opened = Instant::now();
            let mut next_open = opened;
            let mut reopen = 0;
            let mut waiting = false;
            let mut health = Health::new(last);
            let mut reliable = false;
            while app.running() && !heartbeat.is_finished() {
                if reliable {
                    match audio_rx.recv_timeout(Duration::from_millis(70)) {
                        Ok(mut bytes) => {
                            let now = Instant::now();
                            for (i, packet) in
                                bytes.as_chunks_mut::<PACKET>().0.iter_mut().enumerate()
                            {
                                if let Some((seq, pcm)) = session.open(packet) {
                                    if i == 0 {
                                        queue.resume_at(seq, now);
                                    }
                                    queue.push_at(seq, pcm, now);
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                    }
                } else {
                    match udp.recv_from(&mut buf) {
                        Ok((size, from)) if from.ip() == ip => {
                            if let Some((seq, pcm)) = session.open(&mut buf[..size]) {
                                queue.push(seq, pcm)
                            }
                        }
                        Err(e)
                            if !matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            return Err(e.into());
                        }
                        _ => {}
                    }
                }
                let now = Instant::now();
                queue.tick(now);
                if retry_enabled && !reliable && queue.waiting() {
                    queue.request_missing(now, rtt.load(Relaxed), &wake);
                }
                if !reliable && waiting != queue.waiting() {
                    waiting = queue.waiting();
                    udp.set_read_timeout(Some(Duration::from_millis(if waiting {
                        1
                    } else {
                        70
                    })))?;
                }
                if last.elapsed() >= Duration::from_millis(50) {
                    if let Some(output) = player.as_mut()
                        && !ring.disconnected.load(Acquire)
                    {
                        output.poll(now);
                    }
                    if ring.disconnected.swap(false, AcqRel) {
                        drop(player.take());
                        if opened.elapsed() >= 5 * SECOND {
                            reopen = 0;
                        }
                        next_open = now;
                    }
                    if player.is_none() && now >= next_open {
                        // A route may be temporarily unavailable while Android
                        // switches devices. Keep draining UDP during the change.
                        queue.reset_output();
                        reopen += 1;
                        ensure!(reopen <= 12, "Ошибка аудиовыхода");
                        opened = now;
                        player = open(ring.clone()).ok();
                        next_open = now + Duration::from_millis(150);
                    }
                    if features.live && !reliable && health.failing(now, &queue, sent.load(Acquire))
                    {
                        // Latch until this session ends. Probing a broken UDP
                        // path periodically would reintroduce the stutter.
                        reliable = true;
                        switch.store(queue.cursor(), Release);
                        let _ = wake.try_send(Vec::new());
                    }
                    app.set(|s| {
                        s.diagnostics = Some(Diagnostics {
                            reliable,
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
            Ok(())
        })();
        drop(audio_rx);
        drop(wake);
        let _ = heartbeat.join();
        result
    })
}

pub fn run<P: Output>(
    app: Arc<App>,
    mut peer: Peer,
    phone: &str,
    open: impl Fn(Arc<Ring>) -> Result<P>,
) {
    let mut retry = false;
    let mut attempts = 0;
    let mut outage = Instant::now();
    while app.running() {
        app.set(|s| {
            *s = State {
                ip: peer.ip.clone(),
                name: peer.name.clone(),
                message: if retry {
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
                retry = true;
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
                let issue = err
                    .downcast_ref::<JoinIssue>()
                    .copied()
                    .unwrap_or(JoinIssue::Connect);
                if !retry
                    || outage.elapsed() >= 120 * SECOND
                    || !app.status().code.is_empty()
                    || issue == JoinIssue::Denied
                {
                    app.set(|s| s.message = issue.to_string());
                    break;
                }
                attempts += 1;
                if attempts % 2 == 0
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
            s.message = "Восстанавливаем связь…".into()
        });
        for _ in 0..15 {
            if !app.running() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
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
    fn repeated_dropouts_trigger_but_prior_loss_and_source_pauses_do_not() {
        let start = Instant::now();
        let mut health = Health::new(start);
        let mut q = Queue::new(Ring::new(App::new(PathBuf::new())));
        q.push_at(0, &[1; PCM], start);
        assert!(!health.failing(start, &q, 1));
        q.lost = 400;
        assert!(!health.failing(start + SECOND, &q, 1));
        for n in 2..12 {
            assert!(!health.failing(start + n * SECOND, &q, 1));
        }
        for n in 12..15 {
            q.lost += 1;
            assert_eq!(health.failing(start + n * SECOND, &q, 1), n == 14);
        }
        let mut quiet = Health::new(start);
        assert!(!quiet.failing(start, &q, 1));
        assert!(!quiet.failing(start + Duration::from_millis(100), &q, 50));
        assert!(quiet.failing(start + Duration::from_millis(250), &q, 50));
    }
}
