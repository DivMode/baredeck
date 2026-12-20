//! The keys' faces, drawn as BareDeck's core draws them (`src/render.rs`),
//! at the window preview's 216 pixels: BareDeck reduces a PNG three times
//! the key's size by averaging each 3×3 block, so it stays sharp on the key.
//! The golden test below keeps the two drawings the same.

mod controls;

use anyhow::{Result, anyhow};
use skrifa::{
    FontRef, GlyphId, MetadataProvider, OutlineGlyphCollection,
    charmap::Charmap,
    instance::{LocationRef, Size},
    metrics::GlyphMetrics,
    outline::{DrawSettings, OutlinePen},
};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

use crate::state::{Attention, Count, Face, Offline, Provider, Trouble, WindowFace, Windows};

/// BareDeck's one font, the core's own copy.
const INTER: &[u8] = include_bytes!("../../../assets/Inter-Bold.ttf");

const SIZE: u32 = 72;
/// The window's preview draws each key pixel as a 3×3 block: 216 pixels.
/// The plugin draws every face at that size.
pub const PREVIEW_SCALE: u32 = 3;
type Rgb = [u8; 3];
const TEXT: Rgb = [246, 248, 252];
const MUTED: Rgb = [155, 171, 193];
const BLUE: Rgb = [130, 178, 255];
const AMBER: Rgb = [255, 194, 96];
const VIOLET: Rgb = [211, 173, 255];
const MINT: Rgb = [126, 228, 202];
const RED: Rgb = [255, 129, 137];
/// Anthropic's own Claude orange (#D97757).
const CLAUDE: Rgb = [217, 119, 87];
/// OpenAI's brand is monochrome: Codex is white.
const CODEX: Rgb = [255, 255, 255];
/// The purple of Gemini's own gradient (#9B72CB): its blue sits too close to
/// the UniFi keys' blue.
const GEMINI: Rgb = [155, 114, 203];

/// The embedded Inter, read in place from its bytes: a glyph's outline is
/// read only while it is drawn.
pub struct Renderer {
    charmap: Charmap<'static>,
    /// Advances in font units.
    metrics: GlyphMetrics<'static>,
    outlines: OutlineGlyphCollection<'static>,
    units_per_em: u16,
}

/// Which of a blinking key's two images to draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Normal,
    Alternate,
}

impl Phase {
    /// Whether `face` is drawn flashing in this phase.
    fn flash(self, face: &Face) -> Flash {
        if self == Self::Alternate && face.blinks() {
            Flash::Flashing
        } else {
            Flash::Steady
        }
    }
}

/// Whether a key's panel is drawn in its brighter, flashing form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flash {
    Steady,
    Flashing,
}

impl Renderer {
    pub fn new() -> Result<Self> {
        let font = FontRef::new(INTER).map_err(|error| anyhow!("load embedded Inter: {error}"))?;
        Ok(Self {
            charmap: font.charmap(),
            metrics: font.glyph_metrics(Size::unscaled(), LocationRef::default()),
            outlines: font.outline_glyphs(),
            units_per_em: font
                .metrics(Size::unscaled(), LocationRef::default())
                .units_per_em,
        })
    }

    /// The key drawn at `72 * PREVIEW_SCALE` pixels a side, as a PNG.
    pub fn png_bytes(&self, face: &Face, phase: Phase) -> Result<Vec<u8>> {
        let tile = self.draw(face, phase, PREVIEW_SCALE)?;
        let side = tile.width();
        let rgba = tile.take_demultiplied();
        let mut png = Vec::new();
        // The PNG encoder itself, not a format lookup that links every codec.
        image::ImageEncoder::write_image(
            image::codecs::png::PngEncoder::new(&mut png),
            &rgba,
            side,
            side,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(png)
    }

    fn draw(&self, face: &Face, phase: Phase, scale: u32) -> Result<Pixmap> {
        let side = SIZE * scale;
        let mut tile = Pixmap::new(side, side).ok_or_else(|| anyhow!("invalid tile dimensions"))?;
        match face {
            Face::Offline(reason) => {
                let label = match reason {
                    Offline::Unknown => "OFFLINE",
                    Offline::NotRunning => "NOT RUNNING",
                    Offline::OpenT3Code => "OPEN T3 CODE",
                    Offline::BadToken => "BAD TOKEN",
                    Offline::Settings => "SETTINGS",
                };
                self.panel(&mut tile, RED, Flash::Steady);
                self.text(&mut tile, "T3", 25.0, (36, 37), 62.0, TEXT);
                self.text(&mut tile, label, 11.0, (36, 59), 62.0, RED);
            }
            Face::Control(control) => self.control(&mut tile, control),
            Face::ControlResult(label) => self.control_result(&mut tile, label),
            Face::ControlReview(review) => self.control_review(&mut tile, review),
            Face::Working { working, waiting } if *waiting > 0 => {
                self.panel(&mut tile, BLUE, Flash::Steady);
                self.text(&mut tile, &working.to_string(), 32.0, (36, 34), 61.0, TEXT);
                self.text(&mut tile, "WORKING", 10.0, (36, 48), 64.0, BLUE);
                self.text(
                    &mut tile,
                    &format!("{waiting} WAITING"),
                    10.0,
                    (36, 63),
                    64.0,
                    MUTED,
                );
            }
            Face::Working { working, .. } => {
                self.panel(&mut tile, BLUE, Flash::Steady);
                self.text(&mut tile, &working.to_string(), 42.0, (36, 44), 61.0, TEXT);
                self.text(&mut tile, "WORKING", 11.0, (36, 61), 64.0, BLUE);
            }
            Face::Count(state, count) => {
                let (label, accent) = match state {
                    Count::Working => ("WORKING", BLUE),
                    Count::Needs => ("NEEDS", AMBER),
                    Count::Plan => ("PLAN", VIOLET),
                    Count::Failed => ("FAILED", RED),
                };
                let flash = phase.flash(face);
                self.panel(&mut tile, accent, flash);
                self.text(
                    &mut tile,
                    &count.to_string(),
                    42.0,
                    (36, 44),
                    61.0,
                    if flash == Flash::Flashing {
                        AMBER
                    } else {
                        TEXT
                    },
                );
                self.text(&mut tile, label, 11.0, (36, 61), 64.0, accent);
            }
            Face::Unseen(count, title) => {
                self.panel(&mut tile, MINT, Flash::Steady);
                self.text(&mut tile, "UNSEEN", 9.0, (36, 14), 64.0, MINT);
                let baseline = if title.is_some() { 39 } else { 54 };
                self.text(
                    &mut tile,
                    &count.to_string(),
                    if title.is_some() { 30.0 } else { 40.0 },
                    (36, baseline),
                    62.0,
                    TEXT,
                );
                if let Some(title) = title {
                    self.title(&mut tile, title, 53);
                }
            }
            Face::Urgent(target) => {
                let (label, accent) = match target.as_ref().map(|(_, state, _)| state) {
                    Some(Attention::Approval) => ("APPROVAL", AMBER),
                    Some(Attention::Question) => ("QUESTION", AMBER),
                    Some(Attention::Failed) => ("FAILED", RED),
                    Some(Attention::Done) => ("DONE", MINT),
                    None => ("URGENT", MUTED),
                };
                self.panel(&mut tile, accent, phase.flash(face));
                self.text(&mut tile, label, 10.0, (36, 20), 64.0, accent);
                if let Some((title, _, _)) = target {
                    self.title(&mut tile, title, 42);
                } else {
                    self.text(&mut tile, "All quiet", 12.0, (36, 48), 64.0, TEXT);
                }
            }
            Face::Overview {
                working,
                needs,
                done,
                failed,
            } => {
                tile.fill(color([10, 14, 22]));
                for ((label, count, accent), index) in [
                    ("WORK", working, BLUE),
                    ("NEED", needs, AMBER),
                    ("NEW", done, MINT),
                    ("FAIL", failed, RED),
                ]
                .into_iter()
                .zip(0_i32..)
                {
                    let x = 2 + index % 2 * 36;
                    let y = 2 + index / 2 * 36;
                    let flash = phase == Phase::Alternate && index == 1 && *needs > 0;
                    rectangle(
                        &mut tile,
                        x as f32,
                        y as f32,
                        32.0,
                        32.0,
                        tint(accent, if flash { 0.35 } else { 0.12 }),
                    );
                    self.text(
                        &mut tile,
                        &count.to_string(),
                        20.0,
                        (x + 16, y + 19),
                        29.0,
                        if flash { AMBER } else { TEXT },
                    );
                    self.text(&mut tile, label, 8.0, (x + 16, y + 29), 30.0, accent);
                }
            }
            Face::LimitsTrouble(provider, trouble) => {
                let (text, severity) = match trouble {
                    Trouble::SignedOut => ("SIGNED OUT", AMBER),
                    Trouble::NotShared => ("NOT SHARED", AMBER),
                    Trouble::Error => ("ERROR", RED),
                    Trouble::Down => ("DOWN", RED),
                    Trouble::NoAccess => ("NO ACCESS", AMBER),
                };
                let accent = brand(*provider);
                self.panel(&mut tile, accent, Flash::Steady);
                self.text(
                    &mut tile,
                    provider_label(*provider),
                    10.0,
                    (36, 15),
                    64.0,
                    accent,
                );
                self.text(&mut tile, text, 14.0, (36, 43), 60.0, severity);
                self.text(&mut tile, "LIMITS", 9.0, (36, 61), 64.0, MUTED);
            }
            Face::Limits(provider, windows) => self.limits(&mut tile, *provider, windows.as_ref()),
        }
        Ok(tile)
    }

    /// Each reported window has its own percentage and reset. The fresh
    /// window with less left binds (weekly on a tie).
    fn limits(&self, tile: &mut Pixmap, provider: Provider, windows: Option<&Windows<WindowFace>>) {
        let accent = brand(provider);
        self.panel(tile, accent, Flash::Steady);
        let both = windows.is_some_and(|w| w.five_hour.is_some() && w.weekly.is_some());
        let header = if both { 14 } else { 15 };
        self.text(
            tile,
            provider_label(provider),
            10.0,
            (36, header),
            64.0,
            accent,
        );
        let Some(windows) = windows else {
            self.text(tile, "No data", 12.0, (36, 43), 64.0, TEXT);
            self.text(tile, "LIMITS", 9.0, (36, 61), 64.0, MUTED);
            return;
        };
        let (five_hour, weekly) = (windows.five_hour.as_ref(), windows.weekly.as_ref());
        let five_binds = five_hour.is_some_and(|five| {
            weekly.is_none_or(|week| (five.stale, five.left) < (week.stale, week.left))
        });
        // Spend the space freed by hidden resets on larger figures. Keep
        // each reset closer to its own figure than to the next window.
        let resets = usize::from(five_hour.is_some_and(|w| w.reset_time.is_some()))
            + usize::from(weekly.is_some_and(|w| w.reset_time.is_some()))
            + usize::from(weekly.is_some_and(|w| w.reset_date.is_some()));
        let (mut baseline, figure_size, window_step, reset_step) = match (both, resets) {
            (false, 0) => (48, 22.0, 0, 0),
            (false, 1) => (39, 19.0, 0, 17),
            (false, _) => (37, 19.0, 0, 14),
            (true, 0) => (36, 19.0, 22, 0),
            (true, 1) => (32, 16.0, 18, 14),
            (true, 2) => (28, 14.0, 14, 12),
            (true, _) => (25, 13.0, 12, 10),
        };
        for (label, window, binds) in [("5H", five_hour, five_binds), ("WK", weekly, !five_binds)] {
            let Some(window) = window else { continue };
            let (figure, size, color) = if window.stale {
                ("STALE".to_owned(), 11.0, MUTED)
            } else {
                let color = match window.left {
                    0..=15 => RED,
                    16..=35 => AMBER,
                    _ => TEXT,
                };
                (format!("{}%", window.left), figure_size, color)
            };
            let label_color = if binds { accent } else { MUTED };
            self.text(tile, label, 10.0, (15, baseline), 20.0, label_color);
            self.text(tile, &figure, size, (47, baseline), 42.0, color);
            let color = if window.stale {
                MUTED
            } else if window.left == 0 {
                RED
            } else {
                TEXT
            };
            if let Some(date) = &window.reset_date {
                baseline += reset_step;
                // Leave room below the descender in "May" above a time.
                let y = baseline - i32::from(window.reset_time.is_some());
                self.text(
                    tile,
                    date,
                    if both && resets > 1 { 10.0 } else { 12.0 },
                    (36, y),
                    64.0,
                    color,
                );
            }
            if let Some(time) = &window.reset_time {
                baseline += reset_step;
                self.text(
                    tile,
                    time,
                    if both { 11.5 } else { 14.0 },
                    (36, baseline),
                    64.0,
                    color,
                );
            }
            baseline += window_step;
        }
    }

    fn panel(&self, tile: &mut Pixmap, accent: Rgb, flash: Flash) {
        tile.fill(color([8, 12, 19]));
        rectangle(
            tile,
            2.0,
            2.0,
            68.0,
            68.0,
            tint(accent, if flash == Flash::Flashing { 0.29 } else { 0.10 }),
        );
        let height = if flash == Flash::Flashing { 3.0 } else { 2.0 };
        rectangle(tile, 2.0, 2.0, 68.0, height, accent);
    }

    /// The font's glyph for `ch`, or its missing-glyph box when it has none.
    fn glyph(&self, ch: char) -> GlyphId {
        self.charmap.map(ch).unwrap_or(GlyphId::NOTDEF)
    }

    /// How far a glyph moves the pen at `size` pixels to the em.
    fn advance(&self, glyph: GlyphId, size: f32) -> f32 {
        size / f32::from(self.units_per_em) * self.metrics.advance_width(glyph).unwrap_or(0.0)
    }

    fn width(&self, text: &str, size: f32) -> f32 {
        text.chars()
            .map(|ch| self.advance(self.glyph(ch), size))
            .sum()
    }

    fn text(
        &self,
        tile: &mut Pixmap,
        text: &str,
        size: f32,
        position: (i32, i32),
        max_width: f32,
        rgb: Rgb,
    ) {
        if text.is_empty() {
            return;
        }
        let size = size * (max_width / self.width(text, size)).min(1.0);
        let scale = tile_scale(tile);
        let size = size * scale;
        let (x, baseline) = position;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a baseline inside a key tile of at most a few hundred pixels fits in i32"
        )]
        let baseline = (baseline as f32 * scale) as i32;
        let mut pen = x as f32 * scale - self.width(text, size) / 2.0;
        let mut paint = Paint::default();
        paint.set_color(color(rgb));
        // Font units to pixels, y up to y down.
        let em = size / f32::from(self.units_per_em);
        for ch in text.chars() {
            let glyph = self.glyph(ch);
            let mut outline = Outline(PathBuilder::new());
            // Each glyph is filled on its own, over the glyphs before it. A
            // glyph with no outline, such as a space, only moves the pen.
            if let Some(drawn) = self.outlines.get(glyph)
                && drawn
                    .draw(
                        DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                        &mut outline,
                    )
                    .is_ok()
                && let Some(path) = outline.0.finish()
            {
                tile.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    Transform::from_row(em, 0.0, 0.0, -em, pen.round(), baseline as f32),
                    None,
                );
            }
            pen += self.advance(glyph, size);
        }
    }

    fn title(&self, tile: &mut Pixmap, title: &str, baseline: i32) {
        const FONT: f32 = 10.0;
        const WIDTH: f32 = 62.0;
        let normalized = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut rest = normalized.as_str();
        for row in 0..2 {
            let mut end = rest.len();
            let mut width = 0.0;
            for (index, ch) in rest.char_indices() {
                width += self.advance(self.glyph(ch), FONT);
                if width > WIDTH {
                    end = index;
                    break;
                }
            }
            let mut line = String::from(&rest[..end]);
            if end < rest.len() {
                if row == 0 {
                    if let Some(space) = line.rfind(' ') {
                        end = space;
                        line.truncate(space);
                    }
                } else {
                    while self.width(&line, FONT) + self.width("…", FONT) > WIDTH {
                        line.pop();
                    }
                    line.push('…');
                }
            }
            self.text(tile, &line, FONT, (36, baseline + row * 12), WIDTH, TEXT);
            rest = rest[end..].trim_start();
        }
    }
}

/// A glyph's outline in font units, as tiny-skia draws it.
struct Outline(PathBuilder);

impl OutlinePen for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }

    fn close(&mut self) {
        self.0.close();
    }
}

fn brand(provider: Provider) -> Rgb {
    match provider {
        Provider::Codex => CODEX,
        Provider::ClaudeAgent => CLAUDE,
        Provider::Antigravity => GEMINI,
    }
}

fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Codex => "CODEX",
        Provider::ClaudeAgent => "CLAUDE",
        Provider::Antigravity => "GEMINI",
    }
}

fn color([r, g, b]: Rgb) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "every strength is between 0 and 1, so a rounded channel stays in 0..=255"
)]
fn tint(rgb: Rgb, strength: f32) -> Rgb {
    rgb.map(|component| (f32::from(component) * strength).round() as u8)
}

fn tile_scale(tile: &Pixmap) -> f32 {
    tile.width() as f32 / SIZE as f32
}

fn tile_transform(tile: &Pixmap) -> Transform {
    let scale = tile_scale(tile);
    Transform::from_scale(scale, scale)
}

#[expect(
    clippy::expect_used,
    reason = "every caller passes finite positive sizes that are constants in the rendering code"
)]
fn rectangle(tile: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, rgb: Rgb) {
    let mut paint = Paint::default();
    paint.set_color(color(rgb));
    tile.fill_rect(
        Rect::from_xywh(x, y, w, h).expect("fixed rectangle"),
        &paint,
        tile_transform(tile),
        None,
    );
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::Path};

    use anyhow::Context;

    use super::*;
    use crate::controls::{Badge, ControlFace, Cue, Icon, ReviewFace, ULTRATHINK_COLORS};

    /// A control face: `icon` and `label`, with nothing else shown.
    fn control(icon: Icon, label: &str) -> ControlFace {
        ControlFace {
            icon,
            label: label.to_owned(),
            color: None,
            disabled: None,
            cue: None,
            active: false,
            ultrathink: false,
            badge: None,
        }
    }

    /// Every control face's parts, the result flashes and the Send review.
    /// The core's `render.rs` tests hold the same list.
    fn control_goldens() -> Vec<(&'static str, Face)> {
        let codex = [47, 157, 234];
        let palette = [[100, 143, 253], [173, 123, 249], [139, 132, 251]];
        let review = |title: &str, text, restart| {
            Face::ControlReview(ReviewFace {
                title: title.to_owned(),
                text,
                restart,
            })
        };
        let mut faces = vec![
            ("control-new", control(Icon::Compose, "")),
            (
                "control-new-unavailable",
                ControlFace {
                    disabled: Some("No scratch project"),
                    ..control(Icon::Compose, "")
                },
            ),
            (
                "control-model-codex",
                ControlFace {
                    color: Some(codex),
                    cue: Some(Cue::Models(3, 1)),
                    badge: Some(Badge {
                        initials: "CO".to_owned(),
                        accent: Some(codex),
                    }),
                    ..control(Icon::Codex, "Atlas 6")
                },
            ),
            (
                "control-model-claude",
                ControlFace {
                    color: Some([217, 119, 87]),
                    cue: Some(Cue::Models(3, 0)),
                    ..control(Icon::Claude, "Cinder 4")
                },
            ),
            (
                "control-model-second-instance",
                ControlFace {
                    color: Some([76, 155, 255]),
                    badge: Some(Badge {
                        initials: "WO".to_owned(),
                        accent: None,
                    }),
                    ..control(Icon::Codex, "Nova 5")
                },
            ),
            (
                "control-model-initials",
                ControlFace {
                    color: Some([91, 135, 191]),
                    cue: Some(Cue::Models(10, 9)),
                    ..control(Icon::Initials("AG".to_owned()), "Gemini 3 Pro")
                },
            ),
            (
                "control-model-two-lines",
                control(Icon::Model, "Claude Opus 4.5 Extended Thinking"),
            ),
            (
                "control-model-no-thread",
                ControlFace {
                    disabled: Some("No thread"),
                    ..control(Icon::Model, "Model")
                },
            ),
            (
                "control-effort-medium",
                ControlFace {
                    color: Some([173, 123, 249]),
                    cue: Some(Cue::Efforts(3, 1, palette)),
                    ..control(Icon::Effort, "Medium")
                },
            ),
            (
                "control-effort-ultrathink",
                ControlFace {
                    cue: Some(Cue::Efforts(3, 2, ULTRATHINK_COLORS)),
                    ultrathink: true,
                    ..control(Icon::Effort, "Ultrathink")
                },
            ),
            (
                "control-effort-none",
                ControlFace {
                    disabled: Some("No effort"),
                    ..control(Icon::Effort, "Effort")
                },
            ),
            ("control-send", control(Icon::Spark, "Continue")),
            (
                "control-send-ultrathink",
                ControlFace {
                    ultrathink: true,
                    ..control(Icon::Spark, "Continue")
                },
            ),
            (
                "control-send-update",
                ControlFace {
                    disabled: Some("Update T3 Code"),
                    ..control(Icon::Spark, "Continue")
                },
            ),
            ("control-plan-build", control(Icon::Build, "Build")),
            (
                "control-plan-plan",
                ControlFace {
                    active: true,
                    ..control(Icon::Plan, "Plan")
                },
            ),
            (
                "control-plan-unavailable",
                ControlFace {
                    active: true,
                    disabled: Some("No plan mode"),
                    ..control(Icon::Plan, "Plan")
                },
            ),
        ]
        .into_iter()
        .map(|(name, face)| (name, Face::Control(face)))
        .collect::<Vec<_>>();
        faces.extend([
            (
                "result-thread-changed",
                Face::ControlResult("Thread changed"),
            ),
            ("result-no-thread", Face::ControlResult("No thread")),
            ("result-no-models", Face::ControlResult("No models")),
            ("result-no-effort", Face::ControlResult("No effort")),
            ("result-no-plan-mode", Face::ControlResult("No plan mode")),
            (
                "result-no-scratch-project",
                Face::ControlResult("No scratch project"),
            ),
            (
                "result-no-default-model",
                Face::ControlResult("No default model"),
            ),
            ("result-update", Face::ControlResult("Update T3 Code")),
            ("result-waiting", Face::ControlResult("Waiting")),
            ("result-read-only", Face::ControlResult("Read-only")),
            ("result-failed", Face::ControlResult("Failed")),
            ("result-timed-out", Face::ControlResult("Timed out")),
            (
                "review-send",
                review("Opened in T3 Code", "Continue.", false),
            ),
            (
                "review-restart",
                review("Opened in T3 Code", "Continue.", true),
            ),
            (
                "review-ultrathink",
                review("Opened in T3 Code", "Ultrathink:\nContinue.", false),
            ),
            (
                "review-long-title",
                review(
                    "Fix the flaky login test that fails on CI",
                    "Continue.",
                    false,
                ),
            ),
        ]);
        faces
    }

    /// The golden faces: every monitoring face, made once by BareDeck's core
    /// renderer, and, for a blinking one, its blink frame as
    /// `<name>-blink.png`; then the control faces, made by this renderer.
    /// The core's `render.rs` tests hold the same list.
    fn goldens() -> Vec<(&'static str, Face)> {
        let weekly = |left, date: Option<&str>, time: Option<&str>, stale| {
            Some(WindowFace {
                left,
                reset_date: date.map(str::to_owned),
                reset_time: time.map(str::to_owned),
                stale,
            })
        };
        let limits = |five_hour, weekly| Some(Windows { five_hour, weekly });
        let urgent =
            |title: &str, state, waiting| Face::Urgent(Some((title.to_owned(), state, waiting)));
        vec![
            ("offline", Face::Offline(Offline::Unknown)),
            ("offline-not-running", Face::Offline(Offline::NotRunning)),
            ("offline-open-t3", Face::Offline(Offline::OpenT3Code)),
            ("offline-bad-token", Face::Offline(Offline::BadToken)),
            ("offline-settings", Face::Offline(Offline::Settings)),
            (
                "working-0",
                Face::Working {
                    working: 0,
                    waiting: 0,
                },
            ),
            (
                "working-3",
                Face::Working {
                    working: 3,
                    waiting: 0,
                },
            ),
            (
                "working-2-waiting-1",
                Face::Working {
                    working: 2,
                    waiting: 1,
                },
            ),
            ("needs-0", Face::Count(Count::Needs, 0)),
            ("needs-2", Face::Count(Count::Needs, 2)),
            ("plan-0", Face::Count(Count::Plan, 0)),
            ("plan-1", Face::Count(Count::Plan, 1)),
            ("failed-0", Face::Count(Count::Failed, 0)),
            ("failed-12", Face::Count(Count::Failed, 12)),
            ("unseen-0", Face::Unseen(0, None)),
            (
                "unseen-1-short-title",
                Face::Unseen(1, Some("Ship it".to_owned())),
            ),
            (
                "unseen-3-long-title",
                Face::Unseen(
                    3,
                    Some("Fix the flaky login test that fails on CI every other run".to_owned()),
                ),
            ),
            ("urgent-none", Face::Urgent(None)),
            (
                "urgent-approval",
                urgent("Approve the database migration", Attention::Approval, true),
            ),
            (
                "urgent-question",
                urgent("Which branch?", Attention::Question, true),
            ),
            (
                "urgent-failed",
                urgent("Release build", Attention::Failed, false),
            ),
            (
                "urgent-done",
                urgent("Refactor the parser", Attention::Done, false),
            ),
            (
                "overview-0",
                Face::Overview {
                    working: 0,
                    needs: 0,
                    done: 0,
                    failed: 0,
                },
            ),
            (
                "overview-calm",
                Face::Overview {
                    working: 5,
                    needs: 0,
                    done: 2,
                    failed: 1,
                },
            ),
            (
                "overview-needs",
                Face::Overview {
                    working: 3,
                    needs: 2,
                    done: 1,
                    failed: 0,
                },
            ),
            // Each provider in its brand colour: Codex with both windows and
            // the weekly one binding, Claude with its weekly window alone, and
            // Gemini with both and the five-hour one binding.
            (
                "limits-codex",
                Face::Limits(
                    Provider::Codex,
                    limits(
                        weekly(81, None, None, false),
                        weekly(58, Some("Dec 8"), None, false),
                    ),
                ),
            ),
            (
                "limits-claude",
                Face::Limits(
                    Provider::ClaudeAgent,
                    limits(None, weekly(28, Some("Dec 8"), None, false)),
                ),
            ),
            (
                "limits-gemini",
                Face::Limits(
                    Provider::Antigravity,
                    limits(
                        weekly(40, None, None, false),
                        weekly(64, Some("May 15"), None, false),
                    ),
                ),
            ),
            // A spent five-hour window binds, red, and says when it comes back.
            (
                "limits-codex-5h-spent",
                Face::Limits(
                    Provider::Codex,
                    limits(
                        weekly(0, None, Some("14:42:05"), false),
                        weekly(64, Some("Dec 8"), None, false),
                    ),
                ),
            ),
            // A five-hour window past its reset goes stale until the next
            // check; the weekly one keeps its figure and its date.
            (
                "limits-codex-5h-stale",
                Face::Limits(
                    Provider::Codex,
                    limits(
                        weekly(0, None, None, true),
                        weekly(64, Some("Dec 8"), None, false),
                    ),
                ),
            ),
            // A spent weekly window keeps its percentage, date and time.
            (
                "limits-claude-spent",
                Face::Limits(
                    Provider::ClaudeAgent,
                    limits(None, weekly(0, Some("Dec 8"), Some("23:41:38"), false)),
                ),
            ),
            (
                "limits-claude-stale",
                Face::Limits(
                    Provider::ClaudeAgent,
                    limits(None, weekly(64, Some("Dec 8"), None, true)),
                ),
            ),
            (
                "limits-gemini-spent",
                Face::Limits(
                    Provider::Antigravity,
                    limits(
                        weekly(40, None, None, false),
                        weekly(0, Some("Dec 14"), Some("23:41:38"), false),
                    ),
                ),
            ),
            (
                "limits-gemini-before-reset-day",
                Face::Limits(
                    Provider::Antigravity,
                    limits(None, weekly(0, Some("Dec 21"), None, false)),
                ),
            ),
            (
                "limits-gemini-countdown",
                Face::Limits(
                    Provider::Antigravity,
                    limits(None, weekly(0, Some("Dec 21"), Some("23h 41m"), false)),
                ),
            ),
            (
                "limits-codex-5h-only",
                Face::Limits(
                    Provider::Codex,
                    limits(weekly(100, None, None, false), None),
                ),
            ),
            // The sparsest and densest settings for two windows. Always
            // keeps even a stale window's reset visible, in muted text.
            (
                "limits-claude-percentages",
                Face::Limits(
                    Provider::ClaudeAgent,
                    limits(
                        weekly(100, None, None, false),
                        weekly(11, None, None, false),
                    ),
                ),
            ),
            (
                "limits-codex-12h",
                Face::Limits(
                    Provider::Codex,
                    limits(
                        weekly(0, None, Some("12:58:59 AM"), true),
                        weekly(0, Some("May 15"), Some("12:59:58 PM"), false),
                    ),
                ),
            ),
            (
                "limits-claude-none",
                Face::Limits(Provider::ClaudeAgent, None),
            ),
            // A trouble keeps its severity colour: amber, red, and the amber
            // that says the limits are not shared.
            (
                "limits-codex-signed-out",
                Face::LimitsTrouble(Provider::Codex, Trouble::SignedOut),
            ),
            (
                "limits-claude-down",
                Face::LimitsTrouble(Provider::ClaudeAgent, Trouble::Down),
            ),
            (
                "limits-gemini-not-shared",
                Face::LimitsTrouble(Provider::Antigravity, Trouble::NotShared),
            ),
        ]
        .into_iter()
        .chain(control_goldens())
        .collect()
    }

    fn rgba(png: &[u8]) -> Result<image::RgbaImage> {
        Ok(image::load_from_memory_with_format(png, image::ImageFormat::Png)?.to_rgba8())
    }

    /// Every face the plugin draws is, pixel for pixel, its golden, which
    /// BareDeck's core draws too (`src/render.rs`), so moving the keys into
    /// the plugin changes nothing on the deck.
    #[test]
    fn every_face_matches_its_golden_pixel_for_pixel() -> Result<()> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
        let renderer = Renderer::new()?;
        let mut expected = BTreeSet::new();
        for (name, face) in goldens() {
            let mut frames = vec![(name.to_owned(), Phase::Normal)];
            if face.blinks() {
                frames.push((format!("{name}-blink"), Phase::Alternate));
            }
            for (file, phase) in frames {
                let golden = std::fs::read(folder.join(format!("{file}.png")))
                    .with_context(|| format!("read the golden {file}.png"))?;
                let golden = rgba(&golden)?;
                let drawn = rgba(&renderer.png_bytes(&face, phase)?)?;
                assert_eq!(drawn.dimensions(), (216, 216), "{file}");
                assert!(drawn.as_raw() == golden.as_raw(), "{file} differs");
                expected.insert(format!("{file}.png"));
            }
        }
        // No golden is left without a face that checks it.
        let present: BTreeSet<String> = std::fs::read_dir(&folder)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?;
        assert_eq!(present, expected);
        Ok(())
    }
}
