use super::*;
use egui::{pos2, vec2, Pos2, Rect, Shape, StrokeKind};

#[derive(Clone, Copy)]
pub(super) enum Glyph {
    Folder,
    Trash,
    Gear,
    Tray,
    Back,
    Record,
    Replay,
    Display,
    Volume,
    Mic,
    Chip,
    Stop,
}

pub(super) fn draw(p: &egui::Painter, c: Pos2, g: Glyph, color: Color32) {
    let st = Stroke::new(1.55_f32, color);
    let at = |x, y| c + vec2(x, y);
    let line = |pts: &[(f32, f32)]| {
        p.add(Shape::line(
            pts.iter().map(|&(x, y)| at(x, y)).collect(),
            st,
        ));
    };
    let circle = |r| {
        p.circle_stroke(c, r, st);
    };
    let rect = |w, h, r| {
        p.rect_stroke(
            Rect::from_center_size(c, vec2(w, h)),
            r,
            st,
            StrokeKind::Middle,
        );
    };
    let arc = |x: f32, r: f32, start: f32, end: f32| {
        p.add(Shape::line(
            (0..=32)
                .map(|i| {
                    let a = start + (end - start) * i as f32 / 32.;
                    at(x + r * a.cos(), r * a.sin())
                })
                .collect(),
            st,
        ));
    };
    match g {
        Glyph::Trash => {
            line(&[(-8., -5.), (8., -5.)]);
            line(&[(-3., -5.), (-2., -8.), (2., -8.), (3., -5.)]);
            line(&[
                (-6., -3.),
                (-5., 7.),
                (-4., 8.),
                (4., 8.),
                (5., 7.),
                (6., -3.),
            ]);
            for x in [-2., 2.] {
                line(&[(x, -2.), (x, 5.)]);
            }
        }
        Glyph::Folder => line(&[
            (-8., -6.),
            (-3., -6.),
            (-1., -4.),
            (7., -4.),
            (8., -3.),
            (8., 5.),
            (7., 6.),
            (-7., 6.),
            (-8., 5.),
            (-8., -6.),
        ]),
        Glyph::Gear => {
            for i in 0..3 {
                let a = std::f32::consts::PI * i as f32 / 3.;
                let v = vec2(7.5 * a.cos(), 7.5 * a.sin());
                p.line_segment([c - v, c + v], st);
                p.circle_filled(c + v, 1.15, color);
                p.circle_filled(c - v, 1.15, color);
            }
            p.circle_filled(c, 6.1, BACKGROUND);
            circle(6.1);
            circle(2.1);
        }
        Glyph::Tray => {
            line(&[(-7., 2.), (-7., 6.), (7., 6.), (7., 2.)]);
            line(&[(0., -8.), (0., 2.)]);
            line(&[(-4., -2.), (0., 2.), (4., -2.)]);
        }
        Glyph::Back => {
            line(&[(-7., 0.), (7., 0.)]);
            line(&[(-1., -6.), (-7., 0.), (-1., 6.)]);
        }
        Glyph::Replay => {
            arc(0., 8., -2.65, 2.77);
            line(&[(-7., -9.), (-7., -3.), (-1., -3.)]);
            line(&[(0., -4.), (0., 0.), (3., 2.)]);
        }
        Glyph::Record => {
            circle(8.);
            p.circle_filled(c, 4.2, color);
        }
        Glyph::Stop => {
            p.rect_filled(Rect::from_center_size(c, vec2(12., 12.)), 2, color);
        }
        Glyph::Display => {
            p.rect_stroke(
                Rect::from_center_size(at(0., -1.6), vec2(17., 11.5)),
                2,
                st,
                StrokeKind::Middle,
            );
            line(&[(0., 4.), (0., 7.)]);
            line(&[(-4., 7.), (4., 7.)]);
        }
        Glyph::Volume => {
            line(&[
                (-8., -3.),
                (-5., -3.),
                (-1., -6.),
                (-1., 6.),
                (-5., 3.),
                (-8., 3.),
                (-8., -3.),
            ]);
            arc(0., 4., -0.8, 0.8);
            arc(0., 7.6, -0.83, 0.83);
        }
        Glyph::Mic => {
            p.rect_stroke(
                Rect::from_center_size(at(0., -3.), vec2(6.2, 10.)),
                3,
                st,
                StrokeKind::Middle,
            );
            arc(0., 6., 0., std::f32::consts::PI);
            line(&[(0., 6.), (0., 9.)]);
        }
        Glyph::Chip => {
            rect(12., 12., 2);
            rect(5., 5., 1);
            for s in [-1., 1.] {
                for v in [-3., 0., 3.] {
                    line(&[(v, s * 6.), (v, s * 8.)]);
                    line(&[(s * 6., v), (s * 8., v)]);
                }
            }
        }
    }
}
pub(super) fn glyph(ui: &mut egui::Ui, g: Glyph, col: Color32) {
    let (r, _) = ui.allocate_exact_size(vec2(20., 20.), egui::Sense::hover());
    draw(ui.painter(), r.center(), g, col);
}

pub(super) fn nav(ui: &mut egui::Ui, icon: Glyph, label: &str, enabled: bool) -> egui::Response {
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            let text =
                ui.painter()
                    .layout_no_wrap(label.to_string(), FontId::proportional(15.), TEXT);
            let width = if label.is_empty() {
                34.
            } else {
                text.size().x + 43.
            };
            let (r, response) = ui.allocate_exact_size(vec2(width, 34.), egui::Sense::click());
            if response.hovered() {
                ui.painter().rect_filled(
                    r,
                    6,
                    if matches!(icon, Glyph::Trash) {
                        DANGER
                    } else {
                        SURFACE
                    },
                );
            }
            let col = if matches!(icon, Glyph::Trash) {
                RED
            } else if response.hovered() {
                TEXT
            } else {
                SOFT
            };
            draw(ui.painter(), pos2(r.left() + 17., r.center().y), icon, col);
            ui.painter().galley_with_override_text_color(
                pos2(r.left() + 33., r.center().y - text.size().y * 0.5),
                text,
                col,
            );
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        })
        .inner;
    focus_ring(ui, &response);
    response
}

pub(super) fn rule(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.), egui::Sense::hover());
    ui.painter()
        .hline(r.x_range(), r.center().y, Stroke::new(1_f32, BORDER));
}

// Two small, static landscapes identify monitors without sampling the desktop.
pub(super) fn landscape(ctx: &egui::Context, warm: bool) -> egui::TextureHandle {
    const W: usize = 480;
    const H: usize = 280;
    let mut seed = if warm { 5931u32 } else { 1931 };
    let mut noise = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / 16777216.
    };
    let mut pixels = vec![Color32::BLACK; W * H];
    let mix = |a: [f32; 3], b: [f32; 3], v: f32| -> [f32; 3] {
        std::array::from_fn(|i| a[i] + (b[i] - a[i]) * v.clamp(0., 1.))
    };
    let sky = if warm {
        [87., 67., 91.]
    } else {
        [45., 40., 87.]
    };
    let light = if warm {
        [252., 185., 140.]
    } else {
        [202., 177., 255.]
    };
    let moon = if warm {
        [255., 226., 179.]
    } else {
        [246., 243., 255.]
    };
    let mx = if warm { 0.35 } else { 0.62 };
    for x in 0..W {
        let u = x as f32 / W as f32;
        for y in 0..H {
            let v = y as f32 / H as f32;
            let d = ((u - mx).powi(2) * 2.94 + (v - 0.292).powi(2)).sqrt();
            let mut rgb = mix(sky, light, v * 1.72);
            rgb = mix(rgb, moon, (0.39 - d).max(0.) * 0.85);
            if d < if warm { 0.114 } else { 0.088 } {
                rgb = moon;
            }
            if noise() < 0.00094 && v < 0.44 {
                rgb = mix(rgb, moon, noise());
            }
            let grain = (noise() - 0.5) * 12.;
            let [r, g, b] = rgb.map(|c| (c + grain) as u8);
            pixels[y * W + x] = Color32::from_rgb(r, g, b);
        }
    }
    let coords: [&[f32]; 4] = if warm {
        [
            &[
                0.32, 0.35, 0.39, 0.45, 0.49, 0.47, 0.40, 0.37, 0.3, 0.31, 0.26,
            ],
            &[
                0.35, 0.42, 0.46, 0.49, 0.55, 0.53, 0.49, 0.48, 0.44, 0.36, 0.37,
            ],
            &[
                0.62, 0.64, 0.61, 0.62, 0.58, 0.58, 0.53, 0.50, 0.46, 0.46, 0.43,
            ],
            &[
                0.38, 0.5, 0.63, 0.68, 0.69, 0.71, 0.73, 0.68, 0.67, 0.61, 0.53,
            ],
        ]
    } else {
        [
            &[
                0.32, 0.42, 0.37, 0.31, 0.34, 0.41, 0.48, 0.43, 0.47, 0.34, 0.30,
            ],
            &[
                0.24, 0.29, 0.39, 0.38, 0.45, 0.49, 0.52, 0.57, 0.51, 0.47, 0.38,
            ],
            &[
                0.37, 0.44, 0.45, 0.52, 0.56, 0.6, 0.62, 0.61, 0.57, 0.5, 0.5,
            ],
            &[
                0.57, 0.60, 0.68, 0.71, 0.68, 0.71, 0.69, 0.62, 0.55, 0.46, 0.36,
            ],
        ]
    };
    for (layer, points) in coords.iter().enumerate() {
        let mut jitter = 0.;
        let col = mix(light, [16., 14., 26.], [0.33, 0.55, 0.75, 0.96][layer]);
        for x in 0..W {
            let k = x / 48;
            jitter = jitter * 0.88 + (noise() - 0.5) * 3.;
            let edge = (points[k] + (points[k + 1] - points[k]) * (x % 48) as f32 / 48.) * H as f32
                + jitter;
            let trees = if layer >= 2 {
                noise() * [0., 0., 11., 24.][layer]
            } else {
                0.
            };
            for y in (edge - trees) as usize..H {
                let depth = (y as f32 - edge).max(0.) / 100.;
                let shade = if layer == 3 { 0. } else { depth * 0.18 };
                let blend = mix(col, light, shade);
                let grain = (noise() - 0.5) * 8.;
                let [r, g, b] = blend.map(|c| (c + grain) as u8);
                pixels[y * W + x] = Color32::from_rgb(r, g, b);
            }
        }
    }
    for _ in 0..70 {
        let x = (noise() * (W - 2) as f32) as i32;
        let h = (noise() * 80.) as i32;
        let base = 195 + (noise() * 46.) as i32;
        for dy in 0..h {
            let w = (dy as f32 * (0.05 + noise() * 0.16)) as i32;
            for dx in -w..=w {
                if (0..W as i32).contains(&(x + dx)) {
                    pixels[(base - h + dy) as usize * W + (x + dx) as usize] =
                        Color32::from_rgb(16, 14, 25);
                }
            }
        }
    }
    ctx.load_texture(
        if warm { "dusk" } else { "dawn" },
        egui::ColorImage::new([W, H], pixels),
        egui::TextureOptions::LINEAR,
    )
}
