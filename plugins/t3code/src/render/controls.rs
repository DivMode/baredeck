//! The control keys' faces, drawn as BareDeck's core draws them
//! (`src/render/controls.rs`).

// Turnkey v1.3.0 (MIT), src/core/render.ts and icons.ts. Draw the
// control layout and marks in the MK.2's 72-unit coordinate space.
use tiny_skia::{
    FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    Rect, SpreadMode, Stroke, Transform,
};

use crate::controls::{ControlFace, Cue, EFFORT_MIDDLE, Icon, ReviewFace, mix_rgb};

use super::{Renderer, Rgb, color, rectangle, tile_transform};

const KEY: Rgb = [17, 17, 17];
const ACTIVE: Rgb = [41, 41, 41];
const WHITE: Rgb = [255, 255, 255];
const LABEL: Rgb = [245, 247, 251];
const ACCENT: Rgb = [91, 140, 255];
const VIOLET: Rgb = [173, 123, 249];

impl Renderer {
    pub(super) fn control(&self, tile: &mut Pixmap, face: &ControlFace) {
        tile.fill(color(if face.active { ACTIVE } else { KEY }));
        let has_label = !face.label.is_empty();
        let (x, y, size) = match face.icon {
            Icon::Compose => (19.0, 19.0, 34.0),
            Icon::Spark => {
                disk(tile, 18.0, 16.5, 12.0, WHITE);
                (11.0, 9.5, 14.0)
            }
            _ => (6.5, 5.0, 23.0),
        };
        let ink = match &face.icon {
            Icon::Spark => KEY,
            Icon::Claude => [217, 119, 87],
            Icon::Codex => WHITE,
            _ => face.color.unwrap_or(WHITE),
        };
        if let Icon::Initials(initials) = &face.icon {
            disk(tile, 18.0, 16.5, 11.0, ink);
            self.text(tile, initials, 9.0, (18, 20), 19.0, KEY);
        } else {
            let scale = size / 24.0;
            stroke_icon(
                tile,
                &face.icon,
                Transform::from_row(scale, 0.0, 0.0, scale, x, y),
                ink,
            );
        }
        if let Some(badge) = &face.badge {
            let bg = badge.accent.unwrap_or([42, 42, 42]);
            let fg = badge.accent.map_or([163, 163, 163], |[r, g, b]| {
                let linear = |value| {
                    let value = f32::from(value) / 255.0;
                    if value <= 0.04045 {
                        value / 12.92
                    } else {
                        ((value + 0.055) / 1.055).powf(2.4)
                    }
                };
                let luminance = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
                if luminance >= 0.179 { KEY } else { WHITE }
            });
            disk(tile, 26.0, 25.0, 5.5, bg);
            self.text(tile, &badge.initials, 5.0, (26, 27), 9.0, fg);
        }
        if has_label {
            let baseline = if face.cue.is_some() { 49 } else { 61 };
            let ink = face.color.unwrap_or(LABEL);
            let (first, last) = self.control_lines(&face.label);
            if let Some(first) = first {
                self.control_line(tile, first, baseline - 11, ink);
            }
            self.control_line(tile, last, baseline, ink);
        }
        match face.cue {
            Some(Cue::Models(count, index)) => {
                let shown = count.min(8);
                let at = (index * (shown - 1) + (count - 1) / 2) / (count - 1);
                let gap = if count <= 5 { 4.0 } else { 2.5 };
                let width = (56.0 - gap * (shown - 1) as f32) / shown as f32;
                for index in 0..shown {
                    let x = 8.0 + index as f32 * (width + gap);
                    if index == at {
                        let ink = face.color.unwrap_or([142, 145, 153]);
                        let low = mix_rgb(ink, WHITE, 0.45);
                        let paint = gradient(x, x + width, &[(0.0, low), (1.0, ink)]);
                        paint_pill(tile, x, 59.0, width, 4.0, &paint);
                    } else {
                        pill(tile, x, 59.0, width, 4.0, [50, 50, 50]);
                    }
                }
            }
            Some(Cue::Efforts(count, index, [low, middle, top])) => {
                let x_at = |step: usize| 14.0 + step as f32 * 44.0 / (count - 1) as f32;
                pill(tile, 8.0, 55.0, 56.0, 9.0, [41, 41, 41]);
                let paint = gradient(
                    x_at(0),
                    x_at(count - 1),
                    &[(0.0, low), (EFFORT_MIDDLE, middle), (1.0, top)],
                );
                paint_pill(tile, 8.0, 55.0, x_at(index) - 3.5, 9.0, &paint);
                for step in 0..count {
                    let dot = if step <= index {
                        LABEL
                    } else {
                        [102, 102, 102]
                    };
                    disk(tile, x_at(step), 59.5, 1.0, dot);
                }
                disk(tile, x_at(index), 59.5, 5.5, WHITE);
            }
            None => {}
        }
        if face.ultrathink {
            // Static spectrum around the key, as in Turnkey's reduced motion.
            for (x, y, w, h, rgb) in [
                (1.0, 1.0, 35.0, 1.5, ACCENT),
                (36.0, 1.0, 35.0, 1.5, VIOLET),
                (69.5, 2.5, 1.5, 67.0, [231, 121, 193]),
                (36.0, 69.5, 35.0, 1.5, [255, 157, 117]),
                (1.0, 69.5, 35.0, 1.5, [255, 201, 107]),
                (1.0, 2.5, 1.5, 67.0, [93, 211, 173]),
            ] {
                rectangle(tile, x, y, w, h, rgb);
            }
        }
        if face.disabled.is_some() {
            let background = if face.active { ACTIVE[0] } else { KEY[0] };
            for pixel in tile.pixels_mut() {
                let dim = |channel| channel / 2 + background / 2;
                *pixel = tiny_skia::ColorU8::from_rgba(
                    dim(pixel.red()),
                    dim(pixel.green()),
                    dim(pixel.blue()),
                    255,
                )
                .premultiply();
            }
        }
    }

    pub(super) fn control_result(&self, tile: &mut Pixmap, label: &str) {
        tile.fill(color(KEY));
        let mut icon = PathBuilder::new();
        icon.push_circle(12.0, 12.0, 9.0);
        line(&mut icon, &[(12.0, 7.0), (12.0, 13.0)]);
        icon.push_circle(12.0, 16.5, 0.5);
        stroke(
            tile,
            icon,
            Transform::from_translate(24.0, 10.0),
            [255, 103, 100],
        );
        self.text(tile, label, 10.5, (36, 55), 65.0, LABEL);
    }

    pub(super) fn control_review(&self, tile: &mut Pixmap, review: &ReviewFace) {
        tile.fill(color([26, 32, 46]));
        stroke_icon(
            tile,
            &Icon::Spark,
            Transform::from_row(0.5, 0.0, 0.0, 0.5, 7.0, 5.0),
            ACCENT,
        );
        let verb = if review.restart { "Restart" } else { "Send" };
        self.text(tile, verb, 8.5, (43, 15), 44.0, ACCENT);
        let (first, last) = self.control_lines(&review.title);
        self.control_line(tile, first.unwrap_or(last), 30, LABEL);
        if first.is_some() {
            self.control_line(tile, last, 40, LABEL);
        }
        self.control_line(tile, &review.text.replace('\n', " "), 53, [184, 188, 198]);
        self.control_line(tile, "Press again", 66, ACCENT);
    }

    fn control_lines<'a>(&self, label: &'a str) -> (Option<&'a str>, &'a str) {
        if self.width(label, 10.0) <= 56.0 {
            return (None, label);
        }
        label
            .match_indices(' ')
            .rev()
            .find_map(|(index, _)| {
                let (first, last) = (&label[..index], label[index..].trim_start());
                (self.width(first, 10.0) <= 56.0 && !last.is_empty()).then_some((Some(first), last))
            })
            .unwrap_or((None, label))
    }

    fn control_line(&self, tile: &mut Pixmap, label: &str, baseline: i32, rgb: Rgb) {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "half a width capped at 56 pixels rounds to at most 28"
        )]
        let center = 8 + (self.width(label, 10.0).min(56.0) / 2.0).round() as i32;
        self.text(tile, label, 10.0, (center, baseline), 56.0, rgb);
    }
}

fn stroke_icon(tile: &mut Pixmap, icon: &Icon, transform: Transform, ink: Rgb) {
    let mut path = PathBuilder::new();
    match icon {
        Icon::Compose => {
            path.move_to(12.0, 3.0);
            path.line_to(5.0, 3.0);
            path.quad_to(3.0, 3.0, 3.0, 5.0);
            path.line_to(3.0, 19.0);
            path.quad_to(3.0, 21.0, 5.0, 21.0);
            path.line_to(19.0, 21.0);
            path.quad_to(21.0, 21.0, 21.0, 19.0);
            path.line_to(21.0, 12.0);
            pencil(
                &mut path,
                &[
                    (9.0, 15.0),
                    (10.0, 11.0),
                    (19.0, 2.0),
                    (22.0, 5.0),
                    (13.0, 14.0),
                ],
            );
        }
        Icon::Model => {
            line(
                &mut path,
                &[
                    (12.0, 3.0),
                    (22.0, 8.0),
                    (12.0, 13.0),
                    (2.0, 8.0),
                    (12.0, 3.0),
                ],
            );
            line(&mut path, &[(2.0, 12.0), (12.0, 17.0), (22.0, 12.0)]);
            line(&mut path, &[(2.0, 16.0), (12.0, 21.0), (22.0, 16.0)]);
        }
        Icon::Codex => {
            path.move_to(7.0, 21.0);
            path.cubic_to(-0.5, 21.0, 0.0, 11.0, 4.0, 10.0);
            path.cubic_to(4.0, 6.0, 7.0, 3.0, 11.0, 4.0);
            path.cubic_to(14.0, 1.0, 19.5, 3.5, 20.0, 8.0);
            path.cubic_to(25.0, 9.0, 25.5, 20.0, 18.5, 21.0);
            path.close();
            fill(tile, path, transform, ink);
            let mut terminal = PathBuilder::new();
            line(&mut terminal, &[(8.0, 10.0), (11.0, 13.0), (8.0, 16.0)]);
            line(&mut terminal, &[(13.0, 16.0), (16.5, 16.0)]);
            stroke(tile, terminal, transform, KEY);
            return;
        }
        Icon::Claude => {
            for i in 0..12 {
                let angle = i as f32 * std::f32::consts::TAU / 12.0;
                let (y, x) = angle.sin_cos();
                let length = if i % 3 == 0 { 11.0 } else { 9.5 };
                line(
                    &mut path,
                    &[(12.0, 12.0), (12.0 + x * length, 12.0 + y * length)],
                );
            }
        }
        #[expect(
            clippy::unreachable,
            reason = "control() draws initials as text and never passes them here"
        )]
        Icon::Initials(_) => unreachable!("initials use text"),
        Icon::Effort => {
            // Mirror the two hemispheres of the Lucide brain glyph.
            for side in [-1.0_f32, 1.0] {
                let x = |offset: f32| 12.0 + side * offset;
                path.move_to(12.0, 5.0);
                path.cubic_to(x(1.0), -1.0, x(7.5), 1.5, x(6.0), 5.5);
                path.cubic_to(x(10.0), 6.0, x(11.0), 8.0, x(9.0), 11.0);
                path.cubic_to(x(12.0), 14.5, x(9.0), 18.0, x(7.0), 18.0);
                path.cubic_to(x(7.0), 23.0, x(1.0), 24.0, 12.0, 18.0);
                path.move_to(12.0, 9.0);
                path.quad_to(x(0.5), 12.0, x(3.5), 13.0);
            }
            line(&mut path, &[(12.0, 5.0), (12.0, 18.0)]);
        }
        Icon::Spark => {
            pencil(
                &mut path,
                &[
                    (12.0, 3.0),
                    (14.0, 10.0),
                    (21.0, 12.0),
                    (14.0, 14.0),
                    (12.0, 21.0),
                    (10.0, 14.0),
                    (3.0, 12.0),
                    (10.0, 10.0),
                ],
            );
            line(&mut path, &[(20.0, 2.0), (20.0, 6.0)]);
            line(&mut path, &[(18.0, 4.0), (22.0, 4.0)]);
            path.push_circle(4.0, 20.0, 2.0);
        }
        Icon::Build => {
            #[expect(clippy::expect_used, reason = "a fixed rectangle with positive size")]
            path.push_rect(Rect::from_xywh(4.0, 8.0, 16.0, 12.0).expect("robot body"));
            line(&mut path, &[(8.0, 4.0), (12.0, 4.0), (12.0, 8.0)]);
            for x in [9.0, 15.0] {
                line(&mut path, &[(x, 13.0), (x, 15.0)]);
            }
            line(&mut path, &[(2.0, 14.0), (4.0, 14.0)]);
            line(&mut path, &[(20.0, 14.0), (22.0, 14.0)]);
        }
        Icon::Plan => {
            pencil(
                &mut path,
                &[
                    (3.0, 21.0),
                    (4.0, 16.5),
                    (17.0, 3.5),
                    (21.0, 7.0),
                    (8.0, 20.0),
                ],
            );
            line(
                &mut path,
                &[(7.0, 13.0), (2.0, 8.0), (7.0, 3.0), (12.0, 8.0)],
            );
            line(
                &mut path,
                &[(12.0, 17.0), (17.0, 22.0), (22.0, 17.0), (17.0, 12.0)],
            );
            line(&mut path, &[(15.0, 6.0), (18.0, 9.0)]);
        }
    }
    stroke(tile, path, transform, ink);
}

fn line(path: &mut PathBuilder, points: &[(f32, f32)]) {
    let [(x, y), rest @ ..] = points else { return };
    path.move_to(*x, *y);
    for &(x, y) in rest {
        path.line_to(x, y);
    }
}

fn pencil(path: &mut PathBuilder, points: &[(f32, f32)]) {
    line(path, points);
    path.close();
}

fn paint(ink: Rgb) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color(ink));
    paint
}

fn stroke(tile: &mut Pixmap, path: PathBuilder, transform: Transform, ink: Rgb) {
    if let Some(path) = path.finish() {
        tile.stroke_path(
            &path,
            &paint(ink),
            &Stroke {
                width: 2.0,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            },
            tile_transform(tile).pre_concat(transform),
            None,
        );
    }
}

fn fill(tile: &mut Pixmap, path: PathBuilder, transform: Transform, ink: Rgb) {
    if let Some(path) = path.finish() {
        tile.fill_path(
            &path,
            &paint(ink),
            FillRule::Winding,
            tile_transform(tile).pre_concat(transform),
            None,
        );
    }
}

fn disk(tile: &mut Pixmap, x: f32, y: f32, radius: f32, ink: Rgb) {
    let mut path = PathBuilder::new();
    path.push_circle(x, y, radius);
    fill(tile, path, Transform::identity(), ink);
}

fn pill(tile: &mut Pixmap, x: f32, y: f32, width: f32, height: f32, ink: Rgb) {
    paint_pill(tile, x, y, width, height, &paint(ink));
}

fn paint_pill(tile: &mut Pixmap, x: f32, y: f32, width: f32, height: f32, paint: &Paint<'_>) {
    let radius = (height / 2.0).min(width / 2.0);
    let mut path = PathBuilder::new();
    path.push_circle(x + radius, y + height / 2.0, radius);
    path.push_circle(x + width - radius, y + height / 2.0, radius);
    if let Some(center) = Rect::from_xywh(x + radius, y, width - 2.0 * radius, height) {
        path.push_rect(center);
    }
    if let Some(path) = path.finish() {
        tile.fill_path(&path, paint, FillRule::Winding, tile_transform(tile), None);
    }
}

#[expect(
    clippy::expect_used,
    reason = "both callers span a positive width: their cues exist only for more than one choice"
)]
fn gradient(x_start: f32, x_end: f32, stops: &[(f32, Rgb)]) -> Paint<'static> {
    let stops = stops
        .iter()
        .map(|&(at, rgb)| GradientStop::new(at, color(rgb)))
        .collect();
    Paint {
        shader: LinearGradient::new(
            Point::from_xy(x_start, 0.0),
            Point::from_xy(x_end, 0.0),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        )
        .expect("positive-width control cue gradient"),
        ..Paint::default()
    }
}
