use std::path::Path;

mod controls;

use anyhow::{Result, anyhow};
use elgato_streamdeck::{images::convert_image, info::Kind};
use fontdue::{Font, FontSettings};
use image::{DynamicImage, ImageBuffer};
use tiny_skia::{Color, ColorU8, Paint, Pixmap, Rect, Transform};

use crate::{
    config::{Count, Provider},
    state::{Alert, Attention, Face, PluginNote, Shown, Trouble},
};

const SIZE: u32 = 72;
type Rgb = [u8; 3];
const BLACK: Rgb = [0, 0, 0];
const TEXT: Rgb = [246, 248, 252];
const MUTED: Rgb = [155, 171, 193];
const BLUE: Rgb = [130, 178, 255];
const AMBER: Rgb = [255, 194, 96];
const VIOLET: Rgb = [211, 173, 255];
const MINT: Rgb = [126, 228, 202];
const RED: Rgb = [255, 129, 137];

pub struct Renderer {
    font: Font,
}

impl Renderer {
    pub fn new() -> Result<Self> {
        let font = Font::from_bytes(
            include_bytes!("../assets/Inter-Bold.ttf") as &[u8],
            FontSettings::default(),
        )
        .map_err(|error| anyhow!("load embedded Inter: {error}"))?;
        Ok(Self { font })
    }

    pub fn jpeg(&self, face: &Face, alternate: bool) -> Result<Vec<u8>> {
        let rgba = ImageBuffer::from_raw(SIZE, SIZE, self.draw(face, alternate, 1).take())
            .ok_or_else(|| anyhow!("invalid tile dimensions"))?;
        Ok(convert_image(Kind::Mk2, DynamicImage::ImageRgba8(rgba))?)
    }

    pub fn png(&self, face: &Face, alternate: bool, path: &Path) -> Result<()> {
        image::save_buffer(
            path,
            self.draw(face, alternate, 1).data(),
            SIZE,
            SIZE,
            image::ColorType::Rgba8,
        )?;
        Ok(())
    }

    /// Draw the key directly at `72 * scale` pixels per side and encode it as PNG.
    pub fn png_bytes(&self, face: &Face, alternate: bool, scale: u32) -> Result<Vec<u8>> {
        let tile = self.draw(face, alternate, scale);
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

    fn draw(&self, face: &Face, alternate: bool, scale: u32) -> Pixmap {
        let side = SIZE * scale;
        let mut tile = Pixmap::new(side, side).expect("valid tile dimensions");
        match face {
            Face::Empty => tile.fill(color(BLACK)),
            Face::Offline => {
                self.panel(&mut tile, RED, false);
                self.text(&mut tile, "T3", 25.0, (36, 37), 62.0, TEXT);
                self.text(&mut tile, "OFFLINE", 11.0, (36, 59), 62.0, RED);
            }
            Face::Control(control) => self.control(&mut tile, control),
            Face::ControlResult(label) => self.control_result(&mut tile, label),
            Face::ControlReview(review) => self.control_review(&mut tile, review),
            Face::Plugin(plugin) if plugin.shown.is_some() => {
                self.plugin(&mut tile, plugin.shown.as_ref().expect("matched above"));
            }
            Face::Plugin(plugin) => {
                let (note, accent) = match plugin.note {
                    PluginNote::Finding | PluginNote::Running => ("PLUGIN", MUTED),
                    PluginNote::Starting => ("STARTING", MUTED),
                    PluginNote::NotInstalled => ("NOT INSTALLED", AMBER),
                    PluginNote::CannotRun => ("CAN’T RUN", RED),
                    PluginNote::NotRunning => ("NOT RUNNING", MUTED),
                };
                self.panel(&mut tile, accent, false);
                self.title(&mut tile, &plugin.name, 28);
                self.text(&mut tile, note, 9.0, (36, 62), 64.0, accent);
            }
            Face::Working { working, waiting } if *waiting > 0 => {
                self.panel(&mut tile, BLUE, false);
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
                self.panel(&mut tile, BLUE, false);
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
                let flash = alternate && face.blinks();
                self.panel(&mut tile, accent, flash);
                self.text(
                    &mut tile,
                    &count.to_string(),
                    42.0,
                    (36, 44),
                    61.0,
                    if flash { AMBER } else { TEXT },
                );
                self.text(&mut tile, label, 11.0, (36, 61), 64.0, accent);
            }
            Face::Unseen(count, title) => {
                self.panel(&mut tile, MINT, false);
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
                self.panel(&mut tile, accent, alternate && face.blinks());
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
                for (index, (label, count, accent)) in [
                    ("WORK", working, BLUE),
                    ("NEED", needs, AMBER),
                    ("NEW", done, MINT),
                    ("FAIL", failed, RED),
                ]
                .into_iter()
                .enumerate()
                {
                    let x = 2 + (index % 2) as i32 * 36;
                    let y = 2 + (index / 2) as i32 * 36;
                    let flash = alternate && index == 1 && *needs > 0;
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
            Face::WeeklyTrouble(provider, trouble) => {
                let (text, accent) = match trouble {
                    Trouble::SignedOut => ("SIGNED OUT", AMBER),
                    Trouble::Error => ("ERROR", RED),
                    Trouble::Down => ("DOWN", RED),
                    Trouble::NoAccess => ("NO ACCESS", AMBER),
                };
                self.panel(&mut tile, accent, false);
                self.text(
                    &mut tile,
                    provider_label(*provider),
                    10.0,
                    (36, 15),
                    64.0,
                    accent,
                );
                self.text(&mut tile, text, 14.0, (36, 43), 60.0, TEXT);
                self.text(&mut tile, "WEEKLY", 9.0, (36, 61), 64.0, MUTED);
            }
            Face::Weekly(provider, weekly) => {
                let label = provider_label(*provider);
                let accent = match weekly
                    .as_ref()
                    .filter(|weekly| !weekly.stale)
                    .map(|weekly| weekly.left)
                {
                    Some(0..=15) => RED,
                    Some(16..=35) => AMBER,
                    Some(_) => MINT,
                    None => MUTED,
                };
                self.panel(&mut tile, accent, false);
                self.text(&mut tile, label, 10.0, (36, 15), 64.0, accent);
                if let Some(weekly) = weekly {
                    self.text(
                        &mut tile,
                        &format!("{}%", weekly.left),
                        27.0,
                        (36, 39),
                        64.0,
                        TEXT,
                    );
                    let label = if weekly.stale {
                        "WEEKLY STALE"
                    } else {
                        "WEEKLY LEFT"
                    };
                    self.text(&mut tile, label, 8.0, (36, 50), 64.0, accent);
                    if let Some(date) = &weekly.reset_date {
                        self.text(&mut tile, &format!("↻ {date}"), 10.0, (36, 64), 64.0, TEXT);
                    }
                } else {
                    self.text(&mut tile, "No data", 12.0, (36, 43), 64.0, TEXT);
                    self.text(&mut tile, "WEEKLY", 9.0, (36, 61), 64.0, MUTED);
                }
            }
        }
        tile
    }

    /// What a running plugin shows: its image filling the key, its title
    /// over it, or an alert in their place while one is shown.
    fn plugin(&self, tile: &mut Pixmap, shown: &Shown) {
        match shown.alert {
            Some(Alert::Ok) => {
                self.panel(tile, MINT, true);
                self.text(tile, "OK", 30.0, (36, 47), 60.0, MINT);
                return;
            }
            Some(Alert::Warning) => {
                self.panel(tile, AMBER, true);
                self.text(tile, "!", 44.0, (36, 52), 60.0, AMBER);
                return;
            }
            None => {}
        }
        tile.fill(color(BLACK));
        let image = match &shown.image {
            Some(image) => {
                let drawn = self.image(tile, image.bytes());
                if !drawn {
                    self.text(tile, "UNSUPPORTED", 9.0, (36, 32), 64.0, MUTED);
                    self.text(tile, "IMAGE", 9.0, (36, 44), 64.0, MUTED);
                }
                drawn
            }
            None => false,
        };
        let Some(title) = &shown.title else {
            return;
        };
        // Up to three lines: at the bottom over an image, centred without.
        let lines: Vec<&str> = title.lines().take(3).collect();
        let height = 14 * lines.len() as i32;
        let first = if image {
            66 - height + 14
        } else {
            36 - height / 2 + 11
        };
        for (row, line) in lines.iter().enumerate() {
            let baseline = first + 14 * row as i32;
            if image {
                // A dark edge keeps the title readable on any image.
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    self.text(tile, line, 12.0, (36 + dx, baseline + dy), 64.0, BLACK);
                }
            }
            self.text(tile, line, 12.0, (36, baseline), 64.0, TEXT);
        }
    }

    /// Draws a PNG or JPEG over the whole key. False when it can't be read.
    /// Images over 1024 pixels a side are refused, so decoding never holds
    /// up the deck's loop.
    fn image(&self, tile: &mut Pixmap, bytes: &[u8]) -> bool {
        let mut reader =
            match image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format() {
                Ok(reader) => reader,
                Err(_) => return false,
            };
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(1024);
        limits.max_image_height = Some(1024);
        reader.limits(limits);
        let Ok(decoded) = reader.decode() else {
            return false;
        };
        let side = tile.width();
        let rgba = image::imageops::resize(
            &decoded.to_rgba8(),
            side,
            side,
            image::imageops::FilterType::Triangle,
        );
        for (pixel, source) in tile.pixels_mut().iter_mut().zip(rgba.pixels()) {
            let [red, green, blue, alpha] = source.0;
            // Over the key's black background.
            let over = |channel: u8| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
            *pixel = ColorU8::from_rgba(over(red), over(green), over(blue), 255).premultiply();
        }
        true
    }

    fn panel(&self, tile: &mut Pixmap, accent: Rgb, flash: bool) {
        tile.fill(color([8, 12, 19]));
        rectangle(
            tile,
            2.0,
            2.0,
            68.0,
            68.0,
            tint(accent, if flash { 0.29 } else { 0.10 }),
        );
        rectangle(tile, 2.0, 2.0, 68.0, if flash { 3.0 } else { 2.0 }, accent);
    }

    fn width(&self, text: &str, size: f32) -> f32 {
        text.chars()
            .map(|ch| self.font.metrics(ch, size).advance_width)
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
        let baseline = (baseline as f32 * scale) as i32;
        let mut pen = x as f32 * scale - self.width(text, size) / 2.0;
        let width = tile.width() as i32;
        let height = tile.height() as i32;
        for ch in text.chars() {
            let (glyph, mask) = self.font.rasterize(ch, size);
            let left = pen.round() as i32 + glyph.xmin;
            let top = baseline - glyph.ymin - glyph.height as i32;
            for (row, bits) in mask.chunks(glyph.width.max(1)).enumerate() {
                for (column, &alpha) in bits.iter().enumerate() {
                    let (x, y) = (left + column as i32, top + row as i32);
                    if alpha == 0 || !(0..width).contains(&x) || !(0..height).contains(&y) {
                        continue;
                    }
                    let pixel = &mut tile.pixels_mut()[y as usize * width as usize + x as usize];
                    let mix = |ink: u8, background: u8| {
                        let alpha = u16::from(alpha);
                        ((u16::from(ink) * alpha + u16::from(background) * (255 - alpha) + 127)
                            / 255) as u8
                    };
                    *pixel = ColorU8::from_rgba(
                        mix(rgb[0], pixel.red()),
                        mix(rgb[1], pixel.green()),
                        mix(rgb[2], pixel.blue()),
                        255,
                    )
                    .premultiply();
                }
            }
            pen += glyph.advance_width;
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
                width += self.font.metrics(ch, FONT).advance_width;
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

fn provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Codex => "CODEX",
        Provider::ClaudeAgent => "CLAUDE",
    }
}

fn color([r, g, b]: Rgb) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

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
