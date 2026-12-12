//! deck.toml is the deck. The window reads what it shows from the file and writes
//! back only the values that were edited, in place, so comments, ordering and
//! formatting written by hand survive a save.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{
    config::{Config, KEYS, Key, legacy},
    service::StartAtLogin,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use serde_json::Map;
use toml_edit::{Decor, DocumentMut, Item, Table, Value};

/// The fields of deck.toml that the window edits and Save writes.
#[derive(Clone, Debug)]
pub struct Edits {
    pub keys: [Key; KEYS],
    pub brightness: u8,
    /// Each plugin's settings for all its keys, by plugin UUID:
    /// `[plugins."<uuid>"]`.
    pub plugins: BTreeMap<String, Map<String, serde_json::Value>>,
}

impl Edits {
    pub fn same(&self, other: &Self) -> bool {
        self.brightness == other.brightness
            && self
                .keys
                .iter()
                .zip(&other.keys)
                .all(|(a, b)| same_key(a, b))
            && self
                .plugins
                .keys()
                .chain(other.plugins.keys())
                .all(|uuid| self.plugin(uuid) == other.plugin(uuid))
    }

    /// Plugin `uuid`'s settings for all its keys, when it has any. No table
    /// and an empty one mean the same: none.
    pub fn plugin(&self, uuid: &str) -> Option<&Map<String, serde_json::Value>> {
        self.plugins
            .get(uuid)
            .filter(|settings| !settings.is_empty())
    }
}

/// The switches the window writes as soon as they are flipped, without Save.
#[derive(Clone, Copy, Debug)]
pub enum Switch {
    StartAtLogin,
    ShowMenuBarIcon,
}

/// The position a switch is set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    On,
    Off,
}

impl Switch {
    fn field(self) -> &'static str {
        match self {
            Self::StartAtLogin => "start_at_login",
            Self::ShowMenuBarIcon => "show_menu_bar_icon",
        }
    }
}

pub fn same_key(a: &Key, b: &Key) -> bool {
    format!("{a:?}") == format!("{b:?}")
}

/// The config file as the window last read or wrote it.
pub struct DeckFile {
    pub path: PathBuf,
    /// When this read began or this write finished. A queued read must
    /// never replace a later save, even if parsing the read took longer.
    pub observed: Instant,
    /// The exact contents, to tell whether something else changed the file.
    text: String,
    document: DocumentMut,
    /// The file as the deck uses it.
    pub config: Config,
    pub saved: Edits,
}

/// Why a save did not happen.
#[derive(Debug)]
pub enum SaveError {
    /// The file on disk is no longer what the window loaded.
    ChangedOnDisk,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for SaveError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

impl DeckFile {
    pub fn load(path: &Path) -> Result<Self> {
        let started = Instant::now();
        let text = fs::read_to_string(path).context("read deck config")?;
        Self::parse(path, text, started)
    }

    fn parse(path: &Path, text: String, observed: Instant) -> Result<Self> {
        let document: DocumentMut = text.parse().context("parse deck config")?;
        let config = Config::parse(path, text.as_bytes())?;
        Ok(Self {
            path: path.to_owned(),
            observed,
            text,
            saved: Edits {
                keys: config.keys.clone(),
                brightness: config.brightness,
                plugins: config.plugins.clone(),
            },
            document,
            config,
        })
    }

    /// Whether the file on disk still holds what the window loaded.
    pub fn unchanged_on_disk(&self) -> Result<bool> {
        Ok(fs::read(&self.path).context("read deck config")? == self.text.as_bytes())
    }

    /// Writes `edits`, changing only the values that differ from the file,
    /// and refuses when the file changed since it was loaded.
    pub fn save(&mut self, edits: &Edits) -> Result<(), SaveError> {
        if !self.unchanged_on_disk()? {
            return Err(SaveError::ChangedOnDisk);
        }
        let mut document = self.document.clone();
        if edits.brightness != self.saved.brightness {
            replace_value(
                &mut document["brightness"],
                i64::from(edits.brightness).into(),
            )?;
        }
        for (index, key) in edits.keys.iter().enumerate() {
            if !same_key(key, &self.saved.keys[index]) {
                set_key(&mut document, index, key)?;
            }
        }
        let none = Map::new();
        let uuids: std::collections::BTreeSet<&String> = edits
            .plugins
            .keys()
            .chain(self.saved.plugins.keys())
            .collect();
        for uuid in uuids {
            let (before, after) = (self.saved.plugin(uuid), edits.plugin(uuid));
            if before != after {
                // When the table was built from old top-level fields, write the
                // whole effective table against an empty base so a partial
                // table doesn't hide the remaining top-level field.
                let base = if self.config.t3code_from_top_level && uuid == legacy::T3CODE {
                    &none
                } else {
                    before.unwrap_or(&none)
                };
                set_plugin(&mut document, uuid, base, after.unwrap_or(&none))?;
            }
        }
        self.write(&document)
    }

    /// Writes one switch at once, in place, leaving unsaved edits unsaved;
    /// refuses, like Save, when the file changed since it was loaded.
    pub fn set(&mut self, switch: Switch, turn: Turn) -> Result<(), SaveError> {
        if !self.unchanged_on_disk()? {
            return Err(SaveError::ChangedOnDisk);
        }
        let mut document = self.document.clone();
        let field = switch.field();
        let on = turn == Turn::On;
        match document.get_mut(field) {
            Some(item) => replace_value(item, on.into())?,
            None => document[field] = toml_edit::value(on),
        }
        self.write(&document)
    }

    fn write(&mut self, document: &DocumentMut) -> Result<(), SaveError> {
        let text = document.to_string();
        let mut saved = Self::parse(&self.path, text.clone(), self.observed)?;
        write_atomically(&self.path, &text)?;
        saved.observed = Instant::now();
        *self = saved;
        Ok(())
    }
}

/// Replaces a value, keeping the comments and spacing around it.
fn replace_value(item: &mut Item, mut value: Value) -> Result<()> {
    let old = item
        .as_value_mut()
        .context("deck config value is not a plain value")?;
    *value.decor_mut() = old.decor().clone();
    *old = value;
    Ok(())
}

/// Writes plugin `uuid`'s settings for all its keys, `[plugins."<uuid>"]`,
/// changing only the values that differ from `before`, in place, so the
/// comments and spacing around them survive. A table whose last value goes
/// stays, empty: its header may carry comments, and to the host an empty
/// table and none are the same.
fn set_plugin(
    document: &mut DocumentMut,
    uuid: &str,
    before: &Map<String, serde_json::Value>,
    after: &Map<String, serde_json::Value>,
) -> Result<()> {
    let plugins = document.entry("plugins").or_insert_with(|| {
        // Only the plugin's own table gets a header.
        let mut plugins = Table::new();
        plugins.set_implicit(true);
        Item::Table(plugins)
    });
    let item = plugins
        .as_table_like_mut()
        .context("deck config's plugins is not a table")?
        .entry(uuid)
        .or_insert(Item::Table(Table::new()));
    for name in before.keys().filter(|name| !after.contains_key(*name)) {
        match &mut *item {
            Item::Table(table) => remove_keeping_comments(table, name),
            other => {
                other
                    .as_table_like_mut()
                    .with_context(|| format!("deck config's plugin {uuid} is not a table"))?
                    .remove(name);
            }
        }
    }
    let table = item
        .as_table_like_mut()
        .with_context(|| format!("deck config's plugin {uuid} is not a table"))?;
    for (name, value) in after {
        if before.get(name) == Some(value) {
            continue;
        }
        let new = value
            .serialize(toml_edit::ser::ValueSerializer::new())
            .map_err(|error| anyhow!("write {name} for plugin {uuid}: {error}"))?;
        match table.get_mut(name) {
            Some(item) if item.is_value() => replace_value(item, new)?,
            _ => {
                table.insert(name, Item::Value(new));
            }
        }
    }
    Ok(())
}

/// Removes a value from `table`, such as the document's top level. The
/// comment lines above it, which toml_edit keeps with the key and would drop
/// with it, move to whatever follows.
fn remove_keeping_comments(document: &mut Table, name: &str) {
    let comments = document
        .key(name)
        .and_then(|key| key.leaf_decor().prefix())
        .and_then(|prefix| prefix.as_str())
        .unwrap_or_default()
        .to_owned();
    let next = document
        .iter()
        .skip_while(|(key, _)| *key != name)
        .nth(1)
        .map(|(key, _)| key.to_owned());
    document.remove(name);
    let Some(next) = next.filter(|_| !comments.is_empty()) else {
        return;
    };
    let prepend = |decor: &mut Decor| {
        let own = decor
            .prefix()
            .and_then(|prefix| prefix.as_str())
            .unwrap_or_default();
        decor.set_prefix(format!("{comments}{own}"));
    };
    if matches!(document.get(&next), Some(Item::Value(_))) {
        if let Some(mut key) = document.key_mut(&next) {
            prepend(key.leaf_decor_mut());
        }
        return;
    }
    match document.get_mut(&next) {
        Some(Item::Table(table)) => prepend(table.decor_mut()),
        Some(Item::ArrayOfTables(tables)) => {
            if let Some(table) = tables.get_mut(0) {
                prepend(table.decor_mut());
            }
        }
        _ => {}
    }
}

fn set_key(document: &mut DocumentMut, index: usize, key: &Key) -> Result<()> {
    // The same Serialize the config types derive, so the text loads back.
    let table = toml_edit::ser::to_document(key)
        .map_err(|error| anyhow!("write key {}: {error}", index + 1))?
        .as_table()
        .clone();
    match &mut document["keys"] {
        Item::Value(Value::Array(array)) => {
            ensure!(index < array.len(), "deck config has too few keys");
            let mut inline = table.into_inline_table();
            inline.fmt();
            // Keeps the element's surrounding comments and spacing.
            array.replace(index, inline);
        }
        Item::ArrayOfTables(tables) => {
            let old = tables
                .get_mut(index)
                .context("deck config has too few keys")?;
            // Replace values in place, so a comment on a line that stays
            // (such as `type = …`) survives.
            let gone: Vec<String> = old
                .iter()
                .map(|(name, _)| name.to_owned())
                .filter(|name| !table.contains_key(name))
                .collect();
            for name in gone {
                old.remove(&name);
            }
            for (name, value) in table.iter() {
                if let (Some(item), Some(new)) = (old.get_mut(name), value.as_value())
                    && item.is_value()
                {
                    replace_value(item, new.clone())?;
                    continue;
                }
                old.insert(name, value.clone());
            }
        }
        _ => bail!("deck config keys are not a list"),
    }
    Ok(())
}

/// The layout every new deck starts from, the same file the README points to.
const EXAMPLE: &str = include_str!("../../examples/t3-deck.toml");

/// Writes a new deck.toml with the example layout and its comments. A new
/// directory for it is private to its owner.
pub fn write_default_config(path: &Path, start_at_login: StartAtLogin) -> Result<()> {
    ensure!(!path.exists(), "{} already exists", path.display());
    let directory = path.parent().context("the config path has no directory")?;
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let mut document: DocumentMut = EXAMPLE.parse().context("parse the example deck")?;
    if start_at_login == StartAtLogin::On {
        document["start_at_login"] = toml_edit::value(true);
    }
    write_atomically(path, &document.to_string())
}

/// Writes `deck.toml.new` beside the final target, then renames it over that
/// file, so readers see a complete config and any links stay in place.
pub fn write_atomically(path: &Path, text: &str) -> Result<()> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(error)
            if error.kind() == ErrorKind::NotFound
                && matches!(fs::symlink_metadata(path), Err(error) if error.kind() == ErrorKind::NotFound) =>
        {
            path.to_owned()
        }
        Err(error) => return Err(error).with_context(|| format!("resolve {}", path.display())),
    };
    let path = target.as_path();
    let name = path
        .file_name()
        .context("deck config path has no file name")?;
    let mut temporary = name.to_owned();
    temporary.push(".new");
    let temporary = path.with_file_name(temporary);
    // The new file keeps the old one's permissions.
    let permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let result = fs::write(&temporary, text)
        .and_then(|()| OpenOptions::new().write(true).open(&temporary)?.sync_all())
        .and_then(|()| match permissions {
            Some(permissions) => fs::set_permissions(&temporary, permissions),
            None => Ok(()),
        })
        .and_then(|()| fs::rename(&temporary, path));
    if let Err(error) = result {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup: the write's own error is the one returned"
        )]
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

/// Whether the window can write the final file and replace it in its directory.
pub fn writable(path: &Path) -> bool {
    let Ok(target) = fs::canonicalize(path) else {
        return false;
    };
    let Some(directory) = target.parent() else {
        return false;
    };
    OpenOptions::new().write(true).open(&target).is_ok()
        && fs::metadata(directory).is_ok_and(|meta| !meta.permissions().readonly())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn scratch(name: &str) -> Result<PathBuf> {
        let directory =
            std::env::temp_dir().join(format!("baredeck-window-{name}-{}", std::process::id()));
        if directory.exists() {
            #[cfg(unix)]
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            fs::remove_dir_all(&directory)?;
        }
        fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    #[test]
    fn a_plugin_key_and_its_settings_survive_saving_other_edits() -> Result<()> {
        let directory = scratch("plugin-key")?;
        let path = directory.join("deck.toml");
        let plugin = r#"{ type = "plugin", action = "com.example.net.clients", settings = { site = "default", limit = 5, tags = ["a", "b"], view = { compact = true } } }"#;
        let original = EXAMPLE.replace(r#"{ type = "empty" }"#, plugin);
        ensure!(original.contains(plugin), "the example has an empty key");
        fs::write(&path, &original)?;

        let mut deck = DeckFile::load(&path)?;
        let index = deck
            .saved
            .keys
            .iter()
            .position(
                |key| matches!(key, Key::Plugin { action, .. } if action == "com.example.net.clients"),
            )
            .context("the plugin key loads")?;
        let Key::Plugin { action, settings } = &deck.saved.keys[index] else {
            bail!("the key found above is not a plugin key");
        };
        assert_eq!(action, "com.example.net.clients");
        assert_eq!(
            serde_json::Value::Object(settings.clone()),
            serde_json::json!({ "site": "default", "limit": 5, "tags": ["a", "b"], "view": { "compact": true } })
        );
        let mut edits = deck.saved.clone();
        edits.brightness = 35;
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        assert_eq!(
            fs::read_to_string(&path)?,
            original.replace("brightness = 60", "brightness = 35")
        );
        assert_eq!(
            format!("{:?}", Config::load(&path)?.keys),
            format!("{:?}", edits.keys)
        );
        Ok(())
    }

    fn settings(value: serde_json::Value) -> Map<String, serde_json::Value> {
        match value {
            serde_json::Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    #[test]
    fn plugin_wide_settings_are_written_in_place_keeping_comments() -> Result<()> {
        let directory = scratch("plugin-wide")?;
        let path = directory.join("deck.toml");
        let unifi = "\n# UniFi, for every key.\n[plugins.\"com.divmode.unifi\"]\nconsole = \"https://192.168.1.1\" # the gateway\n# Where the API key is.\napi_key_file = \"~/key\"\nsite = 'default'\n";
        let original = format!("{EXAMPLE}{unifi}");
        fs::write(&path, &original)?;

        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        // Changed, removed and added, and a plugin with no table yet.
        let unifi = edits
            .plugins
            .get_mut("com.divmode.unifi")
            .context("the table loads")?;
        unifi.insert("console".into(), "https://10.0.0.1".into());
        unifi.remove("api_key_file");
        unifi.insert("certificate".into(), "AB:CD".into());
        edits.plugins.insert(
            "com.example.net".into(),
            settings(serde_json::json!({ "limit": 5, "ratio": 0.5, "compact": true })),
        );
        // An unsaved change, as any other edit is.
        assert!(!deck.saved.same(&edits));
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let text = fs::read_to_string(&path)?;
        assert_eq!(
            text,
            format!(
                "{EXAMPLE}\n# UniFi, for every key.\n[plugins.\"com.divmode.unifi\"]\nconsole = \"https://10.0.0.1\" # the gateway\n# Where the API key is.\nsite = 'default'\ncertificate = \"AB:CD\"\n\n[plugins.\"com.example.net\"]\nlimit = 5\nratio = 0.5\ncompact = true\n"
            )
        );
        assert_eq!(Config::load(&path)?.plugins, edits.plugins);
        assert!(deck.saved.same(&edits));

        // Its last value gone, the table stays, empty, and means none.
        let mut cleared = deck.saved.clone();
        cleared.plugins.insert("com.example.net".into(), Map::new());
        deck.save(&cleared).map_err(|error| anyhow!("{error:?}"))?;
        let text = fs::read_to_string(&path)?;
        assert!(text.ends_with("[plugins.\"com.example.net\"]\n"), "{text}");
        let mut without = cleared.clone();
        without.plugins.remove("com.example.net");
        assert!(deck.saved.same(&without));
        Ok(())
    }

    #[test]
    fn a_plugin_keys_typed_settings_load_back_as_saved() -> Result<()> {
        let directory = scratch("typed-settings")?;
        let path = directory.join("deck.toml");
        fs::write(&path, EXAMPLE)?;
        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        // One value of each field type: text, a whole number, a fraction,
        // a switch, a choice and a file.
        let typed = settings(serde_json::json!({
            "site": "default",
            "every": 15,
            "ratio": 0.25,
            "compact": false,
            "kind": "wireless",
            "api_key_file": "~/.config/baredeck/unifi-key",
        }));
        edits.keys[4] = Key::Plugin {
            action: "com.divmode.unifi.clients".into(),
            settings: typed.clone(),
        };
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let Key::Plugin { settings, .. } = &DeckFile::load(&path)?.saved.keys[4] else {
            bail!("key 5 is not a plugin key");
        };
        assert_eq!(*settings, typed);
        assert!(settings["every"].is_i64() && settings["ratio"].is_f64());
        Ok(())
    }

    #[test]
    fn save_changes_only_the_edited_values_and_loads_back() -> Result<()> {
        let directory = scratch("round-trip")?;
        let path = directory.join("deck.toml");
        fs::write(&path, EXAMPLE)?;
        let before = Config::load(&path)?;

        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        edits.keys[0] = Key::Plugin {
            action: "com.example.net.clients".into(),
            settings: settings(serde_json::json!({ "kind": "wired" })),
        };
        edits.keys[14] = Key::Plugin {
            action: "com.example.net.speed".into(),
            settings: Map::new(),
        };
        edits.brightness = 35;
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let text = fs::read_to_string(&path)?;
        // The hand-written comment survives.
        assert!(text.contains("# Five keys per row, left to right."));
        assert!(text.contains(
            r#"{ type = "plugin", action = "com.example.net.clients", settings = { kind = "wired" } },"#
        ));
        assert!(!directory.join("deck.toml.new").exists());
        // Apart from the three edited values, the file is byte for byte what
        // was there.
        let expected = EXAMPLE
            .replace("brightness = 60", "brightness = 35")
            .replace(
                r#"{ type = "plugin", action = "com.divmode.t3code.count", settings = { state = "working" } }"#,
                r#"{ type = "plugin", action = "com.example.net.clients", settings = { kind = "wired" } }"#,
            )
            .replace(
                r#"{ type = "empty" }"#,
                r#"{ type = "plugin", action = "com.example.net.speed" }"#,
            );
        assert_eq!(text, expected);

        let after = Config::load(&path)?;
        assert_eq!(after.brightness, 35);
        assert_eq!(after.plugins, before.plugins);
        assert_eq!(format!("{:?}", after.keys), format!("{:?}", edits.keys));
        Ok(())
    }

    #[test]
    fn a_switch_is_written_at_once_in_place_and_leaves_unsaved_edits_alone() -> Result<()> {
        let directory = scratch("switches")?;
        let path = directory.join("deck.toml");
        fs::write(&path, EXAMPLE)?;
        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        edits.brightness = 20;

        // In the example: replaced where it is, comment and all.
        deck.set(Switch::ShowMenuBarIcon, Turn::Off)
            .map_err(|error| anyhow!("{error:?}"))?;
        // Not in the example: one line added.
        deck.set(Switch::StartAtLogin, Turn::On)
            .map_err(|error| anyhow!("{error:?}"))?;
        let text = fs::read_to_string(&path)?;
        let added: Vec<&str> = text
            .lines()
            .filter(|line| *line == "start_at_login = true")
            .collect();
        assert_eq!(added.len(), 1);
        let without_added: String = text
            .lines()
            .filter(|line| *line != "start_at_login = true")
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(
            without_added,
            EXAMPLE.replace("show_menu_bar_icon = true", "show_menu_bar_icon = false")
        );
        let after = Config::load(&path)?;
        assert!(after.start_at_login);
        assert!(!after.show_menu_bar_icon);
        // The unsaved brightness stays unsaved.
        assert_eq!(after.brightness, 60);
        assert!(!edits.same(&deck.saved));

        let by_hand = text.replace("brightness = 60", "brightness = 80");
        fs::write(&path, &by_hand)?;
        assert!(matches!(
            deck.set(Switch::StartAtLogin, Turn::Off),
            Err(SaveError::ChangedOnDisk)
        ));
        assert_eq!(fs::read_to_string(&path)?, by_hand);
        Ok(())
    }

    #[test]
    fn keys_written_as_tables_keep_their_comments_and_mode() -> Result<()> {
        let directory = scratch("tables")?;
        let path = directory.join("deck.toml");
        let mut original = String::from("brightness = 60\n");
        for key in 0..KEYS {
            original.push_str(&format!(
                "\n# Key {}\n[[keys]]\ntype = \"plugin\" # what it does\naction = \"com.example.net.clients\"\n",
                key + 1
            ));
        }
        fs::write(&path, &original)?;
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        edits.keys[1] = Key::Plugin {
            action: "com.example.net.speed".into(),
            settings: Map::new(),
        };
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let text = fs::read_to_string(&path)?;
        assert!(text.contains(
            "# Key 2\n[[keys]]\ntype = \"plugin\" # what it does\naction = \"com.example.net.speed\"\n"
        ));
        assert_eq!(
            text.matches("action = \"com.example.net.clients\"").count(),
            KEYS - 1
        );
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        let after = Config::load(&path)?;
        assert_eq!(format!("{:?}", after.keys), format!("{:?}", edits.keys));
        Ok(())
    }

    #[test]
    fn save_refuses_when_the_file_changed_on_disk() -> Result<()> {
        let directory = scratch("conflict")?;
        let path = directory.join("deck.toml");
        fs::write(&path, EXAMPLE)?;
        let mut deck = DeckFile::load(&path)?;
        let by_hand = EXAMPLE.replace("brightness = 60", "brightness = 80");
        fs::write(&path, &by_hand)?;

        let mut edits = deck.saved.clone();
        edits.brightness = 20;
        assert!(matches!(deck.save(&edits), Err(SaveError::ChangedOnDisk)));
        assert_eq!(fs::read_to_string(&path)?, by_hand);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn save_follows_the_link_chain_and_leaves_both_links_in_place() -> Result<()> {
        let directory = scratch("linked-save")?;
        let target_directory = directory.join("checkout");
        let link_directory = directory.join("config");
        fs::create_dir(&target_directory)?;
        fs::create_dir(&link_directory)?;
        let path = target_directory.join("deck.toml");
        fs::write(&path, EXAMPLE)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let intermediate = link_directory.join("current.toml");
        let link = link_directory.join("deck.toml");
        symlink("../checkout/deck.toml", &intermediate)?;
        symlink("current.toml", &link)?;

        let mut deck = DeckFile::load(&link)?;
        let mut edits = deck.saved.clone();
        edits.brightness = 35;
        // A save must be able to write beside the target when the directory
        // holding the links cannot be written.
        fs::set_permissions(&link_directory, fs::Permissions::from_mode(0o555))?;
        let can_edit = writable(&link);
        let saved = deck.save(&edits);
        fs::set_permissions(&link_directory, fs::Permissions::from_mode(0o755))?;
        saved.map_err(|error| anyhow!("{error:?}"))?;
        assert!(can_edit);
        assert_eq!(Config::load(&path)?.brightness, 35);
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_link(&link)?, Path::new("current.toml"));
        assert_eq!(
            fs::read_link(&intermediate)?,
            Path::new("../checkout/deck.toml")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn editability_follows_the_target_file_and_its_directory() -> Result<()> {
        let directory = scratch("read-only")?;
        let target_directory = directory.join("checkout");
        fs::create_dir(&target_directory)?;
        let path = target_directory.join("deck.toml");
        fs::write(&path, EXAMPLE)?;
        assert!(writable(&path));

        let link = directory.join("linked.toml");
        symlink(&path, &link)?;
        assert!(writable(&link));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
        assert!(!writable(&path));
        assert!(!writable(&link));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;

        fs::set_permissions(&target_directory, fs::Permissions::from_mode(0o555))?;
        let locked = writable(&path);
        let link_locked = writable(&link);
        fs::set_permissions(&target_directory, fs::Permissions::from_mode(0o755))?;
        assert!(!locked);
        assert!(!link_locked);
        Ok(())
    }

    #[test]
    fn default_config_loads_and_keeps_the_example_comments() -> Result<()> {
        // On a new machine, ~/.config/baredeck does not exist yet.
        let directory = scratch("default")?.join("baredeck");
        let path = directory.join("deck.toml");
        write_default_config(&path, StartAtLogin::On)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("# Five keys per row, left to right."));
        let config = Config::load(&path)?;
        assert_eq!(
            config.plugins[legacy::T3CODE].get("token_file"),
            Some(&serde_json::json!("~/.config/baredeck/token"))
        );
        assert_eq!(config.plugins[legacy::T3CODE].get("origin"), None);
        assert!(!config.t3code_from_top_level);
        assert!(config.start_at_login);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o777,
            0o700
        );
        Ok(())
    }

    const LEGACY_EXAMPLE: &str = include_str!("../../tests/fixtures/legacy-deck.toml");

    #[test]
    fn saving_other_edits_leaves_old_forms_byte_for_byte() -> Result<()> {
        let directory = scratch("legacy-untouched")?;
        let path = directory.join("deck.toml");
        let original = format!(
            "origin = \"http://127.0.0.1:3773\"\n{}",
            LEGACY_EXAMPLE.replace("/path/to/t3-token", "token")
        );
        fs::write(&path, &original)?;

        let mut deck = DeckFile::load(&path)?;
        assert!(deck.config.t3code_from_top_level);
        let mut edits = deck.saved.clone();
        edits.brightness = 35;
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        assert_eq!(
            fs::read_to_string(&path)?,
            original.replace("brightness = 60", "brightness = 35")
        );
        Ok(())
    }

    #[test]
    fn an_edited_old_key_is_written_in_the_new_form() -> Result<()> {
        // Inline keys = [...].
        let directory = scratch("legacy-key-inline")?;
        let path = directory.join("deck.toml");
        fs::write(&path, LEGACY_EXAMPLE)?;
        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        edits.keys[0] = Key::Plugin {
            action: "com.divmode.t3code.count".into(),
            settings: settings(serde_json::json!({ "state": "failed" })),
        };
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let text = fs::read_to_string(&path)?;
        assert_eq!(
            text,
            LEGACY_EXAMPLE.replace(
                r#"{ type = "count", state = "working" }"#,
                r#"{ type = "plugin", action = "com.divmode.t3code.count", settings = { state = "failed" } }"#,
            )
        );
        assert_eq!(Config::load(&path)?.keys, edits.keys);

        // [[keys]] table form with settings, which becomes a sub-table.
        let path = directory.join("tables.toml");
        let mut original = String::from("token_file = \"token\"\nbrightness = 60\n");
        for key in 0..KEYS {
            original.push_str(&format!(
                "\n# Key {}\n[[keys]]\ntype = \"count\" # what it counts\nstate = \"working\"\n",
                key + 1
            ));
        }
        fs::write(&path, &original)?;
        let mut deck = DeckFile::load(&path)?;
        let mut edits = deck.saved.clone();
        edits.keys[1] = Key::Plugin {
            action: "com.divmode.t3code.weekly".into(),
            settings: settings(serde_json::json!({ "provider": "codex" })),
        };
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let text = fs::read_to_string(&path)?;
        assert!(
            text.contains(
                "# Key 2\n[[keys]]\ntype = \"plugin\" # what it counts\naction = \"com.divmode.t3code.weekly\"\nsettings = { provider = \"codex\" }\n"
            ),
            "{text}"
        );
        assert_eq!(text.matches("state = \"working\"").count(), KEYS - 1);
        assert_eq!(Config::load(&path)?.keys, edits.keys);
        Ok(())
    }

    #[test]
    fn editing_t3code_settings_on_an_old_deck_writes_the_whole_table() -> Result<()> {
        let directory = scratch("legacy-settings")?;
        let path = directory.join("deck.toml");
        let original = LEGACY_EXAMPLE.replace("/path/to/t3-token", "token");
        fs::write(&path, &original)?;

        let mut deck = DeckFile::load(&path)?;
        assert!(deck.config.t3code_from_top_level);
        let resolved = std::path::absolute(&path)?
            .parent()
            .context("deck has parent")?
            .join("token")
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow!("non-UTF-8 temp dir"))?;
        assert_eq!(
            deck.saved.plugins[legacy::T3CODE].get("token_file"),
            Some(&serde_json::json!(resolved))
        );

        let mut edits = deck.saved.clone();
        edits
            .plugins
            .get_mut(legacy::T3CODE)
            .context("the built table loads")?
            .insert("origin".into(), "http://127.0.0.1:4000".into());
        deck.save(&edits).map_err(|error| anyhow!("{error:?}"))?;

        let text = fs::read_to_string(&path)?;
        // Old top-level token_file stays for older BareDeck versions.
        assert!(text.contains("token_file = \"token\"\n"), "{text}");
        let table = text
            .split("[plugins.\"com.divmode.t3code\"]")
            .nth(1)
            .context("the plugin table was written")?;
        assert!(
            table.contains("origin = \"http://127.0.0.1:4000\""),
            "{table}"
        );

        // A non-empty table is read alone, so the resolved token_file below
        // comes from the written table, not the old top-level field.
        let reloaded = Config::load(&path)?;
        assert!(!reloaded.t3code_from_top_level);
        assert_eq!(
            serde_json::Value::Object(reloaded.plugins[legacy::T3CODE].clone()),
            serde_json::json!({
                "origin": "http://127.0.0.1:4000",
                "token_file": resolved,
            })
        );
        Ok(())
    }
}
