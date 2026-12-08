use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

mod controls;

use anyhow::{Result, anyhow};
use elgato_streamdeck::{images::convert_image, info::Kind};
use image::{DynamicImage, ImageBuffer};
use resvg::usvg::{self, fontdb};
use skrifa::{
    FontRef, GlyphId, MetadataProvider, OutlineGlyphCollection,
    charmap::Charmap,
    instance::{LocationRef, Size},
    metrics::GlyphMetrics,
    outline::{DrawSettings, OutlinePen},
};
use tiny_skia::{Color, ColorU8, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

use crate::{
    config::{Count, Provider},
    plugin::{Image, ImageKind},
    state::{Alert, Attention, Face, PluginFace, PluginNote, Shown, Trouble},
};

/// BareDeck's one font: its own text, and the text of plugins' SVG images.
const INTER: &[u8] = include_bytes!("../assets/Inter-Bold.ttf");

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

    pub fn jpeg(&self, face: &Face, phase: Phase) -> Result<Vec<u8>> {
        let rgba = ImageBuffer::from_raw(SIZE, SIZE, self.draw(face, phase, 1)?.take())
            .ok_or_else(|| anyhow!("invalid tile dimensions"))?;
        Ok(convert_image(Kind::Mk2, DynamicImage::ImageRgba8(rgba))?)
    }

    pub fn png(&self, face: &Face, phase: Phase, path: &Path) -> Result<()> {
        image::save_buffer(
            path,
            self.draw(face, phase, 1)?.data(),
            SIZE,
            SIZE,
            image::ColorType::Rgba8,
        )?;
        Ok(())
    }

    /// Draw the key directly at `72 * scale` pixels per side and encode it as PNG.
    pub fn png_bytes(&self, face: &Face, phase: Phase, scale: u32) -> Result<Vec<u8>> {
        let tile = self.draw(face, phase, scale)?;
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
            Face::Empty => tile.fill(color(BLACK)),
            Face::Offline => {
                self.panel(&mut tile, RED, Flash::Steady);
                self.text(&mut tile, "T3", 25.0, (36, 37), 62.0, TEXT);
                self.text(&mut tile, "OFFLINE", 11.0, (36, 59), 62.0, RED);
            }
            Face::Control(control) => self.control(&mut tile, control),
            Face::ControlResult(label) => self.control_result(&mut tile, label),
            Face::ControlReview(review) => self.control_review(&mut tile, review),
            Face::Plugin(PluginFace {
                shown: Some(shown), ..
            }) => self.plugin(&mut tile, shown, phase.flash(face)),
            Face::Plugin(plugin) => {
                let (note, accent) = match plugin.note {
                    PluginNote::Finding | PluginNote::Running => ("PLUGIN", MUTED),
                    PluginNote::Starting => ("STARTING", MUTED),
                    PluginNote::NotInstalled => ("NOT INSTALLED", AMBER),
                    PluginNote::CannotRun => ("CAN’T RUN", RED),
                    PluginNote::NotRunning => ("NOT RUNNING", MUTED),
                };
                self.panel(&mut tile, accent, Flash::Steady);
                self.title(&mut tile, &plugin.name, 28);
                self.text(&mut tile, note, 9.0, (36, 62), 64.0, accent);
            }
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
            Face::WeeklyTrouble(provider, trouble) => {
                let (text, accent) = match trouble {
                    Trouble::SignedOut => ("SIGNED OUT", AMBER),
                    Trouble::Error => ("ERROR", RED),
                    Trouble::Down => ("DOWN", RED),
                    Trouble::NoAccess => ("NO ACCESS", AMBER),
                };
                self.panel(&mut tile, accent, Flash::Steady);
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
                self.panel(&mut tile, accent, Flash::Steady);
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
        Ok(tile)
    }

    /// What a running plugin shows: its image filling the key, its title
    /// over it, or an alert in their place while one is shown. A key the
    /// plugin asked to blink (`setAttention`) shows on the blink the image
    /// the plugin gave for it, its title over it as on the face; without
    /// one, or when it can't be drawn, it flashes amber as T3 Code's waiting
    /// keys do, its title alone on the flash.
    fn plugin(&self, tile: &mut Pixmap, shown: &Shown, flash: Flash) {
        match shown.alert {
            Some(Alert::Ok) => {
                self.panel(tile, MINT, Flash::Flashing);
                self.text(tile, "OK", 30.0, (36, 47), 60.0, MINT);
                return;
            }
            Some(Alert::Warning) => {
                self.panel(tile, AMBER, Flash::Flashing);
                self.text(tile, "!", 44.0, (36, 52), 60.0, AMBER);
                return;
            }
            None => {}
        }
        let image = match &shown.image {
            _ if flash == Flash::Flashing => {
                let drawn = shown.flash.as_ref().is_some_and(|image| {
                    tile.fill(color(BLACK));
                    self.image(tile, image)
                });
                if !drawn {
                    self.panel(tile, AMBER, flash);
                }
                drawn
            }
            Some(image) => {
                tile.fill(color(BLACK));
                let drawn = self.image(tile, image);
                if !drawn {
                    self.text(tile, "UNSUPPORTED", 9.0, (36, 32), 64.0, MUTED);
                    self.text(tile, "IMAGE", 9.0, (36, 44), 64.0, MUTED);
                }
                drawn
            }
            None => {
                tile.fill(color(BLACK));
                false
            }
        };
        let Some(title) = &shown.title else {
            return;
        };
        // Up to three lines: at the bottom over an image, centred without.
        let lines: Vec<&str> = title.lines().take(3).collect();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "there are at most three lines"
        )]
        let height = 14 * lines.len() as i32;
        let first = if image {
            66 - height + 14
        } else {
            36 - height / 2 + 11
        };
        for (line, row) in lines.iter().zip(0_i32..) {
            let baseline = first + 14 * row;
            if image {
                // A dark edge keeps the title readable on any image.
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    self.text(tile, line, 12.0, (36 + dx, baseline + dy), 64.0, BLACK);
                }
            }
            self.text(tile, line, 12.0, (36, baseline), 64.0, TEXT);
        }
    }

    /// Draws a plugin's image over the whole key. False when it can't be
    /// drawn.
    fn image(&self, tile: &mut Pixmap, image: &Image) -> bool {
        match image.kind() {
            ImageKind::Raster => raster(tile, image.bytes()),
            ImageKind::Svg(drawn) => svg(tile, drawn),
            ImageKind::Unreadable(_) => false,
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

/// Draws a PNG or JPEG over the whole key. False when it can't be read.
/// Images over 1024 pixels a side are refused, so decoding never holds up the
/// deck's loop.
fn raster(tile: &mut Pixmap, bytes: &[u8]) -> bool {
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
    let decoded = decoded.to_rgba8();
    let (width, height) = decoded.dimensions();
    if width >= side && height >= side && width.is_multiple_of(side) && height.is_multiple_of(side)
    {
        blocks(tile, &decoded);
        return true;
    }
    let rgba = image::imageops::resize(&decoded, side, side, image::imageops::FilterType::Triangle);
    for (pixel, source) in tile.pixels_mut().iter_mut().zip(rgba.pixels()) {
        let [red, green, blue, alpha] = source.0;
        // Over the key's black background.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a byte scaled by alpha over 255 rounds to at most 255"
        )]
        let over = |channel: u8| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
        *pixel = ColorU8::from_rgba(over(red), over(green), over(blue), 255).premultiply();
    }
    true
}

/// Puts a raster image whose sides are whole multiples of the key's over the
/// key's black, each block of its pixels averaged, as an SVG is (`svg`): a
/// 216-pixel image made for the window's preview stays sharp on a 72-pixel
/// key, where a resampling filter would blur each block into its
/// neighbours. An image already the key's size is copied as it is.
fn blocks(tile: &mut Pixmap, rgba: &image::RgbaImage) {
    let side = tile.width();
    let (across, down) = (rgba.width() / side, rgba.height() / side);
    // Each colour is put over black (times its alpha) before it is summed,
    // so the mean is that of the block as drawn; 255 undoes the alpha.
    let count = across * down * 255;
    for (y, line) in (0..side).zip(tile.pixels_mut().chunks_mut(side as usize)) {
        for (x, pixel) in (0..side).zip(line.iter_mut()) {
            let mut sum = [0_u32; 3];
            for row in y * down..(y + 1) * down {
                for column in x * across..(x + 1) * across {
                    let [red, green, blue, alpha] = rgba.get_pixel(column, row).0;
                    for (total, channel) in sum.iter_mut().zip([red, green, blue]) {
                        *total += u32::from(channel) * u32::from(alpha);
                    }
                }
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "an average of bytes is at most 255"
            )]
            let [red, green, blue] = sum.map(|total| ((total + count / 2) / count) as u8);
            *pixel = ColorU8::from_rgba(red, green, blue, 255).premultiply();
        }
    }
}

/// The window's preview draws each key pixel as a 3×3 block: 216 pixels,
/// shown at 108 points, one image pixel per screen pixel on a Retina display.
pub const PREVIEW_SCALE: u32 = 3;

/// The side an SVG is drawn at: the window's preview. A key averages each
/// square of its pixels, so an SVG is drawn only once.
const SVG_SIDE: u32 = SIZE * PREVIEW_SCALE;

/// Draws a plugin's SVG image once, scaled to fit and centred, into
/// premultiplied RGBA pixels `SVG_SIDE` a side. Parsing and drawing take as
/// long as the SVG is complex, so this runs only off the deck's loop, through
/// `Image::parse`; drawing a key then only copies pixels.
pub fn draw_svg(bytes: &[u8]) -> Result<Arc<[u8]>, String> {
    // A panic in the parser or renderer refuses this image, not the next
    // ones: the key's image queue waits for each to finish.
    std::panic::catch_unwind(|| {
        let tree = parse_svg(bytes)?;
        let mut target = resvg::tiny_skia::Pixmap::new(SVG_SIDE, SVG_SIDE)
            .ok_or("its SVG could not be drawn")?;
        let side = SVG_SIDE as f32;
        let size = tree.size();
        let scale = (side / size.width()).min(side / size.height());
        let x = (side - size.width() * scale) / 2.0;
        let y = (side - size.height() * scale) / 2.0;
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, x, y),
            &mut target.as_mut(),
        );
        Ok(target.take().into())
    })
    .unwrap_or_else(|_| Err("its SVG could not be drawn".to_owned()))
}

/// Parses a plugin's SVG image. Its text is set in BareDeck's Inter whatever
/// font it names. Nothing outside the image is read: its `<image>` elements
/// are dropped, so no file, and no image nested in it, is ever loaded. Text
/// that does not start like XML is refused before the fonts are loaded.
fn parse_svg(bytes: &[u8]) -> Result<usvg::Tree, String> {
    let text = std::str::from_utf8(bytes)
        .ok()
        // Editors on Windows often start a file with a byte order mark.
        .map(|text| text.trim_start_matches('\u{feff}'))
        .filter(|text| text.trim_start().starts_with('<'))
        .ok_or("it is not a PNG, JPEG or SVG")?;
    let options = usvg::Options {
        font_family: "Inter".to_owned(),
        fontdb: Arc::clone(svg_fonts()),
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    usvg::Tree::from_str(text, &options).map_err(|error| format!("its SVG is invalid: {error}"))
}

/// The fonts SVG text is drawn with: the embedded Inter, for every family.
/// Made on the first SVG; system fonts are never loaded.
fn svg_fonts() -> &'static Arc<fontdb::Database> {
    static FONTS: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    FONTS.get_or_init(|| {
        let mut fonts = fontdb::Database::new();
        fonts.load_font_source(fontdb::Source::Binary(Arc::new(INTER)));
        let family = fonts
            .faces()
            .next()
            .and_then(|face| face.families.first())
            .map_or_else(|| "Inter".to_owned(), |(name, _)| name.clone());
        fonts.set_serif_family(family.clone());
        fonts.set_sans_serif_family(family.clone());
        fonts.set_cursive_family(family.clone());
        fonts.set_fantasy_family(family.clone());
        fonts.set_monospace_family(family);
        Arc::new(fonts)
    })
}

/// Puts an SVG drawn by `draw_svg` over the key's black: as drawn for the
/// window's preview, each square of its pixels averaged for a smaller key.
/// Bounded work whatever the SVG was.
fn svg(tile: &mut Pixmap, drawn: &[u8]) -> bool {
    let side = tile.width();
    let source = SVG_SIDE as usize;
    if side == 0 || !SVG_SIDE.is_multiple_of(side) || drawn.len() != source * source * 4 {
        return false;
    }
    let count = (SVG_SIDE / side).pow(2);
    let step = (SVG_SIDE / side) as usize;
    let rows: Vec<&[u8]> = drawn.chunks_exact(source * 4).collect();
    for (y, line) in tile.pixels_mut().chunks_mut(side as usize).enumerate() {
        for (x, pixel) in line.iter_mut().enumerate() {
            let mut sum = [0_u32; 3];
            for row in rows.iter().skip(y * step).take(step) {
                for color in row.as_chunks::<4>().0.iter().skip(x * step).take(step) {
                    for (total, &channel) in sum.iter_mut().zip(color) {
                        *total += u32::from(channel);
                    }
                }
            }
            // Premultiplied over opaque black is the colour itself.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "an average of bytes is at most 255"
            )]
            let [red, green, blue] = sum.map(|total| ((total + count / 2) / count) as u8);
            *pixel = ColorU8::from_rgba(red, green, blue, 255).premultiply();
        }
    }
    true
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
    use anyhow::Context;

    use super::*;

    /// A running plugin's key showing `image` alone.
    fn shown(image: &[u8]) -> Shown {
        Shown {
            image: Some(Image::parse(image.to_vec())),
            title: None,
            alert: None,
            attention: false,
            flash: None,
        }
    }

    fn face(shown: Shown) -> Face {
        Face::Plugin(PluginFace {
            action: "com.example.net.clients".to_owned(),
            name: "Clients".to_owned(),
            note: PluginNote::Running,
            shown: Some(shown),
        })
    }

    fn pixel(tile: &Pixmap, x: u32, y: u32) -> Rgb {
        let pixel = tile.pixel(x, y).expect("inside the tile").demultiply();
        [pixel.red(), pixel.green(), pixel.blue()]
    }

    const WHITE: Rgb = [255, 255, 255];

    /// Red on the left half, blue on the right.
    const HALVES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">
        <rect width="5" height="10" fill="#f00"/><rect x="5" width="5" height="10" fill="#00f"/>
    </svg>"##;

    #[test]
    fn an_svg_fills_the_key_keeping_its_shape() -> Result<()> {
        let renderer = Renderer::new()?;
        let tile = renderer.draw(&face(shown(HALVES)), Phase::Normal, 1)?;
        assert_eq!(pixel(&tile, 1, 1), [255, 0, 0]);
        assert_eq!(pixel(&tile, 34, 70), [255, 0, 0]);
        assert_eq!(pixel(&tile, 37, 1), [0, 0, 255]);
        assert_eq!(pixel(&tile, 70, 70), [0, 0, 255]);
        // The window's larger preview draws it at its own size.
        let large = renderer.draw(&face(shown(HALVES)), Phase::Normal, PREVIEW_SCALE)?;
        assert_eq!(pixel(&large, 2, 213), [255, 0, 0]);
        assert_eq!(pixel(&large, 106, 2), [255, 0, 0]);
        assert_eq!(pixel(&large, 109, 2), [0, 0, 255]);
        assert_eq!(pixel(&large, 213, 213), [0, 0, 255]);

        // Twice as wide as high: as wide as the key, centred, black above
        // and below.
        let wide = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 10">
            <rect width="20" height="10" fill="#0f0"/></svg>"##;
        let tile = renderer.draw(&face(shown(wide)), Phase::Normal, 1)?;
        assert_eq!(pixel(&tile, 0, 36), [0, 255, 0]);
        assert_eq!(pixel(&tile, 71, 36), [0, 255, 0]);
        assert_eq!(pixel(&tile, 36, 10), BLACK);
        assert_eq!(pixel(&tile, 36, 62), BLACK);

        // A file saved with a byte order mark draws the same.
        let marked = [&b"\xef\xbb\xbf"[..], HALVES].concat();
        let tile = renderer.draw(&face(shown(&marked)), Phase::Normal, 1)?;
        assert_eq!(pixel(&tile, 1, 1), [255, 0, 0]);
        Ok(())
    }

    #[test]
    fn svg_text_is_drawn_in_the_embedded_font_whatever_font_it_names() -> Result<()> {
        let renderer = Renderer::new()?;
        // No system font is loaded, so only the embedded Inter can draw it.
        let text = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 72 72">
            <text x="36" y="60" font-family="Helvetica, sans-serif" font-size="60"
                  text-anchor="middle" fill="#fff">H</text></svg>"##;
        let tile = renderer.draw(&face(shown(text)), Phase::Normal, 1)?;
        let lit = |x: std::ops::Range<u32>, y: std::ops::Range<u32>| {
            x.flat_map(|x| y.clone().map(move |y| (x, y)))
                .filter(|(x, y)| pixel(&tile, *x, *y) == WHITE)
                .count()
        };
        // Both stems of the H and its bar are white; between the stems,
        // above the bar, nothing is.
        assert!(lit(0..33, 20..58) > 100, "no left stem");
        assert!(lit(39..72, 20..58) > 100, "no right stem");
        assert!(lit(30..42, 32..46) > 20, "no bar");
        assert_eq!(lit(30..42, 0..30), 0, "ink above the bar");
        Ok(())
    }

    #[test]
    fn an_svg_that_does_not_parse_shows_unsupported() -> Result<()> {
        let renderer = Renderer::new()?;
        let broken = br#"<svg xmlns="http://www.w3.org/2000/svg"><rect"#;
        assert!(
            Image::parse(broken.to_vec())
                .trouble()
                .is_some_and(|reason| reason.contains("SVG")),
            "the host has no reason to log"
        );
        let drawn = renderer.draw(&face(shown(broken)), Phase::Normal, 1)?;
        // The face every image BareDeck can't draw shows.
        let unsupported = renderer.draw(&face(shown(b"GIF89a")), Phase::Normal, 1)?;
        assert_eq!(drawn.data(), unsupported.data());
        assert!(
            drawn.pixels().iter().any(|pixel| pixel.red() > 100),
            "no UNSUPPORTED IMAGE text"
        );
        Ok(())
    }

    #[test]
    fn a_key_with_attention_flashes_amber_on_the_blink() -> Result<()> {
        let renderer = Renderer::new()?;
        let titled = || Shown {
            title: Some("Go".to_owned()),
            ..shown(HALVES)
        };
        let calm = face(titled());
        let calling = face(Shown {
            attention: true,
            ..titled()
        });
        assert!(!calm.blinks());
        assert!(calling.blinks());
        // Its normal face is unchanged; the other is the waiting keys' flash.
        let normal = renderer.draw(&calling, Phase::Normal, 1)?;
        assert_eq!(
            normal.data(),
            renderer.draw(&calm, Phase::Normal, 1)?.data()
        );
        let flash = renderer.draw(&calling, Phase::Alternate, 1)?;
        assert_eq!(pixel(&flash, 36, 3), AMBER);
        assert_eq!(pixel(&flash, 10, 60), tint(AMBER, 0.29));
        Ok(())
    }

    #[test]
    fn a_key_given_a_second_image_shows_it_on_the_blink() -> Result<()> {
        let renderer = Renderer::new()?;
        let green = png(1, 1, &[0, 255, 0, 255])?;
        let titled = |flash: Option<&[u8]>| Shown {
            title: Some("Go".to_owned()),
            attention: true,
            flash: flash.map(|bytes| Image::parse(bytes.to_vec())),
            ..shown(HALVES)
        };
        let calling = face(titled(Some(&green)));
        // The face is the plugin's own; the blink shows the second image,
        // the title over it.
        let calm = face(Shown {
            attention: false,
            flash: None,
            ..titled(None)
        });
        assert_eq!(
            renderer.draw(&calling, Phase::Normal, 1)?.data(),
            renderer.draw(&calm, Phase::Normal, 1)?.data()
        );
        let blink = renderer.draw(&calling, Phase::Alternate, 1)?;
        assert_eq!(pixel(&blink, 1, 1), [0, 255, 0]);
        assert_eq!(pixel(&blink, 70, 30), [0, 255, 0]);
        assert!(
            (24..48)
                .flat_map(|x| (50..70).map(move |y| (x, y)))
                .any(|(x, y)| pixel(&blink, x, y) == TEXT),
            "no title on the blink"
        );
        // One that can't be drawn leaves the amber flash.
        let amber = renderer.draw(&face(titled(None)), Phase::Alternate, 1)?;
        let broken = renderer.draw(&face(titled(Some(b"GIF89a"))), Phase::Alternate, 1)?;
        assert_eq!(broken.data(), amber.data());
        Ok(())
    }

    /// A PNG of `width` by `height` RGBA pixels.
    fn png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
        let mut png = Vec::new();
        image::ImageEncoder::write_image(
            image::codecs::png::PngEncoder::new(&mut png),
            rgba,
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )?;
        Ok(png)
    }

    /// An opaque picture `side` pixels a side whose every pixel differs
    /// from its neighbours, from `colour` at each pixel.
    fn picture(side: u32, colour: impl Fn(u32, u32) -> Rgb) -> Vec<u8> {
        (0..side)
            .flat_map(|y| (0..side).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let [red, green, blue] = colour(x, y);
                [red, green, blue, 255]
            })
            .collect()
    }

    /// The key's pixels, as opaque RGBA.
    fn drawn(tile: &Pixmap) -> Vec<u8> {
        tile.pixels()
            .iter()
            .flat_map(|pixel| {
                let pixel = pixel.demultiply();
                [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
            })
            .collect()
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "each channel is taken modulo 256"
    )]
    fn pattern(x: u32, y: u32) -> Rgb {
        [
            ((x * 7 + y * 3) % 256) as u8,
            ((y * 5 + 40) % 256) as u8,
            ((x ^ y) * 9 % 256) as u8,
        ]
    }

    #[test]
    fn a_png_three_times_the_keys_size_reduces_to_the_picture_it_was_made_from() -> Result<()> {
        let renderer = Renderer::new()?;
        let small = picture(SIZE, pattern);
        // Each pixel repeated into a 3×3 block.
        let side = SIZE * 3;
        let large = picture(side, |x, y| pattern(x / 3, y / 3));
        let tile = renderer.draw(&face(shown(&png(side, side, &large)?)), Phase::Normal, 1)?;
        assert_eq!(drawn(&tile), small);
        // The window's preview, at the image's own size, shows it as it is.
        let preview = renderer.draw(
            &face(shown(&png(side, side, &large)?)),
            Phase::Normal,
            PREVIEW_SCALE,
        )?;
        assert_eq!(drawn(&preview), large);
        Ok(())
    }

    #[test]
    fn a_png_three_times_the_keys_size_reduces_to_its_block_means() -> Result<()> {
        let renderer = Renderer::new()?;
        let side = SIZE * 3;
        let large = picture(side, pattern);
        // Each key pixel is the mean of its 3×3 block, to the nearest.
        let expected = picture(SIZE, |x, y| {
            let mut sum = [0_u32; 3];
            for (dx, dy) in (0..3).flat_map(|dx| (0..3).map(move |dy| (dx, dy))) {
                for (total, channel) in sum.iter_mut().zip(pattern(x * 3 + dx, y * 3 + dy)) {
                    *total += u32::from(channel);
                }
            }
            sum.map(|total| u8::try_from((total * 2 + 9) / 18).unwrap_or(u8::MAX))
        });
        let tile = renderer.draw(&face(shown(&png(side, side, &large)?)), Phase::Normal, 1)?;
        assert_eq!(drawn(&tile), expected);

        // An antialiased SVG, and the same drawing as a PNG, reduce alike.
        let circle = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10">
            <rect width="10" height="10" fill="#000"/><circle cx="5" cy="5" r="3.7" fill="#fc8"/>
        </svg>"##;
        let pixels = draw_svg(circle).map_err(|reason| anyhow!(reason))?;
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255),
            "the drawing is opaque, so its premultiplied pixels are its PNG's"
        );
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] != 0 && pixel[0] != 0xff),
            "the circle's edge is antialiased"
        );
        let from_svg = renderer.draw(&face(shown(circle)), Phase::Normal, 1)?;
        let from_png = renderer.draw(&face(shown(&png(side, side, &pixels)?)), Phase::Normal, 1)?;
        assert_eq!(drawn(&from_png), drawn(&from_svg));
        Ok(())
    }

    #[test]
    fn a_block_is_averaged_as_drawn_over_black_whatever_its_alpha() -> Result<()> {
        let renderer = Renderer::new()?;
        let side = SIZE * 3;
        // Every 3×3 block: one opaque white pixel, one half-transparent
        // orange one, and seven fully transparent red ones, which show black.
        let rgba: Vec<u8> = (0..side)
            .flat_map(|y| (0..side).map(move |x| (x % 3, y % 3)))
            .flat_map(|cell| match cell {
                (0, 0) => [255, 255, 255, 255],
                (1, 0) => [200, 100, 50, 128],
                _ => [255, 0, 0, 0],
            })
            .collect();
        let tile = renderer.draw(&face(shown(&png(side, side, &rgba)?)), Phase::Normal, 1)?;
        // Over black, then the mean of nine, to the nearest:
        // red (255·255 + 200·128) / (255·9) = 39.49 → 39,
        // green (255·255 + 100·128) / 2295 = 33.9 → 34,
        // blue (255·255 + 50·128) / 2295 = 31.1 → 31.
        assert_eq!(drawn(&tile), picture(SIZE, |_, _| [39, 34, 31]));
        Ok(())
    }

    #[test]
    fn each_side_is_averaged_by_its_own_multiple() -> Result<()> {
        let renderer = Renderer::new()?;
        // 144 across and 216 down: blocks two wide and three tall.
        let (width, height) = (SIZE * 2, SIZE * 3);
        let colour = |x: u32, y: u32| -> Rgb {
            [
                u8::try_from((x * 7 + y * 3) % 256).unwrap_or(0),
                u8::try_from((x * 2 + y * 11) % 256).unwrap_or(0),
                u8::try_from((x * 13) % 256).unwrap_or(0),
            ]
        };
        let rgba: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let [red, green, blue] = colour(x, y);
                [red, green, blue, 255]
            })
            .collect();
        let expected = picture(SIZE, |x, y| {
            let mut sum = [0_u32; 3];
            for (dx, dy) in (0..2).flat_map(|dx| (0..3).map(move |dy| (dx, dy))) {
                for (total, channel) in sum.iter_mut().zip(colour(x * 2 + dx, y * 3 + dy)) {
                    *total += u32::from(channel);
                }
            }
            sum.map(|total| u8::try_from((total * 2 + 6) / 12).unwrap_or(u8::MAX))
        });
        let tile = renderer.draw(&face(shown(&png(width, height, &rgba)?)), Phase::Normal, 1)?;
        assert_eq!(drawn(&tile), expected);
        Ok(())
    }

    #[test]
    fn a_png_the_keys_size_is_drawn_unchanged_and_an_odd_size_is_resized() -> Result<()> {
        let renderer = Renderer::new()?;
        let small = picture(SIZE, pattern);
        let tile = renderer.draw(&face(shown(&png(SIZE, SIZE, &small)?)), Phase::Normal, 1)?;
        assert_eq!(drawn(&tile), small);

        // 100 pixels is no multiple of 72: filtered down as before.
        let odd = picture(100, pattern);
        let tile = renderer.draw(&face(shown(&png(100, 100, &odd)?)), Phase::Normal, 1)?;
        let source = image::RgbaImage::from_raw(100, 100, odd).context("a 100-pixel image")?;
        let filtered =
            image::imageops::resize(&source, SIZE, SIZE, image::imageops::FilterType::Triangle);
        assert_eq!(drawn(&tile), filtered.into_raw());
        Ok(())
    }

    /// A control face: `icon` and `label`, with nothing else shown.
    fn control(icon: crate::controls::Icon, label: &str) -> crate::controls::ControlFace {
        crate::controls::ControlFace {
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

    /// The T3 Code control faces whose goldens `plugins/t3code` made: every
    /// control face's parts, the result flashes and the Send review. The
    /// plugin's `render.rs` tests hold the same list.
    fn t3code_control_goldens() -> Vec<(&'static str, Face)> {
        use crate::controls::{Badge, ControlFace, Cue, Icon, ReviewFace, ULTRATHINK_COLORS};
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

    /// The T3 Code faces whose goldens `plugins/t3code` keeps: each
    /// monitoring face and, for a blinking one, its blink frame as
    /// `<name>-blink.png`, then the control faces. The plugin's `render.rs`
    /// tests hold the same list.
    fn t3code_goldens() -> Vec<(&'static str, Face)> {
        use crate::state::Weekly;
        let weekly = |left, reset: Option<&str>, stale| {
            Some(Weekly {
                left,
                reset_date: reset.map(str::to_owned),
                stale,
            })
        };
        let urgent =
            |title: &str, state, waiting| Face::Urgent(Some((title.to_owned(), state, waiting)));
        vec![
            ("offline", Face::Offline),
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
            (
                "weekly-codex-72",
                Face::Weekly(Provider::Codex, weekly(72, Some("Dec 8"), false)),
            ),
            (
                "weekly-codex-30",
                Face::Weekly(Provider::Codex, weekly(30, Some("Jan 12"), false)),
            ),
            (
                "weekly-claude-10",
                Face::Weekly(Provider::ClaudeAgent, weekly(10, None, false)),
            ),
            (
                "weekly-codex-stale",
                Face::Weekly(Provider::Codex, weekly(55, Some("Dec 8"), true)),
            ),
            ("weekly-codex-none", Face::Weekly(Provider::Codex, None)),
            (
                "weekly-claude-none",
                Face::Weekly(Provider::ClaudeAgent, None),
            ),
            (
                "weekly-codex-signed-out",
                Face::WeeklyTrouble(Provider::Codex, Trouble::SignedOut),
            ),
            (
                "weekly-codex-error",
                Face::WeeklyTrouble(Provider::Codex, Trouble::Error),
            ),
            (
                "weekly-codex-down",
                Face::WeeklyTrouble(Provider::Codex, Trouble::Down),
            ),
            (
                "weekly-codex-no-access",
                Face::WeeklyTrouble(Provider::Codex, Trouble::NoAccess),
            ),
            (
                "weekly-claude-down",
                Face::WeeklyTrouble(Provider::ClaudeAgent, Trouble::Down),
            ),
        ]
        .into_iter()
        .chain(t3code_control_goldens())
        .collect()
    }

    /// The T3 Code plugin draws these faces with its own copy of this
    /// renderer, checked against the same goldens; this keeps the core's
    /// drawing from drifting from them until the core's T3 Code keys go.
    #[test]
    fn t3_code_faces_match_the_t3code_plugins_goldens() -> Result<()> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/t3code/tests/golden");
        let renderer = Renderer::new()?;
        let rgba = |png: &[u8]| -> Result<image::RgbaImage> {
            Ok(image::load_from_memory_with_format(png, image::ImageFormat::Png)?.to_rgba8())
        };
        let mut checked = std::collections::BTreeSet::new();
        for (name, face) in t3code_goldens() {
            let mut frames = vec![(name.to_owned(), Phase::Normal)];
            if face.blinks() {
                frames.push((format!("{name}-blink"), Phase::Alternate));
            }
            for (file, phase) in frames {
                let golden = std::fs::read(folder.join(format!("{file}.png")))
                    .with_context(|| format!("read the golden {file}.png"))?;
                let drawn = rgba(&renderer.png_bytes(&face, phase, PREVIEW_SCALE)?)?;
                assert!(drawn.as_raw() == rgba(&golden)?.as_raw(), "{file} differs");
                checked.insert(format!("{file}.png"));
            }
        }
        let present: std::collections::BTreeSet<String> = std::fs::read_dir(&folder)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?;
        assert_eq!(present, checked);
        Ok(())
    }
}
