//! What plugins store with `setSettings` and `setGlobalSettings`, kept in
//! `plugin-state/<uuid>.json` (ADR 0006 decision 4), never in deck.toml.
//!
//! A key's settings are found by deck file, slot and action, so two deck
//! files never share them and a key moved by hand starts afresh. The deck's
//! loop never touches the file: it hands the newest settings over and a
//! blocking task writes them to a temporary file that is renamed into place,
//! so a stalled `open()` (ADR 0004 decision 1) never freezes the keys. Writes
//! that come faster than the disk takes them are coalesced, the newest
//! winning.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One plugin's file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// From `setGlobalSettings`.
    #[serde(default)]
    pub global: Map<String, Value>,
    /// From `setSettings`: by deck file, then by key, `"<slot>.<action>"`.
    #[serde(default)]
    pub keys: BTreeMap<String, BTreeMap<String, Map<String, Value>>>,
}

/// Every plugin's saved settings, shared by the host and the tasks that
/// write them.
#[derive(Clone)]
pub struct Store(Arc<Inner>);

struct Inner {
    directory: Result<PathBuf, String>,
    plugins: Mutex<HashMap<String, Kept>>,
}

#[derive(Default)]
struct Kept {
    /// The newest settings, once read or changed; ahead of the file while
    /// a write is due.
    saved: Option<Saved>,
    /// Whether `saved` has changed since a write last began.
    due: bool,
    /// Whether a task is writing.
    writing: bool,
    /// Whether the last write failed, so a failure is told once in a row.
    failed: bool,
}

impl Store {
    pub fn new(directory: Result<PathBuf>) -> Self {
        Self(Arc::new(Inner {
            directory: directory.map_err(|error| format!("{error:#}")),
            plugins: Mutex::default(),
        }))
    }

    fn kept<T>(&self, uuid: &str, change: impl FnOnce(&mut Kept) -> T) -> T {
        let mut plugins = self
            .0
            .plugins
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        change(plugins.entry(uuid.to_owned()).or_default())
    }

    /// Plugin `uuid`'s settings. Reads its file the first time, so it blocks:
    /// call it off the deck's loop.
    pub fn load(&self, uuid: &str) -> Saved {
        if let Some(saved) = self.kept(uuid, |kept| kept.saved.clone()) {
            return saved;
        }
        // Read without the lock, so `save` never waits on the disk.
        let read = match &self.0.directory {
            Ok(directory) => read(&file(directory, uuid)),
            Err(reason) => Err(anyhow::anyhow!("{reason}")),
        };
        let read = read.unwrap_or_else(|error| {
            eprintln!(
                "BareDeck could not read the settings the plugin {uuid} saved, so it starts \
                 without them: {error:#}"
            );
            Saved::default()
        });
        // A save while reading is newer than the file.
        self.kept(uuid, |kept| kept.saved.get_or_insert(read).clone())
    }

    /// Makes `saved` plugin `uuid`'s settings and has them written. Never
    /// blocks.
    pub fn save(&self, uuid: &str, saved: Saved) {
        let start = self.kept(uuid, |kept| {
            kept.saved = Some(saved);
            kept.due = true;
            !std::mem::replace(&mut kept.writing, true)
        });
        if start {
            let store = self.clone();
            let uuid = uuid.to_owned();
            tokio::task::spawn_blocking(move || store.write(&uuid));
        }
    }

    /// Writes plugin `uuid`'s newest settings until none are due.
    fn write(&self, uuid: &str) {
        loop {
            let next = self.kept(uuid, |kept| {
                if !kept.due {
                    kept.writing = false;
                    return None;
                }
                kept.due = false;
                kept.saved.clone()
            });
            let Some(saved) = next else {
                return;
            };
            let written = match &self.0.directory {
                Ok(directory) => write(directory, uuid, &saved),
                Err(reason) => Err(anyhow::anyhow!("{reason}")),
            };
            let tell = self.kept(uuid, |kept| {
                let tell = written.is_err() && !kept.failed;
                kept.failed = written.is_err();
                tell
            });
            if let (true, Err(error)) = (tell, written) {
                eprintln!("BareDeck could not save the plugin {uuid}'s settings: {error:#}");
            }
        }
    }
}

fn file(directory: &Path, uuid: &str) -> PathBuf {
    directory.join(format!("{uuid}.json"))
}

fn read(path: &Path) -> Result<Saved> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Saved::default()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Writes `saved` beside the file and renames it into place, so the file is
/// always whole. Only the user can read it: plugins keep API keys there.
fn write(directory: &Path, uuid: &str, saved: &Saved) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let path = file(directory, uuid);
    let temporary = directory.join(format!("{uuid}.json.new"));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options
        .open(&temporary)
        .with_context(|| format!("open {}", temporary.display()))?;
    out.write_all(&serde_json::to_vec_pretty(saved)?)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&temporary, &path).with_context(|| format!("replace {}", path.display()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn scratch(name: &str) -> Result<PathBuf> {
        let directory = std::env::temp_dir()
            .join(format!("baredeck-store-{}", std::process::id()))
            .join(name);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a folder left by an earlier run may or may not be there"
        )]
        let _ = fs::remove_dir_all(&directory);
        Ok(directory)
    }

    fn saved(global: Value) -> Saved {
        let Value::Object(global) = global else {
            panic!("an object");
        };
        Saved {
            global,
            keys: BTreeMap::new(),
        }
    }

    /// Waits until the plugin's file holds `expected`.
    async fn written(directory: &Path, uuid: &str, expected: &Saved) -> Result<()> {
        for _ in 0..500 {
            if read(&file(directory, uuid)).ok().as_ref() == Some(expected) {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        anyhow::bail!("the file never held {expected:?}")
    }

    #[tokio::test]
    async fn settings_outlast_the_store_and_only_the_user_can_read_them() -> Result<()> {
        let directory = scratch("outlast")?;
        let store = Store::new(Ok(directory.clone()));
        assert_eq!(store.load("com.example.net"), Saved::default());
        // Faster than the disk: the newest wins.
        for count in 0..50 {
            store.save("com.example.net", saved(json!({ "count": count })));
        }
        let newest = saved(json!({ "count": 49 }));
        written(&directory, "com.example.net", &newest).await?;
        // Another run of BareDeck finds them.
        let again = Store::new(Ok(directory.clone()));
        assert_eq!(again.load("com.example.net"), newest);
        assert_eq!(again.load("com.example.other"), Saved::default());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| -> Result<u32> {
                Ok(fs::metadata(path)?.permissions().mode() & 0o777)
            };
            assert_eq!(mode(&directory)?, 0o700);
            assert_eq!(mode(&file(&directory, "com.example.net"))?, 0o600);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unreadable_file_starts_the_plugin_without_settings() -> Result<()> {
        let directory = scratch("unreadable")?;
        fs::create_dir_all(&directory)?;
        fs::write(file(&directory, "com.example.net"), b"{ not json")?;
        let store = Store::new(Ok(directory.clone()));
        assert_eq!(store.load("com.example.net"), Saved::default());
        // Its next save replaces the broken file.
        let fixed = saved(json!({ "site": "default" }));
        store.save("com.example.net", fixed.clone());
        written(&directory, "com.example.net", &fixed).await
    }
}
