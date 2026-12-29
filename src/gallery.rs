use super::*;
use crate::{
    clips::{self, Clip, Meta},
    playback::Player,
};
use egui::{Align2, ColorImage, Rect, Sense, StrokeKind, TextureHandle, TextureOptions};
use std::thread;

const FILTERS: [&str; 4] = ["Все", "Откаты", "Записи", "Нарезки"];
const PER_PAGE: usize = 12;
type Reply<T> = mpsc::Receiver<Result<T, String>>;
fn work<T: Send + 'static>(
    ctx: &egui::Context,
    job: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Reply<T> {
    let ctx = ctx.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(job().map_err(|e| format!("{e:#}")));
        ctx.request_repaint();
    });
    rx
}
fn poll<T>(rx: &mut Option<Reply<T>>) -> Option<Result<T, String>> {
    match rx.as_ref()?.try_recv() {
        Ok(value) => {
            *rx = None;
            Some(value)
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            *rx = None;
            Some(Err("Не удалось выполнить операцию".into()))
        }
        _ => None,
    }
}
fn texture(ctx: &egui::Context, image: ColorImage) -> TextureHandle {
    ctx.load_texture("clip", image, TextureOptions::LINEAR)
}
fn preview_frame(ctx: &egui::Context, current: &mut Option<TextureHandle>, image: ColorImage) {
    // Same-size uploads can reuse the existing GPU storage. A size change
    // also detaches the editor from the gallery's shared 352x198 cover.
    if let Some(tex) = current.as_mut().filter(|tex| tex.size() == image.size) {
        tex.set_partial([0, 0], image, TextureOptions::LINEAR);
    } else {
        *current = Some(texture(ctx, image));
    }
}
fn paint_image(ui: &egui::Ui, tex: &TextureHandle, rect: Rect, radius: u8) {
    egui::Image::new(tex)
        .corner_radius(radius)
        .paint_at(ui, rect);
}
fn triangle(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    p.add(egui::Shape::convex_polygon(
        vec![
            c + vec2(-r * 0.65, -r),
            c + vec2(r, 0.),
            c + vec2(-r * 0.65, r),
        ],
        col,
        Stroke::NONE,
    ));
}
fn stamp(t: f64) -> String {
    let tenths = (t.max(0.) * 10.).round() as u64;
    format!("{}.{:01}", clock(tenths as f64 / 10.), tenths % 10)
}
fn pretty(clip: &Clip) -> String {
    let name = clip.name();
    if let Some(t) = name
        .strip_prefix("Replay-")
        .or_else(|| name.strip_prefix("Recording-"))
        .or_else(|| name.strip_prefix("Trim-Replay-"))
        .or_else(|| name.strip_prefix("Trim-Recording-"))
    {
        if t.is_ascii() && t.len() >= 19 && t.as_bytes()[10] == b'_' {
            let kind = ["Клип", "Откат", "Запись", "Нарезка"][clip.kind()];
            return format!(
                "{}  ·  {}.{}   {}",
                kind,
                &t[8..10],
                &t[5..7],
                t[11..19].replace('-', ":")
            );
        }
    }
    name
}

struct Card {
    clip: Clip,
    cover: Option<TextureHandle>,
    meta: Option<Meta>,
    error: Option<String>,
}

type Cover = (usize, Result<(Meta, Option<ColorImage>), String>);
pub(super) struct Gallery {
    dir: PathBuf,
    clips: Vec<Clip>,
    scan: Option<Reply<Vec<Clip>>>,
    cards: Vec<Card>,
    covers: Option<mpsc::Receiver<Cover>>,
    page: usize,
    filter: usize,
    query: String,
    matches: usize,
    edit: Option<Editor>,
    message: Option<(Color32, String)>,
    saved: Option<PathBuf>,
    revealing: Option<Reply<()>>,
    pub(super) dirty: bool,
    job: Option<thread::JoinHandle<anyhow::Result<Option<PathBuf>>>>,
}
impl Drop for Gallery {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            let _ = job.join();
        }
    }
}
impl Gallery {
    pub(super) fn new(folder: String, ctx: &egui::Context) -> Self {
        let mut g = Self {
            dir: folder.into(),
            clips: Vec::new(),
            scan: None,
            cards: Vec::new(),
            covers: None,
            page: 0,
            filter: 0,
            query: String::new(),
            matches: 0,
            edit: None,
            message: None,
            saved: None,
            revealing: None,
            dirty: false,
            job: None,
        };
        g.refresh(ctx);
        g
    }
    pub(super) fn in_editor(&self) -> bool {
        self.edit.is_some()
    }
    pub(super) fn pause(&mut self) {
        if let Some(ed) = &mut self.edit {
            ed.stop();
        }
    }
    fn refresh(&mut self, ctx: &egui::Context) {
        self.dirty = false;
        self.covers = None;
        let dir = self.dir.clone();
        self.scan = Some(work(ctx, move || clips::scan(&dir)));
    }
    fn reload(&mut self, ctx: &egui::Context) {
        let q = self.query.to_lowercase();
        let hits: Vec<_> = self
            .clips
            .iter()
            .filter(|c| {
                (self.filter == 0 || c.kind() == self.filter)
                    && (q.is_empty()
                        || c.name().to_lowercase().contains(&q)
                        || pretty(c).to_lowercase().contains(&q))
            })
            .collect();
        self.matches = hits.len();
        self.page = self.page.min(hits.len().saturating_sub(1) / PER_PAGE);
        self.cards = hits
            .into_iter()
            .skip(self.page * PER_PAGE)
            .take(PER_PAGE)
            .map(|c| Card {
                clip: c.clone(),
                cover: None,
                meta: None,
                error: None,
            })
            .collect();
        let paths: Vec<_> = self.cards.iter().map(|c| c.clip.path.clone()).collect();
        let (tx, rx) = mpsc::sync_channel(2);
        self.covers = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            for (i, path) in paths.into_iter().enumerate() {
                let result = clips::probe(&path)
                    .map(|m| {
                        let cover =
                            clips::still(&path, (m.duration * 0.24).min(1.5), [352, 198]).ok();
                        (m, cover)
                    })
                    .map_err(|e| e.to_string());
                if tx.send((i, result)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            let result = self
                .job
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Ошибка обработки клипа")));
            match result {
                Ok(path) => {
                    self.edit = None;
                    self.filter = 0;
                    self.page = 0;
                    self.query.clear();
                    self.message = path.is_none().then(|| {
                        (
                            ctx.style().visuals.hyperlink_color,
                            "Клип перемещён в корзину".into(),
                        )
                    });
                    self.saved = path;
                    self.dirty = true;
                }
                Err(e) => self.message = Some((RED, format!("{e:#}"))),
            }
        }
        if self.dirty && self.edit.is_none() && self.scan.is_none() {
            self.refresh(ctx);
        }
        if let Some(result) = poll(&mut self.scan) {
            match result {
                Ok(list) => {
                    self.clips = list;
                    self.reload(ctx);
                }
                Err(e) => self.message = Some((RED, e)),
            }
        }
        if let Some(rx) = &self.covers {
            for (index, result) in rx.try_iter() {
                let card = &mut self.cards[index];
                match result {
                    Ok((meta, img)) => {
                        card.meta = Some(meta);
                        card.cover = img.map(|img| texture(ctx, img));
                    }
                    Err(e) => card.error = Some(e),
                }
            }
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        active: bool,
        visible: bool,
        ask: &mut bool,
        open_folder: impl FnOnce(),
    ) -> bool {
        self.poll(ui.ctx());
        if let Some(Err(e)) = poll(&mut self.revealing) {
            self.message = Some((RED, e));
        }
        let mut reveal = None;
        let mut delete_now = false;
        let busy = self.job.is_some();
        let editing = self.edit.is_some();
        let mut back = false;
        ui.horizontal(|ui| {
            let narrow = ui.available_width() < 510.;
            back = nav(
                ui,
                Glyph::Back,
                if narrow {
                    ""
                } else if editing {
                    "Все клипы"
                } else {
                    "К записи"
                },
                !busy,
            )
            .on_hover_text("Назад · Esc")
            .clicked();
            if !editing {
                ui.label(heading("Клипы", 23.));
                muted(ui, self.clips.len().to_string());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(ed) = &mut self.edit {
                    if nav(ui, Glyph::Trash, "", !busy)
                        .on_hover_text("Удалить клип в корзину")
                        .clicked()
                    {
                        ed.stop();
                        if *ask {
                            ed.confirm_delete = Some(true);
                        } else {
                            delete_now = true;
                        }
                    }
                    if nav(ui, Glyph::Folder, "", !busy && self.revealing.is_none())
                        .on_hover_text("Показать в папке")
                        .clicked()
                    {
                        ed.stop();
                        reveal = Some(ed.clip.path.clone());
                    }
                    if !narrow {
                        ui.add(egui::Label::new(heading(pretty(&ed.clip), 17.)).truncate())
                            .on_hover_text(ed.clip.name());
                    }
                } else {
                    if nav(ui, Glyph::Folder, if narrow { "" } else { "Папка" }, true)
                        .on_hover_text("Открыть в проводнике")
                        .clicked()
                    {
                        open_folder();
                    }
                    if nav(ui, Glyph::Replay, "", self.scan.is_none())
                        .on_hover_text("Обновить")
                        .clicked()
                    {
                        self.message = None;
                        self.saved = None;
                        self.refresh(ui.ctx());
                    }
                }
            });
        });
        if !busy
            && !ui.ctx().wants_keyboard_input()
            && !self
                .edit
                .as_ref()
                .is_some_and(|e| e.confirm_delete.is_some())
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            back = true;
        }
        if back {
            if self.edit.take().is_none() {
                return true;
            }
            self.message = None;
            ui.ctx().request_repaint();
            return false;
        }
        if let Some(path) = &self.saved {
            ui.horizontal(|ui| {
                let compact = ui.available_width() < 500.;
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if nav(
                    ui,
                    Glyph::Folder,
                    if compact {
                        ""
                    } else {
                        "Показать в папке"
                    },
                    self.revealing.is_none(),
                )
                .on_hover_text("Открыть папку и выделить сохранённую копию")
                .clicked()
                {
                    reveal = Some(path.clone());
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Копия сохранена  ·  {name}")).color(accent(ui)),
                    )
                    .truncate(),
                )
                .on_hover_text(path.display().to_string());
            });
        }
        if let Some(path) = reveal {
            self.message = None;
            self.revealing = Some(work(ui.ctx(), move || clips::reveal(&path)));
        }
        if let Some((c, msg)) = &self.message {
            ui.colored_label(*c, msg);
        }
        if let Some(ed) = &mut self.edit {
            if !visible {
                ed.stop();
            }
            let action = if delete_now {
                Some(Action::Bin)
            } else {
                ui.add_enabled_ui(!busy, |ui| ed.show(ui, active, ask))
                    .inner
            };
            if busy {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            } else if let Some(action) = action {
                ed.stop();
                if matches!(action, Action::Bin) {
                    ed.tiles = None;
                    ed.seek = None;
                    ed.preview = None;
                    ed.snap = None;
                }
                let clip = ed.clip.clone();
                let meta = ed.meta.clone();
                let (from, to) = (ed.start, ed.end);
                self.message = Some((
                    accent(ui),
                    match action {
                        Action::Trim(_) => "Сохраняю копию…",
                        Action::Bin => "Перемещаю в корзину…",
                    }
                    .into(),
                ));
                self.job = Some(thread::spawn(move || match action {
                    Action::Trim(track) => clips::trim(&clip, &meta, from, to, track).map(Some),
                    Action::Bin => {
                        clips::recycle(&clip)?;
                        Ok(None)
                    }
                }));
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            }
        } else {
            self.grid(ui);
            if let Some(editor) = &mut self.edit {
                editor.muted = active;
            }
        }
        false
    }

    fn grid(&mut self, ui: &mut egui::Ui) {
        let mut change = false;
        let compact = ui.available_width() < 550.;
        let search = |ui: &mut egui::Ui, text: &mut String| {
            ui.add(
                egui::TextEdit::singleline(text)
                    .desired_width(if compact {
                        ui.available_width() - 12.
                    } else {
                        190.
                    })
                    .hint_text("Найти по дате или имени"),
            )
            .changed()
        };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().interact_size.y = 30.;
            for (i, name) in FILTERS.iter().enumerate() {
                change |= ui.selectable_value(&mut self.filter, i, *name).changed();
            }
            if !compact {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    change |= search(ui, &mut self.query);
                });
            }
        });
        if compact {
            change |= search(ui, &mut self.query);
        }
        if change {
            self.page = 0;
            self.reload(ui.ctx());
        }
        if self.matches > PER_PAGE {
            ui.horizontal(|ui| {
                let mut next = self.page;
                if small_button(ui, "Назад", self.page > 0).clicked() {
                    next -= 1;
                }
                muted(
                    ui,
                    format!("{} / {}", self.page + 1, self.matches.div_ceil(PER_PAGE)),
                );
                if small_button(ui, "Дальше", (self.page + 1) * PER_PAGE < self.matches).clicked()
                {
                    next += 1;
                }
                if next != self.page {
                    self.page = next;
                    self.reload(ui.ctx());
                }
            });
        }
        ui.add_space(6.);
        if self.scan.is_some() {
            ui.spinner();
            return;
        }
        if self.cards.is_empty() {
            ui.add_space(70.);
            ui.vertical_centered(|ui| {
                title(
                    ui,
                    if self.clips.is_empty() {
                        "Здесь будут твои клипы"
                    } else {
                        "Ничего не найдено"
                    },
                );
                muted(
                    ui,
                    if self.clips.is_empty() {
                        "Сохрани откат или заверши запись."
                    } else {
                        "Проверь фильтр и строку поиска."
                    },
                );
            });
            return;
        }
        let cols = ((ui.available_width() + 16.) / 246.).floor().clamp(1., 5.) as usize;
        let mut open = None;
        for row in self.cards.chunks(cols) {
            ui.spacing_mut().item_spacing.x = 16.;
            ui.columns(cols, |columns| {
                for (col, card) in columns.iter_mut().zip(row) {
                    if tile(col, card) {
                        if let Some(meta) = card.meta.clone() {
                            open = Some(Editor::new(
                                card.clip.clone(),
                                meta,
                                card.cover.clone(),
                                col.ctx(),
                            ));
                        }
                    }
                }
            });
            ui.add_space(12.);
        }
        if open.is_some() {
            if self
                .cards
                .iter()
                .any(|c| c.meta.is_none() && c.error.is_none())
            {
                self.covers = None;
                self.dirty = true;
            }
            self.message = None;
            self.saved = None;
            self.edit = open;

            ui.ctx().request_repaint();
        }
    }
}

fn tile(ui: &mut egui::Ui, card: &Card) -> bool {
    let w = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(w, w * 9. / 16. + 49.), Sense::click());
    let mut image = rect;
    image.max.y -= 49.;
    let hover = response.hovered() && card.meta.is_some();
    let p = ui.painter();
    p.rect_filled(image, 9, CARD);
    if let Some(tex) = &card.cover {
        paint_image(ui, tex, image, 9);
    } else if card.meta.is_none() {
        p.text(
            image.center(),
            Align2::CENTER_CENTER,
            card.error.as_deref().unwrap_or("Загрузка…"),
            FontId::proportional(13.),
            MUTED,
        );
    }
    if hover {
        p.rect_filled(image, 9, Color32::from_black_alpha(65));
        p.rect_stroke(image, 9, Stroke::new(2_f32, accent(ui)), StrokeKind::Inside);
        p.circle_filled(image.center(), 22., Color32::from_black_alpha(185));
        triangle(p, image.center(), 10., TEXT);
    }
    if let Some(meta) = &card.meta {
        let duration = clock(meta.duration.round());
        let box_size = vec2(16. + duration.len() as f32 * 7.7, 22.);
        let badge = Rect::from_min_size(image.max - box_size - vec2(9., 8.), box_size);
        p.rect_filled(badge, 4, Color32::from_black_alpha(205));
        p.text(
            badge.center(),
            Align2::CENTER_CENTER,
            duration,
            FontId::monospace(13.),
            TEXT,
        );
    }
    let label = pretty(&card.clip);
    let shown = if label.chars().count() > w as usize / 9 {
        format!(
            "{}…",
            label.chars().take(w as usize / 9).collect::<String>()
        )
    } else {
        label
    };
    p.text(
        image.left_bottom() + vec2(0., 8.),
        Align2::LEFT_TOP,
        shown,
        FontId::proportional(15.),
        if hover { accent(ui) } else { TEXT },
    );
    let size = format!("{:.1} МБ", card.clip.size as f64 / 1048576.);
    let desc = card.meta.as_ref().map_or(size.clone(), |m| {
        format!("{} × {}   ·   {size}", m.width, m.height)
    });
    p.text(
        image.left_bottom() + vec2(0., 29.),
        Align2::LEFT_TOP,
        desc,
        FontId::proportional(13.),
        MUTED,
    );
    response
        .on_hover_cursor(if card.meta.is_some() {
            egui::CursorIcon::PointingHand
        } else {
            egui::CursorIcon::Default
        })
        .on_hover_text(card.clip.name())
        .clicked()
}

enum Action {
    Trim(Option<usize>),
    Bin,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    Start,
    End,
    Cursor,
}

// Reserve room for transport, timeline, selection controls and export.
fn preview_height(width: f32, height: f32) -> f32 {
    let reserve = if width < 570. {
        480.
    } else if width < 610. {
        366.
    } else {
        316.
    };
    (width * 9. / 16.).min((height - reserve).max(155.))
}

// Use fixed resolution steps to avoid respawning FFmpeg on every resize.
fn still_size(height: f32, source_height: usize) -> [usize; 2] {
    match height.min(source_height as f32) {
        h if h > 720. => [1920, 1080],
        h if h > 432. => [1280, 720],
        _ => [768, 432],
    }
}
fn playback_size(size: [usize; 2]) -> [usize; 2] {
    if size[1] > 720 {
        [1280, 720]
    } else {
        size
    }
}

struct Editor {
    clip: Clip,
    meta: Meta,
    image: Option<TextureHandle>,
    strip: Vec<TextureHandle>,
    tiles: Option<mpsc::Receiver<ColorImage>>,
    player: Option<Player>,
    start: f64,
    end: f64,
    cursor: f64,
    track: usize,
    muted: bool,
    single: bool,
    drag: Option<Drag>,
    seek: Option<(Instant, f64)>,
    resume_at: Option<Instant>,
    preview: Option<Reply<(f64, ColorImage)>>,
    snap: Option<Reply<f64>>,
    confirm_delete: Option<bool>,
    preview_size: [usize; 2],
    warning: Option<String>,
}
impl Editor {
    fn new(clip: Clip, meta: Meta, image: Option<TextureHandle>, ctx: &egui::Context) -> Self {
        let (tx, rx) = mpsc::sync_channel(2);
        let path = clip.path.clone();
        let ctx = ctx.clone();
        let end = meta.duration;
        thread::spawn(move || {
            for i in 0..10 {
                let t = end * (i as f64 + 0.35) / 10.;
                let Ok(img) = clips::still(&path, t, [144, 81]) else {
                    break;
                };
                if tx.send(img).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            clip,
            meta,
            image,
            strip: Vec::new(),
            tiles: Some(rx),
            player: None,
            start: 0.,
            end,
            cursor: 0.,
            track: 0,
            muted: false,
            single: false,
            drag: None,
            seek: Some((Instant::now(), 0.)),
            resume_at: None,
            preview: None,
            snap: None,
            confirm_delete: None,
            preview_size: [768, 432],
            warning: None,
        }
    }

    fn playing(&self) -> bool {
        self.player.is_some() || self.resume_at.is_some()
    }

    fn stop(&mut self) {
        self.resume_at = None;
        if self.player.take().is_some()
            && self
                .image
                .as_ref()
                .is_some_and(|img| img.size() != self.preview_size)
        {
            self.seek = Some((Instant::now(), self.cursor));
        }
    }

    fn play(&mut self, whole: bool) {
        if self.playing() && !whole {
            self.stop();
            return;
        }
        self.stop();
        // Keep the last still visible while the decoder starts.
        let size = playback_size(self.preview_size);
        self.warning = None;
        self.preview = None;
        self.seek = None;
        if whole || self.cursor < self.start || self.cursor >= self.end - 0.045 {
            self.cursor = self.start;
        }
        let track = (!self.muted && !self.meta.audio.is_empty()).then_some(self.track);
        match Player::new(&self.clip.path, self.cursor, self.end, track, size) {
            Ok(p) => self.player = Some(p),
            Err(e) => self.warning = Some(e.to_string()),
        }
    }

    fn seek_to(&mut self, t: f64) {
        self.stop();
        self.cursor = t.clamp(0., self.meta.duration);
        self.seek = Some((Instant::now() + Duration::from_millis(70), self.cursor));
    }

    // Drop the old audio/video immediately. Keep the play intent across repeated
    // keys and drag events without launching a decoder for every mouse movement.
    fn move_cursor(&mut self, ctx: &egui::Context, t: f64) {
        let resume = self.playing();
        self.seek_to(t);
        if resume {
            self.resume_at = Some(Instant::now() + Duration::from_millis(50));
        }
        ctx.request_repaint();
    }
    fn set_start(&mut self, ctx: &egui::Context, at: f64) {
        let t = at.clamp(0., (self.end - 0.1).max(0.));
        self.stop();
        self.warning = None;
        let path = self.clip.path.clone();
        self.snap = Some(work(ctx, move || clips::keyframe(&path, t)));
    }

    fn set_end(&mut self, t: f64) {
        self.end = t.max(self.start + 0.1).min(self.meta.duration);
        self.seek_to(self.end);
    }
    fn update(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.tiles {
            for img in rx.try_iter() {
                self.strip.push(texture(ctx, img));
            }
        }
        if let Some(result) = poll(&mut self.snap) {
            match result {
                Ok(t) if t + 0.0999 <= self.end => {
                    self.start = t;
                    self.seek_to(t);
                }
                _ => {
                    self.warning =
                        Some("Не удалось выбрать начало. Сдвинь границу чуть левее.".into())
                }
            }
        }
        if let Some(deadline) = self.resume_at.filter(|_| self.drag.is_none()) {
            if self.cursor >= self.end - 0.045 {
                // Seeking to the end should show the last still, not loop.
                self.resume_at = None;
            } else if deadline > Instant::now() {
                ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
                return;
            } else {
                self.resume_at = None;
                self.play(false);
                ctx.request_repaint();
            }
        }
        if let Some(p) = &mut self.player {
            match p.tick(&mut self.cursor) {
                Ok(img) => {
                    if let Some(img) = img {
                        preview_frame(ctx, &mut self.image, img);
                    }
                    if p.silent {
                        self.warning =
                            Some("Звук предпросмотра недоступен. Дорожки файла сохранены.".into());
                    }
                    if self.cursor >= self.end {
                        self.stop();
                    }
                }
                Err(e) => {
                    self.warning = Some(e.to_string());
                    self.stop();
                }
            }
            if let Some(player) = &self.player {
                // egui subtracts predicted_dt from requested delays. The player
                // already supplies a deadline; don't poll before that frame.
                let lead =
                    ctx.input(|i| Duration::try_from_secs_f32(i.predicted_dt).unwrap_or_default());
                ctx.request_repaint_after(player.next_tick() + lead);
            } else {
                // stop() can queue a higher-resolution still at the end.
                ctx.request_repaint();
            }
            return;
        }
        if let Some(result) = poll(&mut self.preview) {
            match result {
                Ok((at, img)) if (self.cursor - at).abs() < 0.0001 => {
                    preview_frame(ctx, &mut self.image, img)
                }
                Err(e) if self.seek.is_none() => self.warning = Some(e),
                _ => {}
            }
        }
        if let Some((deadline, t)) = self.seek {
            if deadline <= Instant::now() && self.preview.is_none() {
                let path = self.clip.path.clone();
                let at = t.min((self.meta.duration - 0.075).max(0.));
                let size = self.preview_size;
                self.preview = Some(work(ctx, move || Ok((t, clips::still(&path, at, size)?))));
                self.seek = None;
            } else if self.preview.is_none() {
                ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            }
        }
    }

    fn audio_control(&mut self, ui: &mut egui::Ui, active: bool) {
        let playing = self.player.is_some();
        if !self.meta.audio.is_empty() {
            let old = (self.track, self.muted);
            let label = if self.muted {
                "Без звука"
            } else if self.meta.audio.len() == 1 {
                "Со звуком"
            } else {
                &self.meta.audio[self.track]
            };
            egui::ComboBox::from_id_salt("clip-track")
                .selected_text(label)
                .width(138.)
                .show_ui(ui, |ui| {
                    for (i, t) in self.meta.audio.iter().enumerate() {
                        if ui
                            .selectable_label(!self.muted && self.track == i, t)
                            .clicked()
                        {
                            self.track = i;
                            self.muted = false;
                        }
                    }
                    if ui.selectable_label(self.muted, "Без звука").clicked() {
                        self.muted = true;
                    }
                })
                .response
                .on_hover_text("Дорожка предпросмотра");
            if old != (self.track, self.muted) && playing {
                self.stop();
                self.play(false);
            }
        }
        if active && !self.muted && !self.meta.audio.is_empty() {
            muted(ui, "Звук попадёт в захват");
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, active: bool, ask: &mut bool) -> Option<Action> {
        let full = ui.available_width();
        let h = preview_height(full, ui.ctx().content_rect().height());
        let target = still_size(h * ui.ctx().pixels_per_point(), self.meta.height);
        if target != self.preview_size {
            self.preview_size = target;
            if self.player.is_none() && self.seek.is_none() && self.confirm_delete.is_none() {
                self.seek = Some((Instant::now() + Duration::from_millis(120), self.cursor));
            }
        }
        self.update(ui.ctx());
        let keys = ui.is_enabled()
            && self.confirm_delete.is_none()
            && !ui.ctx().wants_keyboard_input()
            && !egui::Popup::is_any_open(ui.ctx());
        let key = |k| keys && ui.input(|i| i.key_pressed(k));
        if key(egui::Key::Space) && self.snap.is_none() {
            self.play(false);
        }
        if key(egui::Key::ArrowLeft) {
            self.move_cursor(ui.ctx(), self.cursor - 0.1);
        }
        if key(egui::Key::ArrowRight) {
            self.move_cursor(ui.ctx(), self.cursor + 0.1);
        }
        if key(egui::Key::I) {
            self.set_start(ui.ctx(), self.cursor);
        }
        if key(egui::Key::O) {
            self.set_end(self.cursor);
        }
        let (area, click) = ui.allocate_exact_size(vec2(full, h), Sense::click());
        ui.painter()
            .rect_filled(area, 9, Color32::from_rgb(7, 7, 9));
        if let Some(img) = &self.image {
            paint_image(
                ui,
                img,
                Rect::from_center_size(area.center(), vec2(h * 16. / 9., h)),
                6,
            );
        }
        let playing = self.playing();
        if !playing && (click.hovered() || self.cursor == 0.) {
            let p = ui.painter();
            p.circle_filled(area.center(), 25., Color32::from_black_alpha(180));
            triangle(p, area.center(), 11., TEXT);
        }
        if click
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
            && self.snap.is_none()
        {
            self.play(false);
        }
        ui.horizontal_wrapped(|ui| {
            let (r, play) = ui.allocate_exact_size(vec2(36., 34.), Sense::click());
            let p = ui.painter();
            p.rect_filled(r, 8, if play.hovered() { accent(ui) } else { SURFACE });
            let ink = if play.hovered() { BACKGROUND } else { TEXT };
            if playing {
                for dx in [-4., 4.] {
                    p.rect_filled(
                        Rect::from_center_size(r.center() + vec2(dx, 0.), vec2(4., 15.)),
                        1,
                        ink,
                    );
                }
            } else {
                triangle(p, r.center(), 8., ink);
            }
            if play
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Пуск / пауза · Пробел")
                .clicked()
                && self.snap.is_none()
            {
                self.play(false);
            }
            ui.label(RichText::new(stamp(self.cursor)).monospace().color(TEXT));
            muted(ui, format!("/ {}", stamp(self.meta.duration)));
            if small_button(
                ui,
                if full < 570. {
                    "С начала"
                } else {
                    "С начала отрезка"
                },
                self.snap.is_none(),
            )
            .on_hover_text("Проиграть выделенный отрезок")
            .clicked()
            {
                self.play(true);
            }
            if full >= 570. {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.audio_control(ui, active)
                });
            }
        });
        if full < 570. && !self.meta.audio.is_empty() {
            ui.horizontal_wrapped(|ui| self.audio_control(ui, active));
        }
        ui.add_space(3.);
        self.timeline(ui);
        ui.horizontal_wrapped(|ui| {
            if small_button(
                ui,
                &format!("Начало  {}", stamp(self.start)),
                self.snap.is_none(),
            )
            .on_hover_text("Поставить начало в позиции курсора · I")
            .clicked()
            {
                self.set_start(ui.ctx(), self.cursor);
            }
            if small_button(
                ui,
                &format!("Конец  {}", stamp(self.end)),
                self.snap.is_none(),
            )
            .on_hover_text("Поставить конец в позиции курсора · O")
            .clicked()
            {
                self.set_end(self.cursor);
            }
            if small_button(ui, "Сбросить", self.snap.is_none()).clicked() {
                self.start = 0.;
                self.end = self.meta.duration;
                self.warning = None;
                self.seek_to(0.);
            }
            if full >= 545. {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("Отрезок  {}", stamp(self.end - self.start)))
                            .color(accent(ui))
                            .strong(),
                    );
                });
            }
        });
        if full < 545. {
            ui.label(
                RichText::new(format!(
                    "Длительность отрезка   {}",
                    stamp(self.end - self.start)
                ))
                .color(accent(ui))
                .strong(),
            );
        }
        if let Some(msg) = &self.warning {
            ui.colored_label(AMBER, msg);
        }
        ui.add_space(2.);
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            let long = self.meta.audio.len() > 1;
            let controls = if full >= 610. { full - 202. } else { full };
            ui.allocate_ui_with_layout(
                vec2(controls, 42.),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_min_width(controls);
                    if long {
                        ui.checkbox(
                            &mut self.single,
                            format!("Сохранить только «{}»", self.meta.audio[self.track]),
                        )
                        .on_hover_text("По умолчанию сохраняются все звуковые дорожки.");
                    }
                    muted(
                        ui,
                        if self.snap.is_some() {
                            "Ищу ключевой кадр…"
                        } else {
                            "Без потери качества · начало по ключевым кадрам"
                        },
                    );
                },
            );
            let enabled = self.snap.is_none()
                && self.drag.is_none()
                && self.end - self.start >= 0.1
                && (self.start > 0. || self.end < self.meta.duration || (long && self.single));
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(RichText::new("Сохранить копию").color(BACKGROUND).strong())
                        .fill(if enabled { accent(ui) } else { MUTED })
                        .min_size(vec2(if full >= 610. { 185. } else { full }, 42.)),
                )
                .on_disabled_hover_text("Выдели фрагмент на шкале")
                .clicked()
            {
                action = Some(Action::Trim(self.single.then_some(self.track)));
            }
        });
        if let Some(next) = self.confirm_delete.as_mut() {
            let modal = egui::Modal::new(egui::Id::new("bin-clip"))
                .frame(Frame::new().fill(CARD).inner_margin(18).corner_radius(12))
                .show(ui.ctx(), |ui| {
                    ui.set_width((ui.ctx().content_rect().width() - 60.).clamp(245., 365.));
                    title(
                        ui,
                        match self.clip.kind() {
                            2 => "Удалить запись?",
                            3 => "Удалить нарезку?",
                            _ => "Удалить откат?",
                        },
                    );
                    let name = self
                        .clip
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    ui.add(egui::Label::new(RichText::new(name.as_ref()).color(SOFT)).truncate())
                        .on_hover_text(name.as_ref());
                    muted(ui, "Файл переместится в корзину Windows.");
                    ui.add_space(4.);
                    let buttons = ui
                        .allocate_ui_with_layout(
                            vec2(ui.available_width(), 34.),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let yes = ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Удалить").color(RED).strong(),
                                        )
                                        .fill(DANGER)
                                        .min_size(vec2(110., 34.)),
                                    )
                                    .clicked();
                                let cancel = small_button(ui, "Отмена", true).clicked();
                                (cancel, yes)
                            },
                        )
                        .inner;
                    rule(ui);
                    ui.checkbox(next, "Спрашивать каждый раз")
                        .on_hover_text("Вернуть вопрос можно в настройках уведомлений и клипов.");
                    buttons
                });
            if modal.inner.0 || modal.should_close() {
                self.confirm_delete = None;
            } else if modal.inner.1 {
                *ask = *next;
                self.confirm_delete = None;
                action = Some(Action::Bin);
            }
        }
        action
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let (r, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 78.), Sense::click_and_drag());
        let bar = Rect::from_min_max(r.min + vec2(7., 6.), r.max - vec2(7., 22.));
        let t = self.meta.duration;
        let x = |time: f64| bar.left() + bar.width() * (time / t) as f32;
        let point = |cx: f32| ((cx - bar.left()) / bar.width()).clamp(0., 1.) as f64 * t;
        let pick = |cx: f32| {
            let d1 = (x(self.start) - cx).abs();
            let d2 = (x(self.end) - cx).abs();
            if d1.min(d2) > 10. {
                Drag::Cursor
            } else if d1 <= d2 {
                Drag::Start
            } else {
                Drag::End
            }
        };
        let hover = response.hover_pos().map(|pos| pick(pos.x));
        if response.drag_started() {
            let origin = ui
                .input(|i| i.pointer.press_origin())
                .or_else(|| response.interact_pointer_pos());
            self.drag = origin.map(|pos| pick(pos.x));
        }
        if let Some(pos) = response.interact_pointer_pos() {
            let time = point(pos.x);
            if response.clicked() {
                self.move_cursor(ui.ctx(), time);
            }
            if response.drag_started()
                || response.drag_stopped()
                || (response.dragged() && response.drag_delta() != egui::Vec2::ZERO)
            {
                match self.drag {
                    Some(Drag::Start) => self.seek_to(time.min((self.end - 0.1).max(0.))),
                    Some(Drag::End) => self.set_end(time),
                    _ => self.move_cursor(ui.ctx(), time),
                }
            }
        }
        if response.drag_stopped() && self.drag.take() == Some(Drag::Start) {
            self.set_start(ui.ctx(), self.cursor);
        }
        if self.drag.is_some() && !ui.input(|i| i.pointer.primary_down()) {
            self.drag = None;
        }
        let start = if self.drag == Some(Drag::Start) {
            self.cursor
        } else {
            self.start
        };
        let (a, b) = (x(start), x(self.end));
        let p = ui.painter();
        p.rect_filled(bar, 5, CARD);
        for (i, tex) in self.strip.iter().enumerate() {
            let left = bar.left() + bar.width() * i as f32 / 10.;
            let tile = Rect::from_min_size(
                pos2(left, bar.top()),
                vec2(bar.width() / 10. + 0.5, bar.height()),
            );
            paint_image(ui, tex, tile, 0);
        }
        for (l, h) in [(bar.left(), a), (b, bar.right())] {
            if h > l {
                p.rect_filled(
                    Rect::from_min_max(pos2(l, bar.top()), pos2(h, bar.bottom())),
                    0,
                    Color32::from_black_alpha(180),
                );
            }
        }
        let sel = Rect::from_min_max(pos2(a, bar.top() - 1.), pos2(b, bar.bottom() + 1.));
        p.rect_stroke(sel, 2, Stroke::new(2_f32, accent(ui)), StrokeKind::Inside);
        for (cx, side) in [(a, Drag::Start), (b, Drag::End)] {
            let handle =
                Rect::from_center_size(pos2(cx, bar.center().y), vec2(13., bar.height() + 3.));
            p.rect_filled(
                handle,
                4,
                if self.drag.or(hover) == Some(side) {
                    TEXT
                } else {
                    accent(ui)
                },
            );
            p.rect_filled(
                Rect::from_center_size(handle.center(), vec2(2., 16.)),
                1,
                BACKGROUND,
            );
        }
        let cursor = x(self.cursor);
        p.vline(
            cursor,
            bar.top() - 4. ..=bar.bottom() + 4.,
            Stroke::new(2_f32, TEXT),
        );
        p.rect_filled(
            Rect::from_center_size(pos2(cursor, bar.top() - 3.), vec2(9., 6.)),
            2,
            TEXT,
        );
        let ticks = if bar.width() > 550. { 6 } else { 3 };
        for n in 0..=ticks {
            let sec = t * n as f64 / ticks as f64;
            let align = if n == 0 {
                Align2::LEFT_BOTTOM
            } else if n == ticks {
                Align2::RIGHT_BOTTOM
            } else {
                Align2::CENTER_BOTTOM
            };
            p.text(
                pos2(x(sec), r.bottom()),
                align,
                clock(sec),
                FontId::monospace(11.5),
                MUTED,
            );
        }
        response.on_hover_cursor(match hover {
            Some(Drag::Start | Drag::End) => egui::CursorIcon::ResizeHorizontal,
            _ => egui::CursorIcon::PointingHand,
        });
    }
}

#[cfg(test)]
#[path = "gallery_qa.rs"]
mod gallery_qa;
