//! The Settings screen (ADR 0007 decision 3): a section list on the left,
//! showing one section at a time — General, Stream Deck, one section per
//! installed plugin, and Install a plugin.

use gpui::MouseUpEvent;

use super::*;

/// Which section of Settings is shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum SettingsSection {
    #[default]
    General,
    StreamDeck,
    Plugin(String),
    Install,
}

/// One plugin entry in the Settings section list: from the installed list,
/// or from `state.in_use` if the deck still runs one that isn't listed yet.
struct ListedPlugin<'a> {
    uuid: &'a str,
    name: &'a str,
    installed: Option<&'a plugin::Installed>,
    in_use: Option<&'a plugin::InUse>,
}

impl AppView {
    /// Plugins shown as sections in Settings: every installed plugin in list
    /// order, followed by any running plugin not in that list.
    fn listed_plugins(&self) -> Vec<ListedPlugin<'_>> {
        let mut plugins = Vec::new();
        if let Some(Ok(installed)) = &self.installed {
            for plugin in installed {
                let in_use = self
                    .state
                    .in_use
                    .iter()
                    .find(|used| used.uuid == plugin.uuid);
                plugins.push(ListedPlugin {
                    uuid: &plugin.uuid,
                    name: &plugin.name,
                    installed: Some(plugin),
                    in_use,
                });
            }
        }
        for used in &self.state.in_use {
            if !plugins.iter().any(|listed| listed.uuid == used.uuid) {
                plugins.push(ListedPlugin {
                    uuid: &used.uuid,
                    name: &used.name,
                    installed: None,
                    in_use: Some(used),
                });
            }
        }
        plugins
    }

    /// The Settings screen: a section list on the left, one active section on
    /// the right, and the shared status line at the bottom.
    pub(super) fn render_settings(
        &self,
        deck: &DeckScreen,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let listed = self.listed_plugins();
        let sidebar = self.render_settings_sidebar(&listed, cx);
        let content = self.render_settings_section(deck, &listed, cx);

        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .children(self.banner(deck, ""))
            .child(
                div().flex_1().flex().min_h(px(0.)).child(sidebar).child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(0.))
                        .flex()
                        .flex_col()
                        .children(self.render_notice(deck, cx))
                        .child(
                            div()
                                .id("settings")
                                .debug_selector(|| "settings screen".into())
                                .flex_1()
                                .min_h(px(0.))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .p(px(28.))
                                .child(
                                    div()
                                        .max_w(px(620.))
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .gap(px(20.))
                                        .child(content),
                                ),
                        ),
                ),
            )
            .child(self.render_status())
    }

    fn render_settings_sidebar(
        &self,
        listed: &[ListedPlugin<'_>],
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let mut nav = div()
            .id("settings-nav")
            .w(px(228.))
            .flex_none()
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(EDGE))
            .p(px(14.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .overflow_y_scroll()
            .child(self.nav_item("nav general", "General", None, SettingsSection::General, cx))
            .child(self.nav_item(
                "nav stream-deck",
                "Stream Deck",
                None,
                SettingsSection::StreamDeck,
                cx,
            ));

        nav = nav.child(
            div()
                .pt(px(12.))
                .pb(px(4.))
                .px(px(10.))
                .child(label("Plugins")),
        );

        if listed.is_empty() && self.installed.is_none() {
            nav = nav.child(
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .child(text(12., MUTED).child("Reading…")),
            );
        } else {
            for plugin in listed {
                let id = format!("nav {}", plugin.uuid);
                nav = nav.child(self.nav_item(
                    id,
                    plugin.name,
                    plugin.in_use.map(|used| &used.condition),
                    SettingsSection::Plugin(plugin.uuid.to_owned()),
                    cx,
                ));
            }
        }

        nav = nav
            .child(div().my(px(8.)).h(px(1.)).bg(rgb(EDGE)))
            .child(self.nav_item(
                "nav install",
                "Install a plugin",
                None,
                SettingsSection::Install,
                cx,
            ));

        nav
    }

    fn nav_item(
        &self,
        id: impl Into<SharedString>,
        name: &str,
        condition: Option<&Condition>,
        target: SettingsSection,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id: SharedString = id.into();
        let chosen = self.settings_section == target;
        let selector = id.clone();
        div()
            .id(id)
            .debug_selector(move || selector.into())
            .px(px(10.))
            .py(px(7.))
            .rounded(px(7.))
            .flex()
            .items_center()
            .gap(px(8.))
            .cursor_pointer()
            .when(chosen, |this| {
                this.bg(rgba(0x82b2ff26))
                    .text_color(rgb(TEXT))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!chosen, |this| {
                this.text_color(rgb(MUTED))
                    .hover(|style| style.bg(rgb(FRAME)).text_color(rgb(TEXT)))
            })
            .children(condition.map(condition_dot))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .text_size(px(13.))
                    .child(name.to_owned()),
            )
            .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                app.select_settings_section(target.clone(), cx)
            }))
    }

    fn render_settings_section(
        &self,
        deck: &DeckScreen,
        listed: &[ListedPlugin<'_>],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let availability = if deck.session.writable() {
            Availability::Enabled
        } else {
            Availability::Disabled
        };

        match &self.settings_section {
            SettingsSection::General => self.render_general_section(deck, availability, cx),
            SettingsSection::StreamDeck => self.render_stream_deck_section(deck, cx),
            SettingsSection::Plugin(uuid) => {
                self.render_plugin_section(uuid, deck, listed, availability, cx)
            }
            SettingsSection::Install => div()
                .flex()
                .flex_col()
                .gap(px(18.))
                .child(
                    text(20., TEXT)
                        .font_weight(FontWeight::BOLD)
                        .child("Install a plugin"),
                )
                .child(section("Install from GitHub", self.render_install(cx))),
        }
    }

    fn render_general_section(
        &self,
        deck: &DeckScreen,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let enabled = deck.session.writable();
        let other = match &self.login.item {
            Some(LoginItem::Other(other)) => Some(other.clone()),
            _ => None,
        };
        let login_enabled = enabled && other.is_none();
        let startup_note = match (&self.login.error, &other, &self.tray_error) {
            (Some(error), ..) => {
                Some(text(13., RED).child(format!("Could not change the login item: {error}")))
            }
            (_, Some(other), _) => Some(text(13., MUTED).child(format!(
                "Another login item starts BareDeck ({other}), so this one stays off."
            ))),
            (.., Some(error)) => {
                Some(text(13., AMBER).child(format!("The icon could not be shown: {error}")))
            }
            _ => None,
        };
        let login_availability = if login_enabled {
            Availability::Enabled
        } else {
            Availability::Disabled
        };
        let start_at_login = if deck.session.file().config.start_at_login {
            Turn::On
        } else {
            Turn::Off
        };
        let show_icon = if deck.session.file().config.show_menu_bar_icon {
            Turn::On
        } else {
            Turn::Off
        };

        div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .child(
                text(20., TEXT)
                    .font_weight(FontWeight::BOLD)
                    .child("General"),
            )
            .child(section(
                "Startup",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        switch(
                            "login",
                            "Start when I log in",
                            start_at_login,
                            login_availability,
                        )
                        .when(login_enabled, |this| {
                            this.on_click(cx.listener(|app, _: &ClickEvent, _, cx| {
                                app.flip(Switch::StartAtLogin, cx)
                            }))
                        }),
                    )
                    .child(switch("icon", SHOW_ICON, show_icon, availability).when(
                        enabled,
                        |this| {
                            this.on_click(cx.listener(|app, _: &ClickEvent, _, cx| {
                                app.flip(Switch::ShowMenuBarIcon, cx)
                            }))
                        },
                    ))
                    .children(startup_note),
            ))
            .child(section(
                "Deck file",
                text(13., MUTED).child(format!("{}", self.path.display())),
            ))
    }

    fn render_stream_deck_section(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> gpui::Div {
        let enabled = deck.session.writable();
        let brightness = deck.session.edits().brightness;
        let slider_bounds = self.slider.clone();
        let fraction = f32::from(brightness) / 100.;
        let slider = div()
            .id("brightness")
            .debug_selector(|| "brightness".into())
            .relative()
            .w(px(260.))
            .h(px(20.))
            .when(enabled, |this| {
                this.cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, event: &MouseDownEvent, _, cx| {
                            app.begin_brightness_at(event.position.x, cx)
                        }),
                    )
                    .on_mouse_move(cx.listener(|app, event: &MouseMoveEvent, _, cx| {
                        if event.dragging() {
                            app.drag_brightness_at(event.position.x, cx)
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|app, event: &MouseUpEvent, window, cx| {
                            app.finish_brightness_at(event.position.x, window, cx)
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|app, event: &MouseUpEvent, window, cx| {
                            app.finish_brightness_at(event.position.x, window, cx)
                        }),
                    )
            })
            .child(
                canvas(
                    move |bounds, _, _| slider_bounds.set(bounds),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .h(px(4.))
                    .w_full()
                    .rounded(px(2.))
                    .bg(rgb(EDGE)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .h(px(4.))
                    .w(relative(fraction))
                    .rounded(px(2.))
                    .bg(rgb(if enabled { ACCENT } else { MUTED })),
            )
            .child(
                div()
                    .absolute()
                    .top(px(2.))
                    .left(relative(fraction))
                    .ml(px(-8.))
                    .size(px(16.))
                    .rounded(px(8.))
                    .bg(rgb(TEXT)),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .child(
                text(20., TEXT)
                    .font_weight(FontWeight::BOLD)
                    .child("Stream Deck"),
            )
            .child(section(
                "Brightness",
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(text(14., TEXT).child("Brightness"))
                    .child(slider)
                    .child(text(14., MUTED).w(px(40.)).child(format!("{brightness}%"))),
            ))
    }

    fn render_plugin_section(
        &self,
        uuid: &str,
        deck: &DeckScreen,
        listed: &[ListedPlugin<'_>],
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let selector = format!("section {uuid}");
        let wrapper = div()
            .debug_selector(move || selector)
            .flex()
            .flex_col()
            .gap(px(18.));

        let Some(plugin) = listed.iter().find(|plugin| plugin.uuid == uuid) else {
            let message = if self.installed.is_none() {
                "Reading the installed plugins…"
            } else {
                "This plugin is not installed."
            };
            return wrapper.child(text(14., MUTED).child(message));
        };

        let status_body = if let Some(used) = plugin.in_use {
            let (doing, color) = match &used.condition {
                Condition::Starting { pid } => {
                    let cost = pid.and_then(|pid| self.costs.get(&pid));
                    (format!("Starting · {}", cost_text(cost)), MUTED)
                }
                Condition::Running { pid } => {
                    let cost = pid.and_then(|pid| self.costs.get(&pid));
                    (format!("Running · {}", cost_text(cost)), TEXT)
                }
                Condition::NotRunning => ("Not running".to_owned(), AMBER),
                Condition::CannotRun(reason) => (format!("Can't run: {reason}"), RED),
            };
            let restart = (!matches!(used.condition, Condition::CannotRun(_))).then(|| {
                let uuid = used.uuid.clone();
                button(format!("restart {uuid}"), "Restart", Emphasis::Secondary)
                    .flex_none()
                    .on_click(cx.listener(move |app, _: &ClickEvent, _, _| {
                        app.restart(uuid.clone());
                    }))
            });
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(condition_dot(&used.condition))
                        .child(text(13., color).flex_1().min_w(px(0.)).child(doing))
                        .children(restart),
                )
                .child(text(13., MUTED).line_height(relative(1.5)).child(
                    "Plugins run as you, with your access. Their memory and CPU are read every 2 s while this window is open.",
                ))
        } else if let Some(reason) = plugin.installed.and_then(|p| p.cannot_run.as_deref()) {
            div().child(
                text(13., RED)
                    .line_height(relative(1.5))
                    .child(format!("Can't run: {reason}.")),
            )
        } else {
            div().child(text(13., MUTED).child("No key uses it, so it isn't running."))
        };

        let fields = plugin
            .installed
            .and_then(|installed| self.render_plugin_fields(installed, deck, availability, cx));
        let update = plugin
            .installed
            .and_then(|installed| self.render_plugin_update(installed, cx));

        wrapper
            .child(
                text(20., TEXT)
                    .font_weight(FontWeight::BOLD)
                    .child(plugin.name.to_owned()),
            )
            .child(section("Status", status_body))
            .children(fields)
            .children(update)
    }
}
