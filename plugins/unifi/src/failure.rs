//! Why a key can't show its figure: a short label for the key and the
//! detail for the log.

use std::fmt;

use crate::tls::Refused;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// deck.toml's `[plugins."com.divmode.unifi"]` has no `console`.
    NoConsole,
    /// `console` is not an https:// address of a console.
    BadConsole(String),
    /// A setting has the wrong type, or `certificate` is not a fingerprint.
    BadSetting(String),
    /// `api_key_file` is not set, or the file can't be read or is empty.
    NoKey(String),
    /// The console refused the API key (401 or 403).
    BadKey(u16),
    /// The console could not be reached.
    Offline(String),
    /// The certificate of `console` (its origin) is not the pinned one.
    CertChanged { console: String, refused: Refused },
    /// No site matches `site`, or the console has none.
    NoSite(String),
    /// The site has no adopted gateway.
    NoGateway,
    /// Another HTTP status.
    Status(u16),
    /// A reply that is too big or not the JSON the API documents.
    BadReply(String),
}

impl Failure {
    /// Whether every other request would fail the same way, so the rest of
    /// a round is skipped.
    pub fn is_console_wide(&self) -> bool {
        matches!(
            self,
            Self::Offline(_) | Self::CertChanged { .. } | Self::BadKey(_) | Self::NoKey(_)
        )
    }

    /// The key's face: the plugin's name over the problem.
    pub fn face(&self) -> String {
        let problem = match self {
            Self::NoConsole => "NO CONSOLE".to_owned(),
            Self::BadConsole(_) => "BAD CONSOLE".to_owned(),
            Self::BadSetting(_) => "BAD SETTING".to_owned(),
            Self::NoKey(_) => "NO KEY".to_owned(),
            Self::BadKey(_) => "BAD KEY".to_owned(),
            Self::Offline(_) => "OFFLINE".to_owned(),
            Self::CertChanged { .. } => "CERT CHANGED".to_owned(),
            Self::NoSite(_) => "NO SITE".to_owned(),
            Self::NoGateway => "NO GATEWAY".to_owned(),
            Self::Status(status) => format!("HTTP {status}"),
            Self::BadReply(_) => "BAD REPLY".to_owned(),
        };
        format!("UniFi\n{problem}")
    }
}

/// The detail for the log. Never includes the API key.
impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const TABLE: &str = r#"[plugins."com.divmode.unifi"]"#;
        match self {
            Self::NoConsole => write!(
                formatter,
                "No console is set: add console = \"https://<address>\" to deck.toml's {TABLE}."
            ),
            Self::BadConsole(why) => write!(formatter, "The console setting is not usable: {why}."),
            Self::BadSetting(why) => {
                write!(formatter, "A setting in {TABLE} is not usable: {why}.")
            }
            Self::NoKey(why) => write!(formatter, "No API key: {why}."),
            Self::BadKey(status) => write!(
                formatter,
                "The console refused the API key (HTTP {status}). Create a key under UniFi \
                 Network > Settings > Control Plane > Integrations and put it in api_key_file."
            ),
            Self::Offline(why) => write!(formatter, "The console can't be reached: {why}."),
            Self::CertChanged { console, refused } => write!(
                formatter,
                "The certificate of {console} changed: its SHA-256 fingerprint is now {seen}, \
                 not the pinned {pinned}. Requests are refused until it is trusted. If the new \
                 certificate is the console's own, set certificate = \"{seen}\" in deck.toml's \
                 {TABLE}, or remove \"{console}\" from \"pins\" in \
                 ~/.config/baredeck/plugin-state/com.divmode.unifi.json so the next certificate \
                 is trusted on first use.",
                seen = refused.seen,
                pinned = refused.pinned,
            ),
            Self::NoSite(why) => write!(formatter, "No site: {why}."),
            Self::NoGateway => write!(formatter, "The site has no adopted gateway."),
            Self::Status(status) => write!(formatter, "The console answered HTTP {status}."),
            Self::BadReply(why) => write!(formatter, "The console's reply is not usable: {why}."),
        }
    }
}
