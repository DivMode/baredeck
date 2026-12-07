//! Why a key can't show its figure: a short label for the key and the
//! detail for the log.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// deck.toml's `[plugins."com.divmode.grafana"]` has no `url`.
    NoUrl,
    /// `url` is not an http:// or https:// address of a Grafana.
    BadUrl(String),
    /// A setting has the wrong type or value.
    BadSetting(String),
    /// `token_file` is not set, or the file can't be read or is empty.
    NoToken(String),
    /// Grafana refused the token: 401, not a token it knows, or 403, a
    /// token whose role may not read alerts.
    Refused(u16),
    /// Grafana could not be reached.
    Offline(String),
    /// The certificate Grafana presented is not trusted, with what is
    /// wrong with it.
    BadCert(String),
    /// Grafana answered with a redirect: where to, as the log may show it,
    /// if it said.
    Moved(Option<String>),
    /// Grafana refused a firing key's `matchers` (HTTP 400), with what it
    /// said.
    BadMatchers(String),
    /// A rule key has no `uid`.
    NoUid,
    /// Grafana lists no rule with this key's `uid`.
    NoRule(String),
    /// Another HTTP status.
    Status(u16),
    /// A reply that is too big or not the JSON the API documents.
    BadReply(String),
}

impl Failure {
    /// Whether every other request would fail the same way, so the rest of
    /// a round is skipped: Grafana away, its certificate refused, or the
    /// token refused or missing. A 403 is not: a token may read alert
    /// rules but not alert instances, or the other way round, so it
    /// belongs to its own request.
    pub fn is_grafana_wide(&self) -> bool {
        matches!(
            self,
            Self::Offline(_) | Self::BadCert(_) | Self::Refused(401) | Self::NoToken(_)
        )
    }

    /// The key's face: the plugin's name over the problem.
    pub fn face(&self) -> String {
        let problem = match self {
            Self::NoUrl => "NO URL".to_owned(),
            Self::BadUrl(_) => "BAD URL".to_owned(),
            Self::BadSetting(_) => "BAD SETTING".to_owned(),
            Self::NoToken(_) => "NO TOKEN".to_owned(),
            Self::Refused(403) => "NO ACCESS".to_owned(),
            Self::Refused(_) => "BAD TOKEN".to_owned(),
            Self::Offline(_) => "OFFLINE".to_owned(),
            Self::BadCert(_) => "BAD CERT".to_owned(),
            Self::Moved(_) => "MOVED".to_owned(),
            Self::BadMatchers(_) => "BAD MATCHERS".to_owned(),
            Self::NoUid => "NO UID".to_owned(),
            Self::NoRule(_) => "NO RULE".to_owned(),
            Self::Status(status) => format!("HTTP {status}"),
            Self::BadReply(_) => "BAD REPLY".to_owned(),
        };
        format!("Grafana\n{problem}")
    }
}

/// The detail for the log. Never includes the token.
impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const TABLE: &str = r#"[plugins."com.divmode.grafana"]"#;
        match self {
            Self::NoUrl => write!(
                formatter,
                "No Grafana is set: add url = \"https://<address>\" to deck.toml's {TABLE}."
            ),
            Self::BadUrl(why) => write!(formatter, "The url setting is not usable: {why}."),
            Self::BadSetting(why) => {
                write!(formatter, "A setting in {TABLE} is not usable: {why}.")
            }
            Self::NoToken(why) => write!(formatter, "No token: {why}."),
            Self::Refused(403) => write!(
                formatter,
                "Grafana refused the token (HTTP 403): its service account may not read alerts. \
                 Give the service account the Viewer role."
            ),
            Self::Refused(status) => write!(
                formatter,
                "Grafana refused the token (HTTP {status}). Create a service account token \
                 under Administration > Users and access > Service accounts and put it in \
                 token_file."
            ),
            Self::Offline(why) => write!(formatter, "Grafana can't be reached: {why}."),
            Self::BadCert(why) => write!(
                formatter,
                "Grafana's certificate isn't trusted ({why}). It is checked against the \
                 system's trust store and Mozilla's roots: a certificate from a private CA \
                 needs that CA in the system's trust store."
            ),
            Self::Moved(Some(location)) => write!(
                formatter,
                "Grafana redirects to {location}: set url in {TABLE} to the Grafana address \
                 there. Redirects are not followed, so the token goes only to url."
            ),
            Self::Moved(None) => write!(
                formatter,
                "Grafana answered with a redirect, without saying where to: check url in {TABLE}."
            ),
            Self::BadMatchers(why) => write!(
                formatter,
                "Grafana refused a firing key's matchers (HTTP 400): {why}."
            ),
            Self::NoUid => write!(formatter, "A rule key has no uid setting."),
            Self::NoRule(uid) => write!(
                formatter,
                "Grafana lists no alert rule with the uid {uid} that the token may read."
            ),
            Self::Status(status) => write!(formatter, "Grafana answered HTTP {status}."),
            Self::BadReply(why) => write!(formatter, "Grafana's reply is not usable: {why}."),
        }
    }
}
