//! What each key shows, as an SVG image: a panel in the other first-party
//! keys' design (plugins/unifi/src/face.rs) with a green bar along its top,
//! headed by the figure's name, over the figure and a meter of it. BareDeck
//! draws the text in its embedded Inter Bold, which has every character
//! used here.

use std::{collections::BTreeSet, ffi::OsStr, path::Path};

use crate::{
    sample::{Memory, Pressure},
    volume::{Location, Volume},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ram {
    Gb,
    Percent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    System,
    Storage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Drives {
    All,
    Local,
    Network,
    Startup,
    One(String),
    Selected(BTreeSet<String>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StoragePress {
    #[default]
    NextVolume,
    CycleViews,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageControls {
    pub press: StoragePress,
    pub rotate: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverviewPress {
    #[default]
    SwitchViews,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Cpu,
    Memory(Ram),
    Storage(Drives, StorageControls),
    Overview(Ram, View, Drives, OverviewPress),
}

/// One figure, as last read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Reading<T> {
    /// Not read yet: CPU use needs a second reading to compare with.
    #[default]
    Waiting,
    Read(T),
    /// macOS did not give it.
    Unavailable,
}

/// The latest figures.
#[derive(Debug, Default, PartialEq)]
pub struct Readings {
    /// Percent busy.
    pub cpu: Reading<f64>,
    pub memory: Reading<Memory>,
    pub pressure: Reading<Pressure>,
    pub swap_used: Reading<u64>,
    pub volumes: Reading<Vec<Volume>>,
}

/// The accent: the top bar and the figure's name.
const ACCENT: &str = "#30D158";
/// The T3 Code keys' colours: TEXT, MUTED, AMBER and RED there.
const TEXT: &str = "#F6F8FC";
const MUTED: &str = "#9BABC1";
const AMBER: &str = "#FFC260";
const RED: &str = "#FF8189";
/// A meter's empty track.
const TRACK: &str = "#1E2B24";

/// The key's black, then the panel: the accent at a tenth, as the other
/// keys tint theirs, with the accent's bar along its top. The view box is
/// twice the key's 72 pixels.
const HEAD: &str = concat!(
    r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">"##,
    r##"<defs><clipPath id="panel"><rect x="4" y="4" width="136" height="136" rx="10"/></clipPath></defs>"##,
    r##"<rect width="144" height="144" fill="#080C13"/>"##,
    r##"<g clip-path="url(#panel)"><rect x="4" y="4" width="136" height="136" fill="#051509"/>"##,
    r##"<rect x="4" y="4" width="136" height="4" fill="#30D158"/></g>"##,
    r##"<g font-family="Inter" font-weight="700" text-anchor="middle">"##,
);

/// The widest a line may be: the panel less a margin either side.
const WIDTH: f32 = 124.0;
/// Six pixels on the physical key.
const MIN_FONT: f32 = 12.0;
/// The meters' left edge and length.
const METER_X: f64 = 16.0;
const METER_LENGTH: f64 = 112.0;
const GIB: f64 = 1_073_741_824.0;

pub fn face(kind: &Kind, readings: &Readings, page: usize) -> String {
    let mut svg = HEAD.to_owned();
    match kind {
        Kind::Cpu => {
            label(&mut svg, "CPU", ACCENT, 31.0);
            svg.push_str(&percent(readings.cpu, 56.0).svg(92.0));
            below(&mut svg, readings.cpu, cpu_colour(readings.cpu));
        }
        Kind::Memory(ram) => {
            let colour = ram_label(&mut svg, "MEMORY", readings.pressure, 31.0);
            match (ram, readings.memory) {
                (Ram::Gb, Reading::Read(memory)) => {
                    let used = gigabytes(memory.used as f64 / GIB);
                    svg.push_str(&amount(&used, " GB", 46.0).svg(78.0));
                    let total = format!("of {:.0} GB", memory.total as f64 / GIB);
                    svg.push_str(&Line::new(vec![Span::new(&total, 1.0, MUTED)], 16.0).svg(100.0));
                }
                _ => svg.push_str(&percent(readings.memory.map(Memory::percent), 56.0).svg(92.0)),
            }
            below(&mut svg, readings.memory.map(Memory::percent), colour);
        }
        Kind::Overview(ram, View::System, ..) => overview(&mut svg, *ram, readings),
        Kind::Storage(drives, _) | Kind::Overview(_, View::Storage, drives, _) => {
            storage(&mut svg, drives, readings, page)
        }
    }
    svg.push_str("</g></svg>");
    svg
}

fn label(svg: &mut String, name: &str, colour: &'static str, baseline: f64) {
    svg.push_str(&Line::new(vec![Span::new(name, 1.0, colour)], 18.0).svg(baseline));
}

/// Pressure is independent of how full RAM is. Keep the warning beside
/// the name so it is visible even with a short or missing meter.
fn ram_label(
    svg: &mut String,
    name: &str,
    pressure: Reading<Pressure>,
    baseline: f64,
) -> &'static str {
    let (cue, colour) = match pressure {
        Reading::Read(Pressure::Normal) => ("", ACCENT),
        Reading::Read(Pressure::Warning) => (" !", AMBER),
        Reading::Read(Pressure::Critical) => (" !!", RED),
        Reading::Waiting | Reading::Unavailable => ("", MUTED),
    };
    label(svg, &format!("{name}{cue}"), colour, baseline);
    colour
}

fn cpu_colour(reading: Reading<f64>) -> &'static str {
    match reading {
        Reading::Read(busy) if busy >= 90.0 => RED,
        Reading::Read(busy) if busy >= 75.0 => AMBER,
        _ => ACCENT,
    }
}

fn amount(value: &str, unit: &str, size: f32) -> Line {
    Line::new(
        vec![Span::new(value, 1.0, TEXT), Span::new(unit, 0.6, MUTED)],
        size,
    )
}

fn dashes(size: f32) -> Line {
    Line::new(vec![Span::new("--", 1.0, MUTED)], size)
}

fn percent(reading: Reading<f64>, size: f32) -> Line {
    match reading {
        Reading::Read(value) => amount(&format!("{:.0}", value.clamp(0.0, 100.0)), "%", size),
        Reading::Waiting | Reading::Unavailable => dashes(size),
    }
}

fn overview(svg: &mut String, ram: Ram, readings: &Readings) {
    label(svg, "CPU", ACCENT, 26.0);
    svg.push_str(&percent(readings.cpu, 32.0).svg(54.0));
    meter(svg, readings.cpu, cpu_colour(readings.cpu), 60.0, 8.0);

    let colour = ram_label(svg, "RAM", readings.pressure, 88.0);
    let share = readings.memory.map(Memory::percent);
    let line = match (ram, readings.memory) {
        (Ram::Gb, Reading::Read(memory)) => {
            let value = format!(
                "{:.0}/{:.0}",
                memory.used as f64 / GIB,
                memory.total as f64 / GIB
            );
            amount(&value, " GB", 30.0)
        }
        _ => percent(share, 32.0),
    };
    svg.push_str(&line.svg(116.0));
    meter(svg, share, colour, 122.0, 8.0);
}

impl Drives {
    fn includes(&self, volume: &Volume) -> bool {
        match self {
            Self::All => true,
            Self::Local => volume.location != Location::Network,
            Self::Network => volume.location == Location::Network,
            Self::Startup => volume.location == Location::Startup,
            Self::One(name) => named(volume, |id| name == id),
            Self::Selected(names) => named(volume, |id| names.contains(id)),
        }
    }

    fn pages<'a>(&'a self, readings: &'a Readings) -> (impl Iterator<Item = &'a Volume>, usize) {
        let volumes = match &readings.volumes {
            Reading::Read(volumes) => volumes.as_slice(),
            _ => &[],
        };
        let selected = volumes.iter().filter(|v| self.includes(v));
        let count = selected.clone().count();
        (selected, count)
    }

    pub fn next_page(&self, readings: &Readings, page: usize) -> usize {
        let (_, count) = self.pages(readings);
        (page + 1) % count.max(1)
    }
}

// Only compare names from the inventory. Never resolve a path supplied by a key.
fn named(volume: &Volume, matches: impl Fn(&str) -> bool) -> bool {
    (volume.location == Location::Startup && matches("/"))
        || volume.mount.to_str().is_some_and(&matches)
        || (volume.mount.parent() == Some(Path::new("/Volumes"))
            && volume
                .mount
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(matches))
}

fn storage(svg: &mut String, drives: &Drives, readings: &Readings, page: usize) {
    let (mut selected, count) = drives.pages(readings);
    if *drives == Drives::Startup {
        let free = selected.next().and_then(|v| v.free);
        startup(
            svg,
            readings,
            free.map_or(Reading::Unavailable, Reading::Read),
        );
        return;
    }
    // One volume per page, at the sizes of the other faces. Five rows on
    // one key drew text at 9 pixels and names as small as 6.
    let pages = count.max(1);
    let page = page % pages;
    // Keep the heading at the label size: "LOCAL FREE" or "LOCAL 10/10"
    // would shrink it. From ten pages, only the page number is shown.
    let mut heading = match drives {
        Drives::Local => "LOCAL",
        Drives::Network => "NET",
        _ => "FREE",
    }
    .to_owned();
    if pages > 1 {
        heading.push_str(&format!(" {}", page + 1));
        if pages < 10 {
            heading.push_str(&format!("/{pages}"));
        }
    }
    if count == 0 || (matches!(drives, Drives::One(_)) && count != 1) {
        label(svg, &heading, ACCENT, 52.0);
        let message = if matches!(readings.volumes, Reading::Read(_))
            && !matches!(drives, Drives::One(_) | Drives::Selected(_))
        {
            "No drives"
        } else {
            "unavailable"
        };
        label(svg, message, MUTED, 88.0);
        return;
    }

    label(svg, &heading, ACCENT, 35.0);
    let mut used = BTreeSet::new();
    // Name the preceding pages too, so two shares never get the same
    // abbreviation even if they are not on screen together.
    for (i, volume) in selected.take(page + 1).enumerate() {
        // Short enough to stay at least 10 pixels tall across the key.
        let name = volume_label(volume, &mut used, WIDTH / 20.0);
        if i < page {
            continue;
        }
        let colour = if volume.location == Location::Network {
            "#9ED5FF"
        } else {
            TEXT
        };
        let (value, unit) = space(volume.free);
        svg.push_str(&Line::new(vec![Span::new(&name, 1.0, colour)], 28.0).svg(72.0));
        svg.push_str(&amount(&value, unit, 38.0).svg(116.0));
    }
}

/// Short, XML-safe names in the key's font. Resolve collisions after
/// shortening, including case differences and already-numbered names.
fn volume_label(volume: &Volume, used: &mut BTreeSet<String>, ems: f32) -> String {
    let mut name = String::new();
    let mut remaining = ems;
    if volume.location != Location::Startup
        && let Some(base) = volume.mount.file_name()
    {
        for ch in base
            .to_string_lossy()
            .chars()
            .filter(char::is_ascii_alphanumeric)
        {
            if advance(ch) > remaining {
                break;
            }
            remaining -= advance(ch);
            name.push(ch);
        }
    }
    if name.is_empty() {
        name.push_str(match volume.location {
            Location::Startup => "Mac",
            Location::Local => "Disk",
            Location::Network => "Net",
        });
    }
    let mut candidate = name.clone();
    let mut n = 1;
    while !used.insert(candidate.to_ascii_lowercase()) {
        n += 1;
        let suffix = n.to_string();
        let needed = suffix.chars().map(advance).sum::<f32>();
        while needed > remaining
            && let Some(ch) = name.pop()
        {
            remaining += advance(ch);
        }
        candidate = format!("{name}{suffix}");
    }
    candidate
}

/// Decimal units. Keep the number to three characters so the amount stays
/// at full size, even for a multi-petabyte share.
fn space(free: Option<u64>) -> (String, &'static str) {
    let Some(bytes) = free else {
        return ("--".into(), "");
    };
    let mut value = bytes as f64;
    for unit in [" B", " KB", " MB", " GB", " TB", " PB", " EB"] {
        if value < 999.5 {
            let value = if unit != " B" && value < 9.95 {
                format!("{value:.1}")
            } else {
                format!("{value:.0}")
            };
            return (value, unit);
        }
        value /= 1000.0;
    }
    ("--".into(), "")
}

fn startup(svg: &mut String, readings: &Readings, disk_free: Reading<u64>) {
    // macOS reports swap in binary units, disk capacity in decimal units.
    for (name, reading, unit, baseline) in [
        ("SWAP USED", readings.swap_used, 1024_u64, 31.0),
        ("DISK FREE", disk_free, 1000, 96.0),
    ] {
        label(svg, name, ACCENT, baseline);
        let line = match reading {
            Reading::Read(bytes) if bytes > 0 && bytes < unit.pow(3) => {
                let mb = bytes.div_ceil(unit.pow(2));
                amount(&format!("{mb}"), " MB", 34.0)
            }
            Reading::Read(bytes) => {
                let gb = bytes as f64 / unit.pow(3) as f64;
                if gb >= unit as f64 {
                    amount(&format!("{:.1}", gb / unit as f64), " TB", 34.0)
                } else {
                    amount(&gigabytes(gb), " GB", 34.0)
                }
            }
            Reading::Waiting | Reading::Unavailable => dashes(34.0),
        };
        svg.push_str(&line.svg(baseline + 32.0));
    }
}

fn below(svg: &mut String, reading: Reading<f64>, colour: &str) {
    if reading == Reading::Unavailable {
        let line = Line::new(vec![Span::new("unavailable", 1.0, MUTED)], 17.0);
        svg.push_str(&line.svg(122.0));
    } else {
        meter(svg, reading, colour, 110.0, 12.0);
    }
}

fn meter(svg: &mut String, reading: Reading<f64>, colour: &str, top: f64, height: f64) {
    track(svg, top, height);
    let Reading::Read(percent) = reading else {
        return;
    };
    let percent = percent.clamp(0.0, 100.0);
    if percent == 0.0 {
        return;
    }
    let length = METER_LENGTH * percent / 100.0;
    svg.push_str(&format!(
        r#"<rect x="{METER_X}" y="{top}" width="{length:.1}" height="{height}" rx="{:.1}" fill="{colour}"/>"#,
        height / 2.0
    ));
}

/// A meter's empty track.
fn track(svg: &mut String, top: f64, height: f64) {
    svg.push_str(&format!(
        r#"<rect x="{METER_X}" y="{top}" width="{METER_LENGTH}" height="{height}" rx="{:.1}" fill="{TRACK}"/>"#,
        height / 2.0
    ));
}

/// To a tenth below 100, whole from there, so 99.96 reads as 100.
fn gigabytes(gigabytes: f64) -> String {
    if gigabytes < 99.95 {
        format!("{gigabytes:.1}")
    } else {
        format!("{gigabytes:.0}")
    }
}

impl<T> Reading<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Reading<U> {
        match self {
            Self::Waiting => Reading::Waiting,
            Self::Read(value) => Reading::Read(f(value)),
            Self::Unavailable => Reading::Unavailable,
        }
    }
}

/// One line of text, centred: its spans, on one baseline.
struct Line {
    spans: Vec<Span>,
    /// The font size, before it shrinks to fit the panel.
    size: f32,
}

/// A run of a line's text, in its own colour, at `scale` times the line's
/// size.
struct Span {
    text: String,
    scale: f32,
    colour: &'static str,
}

impl Span {
    fn new(text: &str, scale: f32, colour: &'static str) -> Self {
        Self {
            text: text.to_owned(),
            scale,
            colour,
        }
    }
}

impl Line {
    fn new(spans: Vec<Span>, size: f32) -> Self {
        Self { spans, size }
    }

    /// The line centred on `baseline`, at its size or smaller so it fits in
    /// `WIDTH`.
    fn svg(&self, baseline: f64) -> String {
        self.at(72.0, baseline, WIDTH, "middle")
    }

    fn at(&self, x: f64, baseline: f64, width: f32, anchor: &str) -> String {
        let ems: f32 = self
            .spans
            .iter()
            .map(|span| span.text.chars().map(advance).sum::<f32>() * span.scale)
            .sum();
        let size = if ems * self.size > width {
            width / ems
        } else {
            self.size
        };
        let mut svg = format!(r#"<text x="{x}" y="{baseline:.1}" text-anchor="{anchor}">"#);
        for span in &self.spans {
            svg.push_str(&format!(
                r#"<tspan font-size="{:.1}" fill="{}">{}</tspan>"#,
                (size * span.scale).max(MIN_FONT),
                span.colour,
                span.text
            ));
        }
        svg.push_str("</text>");
        svg
    }
}

/// A character's width in Inter Bold, in ems, rounded up and grouped: a
/// little wide, so text never runs off the key.
fn advance(ch: char) -> f32 {
    match ch {
        ' ' => 0.24,
        '.' => 0.3,
        '!' => 0.34,
        '/' => 0.44,
        '-' => 0.47,
        'M' | 'W' => 1.05,
        'm' | 'w' => 0.98,
        'i' | 'l' | 't' | 'r' | 'f' => 0.45,
        '0'..='9' => 0.68,
        'a'..='z' => 0.64,
        'B' | 'E' | 'P' | 'S' | 'Y' | 'T' => 0.7,
        'A'..='Z' => 0.8,
        _ => 1.05,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn system(ram: Ram) -> Kind {
        Kind::Overview(ram, View::System, Drives::All, OverviewPress::SwitchViews)
    }

    fn storage(drives: Drives) -> Kind {
        Kind::Storage(drives, StorageControls::default())
    }

    fn face(kind: Kind, readings: &Readings) -> String {
        super::face(&kind, readings, 0)
    }

    fn startup(free: u64) -> Reading<Vec<Volume>> {
        Reading::Read(vec![Volume {
            location: Location::Startup,
            mount: "/System/Volumes/Data".into(),
            free: Some(free),
        }])
    }

    /// One text of a face, as BareDeck lays it out.
    struct Shown {
        text: String,
        /// Where its glyphs are drawn.
        bounds: usvg::Rect,
        /// Its smallest font size, in the view box's units: twice the key's
        /// pixels.
        size: f32,
    }

    /// Each text of `svg`, parsed and laid out as BareDeck does
    /// (src/render.rs): in its embedded Inter.
    fn texts(svg: &str) -> Vec<Shown> {
        fn walk(group: &usvg::Group, found: &mut Vec<Shown>) {
            for node in group.children() {
                match node {
                    usvg::Node::Group(group) => walk(group, found),
                    usvg::Node::Text(text) => found.push(Shown {
                        text: text.chunks().iter().map(usvg::TextChunk::text).collect(),
                        bounds: text.abs_stroke_bounding_box(),
                        size: text
                            .chunks()
                            .iter()
                            .flat_map(usvg::TextChunk::spans)
                            .map(|span| span.font_size().get())
                            .fold(f32::INFINITY, f32::min),
                    }),
                    _ => {}
                }
            }
        }
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_font_data(include_bytes!("../../../assets/Inter-Bold.ttf").to_vec());
        fonts.set_sans_serif_family("Inter");
        let options = usvg::Options {
            font_family: "Inter".to_owned(),
            fontdb: std::sync::Arc::new(fonts),
            ..usvg::Options::default()
        };
        let tree =
            usvg::Tree::from_str(svg, &options).unwrap_or_else(|error| panic!("{error}: {svg}"));
        let mut found = Vec::new();
        walk(tree.root(), &mut found);
        found
    }

    /// The face's text, as read from the top.
    pub fn read(svg: &str) -> String {
        texts(svg)
            .into_iter()
            .map(|shown| shown.text)
            .collect::<Vec<_>>()
            .join(" ")
    }

    const GB: u64 = 1 << 30;

    fn readings(cpu: Reading<f64>, memory: Reading<Memory>) -> Readings {
        Readings {
            cpu,
            memory,
            ..Readings::default()
        }
    }

    fn memory(used: u64, total: u64) -> Reading<Memory> {
        Reading::Read(Memory { used, total })
    }

    #[test]
    fn pressure_changes_the_cue_and_colour_independently_of_ram_usage() {
        let mut readings = readings(Reading::Read(20.0), memory(72 * GB, 96 * GB));
        for (pressure, cue, colour) in [
            (Reading::Read(Pressure::Normal), "", ACCENT),
            (Reading::Read(Pressure::Warning), " !", AMBER),
            (Reading::Read(Pressure::Critical), " !!", RED),
            (Reading::Unavailable, "", MUTED),
        ] {
            readings.pressure = pressure;
            for (kind, expected) in [
                (system(Ram::Gb), format!("CPU 20% RAM{cue} 72/96 GB")),
                (Kind::Memory(Ram::Percent), format!("MEMORY{cue} 75%")),
            ] {
                let svg = face(kind, &readings);
                assert_eq!(read(&svg), expected);
                // The RAM fill still occupies three quarters of the track.
                let doc = usvg::roxmltree::Document::parse(&svg).unwrap();
                assert!(
                    doc.descendants().any(|node| node.has_tag_name("rect")
                        && node.attribute("fill") == Some(colour)
                        && node.attribute("width") == Some("84.0")),
                    "{svg}"
                );
            }
        }
    }

    #[test]
    fn each_action_shows_its_figures() {
        let readings = readings(Reading::Read(23.4), memory(GB * 47 / 2, 64 * GB));
        let face = |kind| read(&face(kind, &readings));
        assert_eq!(face(Kind::Cpu), "CPU 23%");
        assert_eq!(face(Kind::Memory(Ram::Gb)), "MEMORY 23.5 GB of 64 GB");
        assert_eq!(face(system(Ram::Gb)), "CPU 23% RAM 24/64 GB");
    }

    /// CPU use needs a second reading; memory doesn't wait for it.
    #[test]
    fn figures_not_read_yet_show_dashes() {
        let warming = readings(Reading::Waiting, memory(8 * GB, 16 * GB));
        assert_eq!(read(&face(Kind::Cpu, &warming)), "CPU --");
        assert_eq!(read(&face(system(Ram::Gb), &warming)), "CPU -- RAM 8/16 GB");
        assert_eq!(
            read(&face(Kind::Memory(Ram::Gb), &Readings::default())),
            "MEMORY --"
        );
    }

    #[test]
    fn figures_macos_did_not_give_say_so() {
        let broken = readings(Reading::Unavailable, Reading::Unavailable);
        assert_eq!(read(&face(Kind::Cpu, &broken)), "CPU -- unavailable");
        assert_eq!(
            read(&face(Kind::Memory(Ram::Gb), &broken)),
            "MEMORY -- unavailable"
        );
        assert_eq!(read(&face(system(Ram::Gb), &broken)), "CPU -- RAM --");
    }

    #[test]
    fn large_memory_reads_in_whole_gigabytes() {
        let shown = |used, total| {
            read(&face(
                Kind::Memory(Ram::Gb),
                &readings(Reading::Waiting, memory(used, total)),
            ))
        };
        assert_eq!(shown(GB * 2047 / 10, 256 * GB), "MEMORY 205 GB of 256 GB");
        // 99.96 rounds to 100 at a tenth, so it is shown whole.
        assert_eq!(shown(GB * 9996 / 100, 128 * GB), "MEMORY 100 GB of 128 GB");
        assert_eq!(shown(GB * 9994 / 100, 128 * GB), "MEMORY 99.9 GB of 128 GB");
    }

    #[test]
    fn five_volumes_take_turns_with_distinct_labels() {
        let volumes = [
            ("/System/Volumes/Data", Location::Startup, Some(0)),
            ("/Volumes/workbooks", Location::Local, Some(999_000_000_000)),
            (
                "/Volumes/WWWWWWWW & <>",
                Location::Network,
                Some(999_000_000_000),
            ),
            (
                "/Volumes/WWWWWWWW with a long suffix",
                Location::Network,
                Some(u64::MAX),
            ),
            ("/Volumes/🎛️<>&gy", Location::Network, None),
        ]
        .map(|(mount, location, free)| Volume {
            mount: mount.into(),
            location,
            free,
        });
        let readings = Readings {
            volumes: Reading::Read(volumes.into()),
            ..Default::default()
        };
        let mut names = BTreeSet::new();
        for (page, expected) in ["0 B", "999 GB", "999 GB", "18 EB", "--"]
            .into_iter()
            .enumerate()
        {
            let svg = super::face(&storage(Drives::All), &readings, page);
            let text = texts(&svg);
            let [heading, name, amount] = text.as_slice() else {
                panic!("{}", read(&svg));
            };
            assert_eq!(heading.text, format!("FREE {}/5", page + 1));
            if page == 1 {
                assert_eq!(name.text, "workbooks");
            }
            assert!(names.insert(name.text.to_lowercase()), "{}", name.text);
            assert_eq!(amount.text, expected);
            assert!(heading.bounds.bottom() < name.bounds.top());
            assert!(name.bounds.bottom() < amount.bounds.top());
            for item in [heading, name, amount] {
                assert!(item.size >= 18.0, "{} at size {}", item.text, item.size);
                assert!(
                    item.bounds.left() >= 10.0
                        && item.bounds.right() <= 134.0
                        && item.bounds.bottom() <= 134.0,
                    "{} at {:?}",
                    item.text,
                    item.bounds
                );
            }
        }
        // The pages repeat.
        assert_eq!(
            read(&super::face(&storage(Drives::All), &readings, 6)),
            "FREE 2/5 workbooks 999 GB"
        );
        let mut none = readings;
        none.volumes = Reading::Read(Vec::new());
        assert_eq!(
            read(&face(storage(Drives::Network), &none)),
            "NET No drives"
        );
    }

    /// Five mounts must not shrink the Storage key's text below the size
    /// of every other face's headings: 9 pixels on the physical key.
    #[test]
    fn many_volumes_keep_storage_text_as_large_as_other_faces() {
        let volumes = [
            (
                "/System/Volumes/Data",
                Location::Startup,
                Some(400_000_000_000),
            ),
            ("/Volumes/Archive", Location::Local, Some(1_800_000_000_000)),
            (
                "/Volumes/media",
                Location::Network,
                Some(12_000_000_000_000),
            ),
            (
                "/Volumes/backups",
                Location::Network,
                Some(3_100_000_000_000),
            ),
            (
                "/Volumes/projects",
                Location::Network,
                Some(640_000_000_000),
            ),
        ]
        .map(|(mount, location, free)| Volume {
            mount: mount.into(),
            location,
            free,
        });
        let readings = Readings {
            volumes: Reading::Read(volumes.into()),
            ..Default::default()
        };
        let legible = |drives: &Drives, readings: &Readings, page| {
            let svg = super::face(&storage(drives.clone()), readings, page);
            for Shown { text, bounds, size } in texts(&svg) {
                assert!(
                    size >= 18.0,
                    "{drives:?} page {page}: {text:?} at size {size}"
                );
                assert!(
                    bounds.left() >= 10.0 && bounds.right() <= 134.0,
                    "{drives:?} page {page}: {text:?} at {bounds:?}"
                );
            }
        };
        for drives in [Drives::All, Drives::Local, Drives::Network] {
            for page in 0..5 {
                legible(&drives, &readings, page);
            }
        }
        // Local headings with only the startup volume, and with ten pages.
        let alone = Readings {
            volumes: startup(400_000_000_000),
            ..Default::default()
        };
        legible(&Drives::Local, &alone, 0);
        let disks = Readings {
            volumes: Reading::Read(
                (0..10)
                    .map(|i| Volume {
                        location: Location::Local,
                        mount: format!("/Volumes/Disk{i}").into(),
                        free: Some(999_000_000_000),
                    })
                    .collect(),
            ),
            ..Default::default()
        };
        for page in 0..10 {
            legible(&Drives::Local, &disks, page);
        }
    }

    /// No text runs off the key or is too small to read, whatever the
    /// figures.
    #[test]
    fn every_face_fits_the_key() {
        let cases = [
            readings(Reading::Read(50.0), memory(1200 * GB, 1536 * GB)),
            Readings {
                pressure: Reading::Read(Pressure::Critical),
                swap_used: Reading::Read(1023 << 20),
                volumes: startup(15_500_000_000_000),
                ..readings(Reading::Read(100.0), memory(511 * GB + GB / 2, 512 * GB))
            },
            Readings {
                pressure: Reading::Read(Pressure::Warning),
                swap_used: Reading::Read(0),
                volumes: startup(91_000_000_000),
                ..readings(Reading::Read(23.0), memory(74 * GB, 96 * GB))
            },
            readings(Reading::Read(0.0), memory(GB / 10, 8 * GB)),
            readings(Reading::Read(99.6), memory(GB * 999 / 10, 192 * GB)),
            readings(Reading::Waiting, Reading::Waiting),
            readings(Reading::Unavailable, Reading::Unavailable),
        ];
        for readings in cases {
            for kind in [
                Kind::Cpu,
                Kind::Memory(Ram::Gb),
                Kind::Memory(Ram::Percent),
                system(Ram::Gb),
                system(Ram::Percent),
                Kind::Overview(
                    Ram::Gb,
                    View::Storage,
                    Drives::Startup,
                    OverviewPress::SwitchViews,
                ),
            ] {
                let svg = face(kind, &readings);
                for Shown { text, bounds, size } in texts(&svg) {
                    // Within the panel's margins, and at least 6 pixels on
                    // the key.
                    assert!(
                        bounds.left() >= 10.0
                            && bounds.right() <= 134.0
                            && bounds.top() >= 10.0
                            && bounds.bottom() <= 134.0,
                        "{text:?} at {bounds:?}"
                    );
                    assert!(size >= 12.0, "{text:?} at size {size}");
                }
            }
        }
    }
}
