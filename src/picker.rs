use super::*;
use crate::window::{self, Preview, Target};

pub(super) struct SourcePrompt {
    next: Config,
    label: String,
    when: Instant,
    display_label: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Decision {
    Ignore,
    Ask,
    Change,
}

fn decide(old: &Config, next: &Config, status: &Status, confirmed: bool) -> Decision {
    let same = if old.window_mode && next.window_mode {
        old.window
            .as_deref()
            .zip(next.window.as_deref())
            .is_some_and(|(a, b)| a.hwnd == b.hwnd && a.pid == b.pid)
    } else {
        !old.window_mode
            && !next.window_mode
            && (old.adapter, old.output) == (next.adapter, next.output)
    };
    if same || status.recording || status.finishing {
        Decision::Ignore
    } else if !confirmed
        && (status.buffering || status.active || status.recovering || status.connecting)
    {
        Decision::Ask
    } else {
        Decision::Change
    }
}

struct Tile {
    target: Target,
    preview: Option<Preview>,
}
pub(super) struct Picker {
    pub(super) apps: bool,
    tiles: Vec<Tile>,
    message: String,
}

impl Picker {
    pub(super) fn new() -> Self {
        Self {
            apps: true,
            tiles: window::enumerate()
                .into_iter()
                .map(|target| Tile {
                    target,
                    preview: None,
                })
                .collect(),
            message: String::new(),
        }
    }
    fn grid(&mut self, ui: &mut egui::Ui, hwnd: usize) -> Option<Target> {
        if self.tiles.is_empty() {
            muted(ui, "Нет доступных окон. Открой приложение и обнови список.");
        }
        let mut chosen = None;
        let gap = 14.;
        let cols = if ui.available_width() >= 970. {
            3
        } else if ui.available_width() >= 530. {
            2
        } else {
            1
        };
        let w = ((ui.available_width() - gap * (cols - 1) as f32) / cols as f32).floor();
        let h = (w * 0.53).clamp(125., 245.);
        for row in self.tiles.chunks_mut(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for tile in row {
                    let (r, response) =
                        ui.allocate_exact_size(vec2(w, h + 40.), egui::Sense::click());
                    if !ui.is_rect_visible(r) {
                        tile.preview = None;
                        continue;
                    }
                    let p = ui.painter();
                    let area = egui::Rect::from_min_size(r.min, vec2(w, h));
                    p.rect_filled(area, 8, Color32::from_rgb(10, 10, 12));
                    let target = &tile.target;
                    let ready = target.ready();
                    if tile.preview.is_none() {
                        tile.preview = Preview::new(hwnd, target);
                    }
                    let visible = tile.preview.as_ref().is_some_and(|preview| {
                        preview.show(area.shrink(5.), ui.clip_rect(), ui.ctx().pixels_per_point())
                    });
                    if !visible {
                        p.text(
                            area.center(),
                            egui::Align2::CENTER_CENTER,
                            "Нет предпросмотра",
                            FontId::proportional(14.),
                            MUTED,
                        );
                    }
                    let color = if response.hovered() {
                        accent(ui)
                    } else {
                        BORDER
                    };
                    p.rect_stroke(
                        area,
                        8,
                        Stroke::new(1.5_f32, color),
                        egui::StrokeKind::Inside,
                    );
                    let origin = pos2(r.left() + 2., r.bottom() - 21.);
                    controls::draw(
                        p,
                        origin + vec2(10., 0.),
                        Glyph::Display,
                        if ready.is_ok() { accent(ui) } else { AMBER },
                    );
                    let label = if ready.is_ok() {
                        target.title.clone()
                    } else {
                        format!("Недоступно · {}", target.title)
                    };
                    let mut job = egui::text::LayoutJob::simple_singleline(
                        label,
                        FontId::proportional(15.),
                        TEXT,
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(w - 38.);
                    let galley = ui.fonts_mut(|f| f.layout_job(job));
                    p.galley(origin + vec2(30., -galley.size().y * 0.5), galley, TEXT);
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &target.title)
                    });
                    focus_ring(ui, &response);
                    if response
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        match ready {
                            Ok(()) => chosen = Some(target.clone()),
                            Err(e) => self.message = e.to_string(),
                        }
                    }
                }
            });
        }
        chosen
    }
}
impl App {
    pub(super) fn picker_page(&mut self, ui: &mut egui::Ui) {
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        if self.status.recording || self.busy() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            return;
        }
        let mut back = false;
        ui.horizontal_wrapped(|ui| {
            back = nav(ui, Glyph::Back, "Назад", true).clicked();
            title(ui, "Источник видео");
            if small_button(ui, "Обновить", true).clicked() {
                picker = Picker::new();
                self.refresh_devices();
            }
        });
        if back {
            return;
        }
        ui.add_space(6.);
        ui.columns(2, |cols| {
            for (i, col) in cols.iter_mut().enumerate() {
                let apps = i == 0;
                let active = picker.apps == apps;
                let label = if apps {
                    "Приложения"
                } else {
                    "Весь экран"
                };
                if col
                    .add_sized(
                        [col.available_width(), 38.],
                        egui::Button::new(RichText::new(label).color(if active {
                            accent(col)
                        } else {
                            SOFT
                        }))
                        .fill(if active {
                            tint(CARD, accent(col), 0.18)
                        } else {
                            CARD
                        }),
                    )
                    .clicked()
                {
                    picker.apps = apps;
                    picker.message.clear();
                    if !apps {
                        for tile in &mut picker.tiles {
                            tile.preview = None;
                        }
                    }
                }
            }
        });
        if self.status.buffering {
            ui.colored_label(AMBER, "При смене источника буфер начнётся заново.");
        }
        if !picker.message.is_empty() {
            ui.colored_label(AMBER, &picker.message);
        }
        ui.add_space(4.);
        if picker.apps {
            muted(
                ui,
                "Выбери окно для записи и откатов. Звук компьютера включает все приложения.",
            );
            ui.add_space(4.);
            if let Some(target) = picker.grid(ui, self.hwnd) {
                let mut next = self.cfg.clone();
                if let Some(r) = target.rect() {
                    if let Some(m) = self.monitors.iter().max_by_key(|m| {
                        let [x, y, right, bottom] = m.rect;
                        i64::from((right.min(r.right) - x.max(r.left)).max(0))
                            * i64::from((bottom.min(r.bottom) - y.max(r.top)).max(0))
                    }) {
                        next.adapter = m.adapter;
                        next.output = m.output;
                    }
                }
                let label = target.title.chars().take(50).collect();
                next.window = Some(Box::new(target));
                next.window_mode = true;
                self.request_source(SourcePrompt {
                    next,
                    label,
                    when: Instant::now(),
                    display_label: None,
                });
                return;
            }
        } else if self.monitor_selector(ui) {
            return;
        }
        self.picker = Some(picker);
    }
    pub(super) fn choose_monitor(&mut self, index: usize, monitor: &Monitor, when: Instant) {
        let next = Config {
            window_mode: false,
            window: None,
            adapter: monitor.adapter,
            output: monitor.output,
            ..self.cfg.clone()
        };
        self.request_source(SourcePrompt {
            next,
            label: monitor_name(index, monitor),
            when,
            display_label: Some(monitor.label.clone()),
        });
    }
    fn request_source(&mut self, prompt: SourcePrompt) {
        if self.source_prompt.is_some() {
            return;
        }
        let status = self.engine.status();
        match decide(&self.cfg, &prompt.next, &status, false) {
            Decision::Ignore => {}
            Decision::Ask => self.source_prompt = Some(prompt),
            Decision::Change => self.apply_source(prompt.next, false),
        }
    }

    fn apply_source(&mut self, next: Config, restart: bool) {
        self.cfg.adapter = next.adapter;
        self.cfg.output = next.output;
        self.cfg.window_mode = next.window_mode;
        self.cfg.window = next.window;
        self.cfg.window_identity = if self.cfg.auto_buffer {
            self.cfg.window.as_deref().and_then(|w| w.identity())
        } else {
            None
        };
        self.config_changed();
        if restart {
            self.capture_action(Command::Start(self.cfg.clone()), Pending::Monitor);
        }
    }

    pub(super) fn confirm_source(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.source_prompt.take() else {
            return;
        };
        let expired = || prompt.when.elapsed() >= Duration::from_secs(60);
        if expired() || !self.status.buffering || self.status.recording || self.allow_exit {
            return;
        }
        let ready = !self.status.saving_replay && !self.busy();
        // Ignore the second click of a double-click on the monitor tile.
        if prompt.when.elapsed() < Duration::from_millis(400) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let popup = egui::Modal::new(egui::Id::new("source-reset"))
            .frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1_f32, BORDER))
                    .corner_radius(14)
                    .inner_margin(18),
            )
            .backdrop_color(Color32::from_black_alpha(165))
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 60.).clamp(240., 370.));
                ui.spacing_mut().item_spacing.y = 9.;
                title(ui, "Сменить источник?");
                ui.label(RichText::new(&prompt.label).color(accent(ui)).size(15.));
                ui.label(
                    RichText::new("Буфер будет сброшен")
                        .color(AMBER)
                        .strong()
                        .size(17.),
                );
                if self.status.buffered >= 1. {
                    ui.label(format!(
                        "Потеряешь последние {}. Сохранённые клипы останутся.",
                        clock(self.status.buffered)
                    ));
                } else {
                    ui.label("Накопленный откат пропадёт. Сохранённые клипы останутся.");
                }
                if !ready {
                    muted(ui, "Дождись завершения текущей операции.");
                }
                ui.add_space(4.);
                ui.horizontal_wrapped(|ui| {
                    let cancel = small_button(ui, "Отмена", true).clicked();
                    let confirm = ui
                        .add_enabled(
                            ready && prompt.when.elapsed() >= Duration::from_millis(400),
                            egui::Button::new(RichText::new("Сбросить и переключить").color(RED))
                                .fill(DANGER)
                                .min_size(vec2(0., 34.)),
                        )
                        .clicked();
                    (cancel, confirm)
                })
                .inner
            });
        if popup.inner.0 || popup.should_close() {
            return;
        }
        if !popup.inner.1 {
            self.source_prompt = Some(prompt);
            return;
        }
        let status = self.engine.status();
        if expired()
            || !status.buffering
            || status.saving_replay
            || decide(&self.cfg, &prompt.next, &status, true) != Decision::Change
        {
            return;
        }
        let available = if let Some(label) = prompt.display_label {
            monitors::enumerate().is_ok_and(|list| {
                list.iter().any(|m| {
                    m.label == label
                        && (m.adapter, m.output) == (prompt.next.adapter, prompt.next.output)
                })
            })
        } else {
            prompt
                .next
                .window
                .as_deref()
                .is_some_and(|w| w.ready().is_ok())
        };
        if available {
            self.apply_source(prompt.next, true);
        } else {
            self.set_notice(
                Tone::Warning,
                "Источник недоступен. Текущий буфер сохранён.",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changing_screen_requires_confirmation_before_restarting() {
        let old = Config::default();
        let next = Config {
            output: 1,
            ..old.clone()
        };
        let mut s = Status {
            buffering: true,
            active: true,
            buffered: 180.,
            ..Default::default()
        };
        assert_eq!(decide(&old, &next, &s, false), Decision::Ask);
        assert_eq!(decide(&old, &old, &s, false), Decision::Ignore);
        assert_eq!(decide(&old, &next, &s, true), Decision::Change);
        assert_eq!(old.output, 0);
        s.recording = true;
        assert_eq!(decide(&old, &next, &s, true), Decision::Ignore);
        s.recording = false;
        s.active = false;
        s.recovering = true;
        assert_eq!(decide(&old, &next, &s, false), Decision::Ask);
        assert_eq!(
            decide(&old, &next, &Status::default(), false),
            Decision::Change
        );
        let window = Config {
            window_mode: true,
            ..old.clone()
        };
        assert_eq!(decide(&old, &window, &s, false), Decision::Ask);
    }
}
