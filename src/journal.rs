//! Bounded diagnostics. Never enqueue PCM, control messages, UI strings, paths,
//! credentials or raw errors. Only the worker touches the private history.
use super::*;
use std::sync::{
    Weak,
    atomic::{AtomicU32, AtomicU64},
    mpsc::{self, SyncSender},
};
use std::time::SystemTime;
mod report;
mod store;
#[cfg(test)]
mod tests;
use store::Store;

#[derive(Copy, Clone, Serialize, Deserialize, Debug, PartialEq)]
pub enum Platform {
    Android { api: u16 },
    Windows { build: u32 },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Hello {
    id: u64,
    api: u16,
}

// Optional, numeric additions to existing encrypted control frames. No new
// polling and no dependency on a response from the other side.
#[derive(Default, Clone, Copy, Serialize, Deserialize, Debug)]
pub(crate) struct Phone {
    queued_ms: u16,
    bluetooth: bool,
    pub(crate) retries: u32,
    focus: i8,
    focus_changes: u32,
    route_changes: u32,
    output_errors: u32,
    marks: u32,
}

#[derive(Default, Clone, Copy, Serialize, Deserialize, Debug)]
pub(crate) struct Pc {
    build: u32,
    packets: u64,
    capture_errors: u32,
    device_changes: u32,
    discontinuities: u32,
    send_errors: u32,
    slow_sends: u32,
    max_send_us: u32,
    tcp_backpressure: u32,
    marks: u32,
}

#[derive(Default)]
pub struct Capture {
    pub packets: AtomicU64,
    pub errors: AtomicU32,
    pub changes: AtomicU32,
    pub discontinuities: AtomicU32,
    pub send_errors: AtomicU32,
    pub slow_sends: AtomicU32,
    pub max_send_us: AtomicU32,
    pub backpressure: AtomicU32,
}

#[derive(Default)]
struct Link {
    phone: Option<Phone>,
    pc: Option<Pc>,
    peer_seen: Option<Instant>,
    last_sent: Option<Instant>,
    #[cfg(not(target_os = "android"))]
    enabled: bool,
}

#[derive(Default)]
pub struct Trace {
    pub journal: Option<Arc<Journal>>,
    id: AtomicU64,
    marks: AtomicU32,
    link: Mutex<Link>,
    pub capture: Capture,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
    Stopped,
    ConnectError(client::JoinIssue),
    ControlError,
    Sample,
    Problem,
    TcpSwitch,
    BufferChange,
    PlayoutGap,
    Focus(i32),
    Bluetooth,
    LocalOutput,
    DeviceChange,
    OutputStalled,
    OutputError,
    OutputDisconnected,
    CaptureError,
    CaptureChange,
    Discontinuity,
}

// A deliberately separate type from State. Adding a UI field cannot disclose
// a pairing code, address, device name or free-form error on export.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Sample {
    connected: bool,
    mode: u8,
    received: u64,
    lost: u64,
    recovered: u64,
    target_ms: u32,
    rtt_ms: u32,
    diagnostics: Option<Diagnostics>,
    phone: Option<Phone>,
    pc: Option<Pc>,
    peer_age_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Row {
    utc_ms: u64,
    active_ms: u64,
    session: String,
    session_ms: u64,
    event: Event,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample: Option<Sample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<Device>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Device {
    platform: Platform,
    version: String,
    android_api: Option<u16>,
    model: String,
}

fn model_name(model: &str) -> String {
    // This is Build.MODEL, never the user's Bluetooth or computer name.
    if model.len() <= 40
        && model
            .chars()
            .all(|c| c.is_alphanumeric() || " -_".contains(c))
    {
        model.to_owned()
    } else {
        String::new()
    }
}

fn utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl App {
    pub fn logged(dir: PathBuf, journal: Arc<Journal>) -> Arc<Self> {
        let mut app = App::new(dir);
        Arc::get_mut(&mut app).unwrap().trace.journal = Some(journal);
        app
    }

    pub(crate) fn begin_trace(
        self: &Arc<Self>,
        model: &str,
        hello: Option<Hello>,
        reconnect: bool,
    ) {
        let t = &self.trace;
        let Some(j) = &t.journal else { return };
        let id = hello.map(|h| h.id).filter(|&n| n != 0).unwrap_or_else(|| {
            random()
                .map(|b| u64::from_le_bytes(b[..8].try_into().unwrap()))
                .unwrap_or_else(|_| utc_ms())
                .max(1)
        });
        let api = match j.platform {
            Platform::Android { api } => Some(api),
            Platform::Windows { .. } => hello.map(|h| h.api),
        };
        t.id.store(id, Release);
        t.marks.store(0, Relaxed);
        let c = &t.capture;
        c.packets.store(0, Relaxed);
        for counter in [
            &c.errors,
            &c.changes,
            &c.discontinuities,
            &c.send_errors,
            &c.slow_sends,
            &c.max_send_us,
            &c.backpressure,
        ] {
            counter.store(0, Relaxed);
        }
        *t.link.lock().unwrap() = Link {
            #[cfg(not(target_os = "android"))]
            enabled: hello.is_some(),
            phone: matches!(j.platform, Platform::Android { .. }).then(Phone::default),
            ..Link::default()
        };
        j.submit(Message::Begin(
            SessionLog {
                id,
                app: Arc::downgrade(self),
                start: Instant::now(),
                device: Device {
                    platform: j.platform,
                    version: env!("CARGO_PKG_VERSION").into(),
                    android_api: api,
                    model: model_name(model),
                },
            },
            reconnect,
        ));
    }

    fn snapshot(&self) -> Sample {
        let s = self.status();
        let l = self.trace.link.lock().unwrap();
        Sample {
            connected: s.connected,
            mode: s.mode,
            received: s.received,
            lost: s.lost,
            recovered: s.recovered,
            target_ms: s.buffer,
            rtt_ms: s.rtt,
            diagnostics: s.diagnostics,
            phone: l.phone,
            pc: self.trace.pc().or(l.pc),
            peer_age_ms: l.peer_seen.map(|t| t.elapsed().as_millis() as u64),
        }
    }

    pub(crate) fn finish_trace(&self, event: Event) {
        if let Some(j) = &self.trace.journal {
            let id = self.trace.id.swap(0, AcqRel);
            if id != 0 {
                j.submit(Message::End(id, event, self.snapshot()));
            }
        }
    }
}

impl Trace {
    pub fn event(&self, event: Event) {
        if let Some(j) = &self.journal {
            let id = self.id.load(Acquire);
            if id != 0 {
                j.submit(Message::Event(id, event, utc_ms(), Instant::now()));
            }
        }
    }
    pub(crate) fn hello(&self) -> Option<Hello> {
        match self.journal.as_ref()?.platform {
            Platform::Android { api } => Some(Hello {
                id: self.id.load(Acquire),
                api,
            }),
            _ => None,
        }
    }

    fn pc(&self) -> Option<Pc> {
        let Platform::Windows { build } = self.journal.as_ref()?.platform else {
            return None;
        };
        let c = &self.capture;
        Some(Pc {
            build,
            packets: c.packets.load(Relaxed),
            capture_errors: c.errors.load(Relaxed),
            device_changes: c.changes.load(Relaxed),
            discontinuities: c.discontinuities.load(Relaxed),
            send_errors: c.send_errors.load(Relaxed),
            slow_sends: c.slow_sends.load(Relaxed),
            max_send_us: c.max_send_us.load(Relaxed),
            tcp_backpressure: c.backpressure.load(Relaxed),
            marks: self.marks.load(Relaxed),
        })
    }
    pub(crate) fn phone_update(&self, update: impl FnOnce(&mut Phone)) {
        if self.journal.is_some()
            && let Some(p) = &mut self.link.lock().unwrap().phone
        {
            update(p);
        }
    }
    pub(crate) fn playback(&self, queued: u32, bluetooth: bool) {
        self.phone_update(|p| {
            p.queued_ms = (queued / 48).min(u16::MAX.into()) as u16;
            p.bluetooth = bluetooth;
        });
    }
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn focus(&self, change: i32) {
        self.phone_update(|p| {
            p.focus = change as i8;
            p.focus_changes = p.focus_changes.saturating_add(1);
        });
        self.event(Event::Focus(change));
    }
    pub(crate) fn output_error(&self, event: Event) {
        self.phone_update(|p| p.output_errors = p.output_errors.saturating_add(1));
        self.event(event);
    }
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn route(&self, bluetooth: bool) {
        self.phone_update(|p| {
            p.bluetooth = bluetooth;
            p.route_changes = p.route_changes.saturating_add(1);
        });
        self.event(if bluetooth {
            Event::Bluetooth
        } else {
            Event::LocalOutput
        });
    }
    fn due(link: &mut Link) -> bool {
        if link.last_sent.is_some_and(|t| t.elapsed() < SECOND) {
            return false;
        }
        link.last_sent = Some(Instant::now());
        true
    }
    pub(crate) fn phone_report(&self) -> Option<Phone> {
        self.journal.as_ref()?;
        let mut l = self.link.lock().unwrap();
        if Self::due(&mut l) { l.phone } else { None }
    }
    #[cfg(not(target_os = "android"))]
    pub(crate) fn pc_report(&self) -> Option<Pc> {
        self.journal.as_ref()?;
        let mut l = self.link.lock().unwrap();
        if l.enabled && Self::due(&mut l) {
            self.pc()
        } else {
            None
        }
    }
    #[cfg(not(target_os = "android"))]
    pub(crate) fn receive_phone(&self, p: Option<Phone>) {
        if let Some(p) = p {
            let mut l = self.link.lock().unwrap();
            l.phone = Some(p);
            l.peer_seen = Some(Instant::now());
        }
    }
    pub(crate) fn receive_pc(&self, pc: Option<Pc>) {
        if let Some(pc) = pc {
            let mut l = self.link.lock().unwrap();
            l.pc = Some(pc);
            l.peer_seen = Some(Instant::now());
        }
    }
}

struct SessionLog {
    id: u64,
    app: Weak<App>,
    start: Instant,
    device: Device,
}

type Answer<T> = mpsc::Sender<Result<T>>;
enum Message {
    Begin(SessionLog, bool),
    Event(u64, Event, u64, Instant),
    End(u64, Event, Sample),
    Mark(Answer<()>),
    Clear(Answer<()>),
    Read(Answer<Vec<Row>>),
}

pub struct Journal {
    platform: Platform,
    tx: SyncSender<Message>,
    skipped: Arc<AtomicU32>,
}
impl Journal {
    pub fn open(folder: &Path, platform: Platform) -> Arc<Self> {
        let (tx, rx) = mpsc::sync_channel(256);
        let dir = folder.join("journal-v1");
        let skipped = Arc::<AtomicU32>::default();
        let errors = skipped.clone();
        // Failure to start the writer must never prevent streaming.
        let _ = thread::Builder::new()
            .name("AudioSwap journal".into())
            .spawn(move || worker(dir, rx, errors));
        Arc::new(Self {
            platform,
            tx,
            skipped,
        })
    }
    fn submit(&self, msg: Message) {
        if self.tx.try_send(msg).is_err() {
            self.skipped.fetch_add(1, Relaxed);
        }
    }
    // Only UI background jobs wait for a durable marker or a consistent export.
    fn ask<T>(&self, f: impl FnOnce(Answer<T>) -> Message) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .try_send(f(tx))
            .map_err(|_| anyhow::anyhow!("Журнал занят"))?;
        rx.recv()
            .map_err(|_| anyhow::anyhow!("Журнал недоступен"))?
    }
    pub fn mark(&self) -> Result<()> {
        self.ask(Message::Mark)
    }
    pub fn clear(&self) -> Result<()> {
        self.ask(Message::Clear)
    }
    pub fn filename() -> String {
        report::filename()
    }
    pub fn export(&self, path: &Path) -> Result<()> {
        let rows = self.ask(Message::Read)?;
        report::write(path, &rows, self.skipped.load(Relaxed))
    }
}

fn worker(dir: PathBuf, rx: mpsc::Receiver<Message>, skipped: Arc<AtomicU32>) {
    let mut store = Store::new(dir);
    let mut current: Option<SessionLog> = None;
    let mut deadline = Instant::now() + SECOND;
    loop {
        let now = Instant::now();
        if now >= deadline {
            deadline = now + SECOND;
            if let Some(s) = &current
                && let Some(app) = s.app.upgrade().filter(|a| a.trace.id.load(Acquire) == s.id)
                && store
                    .append(Some(s), Event::Sample, Some(app.snapshot()), utc_ms(), now)
                    .is_err()
            {
                skipped.fetch_add(1, Relaxed);
            }
            // The final snapshot may already be queued after the app
            // reset its session identifier. Consume End before dropping it.
        }
        let msg = if current.is_some() {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        } else if let Ok(m) = rx.recv() {
            m
        } else {
            break;
        };
        let result = match msg {
            Message::Begin(s, reconnect) => {
                deadline = Instant::now() + SECOND;
                current = Some(s);
                store.append(
                    current.as_ref(),
                    if reconnect {
                        Event::Reconnecting
                    } else {
                        Event::Connecting
                    },
                    None,
                    utc_ms(),
                    Instant::now(),
                )
            }
            Message::Event(id, e, utc, at) if current.as_ref().is_some_and(|s| s.id == id) => {
                let sample = if matches!(
                    e,
                    Event::PlayoutGap | Event::BufferChange | Event::Connected | Event::TcpSwitch
                ) {
                    current
                        .as_ref()
                        .and_then(|s| s.app.upgrade())
                        .filter(|a| a.trace.id.load(Acquire) == id)
                        .map(|a| a.snapshot())
                } else {
                    None
                };
                store.append(current.as_ref(), e, sample, utc, at)
            }
            Message::End(id, e, sample) if current.as_ref().is_some_and(|s| s.id == id) => store
                .append(
                    current.take().as_ref(),
                    e,
                    Some(sample),
                    utc_ms(),
                    Instant::now(),
                ),
            Message::Mark(answer) => {
                let app = current.as_ref().and_then(|s| s.app.upgrade());
                if let Some(a) = &app {
                    a.trace.marks.fetch_add(1, Relaxed);
                    a.trace
                        .phone_update(|p| p.marks = p.marks.saturating_add(1));
                }
                let _ = answer.send(store.append(
                    current.as_ref(),
                    Event::Problem,
                    app.map(|a| a.snapshot()),
                    utc_ms(),
                    Instant::now(),
                ));
                continue;
            }
            Message::Clear(answer) => {
                let r = store.clear();
                if r.is_ok() {
                    skipped.store(0, Relaxed);
                }
                let _ = answer.send(r);
                continue;
            }
            Message::Read(answer) => {
                let _ = answer.send(store.read());
                continue;
            }
            _ => continue,
        };
        if result.is_err() {
            skipped.fetch_add(1, Relaxed);
        }
    }
}
