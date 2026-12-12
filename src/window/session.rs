//! The window's editing rules (ADR 0007), apart from the window: deck.toml as
//! read and whether it can be written, the edits, a write that was refused, a
//! read of deck.toml that waits, the brightness being dragged, and what is
//! typed into a field and not finished. Each operation keeps the rules in
//! order and says what the window does next, so the window draws, holds the
//! text inputs, and turns its events into these calls.
//!
//! - A finished edit (a click, a drop, Clear key, a switch, a value chosen
//!   outright) is written at once, through `DeckFile::save` or `DeckFile::set`.
//! - A write that finds deck.toml changed elsewhere writes nothing, and the
//!   conflict stays until Reload.
//! - What is typed into a field is a draft until Return or leaving its key,
//!   its Settings section, Settings or the window finishes it: until then it
//!   reaches neither the edits, nor the Stream Deck, nor deck.toml.
//! - A read of deck.toml waits while anything here is unwritten, and shows
//!   once nothing is.
//! - The Stream Deck shows deck.toml as read, with the brightness while it is
//!   dragged: never an edit that was refused (#98).
//!
//! Its only file access is `DeckFile::save` and `DeckFile::set`, which check
//! deck.toml is unchanged before they write; every other read of deck.toml
//! happens on the `deck.toml` thread (`ConfigFile::watch`).

use std::mem;

use serde_json::{Map, Value};

use crate::{
    config::{Config, FileState, Key},
    plugin::fields::{Field, Kind},
};

use super::deck::{DeckFile, Edits, SaveError, Switch, Turn};

/// Where a field's value goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The `settings` of the key at `index`, while it is a key of `action`.
    Key { index: usize, action: String },
    /// `[plugins."<uuid>"]`, for all the plugin's keys.
    Plugin(String),
}

/// The fields that Return, or leaving something, finishes.
#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    /// Return in the field with this target and name. A value it refuses
    /// stays in it, with the reason.
    Field(&'a Target, &'a str),
    /// The key at this index, left for another key or none.
    Key(usize),
    /// Plugin `uuid`'s Settings section, left for another section.
    Section(&'a str),
    /// Every field: leaving the deck screen, Settings or the window, or
    /// quitting.
    All,
}

impl Scope<'_> {
    fn includes(&self, target: &Target, name: &str) -> bool {
        match (self, target) {
            (Self::Field(field, field_name), _) => *field == target && *field_name == name,
            (Self::Key(index), Target::Key { index: key, .. }) => index == key,
            (Self::Section(uuid), Target::Plugin(plugin)) => *uuid == plugin.as_str(),
            (Self::All, _) => true,
            _ => false,
        }
    }
}

/// A finished edit, which is written at once.
#[derive(Clone, Debug)]
pub enum Change {
    /// `action` on the key at `index`, with no settings. A key that has that
    /// action already keeps its settings.
    Put { index: usize, action: String },
    /// The key at this index made `empty`.
    Clear(usize),
    /// Two keys swapped, settings and all.
    Swap(usize, usize),
    /// A setting chosen outright, by a switch, a choice or the file picker:
    /// set, or with `None` removed. It replaces what was typed in its field.
    Set {
        target: Target,
        name: String,
        value: Option<Value>,
    },
}

/// Why the last write did not happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// deck.toml changed outside BareDeck.
    ChangedOnDisk,
    /// Any other failure, in words.
    Failed(String),
}

/// What is typed into a field and not finished, or why the field refused a
/// value.
#[derive(Clone, Debug)]
pub struct Draft {
    target: Target,
    name: String,
    /// What is typed and not written; `None` while the field shows what the
    /// edits hold.
    typed: Option<String>,
    /// Why it is not written: a value the field refuses, or a file picker
    /// that failed.
    error: Option<String>,
}

impl Draft {
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Typed, not refused, and not written yet: Return or leaving writes it.
    pub fn unsaved(&self) -> bool {
        self.typed.is_some() && self.error.is_none()
    }
}

/// Whether what the Stream Deck may show (`EditSession::device_config`)
/// changed, so the deck is told it again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Device {
    #[default]
    Same,
    Changed,
}

/// What the window does after an operation.
#[must_use]
#[derive(Default)]
pub struct Next {
    /// Whether to send the deck `device_config()`.
    pub device: Device,
    /// deck.toml as read while the screen was held, to show now that nothing
    /// holds it.
    pub show: Option<FileState<DeckFile>>,
}

/// Whether a switch was written.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flip {
    Written,
    Refused,
}

/// Whether the app can write the deck file (`deck::writable`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Writable,
    ReadOnly,
}

/// A deck file being edited in the window.
pub struct EditSession {
    /// deck.toml as last read or written.
    file: DeckFile,
    writable: bool,
    /// What the window shows: the file with any edit not written, refused
    /// or failed, and the brightness while it is dragged.
    edits: Edits,
    /// deck.toml changed outside this window; writes are refused until it
    /// is reloaded.
    conflict: bool,
    notice: Option<Notice>,
    /// deck.toml as read while something here was unwritten.
    pending: Option<FileState<DeckFile>>,
    /// The brightness slider is held down; its value is in `edits`.
    dragging: bool,
    /// The text, number and file fields the window shows now.
    fields: Vec<(Target, Field)>,
    drafts: Vec<Draft>,
}

impl EditSession {
    pub fn new(file: DeckFile, access: Access) -> Self {
        Self {
            edits: file.saved.clone(),
            file,
            writable: access == Access::Writable,
            conflict: false,
            notice: None,
            pending: None,
            dragging: false,
            fields: Vec::new(),
            drafts: Vec::new(),
        }
    }

    /// deck.toml as read, shown in place of what this session showed:
    /// anything unwritten here goes. The notice stays while the read shows
    /// the same deck, as BareDeck's own write read back does.
    pub fn show(&mut self, file: DeckFile, access: Access) {
        let notice = self.notice.take().filter(|_| shows_same(&self.file, &file));
        let fields = mem::take(&mut self.fields);
        *self = Self {
            notice,
            fields,
            ..Self::new(file, access)
        };
    }

    pub fn file(&self) -> &DeckFile {
        &self.file
    }

    pub fn writable(&self) -> bool {
        self.writable
    }

    /// What the window shows of the deck.
    pub fn edits(&self) -> &Edits {
        &self.edits
    }

    pub fn conflict(&self) -> bool {
        self.conflict
    }

    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    /// Whether Reload from file is offered: an edit is left unwritten, so it
    /// can always be discarded.
    pub fn offers_reload(&self) -> bool {
        self.conflict || !self.edits.same(&self.file.saved)
    }

    pub fn dragging(&self) -> bool {
        self.dragging
    }

    /// Whether a read of deck.toml waits rather than show: something here is
    /// unwritten (an edit, a drag, or a draft).
    pub fn holds_screen(&self) -> bool {
        !self.edits.same(&self.file.saved)
            || self.dragging
            || self.drafts.iter().any(|draft| draft.typed.is_some())
    }

    /// What the Stream Deck may show: deck.toml as read, with the brightness
    /// while it is dragged. An edit that was not written stays in the window
    /// (#98).
    pub fn device_config(&self) -> Config {
        let mut config = self.file.config.clone();
        if self.dragging {
            config.brightness = self.edits.brightness;
        }
        config
    }

    /// The settings `target` names, in the edits.
    pub fn settings(&self, target: &Target) -> Option<&Map<String, Value>> {
        match target {
            Target::Key { index, action } => match &self.edits.keys[*index] {
                Key::Plugin {
                    action: now,
                    settings,
                } if now == action => Some(settings),
                _ => None,
            },
            Target::Plugin(uuid) => self.edits.plugins.get(uuid),
        }
    }

    pub fn draft(&self, target: &Target, name: &str) -> Option<&Draft> {
        self.drafts
            .iter()
            .find(|draft| draft.target == *target && draft.name == name)
    }

    /// What field `name` of `target` shows: what is typed, or else what the
    /// edits hold.
    pub fn text(&self, target: &Target, name: &str) -> String {
        match self
            .draft(target, name)
            .and_then(|draft| draft.typed.clone())
        {
            Some(typed) => typed,
            None => self.saved_text(target, name),
        }
    }

    fn saved_text(&self, target: &Target, name: &str) -> String {
        self.settings(target)
            .and_then(|settings| settings.get(name))
            .map(shown)
            .unwrap_or_default()
    }

    /// The text, number and file fields the window shows now. A draft whose
    /// field is no longer shown goes; one whose field is described anew (a
    /// plugin update) stays, as drafts are kept by target and name, but loses
    /// a reason the old description gave.
    pub fn show_fields(&mut self, shown: Vec<(Target, Field)>) {
        fn described<'a>(fields: &'a [(Target, Field)], draft: &Draft) -> Option<&'a Field> {
            fields
                .iter()
                .find(|(target, field)| *target == draft.target && field.name == draft.name)
                .map(|(_, field)| field)
        }
        let before = &self.fields;
        self.drafts.retain_mut(|draft| {
            let now = described(&shown, draft);
            if now.is_none() {
                return false;
            }
            if now != described(before, draft) {
                draft.error = None;
            }
            draft.typed.is_some() || draft.error.is_some()
        });
        self.fields = shown;
    }

    /// Text typed into a field: kept as its draft only.
    pub fn type_into(&mut self, target: &Target, name: &str, text: String) -> Next {
        let typed = (text != self.saved_text(target, name)).then_some(text);
        self.put_draft(target, name, typed, None);
        self.next(Device::Same)
    }

    /// The file picker beside a field could not give a path, and why.
    pub fn field_error(&mut self, target: &Target, name: &str, error: String) {
        if !self.shows(target, name) {
            return;
        }
        let typed = self
            .draft(target, name)
            .and_then(|draft| draft.typed.clone());
        self.put_draft(target, name, typed, Some(error));
    }

    /// Return in a field, or leaving its key, section, Settings or the
    /// window: each draft in `scope` is checked and, if the field takes it,
    /// written at once. A value the field refuses keeps its reason on Return;
    /// left behind, it goes, and the field shows what the edits hold again,
    /// so nothing waits where it is no longer seen. Focus moving within the
    /// window finishes nothing: GPUI reports focus loss when the window only
    /// deactivates, misses it on the click that brings the window back, and
    /// a replaced window looks like one.
    pub fn finish(&mut self, scope: Scope<'_>) -> Next {
        let finishing: Vec<(Target, String)> = match scope {
            Scope::Field(target, name) => vec![(target.clone(), name.to_owned())],
            _ => self
                .drafts
                .iter()
                .filter(|draft| draft.typed.is_some() && scope.includes(&draft.target, &draft.name))
                .map(|draft| (draft.target.clone(), draft.name.clone()))
                .collect(),
        };
        let mut device = Device::Same;
        for (target, name) in &finishing {
            if self.finish_field(target, name) == Device::Changed {
                device = Device::Changed;
            }
        }
        if !matches!(scope, Scope::Field(..)) {
            self.drafts.retain(|draft| {
                draft.typed.is_none() || !scope.includes(&draft.target, &draft.name)
            });
        }
        self.next(device)
    }

    fn finish_field(&mut self, target: &Target, name: &str) -> Device {
        if !self.writable {
            // Read-only now: what is typed can't be written and goes.
            return self.discard();
        }
        let Some(range) = self
            .fields
            .iter()
            .find(|(shown, field)| shown == target && field.name == name)
            .map(|(_, field)| match field.kind {
                Kind::Number { min, max } => Some((min, max)),
                _ => None,
            })
        else {
            return Device::Same;
        };
        let text = self.text(target, name);
        let parsed = match range {
            Some((min, max)) => number(&text, min, max),
            None => Ok((!text.is_empty()).then(|| Value::String(text.clone()))),
        };
        match parsed {
            Ok(value) => {
                self.put_draft(target, name, None, None);
                if self.set_setting(target, name, value) {
                    self.write()
                } else {
                    Device::Same
                }
            }
            Err(reason) => {
                self.put_draft(target, name, Some(text), Some(reason));
                Device::Same
            }
        }
    }

    /// A finished edit, written to deck.toml at once.
    pub fn edit(&mut self, change: Change) -> Next {
        if !self.writable {
            return Next::default();
        }
        match change {
            Change::Put { index, action } => {
                // The key has this action already: it keeps its settings.
                if matches!(&self.edits.keys[index], Key::Plugin { action: now, .. } if *now == action)
                {
                    return self.next(Device::Same);
                }
                self.edits.keys[index] = Key::Plugin {
                    action,
                    settings: Map::new(),
                };
            }
            Change::Clear(index) => self.edits.keys[index] = Key::Empty,
            Change::Swap(from, to) => self.edits.keys.swap(from, to),
            Change::Set {
                target,
                name,
                value,
            } => {
                self.put_draft(&target, &name, None, None);
                if !self.set_setting(&target, &name, value) {
                    return self.next(Device::Same);
                }
            }
        }
        let device = self.write();
        self.next(device)
    }

    /// A switch, written to deck.toml as soon as it is flipped, leaving any
    /// edit not written as it is.
    pub fn flip(&mut self, switch: Switch) -> Flip {
        if !self.writable {
            return Flip::Refused;
        }
        let on = match switch {
            Switch::StartAtLogin => self.file.config.start_at_login,
            Switch::ShowMenuBarIcon => self.file.config.show_menu_bar_icon,
        };
        let turn = if on { Turn::Off } else { Turn::On };
        match self.file.set(switch, turn) {
            Ok(()) => {
                if self.edits.same(&self.file.saved) {
                    self.conflict = false;
                    self.notice = None;
                    // The file is now what this window wrote.
                    self.pending = None;
                }
                Flip::Written
            }
            Err(SaveError::ChangedOnDisk) => {
                self.conflict = true;
                self.notice = Some(Notice::ChangedOnDisk);
                Flip::Refused
            }
            Err(SaveError::Failed(error)) => {
                self.notice = Some(Notice::Failed(format!(
                    "Could not change deck.toml: {error:#}"
                )));
                Flip::Refused
            }
        }
    }

    /// The mouse goes down on the brightness slider, at `at` when the slider
    /// can tell: the Stream Deck shows it, and deck.toml is not written yet.
    pub fn begin_drag(&mut self, at: Option<u8>) -> Next {
        if !self.writable {
            return Next::default();
        }
        self.dragging = true;
        let moved = self.preview(at);
        // A brightness whose write was refused shows on the Stream Deck once
        // dragging, even before the slider moves.
        let device =
            if moved == Device::Changed || self.edits.brightness != self.file.config.brightness {
                Device::Changed
            } else {
                Device::Same
            };
        self.next(device)
    }

    /// The slider is dragged to `at`: the Stream Deck shows it.
    pub fn drag(&mut self, at: Option<u8>) -> Next {
        if !self.dragging {
            return Next::default();
        }
        let device = self.preview(at);
        self.next(device)
    }

    /// The mouse is released at `at`, or, with `None`, the drag ends where it
    /// is, as when the window closes: deck.toml is written, and the Stream
    /// Deck shows deck.toml again, whether the write went through or was
    /// refused.
    pub fn end_drag(&mut self, at: Option<u8>) -> Next {
        if !self.dragging {
            return Next::default();
        }
        self.dragging = false;
        self.preview(at);
        self.write();
        // End the host's preview even if we dragged back to the saved value.
        self.next(Device::Changed)
    }

    fn preview(&mut self, at: Option<u8>) -> Device {
        match at {
            Some(brightness) if self.writable && self.edits.brightness != brightness => {
                self.edits.brightness = brightness;
                Device::Changed
            }
            _ => Device::Same,
        }
    }

    /// A read of deck.toml from the `deck.toml` thread: shown at once,
    /// unless that would discard something unwritten here. Its writability
    /// counts at once: a deck that became read-only (a rebuild linked it into
    /// the Nix store) can't take what is unwritten, so that goes and the file
    /// shows, rather than waiting for a write that will never come.
    ///
    /// Returns the read to show now, or `None` while it waits; `release`
    /// gives it once nothing holds it.
    #[must_use]
    pub fn outside_change(&mut self, state: FileState<DeckFile>) -> Option<FileState<DeckFile>> {
        if !self.holds_screen() {
            self.pending = None;
            return Some(state);
        }
        if let FileState::Loaded { writable, .. } = &state {
            self.writable = *writable;
        }
        self.pending = Some(state);
        if !self.writable {
            self.discard();
            return self.release();
        }
        None
    }

    /// The read of deck.toml that waited, once nothing holds it.
    pub fn release(&mut self) -> Option<FileState<DeckFile>> {
        if self.holds_screen() {
            None
        } else {
            self.pending.take()
        }
    }

    /// Reload from file: discards whatever is unwritten and shows deck.toml
    /// as the `deck.toml` thread last read it, or as it next reads it.
    pub fn reload(&mut self) -> Next {
        let device = self.discard();
        self.conflict = false;
        self.notice = None;
        self.next(device)
    }

    /// Drops what is unwritten: the edits, the drafts and a drag.
    fn discard(&mut self) -> Device {
        self.edits = self.file.saved.clone();
        self.drafts.clear();
        self.dragging = false;
        Device::Changed
    }

    /// Writes the edits through `DeckFile::save`, or says why not. A failed
    /// write leaves the edit shown until the next write or a reload.
    fn write(&mut self) -> Device {
        if !self.writable {
            // The file became read-only under an unfinished edit.
            return self.discard();
        }
        if self.edits.same(&self.file.saved) {
            // Nothing is left unwritten, so a failed write's notice is stale.
            if !self.conflict {
                self.notice = None;
            }
            return Device::Same;
        }
        match self.file.save(&self.edits) {
            Err(SaveError::ChangedOnDisk) => {
                self.conflict = true;
                self.notice = Some(Notice::ChangedOnDisk);
                Device::Same
            }
            Err(SaveError::Failed(error)) => {
                self.notice = Some(Notice::Failed(format!("Could not save: {error:#}")));
                Device::Same
            }
            Ok(()) => {
                self.edits = self.file.saved.clone();
                self.conflict = false;
                self.notice = None;
                // The file is now what this window wrote, newer than any read
                // that waited.
                self.pending = None;
                Device::Changed
            }
        }
    }

    fn next(&mut self, device: Device) -> Next {
        Next {
            device,
            show: self.release(),
        }
    }

    /// Sets or, with `None`, removes setting `name` of `target` in the edits;
    /// false when that changes nothing.
    fn set_setting(&mut self, target: &Target, name: &str, value: Option<Value>) -> bool {
        let settings = match target {
            Target::Key { index, action } => match &mut self.edits.keys[*index] {
                Key::Plugin {
                    action: now,
                    settings,
                } if now == action => settings,
                _ => return false,
            },
            Target::Plugin(uuid) => self.edits.plugins.entry(uuid.clone()).or_default(),
        };
        if settings.get(name) == value.as_ref() {
            return false;
        }
        match value {
            Some(value) => {
                settings.insert(name.to_owned(), value);
            }
            None => {
                settings.remove(name);
            }
        }
        true
    }

    fn shows(&self, target: &Target, name: &str) -> bool {
        self.fields
            .iter()
            .any(|(shown, field)| shown == target && field.name == name)
    }

    /// Keeps what is typed into field `name` of `target`, and why it is not
    /// written; with neither, the field shows what the edits hold.
    fn put_draft(
        &mut self,
        target: &Target,
        name: &str,
        typed: Option<String>,
        error: Option<String>,
    ) {
        self.drafts
            .retain(|draft| !(draft.target == *target && draft.name == name));
        if typed.is_some() || error.is_some() {
            self.drafts.push(Draft {
                target: target.clone(),
                name: name.to_owned(),
                typed,
                error,
            });
        }
    }
}

/// Whether two reads of deck.toml show the same deck and switches.
fn shows_same(a: &DeckFile, b: &DeckFile) -> bool {
    a.saved.same(&b.saved)
        && a.config.start_at_login == b.config.start_at_login
        && a.config.show_menu_bar_icon == b.config.show_menu_bar_icon
}

/// A setting as a field shows it: text as it is, anything else as JSON.
pub fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The largest whole number a float holds exactly, 2^53.
const EXACT: f64 = 9_007_199_254_740_992.;

/// What a number field's `text` sets: nothing when it is empty, a whole
/// number as an integer and any other as a float; or why it can't be used.
fn number(text: &str, min: Option<f64>, max: Option<f64>) -> Result<Option<Value>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let not_a_number = || format!("“{text}” is not a number.");
    let number: f64 = text.parse().map_err(|_| not_a_number())?;
    // Rust reads "inf" and "NaN" as numbers; TOML and JSON can't hold them.
    if !number.is_finite() {
        return Err(not_a_number());
    }
    if let Some(min) = min.filter(|min| number < *min) {
        return Err(format!("It must be at least {min}."));
    }
    if let Some(max) = max.filter(|max| number > *max) {
        return Err(format!("It must be at most {max}."));
    }
    Ok(Some(if let Ok(whole) = text.parse::<i64>() {
        Value::from(whole)
    } else if number.fract() == 0. && number.abs() <= EXACT {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a whole number no larger than 2^53 converts exactly"
        )]
        Value::from(number as i64)
    } else {
        Value::from(number)
    }))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
    };

    use serde_json::json;

    use super::*;
    use crate::{service::StartAtLogin, window::deck};

    /// An action of a plugin that need not be installed: the session never
    /// looks plugins up.
    const ACTION: &str = "com.example.net.clients";
    const PLUGIN: &str = "com.example.net";
    /// Key 1 of the default deck, with `settings = { state = "working" }`.
    const COUNT: &str = "com.divmode.t3code.count";

    /// The default deck, written by BareDeck's own code to deck.toml in a
    /// fresh directory, and a session on it as the `deck.toml` thread first
    /// reads it.
    fn scratch(name: &str) -> (PathBuf, EditSession) {
        let directory =
            std::env::temp_dir().join(format!("baredeck-session-{name}-{}", std::process::id()));
        if directory.exists() {
            fs::remove_dir_all(&directory).expect("clear the scratch directory");
        }
        let path = directory.join("deck.toml");
        deck::write_default_config(&path, StartAtLogin::Off).expect("write the scratch deck");
        let session = EditSession::new(read(&path), Access::Writable);
        (path, session)
    }

    /// deck.toml as it is on disk now.
    fn read(path: &Path) -> DeckFile {
        DeckFile::load(path).expect("load the deck")
    }

    /// A read from the `deck.toml` thread.
    fn loaded(path: &Path, access: Access) -> FileState<DeckFile> {
        FileState::Loaded {
            file: read(path),
            writable: access == Access::Writable,
        }
    }

    /// deck.toml edited outside BareDeck: `from` replaced by `to`.
    fn edit_elsewhere(path: &Path, from: &str, to: &str) -> String {
        let text = fs::read_to_string(path).expect("read the deck");
        assert!(text.contains(from), "deck.toml has no {from}");
        let edited = text.replacen(from, to, 1);
        fs::write(path, &edited).expect("edit deck.toml outside BareDeck");
        edited
    }

    fn field(name: &str, kind: Kind) -> Field {
        Field {
            name: name.to_owned(),
            label: name.to_owned(),
            help: None,
            placeholder: None,
            default: None,
            kind,
        }
    }

    /// Setting `name` of `target` among `keys` and `plugins`.
    fn setting(
        keys: &[Key],
        plugins: &BTreeMap<String, Map<String, Value>>,
        target: &Target,
        name: &str,
    ) -> Option<Value> {
        match target {
            Target::Key { index, action } => match &keys[*index] {
                Key::Plugin {
                    action: now,
                    settings,
                } if now == action => settings.get(name).cloned(),
                _ => None,
            },
            Target::Plugin(uuid) => plugins
                .get(uuid)
                .and_then(|settings| settings.get(name).cloned()),
        }
    }

    /// Setting `name` of `target` as the window's edits, the Stream Deck and
    /// deck.toml on disk hold it.
    fn everywhere(
        session: &EditSession,
        path: &Path,
        target: &Target,
        name: &str,
    ) -> [Option<Value>; 3] {
        let device = session.device_config();
        let disk = read(path).saved;
        [
            setting(
                &session.edits().keys,
                &session.edits().plugins,
                target,
                name,
            ),
            setting(&device.keys, &device.plugins, target, name),
            setting(&disk.keys, &disk.plugins, target, name),
        ]
    }

    #[test]
    fn a_finished_edit_is_written_at_once() {
        type Holds = fn(&Edits) -> bool;
        let rows: [(&str, Change, Holds); 5] = [
            (
                "an action put on a key",
                Change::Put {
                    index: 14,
                    action: ACTION.into(),
                },
                |saved| matches!(&saved.keys[14], Key::Plugin { action, settings } if action == ACTION && settings.is_empty()),
            ),
            ("Clear key", Change::Clear(0), |saved| {
                saved.keys[0] == Key::Empty
            }),
            ("two keys swapped", Change::Swap(0, 14), |saved| {
                saved.keys[0] == Key::Empty
                    && matches!(&saved.keys[14], Key::Plugin { action, settings } if action == COUNT && settings.get("state") == Some(&json!("working")))
            }),
            (
                "a key's choice",
                Change::Set {
                    target: Target::Key {
                        index: 0,
                        action: COUNT.into(),
                    },
                    name: "state".into(),
                    value: Some(json!("needs")),
                },
                |saved| matches!(&saved.keys[0], Key::Plugin { settings, .. } if settings.get("state") == Some(&json!("needs"))),
            ),
            (
                "a plugin's switch",
                Change::Set {
                    target: Target::Plugin(PLUGIN.into()),
                    name: "compact".into(),
                    value: Some(json!(true)),
                },
                |saved| saved.plugins[PLUGIN].get("compact") == Some(&json!(true)),
            ),
        ];
        for (number, (name, change, holds)) in rows.into_iter().enumerate() {
            let (path, mut session) = scratch(&format!("finished-{number}"));
            let next = session.edit(change);
            let disk = read(&path);
            assert!(holds(&disk.saved), "{name}: deck.toml is {:?}", disk.saved);
            assert_eq!(next.device, Device::Changed, "{name}");
            assert!(session.edits().same(&disk.saved), "{name}");
            assert!(!session.holds_screen(), "{name}");
            assert_eq!(
                session.device_config().keys,
                disk.config.keys,
                "{name}: the Stream Deck shows what was written"
            );
        }

        // A switch, through `DeckFile::set`.
        let (path, mut session) = scratch("finished-switch");
        assert!(read(&path).config.show_menu_bar_icon);
        assert_eq!(session.flip(Switch::ShowMenuBarIcon), Flip::Written);
        assert!(!read(&path).config.show_menu_bar_icon);
        assert!(!session.file().config.show_menu_bar_icon);
    }

    #[test]
    fn an_outside_change_is_never_overwritten_and_reload_clears_the_conflict() {
        let (path, mut session) = scratch("conflict");
        let elsewhere = edit_elsewhere(&path, "brightness = 60", "brightness = 80");

        // Each kind of write is refused, and writes nothing.
        let put = session.edit(Change::Put {
            index: 14,
            action: ACTION.into(),
        });
        assert_eq!(put.device, Device::Same);
        assert_eq!(session.flip(Switch::ShowMenuBarIcon), Flip::Refused);
        let begun = session.begin_drag(Some(20));
        assert_eq!(begun.device, Device::Changed);
        let released = session.end_drag(Some(20));
        assert_eq!(released.device, Device::Changed);
        assert_eq!(fs::read_to_string(&path).expect("read the deck"), elsewhere);
        assert!(session.conflict());
        assert_eq!(session.notice(), Some(&Notice::ChangedOnDisk));
        assert!(session.offers_reload());
        // The refused edits stay shown.
        assert!(
            matches!(&session.edits().keys[14], Key::Plugin { action, .. } if action == ACTION)
        );
        assert_eq!(session.edits().brightness, 20);

        // The read of the outside change waits for Reload.
        assert!(
            session
                .outside_change(loaded(&path, Access::Writable))
                .is_none()
        );
        assert!(session.release().is_none());
        let reloaded = session.reload();
        assert_eq!(reloaded.device, Device::Changed);
        let Some(FileState::Loaded { file, writable }) = reloaded.show else {
            panic!("Reload shows the read that waited");
        };
        assert!(writable);
        assert_eq!(file.config.brightness, 80);
        assert!(!session.conflict());
        assert_eq!(session.notice(), None);
        session.show(file, Access::Writable);
        assert_eq!(session.edits().brightness, 80);
        assert_eq!(session.edits().keys[14], Key::Empty);
        assert!(!session.offers_reload());

        // Reload before the outside change is read: the conflict goes, and
        // the read then shows at once.
        let (path, mut session) = scratch("conflict-unread");
        edit_elsewhere(&path, "brightness = 60", "brightness = 80");
        let refused = session.edit(Change::Clear(0));
        assert!(refused.show.is_none());
        assert!(session.conflict());
        let reloaded = session.reload();
        assert!(reloaded.show.is_none());
        assert!(!session.conflict() && !session.holds_screen());
        assert!(
            session
                .outside_change(loaded(&path, Access::Writable))
                .is_some()
        );
    }

    /// Whether leaving a scope finishes a draft.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Finishes {
        Yes,
        No,
    }

    #[test]
    fn a_draft_reaches_nothing_until_return_or_leaving_its_scope() {
        let plugin = Target::Plugin(PLUGIN.into());
        let key = Target::Key {
            index: 14,
            action: ACTION.into(),
        };
        let other = Target::Plugin("com.example.other".into());
        // Which scopes finish a draft in the plugin's Console field and in
        // key 15's Site field, and which leave it.
        let rows = [
            (
                &plugin,
                "console",
                Scope::Field(&plugin, "console"),
                Finishes::Yes,
            ),
            (&plugin, "console", Scope::Section(PLUGIN), Finishes::Yes),
            (&plugin, "console", Scope::All, Finishes::Yes),
            (
                &plugin,
                "console",
                Scope::Field(&plugin, "site"),
                Finishes::No,
            ),
            (
                &plugin,
                "console",
                Scope::Field(&other, "console"),
                Finishes::No,
            ),
            (
                &plugin,
                "console",
                Scope::Section("com.example.other"),
                Finishes::No,
            ),
            (&plugin, "console", Scope::Key(14), Finishes::No),
            (&key, "site", Scope::Field(&key, "site"), Finishes::Yes),
            (&key, "site", Scope::Key(14), Finishes::Yes),
            (&key, "site", Scope::All, Finishes::Yes),
            (&key, "site", Scope::Key(0), Finishes::No),
            (&key, "site", Scope::Section(PLUGIN), Finishes::No),
        ];
        for (number, (target, name, scope, finishes)) in rows.into_iter().enumerate() {
            let row = format!("{name} left by {scope:?}");
            let (path, mut session) = scratch(&format!("draft-{number}"));
            let put = session.edit(Change::Put {
                index: 14,
                action: ACTION.into(),
            });
            assert_eq!(put.device, Device::Changed);
            session.show_fields(vec![
                (plugin.clone(), field("console", Kind::Text)),
                (key.clone(), field("site", Kind::Text)),
            ]);
            let typed = session.type_into(target, name, "lab".into());
            assert!(typed.show.is_none());
            assert_eq!(session.text(target, name), "lab");
            assert!(session.draft(target, name).is_some_and(Draft::unsaved));
            assert_eq!(
                everywhere(&session, &path, target, name),
                [None, None, None],
                "{row}"
            );
            assert!(session.holds_screen(), "{row}");

            let left = session.finish(scope);
            match finishes {
                Finishes::Yes => {
                    assert_eq!(left.device, Device::Changed, "{row}");
                    assert_eq!(
                        everywhere(&session, &path, target, name),
                        [Some(json!("lab")), Some(json!("lab")), Some(json!("lab"))],
                        "{row}"
                    );
                    assert!(session.draft(target, name).is_none(), "{row}");
                    assert!(!session.holds_screen(), "{row}");
                }
                Finishes::No => {
                    assert_eq!(left.device, Device::Same, "{row}");
                    assert_eq!(
                        everywhere(&session, &path, target, name),
                        [None, None, None],
                        "{row}"
                    );
                    assert_eq!(session.text(target, name), "lab", "{row}");
                    assert!(session.holds_screen(), "{row}");
                }
            }
        }
    }

    #[test]
    fn a_refused_number_keeps_its_error_on_return_and_goes_on_leaving() {
        let plugin = Target::Plugin(PLUGIN.into());
        let every = || {
            field(
                "every",
                Kind::Number {
                    min: Some(5.),
                    max: Some(60.),
                },
            )
        };
        let rows = [
            ("3", "It must be at least 5.", Scope::Section(PLUGIN)),
            ("abc", "“abc” is not a number.", Scope::All),
        ];
        for (number, (typed, reason, leaving)) in rows.into_iter().enumerate() {
            let (path, mut session) = scratch(&format!("refused-{number}"));
            session.show_fields(vec![(plugin.clone(), every())]);
            let typing = session.type_into(&plugin, "every", typed.into());
            assert!(typing.show.is_none());

            let returned = session.finish(Scope::Field(&plugin, "every"));
            assert_eq!(returned.device, Device::Same);
            let draft = session
                .draft(&plugin, "every")
                .expect("the refused value stays");
            assert_eq!(draft.error(), Some(reason));
            assert!(!draft.unsaved());
            assert_eq!(session.text(&plugin, "every"), typed);
            assert!(session.holds_screen());
            assert_eq!(
                everywhere(&session, &path, &plugin, "every"),
                [None, None, None]
            );

            let left = session.finish(leaving);
            assert_eq!(left.device, Device::Same);
            assert!(session.draft(&plugin, "every").is_none());
            assert_eq!(session.text(&plugin, "every"), "");
            assert!(!session.holds_screen());
            assert_eq!(
                everywhere(&session, &path, &plugin, "every"),
                [None, None, None]
            );
        }
    }

    #[test]
    fn an_outside_change_shows_whenever_nothing_is_unwritten() {
        type Hold = fn(&mut EditSession, &Path, &Target);
        type Undo = fn(&mut EditSession, &Target) -> Next;

        let plugin = Target::Plugin(PLUGIN.into());
        let fields = || {
            vec![
                (plugin.clone(), field("console", Kind::Text)),
                (
                    plugin.clone(),
                    field(
                        "every",
                        Kind::Number {
                            min: Some(5.),
                            max: None,
                        },
                    ),
                ),
            ]
        };

        // Nothing unwritten: at once.
        let (path, mut session) = scratch("shows-at-once");
        edit_elsewhere(&path, "brightness = 60", "brightness = 80");
        assert!(
            session
                .outside_change(loaded(&path, Access::Writable))
                .is_some()
        );

        // Held by each kind of unwritten edit, then shown once it is gone.
        let rows: [(&str, Hold, Undo); 4] = [
            (
                "a draft, typed back to what is written",
                |session, _, plugin| {
                    let typed = session.type_into(plugin, "console", "https://10.0".into());
                    assert!(typed.show.is_none());
                },
                |session, plugin| session.type_into(plugin, "console", String::new()),
            ),
            (
                "a drag, released where it began",
                |session, _, _| {
                    let begun = session.begin_drag(Some(60));
                    assert!(begun.show.is_none());
                },
                |session, _| session.end_drag(Some(60)),
            ),
            (
                "a refused number, left behind",
                |session, _, plugin| {
                    let typed = session.type_into(plugin, "every", "3".into());
                    let returned = session.finish(Scope::Field(plugin, "every"));
                    assert!(typed.show.is_none() && returned.show.is_none());
                },
                |session, _| session.finish(Scope::Section(PLUGIN)),
            ),
            (
                "a refused edit, reloaded",
                |session, path, _| {
                    edit_elsewhere(path, "brightness = 60", "brightness = 80");
                    let refused = session.edit(Change::Clear(0));
                    assert!(refused.show.is_none());
                },
                |session, _| session.reload(),
            ),
        ];
        for (number, (name, hold, undo)) in rows.into_iter().enumerate() {
            let (path, mut session) = scratch(&format!("held-{number}"));
            session.show_fields(fields());
            hold(&mut session, &path, &plugin);
            edit_elsewhere(
                &path,
                "show_menu_bar_icon = true",
                "show_menu_bar_icon = false",
            );
            assert!(
                session
                    .outside_change(loaded(&path, Access::Writable))
                    .is_none(),
                "{name}"
            );
            // As each tick of the window asks.
            assert!(session.release().is_none(), "{name}");
            let next = undo(&mut session, &plugin);
            let Some(FileState::Loaded { file, .. }) = next.show else {
                panic!("{name}: the read that waited does not show");
            };
            assert!(!file.config.show_menu_bar_icon, "{name}");
        }
    }

    #[test]
    fn a_deck_that_becomes_read_only_drops_what_is_unwritten_and_shows_the_file() {
        let plugin = Target::Plugin(PLUGIN.into());
        let (path, mut session) = scratch("read-only");
        session.show_fields(vec![(plugin.clone(), field("console", Kind::Text))]);
        let typed = session.type_into(&plugin, "console", "https://10.0".into());
        assert!(typed.show.is_none());
        let elsewhere = edit_elsewhere(&path, "brightness = 60", "brightness = 80");
        let refused = session.edit(Change::Put {
            index: 14,
            action: ACTION.into(),
        });
        assert!(refused.show.is_none() && session.conflict());
        let begun = session.begin_drag(Some(20));
        assert!(begun.show.is_none());
        assert!(session.holds_screen() && session.dragging());

        let Some(FileState::Loaded { file, writable }) =
            session.outside_change(loaded(&path, Access::ReadOnly))
        else {
            panic!("a read-only deck's read waits for a write that will never come");
        };
        assert!(!writable);
        assert!(!session.writable());
        assert!(!session.dragging());
        assert!(session.draft(&plugin, "console").is_none());
        assert!(session.edits().same(&session.file().saved));
        assert!(!session.holds_screen());
        session.show(file, Access::ReadOnly);
        assert_eq!(session.edits().brightness, 80);
        assert_eq!(session.device_config().brightness, 80);
        assert_eq!(fs::read_to_string(&path).expect("read the deck"), elsewhere);

        // Nothing changes it now.
        let cleared = session.edit(Change::Clear(0));
        assert_eq!(cleared.device, Device::Same);
        let begun = session.begin_drag(Some(20));
        assert_eq!(begun.device, Device::Same);
        assert!(!session.dragging());
        assert_eq!(session.flip(Switch::ShowMenuBarIcon), Flip::Refused);
        assert_eq!(fs::read_to_string(&path).expect("read the deck"), elsewhere);
    }

    #[test]
    fn a_drag_previews_on_the_device_and_writes_on_release() {
        let (path, mut session) = scratch("drag");
        let begun = session.begin_drag(Some(20));
        assert_eq!(begun.device, Device::Changed);
        assert_eq!(session.device_config().brightness, 20);
        assert_eq!(session.edits().brightness, 20);
        assert_eq!(read(&path).config.brightness, 60);
        assert!(session.holds_screen());

        let dragged = session.drag(Some(30));
        assert_eq!(dragged.device, Device::Changed);
        let still = session.drag(Some(30));
        assert_eq!(still.device, Device::Same);
        assert_eq!(session.device_config().brightness, 30);
        assert_eq!(read(&path).config.brightness, 60);

        let released = session.end_drag(Some(35));
        assert_eq!(released.device, Device::Changed);
        assert_eq!(read(&path).config.brightness, 35);
        assert_eq!(session.device_config().brightness, 35);
        assert!(!session.dragging() && !session.holds_screen());
        let after = session.drag(Some(50));
        assert_eq!(after.device, Device::Same);
        assert_eq!(session.device_config().brightness, 35);

        // Even returning to the saved value must release the host override.
        assert_eq!(session.begin_drag(Some(30)).device, Device::Changed);
        assert_eq!(session.drag(Some(35)).device, Device::Changed);
        assert_eq!(session.end_drag(Some(35)).device, Device::Changed);

        // The window closing mid-drag writes what it previews.
        let begun = session.begin_drag(Some(40));
        assert_eq!(begun.device, Device::Changed);
        let closed = session.end_drag(None);
        assert_eq!(closed.device, Device::Changed);
        assert_eq!(read(&path).config.brightness, 40);
    }

    #[test]
    fn dropping_an_action_onto_a_key_that_has_it_keeps_its_settings() {
        let rows = [(COUNT, Some(json!("working"))), (ACTION, None)];
        for (number, (action, state)) in rows.into_iter().enumerate() {
            let (path, mut session) = scratch(&format!("same-action-{number}"));
            let before = fs::read_to_string(&path).expect("read the deck");
            let key = Target::Key {
                index: 0,
                action: COUNT.into(),
            };
            session.show_fields(vec![(key.clone(), field("state", Kind::Text))]);
            let typed = session.type_into(&key, "state", "plan".into());
            assert!(typed.show.is_none());

            let dropped = session.edit(Change::Put {
                index: 0,
                action: action.into(),
            });
            let Key::Plugin {
                action: now,
                settings,
            } = &session.edits().keys[0]
            else {
                panic!("key 1 is a plugin key");
            };
            assert_eq!(now, action);
            assert_eq!(settings.get("state").cloned(), state, "{action}");
            if state.is_some() {
                // Nothing to write, and what is typed stays.
                assert_eq!(dropped.device, Device::Same);
                assert_eq!(fs::read_to_string(&path).expect("read the deck"), before);
                assert_eq!(session.text(&key, "state"), "plan");
            } else {
                assert_eq!(dropped.device, Device::Changed);
                assert!(
                    matches!(&read(&path).saved.keys[0], Key::Plugin { action: now, settings } if now == ACTION && settings.is_empty())
                );
            }
        }
    }

    /// #98: an edit that was refused stays in the window and never reaches
    /// the Stream Deck, which shows deck.toml as read, and the brightness
    /// only while it is dragged.
    #[test]
    fn after_a_refused_write_the_device_shows_deck_toml() {
        type Step = fn(&Path);
        type Said = fn(Option<&Notice>) -> bool;
        // How the write is refused, what lets writes through again, and what
        // the window says.
        let rows: &[(&str, Step, Step, Said)] = &[
            (
                "changed on disk",
                |path| {
                    edit_elsewhere(
                        path,
                        "show_menu_bar_icon = true",
                        "show_menu_bar_icon = false",
                    );
                },
                |_| {},
                |notice| notice == Some(&Notice::ChangedOnDisk),
            ),
            // The deck's directory made read-only, so the new deck.toml can't
            // be put beside it.
            #[cfg(unix)]
            (
                "failed",
                |path| {
                    use std::os::unix::fs::PermissionsExt;
                    let directory = path.parent().expect("the deck has a directory");
                    fs::set_permissions(directory, fs::Permissions::from_mode(0o555))
                        .expect("make the deck's directory read-only");
                },
                |path| {
                    use std::os::unix::fs::PermissionsExt;
                    let directory = path.parent().expect("the deck has a directory");
                    fs::set_permissions(directory, fs::Permissions::from_mode(0o755))
                        .expect("make the deck's directory writable again");
                },
                |notice| matches!(notice, Some(Notice::Failed(reason)) if reason.starts_with("Could not save: ")),
            ),
        ];
        for (number, &(name, refuse, allow, said)) in rows.iter().enumerate() {
            let (path, mut session) = scratch(&format!("device-{number}"));
            let written = read(&path).config;
            refuse(&path);
            let put = session.edit(Change::Put {
                index: 14,
                action: ACTION.into(),
            });
            let begun = session.begin_drag(Some(20));
            let while_dragged = session.device_config();
            let released = session.end_drag(Some(25));
            allow(&path);

            assert_eq!(put.device, Device::Same, "{name}");
            assert!(said(session.notice()), "{name}: {:?}", session.notice());
            assert!(session.offers_reload(), "{name}");
            // The window shows the refused edits.
            assert!(
                matches!(&session.edits().keys[14], Key::Plugin { action, .. } if action == ACTION),
                "{name}"
            );
            assert_eq!(session.edits().brightness, 25, "{name}");
            // While dragged: deck.toml's keys, with the dragged brightness.
            assert_eq!(begun.device, Device::Changed, "{name}");
            assert_eq!(while_dragged.keys, written.keys, "{name}");
            assert_eq!(while_dragged.brightness, 20, "{name}");
            // Released and refused: deck.toml as read, which the deck is told
            // again.
            assert_eq!(released.device, Device::Changed, "{name}");
            let shown = session.device_config();
            assert_eq!(shown.keys, written.keys, "{name}");
            assert_eq!(shown.keys[14], Key::Empty, "{name}");
            assert_eq!(shown.brightness, written.brightness, "{name}");
            assert_eq!(shown.plugins, written.plugins, "{name}");
        }
    }

    #[test]
    fn a_number_is_an_integer_when_whole_and_refused_when_it_cannot_be_used() {
        assert_eq!(number("15", None, None), Ok(Some(json!(15))));
        assert_eq!(number(" 5.0 ", None, None), Ok(Some(json!(5))));
        assert_eq!(number("2.5", None, None), Ok(Some(json!(2.5))));
        assert_eq!(number("-3", None, None), Ok(Some(json!(-3))));
        assert!(number("2.5", None, None).is_ok_and(|value| value.is_some_and(|v| v.is_f64())));
        // Emptied, the setting goes.
        assert_eq!(number("", Some(1.), None), Ok(None));
        for bad in ["abc", "1,5", "inf", "NaN"] {
            assert!(number(bad, None, None).is_err(), "{bad}");
        }
        assert_eq!(
            number("4", Some(5.), Some(60.)),
            Err("It must be at least 5.".to_owned())
        );
        assert_eq!(
            number("60.5", Some(5.), Some(60.)),
            Err("It must be at most 60.".to_owned())
        );
        assert_eq!(number("60", Some(5.), Some(60.)), Ok(Some(json!(60))));
    }
}
