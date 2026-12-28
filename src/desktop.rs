//! Windows message loop independent from egui: global keys, tray, and save toasts.
use crate::{
    config::Config,
    engine::{Command, Event, Status},
    hotkeys, monitors,
};
use eframe::egui;
use std::{
    mem,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateMutexW, ReleaseMutex},
    },
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT},
        Shell::*,
        WindowsAndMessaging::*,
    },
};

use hotkeys::Binding;
const REKEY: u32 = WM_APP + 6;
const TRAY: u32 = WM_APP + 1;
const OPEN: u32 = WM_APP + 2;
const HIDE: u32 = WM_APP + 3;
const STOP: u32 = WM_APP + 4;
const EXIT: u32 = WM_APP + 5;
// Keep the original IPC identifiers so earlier releases share the single instance.
const CLASS: &str = "ReplayLite.Desktop.3";
const OWNER_TITLE: &str = "Replay Lite Background";
const EVENT_TIMER: usize = 1;
const TOAST_TIMER: usize = 2;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub enum DesktopEvent {
    Engine(Event),
    Config(Config),
    ConfirmMonitor(usize, monitors::Monitor, Instant),
    Exit,
    HotkeyError(String),
    Captured(Binding),
    Rebound(usize, Result<Binding, String>),
}
#[derive(Default)]
pub struct Metrics {
    pub registered: AtomicU32,
    pub shortcuts: AtomicU32,
    pub saved: AtomicU32,
    pub toasts: AtomicU32,
    pub placement_ok: AtomicBool,
    pub focus_ok: AtomicBool,
}
pub struct Desktop {
    pub events: Receiver<DesktopEvent>,
    changes: Sender<(usize, Binding)>,
    pub listening: Arc<AtomicBool>,
    pub metrics: Arc<Metrics>,
    hwnd: usize,
    tray_available: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
struct State {
    changes: Receiver<(usize, Binding)>,
    listening: Arc<AtomicBool>,
    keys: [Binding; 4],
    ids: [i32; 4],
    owner: HWND,
    popup: HWND,
    main: HWND,
    probe: HWND,
    commands: Sender<Command>,
    incoming: Receiver<Event>,
    outgoing: Sender<DesktopEvent>,
    config: Arc<Mutex<Config>>,
    status: Arc<Mutex<Status>>,
    context: egui::Context,
    metrics: Arc<Metrics>,
    icon: HICON,
    tray_available: Arc<AtomicBool>,
    taskbar_created: u32,
    tray_version4: bool,
    next_tray_retry: Instant,
    timer_interval: u32,
}
impl State {
    unsafe fn bind(&mut self, i: usize, key: Binding) -> Result<Binding, String> {
        if i >= 4 || !key.valid() {
            return Err("Недопустимая клавиша".into());
        }
        if self
            .keys
            .iter()
            .enumerate()
            .any(|(j, &k)| j != i && k == key)
        {
            return Err(format!(
                "{} уже используется в xivReplay. Выбери другое сочетание.",
                key.label()
            ));
        }
        let old = self.ids[i];
        let active = self.metrics.registered.load(Ordering::Acquire) & (1 << i) != 0;
        if active && self.keys[i] == key {
            return Ok(key);
        }
        // Reserve the replacement first. A conflict leaves the previous registration intact.
        let id = if !active {
            old
        } else if old <= 4 {
            old + 4
        } else {
            old - 4
        };
        if RegisterHotKey(self.owner, id, key.mods | MOD_NOREPEAT, key.key) == 0 {
            return Err(format!(
                "{} занято или недоступно (Windows {}).",
                key.label(),
                GetLastError()
            ));
        }
        if active && UnregisterHotKey(self.owner, old) == 0 {
            UnregisterHotKey(self.owner, id);
            return Err("Не удалось снять прежнее сочетание.".into());
        }
        self.ids[i] = id;
        self.keys[i] = key;
        self.metrics.registered.fetch_or(1 << i, Ordering::Release);
        Ok(key)
    }
    unsafe fn rekey(&mut self) {
        while let Ok((i, key)) = self.changes.try_recv() {
            if i >= 2 {
                continue;
            }
            let result = self.bind(i, key);
            if result.is_ok() {
                self.config.lock().unwrap().shortcuts[i] = key;
                self.add_tray_icon();
            }
            self.emit(DesktopEvent::Rebound(i, result));
        }
    }
    unsafe fn shortcut(&mut self, id: usize) {
        if let Some(i) = self.ids.iter().position(|&n| n as usize == id) {
            if self.listening.load(Ordering::Acquire) && GetForegroundWindow() == self.main {
                self.emit(DesktopEvent::Captured(self.keys[i]));
            } else {
                self.action(i + 1);
            }
        }
    }

    fn emit(&self, event: DesktopEvent) {
        let _ = self.outgoing.send(event);
        self.context.request_repaint();
    }
    unsafe fn open(&self) {
        if !self.main.is_null() {
            self.context
                .send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ShowWindowAsync(self.main, SW_RESTORE);
            SetForegroundWindow(self.main);
            self.context.request_repaint();
        }
    }
    unsafe fn hide(&self) {
        if !self.main.is_null() {
            ShowWindowAsync(self.main, SW_MINIMIZE);
            if self.tray_available.load(Ordering::Acquire) {
                ShowWindowAsync(self.main, SW_HIDE);
            }
        }
    }
    fn notification_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.owner,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: TRAY,
            hIcon: self.icon,
            ..NOTIFYICONDATAW::default()
        };
        let tip = wide(&format!(
            "xivReplay · {} — откат · {} — запись",
            self.keys[0].label(),
            self.keys[1].label()
        ));
        data.szTip[..tip.len()].copy_from_slice(&tip);
        data
    }

    unsafe fn add_tray_icon(&mut self) -> bool {
        let mut data = self.notification_data();
        let added = !self.icon.is_null()
            && (Shell_NotifyIconW(NIM_MODIFY, &data) != 0
                || Shell_NotifyIconW(NIM_ADD, &data) != 0);
        if self.tray_available.swap(added, Ordering::AcqRel) != added {
            self.context.request_repaint();
        }
        if added {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            self.tray_version4 = Shell_NotifyIconW(NIM_SETVERSION, &data) != 0;
        } else {
            self.next_tray_retry = Instant::now() + Duration::from_secs(2);
        }
        added
    }

    unsafe fn tick(&mut self) {
        self.pump();
        if !self.tray_available.load(Ordering::Relaxed) && Instant::now() >= self.next_tray_retry {
            self.add_tray_icon();
        }
        let interval = {
            let status = self.status.lock().unwrap();
            if status.active || status.recovering || status.connecting {
                50
            } else {
                250
            }
        };
        if interval != self.timer_interval && SetTimer(self.owner, EVENT_TIMER, interval, None) != 0
        {
            self.timer_interval = interval;
        }
    }

    unsafe fn toast(&mut self, title: &str, body: &str) {
        if self.popup.is_null() {
            return;
        }
        SetWindowTextW(self.popup, wide(&format!("{title}\n{body}")).as_ptr());
        let cfg = self.config.lock().unwrap().clone();
        TOAST_ACCENT.set(native_accent(cfg.accent));
        let monitor = monitors::enumerate().ok().and_then(|ms| {
            ms.into_iter()
                .find(|m| m.adapter == cfg.adapter && m.output == cfg.output)
        });
        let handle = if let Some(m) = monitor {
            MonitorFromPoint(
                POINT {
                    x: (m.rect[0] + m.rect[2]) / 2,
                    y: (m.rect[1] + m.rect[3]) / 2,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        } else {
            MonitorFromWindow(self.main, MONITOR_DEFAULTTOPRIMARY)
        };
        let mut info: MONITORINFO = mem::zeroed();
        info.cbSize = mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(handle, &mut info) == 0 {
            return;
        }
        let r = info.rcWork;
        let dpi = GetDpiForWindow(if self.main.is_null() {
            self.popup
        } else {
            self.main
        })
        .max(96) as i32;
        let width = (360 * dpi / 96).min(r.right - r.left - 32);
        let height = 102 * dpi / 96;
        let before = GetForegroundWindow();
        SetWindowPos(
            self.popup,
            HWND_TOPMOST,
            r.right - width - 16,
            r.top + 16,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        InvalidateRect(self.popup, null(), 1);
        UpdateWindow(self.popup);
        if SetTimer(self.popup, TOAST_TIMER, 4000, None) == 0 {
            ShowWindow(self.popup, SW_HIDE);
            return;
        }
        let mut actual: RECT = mem::zeroed();
        GetWindowRect(self.popup, &mut actual);
        self.metrics.placement_ok.store(
            actual.right == r.right - 16 && actual.top == r.top + 16,
            Ordering::Relaxed,
        );
        self.metrics
            .focus_ok
            .store(before == GetForegroundWindow(), Ordering::Relaxed);
        self.metrics.toasts.fetch_add(1, Ordering::Relaxed);
    }
    unsafe fn pump(&mut self) {
        while let Ok(event) = self.incoming.try_recv() {
            match &event {
                Event::Saved(path) => {
                    let replay = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .starts_with("Replay-");
                    let show = show_save_toast(replay, self.config.lock().unwrap().replay_overlay);
                    if show {
                        self.toast(
                            if replay {
                                "Откат сохранён"
                            } else {
                                "Запись сохранена"
                            },
                            &path.file_name().unwrap_or_default().to_string_lossy(),
                        );
                    }
                    self.metrics.saved.fetch_add(1, Ordering::Relaxed);
                }
                Event::Error(error) => self.toast("xivReplay · ошибка", error),
                Event::Warning(message) => self.toast("xivReplay", message),
                Event::Info(_) => {}
            }
            self.emit(DesktopEvent::Engine(event));
        }
    }
    unsafe fn action(&mut self, id: usize) {
        match id {
            1 => {
                self.metrics.shortcuts.fetch_add(1, Ordering::Relaxed);
                let _ = self.commands.send(Command::Replay);
            }
            2 => {
                let cfg = self.config.lock().unwrap().clone();
                let _ = self.commands.send(Command::Record(cfg));
            }
            3 | 4 => {
                if self.status.lock().unwrap().recording {
                    self.toast("Сначала заверши запись", "Затем можно переключить монитор");
                    return;
                }
                if let Some(m) = monitors::enumerate()
                    .ok()
                    .and_then(|ms| ms.into_iter().nth(id - 3))
                {
                    let status = self.status.lock().unwrap().clone();
                    let cfg = {
                        let mut cfg = self.config.lock().unwrap();
                        if !cfg.window_mode && (cfg.adapter, cfg.output) == (m.adapter, m.output) {
                            return;
                        }
                        if status.buffering
                            || status.active
                            || status.recovering
                            || status.connecting
                        {
                            drop(cfg);
                            if GetForegroundWindow() != self.main {
                                self.toast(
                                    "Буфер будет сброшен",
                                    "Подтверди смену экрана в xivReplay",
                                );
                            }
                            self.emit(DesktopEvent::ConfirmMonitor(id - 3, m, Instant::now()));
                            return;
                        }
                        cfg.window = None;
                        cfg.window_identity = None;
                        cfg.window_mode = false;
                        cfg.adapter = m.adapter;
                        cfg.output = m.output;
                        cfg.clone()
                    };
                    if let Err(error) = cfg.save() {
                        self.emit(DesktopEvent::Engine(Event::Warning(format!(
                            "Не удалось сохранить выбор монитора. {error:#}"
                        ))));
                    }
                    self.emit(DesktopEvent::Config(cfg));
                } else {
                    self.toast("Монитор недоступен", "Проверь, подключён ли экран");
                }
            }
            10 => self.open(),
            11 => {
                let cfg = self.config.lock().unwrap().clone();
                let _ = self.commands.send(Command::Buffer(cfg));
            }
            12 => {
                self.open();
                self.emit(DesktopEvent::Exit);
            }
            _ => {}
        }
    }
}
#[path = "tray_menu.rs"]
mod tray_menu;

fn show_save_toast(replay: bool, replay_overlay: bool) -> bool {
    !replay || replay_overlay
}

#[test]
fn overlay_switch_only_silences_replay_confirmation() {
    assert!(!show_save_toast(true, false));
    assert!(show_save_toast(true, true));
    assert!(show_save_toast(false, false));
}

fn native_accent(rgb: [u8; 3]) -> u32 {
    let [r, g, b] = crate::config::readable_accent(rgb);
    u32::from_le_bytes([r, g, b, 0])
}
// Nested WM_PAINT must not borrow the controller while a toast is being shown.
thread_local! {
    static TOAST_ACCENT:std::cell::Cell<u32>=std::cell::Cell::new(native_accent(crate::config::DEFAULT_ACCENT));
}
unsafe fn paint_toast(hwnd: HWND) {
    let mut text = [0u16; 2048];
    let n = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
    let text = String::from_utf16_lossy(&text[..n.max(0) as usize]);
    let (title_text, body_text) = text.split_once('\n').unwrap_or((&text, ""));
    let mut paint: PAINTSTRUCT = mem::zeroed();
    let dc = BeginPaint(hwnd, &mut paint);
    let mut r: RECT = mem::zeroed();
    GetClientRect(hwnd, &mut r);
    let brush = CreateSolidBrush(0x001d1919);
    FillRect(dc, &r, brush);
    DeleteObject(brush);
    let scale = GetDpiForWindow(hwnd).max(96) as i32;
    SetBkMode(dc, TRANSPARENT as i32);
    let font = CreateFontW(
        -18 * scale / 96,
        0,
        0,
        0,
        600,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        CLEARTYPE_QUALITY as u32,
        0,
        wide("Segoe UI").as_ptr(),
    );
    let old = SelectObject(dc, font);
    SetTextColor(dc, TOAST_ACCENT.get());
    let mut title = RECT {
        left: 18,
        top: 14,
        right: r.right - 16,
        bottom: 44 * scale / 96,
    };
    DrawTextW(
        dc,
        wide(title_text).as_ptr(),
        -1,
        &mut title,
        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    let small = CreateFontW(
        -13 * scale / 96,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        CLEARTYPE_QUALITY as u32,
        0,
        wide("Segoe UI").as_ptr(),
    );
    SelectObject(dc, small);
    SetTextColor(dc, 0x00eeeeee);
    let mut body = RECT {
        left: 18,
        top: 48 * scale / 96,
        right: r.right - 16,
        bottom: r.bottom - 10,
    };
    DrawTextW(
        dc,
        wide(body_text).as_ptr(),
        -1,
        &mut body,
        DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    SelectObject(dc, old);
    DeleteObject(font);
    DeleteObject(small);
    EndPaint(hwnd, &paint);
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Painting and nested menu loops must not borrow the controller state:
    // SetWindowPos/TrackPopupMenu can synchronously reenter this procedure.
    match msg {
        WM_MEASUREITEM | WM_DRAWITEM if wp == 0 && lp != 0 => {
            if tray_menu::handle(msg, lp) {
                return 1;
            }
        }
        WM_PAINT => {
            paint_toast(hwnd);
            return 0;
        }
        WM_TIMER if wp == TOAST_TIMER => {
            KillTimer(hwnd, TOAST_TIMER);
            ShowWindow(hwnd, SW_HIDE);
            return 0;
        }
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        STOP => {
            EndMenu();
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    if msg < 0xc000
        && !matches!(
            msg,
            WM_HOTKEY | REKEY | WM_TIMER | OPEN | HIDE | TRAY | EXIT
        )
    {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    if data.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg >= 0xc000 {
        if msg == (*data).taskbar_created {
            if !(*data).add_tray_icon() {
                (*data).open();
                (*data).emit(DesktopEvent::Engine(Event::Warning(
                    "Значок xivReplay в трее временно недоступен. Окно открыто.".into(),
                )));
            }
            return 0;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == TRAY {
        let version4 = (*data).tray_version4;
        let event = (lp & 0xffff) as u32;
        if (version4 && event == WM_CONTEXTMENU) || (!version4 && event == WM_RBUTTONUP) {
            let status = (*data).status.lock().unwrap().clone();
            let accent = native_accent((*data).config.lock().unwrap().accent);
            let chosen = tray_menu::show(hwnd, (*data).keys, status, (*data).icon, accent);
            if chosen == 0 {
                Shell_NotifyIconW(NIM_SETFOCUS, &(*data).notification_data());
            } else {
                (*data).action(chosen);
            }
        } else if (version4 && matches!(event, NIN_SELECT | NIN_KEYSELECT))
            || (!version4 && event == WM_LBUTTONDBLCLK)
        {
            (*data).open();
        }
        return 0;
    }
    match msg {
        WM_HOTKEY => (*data).shortcut(wp),
        REKEY => (*data).rekey(),
        WM_TIMER if wp == EVENT_TIMER => (*data).tick(),
        OPEN => (*data).open(),
        HIDE => (*data).hide(),
        EXIT => (*data).action(12),
        _ => {}
    }
    0
}

unsafe fn tray_icon(instance: HINSTANCE) -> HICON {
    let size = GetSystemMetrics(SM_CXSMICON).max(16);
    let resource_id = std::ptr::without_provenance::<u16>(1);
    let icon = LoadImageW(
        instance,
        resource_id,
        IMAGE_ICON,
        size,
        size,
        LR_DEFAULTCOLOR,
    );
    if !icon.is_null() {
        return icon;
    }
    // Builds without a resource compiler still include the window artwork.
    #[repr(align(4))]
    struct AlignedPng<const N: usize>([u8; N]);
    let png = AlignedPng(*include_bytes!("../distribution/assets/xivReplay.png"));
    CreateIconFromResourceEx(
        png.0.as_ptr(),
        png.0.len() as u32,
        1,
        0x0003_0000,
        size,
        size,
        LR_DEFAULTCOLOR,
    )
}

impl Desktop {
    pub fn new(
        main: usize,
        commands: Sender<Command>,
        incoming: Receiver<Event>,
        config: Arc<Mutex<Config>>,
        status: Arc<Mutex<Status>>,
        context: egui::Context,
        probe: bool,
    ) -> Self {
        let (outgoing, events) = mpsc::channel();
        let (changes, change_rx) = mpsc::channel();
        let listening = Arc::new(AtomicBool::new(false));
        let capture_key = listening.clone();
        let [replay, record] = config.lock().unwrap().shortcuts;
        let (ready, ready_rx) = mpsc::sync_channel(1);
        let metrics = Arc::new(Metrics::default());
        let m = metrics.clone();
        let tray_available = Arc::new(AtomicBool::new(false));
        let tray_status = tray_available.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let should_stop = stopping.clone();
        let thread = thread::spawn(move || unsafe {
            let mut state = Box::new(State {
                changes: change_rx,
                listening: capture_key,
                keys: [replay, record, hotkeys::MONITORS[0], hotkeys::MONITORS[1]],
                ids: [1, 2, 3, 4],
                owner: null_mut(),
                popup: null_mut(),
                main: main as HWND,
                probe: null_mut(),
                commands,
                incoming,
                outgoing,
                config,
                status,
                context,
                metrics: m,
                icon: null_mut(),
                tray_available: tray_status,
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                tray_version4: false,
                next_tray_retry: Instant::now(),
                timer_interval: 250,
            });
            let instance = GetModuleHandleW(null());
            let class = wide(CLASS);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..mem::zeroed()
            };
            RegisterClassW(&wc);
            state.owner = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                wide(OWNER_TITLE).as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if state.owner.is_null() {
                let error = format!("Фоновое окно Windows не создалось: {}", GetLastError());
                state.emit(DesktopEvent::HotkeyError(error));
                let _ = ready.send(0);
                while !should_stop.load(Ordering::Acquire) {
                    match state.incoming.recv_timeout(Duration::from_millis(250)) {
                        Ok(event) => state.emit(DesktopEvent::Engine(event)),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
                return;
            }
            state.popup = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                class.as_ptr(),
                wide("xivReplay Notification").as_ptr(),
                WS_POPUP,
                0,
                0,
                360,
                102,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if !state.popup.is_null() {
                SetLayeredWindowAttributes(state.popup, 0, 255, LWA_ALPHA);
            }
            let data = &mut *state as *mut State as isize;
            SetWindowLongPtrW(state.owner, GWLP_USERDATA, data);
            for (i, key) in state.keys.into_iter().enumerate() {
                if let Err(message) = state.bind(i, key) {
                    state.emit(DesktopEvent::HotkeyError(message));
                }
            }
            state.icon = tray_icon(instance);
            let own_icon = !state.icon.is_null();
            if !own_icon {
                state.icon = LoadIconW(null_mut(), IDI_APPLICATION);
            }
            if !state.add_tray_icon() {
                state.emit(DesktopEvent::Engine(Event::Warning(
                    "Значок в трее пока недоступен. Повторяю подключение.".into(),
                )));
            }
            SetTimer(state.owner, EVENT_TIMER, state.timer_interval, None);
            if probe {
                state.probe = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    wide("STATIC").as_ptr(),
                    wide("xivReplay — тест Ctrl+Shift+S").as_ptr(),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    120,
                    120,
                    500,
                    180,
                    null_mut(),
                    null_mut(),
                    instance,
                    null(),
                );
                SetForegroundWindow(state.probe);
            }
            let _ = ready.send(state.owner as usize);
            let mut msg: MSG = mem::zeroed();
            while !should_stop.load(Ordering::Acquire)
                && GetMessageW(&mut msg, null_mut(), 0, 0) > 0
            {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            for id in state.ids {
                UnregisterHotKey(state.owner, id);
            }
            Shell_NotifyIconW(NIM_DELETE, &state.notification_data());
            state.tray_available.store(false, Ordering::Release);
            KillTimer(state.owner, EVENT_TIMER);
            if !state.probe.is_null() {
                DestroyWindow(state.probe);
            }
            if !state.popup.is_null() {
                DestroyWindow(state.popup);
            }
            DestroyWindow(state.owner);
            if own_icon {
                DestroyIcon(state.icon);
            }
        });
        Self {
            events,
            metrics,
            changes,
            listening,
            hwnd: ready_rx.recv().unwrap_or(0),
            tray_available,
            stopping,
            thread: Some(thread),
        }
    }
    pub fn rebind(&self, i: usize, key: Binding) -> bool {
        self.hwnd != 0
            && self.changes.send((i, key)).is_ok()
            && unsafe { PostMessageW(self.hwnd as HWND, REKEY, 0, 0) != 0 }
    }
    pub fn hide(&self) {
        unsafe {
            if self.hwnd != 0 {
                PostMessageW(self.hwnd as HWND, HIDE, 0, 0);
            }
        }
    }

    pub fn can_hide(&self) -> bool {
        self.tray_available.load(Ordering::Acquire)
    }
}
#[cfg(test)]
impl Desktop {
    pub fn for_layout() -> Self {
        Self {
            events: std::sync::mpsc::channel().1,
            changes: std::sync::mpsc::channel().0,
            listening: Default::default(),
            metrics: Default::default(),
            hwnd: 0,
            tray_available: Arc::new(AtomicBool::new(true)),
            stopping: Default::default(),
            thread: None,
        }
    }
}
impl Drop for Desktop {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        unsafe {
            if self.hwnd != 0 {
                PostMessageW(self.hwnd as HWND, STOP, 0, 0);
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
pub fn background_test() -> anyhow::Result<()> {
    use crate::{audio::Levels, config, engine::Engine};
    use std::time::{Duration, Instant};
    let root = config::data_dir()
        .join("test")
        .join(format!("background-{}", config::unique()));
    std::fs::create_dir_all(&root)?;
    let cfg = Config {
        seconds: 600,
        folder: root.to_string_lossy().into(),
        ..Config::load()
    };
    let levels = Arc::new(Levels::default());
    levels.set(cfg.desktop_gain, cfg.mic_gain);
    let mut engine = Engine::start(levels);
    let (_, placeholder) = mpsc::channel();
    let incoming = mem::replace(&mut engine.events, placeholder);
    let desktop = Desktop::new(
        0,
        engine.commands.clone(),
        incoming,
        Arc::new(Mutex::new(cfg.clone())),
        engine.status_source(),
        egui::Context::default(),
        true,
    );
    anyhow::ensure!(
        desktop.metrics.registered.load(Ordering::Relaxed) & 1 != 0,
        "Ctrl+Shift+S registration failed"
    );
    engine.commands.send(Command::Buffer(cfg))?;
    let deadline = Instant::now() + Duration::from_secs(90);
    let report = config::data_dir().join("background-test.txt");
    std::fs::write(&report, "READY: focus the 'xivReplay — тест Ctrl+Shift+S' window and press Ctrl+Shift+S; no egui update loop is running.\n")?;
    while desktop.metrics.saved.load(Ordering::Relaxed) == 0 {
        while let Ok(event) = desktop.events.try_recv() {
            if let DesktopEvent::Engine(Event::Error(error)) = event {
                anyhow::bail!("{error}");
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "No real Ctrl+Shift+S received within 90 seconds"
        );
        thread::sleep(Duration::from_millis(50));
    }
    anyhow::ensure!(
        desktop.metrics.shortcuts.load(Ordering::Relaxed) > 0,
        "No WM_HOTKEY received"
    );
    anyhow::ensure!(
        desktop.metrics.toasts.load(Ordering::Relaxed) > 0
            && desktop.metrics.placement_ok.load(Ordering::Relaxed),
        "Toast is missing or is not top right"
    );
    anyhow::ensure!(
        desktop.metrics.focus_ok.load(Ordering::Relaxed),
        "Toast stole foreground focus"
    );
    let clip = std::fs::read_dir(&root)?
        .filter_map(|x| x.ok())
        .map(|x| x.path())
        .find(|p| p.extension().is_some_and(|x| x == "mp4"))
        .ok_or_else(|| anyhow::anyhow!("No saved MP4"))?;
    let decoded = config::command("ffmpeg.exe")
        .args(["-hide_banner", "-v", "error", "-nostdin", "-i"])
        .arg(&clip)
        .args(["-f", "null", "-"])
        .output()?;
    anyhow::ensure!(
        decoded.status.success() && decoded.stderr.is_empty(),
        "Saved MP4 decode failed: {}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    std::fs::write(&report, format!("PASS: real Ctrl+Shift+S / WM_HOTKEY -> replay saved without any egui polling; top-right native toast shown, no focus change; full MP4 decode. Registered mask: {}. File: {}\n", desktop.metrics.registered.load(Ordering::Relaxed), clip.display()))?;
    thread::sleep(Duration::from_secs(5));
    drop(engine);
    drop(desktop);
    Ok(())
}

pub struct Instance(HANDLE);
pub fn request_exit() {
    unsafe {
        let owner = find_owner();
        if !owner.is_null() {
            PostMessageW(owner, EXIT, 0, 0);
        }
    }
}
unsafe fn find_owner() -> HWND {
    FindWindowW(wide(CLASS).as_ptr(), wide(OWNER_TITLE).as_ptr())
}
impl Instance {
    pub fn acquire() -> Option<Self> {
        unsafe {
            let handle = CreateMutexW(null(), 1, wide("Local\\ReplayLite.Instance.3").as_ptr());
            if handle.is_null() {
                return Some(Self(handle));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                if crate::startup::background() {
                    return None;
                }
                // A second launch may beat the first instance to creating its tray window.
                for _ in 0..20 {
                    let owner = find_owner();
                    if !owner.is_null() {
                        let mut pid = 0;
                        GetWindowThreadProcessId(owner, &mut pid);
                        if pid != 0 {
                            AllowSetForegroundWindow(pid);
                        }
                        PostMessageW(owner, OPEN, 0, 0);
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                None
            } else {
                Some(Self(handle))
            }
        }
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn desktop_window_routes_hotkeys_and_engine_events_without_a_ui() -> anyhow::Result<()> {
        let (commands, command_rx) = mpsc::channel();
        let (engine, incoming) = mpsc::channel();
        let settings = Arc::new(Mutex::new(Config::default()));
        let desktop = Desktop::new(
            0,
            commands,
            incoming,
            settings.clone(),
            Arc::new(Mutex::new(Status::default())),
            egui::Context::default(),
            false,
        );
        anyhow::ensure!(desktop.hwnd != 0, "Desktop message window creation failed");

        // Address only this instance's window. No physical input or Explorer restart.
        let window = desktop.hwnd as HWND;
        unsafe {
            anyhow::ensure!(PostMessageW(window, WM_HOTKEY, 1, 0) != 0);
            let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            anyhow::ensure!(taskbar_created != 0);
            anyhow::ensure!(PostMessageW(window, taskbar_created, 0, 0) != 0);
        }
        assert!(matches!(
            command_rx.recv_timeout(Duration::from_secs(2))?,
            Command::Replay
        ));

        // Use uncommon keys to avoid triggering any user applications.
        let change = |i: usize, key: Binding| -> anyhow::Result<bool> {
            anyhow::ensure!(desktop.rebind(i, key));
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                let event = desktop
                    .events
                    .recv_timeout(until.saturating_duration_since(Instant::now()))?;
                if let DesktopEvent::Rebound(index, result) = event {
                    assert_eq!(i, index);
                    return Ok(result.is_ok());
                }
            }
        };
        let candidate = |key| Binding { mods: 7, key };
        let original = desktop.metrics.registered.load(Ordering::Acquire);
        let id = |i: usize| {
            if original & (1 << i) != 0 {
                i + 5
            } else {
                i + 1
            }
        };
        assert!(change(0, candidate(132))?);
        assert!(change(1, candidate(133))?);
        assert!(!change(0, candidate(133))?);
        assert!(!change(1, hotkeys::MONITORS[0])?);
        unsafe {
            // Reserve a third key on another thread, then verify both old bindings survive.
            anyhow::ensure!(RegisterHotKey(null_mut(), 89, 7, 134) != 0);
            let accepted = change(0, candidate(134));
            UnregisterHotKey(null_mut(), 89);
            assert!(!accepted?);
            for vk in [132, 133] {
                assert_eq!(RegisterHotKey(null_mut(), 89, 7, vk), 0);
            }
            assert_ne!(PostMessageW(window, WM_HOTKEY, id(0), 0), 0);
            assert_ne!(PostMessageW(window, WM_HOTKEY, id(1), 0), 0);
        }
        assert!(matches!(
            command_rx.recv_timeout(Duration::from_secs(2))?,
            Command::Replay
        ));
        match command_rx.recv_timeout(Duration::from_secs(2))? {
            Command::Record(cfg) => assert_eq!(cfg.shortcuts, [candidate(132), candidate(133)]),
            _ => anyhow::bail!("wrong record shortcut"),
        }
        assert!(change(0, candidate(134))?);
        unsafe {
            anyhow::ensure!(RegisterHotKey(null_mut(), 89, 7, 132) != 0);
            UnregisterHotKey(null_mut(), 89);
        }
        settings.lock().unwrap().replay_overlay = false;
        engine.send(Event::Saved("Replay-test.mp4".into()))?;
        engine.send(Event::Info("test".into()))?;
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let event = desktop
                .events
                .recv_timeout(until.saturating_duration_since(Instant::now()))?;
            if matches!(event, DesktopEvent::Engine(Event::Info(ref text)) if text == "test") {
                break;
            }
        }
        assert_eq!(desktop.metrics.saved.load(Ordering::Relaxed), 1);
        assert_eq!(desktop.metrics.toasts.load(Ordering::Relaxed), 0);
        // Closing the desktop transport must not wait for the sender to drop.
        drop(desktop);
        assert!(engine.send(Event::Info("closed".into())).is_err());
        Ok(())
    }
}
