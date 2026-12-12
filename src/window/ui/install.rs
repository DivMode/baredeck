//! Installing and updating plugins from GitHub in the window (ADR 0006
//! decision 9, ADR 0007 decision 3). Settings' "Install a plugin" section
//! takes a repository, looks its release up and checks the archive, shows
//! what it would install with the trust statement, and installs only once the
//! user confirms; each plugin installed from GitHub has Update in its own
//! Settings section. Every step, check and message is the command's own
//! (`plugin::install`). Each step runs on a thread of its own, started by the
//! user's click and gone when the step ends: never on the window's thread,
//! GPUI's background executor or the deck's loop (ADR 0004), and nothing runs
//! until the user asks.

use std::thread;

use tokio::sync::oneshot;

use crate::plugin::install::{self, Kind, Offer};

use super::*;

/// Which Settings section owns the active install or update step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum InstallTarget {
    #[default]
    Install,
    Plugin(String),
}

/// What the install or update is doing.
#[derive(Default)]
pub(super) enum Install {
    #[default]
    Idle,
    /// A step runs on its thread: what the section says meanwhile.
    Working(String),
    /// A release was looked up and checked, and waits for Install, or
    /// Update, or Cancel. Nothing is written yet.
    Confirm(Box<Offer>),
    /// A step failed: why, in the command's words.
    Failed(String),
    /// What was installed, and where.
    Done(String),
}

impl AppView {
    /// Look up: the release of the repository typed into the field.
    fn look_up(&mut self, cx: &mut Context<Self>) {
        if matches!(self.install, Install::Working(_)) {
            return;
        }
        self.install_target = InstallTarget::Install;
        let argument = self.install_field.read(cx).text().trim().to_owned();
        let directory = self.effects.plugins.clone();
        let fetch = Arc::clone(&self.effects.fetch);
        drop(self.work(
            format!("Looking up {argument}…"),
            move || {
                let (repository, tag) = install::parse(&argument)?;
                let directory = directory.map_err(anyhow::Error::msg)?;
                install::look_up(fetch.as_ref(), &directory, repository, tag.as_deref(), None)
            },
            Self::show_offer,
            cx,
        ));
    }

    /// Shows what a lookup found, to confirm; a lookup that ends once the
    /// window has closed is forgotten, so its archive isn't kept.
    fn show_offer(&mut self, offer: Offer, _: &mut Context<Self>) {
        self.install = if self.window.is_some() {
            Install::Confirm(Box::new(offer))
        } else {
            Install::Idle
        };
    }

    /// The window closed: what the section showed is forgotten, the
    /// downloaded archive of a release waiting to be confirmed among it. A
    /// step under way finishes; an install the user confirmed still lands.
    pub(super) fn forget_install(&mut self) {
        if !matches!(self.install, Install::Working(_)) {
            self.install = Install::Idle;
            self.install_target = InstallTarget::Install;
        }
    }

    /// Update, in a plugin's Settings section: the latest release of the
    /// repository it came from, which must hold the same plugin.
    fn look_up_update(&mut self, uuid: String, cx: &mut Context<Self>) {
        if matches!(self.install, Install::Working(_)) {
            return;
        }
        self.install_target = InstallTarget::Plugin(uuid.clone());
        let directory = self.effects.plugins.clone();
        let fetch = Arc::clone(&self.effects.fetch);
        drop(self.work(
            format!("Looking up the latest release of {uuid}…"),
            move || {
                let directory = directory.map_err(anyhow::Error::msg)?;
                let repository = install::recorded(&directory, &uuid)?;
                install::look_up(fetch.as_ref(), &directory, repository, None, Some(&uuid))
            },
            Self::show_offer,
            cx,
        ));
    }

    /// Install, or Update, under what a lookup found: writes it, then has
    /// the plugin lists and the deck look again.
    fn confirm_install(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.install, Install::Confirm(_)) {
            return;
        }
        let Install::Confirm(mut offer) = std::mem::take(&mut self.install) else {
            return;
        };
        let kind = offer.kind();
        let doing = match kind {
            Kind::Install => "Installing…",
            Kind::Update => "Updating…",
        };
        self.installing = self.work(
            doing.to_owned(),
            move || {
                let folder = offer.write(kind)?;
                Ok(offer.outcome(&folder, kind))
            },
            |app, said, cx| {
                app.install = Install::Done(said);
                app.plugins_changed(cx);
            },
            cx,
        );
    }

    /// Cancel, under what a lookup found: forgets it, having written
    /// nothing.
    fn cancel_install(&mut self, cx: &mut Context<Self>) {
        if matches!(self.install, Install::Confirm(_)) {
            self.install = Install::Idle;
            cx.notify();
        }
    }

    /// Runs `step` on a thread of its own, saying `doing` meanwhile, and
    /// hands its result to `then` on the window's thread, or shows why it
    /// failed. Refused while a step runs, so none is started twice.
    fn work<T: Send + 'static>(
        &mut self,
        doing: String,
        step: impl FnOnce() -> Result<T> + Send + 'static,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Option<thread::JoinHandle<()>> {
        if matches!(self.install, Install::Working(_)) {
            return None;
        }
        let (send, result) = oneshot::channel();
        let started = thread::Builder::new()
            .name("plugin install".to_owned())
            .spawn(move || {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the receiver is dropped only once the view is gone, leaving nothing to tell"
                )]
                let _ = send.send(step().map_err(|error| format!("{error:#}")));
            });
        let started = match started {
            Ok(started) => started,
            Err(error) => {
                self.install =
                    Install::Failed(format!("Could not start a thread to install: {error}."));
                cx.notify();
                return None;
            }
        };
        self.install = Install::Working(doing);
        cx.spawn(async move |this, cx| {
            let result = result
                .await
                .unwrap_or_else(|_| Err("The install stopped without an answer.".to_owned()));
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only once the view is gone, leaving nothing to update"
            )]
            let _ = this.update(cx, |app, cx| {
                match result {
                    Ok(value) => then(app, value, cx),
                    Err(error) => app.install = Install::Failed(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
        Some(started)
    }

    /// The "Install a plugin" section's body: repository input, Look up, and
    /// status or confirmation for lookups started here.
    pub(super) fn render_install(&self, cx: &mut Context<Self>) -> gpui::Div {
        let working = matches!(self.install, Install::Working(_));
        let look_up = button("look up", "Look up", Emphasis::Secondary)
            .when(working, |this| this.opacity(0.5))
            .when(!working, |this| {
                this.on_click(cx.listener(|app, _: &ClickEvent, _, cx| app.look_up(cx)))
            });
        let part = div().flex().flex_col().gap(px(10.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(260.))
                        .debug_selector(|| "install field".into())
                        .child(self.install_field.clone()),
                )
                .child(look_up),
        );
        if self.install_target == InstallTarget::Install {
            part.child(self.render_install_state(
                "A repository whose releases hold a plugin, as github.com/<owner>/<repo>, \
                 with /<plugin UUID> for one of several plugins and @<tag> for one release. \
                 Nothing is installed until you confirm.",
                cx,
            ))
        } else if let Install::Working(doing) = &self.install {
            part.child(text(13., MUTED).child(doing.clone()))
        } else {
            part.child(text(13., MUTED).line_height(relative(1.5)).child(
                "A repository whose releases hold a plugin, as github.com/<owner>/<repo>, \
                 with /<plugin UUID> for one of several plugins and @<tag> for one release. \
                 Nothing is installed until you confirm.",
            ))
        }
    }

    /// Update card for a plugin's Settings section, shown when the plugin was
    /// installed from GitHub (`plugin.source`) or an update for it is active.
    pub(super) fn render_plugin_update(
        &self,
        plugin: &plugin::Installed,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let active = self.install_target == InstallTarget::Plugin(plugin.uuid.clone());
        if !plugin.source && !active {
            return None;
        }
        let working = matches!(self.install, Install::Working(_));
        let availability = if working {
            Availability::Disabled
        } else {
            Availability::Enabled
        };
        let mut body = div().flex().flex_col().gap(px(12.));
        if plugin.source {
            let selector = format!("update {}", plugin.uuid);
            let mut update = pill(
                SharedString::from(format!("update {}", plugin.uuid)),
                "Update",
                Pick::Other,
                availability,
            )
            .debug_selector(move || selector);
            if !working {
                let uuid = plugin.uuid.clone();
                update = update.on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                    app.look_up_update(uuid.clone(), cx)
                }));
            }
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        text(13., MUTED)
                            .flex_1()
                            .min_w(px(0.))
                            .child("Installed from GitHub."),
                    )
                    .child(update),
            );
        }
        if active && !matches!(self.install, Install::Idle) {
            body = body.child(self.render_install_state("", cx));
        }
        Some(section("Update", body))
    }

    fn render_install_state(&self, idle: &str, cx: &mut Context<Self>) -> gpui::Div {
        match &self.install {
            Install::Idle => text(13., MUTED)
                .line_height(relative(1.5))
                .child(idle.to_owned()),
            Install::Working(doing) => text(13., MUTED).child(doing.clone()),
            Install::Failed(error) => text(13., RED)
                .line_height(relative(1.5))
                .child(error.clone()),
            Install::Done(said) => text(13., TEXT)
                .line_height(relative(1.5))
                .child(said.clone()),
            Install::Confirm(offer) => render_offer(offer, cx),
        }
    }
}

/// What a lookup found, the trust statement, and Install, or Update, and
/// Cancel.
fn render_offer(offer: &Offer, cx: &mut Context<AppView>) -> gpui::Div {
    let kind = offer.kind();
    let mut facts = div().flex().flex_col().gap(px(4.));
    for (name, value) in offer.facts() {
        facts = facts.child(
            div()
                .flex()
                .gap(px(12.))
                .child(text(13., MUTED).w(px(110.)).flex_none().child(name))
                .child(text(13., TEXT).flex_1().min_w(px(0.)).child(value)),
        );
    }
    let name = match kind {
        Kind::Install => "Install",
        Kind::Update => "Update",
    };
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(facts)
        .when(kind == Kind::Update, |this| {
            this.child(text(13., AMBER).line_height(relative(1.5)).child(
                "This plugin is installed already. Update replaces its folder with this \
                 release, keeping nothing of the old one.",
            ))
        })
        .when_some(offer.other_source(), |this, from| {
            this.child(
                text(13., RED)
                    .line_height(relative(1.5))
                    .debug_selector(|| "other source".into())
                    .child(format!(
                        "The installed copy came from {from}, not from this repository. \
                         Updating gives this release's program everything the plugin is \
                         given now: its settings in deck.toml, any token or key among them, \
                         and the settings it saved."
                    )),
            )
        })
        .child(
            text(13., TEXT)
                .line_height(relative(1.5))
                .child(install::TRUST),
        )
        .child(
            div()
                .flex()
                .gap(px(12.))
                .child(
                    button("install", name, Emphasis::Primary).on_click(
                        cx.listener(|app, _: &ClickEvent, _, cx| app.confirm_install(cx)),
                    ),
                )
                .child(
                    button("cancel install", "Cancel", Emphasis::Secondary)
                        .on_click(cx.listener(|app, _: &ClickEvent, _, cx| app.cancel_install(cx))),
                ),
        )
}
