//! The OpenAction messages BareDeck sends to plugins and takes from them
//! (ADR 0006 decision 2), as OpenDeck sends them, so a plugin built on the
//! `openaction` crate runs on both.

use base64::{
    Engine,
    alphabet::STANDARD,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{MAX_IMAGE, PLATFORM};

/// The one device plugins are told about.
pub const DEVICE: &str = "baredeck-mk2";
const COLUMNS: usize = 5;

/// The `-info` argument. The `openaction` crate fails to start without each
/// device's `size` and `type`; `application.version` tells a plugin that
/// the host is BareDeck (decision 6).
pub fn info(plugin: &str, version: &str) -> String {
    json!({
        "application": {
            "font": "Inter",
            "language": "en",
            "platform": PLATFORM,
            "platformVersion": "",
            "version": format!("BareDeck {}", env!("CARGO_PKG_VERSION")),
        },
        "plugin": { "uuid": plugin, "version": version },
        "devicePixelRatio": 1,
        "colors": {
            "buttonPressedBackgroundColor": "#303030FF",
            "buttonPressedBorderColor": "#646464FF",
            "buttonPressedTextColor": "#969696FF",
            "disabledColor": "#F7821B59",
            "highlightColor": "#F7821BFF",
            "mouseDownColor": "#CF6304FF",
        },
        "devices": [device()],
    })
    .to_string()
}

/// The Stream Deck MK.2: 5 by 3 keys, Elgato's device type 0.
fn device() -> Value {
    json!({
        "id": DEVICE,
        "name": "Stream Deck MK.2",
        "size": { "columns": COLUMNS, "rows": 3 },
        "type": 0,
    })
}

pub fn device_did_connect() -> String {
    json!({ "event": "deviceDidConnect", "device": DEVICE, "deviceInfo": device() }).to_string()
}

/// An event about one key: willAppear, willDisappear, keyDown, keyUp or
/// didReceiveSettings.
pub fn key_event(
    event: &str,
    action: &str,
    context: &str,
    index: usize,
    state: usize,
    settings: &Map<String, Value>,
) -> String {
    json!({
        "event": event,
        "action": action,
        "context": context,
        "device": DEVICE,
        "payload": {
            "settings": settings,
            "coordinates": { "column": index % COLUMNS, "row": index / COLUMNS },
            "controller": "Keypad",
            "state": state,
            "isInMultiAction": false,
        },
    })
    .to_string()
}

pub fn global_settings(settings: &Map<String, Value>) -> String {
    json!({ "event": "didReceiveGlobalSettings", "payload": { "settings": settings } }).to_string()
}

/// The first message a plugin sends.
#[derive(Deserialize)]
pub struct Registration {
    pub event: String,
    pub uuid: String,
}

/// What a plugin asks of BareDeck.
#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase")]
pub enum Command {
    SetTitle {
        context: String,
        #[serde(default)]
        payload: TitlePayload,
    },
    SetImage {
        context: String,
        #[serde(default)]
        payload: ImagePayload,
    },
    SetState {
        context: String,
        payload: StatePayload,
    },
    ShowAlert {
        context: String,
    },
    ShowOk {
        context: String,
    },
    /// BareDeck's extension (ADR 0006 decision 6): the key blinks while on.
    SetAttention {
        context: String,
        payload: AttentionPayload,
    },
    SetSettings {
        context: String,
        payload: Value,
    },
    GetSettings {
        context: String,
    },
    SetGlobalSettings {
        payload: Value,
    },
    GetGlobalSettings {},
    OpenUrl {
        payload: UrlPayload,
    },
    LogMessage {
        payload: MessagePayload,
    },
}

#[derive(Debug, Default, Deserialize)]
pub struct TitlePayload {
    pub title: Option<String>,
    pub state: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ImagePayload {
    pub image: Option<String>,
    pub state: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct StatePayload {
    pub state: usize,
}

#[derive(Debug, Deserialize)]
pub struct AttentionPayload {
    pub on: bool,
    /// The blink's second image, taken as `setImage` takes one; without it
    /// the key flashes amber.
    pub image: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UrlPayload {
    pub url: String,
}

#[derive(Debug, Deserialize)]
pub struct MessagePayload {
    pub message: String,
}

/// A message's command, or the name of an event BareDeck does not take.
pub fn command(text: &str) -> Result<Command, String> {
    serde_json::from_str(text).map_err(|_| {
        #[derive(Deserialize)]
        struct Named {
            event: String,
        }
        serde_json::from_str::<Named>(text)
            .map(|named| named.event)
            .unwrap_or_else(|_| "a message that is not an OpenAction event".to_owned())
    })
}

/// Base64 as plugins write it: padded or not.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// What a `setImage` image is, as Elgato's SDK has it: a data URL, an SVG
/// string, or a path to a file in the plugin's folder.
#[derive(Debug, PartialEq, Eq)]
pub enum ImageSource {
    Bytes(Vec<u8>),
    File(String),
}

pub fn image(image: &str) -> Result<ImageSource, String> {
    // A byte order mark is kept when a plugin reads an SVG file as text.
    let image = image.trim_start_matches('\u{feff}').trim();
    if image.starts_with("data:") {
        return data_url(image).map(ImageSource::Bytes);
    }
    // No path starts like markup, so markup is an SVG: `<svg`, `<?xml`, a
    // doctype or a comment.
    if image.starts_with('<') {
        if image.len() > MAX_IMAGE {
            return Err("the image is over 1 MB".to_owned());
        }
        return Ok(ImageSource::Bytes(image.as_bytes().to_vec()));
    }
    Ok(ImageSource::File(image.to_owned()))
}

/// The bytes of a `setImage` data URL, base64 or URL-encoded, at most
/// `MAX_IMAGE` of them.
pub fn data_url(url: &str) -> Result<Vec<u8>, String> {
    let (meta, data) = url
        .trim()
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .ok_or("the image is not a data URL")?;
    // The message itself is at most 4 MB, which bounds the decoding.
    let bytes = if meta.ends_with(";base64") {
        BASE64
            .decode(data.trim())
            .map_err(|error| format!("the image's base64 is invalid: {error}"))?
    } else {
        percent_decode(data)
    };
    if bytes.len() > MAX_IMAGE {
        return Err("the image is over 1 MB".to_owned());
    }
    Ok(bytes)
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| {
            bytes
                .get(at)
                .and_then(|byte| char::from(*byte).to_digit(16))
        };
        match (bytes[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "two hex digits make at most 255"
                )]
                let byte = (high * 16 + low) as u8;
                decoded.push(byte);
                index += 3;
            }
            (byte, ..) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls_decode_as_plugins_write_them() {
        assert_eq!(
            data_url("data:image/png;base64,iVBORw0K"),
            Ok(b"\x89PNG\r\n".to_vec())
        );
        // Unpadded base64.
        assert_eq!(data_url("data:image/png;base64,QUI"), Ok(b"AB".to_vec()));
        assert_eq!(
            data_url("data:image/svg+xml,%3Csvg%3E"),
            Ok(b"<svg>".to_vec())
        );
        assert!(data_url("imgs/key.png").is_err());
        let huge = format!("data:image/png;base64,{}", "A".repeat(MAX_IMAGE * 2));
        assert_eq!(data_url(&huge), Err("the image is over 1 MB".to_owned()));
    }

    #[test]
    fn a_set_image_is_a_data_url_an_svg_string_or_a_file() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
        assert_eq!(
            image("data:image/svg+xml,%3Csvg%3E"),
            Ok(ImageSource::Bytes(b"<svg>".to_vec()))
        );
        assert_eq!(image(svg), Ok(ImageSource::Bytes(svg.as_bytes().to_vec())));
        assert_eq!(
            image("<?xml version=\"1.0\"?><svg/>"),
            Ok(ImageSource::Bytes(
                b"<?xml version=\"1.0\"?><svg/>".to_vec()
            ))
        );
        // Illustrator's exports open with a comment.
        let commented = "<!-- Generator: Adobe Illustrator --><svg/>";
        assert_eq!(
            image(commented),
            Ok(ImageSource::Bytes(commented.as_bytes().to_vec()))
        );
        // As does a file read as text with its byte order mark.
        assert_eq!(
            image("\u{feff}<svg/>"),
            Ok(ImageSource::Bytes(b"<svg/>".to_vec()))
        );
        assert_eq!(
            image("imgs/key"),
            Ok(ImageSource::File("imgs/key".to_owned()))
        );
        // The 1 MB cap holds for SVG strings too.
        let huge = format!("<svg>{}</svg>", " ".repeat(MAX_IMAGE));
        assert_eq!(image(&huge), Err("the image is over 1 MB".to_owned()));
    }
}
