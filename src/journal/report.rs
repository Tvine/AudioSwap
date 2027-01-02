use super::*;
use std::fmt::Write as _;
use time::OffsetDateTime;
use zip::{ZipWriter, write::SimpleFileOptions};

pub(super) fn filename() -> String {
    let t = OffsetDateTime::now_utc();
    format!(
        "AudioSwap-Report-{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.zip",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn stamp(ms: u64) -> String {
    let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    )
}

fn label(e: Event) -> &'static str {
    match e {
        Event::Connecting => "Соединение",
        Event::Connected => "В эфире",
        Event::Reconnecting => "Переподключение",
        Event::Disconnected => "Соединение завершено",
        Event::Stopped => "Остановка",
        Event::ConnectError(_) => "Ошибка подключения",
        Event::ControlError => "Обмен с другим устройством прервался",
        Event::Sample => "Снимок",
        Event::Problem => "★ Отметка пользователя",
        Event::TcpSwitch => "Переход на TCP",
        Event::BufferChange => "Изменилась цель буфера",
        Event::PlayoutGap => "Изменились счётчики пропусков",
        Event::Focus(1) => "Аудиофокус получен",
        Event::Focus(-3) => "Запрос Android на приглушение",
        Event::Focus(-2) => "Временная потеря аудиофокуса",
        Event::Focus(_) => "Потеря аудиофокуса",
        Event::Bluetooth => "Вывод через Bluetooth",
        Event::LocalOutput => "Вывод без Bluetooth",
        Event::DeviceChange => "Смена аудиовыхода",
        Event::OutputStalled => "Остановились вызовы AAudio",
        Event::OutputError => "Ошибка открытия AAudio",
        Event::OutputDisconnected => "Выход AAudio отключён",
        Event::CaptureError => "Ошибка захвата WASAPI",
        Event::CaptureChange => "Смена выхода Windows",
        Event::Discontinuity => "Разрыв потока WASAPI",
    }
}

#[derive(Default)]
struct Totals {
    losses: u64,
    underruns: u64,
    xruns: u64,
    fec: u64,
    requests: u64,
    capture: u64,
    overflows: u64,
    switches: u64,
    marks: u64,
}

fn describe(rows: &[Row], skipped: u32) -> (String, String) {
    let mut summary = format!("AudioSwap {} · время UTC\n", env!("CARGO_PKG_VERSION"));
    let mut timeline = String::from("Время UTC   ·   сеанс   ·   событие\n");
    let mut notes = Vec::new();
    let mut session = "";
    let mut prev: Option<&Sample> = None;
    let mut totals = Totals::default();
    let mut baseline = false;
    for row in rows {
        let at = stamp(row.utc_ms);
        if session != row.session {
            prev = None;
            session = &row.session;
            baseline = matches!(row.event, Event::Connecting | Event::Reconnecting);
        }
        let _ = write!(timeline, "{at}   {session}   {}", label(row.event));
        if let Event::ConnectError(issue) = row.event {
            let _ = write!(timeline, " ({issue:?})");
        }
        if row.event == Event::Problem {
            totals.marks += 1;
        }
        if row.event == Event::TcpSwitch {
            totals.switches += 1;
        }
        if !matches!(
            row.event,
            Event::Sample
                | Event::BufferChange
                | Event::PlayoutGap
                | Event::Connecting
                | Event::Connected
                | Event::Stopped
                | Event::LocalOutput
                | Event::Focus(1)
        ) {
            notes.push(format!("{at}  {}", label(row.event)));
        }
        if let Some(s) = &row.sample {
            let d = s.diagnostics.clone().unwrap_or_default();
            let old = prev.and_then(|p| p.diagnostics.clone()).unwrap_or_default();
            let _ = write!(
                timeline,
                "   {}  RTT {} мс  цель {} мс  джиттер {} мс",
                if d.reliable { "TCP" } else { "UDP" },
                s.rtt_ms,
                s.target_ms,
                d.jitter
            );
            if let Some(p) = s.phone {
                let _ = write!(
                    timeline,
                    "  очередь {} мс  Bluetooth {}",
                    p.queued_ms,
                    if p.bluetooth { "да" } else { "нет" }
                );
            }
            // Counters are cumulative, including after the switch to TCP.
            // Ignore the unknown prefix if this session began before rotation.
            if baseline || prev.is_some() {
                let lost = s.lost.saturating_sub(prev.map_or(0, |p| p.lost));
                let recovered = s.recovered.saturating_sub(prev.map_or(0, |p| p.recovered));
                let requests = d.after_request.saturating_sub(old.after_request);
                let empty = d.underruns.saturating_sub(old.underruns);
                let xruns = d.xruns.saturating_sub(old.xruns);
                let over = d.overflows.saturating_sub(old.overflows);
                let pc = s.pc.unwrap_or_default();
                let before = prev.and_then(|p| p.pc).unwrap_or_default();
                let faults = pc.capture_errors.saturating_sub(before.capture_errors);
                totals.capture += u64::from(faults);
                totals.losses = totals.losses.saturating_add(lost);
                totals.requests = totals.requests.saturating_add(requests);
                totals.fec = totals
                    .fec
                    .saturating_add(recovered.saturating_sub(requests));
                totals.underruns += u64::from(empty);
                totals.xruns += u64::from(xruns);
                totals.overflows = totals.overflows.saturating_add(over);
                if prev.is_some()
                    && d.reliable
                    && !old.reliable
                    && matches!(
                        row.device.as_ref().map(|v| v.platform),
                        Some(Platform::Windows { .. })
                    )
                {
                    totals.switches += 1;
                    notes.push(format!("{at}  Переход на TCP"));
                }
                if lost > 0 || empty > 0 || xruns > 0 || over > 0 || faults > 0 {
                    let info = format!(
                        "пропуски +{lost}, опустошения +{empty}, переполнения +{over}, AAudio +{xruns}, ошибки захвата +{faults}"
                    );
                    let _ = write!(timeline, "  {info}");
                    notes.push(format!("{at}  {info}"));
                }
                if pc.tcp_backpressure > before.tcp_backpressure
                    || pc.send_errors > before.send_errors
                    || pc.slow_sends > before.slow_sends
                {
                    notes.push(format!("{at}  Задержка или ошибка отправки на ПК"));
                }
                if let Some(p) = s.phone {
                    let last = prev.and_then(|q| q.phone).unwrap_or_default();
                    if matches!(
                        row.device.as_ref().map(|v| v.platform),
                        Some(Platform::Windows { .. })
                    ) {
                        if p.output_errors > last.output_errors {
                            notes.push(format!("{at}  Сбой или смена выхода AAudio"));
                        }
                        if p.focus_changes > last.focus_changes {
                            notes.push(format!("{at}  Изменение аудиофокуса Android"));
                        }
                        if p.marks > last.marks {
                            notes.push(format!("{at}  Отметка на телефоне"));
                        }
                    } else if pc.marks > before.marks {
                        notes.push(format!("{at}  Отметка на ПК"));
                    }
                }
            }
            prev = Some(s);
        }
        timeline.push('\n');
    }
    if let Some(device) = rows.iter().rev().find_map(|r| r.device.as_ref()) {
        let origin = match device.platform {
            Platform::Windows { .. } => "Windows",
            Platform::Android { .. } => "Android",
        };
        let _ = writeln!(
            summary,
            "Журнал с устройства {origin} · последняя запись из AudioSwap {}",
            device.version
        );
        if let Some(api) = device.android_api {
            let _ = writeln!(summary, "Телефон {} · Android API {api}", device.model);
        }
        if let Some(pc) = rows.iter().rev().find_map(|r| r.sample.as_ref()?.pc) {
            let _ = writeln!(summary, "Сборка Windows {}", pc.build);
        }
    }
    if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
        let _ = writeln!(
            summary,
            "Период с {} по {}",
            stamp(first.utc_ms),
            stamp(last.utc_ms)
        );
    } else {
        summary.push_str("Журнал пуст.\n");
    }
    let _ = writeln!(
        summary,
        "Отметок на этом устройстве {}\nВосстановлено FEC {}, после запроса {}, осталось пропусков {}\nОпустошений {}, переполнений {}, сбоев AAudio {}\nОшибок захвата {}, переходов на TCP {}\nПропущено записей за этот запуск {}\n",
        totals.marks,
        totals.fec,
        totals.requests,
        totals.losses,
        totals.underruns,
        totals.overflows,
        totals.xruns,
        totals.capture,
        totals.switches,
        skipped
    );
    if totals.losses > 0 {
        summary.push_str("Часть пакетов не удалось восстановить вовремя. Проверьте доставку и задержки отправки.\n");
    }
    if totals.underruns > 0 {
        summary.push_str(
            "Запас звука исчерпывался. Сопоставьте время с доставкой, захватом и сменой выхода.\n",
        );
    }
    if totals.xruns > 0 {
        summary.push_str("AAudio зарегистрировал прерывания на выходе Android.\n");
    }
    if totals.capture > 0 {
        summary.push_str("Windows сообщила об ошибках захвата.\n");
    }
    if notes.is_empty() {
        summary.push_str("Явных сбоев по доступным данным не видно.\n");
    }
    summary.push_str("\nСобытия и изменения счётчиков за последние интервалы (до 60 строк)\n");
    for line in notes.iter().skip(notes.len().saturating_sub(60)) {
        let _ = writeln!(summary, "{line}");
    }
    summary.push_str("\nВремя изменений счётчиков соответствует моменту наблюдения. События могут совпадать по времени по разным причинам. peer_age_ms показывает возраст последней дополнительной сводки со второго устройства. Если данных нет, поле равно null.\n");
    (summary, timeline)
}

pub(super) fn write(path: &Path, rows: &[Row], skipped: u32) -> Result<()> {
    let (summary, timeline) = describe(rows, skipped);
    let mut archive = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, text) in [("summary.txt", summary), ("timeline.txt", timeline)] {
        archive.start_file(name, options)?;
        archive.write_all(text.as_bytes())?;
    }
    archive.start_file("diagnostics.jsonl", options)?;
    for row in rows {
        serde_json::to_writer(&mut archive, row)?;
        archive.write_all(b"\n")?;
    }
    let data = archive.finish()?.into_inner();
    let temp = path.with_extension(format!("{}.tmp", hex::encode(&random()?[..8])));
    let mut file = fs::File::create_new(&temp)?;
    let result = file.write_all(&data).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = result.and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(e.into());
    }
    Ok(())
}
