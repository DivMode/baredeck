//! What each key shows, as an SVG image: a panel in the T3 Code keys'
//! design (plugins/t3code/src/render.rs) with UniFi blue's bar along its
//! top, headed by the figure's name, over the figure; `show_brand` adds a
//! "UNIFI" tag above the name. BareDeck draws its text in its embedded
//! Inter Bold, which has every character used here.

use std::collections::BTreeMap;

use crate::{
    api::{Devices, Kind, Statistics},
    failure::Failure,
    schedule::{Feed, Key},
};

/// What one request brought back.
#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    Clients(u64),
    Devices(Devices),
    Statistics(Statistics),
}

/// The latest reply to each request.
pub type Results = BTreeMap<Feed, Result<Data, Failure>>;

/// Whether the keys carry the "UNIFI" tag: the `show_brand` setting. The
/// blue bar marks them as UniFi's either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Brand {
    #[default]
    Bar,
    Tag,
}

/// UniFi blue: the top bar, the figure's name and the tag on every key.
const ACCENT: &str = "#006FFF";
/// The T3 Code keys' colours: TEXT, MUTED, MINT, AMBER and RED there.
const TEXT: &str = "#F6F8FC";
const MUTED: &str = "#9BABC1";
const MINT: &str = "#7EE4CA";
const AMBER: &str = "#FFC260";
const RED: &str = "#FF8189";

/// The key's black, then the panel: UniFi blue at a tenth, as the T3 Code
/// keys tint theirs, with the blue bar along its top. The view box is
/// twice the key's 72 pixels.
const HEAD: &str = concat!(
    r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">"##,
    r##"<defs><clipPath id="panel"><rect x="4" y="4" width="136" height="136" rx="10"/></clipPath></defs>"##,
    r##"<rect width="144" height="144" fill="#080C13"/>"##,
    r##"<g clip-path="url(#panel)"><rect x="4" y="4" width="136" height="136" fill="#000B1A"/>"##,
    r##"<rect x="4" y="4" width="136" height="4" fill="#006FFF"/></g>"##,
    r##"<g font-family="Inter" font-weight="700" text-anchor="middle">"##,
);

/// The "UNIFI" tag, under the bar.
const TAG: &str = concat!(
    r##"<rect x="50" y="15" width="44" height="17" rx="4" fill="#006FFF"/>"##,
    r##"<text x="72" y="28" font-size="12" fill="#F6F8FC">UNIFI</text>"##,
);

/// The widest a line may be: the panel less a margin either side.
const WIDTH: f32 = 124.0;
const LABEL_SIZE: f32 = 18.0;
/// The lines go between the header and the panel's foot.
const BODY_BOTTOM: f32 = 134.0;
/// Inter's capital height, and the gap above a line, in ems.
const CAP: f32 = 0.73;
const GAP: f32 = 0.45;

/// Where the figure's name sits, and where the lines below it start, with
/// a name and without.
struct Header {
    label_baseline: f32,
    body_top: f32,
    body_top_unlabelled: f32,
}

impl Brand {
    fn header(self) -> Header {
        match self {
            Self::Bar => Header {
                label_baseline: 31.0,
                body_top: 40.0,
                body_top_unlabelled: 14.0,
            },
            Self::Tag => Header {
                label_baseline: 52.0,
                body_top: 60.0,
                body_top_unlabelled: 38.0,
            },
        }
    }
}

/// Shown until the first reply.
pub fn waiting(brand: Brand) -> String {
    Panel::waiting().svg(brand)
}

/// The face of `key`, given the configuration's problem, if any, and the
/// latest replies.
pub fn face(key: Key, setup: Option<&Failure>, results: &Results, brand: Brand) -> String {
    panel(key, setup, results).svg(brand)
}

/// A key's face: the figure's name, then its lines.
struct Panel {
    label: Option<Line>,
    lines: Vec<Line>,
}

/// One line of text: its spans, on one baseline.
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
    fn new(text: impl Into<String>, scale: f32, colour: &'static str) -> Self {
        Self {
            text: text.into(),
            scale,
            colour,
        }
    }
}

impl Line {
    fn new(text: String, size: f32, colour: &'static str) -> Self {
        Self {
            spans: vec![Span::new(text, 1.0, colour)],
            size,
        }
    }

    /// `size`, or smaller so the line fits in `WIDTH`.
    fn fitted(&self) -> f32 {
        let ems = self
            .spans
            .iter()
            .map(|span| ems(&span.text) * span.scale)
            .sum();
        fit(ems, self.size)
    }

    /// The line centred on `baseline`, at `size`.
    fn svg(&self, size: f32, baseline: f32) -> String {
        let mut svg = format!(r#"<text x="72" y="{baseline:.1}">"#);
        for span in &self.spans {
            svg.push_str(&format!(
                r#"<tspan font-size="{:.1}" fill="{}">{}</tspan>"#,
                size * span.scale,
                span.colour,
                escape(&span.text)
            ));
        }
        svg.push_str("</text>");
        svg
    }

    /// `text` on one line, or on two when one line would shrink it to
    /// under four fifths of `size`.
    fn wrapped(text: &str, size: f32, colour: &'static str) -> Vec<Self> {
        if fitted(text, size) < size * 0.8 {
            let middle = text.len() / 2;
            let split = text
                .match_indices(' ')
                .map(|(at, _)| at)
                .min_by_key(|at| at.abs_diff(middle));
            if let Some(at) = split {
                return vec![
                    Self::new(text[..at].to_owned(), size, colour),
                    Self::new(text[at + 1..].to_owned(), size, colour),
                ];
            }
        }
        vec![Self::new(text.to_owned(), size, colour)]
    }
}

impl Panel {
    fn new(label: &'static str, lines: Vec<Line>) -> Self {
        Self::labelled(Line::new(label.to_owned(), LABEL_SIZE, ACCENT), lines)
    }

    fn labelled(label: Line, lines: Vec<Line>) -> Self {
        Self {
            label: Some(label),
            lines,
        }
    }

    fn waiting() -> Self {
        Self {
            label: None,
            lines: vec![Line::new("Waiting".to_owned(), 20.0, MUTED)],
        }
    }

    fn failure(failure: &Failure) -> Self {
        Self {
            label: None,
            lines: Line::wrapped(&failure.problem(), 22.0, RED),
        }
    }

    fn svg(&self, brand: Brand) -> String {
        let header = brand.header();
        let mut svg = HEAD.to_owned();
        if brand == Brand::Tag {
            svg.push_str(TAG);
        }
        let top = match &self.label {
            Some(label) => {
                svg.push_str(&label.svg(label.fitted(), header.label_baseline));
                header.body_top
            }
            None => header.body_top_unlabelled,
        };
        // A face with no figure's name, waiting or failed, says whose it
        // is when the tag doesn't.
        let named = (self.label.is_none() && brand == Brand::Bar)
            .then(|| Line::new("UniFi".to_owned(), 15.0, MUTED));
        let lines: Vec<&Line> = named.iter().chain(&self.lines).collect();
        // Each line as large as fits across, then all of them smaller
        // together when they don't fit below the header.
        let mut sizes: Vec<f32> = lines.iter().map(|line| line.fitted()).collect();
        let height = |sizes: &[f32]| {
            sizes.iter().map(|size| size * CAP).sum::<f32>()
                + sizes.iter().skip(1).map(|size| size * GAP).sum::<f32>()
        };
        let room = BODY_BOTTOM - top;
        let needed = height(&sizes);
        if needed > room {
            for size in &mut sizes {
                *size *= room / needed;
            }
        }
        // Their capitals and the gaps between them, centred below the
        // header.
        let mut y = top + (room - height(&sizes)) / 2.0;
        for (index, (line, size)) in lines.into_iter().zip(sizes).enumerate() {
            if index > 0 {
                y += size * GAP;
            }
            y += size * CAP;
            svg.push_str(&line.svg(size, y));
        }
        svg.push_str("</g></svg>");
        svg
    }
}

/// `text` as XML character data or attribute value.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// `size`, or smaller so `text` fits in `WIDTH`.
fn fitted(text: &str, size: f32) -> f32 {
    fit(ems(text), size)
}

/// `text`'s width at size 1.
fn ems(text: &str) -> f32 {
    text.chars().map(advance).sum()
}

/// `size`, or smaller so `ems` fits in `WIDTH`.
fn fit(ems: f32, size: f32) -> f32 {
    if ems * size > WIDTH {
        WIDTH / ems
    } else {
        size
    }
}

/// A character's width in Inter Bold, in ems, rounded up and grouped: a
/// little wide, so text never runs off the key.
fn advance(ch: char) -> f32 {
    match ch {
        ' ' => 0.24,
        'I' | 'i' | 'j' | 'l' | '.' | ',' | ':' | ';' | '\'' | '!' | '|' => 0.3,
        '/' | '(' | ')' | '[' | ']' => 0.4,
        '-' => 0.47,
        'M' | 'W' | 'm' | 'w' => 1.05,
        '0'..='9' | '<' => 0.68,
        'a'..='z' => 0.64,
        'B' | 'E' | 'F' | 'J' | 'L' | 'P' | 'R' | 'S' | 'T' | 'Z' => 0.68,
        'A'..='Z' => 0.78,
        _ => 1.05,
    }
}

fn panel(key: Key, setup: Option<&Failure>, results: &Results) -> Panel {
    if let Some(failure) = setup {
        return Panel::failure(failure);
    }
    let get = |feed| results.get(&feed);
    match key {
        Key::Clients(kind) => match get(Feed::Clients(kind)) {
            Some(Ok(Data::Clients(count))) => {
                let label = match kind {
                    Kind::All => "CLIENTS",
                    Kind::Wired => "WIRED CLIENTS",
                    Kind::Wireless => "WI-FI CLIENTS",
                };
                Panel::new(label, vec![Line::new(count.to_string(), 64.0, TEXT)])
            }
            other => fallback(other),
        },
        Key::Throughput => match get(Feed::Statistics) {
            Some(Ok(Data::Statistics(statistics))) => throughput(statistics),
            other => fallback(other),
        },
        Key::Gateway => gateway(get(Feed::Devices), get(Feed::Statistics)),
        Key::Devices => match get(Feed::Devices) {
            Some(Ok(Data::Devices(devices))) => {
                let mut lines = vec![
                    Line::new(format!("{}/{}", devices.online, devices.total), 50.0, TEXT),
                    Line::new("online".to_owned(), 18.0, MUTED),
                ];
                if devices.offline > 0 {
                    lines.push(Line::new(format!("{} OFFLINE", devices.offline), 18.0, RED));
                }
                Panel::new("DEVICES", lines)
            }
            other => fallback(other),
        },
    }
}

type Reply<'a> = Option<&'a Result<Data, Failure>>;

/// A failure's face, or the waiting face.
fn fallback(reply: Reply<'_>) -> Panel {
    match reply {
        Some(Err(failure)) => Panel::failure(failure),
        _ => Panel::waiting(),
    }
}

/// The WAN rates' size, before they shrink to fit, and their arrows' share
/// of it.
const RATE_SIZE: f32 = 48.0;
const ARROW: f32 = 0.6;

/// The download and upload rates as the key's figures, as large as fits:
/// the unit they share goes in the heading, so each line is only an arrow
/// and its number.
fn throughput(statistics: &Statistics) -> Panel {
    let (unit, [download, upload]) = rates([statistics.download, statistics.upload]);
    let rate = |arrow: &str, figure: String| Line {
        spans: vec![
            Span::new(format!("{arrow} "), ARROW, MUTED),
            Span::new(figure, 1.0, TEXT),
        ],
        size: RATE_SIZE,
    };
    let mut lines = vec![rate("↓", download), rate("↑", upload)];
    // Both at the size the longer fits.
    let size = lines.iter().map(Line::fitted).fold(RATE_SIZE, f32::min);
    for line in &mut lines {
        line.size = size;
    }
    let mut label = vec![Span::new("WAN", 1.0, ACCENT)];
    label.extend(unit.map(|unit| Span::new(format!(" {unit}"), 1.0, MUTED)));
    Panel::labelled(
        Line {
            spans: label,
            size: LABEL_SIZE,
        },
        lines,
    )
}

/// The gateway's state, then its CPU and memory use.
fn gateway(devices: Reply<'_>, statistics: Reply<'_>) -> Panel {
    let state = match devices {
        Some(Ok(Data::Devices(Devices {
            gateway: Some(gateway),
            ..
        }))) => state(&gateway.state),
        Some(Ok(Data::Devices(_))) => return Panel::failure(&Failure::NoGateway),
        other => return fallback(other),
    };
    let colour = match state.as_str() {
        "Online" => MINT,
        "Offline" | "Connection interrupted" | "Isolated" => RED,
        _ => AMBER,
    };
    match statistics {
        Some(Ok(Data::Statistics(statistics))) => {
            let mut lines = Line::wrapped(&state, 26.0, colour);
            lines.push(Line::new(
                format!("CPU {}", percent(statistics.cpu)),
                20.0,
                TEXT,
            ));
            lines.push(Line::new(
                format!("MEM {}", percent(statistics.memory)),
                20.0,
                TEXT,
            ));
            Panel::new("GATEWAY", lines)
        }
        // An offline gateway has no fresh statistics; its state says it.
        Some(Err(failure)) if state == "Online" => Panel::failure(failure),
        _ => Panel::new("GATEWAY", Line::wrapped(&state, 26.0, colour)),
    }
}

/// `CONNECTION_INTERRUPTED` as `Connection interrupted`.
fn state(state: &str) -> String {
    let words = state.replace('_', " ").to_lowercase();
    let mut chars = words.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "--".to_owned(), |value| format!("{value:.0}%"))
}

const UNITS: [&str; 4] = ["b/s", "kb/s", "Mb/s", "Gb/s"];

/// Rates in bits per second, in the one SI unit the larger reads in, so
/// the unit can head the key: `Mb/s` with `94` and `4.5`. A rate too small
/// to show in that unit is `<0.1`, never a false `0.0`. A missing rate is
/// `--`; with no rate there is no unit.
fn rates(bits: [Option<u64>; 2]) -> (Option<&'static str>, [String; 2]) {
    let Some(unit) = bits.iter().flatten().max().map(|&bits| unit(bits)) else {
        return (None, ["--".to_owned(), "--".to_owned()]);
    };
    let figure = |bits: Option<u64>| {
        bits.map_or_else(
            || "--".to_owned(),
            |bits| {
                let shown = shown(bits, unit);
                if bits > 0 && shown < 0.1 {
                    "<0.1".to_owned()
                } else if unit > 0 && shown < 10.0 {
                    format!("{shown:.1}")
                } else {
                    format!("{shown:.0}")
                }
            },
        )
    };
    (Some(UNITS[unit]), bits.map(figure))
}

/// The unit `bits` per second reads in: the largest it is 1 or more of
/// once rounded as shown, so 999.6 kb/s reads as 1.0 Mb/s.
fn unit(bits: u64) -> usize {
    let mut unit = 0;
    while unit + 1 < UNITS.len() && shown(bits, unit) >= 1000.0 {
        unit += 1;
    }
    unit
}

/// `bits` per second in `unit`, rounded as shown: to a tenth below 10 of
/// a prefixed unit, otherwise whole.
fn shown(bits: u64, unit: usize) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a rate is shown to two or three figures"
    )]
    let value = (0..unit).fold(bits as f64, |value, _| value / 1000.0);
    if unit > 0 && value < 10.0 {
        (value * 10.0).round() / 10.0
    } else {
        value.round()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{api::Gateway, tls::Fingerprint};

    fn devices(
        online: usize,
        offline: usize,
        total: usize,
        gateway: Option<&str>,
    ) -> Result<Data, Failure> {
        Ok(Data::Devices(Devices {
            online,
            offline,
            total,
            gateway: gateway.map(|state| Gateway {
                id: "gw".to_owned(),
                state: state.to_owned(),
            }),
        }))
    }

    /// The face as it is by default, with no "UNIFI" tag.
    fn face(key: Key, setup: Option<&Failure>, results: &Results) -> String {
        super::face(key, setup, results, Brand::Bar)
    }

    fn waiting() -> String {
        super::waiting(Brand::Bar)
    }

    fn statistics(download: u64, upload: u64) -> Result<Data, Failure> {
        Ok(Data::Statistics(Statistics {
            cpu: Some(12.4),
            memory: Some(48.6),
            download: Some(download),
            upload: Some(upload),
        }))
    }

    /// One text of a face, as BareDeck lays it out.
    struct Shown {
        text: String,
        /// Where its glyphs are drawn: their ink, not the font's line box,
        /// whose room for descenders a figure doesn't use.
        bounds: usvg::Rect,
        /// Its smallest font size, in the view box's units: twice the key's
        /// pixels.
        size: f32,
        /// Its largest: the figure's, when a line has a smaller arrow.
        largest: f32,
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
                        largest: text
                            .chunks()
                            .iter()
                            .flat_map(usvg::TextChunk::spans)
                            .map(|span| span.font_size().get())
                            .fold(0.0, f32::max),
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

    /// The face's text, as read from the top: the tag if shown, the name,
    /// then its lines.
    pub fn read(svg: &str) -> String {
        texts(svg)
            .into_iter()
            .map(|shown| shown.text)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn each_action_shows_its_figure() {
        let results = Results::from([
            (Feed::Clients(Kind::All), Ok(Data::Clients(42))),
            (Feed::Clients(Kind::Wired), Ok(Data::Clients(17))),
            (Feed::Clients(Kind::Wireless), Ok(Data::Clients(25))),
            (Feed::Devices, devices(9, 0, 9, Some("ONLINE"))),
            (Feed::Statistics, statistics(94_200_000, 4_500_000)),
        ]);
        let face = |key| read(&face(key, None, &results));
        assert_eq!(face(Key::Clients(Kind::All)), "CLIENTS 42");
        assert_eq!(face(Key::Clients(Kind::Wired)), "WIRED CLIENTS 17");
        assert_eq!(face(Key::Clients(Kind::Wireless)), "WI-FI CLIENTS 25");
        assert_eq!(face(Key::Throughput), "WAN Mb/s ↓ 94 ↑ 4.5");
        assert_eq!(face(Key::Gateway), "GATEWAY Online CPU 12% MEM 49%");
        assert_eq!(face(Key::Devices), "DEVICES 9/9 online");
    }

    #[test]
    fn offline_devices_are_called_out() {
        let face = |results: &Results| read(&face(Key::Devices, None, results));
        let results = Results::from([(Feed::Devices, devices(6, 2, 8, None))]);
        assert_eq!(face(&results), "DEVICES 6/8 online 2 OFFLINE");
        // One updating and one offline: only the one offline is called so.
        let results = Results::from([(Feed::Devices, devices(6, 1, 8, None))]);
        assert_eq!(face(&results), "DEVICES 6/8 online 1 OFFLINE");
        let results = Results::from([(Feed::Devices, devices(7, 0, 8, None))]);
        assert_eq!(face(&results), "DEVICES 7/8 online");
    }

    #[test]
    fn rates_read_at_a_glance() {
        let rate = |bits| {
            let (unit, [figure, _]) = rates([Some(bits), None]);
            format!("{figure} {}", unit.unwrap_or_default())
        };
        assert_eq!(rate(0), "0 b/s");
        assert_eq!(rate(950), "950 b/s");
        assert_eq!(rate(512_000), "512 kb/s");
        assert_eq!(rate(4_500_000), "4.5 Mb/s");
        assert_eq!(rate(940_000_000), "940 Mb/s");
        assert_eq!(rate(1_200_000_000), "1.2 Gb/s");
        // Rounded before the unit is chosen.
        assert_eq!(rate(999_600), "1.0 Mb/s");
        assert_eq!(rate(9_960_000), "10 Mb/s");
        assert_eq!(rate(999_700_000), "1.0 Gb/s");
        // Both in the larger's unit, whichever it is.
        let both = |download, upload| rates([Some(download), Some(upload)]);
        let figures = |a: &str, b: &str| [a.to_owned(), b.to_owned()];
        assert_eq!(
            both(94_200_000, 4_500_000),
            (Some("Mb/s"), figures("94", "4.5"))
        );
        assert_eq!(
            both(512_000, 940_000_000),
            (Some("Mb/s"), figures("0.5", "940"))
        );
        assert_eq!(both(30_000, 512_000), (Some("kb/s"), figures("30", "512")));
        // Too small for the larger's unit, but not nothing.
        assert_eq!(
            both(94_200_000, 40_000),
            (Some("Mb/s"), figures("94", "<0.1"))
        );
        assert_eq!(both(94_200_000, 0), (Some("Mb/s"), figures("94", "0.0")));
        assert_eq!(
            rates([None, Some(4_500_000)]),
            (Some("Mb/s"), figures("--", "4.5"))
        );
        assert_eq!(rates([None, None]), (None, figures("--", "--")));
    }

    #[test]
    fn the_gateway_key_shows_a_state_that_is_not_online() {
        let results = Results::from([
            (
                Feed::Devices,
                devices(1, 1, 2, Some("CONNECTION_INTERRUPTED")),
            ),
            (Feed::Statistics, Err(Failure::Status(500))),
        ]);
        assert_eq!(
            read(&face(Key::Gateway, None, &results)),
            "GATEWAY Connection interrupted"
        );
        let results = Results::from([(Feed::Devices, devices(1, 0, 1, None))]);
        assert_eq!(
            read(&face(Key::Gateway, None, &results)),
            "UniFi NO GATEWAY"
        );
    }

    #[test]
    fn every_failure_has_its_own_short_face() {
        let pin = Fingerprint::of(b"a");
        let failures = [
            (Failure::NoConsole, "NO CONSOLE"),
            (Failure::BadConsole(String::new()), "BAD CONSOLE"),
            (Failure::BadSetting(String::new()), "BAD SETTING"),
            (Failure::NoKey(String::new()), "NO KEY"),
            (Failure::BadKey(401), "BAD KEY"),
            (Failure::BadKey(403), "BAD KEY"),
            (Failure::Offline(String::new()), "OFFLINE"),
            (
                Failure::CertChanged {
                    console: String::new(),
                    refused: crate::tls::Refused {
                        seen: pin,
                        pinned: pin,
                    },
                },
                "CERT CHANGED",
            ),
            (Failure::NoSite(String::new()), "NO SITE"),
            (Failure::NoGateway, "NO GATEWAY"),
            (Failure::Status(500), "HTTP 500"),
            (Failure::BadReply(String::new()), "BAD REPLY"),
        ];
        let keys = [
            Key::Clients(Kind::All),
            Key::Throughput,
            Key::Gateway,
            Key::Devices,
        ];
        for (failure, problem) in failures {
            let expected = format!("UniFi {problem}");
            // As a reply to every request, and as the configuration's
            // problem, which no reply overrides.
            let failed: Results = [Feed::Clients(Kind::All), Feed::Devices, Feed::Statistics]
                .into_iter()
                .map(|feed| (feed, Err(failure.clone())))
                .collect();
            let fine = Results::from([(Feed::Devices, devices(1, 0, 1, Some("ONLINE")))]);
            for key in keys {
                assert_eq!(read(&face(key, None, &failed)), expected, "{key:?}");
                assert_eq!(read(&face(key, Some(&failure), &fine)), expected, "{key:?}");
            }
        }
        assert_eq!(face(Key::Devices, None, &Results::new()), waiting());
        assert_eq!(read(&waiting()), "UniFi Waiting");
    }

    /// The gateway's state is the console's text, so it may hold markup.
    #[test]
    fn text_from_the_console_is_escaped() {
        let results = Results::from([(Feed::Devices, devices(1, 0, 1, Some("A<B&\"C\"")))]);
        let svg = face(Key::Gateway, None, &results);
        assert!(svg.contains("A&lt;b&amp;&quot;c&quot;"), "{svg}");
        assert!(!svg.contains("<b"), "{svg}");
        // Well-formed: it parses, and the state reads as the console sent it.
        assert!(
            texts(&svg).iter().any(|shown| shown.text == "A<b&\"c\""),
            "{svg}"
        );
    }

    /// `show_brand` puts the "UNIFI" tag over every face, which then needs
    /// no "UniFi" line of its own when it has no figure's name.
    #[test]
    fn show_brand_tags_every_face() {
        let results = Results::from([
            (Feed::Clients(Kind::All), Ok(Data::Clients(42))),
            (Feed::Devices, devices(9, 0, 9, Some("ONLINE"))),
            (Feed::Statistics, statistics(94_200_000, 4_500_000)),
        ]);
        let tagged = |key, setup| read(&super::face(key, setup, &results, Brand::Tag));
        assert_eq!(tagged(Key::Clients(Kind::All), None), "UNIFI CLIENTS 42");
        assert_eq!(tagged(Key::Throughput, None), "UNIFI WAN Mb/s ↓ 94 ↑ 4.5");
        assert_eq!(
            tagged(Key::Gateway, None),
            "UNIFI GATEWAY Online CPU 12% MEM 49%"
        );
        assert_eq!(tagged(Key::Devices, None), "UNIFI DEVICES 9/9 online");
        assert_eq!(
            tagged(Key::Devices, Some(&Failure::BadKey(401))),
            "UNIFI BAD KEY"
        );
        assert_eq!(read(&super::waiting(Brand::Tag)), "UNIFI Waiting");
    }

    /// The rates are the WAN key's figures, so they fill it: each at least
    /// 19 pixels on the key, about twice the 10 they were, however many
    /// digits and with the tag too, and both the same size.
    #[test]
    fn the_rates_fill_the_key() {
        for ((download, upload), brand) in [
            (9_200_000, 4_600_000),
            (944_400_000, 999_400_000),
            (512_000, 30_000),
            (1_200_000_000, 50_000_000),
            (94_200_000, 40_000),
        ]
        .into_iter()
        .flat_map(|rates| [(rates, Brand::Bar), (rates, Brand::Tag)])
        {
            let results = Results::from([(Feed::Statistics, statistics(download, upload))]);
            let svg = super::face(Key::Throughput, None, &results, brand);
            let rates: Vec<Shown> = texts(&svg)
                .into_iter()
                .filter(|shown| shown.text.starts_with(['↓', '↑']))
                .collect();
            assert_eq!(rates.len(), 2, "{svg}");
            for shown in &rates {
                assert!(
                    shown.largest >= 38.0,
                    "{:?} at {}",
                    shown.text,
                    shown.largest
                );
            }
            assert!(
                (rates[0].largest - rates[1].largest).abs() < 0.01,
                "{} and {}",
                rates[0].largest,
                rates[1].largest
            );
        }
    }

    /// No text runs off the key, however long the figure.
    #[test]
    fn long_figures_shrink_to_fit_the_key() {
        let long = Results::from([
            (Feed::Clients(Kind::Wired), Ok(Data::Clients(123_456))),
            (
                Feed::Devices,
                devices(188, 12, 200, Some("CONNECTION_INTERRUPTED")),
            ),
            (Feed::Statistics, statistics(944_400_000, 999_400_000)),
        ]);
        let pending = Results::from([
            (Feed::Devices, devices(1, 0, 1, Some("PENDING_ADOPTION"))),
            (Feed::Statistics, statistics(1, 1)),
        ]);
        // An upload too small for the download's unit: `<0.1`.
        let streaming = Results::from([(Feed::Statistics, statistics(94_200_000, 40_000))]);
        let pin = Fingerprint::of(b"a");
        let failures = [
            Failure::BadConsole(String::new()),
            Failure::CertChanged {
                console: String::new(),
                refused: crate::tls::Refused {
                    seen: pin,
                    pinned: pin,
                },
            },
            Failure::Status(503),
        ];
        let mut faces = Vec::new();
        for brand in [Brand::Bar, Brand::Tag] {
            let face = |key: Key, setup: Option<&Failure>, results: &Results| {
                super::face(key, setup, results, brand)
            };
            faces.extend([
                face(Key::Clients(Kind::Wired), None, &long),
                face(Key::Devices, None, &long),
                face(Key::Gateway, None, &long),
                face(Key::Throughput, None, &long),
                face(Key::Throughput, None, &streaming),
                face(Key::Gateway, None, &pending),
            ]);
            for failure in &failures {
                faces.push(face(Key::Devices, Some(failure), &Results::new()));
            }
        }
        for svg in faces {
            for Shown {
                text, bounds, size, ..
            } in texts(&svg)
            {
                // Within the panel's margins, and not so small it can't be
                // read: 6 pixels on the key.
                assert!(
                    bounds.left() >= 10.0
                        && bounds.right() <= 134.0
                        && bounds.top() >= 4.0
                        && bounds.bottom() <= 140.0,
                    "{text:?} at {bounds:?}"
                );
                assert!(size >= 12.0, "{text:?} at size {size}");
            }
        }
    }
}
