//! BareDeck's state and its window: the deck as the hardware shows it, a
//! panel that explains and edits the selected key, and Save; and the
//! Settings screen, which edits the rest of deck.toml (ADR 0005). The state
//! lives in the app, not the window, so closing the window keeps unsaved
//! edits (ADR 0004 decision 5).

use std::{
    cell::Cell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    config::{Config, ConfigFile, FileState, KEYS, Key, Reading, loopback_origin},
    deck::{self, Command},
    plugin::{
        self, Condition,
        cost::{self, Usage},
    },
    render::{PREVIEW_SCALE, Phase, Renderer},
    service::{self, LoginItem, StartAtLogin},
    state::{Face, PluginNote},
    t3,
};
use anyhow::Result;
use gpui::{
    AnyElement, AppContext, Bounds, ClickEvent, Context, ElementId, Entity, Focusable, FontWeight,
    Hsla, Image, ImageFormat, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, Pixels, Render, RenderImage, SharedString, Styled, Task, Window, WindowHandle,
    canvas, div, img, prelude::*, px, relative, rgb, rgba,
};

use super::{
    deck::{self as deck_file, DeckFile, Edits, SaveError, Switch, Turn, same_key, writable},
    input::{self, TextInput},
    keys,
    status::{self, Facts, File, Status},
    tray,
};

// A plugin key's settings as its plugin's `baredeck.json` describes them. A
// child of this module, so it shares the panel's state and drawing.
mod fields;
// Installing and updating plugins from GitHub, in the Settings screen's
// Plugins section.
mod install;

const KEY: f32 = 108.;
const GAP: f32 = 14.;

const BACKGROUND: u32 = 0x0b0d12;
const PANEL: u32 = 0x12151c;
pub(super) const FRAME: u32 = 0x1a1d24;
pub(super) const EDGE: u32 = 0x2a2f3a;
pub(super) const TEXT: u32 = 0xeef1f6;
pub(super) const MUTED: u32 = 0x8d97a8;
pub(super) const ACCENT: u32 = 0x82b2ff;
const AMBER: u32 = 0xffc260;
const RED: u32 = 0xff8189;

/// How long Quit waits for the deck to turn the Stream Deck off.
const QUIT_LIMIT: Duration = Duration::from_secs(3);

/// How long a read of deck.toml may take before the window and the log say
/// BareDeck is waiting for it.
const WAIT_NOTICE: Duration = Duration::from_secs(3);

/// How often the window reads each running plugin's cost while it is open.
const COST_INTERVAL: Duration = Duration::from_secs(2);

const CHANGED_ON_DISK: &str = "deck.toml was changed outside BareDeck. Reload it to see those changes; your unsaved changes here are then discarded.";

#[cfg(target_os = "macos")]
const SHOW_ICON: &str = "Show the icon in the menu bar";
#[cfg(not(target_os = "macos"))]
const SHOW_ICON: &str = "Show the icon in the tray";

/// T3 Code's usual address, which a custom address starts from when none was
/// found.
const USUAL_ORIGIN: &str = "http://127.0.0.1:3773";

pub struct AppView {
    path: PathBuf,
    /// This program, as the login item starts it.
    program: PathBuf,
    screen: Screen,
    /// Which of the deck's screens the window shows.
    page: Page,
    /// The custom address field on the Settings screen.
    origin_field: Entity<TextInput>,
    /// The repository to install a plugin from, on the Settings screen.
    install_field: Entity<TextInput>,
    /// What installing or updating a plugin from GitHub is doing.
    install: install::Install,
    renderer: Renderer,
    images: [Option<(Face, Arc<RenderImage>)>; KEYS],
    /// The window while it is open.
    pub window: Option<WindowHandle<AppView>>,
    /// The deck, on its own thread, once a deck file has loaded.
    deck: Option<deck::Running>,
    /// What the deck reports, followed by `_following`.
    state: deck::State,
    _following: Option<Task<()>>,
    /// What each running plugin costs, by process ID, as last read.
    costs: HashMap<u32, Cost>,
    /// Reads `costs` every `COST_INTERVAL`, only while the window is open
    /// and a plugin runs (ADR 0006 decision 11).
    measuring: Option<Task<()>>,
    /// The installed plugins, or why they can't be listed, read for the key
    /// panel's plugin list and the Settings screen's updates; `None` until
    /// then, and again once the window closes (ADR 0006 decision 1).
    installed: Option<Result<Vec<plugin::Installed>, String>>,
    /// Reads `installed` in the background, each time the plugin list is
    /// shown afresh while the window is open.
    listing: Option<Task<()>>,
    /// Plugin was picked for the selected key, which is not a plugin key
    /// yet: the panel lists the plugins' actions to choose from.
    picking_plugin: bool,
    /// The text fields of the selected plugin key's settings, as its
    /// plugin's `baredeck.json` describes them; made afresh from the edits
    /// each time the panel shows another key or the edits are replaced.
    field_inputs: Vec<fields::FieldInput>,
    /// Why there is no deck, when it stopped or could not start.
    deck_error: Option<String>,
    /// The error that stops this deck's token reaching T3 Code, if any; the
    /// status module words it.
    token_problem: Option<String>,
    /// How long the `deck.toml` thread's read has been outstanding; `None`
    /// when the thread could not start.
    reading: Option<Reading>,
    /// Whether that read has taken longer than `WAIT_NOTICE`.
    waiting: bool,
    /// deck.toml as last read, when it is not shown yet because that would
    /// discard unsaved changes here.
    pending: Option<FileState<Loaded>>,
    /// Whether the default deck is being written, because there was none.
    writing: bool,
    /// The switches of the deck file last loaded.
    settings: Option<Settings>,
    login: Login,
    tray: Option<tray::Tray>,
    /// Why the icon could not be shown. It is tried again when its switch is
    /// flipped.
    tray_error: Option<String>,
    slider: Rc<Cell<Bounds<Pixels>>>,
    effects: Effects,
}

/// What the app does outside itself: start the deck, which opens the Stream
/// Deck and connects to T3 Code, make the login item match
/// `start_at_login`, list the plugins installed in `plugins`, and fetch
/// plugin releases from GitHub. Tests give their own, as none of these can
/// run there.
pub struct Effects {
    start_deck: Box<dyn Fn(Config) -> Result<deck::Running>>,
    /// Runs in the background, so it is shared with that task.
    apply_login: Arc<ApplyLogin>,
    /// The plugins folder, the one the deck uses, or why it is unknown.
    plugins: Result<PathBuf, String>,
    /// Used only on an install's own thread, so it is shared with it.
    fetch: Arc<dyn plugin::install::Fetch>,
}

/// `service::apply`: the program, the deck file and `start_at_login`.
type ApplyLogin = dyn Fn(&Path, &Path, StartAtLogin) -> Result<LoginItem> + Send + Sync;

impl Effects {
    pub fn real() -> Self {
        Self {
            start_deck: Box::new(deck::Running::start),
            apply_login: Arc::new(service::apply),
            plugins: plugin::directory().map_err(|error| format!("{error:#}")),
            fetch: Arc::new(plugin::install::GitHub::for_app()),
        }
    }
}

/// A running plugin's process as last read.
struct Cost {
    usage: Usage,
    /// When it was read.
    at: Instant,
    /// Its CPU use since the reading before, as a percentage of one core;
    /// `None` after the first.
    cpu: Option<f64>,
}

/// What the `deck.toml` thread makes of the file each time it changes.
struct Loaded {
    file: DeckFile,
    /// The error that stops this deck's token reaching T3 Code, if any; the
    /// status module words it.
    token_problem: Option<String>,
}

impl Loaded {
    /// Runs on the `deck.toml` thread: reads the deck and its token file.
    fn load(path: &Path) -> Result<Self> {
        let file = DeckFile::load(path)?;
        Ok(Self {
            token_problem: token_problem(&file.config),
            file,
        })
    }
}

#[derive(Clone, Copy)]
struct Settings {
    start_at_login: bool,
    show_menu_bar_icon: bool,
}

impl Settings {
    fn of(config: &Config) -> Self {
        Self {
            start_at_login: config.start_at_login,
            show_menu_bar_icon: config.show_menu_bar_icon,
        }
    }
}

/// The login item, made to match `start_at_login` in the background.
#[derive(Default)]
struct Login {
    item: Option<LoginItem>,
    busy: bool,
    /// Asked for again while busy: the file changed meanwhile.
    again: bool,
    error: Option<String>,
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
    file: DeckFile,
    edits: Edits,
    writable: bool,
    selected: Option<usize>,
    notice: Option<(String, u32)>,
    /// deck.toml changed outside this window; Save is refused until it is reloaded.
    conflict: bool,
}

impl AppView {
    pub fn new(path: PathBuf, program: PathBuf, effects: Effects, cx: &mut Context<Self>) -> Self {
        // The font is embedded in the binary; it fails to load only if the
        // build itself is broken.
        #[expect(clippy::expect_used, reason = "the key font is embedded in the binary")]
        let renderer = Renderer::new().expect("load the embedded key font");
        let origin_field = cx.new(|cx| TextInput::new(USUAL_ORIGIN, cx));
        cx.subscribe(&origin_field, |app, field, _: &input::Changed, cx| {
            let typed = field.read(cx).text().to_owned();
            app.origin_typed(typed, cx);
        })
        .detach();
        let install_field = cx.new(|cx| TextInput::new("github.com/<owner>/<repo>", cx));
        let mut app = Self {
            page: Page::Deck,
            origin_field,
            install_field,
            install: install::Install::Idle,
            reading: None,
            waiting: false,
            pending: None,
            writing: false,
            screen: Screen::Reading,
            renderer,
            images: Default::default(),
            window: None,
            deck: None,
            state: deck::State::default(),
            _following: None,
            costs: HashMap::new(),
            measuring: None,
            installed: None,
            listing: None,
            picking_plugin: false,
            field_inputs: Vec::new(),
            deck_error: None,
            token_problem: None,
            settings: None,
            login: Login::default(),
            tray: None,
            tray_error: None,
            slider: Rc::new(Cell::new(Bounds::default())),
            effects,
            program,
            path,
        };
        // Every read of deck.toml and its token file happens on the
        // `deck.toml` thread: a read can block indefinitely, and the icon,
        // the window and Quit must keep working meanwhile (ADR 0004).
        match ConfigFile::watch(app.path.clone(), writable, Loaded::load) {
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
                app.show_icon();
            }
        }
        // Otherwise the icon comes with the first read, as the file says, or
        // once that read has been waited on (`tick`): one turned off in the
        // file isn't flashed at every launch.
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
        self.refresh_images(Some(window), cx);
        self.measure(cx);
        self.list_plugins(cx);
    }

    /// The window closed; the deck, the icon and unsaved edits stay.
    pub fn detach(&mut self, cx: &mut Context<Self>) {
        self.window = None;
        self.refresh_images(None, cx);
        self.measure(cx);
        self.installed = None;
        self.listing = None;
        self.forget_install();
        self.show_fields(cx);
    }

    /// Whether the key panel shows the plugin list: the selected key is a
    /// plugin key, or Plugin was picked for it.
    fn shows_plugins(&self) -> bool {
        let Screen::Deck(deck) = &self.screen else {
            return false;
        };
        deck.selected.is_some_and(|index| {
            self.picking_plugin || matches!(deck.edits.keys[index], Key::Plugin { .. })
        })
    }

    /// Whether the open window lists the installed plugins: the key panel's
    /// list, or the Settings screen's, which offers to update them.
    fn lists_plugins(&self) -> bool {
        self.window.is_some() && (self.page == Page::Settings || self.shows_plugins())
    }

    /// Reads every installed plugin's manifest again, in the background, for
    /// the plugin lists, when the window is open and shows one; the lists
    /// keep what they showed until then. The deck looks its keys' plugins up
    /// again too, so a plugin copied in by hand works on its keys once it is
    /// listed here.
    fn list_plugins(&mut self, cx: &mut Context<Self>) {
        if !self.lists_plugins() {
            return;
        }
        let directory = self.effects.plugins.clone();
        self.listing = Some(cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    plugin::bundled::ready();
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
                app.show_fields(cx);
                cx.notify();
            });
        }));
        self.find_plugins_again();
    }

    /// Has the deck look its keys' plugins up again, as it does when given
    /// a config.
    fn find_plugins_again(&self) {
        if let (Some(running), Some(config)) = (&self.deck, self.edited_config()) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a deck that stopped already says so in the status line"
            )]
            let _ = running.commands.send(Command::Use(Box::new(config)));
        }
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

    /// Plugin, in the selected key's type picker: lists the plugins' actions,
    /// one of which makes the key a plugin key.
    fn pick_plugin(&mut self, cx: &mut Context<Self>) {
        self.picking_plugin = true;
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

    /// The process IDs of the plugins whose programs run, connected or not.
    fn running(&self) -> Vec<u32> {
        self.state
            .in_use
            .iter()
            .filter_map(|plugin| match plugin.condition {
                Condition::Starting { pid } | Condition::Running { pid } => pid,
                _ => None,
            })
            .collect()
    }

    /// Reads each running plugin's cost every `COST_INTERVAL` while the
    /// window is open and a plugin runs; otherwise there is no task or timer
    /// and nothing is read.
    fn measure(&mut self, cx: &mut Context<Self>) {
        let running = self.running();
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
                let Ok(running) = this.update(cx, |app, _| app.running()) else {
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
        let running = self.running();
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

    /// Quit: turns the Stream Deck off and takes the icon away.
    pub fn quit(&mut self) {
        if let Some(running) = self.deck.take() {
            running.stop(QUIT_LIMIT);
        }
        self.tray = None;
    }

    /// deck.toml changed, as the `deck.toml` thread read it: shown at once,
    /// unless that would discard unsaved changes here.
    fn file_changed(&mut self, state: FileState<Loaded>, cx: &mut Context<Self>) {
        if !self.keeps_screen() {
            self.pending = None;
            self.use_state(state, cx);
            return;
        }
        // The switches and writability still follow the file.
        if let FileState::Loaded { file, writable } = &state {
            self.settings = Some(Settings::of(&file.file.config));
            self.show_icon();
            self.apply_login(cx);
            if let Screen::Deck(deck) = &mut self.screen
                && deck.writable != *writable
            {
                deck.writable = *writable;
                cx.notify();
            }
        }
        self.pending = Some(state);
    }

    /// Whether a change to deck.toml waits to be shown: it would discard
    /// unsaved changes here.
    fn keeps_screen(&self) -> bool {
        match &self.screen {
            Screen::Deck(deck) => !deck.edits.same(&deck.file.saved),
            Screen::Reading | Screen::Broken(_) => false,
        }
    }

    /// Shows deck.toml as last read, once nothing here keeps it waiting.
    fn show_pending(&mut self, cx: &mut Context<Self>) {
        if !self.keeps_screen()
            && let Some(state) = self.pending.take()
        {
            self.use_state(state, cx);
        }
    }

    /// Shows deck.toml as read. When there is none, writes the default deck,
    /// which is shown once the `deck.toml` thread reads it.
    fn use_state(&mut self, state: FileState<Loaded>, cx: &mut Context<Self>) {
        let (selected, notice) = match (&self.screen, &state) {
            (Screen::Deck(deck), FileState::Loaded { file, .. }) => (
                deck.selected,
                // BareDeck's own save shows the same deck, and keeps saying so.
                deck.notice
                    .clone()
                    .filter(|_| shows_same(&deck.file, &file.file)),
            ),
            _ => (None, None),
        };
        self.token_problem = None;
        self.screen = match state {
            FileState::Missing => {
                self.write_default_deck(cx);
                Screen::Reading
            }
            FileState::Unreadable(reason) => Screen::Broken(reason),
            FileState::Loaded {
                file:
                    Loaded {
                        file,
                        token_problem,
                    },
                writable,
            } => {
                self.settings = Some(Settings::of(&file.config));
                self.token_problem = token_problem;
                Screen::Deck(Box::new(DeckScreen {
                    edits: file.saved.clone(),
                    writable,
                    file,
                    selected,
                    notice,
                    conflict: false,
                }))
            }
        };
        self.show_origin(cx);
        self.show_fields(cx);
        self.use_edits(cx);
        // The selected key may have become a plugin key in the file.
        if self.installed.is_none() && self.listing.is_none() {
            self.list_plugins(cx);
        }
        self.show_icon();
        if matches!(self.screen, Screen::Deck(_)) {
            self.apply_login(cx);
        }
        self.refresh_images(None, cx);
        cx.notify();
    }

    /// Shows the deck file and its unsaved edits on the Stream Deck, starting
    /// the deck the first time. A deck file that can't be read leaves the
    /// deck showing the last one that could.
    fn use_edits(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.edited_config() else {
            self.show_status();
            return;
        };
        if let Some(running) = &self.deck
            && running
                .commands
                .send(Command::Use(Box::new(config.clone())))
                .is_ok()
        {
            return;
        }
        match (self.effects.start_deck)(config) {
            Ok(running) => {
                self.follow(&running, cx);
                self.deck = Some(running);
                self.deck_error = None;
            }
            Err(error) => self.deck_error = Some(format!("{error:#}")),
        }
        self.show_status();
    }

    /// The deck file with its unsaved edits, as the deck shows it.
    fn edited_config(&self) -> Option<Config> {
        let Screen::Deck(screen) = &self.screen else {
            return None;
        };
        // The address takes effect once saved: an address being typed, such
        // as :80 on the way to :8080, would otherwise get the token. So do a
        // plugin's settings for all its keys, which name its server and its
        // key: https://192.168.1 on the way to https://192.168.1.1 is another
        // server, which the plugin would send its key to.
        let origin = screen.file.config.origin.clone();
        Some(Config {
            keys: screen.edits.keys.clone(),
            brightness: screen.edits.brightness,
            origin,
            ..screen.file.config.clone()
        })
    }

    /// Follows the deck's state until its thread ends.
    fn follow(&mut self, running: &deck::Running, cx: &mut Context<Self>) {
        let mut state = running.state.clone();
        // From the start, whether the deck connects to T3 Code at all.
        self.state.t3 = state.borrow().t3;
        self._following = Some(cx.spawn(async move |this, cx| {
            while state.changed().await.is_ok() {
                let now = state.borrow_and_update().clone();
                if this.update(cx, |app, cx| app.show(now, cx)).is_err() {
                    return;
                }
            }
            // Ended without Quit; the log says why.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only once the view is gone, leaving nothing to update"
            )]
            let _ = this.update(cx, |app, cx| {
                app.deck = None;
                app.state = deck::State::default();
                app.deck_error = Some("the deck stopped; BareDeck's log says why".into());
                app.measure(cx);
                app.refresh_images(None, cx);
                app.show_status();
                cx.notify();
            });
        }));
    }

    fn show(&mut self, state: deck::State, cx: &mut Context<Self>) {
        let before = (self.status(), self.state.link.clone());
        let plugins_changed = state.in_use != self.state.in_use;
        self.state = state;
        // Redraw only when a face, a status sentence, the address or the
        // plugin list changed.
        if self.refresh_images(None, cx)
            || (self.status(), self.state.link.clone()) != before
            || plugins_changed
        {
            cx.notify();
        }
        if plugins_changed {
            self.measure(cx);
        }
        self.show_status();
    }

    /// The icon's menu says what the deck is doing.
    fn show_status(&self) {
        if let Some(tray) = &self.tray {
            tray.set_status(&self.status().short);
        }
    }

    /// Everything BareDeck says about itself, from the facts as they are now.
    fn status(&self) -> Status {
        status::describe(&Facts {
            path: &self.path,
            file: match &self.screen {
                Screen::Reading => File::Reading,
                Screen::Broken(_) => File::Broken,
                Screen::Deck(screen) => File::Loaded {
                    custom: screen.file.config.origin.is_some(),
                },
            },
            waiting: self.waiting,
            deck_running: self.deck.is_some(),
            deck_error: self.deck_error.as_deref(),
            device: self.state.device,
            t3: self.state.t3,
            connected: self.state.view.is_some(),
            link: &self.state.link,
            token_problem: self.token_problem.as_deref(),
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
            if waiting {
                eprintln!("{}", self.status().waiting);
                // Quit stays at hand while the read is stuck.
                self.show_icon();
            }
            self.show_status();
            cx.notify();
        }
        self.show_pending(cx);
    }

    /// Shows or hides the icon as the deck file says; shown until a deck file
    /// says otherwise, so a new BareDeck can be found.
    fn show_icon(&mut self) {
        if !self
            .settings
            .is_none_or(|settings| settings.show_menu_bar_icon)
        {
            self.tray = None;
        } else if self.tray.is_none() && self.tray_error.is_none() {
            match tray::Tray::new(&self.status().short) {
                Ok(tray) => self.tray = Some(tray),
                Err(error) => {
                    eprintln!("Could not show the BareDeck icon: {error:#}");
                    self.tray_error = Some(format!("{error:#}"));
                }
            }
        }
    }

    /// Makes the login item match the deck file's `start_at_login`, in the
    /// background.
    fn apply_login(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.settings else {
            return;
        };
        if self.login.busy {
            self.login.again = true;
            return;
        }
        self.login.busy = true;
        self.login.again = false;
        let wanted = if settings.start_at_login {
            StartAtLogin::On
        } else {
            StartAtLogin::Off
        };
        let program = self.program.clone();
        let path = self.path.clone();
        let apply = Arc::clone(&self.effects.apply_login);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { apply(&program, &path, wanted) })
                .await;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only once the view is gone, leaving nothing to update"
            )]
            let _ = this.update(cx, |app, cx| {
                app.login.busy = false;
                match result {
                    Ok(item) => {
                        app.login.item = Some(item);
                        app.login.error = None;
                    }
                    Err(error) => app.login.error = Some(format!("{error:#}")),
                }
                if app.login.again {
                    app.apply_login(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn keys(&self) -> Option<[Key; KEYS]> {
        match &self.screen {
            Screen::Deck(deck) => Some(deck.edits.keys.clone()),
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
            let face = Face::for_key(index, &key, self.state.view.as_ref())
                .with_plugin(self.state.plugins[index].as_ref());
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

    /// An edit, shown on the Stream Deck at once and written by Save.
    fn edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Edits),
    ) {
        let Some(deck) = self.deck().filter(|deck| deck.writable) else {
            return;
        };
        change(&mut deck.edits);
        deck.notice = None;
        // The key may have become another action's, with other fields.
        self.show_fields(cx);
        self.use_edits(cx);
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    /// A switch, written to deck.toml and applied as soon as it is flipped.
    fn flip(&mut self, switch: Switch, cx: &mut Context<Self>) {
        let other = matches!(self.login.item, Some(LoginItem::Other(_)));
        let Screen::Deck(deck) = &mut self.screen else {
            return;
        };
        if !deck.writable || (other && matches!(switch, Switch::StartAtLogin)) {
            return;
        }
        let is_on = match switch {
            Switch::StartAtLogin => deck.file.config.start_at_login,
            Switch::ShowMenuBarIcon => deck.file.config.show_menu_bar_icon,
        };
        let turn = if is_on { Turn::Off } else { Turn::On };
        match deck.file.set(switch, turn) {
            Ok(()) => {
                self.settings = Some(Settings::of(&deck.file.config));
                // As after Save: the file is what this window wrote.
                self.pending = None;
                match switch {
                    Switch::StartAtLogin => self.apply_login(cx),
                    Switch::ShowMenuBarIcon => {
                        self.tray_error = None;
                        self.show_icon();
                    }
                }
            }
            Err(SaveError::ChangedOnDisk) => {
                deck.conflict = true;
                deck.notice = Some((CHANGED_ON_DISK.into(), AMBER));
            }
            Err(SaveError::Failed(error)) => {
                deck.notice = Some((format!("Could not change deck.toml: {error:#}"), RED));
            }
        }
        cx.notify();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(deck) = self.deck() {
            deck.selected = (deck.selected != Some(index)).then_some(index);
            self.picking_plugin = false;
            self.show_fields(cx);
            self.list_plugins(cx);
            cx.notify();
        }
    }

    fn set_brightness_at(&mut self, x: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = self.slider.get();
        if bounds.size.width <= px(0.) {
            return;
        }
        let fraction = ((x - bounds.origin.x) / bounds.size.width).clamp(0., 1.);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the fraction is clamped to 0..=1, so this rounds into 0..=100"
        )]
        let brightness = (fraction * 100.).round() as u8;
        if self
            .deck()
            .is_some_and(|deck| deck.edits.brightness != brightness)
        {
            self.edit(window, cx, |edits| edits.brightness = brightness);
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(deck) = self.deck().filter(|deck| deck.writable) else {
            return;
        };
        if deck.edits.same(&deck.file.saved) {
            return;
        }
        if let Some(Err(error)) = deck.edits.origin.as_deref().map(loopback_origin) {
            deck.notice = Some((
                format!("T3 Code's address can't be saved: {error:#}. Fix it in Settings."),
                RED,
            ));
            cx.notify();
            return;
        }
        let saved = deck.file.save(&deck.edits);
        let applied = saved.is_ok();
        match saved {
            Err(SaveError::ChangedOnDisk) => {
                deck.conflict = true;
                deck.notice = Some((CHANGED_ON_DISK.into(), AMBER));
            }
            Err(SaveError::Failed(error)) => {
                deck.notice = Some((format!("Could not save: {error:#}"), RED));
            }
            Ok(()) => {
                deck.edits = deck.file.saved.clone();
                deck.conflict = false;
                deck.notice = Some(("Saved.".into(), MUTED));
                // The file is now what this window wrote, newer than any
                // read that waited.
                self.pending = None;
            }
        }
        if applied {
            self.show_fields(cx);
            // A saved address takes effect now, not only when the deck.toml
            // thread next reads the file.
            self.use_edits(cx);
        }
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    /// Reload from file: discards the unsaved changes and shows deck.toml as
    /// the `deck.toml` thread last read it, or as it next reads it.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(deck) = self.deck() else {
            return;
        };
        deck.edits = deck.file.saved.clone();
        deck.notice = None;
        self.show_origin(cx);
        self.show_fields(cx);
        self.use_edits(cx);
        self.show_pending(cx);
        self.refresh_images(Some(window), cx);
        cx.notify();
    }

    /// Puts the address in the edits in the address field.
    fn show_origin(&mut self, cx: &mut Context<Self>) {
        let Screen::Deck(deck) = &self.screen else {
            return;
        };
        let origin = deck.edits.origin.clone().unwrap_or_default();
        self.origin_field
            .update(cx, |field, cx| field.set_text(origin, cx));
    }

    /// Automatic or Custom, for T3 Code's address: an edit like any other,
    /// which Save writes and the deck then connects with. Custom starts
    /// from what the field held, or else the address found.
    fn choose_address(
        &mut self,
        choice: AddressChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let custom = choice == AddressChoice::Custom;
        let typed = self.origin_field.read(cx).text().to_owned();
        let found = self
            .state
            .link
            .address
            .as_ref()
            .filter(|address| address.automatic)
            .map(|address| address.origin.clone());
        let Some(deck) = self.deck().filter(|deck| deck.writable) else {
            return;
        };
        if deck.edits.origin.is_some() == custom {
            return;
        }
        deck.edits.origin = custom.then(|| {
            if typed.is_empty() {
                found.unwrap_or_else(|| USUAL_ORIGIN.into())
            } else {
                typed
            }
        });
        deck.notice = None;
        if let Some(origin) = deck.edits.origin.clone() {
            self.origin_field
                .update(cx, |field, cx| field.set_text(origin, cx));
            window.focus(&self.origin_field.focus_handle(cx));
        }
        self.use_edits(cx);
        cx.notify();
    }

    /// The custom address changed in its field: an edit that Save writes, and
    /// the deck connects to once it is saved.
    fn origin_typed(&mut self, typed: String, cx: &mut Context<Self>) {
        let Some(deck) = self
            .deck()
            .filter(|deck| deck.writable && deck.edits.origin.is_some())
        else {
            return;
        };
        if deck.edits.origin.as_deref() == Some(typed.as_str()) {
            return;
        }
        deck.edits.origin = Some(typed);
        deck.notice = None;
        cx.notify();
    }

    /// Reconnect: the deck connects to T3 Code again now, with the token file
    /// as it is, rather than when its next retry is due. The status line says
    /// how that goes.
    fn reconnect(&mut self) {
        if let Some(running) = &self.deck {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a deck that stopped already says so in the status line"
            )]
            let _ = running.commands.send(Command::Reconnect);
        }
    }

    /// Restart: the deck stops plugin `uuid` and starts it again now, rather
    /// than after its pause. The plugin list says how that goes.
    fn restart(&mut self, uuid: String) {
        if let Some(running) = &self.deck {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a deck that stopped already says so in the status line"
            )]
            let _ = running.commands.send(Command::Restart(uuid));
        }
    }

    /// Writes the default deck, starting at login, off the main thread: a
    /// write can block as long as a read (ADR 0004). The deck's T3 Code
    /// connection issues the token it names.
    fn write_default_deck(&mut self, cx: &mut Context<Self>) {
        if self.writing {
            return;
        }
        self.writing = true;
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    deck_file::write_default_config(&path, StartAtLogin::On)
                })
                .await;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only once the view is gone, leaving nothing to update"
            )]
            let _ = this.update(cx, |app, cx| {
                app.writing = false;
                if let Err(error) = result
                    && matches!(app.screen, Screen::Reading)
                {
                    app.screen =
                        Screen::Broken(format!("Could not write a new deck.toml: {error:#}"));
                    app.show_status();
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// Whether two reads of deck.toml show the same deck and switches.
fn shows_same(a: &DeckFile, b: &DeckFile) -> bool {
    a.saved.same(&b.saved)
        && a.config.start_at_login == b.config.start_at_login
        && a.config.show_menu_bar_icon == b.config.show_menu_bar_icon
}

/// Why this deck's token file can't be used. A missing token is no problem:
/// the deck's T3 Code connection issues it.
fn token_problem(config: &Config) -> Option<String> {
    let error = t3::read_token_file(&config.token_file).err()?;
    (!t3::token::missing(&error, &config.token_file)).then(|| format!("{error:#}"))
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

/// A running plugin's memory in MB, as `footprint` counts them (1,048,576
/// bytes), and its CPU use as a percentage of one core, each a dash until it
/// has been read.
fn cost_text(cost: Option<&Cost>) -> String {
    const MB: f64 = 1024. * 1024.;
    let memory = cost.map_or_else(
        || "—".to_owned(),
        |cost| format!("{:.1} MB", cost.usage.memory as f64 / MB),
    );
    let cpu = cost
        .and_then(|cost| cost.cpu)
        .map_or_else(|| "—".to_owned(), |cpu| format!("{cpu:.1}%"));
    format!("Memory {memory} · CPU {cpu}")
}

/// T3 Code's address: found automatically, or the one typed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddressChoice {
    Automatic,
    Custom,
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
        .when(primary, |this| {
            this.bg(rgb(ACCENT))
                .text_color(rgb(BACKGROUND))
                .hover(|style| style.opacity(0.9))
        })
        .when(!primary, |this| {
            this.bg(rgb(FRAME))
                .border_1()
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

/// One part of the Settings screen: its name, and a panel holding `body`.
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
        // Settings and the way back, for a deck that loaded.
        let page = matches!(self.screen, Screen::Deck(_)).then(|| match self.page {
            Page::Deck => title_button("settings", "Settings").on_click(cx.listener(
                |app, _: &ClickEvent, _, cx| {
                    app.page = Page::Settings;
                    app.list_plugins(cx);
                    cx.notify();
                },
            )),
            Page::Settings => title_button("back", "Back to the deck").on_click(cx.listener(
                |app, _: &ClickEvent, _, cx| {
                    app.page = Page::Deck;
                    cx.notify();
                },
            )),
        });
        div()
            .size_full()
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
                            // Quit turns the deck off; closing the window
                            // doesn't.
                            .child(
                                title_button("quit", "Quit BareDeck")
                                    .on_click(|_: &ClickEvent, _, cx| cx.quit()),
                            ),
                    ),
            )
            .child(div().flex_1().flex().flex_col().min_h(px(0.)).child(body))
    }
}

impl AppView {
    /// Says that the deck file can't be changed from here, when it can't.
    fn banner(&self, deck: &DeckScreen, then: &str) -> Option<gpui::Div> {
        (!deck.writable).then(|| {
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

    /// Save, Reload from file, and what there is to say about them.
    fn render_actions(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let unsaved = !deck.edits.same(&deck.file.saved);
        let message = match &deck.notice {
            Some((message, color)) => text(13., *color).child(message.clone()),
            None if unsaved => {
                text(13., MUTED).child("Unsaved changes. Save writes them to deck.toml.")
            }
            None => text(13., MUTED).child(format!("{}", self.path.display())),
        };
        let save = if unsaved {
            Emphasis::Primary
        } else {
            Emphasis::Secondary
        };
        div()
            .w(px(5. * KEY + 4. * GAP + 52.))
            .flex()
            .items_center()
            .gap(px(12.))
            .when(deck.writable, |this| {
                this.child(
                    button("save", "Save", save).on_click(
                        cx.listener(|app, _: &ClickEvent, window, cx| app.save(window, cx)),
                    ),
                )
            })
            .when(deck.conflict, |this| {
                this.child(
                    button("reload", "Reload from file", Emphasis::Secondary).on_click(
                        cx.listener(|app, _: &ClickEvent, window, cx| app.reload(window, cx)),
                    ),
                )
            })
            .child(div().flex_1().min_w(px(0.)).child(message))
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
                    .bg(rgb(if well { 0x7ee4ca } else { AMBER })),
            )
            .child(text(12., MUTED).child(status))
    }

    fn render_deck(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = div().flex().flex_col().gap(px(GAP));
        for row in 0..3 {
            let mut line = div().flex().gap(px(GAP));
            for column in 0..5 {
                let index = row * 5 + column;
                let selected = deck.selected == Some(index);
                let image = self.images[index].as_ref().map(|(_, image)| image.clone());
                line = line.child(
                    div()
                        .id(("key", index))
                        .debug_selector(move || format!("key {}", index + 1))
                        .p(px(3.))
                        .rounded(px(17.))
                        .border_2()
                        .border_color(if selected {
                            rgb(ACCENT).into()
                        } else {
                            Hsla::transparent_black()
                        })
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(0x252a34)))
                        .on_click(
                            cx.listener(move |app, _: &ClickEvent, _, cx| app.select(index, cx)),
                        )
                        .child(
                            div()
                                .size(px(KEY))
                                .rounded(px(12.))
                                .overflow_hidden()
                                .bg(rgb(0x000000))
                                .children(
                                    image.map(|image| img(image).size(px(KEY)).rounded(px(12.))),
                                ),
                        ),
                );
            }
            rows = rows.child(line);
        }

        let frame = div()
            .p(px(26.))
            .rounded(px(30.))
            .bg(rgb(FRAME))
            .border_1()
            .border_color(rgb(EDGE))
            .shadow_lg()
            .child(rows);

        let main = div()
            .flex_1()
            .min_w(px(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(22.))
            .p(px(24.))
            .child(frame)
            .child(self.render_actions(deck, cx));

        div()
            .flex_1()
            .flex()
            .flex_col()
            .children(self.banner(deck, " Click any key to see what it does."))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .min_h(px(0.))
                    .child(main)
                    .child(self.render_panel(deck, cx)),
            )
            .child(self.render_status())
    }

    /// The Settings screen: T3 Code, startup, the Stream Deck and plugins.
    /// Each control but the plugins' edits deck.toml (ADR 0005).
    fn render_settings(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = deck.writable;
        let availability = if enabled {
            Availability::Enabled
        } else {
            Availability::Disabled
        };

        // T3 Code.
        let Status {
            t3:
                status::Line {
                    text: t3,
                    ok: connected,
                },
            found,
            device,
            ..
        } = self.status();
        let current = if deck.edits.origin.is_some() {
            AddressChoice::Custom
        } else {
            AddressChoice::Automatic
        };
        let mut choices = div().flex().gap(px(6.));
        for (position, (name, choice)) in [
            ("Automatic", AddressChoice::Automatic),
            ("Custom", AddressChoice::Custom),
        ]
        .into_iter()
        .enumerate()
        {
            let chosen = current == choice;
            let pick = if chosen { Pick::Chosen } else { Pick::Other };
            let mut pill = pill(("address", position), name, pick, availability)
                .debug_selector(|| name.into());
            if enabled && !chosen {
                pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                    app.choose_address(choice, window, cx)
                }));
            }
            choices = choices.child(pill);
        }
        let address: AnyElement = match &deck.edits.origin {
            None => text(13., MUTED).child(found).into_any_element(),
            Some(origin) if enabled => {
                let hint = match loopback_origin(origin) {
                    Ok(_) => text(13., MUTED).child(
                        "A plain http:// address on this computer, such as http://127.0.0.1:3773.",
                    ),
                    Err(error) => {
                        text(13., RED).child(format!("This address can't be used: {error:#}."))
                    }
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w(px(380.))
                    .child(self.origin_field.clone())
                    .child(hint)
                    .into_any_element()
            }
            Some(origin) => text(14., TEXT).child(origin.clone()).into_any_element(),
        };
        // A deck without T3 Code keys has no connection: the section says
        // so, with no dot and nothing to reconnect, and the address stays
        // editable for the T3 Code keys about to be added.
        let uses_t3 = self.deck.is_none() || self.state.t3;
        let can_reconnect = self.deck.is_some() && self.state.t3;
        let t3_section = section(
            "T3 Code",
            div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .when(uses_t3, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .size(px(8.))
                                    .rounded(px(4.))
                                    .bg(rgb(if connected { 0x7ee4ca } else { AMBER })),
                            )
                        })
                        .child(text(14., TEXT).child(t3)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(label("Address"))
                        .child(choices)
                        .child(address),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            button("reconnect", "Reconnect", Emphasis::Secondary)
                                .when(!can_reconnect, |this| this.opacity(0.5))
                                .when(can_reconnect, |this| {
                                    this.on_click(
                                        cx.listener(|app, _: &ClickEvent, _, _| app.reconnect()),
                                    )
                                }),
                        )
                        .when(can_reconnect, |this| {
                            this.child(text(13., MUTED).child("Connects to T3 Code again now."))
                        }),
                ),
        );

        // Startup. Another login item starts BareDeck, so this one stays off
        // and the switch, showing the file's start_at_login, can't be flipped.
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
        let start_at_login = if deck.file.config.start_at_login {
            Turn::On
        } else {
            Turn::Off
        };
        let show_icon = if deck.file.config.show_menu_bar_icon {
            Turn::On
        } else {
            Turn::Off
        };
        let startup = section(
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
                .child(
                    switch("icon", SHOW_ICON, show_icon, availability).when(enabled, |this| {
                        this.on_click(cx.listener(|app, _: &ClickEvent, _, cx| {
                            app.flip(Switch::ShowMenuBarIcon, cx)
                        }))
                    }),
                )
                .children(startup_note),
        );

        // The Stream Deck.
        let brightness = deck.edits.brightness;
        let slider_bounds = self.slider.clone();
        let fraction = f32::from(brightness) / 100.;
        let slider = div()
            .id("brightness")
            .relative()
            .w(px(260.))
            .h(px(20.))
            .when(enabled, |this| {
                this.cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|app, event: &MouseDownEvent, window, cx| {
                            app.set_brightness_at(event.position.x, window, cx)
                        }),
                    )
                    .on_mouse_move(cx.listener(|app, event: &MouseMoveEvent, window, cx| {
                        if event.dragging() {
                            app.set_brightness_at(event.position.x, window, cx)
                        }
                    }))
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
        let stream_deck = section(
            "Stream Deck",
            div()
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(text(14., TEXT).child(device))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(text(14., TEXT).child("Brightness"))
                        .child(slider)
                        .child(text(14., MUTED).w(px(40.)).child(format!("{brightness}%"))),
                ),
        );

        // The plugins the deck uses, and what each running one costs, for a
        // deck with plugin keys; then installing from GitHub.
        let in_use = (!self.state.in_use.is_empty()).then(|| {
            let mut rows = div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .debug_selector(|| "plugins".into());
            for plugin in &self.state.in_use {
                let (doing, color) = match &plugin.condition {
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
                // Restart, for each plugin BareDeck runs, whatever it is doing.
                let restart = (!matches!(plugin.condition, Condition::CannotRun(_))).then(|| {
                    let uuid = plugin.uuid.clone();
                    button(
                        format!("restart {uuid}"),
                        "Restart",
                        Emphasis::Secondary,
                    )
                    .flex_none()
                    .on_click(cx.listener(move |app, _: &ClickEvent, _, _| {
                        app.restart(uuid.clone());
                    }))
                });
                rows = rows.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(text(14., TEXT).flex_none().child(plugin.name.clone()))
                        .child(text(13., color).flex_1().min_w(px(0.)).child(doing))
                        .children(restart),
                );
            }
            rows.child(text(13., MUTED).child(
                "Plugins run as you, with your access. Their memory and CPU are read every 2 s while this window is open.",
            ))
        });
        let plugins = section(
            "Plugins",
            div()
                .flex()
                .flex_col()
                .gap(px(18.))
                .children(in_use)
                .child(self.render_install(cx)),
        );

        div()
            .flex_1()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .children(self.banner(deck, ""))
            .child(
                div()
                    .id("settings")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .items_center()
                    .p(px(24.))
                    .child(
                        div()
                            .w(px(5. * KEY + 4. * GAP + 52.))
                            .flex()
                            .flex_col()
                            .gap(px(22.))
                            .child(t3_section)
                            .child(startup)
                            .child(stream_deck)
                            .child(plugins)
                            .child(self.render_actions(deck, cx)),
                    ),
            )
            .child(self.render_status())
    }

    /// The installed plugins and their actions, for the key at `index`, whose
    /// action is `current` when it is a plugin key. Choosing an action is an
    /// edit like any other, which Save writes.
    fn render_plugin_list(
        &self,
        index: usize,
        current: Option<&str>,
        editing: Availability,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(label("Plugin action"));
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
            return list.child(text(13., MUTED).line_height(relative(1.5)).child(format!(
                "No plugins are installed. A plugin is a .sdPlugin folder; put it in {folder}."
            )));
        }
        let mut position: usize = 0;
        for plugin in installed {
            let runs = plugin.cannot_run.is_none();
            let availability = if editing == Availability::Enabled && runs {
                Availability::Enabled
            } else {
                Availability::Disabled
            };
            let mut actions = div().flex().flex_wrap().gap(px(6.));
            for offered in plugin.actions.iter().filter(|offered| offered.for_keys) {
                let chosen = current == Some(offered.uuid.as_str());
                let pick = if chosen { Pick::Chosen } else { Pick::Other };
                let selector = offered.uuid.clone();
                let mut pill = pill(("action", position), &offered.name, pick, availability)
                    .debug_selector(|| selector);
                position += 1;
                if availability == Availability::Enabled && !chosen {
                    // Another action's settings mean nothing to this one, so
                    // the key starts without any.
                    let key = Key::Plugin {
                        action: offered.uuid.clone(),
                        settings: serde_json::Map::new(),
                    };
                    pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                        app.picking_plugin = false;
                        app.edit(window, cx, |edits| edits.keys[index] = key.clone())
                    }));
                }
                actions = actions.child(pill);
            }
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        text(14., if runs { TEXT } else { MUTED })
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(plugin.name.clone()),
                    )
                    .children(plugin.cannot_run.as_ref().map(|reason| {
                        text(13., RED)
                            .line_height(relative(1.5))
                            .child(format!("Can't run: {reason}."))
                    }))
                    .when(
                        plugin.actions.iter().any(|offered| offered.for_keys),
                        |this| this.child(actions),
                    ),
            );
        }
        list.child(text(13., MUTED).child("Plugins run as you, with your access."))
    }

    fn render_panel(&self, deck: &DeckScreen, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = div()
            .id("panel")
            .w(px(340.))
            .flex_none()
            .bg(rgb(PANEL))
            .border_l_1()
            .border_color(rgb(EDGE))
            .p(px(24.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .overflow_y_scroll();
        let Some(index) = deck.selected else {
            return panel
                .child(text(18., TEXT).font_weight(FontWeight::BOLD).child("Your deck"))
                .child(text(14., MUTED).line_height(relative(1.5)).child(
                    "These are the keys as the Stream Deck shows them right now. Click a key to see what it does and change it.",
                ));
        };
        let key = deck.edits.keys[index].clone();
        let action = match &key {
            Key::Plugin { action, .. } => Some(action.as_str()),
            _ => None,
        };
        let offer = action.map_or(keys::Offer::Unknown, |action| self.offer(index, action));
        let plugin_name = match offer {
            keys::Offer::Found { plugin, .. } => plugin.map(str::to_owned),
            _ => None,
        };
        let about = keys::about(&key, offer);
        let enabled = deck.writable;
        let availability = if enabled {
            Availability::Enabled
        } else {
            Availability::Disabled
        };
        let kind = if self.picking_plugin {
            keys::PLUGIN
        } else {
            keys::kind_of(&key)
        };
        let mut kinds = div().flex().flex_wrap().gap(px(6.));
        for (position, choice) in keys::KINDS.iter().enumerate() {
            let chosen = position == kind;
            let pick = if chosen { Pick::Chosen } else { Pick::Other };
            let name = choice.name;
            let mut pill = pill(("kind", position), name, pick, availability)
                .debug_selector(move || name.into());
            if enabled && position == keys::kind_of(&key) && self.picking_plugin {
                // Back from the plugin list to the key's own type, as it is.
                pill = pill.on_click(cx.listener(|app, _: &ClickEvent, _, cx| {
                    app.picking_plugin = false;
                    cx.notify();
                }));
            } else if enabled && !chosen {
                let key = choice.key.clone();
                pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                    app.picking_plugin = false;
                    app.edit(window, cx, |edits| edits.keys[index] = key.clone())
                }));
            }
            kinds = kinds.child(pill);
        }
        let chosen = kind == keys::PLUGIN;
        let pick = if chosen { Pick::Chosen } else { Pick::Other };
        let mut plugin_pill = pill(("kind", keys::PLUGIN), "Plugin", pick, availability)
            .debug_selector(|| "Plugin".into());
        if enabled && !chosen {
            plugin_pill =
                plugin_pill.on_click(cx.listener(|app, _: &ClickEvent, _, cx| app.pick_plugin(cx)));
        }
        kinds = kinds.child(plugin_pill);
        // A plugin key's settings: fields where its plugin describes them,
        // and otherwise read-only (ADR 0006 decision 6).
        let settings = self.render_key_settings(deck, index, cx);
        let plugins = self
            .shows_plugins()
            .then(|| self.render_plugin_list(index, action, availability, cx));
        let parameter = keys::parameter(&key).map(|(name, choices)| {
            let mut row = div().flex().flex_wrap().gap(px(6.));
            for (position, (choice, value)) in choices.into_iter().enumerate() {
                let chosen = same_key(&value, &key);
                let pick = if chosen { Pick::Chosen } else { Pick::Other };
                let mut pill = pill(("parameter", position), choice, pick, availability);
                if enabled && !chosen {
                    pill = pill.on_click(cx.listener(move |app, _: &ClickEvent, window, cx| {
                        app.edit(window, cx, |edits| edits.keys[index] = value.clone())
                    }));
                }
                row = row.child(pill);
            }
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(label(name))
                .child(row)
        });
        panel
            .child(label(format!(
                "Key {} · row {}, column {}",
                index + 1,
                index / 5 + 1,
                index % 5 + 1
            )))
            .child(
                text(22., TEXT)
                    .font_weight(FontWeight::BOLD)
                    .child(about.name),
            )
            .children(plugin_name.map(|name| text(14., MUTED).child(name)))
            .child(
                text(14., TEXT)
                    .line_height(relative(1.5))
                    .child(about.shows),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(label("When you press it"))
                    .child(
                        text(14., TEXT)
                            .line_height(relative(1.5))
                            .child(about.press),
                    ),
            )
            .children(settings)
            .child(div().h(px(1.)).bg(rgb(EDGE)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(label("Key type"))
                    .child(kinds),
            )
            .children(plugins)
            // The key's own parameter goes while a plugin action is picked in
            // its place.
            .children(parameter.filter(|_| !self.picking_plugin))
            .when(!enabled, |this| {
                this.child(
                    text(13., MUTED)
                        .child("Editing is off because this deck is managed elsewhere."),
                )
            })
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

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::plugin::install::tests::{Entry, archive, good, release_of};

    /// The deck the app starts in a test, which has no thread: what it was
    /// told, and its state sender, kept so the app keeps following it.
    #[derive(Default)]
    struct FakeDeck {
        origins: Vec<Option<String>>,
        /// The plugins' settings for all their keys, in the config the deck
        /// was last started with or told to use.
        plugins: PluginSettings,
        reconnects: usize,
        /// The plugins the deck was told to restart, oldest first.
        restarts: Vec<String>,
        received: Option<mpsc::UnboundedReceiver<Command>>,
        _state: Option<watch::Sender<deck::State>>,
    }

    type PluginSettings =
        std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>;

    impl FakeDeck {
        /// Takes in the commands sent since last time.
        fn receive(&mut self) {
            let Some(received) = &mut self.received else {
                return;
            };
            while let Ok(command) = received.try_recv() {
                match command {
                    Command::Use(config) => {
                        self.origins.push(config.origin);
                        self.plugins = config.plugins;
                    }
                    Command::Reconnect => self.reconnects += 1,
                    Command::Restart(uuid) => self.restarts.push(uuid),
                    Command::Quit => {}
                }
            }
        }

        /// The plugins' settings for all their keys that the deck uses now.
        fn plugins(&mut self) -> PluginSettings {
            self.receive();
            self.plugins.clone()
        }

        /// The origin of every config the deck was started with or told to
        /// use so far, oldest first.
        fn origins(&mut self) -> Vec<Option<String>> {
            self.receive();
            self.origins.clone()
        }

        /// How many times the deck was told to reconnect so far.
        fn reconnects(&mut self) -> usize {
            self.receive();
            self.reconnects
        }

        /// The plugins the deck was told to restart so far, oldest first.
        fn restarts(&mut self) -> Vec<String> {
            self.receive();
            self.restarts.clone()
        }
    }

    /// The default deck, written by BareDeck's own code to deck.toml in a
    /// fresh directory, without the icon, and with `origin` when given.
    fn scratch_deck(name: &str, origin: Option<&str>) -> PathBuf {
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
        if let Some(origin) = origin {
            let mut edits = file.saved.clone();
            edits.origin = Some(origin.into());
            file.save(&edits).expect("save the origin");
        }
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
        open_with(cx, path, Arc::new(Releases::new(Vec::new())))
    }

    /// `open`, with GitHub's releases from `releases`.
    fn open_with<'a>(
        cx: &'a mut TestAppContext,
        path: &Path,
        releases: Arc<Releases>,
    ) -> (
        Entity<AppView>,
        &'a mut VisualTestContext,
        Rc<RefCell<FakeDeck>>,
    ) {
        cx.update(|cx| cx.bind_keys(input::bindings()));
        let fake = Rc::new(RefCell::new(FakeDeck::default()));
        let started = Rc::clone(&fake);
        let logins = Arc::new(Mutex::new(0));
        let asked = Arc::clone(&logins);
        let deck_path = path.to_owned();
        let effects = Effects {
            start_deck: Box::new(move |config| {
                let (running, received, state) = deck::Running::for_test(&config);
                let mut fake = started.borrow_mut();
                fake.origins.push(config.origin);
                fake.plugins = config.plugins;
                fake.received = Some(received);
                fake._state = Some(state);
                Ok(running)
            }),
            // The login item is only ever asked to match this deck's
            // start_at_login, for this program.
            apply_login: Arc::new(move |program: &Path, path: &Path, wanted: StartAtLogin| {
                assert_eq!(
                    (program, path, wanted),
                    (
                        Path::new("baredeck"),
                        deck_path.as_path(),
                        StartAtLogin::Off
                    )
                );
                *asked.lock().expect("count the login item") += 1;
                Ok(LoginItem::Off)
            }),
            // Beside the scratch deck, as the real one is beside the default
            // deck.toml.
            plugins: Ok(path.with_file_name("plugins")),
            fetch: releases,
        };
        let deck_path = path.to_owned();
        let (app, cx) = cx.add_window_view(|_, cx| {
            AppView::new(deck_path, PathBuf::from("baredeck"), effects, cx)
        });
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
        assert!(*logins.lock().expect("count the login item") > 0);
        // The deck turns the icon off, so the test puts none in the menu bar.
        assert!(app.read_with(cx, |app, _| app.tray.is_none() && app.tray_error.is_none()));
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

    fn edited_origin(app: &Entity<AppView>, cx: &mut VisualTestContext) -> Option<String> {
        app.read_with(cx, |app, _| match &app.screen {
            Screen::Deck(deck) => deck.edits.origin.clone(),
            _ => None,
        })
    }

    fn saved_origin(path: &Path) -> Option<String> {
        Config::load(path).expect("load the saved deck").origin
    }

    /// Custom, then the address typed into the field.
    fn type_custom(address: &str, cx: &mut VisualTestContext) {
        click("Custom", cx);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input(address);
    }

    #[gpui::test]
    fn a_custom_address_is_saved_and_only_then_used(cx: &mut TestAppContext) {
        let path = scratch_deck("custom", None);
        let (app, cx, fake) = open(cx, &path);
        assert_eq!(fake.borrow_mut().origins(), [None]);

        type_custom("http://127.0.0.1:4000", cx);
        assert_eq!(
            edited_origin(&app, cx).as_deref(),
            Some("http://127.0.0.1:4000")
        );
        // Not saved, so neither written nor used.
        assert_eq!(saved_origin(&path), None);
        assert!(fake.borrow_mut().origins().iter().all(Option::is_none));

        click("save", cx);
        let custom = Some("http://127.0.0.1:4000".to_owned());
        assert_eq!(saved_origin(&path), custom);
        assert_eq!(fake.borrow_mut().origins().last(), Some(&custom));
    }

    #[gpui::test]
    fn automatic_and_save_remove_the_address(cx: &mut TestAppContext) {
        let custom = Some("http://127.0.0.1:4000".to_owned());
        let path = scratch_deck("automatic", custom.as_deref());
        let (app, cx, fake) = open(cx, &path);
        assert_eq!(fake.borrow_mut().origins(), std::slice::from_ref(&custom));

        click("Automatic", cx);
        assert_eq!(edited_origin(&app, cx), None);
        // The deck keeps the saved address until Save.
        assert!(
            fake.borrow_mut()
                .origins()
                .iter()
                .all(|origin| *origin == custom)
        );

        click("save", cx);
        assert_eq!(saved_origin(&path), None);
        assert_eq!(fake.borrow_mut().origins().last(), Some(&None));
    }

    #[gpui::test]
    fn an_address_off_this_computer_is_not_saved(cx: &mut TestAppContext) {
        let path = scratch_deck("invalid", None);
        let (app, cx, fake) = open(cx, &path);
        let before = fs::read(&path).expect("read the deck");

        type_custom("http://192.168.1.2:3773", cx);
        click("save", cx);
        assert_eq!(fs::read(&path).expect("read the deck"), before);
        let notice = app.read_with(cx, |app, _| match &app.screen {
            Screen::Deck(deck) => deck.notice.clone(),
            _ => None,
        });
        assert!(
            notice.is_some_and(|(_, color)| color == RED),
            "Save did not warn that the address can't be saved"
        );
        assert!(fake.borrow_mut().origins().iter().all(Option::is_none));
    }

    #[gpui::test]
    fn reconnect_tells_the_deck_to_connect_again(cx: &mut TestAppContext) {
        let path = scratch_deck("reconnect", None);
        let (_, cx, fake) = open(cx, &path);
        assert_eq!(fake.borrow_mut().reconnects(), 0);

        click("reconnect", cx);
        assert_eq!(fake.borrow_mut().reconnects(), 1);
    }

    /// Each plugin BareDeck runs has a Restart that names it to the deck,
    /// whatever it is doing; one BareDeck can't run has none.
    #[gpui::test]
    fn restart_tells_the_deck_which_plugin_to_start_again(cx: &mut TestAppContext) {
        let path = scratch_deck("restart", None);
        let (_, cx, fake) = open(cx, &path);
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
        fake.borrow()
            ._state
            .as_ref()
            .expect("the deck was started")
            .send_modify(|state| state.in_use = in_use);
        cx.run_until_parked();
        assert!(cx.debug_bounds("restart com.example.broken").is_none());

        click("restart com.example.paused", cx);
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
    fn a_running_plugins_cost_is_read_only_while_the_window_is_open(cx: &mut TestAppContext) {
        let path = scratch_deck("plugins", None);
        let (app, cx, fake) = open(cx, &path);
        assert!(cx.debug_bounds("plugins").is_none());
        // This test's own process stands in for the plugin's.
        let pid = std::process::id();
        let in_use = vec![crate::plugin::InUse {
            uuid: "com.example.net".into(),
            name: "Example".into(),
            condition: Condition::Running { pid: Some(pid) },
        }];
        fake.borrow()
            ._state
            .as_ref()
            .expect("the deck was started")
            .send_modify(|state| state.in_use = in_use);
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
        assert!(cx.debug_bounds("plugins").is_some());

        app.update(cx, |app, cx| app.detach(cx));
        assert_eq!(measuring(&app, pid, cx), (false, None));
    }

    #[gpui::test]
    fn a_key_made_a_plugin_key_in_the_window_is_saved(cx: &mut TestAppContext) {
        let path = scratch_deck("plugin-key", None);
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
        click("back", cx);
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();

        // Looking at the plugins and going back to the key's own type leaves
        // the key as it was: still the count of threads that need you.
        let needs = Key::Count {
            state: crate::config::Count::Needs,
        };
        click("key 2", cx);
        click("Plugin", cx);
        assert!(cx.debug_bounds("com.example.net.clients").is_some());
        click("Thread count", cx);
        assert!(app.read_with(cx, |app, _| !app.shows_plugins()
            && matches!(
                &app.screen,
                Screen::Deck(deck) if same_key(&deck.edits.keys[1], &needs)
            )));

        click("key 1", cx);
        assert!(!app.read_with(cx, |app, _| app.shows_plugins()));
        click("Plugin", cx);
        click("com.example.net.clients", cx);
        let wanted = Key::Plugin {
            action: "com.example.net.clients".into(),
            settings: serde_json::Map::new(),
        };
        // An edit, not saved yet.
        assert!(app.read_with(cx, |app, _| matches!(
            &app.screen,
            Screen::Deck(deck) if same_key(&deck.edits.keys[0], &wanted)
        )));
        assert!(!same_key(
            &DeckFile::load(&path).expect("load the deck").saved.keys[0],
            &wanted
        ));

        click("save", cx);
        let text = fs::read_to_string(&path).expect("read the deck");
        assert!(
            text.contains(r#"{ type = "plugin", action = "com.example.net.clients" }"#),
            "{text}"
        );
        let saved = DeckFile::load(&path).expect("load the saved deck");
        assert!(
            same_key(&saved.saved.keys[0], &wanted),
            "{:?}",
            saved.saved.keys[0]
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
            let Key::Plugin { settings, .. } = &deck.edits.keys[0] else {
                panic!("key 1 is not a plugin key");
            };
            let shared = deck
                .edits
                .plugins
                .get("com.example.net")
                .cloned()
                .unwrap_or_default();
            (settings.clone(), shared)
        })
    }

    #[gpui::test]
    fn a_plugin_keys_fields_are_edited_in_the_window_and_saved(cx: &mut TestAppContext) {
        let path = scratch_deck("plugin-fields", None);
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
            ] },
        });
        fs::write(folder.join("baredeck.json"), fields.to_string()).expect("write baredeck.json");
        let (app, cx, fake) = open(cx, &path);
        click("back", cx);
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
        click("key 1", cx);
        click("Plugin", cx);
        click("com.example.net.clients", cx);

        // Unset, the default shows as chosen, so clicking it writes
        // nothing; choosing another writes that.
        click("field key.kind=All", cx);
        assert_eq!(edited_settings(&app, cx).0.get("kind"), None);
        click("field key.kind=Wired", cx);
        click("field plugin.console", cx);
        cx.simulate_input("https://10.0.0.1");
        let (own, shared) = edited_settings(&app, cx);
        assert_eq!(own.get("kind"), Some(&serde_json::json!("wired")));
        assert_eq!(
            shared.get("console"),
            Some(&serde_json::json!("https://10.0.0.1"))
        );
        // A plugin-wide edit reaches the deck only once saved: a console
        // address being typed is another server on the way.
        assert_eq!(
            fake.borrow_mut()
                .plugins()
                .get("com.example.net")
                .and_then(|settings| settings.get("console")),
            None
        );

        // A number that can't be used says why and changes nothing.
        click("field plugin.every", cx);
        cx.simulate_input("abc");
        assert!(cx.debug_bounds("error plugin.every").is_some());
        assert_eq!(edited_settings(&app, cx).1.get("every"), None);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("15");
        assert_eq!(
            edited_settings(&app, cx).1.get("every"),
            Some(&serde_json::json!(15))
        );

        click("save", cx);
        let text = fs::read_to_string(&path).expect("read the deck");
        assert!(
            text.contains(
                r#"{ type = "plugin", action = "com.example.net.clients", settings = { kind = "wired" } }"#
            ),
            "{text}"
        );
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
            fake.borrow_mut().plugins()["com.example.net"].get("console"),
            Some(&serde_json::json!("https://10.0.0.1"))
        );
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
        let (app, cx, fake) = open_with(cx, path, Arc::clone(&releases));
        // Tall enough to show the whole Settings screen, which otherwise
        // scrolls, with a release's confirmation in it.
        cx.simulate_resize(gpui::size(px(1200.), px(2400.)));
        cx.update(|window, cx| app.update(cx, |app, cx| app.attach(window, cx)));
        cx.run_until_parked();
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
        let path = scratch_deck("install", None);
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
        let used = fake.borrow_mut().origins().len();

        click("install", cx);
        step(&app, cx);
        let done = doing(&app, cx);
        assert!(
            done.starts_with("done: Installed Network 1.2.0 in "),
            "{done}"
        );
        assert_eq!(plugins_folder(&path), ["com.example.net.sdPlugin"]);
        assert!(folder.join("baredeck-source.json").is_file());
        // The window lists it, to update, and the deck looks its keys'
        // plugins up again, without restarting BareDeck.
        assert!(app.read_with(cx, |app, _| matches!(
            &app.installed,
            Some(Ok(installed)) if installed.iter().any(|plugin| plugin.uuid == "com.example.net" && plugin.source)
        )));
        assert!(cx.debug_bounds("update com.example.net").is_some());
        assert!(fake.borrow_mut().origins().len() > used);
    }

    #[gpui::test]
    fn cancel_and_a_refused_archive_write_nothing(cx: &mut TestAppContext) {
        let path = scratch_deck("install-cancel", None);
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
        let path = scratch_deck("install-twice", None);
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
        let path = scratch_deck("install-update", None);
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

        // Update beside it: the latest release of where it came from.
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
        let used = fake.borrow_mut().origins().len();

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
        assert!(fake.borrow_mut().origins().len() > used);
    }

    #[gpui::test]
    fn replacing_a_copy_from_elsewhere_is_warned_of_and_a_link_is_refused(cx: &mut TestAppContext) {
        let path = scratch_deck("install-elsewhere", None);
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
        let path = scratch_deck("install-close", None);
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
