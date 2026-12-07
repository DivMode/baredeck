//! The plugin's settings: deck.toml's `[plugins."com.divmode.grafana"]`,
//! and each key's own.

use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::task::{JoinError, JoinHandle};

use crate::failure::Failure;

/// The pause between requests when `interval` is not set.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
/// The shortest pause between requests; a smaller `interval` is raised to it.
pub const MIN_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Grafana's address, ending in `/`, with its sub-path if it has one.
    pub base: Url,
    /// The file holding the service account token.
    pub token_file: PathBuf,
    /// The pause between requests, at least `MIN_INTERVAL`.
    pub interval: Duration,
}

/// The settings as written: every field optional.
#[derive(Deserialize)]
struct Written {
    url: Option<String>,
    token_file: Option<String>,
    /// Seconds; the window writes a whole number as an integer and any
    /// other as a float.
    interval: Option<f64>,
}

impl Config {
    pub fn from_settings(settings: &Map<String, Value>) -> Result<Self, Failure> {
        let written: Written = serde_json::from_value(Value::Object(settings.clone()))
            .map_err(|error| Failure::BadSetting(error.to_string()))?;
        let url = written
            .url
            .filter(|url| !url.trim().is_empty())
            .ok_or(Failure::NoUrl)?;
        let base = base(url.trim()).map_err(Failure::BadUrl)?;
        let interval = match written.interval {
            None => DEFAULT_INTERVAL,
            Some(seconds) => Duration::try_from_secs_f64(seconds)
                .map_err(|_| {
                    Failure::BadSetting(format!("interval {seconds} is not a number of seconds"))
                })?
                .max(MIN_INTERVAL),
        };
        let token_file = written
            .token_file
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| Failure::NoToken("token_file is not set".to_owned()))?;
        Ok(Self {
            base,
            token_file: expand_home(token_file.trim())?,
            interval,
        })
    }
}

/// Grafana's address as `base`: http or https, a host, no user, query or
/// fragment, and a path ending in `/` so the API's paths join below it.
fn base(url: &str) -> Result<Url, String> {
    let mut parsed =
        Url::parse(url).map_err(|error| format!("{url} is not an address: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{url} is not an http:// or https:// address"));
    }
    if parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(format!(
            "{url} is not Grafana's address, such as https://example.grafana.net"
        ));
    }
    if !parsed.path().ends_with('/') {
        let path = format!("{}/", parsed.path());
        parsed.set_path(&path);
    }
    Ok(parsed)
}

/// A firing key's `matchers` as Grafana's own alert list splits them: the
/// braces around them, if any, dropped, then split at each comma outside
/// double quotes. Each one is sent to Grafana as it is, which judges it.
pub fn matchers(text: &str) -> Vec<String> {
    let text = text.trim();
    let text = text.strip_prefix('{').unwrap_or(text);
    let text = text.strip_suffix('}').unwrap_or(text);
    let mut matchers = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in text.chars() {
        if ch == ',' && !quoted {
            matchers.push(std::mem::take(&mut current));
            escaped = false;
            continue;
        }
        if ch == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = ch == '\\' && !escaped;
        current.push(ch);
    }
    matchers.push(current);
    matchers
        .into_iter()
        .map(|matcher| matcher.trim().to_owned())
        .filter(|matcher| !matcher.is_empty())
        .collect()
}

/// `~/` is the home directory.
fn expand_home(path: &str) -> Result<PathBuf, Failure> {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::home_dir()
            .map(|home| home.join(rest))
            .ok_or_else(|| {
                Failure::NoToken(format!(
                    "{path} starts with ~/, but there is no home directory"
                ))
            }),
        None => Ok(PathBuf::from(path)),
    }
}

/// The most a token file is read of; a service account token is a few
/// dozen characters.
const TOKEN_FILE_LIMIT: u64 = 4096;

/// How long reading the token file may take. A file on a volume that has
/// gone away, or a named pipe, can block `open()` for ever.
const TOKEN_FILE_WAIT: Duration = Duration::from_secs(5);

/// Reads the token file, with at most one read under way. A read whose
/// `open()` has not returned is waited on again by the next round, so a
/// token file that never opens holds one thread, not one per retry.
#[derive(Debug, Default)]
pub struct TokenReader(tokio::sync::Mutex<Option<Pending>>);

#[derive(Debug)]
struct Pending {
    path: PathBuf,
    read: JoinHandle<io::Result<String>>,
}

impl TokenReader {
    /// `Bearer <token>`, the token in `path` without surrounding
    /// whitespace, marked sensitive so it is never logged.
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
        let Ok(joined) = tokio::time::timeout(TOKEN_FILE_WAIT, &mut pending.read).await else {
            return Err(Failure::NoToken(format!(
                "{} did not open within {} seconds",
                path.display(),
                TOKEN_FILE_WAIT.as_secs()
            )));
        };
        *slot = None;
        token_from(joined, path)
    }
}

/// Up to one byte more of `path` than a token file may hold.
fn read_capped(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(TOKEN_FILE_LIMIT + 1)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// The `Authorization` header for what was read of `path`.
fn token_from(
    joined: Result<io::Result<String>, JoinError>,
    path: &Path,
) -> Result<HeaderValue, Failure> {
    let text = match joined {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => {
            return Err(Failure::NoToken(
                if error.kind() == io::ErrorKind::NotFound {
                    format!("{} does not exist", path.display())
                } else {
                    format!("{} can't be read: {error}", path.display())
                },
            ));
        }
        Err(error) => {
            return Err(Failure::NoToken(format!(
                "{} can't be read: {error}",
                path.display()
            )));
        }
    };
    if text.len() as u64 > TOKEN_FILE_LIMIT {
        return Err(Failure::NoToken(format!(
            "{} is larger than a token file, over {TOKEN_FILE_LIMIT} bytes",
            path.display()
        )));
    }
    let token = text.trim();
    if token.is_empty() {
        return Err(Failure::NoToken(format!("{} is empty", path.display())));
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
        Failure::NoToken(format!(
            "{} holds characters a token does not have",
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
    fn a_url_and_token_file_are_enough() {
        let config = Config::from_settings(&settings(json!({
            "url": "https://example.grafana.net",
            "token_file": "/etc/grafana-token",
        })));
        assert_eq!(
            config,
            Ok(Config {
                base: Url::parse("https://example.grafana.net/").expect("a URL"),
                token_file: PathBuf::from("/etc/grafana-token"),
                interval: DEFAULT_INTERVAL,
            })
        );
    }

    #[test]
    fn plain_http_and_a_sub_path_are_allowed() {
        let config = Config::from_settings(&settings(json!({
            "url": "http://grafana.lan:3000/grafana",
            "token_file": "~/.config/grafana/token",
        })))
        .expect("usable settings");
        assert_eq!(config.base.as_str(), "http://grafana.lan:3000/grafana/");
        let home = std::env::home_dir().expect("a home directory");
        assert_eq!(config.token_file, home.join(".config/grafana/token"));
    }

    /// The interval is raised to 10 s, never lowered below it, and a
    /// fractional one is kept.
    #[test]
    fn the_interval_has_a_floor_of_ten_seconds() {
        let interval = |value: Value| {
            Config::from_settings(&settings(json!({
                "url": "https://example.grafana.net", "token_file": "/t", "interval": value,
            })))
            .map(|config| config.interval)
            .map_err(|failure| failure.face())
        };
        assert_eq!(interval(json!(60)), Ok(Duration::from_secs(60)));
        assert_eq!(interval(json!(12.5)), Ok(Duration::from_millis(12_500)));
        assert_eq!(interval(json!(10)), Ok(MIN_INTERVAL));
        assert_eq!(interval(json!(5)), Ok(MIN_INTERVAL));
        assert_eq!(interval(json!(0)), Ok(MIN_INTERVAL));
        assert_eq!(interval(json!(-30)), Err("Grafana\nBAD SETTING".to_owned()));
        assert_eq!(
            interval(json!(1e300)),
            Err("Grafana\nBAD SETTING".to_owned())
        );
        assert_eq!(
            interval(json!("30")),
            Err("Grafana\nBAD SETTING".to_owned())
        );
    }

    #[test]
    fn each_missing_or_wrong_setting_is_named() {
        let face = |value: Value| {
            Config::from_settings(&settings(value)).map_err(|failure| failure.face())
        };
        assert_eq!(face(json!({})), Err("Grafana\nNO URL".to_owned()));
        assert_eq!(
            face(json!({ "url": "https://example.grafana.net" })),
            Err("Grafana\nNO TOKEN".to_owned())
        );
        for url in [
            "ftp://grafana.lan",
            "grafana.lan:3000",
            "https://user:pass@grafana.lan",
            "https://grafana.lan/?orgId=1",
            "https://grafana.lan/#alerts",
        ] {
            assert_eq!(
                face(json!({ "url": url, "token_file": "/t" })),
                Err("Grafana\nBAD URL".to_owned()),
                "{url}"
            );
        }
        assert_eq!(
            face(json!({ "url": 3, "token_file": "/t" })),
            Err("Grafana\nBAD SETTING".to_owned())
        );
    }

    #[test]
    fn matchers_split_at_commas_outside_quotes() {
        assert_eq!(matchers(""), Vec::<String>::new());
        assert_eq!(matchers(" , "), Vec::<String>::new());
        assert_eq!(
            matchers(r#"severity="critical""#),
            [r#"severity="critical""#]
        );
        assert_eq!(
            matchers(r#"{severity="critical", team=~"db|web" ,}"#),
            [r#"severity="critical""#, r#"team=~"db|web""#]
        );
        // A comma, and an escaped quote, inside a value.
        assert_eq!(
            matchers(r#"service=~"a,b", summary!="say \"hi, there\"", env=prod"#),
            [
                r#"service=~"a,b""#,
                r#"summary!="say \"hi, there\"""#,
                "env=prod"
            ]
        );
    }

    fn scratch(name: &str) -> anyhow::Result<PathBuf> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-grafana-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    #[tokio::test]
    async fn the_token_is_read_trimmed_as_a_bearer_and_never_shown() -> anyhow::Result<()> {
        let directory = scratch("read-token")?;
        let path = directory.join("token");
        std::fs::write(&path, "  glsa_secret_value\n")?;
        let token = TokenReader::default().read(&path).await;
        std::fs::write(&path, " \n")?;
        let empty = TokenReader::default().read(&path).await;
        std::fs::remove_dir_all(&directory)?;

        let token = token.map_err(|failure| anyhow::anyhow!("{failure}"))?;
        assert_eq!(token.to_str()?, "Bearer glsa_secret_value");
        assert!(token.is_sensitive());
        assert!(!format!("{token:?}").contains("secret"));
        assert_eq!(
            empty.map_err(|failure| failure.face()),
            Err("Grafana\nNO TOKEN".to_owned())
        );
        assert_eq!(
            TokenReader::default()
                .read(&directory.join("missing"))
                .await
                .map_err(|failure| failure.face()),
            Err("Grafana\nNO TOKEN".to_owned())
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_file_too_large_for_a_token_is_not_read_whole() -> anyhow::Result<()> {
        let directory = scratch("large-token")?;
        let path = directory.join("token");
        std::fs::write(&path, "t".repeat(10_000))?;
        let read = TokenReader::default().read(&path).await;
        std::fs::remove_dir_all(&directory)?;
        let Err(Failure::NoToken(message)) = read else {
            anyhow::bail!("read {read:?}");
        };
        assert!(message.contains("larger than a token file"), "{message}");
        Ok(())
    }

    /// A token file whose `open()` does not return, as a named pipe's does
    /// until something writes to it, is given up on for now rather than
    /// stalling the round; the next read waits on that same `open()` rather
    /// than leaving another thread stuck beside it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_file_that_does_not_open_is_waited_on_once() -> anyhow::Result<()> {
        let directory = scratch("pipe-token")?;
        let path = directory.join("token");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()?
                .success()
        );
        let reader = TokenReader::default();
        let first = reader.read(&path).await;
        // The pipe opens to the first read's thread, which reads the token.
        std::fs::write(&path, "the-token")?;
        let second = reader.read(&path).await;
        std::fs::remove_dir_all(&directory)?;

        let Err(Failure::NoToken(message)) = first else {
            anyhow::bail!("read {first:?}");
        };
        assert!(
            message.contains("did not open within 5 seconds"),
            "{message}"
        );
        let second = second.map_err(|failure| anyhow::anyhow!("{failure}"))?;
        assert_eq!(second.to_str()?, "Bearer the-token");
        Ok(())
    }
}
