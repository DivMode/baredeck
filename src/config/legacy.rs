//! Read-only alias for deck.toml files written before T3 Code moved into its
//! plugin (ADR 0006 decision 8). Old key types and top-level `origin` and
//! `token_file` fields load as `com.divmode.t3code` plugin keys and settings,
//! and are never written back.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::Key;

/// The T3 Code plugin's UUID, used only by this alias and when saving edits
/// to settings built from old top-level fields.
pub(crate) const T3CODE: &str = "com.divmode.t3code";

/// Every key form a deck.toml may hold: the current `empty` and `plugin`
/// forms, plus the old built-in T3 Code forms, read exactly as before. The
/// variants without fields stay unit variants, which serde lets carry extra
/// fields despite `deny_unknown_fields`, as the old keys did: a deck that
/// loaded before still loads.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum KeyAsWritten {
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
    Plugin {
        action: String,
        #[serde(default)]
        settings: Map<String, Value>,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Count {
    Working,
    Needs,
    Plan,
    Failed,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Provider {
    Codex,
    ClaudeAgent,
    Antigravity,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum SendTemplate {
    Continue,
}

impl From<KeyAsWritten> for Key {
    fn from(written: KeyAsWritten) -> Self {
        let plugin = |suffix: &str, setting: Option<(&str, &str)>| {
            let mut settings = Map::new();
            if let Some((name, value)) = setting {
                settings.insert(name.to_owned(), Value::String(value.to_owned()));
            }
            Self::Plugin {
                action: format!("{T3CODE}.{suffix}"),
                settings,
            }
        };
        match written {
            KeyAsWritten::Empty => Self::Empty,
            KeyAsWritten::Plugin { action, settings } => Self::Plugin { action, settings },
            KeyAsWritten::Count { state } => plugin(
                "count",
                Some((
                    "state",
                    match state {
                        Count::Working => "working",
                        Count::Needs => "needs",
                        Count::Plan => "plan",
                        Count::Failed => "failed",
                    },
                )),
            ),
            KeyAsWritten::Unseen => plugin("unseen", None),
            KeyAsWritten::MostUrgent => plugin("urgent", None),
            KeyAsWritten::Overview => plugin("overview", None),
            KeyAsWritten::WeeklyLimit { provider } => plugin(
                "weekly",
                Some((
                    "provider",
                    match provider {
                        Provider::Codex => "codex",
                        Provider::ClaudeAgent => "claudeAgent",
                        Provider::Antigravity => "antigravity",
                    },
                )),
            ),
            KeyAsWritten::New => plugin("new", None),
            KeyAsWritten::Model => plugin("model", None),
            KeyAsWritten::Effort => plugin("effort", None),
            KeyAsWritten::Send { template } => plugin(
                "send",
                Some((
                    "template",
                    match template {
                        SendTemplate::Continue => "continue",
                    },
                )),
            ),
            KeyAsWritten::Plan => plugin("plan", None),
        }
    }
}

/// Folds old top-level `origin` and `token_file` fields into
/// `[plugins."com.divmode.t3code"]` when that table is absent or empty.
/// Returns `true` when the table was built from them.
pub(super) fn fold_top_level(
    plugins: &mut BTreeMap<String, Map<String, Value>>,
    origin: Option<String>,
    token_file: Option<PathBuf>,
    config_path: &Path,
    home: Option<&OsStr>,
) -> Result<bool> {
    // A non-empty plugin table wins whole; old top-level fields are ignored.
    if plugins.get(T3CODE).is_some_and(|table| !table.is_empty()) {
        return Ok(false);
    }
    if origin.is_none() && token_file.is_none() {
        return Ok(false);
    }
    let mut table = Map::new();
    if let Some(origin) = origin {
        table.insert("origin".to_owned(), Value::String(origin));
    }
    if let Some(token_file) = token_file {
        // An empty path would resolve to the config's directory.
        ensure!(
            !token_file.as_os_str().is_empty(),
            "token_file must name a file"
        );
        let deck = std::path::absolute(config_path).context("resolve deck config path")?;
        let resolved = resolve_token_file(&token_file, &deck, home)?;
        let resolved = resolved
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow!("token_file path must be UTF-8"))?;
        table.insert("token_file".to_owned(), Value::String(resolved));
    }
    plugins.insert(T3CODE.to_owned(), table);
    Ok(true)
}

/// Where an old top-level `token_file` is: `~` and `~/…` are in the home
/// directory, so a deck kept in a shared repository can name it without a
/// user name; any other relative path is beside the config, resolved against
/// the deck's absolute path because the plugin refuses relative paths.
fn resolve_token_file(token_file: &Path, config: &Path, home: Option<&OsStr>) -> Result<PathBuf> {
    if let Ok(rest) = token_file.strip_prefix("~") {
        let home = home.context("token_file starts with ~ but the home directory is unknown")?;
        return Ok(if rest.as_os_str().is_empty() {
            PathBuf::from(home)
        } else {
            Path::new(home).join(rest)
        });
    }
    Ok(match config.parent() {
        Some(directory) => directory.join(token_file),
        None => token_file.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::{Config, KEYS};

    const LEGACY_EXAMPLE: &str = include_str!("../../tests/fixtures/legacy-deck.toml");
    const NEW_EXAMPLE: &str = include_str!("../../examples/t3-deck.toml");

    fn parse_deck(path: &Path, text: &str, home: Option<&OsStr>) -> Result<Config> {
        Config::parse_with_home(path, text.as_bytes(), home)
    }

    fn deck_with(head: &str, first_key: &str) -> String {
        let mut keys = vec![first_key];
        keys.extend(std::iter::repeat_n(r#"{ type = "empty" }"#, KEYS - 1));
        format!("{head}brightness = 60\nkeys = [{}]\n", keys.join(", "))
    }

    /// `path` made absolute, as the alias makes the deck's path: on Windows
    /// `/decks` is on the current drive.
    fn absolute(path: &str) -> Result<PathBuf> {
        Ok(std::path::absolute(path)?)
    }

    /// The T3 Code table's `token_file`, compared as a path so either
    /// separator matches.
    fn token_file(config: &Config) -> Result<PathBuf> {
        config.plugins[T3CODE]["token_file"]
            .as_str()
            .map(PathBuf::from)
            .context("token_file is a string")
    }

    #[test]
    fn old_example_and_table_keys_load_as_plugin_keys() -> Result<()> {
        let path = Path::new("/decks/deck.toml");
        let home = Some(OsStr::new("/Users/me"));
        let legacy = parse_deck(path, LEGACY_EXAMPLE, home)?;
        let modern = parse_deck(path, NEW_EXAMPLE, home)?;

        assert_eq!(legacy.keys, modern.keys);
        assert_eq!(legacy.brightness, modern.brightness);
        assert_eq!(legacy.show_menu_bar_icon, modern.show_menu_bar_icon);
        assert_eq!(
            legacy.plugins.keys().collect::<Vec<_>>(),
            modern.plugins.keys().collect::<Vec<_>>()
        );
        assert_eq!(legacy.plugins[T3CODE].len(), 1);
        assert_eq!(token_file(&legacy)?, absolute("/path/to/t3-token")?);
        assert!(legacy.t3code_from_top_level);
        assert!(!modern.t3code_from_top_level);

        // Old key in [[keys]] table form with a setting.
        let mut tables =
            String::from("brightness = 60\n\n[[keys]]\ntype = \"count\"\nstate = \"needs\"\n");
        for _ in 1..KEYS {
            tables.push_str("\n[[keys]]\ntype = \"empty\"\n");
        }
        let from_tables = parse_deck(path, &tables, home)?;
        assert_eq!(
            from_tables.keys[0],
            Key::Plugin {
                action: "com.divmode.t3code.count".into(),
                settings: serde_json::from_value(json!({ "state": "needs" }))?,
            }
        );
        Ok(())
    }

    #[test]
    fn invalid_old_keys_are_still_refused() -> Result<()> {
        let path = Path::new("/decks/deck.toml");
        for bad in [
            r#"{ type = "count", state = "bogus" }"#,
            r#"{ type = "count", state = "working", extra = 1 }"#,
            r#"{ type = "count" }"#,
            r#"{ type = "weekly-limit" }"#,
            r#"{ type = "weekly-limit", provider = "gemini" }"#,
            r#"{ type = "send", template = "other" }"#,
            r#"{ type = "bogus" }"#,
        ] {
            let text = deck_with("", bad);
            assert!(
                parse_deck(path, &text, None).is_err(),
                "{bad} was silently accepted"
            );
        }
        // A field-less old key always ignored extra fields, so such a deck
        // still loads.
        let config = parse_deck(
            path,
            &deck_with("", r#"{ type = "unseen", extra = true }"#),
            None,
        )?;
        assert_eq!(
            config.keys[0],
            Key::Plugin {
                action: "com.divmode.t3code.unseen".into(),
                settings: Map::new(),
            }
        );
        // Antigravity's weekly-limit key loads in the old form too.
        let config = parse_deck(
            path,
            &deck_with("", r#"{ type = "weekly-limit", provider = "antigravity" }"#),
            None,
        )?;
        assert_eq!(
            config.keys[0],
            Key::Plugin {
                action: "com.divmode.t3code.weekly".into(),
                settings: serde_json::from_value(json!({ "provider": "antigravity" }))?,
            }
        );
        Ok(())
    }

    #[test]
    fn old_token_file_resolves_against_absolute_deck_path_and_home() -> Result<()> {
        let home = Some(OsStr::new("/Users/me"));
        let resolve = |deck: &Path, token: &str, home: Option<&OsStr>| -> Result<String> {
            let text = deck_with(
                &format!("token_file = {token:?}\n"),
                r#"{ type = "empty" }"#,
            );
            let config = parse_deck(deck, &text, home)?;
            assert!(config.t3code_from_top_level);
            Ok(config.plugins[T3CODE]["token_file"]
                .as_str()
                .context("token_file is a string")?
                .to_owned())
        };

        // Relative --config path: resolved against std::path::absolute(deck).
        let relative_deck = Path::new("deck.toml");
        let expected_beside = std::path::absolute(relative_deck)?
            .parent()
            .context("absolute deck has parent")?
            .join("token");
        let beside = resolve(relative_deck, "token", home)?;
        assert!(Path::new(&beside).is_absolute(), "{beside} is relative");
        assert_eq!(Path::new(&beside), expected_beside);

        let abs_deck = Path::new("/decks/deck.toml");
        assert_eq!(
            PathBuf::from(resolve(abs_deck, "~", home)?),
            Path::new("/Users/me")
        );
        assert_eq!(
            PathBuf::from(resolve(abs_deck, "~/x", home)?),
            Path::new("/Users/me/x")
        );
        assert_eq!(
            PathBuf::from(resolve(abs_deck, "/secrets/token", home)?),
            absolute("/secrets/token")?
        );
        // Only `~` itself is home, never `~other`.
        assert_eq!(
            PathBuf::from(resolve(abs_deck, "~other", home)?),
            absolute("/decks/~other")?
        );
        assert_eq!(
            PathBuf::from(resolve(abs_deck, "~other/token", home)?),
            absolute("/decks/~other/token")?
        );
        assert!(resolve(abs_deck, "~/x", None).is_err());
        assert!(resolve(abs_deck, "", home).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = Path::new(OsStr::from_bytes(b"/\xff/deck.toml"));
            assert!(resolve(non_utf8, "token", home).is_err());
        }
        Ok(())
    }

    #[test]
    fn old_origin_moves_into_the_plugin_table_verbatim_unchecked() -> Result<()> {
        let path = Path::new("/decks/deck.toml");
        for origin in [
            "http://localhost:3773",
            "http://192.168.1.2:3773",
            "not a url",
        ] {
            let text = deck_with(&format!("origin = {origin:?}\n"), r#"{ type = "empty" }"#);
            let config = parse_deck(path, &text, None)?;
            assert!(config.t3code_from_top_level);
            assert_eq!(
                Value::Object(config.plugins[T3CODE].clone()),
                json!({ "origin": origin })
            );
        }
        Ok(())
    }

    #[test]
    fn non_empty_plugin_table_wins_whole_over_old_fields() -> Result<()> {
        let path = Path::new("/decks/deck.toml");
        let home = Some(OsStr::new("/Users/me"));

        // Non-empty table ignores old top-level origin and token_file completely.
        let both = format!(
            "{}\n[plugins.\"{T3CODE}\"]\norigin = \"http://127.0.0.1:4000\"\n",
            deck_with(
                "origin = \"http://127.0.0.1:3773\"\ntoken_file = \"\"\n",
                r#"{ type = "empty" }"#
            )
        );
        let config = parse_deck(path, &both, home)?;
        assert!(!config.t3code_from_top_level);
        assert_eq!(
            Value::Object(config.plugins[T3CODE].clone()),
            json!({ "origin": "http://127.0.0.1:4000" })
        );

        // An empty table counts as none, so old top-level fields are used.
        let empty_table = format!(
            "{}\n[plugins.\"{T3CODE}\"]\n",
            deck_with(
                "origin = \"http://127.0.0.1:3773\"\ntoken_file = \"token\"\n",
                r#"{ type = "empty" }"#
            )
        );
        let config = parse_deck(path, &empty_table, home)?;
        assert!(config.t3code_from_top_level);
        assert_eq!(config.plugins[T3CODE].len(), 2);
        assert_eq!(
            config.plugins[T3CODE]["origin"],
            json!("http://127.0.0.1:3773")
        );
        assert_eq!(token_file(&config)?, absolute("/decks/token")?);

        // Neither old fields nor a table: nothing is added.
        let neither = deck_with("", r#"{ type = "empty" }"#);
        let config = parse_deck(path, &neither, home)?;
        assert!(!config.t3code_from_top_level);
        assert!(!config.plugins.contains_key(T3CODE));
        Ok(())
    }
}
