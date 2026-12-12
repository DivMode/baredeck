//! `baredeck.json` (ADR 0006 decision 6): a plugin's settings as typed
//! fields, which the window draws so the user edits them there instead of in
//! deck.toml. It sits beside `manifest.json` in the `.sdPlugin` folder, and
//! only the window reads it, with the plugin list, off its thread.
//!
//! ```json
//! {
//!   "plugin": [ <field>, ... ],
//!   "actions": { "<action UUID>": [ <field>, ... ] }
//! }
//! ```
//!
//! `plugin` holds the fields every key of the plugin shares, written to
//! deck.toml's `[plugins."<uuid>"]`; `actions` holds each action's fields,
//! written to a key's `settings`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::Path,
};

use serde::Deserialize;
use serde_json::Value;

/// The file's name, in the plugin's folder.
pub const FILE: &str = "baredeck.json";

/// The largest `baredeck.json` BareDeck reads.
const MAX_SIZE: u64 = 1024 * 1024;

/// What a plugin's `baredeck.json` describes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fields {
    /// The plugin-wide fields, in `[plugins."<uuid>"]`.
    pub plugin: Vec<Field>,
    /// Each action's fields, in a key's `settings`, by action UUID.
    pub actions: BTreeMap<String, Vec<Field>>,
}

/// One setting, as the window draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// The setting's name in deck.toml.
    pub name: String,
    pub label: String,
    pub help: Option<String>,
    pub placeholder: Option<String>,
    /// What the plugin uses while the setting is not set.
    pub default: Option<Value>,
    pub kind: Kind,
}

/// What a field holds, and so how the window edits it.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Text,
    /// A number, refused outside `min` and `max`.
    Number {
        min: Option<f64>,
        max: Option<f64>,
    },
    Switch,
    Choice(Vec<Choice>),
    /// A path, typed or chosen with the system's file picker.
    File,
    /// A type the window shows and doesn't edit: `secret`, which BareDeck
    /// doesn't take in yet, or one it doesn't know. The type as written.
    ReadOnly(String),
}

/// One of a choice field's options.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub value: Value,
    pub label: String,
}

/// The fields in `folder`'s `baredeck.json`, or why they can't be used;
/// `None` when there is no such file. It reads a file, so it runs off the
/// window's thread.
pub fn read(folder: &Path) -> Option<Result<Fields, String>> {
    let file = match fs::File::open(folder.join(FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => return Some(Err(format!("read {FILE}: {error}"))),
    };
    // Read with a cap, not after checking the size: a pipe, or a link to a
    // device, has no size.
    let mut bytes = Vec::new();
    if let Err(error) = file.take(MAX_SIZE + 1).read_to_end(&mut bytes) {
        return Some(Err(format!("read {FILE}: {error}")));
    }
    if bytes.len() as u64 > MAX_SIZE {
        return Some(Err(format!("{FILE} is over 1 MB")));
    }
    Some(match String::from_utf8(bytes) {
        Ok(text) => parse(&text),
        Err(_) => Err(format!("{FILE} is not UTF-8 text")),
    })
}

/// The fields `text` describes, or why they can't be used.
pub fn parse(text: &str) -> Result<Fields, String> {
    let written: Written = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("parse {FILE}: {error}"))?;
    let plugin = fields(written.plugin).map_err(|reason| format!("plugin: {reason}"))?;
    let actions = written
        .actions
        .into_iter()
        .map(|(action, list)| match fields(list) {
            Ok(list) => Ok((action, list)),
            Err(reason) => Err(format!("actions.\"{action}\": {reason}")),
        })
        .collect::<Result<_, _>>()?;
    Ok(Fields { plugin, actions })
}

#[derive(Deserialize)]
struct Written {
    #[serde(default)]
    plugin: Vec<WrittenField>,
    #[serde(default)]
    actions: BTreeMap<String, Vec<WrittenField>>,
}

#[derive(Deserialize)]
struct WrittenField {
    name: String,
    label: String,
    #[serde(rename = "type")]
    kind: String,
    help: Option<String>,
    placeholder: Option<String>,
    default: Option<Value>,
    options: Option<Vec<WrittenChoice>>,
    min: Option<f64>,
    max: Option<f64>,
}

#[derive(Deserialize)]
struct WrittenChoice {
    value: Value,
    label: String,
}

/// One list of fields, checked: each has a name of its own, and what its
/// type needs.
fn fields(written: Vec<WrittenField>) -> Result<Vec<Field>, String> {
    let mut names = BTreeSet::new();
    written
        .into_iter()
        .map(|field| {
            if field.name.is_empty() {
                return Err("a field has no name".to_owned());
            }
            if !names.insert(field.name.clone()) {
                return Err(format!("two fields are named \"{}\"", field.name));
            }
            let kind = kind(&field).map_err(|reason| format!("\"{}\" {reason}", field.name))?;
            Ok(Field {
                name: field.name,
                label: field.label,
                help: field.help,
                placeholder: field.placeholder,
                default: field.default,
                kind,
            })
        })
        .collect()
}

fn kind(field: &WrittenField) -> Result<Kind, String> {
    Ok(match field.kind.as_str() {
        "text" => Kind::Text,
        "number" => {
            if let (Some(min), Some(max)) = (field.min, field.max)
                && min > max
            {
                return Err(format!("has a min, {min}, over its max, {max}"));
            }
            Kind::Number {
                min: field.min,
                max: field.max,
            }
        }
        "switch" => Kind::Switch,
        "file" => Kind::File,
        "choice" => {
            let options = field.options.as_deref().unwrap_or_default();
            if options.is_empty() {
                return Err("is a choice with no options".to_owned());
            }
            let mut choices: Vec<Choice> = Vec::new();
            for option in options {
                if !matches!(
                    option.value,
                    Value::String(_) | Value::Number(_) | Value::Bool(_)
                ) {
                    return Err(format!(
                        "has an option whose value, {}, is not text, a number or true or false",
                        option.value
                    ));
                }
                if choices.iter().any(|choice| choice.value == option.value) {
                    return Err(format!("has the option {} twice", option.value));
                }
                choices.push(Choice {
                    value: option.value.clone(),
                    label: option.label.clone(),
                });
            }
            if let Some(default) = &field.default
                && !choices.iter().any(|choice| choice.value == *default)
            {
                return Err(format!("has a default, {default}, that is not an option"));
            }
            Kind::Choice(choices)
        }
        other => Kind::ReadOnly(other.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn field(name: &str, label: &str, kind: Kind) -> Field {
        Field {
            name: name.into(),
            label: label.into(),
            help: None,
            placeholder: None,
            default: None,
            kind,
        }
    }

    #[test]
    fn every_type_is_read() -> Result<(), String> {
        let fields = parse(
            &json!({
                "plugin": [
                    { "name": "console", "label": "Console", "type": "text",
                      "placeholder": "https://192.168.1.1", "help": "The console's address." },
                    { "name": "every", "label": "Every", "type": "number", "min": 5, "max": 60, "default": 15 },
                    { "name": "key", "label": "Key file", "type": "file" },
                ],
                "actions": {
                    "com.example.net.clients": [
                        { "name": "compact", "label": "Compact", "type": "switch" },
                        { "name": "kind", "label": "Kind", "type": "choice", "default": "all",
                          "options": [{ "value": "all", "label": "All" }, { "value": 2, "label": "Two" }] },
                    ],
                },
            })
            .to_string(),
        )?;
        let console = Field {
            help: Some("The console's address.".into()),
            placeholder: Some("https://192.168.1.1".into()),
            ..field("console", "Console", Kind::Text)
        };
        let every = Field {
            default: Some(json!(15)),
            ..field(
                "every",
                "Every",
                Kind::Number {
                    min: Some(5.),
                    max: Some(60.),
                },
            )
        };
        let kind = Field {
            default: Some(json!("all")),
            ..field(
                "kind",
                "Kind",
                Kind::Choice(vec![
                    Choice {
                        value: json!("all"),
                        label: "All".into(),
                    },
                    Choice {
                        value: json!(2),
                        label: "Two".into(),
                    },
                ]),
            )
        };
        assert_eq!(
            fields,
            Fields {
                plugin: vec![console, every, field("key", "Key file", Kind::File)],
                actions: BTreeMap::from([(
                    "com.example.net.clients".to_owned(),
                    vec![field("compact", "Compact", Kind::Switch), kind],
                )]),
            }
        );
        // Both lists may be left out.
        assert_eq!(parse("{}")?, Fields::default());
        Ok(())
    }

    #[test]
    fn a_secret_or_unknown_type_is_kept_read_only() -> Result<(), String> {
        let fields = parse(
            &json!({ "plugin": [
                { "name": "token", "label": "Token", "type": "secret" },
                { "name": "colour", "label": "Colour", "type": "colour" },
            ] })
            .to_string(),
        )?;
        assert_eq!(
            fields.plugin,
            [
                field("token", "Token", Kind::ReadOnly("secret".into())),
                field("colour", "Colour", Kind::ReadOnly("colour".into())),
            ]
        );
        Ok(())
    }

    #[test]
    fn a_file_that_cannot_be_used_says_why() {
        let refused = |value: Value| parse(&value.to_string()).expect_err(&value.to_string());
        let cases = [
            (
                json!({ "plugin": [{ "name": "kind", "label": "Kind", "type": "choice" }] }),
                "\"kind\" is a choice with no options",
            ),
            (
                json!({ "actions": { "com.example.net.clients": [
                    { "name": "kind", "label": "Kind", "type": "text" },
                    { "name": "kind", "label": "Kind again", "type": "switch" },
                ] } }),
                "two fields are named \"kind\"",
            ),
            (
                json!({ "plugin": [{ "name": "", "label": "Nameless", "type": "text" }] }),
                "a field has no name",
            ),
            (
                json!({ "plugin": [{ "name": "n", "label": "N", "type": "number", "min": 9, "max": 1 }] }),
                "min, 9, over its max, 1",
            ),
            (
                json!({ "plugin": [{ "name": "k", "label": "K", "type": "choice", "default": "x",
                    "options": [{ "value": "a", "label": "A" }] }] }),
                "default, \"x\", that is not an option",
            ),
            (
                json!({ "plugin": [{ "name": "k", "label": "K", "type": "choice",
                    "options": [{ "value": null, "label": "Nothing" }] }] }),
                "is not text, a number or true or false",
            ),
            (
                json!({ "plugin": [{ "name": "k", "type": "text" }] }),
                "missing field `label`",
            ),
        ];
        for (value, reason) in cases {
            let error = refused(value);
            assert!(error.contains(reason), "{error}");
        }
        let broken = parse("{ \"plugin\": [").expect_err("broken JSON");
        assert!(broken.starts_with("parse baredeck.json"), "{broken}");
    }

    #[test]
    fn a_folder_without_the_file_has_no_fields_and_a_large_one_is_refused() -> Result<(), String> {
        let folder =
            std::env::temp_dir().join(format!("baredeck-fields-read-{}", std::process::id()));
        fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
        let missing = read(&folder);
        fs::write(folder.join(FILE), " ".repeat(1024 * 1024 + 1)).map_err(|e| e.to_string())?;
        let large = read(&folder);
        fs::write(folder.join(FILE), "\u{feff}{}").map_err(|e| e.to_string())?;
        let empty = read(&folder);
        fs::remove_dir_all(&folder).map_err(|error| error.to_string())?;
        assert_eq!(missing, None);
        assert_eq!(large, Some(Err("baredeck.json is over 1 MB".to_owned())));
        assert_eq!(empty, Some(Ok(Fields::default())));
        Ok(())
    }

    /// Each first-party plugin's fields name only actions its manifest
    /// declares: an action renamed in one file and not the other would lose
    /// its fields.
    #[test]
    fn plugins_describe_only_actions_their_manifests_declare() -> Result<(), String> {
        let plugins = [
            (
                "unifi",
                include_str!("../../plugins/unifi/baredeck.json"),
                include_str!("../../plugins/unifi/manifest.json"),
            ),
            (
                "grafana",
                include_str!("../../plugins/grafana/baredeck.json"),
                include_str!("../../plugins/grafana/manifest.json"),
            ),
            (
                "t3code",
                include_str!("../../plugins/t3code/baredeck.json"),
                include_str!("../../plugins/t3code/manifest.json"),
            ),
            (
                "system-monitor",
                include_str!("../../plugins/system-monitor/baredeck.json"),
                include_str!("../../plugins/system-monitor/manifest.json"),
            ),
        ];
        for (plugin, fields, manifest) in plugins {
            let fields = parse(fields)?;
            let manifest: Value =
                serde_json::from_str(manifest).map_err(|error| error.to_string())?;
            let declared: BTreeSet<&str> = manifest["Actions"]
                .as_array()
                .map(|actions| {
                    actions
                        .iter()
                        .filter_map(|action| action["UUID"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            assert!(!fields.actions.is_empty(), "{plugin}");
            // System Monitor is configured entirely per key.
            assert_eq!(
                fields.plugin.is_empty(),
                plugin == "system-monitor",
                "{plugin}"
            );
            for action in fields.actions.keys() {
                assert!(
                    declared.contains(action.as_str()),
                    "{plugin}: {action} is not in manifest.json"
                );
            }
        }
        Ok(())
    }
}
