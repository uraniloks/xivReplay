use crate::{
    audio::{self, Levels},
    config::{self, Config, Encoder},
    desktop::{Desktop, DesktopEvent},
    engine::{Command, Engine, Event, Status},
    monitors::{self, Monitor},
    quality::{clip_megabytes, Quality},
};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Frame, Margin, RichText, Stroke, TextStyle,
};
use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering, mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

#[path = "controls.rs"]
mod controls;
#[path = "gallery.rs"]
mod gallery;
#[path = "picker.rs"]
mod picker;
use controls::{glyph, nav, rule, Glyph};
use egui::{pos2, vec2};

const BACKGROUND: Color32 = Color32::from_rgb(19, 18, 21);
const CARD: Color32 = Color32::from_rgb(28, 27, 32);
const SURFACE: Color32 = Color32::from_rgb(40, 39, 45);
const BORDER: Color32 = Color32::from_rgb(56, 54, 62);
const TEXT: Color32 = Color32::from_rgb(247, 246, 250);
const SOFT: Color32 = Color32::from_rgb(214, 211, 222);
const MUTED: Color32 = Color32::from_rgb(164, 161, 174);
fn accent(ui: &egui::Ui) -> Color32 {
    ui.visuals().hyperlink_color
}
fn tint(a: Color32, b: Color32, t: f32) -> Color32 {
    let channel = |x: u8, y: u8| (x as f32 * (1. - t) + y as f32 * t).round() as u8;
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}
const AMBER: Color32 = Color32::from_rgb(255, 207, 142);
const RED: Color32 = Color32::from_rgb(255, 124, 132);
const DANGER: Color32 = Color32::from_rgb(62, 33, 40);
#[derive(Clone, Copy)]
enum Tone {
    Info,
    Warning,
    Error,
    Success,
}
impl Tone {
    fn color(self, ui: &egui::Ui) -> Color32 {
        match self {
            Self::Info => accent(ui),
            Self::Warning => AMBER,
            Self::Error => RED,
            Self::Success => accent(ui),
        }
    }
}

enum Pending {
    Buffer(bool),
    Recording(bool),
    Monitor,
}

pub struct App {
    cfg: Config,
    engine: Engine,
    levels: Arc<Levels>,
    desktop: Desktop,
    shared_config: Arc<Mutex<Config>>,
    allow_exit: bool,
    updates: crate::updates::Updater,
    hotkey_warning: Option<String>,
    editing: Option<usize>,
    proposed: crate::hotkeys::Binding,
    binding_message: Option<(Tone, String)>,
    pending_key: bool,
    captured: Option<crate::hotkeys::Binding>,
    monitors: Vec<Monitor>,
    outputs: Vec<String>,
    inputs: Vec<String>,
    status: Status,
    notice: Option<(Tone, String)>,
    pending: Option<(Pending, Instant)>,
    save_at: Option<Instant>,
    saved: Option<PathBuf>,
    snapshot_frames: Option<u32>,
    gallery: Option<gallery::Gallery>,
    picker: Option<picker::Picker>,
    source_prompt: Option<picker::SourcePrompt>,
    settings_open: bool,
    check_receipt: bool,
    show_changes: bool,
    launch_on_login: bool,
    home_tab: usize,
    layout_scale: f32,
    logo: egui::TextureHandle,
    scenery: [egui::TextureHandle; 2],
    hwnd: usize,
    snapshot_name: &'static str,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut cfg = Config::load();
        apply_theme(&cc.egui_ctx, cfg.accent);
        let levels = Arc::new(Levels::default());
        apply_levels(&cfg, &levels);
        let (monitors, notice) = match monitors::enumerate() {
            Ok(monitors) => {
                if !cfg.auto_buffer {
                    select_available_monitor(&mut cfg, &monitors);
                }
                (monitors, None)
            }
            Err(error) => (Vec::new(), Some((Tone::Error, format!("{error:#}")))),
        };
        let migrate =
            cfg.quality == Quality::Custom && !config::data_dir().join("config.json").is_file();
        if migrate {
            if let Some(monitor) = monitors
                .iter()
                .find(|m| (m.adapter, m.output) == (cfg.adapter, cfg.output))
            {
                if let Some(preset) = Quality::PRESETS
                    .into_iter()
                    .find(|p| p.bitrate(monitor, cfg.fps, cfg.mbps, false) == cfg.mbps)
                {
                    cfg.quality = preset;
                }
            }
        }
        let icon = image::load_from_memory(include_bytes!("../assets/xivReplay.png"))
            .expect("embedded xivReplay logo")
            .into_rgba8();
        let logo = cc.egui_ctx.load_texture(
            "xivReplay",
            egui::ColorImage::from_rgba_unmultiplied(
                [icon.width() as usize, icon.height() as usize],
                icon.as_raw(),
            ),
            egui::TextureOptions::LINEAR,
        );
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let hwnd = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get() as usize),
                _ => None,
            })
            .unwrap_or(0);
        let mut engine = Engine::start(levels.clone());
        let (_, placeholder) = mpsc::channel();
        let events = std::mem::replace(&mut engine.events, placeholder);
        let snapshot = std::env::args().any(|arg| arg == "--ui-snapshot");
        if !snapshot && cfg.auto_buffer && cfg.window_mode {
            cfg.window = cfg
                .window_identity
                .as_deref()
                .and_then(crate::window::restore)
                .map(Box::new);
        }
        let shared_config = Arc::new(Mutex::new(cfg.clone()));
        let desktop = Desktop::new(
            hwnd,
            engine.commands.clone(),
            events,
            shared_config.clone(),
            engine.status_source(),
            cc.egui_ctx.clone(),
            false,
        );
        if crate::startup::background() && !desktop.can_hide() {
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        let snapshot_compact = snapshot && std::env::args().any(|arg| arg == "--compact");
        let snapshot_settings = snapshot && std::env::args().any(|arg| arg == "--settings");
        let mut app = Self {
            launch_on_login: crate::startup::enabled().unwrap_or(false),
            cfg,
            engine,
            levels,
            desktop,
            shared_config,
            monitors,
            notice,
            check_receipt: !snapshot,
            show_changes: false,
            allow_exit: false,
            updates: Default::default(),
            hotkey_warning: None,
            editing: None,
            proposed: crate::hotkeys::DEFAULTS[0],
            binding_message: None,
            pending_key: false,
            captured: None,
            outputs: audio::devices(false),
            inputs: audio::devices(true),
            status: Status::default(),
            pending: None,
            save_at: (migrate && !snapshot).then(Instant::now),
            saved: None,
            snapshot_frames: snapshot.then_some(0),
            gallery: None,
            picker: None,
            source_prompt: None,
            settings_open: snapshot_settings,
            home_tab: 0,
            layout_scale: 1.,
            logo,
            scenery: [
                controls::landscape(&cc.egui_ctx, false),
                controls::landscape(&cc.egui_ctx, true),
            ],
            hwnd,
            snapshot_name: if snapshot_compact {
                "ui-preview-compact.png"
            } else if snapshot_settings {
                "ui-preview-settings.png"
            } else {
                "ui-preview.png"
            },
        };
        if !snapshot && app.cfg.auto_buffer {
            if app.has_source() && app.selected_monitor().is_some() {
                app.capture_action(Command::Start(app.cfg.clone()), Pending::Buffer(true));
            } else {
                app.set_notice(Tone::Warning,"Источник для автозапуска недоступен. Выбери окно или экран, чтобы включить буфер.");
            }
        }
        app
    }

    fn set_notice(&mut self, tone: Tone, message: impl Into<String>) {
        self.notice = Some((tone, message.into()));
    }

    fn config_changed(&mut self) {
        apply_levels(&self.cfg, &self.levels);
        *self.shared_config.lock().unwrap() = self.cfg.clone();
        self.save_at = Some(Instant::now() + Duration::from_millis(330));
    }

    fn save_config(&mut self) {
        self.save_at = None;
        if let Err(error) = self.cfg.save() {
            self.set_notice(
                Tone::Error,
                format!("Не удалось сохранить настройки. {error:#}"),
            );
        }
    }

    fn send(&mut self, command: Command) -> bool {
        if self.engine.commands.send(command).is_ok() {
            true
        } else {
            self.set_notice(
                Tone::Error,
                "Модуль захвата остановился. Перезапусти xivReplay.",
            );
            false
        }
    }

    fn capture_action(&mut self, command: Command, pending: Pending) {
        if self.send(command) {
            let timeout = if matches!(pending, Pending::Monitor) {
                2
            } else {
                12
            };
            self.pending = Some((pending, Instant::now() + Duration::from_secs(timeout)));
        }
    }

    fn busy(&self) -> bool {
        self.pending.is_some() || self.status.connecting
    }

    fn settings_unlocked(&self) -> bool {
        !self.status.active && !self.status.recovering && !self.busy()
    }

    fn read_events(&mut self, ctx: &egui::Context) {
        self.status = self.engine.status();
        if self.pending.as_ref().is_some_and(|(pending, deadline)| {
            let settled = match pending {
                Pending::Buffer(target) => self.status.buffering == *target,
                Pending::Recording(target) => self.status.recording == *target,
                Pending::Monitor => self.status.connecting,
            };
            settled || Instant::now() >= *deadline
        }) {
            self.pending = None;
        }
        while let Ok(event) = self.desktop.events.try_recv() {
            match event {
                DesktopEvent::ConfirmMonitor(index, monitor, when) => {
                    if when.elapsed() < Duration::from_secs(60)
                        && self.status.buffering
                        && !self.status.recording
                        && self.source_prompt.is_none()
                    {
                        self.picker = None;
                        self.choose_monitor(index, &monitor, when);
                    }
                }
                DesktopEvent::Config(cfg) => {
                    self.source_prompt = None;
                    self.cfg = cfg;
                    apply_levels(&self.cfg, &self.levels);
                    self.save_at = None;
                }
                DesktopEvent::Exit => {
                    self.allow_exit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                DesktopEvent::HotkeyError(message) => self.hotkey_warning = Some(message),
                DesktopEvent::Captured(key) => self.captured = Some(key),
                DesktopEvent::Rebound(i, result) => {
                    self.pending_key = false;
                    match result {
                        Ok(key) => {
                            self.cfg.shortcuts[i] = key;
                            self.config_changed();
                            self.save_config();
                            self.binding_message = Some((
                                Tone::Success,
                                format!("{} · {}", crate::hotkeys::ACTIONS[i], key.label()),
                            ));
                            let mask = self.desktop.metrics.registered.load(Ordering::Acquire);
                            self.hotkey_warning = [self.cfg.shortcuts, crate::hotkeys::MONITORS]
                                .concat()
                                .iter()
                                .enumerate()
                                .find(|(j, _)| mask & (1 << j) == 0)
                                .map(|(_, b)| format!("{} недоступно", b.label()));
                        }
                        Err(e) => self.binding_message = Some((Tone::Warning, e)),
                    }
                }
                DesktopEvent::Engine(Event::Info(message)) => self.set_notice(Tone::Info, message),
                DesktopEvent::Engine(Event::Warning(message)) => {
                    self.set_notice(Tone::Warning, message)
                }
                DesktopEvent::Engine(Event::Error(message)) => {
                    self.pending = None;
                    self.set_notice(Tone::Error, message);
                }
                DesktopEvent::Engine(Event::Saved(path)) => {
                    if let Some(g) = self.gallery.as_mut() {
                        g.dirty = true;
                    }
                    self.saved = Some(path);
                    self.set_notice(Tone::Success, "Клип сохранён");
                }
            }
        }
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(frames) = &mut self.snapshot_frames else {
            return;
        };
        *frames += 1;
        if *frames == 4 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        let snapshot = ctx.input(|i| {
            i.events.iter().find_map(|event| match event {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(im) = snapshot {
            let bytes: Vec<u8> = im.pixels.iter().flat_map(|p| p.to_array()).collect();
            if let Err(error) = image::save_buffer(
                Path::new(env!("CARGO_MANIFEST_DIR")).join(self.snapshot_name),
                &bytes,
                im.size[0] as u32,
                im.size[1] as u32,
                image::ColorType::Rgba8,
            ) {
                eprintln!("Не удалось сохранить снимок окна: {error}");
            }
            self.allow_exit = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else {
            ctx.request_repaint_after(Duration::from_millis(40));
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let compact = ui.available_width() < 555.;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            ui.add(
                egui::Image::new(&self.logo)
                    .fit_to_exact_size(vec2(48., 48.))
                    .corner_radius(10),
            );
            ui.label(heading("xivReplay", 24.));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !compact
                    && nav(ui, Glyph::Tray, "В трей", self.desktop.can_hide())
                        .on_disabled_hover_text("Трей Windows недоступен")
                        .clicked()
                {
                    if self.save_at.is_some() {
                        self.save_config();
                    }
                    self.desktop.hide();
                }
                let (icon, label) = if self.settings_open {
                    (Glyph::Back, "К записи")
                } else {
                    (Glyph::Gear, "Настройки")
                };
                if nav(ui, icon, if compact { "" } else { label }, true)
                    .on_hover_text(label)
                    .clicked()
                {
                    self.settings_open = !self.settings_open;
                    self.editing = None;
                    self.desktop.listening.store(false, Ordering::Release);
                }
                if nav(ui, Glyph::Folder, if compact { "" } else { "Клипы" }, true)
                    .on_hover_text("Галерея и обрезка клипов")
                    .clicked()
                {
                    self.editing = None;
                    self.desktop.listening.store(false, Ordering::Release);
                    self.gallery = Some(gallery::Gallery::new(self.cfg.folder.clone(), ui.ctx()));
                }
            });
        });
        if self.settings_open {
            rule(ui);
        }
    }

    fn selected_monitor(&self) -> Option<&Monitor> {
        self.monitors
            .iter()
            .find(|m| (m.adapter, m.output) == (self.cfg.adapter, self.cfg.output))
    }

    fn software_capture(&self) -> bool {
        self.cfg.encoder == Encoder::Cpu || self.status.software
    }

    fn rate(&self) -> u32 {
        self.selected_monitor().map_or(self.cfg.mbps, |m| {
            self.cfg.bitrate(m, self.software_capture())
        })
    }

    fn has_source(&self) -> bool {
        !self.monitors.is_empty()
            && (!self.cfg.window_mode || self.cfg.window.as_deref().is_some_and(|t| t.alive()))
    }

    fn capture_controls(&mut self, ui: &mut egui::Ui) {
        let window = self.cfg.window_mode;
        let enabled = !self.status.recording && !self.busy();
        ui.horizontal(|ui| {
            glyph(ui, Glyph::Display, SOFT);
            title(ui, if window { "Окно" } else { "Экран" });
            if window {
                return;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if small_button(ui, "Выбрать окно", enabled)
                    .on_disabled_hover_text("Заверши запись, чтобы сменить источник.")
                    .clicked()
                {
                    self.picker = Some(picker::Picker::new());
                }
                if self.monitors.len() > 1 && ui.available_width() > 145. {
                    muted(ui, "Ctrl+Shift+1 / 2");
                }
            });
        });
        if window {
            let ready = self.cfg.window.as_deref().is_some_and(|w| w.alive());
            let label = self
                .cfg
                .window
                .as_deref()
                .map_or("Окно не выбрано", |w| w.title.as_str());
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1_f32, if ready { accent(ui) } else { BORDER }))
                .corner_radius(8)
                .inner_margin(14)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(egui::Label::new(heading(label, 17.)).truncate())
                        .on_hover_text(label);
                    if ready {
                        muted(ui, "Захватывается только выбранное окно.");
                    } else {
                        ui.colored_label(AMBER, "Перед захватом выбери открытое окно.");
                    }
                    ui.horizontal(|ui| {
                        if small_button(
                            ui,
                            if ready {
                                "Другое окно"
                            } else {
                                "Выбрать окно"
                            },
                            enabled,
                        )
                        .clicked()
                        {
                            self.picker = Some(picker::Picker::new());
                        }
                        if small_button(ui, "Весь экран", enabled).clicked() {
                            let mut picker = picker::Picker::new();
                            picker.apps = false;
                            self.picker = Some(picker);
                        }
                    });
                });
        } else {
            self.monitor_selector(ui);
        }
        ui.add_space(3.);
        ui.columns(2, |cols| {
            self.quality_selector(&mut cols[0]);
            self.frame_selector(&mut cols[1]);
        });
    }

    fn quality_selector(&mut self, ui: &mut egui::Ui) {
        let label = muted(ui, "Качество видео");
        let unlocked = self.settings_unlocked();
        let mut choice = self.cfg.quality;
        let response = ui
            .add_enabled_ui(unlocked, |ui| {
                egui::ComboBox::from_id_salt("quality")
                    .width(ui.available_width())
                    .selected_text(choice.label())
                    .show_ui(ui, |ui| {
                        for preset in Quality::PRESETS {
                            let mbps = self.selected_monitor().map_or(self.cfg.mbps, |m| {
                                preset.bitrate(
                                    &self.cfg.source_size(m),
                                    self.cfg.fps,
                                    self.cfg.mbps,
                                    self.software_capture(),
                                )
                            });
                            let title =
                                format!("{}   ·   ≈ {} / мин", preset.label(), size(mbps, 60));
                            ui.selectable_value(&mut choice, preset, title)
                                .on_hover_text(preset.description());
                        }
                        ui.selectable_value(&mut choice, Quality::Custom, "Вручную · свой битрейт");
                    })
                    .response
            })
            .inner
            .labelled_by(label.id)
            .on_hover_text(choice.description())
            .on_disabled_hover_text("Останови запись и буфер, чтобы изменить качество.");
        focus_ring(ui, &response);
        if choice != self.cfg.quality {
            if choice == Quality::Custom {
                self.cfg.mbps = self.rate();
                self.settings_open = true;
            }
            self.cfg.quality = choice;
            self.config_changed();
        }
    }

    fn frame_selector(&mut self, ui: &mut egui::Ui) {
        let label = muted(ui, "Частота кадров");
        let mut fps = self.cfg.fps;
        let limited = self.software_capture();
        let response = ui
            .add_enabled_ui(self.settings_unlocked() && !limited, |ui| {
                egui::ComboBox::from_id_salt("fps")
                    .width(ui.available_width())
                    .selected_text(frame_label(if limited { fps.min(30) } else { fps }))
                    .show_ui(ui, |ui| {
                        for option in [30, 60] {
                            ui.selectable_value(&mut fps, option, frame_label(option));
                        }
                    })
                    .response
            })
            .inner
            .labelled_by(label.id)
            .on_disabled_hover_text(if limited {
                "Режим на процессоре ограничен 30 кадрами/с."
            } else {
                "Останови запись и буфер, чтобы изменить частоту кадров."
            });
        focus_ring(ui, &response);
        if fps != self.cfg.fps {
            self.cfg.fps = fps;
            self.config_changed();
        }
    }

    fn replay_card(&mut self, ui: &mut egui::Ui) {
        ui.vertical(|ui| {
            if action_title(ui, "Откат", &self.cfg.shortcuts[0].label(), accent(ui))
                && !self.pending_key
            {
                self.edit_shortcut(0);
            }
            let (state, color) = if self.status.paused && self.status.buffering {
                ("Окно свёрнуто", AMBER)
            } else if self.status.recovering && self.status.buffering {
                ("Восстановление", AMBER)
            } else if (self.status.connecting && self.status.buffering)
                || self
                    .pending
                    .as_ref()
                    .is_some_and(|(p, _)| matches!(p, Pending::Buffer(true)))
            {
                ("Запуск буфера", accent(ui))
            } else if self.status.buffering {
                ("В буфере", accent(ui))
            } else {
                ("Буфер выключен", MUTED)
            };
            timer(
                ui,
                (self.status.buffered
                    + if self.status.buffering {
                        self.status.live_tail
                    } else {
                        0.
                    })
                .min(self.cfg.seconds as f64),
                state,
                color,
            );
            let estimate = if self.cfg.replay_two_tracks {
                format_size(((self.rate() * 1000 + 384) * self.cfg.seconds + 4000) / 8000)
            } else {
                size(self.rate(), self.cfg.seconds)
            };
            ui.horizontal(|ui| {
                muted(ui, "Длина отката");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    muted(ui, format!("≈ {estimate}"));
                });
            });
            let previous = self.cfg.seconds;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let width = ((ui.available_width() - 12.0) / 4.0).floor();
                for (seconds, label) in [
                    (60, "1 мин"),
                    (180, "3 мин"),
                    (300, "5 мин"),
                    (600, "10 мин"),
                ] {
                    let response = ui.add_sized(
                        [width, 34.0],
                        egui::Button::new(RichText::new(label).color(
                            if self.cfg.seconds == seconds {
                                accent(ui)
                            } else {
                                SOFT
                            },
                        ))
                        .fill(if self.cfg.seconds == seconds {
                            tint(CARD, accent(ui), 0.18)
                        } else {
                            SURFACE
                        })
                        .stroke(if self.cfg.seconds == seconds {
                            Stroke::new(1_f32, tint(CARD, accent(ui), 0.55))
                        } else {
                            Stroke::NONE
                        }),
                    );
                    focus_ring(ui, &response);
                    if response.clicked() {
                        self.cfg.seconds = seconds;
                    }
                }
            });
            if previous != self.cfg.seconds {
                self.config_changed();
                self.send(Command::Duration(self.cfg.seconds));
            }
            ui.add_space(4.0);
            let can_save = self.status.buffering
                && (!self.status.recovering || self.status.buffered > 0.)
                && !self.status.saving_replay;
            let can_toggle = self.pending.is_none() && (self.status.buffering || self.has_source());
            let toggle_label = if self.status.buffering {
                "Выключить буфер"
            } else {
                "Включить буфер"
            };
            let toggle_style = if self.status.buffering {
                Action::Secondary
            } else {
                Action::Primary
            };
            let save_label = if self.status.saving_replay {
                "Сохраняю…"
            } else {
                "Сохранить откат"
            };
            let controls = |left: &mut egui::Ui, right: &mut egui::Ui| {
                let toggle = button(left, toggle_label, can_toggle, toggle_style).clicked();
                let replay = button(right, save_label, can_save, Action::Primary)
                    .on_disabled_hover_text(if self.status.saving_replay {
                        "Идёт сборка MP4. Захват продолжается."
                    } else {
                        "Включи буфер. Можно сохранить даже первые секунды."
                    })
                    .clicked();
                (toggle, replay)
            };
            let (toggle, replay) = if ui.available_width() >= 306.0 {
                ui.columns(2, |cols| {
                    let [left, right] = cols else { unreachable!() };
                    controls(left, right)
                })
            } else {
                let toggle = button(ui, toggle_label, can_toggle, toggle_style).clicked();
                let replay = button(ui, save_label, can_save, Action::Primary).clicked();
                (toggle, replay)
            };
            if toggle {
                self.capture_action(
                    Command::Buffer(self.cfg.clone()),
                    Pending::Buffer(!self.status.buffering),
                );
            } else if replay {
                self.send(Command::Replay);
            }
        });
    }

    fn recording_card(&mut self, ui: &mut egui::Ui) {
        ui.vertical(|ui| {
            if action_title(ui, "Запись", &self.cfg.shortcuts[1].label(), RED) && !self.pending_key
            {
                self.edit_shortcut(1);
            }
            let (state, color) = if self.status.finishing {
                ("Завершение", AMBER)
            } else if self.status.recording {
                if self.status.paused {
                    ("Окно свёрнуто", AMBER)
                } else if self.status.recovering {
                    ("Восстановление", AMBER)
                } else {
                    ("Идёт запись", RED)
                }
            } else {
                ("Готово к записи", MUTED)
            };
            timer(
                ui,
                self.status.recorded
                    + if self.status.recording {
                        self.status.live_tail
                    } else {
                        0.
                    },
                state,
                color,
            );

            let rate = self.rate();
            ui.horizontal(|ui| {
                muted(ui, format!("≈ {} / мин", size(rate, 60)));
                muted(ui, format!("·   {} за 10 мин", size(rate, 600)));
            });
            ui.add_space(4.0);
            let (label, style) = if self.status.finishing {
                ("Завершаю запись…", Action::Danger)
            } else if self.status.recording {
                ("Остановить запись", Action::Danger)
            } else {
                ("Начать запись", Action::Record)
            };
            let enabled = self.pending.is_none()
                && !self.status.finishing
                && (!self.status.recovering || self.status.recording)
                && (self.status.recording || self.has_source());
            if button(ui, label, enabled, style).clicked() {
                self.capture_action(
                    Command::Record(self.cfg.clone()),
                    Pending::Recording(!self.status.recording),
                );
            }
        });
    }

    fn monitor_selector(&mut self, ui: &mut egui::Ui) -> bool {
        let mut clicked = None;
        let old = (self.cfg.adapter, self.cfg.output);
        let selected = self
            .monitors
            .iter()
            .position(|m| (m.adapter, m.output) == old);
        let enabled = !self.status.recording && !self.busy();
        if self.monitors.is_empty() {
            if small_button(ui, "Найти мониторы", true).clicked() {
                self.refresh_devices();
            }
        } else if self.monitors.len() > 4
            || (self.monitors.len() > 2 && ui.ctx().content_rect().height() < 750.)
        {
            ui.add_enabled_ui(enabled, |ui| {
                egui::ComboBox::from_id_salt("all-displays")
                    .width(ui.available_width())
                    .selected_text(selected.map_or_else(
                        || "Выбрать экран".to_owned(),
                        |i| monitor_name(i, &self.monitors[i]),
                    ))
                    .show_ui(ui, |ui| {
                        for (i, m) in self.monitors.iter().enumerate() {
                            if ui
                                .selectable_label(selected == Some(i), monitor_name(i, m))
                                .clicked()
                            {
                                clicked = Some((i, m.clone()));
                            }
                        }
                    });
            });
        } else {
            let count = self.monitors.len();
            let columns = if count == 1 {
                1
            } else if count == 3 && ui.available_width() > 420. {
                3
            } else {
                2
            };
            let gap = 10.;
            let w = (ui.available_width() - gap * (columns - 1) as f32) / columns as f32;
            for (row, group) in self.monitors.chunks(columns).enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (n, m) in group.iter().enumerate() {
                        let i = row * columns + n;
                        let active = !self.cfg.window_mode && selected == Some(i);
                        let height = if count > columns {
                            (162. / count.div_ceil(columns) as f32 - gap).clamp(48., 88.)
                        } else {
                            let cap = if spacious(ui) {
                                186.
                            } else if ui.ctx().content_rect().height() < 730. {
                                100.
                            } else {
                                128.
                            };
                            (w * 0.5625).clamp(90., cap)
                        };
                        let response = ui
                            .add_enabled_ui(enabled, |ui| {
                                let (r, response) =
                                    ui.allocate_exact_size(vec2(w, height), egui::Sense::click());
                                let p = ui.painter();
                                // Crop to the tile aspect ratio so the moon stays round on ultrawide tiles.
                                let ratio = r.aspect_ratio() / (480. / 280.);
                                let dx = (1. - ratio.min(1.)) * 0.5;
                                let height = (1. / ratio).min(1.);
                                let top = 0.32 * (1. - height);
                                let uv = egui::Rect::from_min_max(
                                    pos2(dx, top),
                                    pos2(1. - dx, top + height),
                                );
                                egui::Image::new(&self.scenery[i % 2])
                                    .corner_radius(8)
                                    .uv(uv)
                                    .paint_at(ui, r);
                                if height < 0.85 {
                                    let mut shade = egui::Mesh::default();
                                    for v in [
                                        r.left_top(),
                                        r.right_top(),
                                        r.left_bottom(),
                                        r.right_bottom(),
                                    ] {
                                        shade.colored_vertex(
                                            v,
                                            if v.y == r.top() {
                                                Color32::TRANSPARENT
                                            } else {
                                                Color32::from_black_alpha(165)
                                            },
                                        );
                                    }
                                    shade.add_triangle(0, 1, 2);
                                    shade.add_triangle(1, 2, 3);
                                    p.add(shade);
                                }
                                if !active {
                                    p.rect_filled(
                                        r,
                                        8,
                                        Color32::from_black_alpha(if response.hovered() {
                                            15
                                        } else {
                                            62
                                        }),
                                    );
                                }
                                let stroke = if active {
                                    Stroke::new(2_f32, accent(ui))
                                } else if response.hovered() {
                                    Stroke::new(1_f32, SOFT)
                                } else {
                                    Stroke::new(1_f32, BORDER)
                                };
                                p.rect_stroke(r, 8, stroke, egui::StrokeKind::Inside);
                                let check = r.right_top() + vec2(-18., 18.);
                                if active {
                                    p.circle_filled(check, 9., accent(ui));
                                    p.add(egui::Shape::line(
                                        vec![
                                            check + vec2(-4., 0.),
                                            check + vec2(-1., 3.),
                                            check + vec2(4., -3.),
                                        ],
                                        Stroke::new(1.8_f32, BACKGROUND),
                                    ));
                                }
                                let dims = format!(
                                    "{} × {}",
                                    m.rect[2] - m.rect[0],
                                    m.rect[3] - m.rect[1]
                                );
                                p.text(
                                    r.left_bottom() + vec2(13., -24.),
                                    egui::Align2::LEFT_BOTTOM,
                                    format!("Экран {}", i + 1),
                                    FontId::new(16., egui::FontFamily::Name("heading".into())),
                                    TEXT,
                                );
                                p.text(
                                    r.left_bottom() + vec2(13., -7.),
                                    egui::Align2::LEFT_BOTTOM,
                                    dims,
                                    FontId::proportional(13.),
                                    SOFT,
                                );
                                response.on_hover_cursor(egui::CursorIcon::PointingHand)
                            })
                            .inner
                            .on_hover_text(format!("{}\n{}", monitor_name(i, m), m.label))
                            .on_disabled_hover_text("Заверши запись, чтобы сменить экран.");
                        focus_ring(ui, &response);
                        if response.clicked() {
                            clicked = Some((i, m.clone()));
                        }
                    }
                });
            }
        }
        if let Some((i, monitor)) = clicked {
            self.choose_monitor(i, &monitor, Instant::now());
            return true;
        }
        false
    }

    fn notice_panel(&mut self, ui: &mut egui::Ui) {
        if let Some((tone, message)) = &self.notice {
            let mut open = false;
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, tone.color(ui).gamma_multiply(0.55)))
                .corner_radius(12)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new(message).color(tone.color(ui)).strong());
                    if matches!(tone, Tone::Success) {
                        if let Some(file) = &self.saved {
                            ui.horizontal_wrapped(|ui| {
                                muted(ui, file.file_name().unwrap_or_default().to_string_lossy());
                                open = ui.link("Открыть клип").clicked();
                            });
                        }
                    }
                });
            if open {
                if let Some(path) = self.saved.clone() {
                    self.open_in_explorer(&path);
                }
            }
        }
        if let Some(warning) = &self.hotkey_warning {
            ui.label(RichText::new(warning).color(AMBER));
        }
    }

    fn mixer_card(&mut self, ui: &mut egui::Ui) {
        ui.vertical(|ui| {
            use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic,IsWindowVisible};
            let visible = self.snapshot_frames.is_none() && !self.allow_exit && unsafe {
                IsWindowVisible(self.hwnd as _) != 0 && IsIconic(self.hwnd as _) == 0
            };
            if visible && (self.cfg.mic_on || self.cfg.desktop_on) {
                ui.ctx().request_repaint_after(Duration::from_millis(75));
            }
            let (desktop_peak, mic_peak, unavailable) = if self.status.active {
                (
                    f32::from_bits(self.levels.desktop_peak.load(Ordering::Relaxed)),
                    f32::from_bits(self.levels.mic_peak.load(Ordering::Relaxed)),
                    self.status.audio_unavailable,
                )
            } else if visible {
                self.levels.preview(&self.cfg)
            } else {
                (0.0, 0.0, (false, false))
            };
            let warning = match unavailable {
                (true, true) => Some("Звук компьютера и микрофон временно недоступны"),
                (true, false) => Some("Звук компьютера временно недоступен"),
                (false, true) => Some("Микрофон временно недоступен"),
                (false, false) => None,
            };
            ui.horizontal(|ui|{
                title(ui,"Звук");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                    if let Some(warning)=warning{
                        ui.add(egui::Label::new(RichText::new(warning).size(13.).color(AMBER)).truncate()).on_hover_text(format!("{warning}. Переподключаю…"));
                    } else if self.status.active && self.cfg.desktop_on && self.cfg.replay_music_duck {
                    let flags=self.levels.duck_status.load(Ordering::Relaxed);
                    let music=if flags&8!=0 {"Музыка тише"}else if flags&1!=0 {"Музыка слышна"}else{"Плеер без сигнала"};
                    let chat=if flags&4!=0 {"Чат слышен"} else if flags&2!=0 {"В чате тихо"}else{"Чат не подключён"};

                        ui.add(egui::Label::new(RichText::new(format!("{music}   ·   {chat}")).size(13.).color(if flags&8!=0{accent(ui)}else{SOFT})).truncate());
                    } else {
                        muted(ui,if self.status.active {"Для записи и откатов"}else{"Проверка звука"});
                    }
                });
            });
            let mut changed = false;
            changed |= audio_level(ui,"Компьютер",&mut self.cfg.desktop_gain,desktop_peak,self.cfg.desktop_on);
            changed |= audio_level(ui,"Микрофон",&mut self.cfg.mic_gain,mic_peak,self.cfg.mic_on);
            ui.add_space(2.0);
            let unlocked = self.settings_unlocked();
            changed |= switch(ui,"Шумоподавление микрофона",&mut self.cfg.mic_denoise,self.cfg.mic_on,"Фильтр RNNoise для микрофона");
            changed |= switch(ui,"Две дорожки · с микрофоном и без",&mut self.cfg.replay_two_tracks,unlocked,
                "Только для откатов. В плеере Mic ON — с микрофоном, Mic OFF — без него. Для изменения останови запись и выключи буфер.");
            changed |= switch(ui,"Приглушать музыку в откатах",&mut self.cfg.replay_music_duck,self.cfg.desktop_on && unlocked,"При речи в микрофоне или звуке голосового чата музыка становится тише только в откате.");
            if self.cfg.replay_music_duck{
                use crate::config::Player;
                let enabled=unlocked && self.cfg.desktop_on;
                ui.add_enabled_ui(enabled,|ui|{
                    ui.horizontal(|ui|{
                        muted(ui,"Плеер");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                            let current=match self.cfg.player{Player::Auto=>"Авто · Яндекс / Spotify",p=>p.label()};
                            let menu=egui::ComboBox::from_id_salt("player").width(200.).selected_text(current)
                            .show_ui(ui,|ui|{
                                for p in [Player::Auto,Player::Yandex,Player::Spotify]{
                                    changed|=ui.selectable_value(&mut self.cfg.player,p,p.label()).changed();
                                }
                            });
                            menu.response.on_hover_text("Только настольные плееры. Если открыты оба, выбирается Яндекс Музыка.");
                        });
                    });
                    use crate::app_audio::VOICE_APPS;
                    let known=|app:&str|VOICE_APPS.iter().find(|(_,exe)|*exe==app).map(|(name,_)|*name);
                    ui.horizontal(|ui|{
                        muted(ui,"Голосовой чат");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                            let current=self.cfg.voice_app.as_deref().map_or("Авто",|app|known(app).unwrap_or("Другой клиент"));
                            egui::ComboBox::from_id_salt("voice_app").width(165.).selected_text(current)
                                .show_ui(ui,|ui|{
                                    changed |= ui.selectable_value(&mut self.cfg.voice_app,None,"Авто").changed();
                                    for &(name,exe) in VOICE_APPS {
                                        changed |= ui.selectable_value(&mut self.cfg.voice_app,Some(exe.to_owned()),name).changed();
                                    }
                                    if ui.selectable_label(current=="Другой клиент","Другой клиент…").clicked() && current!="Другой клиент" {
                                        self.cfg.voice_app=Some(String::new());
                                        changed=true;
                                    }
                                }).response.on_hover_text("Если открыто несколько клиентов, выбери тот, в котором идёт звонок.");
                        });
                    });
                    if let Some(exe)=self.cfg.voice_app.as_mut().filter(|x|known(x).is_none()){
                        changed |= ui.add(egui::TextEdit::singleline(exe).char_limit(255).hint_text("Имя процесса, например client.exe")).changed();

                    }
                });
            }
            if changed {
                self.config_changed();
            }
        });
    }

    fn edit_shortcut(&mut self, i: usize) {
        self.settings_open = true;
        self.binding_message = None;
        self.proposed = self.cfg.shortcuts[i];
        self.editing = (self.editing != Some(i)).then_some(i);
        self.desktop
            .listening
            .store(self.editing.is_some(), Ordering::Release);
    }

    fn assign(&mut self, i: usize, key: crate::hotkeys::Binding) {
        self.editing = None;
        self.desktop.listening.store(false, Ordering::Release);
        self.pending_key = self.desktop.rebind(i, key);
        self.binding_message = if self.pending_key {
            None
        } else {
            Some((Tone::Error, "Служба горячих клавиш недоступна".into()))
        };
    }

    fn key_capture(&mut self, ctx: &egui::Context) {
        let captured = self.captured.take();
        let Some(i) = self.editing else { return };
        let input = ctx.input(|input| {
            input.events.iter().find_map(|e| match e {
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } => Some((physical_key.unwrap_or(*key), *modifiers)),
                _ => None,
            })
        });
        let cancel = !ctx.input(|i| i.focused)
            || !self.settings_open
            || matches!(input, Some((egui::Key::Escape, _)));
        if cancel {
            self.binding_message = None;
            self.editing = None;
            self.desktop.listening.store(false, Ordering::Release);
        } else if let Some(b) =
            captured.or_else(|| input.and_then(|(k, m)| crate::hotkeys::Binding::from_key(k, m)))
        {
            self.assign(i, b);
        } else if input.is_some() {
            self.binding_message = Some((
                Tone::Warning,
                "Попробуй F1–F11 или Ctrl / Alt с буквой или цифрой.".into(),
            ));
        }
    }
    fn can_update(&self) -> bool {
        self.gallery.is_none()
            && self.settings_unlocked()
            && !self.status.buffering
            && !self.status.recording
            && !self.status.finishing
            && !self.status.saving_replay
            && !self.allow_exit
    }

    fn update_card(&mut self, ui: &mut egui::Ui) {
        use crate::updates::State;
        let settings = self.settings_open;
        if !settings
            && !matches!(
                &self.updates.state,
                State::Available(_) | State::Ready(_) | State::Loading
            )
        {
            return;
        }
        card(ui, |ui| {
            if settings {
                title(ui, "Обновления");
                if switch(
                    ui,
                    "Проверять автоматически",
                    &mut self.cfg.check_updates,
                    true,
                    "Проверка GitHub при запуске и каждые 6 часов. Установка только по кнопке.",
                ) {
                    self.config_changed();
                    if self.cfg.check_updates && !matches!(self.updates.state, State::Ready(_)) {
                        self.updates.start(ui.ctx(), None);
                    }
                }
                if switch(ui, "Скачивать заранее", &mut self.cfg.prefetch_updates, self.cfg.check_updates,
                    "Загружать установщик в фоне, когда запись и буфер выключены. Для установки нужно нажать кнопку.") {
                    self.config_changed();
                }
            }
            ui.horizontal_wrapped(|ui| {
                if settings {
                    muted(ui, concat!("Версия ", env!("CARGO_PKG_VERSION")));
                }
                match &self.updates.state {
                    State::Idle => {}
                    State::Checking => {
                        muted(ui, "Проверяю GitHub…");
                    }
                    State::Current => {
                        muted(ui, "Установлена последняя версия");
                    }
                    State::Error(e) => {
                        ui.colored_label(AMBER, e);
                    }
                    State::Loading => {
                        ui.ctx().request_repaint_after(Duration::from_millis(180));
                        let percent = self.updates.progress();
                        if percent == 100 {
                            muted(ui, "Проверяю установщик…");
                        } else {
                            muted(ui, format!("Скачиваю обновление · {percent}%"));
                        }
                    }
                    State::Available(update) => {
                        ui.colored_label(accent(ui), format!("Доступна версия {}", update.version));
                    }
                    State::Ready(ready) => {
                        ui.colored_label(
                            accent(ui),
                            format!("Версия {} готова", ready.update.version),
                        );
                    }
                }
                if matches!(
                    self.updates.state,
                    State::Available(_) | State::Loading | State::Ready(_)
                ) {
                    if self.updates.requested() {
                        muted(ui, "После проверки xivReplay перезапустится");
                    } else {
                        let enabled = self.can_update();
                        if small_button(ui, "Обновить", enabled)
                            .on_hover_text("Установить обновление и перезапустить xivReplay")
                            .clicked()
                        {
                            self.updates.request(ui.ctx());
                        }
                        if !enabled {
                            muted(ui, "Заверши запись и выключи буфер для установки.");
                        }
                    }
                }
                if settings
                    && matches!(
                        self.updates.state,
                        State::Idle | State::Error(_) | State::Current
                    )
                    && small_button(ui, "Проверить сейчас", true).clicked()
                {
                    self.updates.start(ui.ctx(), None);
                }
            });
        });
    }

    fn settings_card(&mut self, ui: &mut egui::Ui) {
        use crate::hotkeys::{ACTIONS, DEFAULTS};
        card(ui, |ui| {
            title(ui, "Горячие клавиши");
            let mut field = |ui: &mut egui::Ui, i: usize| {
                let compact = ui.available_width() < 410.;
                if compact {
                    muted(ui, ACTIONS[i]);
                }
                ui.horizontal_wrapped(|ui| {
                    if !compact {
                        muted(ui, ACTIONS[i]);
                    }
                    let editing = self.editing == Some(i);
                    let label = if editing {
                        "Нажми клавиши…".to_owned()
                    } else {
                        self.cfg.shortcuts[i].label()
                    };
                    if small_button(ui, &label, !self.pending_key).clicked() {
                        self.edit_shortcut(i);
                    }
                    if self.cfg.shortcuts[i] != DEFAULTS[i]
                        && small_button(ui, "Сброс", !self.pending_key)
                            .on_hover_text(DEFAULTS[i].label())
                            .clicked()
                    {
                        self.assign(i, DEFAULTS[i]);
                    }
                });
            };
            if ui.available_width() >= 780. {
                ui.columns(2, |cols| {
                    field(&mut cols[0], 0);
                    field(&mut cols[1], 1);
                });
            } else {
                field(ui, 0);
                field(ui, 1);
            }
            if let Some(i) = self.editing {
                use crate::hotkeys::Binding;
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                    MOD_ALT, MOD_CONTROL, MOD_SHIFT,
                };
                ui.horizontal_wrapped(|ui| {
                    for (flag, name) in [
                        (MOD_CONTROL, "Ctrl"),
                        (MOD_ALT, "Alt"),
                        (MOD_SHIFT, "Shift"),
                    ] {
                        let mut on = self.proposed.mods & flag != 0;
                        if ui.checkbox(&mut on, name).changed() {
                            self.proposed.mods ^= flag;
                        }
                    }
                    let name = |key| Binding { key, mods: 0 }.label();
                    egui::ComboBox::from_id_salt("shortcut_key")
                        .width(94.)
                        .selected_text(name(self.proposed.key))
                        .show_ui(ui, |ui| {
                            for k in (112..=122)
                                .chain(65..=90)
                                .chain(48..=57)
                                .chain([45, 46, 32, 33, 34, 35, 36])
                                .chain(124..=135)
                            {
                                ui.selectable_value(&mut self.proposed.key, k, name(k));
                            }
                        });
                    if small_button(ui, "Применить", self.proposed.valid()).clicked() {
                        self.assign(i, self.proposed);
                    }
                    if small_button(ui, "Отмена", true).clicked() {
                        self.editing = None;
                        self.binding_message = None;
                        self.desktop.listening.store(false, Ordering::Release);
                    }
                });
            }
            if let Some((tone, msg)) = &self.binding_message {
                ui.label(RichText::new(msg).color(tone.color(ui)));
            }
            if self.editing.is_some() {
                muted(
                    ui,
                    "Нажми сочетание или выбери его вручную. Для букв и цифр добавь Ctrl или Alt. Esc — отмена.",
                );
            } else if self.binding_message.is_none() {
                muted(
                    ui,
                    "Нажми на сочетание и задай новое. Ctrl+Shift+1 и 2 переключают монитор.",
                );
            }
        });
        let mut changed = false;
        card(ui, |ui| {
            title(ui, "Запуск");
            if switch(
                ui,
                "Запускать с Windows",
                &mut self.launch_on_login,
                true,
                "Запускать эту копию xivReplay в трее при входе в Windows.",
            ) {
                if let Err(error) = crate::startup::set(self.launch_on_login) {
                    self.launch_on_login = crate::startup::enabled().unwrap_or(false);
                    self.set_notice(Tone::Error, format!("{error:#}"));
                }
            }
            if switch(
                ui,
                "Включать буфер при запуске",
                &mut self.cfg.auto_buffer,
                true,
                "Начинать откаты при каждом запуске xivReplay, включая запуск при входе в Windows.",
            ) {
                self.cfg.window_identity = if self.cfg.auto_buffer {
                    self.cfg.window.as_deref().and_then(|w| w.identity())
                } else {
                    None
                };
                changed = true;
            }
            if self.cfg.auto_buffer {
                muted(
                    ui,
                    if self.cfg.window_mode {
                        "Буфер запустится, только если удалось найти то же окно."
                    } else {
                        "При старте начнётся захват выбранного экрана и включённых источников звука."
                    },
                );
            }
        });
        card(ui, |ui| {
            title(ui, "Уведомления и клипы");
            changed |= switch(
                ui,
                "Показывать «Откат сохранён»",
                &mut self.cfg.replay_overlay,
                true,
                "Сообщение в правом верхнем углу экрана. В приложении результат виден всегда.",
            );
            changed |= switch(
                ui,
                "Спрашивать перед удалением клипов",
                &mut self.cfg.confirm_clip_delete,
                true,
                "Если выключить, корзинка сразу переместит клип в корзину Windows.",
            );
        });
        let unlocked = self.settings_unlocked();
        if !unlocked {
            ui.label(
                RichText::new("Чтобы изменить видео и папку, останови запись и выключи буфер.")
                    .color(AMBER),
            );
        }
        card(ui, |ui| {
            title(ui, "Видео");
            ui.add_enabled_ui(unlocked, |ui| {
                let label = muted(ui, "Кодировщик");
                let response = egui::ComboBox::from_id_salt("encoder")
                    .width(ui.available_width())
                    .selected_text(self.cfg.encoder.label())
                    .show_ui(ui, |ui| {
                        for mode in [Encoder::Auto, Encoder::Nvidia, Encoder::Cpu] {
                            changed |= ui.selectable_value(&mut self.cfg.encoder, mode, mode.label()).changed();
                        }
                    }).response.labelled_by(label.id);
                focus_ring(ui, &response);
                if self.cfg.encoder == Encoder::Nvidia {
                    muted(ui, "Подходит и для ноутбуков с NVIDIA, где экран подключён к встроенной графике.");
                }
                let mut manual = self.cfg.quality == Quality::Custom;
                if ui.checkbox(&mut manual, "Задать битрейт вручную").changed() {
                    if manual {
                        self.cfg.mbps = self.rate();
                        self.cfg.quality = Quality::Custom;
                    } else {
                        self.cfg.quality = Quality::High;
                    }
                    changed = true;
                }
                ui.horizontal_wrapped(|ui| {
                    let mut rate = self.rate();
                    let response = ui.add_enabled(manual,
                        egui::DragValue::new(&mut rate).range(2..=100).suffix(" Мбит/с"));
                    if response.changed() {
                        self.cfg.mbps = rate;
                        changed = true;
                    }
                    muted(ui, format!("{}   ·   ≈ {} за минуту", self.cfg.quality.label(), size(rate, 60)));
                });
                muted(ui, "Битрейт — сколько данных уходит на секунду видео. Выше — больше деталей и крупнее файл.");
            });
        });
        card(ui, |ui| {
            title(ui, "Папка клипов");
            ui.add_enabled_ui(unlocked, |ui| {
                ui.horizontal(|ui| {
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.cfg.folder)
                                .desired_width((ui.available_width() - 112.0).max(95.0)),
                        )
                        .changed();
                    if small_button(ui, "Выбрать…", true).clicked() {
                        match crate::folder::choose(self.hwnd, &self.cfg.folder) {
                            Ok(Some(path)) => {
                                self.cfg.folder = path;
                                changed = true;
                            }
                            Ok(None) => {}
                            Err(error) => self.set_notice(
                                Tone::Error,
                                format!("Не удалось открыть список папок. {error}"),
                            ),
                        }
                    }
                });
                if !Path::new(&self.cfg.folder).is_absolute() {
                    ui.label(RichText::new("Укажи полный путь или нажми «Выбрать…».").color(AMBER));
                }
            });
        });
        card(ui, |ui| {
            title(ui, "Аудиоустройства");
            ui.add_enabled_ui(unlocked, |ui| {
                changed |= ui
                    .checkbox(&mut self.cfg.desktop_on, "Записывать звук компьютера")
                    .changed();
                ui.add_enabled_ui(self.cfg.desktop_on, |ui| {
                    changed |= device_combo(
                        ui,
                        "out",
                        "Устройство вывода",
                        &mut self.cfg.desktop,
                        &self.outputs,
                    );
                });
                changed |= ui
                    .checkbox(&mut self.cfg.mic_on, "Записывать микрофон")
                    .changed();
                ui.add_enabled_ui(self.cfg.mic_on, |ui| {
                    changed |= device_combo(
                        ui,
                        "in",
                        "Устройство ввода",
                        &mut self.cfg.mic,
                        &self.inputs,
                    );
                });
                if small_button(ui, "Обновить экраны и устройства", true).clicked()
                {
                    self.refresh_devices();
                }
            });
        });
        if changed {
            self.config_changed();
        }
    }

    fn refresh_devices(&mut self) {
        self.outputs = audio::devices(false);
        self.inputs = audio::devices(true);
        match monitors::enumerate() {
            Ok(monitors) => {
                self.monitors = monitors;
                if select_available_monitor(&mut self.cfg, &self.monitors) {
                    self.config_changed();
                }
            }
            Err(error) => {
                self.monitors.clear();
                self.set_notice(Tone::Error, format!("{error:#}"));
            }
        }
    }

    fn open_in_explorer(&mut self, path: &Path) {
        if let Err(error) = config::command("explorer.exe").arg(path).spawn() {
            self.set_notice(
                Tone::Error,
                format!("Не удалось открыть «{}». {error}", path.display()),
            );
        }
    }

    fn open_folder(&mut self) {
        let path = PathBuf::from(&self.cfg.folder);
        if !path.is_absolute() {
            self.set_notice(
                Tone::Warning,
                "Укажи полный путь к папке клипов в настройках.",
            );
        } else if let Err(error) = std::fs::create_dir_all(&path) {
            self.set_notice(Tone::Error, format!("Папка клипов недоступна. {error}"));
        } else {
            self.open_in_explorer(&path);
        }
    }

    fn encoder_label(&self, ui: &mut egui::Ui) {
        let mode = if self.status.active {
            self.status.encoder_label
        } else {
            match self.cfg.encoder {
                Encoder::Auto => match self.selected_monitor().map(|m| m.vendor_id) {
                    Some(0x1002) => "Авто · AMD AMF",
                    Some(0x10de) => "Авто · NVIDIA NVENC",
                    Some(0x8086) => "Авто · Intel Quick Sync",
                    _ => "Авто · CPU",
                },
                Encoder::Nvidia => "NVIDIA NVENC",
                Encoder::Cpu => "CPU · H.264",
            }
        };
        glyph(ui, Glyph::Chip, MUTED);
        muted(ui, mode.replace("Авто · ", ""));
    }
    fn footer(&mut self, ui: &mut egui::Ui) {
        rule(ui);
        ui.horizontal(|ui| {
            self.encoder_label(ui);
            if ui.available_width() > 320. {
                muted(ui, format!("·    v{}", env!("CARGO_PKG_VERSION")));
            }
            if self.status.buffering && ui.available_width() > 265.0 {
                muted(
                    ui,
                    format!(
                        "Буфер на диске   {:.0} МБ",
                        self.status.bytes as f64 / 1_000_000.0
                    ),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.available_width() < 320.
                    && nav(ui, Glyph::Tray, "", self.desktop.can_hide())
                        .on_hover_text("В трей")
                        .clicked()
                {
                    self.desktop.hide();
                }
            });
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.screenshot(ctx);
        self.read_events(ctx);
        if self.snapshot_frames.is_none() && !self.allow_exit {
            let prefetch = self.cfg.prefetch_updates
                && self.settings_unlocked()
                && !self.status.buffering
                && !self.status.recording;
            self.updates.tick(ctx, self.cfg.check_updates, prefetch);
            let idle = self.can_update() && !ctx.input(|i| i.viewport().close_requested());
            match self
                .updates
                .take_install(idle, || self.engine.prepare_update())
            {
                Ok(Some(setup)) => {
                    crate::updates::Updater::queue_install(setup);
                    self.allow_exit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                Ok(None) => {}
                Err(error) => self.set_notice(Tone::Warning, error.to_string()),
            }
        }
        if self.check_receipt && !self.allow_exit {
            use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
            if self.hwnd != 0
                && unsafe { IsWindowVisible(self.hwnd as _) != 0 && IsIconic(self.hwnd as _) == 0 }
            {
                self.check_receipt = false;
                match crate::updates::update_result() {
                    Some(true) => self.show_changes = true,
                    Some(false) => self.set_notice(
                        Tone::Error,
                        "Не удалось установить обновление. Старая версия сохранена.",
                    ),
                    None => {}
                }
            }
        }
        if self.source_prompt.is_none() && !self.show_changes {
            self.key_capture(ctx);
        }
        if self.save_at.is_some_and(|time| Instant::now() >= time) {
            self.save_config();
        }
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_exit
            && self.desktop.can_hide()
        {
            if self.save_at.is_some() {
                self.save_config();
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.picker = None;
            self.source_prompt = None;
            if let Some(g) = &mut self.gallery {
                g.pause();
            }
            self.desktop.hide();
        }
        if let Some(at) = self.save_at {
            ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
        if (self.picker.is_some() || self.cfg.window_mode)
            && !ctx.input(|i| i.viewport().minimized.unwrap_or(false))
        {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if (self.status.active || self.status.recovering || self.pending.is_some())
            && !ctx.input(|i| i.viewport().minimized.unwrap_or(false))
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        self.draw_content(ctx);
        if self.source_prompt.is_some() {
            self.confirm_source(ctx);
        } else if self.show_changes && release_notes_modal(ctx) {
            self.show_changes = false;
        }
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        if self.save_at.is_some() {
            self.save_config();
        }
    }
}

fn release_notes_modal(ctx: &egui::Context) -> bool {
    let area = ctx.content_rect();
    let popup = egui::Modal::new(egui::Id::new("release-changes"))
        .backdrop_color(Color32::from_black_alpha(165))
        .frame(
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1_f32, BORDER))
                .corner_radius(14)
                .inner_margin(20),
        )
        .show(ctx, |ui| {
            ui.set_width((area.width() - 74.).clamp(230., 440.));
            ui.spacing_mut().item_spacing.y = 12.;
            let close = ui
                .horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width() - 50., 62.),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 4.;
                            ui.label(
                                RichText::new(concat!(
                                    "xivReplay   /   ",
                                    env!("CARGO_PKG_VERSION")
                                ))
                                .color(accent(ui))
                                .size(14.)
                                .strong(),
                            );
                            ui.label(heading("Что нового", 24.));
                        },
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_sized(
                            [32., 32.],
                            egui::Button::new(RichText::new("×").size(23.)).frame(false),
                        )
                        .on_hover_text("Закрыть")
                        .clicked()
                    })
                    .inner
                })
                .inner;
            rule(ui);
            egui::ScrollArea::vertical()
                .id_salt("notes-body")
                .max_height((area.height() - 215.).clamp(96., 325.))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for change in crate::updates::CHANGES.lines() {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 9.;
                            let (dot, _) =
                                ui.allocate_exact_size(vec2(7., 20.), egui::Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3., accent(ui));
                            ui.add(
                                egui::Label::new(RichText::new(change).size(15.).color(SOFT))
                                    .wrap(),
                            );
                        });
                    }
                });
            button(ui, "Закрыть", true, Action::Primary).clicked() || close
        });
    popup.inner || popup.should_close()
}

// Use the OS-scaled window size, not the already zoomed layout width.
// Discrete steps avoid rebuilding the font atlas for every pixel of a resize.
fn dashboard_scale(size: egui::Vec2) -> f32 {
    let ratio = (size.x / 1510.).min(size.y / 890.);
    ((ratio * 8.).round() / 8.).clamp(1., 2.25)
}

fn spacious(ui: &egui::Ui) -> bool {
    let area = ui.ctx().content_rect();
    area.width() >= 1080. && area.height() >= 860.
}

impl App {
    fn dashboard(&mut self, ctx: &egui::Context) {
        use crate::updates::State;
        let size = ctx.content_rect().size();
        let wide = size.x >= 816. && size.y >= 662.;
        let roomy = wide && size.y >= 860. && size.x >= 1080.;
        let inset = if roomy {
            36
        } else if wide {
            24
        } else {
            12
        };
        let edge = |ui: &egui::Ui| {
            let width = ui.available_width().min(1430.);
            let mut r = ui.available_rect_before_wrap();
            r.min.x = r.center().x - width / 2.;
            r.max.x = r.min.x + width;
            egui::UiBuilder::new().max_rect(r)
        };
        egui::TopBottomPanel::top("capture-header")
            .frame(
                Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(Margin::symmetric(inset, if roomy { 14 } else { 5 })),
            )
            .show(ctx, |ui| {
                ui.scope_builder(edge(ui), |ui| self.header(ui));
            });
        egui::TopBottomPanel::bottom("capture-status")
            .frame(
                Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(Margin::symmetric(inset, 7)),
            )
            .show(ctx, |ui| {
                ui.scope_builder(edge(ui), |ui| {
                    ui.horizontal(|ui| {
                        if wide {
                            self.encoder_label(ui);
                            muted(ui, format!("v{}", env!("CARGO_PKG_VERSION")));
                            if self.status.buffering {
                                muted(ui, format!("{:.0} МБ", self.status.bytes as f64 / 1e6));
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !wide
                                && nav(ui, Glyph::Tray, "", self.desktop.can_hide())
                                    .on_hover_text("В трей")
                                    .clicked()
                            {
                                self.desktop.hide();
                            }
                            if matches!(
                                self.updates.state,
                                State::Available(_) | State::Ready(_) | State::Loading
                            ) {
                                let label = if matches!(self.updates.state, State::Loading) {
                                    format!("Загрузка {}%", self.updates.progress())
                                } else {
                                    "Обновить".into()
                                };
                                let can_install = self.can_update()
                                    && !self.updates.requested()
                                    && !matches!(self.updates.state, State::Loading);
                                if ui
                                    .link(label)
                                    .on_hover_text(if can_install {
                                        "Установить обновление и перезапустить xivReplay"
                                    } else {
                                        "Открыть настройки обновлений"
                                    })
                                    .clicked()
                                {
                                    if can_install {
                                        self.updates.request(ui.ctx());
                                    } else {
                                        self.settings_open = true;
                                    }
                                }
                            }
                            let mut open = false;
                            if let Some((tone, msg)) = &self.notice {
                                if matches!(tone, Tone::Success) && self.saved.is_some() {
                                    open = ui.link("Открыть клип").clicked();
                                }
                                ui.add(
                                    egui::Label::new(RichText::new(msg).color(tone.color(ui)))
                                        .truncate(),
                                )
                                .on_hover_text(msg);
                            } else if let Some(warn) = &self.hotkey_warning {
                                ui.add(
                                    egui::Label::new(RichText::new(warn).color(AMBER)).truncate(),
                                )
                                .on_hover_text(warn);
                            } else if !wide {
                                self.encoder_label(ui);
                            }
                            if open {
                                if let Some(path) = self.saved.clone() {
                                    self.open_in_explorer(&path);
                                }
                            }
                        });
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(Margin::symmetric(inset, 6)),
            )
            .show(ctx, |ui| {
                let mut area = edge(ui);
                if wide {
                    let mut r = area.max_rect.unwrap();
                    let h = if roomy { 700. } else { 574. };
                    r.min.y += (r.height() - h).max(0.) * 0.42;
                    area = area.max_rect(r);
                }
                ui.scope_builder(area, |ui| {
                    if !wide {
                        ui.spacing_mut().item_spacing =
                            vec2(4., if size.y < 560. { 3. } else { 7. });
                        ui.horizontal(|ui| {
                            for (i, name) in ["Откат", "Запись", "Экран", "Звук"].iter().enumerate()
                            {
                                ui.selectable_value(&mut self.home_tab, i, *name);
                            }
                        });
                        ui.add_space(6.);
                        match self.home_tab {
                            1 => self.recording_card(ui),
                            2 => self.capture_controls(ui),
                            3 => self.mixer_card(ui),
                            _ => self.replay_card(ui),
                        }
                    } else {
                        let gap = if roomy { 48. } else { 28. };
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.columns(2, |cols| {
                            let [left, right] = cols else { unreachable!() };
                            left.spacing_mut().item_spacing = vec2(
                                10.,
                                if roomy {
                                    10.
                                } else if size.y < 730. {
                                    5.
                                } else {
                                    7.
                                },
                            );
                            right.spacing_mut().item_spacing =
                                vec2(10., if roomy { 14. } else { 8. });
                            self.capture_controls(left);
                            divider(left);
                            self.mixer_card(left);
                            let block = || {
                                let padding = if roomy { 24 } else { 14 };
                                Frame::new()
                                    .fill(CARD)
                                    .corner_radius(12)
                                    .inner_margin(padding)
                            };
                            block().show(right, |ui| {
                                ui.set_min_width(ui.available_width());
                                self.replay_card(ui);
                            });
                            right.add_space(4.);
                            block().show(right, |ui| {
                                ui.set_min_width(ui.available_width());
                                self.recording_card(ui);
                            });
                        });
                    }
                    #[cfg(test)]
                    if ctx.zoom_factor() == self.layout_scale && ui.ctx().cumulative_frame_nr() > 0
                    {
                        let overflow = ui.min_rect().bottom() - ui.clip_rect().bottom();
                        assert!(
                            overflow <= 1.,
                            "overflow {overflow} at {size:?}, tab {}",
                            self.home_tab
                        );
                    }
                });
            });
    }
    fn draw_content(&mut self, ctx: &egui::Context) {
        let home = self.gallery.is_none() && self.picker.is_none();
        let size = ctx.content_rect().size();
        let scale = if home {
            dashboard_scale(size * ctx.zoom_factor())
        } else {
            1.
        };
        if scale != self.layout_scale && size.x > 0. && size.y > 0. {
            // Preserve any additional zoom chosen by the user.
            ctx.set_zoom_factor((ctx.zoom_factor() / self.layout_scale) * scale);
            self.layout_scale = scale;
        }
        if home && !self.settings_open {
            self.dashboard(ctx);
            return;
        }
        let limit = 1000.;
        let framed = home && size.x >= limit + 64. && size.y >= 815.;
        let canvas = if framed {
            Color32::from_rgb(12, 12, 15)
        } else {
            BACKGROUND
        };
        egui::CentralPanel::default()
            .frame(Frame::new().fill(canvas))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt((
                        self.settings_open,
                        self.picker.is_some(),
                        self.gallery.as_ref().map(|g| g.in_editor()),
                    ))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let gutter = if ui.available_width() >= 720.0 {
                            28
                        } else {
                            14
                        };
                        let mut rect = ui.available_rect_before_wrap();
                        if home && rect.width() > limit {
                            let pad = (rect.width() - limit) / 2.;
                            rect.min.x += pad;
                            rect.max.x -= pad;
                        }
                        if framed {
                            rect.min.y += 24.;
                        }
                        let frame = if framed {
                            Frame::new()
                                .fill(BACKGROUND)
                                .stroke(Stroke::new(1_f32, Color32::from_rgb(44, 43, 50)))
                                .corner_radius(16)
                                .inner_margin(Margin::symmetric(32, 18))
                        } else {
                            Frame::new().inner_margin(Margin::symmetric(gutter, 10))
                        };
                        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                            frame.show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                if let Some(mut gallery) = self.gallery.take() {
                                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                                        IsIconic, IsWindowVisible,
                                    };
                                    let visible = self.source_prompt.is_none()
                                        && unsafe {
                                            IsIconic(self.hwnd as _) == 0
                                                && IsWindowVisible(self.hwnd as _) != 0
                                        };
                                    let mut ask = self.cfg.confirm_clip_delete;
                                    if !gallery.show(
                                        ui,
                                        self.status.active,
                                        visible,
                                        &mut ask,
                                        || self.open_folder(),
                                    ) {
                                        self.gallery = Some(gallery);
                                    }
                                    if ask != self.cfg.confirm_clip_delete {
                                        self.cfg.confirm_clip_delete = ask;
                                        self.config_changed();
                                    }
                                    return;
                                }
                                if self.picker.is_some() {
                                    self.picker_page(ui);
                                    return;
                                }
                                self.header(ui);
                                ui.add_space(5.0);
                                self.update_card(ui);
                                if theme_card(ui, &mut self.cfg.accent) {
                                    apply_colors(ui.ctx(), self.cfg.accent);
                                    self.config_changed();
                                    ui.ctx().request_repaint();
                                }
                                self.settings_card(ui);
                                self.notice_panel(ui);
                                ui.add_space(4.);
                                self.footer(ui);
                            });
                        });
                    });
            });
    }
}

fn apply_levels(cfg: &Config, levels: &Levels) {
    levels.set(cfg.desktop_gain, cfg.mic_gain);
    levels.mic_denoise.store(cfg.mic_denoise, Ordering::Relaxed);
}

fn select_available_monitor(cfg: &mut Config, monitors: &[Monitor]) -> bool {
    if monitors
        .iter()
        .any(|m| (m.adapter, m.output) == (cfg.adapter, cfg.output))
    {
        return false;
    }
    if let Some(monitor) = monitors.first() {
        (cfg.adapter, cfg.output) = (monitor.adapter, monitor.output);
        return true;
    }
    false
}

const PALETTE: [(&str, [u8; 3]); 8] = [
    ("Сирень", config::DEFAULT_ACCENT),
    ("Небо", [126, 198, 255]),
    ("Мята", [97, 226, 196]),
    ("Лайм", [189, 229, 125]),
    ("Мёд", [255, 209, 111]),
    ("Персик", [255, 161, 124]),
    ("Роза", [255, 153, 197]),
    ("Серебро", [209, 216, 230]),
];

fn theme_card(ui: &mut egui::Ui, rgb: &mut [u8; 3]) -> bool {
    let before = *rgb;
    card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            title(ui, "Цвет интерфейса");
            muted(
                ui,
                PALETTE
                    .iter()
                    .find(|(_, c)| c == rgb)
                    .map_or("Свой цвет", |(name, _)| *name),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.;
            for (name, c @ [r, g, b]) in PALETTE {
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(34., 36.), egui::Sense::click());
                if response.clicked() {
                    *rgb = c;
                }
                let selected = *rgb == c;
                response.widget_info(|| {
                    egui::WidgetInfo::selected(egui::WidgetType::RadioButton, true, selected, name)
                });
                let p = ui.painter();
                let color = Color32::from_rgb(r, g, b);
                let center = rect.center();
                p.circle_filled(center, if response.hovered() { 14. } else { 12. }, color);
                if selected {
                    p.circle_stroke(center, 16., Stroke::new(1.5_f32, color));
                    p.add(egui::Shape::line(
                        vec![
                            center + egui::vec2(-5., 0.),
                            center + egui::vec2(-1., 4.),
                            center + egui::vec2(6., -4.),
                        ],
                        Stroke::new(2_f32, BACKGROUND),
                    ));
                }
                focus_ring(ui, &response);
                response.on_hover_text(name);
            }
            ui.horizontal(|ui| {
                ui.color_edit_button_srgb(rgb)
                    .on_hover_text("Выбрать свой оттенок");
                muted(ui, "Свой цвет");
            });
        });
        if config::readable_accent(*rgb) != *rgb {
            muted(ui, "Оттенок осветлён для читаемости на тёмном фоне.");
        }
    });
    before != *rgb
}

fn apply_theme(ctx: &egui::Context, rgb: [u8; 3]) {
    let mut fonts = egui::FontDefinitions::default();
    let folder = PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()))
        .join("Fonts");
    let mut heading = fonts.families[&egui::FontFamily::Proportional].clone();
    if let Ok(bytes) = std::fs::read(folder.join("segoeui.ttf")) {
        fonts
            .font_data
            .insert("segoe".into(), egui::FontData::from_owned(bytes).into());
        fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
            .unwrap()
            .insert(0, "segoe".into());
    }
    if let Ok(bytes) = std::fs::read(folder.join("seguisb.ttf")) {
        fonts.font_data.insert(
            "segoe-semibold".into(),
            egui::FontData::from_owned(bytes).into(),
        );
        heading.insert(0, "segoe-semibold".into());
    }
    fonts
        .families
        .insert(egui::FontFamily::Name("heading".into()), heading);
    ctx.set_fonts(fonts);
    apply_colors(ctx, rgb);
}
fn apply_colors(ctx: &egui::Context, rgb: [u8; 3]) {
    let [r, g, b] = config::readable_accent(rgb);
    let color = Color32::from_rgb(r, g, b);
    let mut style = (*ctx.style()).clone();
    style.animation_time = 0.09;
    style.visuals = egui::Visuals::dark();
    style.visuals.hyperlink_color = color;
    style.visuals.panel_fill = BACKGROUND;
    style.visuals.window_fill = CARD;
    style.visuals.extreme_bg_color = BACKGROUND;
    style.visuals.faint_bg_color = SURFACE;
    style.visuals.selection.bg_fill = tint(CARD, color, 0.28);
    style.visuals.selection.stroke = Stroke::new(1.0_f32, color);
    for (widget, fill, border) in [
        (&mut style.visuals.widgets.noninteractive, CARD, BORDER),
        (&mut style.visuals.widgets.inactive, SURFACE, BORDER),
        (
            &mut style.visuals.widgets.hovered,
            Color32::from_rgb(52, 50, 59),
            color,
        ),
        (
            &mut style.visuals.widgets.active,
            tint(CARD, color, 0.18),
            color,
        ),
        (&mut style.visuals.widgets.open, SURFACE, color),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(1.0_f32, border);
        widget.fg_stroke = Stroke::new(1.0_f32, TEXT);
        widget.corner_radius = CornerRadius::same(6);
        widget.expansion = 0.0;
    }
    style.spacing.item_spacing = egui::vec2(12.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.interact_size = egui::vec2(40.0, 34.0);
    style
        .text_styles
        .insert(TextStyle::Body, FontId::proportional(15.0));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::proportional(15.0));
    style
        .text_styles
        .insert(TextStyle::Small, FontId::proportional(13.0));
    ctx.set_style(style);
}

fn divider(ui: &mut egui::Ui) {
    ui.add_space(6.);
    rule(ui);
    ui.add_space(4.);
}

fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(9)
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            content(ui);
        });
}

fn heading(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, egui::FontFamily::Name("heading".into())))
        .color(TEXT)
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(heading(text, 20.0));
}

fn muted(ui: &mut egui::Ui, text: impl Into<RichText>) -> egui::Response {
    ui.label(text.into().color(MUTED).size(14.0))
}

fn action_title(ui: &mut egui::Ui, name: &str, hotkey: &str, color: Color32) -> bool {
    ui.horizontal(|ui| {
        glyph(
            ui,
            if color == RED {
                Glyph::Record
            } else {
                Glyph::Replay
            },
            color,
        );
        title(ui, name);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let keys: Vec<_> = hotkey
                .split('+')
                .map(|key| {
                    ui.painter()
                        .layout_no_wrap(key.to_owned(), FontId::proportional(13.), SOFT)
                })
                .collect();
            let width = keys.iter().map(|g| g.size().x + 18.).sum::<f32>() - 4.;
            let (r, response) = ui.allocate_exact_size(vec2(width, 34.), egui::Sense::click());
            let mut x = r.left();
            for key in keys {
                let rect =
                    egui::Rect::from_min_size(pos2(x, r.top() + 3.), vec2(key.size().x + 14., 28.));
                ui.painter().rect_filled(rect, 5, CARD);
                ui.painter().rect_stroke(
                    rect,
                    5,
                    Stroke::new(
                        1_f32,
                        if response.hovered() {
                            accent(ui)
                        } else {
                            BORDER
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
                ui.painter()
                    .galley(rect.center() - key.size() * 0.5, key, SOFT);
                x = rect.right() + 4.;
            }
            response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    true,
                    format!("Изменить сочетание клавиш для «{name}» {hotkey}"),
                )
            });
            focus_ring(ui, &response);
            response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Изменить сочетание клавиш")
                .clicked()
        })
        .inner
    })
    .inner
}

fn timer(ui: &mut egui::Ui, seconds: f64, state: &str, color: Color32) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 9.;
        let t = clock(seconds);
        let point = if t.len() > 5 {
            32.
        } else if ui.available_width() < 380. {
            42.
        } else if spacious(ui) {
            60.
        } else {
            51.
        };
        ui.label(heading(t, point).color(if seconds > 0. { color } else { TEXT }));
        ui.add_space(5.);
        let (dot, _) = ui.allocate_exact_size(vec2(7., 7.), egui::Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.5, color);
        ui.label(RichText::new(state).size(14.).color(color));
    });
}
fn frame_label(fps: u32) -> String {
    format!("{fps} кадров/с")
}

fn size(rate: u32, seconds: u32) -> String {
    format_size(clip_megabytes(rate, seconds))
}
fn format_size(mb: u32) -> String {
    if mb < 1000 {
        format!("{mb} МБ")
    } else {
        format!("{:.2} ГБ", mb as f32 / 1000.0).replace('.', ",")
    }
}

#[derive(Clone, Copy)]
enum Action {
    Record,
    Primary,
    Secondary,
    Danger,
}
fn button(ui: &mut egui::Ui, label: &str, enabled: bool, action: Action) -> egui::Response {
    let (fill, hover, fg, icon) = match action {
        Action::Primary if enabled => (
            accent(ui),
            tint(accent(ui), Color32::WHITE, 0.3),
            BACKGROUND,
            None,
        ),
        Action::Record => (
            SURFACE,
            Color32::from_rgb(57, 53, 64),
            TEXT,
            Some(Glyph::Record),
        ),
        Action::Danger => (
            DANGER,
            Color32::from_rgb(88, 44, 55),
            RED,
            Some(Glyph::Stop),
        ),
        _ => (CARD, SURFACE, SOFT, None),
    };
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            let (r, response) =
                ui.allocate_exact_size(vec2(ui.available_width(), 44.), egui::Sense::click());
            let p = ui.painter();
            p.rect_filled(r, 7, if response.hovered() { hover } else { fill });
            if fill == CARD || fill == SURFACE {
                p.rect_stroke(r, 7, Stroke::new(1_f32, BORDER), egui::StrokeKind::Inside);
            }
            let text = p.layout_no_wrap(
                label.to_string(),
                FontId::new(
                    if r.width() < 160. { 14. } else { 15. },
                    egui::FontFamily::Name("heading".into()),
                ),
                fg,
            );
            let start = r.center() - text.size() * 0.5;
            let mut dx = 0.;
            if let Some(icon) = icon {
                controls::draw(p, pos2(start.x - 6., r.center().y), icon, RED);
                dx = 13.;
            }
            p.galley(start + vec2(dx, 0.), text, fg);
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        })
        .inner;
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    focus_ring(ui, &response);
    response
}

fn small_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(label).min_size(egui::vec2(36.0, 34.0)),
    );
    focus_ring(ui, &response);
    response
}

fn focus_ring(ui: &egui::Ui, response: &egui::Response) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(1.0),
            CornerRadius::same(7),
            Stroke::new(2.0_f32, accent(ui)),
            egui::StrokeKind::Outside,
        );
    }
}

fn monitor_name(index: usize, monitor: &Monitor) -> String {
    format!(
        "Экран {} · {} × {}",
        index + 1,
        monitor.rect[2] - monitor.rect[0],
        monitor.rect[3] - monitor.rect[1]
    )
}

fn clock(seconds: f64) -> String {
    let seconds = seconds.max(0.0).floor() as u64;
    if seconds >= 3600 {
        format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn audio_level(ui: &mut egui::Ui, name: &str, value: &mut f32, peak: f32, enabled: bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        glyph(
            ui,
            if name == "Микрофон" {
                Glyph::Mic
            } else {
                Glyph::Volume
            },
            SOFT,
        );
        let label = ui.add_sized(
            [85., 34.],
            egui::Label::new(RichText::new(name).color(SOFT)).halign(egui::Align::Min),
        );
        if !enabled {
            muted(ui, "Выключено");
            return;
        }
        let width = (ui.available_width() - 51.).max(60.);
        ui.spacing_mut().slider_width = width;
        ui.spacing_mut().slider_rail_height = 5.;
        ui.spacing_mut().interact_size.y = 21.;
        ui.visuals_mut().selection.bg_fill = accent(ui);
        ui.visuals_mut().widgets.hovered.bg_fill = accent(ui);
        ui.visuals_mut().widgets.active.bg_fill = TEXT;
        ui.visuals_mut().widgets.inactive.fg_stroke = Stroke::new(2_f32, accent(ui));
        let response = ui
            .add(
                egui::Slider::new(value, 0.0..=1.5)
                    .show_value(false)
                    .handle_shape(egui::style::HandleShape::Circle)
                    .trailing_fill(true)
                    .step_by(0.01),
            )
            .labelled_by(label.id);
        changed |= response.changed();
        focus_ring(ui, &response);
        if response.double_clicked() {
            *value = 1.;
            changed = true;
        }
        ui.label(
            RichText::new(format!("{:.0}%", *value * 100.))
                .color(TEXT)
                .size(14.),
        );
        let p = ui.painter();
        for n in 0..28 {
            let x = response.rect.left() + width * n as f32 / 28.;
            let color = if (n as f32) < peak.sqrt() * 28. {
                if n > 25 {
                    RED
                } else {
                    accent(ui)
                }
            } else {
                BORDER
            };
            p.rect_filled(
                egui::Rect::from_min_size(
                    pos2(x, response.rect.center().y + 13.),
                    vec2((width / 28. - 2.).max(1.), 3.),
                ),
                1,
                color,
            );
        }
    });
    changed
}

fn switch(ui: &mut egui::Ui, label: &str, value: &mut bool, enabled: bool, tip: &str) -> bool {
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            let (r, response) =
                ui.allocate_exact_size(vec2(ui.available_width(), 28.), egui::Sense::click());
            if response.clicked() {
                *value = !*value;
            }
            let p = ui.painter();
            p.text(
                r.left_center(),
                egui::Align2::LEFT_CENTER,
                label,
                FontId::proportional(15.),
                if response.hovered() { TEXT } else { SOFT },
            );
            let track =
                egui::Rect::from_center_size(r.right_center() - vec2(18., 0.), vec2(36., 20.));
            p.rect_filled(
                track,
                10,
                if *value {
                    accent(ui)
                } else {
                    Color32::from_rgb(74, 72, 81)
                },
            );
            p.circle_filled(
                track.center() + vec2(if *value { 8. } else { -8. }, 0.),
                7.,
                if *value { BACKGROUND } else { TEXT },
            );
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        })
        .inner
        .on_hover_text(tip)
        .on_disabled_hover_text(
            "Проверь аудиоустройства и останови захват для изменения настроек.",
        );
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, *value, label)
    });
    focus_ring(ui, &response);
    response.clicked()
}

fn device_combo(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    selected: &mut Option<String>,
    devices: &[String],
) -> bool {
    let label = muted(ui, label);
    let mut changed = false;
    let response = egui::ComboBox::from_id_salt(id)
        .width(ui.available_width())
        .selected_text(selected.as_deref().unwrap_or("По умолчанию в Windows"))
        .show_ui(ui, |ui| {
            changed |= ui
                .selectable_value(selected, None, "По умолчанию в Windows")
                .changed();
            for name in devices {
                changed |= ui
                    .selectable_value(selected, Some(name.clone()), name)
                    .changed();
            }
        })
        .response
        .labelled_by(label.id);
    focus_ring(ui, &response);
    changed
}
