//! A plugin's settings as its `baredeck.json` describes them (ADR 0006
//! decision 6, ADR 0007): typed fields for a key's own `settings` under the
//! deck, and for the plugin's `[plugins."<uuid>"]` in its own section of
//! Settings. Switches, choices and chosen files write deck.toml at once;
//! text, number and file fields stay in the input while typing and write only
//! on Return or on leaving the key, section, screen or window, so a
//! half-typed address or path reaches neither the file nor the deck nor a
//! plugin (the drafts of `session.rs`, which the inputs here mirror). A
//! plugin without `baredeck.json` shows a key's settings read-only.

use gpui::{PathPromptOptions, Subscription};
use serde_json::{Map, Value};

use crate::{
    plugin::fields::{Field, Kind},
    window::session::{Target, shown},
};

use super::*;

/// The input of a text, number or file field, while the window may show it.
/// What it holds mirrors the session: typing goes to the session, and the
/// session's text is put back in it.
pub(super) struct FieldInput {
    target: Target,
    field: Field,
    input: Entity<TextInput>,
    _typed: Subscription,
    _confirmed: Subscription,
}

impl AppView {
    /// The listed plugin with `action`, as `offer` finds it.
    pub(super) fn plugin_of(&self, action: &str) -> Option<&plugin::Installed> {
        let Some(Ok(installed)) = &self.installed else {
            return None;
        };
        installed
            .iter()
            .find(|plugin| plugin.actions.iter().any(|offered| offered.uuid == action))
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
            .and_then(|index| match &deck.session.edits().keys[index] {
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

    /// Makes the inputs of the fields the window shows now, keeping the ones
    /// it showed already, tells the session which fields those are, and puts
    /// the session's text in each: what is typed, or else what the edits
    /// hold.
    pub(super) fn show_fields(&mut self, cx: &mut Context<Self>) {
        let wanted = self.typed_fields();
        if let Some(deck) = self.deck() {
            deck.session.show_fields(wanted.clone());
        }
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
            let (typed_target, typed_name) = (target.clone(), field.name.clone());
            let typed = cx.subscribe(&entity, move |app, entity, _: &input::Changed, cx| {
                let text = entity.read(cx).text().to_owned();
                app.field_typed(&typed_target, &typed_name, text, cx);
            });
            let (confirmed_target, confirmed_name) = (target.clone(), field.name.clone());
            let confirmed = cx.subscribe(&entity, move |app, _, _: &input::Confirmed, cx| {
                // Return finishes this field.
                app.leave(Scope::Field(&confirmed_target, &confirmed_name), None, cx);
            });
            self.field_inputs.push(FieldInput {
                target,
                field,
                input: entity,
                _typed: typed,
                _confirmed: confirmed,
            });
        }
        let Screen::Deck(deck) = &self.screen else {
            return;
        };
        let texts: Vec<String> = self
            .field_inputs
            .iter()
            .map(|input| deck.session.text(&input.target, &input.field.name))
            .collect();
        for (input, text) in self.field_inputs.iter().zip(texts) {
            // Without `Changed`, and nothing at all when it holds that text.
            input.input.update(cx, |field, cx| field.set_text(text, cx));
        }
    }

    /// Text typed into a field's input: kept as the session's draft only,
    /// reaching neither the edits nor the deck nor `deck.toml` until it is
    /// finished.
    fn field_typed(&mut self, target: &Target, name: &str, text: String, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            let next = deck.session.type_into(target, name, text);
            self.settle(next, None, cx);
        }
    }

    /// Sets or, with `None`, removes setting `name` of `target`, chosen
    /// outright, and writes `deck.toml` at once.
    fn commit_setting(
        &mut self,
        target: &Target,
        name: &str,
        value: Option<Value>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let change = Change::Set {
            target: target.clone(),
            name: name.to_owned(),
            value,
        };
        self.edit(change, window, cx);
    }

    /// Choose…, beside a file field: the system's file picker, whose path
    /// goes into the field and writes `deck.toml` at once.
    fn choose_file(&mut self, target: Target, name: String, cx: &mut Context<Self>) {
        if !self.deck().is_some_and(|deck| deck.session.writable()) {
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
                app.commit_setting(&target, &name, Some(Value::String(path)), None, cx);
            });
        })
        .detach();
    }

    fn field_error(&mut self, target: &Target, name: &str, error: String, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            deck.session.field_error(target, name, error);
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
        let edits = deck.session.edits();
        if !has_plugin_settings(plugin, edits) {
            return None;
        }
        let none = Map::new();
        let target = Target::Plugin(plugin.uuid.clone());
        let shared = edits.plugins.get(&plugin.uuid).unwrap_or(&none);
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

    /// Every assignment links to its inspector, including keys without a
    /// schema. Choices and switches can also be edited here.
    pub(super) fn render_key_options(
        &self,
        plugin: &plugin::Installed,
        deck: &DeckScreen,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Div> {
        let mut cards = Vec::new();
        let schema = plugin
            .fields
            .as_ref()
            .and_then(|fields| fields.as_ref().ok());
        let mut hints = Vec::new();
        for offered in &plugin.actions {
            let options: Vec<_> = schema
                .and_then(|schema| schema.actions.get(&offered.uuid))
                .into_iter()
                .flatten()
                .filter(|field| matches!(field.kind, Kind::Choice(_) | Kind::Switch))
                .collect();
            let mut keys = deck.assigned_keys(&offered.uuid).peekable();
            if keys.peek().is_none() {
                if options.is_empty() || !offered.for_keys {
                    continue;
                }
                let how = if availability == Availability::Enabled && plugin.cannot_run.is_none() {
                    format!(
                        "Drag {} from Actions onto a key to configure it here.",
                        offered.name
                    )
                } else {
                    format!("No key is assigned to {}.", offered.name)
                };
                hints.push(
                    div()
                        .debug_selector(|| format!("assign {}", offered.uuid))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(text(13., TEXT).child(how))
                        .children(offered.tooltip.as_ref().map(|description| {
                            text(12., MUTED)
                                .line_height(relative(1.4))
                                .child(description.clone())
                        })),
                );
                continue;
            }
            for index in keys {
                let target = Target::Key {
                    index,
                    action: offered.uuid.clone(),
                };
                let Some(values) = deck.session.settings(&target) else {
                    continue;
                };
                let controls = (!options.is_empty()).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .px(px(14.))
                        .pb(px(14.))
                        .children(options.iter().map(|field| {
                            self.render_field(
                                &target,
                                field,
                                values.get(&field.name),
                                availability,
                                cx,
                            )
                        }))
                });
                cards.push(self.settings_key_card(deck, index, &offered.name, controls, cx));
            }
        }
        cards.extend(hints);
        cards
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
        let Key::Plugin { action, settings } = &deck.session.edits().keys[index] else {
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
        let availability = if deck.session.writable() {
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
        // Several keys can offer the same field in one Settings section.
        let id = match target {
            Target::Key { index, .. } => format!("key {}.{}", index + 1, field.name),
            Target::Plugin(_) => format!("plugin.{}", field.name),
        };
        let input = self
            .field_inputs
            .iter()
            .find(|input| input.target == *target && input.field == *field)
            .filter(|_| enabled);
        let draft = input.and_then(|_| match &self.screen {
            Screen::Deck(deck) => deck.session.draft(target, &field.name),
            Screen::Reading | Screen::Broken(_) => None,
        });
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
                    this.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                        app.commit_setting(&target, &name, Some(Value::Bool(!on)), Some(window), cx)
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
                        pill =
                            pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                                app.commit_setting(
                                    &target,
                                    &name,
                                    Some(value.clone()),
                                    Some(window),
                                    cx,
                                )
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
        let error = draft.and_then(|draft| draft.error()).map(|error| {
            let selector = format!("error {id}");
            text(12., RED)
                .line_height(relative(1.4))
                .debug_selector(move || selector)
                .child(error.to_owned())
        });
        // Typed but not saved: only Return, or leaving the key or section,
        // writes it.
        let unsaved = draft.filter(|draft| draft.unsaved()).map(|_| {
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
