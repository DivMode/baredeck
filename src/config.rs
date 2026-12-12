use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::deck::RELOAD_INTERVAL;

pub mod legacy;

pub const KEYS: usize = 15;

#[derive(Clone)]
pub struct Config {
    pub brightness: u8,
    /// Whether BareDeck starts at login. The app makes its login item match it
    /// whenever it loads the file; `run` ignores it.
    pub start_at_login: bool,
    /// Whether the app shows its icon in the menu bar or tray; `run` ignores it.
    pub show_menu_bar_icon: bool,
    pub keys: [Key; KEYS],
    /// Each plugin's global settings, by plugin UUID: `[plugins."<uuid>"]`.
    pub plugins: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// True when the T3 Code plugin's table in `plugins` was built from old
    /// top-level `origin` or `token_file` fields rather than written as a
    /// table, so saving an edit to those settings writes the whole effective
    /// table.
    pub t3code_from_top_level: bool,
    /// The deck file this was read from, as an absolute path: plugins' saved
    /// key settings are found by it.
    pub file: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    /// Old top-level T3 Code fields, folded into `[plugins."com.divmode.t3code"]`
    /// by `legacy::fold_top_level` when that table is absent or empty.
    origin: Option<String>,
    token_file: Option<PathBuf>,
    brightness: u8,
    #[serde(default)]
    start_at_login: bool,
    #[serde(default = "shown")]
    show_menu_bar_icon: bool,
    keys: [Key; KEYS],
    #[serde(default)]
    plugins: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
}

fn shown() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case", from = "legacy::KeyAsWritten")]
pub enum Key {
    Empty,
    /// An action of an installed plugin (ADR 0006), with the settings it is
    /// given.
    Plugin {
        action: String,
        #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
        settings: serde_json::Map<String, serde_json::Value>,
    },
}

impl Config {
    #[cfg(test)]
    pub fn load(path: &Path) -> Result<Self> {
        Self::parse(path, &fs::read(path).context("read deck config")?)
    }

    pub fn parse(path: &Path, bytes: &[u8]) -> Result<Self> {
        Self::parse_with_home(path, bytes, env::home_dir().as_deref().map(Path::as_os_str))
    }

    pub(super) fn parse_with_home(
        path: &Path,
        bytes: &[u8],
        home: Option<&std::ffi::OsStr>,
    ) -> Result<Self> {
        let text = std::str::from_utf8(bytes).context("read deck config as UTF-8")?;
        let mut written: Written = toml::from_str(text).context("parse deck config")?;
        ensure!(written.brightness <= 100, "brightness must be in 0..=100");
        let t3code_from_top_level = legacy::fold_top_level(
            &mut written.plugins,
            written.origin,
            written.token_file,
            path,
            home,
        )?;
        // Lexical: it reads nothing from the file system.
        let file = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        Ok(Self {
            brightness: written.brightness,
            start_at_login: written.start_at_login,
            show_menu_bar_icon: written.show_menu_bar_icon,
            keys: written.keys,
            plugins: written.plugins,
            t3code_from_top_level,
            file,
        })
    }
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
pub struct Reading {
    started: Arc<Mutex<Option<Instant>>>,
    refresh: Arc<AtomicBool>,
    reader: Arc<std::sync::OnceLock<thread::Thread>>,
}

impl Reading {
    /// How long the read under way has taken so far.
    pub fn outstanding(&self) -> Option<Duration> {
        let started = *self.started.lock().unwrap_or_else(PoisonError::into_inner);
        started.map(|started| started.elapsed())
    }

    fn set(&self, started: Option<Instant>) {
        *self.started.lock().unwrap_or_else(PoisonError::into_inner) = started;
    }

    /// The window discarded a read that crossed a save. Report the next
    /// state even if another writer restores the discarded bytes meanwhile.
    pub fn refresh(&self) {
        self.refresh.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.get() {
            reader.unpark();
        }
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
                clock.reader.get_or_init(thread::current);
                let mut file = Self { path, last: None };
                let mut shown = None;
                while !send.is_closed() {
                    clock.set(Some(Instant::now()));
                    if clock.refresh.swap(false, Ordering::Relaxed) {
                        file.last = None;
                    }
                    let state = file.next(writable, &mut shown, &mut load);
                    clock.set(None);
                    if let Some(state) = state
                        && send.send(state).is_err()
                    {
                        return;
                    }
                    thread::park_timeout(RELOAD_INTERVAL);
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

#[cfg(test)]
mod tests {
    use super::*;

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
