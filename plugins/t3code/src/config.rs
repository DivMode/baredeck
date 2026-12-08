//! The plugin-wide settings: deck.toml's `[plugins."com.divmode.t3code"]`,
//! with what the plugin keeps itself (the issued token's SHA-256) laid
//! under them by BareDeck.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tungstenite::http::Uri;

use crate::token::Issued;

/// The global settings the plugin keeps the token it issued in: its SHA-256,
/// and when, in seconds since the Unix epoch.
pub const ISSUED: &str = "issued_token_sha256";
pub const ISSUED_AT: &str = "issued_at";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// T3 Code's address. `None`, the default, finds it at each connect in
    /// the runtime file T3 Code writes when it starts.
    pub origin: Option<String>,
    pub token_file: PathBuf,
}

/// The settings as written: every field optional.
#[derive(Deserialize)]
struct Written {
    origin: Option<String>,
    token_file: Option<String>,
}

impl Config {
    pub fn from_settings(settings: &Map<String, Value>) -> Result<Self, String> {
        let written: Written = serde_json::from_value(Value::Object(settings.clone()))
            .map_err(|error| format!("The T3 Code plugin's settings can't be used: {error}"))?;
        let origin = written
            .origin
            .filter(|origin| !origin.trim().is_empty())
            .map(|origin| loopback_origin(origin.trim()))
            .transpose()
            .map_err(|error| format!("The T3 Code plugin's origin can't be used: {error:#}"))?;
        let token_file = written
            .token_file
            .filter(|path| !path.trim().is_empty())
            .ok_or("The T3 Code plugin's token_file is not set.")?;
        Ok(Self {
            origin,
            token_file: expand_home(token_file.trim())?,
        })
    }
}

/// The token the plugin issued last, from its global settings.
pub fn issued(settings: &Map<String, Value>) -> Option<Issued> {
    Some(Issued {
        digest: settings.get(ISSUED)?.as_str()?.to_owned(),
        at: settings.get(ISSUED_AT)?.as_u64()?,
    })
}

/// What the plugin keeps of the token it issued.
pub fn keep(issued: &Issued) -> Value {
    json!({ (ISSUED): issued.digest, (ISSUED_AT): issued.at })
}

/// T3 Code's address as the plugin connects to it: `origin`, which must be
/// a plain HTTP origin on a loopback address, with the host as a numeric IP.
/// The `origin` setting and the one in T3 Code's runtime file both go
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

/// `~/` is the home directory. Any other path must be absolute: the plugin
/// runs in its own folder and can't know where deck.toml is.
fn expand_home(path: &str) -> Result<PathBuf, String> {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::home_dir()
            .map(|home| home.join(rest))
            .ok_or_else(|| format!("{path} starts with ~/, but there is no home directory")),
        None if Path::new(path).is_absolute() => Ok(PathBuf::from(path)),
        None => Err(format!(
            "The T3 Code plugin's token_file, {path}, must be an absolute path or start with ~/."
        )),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};
    use serde_json::{Map, Value, json};

    use super::Config;

    /// A relative token file would be resolved in the plugin's own folder,
    /// inside the app: it is refused, not written there.
    #[test]
    fn a_relative_token_file_is_refused() -> Result<()> {
        let settings = |token_file: &str| {
            serde_json::from_value::<Map<String, Value>>(json!({ "token_file": token_file }))
        };
        let refused = Config::from_settings(&settings("t3-token")?)
            .err()
            .context("a relative token file was accepted")?;
        assert!(refused.contains("absolute"), "{refused}");
        let home = Config::from_settings(&settings("~/t3-token")?).map_err(anyhow::Error::msg)?;
        assert!(home.token_file.is_absolute());
        Ok(())
    }

    #[test]
    fn config_load_rejects_a_malformed_explicit_port() -> Result<()> {
        let with_origin = |origin: &str| -> Result<Map<String, Value>> {
            Ok(serde_json::from_value(json!({
                "origin": origin,
                "token_file": "~/t3-token",
            }))?)
        };
        for invalid in [
            "http://127.0.0.1:37730x",
            "http://127.0.0.1:0",
            "http://192.168.1.20:3773",
            "https://127.0.0.1:3773",
            "http://example.com:3773",
        ] {
            assert!(
                Config::from_settings(&with_origin(invalid)?).is_err(),
                "{invalid} was silently accepted"
            );
        }
        let valid = Config::from_settings(&with_origin("http://127.0.0.1:3773")?)
            .map_err(anyhow::Error::msg)?;
        assert_eq!(valid.origin.as_deref(), Some("http://127.0.0.1:3773"));
        Ok(())
    }
}
