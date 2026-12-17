//! Classic Win32 single-window host. All GDI resources stay on the message thread.
#![allow(unsafe_op_in_unsafe_fn)]
use audioswap::{App, State, addresses, server::Server};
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
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        Media::Audio::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};

const INK: u32 = 0x19130b;
const PANEL: u32 = 0x2b2215;
const MINT: u32 = 0xd3f15c;
const WHITE: u32 = 0xfbfaf2;
const DIM: u32 = 0xc6baa4;
const TRAY: u32 = WM_APP + 10;
const W: i32 = 480;
const H: i32 = 594;

struct Host {
    app: Arc<App>,
    server: Arc<Server>,
    task: Option<thread::JoinHandle<()>>,
    history: [i32; 64],
    ip: String,
    refresh: Instant,
    flash: Instant,
    next: Instant,
    clicks: u8,
    details: bool,
    code: String,
}
impl Host {
    fn new() -> anyhow::Result<Self> {
        let dir = PathBuf::from(
            env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow::anyhow!("Нет LOCALAPPDATA"))?,
        )
        .join("AudioSwap");
        let app = App::new(dir);
        let name = env::var("COMPUTERNAME").unwrap_or("Windows".into());
        let server = Arc::new(Server::new(app.clone(), &name)?);
        let now = Instant::now();
        Ok(Self {
            app,
            server,
            task: None,
            history: [0; 64],
            ip: String::new(),
            refresh: now,
            flash: now,
            next: now,
            clicks: 0,
            details: false,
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
            self.details = false;
        }
        if self.clicks > 0 && now >= self.next {
            self.clicks -= 1;
            self.next = now + Duration::from_millis(1200);
            self.flash = now + Duration::from_millis(150);
            play_click();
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

struct Canvas(HDC);
impl Canvas {
    fn rect(&self, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
        unsafe {
            let brush = CreateSolidBrush(color);
            let old = SelectObject(self.0, brush);
            RoundRect(self.0, x, y, x + w, y + h, r, r);
            SelectObject(self.0, old);
            DeleteObject(brush);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn label(&self, s: &str, x: i32, y: i32, w: i32, size: i32, color: u32, center: bool) {
        unsafe {
            let font = CreateFontW(
                -size,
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
                left: x,
                top: y,
                right: x + w,
                bottom: y + size + 10,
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
        let flash = h.flash > Instant::now();
        let pairing = !s.code.is_empty();
        self.rect(0, 0, W + 1, H + 1, 0, INK);
        for (i, d) in [4, 9, 16, 11, 5].iter().enumerate() {
            self.rect(26 + i as i32 * 8, 43 - d, 5, 2 * d, 5, MINT);
        }
        self.label("AudioSwap", 75, 24, 220, 27, WHITE, false);
        self.rect(314, 24, 142, 38, 34, PANEL);
        let badge = if s.connected {
            "В эфире"
        } else if s.listening {
            "Доступен"
        } else {
            "Выключен"
        };
        self.label(
            badge,
            314,
            32,
            142,
            15,
            if s.listening { MINT } else { DIM },
            true,
        );
        self.rect(24, 86, 432, 156, 34, if flash { MINT } else { PANEL });
        self.label(
            "СИСТЕМНЫЙ ЗВУК   /   48 кГц",
            44,
            104,
            385,
            13,
            if flash { INK } else { DIM },
            false,
        );
        self.label(
            if s.source.is_empty() {
                "Основной выход Windows"
            } else {
                &s.source
            },
            44,
            126,
            388,
            19,
            if flash { INK } else { WHITE },
            false,
        );
        for (i, level) in h.history.iter().enumerate() {
            let d = (*level).max(1);
            self.rect(
                49 + i as i32 * 6,
                195 - d,
                4,
                d * 2 + 1,
                4,
                if flash { INK } else { MINT },
            );
        }
        self.rect(24, 258, 432, 164, 34, PANEL);
        if pairing {
            self.label(
                &format!("{}   /   {}", s.name, s.ip),
                40,
                276,
                400,
                17,
                WHITE,
                true,
            );
            self.label(
                &format!("{}  {}", &s.code[..3], &s.code[3..]),
                40,
                305,
                400,
                40,
                MINT,
                true,
            );
            self.label(
                "Подтверждайте только при совпадении кода",
                40,
                373,
                400,
                15,
                DIM,
                true,
            );
        } else if s.connected
            && h.details
            && let Some(d) = &s.diagnostics
        {
            let xor = s.recovered.saturating_sub(d.after_request);
            let retry = if d.retry_enabled {
                d.after_request.to_string()
            } else {
                "Выкл.".to_owned()
            };
            let rows = [
                ("Колебания сети", format!("{} мс", d.jitter)),
                ("Восстановлено XOR", xor.to_string()),
                ("После запроса", retry),
                ("Переполнения", d.overflows.to_string()),
                ("Опустошения", d.underruns.to_string()),
                ("Сбои Android", d.xruns.to_string()),
            ];
            for (i, (label, value)) in rows.iter().enumerate() {
                let x = 44 + (i % 2) as i32 * 202;
                let y = 269 + (i / 2) as i32 * 48;
                self.label(label, x, y, 191, 14, DIM, false);
                self.label(value, x, y + 18, 191, 17, MINT, false);
            }
        } else if s.connected {
            self.label(&s.name, 44, 274, 390, 23, WHITE, false);
            self.label(
                &format!(
                    "{}   ·   Пинг {} мс   ·   Восстановлено {}",
                    s.ip, s.rtt, s.recovered
                ),
                44,
                308,
                385,
                14,
                MINT,
                false,
            );
            let missing = s.lost.saturating_add(s.recovered);
            let per_packet = 100. / s.received.saturating_add(missing).max(1) as f64;
            let values = [
                ["Игры", "Видео", "Музыка", "Авто"][s.mode as usize].to_owned(),
                format!("{} мс", s.buffer),
                format!("{:.3} %", missing as f64 * per_packet),
                format!("{:.3} %", s.lost as f64 * per_packet),
            ];
            for (i, (label, value)) in ["Режим", "Буфер", "Потери до", "После"]
                .iter()
                .zip(values.iter())
                .enumerate()
            {
                let x = 44 + i as i32 * 100;
                self.label(label, x, 347, 99, 14, DIM, false);
                self.label(value, x, 369, 99, 18, WHITE, false);
            }
        } else {
            self.label(
                if s.listening {
                    "Ожидаем телефон"
                } else {
                    "Передача отключена"
                },
                44,
                279,
                390,
                23,
                WHITE,
                false,
            );
            self.label(
                if s.listening {
                    "Откройте AudioSwap на телефоне"
                } else {
                    "Нажмите «Запустить» для подключения"
                },
                44,
                324,
                390,
                17,
                DIM,
                false,
            );
            let name = format!(
                "Имя ПК   /   {}",
                env::var("COMPUTERNAME").unwrap_or_default()
            );
            self.label(
                if s.message.is_empty() {
                    &name
                } else {
                    &s.message
                },
                44,
                366,
                390,
                16,
                MINT,
                false,
            );
        }
        self.rect(24, 442, 210, 54, 24, MINT);
        self.rect(246, 442, 210, 54, 24, PANEL);
        self.label(
            if pairing {
                "Код совпадает"
            } else if s.listening {
                "Остановить"
            } else {
                "Запустить"
            },
            24,
            457,
            210,
            17,
            INK,
            true,
        );
        self.label(
            if pairing {
                "Отклонить"
            } else if h.clicks > 0 {
                "Тест идёт…"
            } else {
                "Тест синхронизации"
            },
            246,
            458,
            210,
            16,
            if pairing || s.connected { WHITE } else { DIM },
            true,
        );
        self.label(&format!("IP    {}", h.ip), 18, 515, 444, 14, DIM, true);
        if s.connected && s.diagnostics.is_some() {
            self.label("Доверенные устройства   ›", 15, 552, 235, 15, MINT, true);
            self.label(
                if h.details {
                    "‹   К соединению"
                } else {
                    "Диагностика   ›"
                },
                250,
                552,
                211,
                15,
                MINT,
                true,
            );
        } else {
            self.label("Доверенные устройства   ›", 24, 552, 432, 16, MINT, true);
        }
    }
}
unsafe fn icon() -> HICON {
    LoadIconW(GetModuleHandleW(null_mut()), 1usize as _)
}
unsafe fn tray(hwnd: HWND, action: NOTIFY_ICON_MESSAGE) {
    let mut info = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
        uCallbackMessage: TRAY,
        hIcon: icon(),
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
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            tray(hwnd, NIM_ADD);
            SetTimer(hwnd, 1, 60, None);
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
            let x = (lp & 65535) as i32;
            let y = ((lp >> 16) & 65535) as i32;
            if (442..496).contains(&y) && ((24..234).contains(&x) || (246..456).contains(&x)) {
                with_host(|h| {
                    let s = h.app.status();
                    let left = x < 240;
                    if !s.code.is_empty() {
                        if s.code == h.code {
                            h.app
                                .answer
                                .store(if left { 1 } else { 2 }, Ordering::Release);
                        }
                    } else if left {
                        h.toggle()
                    } else if s.connected && h.clicks == 0 {
                        h.clicks = 3;
                        h.next = Instant::now() + Duration::from_millis(350);
                    }
                });
            } else if (535..591).contains(&y) {
                let show_devices = with_host(|h| {
                    let s = h.app.status();
                    if x >= 250 && s.connected && s.diagnostics.is_some() {
                        h.details = !h.details;
                        false
                    } else {
                        true
                    }
                });
                if show_devices {
                    menu(hwnd, true);
                }
            }
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let buffer = CreateCompatibleDC(dc);
            let bitmap = CreateCompatibleBitmap(dc, W, H);
            let previous = SelectObject(buffer, bitmap);
            SetBkMode(buffer, TRANSPARENT as i32);
            SelectObject(buffer, GetStockObject(NULL_PEN));
            with_host(|h| Canvas(buffer).draw(h));
            BitBlt(dc, 0, 0, W, H, buffer, 0, 0, SRCCOPY);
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
            hIcon: icon(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut bounds = RECT {
            left: 0,
            top: 0,
            right: W,
            bottom: H,
        };
        AdjustWindowRect(&mut bounds, style, 0);
        let hwnd = CreateWindowExW(
            0,
            class,
            w!("AudioSwap 0.2.0"),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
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
