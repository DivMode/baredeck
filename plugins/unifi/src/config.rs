//! The plugin's global settings: deck.toml's `[plugins."com.divmode.unifi"]`
//! laid over what the plugin saved.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value};

use tokio::task::{JoinError, JoinHandle};

use crate::{face::Brand, failure::Failure, tls::Fingerprint};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// `{console}/proxy/network/integration/v1/`.
    pub base: Url,
    /// The file holding the API key.
    pub key_file: PathBuf,
    /// A site id or `internalReference`.
    pub site: Option<String>,
    /// deck.toml's `certificate`, else the pin saved for this console in
    /// `pins`; with neither, the first certificate is trusted.
    pub certificate: Option<Fingerprint>,
    /// `show_brand`: whether the keys carry the "UNIFI" tag.
    pub brand: Brand,
}

/// The settings as written: every field optional, each one text but the
/// `show_brand` switch, and `pins`, the certificates the plugin trusted on
/// first use, by console.
#[derive(Deserialize)]
struct Written {
    console: Option<String>,
    api_key_file: Option<String>,
    site: Option<String>,
    certificate: Option<String>,
    pins: Option<BTreeMap<String, String>>,
    show_brand: Option<bool>,
}

impl Config {
    /// The console's origin, such as `https://192.168.1.1`: the key of its
    /// pin in `pins`.
    pub fn origin(&self) -> String {
        origin(&self.base)
    }

    /// Whether `self` and `other` differ, if at all, only in how the keys
    /// look, so what was learned of the console still holds.
    pub fn same_console(&self, other: &Self) -> bool {
        Self {
            brand: other.brand,
            ..self.clone()
        } == *other
    }

    pub fn from_settings(settings: &Map<String, Value>) -> Result<Self, Failure> {
        let written: Written = serde_json::from_value(Value::Object(settings.clone()))
            .map_err(|error| Failure::BadSetting(error.to_string()))?;
        let console = written
            .console
            .filter(|console| !console.trim().is_empty())
            .ok_or(Failure::NoConsole)?;
        let base = base(console.trim()).map_err(Failure::BadConsole)?;
        let origin = origin(&base);
        let saved = written.pins.as_ref().and_then(|pins| pins.get(&origin));
        let certificate = match (written.certificate, saved) {
            (Some(text), _) if !text.trim().is_empty() => Some(text.parse().map_err(|()| {
                Failure::BadSetting(
                    "certificate is not a SHA-256 fingerprint of 64 hex digits".to_owned(),
                )
            })?),
            (_, Some(text)) => Some(text.parse().map_err(|()| {
                Failure::BadSetting(format!("the saved pin for {origin} is not a fingerprint"))
            })?),
            _ => None,
        };
        let key_file = written
            .api_key_file
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| Failure::NoKey("api_key_file is not set".to_owned()))?;
        Ok(Self {
            base,
            key_file: expand_home(key_file.trim())?,
            site: written
                .site
                .map(|site| site.trim().to_owned())
                .filter(|site| !site.is_empty()),
            certificate,
            brand: if written.show_brand == Some(true) {
                Brand::Tag
            } else {
                Brand::Bar
            },
        })
    }
}

/// Scheme, host and port, the port left out when it is 443.
pub fn origin(base: &Url) -> String {
    base.origin().ascii_serialization()
}

/// The API's base address for a console such as `https://192.168.1.1`.
fn base(console: &str) -> Result<Url, String> {
    let url =
        Url::parse(console).map_err(|error| format!("{console} is not an address: {error}"))?;
    if url.scheme() != "https" {
        return Err(format!(
            "{console} is not https://, and the API key must not cross the network in the clear"
        ));
    }
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "{console} is not a console's address, such as https://192.168.1.1"
        ));
    }
    url.join("proxy/network/integration/v1/")
        .map_err(|error| error.to_string())
}

/// `~/` is the home directory.
fn expand_home(path: &str) -> Result<PathBuf, Failure> {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::home_dir()
            .map(|home| home.join(rest))
            .ok_or_else(|| {
                Failure::NoKey(format!(
                    "{path} starts with ~/, but there is no home directory"
                ))
            }),
        None => Ok(PathBuf::from(path)),
    }
}

/// The most a key file is read of; an API key is a few dozen characters.
const KEY_FILE_LIMIT: u64 = 4096;

/// How long reading the key file may take. A file on a volume that has
/// gone away, or a named pipe, can block `open()` for ever.
const KEY_FILE_WAIT: Duration = Duration::from_secs(5);

/// Reads the API key file, with at most one read under way. A read whose
/// `open()` has not returned is waited on again by the next round, so a
/// key file that never opens holds one thread, not one per retry.
#[derive(Debug, Default)]
pub struct KeyReader(tokio::sync::Mutex<Option<Pending>>);

#[derive(Debug)]
struct Pending {
    path: PathBuf,
    read: JoinHandle<io::Result<String>>,
}

impl KeyReader {
    /// The API key in `path`, without surrounding whitespace.
    pub async fn read(&self, path: &Path) -> Result<HeaderValue, Failure> {
        let mut slot = self.0.lock().await;
        let pending = match slot.take() {
            Some(pending) if pending.path == path => slot.insert(pending),
            // None, or a read of a file the settings no longer name: that
            // one is left to finish, or not, on its own.
            _ => {
                let owned = path.to_owned();
                slot.insert(Pending {
                    path: path.to_owned(),
                    read: tokio::task::spawn_blocking(move || read_capped(&owned)),
                })
            }
        };
        let Ok(joined) = tokio::time::timeout(KEY_FILE_WAIT, &mut pending.read).await else {
            return Err(Failure::NoKey(format!(
                "{} did not open within {} seconds",
                path.display(),
                KEY_FILE_WAIT.as_secs()
            )));
        };
        *slot = None;
        key_from(joined, path)
    }
}

/// Up to one byte more of `path` than a key file may hold.
fn read_capped(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(KEY_FILE_LIMIT + 1)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// The key in what was read of `path`.
fn key_from(
    joined: Result<io::Result<String>, JoinError>,
    path: &Path,
) -> Result<HeaderValue, Failure> {
    let text = match joined {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => {
            return Err(Failure::NoKey(if error.kind() == io::ErrorKind::NotFound {
                format!("{} does not exist", path.display())
            } else {
                format!("{} can't be read: {error}", path.display())
            }));
        }
        Err(error) => {
            return Err(Failure::NoKey(format!(
                "{} can't be read: {error}",
                path.display()
            )));
        }
    };
    if text.len() as u64 > KEY_FILE_LIMIT {
        return Err(Failure::NoKey(format!(
            "{} is larger than an API key file, over {KEY_FILE_LIMIT} bytes",
            path.display()
        )));
    }
    let key = text.trim();
    if key.is_empty() {
        return Err(Failure::NoKey(format!("{} is empty", path.display())));
    }
    let mut value = HeaderValue::from_str(key).map_err(|_| {
        Failure::NoKey(format!(
            "{} holds characters an API key does not have",
            path.display()
        ))
    })?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    #[test]
    fn a_console_and_key_file_are_enough() {
        let config = Config::from_settings(&settings(json!({
            "console": "https://192.168.1.1",
            "api_key_file": "/etc/unifi-key",
        })));
        assert_eq!(
            config,
            Ok(Config {
                base: Url::parse("https://192.168.1.1/proxy/network/integration/v1/")
                    .expect("a URL"),
                key_file: PathBuf::from("/etc/unifi-key"),
                site: None,
                certificate: None,
                brand: Brand::Bar,
            })
        );
    }

    #[test]
    fn the_key_file_may_start_at_home() {
        let config = Config::from_settings(&settings(json!({
            "console": "https://unifi.example:8443/",
            "api_key_file": "~/.config/unifi/key",
        })))
        .expect("usable settings");
        let home = std::env::home_dir().expect("a home directory");
        assert_eq!(config.key_file, home.join(".config/unifi/key"));
        assert_eq!(
            config.base.as_str(),
            "https://unifi.example:8443/proxy/network/integration/v1/"
        );
    }

    #[test]
    fn the_pin_is_deck_tomls_certificate_else_the_one_saved_for_this_console() {
        let ours = "AA:".repeat(31) + "AA";
        let theirs = "BB:".repeat(31) + "BB";
        let chosen = "CC:".repeat(31) + "CC";
        let pin = |value: Value| {
            Config::from_settings(&settings(value)).map(|config| {
                (
                    config.origin(),
                    config.certificate.map(|pin| pin.to_string()),
                )
            })
        };
        let pins = json!({
            // The origin as the console setting parses: the default port
            // left out, the host in lower case.
            "https://192.168.1.1": ours,
            "https://192.168.1.2": theirs,
        });
        assert_eq!(
            pin(
                json!({ "console": "https://192.168.1.1:443/", "api_key_file": "/k", "pins": pins })
            ),
            Ok(("https://192.168.1.1".to_owned(), Some(ours.clone())))
        );
        // A console with no saved pin is trusted on first use.
        assert_eq!(
            pin(json!({ "console": "https://192.168.1.3", "api_key_file": "/k", "pins": pins })),
            Ok(("https://192.168.1.3".to_owned(), None))
        );
        // deck.toml's certificate wins over the saved pin.
        assert_eq!(
            pin(json!({
                "console": "https://192.168.1.1", "api_key_file": "/k",
                "certificate": chosen, "pins": pins,
            })),
            Ok(("https://192.168.1.1".to_owned(), Some(chosen)))
        );
        assert_eq!(
            pin(json!({ "console": "https://192.168.1.1", "api_key_file": "/k", "pins": { "https://192.168.1.1": "AB" } }))
                .map_err(|failure| failure.problem()),
            Err("BAD SETTING".to_owned())
        );
    }

    #[test]
    fn each_missing_or_wrong_setting_is_named() {
        let face = |value: Value| {
            Config::from_settings(&settings(value)).map_err(|failure| failure.problem())
        };
        assert_eq!(face(json!({})), Err("NO CONSOLE".to_owned()));
        assert_eq!(
            face(json!({ "console": "https://192.168.1.1" })),
            Err("NO KEY".to_owned())
        );
        for console in [
            "http://192.168.1.1",
            "192.168.1.1",
            "https://192.168.1.1/network",
        ] {
            assert_eq!(
                face(json!({ "console": console, "api_key_file": "/k" })),
                Err("BAD CONSOLE".to_owned()),
                "{console}"
            );
        }
        assert_eq!(
            face(
                json!({ "console": "https://192.168.1.1", "api_key_file": "/k", "certificate": "AB:CD" })
            ),
            Err("BAD SETTING".to_owned())
        );
        assert_eq!(
            face(json!({ "console": "https://192.168.1.1", "api_key_file": "/k", "site": 3 })),
            Err("BAD SETTING".to_owned())
        );
        // A switch: true or false, not text.
        assert_eq!(
            face(
                json!({ "console": "https://192.168.1.1", "api_key_file": "/k", "show_brand": "yes" })
            ),
            Err("BAD SETTING".to_owned())
        );
    }

    #[tokio::test]
    async fn the_key_is_read_trimmed_and_never_shown() -> anyhow::Result<()> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-unifi-read-key-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("key");
        std::fs::write(&path, "  secret-key-value\n")?;
        let key = KeyReader::default().read(&path).await;
        std::fs::write(&path, " \n")?;
        let empty = KeyReader::default().read(&path).await;
        std::fs::remove_dir_all(&directory)?;

        let key = key.map_err(|failure| anyhow::anyhow!("{failure}"))?;
        assert_eq!(key.to_str()?, "secret-key-value");
        assert!(key.is_sensitive());
        assert!(!format!("{key:?}").contains("secret"));
        assert_eq!(
            empty.map_err(|failure| failure.problem()),
            Err("NO KEY".to_owned())
        );
        assert_eq!(
            KeyReader::default()
                .read(&directory.join("missing"))
                .await
                .map_err(|failure| failure.problem()),
            Err("NO KEY".to_owned())
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_file_too_large_for_a_key_is_not_read_whole() -> anyhow::Result<()> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-unifi-large-key-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("key");
        std::fs::write(&path, "k".repeat(10_000))?;
        let read = KeyReader::default().read(&path).await;
        std::fs::remove_dir_all(&directory)?;
        let Err(Failure::NoKey(message)) = read else {
            anyhow::bail!("read {read:?}");
        };
        assert!(message.contains("larger than an API key file"), "{message}");
        Ok(())
    }

    /// A key file whose `open()` does not return, as a named pipe's does
    /// until something writes to it, is given up on for now rather than
    /// stalling the round; the next read waits on that same `open()` rather
    /// than leaving another thread stuck beside it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_key_file_that_does_not_open_is_waited_on_once() -> anyhow::Result<()> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-unifi-pipe-key-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("key");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()?
                .success()
        );
        let reader = KeyReader::default();
        let first = reader.read(&path).await;
        // The pipe opens to the first read's thread, which reads the key.
        std::fs::write(&path, "the-key")?;
        let second = reader.read(&path).await;
        std::fs::remove_dir_all(&directory)?;

        let Err(Failure::NoKey(message)) = first else {
            anyhow::bail!("read {first:?}");
        };
        assert!(
            message.contains("did not open within 5 seconds"),
            "{message}"
        );
        let second = second.map_err(|failure| anyhow::anyhow!("{failure}"))?;
        assert_eq!(second.to_str()?, "the-key");
        Ok(())
    }
}
