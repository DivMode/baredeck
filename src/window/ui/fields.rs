//! A plugin's settings as its `baredeck.json` describes them (ADR 0006
//! decision 6, ADR 0007): typed fields for a key's own `settings` under the
//! deck, and for the plugin's `[plugins."<uuid>"]` in its own section of
//! Settings. Switches, choices and chosen files write deck.toml at once;
//! text, number and file fields stay in the input while typing and write only
//! on Return or on leaving the key, section, screen or window, so a half-typed address or path reaches neither
//! the file nor the deck nor a plugin. A plugin without `baredeck.json` shows
//! a key's settings read-only.

use gpui::{PathPromptOptions, Subscription};
use serde_json::{Map, Value};

use crate::plugin::fields::{Field, Kind};

use super::*;

/// Whether syncing fields from `edits` preserves fields the user is typing in
/// or resets every field (as after a reload from disk).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyncFields {
    KeepDirty,
    Reset,
}

/// Where a field's value goes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// The `settings` of the key at `index`, while it is a key of `action`.
    Key { index: usize, action: String },
    /// `[plugins."<uuid>"]`, for all the plugin's keys.
    Plugin(String),
}

impl Target {
    /// The field's place in debug selectors and element IDs.
    fn scope(&self) -> &'static str {
        match self {
            Self::Key { .. } => "key",
            Self::Plugin(_) => "plugin",
        }
    }
}

/// The input of a text, number or file field, while the window may show it.
pub(super) struct FieldInput {
    target: Target,
    field: Field,
    input: Entity<TextInput>,
    /// Text was typed that has not been committed yet (or was refused).
    dirty: bool,
    /// Why what was typed isn't applied, for a number or file picker error.
    error: Option<String>,
    _typed: Subscription,
    _confirmed: Subscription,
}

impl AppView {
    /// The listed plugin with `action`, as `offer` finds it.
    fn plugin_of(&self, action: &str) -> Option<&plugin::Installed> {
        let Some(Ok(installed)) = &self.installed else {
            return None;
        };
        installed
            .iter()
            .find(|plugin| plugin.actions.iter().any(|offered| offered.uuid == action))
    }

    /// The settings `target` names, in the edits.
    fn settings_of(&self, target: &Target) -> Option<&Map<String, Value>> {
        let Screen::Deck(deck) = &self.screen else {
            return None;
        };
        match target {
            Target::Key { index, action } => match &deck.edits.keys[*index] {
                Key::Plugin {
                    action: now,
                    settings,
                } if now == action => Some(settings),
                _ => None,
            },
            Target::Plugin(uuid) => deck.edits.plugins.get(uuid),
        }
    }

    /// The text, number and file fields the window can show: the selected
    /// key's own, under the deck, and every listed plugin's for all its keys,
    /// in Settings.
    fn typed_fields(&self) -> Vec<(Target, Field)> {
        let Screen::Deck(deck) = &self.screen else {
            return Vec::new();
        };
        let Some(Ok(installed)) = &self.installed else {
            return Vec::new();
        };
        let own = deck
            .selected
            .and_then(|index| match &deck.edits.keys[index] {
                Key::Plugin { action, .. } => Some((index, action)),
                _ => None,
            })
            .and_then(|(index, action)| {
                let Some(Ok(fields)) = &self.plugin_of(action)?.fields else {
                    return None;
                };
                let key = Target::Key {
                    index,
                    action: action.clone(),
                };
                Some(
                    fields
                        .actions
                        .get(action)?
                        .iter()
                        .map(move |field| (key.clone(), field.clone())),
                )
            })
            .into_iter()
            .flatten();
        let shared = installed.iter().flat_map(|plugin| {
            let fields = match &plugin.fields {
                Some(Ok(fields)) => fields.plugin.as_slice(),
                _ => &[],
            };
            fields
                .iter()
                .map(|field| (Target::Plugin(plugin.uuid.clone()), field.clone()))
        });
        own.chain(shared)
            .filter(|(_, field)| {
                matches!(field.kind, Kind::Text | Kind::Number { .. } | Kind::File)
            })
            .collect()
    }

    /// Whether any text, number or file field holds typed text that has not
    /// been written yet. A file picker's error alone is not an edit.
    pub(super) fn has_unwritten_field(&self) -> bool {
        self.field_inputs.iter().any(|input| input.dirty)
    }

    /// Commits every field that holds uncommitted typed text, as when leaving
    /// a section, screen, key or window. A value the field refuses is then
    /// dropped and the field shows what deck.toml holds again, as a key's
    /// field does when another key is selected: nothing is left waiting
    /// where the user no longer sees it.
    pub(in crate::window) fn commit_dirty_fields(&mut self, cx: &mut Context<Self>) {
        let pending: Vec<(Target, Field)> = self
            .field_inputs
            .iter()
            .filter(|input| input.dirty)
            .map(|input| (input.target.clone(), input.field.clone()))
            .collect();
        for (target, field) in pending {
            self.commit_field(&target, &field, cx);
        }
        if self.field_inputs.iter().any(|input| input.dirty) {
            self.show_fields(SyncFields::Reset, cx);
            self.show_pending(cx);
        }
    }

    /// Makes the inputs of the fields the window shows now, keeping the ones
    /// it showed already, and puts what the edits hold in each (leaving
    /// dirty inputs untouched unless `SyncFields::Reset`).
    pub(super) fn show_fields(&mut self, sync: SyncFields, cx: &mut Context<Self>) {
        let wanted = self.typed_fields();
        // What is typed in a field whose description changed (a plugin update
        // while its section shows) but whose target and name stay: the input
        // is made again for the new description, keeping the typed text.
        let carried: Vec<(Target, String, String)> = self
            .field_inputs
            .iter()
            .filter(|input| {
                input.dirty
                    && !wanted
                        .iter()
                        .any(|(target, field)| *target == input.target && *field == input.field)
                    && wanted.iter().any(|(target, field)| {
                        *target == input.target && field.name == input.field.name
                    })
            })
            .map(|input| {
                (
                    input.target.clone(),
                    input.field.name.clone(),
                    input.input.read(cx).text().to_owned(),
                )
            })
            .collect();
        self.field_inputs.retain(|input| {
            wanted
                .iter()
                .any(|(target, field)| *target == input.target && *field == input.field)
        });
        for (target, field) in wanted {
            if self
                .field_inputs
                .iter()
                .any(|input| input.target == target && input.field == field)
            {
                continue;
            }
            let placeholder = field
                .placeholder
                .clone()
                .or_else(|| field.default.as_ref().map(shown))
                .unwrap_or_default();
            let entity = cx.new(|cx| TextInput::new(placeholder, cx));
            let (typed_target, typed_field) = (target.clone(), field.clone());
            let typed = cx.subscribe(&entity, move |app, entity, _: &input::Changed, cx| {
                let text = entity.read(cx).text().to_owned();
                app.field_typed(&typed_target, &typed_field, text, cx);
            });
            let (confirmed_target, confirmed_field) = (target.clone(), field.clone());
            let confirmed = cx.subscribe(&entity, move |app, _, _: &input::Confirmed, cx| {
                app.commit_field(&confirmed_target, &confirmed_field, cx);
            });
            self.field_inputs.push(FieldInput {
                target,
                field,
                input: entity,
                dirty: false,
                error: None,
                _typed: typed,
                _confirmed: confirmed,
            });
        }
        if sync != SyncFields::Reset {
            for (target, name, text) in carried {
                if let Some(input) = self
                    .field_inputs
                    .iter_mut()
                    .find(|input| input.target == target && input.field.name == name)
                {
                    input.dirty = true;
                    input.input.update(cx, |field, cx| field.set_text(text, cx));
                }
            }
        }
        let texts: Vec<String> = self
            .field_inputs
            .iter()
            .map(|input| {
                self.settings_of(&input.target)
                    .and_then(|settings| settings.get(&input.field.name))
                    .map(shown)
                    .unwrap_or_default()
            })
            .collect();
        for (input, text) in self.field_inputs.iter_mut().zip(texts) {
            if sync == SyncFields::Reset || (!input.dirty && input.error.is_none()) {
                input.dirty = false;
                input.error = None;
                input.input.update(cx, |field, cx| field.set_text(text, cx));
            }
        }
    }

    /// Text typed into a field's input: kept in the field only, reaching
    /// neither `edits` nor the deck nor `deck.toml` until it is finished.
    fn field_typed(
        &mut self,
        target: &Target,
        field: &Field,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let saved = self
            .settings_of(target)
            .and_then(|settings| settings.get(&field.name))
            .map(shown)
            .unwrap_or_default();
        let dirty = text != saved;
        if let Some(input) = self
            .field_inputs
            .iter_mut()
            .find(|input| input.target == *target && input.field.name == field.name)
        {
            input.dirty = dirty;
            input.error = None;
        }
        if !dirty {
            self.show_pending(cx);
        }
        cx.notify();
    }

    /// Return in a text, number or file field, or leaving its key, section,
    /// screen or window: validates and, if accepted, writes the setting to
    /// `deck.toml` at once. Focus moving within the window commits nothing:
    /// GPUI reports focus loss when the window merely deactivates, misses it
    /// on the click that brings the window back, and a replaced window
    /// looks like one, and a half-typed address must never be sent on.
    fn commit_field(&mut self, target: &Target, field: &Field, cx: &mut Context<Self>) {
        if !self.deck().is_some_and(|deck| deck.writable) {
            // Read-only now: the typed value can't be written and is dropped.
            self.write_edits(None, cx);
            return;
        }
        let Some(text) = self
            .field_inputs
            .iter()
            .find(|input| input.target == *target && input.field.name == field.name)
            .map(|input| input.input.read(cx).text().to_owned())
        else {
            return;
        };
        let parsed = match field.kind {
            Kind::Number { min, max } => number(&text, min, max),
            _ => Ok((!text.is_empty()).then_some(Value::String(text))),
        };
        match parsed {
            Ok(value) => {
                let normalized = value.as_ref().map(shown).unwrap_or_default();
                if let Some(input) = self
                    .field_inputs
                    .iter_mut()
                    .find(|input| input.target == *target && input.field.name == field.name)
                {
                    input.dirty = false;
                    input.error = None;
                    input
                        .input
                        .update(cx, |field, cx| field.set_text(normalized, cx));
                }
                self.commit_setting(target, &field.name, value, cx);
            }
            Err(reason) => {
                if let Some(input) = self
                    .field_inputs
                    .iter_mut()
                    .find(|input| input.target == *target && input.field.name == field.name)
                {
                    input.dirty = true;
                    input.error = Some(reason);
                }
                cx.notify();
            }
        }
    }

    /// Sets or, with `None`, removes setting `name` of `target`, and writes
    /// `deck.toml` at once through the shared save path.
    fn commit_setting(
        &mut self,
        target: &Target,
        name: &str,
        value: Option<Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(deck) = self.deck().filter(|deck| deck.writable) else {
            return;
        };
        let settings = match target {
            Target::Key { index, action } => match &mut deck.edits.keys[*index] {
                Key::Plugin {
                    action: now,
                    settings,
                } if now == action => settings,
                _ => return,
            },
            Target::Plugin(uuid) => deck.edits.plugins.entry(uuid.clone()).or_default(),
        };
        if settings.get(name) == value.as_ref() {
            self.show_pending(cx);
            cx.notify();
            return;
        }
        match value {
            Some(value) => {
                settings.insert(name.to_owned(), value);
            }
            None => {
                settings.remove(name);
            }
        }
        self.write_edits(None, cx);
    }

    /// Choose…, beside a file field: the system's file picker, whose path
    /// goes into the field and writes `deck.toml` at once.
    fn choose_file(&mut self, target: Target, name: String, cx: &mut Context<Self>) {
        if !self.deck().is_some_and(|deck| deck.writable) {
            return;
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let chosen = chosen.await;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only once the view is gone, leaving nothing to update"
            )]
            let _ = this.update(cx, |app, cx| {
                let path = match chosen {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    // Cancelled.
                    Ok(Ok(None)) | Err(_) => None,
                    Ok(Err(error)) => {
                        app.field_error(
                            &target,
                            &name,
                            format!("The file picker could not open: {error:#}."),
                            cx,
                        );
                        None
                    }
                };
                let Some(path) = path else {
                    return;
                };
                let Some(path) = path.to_str().map(str::to_owned) else {
                    app.field_error(
                        &target,
                        &name,
                        "That path isn't UTF-8 text, which deck.toml can't hold.".to_owned(),
                        cx,
                    );
                    return;
                };
                if let Some(input) = app
                    .field_inputs
                    .iter_mut()
                    .find(|input| input.target == target && input.field.name == name)
                {
                    input.dirty = false;
                    input.error = None;
                    input
                        .input
                        .update(cx, |field, cx| field.set_text(path.clone(), cx));
                }
                app.commit_setting(&target, &name, Some(Value::String(path)), cx);
            });
        })
        .detach();
    }

    fn field_error(&mut self, target: &Target, name: &str, error: String, cx: &mut Context<Self>) {
        if let Some(input) = self
            .field_inputs
            .iter_mut()
            .find(|input| input.target == *target && input.field.name == name)
        {
            input.error = Some(error);
            cx.notify();
        }
    }

    /// One plugin's plugin-wide settings card for its Settings section, when
    /// it has plugin fields, a broken `baredeck.json`, or settings already in
    /// `[plugins."<uuid>"]`.
    pub(super) fn render_plugin_fields(
        &self,
        plugin: &plugin::Installed,
        deck: &DeckScreen,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !has_plugin_settings(plugin, &deck.edits) {
            return None;
        }
        let none = Map::new();
        let target = Target::Plugin(plugin.uuid.clone());
        let shared = deck.edits.plugins.get(&plugin.uuid).unwrap_or(&none);
        let body = match &plugin.fields {
            Some(Err(reason)) => div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(text(13., RED).line_height(relative(1.5)).child(format!(
                    "{}'s baredeck.json can't be used: {reason}.",
                    plugin.name
                )))
                .when(!shared.is_empty(), |this| {
                    this.child(self.render_fields(&target, &[], shared, Availability::Disabled, cx))
                }),
            Some(Ok(fields)) => {
                self.render_fields(&target, &fields.plugin, shared, availability, cx)
            }
            None => self.render_fields(&target, &[], shared, availability, cx),
        };
        Some(section("Settings", body))
    }

    /// The selected plugin key's own settings: the fields its plugin's
    /// `baredeck.json` describes for this key, with any other settings
    /// read-only beneath them; or, without that file, every setting read-only.
    /// `None` for other keys.
    pub(super) fn render_key_settings(
        &self,
        deck: &DeckScreen,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let Key::Plugin { action, settings } = &deck.edits.keys[index] else {
            return None;
        };
        let fields = match self
            .plugin_of(action)
            .and_then(|plugin| Some((plugin, plugin.fields.as_ref()?)))
        {
            Some((_, Ok(fields))) => fields,
            Some((plugin, Err(reason))) => {
                return Some(read_only(settings).child(
                    text(13., RED).line_height(relative(1.5)).child(format!(
                        "{}'s baredeck.json can't be used: {reason}.",
                        plugin.name
                    )),
                ));
            }
            None => return Some(read_only(settings)),
        };
        let availability = if deck.writable {
            Availability::Enabled
        } else {
            Availability::Disabled
        };
        let key = Target::Key {
            index,
            action: action.clone(),
        };
        let own = fields.actions.get(action).map_or(&[][..], Vec::as_slice);
        Some(section(
            "This key",
            self.render_fields(&key, own, settings, availability, cx),
        ))
    }

    /// One group's fields, then the settings it holds that no field
    /// describes, read-only.
    fn render_fields(
        &self,
        target: &Target,
        fields: &[Field],
        values: &Map<String, Value>,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut body = div().flex().flex_col().gap(px(14.));
        for field in fields {
            body = body.child(self.render_field(
                target,
                field,
                values.get(&field.name),
                availability,
                cx,
            ));
        }
        let undescribed: Vec<(&String, &Value)> = values
            .iter()
            .filter(|(name, _)| !fields.iter().any(|field| field.name == **name))
            .collect();
        if !undescribed.is_empty() {
            let mut lines = div().flex().flex_col().gap(px(2.));
            for (name, value) in undescribed {
                lines = lines.child(text(13., TEXT).child(format!("{name}: {value}")));
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(lines)
                    .child(text(13., MUTED).child("Edited in deck.toml.")),
            );
        } else if fields.is_empty() {
            body = body.child(text(13., MUTED).child("None."));
        }
        body
    }

    fn render_field(
        &self,
        target: &Target,
        field: &Field,
        value: Option<&Value>,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let enabled = availability == Availability::Enabled;
        let id = format!("{}.{}", target.scope(), field.name);
        let input = self
            .field_inputs
            .iter()
            .find(|input| input.target == *target && input.field == *field)
            .filter(|_| enabled);
        let as_text = || {
            text(14., if value.is_some() { TEXT } else { MUTED })
                .child(value.map_or_else(|| "Not set".to_owned(), shown))
        };
        let control: AnyElement = match &field.kind {
            Kind::Text | Kind::Number { .. } | Kind::File => match input {
                Some(input) => {
                    let selector = format!("field {id}");
                    let entry = div()
                        .flex_1()
                        .min_w(px(0.))
                        .debug_selector(move || selector)
                        .child(input.input.clone());
                    if field.kind == Kind::File {
                        let (target, name) = (target.clone(), field.name.clone());
                        let selector = format!("choose {id}");
                        let choose = div()
                            .id(SharedString::from(format!("choose {id}")))
                            .debug_selector(move || selector)
                            .flex_none()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(rgb(EDGE))
                            .bg(rgb(FRAME))
                            .text_size(px(13.))
                            .text_color(rgb(TEXT))
                            .cursor_pointer()
                            .hover(|style| style.border_color(rgb(MUTED)))
                            .child("Choose…")
                            .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                                app.choose_file(target.clone(), name.clone(), cx)
                            }));
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(entry)
                            .child(choose)
                            .into_any_element()
                    } else {
                        entry.into_any_element()
                    }
                }
                None => as_text().into_any_element(),
            },
            Kind::Switch => {
                let on = match value {
                    Some(value) => value.as_bool(),
                    None => field.default.as_ref().and_then(Value::as_bool),
                }
                .unwrap_or(false);
                let turn = if on { Turn::On } else { Turn::Off };
                let selector = format!("field {id}");
                let (target, name) = (target.clone(), field.name.clone());
                switch(
                    SharedString::from(format!("switch {id}")),
                    &field.label,
                    turn,
                    availability,
                )
                .debug_selector(move || selector)
                .when(enabled, |this| {
                    this.on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                        app.commit_setting(&target, &name, Some(Value::Bool(!on)), cx)
                    }))
                })
                .into_any_element()
            }
            Kind::Choice(choices) => {
                // Unset, the plugin uses its default.
                let current = value.or(field.default.as_ref());
                let mut row = div().flex().flex_wrap().gap(px(6.));
                for (position, choice) in choices.iter().enumerate() {
                    let chosen = current == Some(&choice.value);
                    let pick = if chosen { Pick::Chosen } else { Pick::Other };
                    let selector = format!("field {id}={}", choice.label);
                    let mut pill = pill(
                        (SharedString::from(id.clone()), position),
                        &choice.label,
                        pick,
                        availability,
                    )
                    .debug_selector(move || selector);
                    if enabled && !chosen {
                        let (target, name, value) =
                            (target.clone(), field.name.clone(), choice.value.clone());
                        pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                            app.commit_setting(&target, &name, Some(value.clone()), cx)
                        }));
                    }
                    row = row.child(pill);
                }
                row.into_any_element()
            }
            Kind::ReadOnly(kind) if kind == "secret" => text(14., MUTED)
                .child(if value.is_some() {
                    "Set in deck.toml"
                } else {
                    "Not set"
                })
                .into_any_element(),
            Kind::ReadOnly(_) => as_text().into_any_element(),
        };
        let note = match &field.kind {
            Kind::ReadOnly(kind) if kind == "secret" => {
                Some("A secret, which BareDeck can't take in yet.".to_owned())
            }
            Kind::ReadOnly(kind) => Some(format!(
                "Its type, “{kind}”, is one BareDeck doesn't know, so it is edited in deck.toml."
            )),
            _ => None,
        };
        let error = input.and_then(|input| input.error.clone()).map(|error| {
            let selector = format!("error {id}");
            text(12., RED)
                .line_height(relative(1.4))
                .debug_selector(move || selector)
                .child(error)
        });
        // Typed but not saved: only Return, or leaving the key or section,
        // writes it.
        let unsaved = input
            .filter(|input| input.dirty && input.error.is_none())
            .map(|_| {
                let selector = format!("unsaved {id}");
                text(12., AMBER)
                    .line_height(relative(1.4))
                    .debug_selector(move || selector)
                    .child("Not saved yet. Press Return to save it.")
            });
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .when(field.kind != Kind::Switch, |this| {
                this.child(label(field.label.clone()))
            })
            .child(control)
            .children(field.help.as_ref().map(|help| {
                text(12., MUTED)
                    .line_height(relative(1.4))
                    .child(help.clone())
            }))
            .children(note.map(|note| text(12., MUTED).line_height(relative(1.4)).child(note)))
            .children(unsaved)
            .children(error)
    }
}

/// Whether `plugin`'s Settings section shows a Settings card: its
/// `baredeck.json` describes settings for all its keys, or can't be used,
/// or `edits` hold some for it, which show read-only where no field
/// describes them.
fn has_plugin_settings(plugin: &plugin::Installed, edits: &Edits) -> bool {
    let held = edits
        .plugins
        .get(&plugin.uuid)
        .is_some_and(|settings| !settings.is_empty());
    match &plugin.fields {
        Some(Ok(fields)) => !fields.plugin.is_empty() || held,
        Some(Err(_)) => true,
        None => held,
    }
}

/// A plugin key's settings, read-only, for a plugin without a usable
/// `baredeck.json`.
fn read_only(settings: &Map<String, Value>) -> gpui::Div {
    let mut lines = div().flex().flex_col().gap(px(2.));
    for (name, value) in settings {
        lines = lines.child(text(13., TEXT).child(format!("{name}: {value}")));
    }
    let note = if settings.is_empty() {
        "None in deck.toml. A plugin key's settings are edited in deck.toml for now."
    } else {
        "Edited in deck.toml for now."
    };
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(label("Settings"))
        .child(lines)
        .child(text(13., MUTED).child(note))
}

/// A setting as a field shows it: text as it is, anything else as JSON.
fn shown(value: &Value) -> String {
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
    use serde_json::json;

    use super::number;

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
