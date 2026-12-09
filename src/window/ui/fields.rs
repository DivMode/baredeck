//! A plugin's settings as its `baredeck.json` describes them (ADR 0006
//! decision 6): typed fields for a key's own `settings` in the key panel,
//! and for the plugin's `[plugins."<uuid>"]` in its own section of the
//! Settings screen (ADR 0005 decision 3, as amended), which the key panel
//! points to. Each change is an edit Save writes to deck.toml. A key's own
//! settings reach the deck at once; the plugin-wide ones only once saved
//! (`AppView::edited_config`), as they name a server and its key, and a
//! half-typed address is another server. A plugin without `baredeck.json`
//! shows a key's settings read-only, as before.

use gpui::{PathPromptOptions, Subscription};
use serde_json::{Map, Value};

use crate::plugin::fields::{Field, Kind};

use super::*;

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

/// The input of a text, number or file field, while the panel shows it.
pub(super) struct FieldInput {
    target: Target,
    field: Field,
    input: Entity<TextInput>,
    /// Why what was typed isn't applied, for a number.
    error: Option<String>,
    _typed: Subscription,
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

    /// The text, number and file fields the window shows: the selected
    /// key's own, in its panel, and every listed plugin's for all its keys,
    /// on the Settings screen.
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

    /// The listed plugins the Settings screen has a section for, in the
    /// list's order.
    pub(super) fn plugin_sections(&self, edits: &Edits) -> Vec<&plugin::Installed> {
        let Some(Ok(installed)) = &self.installed else {
            return Vec::new();
        };
        installed
            .iter()
            .filter(|plugin| has_section(plugin, edits))
            .collect()
    }

    /// The Settings screen's section for each plugin with settings for all
    /// its keys, titled with its name, whether or not its keys are on the
    /// deck; each found in tests as `section <uuid>`.
    pub(super) fn render_plugin_settings(
        &self,
        deck: &DeckScreen,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Stateful<gpui::Div>> {
        let none = Map::new();
        self.plugin_sections(&deck.edits)
            .into_iter()
            .map(|plugin| {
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
                            this.child(self.render_fields(
                                &target,
                                &[],
                                shared,
                                Availability::Disabled,
                                cx,
                            ))
                        }),
                    Some(Ok(fields)) => {
                        self.render_fields(&target, &fields.plugin, shared, availability, cx)
                    }
                    None => self.render_fields(&target, &[], shared, availability, cx),
                };
                let selector = format!("section {}", plugin.uuid);
                div()
                    .id(SharedString::from(selector.clone()))
                    .debug_selector(move || selector)
                    .flex()
                    .flex_col()
                    .child(section(&plugin.name, body))
            })
            .collect()
    }

    /// Makes the inputs of the fields the panel shows now, keeping the ones
    /// it showed already, and puts what the edits hold in each. Called
    /// whenever the selected key, its action, the plugin list or the edits
    /// as a whole change, so text typed for one key never reaches another.
    pub(super) fn show_fields(&mut self, cx: &mut Context<Self>) {
        let wanted = self.typed_fields();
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
            self.field_inputs.push(FieldInput {
                target,
                field,
                input: entity,
                error: None,
                _typed: typed,
            });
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
            input.error = None;
            input.input.update(cx, |field, cx| field.set_text(text, cx));
        }
    }

    /// Text typed into a field's input: an edit, unless it is a number
    /// that can't be used, which says why under the field instead.
    fn field_typed(
        &mut self,
        target: &Target,
        field: &Field,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let value = match field.kind {
            Kind::Number { min, max } => number(&text, min, max),
            _ => Ok((!text.is_empty()).then_some(Value::String(text))),
        };
        if let Some(input) = self
            .field_inputs
            .iter_mut()
            .find(|input| input.target == *target && input.field.name == field.name)
        {
            input.error = value.as_ref().err().cloned();
        }
        match value {
            Ok(value) => self.set_setting(target, &field.name, value, cx),
            Err(_) => cx.notify(),
        }
    }

    /// Sets or, with `None`, removes setting `name` of `target`: an edit
    /// Save writes. A key's setting reaches the deck at once; a plugin-wide
    /// one only once saved.
    fn set_setting(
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
        deck.notice = None;
        match target {
            Target::Key { .. } => self.use_edits(cx),
            // The deck's config holds the saved ones, so it has not changed.
            Target::Plugin(_) => self.show_status(),
        }
        cx.notify();
    }

    /// Choose…, beside a file field: the system's file picker, whose path
    /// goes into the field.
    fn choose_file(&mut self, target: Target, name: String, cx: &mut Context<Self>) {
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
                    input.error = None;
                    input
                        .input
                        .update(cx, |field, cx| field.set_text(path.clone(), cx));
                }
                app.set_setting(&target, &name, Some(Value::String(path)), cx);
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

    /// The selected plugin key's settings: the fields its plugin's
    /// `baredeck.json` describes for this key, with any other settings
    /// read-only beneath them, and a way to the plugin's section of the
    /// Settings screen, which holds its settings for all its keys; or,
    /// without that file, every setting read-only. `None` for other keys.
    pub(super) fn render_key_settings(
        &self,
        deck: &DeckScreen,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let Key::Plugin { action, settings } = &deck.edits.keys[index] else {
            return None;
        };
        let (plugin, fields) = match self
            .plugin_of(action)
            .and_then(|plugin| Some((plugin, plugin.fields.as_ref()?)))
        {
            Some((plugin, Ok(fields))) => (plugin, fields),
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
        let this_key = section(
            "This key",
            self.render_fields(&key, own, settings, availability, cx),
        );
        let all_keys = has_section(plugin, &deck.edits).then(|| {
            let uuid = plugin.uuid.clone();
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.))
                .child(text(13., MUTED).line_height(relative(1.5)).child(format!(
                    "{}'s settings for all its keys are in Settings.",
                    plugin.name
                )))
                .child(
                    button(
                        format!("settings of {uuid}"),
                        &format!("{} settings", plugin.name),
                        Emphasis::Secondary,
                    )
                    .on_click(cx.listener(
                        move |app, _: &ClickEvent, _, cx| {
                            app.show_plugin_settings(uuid.clone(), cx)
                        },
                    )),
                )
        });
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(16.))
                .child(this_key)
                .children(all_keys),
        )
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
                        app.set_setting(&target, &name, Some(Value::Bool(!on)), cx)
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
                            app.set_setting(&target, &name, Some(value.clone()), cx)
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
            .children(error)
    }
}

/// Whether the Settings screen has a section for `plugin`: its
/// `baredeck.json` describes settings for all its keys, or can't be used,
/// or `edits` hold some for it, which show read-only where no field
/// describes them.
fn has_section(plugin: &plugin::Installed, edits: &Edits) -> bool {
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
