//! The Settings screen (ADR 0007 decision 3): a section list on the left,
//! showing one section at a time — General, Stream Deck, one section per
//! installed plugin, and Install a plugin.

use gpui::MouseUpEvent;

use super::*;

/// Memory is available one reading before CPU. Keep each total unknown
/// until every contributing process has a reading for that column.
#[derive(Clone, Copy)]
struct Resources {
    memory: Option<u64>,
    cpu: Option<f64>,
}

fn plugin_status(condition: &Condition) -> (&'static str, u32) {
    match condition {
        Condition::Starting { .. } => ("Starting", MUTED),
        Condition::Running { .. } => ("Running", TEXT),
        Condition::NotRunning => ("Not running", AMBER),
        Condition::CannotRun(_) => ("Can't run", RED),
    }
}

impl Resources {
    fn plus(self, other: Self) -> Self {
        Self {
            memory: self
                .memory
                .zip(other.memory)
                .and_then(|(a, b)| a.checked_add(b)),
            cpu: self.cpu.zip(other.cpu).map(|(a, b)| a + b),
        }
    }

    fn memory_text(self) -> String {
        // The same MB as macOS's footprint tool.
        self.memory.map_or_else(
            || "—".to_owned(),
            |bytes| format!("{:.1} MB", bytes as f64 / (1024. * 1024.)),
        )
    }

    fn cpu_text(self) -> String {
        self.cpu
            .map_or_else(|| "—".to_owned(), |cpu| format!("{cpu:.1}%"))
    }
}

/// Which section of Settings is shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum SettingsSection {
    #[default]
    General,
    StreamDeck,
    /// Resolve this action against the scan started on entry to Settings.
    ForAction(String),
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
                                .track_scroll(&self.settings_scroll)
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
            SettingsSection::ForAction(_) => {
                text(14., MUTED).child("Reading the installed plugins…")
            }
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
        let other = match &self.login {
            Some(Ok(LoginItem::Other(other))) => Some(other.clone()),
            _ => None,
        };
        let login_enabled = enabled && other.is_none();
        let startup_note = match (&self.login, &other, &self.tray_error) {
            (Some(Err(error)), ..) => {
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
            .child(section("Resource usage", self.render_usage(cx)))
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
                        .debug_selector(|| "login".into())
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

    fn resources(&self, pid: Option<u32>) -> Resources {
        let cost = pid.and_then(|pid| self.costs.get(&pid));
        Resources {
            memory: cost.map(|cost| cost.usage.memory),
            cpu: cost.and_then(|cost| cost.cpu),
        }
    }

    /// The deck reports one entry per plugin, however many keys use it.
    /// Show all of them, but count only processes the sampler tracks.
    fn render_usage(&self, cx: &mut Context<Self>) -> gpui::Div {
        let plugins = &self.state.in_use;
        let mut active = 0;
        let mut subtotal = Resources {
            memory: Some(0),
            cpu: Some(0.),
        };
        for pid in self.plugin_pids() {
            active += 1;
            subtotal = subtotal.plus(self.resources(Some(pid)));
        }
        let host = self.resources(Some(self.host));
        let editor = self.resources(Some(std::process::id()));
        let total = host.plus(editor).plus(subtotal);
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                usage_row("Process", div().child("Status"), "Memory", "CPU")
                    .text_size(px(12.))
                    .text_color(rgb(MUTED)),
            )
            .child(
                usage_row("Total", div(), total.memory_text(), total.cpu_text())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(18.))
                    .pb(px(10.))
                    .mb(px(4.))
                    .border_b_1()
                    .border_color(rgb(EDGE)),
            )
            .child(usage_row(
                concat!("BareDeck host ", env!("CARGO_PKG_VERSION")),
                div().child("Running"),
                host.memory_text(),
                host.cpu_text(),
            ))
            .child(usage_row(
                "BareDeck editor",
                div().child("Running"),
                editor.memory_text(),
                editor.cpu_text(),
            ));

        if plugins.is_empty() {
            body = body.child(text(13., MUTED).py(px(5.)).child("No keys use plugins."));
        } else {
            body = body.child(
                usage_row(
                    format!("Plugins ({})", plugins.len()),
                    div().child(format!("{active} active")),
                    subtotal.memory_text(),
                    subtotal.cpu_text(),
                )
                .font_weight(FontWeight::SEMIBOLD),
            );
        }
        for plugin in plugins {
            let (status, color) = plugin_status(&plugin.condition);
            let usage = self.resources(plugin.condition.pid());
            let uuid = plugin.uuid.clone();
            let id: SharedString = format!("usage {uuid}").into();
            let row = usage_row(
                plugin.name.clone(),
                text(13., color)
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .child(condition_dot(&plugin.condition))
                    .child(status),
                usage.memory_text(),
                usage.cpu_text(),
            )
            .pl(px(16.))
            .rounded(px(5.))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(FRAME)))
            .id(id.clone())
            .debug_selector(move || id.into())
            .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                app.select_settings_section(SettingsSection::Plugin(uuid.clone()), cx)
            }));
            body = body.child(row);
        }
        body.child(text(12., MUTED).mt(px(8.)).child(format!(
            "Updates every {} s · 100% CPU is one core · A dash means no reading",
            COST_INTERVAL.as_secs()
        )))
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

    /// Keep the link separate from the controls so an edit never navigates.
    pub(super) fn settings_key_card(
        &self,
        deck: &DeckScreen,
        index: usize,
        action: &str,
        controls: Option<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let selected = deck.selected == Some(index);
        let link = div()
            .id(("settings-key", index))
            .debug_selector(move || format!("settings key {}", index + 1))
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(14.))
            .py(px(9.))
            .rounded(px(8.))
            .text_size(px(14.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(ACCENT))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(FRAME)).text_color(rgb(TEXT)))
            .child(
                div()
                    .flex_1()
                    .child(format!("Key {} · {}", index + 1, action)),
            )
            .child(div().text_size(px(12.)).child("Show on deck →"))
            .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                app.done_settings(cx);
                app.select(Some(index), cx);
            }));
        let card = div()
            .flex()
            .flex_col()
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(if selected { ACCENT } else { EDGE }))
            .bg(rgb(PANEL))
            .when(selected, |this| {
                this.debug_selector(move || format!("selected settings key {}", index + 1))
                    .bg(rgba(0x82b2ff1a))
            })
            .child(link)
            .children(controls);
        card.when(self.reveal_selection && selected, |card| {
            // The status, shared fields and preceding keys all vary
            // in height. Use the actual card bounds after layout.
            let scroll = self.settings_scroll.clone();
            let view = cx.entity_id();
            div()
                .child(card)
                .on_children_prepainted(move |bounds, _, cx| {
                    let viewport = scroll.bounds();
                    let key = bounds[0];
                    if key.bottom() > viewport.bottom() {
                        scroll
                            .set_offset(gpui::point(px(0.), viewport.top() - key.top() + px(12.)));
                        cx.defer(move |cx| cx.notify(view));
                    }
                })
        })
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
            let (status, color) = plugin_status(&used.condition);
            let doing = match &used.condition {
                Condition::Starting { .. } | Condition::Running { .. } => {
                    let usage = self.resources(used.condition.pid());
                    format!(
                        "{status} · Memory {} · CPU {}",
                        usage.memory_text(),
                        usage.cpu_text()
                    )
                }
                Condition::NotRunning => status.to_owned(),
                Condition::CannotRun(reason) => format!("{status}: {reason}"),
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
            .when_some(plugin.installed, |this, installed| {
                this.children(self.render_key_options(installed, deck, availability, cx))
            })
            .children(update)
    }
}

fn usage_row(
    name: impl Into<SharedString>,
    status: gpui::Div,
    memory: impl Into<SharedString>,
    cpu: impl Into<SharedString>,
) -> gpui::Div {
    let name = name.into();
    let memory = memory.into();
    let cpu = cpu.into();
    div()
        .debug_selector(|| format!("{name} {memory} {cpu}"))
        .flex()
        .items_center()
        .py(px(4.))
        .gap(px(12.))
        .text_size(px(13.))
        .child(div().flex_1().min_w(px(0.)).truncate().child(name))
        .child(status.w(px(114.)).flex_none())
        .child(div().w(px(116.)).flex_none().text_right().child(memory))
        .child(div().w(px(82.)).flex_none().text_right().child(cpu))
}
