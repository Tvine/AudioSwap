//! Classic Win32 single-window host. All GDI resources stay on the message thread.
#![allow(unsafe_op_in_unsafe_fn)]
use audioswap::{
    App, State, addresses,
    journal::{Journal, Platform},
    server::Server,
};
use std::{
    cell::RefCell,
    env,
    mem::size_of,
    path::PathBuf,
    ptr::null_mut,
    sync::{Arc, OnceLock, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, sync::mpsc};
use windows_sys::{
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{System::SystemInformation::OSVERSIONINFOW, UI::Controls::Dialogs::*},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        Media::Audio::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};

const INK: u32 = 0;
const PANEL: u32 = 0x101010;
const RAISED: u32 = 0x1c1c1c;
const LINE: u32 = 0x292929;
const WHITE: u32 = 0xffffff;
const DIM: u32 = 0x999999;
const TRAY: u32 = WM_APP + 10;
const W: i32 = 440;
const H: i32 = 496;
const STYLE: WINDOW_STYLE = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;

struct Host {
    app: Arc<App>,
    server: Arc<Server>,
    task: Option<thread::JoinHandle<()>>,
    history: [i32; 64],
    pc: String,
    ip: String,
    refresh: Instant,
    flash: Instant,
    next: Instant,
    clicks: u8,
    details: bool,
    journal: Arc<Journal>,
    job: Option<mpsc::Receiver<anyhow::Result<&'static str>>>,
    notice: Option<(Instant, &'static str)>,
    transition: Instant,
    scene: (bool, bool, bool, bool),
    code: String,
}
impl Host {
    fn new() -> anyhow::Result<Self> {
        let dir = PathBuf::from(
            env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow::anyhow!("Нет LOCALAPPDATA"))?,
        )
        .join("AudioSwap");
        Self::at(dir)
    }
    fn at(dir: PathBuf) -> anyhow::Result<Self> {
        let mut os = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        unsafe {
            RtlGetVersion(&mut os);
        }
        let journal = Journal::open(
            &dir,
            Platform::Windows {
                build: os.dwBuildNumber,
            },
        );
        let app = App::logged(dir, journal.clone());
        let name = env::var("COMPUTERNAME").unwrap_or("Windows".into());
        let server = Arc::new(Server::new(app.clone(), &name)?);
        let now = Instant::now();
        Ok(Self {
            app,
            server,
            task: None,
            history: [0; 64],
            pc: name,
            ip: String::new(),
            refresh: now,
            flash: now,
            next: now,
            clicks: 0,
            details: false,
            journal,
            job: None,
            notice: None,
            transition: now,
            scene: (false, false, false, false),
            code: String::new(),
        })
    }
    fn toggle(&mut self) {
        if self.task.as_ref().is_some_and(|t| !t.is_finished()) {
            self.app.stop();
            return;
        }
        self.app.stopped.store(false, Ordering::Release);
        let app = self.app.clone();
        let server = self.server.clone();
        self.task = Some(thread::spawn(move || {
            let result = server.run(crate::capture::run);
            app.set(|s| {
                *s = State {
                    message: if result.is_err() {
                        "Ошибка запуска. Проверьте порт 48531".into()
                    } else {
                        String::new()
                    },
                    ..State::default()
                }
            });
        }));
    }
    fn tick(&mut self) -> bool {
        let now = Instant::now();
        let s = self.app.status();
        if now >= self.refresh {
            self.ip = addresses()
                .into_iter()
                .map(|a| a.ip.to_string())
                .collect::<Vec<_>>()
                .join("    /    ");
            self.refresh = now + Duration::from_secs(5);
        }
        self.history.rotate_left(1);
        self.history[63] = (32. * (s.peak as f32 / 32768.).sqrt()) as i32;
        if !s.connected {
            self.clicks = 0;
        }
        if !s.code.is_empty() {
            self.details = false;
        }
        if let Some(rx) = &self.job {
            let msg = match rx.try_recv() {
                Ok(Ok(text)) => Some(text),
                Err(mpsc::TryRecvError::Empty) => None,
                _ => Some("Ошибка журнала. Проверьте свободное место"),
            };
            if let Some(text) = msg {
                self.job = None;
                self.notice = Some((now + Duration::from_secs(5), text));
            }
        }
        if !s.connected {
            self.history.fill(0);
        }
        if self.clicks > 0 && now >= self.next {
            self.clicks -= 1;
            self.next = now + Duration::from_millis(1200);
            self.flash = now + Duration::from_millis(150);
            play_click();
        }
        let scene = (s.listening, s.connected, !s.code.is_empty(), self.details);
        if scene != self.scene {
            self.scene = scene;
            self.transition = now;
        }
        let reveal = !s.code.is_empty() && self.code != s.code;
        self.code = s.code;
        reveal
    }
}
thread_local! { static HOST:RefCell<Option<Host>>=const{RefCell::new(None)}; }
fn with_host<T>(f: impl FnOnce(&mut Host) -> T) -> T {
    HOST.with_borrow_mut(|opt| f(opt.as_mut().unwrap()))
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn play_click() {
    static SOUND: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = SOUND.get_or_init(|| {
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend(4836u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend([1, 0, 1, 0]);
        bytes.extend(48000u32.to_le_bytes());
        bytes.extend(96000u32.to_le_bytes());
        bytes.extend([2, 0, 16, 0]);
        bytes.extend(b"data");
        bytes.extend(4800u32.to_le_bytes());
        for i in 0..2400 {
            let time = i as f32;
            let sample = 15000. * (time * std::f32::consts::PI / 20.).sin() * (-time / 650.).exp();
            bytes.extend((sample as i16).to_le_bytes());
        }
        bytes
    });
    unsafe {
        PlaySoundW(
            wav.as_ptr().cast(),
            null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

struct Canvas(HDC, i32);
impl Canvas {
    fn px(&self, n: i32) -> i32 {
        (n * self.1 + W / 2) / W
    }
    fn logo(&self) {
        unsafe {
            let d = self.px(40);
            DrawIconEx(
                self.0,
                self.px(20),
                self.px(17),
                sized_icon(d),
                d,
                d,
                0,
                null_mut(),
                DI_NORMAL,
            );
        }
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
        unsafe {
            let brush = CreateSolidBrush(color);
            let old = SelectObject(self.0, brush);
            RoundRect(
                self.0,
                self.px(x),
                self.px(y),
                self.px(x + w),
                self.px(y + h),
                self.px(r),
                self.px(r),
            );
            SelectObject(self.0, old);
            DeleteObject(brush);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn label(&self, s: &str, x: i32, y: i32, w: i32, size: i32, color: u32, center: bool) {
        unsafe {
            let font = CreateFontW(
                -self.px(size),
                0,
                0,
                0,
                if size >= 16 { 600 } else { 400 },
                0,
                0,
                0,
                DEFAULT_CHARSET.into(),
                0,
                0,
                CLEARTYPE_QUALITY.into(),
                0,
                w!("Segoe UI"),
            );
            let old = SelectObject(self.0, font);
            SetTextColor(self.0, color);
            let mut r = RECT {
                left: self.px(x),
                top: self.px(y),
                right: self.px(x + w),
                bottom: self.px(y + size + 10),
            };
            DrawTextW(
                self.0,
                wide(s).as_ptr(),
                -1,
                &mut r,
                DT_NOPREFIX | DT_SINGLELINE | DT_END_ELLIPSIS | if center { DT_CENTER } else { 0 },
            );
            SelectObject(self.0, old);
            DeleteObject(font);
        }
    }
    fn draw(&self, h: &Host) {
        let s = h.app.status();
        let pairing = !s.code.is_empty();
        let flash = h.flash > Instant::now() && s.connected;
        self.rect(0, 0, W + 1, H + 1, 0, INK);
        self.logo();
        self.label("AudioSwap", 66, 23, 205, 21, WHITE, false);
        let status = if pairing {
            "Сопряжение"
        } else if s.connected {
            "В эфире"
        } else if s.listening {
            "Доступен"
        } else {
            "Выключен"
        };
        let dot = if s.connected { WHITE } else { DIM };
        self.rect(312, 34, 7, 7, 7, dot);
        self.label(status, 328, 26, 105, 14, dot, false);

        if h.details && !pairing {
            if s.connected {
                self.diagnostics(&s);
            } else {
                self.label("Журнал диагностики", 24, 111, W - 48, 24, WHITE, true);
                self.label("Последние 30 минут работы", 24, 158, W - 48, 16, DIM, true);
                self.label(
                    "Отчёт можно сохранить без подключения",
                    24,
                    189,
                    W - 48,
                    15,
                    DIM,
                    true,
                );
            }
            self.button(24, 190, "Отметить проблему", true);
            self.button(226, 190, "Экспортировать отчёт", false);
            self.rect(24, 342, W - 48, 100, 32, PANEL);
            self.rect(41, 392, W - 82, 1, 1, LINE);
            self.label("Очистить журнал", 44, 355, 322, 16, WHITE, false);
            self.label("К подключению", 44, 405, 300, 16, WHITE, false);
            self.label("‹", 374, 401, 26, 21, DIM, true);
            let text = if h.job.is_some() {
                "Подготовка…"
            } else {
                h.notice
                    .filter(|(until, _)| *until > Instant::now())
                    .map(|(_, text)| text)
                    .unwrap_or("30 минут работы   ·   Без записи звука")
            };
            self.label(text, 16, 458, W - 32, 14, DIM, true);
            return;
        } else {
            if flash {
                self.rect(24, 78, W - 48, 178, 32, WHITE);
            }
            let fade =
                (h.transition.elapsed().as_millis().min(180) as u32 * 127 / 180 + 128) * 0x010101;
            let ink = if flash { INK } else { fade };
            let dim = if flash { PANEL } else { DIM };
            let kicker = if pairing {
                "ПЕРВОЕ ПОДКЛЮЧЕНИЕ"
            } else if s.connected {
                "АУДИОВЫХОД"
            } else {
                "ЭТОТ КОМПЬЮТЕР"
            };
            self.label(kicker, 24, 90, W - 48, 12, dim, true);
            let name = if pairing || s.connected {
                &s.name
            } else {
                &h.pc
            };
            self.label(name, 24, 114, W - 48, 29, ink, true);
            let hint = if pairing {
                "Сверьте код на телефоне"
            } else if s.connected && !s.source.is_empty() {
                &s.source
            } else if s.connected {
                "Основной выход Windows"
            } else if !s.message.is_empty() {
                &s.message
            } else if s.listening {
                "Откройте AudioSwap на телефоне"
            } else {
                "Передача отключена"
            };
            self.label(hint, 24, 156, W - 48, 15, dim, true);
            if pairing {
                self.label(
                    &format!("{}  {}", &s.code[..3], &s.code[3..]),
                    24,
                    188,
                    W - 48,
                    39,
                    WHITE,
                    true,
                );
            } else if !s.connected {
                self.label(
                    if s.listening {
                        "Ожидаем подключения"
                    } else {
                        "Запустите передачу для подключения"
                    },
                    24,
                    205,
                    W - 48,
                    15,
                    WHITE,
                    true,
                );
            } else {
                for (i, &height) in h.history.iter().enumerate() {
                    let i = i as i32;
                    let level = height.min(27);
                    let shade = (255 - (i * 2 - 63).abs() * 3) as u32;
                    self.rect(
                        61 + i * 5,
                        217 - level,
                        3,
                        level * 2 + 3,
                        3,
                        if flash { INK } else { shade * 0x010101 },
                    );
                }
            }
        }
        let split = pairing || s.connected;
        let main = if pairing {
            "Код совпадает"
        } else if s.listening {
            "Остановить"
        } else {
            "Запустить"
        };
        self.button(24, if split { 190 } else { 392 }, main, true);
        if split {
            let secondary = if pairing {
                "Отклонить"
            } else if h.clicks > 0 {
                "Тест идёт…"
            } else {
                "Тест синхронизации"
            };
            self.button(226, 190, secondary, false);
        }

        self.rect(24, 342, W - 48, 100, 32, PANEL);
        self.rect(41, 392, W - 82, 1, 1, LINE);
        self.label("Доверенные устройства", 44, 355, 322, 16, WHITE, false);
        self.label("›", 374, 351, 26, 21, DIM, true);
        self.label("Диагностика", 44, 405, 300, 16, WHITE, false);
        self.label("›", 374, 401, 26, 21, DIM, true);
        let footer = if s.connected && !h.details {
            let mode = ["Игры", "Видео", "Музыка", "Авто"][s.mode.min(3) as usize];
            format!("Режим   ·   {mode}")
        } else {
            format!("IP компьютера    {}", h.ip)
        };
        self.label(&footer, 16, 458, W - 32, 14, DIM, true);
    }
    fn button(&self, x: i32, w: i32, text: &str, primary: bool) {
        self.rect(x, 270, w, 52, 30, if primary { WHITE } else { RAISED });
        self.label(
            text,
            x + 4,
            285,
            w - 8,
            16,
            if primary { INK } else { WHITE },
            true,
        );
    }
    fn diagnostics(&self, s: &State) {
        let missing = s.lost.saturating_add(s.recovered);
        let unit = 100. / s.received.saturating_add(missing).max(1) as f64;
        let mode = ["Игры", "Видео", "Музыка", "Авто"][s.mode.min(3) as usize];
        let transport = if s.diagnostics.as_ref().is_some_and(|d| d.reliable) {
            "TCP"
        } else {
            "UDP"
        };
        self.label(
            &format!("{}   ·   {}   ·   {}   ·   48 кГц", s.ip, mode, transport),
            20,
            66,
            W - 40,
            14,
            DIM,
            true,
        );
        let mut rows = vec![
            ("Пинг", format!("{} мс", s.rtt)),
            ("Буфер", format!("{} мс", s.buffer)),
            ("Потери до", format!("{:.3} %", missing as f64 * unit)),
            ("После", format!("{:.3} %", s.lost as f64 * unit)),
        ];
        if let Some(d) = &s.diagnostics {
            rows.extend([
                ("Колебания", format!("{} мс", d.jitter)),
                (
                    "FEC",
                    s.recovered.saturating_sub(d.after_request).to_string(),
                ),
                (
                    "По запросу",
                    if d.retry_enabled {
                        d.after_request.to_string()
                    } else {
                        "Выкл.".to_owned()
                    },
                ),
                ("Переполнения", d.overflows.to_string()),
                ("Опустошения", d.underruns.to_string()),
                ("Сбои Android", d.xruns.to_string()),
            ]);
        } else {
            rows.push(("Восстановлено", s.recovered.to_string()));
        }
        for (i, (label, value)) in rows.iter().enumerate() {
            let x = 26 + (i % 2) as i32 * 202;
            let y = 99 + (i / 2) as i32 * 32;
            self.label(label, x, y, 106, 14, DIM, false);
            self.label(value, x + 106, y, 82, 14, WHITE, true);
        }
    }
}

unsafe fn sized_icon(size: i32) -> HICON {
    LoadImageW(
        GetModuleHandleW(null_mut()),
        1usize as _,
        IMAGE_ICON,
        size,
        size,
        LR_SHARED,
    )
}
unsafe fn tray(hwnd: HWND, action: NOTIFY_ICON_MESSAGE) {
    let mut info = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
        uCallbackMessage: TRAY,
        hIcon: sized_icon(GetSystemMetrics(SM_CXSMICON)),
        ..Default::default()
    };
    let tip = wide("AudioSwap");
    info.szTip[..tip.len()].copy_from_slice(&tip);
    Shell_NotifyIconW(action, &info);
}
unsafe fn reveal(hwnd: HWND) {
    ShowWindow(hwnd, SW_RESTORE);
    SetForegroundWindow(hwnd);
}
unsafe fn menu(hwnd: HWND, devices: bool) {
    let list = with_host(|h| h.server.trusted());
    let m = CreatePopupMenu();
    if devices {
        if list.is_empty() {
            AppendMenuW(m, MF_GRAYED, 0, w!("Список пуст"));
        }
        for (i, (id, name)) in list.iter().enumerate() {
            AppendMenuW(
                m,
                MF_STRING,
                i + 1,
                wide(&format!(
                    "Забыть  •  {name}  ({})",
                    id.get(..6).unwrap_or("?")
                ))
                .as_ptr(),
            );
        }
    } else {
        AppendMenuW(m, MF_STRING, 1, w!("Открыть AudioSwap"));
        AppendMenuW(m, MF_STRING, 2, w!("Запустить / остановить"));
        AppendMenuW(m, MF_STRING, 3, w!("Выйти"));
    }
    SetForegroundWindow(hwnd);
    let mut pt = POINT::default();
    GetCursorPos(&mut pt);
    let cmd = TrackPopupMenu(
        m,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        null_mut(),
    );
    DestroyMenu(m);
    if cmd == 0 {
        return;
    }
    if devices {
        if let Some((id, _)) = list.iter().nth(cmd as usize - 1)
            && MessageBoxW(
                hwnd,
                w!("Удалить телефон из доверенных устройств?"),
                w!("AudioSwap"),
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES
        {
            let result = with_host(|h| h.server.trust(id, None));
            if result.is_err() {
                MessageBoxW(
                    hwnd,
                    w!("Не удалось записать настройки"),
                    w!("AudioSwap"),
                    MB_ICONERROR,
                );
            }
        }
    } else {
        match cmd {
            1 => reveal(hwnd),
            2 => with_host(Host::toggle),
            3 => {
                DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}
// Use the same logical coordinates for GDI drawing and mouse actions.
fn logical(n: i32, width: i32) -> i32 {
    n * W / width.max(1)
}

unsafe fn dimensions(dpi: u32, point: POINT) -> (i32, i32) {
    let mut frame = RECT::default();
    AdjustWindowRectExForDpi(&mut frame, STYLE, 0, 0, dpi);
    let border = (frame.right - frame.left, frame.bottom - frame.top);
    let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mut w = (W * dpi as i32 + 48) / 96;
    if GetMonitorInfoW(monitor, &mut info) != 0 {
        let area = info.rcWork;
        let max_width = area.right - area.left - border.0 - 16;
        let max_height = area.bottom - area.top - border.1 - 16;
        w = w.min(max_width).min(max_height * W / H).max(1);
    }
    (w + border.0, (w * H + W / 2) / W + border.1)
}

unsafe fn dark_caption(hwnd: HWND) {
    let enabled = 1i32;
    let ptr = (&enabled as *const i32).cast();
    if DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, ptr, 4) < 0 {
        // Windows 10 before 20H1 used attribute 19.
        DwmSetWindowAttribute(hwnd, 19, ptr, 4);
    }
    let black = INK;
    DwmSetWindowAttribute(
        hwnd,
        DWMWA_CAPTION_COLOR as u32,
        (&black as *const u32).cast(),
        4,
    );
}

enum Action {
    Mark,
    Export,
    Clear,
}

// These dialogs run nested Windows message loops. Never hold a Host borrow.
unsafe fn save_as(hwnd: HWND) -> Option<PathBuf> {
    let mut name = wide(&Journal::filename());
    name.resize(32768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: name.as_mut_ptr(),
        nMaxFile: name.len() as u32,
        lpstrFilter: w!("ZIP (*.zip)\0*.zip\0"),
        lpstrTitle: w!("Экспортировать отчёт"),
        lpstrDefExt: w!("zip"),
        Flags: OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT,
        ..Default::default()
    };
    if GetSaveFileNameW(&mut dialog) == 0 {
        return None;
    }
    let end = name.iter().position(|&c| c == 0)?;
    Some(OsString::from_wide(&name[..end]).into())
}

unsafe fn journal_action(hwnd: HWND, action: Action) {
    if with_host(|h| h.job.is_some()) {
        return;
    }
    let path = match action {
        Action::Clear
            if MessageBoxW(
                hwnd,
                w!("Удалить журнал на этом ПК? Записи на телефоне сохранятся."),
                w!("AudioSwap"),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            ) != IDYES =>
        {
            return;
        }
        Action::Export => {
            let Some(path) = save_as(hwnd) else { return };
            Some(path)
        }
        _ => None,
    };
    let (tx, rx) = mpsc::channel();
    let journal = with_host(|h| {
        h.job = Some(rx);
        h.journal.clone()
    });
    let _ = thread::Builder::new()
        .name("AudioSwap report".into())
        .spawn(move || {
            let result = match action {
                Action::Mark => journal.mark().map(|_| "Проблема отмечена"),
                Action::Clear => journal.clear().map(|_| "Журнал очищен"),
                Action::Export => journal.export(&path.unwrap()).map(|_| "Отчёт сохранён"),
            };
            let _ = tx.send(result);
        });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            dark_caption(hwnd);
            SendMessageW(
                hwnd,
                WM_SETICON,
                ICON_SMALL as usize,
                sized_icon(GetSystemMetrics(SM_CXSMICON)) as isize,
            );
            tray(hwnd, NIM_ADD);
            SetTimer(hwnd, 1, 60, None);
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            let (w, h) = dimensions(
                (wp & 0xffff) as u32,
                POINT {
                    x: r.left,
                    y: r.top,
                },
            );
            SetWindowPos(
                hwnd,
                null_mut(),
                r.left,
                r.top,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            InvalidateRect(hwnd, null_mut(), 0);
        }
        WM_SIZE if wp == SIZE_MINIMIZED as usize => {
            ShowWindow(hwnd, SW_HIDE);
        }
        TRAY => match lp as u32 {
            WM_LBUTTONUP => reveal(hwnd),
            WM_RBUTTONUP => menu(hwnd, false),
            _ => {}
        },
        WM_TIMER => {
            if with_host(Host::tick) {
                reveal(hwnd)
            }
            if IsWindowVisible(hwnd) != 0 {
                InvalidateRect(hwnd, null_mut(), 0);
            }
        }
        WM_LBUTTONUP => {
            let mut bounds = RECT::default();
            GetClientRect(hwnd, &mut bounds);
            let x = logical(lp as i16 as i32, bounds.right);
            let y = logical((lp >> 16) as i16 as i32, bounds.right);
            if !(24..416).contains(&x) {
                return 0;
            }
            if with_host(|h| h.details && h.app.status().code.is_empty()) {
                if (393..442).contains(&y) {
                    with_host(|h| h.details = false);
                } else if (270..322).contains(&y) && !(214..226).contains(&x) {
                    journal_action(
                        hwnd,
                        if x < 214 {
                            Action::Mark
                        } else {
                            Action::Export
                        },
                    );
                } else if (342..392).contains(&y) {
                    journal_action(hwnd, Action::Clear);
                }
                return 0;
            }
            if (270..322).contains(&y) {
                with_host(|h| {
                    let s = h.app.status();
                    if !s.code.is_empty() {
                        if s.code == h.code && !(214..226).contains(&x) {
                            h.app
                                .answer
                                .store(if x < 214 { 1 } else { 2 }, Ordering::Release);
                        }
                    } else if !s.connected || x < 214 {
                        h.toggle()
                    } else if x >= 226 && h.clicks == 0 {
                        h.details = false;
                        h.clicks = 3;
                        h.next = Instant::now() + Duration::from_millis(350);
                    }
                });
            } else if (342..392).contains(&y) {
                menu(hwnd, true);
            } else if (393..442).contains(&y) {
                with_host(|h| {
                    if h.app.status().code.is_empty() && h.clicks == 0 {
                        h.details = true;
                    }
                });
            }
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let buffer = CreateCompatibleDC(dc);
            let mut bounds = RECT::default();
            GetClientRect(hwnd, &mut bounds);
            let (width, height) = (bounds.right.max(1), bounds.bottom.max(1));
            let bitmap = CreateCompatibleBitmap(dc, width, height);
            let previous = SelectObject(buffer, bitmap);
            SetBkMode(buffer, TRANSPARENT as i32);
            SelectObject(buffer, GetStockObject(NULL_PEN));
            with_host(|h| Canvas(buffer, width).draw(h));
            BitBlt(dc, 0, 0, width, height, buffer, 0, 0, SRCCOPY);
            SelectObject(buffer, previous);
            DeleteObject(bitmap);
            DeleteDC(buffer);
            EndPaint(hwnd, &ps);
        }
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE);
            with_host(|h| h.app.stop());
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

pub fn run() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let class = w!("Tvine.AudioSwap");
        let existing = FindWindowW(class, null_mut());
        if !existing.is_null() {
            reveal(existing);
            return;
        }
        let mut host = match Host::new() {
            Ok(h) => h,
            Err(e) => {
                MessageBoxW(
                    null_mut(),
                    wide(&e.to_string()).as_ptr(),
                    w!("AudioSwap"),
                    MB_ICONERROR,
                );
                return;
            }
        };
        host.toggle();
        HOST.with_borrow_mut(|slot| *slot = Some(host));
        let instance = GetModuleHandleW(null_mut());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class,
            hIcon: sized_icon(GetSystemMetrics(SM_CXICON)),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let (width, height) = dimensions(GetDpiForSystem(), POINT { x: 0, y: 0 });
        let hwnd = CreateWindowExW(
            0,
            class,
            w!("AudioSwap 0.4.4"),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            null_mut(),
        );
        if hwnd.is_null() {
            return;
        }
        ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audioswap::Diagnostics;

    #[test]
    fn paint_every_state_and_check_scaled_controls() {
        let path = env::temp_dir().join(format!("audioswap-ui-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let mut host = Host::at(path.clone()).unwrap();
        host.pc = "Очень длинное имя компьютера ".repeat(4);
        host.ip = "192.168.10.101".into();
        unsafe {
            let screen = GetDC(null_mut());
            let buffer = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, 2 * W, 2 * H);
            let old = SelectObject(buffer, bitmap);
            SetBkMode(buffer, TRANSPARENT as i32);
            SelectObject(buffer, GetStockObject(NULL_PEN));
            for scale in [100, 125, 150, 175, 200] {
                let w = W * scale / 100;
                let canvas = Canvas(buffer, w);
                assert_eq!(logical(canvas.px(344), w), 344);
                for scene in 0..7 {
                    host.details = scene == 4;
                    host.flash = Instant::now() + Duration::from_secs(u64::from(scene == 5));
                    host.app.set(|s| {
                        *s = State {
                            name: "Samsung Galaxy S23 FE • длинное название телефона".into(),
                            ip: "192.168.10.102".into(),
                            source: "Динамики • High Definition Audio Device".into(),
                            listening: (1..=5).contains(&scene),
                            connected: (3..=5).contains(&scene),
                            code: if scene == 2 {
                                "419526".into()
                            } else {
                                String::new()
                            },
                            message: if scene == 6 {
                                "Ошибка запуска. Проверьте порт 48531".into()
                            } else {
                                String::new()
                            },
                            diagnostics: Some(Diagnostics::default()),
                            mode: 3,
                            ..State::default()
                        };
                    });
                    canvas.draw(&host);
                    let pixel = |x, y| GetPixel(buffer, canvas.px(x), canvas.px(y));
                    assert_eq!(pixel(5, 5), INK);
                    assert_eq!(pixel(50, 296), WHITE);
                    assert_eq!(
                        pixel(220, 276),
                        if (2..=5).contains(&scene) { INK } else { WHITE }
                    );
                    assert_eq!(pixel(33, 365), PANEL);
                    if scene == 5 {
                        assert_eq!(pixel(41, 97), WHITE);
                    }
                }
            }
            SelectObject(buffer, old);
            DeleteObject(bitmap);
            DeleteDC(buffer);
            ReleaseDC(null_mut(), screen);
        }
        drop(host);
        std::fs::remove_dir_all(path).unwrap();
    }
}
