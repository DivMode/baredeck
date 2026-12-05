use std::{
    env,
    ffi::OsStr,
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::http::Uri;

pub const KEYS: usize = 15;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub origin: String,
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
}

fn shown() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Key {
    Count { state: Count },
    Unseen,
    MostUrgent,
    Overview,
    WeeklyLimit { provider: Provider },
    New,
    Model,
    Effort,
    Send { template: SendTemplate },
    Plan,
    Empty,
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
    pub fn load(path: &Path) -> Result<Self> {
        Self::parse(path, &fs::read(path).context("read deck config")?)
    }

    pub fn parse(path: &Path, bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes).context("read deck config as UTF-8")?;
        let mut config: Self = toml::from_str(text).context("parse deck config")?;
        ensure!(config.brightness <= 100, "brightness must be in 0..=100");
        let origin: Uri = config.origin.parse().context("parse T3 Code origin")?;
        ensure!(
            origin.scheme_str() == Some("http")
                && origin.path() == "/"
                && origin.query().is_none()
                && !config.origin.contains(['@', '#']),
            "origin must be a plain HTTP loopback origin"
        );
        let authority = origin.authority().context("T3 Code origin has no host")?;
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
        config.origin = format!("http://{}", SocketAddr::new(ip, port));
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
        Ok(config)
    }
}

/// Re-reads the original path so a replaced file or retargeted link is seen.
pub struct ConfigFile {
    path: PathBuf,
    last: Result<Vec<u8>, (io::ErrorKind, Option<i32>)>,
}

impl ConfigFile {
    pub fn open(path: PathBuf) -> Result<(Self, Config)> {
        let bytes = fs::read(&path).context("read deck config")?;
        let config = Config::parse(&path, &bytes)?;
        Ok((
            Self {
                path,
                last: Ok(bytes),
            },
            config,
        ))
    }

    /// Watches `path` from what is there now, which may be missing or invalid:
    /// the app's deck file before first-run setup writes it.
    pub fn watch(path: PathBuf) -> Self {
        let last = fs::read(&path).map_err(|error| (error.kind(), error.raw_os_error()));
        Self { path, last }
    }

    /// Reports each change once, including invalid bytes and read failures.
    pub fn poll(&mut self) -> Option<Result<Config>> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                if self.last.as_ref().is_ok_and(|last| *last == bytes) {
                    return None;
                }
                let config = Config::parse(&self.path, &bytes);
                self.last = Ok(bytes);
                Some(config)
            }
            Err(error) => {
                let failure = (error.kind(), error.raw_os_error());
                if self.last.as_ref().is_err_and(|last| *last == failure) {
                    return None;
                }
                self.last = Err(failure);
                Some(Err(error).context("read deck config"))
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
