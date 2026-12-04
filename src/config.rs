use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::http::Uri;

pub const KEYS: usize = 15;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub origin: String,
    pub token_file: PathBuf,
    pub brightness: u8,
    /// Whether baredeck starts at login. `baredeck service apply` and Studio's
    /// Save make the launchd agent match it; `run` ignores it.
    #[serde(default)]
    pub start_at_login: bool,
    pub keys: [Key; KEYS],
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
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
        let mut config: Self =
            toml::from_str(&fs::read_to_string(path).context("read deck config")?)
                .context("parse deck config")?;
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
        if let Some(directory) = path.parent() {
            config.token_file = directory.join(config.token_file);
        }
        Ok(config)
    }
}
