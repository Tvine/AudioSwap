use super::*;
use crate::{
    audio::{Queue, Renderer, Ring},
    server::{Sender, Server},
    tests::{NETWORK, wait},
};

const PHONE: Platform = Platform::Android { api: 34 };
const PC: Platform = Platform::Windows { build: 19045 };

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(hex::encode(random().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unzip(path: &Path) -> (String, String, String) {
    let mut archive = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    assert_eq!(archive.len(), 3);
    let mut text = |name: &str| {
        let mut content = String::new();
        archive
            .by_name(name)
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        content
    };
    (
        text("summary.txt"),
        text("timeline.txt"),
        text("diagnostics.jsonl"),
    )
}

#[test]
fn private_offline_report_survives_restart_and_counts_only_deltas() {
    let root = Temp::new();
    let path = root.0.join(Journal::filename());
    let j = Journal::open(&root.0, PHONE);
    let app = App::logged(root.0.clone(), j.clone());
    app.begin_trace("SM-S711B", None, false);
    app.set(|s| {
        s.name = "private-device".into();
        s.ip = "192.168.0.14".into();
        s.code = "secret-code".into();
        s.source = "private-headphones".into();
        s.message = "secret-error".into();
        s.connected = true;
        s.lost = 5;
        s.recovered = 14;
        s.diagnostics = Some(Diagnostics {
            after_request: 3,
            underruns: 2,
            xruns: 1,
            ..Diagnostics::default()
        });
    });
    app.trace.focus(-3);
    app.trace.route(true);
    app.trace.playback(480, true);
    app.trace.event(Event::TcpSwitch);
    app.trace.receive_pc(Some(Pc {
        capture_errors: 1,
        tcp_backpressure: 50,
        ..Pc::default()
    }));
    j.mark().unwrap();
    app.trace.output_error(Event::OutputDisconnected);
    app.trace.route(false);
    j.mark().unwrap();
    app.finish_trace(Event::Stopped);
    assert_eq!(
        j.ask(Message::Read).unwrap().last().unwrap().event,
        Event::Stopped
    );
    drop(app);
    drop(j);
    let offline = Journal::open(&root.0, PHONE);
    offline.export(&path).unwrap();
    let (summary, timeline, json) = unzip(&path);
    for secret in [
        "private-device",
        "secret-code",
        "192.168.0.14",
        "private-headphones",
        "secret-error",
    ] {
        assert!(
            ![&summary, &timeline, &json]
                .iter()
                .any(|s| s.contains(secret))
        );
    }
    assert_eq!(model_name("192.168.0.14"), "");
    assert!(summary.contains("FEC 11, после запроса 3, осталось пропусков 5"));
    assert!(summary.contains("Опустошений 2"));
    assert!(summary.contains("Ошибок захвата 1"));
    assert!(summary.contains("Задержка или ошибка отправки"));
    assert!(timeline.contains("приглушение"));
    assert!(timeline.contains("через Bluetooth") && timeline.contains("без Bluetooth"));
    assert!(timeline.contains("очередь 10 мс"));
    let rows: Vec<Row> = json
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.iter().filter(|r| r.event == Event::Problem).count(), 2);
    assert_eq!(
        rows.last()
            .unwrap()
            .sample
            .as_ref()
            .unwrap()
            .phone
            .unwrap()
            .output_errors,
        1
    );
    offline.clear().unwrap();
    assert!(offline.ask(Message::Read).unwrap().is_empty());
    assert!(
        Journal::open(&root.0, PHONE)
            .ask(Message::Read)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn active_time_rotation_size_limit_crash_and_unrelated_files() {
    let dir = Temp::new();
    let mut store = Store::new(dir.0.clone());
    let app = App::new(dir.0.clone());
    let start = Instant::now();
    let session = SessionLog {
        id: 1,
        start,
        app: Arc::downgrade(&app),
        device: Device {
            platform: PHONE,
            version: "test".into(),
            android_api: Some(34),
            model: "SM".into(),
        },
    };
    for second in 0..=1825_u32 {
        store
            .append(
                Some(&session),
                Event::Sample,
                Some(app.snapshot()),
                10000 - u64::from(second),
                start + second * SECOND,
            )
            .unwrap();
    }
    let rows = Store::new(dir.0.clone()).read().unwrap();
    assert_eq!(rows.len(), 1800);
    assert_eq!(rows[0].active_ms, 26000);
    let last = dir.0.join(format!("{:016}.jsonl", 1825 / 30));
    fs::OpenOptions::new()
        .append(true)
        .open(last)
        .unwrap()
        .write_all(b"{\"unfinished")
        .unwrap();
    let mut restarted = Store::new(dir.0.clone());
    restarted
        .append(None, Event::Problem, None, 0, start + 9000 * SECOND)
        .unwrap();
    let rows = restarted.read().unwrap();
    assert!(rows.len() > 1700 && rows.last().unwrap().event == Event::Problem);
    let other = dir.0.join("identity.json");
    fs::write(&other, b"keep").unwrap();
    let large = dir.0.join("0000000000000000.jsonl");
    fs::File::create(large)
        .unwrap()
        .set_len(10_000_000)
        .unwrap();
    let mut store = Store::new(dir.0.clone());
    store.append(None, Event::Problem, None, 0, start).unwrap();
    let bytes = fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum::<u64>();
    assert!(bytes <= 10_000_004);
    store.clear().unwrap();
    assert_eq!(fs::read(other).unwrap(), b"keep");
}

#[cfg(target_os = "linux")]
#[test]
fn full_storage_reports_failure_and_writer_recovers() {
    let root = Temp::new();
    let log = Journal::open(&root.0, PHONE);
    let dir = root.0.join("journal-v1");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("0000000000000000.jsonl");
    std::os::unix::fs::symlink("/dev/full", &path).unwrap();
    assert!(log.mark().is_err());
    fs::remove_file(path).unwrap();
    log.mark().unwrap();
    assert_eq!(log.ask(Message::Read).unwrap().len(), 1);
    assert!(log.export(&root.0.join("missing/report.zip")).is_err());
    assert_eq!(log.ask(Message::Read).unwrap().len(), 1);
}

#[test]
fn control_frames_fit_and_legacy_streams_still_decode() {
    for raw in [
        r#"{"Live":{"next":0,"count":0}}"#,
        r#"{"Flow":{"next":1,"count":1,"ack":true}}"#,
    ] {
        let r: Reply = serde_json::from_str(raw).unwrap();
        assert_eq!(serde_json::to_string(&r).unwrap(), raw);
    }
    let stat = Stats {
        mode: AUTO,
        received: u64::MAX,
        lost: u64::MAX,
        recovered: u64::MAX,
        buffer: u32::MAX,
        rtt: u32::MAX,
        diagnostics: Some(Diagnostics {
            jitter: u32::MAX,
            after_request: u64::MAX,
            overflows: u64::MAX,
            underruns: u32::MAX,
            xruns: u32::MAX,
            retry_enabled: false,
            reliable: false,
        }),
        live_from: Some(u64::MAX),
        wait_from: Some(u64::MAX),
        retry: vec![u64::MAX; MAX_RETRIES],
        phone: Some(Phone {
            queued_ms: u16::MAX,
            bluetooth: false,
            retries: u32::MAX,
            focus: i8::MIN,
            focus_changes: u32::MAX,
            route_changes: u32::MAX,
            output_errors: u32::MAX,
            marks: u32::MAX,
        }),
    };
    let mut bytes = vec![];
    send(&mut bytes, &stat).unwrap();
    assert!(bytes.len() <= 1026);
    assert_eq!(
        receive::<Stats>(&mut bytes.as_slice())
            .unwrap()
            .phone
            .unwrap()
            .marks,
        u32::MAX
    );
}

#[test]
fn connected_peers_log_both_sides_and_share_only_a_fresh_session_id() {
    fn tone(mut s: Sender) {
        while s.running() {
            s.send(&[5; PCM]).unwrap();
            thread::sleep(Duration::from_millis(5));
        }
    }
    let _guard = NETWORK.lock().unwrap();
    let root = Temp::new();
    let make = |sub: &str, kind: Platform| {
        let dir = root.0.join(sub);
        App::logged(dir.clone(), Journal::open(&dir, kind))
    };
    let pc = make("pc", PC);
    let phone = make("phone", PHONE);
    let srv = Server::new(pc.clone(), "private").unwrap();
    let host = thread::spawn(move || srv.run(tone).unwrap());
    wait(|| pc.status().listening);
    let rx = phone.clone();
    let client = thread::spawn(move || {
        client::run(
            rx,
            Peer {
                ip: "127.0.0.1".into(),
                ..Peer::default()
            },
            "SM-S711B",
            Ok,
        )
    });
    wait(|| !pc.status().code.is_empty());
    pc.answer.store(1, Release);
    wait(|| phone.status().connected);
    phone.trace.focus(-3);
    phone.trace.route(true);
    pc.trace.capture.backpressure.fetch_add(3, Relaxed);
    wait(|| {
        phone
            .snapshot()
            .pc
            .is_some_and(|c| c.tcp_backpressure == 3 && c.packets > 0)
            && pc.snapshot().phone.is_some_and(|p| p.focus_changes > 0)
    });
    wait(|| {
        phone
            .trace
            .journal
            .as_ref()
            .unwrap()
            .ask(Message::Read)
            .unwrap()
            .iter()
            .any(|r| r.event == Event::Sample)
    });
    phone.stop();
    client.join().unwrap();
    pc.stop();
    host.join().unwrap();
    let mut sessions = vec![];
    for a in [&phone, &pc] {
        let zip = a.dir.join(Journal::filename());
        a.trace.journal.as_ref().unwrap().export(&zip).unwrap();
        let json = unzip(&zip).2;
        let rows: Vec<Row> = json
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(rows.iter().any(|r| {
            r.sample
                .as_ref()
                .is_some_and(|s| s.phone.is_some() && s.pc.is_some() && s.peer_age_ms.is_some())
        }));
        sessions.push(rows.last().unwrap().session.clone());
        assert!(!json.contains("127.0.0.1") && !json.contains("private"));
    }
    assert_eq!(sessions[0], sessions[1]);
    phone.begin_trace("SM-S711B", None, true);
    assert_ne!(
        format!("{:016x}", phone.trace.hello().unwrap().id),
        sessions[0]
    );
    phone.finish_trace(Event::Stopped);
    phone.trace.journal.as_ref().unwrap().clear().unwrap();
}

#[test]
fn identical_playout_during_logging_export_and_bluetooth_changes() {
    fn trial(log: Option<Arc<Journal>>) -> (Vec<i16>, u64, u32) {
        let app = match &log {
            None => App::new(PathBuf::new()),
            Some(j) => App::logged(PathBuf::new(), j.clone()),
        };
        app.begin_trace("SM", None, false);
        let ring = Ring::new(app.clone());
        let mut q = Queue::new(ring.clone());
        let mut render = Renderer::default();
        let start = Instant::now();
        let mut samples = vec![];
        let mut out = [0; 480];
        let dir = Temp::new();
        let zip = dir.0.join("report.zip");
        let export = log.map(|j| {
            thread::spawn(move || {
                for _ in 0..4 {
                    j.mark().unwrap();
                    j.export(&zip).unwrap();
                    unzip(&zip);
                }
            })
        });
        for i in 0..4000 {
            let t = start + Duration::from_millis(i * 5);
            if i % 1000 == 0 {
                let bt = i % 2000 == 0;
                ring.bluetooth.store(bt, Relaxed);
                app.trace.route(bt);
            }
            if i % 100 != 25 {
                q.push_at(i, &[17; PCM], t);
            }
            q.tick(t);
            if i % 10 == 0 {
                app.trace
                    .playback(ring.queued(), ring.bluetooth.load(Relaxed));
                app.set(|s| {
                    s.lost = q.lost;
                    s.diagnostics = Some(q.diagnostics(true));
                });
            }
            render.render_at(&ring, &mut out, t);
            samples.extend(out);
        }
        if let Some(e) = export {
            e.join().unwrap();
        }
        app.finish_trace(Event::Stopped);
        (samples, q.lost, q.diagnostics(true).underruns)
    }
    let root = Temp::new();
    let off = trial(None);
    let j = Journal::open(&root.0, PHONE);
    let on = trial(Some(j.clone()));
    assert_eq!((off.1, off.2), (on.1, on.2));
    assert!(off.0 == on.0);
    assert!(!on.0.iter().all(|&s| s == 0));
    j.clear().unwrap();
}
