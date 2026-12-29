//! Headless layout smoke test. Rasterize egui meshes without a desktop,
// a graphics context, a window, or any of the user's video files.
use super::*;
use egui::epaint::{ImageData, Primitive};
use std::collections::HashMap;

#[test]
#[ignore = "offscreen timeline, real decoder, generated video, no audio output"]
fn seek_follows_playback_state() -> anyhow::Result<()> {
    let dir = config::data_dir().join("test").join(config::unique());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("Replay-seek.mp4");
    let status = config::command("ffmpeg.exe")
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=6",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-g",
            "30",
        ])
        .arg(&path)
        .status()?;
    anyhow::ensure!(status.success());
    let clip = Clip {
        size: path.metadata()?.len(),
        changed: path.metadata()?.modified()?,
        path: path.clone(),
    };
    let ctx = egui::Context::default();
    let mut ed = Editor::new(clip, clips::probe(&path)?, None, &ctx);
    ed.tiles = None;
    ed.muted = true;
    let frame = |ed: &mut Editor, x: f32, pressed: Option<bool>| {
        let pos = pos2(x, 35.);
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(630., 160.))),
            events: vec![egui::Event::PointerMoved(pos)],
            ..Default::default()
        };
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| ed.timeline(ui));
        });
    };
    let wait = |ed: &mut Editor, from: f64| -> anyhow::Result<()> {
        let until = Instant::now() + Duration::from_secs(5);
        while ed.cursor < from + 0.06 {
            ed.update(&ctx);
            anyhow::ensure!(
                ed.playing() && ed.warning.is_none() && Instant::now() < until,
                "did not resume at {from}, cursor={}, warning={:?}",
                ed.cursor,
                ed.warning
            );
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    };
    frame(&mut ed, 215., None);
    frame(&mut ed, 215., Some(true));
    frame(&mut ed, 215., Some(false));
    assert!(!ed.playing() && (ed.cursor - 2.).abs() < 0.05);
    ed.play(false);
    wait(&mut ed, 2.)?;
    frame(&mut ed, 315., Some(true));
    frame(&mut ed, 315., Some(false));
    assert!(ed.playing() && (ed.cursor - 3.).abs() < 0.05);
    wait(&mut ed, 3.)?;
    frame(&mut ed, 330., Some(true));
    frame(&mut ed, 370., None);
    frame(&mut ed, 410., None);
    assert_eq!(ed.drag, Some(Drag::Cursor));
    thread::sleep(Duration::from_millis(90));
    ed.update(&ctx);
    assert!(
        ed.playing() && ed.player.is_none(),
        "must not restart during drag"
    );
    frame(&mut ed, 415., Some(false));
    assert!(ed.drag.is_none() && (ed.cursor - 4.).abs() < 0.05);
    wait(&mut ed, 4.)?;
    let arrow = |ed: &mut Editor, key| {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(870., 700.))),
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ed.show(ui, false, &mut true);
            });
        });
    };
    arrow(&mut ed, egui::Key::ArrowLeft);
    assert!(ed.playing() && ed.resume_at.is_some());
    let at = ed.cursor;
    arrow(&mut ed, egui::Key::ArrowRight);
    assert!((ed.cursor - at - 0.1).abs() < 0.001);
    let target = ed.cursor;
    wait(&mut ed, target)?;
    ed.move_cursor(&ctx, 1.);
    ed.play(false); // Space during the debounce cancels auto-resume.
    thread::sleep(Duration::from_millis(100));
    ed.update(&ctx);
    assert!(!ed.playing() && ed.cursor == 1.);
    ed.play(false);
    ed.move_cursor(&ctx, ed.end);
    ed.update(&ctx);
    assert!(!ed.playing() && ed.cursor == ed.end);
    Ok(())
}

#[test]
fn preview_reuses_texture_without_overwriting_gallery_cover() {
    let ctx = egui::Context::default();
    let image = |size| ColorImage::filled(size, Color32::BLUE);
    let cover = texture(&ctx, image([352, 198]));
    let mut current = Some(cover.clone());
    preview_frame(&ctx, &mut current, image([768, 432]));
    let id = current.as_ref().unwrap().id();
    assert_ne!(id, cover.id());
    assert_eq!(cover.size(), [352, 198]);
    let _ = ctx.tex_manager().write().take_delta();
    preview_frame(&ctx, &mut current, image([768, 432]));
    let delta = ctx.tex_manager().write().take_delta();
    assert_eq!(delta.set.len(), 1);
    assert_eq!(delta.set[0].0, id);
    assert_eq!(delta.set[0].1.pos, Some([0, 0]));
    assert!(delta.free.is_empty());
    preview_frame(&ctx, &mut current, image([1280, 720]));
    assert_ne!(current.as_ref().unwrap().id(), id);
    assert_eq!(cover.size(), [352, 198]);
}

fn raster(ctx: &egui::Context, out: egui::FullOutput, w: usize, h: usize, name: &str) {
    let mut textures = HashMap::<_, ColorImage>::new();
    for (id, delta) in out.textures_delta.set {
        let ImageData::Color(data) = delta.image;
        if let Some([x, y]) = delta.pos {
            let target = textures.get_mut(&id).unwrap();
            for j in 0..data.height() {
                let at = (y + j) * target.width() + x;
                target.pixels[at..at + data.width()]
                    .copy_from_slice(&data.pixels[j * data.width()..(j + 1) * data.width()]);
            }
        } else {
            textures.insert(id, (*data).clone());
        }
    }
    let mut pixels = vec![0u8; w * h * 3];
    for obj in ctx.tessellate(out.shapes, 1.) {
        let Primitive::Mesh(mesh) = obj.primitive else {
            continue;
        };
        let tex = &textures[&mesh.texture_id];
        for &[a, b, c] in mesh.indices.as_chunks::<3>().0 {
            let [a, b, c] = [a, b, c].map(|i| mesh.vertices[i as usize]);
            let rect = Rect::from_points(&[a.pos, b.pos, c.pos]).intersect(obj.clip_rect);
            let u = b.pos - a.pos;
            let v = c.pos - a.pos;
            let cross = |a: egui::Vec2, b: egui::Vec2| a.x * b.y - a.y * b.x;
            let det = cross(u, v);
            if det.abs() < 0.0001 {
                continue;
            }
            for y in rect.top() as usize..(rect.bottom().ceil() as usize).min(h) {
                for x in rect.left() as usize..(rect.right().ceil() as usize).min(w) {
                    let q = pos2(x as f32 + 0.5, y as f32 + 0.5) - a.pos;
                    let j = cross(q, v) / det;
                    let k = cross(u, q) / det;
                    let i = 1. - j - k;
                    if i.min(j).min(k) < 0. {
                        continue;
                    }
                    let uv = a.uv + (b.uv - a.uv) * j + (c.uv - a.uv) * k;
                    let sample = tex[(
                        ((uv.x * tex.width() as f32) as usize).min(tex.width() - 1),
                        ((uv.y * tex.height() as f32) as usize).min(tex.height() - 1),
                    )];
                    let rgba = |n: usize| {
                        (a.color[n] as f32 * i + b.color[n] as f32 * j + c.color[n] as f32 * k)
                            * sample[n] as f32
                            / 255.
                    };
                    let opacity = rgba(3) / 255.;
                    for n in 0..3 {
                        let dst = &mut pixels[(y * w + x) * 3 + n];
                        *dst = (rgba(n) + (1. - opacity) * (*dst as f32)) as u8;
                    }
                }
            }
        }
    }
    image::save_buffer(
        format!("target/qaGallery/{name}-{w}.png"),
        &pixels,
        w as u32,
        h as u32,
        image::ColorType::Rgb8,
    )
    .unwrap();
}

#[test]
#[ignore = "off-screen preview using a synthetic FFmpeg video"]
fn gallery_layout_smoke() -> anyhow::Result<()> {
    let dir = config::data_dir().join("test");
    let file = std::fs::read_dir(dir)?
        .flatten()
        .map(|d| d.path().join("renamed.mp4"))
        .find(|p| p.is_file())
        .unwrap();
    let meta = clips::probe(&file)?;
    let img = clips::still(&file, 2., clips::PREVIEW)?;
    for (w, h) in [(934usize, 685usize), (375, 820), (2560, 1380)] {
        for mode in ["editor", "library", "delete"] {
            if w > 1000 && mode != "editor" {
                continue;
            }
            let edit = mode != "library";
            let ctx = egui::Context::default();
            apply_theme(
                &ctx,
                if w == 375 {
                    [97, 226, 196]
                } else {
                    config::DEFAULT_ACCENT
                },
            );
            let mut g = Gallery::new(String::new(), &ctx);
            g.scan = None;
            let mut clip = Clip::from_path(file.clone())?;
            clip.path
                .set_file_name("Replay-2026-01-01_12-00-00-000.mp4");
            let cover = texture(&ctx, img.clone());
            if edit {
                let mut ed = Editor::new(clip, meta.clone(), Some(cover.clone()), &ctx);
                ed.seek = None;
                if mode == "delete" {
                    ed.confirm_delete = Some(true);
                }
                ed.start = 2.;
                ed.end = 7.6;
                ed.cursor = 3.5;
                ed.tiles = None;
                ed.strip = vec![cover; 10];
                g.edit = Some(ed);
            } else {
                g.saved = Some("D:/Clips/Trim-Replay-2026-01-01_12-00-00-000-12345678.mp4".into());
                g.matches = 6;
                g.clips = vec![clip.clone(); 6];
                for c in &g.clips {
                    g.cards.push(Card {
                        clip: c.clone(),
                        meta: Some(meta.clone()),
                        cover: Some(cover.clone()),
                        error: None,
                    });
                }
            }
            let mut out = egui::FullOutput::default();
            let mut width = 0.;
            let mut height = 0.;
            for _ in 0..if mode == "delete" { 12 } else { 3 } {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(w as f32, h as f32))),
                    ..Default::default()
                };
                out.append(ctx.run(input, |ctx| {
                    egui::CentralPanel::default()
                        .frame(
                            Frame::new()
                                .fill(BACKGROUND)
                                .inner_margin(Margin::symmetric(
                                    if w >= 720 { 28 } else { 14 },
                                    10,
                                )),
                        )
                        .show(ctx, |ui| {
                            g.show(ui, false, true, &mut true, || {});
                            width = ui.min_rect().width();
                            height = ui.min_rect().height();
                        });
                }));
            }
            println!("{mode} {w}, content {width} x {height}");
            raster(&ctx, out, w, h, mode);
            if edit {
                assert!(height <= h as f32 - 18.);
            }
            assert!(width <= w as f32);
        }
    }
    Ok(())
}

#[test]
#[ignore = "off-screen color palette and small-window layout"]
fn theme_layout_smoke() {
    for w in [934usize, 375, 320] {
        let ctx = egui::Context::default();
        let mut rgb = if w == 375 {
            [97, 226, 196]
        } else if w == 320 {
            [42, 50, 175]
        } else {
            config::DEFAULT_ACCENT
        };
        apply_theme(&ctx, config::DEFAULT_ACCENT);
        apply_colors(&ctx, rgb);
        let mut out = egui::FullOutput::default();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(w as f32, 245.))),
                ..Default::default()
            };
            out.append(ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(
                        Frame::new()
                            .fill(BACKGROUND)
                            .inner_margin(Margin::symmetric(if w >= 720 { 28 } else { 14 }, 10)),
                    )
                    .show(ctx, |ui| {
                        let width = ui.available_width();
                        assert_eq!(accent(ui).to_array()[..3], config::readable_accent(rgb));
                        assert!(!theme_card(ui, &mut rgb));
                        assert!(ui.min_rect().width() <= width + 1.);
                    });
            }));
        }
        raster(&ctx, out, w, 245, "theme");
    }
}

#[test]
fn preview_grows_with_window_and_bounds_decode_cost() {
    let h = preview_height(2504., 1380.);
    assert_eq!(h, 1064.);
    assert_eq!(still_size(h, 1440), [1920, 1080]);
    assert_eq!(playback_size(still_size(h, 1440)), [1280, 720]);
    assert_eq!(still_size(h, 720), [1280, 720]);
    assert!(preview_height(347., 820.) <= 347. * 9. / 16.);
    assert_eq!(still_size(380., 1440), [768, 432]);
}

// Exercise the dialog on a virtual egui surface. No Gallery job is dispatched,
// so this cannot launch Explorer or delete a file.
#[test]
#[ignore = "headless confirmation and cancellation interaction"]
fn delete_dialog_smoke() {
    for confirm in [false, true] {
        let ctx = egui::Context::default();
        apply_theme(&ctx, config::DEFAULT_ACCENT);
        let clip = Clip {
            path: PathBuf::from("Replay-dialog-fixture.mp4"),
            size: 1,
            changed: std::time::SystemTime::UNIX_EPOCH,
        };
        let meta = Meta {
            width: 1280,
            height: 720,
            duration: 5.,
            audio: vec![],
        };
        let mut ed = Editor::new(clip, meta, None, &ctx);
        ed.tiles = None;
        ed.seek = None;
        ed.confirm_delete = Some(true);
        let mut ask = true;
        let mut requested = false;
        for i in 0..17 {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(375., 820.))),
                ..Default::default()
            };
            if matches!(i, 12 | 13 | 15 | 16) {
                let pos = if i < 14 {
                    pos2(63., 485.)
                } else if confirm {
                    pos2(285., 432.)
                } else {
                    pos2(185., 432.)
                };
                input.events.push(egui::Event::PointerMoved(pos));
                input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: matches!(i, 12 | 15),
                    modifiers: Default::default(),
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    requested |= matches!(ed.show(ui, false, &mut ask), Some(Action::Bin));
                });
            });
            if i == 14 {
                assert_eq!(ed.confirm_delete, Some(false));
                assert!(ask);
            }
        }
        assert_eq!(requested, confirm);
        assert_eq!(ask, !confirm);
        assert!(ed.confirm_delete.is_none());
    }
}

#[test]
#[ignore = "render main controls with synthetic monitors and no Windows hooks"]
fn dashboard_layout_smoke() {
    let ctx = egui::Context::default();
    let cfg = Config {
        seconds: 600,
        accent: [126, 198, 255],
        replay_music_duck: true,
        ..Default::default()
    };
    apply_theme(&ctx, cfg.accent);
    let monitors = vec![
        Monitor {
            adapter: 0,
            output: 0,
            rect: [0, 0, 2560, 1440],
            vendor_id: 0x1002,
            label: "DISPLAY1".into(),
        },
        Monitor {
            adapter: 0,
            output: 1,
            rect: [2560, 0, 3926, 768],
            vendor_id: 0x1002,
            label: "DISPLAY2".into(),
        },
    ];
    let icon = image::load_from_memory(include_bytes!("../distribution/assets/xivReplay.png"))
        .unwrap()
        .into_rgba8();
    let mut app = App {
        shared_config: Arc::new(Mutex::new(cfg.clone())),
        cfg,
        monitors,
        engine: Engine::for_layout(),
        desktop: Desktop::for_layout(),
        levels: Default::default(),
        allow_exit: false,
        updates: Default::default(),
        hotkey_warning: None,
        editing: None,
        proposed: crate::hotkeys::DEFAULTS[0],
        binding_message: None,
        pending_key: false,
        captured: None,
        outputs: vec![],
        inputs: vec![],
        status: Status::default(),
        notice: None,
        pending: None,
        save_at: None,
        saved: None,
        snapshot_frames: Some(0),
        gallery: None,
        picker: None,
        source_prompt: None,
        settings_open: false,
        check_receipt: false,
        show_changes: false,
        launch_on_login: false,
        home_tab: 0,
        layout_scale: 1.,
        logo: texture(
            &ctx,
            ColorImage::from_rgba_unmultiplied(
                [icon.width() as usize, icon.height() as usize],
                icon.as_raw(),
            ),
        ),
        scenery: [
            controls::landscape(&ctx, false),
            controls::landscape(&ctx, true),
        ],
        hwnd: 0,
        snapshot_name: "",
    };
    let mut out = egui::FullOutput::default();
    for (w, h) in [
        (2560., 1380.),
        (2560., 1385.),
        (816., 628.),
        (816., 662.),
        (1080., 860.),
        (370., 460.),
        (1920., 1020.),
        (1366., 710.),
        (934., 685.),
        (375., 680.),
        (3840., 2100.),
    ] {
        app.status.active = true;
        app.status.buffering = true;
        app.status.buffered = 30.;
        app.status.encoder_label = "AMD AMF";
        app.cfg.voice_app = (w <= 816.).then(|| "custom.exe".into());
        app.notice = Some((
            Tone::Info,
            "Буфер работает. Уже можно сохранять откаты".into(),
        ));
        let physical = vec2(w, h);
        for step in 0..8 {
            app.home_tab = if step >= 4 { 7 - step } else { 0 };
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    physical / ctx.zoom_factor(),
                )),
                ..Default::default()
            };
            out.append(ctx.run(input, |ctx| app.draw_content(ctx)));
        }
        let size = ctx.content_rect().size();
        println!(
            "window {w}x{h} logical {size:?} scale {}",
            ctx.zoom_factor()
        );
        assert_eq!(ctx.zoom_factor(), dashboard_scale(physical));
        assert!((size * ctx.zoom_factor() - physical).length() < 1.);
        raster(
            &ctx,
            out.clone(),
            size.x.ceil() as usize,
            size.y.ceil() as usize,
            "dashboard",
        );
    }
}

#[test]
#[ignore = "offscreen release notes, including Escape and click dismissal"]
fn release_notes_modal_smoke() {
    for (w, h) in [(934., 685.), (370., 460.)] {
        let ctx = egui::Context::default();
        apply_theme(&ctx, config::DEFAULT_ACCENT);
        let mut out = egui::FullOutput::default();
        let mut close = false;
        let mut button = None;
        for i in 0..10 {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h))),
                ..Default::default()
            };
            if w > 400. && i == 9 {
                input.events.push(egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                });
            } else if w <= 400. && i >= 8 {
                let pos = button.expect("visible close button");
                input.events.push(egui::Event::PointerMoved(pos));
                input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: i == 8,
                    modifiers: Default::default(),
                });
            }
            out.append(ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |_| {});
                close = super::super::release_notes_modal(ctx);
            }));
            assert_eq!(close, i == 9);
            if i == 7 {
                for shape in &out.shapes {
                    if let egui::Shape::Text(t) = &shape.shape {
                        if t.galley.text() == "Закрыть" {
                            let rect = Rect::from_min_size(t.pos, t.galley.size());
                            assert!(ctx.content_rect().contains_rect(rect));
                            button = Some(rect.center());
                        }
                    }
                }
                assert!(button.is_some());
                raster(&ctx, out.clone(), w as usize, h as usize, "changes");
            }
        }
    }
}
