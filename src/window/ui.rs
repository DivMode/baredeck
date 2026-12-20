//! BareDeck's state and its window (ADR 0007): the deck in the middle with
//! the selected key's settings underneath and every installed plugin's actions
//! on the right, edits that save themselves to deck.toml, and Settings by
//! section in the same window.

use std::{
    cell::Cell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    config::{ConfigFile, FileState, KEYS, Key, Reading},
    deck,
    plugin::{
        self, Condition,
        cost::{self, Usage},
    },
    render::{PREVIEW_SCALE, Phase, Renderer},
    service::LoginItem,
    state::{Face, PluginNote},
};
use anyhow::Result;
use gpui::{
    AnyElement, AppContext, Bounds, ClickEvent, Context, ElementId, Entity, FontWeight, Hsla,
    Image, ImageFormat, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement,
    Pixels, Render, RenderImage, SharedString, Styled, Task, Window, WindowHandle, canvas, div,
    img, prelude::*, px, relative, rgb, rgba,
};

use super::{
    Exit, WAIT_NOTICE,
    deck::{DeckFile, Edits, Switch, Turn, writable},
    input::{self, TextInput},
    ipc::{Event, View},
    keys,
    session::{Access, Change, Device, EditSession, Flip, Next, Notice, Scope},
    status::{self, Facts, File, Status},
};

// A plugin key's settings as its plugin's `baredeck.json` describes them.
mod fields;
// Installing and updating plugins from GitHub.
mod install;
// The action list on the right of the deck screen.
mod library;
// Settings by section: General, Stream Deck, each installed plugin, Install.
mod settings;

use install::InstallTarget;
use settings::SettingsSection;

const KEY: f32 = 108.;
const GAP: f32 = 14.;

const BACKGROUND: u32 = 0x0b0d12;
const PANEL: u32 = 0x12151c;
pub(super) const FRAME: u32 = 0x1a1d24;
pub(super) const EDGE: u32 = 0x2a2f3a;
pub(super) const TEXT: u32 = 0xeef1f6;
pub(super) const MUTED: u32 = 0x8d97a8;
pub(super) const ACCENT: u32 = 0x82b2ff;
const GREEN: u32 = 0x7ee4ca;
const AMBER: u32 = 0xffc260;
const RED: u32 = 0xff8189;

/// How often the window reads process costs.
const COST_INTERVAL: Duration = Duration::from_secs(2);

const CHANGED_ON_DISK: &str = "deck.toml was changed outside BareDeck. Reload it to see those changes; your unsaved changes here are then discarded.";

#[cfg(target_os = "macos")]
const SHOW_ICON: &str = "Show the icon in the menu bar";
#[cfg(not(target_os = "macos"))]
const SHOW_ICON: &str = "Show the icon in the tray";

pub struct AppView {
    path: PathBuf,
    host: u32,
    bundled: bool,
    /// Closing must not interrupt an already confirmed plugin replacement.
    installing: Option<std::thread::JoinHandle<()>>,
    screen: Screen,
    /// Which of the deck's screens the window shows.
    page: Page,
    /// Which Settings section is shown when `page == Page::Settings`.
    settings_section: SettingsSection,
    settings_scroll: gpui::ScrollHandle,
    /// Reveal the selected key once, leaving subsequent scrolling to the user.
    reveal_selection: bool,
    /// The repository to install a plugin from, in Settings.
    install_field: Entity<TextInput>,
    /// What installing or updating a plugin from GitHub is doing.
    install: install::Install,
    /// Which Settings section owns `install`.
    install_target: InstallTarget,
    renderer: Renderer,
    images: [Option<(Face, Arc<RenderImage>)>; KEYS],
    /// The window while it is open.
    pub window: Option<WindowHandle<AppView>>,
    state: deck::State,
    /// What BareDeck and its plugins cost, by process ID, as last read.
    costs: HashMap<u32, Cost>,
    /// Reads `costs` every `COST_INTERVAL`, only while the window is open
    /// (ADR 0006 decision 11).
    measuring: Option<Task<()>>,
    /// The installed plugins, or why they can't be listed, read for the action
    /// list and Settings' plugin sections; `None` until the window opens, and
    /// again once it closes (ADR 0006 decision 1).
    installed: Option<Result<Vec<plugin::Installed>, String>>,
    /// Reads `installed` in the background while the window is open.
    listing: Option<Task<()>>,
    /// The text fields of the selected plugin key's settings and every
    /// installed plugin's plugin-wide settings.
    field_inputs: Vec<fields::FieldInput>,
    /// Why there is no deck, when it stopped or could not start.
    deck_error: Option<String>,
    /// How long the `deck.toml` thread's read has been outstanding; `None`
    /// when the thread could not start.
    reading: Option<Reading>,
    /// Whether that read has taken longer than `WAIT_NOTICE`.
    waiting: bool,
    create_error: Option<String>,
    login: Option<Result<LoginItem, String>>,
    tray_error: Option<String>,
    slider: Rc<Cell<Bounds<Pixels>>>,
    effects: Effects,
}

/// The editor's connection to the host and plugin installer.
pub struct Effects {
    send: Box<dyn Fn(Event)>,
    /// The plugins folder, the one the deck uses, or why it is unknown.
    plugins: Result<PathBuf, String>,
    /// Used only on an install's own thread, so it is shared with it.
    fetch: Arc<dyn plugin::install::Fetch>,
}

impl Effects {
    pub fn real() -> Self {
        Self {
            send: Box::new(Event::send),
            plugins: plugin::directory().map_err(|error| format!("{error:#}")),
            fetch: Arc::new(plugin::install::GitHub::for_app()),
        }
    }
}

/// A process as last read.
struct Cost {
    usage: Usage,
    /// When it was read.
    at: Instant,
    /// Its CPU use since the reading before, as a percentage of one core;
    /// `None` after the first.
    cpu: Option<f64>,
}

/// The two screens of a deck that loaded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Deck,
    Settings,
}

enum Screen {
    /// Until the first read of deck.toml finishes.
    Reading,
    Deck(Box<DeckScreen>),
    Broken(String),
}

struct DeckScreen {
    /// The deck file and its editing rules (ADR 0007).
    session: EditSession,
    selected: Option<usize>,
}

impl DeckScreen {
    /// Both screens follow the layout being edited, including a refused
    /// write that stays visible until Reload.
    fn assigned_keys(&self, uuid: &str) -> impl Iterator<Item = usize> {
        self.session
            .edits()
            .keys
            .iter()
            .enumerate()
            .filter_map(move |(index, key)| {
                matches!(key, Key::Plugin { action, .. } if action == uuid).then_some(index)
            })
    }
}

#[cfg(target_os = "macos")]
gpui::actions!(baredeck, [Back]);

impl AppView {
    pub fn new(path: PathBuf, effects: Effects, cx: &mut Context<Self>) -> Self {
        // Mouse utilities can send Command-[ instead of a mouse button.
        // Like Command-, this must work even when no text input has focus.
        #[cfg(target_os = "macos")]
        {
            let view = cx.weak_entity();
            cx.bind_keys([gpui::KeyBinding::new("cmd-[", Back, None)]);
            gpui::App::on_action(cx, move |_: &Back, cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |app, cx| app.done_settings(cx));
                }
            });
        }
        // The font is embedded in the binary; it fails to load only if the
        // build itself is broken.
        #[expect(clippy::expect_used, reason = "the key font is embedded in the binary")]
        let renderer = Renderer::new().expect("load the embedded key font");
        let install_field = cx.new(|cx| TextInput::new("github.com/<owner>/<repo>", cx));
        let mut app = Self {
            page: Page::Deck,
            settings_section: SettingsSection::General,
            settings_scroll: gpui::ScrollHandle::new(),
            reveal_selection: false,
            install_field,
            install: install::Install::Idle,
            install_target: InstallTarget::Install,
            reading: None,
            waiting: false,
            host: 0,
            bundled: false,
            installing: None,
            create_error: None,
            screen: Screen::Reading,
            renderer,
            images: Default::default(),
            window: None,
            state: deck::State::default(),
            costs: HashMap::new(),
            measuring: None,
            installed: None,
            listing: None,
            field_inputs: Vec::new(),
            deck_error: None,
            login: None,
            tray_error: None,
            slider: Rc::new(Cell::new(Bounds::default())),
            effects,
            path,
        };
        // Every read of deck.toml happens on the `deck.toml` thread: a read
        // can block indefinitely, and the icon, the window and Quit must keep
        // working meanwhile (ADR 0004).
        match ConfigFile::watch(app.path.clone(), writable, DeckFile::load) {
            Ok((mut states, reading)) => {
                app.reading = Some(reading);
                cx.spawn(async move |this, cx| {
                    while let Some(state) = states.recv().await {
                        if this
                            .update(cx, |app, cx| app.file_changed(state, cx))
                            .is_err()
                        {
                            return;
                        }
                    }
                })
                .detach();
            }
            Err(error) => {
                app.screen = Screen::Broken(format!("{error:#}"));
            }
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(deck::RELOAD_INTERVAL).await;
                if this.update(cx, |app, cx| app.tick(cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        app
    }

    /// The window opened on this state.
    pub fn attach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window = window.window_handle().downcast::<Self>();
        let closing = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            closing.update(cx, |app, cx| app.detach(cx)).unwrap_or(true)
        });
        self.refresh_images(Some(window), cx);
        self.measure(cx);
        self.list_plugins(cx);
    }

    /// Finish fields and the slider before accepting a native close.
    /// A failed save needs the window to show the notice and Reload action.
    fn detach(&mut self, cx: &mut Context<Self>) -> bool {
        self.finish_edits(cx);
        if self.deck().is_some_and(|deck| deck.session.offers_reload()) {
            return false;
        }
        self.window = None;
        self.refresh_images(None, cx);
        self.measure(cx);
        self.installed = None;
        self.listing = None;
        self.forget_install();
        self.show_fields(cx);
        true
    }

    /// Back and native close can both remove the slider before mouse-up.
    /// Finish the drag at its last previewed value while leaving.
    fn finish_edits(&mut self, cx: &mut Context<Self>) {
        self.leave(Scope::All, None, cx);
        if let Some(deck) = self.deck().filter(|deck| deck.session.dragging()) {
            let next = deck.session.end_drag(None);
            self.settle(next, None, cx);
        }
    }

    /// Leaving `scope` finishes its fields (ADR 0007): each is written, or,
    /// refused, goes.
    fn leave(&mut self, scope: Scope<'_>, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            let next = deck.session.finish(scope);
            self.settle(next, window, cx);
        }
    }

    /// Does what comes next after an operation on the session: the fields
    /// show what it holds, the Stream Deck is told what it may show when
    /// that changed, a read of deck.toml that waited shows, and the window
    /// draws again.
    fn settle(&mut self, next: Next, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.show_fields(cx);
        if next.device == Device::Changed {
            self.use_edits();
        }
        match next.show {
            Some(state) => self.use_state(state, cx),
            None => {
                self.refresh_images(window, cx);
                cx.notify();
            }
        }
    }

    /// Whether the open window lists the installed plugins: both the deck
    /// screen's action list and Settings' plugin sections need them.
    fn lists_plugins(&self) -> bool {
        self.window.is_some()
    }

    /// Reads every installed plugin's manifest again, in the background, for
    /// the action list and Settings' plugin sections while the window is open;
    /// the lists keep what they showed until then. The deck looks its keys'
    /// plugins up again too, so a plugin copied in by hand works on its keys
    /// once it is listed here.
    fn list_plugins(&mut self, cx: &mut Context<Self>) {
        if !self.bundled || !self.lists_plugins() {
            return;
        }
        let directory = self.effects.plugins.clone();
        self.listing = Some(cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    plugin::installed(&directory?)
                        .map_err(|error| format!("{:#}", error.context("read the plugins folder")))
                })
                .await;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only once the view is gone, leaving nothing to update"
            )]
            let _ = this.update(cx, |app, cx| {
                app.installed = Some(read);
                // A later sidebar choice replaces ForAction and takes priority.
                if app.page == Page::Settings
                    && let SettingsSection::ForAction(action) = &app.settings_section
                {
                    let section = app
                        .plugin_of(action)
                        .map_or(SettingsSection::General, |plugin| {
                            SettingsSection::Plugin(plugin.uuid.clone())
                        });
                    app.enter_settings_section(section);
                }
                app.show_fields(cx);
                cx.notify();
            });
        }));
        self.find_plugins_again();
    }

    /// Has the deck look its keys' plugins up again, as it does when given
    /// a config.
    fn find_plugins_again(&self) {
        (self.effects.send)(Event::Rescan);
    }

    /// A plugin was installed or updated here: the lists shown read the
    /// plugins again, and the deck looks its keys' plugins up again, window
    /// open or not, so its keys use the new plugin and the host starts an
    /// updated one's new program (`host::replaced`).
    fn plugins_changed(&mut self, cx: &mut Context<Self>) {
        if self.lists_plugins() {
            self.list_plugins(cx);
        } else {
            self.find_plugins_again();
        }
    }

    /// Cmd-, or the app menu's "Settings…" item: opens Settings when a deck
    /// is loaded.
    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        if matches!(self.screen, Screen::Deck(_)) && self.page != Page::Settings {
            self.show_settings(cx);
        }
    }

    /// The title button and shortcut follow the selected key's action owner.
    fn show_settings(&mut self, cx: &mut Context<Self>) {
        // Plugin discovery can start later, when the host finishes installation.
        if let Screen::Deck(deck) = &self.screen
            && let Some(index) = deck.selected
            && let Key::Plugin { action, .. } = &deck.session.edits().keys[index]
        {
            self.show_settings_section(SettingsSection::ForAction(action.clone()), cx);
        } else {
            self.show_settings_section(SettingsSection::General, cx);
        }
    }

    /// Opens the Settings screen at `section`, leaving the deck screen.
    fn show_settings_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        self.leave(Scope::All, None, cx);
        self.page = Page::Settings;
        self.enter_settings_section(section);
        // Start the first app reading now, even if the plugin sampler was
        // sleeping. Keep its last readings for the next CPU calculation.
        self.measuring = None;
        self.measure(cx);
        self.list_plugins(cx);
        cx.notify();
    }

    /// Switches to another section while already on Settings, leaving the
    /// one shown.
    fn select_settings_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.settings_section == section {
            return;
        }
        if let SettingsSection::Plugin(uuid) = self.settings_section.clone() {
            self.leave(Scope::Section(&uuid), None, cx);
        }
        self.enter_settings_section(section);
        cx.notify();
    }

    fn enter_settings_section(&mut self, section: SettingsSection) {
        self.settings_section = section;
        self.settings_scroll.set_offset(Default::default());
        self.reveal_selection = true;
    }

    /// Settings link beside a plugin in the action list: opens that plugin's
    /// Settings section.
    fn show_plugin_settings(&mut self, uuid: String, cx: &mut Context<Self>) {
        self.show_settings_section(SettingsSection::Plugin(uuid), cx);
    }

    /// Done or Back leaves Settings for the deck screen.
    fn done_settings(&mut self, cx: &mut Context<Self>) {
        if self.page != Page::Settings || !matches!(self.screen, Screen::Deck(_)) {
            return;
        }
        self.finish_edits(cx);
        self.page = Page::Deck;
        self.measure(cx);
        self.list_plugins(cx);
        cx.notify();
    }

    /// What is known of the plugin action of the key at `index`: from the
    /// plugin list when it has the action, and otherwise from what the deck
    /// found, which also knows a plugin whose manifest can't be used.
    fn offer(&self, index: usize, action: &str) -> keys::Offer<'_> {
        let listed = match &self.installed {
            Some(Ok(installed)) => installed.iter().find_map(|plugin| {
                let offered = plugin
                    .actions
                    .iter()
                    .find(|offered| offered.uuid == action)?;
                Some(keys::Offer::Found {
                    plugin: Some(&plugin.name),
                    action: &offered.name,
                    tooltip: offered.tooltip.as_deref(),
                })
            }),
            _ => None,
        };
        if let Some(listed) = listed {
            return listed;
        }
        let Some(face) = self.state.plugins[index]
            .as_ref()
            .filter(|face| face.action == action)
        else {
            return keys::Offer::Unknown;
        };
        match face.note {
            PluginNote::Finding => keys::Offer::Unknown,
            PluginNote::NotInstalled => keys::Offer::Missing,
            _ => keys::Offer::Found {
                plugin: None,
                action: &face.name,
                tooltip: None,
            },
        }
    }

    /// A plugin that's still loading its files has no process to count yet.
    fn plugin_pids(&self) -> impl Iterator<Item = u32> {
        self.state
            .in_use
            .iter()
            .filter_map(|plugin| plugin.condition.pid())
    }

    /// Keep the plugin readings warm while editing. Settings also needs
    /// BareDeck's own process, even when no key uses a plugin.
    fn measured_pids(&self) -> Vec<u32> {
        let mut pids: Vec<_> = self.plugin_pids().collect();
        if self.page == Page::Settings {
            pids.extend([self.host, std::process::id()]);
        }
        pids
    }

    /// No task or timer while the window is closed or there's nothing to read.
    fn measure(&mut self, cx: &mut Context<Self>) {
        let running = self.measured_pids();
        if self.window.is_none() || running.is_empty() {
            self.measuring = None;
            self.costs.clear();
            return;
        }
        // A process that stopped is forgotten, so its ID, which another
        // process may get, starts afresh.
        self.costs.retain(|pid, _| running.contains(pid));
        if self.measuring.is_some() {
            return;
        }
        self.measuring = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(running) = this.update(cx, |app, _| app.measured_pids()) else {
                    return;
                };
                // On Linux each read is a file in /proc, so the reads run off
                // the window's thread.
                let read = cx
                    .background_spawn(async move {
                        running
                            .into_iter()
                            .map(|pid| (pid, cost::read(pid), Instant::now()))
                            .collect::<Vec<_>>()
                    })
                    .await;
                if this.update(cx, |app, cx| app.measured(read, cx)).is_err() {
                    return;
                }
                cx.background_executor().timer(COST_INTERVAL).await;
            }
        }));
    }

    /// Takes in what `measure` read: each process's figures, and its CPU use
    /// since the reading before. One that can't be read shows a dash.
    fn measured(&mut self, read: Vec<(u32, Option<Usage>, Instant)>, cx: &mut Context<Self>) {
        let running = self.measured_pids();
        for (pid, usage, at) in read {
            let Some(usage) = usage.filter(|_| running.contains(&pid)) else {
                self.costs.remove(&pid);
                continue;
            };
            let cpu = self.costs.get(&pid).and_then(|before| {
                let wall = at.duration_since(before.at).as_secs_f64();
                let used = usage.cpu.saturating_sub(before.usage.cpu).as_secs_f64();
                (wall > 0.).then(|| used / wall * 100.)
            });
            self.costs.insert(pid, Cost { usage, at, cpu });
        }
        // Only the Settings page shows them.
        if self.page == Page::Settings {
            cx.notify();
        }
    }

    /// Native close already finished the fields. A lost host is never
    /// permission to save an unfinished address. Join only confirmed writes.
    pub(super) fn quit(&mut self, exit: Exit, cx: &mut Context<Self>) {
        if exit == Exit::Quit {
            self.detach(cx);
        }
        if let Some(write) = self.installing.take() {
            if write.join().is_err() {
                eprintln!("The plugin install stopped unexpectedly");
            }
            self.find_plugins_again();
        }
        if exit == Exit::Quit {
            (self.effects.send)(Event::Quit);
        }
    }

    /// deck.toml changed, as the `deck.toml` thread read it: shown at once,
    /// unless that would discard something unwritten here.
    fn file_changed(&mut self, state: FileState<DeckFile>, cx: &mut Context<Self>) {
        if let (Screen::Deck(deck), FileState::Loaded { file, .. }) = (&self.screen, &state)
            && file.observed < deck.session.file().observed
        {
            if let Some(reading) = &self.reading {
                reading.refresh();
            }
            return;
        }
        let state = match &mut self.screen {
            Screen::Deck(deck) => {
                let dragging = deck.session.dragging();
                let Some(state) = deck.session.outside_change(state) else {
                    cx.notify();
                    return;
                };
                if dragging {
                    (self.effects.send)(Event::Reload);
                }
                state
            }
            Screen::Reading | Screen::Broken(_) => state,
        };
        self.use_state(state, cx);
    }

    /// Whether a change to deck.toml waits to be shown: this window holds an
    /// unwritten edit (a field being typed, a slider being dragged, or a write
    /// that failed or hit a conflict).
    #[cfg(test)]
    fn keeps_screen(&self) -> bool {
        match &self.screen {
            Screen::Deck(deck) => deck.session.holds_screen(),
            Screen::Reading | Screen::Broken(_) => false,
        }
    }

    /// Shows deck.toml as last read, once nothing here keeps it waiting.
    fn show_held(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.deck().and_then(|deck| deck.session.release()) {
            self.use_state(state, cx);
        }
    }

    /// Only the host writes the first deck. Wait for its file or its error.
    fn use_state(&mut self, state: FileState<DeckFile>, cx: &mut Context<Self>) {
        let shown = std::mem::replace(&mut self.screen, Screen::Reading);
        self.screen = match state {
            FileState::Missing => self
                .create_error
                .clone()
                .map_or(Screen::Reading, Screen::Broken),
            FileState::Unreadable(reason) => Screen::Broken(reason),
            FileState::Loaded { file, writable } => {
                let access = if writable {
                    Access::Writable
                } else {
                    Access::ReadOnly
                };
                match shown {
                    Screen::Deck(mut deck) => {
                        deck.session.show(file, access);
                        Screen::Deck(deck)
                    }
                    Screen::Reading | Screen::Broken(_) => Screen::Deck(Box::new(DeckScreen {
                        session: EditSession::new(file, access),
                        selected: None,
                    })),
                }
            }
        };
        self.show_fields(cx);
        if self.installed.is_none() && self.listing.is_none() {
            self.list_plugins(cx);
        }
        self.refresh_images(None, cx);
        cx.notify();
    }

    fn use_edits(&self) {
        if let Screen::Deck(deck) = &self.screen {
            let event = if deck.session.dragging() {
                Event::Brightness(deck.session.device_config().brightness)
            } else {
                Event::Reload
            };
            (self.effects.send)(event);
        }
    }

    pub(super) fn update_host(&mut self, view: View, cx: &mut Context<Self>) {
        let changed = self.login != view.login
            || self.tray_error != view.tray_error
            || self.deck_error != view.deck_error
            || self.create_error != view.create_error;
        self.host = view.host;
        self.login = view.login;
        self.tray_error = view.tray_error;
        self.deck_error = view.deck_error;
        self.create_error = view.create_error;
        if let Some(error) = &self.create_error
            && matches!(self.screen, Screen::Reading)
        {
            self.screen = Screen::Broken(error.clone());
        }
        if !self.bundled && view.bundled {
            self.bundled = true;
            self.list_plugins(cx);
        }
        self.show(view.deck, cx);
        if changed {
            cx.notify();
        }
    }

    fn show(&mut self, state: deck::State, cx: &mut Context<Self>) {
        let before = self.status();
        let plugins_changed = state.in_use != self.state.in_use;
        self.state = state;
        // Redraw only when a face, a status sentence or the plugin list
        // changed.
        if self.refresh_images(None, cx) || self.status() != before || plugins_changed {
            cx.notify();
        }
        if plugins_changed {
            self.measure(cx);
        }
    }

    /// Everything BareDeck says about itself, from the facts as they are now.
    fn status(&self) -> Status {
        status::describe(&Facts {
            path: &self.path,
            file: match &self.screen {
                Screen::Reading => File::Reading,
                Screen::Broken(_) => File::Broken,
                Screen::Deck(_) => File::Loaded,
            },
            waiting: self.waiting,
            deck_running: self.deck_error.is_none(),
            deck_error: self.deck_error.as_deref(),
            device: self.state.device,
        })
    }

    /// Every 500 ms: says so while a read of deck.toml is taking long, and
    /// shows a change that waited once nothing keeps it waiting.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let waiting = self
            .reading
            .as_ref()
            .and_then(Reading::outstanding)
            .is_some_and(|outstanding| outstanding >= WAIT_NOTICE);
        if waiting != self.waiting {
            self.waiting = waiting;
            cx.notify();
        }
        self.show_held(cx);
    }

    fn keys(&self) -> Option<[Key; KEYS]> {
        match &self.screen {
            Screen::Deck(deck) => Some(deck.session.edits().keys.clone()),
            _ => None,
        }
    }

    /// Draws each key with the deck's renderer while the window is open, but
    /// only keys whose face changed. True when any did.
    fn refresh_images(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        let Some(keys) = self.window.and(self.keys()) else {
            let mut changed = false;
            for (_, old) in self.images.iter_mut().filter_map(Option::take) {
                cx.drop_image(old, window.as_deref_mut());
                changed = true;
            }
            return changed;
        };
        let mut changed = false;
        for (index, key) in keys.into_iter().enumerate() {
            let face = Face::for_key(&key).with_plugin(self.state.plugins[index].as_ref());
            if self.images[index]
                .as_ref()
                .is_some_and(|(shown, _)| *shown == face)
            {
                continue;
            }
            changed = true;
            let image = self
                .renderer
                .png_bytes(&face, Phase::Normal, PREVIEW_SCALE)
                .and_then(|png| {
                    Image::from_bytes(ImageFormat::Png, png).to_image_data(cx.svg_renderer())
                });
            match image {
                Ok(image) => {
                    if let Some((_, old)) = self.images[index].replace((face, image)) {
                        cx.drop_image(old, window.as_deref_mut());
                    }
                }
                Err(error) => eprintln!("Could not draw key {}: {error:#}", index + 1),
            }
        }
        changed
    }

    fn deck(&mut self) -> Option<&mut DeckScreen> {
        match &mut self.screen {
            Screen::Deck(deck) => Some(deck.as_mut()),
            _ => None,
        }
    }

    /// Puts `action` on key `index` with empty settings and writes `deck.toml`.
    pub(super) fn put_action(
        &mut self,
        index: usize,
        action: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit(Change::Put { index, action }, Some(window), cx);
    }

    /// Clears key `index` to `Key::Empty` and writes `deck.toml`.
    fn clear_key(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(Change::Clear(index), Some(window), cx);
    }

    /// A finished edit, which writes `deck.toml` at once.
    fn edit(&mut self, change: Change, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            let next = deck.session.edit(change);
            self.settle(next, window, cx);
        }
    }

    /// Drops an action from the list or another key onto key `target`.
    fn drop_on_key(
        &mut self,
        target: usize,
        drag: &DragPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(deck) = self.deck().filter(|deck| deck.session.writable()) else {
            return;
        };
        let selected = deck.selected;
        let change = match drag {
            // Onto the key it is on: nothing moves.
            DragPayload::Key { index: from, .. } if *from == target => return,
            DragPayload::Key { index: from, .. } => Change::Swap(*from, target),
            DragPayload::Action { uuid, .. } => Change::Put {
                index: target,
                action: uuid.clone(),
            },
        };
        // Leaving the selected key for another finishes its fields; dropping
        // the action it has onto it leaves it, and what is typed, alone. A
        // swap changes the selected key or leaves it.
        if let Some(left) = selected
            && (left != target || matches!(change, Change::Swap(..)))
        {
            self.leave(Scope::Key(left), Some(&mut *window), cx);
        }
        if let Some(deck) = self.deck() {
            deck.selected = Some(target);
        }
        self.edit(change, Some(window), cx);
    }

    /// A switch, written to deck.toml and applied as soon as it is flipped.
    fn flip(&mut self, switch: Switch, cx: &mut Context<Self>) {
        let other = matches!(self.login, Some(Ok(LoginItem::Other(_))));
        if other && matches!(switch, Switch::StartAtLogin) {
            return;
        }
        let Some(deck) = self.deck() else {
            return;
        };
        if deck.session.flip(switch) == Flip::Written {
            let event = match switch {
                Switch::StartAtLogin => Event::Login(deck.session.file().config.start_at_login),
                Switch::ShowMenuBarIcon => Event::Reload,
            };
            (self.effects.send)(event);
        }
        cx.notify();
    }

    fn select(&mut self, selection: Option<usize>, cx: &mut Context<Self>) {
        let selected = self.deck().and_then(|deck| deck.selected);
        if selected == selection {
            return;
        }
        // Leaving the selected key, for another or for none, finishes its
        // fields.
        if let Some(left) = selected {
            self.leave(Scope::Key(left), None, cx);
        }
        if let Some(deck) = self.deck() {
            deck.selected = selection;
            self.show_fields(cx);
            if self.installed.is_none() && self.listing.is_none() {
                self.list_plugins(cx);
            }
            cx.notify();
        }
    }

    fn brightness_at(&self, x: Pixels) -> Option<u8> {
        let bounds = self.slider.get();
        if bounds.size.width <= px(0.) {
            return None;
        }
        let fraction = ((x - bounds.origin.x) / bounds.size.width).clamp(0., 1.);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the fraction is clamped to 0..=1, so this rounds into 0..=100"
        )]
        Some((fraction * 100.).round() as u8)
    }

    /// Mouse down on the brightness slider: starts dragging and previews on
    /// the deck without writing `deck.toml` yet.
    pub(super) fn begin_brightness_at(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let at = self.brightness_at(x);
        if let Some(deck) = self.deck() {
            let next = deck.session.begin_drag(at);
            self.settle(next, None, cx);
        }
    }

    /// Dragging the brightness slider: previews on the deck without writing.
    pub(super) fn drag_brightness_at(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let at = self.brightness_at(x);
        if let Some(deck) = self.deck() {
            let next = deck.session.drag(at);
            self.settle(next, None, cx);
        }
    }

    /// Mouse release after dragging the brightness slider: writes `deck.toml`.
    pub(super) fn finish_brightness_at(
        &mut self,
        x: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = self.brightness_at(x);
        // Any mouse-up in the section lands here; only a drag's ends one.
        if let Some(deck) = self.deck().filter(|deck| deck.session.dragging()) {
            let next = deck.session.end_drag(at);
            self.settle(next, Some(window), cx);
        }
    }

    /// Reload from file: discards any unwritten edit and shows deck.toml as
    /// the `deck.toml` thread last read it, or as it next reads it.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            let next = deck.session.reload();
            self.settle(next, Some(window), cx);
        }
    }

    /// Restart: the deck stops plugin `uuid` and starts it again now, rather
    /// than after its pause. The plugin list says how that goes.
    fn restart(&mut self, uuid: String) {
        (self.effects.send)(Event::Restart(uuid));
    }
}

// Drawing.

fn text(size: f32, color: u32) -> gpui::Div {
    div().text_size(px(size)).text_color(rgb(color))
}

fn label(content: impl Into<SharedString>) -> gpui::Div {
    text(11., MUTED)
        .font_weight(FontWeight::SEMIBOLD)
        .child(content.into().to_uppercase())
}

/// Whether a pill is the current choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Chosen,
    Other,
}

/// Whether a control can be used, as it can't while deck.toml can't be
/// written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Availability {
    Enabled,
    Disabled,
}

/// Whether a button is the main action, drawn filled, or a plain one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Emphasis {
    Primary,
    Secondary,
}

fn pill(
    id: impl Into<ElementId>,
    name: &str,
    pick: Pick,
    availability: Availability,
) -> gpui::Stateful<gpui::Div> {
    let chosen = pick == Pick::Chosen;
    let enabled = availability == Availability::Enabled;
    let base = div()
        .id(id)
        .px(px(10.))
        .py(px(5.))
        .rounded(px(7.))
        .border_1()
        .text_size(px(13.))
        .child(name.to_owned());
    let styled = if chosen {
        base.bg(rgba(0x82b2ff33))
            .border_color(rgb(ACCENT))
            .text_color(rgb(TEXT))
    } else {
        base.bg(rgb(FRAME))
            .border_color(rgb(EDGE))
            .text_color(rgb(if enabled { TEXT } else { MUTED }))
    };
    if enabled && !chosen {
        styled
            .cursor_pointer()
            .hover(|style| style.border_color(rgb(MUTED)))
    } else {
        styled
    }
}

/// A button, found by its `id` in tests.
fn button(
    id: impl Into<SharedString>,
    name: &str,
    emphasis: Emphasis,
) -> gpui::Stateful<gpui::Div> {
    let id: SharedString = id.into();
    let primary = emphasis == Emphasis::Primary;
    div()
        .id(id.clone())
        .debug_selector(|| id.into())
        .px(px(16.))
        .py(px(8.))
        .rounded(px(8.))
        .text_size(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        // Both kinds have a border, so a button changing emphasis doesn't
        // change its height.
        .border_1()
        .when(primary, |this| {
            this.bg(rgb(ACCENT))
                .border_color(rgb(ACCENT))
                .text_color(rgb(BACKGROUND))
                .hover(|style| style.opacity(0.9))
        })
        .when(!primary, |this| {
            this.bg(rgb(FRAME))
                .border_color(rgb(EDGE))
                .text_color(rgb(TEXT))
                .hover(|style| style.border_color(rgb(MUTED)))
        })
        .child(name.to_owned())
}

fn switch(
    id: impl Into<ElementId>,
    name: &str,
    turn: Turn,
    availability: Availability,
) -> gpui::Stateful<gpui::Div> {
    let on = turn == Turn::On;
    let enabled = availability == Availability::Enabled;
    let track: Hsla = if on {
        rgb(ACCENT).into()
    } else {
        rgb(EDGE).into()
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(10.))
        .when(enabled, |this| this.cursor_pointer())
        .when(!enabled, |this| this.opacity(0.5))
        .child(
            div()
                .w(px(36.))
                .h(px(20.))
                .rounded(px(10.))
                .bg(track)
                .p(px(2.))
                .flex()
                .when(on, |this| this.justify_end())
                .child(div().size(px(16.)).rounded(px(8.)).bg(rgb(TEXT))),
        )
        .child(text(14., TEXT).child(name.to_owned()))
}

/// A small button in the title bar, found by its `id` in tests.
fn title_button(id: &'static str, name: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(|| id.into())
        .px(px(10.))
        .py(px(3.))
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(EDGE))
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .cursor_pointer()
        .hover(|style| style.text_color(rgb(TEXT)).border_color(rgb(MUTED)))
        .child(name)
}

/// A small status dot for a plugin's run condition.
fn condition_dot(condition: &Condition) -> gpui::Div {
    let color = match condition {
        Condition::Running { .. } => GREEN,
        Condition::Starting { .. } => ACCENT,
        Condition::NotRunning => AMBER,
        Condition::CannotRun(_) => RED,
    };
    div()
        .size(px(8.))
        .rounded(px(4.))
        .flex_none()
        .bg(rgb(color))
}

/// What can be dragged onto a key: an action from the list, or another key.
#[derive(Clone)]
enum DragPayload {
    Action {
        uuid: String,
        name: String,
    },
    Key {
        index: usize,
        image: Option<Arc<RenderImage>>,
    },
}

/// Visual preview that follows the pointer while dragging an action or a key.
struct DragPreview(DragPayload);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match &self.0 {
            DragPayload::Action { name, .. } => div()
                .px(px(10.))
                .py(px(6.))
                .rounded(px(7.))
                .border_1()
                .border_color(rgb(ACCENT))
                .bg(rgb(FRAME))
                .text_size(px(13.))
                .text_color(rgb(TEXT))
                .shadow_md()
                .child(name.clone()),
            DragPayload::Key { image, .. } => div()
                .size(px(KEY))
                .rounded(px(12.))
                .overflow_hidden()
                .border_2()
                .border_color(rgb(ACCENT))
                .bg(rgb(0x000000))
                .opacity(0.85)
                .shadow_md()
                .children(
                    image
                        .as_ref()
                        .map(|image| img(image.clone()).size(px(KEY)).rounded(px(12.))),
                ),
        }
    }
}

/// One card in Settings or the key inspector: its label and a bordered panel.
fn section(name: &str, body: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(label(name.to_owned()))
        .child(
            div()
                .p(px(18.))
                .rounded(px(12.))
                .bg(rgb(PANEL))
                .border_1()
                .border_color(rgb(EDGE))
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(body),
        )
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement =
            match &self.screen {
                Screen::Reading => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if self.waiting {
                        text(14., AMBER).child(self.status().waiting)
                    } else {
                        text(14., MUTED).child("Reading deck.toml…")
                    })
                    .into_any_element(),
                Screen::Deck(deck) => match self.page {
                    Page::Deck => self.render_deck(deck, cx).into_any_element(),
                    Page::Settings => self.render_settings(deck, cx).into_any_element(),
                },
                Screen::Broken(error) => div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(40.))
                    .child(
                        text(20., TEXT)
                            .font_weight(FontWeight::BOLD)
                            .child("This deck config can't be read"),
                    )
                    .child(text(14., MUTED).child(format!("{}", self.path.display())))
                    .child(text(14., RED).child(error.clone()))
                    .child(text(14., MUTED).child(
                        "Fix the file; BareDeck reads it again by itself. Until then the deck shows the last version that worked.",
                    ))
                    .when(self.waiting, |this| this.child(text(14., AMBER).child(self.status().waiting)))
                    .into_any_element(),
            };
        self.reveal_selection = false;
        // Settings and Done, for a deck that loaded.
        let page = matches!(self.screen, Screen::Deck(_)).then(|| match self.page {
            Page::Deck => title_button("settings", "Settings")
                .on_click(cx.listener(|app, _: &ClickEvent, _, cx| app.show_settings(cx))),
            Page::Settings => title_button("done", "Done")
                .on_click(cx.listener(|app, _: &ClickEvent, _, cx| app.done_settings(cx))),
        });
        let dragging = matches!(&self.screen, Screen::Deck(deck) if deck.session.dragging());
        div()
            .size_full()
            .when(self.page == Page::Settings, |this| {
                this.on_mouse_down(
                    MouseButton::Navigate(gpui::NavigationDirection::Back),
                    cx.listener(|app, _: &MouseDownEvent, _, cx| app.done_settings(cx)),
                )
            })
            .when(dragging, |this| {
                this.on_mouse_move(cx.listener(|app, event: &MouseMoveEvent, _, cx| {
                    if event.dragging() {
                        app.drag_brightness_at(event.position.x, cx)
                    }
                }))
            })
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .child(
                // The title bar, drawn by baredeck behind the window buttons.
                div()
                    .h(px(44.))
                    .flex_none()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_b_1()
                    .border_color(rgb(0x171a21))
                    .child(
                        text(13., MUTED)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("BareDeck"),
                    )
                    .child(
                        div()
                            .absolute()
                            .right(px(14.))
                            .top(px(10.))
                            .flex()
                            .gap(px(8.))
                            .children(page)
                            // ⌘Q and the app menu quit on macOS; elsewhere
                            // the app has neither, and a desktop may show
                            // no tray icon, so the window keeps its own
                            // Quit (ADR 0004 decision 5). Closing the
                            // window leaves the deck running.
                            .when(cfg!(not(target_os = "macos")), |this| {
                                this.child(title_button("quit", "Quit BareDeck").on_click(
                                    |_: &ClickEvent, window, cx| {
                                        window.dispatch_action(Box::new(super::Quit), cx);
                                    },
                                ))
                            }),
                    ),
            )
            .child(div().flex_1().flex().flex_col().min_h(px(0.)).child(body))
    }
}

impl AppView {
    /// Says that the deck file can't be changed from here, when it can't.
    fn banner(&self, deck: &DeckScreen, then: &str) -> Option<gpui::Div> {
        (!deck.session.writable()).then(|| {
            div()
                .mx(px(24.))
                .mt(px(16.))
                .px(px(16.))
                .py(px(10.))
                .rounded(px(10.))
                .bg(rgba(0xffc2601f))
                .border_1()
                .border_color(rgba(0xffc26066))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    text(14., AMBER)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("This deck is managed elsewhere"),
                )
                .child(text(13., TEXT).child(format!(
                    "{} can't be changed from BareDeck, so editing is off.{then}",
                    self.path.display()
                )))
        })
    }

    /// Write conflict or failure notice, with "Reload from file" while an
    /// edit is left unwritten, so it can always be discarded.
    fn render_notice(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let session = &deck.session;
        if session.notice().is_none() && !session.conflict() {
            return None;
        }
        let unwritten = session.offers_reload();
        let notice = session.notice().map(|notice| match notice {
            Notice::ChangedOnDisk => (CHANGED_ON_DISK.to_owned(), AMBER),
            Notice::Failed(message) => (message.clone(), RED),
        });
        Some(
            div()
                .flex_none()
                .px(px(24.))
                .py(px(10.))
                .border_b_1()
                .border_color(rgb(EDGE))
                .bg(rgb(FRAME))
                .flex()
                .items_center()
                .gap(px(12.))
                .when(unwritten, |this| {
                    this.child(
                        button("reload", "Reload from file", Emphasis::Secondary)
                            .flex_none()
                            .on_click(cx.listener(|app, _: &ClickEvent, window, cx| {
                                app.reload(window, cx)
                            })),
                    )
                })
                .children(notice.map(|(message, color)| {
                    text(13., color)
                        .flex_1()
                        .min_w(px(0.))
                        .line_height(relative(1.4))
                        .child(message)
                })),
        )
    }

    /// The status line at the bottom of the window.
    fn render_status(&self) -> impl IntoElement {
        let status::Line {
            text: status,
            ok: well,
        } = self.status().line;
        div()
            .h(px(34.))
            .flex_none()
            .px(px(20.))
            .flex()
            .items_center()
            .gap(px(8.))
            .border_t_1()
            .border_color(rgb(0x171a21))
            .child(
                div()
                    .size(px(8.))
                    .rounded(px(4.))
                    .bg(rgb(if well { GREEN } else { AMBER })),
            )
            .child(text(12., MUTED).child(status))
    }

    fn render_deck(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        // Number tabs use the space between rows and the frame's insets.
        // Keep the whole tab clickable without covering the key's image.
        let mut rows = div().flex().flex_col().gap(px(4.));
        for row in 0..3 {
            let mut line = div().flex().gap(px(GAP));
            for column in 0..5 {
                let index = row * 5 + column;
                let selected = deck.selected == Some(index);
                let image = self.images[index].as_ref().map(|(_, image)| image.clone());
                let drag_image = image.clone();
                let mut tile = div()
                    .id(("key", index))
                    .debug_selector(move || format!("key {}", index + 1))
                    .relative()
                    .flex()
                    .justify_center()
                    .pt(px(14.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |app, _: &ClickEvent, _, cx| {
                        app.select((!selected).then_some(index), cx)
                    }));
                let mut bezel = div()
                    .p(px(3.))
                    .rounded(px(17.))
                    .border_2()
                    .border_color(if selected {
                        rgb(ACCENT).into()
                    } else {
                        Hsla::transparent_black()
                    })
                    .hover(|style| style.bg(rgb(0x252a34)));

                if deck.session.writable() {
                    tile = tile
                        .on_drag(
                            DragPayload::Key {
                                index,
                                image: drag_image,
                            },
                            |drag, _, _, cx| cx.new(|_| DragPreview(drag.clone())),
                        )
                        .on_drop(cx.listener(move |app, drag: &DragPayload, window, cx| {
                            app.drop_on_key(index, drag, window, cx)
                        }));
                    bezel = bezel.drag_over::<DragPayload>(move |style, drag, _, _| {
                        if matches!(drag, DragPayload::Key { index: from, .. } if *from == index) {
                            style
                        } else {
                            style.border_color(rgb(ACCENT)).bg(rgba(0x82b2ff33))
                        }
                    });
                }

                let number = text(13., if selected { BACKGROUND } else { TEXT })
                    .debug_selector(move || {
                        if selected {
                            format!("selected number {}", index + 1)
                        } else {
                            format!("number {}", index + 1)
                        }
                    })
                    .absolute()
                    .top(px(0.))
                    .w(px(28.))
                    .h(px(18.))
                    .line_height(px(18.))
                    .text_center()
                    .font_weight(FontWeight::BOLD)
                    .rounded(px(6.))
                    .bg(rgb(if selected { ACCENT } else { EDGE }))
                    .child((index + 1).to_string());
                let face = div()
                    .debug_selector(move || format!("face {}", index + 1))
                    .size(px(KEY))
                    .rounded(px(12.))
                    .overflow_hidden()
                    .bg(rgb(0x000000))
                    .children(image.map(|image| img(image).size(px(KEY)).rounded(px(12.))));
                line = line.child(tile.child(bezel.child(face)).child(number));
            }
            rows = rows.child(line);
        }

        let frame = div()
            .debug_selector(|| "deck".into())
            .px(px(26.))
            .pt(px(12.))
            .pb(px(18.))
            .rounded(px(30.))
            .bg(rgb(FRAME))
            .border_1()
            .border_color(rgb(EDGE))
            .shadow_lg()
            .child(rows);

        // The deck stays pinned at the top of the middle column; the selected
        // key's area beneath it scrolls by itself and never moves the deck.
        let middle = div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .justify_center()
                    .pt(px(22.))
                    .pb(px(18.))
                    .px(px(20.))
                    .child(frame),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .border_t_1()
                    .border_color(rgb(EDGE))
                    .bg(rgb(PANEL))
                    .flex()
                    .flex_col()
                    .children(self.render_notice(deck, cx))
                    .child(self.render_inspector(deck, cx)),
            );

        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .children(self.banner(deck, " Click any key to see what it does."))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .min_h(px(0.))
                    .child(middle)
                    .child(self.render_action_list(deck, cx)),
            )
            .child(self.render_status())
    }

    /// The selected key's area under the deck (ADR 0007 decision 1), in order:
    /// "Key <n>", action name and plugin name, one tooltip line, "When you
    /// press it" only for a missing plugin, the key's own settings, and Clear
    /// key. Scrolls by itself.
    fn render_inspector(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let container = div()
            .id("inspector")
            .debug_selector(|| "inspector".into())
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .px(px(24.))
            .py(px(18.));

        let mut content = div()
            .max_w(px(700.))
            .mx_auto()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.));

        let Some(index) = deck.selected else {
            let prompt = if deck.session.writable() {
                "Click a key to see what it does and change it, or drag an action onto any key."
            } else {
                "Click a key to see what it does."
            };
            return container
                .child(content.child(text(14., MUTED).line_height(relative(1.5)).child(prompt)));
        };

        let key = &deck.session.edits().keys[index];
        let key_heading = label(format!(
            "Key {} · row {}, column {}",
            index + 1,
            index / 5 + 1,
            index % 5 + 1
        ));

        let Key::Plugin { action, .. } = key else {
            let message = if deck.session.writable() {
                "Pick an action on the right, or drag one onto this key."
            } else {
                "A dark key. Editing is off because this deck is managed elsewhere."
            };
            return container.child(
                content
                    .child(key_heading)
                    .child(text(18., TEXT).font_weight(FontWeight::BOLD).child("Empty"))
                    .child(text(13., MUTED).line_height(relative(1.5)).child(message)),
            );
        };

        let offer = self.offer(index, action);
        let plugin_name = match offer {
            keys::Offer::Found { plugin, .. } => plugin.map(str::to_owned),
            _ => None,
        };
        let about = keys::about(key, offer);
        let settings = self.render_key_settings(deck, index, cx);

        let clear = button("clear key", "Clear key", Emphasis::Secondary)
            .when(!deck.session.writable(), |this| this.opacity(0.5))
            .when(deck.session.writable(), |this| {
                this.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                    app.clear_key(index, window, cx)
                }))
            });

        content = content
            .child(key_heading)
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .flex_wrap()
                    .gap(px(10.))
                    .child(
                        text(18., TEXT)
                            .font_weight(FontWeight::BOLD)
                            .child(about.name),
                    )
                    .children(plugin_name.map(|name| text(13., MUTED).child(name))),
            )
            .child(
                text(13., MUTED)
                    .line_height(relative(1.4))
                    .child(about.shows),
            )
            .children(about.press.map(|press| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(label("When you press it"))
                    .child(text(13., TEXT).line_height(relative(1.4)).child(press))
            }))
            .children(settings)
            .child(div().flex().pt(px(4.)).child(clear))
            .when(!deck.session.writable(), |this| {
                this.child(
                    text(13., MUTED)
                        .child("Editing is off because this deck is managed elsewhere."),
                )
            });

        container.child(content)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        fs,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::super::deck as deck_file;
    use crate::{config::Config, service::StartAtLogin};
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use std::path::Path;

    use super::*;
    use crate::plugin::install::tests::{Entry, archive, good, release_of};
    use deck_file::same_key;

    /// Observe what the editor asks the host to reload from the scratch file.
    #[derive(Default)]
    struct FakeDeck {
        login_and_quit: Vec<Event>,
        preview: Option<u8>,
        /// How many configs the deck was started with or told to use so far.
        uses: usize,
        /// The plugins' settings for all their keys, in the config the deck
        /// was last started with or told to use.
        plugins: PluginSettings,
        /// The keys in the config the deck was last started with or told to
        /// use.
        keys: Vec<Key>,
        /// The plugins the deck was told to restart, oldest first.
        restarts: Vec<String>,
    }

    type PluginSettings =
        std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>;

    impl FakeDeck {
        fn receive(&mut self, path: &Path, event: Event) {
            if event == Event::Reload {
                self.preview = None;
            }
            match event {
                Event::Reload | Event::Rescan => {
                    let config = Config::load(path).expect("read the editor's saved deck");
                    self.uses += 1;
                    self.plugins = config.plugins;
                    self.keys = config.keys.to_vec();
                }
                Event::Restart(uuid) => self.restarts.push(uuid),
                Event::Brightness(value) => self.preview = Some(value),
                Event::Login(_) | Event::Quit => self.login_and_quit.push(event),
                Event::Shown(_) => {}
            }
        }

        /// The plugins' settings for all their keys that the deck uses now.
        fn plugins(&mut self) -> PluginSettings {
            self.plugins.clone()
        }

        /// The keys the deck uses now.
        fn keys(&mut self) -> Vec<Key> {
            self.keys.clone()
        }

        /// How many configs the deck was started with or told to use so far.
        fn uses(&mut self) -> usize {
            self.uses
        }

        /// The plugins the deck was told to restart so far, oldest first.
        fn restarts(&mut self) -> Vec<String> {
            self.restarts.clone()
        }
    }

    /// The default deck, written by BareDeck's own code to deck.toml in a
    /// fresh directory, without the icon.
    fn scratch_deck(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("baredeck-settings-{name}-{}", std::process::id()));
        if directory.exists() {
            fs::remove_dir_all(&directory).expect("clear the scratch directory");
        }
        let path = directory.join("deck.toml");
        deck_file::write_default_config(&path, StartAtLogin::Off).expect("write the scratch deck");
        let mut file = DeckFile::load(&path).expect("load the scratch deck");
        file.set(Switch::ShowMenuBarIcon, Turn::Off)
            .expect("turn the icon off");
        path
    }

    /// BareDeck's window on GPUI's test platform, showing the deck at `path`
    /// once the `deck.toml` thread has read it, with a fake deck and login
    /// item, the plugins folder beside `path` and GitHub releases from a
    /// test (`open_with`), then its Settings screen, reached by clicking
    /// Settings.
    fn open<'a>(
        cx: &'a mut TestAppContext,
        path: &Path,
    ) -> (
        Entity<AppView>,
        &'a mut VisualTestContext,
        Rc<RefCell<FakeDeck>>,
    ) {
        open_with(cx, path, Arc::new(Releases::new(Vec::new())), ready_host())
    }

    fn ready_host() -> View {
        View {
            host: std::process::id() + 3,
            bundled: true,
            login: Some(Ok(LoginItem::Off)),
            ..View::default()
        }
    }

    /// `open`, with GitHub's releases from `releases`.
    fn open_with<'a>(
        cx: &'a mut TestAppContext,
        path: &Path,
        releases: Arc<Releases>,
        initial: View,
    ) -> (
        Entity<AppView>,
        &'a mut VisualTestContext,
        Rc<RefCell<FakeDeck>>,
    ) {
        cx.update(|cx| cx.bind_keys(input::bindings()));
        let fake = Rc::new(RefCell::new(FakeDeck::default()));
        let started = Rc::clone(&fake);
        let deck_path = path.to_owned();
        fake.borrow_mut().receive(path, Event::Reload);
        let effects = Effects {
            send: Box::new(move |event| started.borrow_mut().receive(&deck_path, event)),
            // Beside the scratch deck, as the real one is beside the default
            // deck.toml.
            plugins: Ok(path.with_file_name("plugins")),
            fetch: releases,
        };
        let deck_path = path.to_owned();
        let (app, cx) = cx.add_window_view(|_, cx| {
            let mut app = AppView::new(deck_path, effects, cx);
            app.update_host(initial, cx);
            app
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        // The `deck.toml` thread reads the file in real time, outside GPUI's
        // test scheduler.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.read_with(cx, |app, _| matches!(app.screen, Screen::Deck(_))) {
            assert!(
                Instant::now() < deadline,
                "the deck.toml thread did not read {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
        click("settings", cx);
        assert!(app.read_with(cx, |app, _| app.page == Page::Settings));
        (app, cx, fake)
    }

    /// Clicks the middle of the element drawn with this debug selector.
    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not on the screen"));
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    /// Drags from the middle of `from` to the middle of `to`.
    fn drag(from: &'static str, to: &'static str, cx: &mut VisualTestContext) {
        let start = cx
            .debug_bounds(from)
            .unwrap_or_else(|| panic!("{from} is not on the screen"))
            .center();
        let end = cx
            .debug_bounds(to)
            .unwrap_or_else(|| panic!("{to} is not on the screen"))
            .center();
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
    }

    /// Each plugin BareDeck runs has a Restart in its Settings section that
    /// names it to the deck, whatever it is doing; one BareDeck can't run has
    /// none.
    #[gpui::test]
    fn restart_tells_the_deck_which_plugin_to_start_again(cx: &mut TestAppContext) {
        let path = scratch_deck("restart");
        let (app, cx, fake) = open(cx, &path);
        let plugin = |uuid: &str, condition| crate::plugin::InUse {
            uuid: uuid.into(),
            name: uuid.into(),
            condition,
        };
        let in_use = vec![
            plugin(
                "com.example.broken",
                Condition::CannotRun("no program".into()),
            ),
            plugin("com.example.net", Condition::Running { pid: None }),
            plugin("com.example.paused", Condition::NotRunning),
        ];
        app.update(cx, |app, cx| {
            app.show(
                deck::State {
                    in_use,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();

        click("nav com.example.broken", cx);
        assert!(cx.debug_bounds("restart com.example.broken").is_none());

        click("nav com.example.paused", cx);
        click("restart com.example.paused", cx);
        click("nav com.example.net", cx);
        click("restart com.example.net", cx);
        assert_eq!(
            fake.borrow_mut().restarts(),
            ["com.example.paused", "com.example.net"]
        );
    }

    /// Whether the app reads plugin costs, and what it has read for `pid`.
    fn measuring(
        app: &Entity<AppView>,
        pid: u32,
        cx: &mut VisualTestContext,
    ) -> (bool, Option<(u64, Option<f64>)>) {
        app.read_with(cx, |app, _| {
            (
                app.measuring.is_some(),
                app.costs
                    .get(&pid)
                    .map(|cost| (cost.usage.memory, cost.cpu)),
            )
        })
    }

    #[gpui::test]
    fn login_switch_sends_the_saved_value_before_quit(cx: &mut TestAppContext) {
        let path = scratch_deck("login-switch");
        let (app, window, host) = open(cx, &path);
        window.update(|_, cx| super::super::editor_shutdown(&app, cx));
        click("login", window);
        #[cfg(target_os = "macos")]
        window.dispatch_action(super::super::Quit);
        #[cfg(not(target_os = "macos"))]
        click("quit", window);
        // Quit frees the visual context, so call it on its owner.
        cx.quit();
        assert!(Config::load(&path).unwrap().start_at_login);
        assert_eq!(
            host.borrow().login_and_quit,
            [Event::Login(true), Event::Quit]
        );
    }

    #[gpui::test]
    fn native_shutdown_without_an_action_only_quits_the_host_on_macos(cx: &mut TestAppContext) {
        let (app, window, host) = open(cx, &scratch_deck("native-shutdown"));
        window.update(|_, cx| super::super::editor_shutdown(&app, cx));
        cx.quit();
        if cfg!(target_os = "macos") {
            assert_eq!(host.borrow().login_and_quit, [Event::Quit]);
        } else {
            assert!(host.borrow().login_and_quit.is_empty());
        }
    }

    #[gpui::test]
    fn settings_measures_baredeck_even_without_plugins(cx: &mut TestAppContext) {
        let (app, cx, _) = open(cx, &scratch_deck("host-usage"));
        let pid = std::process::id();
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        let (_, first) = measuring(&app, pid, cx);
        assert!(first.is_some_and(|(memory, cpu)| memory > 0 && cpu.is_none()));
        cx.executor().advance_clock(COST_INTERVAL);
        cx.run_until_parked();
        assert!(
            measuring(&app, pid, cx)
                .1
                .is_some_and(|(_, cpu)| cpu.is_some())
        );
        click("done", cx);
        assert_eq!(measuring(&app, pid, cx), (false, None));
        click("settings", cx);
        assert!(measuring(&app, pid, cx).1.is_some());
        app.update(cx, |app, cx| app.detach(cx));
        assert_eq!(measuring(&app, pid, cx), (false, None));
    }

    #[gpui::test]
    fn general_totals_the_app_and_live_plugins_only_when_read(cx: &mut TestAppContext) {
        let (app, cx, _) = open(cx, &scratch_deck("usage"));
        cx.simulate_resize(gpui::size(px(1060.), px(760.)));
        let plugin = |name: &str, condition| plugin::InUse {
            uuid: format!("com.example.{name}"),
            name: name.into(),
            condition,
        };
        let editor = std::process::id();
        let host = editor + 3;
        let (a, b) = (editor + 1, editor + 2);
        let in_use = vec![
            plugin("net", Condition::Running { pid: Some(a) }),
            plugin("monitor", Condition::Starting { pid: Some(b) }),
            plugin("waiting", Condition::Starting { pid: None }),
            plugin("paused", Condition::NotRunning),
            plugin("broken", Condition::CannotRun("missing program".into())),
        ];
        app.update(cx, |app, cx| {
            app.show(
                deck::State {
                    in_use,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        // Feed the sampler's results directly. The test window stays
        // unattached so no system call is made for these stand-in PIDs.
        let start = Instant::now();
        let reading = |pid, mb, ms, after| {
            (
                pid,
                Some(Usage {
                    memory: mb * 1_048_576_u64,
                    cpu: Duration::from_millis(ms),
                }),
                start + Duration::from_secs(after),
            )
        };
        app.update(cx, |app, cx| {
            app.measured(
                vec![
                    reading(host, 20, 0, 0),
                    reading(editor, 50, 0, 0),
                    reading(a, 3, 0, 0),
                    reading(b, 5, 0, 0),
                ],
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("Total 78.0 MB —").is_some());
        app.update(cx, |app, cx| {
            app.measured(
                vec![
                    reading(host, 21, 1000, 2),
                    reading(editor, 52, 500, 2),
                    reading(a, 3, 1500, 2),
                    reading(b, 5, 20, 2),
                ],
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("Plugins (5) 8.0 MB 76.0%").is_some());
        assert!(cx.debug_bounds("Total 81.0 MB 151.0%").is_some());
        app.update(cx, |app, cx| {
            app.measured(vec![(a, None, start + Duration::from_secs(4))], cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("Total — —").is_some());
        click("usage com.example.net", cx);
        assert!(cx.debug_bounds("section com.example.net").is_some());
    }

    #[gpui::test]
    fn a_running_plugins_cost_is_read_only_while_the_window_is_open(cx: &mut TestAppContext) {
        let path = scratch_deck("plugins");
        let (app, cx, _) = open(cx, &path);
        assert!(cx.debug_bounds("nav com.example.net").is_none());
        // On the deck screen only plugin processes are measured.
        click("done", cx);
        // This test's own process stands in for the plugin's.
        let pid = std::process::id();
        let in_use = vec![crate::plugin::InUse {
            uuid: "com.example.net".into(),
            name: "Example".into(),
            condition: Condition::Running { pid: Some(pid) },
        }];
        app.update(cx, |app, cx| {
            app.show(
                deck::State {
                    in_use,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        // The test's window was never attached, so to the app it is closed.
        assert_eq!(measuring(&app, pid, cx), (false, None));
        cx.executor().advance_clock(COST_INTERVAL * 3);
        cx.run_until_parked();
        assert_eq!(measuring(&app, pid, cx), (false, None));

        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        // The first reading has memory and no CPU interval yet.
        let (on, first) = measuring(&app, pid, cx);
        assert!(on && first.is_some_and(|(memory, cpu)| memory > 0 && cpu.is_none()));
        cx.executor().advance_clock(COST_INTERVAL);
        cx.run_until_parked();
        let (_, second) = measuring(&app, pid, cx);
        assert!(second.is_some_and(|(_, cpu)| cpu.is_some()), "{second:?}");
        click("settings", cx);
        click("nav com.example.net", cx);
        assert!(cx.debug_bounds("section com.example.net").is_some());

        app.update(cx, |app, cx| app.detach(cx));
        assert_eq!(measuring(&app, pid, cx), (false, None));
    }

    /// Clicking an action with a key selected writes deck.toml at once with no
    /// Save button, and Clear key writes Key::Empty back.
    #[gpui::test]
    fn a_key_made_a_plugin_key_in_the_window_is_saved(cx: &mut TestAppContext) {
        let path = scratch_deck("plugin-key");
        let folder = path.with_file_name("plugins/com.example.net.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("make the plugin folder");
        fs::write(folder.join("bin/net"), "").expect("write the plugin's program");
        let manifest = serde_json::json!({
            "Name": "Network",
            "Version": "1.0.0",
            "OS": [{ "Platform": crate::plugin::PLATFORM }],
            "CodePath": "bin/net",
            "Actions": [{ "UUID": "com.example.net.clients", "Name": "Clients" }],
        });
        fs::write(folder.join("manifest.json"), manifest.to_string()).expect("write the manifest");
        let (app, cx, _) = open(cx, &path);
        click("done", cx);
        cx.simulate_resize(gpui::size(px(1120.), px(840.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();

        assert!(cx.debug_bounds("save").is_none());
        assert!(cx.debug_bounds("com.example.net.clients Unused").is_some());

        let number = cx.debug_bounds("number 15").expect("last key number");
        let face = cx.debug_bounds("face 15").expect("last key image");
        let above = cx.debug_bounds("face 10").expect("image above it");
        assert!(above.bottom() <= number.top() && number.bottom() <= face.top());
        assert_eq!(face.size, gpui::size(px(108.), px(108.)));
        assert_eq!(number.center().x, face.center().x);
        click("number 15", cx);
        click("settings", cx);
        assert!(app.read_with(cx, |app, _| app.page == Page::Settings
            && app.settings_section == SettingsSection::General));
        click("done", cx);
        click("com.example.net.clients", cx);
        assert!(cx.debug_bounds("action key 15").is_some());
        let wanted = Key::Plugin {
            action: "com.example.net.clients".into(),
            settings: serde_json::Map::new(),
        };
        let text = fs::read_to_string(&path).expect("read the deck");
        assert!(
            text.contains(r#"{ type = "plugin", action = "com.example.net.clients" }"#),
            "{text}"
        );
        let saved = DeckFile::load(&path).expect("load the saved deck");
        assert!(
            same_key(&saved.saved.keys[14], &wanted),
            "{:?}",
            saved.saved.keys[14]
        );

        drag("com.example.net.clients", "key 2", cx);
        assert!(cx.debug_bounds("action key 2").is_some());
        drag("key 2", "key 1", cx);
        assert!(cx.debug_bounds("action key 1").is_some());
        click("key 15", cx);
        click("clear key", cx);
        let single = cx
            .debug_bounds("com.example.net.clients")
            .expect("only key 1");
        let mut cleared = DeckFile::load(&path).expect("load the cleared deck");
        assert!(
            same_key(&cleared.saved.keys[14], &Key::Empty),
            "{:?}",
            cleared.saved.keys[14]
        );

        // Even the longest assignment must wrap inside the action row.
        let mut all = cleared.saved.clone();
        all.keys.fill(wanted);
        cleared.save(&all).expect("assign every key");
        app.update(cx, |app, cx| {
            app.use_state(
                FileState::Loaded {
                    file: cleared,
                    writable: false,
                },
                cx,
            )
        });
        cx.run_until_parked();
        let row = cx.debug_bounds("com.example.net.clients").expect("clients");
        let keys = cx.debug_bounds("action key 15").expect("last key");
        assert!(
            row.size.height > single.size.height
                && keys.right() <= row.right()
                && keys.bottom() <= row.bottom(),
            "{keys:?} in {row:?}"
        );
    }

    /// The same Overview action can have different views on two keys. Changing
    /// one in Settings must not reassign the selected key or set a global value.
    #[gpui::test]
    fn system_monitor_settings_edit_the_named_key(cx: &mut TestAppContext) {
        let path = scratch_deck("monitor-settings");
        let folder = path.with_file_name("plugins/com.divmode.system-monitor.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("make the plugin folder");
        fs::write(folder.join("bin/baredeck-system-monitor"), "")
            .expect("stand in for the program");
        let mut manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../plugins/system-monitor/manifest.json"))
                .expect("parse the manifest");
        // Offer the Mac plugin on GPUI's test platform on all systems.
        manifest["OS"][0]["Platform"] = plugin::PLATFORM.into();
        manifest["CodePath"] = manifest["CodePathMac"].clone();
        fs::write(folder.join("manifest.json"), manifest.to_string()).expect("write the manifest");
        fs::write(
            folder.join("baredeck.json"),
            include_str!("../../plugins/system-monitor/baredeck.json"),
        )
        .expect("write the plugin schema");
        let (app, cx, host) = open(cx, &path);
        cx.simulate_resize(gpui::size(px(1060.), px(1100.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("nav com.divmode.system-monitor", cx);
        assert!(
            cx.debug_bounds("assign com.divmode.system-monitor.overview")
                .is_some()
        );
        click("done", cx);
        drag("com.divmode.system-monitor.overview", "key 1", cx);
        drag("com.divmode.system-monitor.overview", "key 15", cx);
        drag("com.divmode.system-monitor.cpu", "key 8", cx);
        drag("com.divmode.system-monitor.cpu", "key 9", cx);
        drag("com.divmode.system-monitor.storage", "key 9", cx);
        drag("com.divmode.system-monitor.memory", "key 10", cx);
        let mut wanted = Config::load(&path).expect("load the assigned keys");
        assert!(matches!(&wanted.keys[8], Key::Plugin { action, .. }
            if action == "com.divmode.system-monitor.storage"));
        click("settings of com.divmode.system-monitor", cx);
        click("field key 1.view=Storage", cx);
        click("field key 1.drives=Selected", cx);
        click("field key 1.press=Do nothing", cx);
        click("field key 10.ram=Percent", cx);
        click("settings key 1", cx);
        click("field key 1.volume", cx);
        cx.simulate_input("/, Archive");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        click("action key 15", cx);
        click("field key 15.ram=Percent", cx);
        click("field key 15.drives=Network", cx);
        click("action key 9", cx);
        click("settings", cx);
        click("field key 9.drives=One volume", cx);
        click("field key 9.press=Cycle views", cx);
        click("field key 9.rotate", cx);
        click("settings key 9", cx);
        click("field key 9.volume", cx);
        cx.simulate_input("Archive, /mnt/Team");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            matches!(&host.borrow_mut().keys()[8], Key::Plugin { settings, .. }
            if settings["drives"] == "one" && settings["volume"] == "Archive, /mnt/Team")
        );
        click("field key 9.drives=Selected", cx);
        for (index, name, value) in [
            (0, "view", "storage"),
            (0, "drives", "selected"),
            (0, "volume", "/, Archive"),
            (0, "press", "none"),
            (8, "drives", "selected"),
            (8, "volume", "Archive, /mnt/Team"),
            (8, "press", "cycle"),
            (14, "ram", "percent"),
            (14, "drives", "network"),
            (9, "ram", "percent"),
        ] {
            let Key::Plugin { settings, .. } = &mut wanted.keys[index] else {
                panic!("missing monitor key");
            };
            settings.insert(name.into(), value.into());
        }
        let Key::Plugin { settings, .. } = &mut wanted.keys[8] else {
            panic!("missing storage key");
        };
        settings.insert("rotate".into(), true.into());
        let saved = Config::load(&path).expect("load the edited keys");
        assert_eq!(saved.plugins, wanted.plugins);
        assert_eq!(saved.keys, wanted.keys);
        assert_eq!(host.borrow_mut().keys(), wanted.keys);

        // Even at minimum height a later key with the same action opens
        // with its own controls in view. The heading returns to that key.
        cx.simulate_resize(gpui::size(px(1060.), px(760.)));
        click("key 15", cx);
        let before = fs::read(&path).expect("assigned deck");
        click("settings", cx);
        assert!(app.read_with(cx, |app, _| app.page == Page::Settings
            && app.settings_section
                == SettingsSection::Plugin("com.divmode.system-monitor".into())));
        let viewport = cx.debug_bounds("settings screen").expect("Settings");
        let selected = cx.debug_bounds("selected settings key 15").expect("key 15");
        let option = cx.debug_bounds("field key 15.ram=Percent").expect("RAM");
        assert!(app.read_with(cx, |app, _| app.settings_scroll.offset().y < px(0.)));
        assert!(
            selected.top() >= viewport.top() && option.bottom() <= viewport.bottom(),
            "{selected:?} and {option:?} in {viewport:?}"
        );
        let on_deck = |cx: &mut VisualTestContext| {
            app.read_with(cx, |app, _| match &app.screen {
                Screen::Deck(deck) if app.page == Page::Deck => deck.selected.map(|i| i + 1),
                _ => None,
            })
        };
        click("settings key 15", cx);
        assert_eq!(on_deck(cx), Some(15));

        // The plugin's Settings link should reveal the same key as the title button.
        click("settings of com.divmode.system-monitor", cx);
        let option = cx.debug_bounds("field key 15.ram=Percent").expect("RAM");
        assert!(
            option.top() >= viewport.top() && option.bottom() <= viewport.bottom(),
            "{option:?} in {viewport:?}"
        );
        click("done", cx);

        // Clicking a number inside a different action must never assign it.
        click("action key 8", cx);
        assert_eq!(on_deck(cx), Some(8));
        assert!(cx.debug_bounds("selected number 8").is_some());
        click("settings", cx);
        assert!(cx.debug_bounds("selected settings key 8").is_some());
        click("settings key 8", cx);
        click("action key 1", cx);
        assert_eq!(on_deck(cx), Some(1));
        click("action key 15", cx);
        assert_eq!(on_deck(cx), Some(15));
        click("action key 9", cx);
        click("settings", cx);
        assert!(cx.debug_bounds("selected settings key 9").is_some());
        click("settings key 9", cx);
        assert_eq!(on_deck(cx), Some(9));
        assert_eq!(fs::read(&path).expect("after navigation"), before);

        cx.simulate_resize(gpui::size(px(1060.), px(1100.)));
        click("action key 10", cx);
        click("settings of com.divmode.system-monitor", cx);
        // Let the watcher report the actual permission change. A pending
        // writable snapshot from the edits above must already be drained.
        let original = fs::metadata(&path).expect("read permissions").permissions();
        let mut managed = original.clone();
        managed.set_readonly(true);
        fs::set_permissions(&path, managed).expect("make the deck read-only");
        app.read_with(cx, |app, _| {
            app.reading.as_ref().expect("deck watcher").refresh();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.read_with(
            cx,
            |app, _| matches!(&app.screen, Screen::Deck(deck) if !deck.session.writable()),
        ) {
            assert!(Instant::now() < deadline, "deck stayed writable");
            thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
        click("field key 1.view=CPU + RAM", cx);
        assert_eq!(
            Config::load(&path).expect("read the deck").keys,
            wanted.keys
        );
        click("done", cx);
        let overview = cx
            .debug_bounds("com.divmode.system-monitor.overview")
            .expect("Overview");
        assert!(overview.contains(&cx.debug_bounds("action key 1").expect("first").center()));
        assert!(overview.contains(&cx.debug_bounds("action key 15").expect("last").center()));
        assert!(cx.debug_bounds("field key 10.ram=Percent").is_some());
        click("action key 8", cx);
        assert_eq!(on_deck(cx), Some(8));
        click("settings", cx);
        click("settings key 10", cx);
        assert_eq!(on_deck(cx), Some(10));
        assert_eq!(fs::read(&path).expect("managed deck"), before);
        fs::set_permissions(&path, original).expect("restore scratch file permissions");
    }

    /// Editing an old weekly-limit assignment through the shipped schema
    /// keeps its provider and leaves the next provider's key untouched.
    #[gpui::test]
    fn usage_reset_choices_reach_only_the_selected_legacy_key(cx: &mut TestAppContext) {
        let path = scratch_deck("usage-clock");
        fs::write(&path, include_str!("../../tests/fixtures/legacy-deck.toml")).expect("old deck");
        let folder = path.with_file_name("plugins/com.divmode.t3code.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("plugin directory");
        let program = format!("bin/baredeck-t3code{}", std::env::consts::EXE_SUFFIX);
        fs::write(folder.join(program), "").expect("plugin file");
        fs::write(
            folder.join("manifest.json"),
            include_str!("../../plugins/t3code/manifest.json"),
        )
        .expect("manifest");
        fs::write(
            folder.join("baredeck.json"),
            include_str!("../../plugins/t3code/baredeck.json"),
        )
        .expect("schema");
        let original = Config::load(&path).expect("read fixture");
        let (app, cx, host) = open(cx, &path);
        cx.simulate_resize(gpui::size(px(1060.), px(760.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("done", cx);
        click("key 13", cx);
        click("settings", cx);
        assert!(cx.debug_bounds("selected settings key 13").is_some());
        click("field key 13.five_hour_time=Never", cx);
        click("field key 13.weekly_time=Always", cx);
        click("field key 13.weekly_date=At 0%", cx);
        click("field key 13.clock=12-hour (AM/PM)", cx);
        let saved = Config::load(&path).expect("saved deck");
        assert_eq!(saved.keys[13], original.keys[13]);
        assert_eq!(host.borrow_mut().keys(), saved.keys);
        let Key::Plugin { settings, .. } = &saved.keys[12] else {
            panic!("missing usage key")
        };
        assert_eq!(settings["provider"], "codex");
        assert_eq!(settings["five_hour_time"], "never");
        assert_eq!(settings["weekly_time"], "always");
        assert_eq!(settings["weekly_date"], "at_zero");
        assert_eq!(settings["clock"], "12h");
        click("settings key 13", cx);
        assert!(cx.debug_bounds("field key 13.clock=24-hour").is_some());
    }

    /// Dragging one key onto another swaps the two keys, settings and all, and
    /// writes deck.toml at once.
    #[gpui::test]
    fn dragging_one_key_onto_another_swaps_them_in_deck_toml(cx: &mut TestAppContext) {
        let path = scratch_deck("drag-swap");
        let before = DeckFile::load(&path).expect("load the initial deck");
        let original_1 = before.saved.keys[0].clone();
        let original_15 = before.saved.keys[14].clone();
        assert!(!same_key(&original_1, &original_15));

        let (app, cx, _) = open(cx, &path);
        click("done", cx);
        cx.simulate_resize(gpui::size(px(1120.), px(840.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();

        drag("key 1", "key 15", cx);

        let after = DeckFile::load(&path).expect("load the swapped deck");
        assert!(
            same_key(&after.saved.keys[0], &original_15),
            "key 1 was {:?}",
            after.saved.keys[0]
        );
        assert!(
            same_key(&after.saved.keys[14], &original_1),
            "key 15 was {:?}",
            after.saved.keys[14]
        );
    }

    /// The edits' settings of key 1, and of plugin com.example.net for all
    /// its keys.
    fn edited_settings(
        app: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) -> (
        serde_json::Map<String, serde_json::Value>,
        serde_json::Map<String, serde_json::Value>,
    ) {
        app.read_with(cx, |app, _| {
            let Screen::Deck(deck) = &app.screen else {
                panic!("no deck on the screen");
            };
            let Key::Plugin { settings, .. } = &deck.session.edits().keys[0] else {
                panic!("key 1 is not a plugin key");
            };
            let shared = deck
                .session
                .edits()
                .plugins
                .get("com.example.net")
                .cloned()
                .unwrap_or_default();
            (settings.clone(), shared)
        })
    }

    /// Key choice fields write at once; plugin-wide text and number fields stay
    /// in the field while typing and reach deck.toml and the deck only on
    /// Return or on leaving the key or section, while refused values show
    /// their reason and write nothing.
    #[gpui::test]
    fn a_plugin_keys_fields_are_edited_in_the_window_and_saved(cx: &mut TestAppContext) {
        let path = scratch_deck("plugin-fields");
        let folder = path.with_file_name("plugins/com.example.net.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("make the plugin folder");
        fs::write(folder.join("bin/net"), "").expect("write the plugin's program");
        let manifest = serde_json::json!({
            "Name": "Network",
            "Version": "1.0.0",
            "OS": [{ "Platform": crate::plugin::PLATFORM }],
            "CodePath": "bin/net",
            "Actions": [{ "UUID": "com.example.net.clients", "Name": "Clients" }],
        });
        fs::write(folder.join("manifest.json"), manifest.to_string()).expect("write the manifest");
        let fields = serde_json::json!({
            "plugin": [
                { "name": "console", "label": "Console", "type": "text" },
                { "name": "every", "label": "Every", "type": "number", "min": 5, "max": 60 },
            ],
            "actions": { "com.example.net.clients": [
                { "name": "kind", "label": "Which clients", "type": "choice", "default": "all",
                  "options": [
                      { "value": "all", "label": "All" },
                      { "value": "wired", "label": "Wired" },
                  ] },
                { "name": "site", "label": "Site", "type": "text" },
            ] },
        });
        fs::write(folder.join("baredeck.json"), fields.to_string()).expect("write baredeck.json");
        let (app, cx, fake) = open(cx, &path);
        click("done", cx);
        cx.simulate_resize(gpui::size(px(1120.), px(840.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("key 1", cx);
        click("com.example.net.clients", cx);

        // Unset, the default shows as chosen, so clicking it writes
        // nothing; choosing another writes that at once.
        click("field key 1.kind=All", cx);
        assert_eq!(edited_settings(&app, cx).0.get("kind"), None);
        click("field key 1.kind=Wired", cx);
        assert_eq!(
            edited_settings(&app, cx).0.get("kind"),
            Some(&serde_json::json!("wired"))
        );
        assert!(
            fs::read_to_string(&path)
                .expect("read the deck")
                .contains(
                    r#"{ type = "plugin", action = "com.example.net.clients", settings = { kind = "wired" } }"#
                )
        );

        // Dropping the action a key already has onto it keeps its settings.
        drag("com.example.net.clients", "key 1", cx);
        assert_eq!(
            edited_settings(&app, cx).0.get("kind"),
            Some(&serde_json::json!("wired"))
        );
        assert!(
            fs::read_to_string(&path)
                .expect("read the deck")
                .contains(r#"settings = { kind = "wired" }"#)
        );

        // A key's own text field: dropping the key's action back onto it
        // while typing neither finishes nor drops what is typed; leaving the
        // key for another finishes it.
        click("field key 1.site", cx);
        cx.simulate_input("lab");
        click("action key 1", cx);
        drag("com.example.net.clients", "key 1", cx);
        assert!(
            !fs::read_to_string(&path)
                .expect("read the deck")
                .contains("site")
        );
        click("key 2", cx);
        assert!(
            fs::read_to_string(&path)
                .expect("read the deck")
                .contains(r#"settings = { kind = "wired", site = "lab" }"#)
        );

        // The plugin's settings for all its keys live in its Settings section,
        // opened from the Settings link in the action list.
        assert!(cx.debug_bounds("field plugin.console").is_none());
        click("settings of com.example.net", cx);
        assert!(app.read_with(cx, |app, _| app.page == Page::Settings));
        assert!(cx.debug_bounds("section com.example.net").is_some());

        // While typing, the value is in the field only: not in edits, not in
        // deck.toml, and not sent to the deck.
        click("field plugin.console", cx);
        cx.simulate_input("https://10.0.0.1");
        assert_eq!(edited_settings(&app, cx).1.get("console"), None);
        assert_eq!(
            DeckFile::load(&path)
                .expect("load the deck")
                .saved
                .plugins
                .get("com.example.net")
                .and_then(|settings| settings.get("console")),
            None
        );
        assert_eq!(
            fake.borrow_mut()
                .plugins()
                .get("com.example.net")
                .and_then(|settings| settings.get("console")),
            None
        );

        // Another app taking the window's activation is not the field losing
        // focus: what is half typed stays out of deck.toml and the deck.
        cx.deactivate_window();
        cx.update(|_, _| {});
        cx.run_until_parked();
        assert_eq!(
            DeckFile::load(&path)
                .expect("load the deck")
                .saved
                .plugins
                .get("com.example.net")
                .and_then(|settings| settings.get("console")),
            None
        );
        assert_eq!(
            fake.borrow_mut()
                .plugins()
                .get("com.example.net")
                .and_then(|settings| settings.get("console")),
            None
        );
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();

        // The watcher reads the last key edit just before Return, but its
        // message reaches the window after the plugin setting was saved.
        let queued = DeckFile::load(&path).expect("read before Return");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        app.update(cx, |app, cx| {
            app.file_changed(
                FileState::Loaded {
                    file: queued,
                    writable: true,
                },
                cx,
            )
        });
        assert_eq!(
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.net"]
                .get("console"),
            Some(&serde_json::json!("https://10.0.0.1"))
        );
        assert_eq!(
            fake.borrow_mut().plugins()["com.example.net"].get("console"),
            Some(&serde_json::json!("https://10.0.0.1"))
        );

        // A number that can't be used says why on commit and writes nothing;
        // a valid number stays uncommitted until it is finished.
        click("field plugin.every", cx);
        cx.simulate_input("abc");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("error plugin.every").is_some());
        assert_eq!(edited_settings(&app, cx).1.get("every"), None);
        assert_eq!(
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.net"]
                .get("every"),
            None
        );

        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("15");
        assert_eq!(edited_settings(&app, cx).1.get("every"), None);
        assert_eq!(
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.net"]
                .get("every"),
            None
        );
        assert_eq!(
            fake.borrow_mut().plugins()["com.example.net"].get("every"),
            None
        );

        // A click elsewhere in the window, here the one bringing it back from
        // another app on the section already shown, doesn't finish the field;
        // the field says what it holds isn't saved yet.
        cx.deactivate_window();
        click("nav com.example.net", cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(cx.debug_bounds("unsaved plugin.every").is_some());
        assert_eq!(
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.net"]
                .get("every"),
            None
        );
        assert_eq!(
            fake.borrow_mut().plugins()["com.example.net"].get("every"),
            None
        );

        // Leaving the section finishes it: deck.toml and the deck have it.
        click("nav general", cx);
        click("nav com.example.net", cx);
        let text = fs::read_to_string(&path).expect("read the deck");
        assert!(
            text.contains(
                "[plugins.\"com.example.net\"]\nconsole = \"https://10.0.0.1\"\nevery = 15\n"
            ),
            "{text}"
        );
        let saved = DeckFile::load(&path).expect("load the saved deck");
        assert_eq!(
            saved.saved.plugins["com.example.net"],
            edited_settings(&app, cx).1
        );
        assert_eq!(
            fake.borrow_mut().plugins()["com.example.net"].get("every"),
            Some(&serde_json::json!(15))
        );

        // A refused value left behind on Done is dropped, so a change made
        // outside BareDeck still shows by itself.
        click("field plugin.every", cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("3");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("error plugin.every").is_some());
        click("done", cx);
        let external = fs::read_to_string(&path)
            .expect("read the deck")
            .replace("brightness = 60", "brightness = 80");
        fs::write(&path, &external).expect("edit deck.toml outside BareDeck");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.read_with(
            cx,
            |app, _| matches!(&app.screen, Screen::Deck(deck) if deck.session.edits().brightness == 80),
        ) {
            assert!(
                Instant::now() < deadline,
                "a refused value kept the outside change from showing"
            );
            thread::sleep(Duration::from_millis(20));
            cx.run_until_parked();
        }
        assert_eq!(
            fake.borrow_mut().plugins()["com.example.net"].get("every"),
            Some(&serde_json::json!(15))
        );
    }

    /// Installs, beside the deck at `path`, plugin com.example.many: one
    /// action, com.example.many.show, with ten text fields with help, and
    /// two plugin-wide fields.
    fn install_many(path: &Path) {
        let folder = path.with_file_name("plugins/com.example.many.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("make the plugin folder");
        fs::write(folder.join("bin/many"), "").expect("write the plugin's program");
        let manifest = serde_json::json!({
            "Name": "Many",
            "Version": "1.0.0",
            "OS": [{ "Platform": crate::plugin::PLATFORM }],
            "CodePath": "bin/many",
            "Actions": [{ "UUID": "com.example.many.show", "Name": "Show" }],
        });
        fs::write(folder.join("manifest.json"), manifest.to_string()).expect("write the manifest");
        let own: Vec<serde_json::Value> = (1..=10)
            .map(|n| {
                serde_json::json!({
                    "name": format!("line{n}"),
                    "label": format!("Line {n}"),
                    "type": "text",
                    "help": "What this line of the key shows, in a sentence long enough to wrap onto a second line of the panel.",
                })
            })
            .collect();
        let fields = serde_json::json!({
            "plugin": [
                { "name": "console", "label": "Console", "type": "text",
                  "help": "The console's address." },
                { "name": "every", "label": "Every", "type": "number", "min": 5, "max": 60 },
            ],
            "actions": { "com.example.many.show": own },
        });
        fs::write(folder.join("baredeck.json"), fields.to_string()).expect("write baredeck.json");
    }

    /// A plugin installed outside the editor can first appear in the scan
    /// triggered by opening Settings for an already assigned key.
    #[gpui::test]
    fn settings_follows_a_newly_installed_plugin(cx: &mut TestAppContext) {
        check_settings_discovery(cx, "settings-discovery", ready_host());
    }

    #[gpui::test]
    fn settings_waits_for_bundled_plugins_at_startup(cx: &mut TestAppContext) {
        let mut starting = ready_host();
        starting.bundled = false;
        check_settings_discovery(cx, "settings-startup", starting);
    }

    fn check_settings_discovery(cx: &mut TestAppContext, name: &str, initial: View) {
        let path = scratch_deck(name);
        let mut file = DeckFile::load(&path).expect("deck");
        let mut edits = file.saved.clone();
        edits.keys[2] = Key::Plugin {
            action: "com.example.many.show".into(),
            settings: serde_json::Map::new(),
        };
        file.save(&edits).expect("assign the missing plugin");
        let bundled = initial.bundled;
        let (app, cx, _) = open_with(cx, &path, Arc::new(Releases::new(Vec::new())), initial);
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        click("done", cx);
        click("key 3", cx);
        install_many(&path);
        click("settings", cx);
        if !bundled {
            app.update(cx, |app, cx| app.update_host(ready_host(), cx));
            cx.run_until_parked();
        }
        assert!(cx.debug_bounds("nav com.example.many").is_some());
        assert!(cx.debug_bounds("selected settings key 3").is_some());

        // Choose another section before the background scan can finish.
        click("done", cx);
        app.update(cx, |app, cx| {
            app.open_settings(cx);
            app.select_settings_section(SettingsSection::StreamDeck, cx);
        });
        cx.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.settings_section
            == SettingsSection::StreamDeck));
    }

    /// Settings has a section for each installed plugin whether or not its
    /// keys are on the deck, and the action list's Settings link opens it.
    #[gpui::test]
    fn a_plugin_has_its_own_settings_section(cx: &mut TestAppContext) {
        let path = scratch_deck("plugin-section");
        install_many(&path);
        let (app, cx, _) = open(cx, &path);
        cx.simulate_resize(gpui::size(px(1120.), px(840.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("nav com.example.many", cx);
        assert!(cx.debug_bounds("section com.example.many").is_some());
        assert!(!app.read_with(cx, |app, _| app.keeps_screen()));

        // Typing holds off external reloads until the edit finishes.
        click("field plugin.console", cx);
        cx.simulate_input("https://10.0.0.1");
        assert!(app.read_with(cx, |app, _| app.keeps_screen()));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(!app.read_with(cx, |app, _| app.keeps_screen()));
        assert_eq!(
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.many"]
                .get("console"),
            Some(&serde_json::json!("https://10.0.0.1"))
        );

        click("done", cx);
        assert!(app.read_with(cx, |app, _| app.page == Page::Deck));
        click("settings of com.example.many", cx);
        assert!(app.read_with(cx, |app, _| app.page == Page::Settings));
        assert!(cx.debug_bounds("section com.example.many").is_some());

        // A key with only text fields links to its inspector. Leaving by
        // that link finishes the plugin draft just like Done.
        click("done", cx);
        drag("com.example.many.show", "key 3", cx);
        click("settings", cx);
        click("field plugin.every", cx);
        cx.simulate_input("10");
        click("settings key 3", cx);
        assert!(cx.debug_bounds("field key 3.line1").is_some());
        assert_eq!(
            Config::load(&path).expect("deck").plugins["com.example.many"]["every"],
            10
        );
    }

    /// Back acts like Done, including when the mouse utility sends a
    /// keystroke or a text field needs finishing.
    #[gpui::test]
    fn settings_back_finishes_fields_and_returns_to_the_deck(cx: &mut TestAppContext) {
        let path = scratch_deck("settings-back");
        install_many(&path);
        let (app, cx, _) = open(cx, &path);
        cx.simulate_resize(gpui::size(px(1060.), px(760.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        #[cfg(target_os = "macos")]
        {
            cx.simulate_keystrokes("cmd-[");
            assert!(app.read_with(cx, |app, _| app.page == Page::Deck));
            click("settings of com.example.many", cx);
        }
        #[cfg(not(target_os = "macos"))]
        click("nav com.example.many", cx);
        click("field plugin.console", cx);
        cx.simulate_input("lab");
        let at = cx
            .debug_bounds("field plugin.console")
            .expect("console")
            .center();
        cx.simulate_mouse_down(
            at,
            MouseButton::Navigate(gpui::NavigationDirection::Forward),
            Modifiers::none(),
        );
        assert!(app.read_with(cx, |app, _| app.page == Page::Settings));
        cx.simulate_mouse_down(
            at,
            MouseButton::Navigate(gpui::NavigationDirection::Back),
            Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.page == Page::Deck));
        assert_eq!(
            Config::load(&path).expect("read the deck").plugins["com.example.many"]["console"],
            "lab"
        );

        // Back can arrive before the left button is released on the slider.
        click("settings", cx);
        click("nav stream-deck", cx);
        let slider = cx.debug_bounds("brightness").expect("slider").center();
        cx.simulate_mouse_down(slider, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_down(
            slider,
            MouseButton::Navigate(gpui::NavigationDirection::Back),
            Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.page == Page::Deck && !app.keeps_screen()));
        assert_eq!(Config::load(&path).expect("read the deck").brightness, 50);
    }

    /// The deck stays where it is whatever key is selected: a plugin key
    /// whose inspector is taller than the area beneath the deck scrolls that
    /// area by itself and never moves the deck.
    #[gpui::test]
    fn a_tall_key_panel_leaves_the_deck_in_place(cx: &mut TestAppContext) {
        let path = scratch_deck("tall-panel");
        install_many(&path);
        let (app, cx, _) = open(cx, &path);
        click("done", cx);
        cx.simulate_resize(gpui::size(px(1080.), px(760.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();

        click("key 15", cx);
        let empty = cx.debug_bounds("deck").expect("the deck is on the screen");
        click("com.example.many.show", cx);
        assert!(app.read_with(cx, |app, _| matches!(
            &app.screen,
            Screen::Deck(deck) if matches!(&deck.session.edits().keys[14], Key::Plugin { action, .. } if action == "com.example.many.show")
        )));
        let plugin = cx.debug_bounds("deck").expect("the deck is on the screen");
        let window = cx.update(|window, _| window.viewport_size());
        assert!(
            plugin.bottom() <= window.height && plugin.top() >= px(0.),
            "the deck {plugin:?} is outside the window {window:?}"
        );
        assert_eq!(plugin, empty);
    }

    /// A deck that becomes read-only in the middle of an edit (a rebuild
    /// links it into the Nix store) drops the edit, which can't be written,
    /// and shows the file as it now is instead of waiting for a write.
    #[cfg(unix)]
    #[gpui::test]
    fn a_deck_that_becomes_read_only_mid_edit_shows_the_file(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let path = scratch_deck("read-only-mid-edit");
        let (app, cx, host) = open(cx, &path);
        click("nav stream-deck", cx);
        let slider = cx
            .debug_bounds("brightness")
            .expect("the brightness slider is on the screen");
        let at = |fraction: f32| {
            gpui::point(
                slider.origin.x + slider.size.width * fraction,
                slider.center().y,
            )
        };
        // Mid-drag: the mouse is down and never released.
        cx.simulate_mouse_down(at(0.1), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(at(0.2), MouseButton::Left, Modifiers::none());
        assert!(host.borrow().preview.is_some());

        let external = fs::read_to_string(&path)
            .expect("read the deck")
            .replace("brightness = 60", "brightness = 80");
        fs::write(&path, &external).expect("edit deck.toml outside BareDeck");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444))
            .expect("make deck.toml read-only");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.read_with(cx, |app, _| {
            matches!(
                &app.screen,
                Screen::Deck(deck) if !deck.session.writable() && deck.session.edits().brightness == 80
            )
        }) {
            assert!(
                Instant::now() < deadline,
                "the read-only deck kept the unwritten edit instead of the file"
            );
            thread::sleep(Duration::from_millis(20));
            cx.run_until_parked();
        }
        assert_eq!(host.borrow().preview, None);
        assert_eq!(fs::read_to_string(&path).expect("read the deck"), external);
    }

    /// A write when deck.toml changed on disk writes nothing and offers
    /// Reload from file, which discards the unwritten edit and loads the file.
    #[gpui::test]
    fn a_write_after_external_change_writes_nothing_and_offers_reload(cx: &mut TestAppContext) {
        let path = scratch_deck("conflict");
        let folder = path.with_file_name("plugins/com.example.net.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("make the plugin folder");
        fs::write(folder.join("bin/net"), "").expect("write the plugin's program");
        let manifest = serde_json::json!({
            "Name": "Network",
            "Version": "1.0.0",
            "OS": [{ "Platform": crate::plugin::PLATFORM }],
            "CodePath": "bin/net",
            "Actions": [{ "UUID": "com.example.net.clients", "Name": "Clients" }],
        });
        fs::write(folder.join("manifest.json"), manifest.to_string()).expect("write the manifest");
        let (app, cx, _) = open(cx, &path);
        click("done", cx);
        cx.simulate_resize(gpui::size(px(1120.), px(840.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();

        click("key 15", cx);
        let external = fs::read_to_string(&path)
            .expect("read the deck")
            .replace("brightness = 60", "brightness = 80");
        fs::write(&path, &external).expect("edit deck.toml outside BareDeck");

        // The edit a click on the action makes, in the same update as the
        // outside write: a simulated click runs the executor between mouse
        // down and up, where the window could read the outside change first.
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.put_action(14, "com.example.net.clients".to_owned(), window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&path).expect("read the deck"), external);
        assert!(cx.debug_bounds("reload").is_some());
        assert!(!cx.simulate_close());
        assert!(app.read_with(cx, |app, _| matches!(
            &app.screen,
            Screen::Deck(deck) if deck.session.conflict()
        )));

        click("reload", cx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.read_with(cx, |app, _| {
            matches!(
                &app.screen,
                Screen::Deck(deck)
                    if !deck.session.conflict()
                        && deck.session.edits().brightness == 80
                        && same_key(&deck.session.edits().keys[14], &Key::Empty)
            )
        }) {
            assert!(
                Instant::now() < deadline,
                "reload did not load the external deck.toml"
            );
            thread::sleep(Duration::from_millis(20));
            cx.run_until_parked();
        }
    }

    /// An edit refused because deck.toml changed outside BareDeck stays in
    /// the window with its notice and Reload, and never reaches the Stream
    /// Deck: not even when Settings and Done have the deck look its plugins
    /// up again (#98).
    #[gpui::test]
    fn a_refused_edit_never_reaches_the_stream_deck(cx: &mut TestAppContext) {
        let path = scratch_deck("refused-device");
        let folder = path.with_file_name("plugins/com.example.net.sdPlugin");
        fs::create_dir_all(folder.join("bin")).expect("make the plugin folder");
        fs::write(folder.join("bin/net"), "").expect("write the plugin's program");
        let manifest = serde_json::json!({
            "Name": "Network",
            "Version": "1.0.0",
            "OS": [{ "Platform": crate::plugin::PLATFORM }],
            "CodePath": "bin/net",
            "Actions": [{ "UUID": "com.example.net.clients", "Name": "Clients" }],
        });
        fs::write(folder.join("manifest.json"), manifest.to_string()).expect("write the manifest");
        let (app, cx, fake) = open(cx, &path);
        click("done", cx);
        cx.simulate_resize(gpui::size(px(1120.), px(840.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        assert!(same_key(&fake.borrow_mut().keys()[14], &Key::Empty));

        let external = fs::read_to_string(&path)
            .expect("read the deck")
            .replace("brightness = 60", "brightness = 80");
        fs::write(&path, &external).expect("edit deck.toml outside BareDeck");
        // In the same update as the outside write, as in the test above.
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.put_action(14, "com.example.net.clients".to_owned(), window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&path).expect("read the deck"), external);
        assert!(cx.debug_bounds("reload").is_some());

        let used = fake.borrow_mut().uses();
        click("settings", cx);
        click("done", cx);
        // Settings and Done told the deck which config to use again.
        assert!(fake.borrow_mut().uses() > used);
        let keys = fake.borrow_mut().keys();
        assert!(
            same_key(&keys[14], &Key::Empty),
            "the Stream Deck got the refused edit: key 15 is {:?}",
            keys[14]
        );
        // The window still shows the refused edit, with its notice and Reload.
        assert!(cx.debug_bounds("reload").is_some());
        assert!(app.read_with(cx, |app, _| matches!(
            &app.screen,
            Screen::Deck(deck) if deck.session.conflict()
                && matches!(&deck.session.edits().keys[14], Key::Plugin { action, .. } if action == "com.example.net.clients")
        )));
    }

    /// GitHub as a test plays it: every repository's release holds one
    /// plugin file, `archive`. Downloads wait while the test holds `held`.
    struct Releases {
        archive: Mutex<Vec<u8>>,
        /// How many releases were asked for.
        asked: AtomicUsize,
        held: Mutex<()>,
    }

    impl Releases {
        fn new(archive: Vec<u8>) -> Self {
            Self {
                archive: Mutex::new(archive),
                asked: AtomicUsize::new(0),
                held: Mutex::new(()),
            }
        }

        fn hold(&self, archive: Vec<u8>) {
            *self.archive.lock().expect("the archive") = archive;
        }
    }

    impl plugin::install::Fetch for Releases {
        fn release(
            &self,
            _: &plugin::install::Repository,
            _: Option<&str>,
        ) -> Result<plugin::install::Release> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            release_of(&["net.streamDeckPlugin"])
        }

        fn download(&self, _: &plugin::install::Asset) -> Result<Vec<u8>> {
            drop(self.held.lock().expect("wait for the test"));
            Ok(self.archive.lock().expect("the archive").clone())
        }
    }

    /// Waits, in real time, until the install's thread has finished its
    /// step and the window has its result.
    fn step(app: &Entity<AppView>, cx: &mut VisualTestContext) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.read_with(cx, |app, _| {
            matches!(app.install, install::Install::Working(_))
        }) {
            assert!(Instant::now() < deadline, "the install's step never ended");
            thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
    }

    /// What the plugins folder beside the deck at `path` holds.
    fn plugins_folder(path: &Path) -> Vec<String> {
        let Ok(entries) = fs::read_dir(path.with_file_name("plugins")) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| {
                entry
                    .expect("read the plugins folder")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// What the window shows of the release it looked up, and whether it
    /// offers Update rather than Install; `None` when it shows none.
    fn offered(
        app: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) -> Option<(Vec<(&'static str, String)>, plugin::install::Kind)> {
        app.read_with(cx, |app, _| match &app.install {
            install::Install::Confirm(offer) => Some((offer.facts(), offer.kind())),
            _ => None,
        })
    }

    /// Where the installed copy came from, when the release shown would
    /// replace one from another source.
    fn other_source(app: &Entity<AppView>, cx: &mut VisualTestContext) -> Option<String> {
        app.read_with(cx, |app, _| match &app.install {
            install::Install::Confirm(offer) => offer.other_source(),
            _ => None,
        })
    }

    /// What the install is doing, in words, and what it says.
    fn doing(app: &Entity<AppView>, cx: &mut VisualTestContext) -> String {
        app.read_with(cx, |app, _| match &app.install {
            install::Install::Idle => "idle".to_owned(),
            install::Install::Working(doing) => format!("working: {doing}"),
            install::Install::Confirm(_) => "confirm".to_owned(),
            install::Install::Failed(error) => format!("failed: {error}"),
            install::Install::Done(said) => format!("done: {said}"),
        })
    }

    /// The fact named `name` that the window shows.
    fn fact(facts: &[(&str, String)], name: &str) -> Option<String> {
        facts
            .iter()
            .find(|(fact, _)| *fact == name)
            .map(|(_, value)| value.clone())
    }

    /// The window, attached so that it lists the installed plugins, on the
    /// deck at `path`, with GitHub's releases holding `archive`.
    fn open_to_install<'a>(
        cx: &'a mut TestAppContext,
        path: &Path,
        archive: Vec<u8>,
    ) -> (
        Entity<AppView>,
        &'a mut VisualTestContext,
        Rc<RefCell<FakeDeck>>,
        Arc<Releases>,
    ) {
        let releases = Arc::new(Releases::new(archive));
        let (app, cx, fake) = open_with(cx, path, Arc::clone(&releases), ready_host());
        cx.simulate_resize(gpui::size(px(1200.), px(1200.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("nav install", cx);
        (app, cx, fake, releases)
    }

    /// Types `repository` into the install field and clicks Look up.
    fn look_up(repository: &str, cx: &mut VisualTestContext) {
        click("install field", cx);
        cx.simulate_input(repository);
        click("look up", cx);
    }

    #[gpui::test]
    fn a_plugin_looked_up_in_the_window_is_installed_once_confirmed(cx: &mut TestAppContext) {
        let path = scratch_deck("install");
        let (app, cx, fake, _) = open_to_install(cx, &path, good("1.2.0", &[]).expect("archive"));

        look_up("github.com/example/net", cx);
        step(&app, cx);
        let (facts, kind) = offered(&app, cx).expect("the release is shown");
        assert_eq!(kind, plugin::install::Kind::Install);
        let shown = |name| fact(&facts, name);
        assert_eq!(
            shown("Repository").as_deref(),
            Some("github.com/example/net")
        );
        assert_eq!(
            shown("Release").as_deref(),
            Some("v1.2.0 (net.streamDeckPlugin)")
        );
        assert_eq!(shown("Plugin").as_deref(), Some("Network"));
        assert_eq!(shown("UUID").as_deref(), Some("com.example.net"));
        assert_eq!(shown("Version").as_deref(), Some("1.2.0"));
        assert_eq!(shown("Installed"), None);
        let folder = path
            .with_file_name("plugins")
            .join("com.example.net.sdPlugin");
        assert_eq!(
            shown("Program"),
            Some(folder.join("bin").join("net").display().to_string())
        );
        // Shown, not installed.
        assert_eq!(plugins_folder(&path), Vec::<String>::new());
        let used = fake.borrow_mut().uses();

        click("install", cx);
        step(&app, cx);
        let done = doing(&app, cx);
        assert!(
            done.starts_with("done: Installed Network 1.2.0 in "),
            "{done}"
        );
        assert_eq!(plugins_folder(&path), ["com.example.net.sdPlugin"]);
        assert!(folder.join("baredeck-source.json").is_file());
        // The window lists it, to update in its Settings section, and the deck
        // looks its keys' plugins up again, without restarting BareDeck.
        assert!(app.read_with(cx, |app, _| matches!(
            &app.installed,
            Some(Ok(installed)) if installed.iter().any(|plugin| plugin.uuid == "com.example.net" && plugin.source)
        )));
        click("nav com.example.net", cx);
        assert!(cx.debug_bounds("update com.example.net").is_some());
        assert!(fake.borrow_mut().uses() > used);
    }

    #[gpui::test]
    fn cancel_and_a_refused_archive_write_nothing(cx: &mut TestAppContext) {
        let path = scratch_deck("install-cancel");
        let (app, cx, _, releases) =
            open_to_install(cx, &path, good("1.2.0", &[]).expect("archive"));

        look_up("github.com/example/net", cx);
        step(&app, cx);
        assert_eq!(doing(&app, cx), "confirm");
        click("cancel install", cx);
        assert_eq!(doing(&app, cx), "idle");
        assert_eq!(plugins_folder(&path), Vec::<String>::new());

        // A file beside the plugin's folder: the command's own refusal, and
        // nothing to confirm.
        releases.hold(
            archive(&[
                ("com.example.net.sdPlugin/manifest.json", Entry::File(b"{}")),
                ("evil", Entry::File(b"")),
            ])
            .expect("archive"),
        );
        click("look up", cx);
        step(&app, cx);
        assert_eq!(
            doing(&app, cx),
            "failed: The archive can't be installed: evil is outside the plugin's folder."
        );
        assert_eq!(plugins_folder(&path), Vec::<String>::new());
    }

    #[gpui::test]
    fn a_lookup_under_way_is_not_started_again(cx: &mut TestAppContext) {
        let path = scratch_deck("install-twice");
        let (app, cx, _, releases) =
            open_to_install(cx, &path, good("1.2.0", &[]).expect("archive"));
        let held = releases.held.lock().expect("hold the downloads");

        look_up("github.com/example/net", cx);
        let deadline = Instant::now() + Duration::from_secs(10);
        while releases.asked.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the release was not asked for");
            thread::sleep(Duration::from_millis(10));
        }
        // Another repository, and Look up again, while the first downloads.
        click("install field", cx);
        cx.simulate_input("x");
        click("look up", cx);
        assert_eq!(
            doing(&app, cx),
            "working: Looking up github.com/example/net…"
        );

        drop(held);
        step(&app, cx);
        let (facts, _) = offered(&app, cx).expect("the first lookup's release is shown");
        assert_eq!(
            fact(&facts, "Repository").as_deref(),
            Some("github.com/example/net")
        );
        assert_eq!(releases.asked.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn an_installed_plugin_is_offered_an_update_which_replaces_it(cx: &mut TestAppContext) {
        let path = scratch_deck("install-update");
        let (app, cx, fake, releases) =
            open_to_install(cx, &path, good("1.2.0", &[]).expect("archive"));
        look_up("github.com/example/net", cx);
        step(&app, cx);
        click("install", cx);
        step(&app, cx);
        let done = doing(&app, cx);
        assert!(done.starts_with("done: Installed"), "{done}");
        releases.hold(good("1.3.0", &[]).expect("archive"));

        // Looked up again, it is installed already: Update, not Install.
        click("look up", cx);
        step(&app, cx);
        let (facts, kind) = offered(&app, cx).expect("the release is shown");
        assert_eq!(kind, plugin::install::Kind::Update);
        assert_eq!(fact(&facts, "Installed").as_deref(), Some("1.2.0"));
        assert_eq!(
            fact(&facts, "Installed from").as_deref(),
            Some("github.com/example/net")
        );
        assert_eq!(other_source(&app, cx), None);
        click("cancel install", cx);

        // Update in the plugin's own Settings section: the latest release of
        // where it came from.
        click("nav com.example.net", cx);
        click("update com.example.net", cx);
        step(&app, cx);
        let (facts, kind) = offered(&app, cx).expect("the update is shown");
        assert_eq!(kind, plugin::install::Kind::Update);
        assert_eq!(
            (
                fact(&facts, "Version").as_deref(),
                fact(&facts, "Installed").as_deref()
            ),
            (Some("1.3.0"), Some("1.2.0"))
        );
        let folder = path
            .with_file_name("plugins")
            .join("com.example.net.sdPlugin");
        assert!(
            fs::read_to_string(folder.join("manifest.json"))
                .expect("read the manifest")
                .contains("\"1.2.0\"")
        );
        let used = fake.borrow_mut().uses();

        click("install", cx);
        step(&app, cx);
        let done = doing(&app, cx);
        assert!(
            done.starts_with("done: Updated Network 1.3.0 in "),
            "{done}"
        );
        assert!(
            fs::read_to_string(folder.join("manifest.json"))
                .expect("read the manifest")
                .contains("\"1.3.0\"")
        );
        assert_eq!(plugins_folder(&path), ["com.example.net.sdPlugin"]);
        // The deck looks its plugins up again, which has the host start the
        // new version (`host::replaced`).
        assert!(fake.borrow_mut().uses() > used);
    }

    /// Updating a plugin while one of its plugin-wide fields holds typed text
    /// neither finishes that text nor loses it, even when the update describes
    /// the field differently.
    #[gpui::test]
    fn an_update_keeps_what_is_typed_in_the_plugins_fields(cx: &mut TestAppContext) {
        let fields = |label: &str| {
            serde_json::json!({
                "plugin": [{ "name": "console", "label": label, "type": "text" }],
            })
            .to_string()
        };
        let (old, new) = (fields("Console"), fields("Console address"));
        let path = scratch_deck("install-typed");
        let (app, cx, _, releases) = open_to_install(
            cx,
            &path,
            good(
                "1.2.0",
                &[(
                    "com.example.net.sdPlugin/baredeck.json",
                    Entry::File(old.as_bytes()),
                )],
            )
            .expect("archive"),
        );
        look_up("github.com/example/net", cx);
        step(&app, cx);
        click("install", cx);
        step(&app, cx);
        releases.hold(
            good(
                "1.3.0",
                &[(
                    "com.example.net.sdPlugin/baredeck.json",
                    Entry::File(new.as_bytes()),
                )],
            )
            .expect("archive"),
        );

        click("nav com.example.net", cx);
        click("field plugin.console", cx);
        cx.simulate_input("https://10.0");
        click("update com.example.net", cx);
        step(&app, cx);
        click("install", cx);
        step(&app, cx);
        let done = doing(&app, cx);
        assert!(done.starts_with("done: Updated Network 1.3.0"), "{done}");
        assert!(
            !fs::read_to_string(&path)
                .expect("read the deck")
                .contains("console")
        );

        // The text is still in the field, which Return then finishes.
        click("field plugin.console", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.net"]
                .get("console"),
            Some(&serde_json::json!("https://10.0"))
        );

        // Closing the window finishes what is typed, and so does Quit.
        let console = || {
            DeckFile::load(&path).expect("load the deck").saved.plugins["com.example.net"]
                .get("console")
                .cloned()
        };
        click("field plugin.console", cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("https://10.0.0.2");
        assert!(cx.simulate_close());
        assert_eq!(console(), Some(serde_json::json!("https://10.0.0.2")));

        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("nav com.example.net", cx);
        click("field plugin.console", cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("https://10.0.0.3");
        app.update(cx, |app, cx| app.quit(Exit::EditorOnly, cx));
        assert_eq!(console(), Some(serde_json::json!("https://10.0.0.2")));
        app.update(cx, |app, cx| app.quit(Exit::Quit, cx));
        assert_eq!(console(), Some(serde_json::json!("https://10.0.0.3")));
    }

    #[gpui::test]
    fn replacing_a_copy_from_elsewhere_is_warned_of_and_a_link_is_refused(cx: &mut TestAppContext) {
        let path = scratch_deck("install-elsewhere");
        let (app, cx, _, _) = open_to_install(cx, &path, good("1.2.0", &[]).expect("archive"));
        look_up("github.com/example/net", cx);
        step(&app, cx);
        click("install", cx);
        step(&app, cx);
        let folder = path
            .with_file_name("plugins")
            .join("com.example.net.sdPlugin");

        // Another repository whose release holds the same plugin: it would
        // get the plugin's keys, so the window says where the copy came from.
        click("install field", cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("github.com/someone/fork");
        click("look up", cx);
        step(&app, cx);
        assert_eq!(
            other_source(&app, cx).as_deref(),
            Some("github.com/example/net")
        );
        assert!(cx.debug_bounds("other source").is_some());

        // A copy put there by hand, with no record of where it came from.
        fs::remove_file(folder.join("baredeck-source.json")).expect("forget the source");
        click("look up", cx);
        step(&app, cx);
        let (facts, _) = offered(&app, cx).expect("the release is shown");
        assert_eq!(
            fact(&facts, "Installed from").as_deref(),
            Some("not from GitHub")
        );
        assert_eq!(
            other_source(&app, cx).as_deref(),
            Some("somewhere other than GitHub")
        );
        click("cancel install", cx);

        // A link, such as to a build someone works on, is left alone.
        #[cfg(unix)]
        {
            let build = path.with_file_name("build.sdPlugin");
            fs::rename(&folder, &build).expect("move the plugin");
            std::os::unix::fs::symlink(&build, &folder).expect("link the plugin");
            click("look up", cx);
            step(&app, cx);
            assert_eq!(
                doing(&app, cx),
                format!(
                    "failed: {} is a link, which BareDeck doesn't replace. To install this release, remove the link first.",
                    folder.display()
                )
            );
            assert!(
                fs::symlink_metadata(&folder)
                    .expect("the link")
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[gpui::test]
    fn closing_the_window_forgets_a_release_waiting_to_be_confirmed(cx: &mut TestAppContext) {
        let path = scratch_deck("install-close");
        let (app, cx, _, releases) =
            open_to_install(cx, &path, good("1.2.0", &[]).expect("archive"));
        look_up("github.com/example/net", cx);
        step(&app, cx);
        assert_eq!(doing(&app, cx), "confirm");
        app.update(cx, |app, cx| app.detach(cx));
        assert_eq!(doing(&app, cx), "idle");

        // A lookup that ends once the window has closed keeps nothing.
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        let held = releases.held.lock().expect("hold the downloads");
        click("look up", cx);
        app.update(cx, |app, cx| app.detach(cx));
        drop(held);
        step(&app, cx);
        assert_eq!(doing(&app, cx), "idle");
        assert_eq!(plugins_folder(&path), Vec::<String>::new());
    }
}
