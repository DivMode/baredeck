//! The action list on the right of the deck screen (ADR 0007 decision 1):
//! every installed plugin's key actions (`for_keys`), grouped by plugin. Click
//! an action to put it on the selected key, or drag it onto any key.

use super::{settings::SettingsSection, *};

impl AppView {
    /// The right column of the deck screen: every installed plugin's key
    /// actions grouped by plugin, each heading carrying its name, a condition
    /// dot when the deck runs it, and a Settings link to its Settings section.
    pub(super) fn render_action_list(
        &self,
        deck: &DeckScreen,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut list = div()
            .id("actions")
            .debug_selector(|| "actions".into())
            .w(px(320.))
            .flex_none()
            .bg(rgb(PANEL))
            .border_l_1()
            .border_color(rgb(EDGE))
            .p(px(20.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .overflow_y_scroll()
            .child(label("Actions"));

        let installed = match &self.installed {
            None => return list.child(text(13., MUTED).child("Reading the installed plugins…")),
            Some(Err(error)) => {
                return list.child(
                    text(13., RED)
                        .line_height(relative(1.5))
                        .child(format!("Could not list the plugins: {error}.")),
                );
            }
            Some(Ok(installed)) => installed,
        };

        if installed.is_empty() {
            let folder = match &self.effects.plugins {
                Ok(folder) => folder.display().to_string(),
                Err(_) => "the plugins folder beside the default deck.toml".to_owned(),
            };
            return list
                .child(text(13., MUTED).line_height(relative(1.5)).child(format!(
                    "No plugins are installed. A plugin is a .sdPlugin folder; put it in {folder}."
                )))
                .child(div().flex().child(
                    button("open install", "Install a plugin", Emphasis::Secondary).on_click(
                        cx.listener(|app, _: &ClickEvent, _, cx| {
                            app.show_settings_section(SettingsSection::Install, cx)
                        }),
                    ),
                ));
        }

        let mut position: usize = 0;
        for (group_index, plugin) in installed.iter().enumerate() {
            let runs = plugin.cannot_run.is_none();
            let enabled = deck.session.writable() && runs;
            let in_use = self
                .state
                .in_use
                .iter()
                .find(|used| used.uuid == plugin.uuid);

            let uuid = plugin.uuid.clone();
            let settings_selector = format!("settings of {uuid}");
            let settings_link = div()
                .id(("action-list-settings", group_index))
                .debug_selector(move || settings_selector)
                .flex_none()
                .text_size(px(12.))
                .text_color(rgb(ACCENT))
                .cursor_pointer()
                .hover(|style| style.text_color(rgb(TEXT)))
                .child("Settings")
                .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                    app.show_plugin_settings(uuid.clone(), cx)
                }));

            let heading = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .children(in_use.map(|used| condition_dot(&used.condition)))
                .child(
                    text(14., if runs { TEXT } else { MUTED })
                        .font_weight(FontWeight::SEMIBOLD)
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .child(plugin.name.clone()),
                )
                .child(settings_link);

            let mut actions = div().flex().flex_col().gap(px(6.));
            let mut any_action = false;
            for offered in plugin.actions.iter().filter(|offered| offered.for_keys) {
                any_action = true;
                let indices: Vec<_> = deck.assigned_keys(&offered.uuid).collect();
                let chosen = deck.selected.is_some_and(|index| indices.contains(&index));
                let assignment = if indices.is_empty() {
                    text(12., MUTED)
                        .debug_selector(|| format!("{} Unused", offered.uuid))
                        .child("Unused")
                } else {
                    div()
                        .flex()
                        .flex_none()
                        .flex_wrap()
                        .justify_end()
                        .gap(px(4.))
                        .max_w(px(116.))
                        .children(indices.into_iter().map(|index| {
                            let selected = deck.selected == Some(index);
                            div()
                                .id(("assigned", index))
                                .debug_selector(move || format!("action key {}", index + 1))
                                .flex_none()
                                .w(px(26.))
                                .h(px(22.))
                                .text_size(px(12.))
                                .line_height(px(22.))
                                .text_center()
                                .font_weight(FontWeight::SEMIBOLD)
                                .rounded(px(5.))
                                .bg(if selected {
                                    rgb(ACCENT)
                                } else {
                                    rgba(0x82b2ff22)
                                })
                                .text_color(rgb(if selected { BACKGROUND } else { ACCENT }))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(TEXT)).text_color(rgb(BACKGROUND)))
                                .child((index + 1).to_string())
                                // Keep the parent row's drag and assignment
                                // handlers off this navigation target.
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    app.select(Some(index), cx)
                                }))
                        }))
                };
                let selector = offered.uuid.clone();
                let mut row = div()
                    .id(("action", position))
                    .debug_selector(|| selector)
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(7.))
                    .border_1()
                    .text_size(px(13.))
                    .when(chosen, |this| {
                        this.bg(rgba(0x82b2ff33))
                            .border_color(rgb(ACCENT))
                            .text_color(rgb(TEXT))
                    })
                    .when(!chosen, |this| {
                        this.bg(rgb(FRAME))
                            .border_color(rgb(EDGE))
                            .text_color(rgb(if enabled { TEXT } else { MUTED }))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .child(offered.name.clone()),
                    )
                    .child(assignment);
                position += 1;

                if enabled {
                    row = row
                        .cursor_pointer()
                        .hover(|style| style.border_color(rgb(MUTED)))
                        .on_drag(
                            DragPayload::Action {
                                uuid: offered.uuid.clone(),
                                name: offered.name.clone(),
                            },
                            |drag, _, _, cx| cx.new(|_| DragPreview(drag.clone())),
                        );
                    if let Some(index) = deck.selected
                        && !chosen
                    {
                        let action_uuid = offered.uuid.clone();
                        row = row.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                            app.put_action(index, action_uuid.clone(), window, cx)
                        }));
                    }
                }
                actions = actions.child(row);
            }

            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(heading)
                    .children(plugin.cannot_run.as_ref().map(|reason| {
                        text(13., RED)
                            .line_height(relative(1.5))
                            .child(format!("Can't run: {reason}."))
                    }))
                    .when(any_action, |this| this.child(actions)),
            );
        }

        list.child(text(12., MUTED).child("Plugins run as you, with your access."))
    }
}
