//! What each key shows, as an SVG image: a panel in the other first-party
//! keys' design (plugins/unifi/src/face.rs) with a green bar along its top,
//! headed by the figure's name, over the figure and a meter of it. BareDeck
//! draws the text in its embedded Inter Bold, which has every character
//! used here.

use crate::sample::Memory;

/// What a key shows: the action it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// How busy the CPU is, all cores together.
    Cpu,
    /// Memory used out of the physical memory.
    Memory,
    /// CPU and memory, as percentages.
    Overview,
}

impl Kind {
    pub fn needs_cpu(self) -> bool {
        matches!(self, Self::Cpu | Self::Overview)
    }

    pub fn needs_memory(self) -> bool {
        matches!(self, Self::Memory | Self::Overview)
    }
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
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Readings {
    /// Percent busy.
    pub cpu: Reading<f64>,
    pub memory: Reading<Memory>,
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
/// The meters' left edge and length.
const METER_X: f64 = 16.0;
const METER_LENGTH: f64 = 112.0;
const GIB: f64 = 1_073_741_824.0;

/// The face of a `kind` key, given the latest figures.
pub fn face(kind: Kind, readings: &Readings) -> String {
    let mut svg = HEAD.to_owned();
    let label = match kind {
        Kind::Cpu => "CPU",
        Kind::Memory => "MEMORY",
        Kind::Overview => "SYSTEM",
    };
    svg.push_str(&Line::new(vec![Span::new(label, 1.0, ACCENT)], 18.0).svg(31.0));
    match kind {
        Kind::Cpu => cpu(&mut svg, readings.cpu),
        Kind::Memory => memory(&mut svg, readings.memory),
        Kind::Overview => overview(&mut svg, readings),
    }
    svg.push_str("</g></svg>");
    svg
}

/// The CPU's figure, then its meter, or what stands for them.
fn cpu(svg: &mut String, reading: Reading<f64>) {
    let line = match reading {
        Reading::Read(busy) => Line::new(
            vec![
                Span::new(&format!("{:.0}", busy.clamp(0.0, 100.0)), 1.0, TEXT),
                Span::new("%", 0.55, MUTED),
            ],
            56.0,
        ),
        Reading::Waiting | Reading::Unavailable => {
            Line::new(vec![Span::new("--", 1.0, MUTED)], 56.0)
        }
    };
    svg.push_str(&line.svg(92.0));
    below(svg, reading, 110.0, 12.0);
}

/// Memory used and the physical memory in GB, as Activity Monitor reads
/// them (GB of 2^30 bytes), then a meter of their share.
fn memory(svg: &mut String, reading: Reading<Memory>) {
    match reading {
        Reading::Read(memory) => {
            let used = Line::new(
                vec![
                    Span::new(&gigabytes(memory.used), 1.0, TEXT),
                    Span::new(" GB", 0.4, MUTED),
                ],
                46.0,
            );
            svg.push_str(&used.svg(78.0));
            let total = format!("of {:.0} GB", memory.total as f64 / GIB);
            svg.push_str(&Line::new(vec![Span::new(&total, 1.0, MUTED)], 16.0).svg(100.0));
        }
        Reading::Waiting | Reading::Unavailable => {
            svg.push_str(&Line::new(vec![Span::new("--", 1.0, MUTED)], 46.0).svg(88.0));
        }
    }
    below(svg, reading.map(Memory::percent), 110.0, 12.0);
}

/// CPU and memory as percentages, each over its own meter.
fn overview(svg: &mut String, readings: &Readings) {
    let rows = [
        ("CPU ", readings.cpu, 68.0),
        ("RAM ", readings.memory.map(Memory::percent), 114.0),
    ];
    for (name, reading, baseline) in rows {
        let figure = match reading {
            Reading::Read(percent) => vec![
                Span::new(&format!("{:.0}", percent.clamp(0.0, 100.0)), 1.0, TEXT),
                Span::new("%", 0.55, MUTED),
            ],
            Reading::Waiting | Reading::Unavailable => vec![Span::new("--", 1.0, MUTED)],
        };
        let mut spans = vec![Span::new(name, 0.55, MUTED)];
        spans.extend(figure);
        svg.push_str(&Line::new(spans, 34.0).svg(baseline));
        match reading {
            Reading::Read(percent) => meter(svg, percent, baseline + 6.0, 8.0),
            Reading::Waiting | Reading::Unavailable => track(svg, baseline + 6.0, 8.0),
        }
    }
}

/// Under a figure: its meter, an empty one while it is read, or why it
/// can't be.
fn below(svg: &mut String, reading: Reading<f64>, top: f64, height: f64) {
    match reading {
        Reading::Read(percent) => meter(svg, percent, top, height),
        Reading::Waiting => track(svg, top, height),
        Reading::Unavailable => {
            let line = Line::new(vec![Span::new("unavailable", 1.0, RED)], 17.0);
            svg.push_str(&line.svg(top + height));
        }
    }
}

/// A meter filled to `percent`, green, then amber from 75% and red from
/// 90%.
fn meter(svg: &mut String, percent: f64, top: f64, height: f64) {
    track(svg, top, height);
    let percent = percent.clamp(0.0, 100.0);
    let colour = if percent >= 90.0 {
        RED
    } else if percent >= 75.0 {
        AMBER
    } else {
        ACCENT
    };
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

/// Bytes in GB of 2^30 bytes: to a tenth below 100, whole from there, so
/// 99.96 reads as 100 and not 100.0.
fn gigabytes(bytes: u64) -> String {
    let gigabytes = bytes as f64 / GIB;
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
        let ems: f32 = self
            .spans
            .iter()
            .map(|span| span.text.chars().map(advance).sum::<f32>() * span.scale)
            .sum();
        let size = if ems * self.size > WIDTH {
            WIDTH / ems
        } else {
            self.size
        };
        let mut svg = format!(r#"<text x="72" y="{baseline:.1}">"#);
        for span in &self.spans {
            svg.push_str(&format!(
                r#"<tspan font-size="{:.1}" fill="{}">{}</tspan>"#,
                size * span.scale,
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
        '-' => 0.47,
        'M' => 1.05,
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
        Readings { cpu, memory }
    }

    fn memory(used: u64, total: u64) -> Reading<Memory> {
        Reading::Read(Memory { used, total })
    }

    #[test]
    fn each_action_shows_its_figures() {
        let readings = readings(Reading::Read(23.4), memory(GB * 47 / 2, 64 * GB));
        let face = |kind| read(&face(kind, &readings));
        assert_eq!(face(Kind::Cpu), "CPU 23%");
        assert_eq!(face(Kind::Memory), "MEMORY 23.5 GB of 64 GB");
        assert_eq!(face(Kind::Overview), "SYSTEM CPU 23% RAM 37%");
    }

    /// CPU use needs a second reading; memory doesn't wait for it.
    #[test]
    fn figures_not_read_yet_show_dashes() {
        let warming = readings(Reading::Waiting, memory(8 * GB, 16 * GB));
        assert_eq!(read(&face(Kind::Cpu, &warming)), "CPU --");
        assert_eq!(
            read(&face(Kind::Overview, &warming)),
            "SYSTEM CPU -- RAM 50%"
        );
        assert_eq!(read(&face(Kind::Memory, &Readings::default())), "MEMORY --");
    }

    #[test]
    fn figures_macos_did_not_give_say_so() {
        let broken = readings(Reading::Unavailable, Reading::Unavailable);
        assert_eq!(read(&face(Kind::Cpu, &broken)), "CPU -- unavailable");
        assert_eq!(read(&face(Kind::Memory, &broken)), "MEMORY -- unavailable");
        assert_eq!(read(&face(Kind::Overview, &broken)), "SYSTEM CPU -- RAM --");
    }

    #[test]
    fn large_memory_reads_in_whole_gigabytes() {
        let shown = |used, total| {
            read(&face(
                Kind::Memory,
                &readings(Reading::Waiting, memory(used, total)),
            ))
        };
        assert_eq!(shown(GB * 2047 / 10, 256 * GB), "MEMORY 205 GB of 256 GB");
        // 99.96 rounds to 100 at a tenth, so it is shown whole.
        assert_eq!(shown(GB * 9996 / 100, 128 * GB), "MEMORY 100 GB of 128 GB");
        assert_eq!(shown(GB * 9994 / 100, 128 * GB), "MEMORY 99.9 GB of 128 GB");
    }

    /// No text runs off the key or is too small to read, whatever the
    /// figures.
    #[test]
    fn every_face_fits_the_key() {
        let cases = [
            readings(Reading::Read(100.0), memory(511 * GB + GB / 2, 512 * GB)),
            readings(Reading::Read(0.0), memory(GB / 10, 8 * GB)),
            readings(Reading::Read(99.6), memory(GB * 999 / 10, 192 * GB)),
            readings(Reading::Waiting, Reading::Waiting),
            readings(Reading::Unavailable, Reading::Unavailable),
        ];
        for readings in cases {
            for kind in [Kind::Cpu, Kind::Memory, Kind::Overview] {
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
