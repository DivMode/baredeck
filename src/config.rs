use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::http::Uri;

use crate::deck::RELOAD_INTERVAL;

pub const KEYS: usize = 15;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// T3 Code's address. `None`, the default, finds it at each connect in
    /// the runtime file T3 Code writes when it starts.
    pub origin: Option<String>,
    pub token_file: PathBuf,
    pub brightness: u8,
    /// Whether BareDeck starts at login. The app makes its login item match it
    /// whenever it loads the file; `run` ignores it.
    #[serde(default)]
    pub start_at_login: bool,
    /// Whether the app shows its icon in the menu bar or tray; `run` ignores it.
    #[serde(default = "shown")]
    pub show_menu_bar_icon: bool,
    pub keys: [Key; KEYS],
    /// Each plugin's global settings, by plugin UUID: `[plugins."<uuid>"]`.
    #[serde(default)]
    pub plugins: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// The deck file this was read from, as an absolute path: plugins' saved
    /// key settings are found by it.
    #[serde(skip)]
    pub file: PathBuf,
}

fn shown() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Key {
    Count {
        state: Count,
    },
    Unseen,
    MostUrgent,
    Overview,
    WeeklyLimit {
        provider: Provider,
    },
    New,
    Model,
    Effort,
    Send {
        template: SendTemplate,
    },
    Plan,
    Empty,
    /// An action of an installed plugin (ADR 0006), with the settings it is
    /// given.
    Plugin {
        action: String,
        #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
        settings: serde_json::Map<String, serde_json::Value>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SendTemplate {
    Continue,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Count {
    Working,
    Needs,
    Plan,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum Provider {
    Codex,
    ClaudeAgent,
}

impl Config {
    #[cfg(test)]
    pub fn load(path: &Path) -> Result<Self> {
        Self::parse(path, &fs::read(path).context("read deck config")?)
    }

    pub fn parse(path: &Path, bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes).context("read deck config as UTF-8")?;
        let mut config: Self = toml::from_str(text).context("parse deck config")?;
        ensure!(config.brightness <= 100, "brightness must be in 0..=100");
        config.origin = config.origin.as_deref().map(loopback_origin).transpose()?;
        // An empty path would resolve to the config's directory.
        ensure!(
            !config.token_file.as_os_str().is_empty(),
            "token_file must name a file"
        );
        config.token_file = resolve_token_file(
            &config.token_file,
            path,
            env::home_dir().as_deref().map(Path::as_os_str),
        )?;
        // Lexical: it reads nothing from the file system.
        config.file = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        Ok(config)
    }
}

/// T3 Code's address as BareDeck connects to it: `origin`, which must be a
/// plain HTTP origin on a loopback address, with the host as a numeric IP.
/// deck.toml's `origin` and the one in T3 Code's runtime file both go
/// through here, so neither can point the token anywhere else.
pub fn loopback_origin(origin: &str) -> Result<String> {
    let uri: Uri = origin.parse().context("parse T3 Code origin")?;
    ensure!(
        uri.scheme_str() == Some("http")
            && uri.path() == "/"
            && uri.query().is_none()
            && !origin.contains(['@', '#']),
        "origin must be a plain HTTP loopback origin"
    );
    let authority = uri.authority().context("T3 Code origin has no host")?;
    let host = authority.host();
    // port() reports both absent and malformed ports as None. Only an
    // authority containing just the host can use the HTTP default.
    let port = if authority.as_str() == host {
        80
    } else {
        authority
            .port()
            .filter(|port| {
                port.as_u16() > 0 && port.as_str().bytes().all(|byte| byte.is_ascii_digit())
            })
            .context("invalid T3 Code origin port")?
            .as_u16()
    };
    let ip = if host == "localhost" {
        // Use a numeric address before either client can resolve the host.
        Ipv4Addr::LOCALHOST.into()
    } else {
        host.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .context("origin must use a loopback address")?
    };
    ensure!(ip.is_loopback(), "origin must use a loopback address");
    Ok(format!("http://{}", SocketAddr::new(ip, port)))
}

/// Why a read failed, as far as telling one failure from the next needs.
type ReadFailure = (io::ErrorKind, Option<i32>);

/// Re-reads the original path so a replaced file or retargeted link is seen.
pub struct ConfigFile {
    path: PathBuf,
    /// The last read; `None` before the first.
    last: Option<Result<Vec<u8>, ReadFailure>>,
}

/// deck.toml as the app's watcher last read it.
pub enum FileState<T> {
    /// There is no file yet: the window writes the default deck.
    Missing,
    /// It could not be read or used, and why.
    Unreadable(String),
    /// What `load` made of it, and whether the app can change it.
    Loaded { file: T, writable: bool },
}

/// When the watcher's read under way started, while one is.
#[derive(Clone, Default)]
pub struct Reading(Arc<Mutex<Option<Instant>>>);

impl Reading {
    /// How long the read under way has taken so far.
    pub fn outstanding(&self) -> Option<Duration> {
        let started = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        started.map(|started| started.elapsed())
    }

    fn set(&self, started: Option<Instant>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = started;
    }
}

impl ConfigFile {
    pub fn open(path: PathBuf) -> Result<(Self, Config)> {
        let bytes = fs::read(&path).context("read deck config")?;
        let config = Config::parse(&path, &bytes)?;
        Ok((
            Self {
                path,
                last: Some(Ok(bytes)),
            },
            config,
        ))
    }

    /// Watches `path` for the app on a thread of its own, `deck.toml`, which
    /// reads it every 500 ms and sends what it holds whenever that changes.
    /// Opening a file can block indefinitely (a held-back privacy prompt, a
    /// stalled sandbox daemon, a network volume, a FIFO), so the app never
    /// reads it on its main thread; `Reading` tells how long a read has been
    /// outstanding. `writable` is checked on every read, since a link can be
    /// retargeted to a file with the same contents; `load` makes what the app
    /// shows each time the file or its writability changes. The thread stops
    /// once the receiver is gone, and never holds up the process's exit.
    pub fn watch<T: Send + 'static>(
        path: PathBuf,
        writable: fn(&Path) -> bool,
        mut load: impl FnMut(&Path) -> Result<T> + Send + 'static,
    ) -> Result<(mpsc::UnboundedReceiver<FileState<T>>, Reading)> {
        let (send, states) = mpsc::unbounded_channel();
        let reading = Reading::default();
        let clock = reading.clone();
        thread::Builder::new()
            .name("deck.toml".into())
            .spawn(move || {
                let mut file = Self { path, last: None };
                let mut shown = None;
                loop {
                    clock.set(Some(Instant::now()));
                    let state = file.next(writable, &mut shown, &mut load);
                    clock.set(None);
                    if let Some(state) = state
                        && send.send(state).is_err()
                    {
                        return;
                    }
                    thread::sleep(RELOAD_INTERVAL);
                }
            })
            .context("start the deck.toml thread")?;
        Ok((states, reading))
    }

    /// The watcher's read: what the file holds, when that or its writability
    /// (`shown`, as last sent) changed.
    fn next<T>(
        &mut self,
        writable: fn(&Path) -> bool,
        shown: &mut Option<bool>,
        load: &mut impl FnMut(&Path) -> Result<T>,
    ) -> Option<FileState<T>> {
        let changed = match self.reread() {
            Some(Err(error)) => {
                let missing = error.kind() == io::ErrorKind::NotFound
                    && matches!(self.path.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound);
                return Some(if missing {
                    FileState::Missing
                } else {
                    FileState::Unreadable(format!(
                        "{:#}",
                        anyhow::Error::new(error).context("read deck config")
                    ))
                });
            }
            Some(Ok(_)) => true,
            None if matches!(self.last, Some(Err(_))) => return None,
            None => false,
        };
        let now = writable(&self.path);
        if !changed && *shown == Some(now) {
            return None;
        }
        *shown = Some(now);
        Some(match load(&self.path) {
            Ok(file) => FileState::Loaded {
                file,
                writable: now,
            },
            Err(error) => FileState::Unreadable(format!("{error:#}")),
        })
    }

    /// Reports each change once, including invalid bytes and read failures.
    pub fn poll(&mut self) -> Option<Result<Config>> {
        Some(match self.reread()? {
            Ok(bytes) => Config::parse(&self.path, &bytes),
            Err(error) => Err(error).context("read deck config"),
        })
    }

    /// Reads the file again: its bytes or why it can't be read, or `None`
    /// when it reads as it did last time.
    fn reread(&mut self) -> Option<io::Result<Vec<u8>>> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                if matches!(&self.last, Some(Ok(last)) if *last == bytes) {
                    return None;
                }
                self.last = Some(Ok(bytes.clone()));
                Some(Ok(bytes))
            }
            Err(error) => {
                let failure = (error.kind(), error.raw_os_error());
                if matches!(&self.last, Some(Err(last)) if *last == failure) {
                    return None;
                }
                self.last = Some(Err(failure));
                Some(Err(error))
            }
        }
    }
}

/// Where the token file is: `~/…` is in the home directory, so a deck kept in
/// a shared repository can name it without a user name; any other relative
/// path is beside the config.
fn resolve_token_file(token_file: &Path, config: &Path, home: Option<&OsStr>) -> Result<PathBuf> {
    if let Ok(rest) = token_file.strip_prefix("~") {
        let home = home.context("token_file starts with ~ but the home directory is unknown")?;
        return Ok(Path::new(home).join(rest));
    }
    Ok(match config.parent() {
        Some(directory) => directory.join(token_file),
        None => token_file.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_file_is_found_in_home_beside_the_config_or_where_it_says() -> Result<()> {
        let config = Path::new("/decks/deck.toml");
        let home = Some(OsStr::new("/Users/me"));
        let resolve = |token: &str| resolve_token_file(Path::new(token), config, home);
        assert_eq!(
            resolve("~/.config/baredeck/token")?,
            Path::new("/Users/me/.config/baredeck/token")
        );
        assert_eq!(resolve("token")?, Path::new("/decks/token"));
        assert_eq!(resolve("/secrets/token")?, Path::new("/secrets/token"));
        // Only `~` itself is the home directory, never `~name`.
        assert_eq!(resolve("~other/token")?, Path::new("/decks/~other/token"));
        assert!(resolve_token_file(Path::new("~/token"), config, None).is_err());
        Ok(())
    }

    #[test]
    fn origin_is_automatic_when_absent_and_checked_when_set() -> Result<()> {
        let path = Path::new("/decks/deck.toml");
        let deck = |origin: &str| {
            let mut text = format!("{origin}token_file = \"token\"\nbrightness = 60\nkeys = [");
            text.push_str(&"{ type = \"empty\" },".repeat(KEYS));
            text.push_str("]\n");
            Config::parse(path, text.as_bytes())
        };
        assert_eq!(deck("")?.origin, None);
        assert_eq!(
            deck("origin = \"http://localhost:3773\"\n")?
                .origin
                .as_deref(),
            Some("http://127.0.0.1:3773")
        );
        assert!(deck("origin = \"http://192.168.1.2:3773\"\n").is_err());
        Ok(())
    }

    #[test]
    fn a_deck_without_show_menu_bar_icon_shows_the_icon() -> Result<()> {
        let example = include_str!("../examples/t3-deck.toml");
        let path = Path::new("/decks/deck.toml");
        let without: String = example
            .lines()
            .filter(|line| !line.starts_with("show_menu_bar_icon"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_ne!(without, example, "the example sets show_menu_bar_icon");
        assert!(Config::parse(path, without.as_bytes())?.show_menu_bar_icon);
        let hidden = example.replace("show_menu_bar_icon = true", "show_menu_bar_icon = false");
        assert!(!Config::parse(path, hidden.as_bytes())?.show_menu_bar_icon);
        Ok(())
    }
}
